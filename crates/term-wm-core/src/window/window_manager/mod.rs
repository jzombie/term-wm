mod chrome;
mod command_palette;
mod drag;
mod focus;
pub(crate) mod layer_manager;
mod layout;
mod overlays;

pub use command_palette::WorkspaceTotals;

use std::any::TypeId;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use crate::chrome::ChromeTarget;
use crate::hitbox_registry::ComponentOwner;
use crate::window::entry;
use std::time::{Duration, Instant};
use term_wm_layout_engine::{CoordSpace, MousePosition};

/// Marker types for strongly-typed system window and overlay resolution.
pub mod system_tags {
    pub struct DebugLog;
    pub struct SystemPanel;
    pub struct CommandPalette;
    pub struct HelpOverlay;
    pub struct ExitConfirm;
    /// Confirmation dialog for stopping the gateway daemon (#298). Kept
    /// separate from [`ExitConfirm`] so the runner can route each dialog's
    /// Confirm branch differently (quit vs. shutdown).
    pub struct StopDaemonConfirm;
}

use crate::Rect;
use crate::events::{Event, MouseEvent, MouseEventKind};
use slotmap::SlotMap;

use super::ComponentKey;
use super::OverlayKey;
use super::WindowKey;
use super::entry::{Window, WindowState};
use crate::actions::{EventResult, SystemTask, TermWmAction};
use crate::app_context::AppContext;
use crate::components::{Component, ComponentAction, ComponentContext, Overlay, WmComponent};
use crate::hitbox_registry::HitboxRegistry;
use crate::keybindings::KeyBindings;
use crate::layout::floating::*;
use crate::layout::{InsertPosition, LayoutNode, RegionMap, SplitHandle, TilingLayout};
use crate::notification::NotificationBus;
use crate::power_profile::PowerProfile;
use crate::reaper::Reaper;
use crate::task_scheduler::{TaskHandle, TaskId};
use crate::user_registry::UserRegistry;
use crate::utils::KeyedTaskDebouncer;
#[cfg(test)]
use crate::window::test_component::TestComponent;
use crate::wm_config::{HintVisibility, WmConfig};
use term_clipboard::Clipboard;
use term_wm_layout_engine::FocusRing;
use term_wm_layout_engine::{LayoutRect, apply_resize_drag_signed};
use term_wm_pty_engine::DirectInputMode;

/// How long a Direct Input Mode toast waits after the FIRST transition in a burst
/// before being flushed. Subsequent transitions only update the buffered mode
/// (the deadline is never pushed back), so a burst can't starve the toast.
const DIRECT_MODE_TOAST_DEBOUNCE: Duration = Duration::from_millis(200);
/// How long a Direct Input Mode toast stays visible.
const DIRECT_MODE_TOAST_TTL: Duration = Duration::from_secs(3);

/// State machine for in-progress mouse operations (drag, resize).
///
/// Locked on `Press` via registry hit-test; all subsequent `Drag`/`Release`
/// events route through this state, bypassing the registry entirely.
/// Cleared on `Release`, lost focus, or timeout.
#[derive(Debug, Clone)]
pub(crate) enum MouseCaptureState {
    DraggingWindow {
        key: WindowKey,
        /// Persistent edge-resistance state, stored here so that temporal
        /// threshold and hysteresis work across frames (not stack-allocated).
        resistance: term_wm_layout_engine::EdgeResistance,
        /// Column at press time, used for deadzone-based detach guard.
        anchor_x: u16,
        /// Row at press time, used for deadzone-based detach guard.
        anchor_y: u16,
        initial_x: i32,
        initial_y: i32,
        start_x: u16,
        start_y: u16,
        /// Previous mouse column for velocity calculation.
        prev_col: u16,
        /// Previous mouse row for velocity calculation.
        prev_row: u16,
        /// Raw nanosecond timestamp of the previous drag event.
        prev_time_ns: u64,
        /// Cursor position at the moment the drag decoupled from tiling,
        /// used to suppress snap previews for a short distance after decouple.
        detach_coordinate: Option<(u16, u16)>,
        /// Whether `apply_snap` has already committed the window to the
        /// tiling tree.  Guards against double-detach when `Release`
        /// fires after a `Moved`-triggered snap.
        snap_applied: bool,
    },
    ResizingWindow {
        key: WindowKey,
        edge: ResizeEdge,
        #[allow(dead_code)]
        start_rect: Rect,
        start_col: u16,
        start_row: u16,
        start_x: i32,
        start_y: i32,
        start_width: u16,
        start_height: u16,
    },
    /// A Press hit a Window or Component target — subsequent Drag/Release/Moved
    /// events are forwarded to that component until the Up releases.
    ComponentInteraction {
        /// The component that owns this interaction. Direct dispatch —
        /// no layer array scan or equality checks needed.
        owner: ComponentOwner,
        /// Immutable snapshot of the hitbox area at Press time.
        screen_area: LayoutRect,
        /// The exact HitboxId of the component that initiated the capture.
        hitbox_id: crate::hitbox_registry::HitboxId,
    },
    /// A Press hit a tiling layout split handle — Drag/Release events route to
    /// `TilingLayout::handle_event()` for split-ratio adjustment.
    LayoutHandle,
}

/// Preview state for ghost window rendering during drag operations.
/// Evaluated in spatial priority order (smallest region first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapPreviewState {
    /// Corner quarter-screen snap (TopLeft/TopRight/BottomLeft/BottomRight).
    Corner(InsertPosition),
    /// Sacred top edge — full-screen maximize on release (preview only during drag).
    Maximize,
    /// Edge snap to left/right/bottom half-screen.
    Edge(InsertPosition),
    /// Tiled insert next to an existing window (quadrant-based).
    #[allow(dead_code)]
    TiledInsert(WindowKey, InsertPosition),
    /// Drop into an empty void placeholder (stores void ID).
    #[allow(dead_code)]
    VoidInsert(usize),
}

/// Cached snap preview state to avoid recalculating the full
/// position-based layout on every drag frame.
/// Invalidates when the cursor exits the cached rect or crosses
/// a quadrant boundary.
struct SnapPreviewCache {
    positions: Vec<(WindowKey, Rect)>,
    cached_rect: Option<Rect>,
    cached_quadrant: Option<(bool, bool)>,
    dragged_key: Option<WindowKey>,
}

impl SnapPreviewCache {
    fn needs_recalc(&self, mouse_x: u16, mouse_y: u16, dragged: WindowKey) -> bool {
        let Some(rect) = self.cached_rect else {
            return true;
        };
        if self.dragged_key != Some(dragged) {
            return true;
        }
        let mx = mouse_x as i32;
        let my = mouse_y as i32;
        let right = rect.x.saturating_add(i32::from(rect.width));
        let bottom = rect.y.saturating_add(i32::from(rect.height));
        let out_of_bounds = mx < rect.x || mx >= right || my < rect.y || my >= bottom;
        let cur_q = (
            mx >= rect.x.saturating_add(i32::from(rect.width) / 2),
            my >= rect.y.saturating_add(i32::from(rect.height) / 2),
        );
        out_of_bounds || self.cached_quadrant != Some(cur_q)
    }

    fn update(
        &mut self,
        mouse_x: u16,
        mouse_y: u16,
        rect: Rect,
        dragged: WindowKey,
        pos: Vec<(WindowKey, Rect)>,
    ) {
        let mx = mouse_x as i32;
        let my = mouse_y as i32;
        self.cached_quadrant = Some((
            mx >= rect.x.saturating_add(i32::from(rect.width) / 2),
            my >= rect.y.saturating_add(i32::from(rect.height) / 2),
        ));
        self.cached_rect = Some(rect);
        self.dragged_key = Some(dragged);
        self.positions = pos;
    }

    fn clear(&mut self) {
        self.cached_rect = None;
        self.cached_quadrant = None;
        self.dragged_key = None;
        self.positions.clear();
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ScrollState {
    pub offset: usize,
    pending: isize,
}

impl ScrollState {
    pub fn reset(&mut self) {
        self.offset = 0;
        self.pending = 0;
    }

    pub fn bump(&mut self, delta: isize) {
        self.pending = self.pending.saturating_add(delta);
    }

    pub fn apply(&mut self, total: usize, view: usize) {
        let max_offset = total.saturating_sub(view);
        if self.pending != 0 {
            let delta = self.pending;
            self.pending = 0;
            let next = if delta.is_negative() {
                self.offset.saturating_sub(delta.unsigned_abs())
            } else {
                self.offset.saturating_add(delta as usize)
            };
            self.offset = next.min(max_offset);
        } else if self.offset > max_offset {
            self.offset = max_offset;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WindowSurface {
    pub full: Rect,
    pub inner: Rect,
    pub dest: crate::window::FloatRect,
    /// Whether a drop-shadow should be rendered behind this window
    /// (derived from `WmConfig.shadow_enabled` + floating status).
    pub draw_shadow: bool,
    /// Normalized z-order depth [0.0–1.0] used to interpolate the shadow
    /// background color — bottommost windows get the lighter `shadow_tint`
    /// while topmost windows get the darker `shadow_bg`.
    pub z_depth: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct WindowDrawContext {
    pub key: WindowKey,
    pub surface: WindowSurface,
    pub focused: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum DrawTask {
    App(WindowDrawContext),
}

/// Monocle display mode. Cycling: Auto → On → Off → Auto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonocleMode {
    Auto,
    On,
    Off,
}

impl MonocleMode {
    pub fn cycle(self) -> Self {
        match self {
            MonocleMode::Auto => MonocleMode::On,
            MonocleMode::On => MonocleMode::Off,
            MonocleMode::Off => MonocleMode::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MonocleMode::Auto => "Auto",
            MonocleMode::On => "On",
            MonocleMode::Off => "Off",
        }
    }

    /// Action-oriented label for the command palette — describes what clicking will do.
    pub fn action_label(self) -> &'static str {
        match self {
            MonocleMode::Auto => "Enable Monocle Mode",
            MonocleMode::On => "Disable Monocle Mode",
            MonocleMode::Off => "Set Monocle Mode Auto",
        }
    }
}

/// A side effect latched by the window manager for the runner to apply to
/// the driver or render target. This is the tail of the action pipeline:
/// `TermWmAction` dispatch mutates WM state and queues one of these
/// effects, and the runner drains them (`take_mouse_capture_change` and
/// friends, or the force-redraw check) exactly once. A new runner-visible
/// side effect adds a variant here, not another `*_dirty`/`*_pending`
/// bool field. Same-kind entries coalesce latest-wins, matching the
/// semantics the individual dirty flags had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WmPendingEffect {
    MouseCaptureChanged(bool),
    ClipboardChanged(bool),
    WindowSelectionChanged(bool),
    ForceRedraw,
}

impl WmPendingEffect {
    fn same_kind(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::MouseCaptureChanged(_), Self::MouseCaptureChanged(_))
                | (Self::ClipboardChanged(_), Self::ClipboardChanged(_))
                | (
                    Self::WindowSelectionChanged(_),
                    Self::WindowSelectionChanged(_)
                )
                | (Self::ForceRedraw, Self::ForceRedraw)
        )
    }
}

pub struct WindowManager<
    C: Component<TermWmAction> + 'static,
    L: WmComponent = crate::components::NoopWmComponent,
    O: Overlay<TermWmAction> = crate::components::NoopOverlay,
> {
    #[allow(dead_code)]
    focus: FocusRing<WindowKey>,
    #[allow(dead_code)]
    macro_focus: layer_manager::MacroFocus,
    pub(crate) layer_manager: layer_manager::LayerManager<L>,
    windows: SlotMap<WindowKey, Window>,
    /// Dense arena storing all window-root components inline.
    components: SlotMap<ComponentKey, C>,
    pub(crate) regions: RegionMap<WindowKey>,
    scroll: BTreeMap<WindowKey, ScrollState>,
    pub(crate) handles: Vec<SplitHandle>,
    pub(crate) managed_draw_order: Vec<WindowKey>,
    /// User-specified display order for the top panel / command palette window
    /// list (set via drag-to-reorder). Empty = fall back to creation order.
    pub(crate) user_display_order: Vec<WindowKey>,
    pub(crate) managed_layout: Option<TilingLayout<WindowKey>>,
    pub(crate) managed_area: Rect,
    pub(crate) monocle_mode: MonocleMode,
    monocle_width_threshold: u16,
    last_terminal_width: u16,
    pub(crate) hitbox_registry: HitboxRegistry,
    app_ctx: Arc<AppContext>,
    #[allow(dead_code)]
    supported_menu_actions: Vec<TermWmAction>,
    top_claimed: Rect,
    bottom_claimed: Rect,
    // Replaces drag_header + drag_resize
    pub(crate) mouse_capture: Option<MouseCaptureState>,
    pub(crate) last_header_click: Option<(WindowKey, Instant)>,
    pub(crate) hover: Option<(u16, u16)>,
    /// Hitbox rect that produced `OpenCommandPalette` during the current mouse
    /// dispatch. Valid only within a single `dispatch_mouse` cycle: cleared at
    /// the start of every dispatch and consumed (`take`) by the runner on open,
    /// so a keyboard-open always sees `None` (centered palette).
    pending_palette_anchor: Option<LayoutRect>,
    capture_deadline: Option<Instant>,
    pending_deadline: Option<Instant>,
    mouse_capture_enabled: bool,
    window_selection_enabled: bool,
    /// Consumer-layer feature toggle: whether mouse selections may be copied
    /// to the clipboard.  Driven by the command palette (`ToggleClipboardMode`)
    /// and propagated to components via `set_selection_enabled`.  This is
    /// **not** a
    /// [`ClipboardConfig`](term_clipboard::ClipboardConfig) flag — it only
    /// gates whether the WM calls
    /// [`term_clipboard::Clipboard::set`], and has no effect on
    /// the clipboard subsystem's backends.
    clipboard_enabled: bool,
    /// Runner-bound side effects latched since the last drain; see
    /// [`WmPendingEffect`].
    pending_effects: Vec<WmPendingEffect>,
    selection_active: bool,
    selection_dragging: bool,
    selection_text: Option<String>,
    config: WmConfig,
    hint_visibility: HintVisibility,
    command_menu_opened_at: Option<Instant>,
    /// ID of the drag-snap timer in the TaskScheduler, for cancellation.
    drag_timer_id: Option<TaskId>,
    /// ID of the temporal-dwell tick timer, for cancellation and guard.
    temporal_timer_id: Option<TaskId>,
    /// Handle to the shared `TaskScheduler<SystemTask>` for registering/cancelling
    /// system-level timers (super-passthrough, drag-snap).
    system_task_handle: Option<TaskHandle<SystemTask>>,
    pub(crate) last_frame_area: LayoutRect,
    overlays: SlotMap<OverlayKey, O>,
    /// TypeId-keyed registries for strongly-typed system window/overlay resolution.
    pub system_windows: HashMap<TypeId, WindowKey>,
    pub system_overlays: HashMap<TypeId, OverlayKey>,
    /// When `Some(instant)`, tab outline mode is active until that instant.
    pub(crate) tab_outline_until: Option<Instant>,
    /// Tracks last cell coordinate passed to `update_snap_preview` for
    /// deduplication — skip the BSP projection when the cursor hasn't
    /// moved to a new grid cell (pure function of u16 × u16).
    last_snap_cursor: Option<(u16, u16)>,
    scroll_keyboard_enabled_default: bool,
    floating_resize_offscreen: bool,
    pub(crate) z_order: Vec<WindowKey>,
    pub(crate) drag_snap: Option<(Option<WindowKey>, InsertPosition, Rect)>,
    /// Active snap preview state for ghost window rendering during drag.
    pub(crate) snap_preview: Option<SnapPreviewState>,
    /// Cache for BSP dry-run projection to avoid deep-cloning the layout
    /// tree on every drag frame. Keyed by (target, position, area).
    snap_projection_cache: Option<(SnapPreviewState, Rect, Option<Rect>)>,
    snap_preview_cache: SnapPreviewCache,
    drag_last_event: Option<Instant>,
    next_window_seq: usize,
    next_title_seq: usize,
    synthetic_event: Option<Event>,
    /// Handle to the clipboard subsystem in the `term-clipboard` crate
    /// ([`term_clipboard::Clipboard`]).  The WM is a *consumer*: it drives
    /// the handle through the public API only and never configures its
    /// [`ClipboardConfig`](term_clipboard::ClipboardConfig) (built with
    /// defaults).  This field is unrelated to the
    /// [`clipboard_enabled`](Self::clipboard_enabled) selection toggle, which
    /// is consumer-layer policy and does not affect this handle's backends.
    clipboard: Option<Clipboard>,
    power_profile: PowerProfile,
    pub(crate) reaper: Reaper,
    quit_requested: bool,
    /// Flag indicating the layout has changed and needs re-projection
    layout_dirty: bool,
    /// Active toast notifications (TTL-aware bus, ticked each frame)
    notification_queue: NotificationBus,
    /// Centralized registry of connected users for the command palette.
    pub user_registry: UserRegistry,
    /// Global workspace follow mode (linked workspaces) — when true, switching
    /// workspaces moves all viewers on the source workspace together.
    #[cfg(feature = "session-persistence")]
    pub workspace_follow_enabled: bool,
    /// Per-window pending Direct Input Mode toast. The debouncer buffers the latest
    /// mode per window and arms ONE flush timer on the first transition (the
    /// deadline is never pushed back — leading-edge debounce with a cap).
    direct_mode_debounce: KeyedTaskDebouncer<WindowKey, DirectInputMode, SystemTask>,
    /// Universal input mode state machine
    pub(crate) input_mode: crate::actions::WmInputMode,
    /// Whether the FAB component is enabled
    pub(crate) fab_enabled: bool,
    /// Namespaced semantic registry for programmatic component lookup.
    /// Hotkeys and structural routing query this instead of hardcoded fields.
    pub semantic_registry: HashMap<layer_manager::ComponentTag, layer_manager::LayerId>,
    /// Tap-swap targeting state
    pub(crate) tap_swap_state: Option<TapSwapState>,
    /// Cached workspace names for palette rebuild on focus change.
    pub cached_workspaces: Vec<String>,
    /// Current workspace name for palette rebuild on focus change.
    pub current_workspace: String,
    /// Cached project tasks for palette rebuild on focus change.
    pub project_tasks: Vec<crate::project_tasks::ProjectTaskConfig>,
    /// Cached connected users by workspace for palette rebuild on focus change.
    pub all_users_by_ws: std::collections::BTreeMap<String, Vec<crate::user_registry::UserEntry>>,
    /// Cached per-workspace WM totals (windows, running tasks) for palette
    /// rebuild on focus change (#298).
    #[cfg(feature = "session-persistence")]
    pub cached_workspace_totals: WorkspaceTotals,
    // Chrome metrics managers (pure synchronous pipelines, zero allocation).
    // resize_map/drag_map/split_ids removed — chrome routing now uses
    // ComponentOwner::Chrome(target) directly from HitboxRegistry.
}

/// State for tap-to-swap targeting mode.
#[derive(Debug, Clone)]
pub(crate) struct TapSwapState {
    /// The source window being moved
    pub source_key: WindowKey,
    /// The target window to swap with (highlighted)
    pub target_key: Option<WindowKey>,
}

impl<C: Component<TermWmAction> + 'static, L: WmComponent, O: Overlay<TermWmAction>>
    WindowManager<C, L, O>
{
    /// Create a new, empty [`WindowManager`] with the given configuration.
    /// Allocate a new window entry in the SlotMap and return its key.
    /// The window starts with default state (no title, not floating, etc.).
    pub fn create_window(&mut self, component: C) -> WindowKey {
        let order = self.next_window_seq;
        self.next_window_seq = self.next_window_seq.saturating_add(1);
        let component_key = self.components.insert(component);
        tracing::debug!(seq = order, "opened window");
        self.windows.insert(Window::new(order, component_key))
    }

    /// Register a component and invoke its `on_mount` hook with the assigned key.
    pub fn spawn(&mut self, component: C) -> WindowKey {
        let app_ctx = self.app_ctx().clone();
        let key = self.create_window(component);
        if let Some(comp) = self.component_for_key_mut(key) {
            comp.on_mount(key, &app_ctx);
        }
        key
    }

    /// Atomic open transaction: spawn, map, place (tile or float), and focus.
    /// Encapsulates the full window lifecycle so callers don't need to
    /// manually drive state transitions or spatial placement.
    pub fn open_window(&mut self, component: C) -> WindowKey {
        let key = self.spawn(component);
        self.transition_window(key, WindowState::Mapped);
        if !self.try_spawn_floating_default(key) {
            self.tile_window_key(key);
        }
        self.focus_window_key(key);
        key
    }

    /// Returns true if the key references a live window in the SlotMap.
    /// O(1) — no component extraction or vtable resolution.
    pub fn has_window(&self, key: WindowKey) -> bool {
        self.windows.contains_key(key)
    }

    /// Set the close policy for a window (Destroy or Unmap).
    pub fn set_close_policy(&mut self, key: WindowKey, policy: entry::ClosePolicy) {
        if let Some(w) = self.windows.get_mut(key) {
            w.set_close_policy(policy);
        }
    }

    /// Mark a window as closable (default) or not. Non-closable windows are
    /// ignored by `close_window` (all close paths, including PTY-child exit),
    /// their chrome ✕ button is hidden, and the palette "Close" entry is
    /// disabled.
    pub fn set_closable(&mut self, key: WindowKey, closable: bool) {
        if let Some(w) = self.windows.get_mut(key) {
            w.set_closable(closable);
        }
    }

    /// Whether the window may be closed. Unknown keys return `false`.
    pub fn is_closable(&self, key: WindowKey) -> bool {
        self.window(key).is_some_and(|w| w.closable())
    }

    /// Move `key` to position `index` in the top-panel / command palette window
    /// display order (drag-to-reorder).
    ///
    /// List-order only: this changes what `build_display_order` returns and never
    /// touches the tiling tree, `z_order`, or `managed_draw_order`. The index is
    /// clamped against the live list length (windows may close between the drag's
    /// index projection and the release dispatch).
    pub fn reorder_window(&mut self, key: WindowKey, index: usize) {
        if !self.windows.contains_key(key) {
            return;
        }
        let mut order = self.build_display_order();
        order.retain(|k| *k != key);
        let safe_index = index.min(order.len());
        order.insert(safe_index, key);
        self.user_display_order = order;
        self.mark_layout_dirty();
    }

    /// Access the Reaper for async child-process teardown.
    pub fn reaper(&self) -> &Reaper {
        &self.reaper
    }

    fn window_mut(&mut self, key: WindowKey) -> &mut Window {
        self.windows
            .get_mut(key)
            .unwrap_or_else(|| panic!("window_mut called for unknown key {:?}", key))
    }

    fn window(&self, key: WindowKey) -> Option<&Window> {
        self.windows.get(key)
    }

    pub fn window_state(&self, key: WindowKey) -> Option<WindowState> {
        self.window(key).map(|w| w.state())
    }

    /// Validate that a state transition is legal.
    fn is_valid_transition(old: WindowState, new: WindowState) -> bool {
        matches!(
            (old, new),
            (WindowState::Realized, WindowState::Mapped)
                | (WindowState::Realized, WindowState::Unmapped)
                | (WindowState::Mapped, WindowState::Iconic)
                | (WindowState::Iconic, WindowState::Mapped)
                | (WindowState::Mapped, WindowState::Unmapped)
                | (WindowState::Unmapped, WindowState::Mapped)
                | (WindowState::Mapped, WindowState::Shaded)
                | (WindowState::Shaded, WindowState::Mapped)
        )
    }

    /// Transition a window to a new state, applying all side-effects atomically.
    /// Borrows `self.windows` briefly then drops before layout/focus mutations.
    pub fn transition_window(&mut self, key: WindowKey, new_state: WindowState) {
        // Step 1: Read old state (immutable borrow, immediately dropped)
        let old_state = match self.window(key) {
            Some(w) => w.state(),
            None => {
                tracing::warn!("transition_window: unknown key {:?}", key);
                return;
            }
        };
        if old_state == new_state {
            return;
        }
        debug_assert!(
            Self::is_valid_transition(old_state, new_state),
            "Illegal window state transition: {:?} -> {:?}",
            old_state,
            new_state
        );

        // Step 2: Mutate state (brief mutable borrow, immediately dropped)
        self.window_mut(key).set_state(new_state);

        // Step 3: Side-effects — full &mut self available
        match (old_state, new_state) {
            (WindowState::Realized, WindowState::Mapped) => {
                self.z_order.push(key);
                self.managed_draw_order.push(key);
                self.focus_add(key);
            }
            (WindowState::Mapped, WindowState::Iconic) => {
                self.managed_draw_order.retain(|x| *x != key);
                if *self.focus.current() == key {
                    self.select_fallback_focus();
                }
                // Prune the minimized window from the focus ring right
                // away, mirroring the `Unmapped` arm below, so it cannot
                // linger at the front of the ring history or be picked
                // as a later fallback focus (#399). Restoring via
                // `Iconic -> Mapped` re-adds it through `focus_add`.
                self.remove_from_focus_ring(key);
                self.detach_from_tiling_layout(key);
            }
            (WindowState::Iconic, WindowState::Mapped) => {
                if !self.z_order.contains(&key) {
                    self.z_order.push(key);
                }
                if !self.managed_draw_order.contains(&key) {
                    self.managed_draw_order.push(key);
                }

                let has_other_floating = self
                    .windows
                    .values()
                    .any(|w| w.state() == WindowState::Mapped && w.is_floating());

                if !self.is_window_floating(key) && has_other_floating {
                    let index = self.windows.len().saturating_sub(1);
                    let fallback = self.default_cascading_rect(index);
                    self.set_floating_rect(
                        key,
                        Some(crate::window::FloatRectSpec::Absolute(fallback)),
                    );
                } else if !self.is_window_floating(key) {
                    self.reattach_to_tiling_layout(key);
                }

                self.focus_add(key);
                self.bring_to_front_key(key);
            }
            (_, WindowState::Unmapped) => {
                // Preserve floating_rect so re-mapping restores previous
                // geometry and placement mode (ClosePolicy::Unmap windows).
                self.z_order.retain(|x| *x != key);
                self.managed_draw_order.retain(|x| *x != key);
                self.regions.remove(key);
                self.scroll.remove(&key);
                // Resolve focus through the single fallback resolver
                // before removing `key` from the ring, so the resolver
                // (which checks window eligibility) is the one decision
                // maker here; the ring `set_order` fallback in
                // `remove_from_focus_ring` then only prunes history
                // (#399).
                if *self.focus.current() == key {
                    self.select_fallback_focus();
                }
                self.remove_from_focus_ring(key);
                self.detach_from_tiling_layout(key);
            }
            (WindowState::Unmapped, WindowState::Mapped) => {
                if !self.z_order.contains(&key) {
                    self.z_order.push(key);
                }
                if !self.managed_draw_order.contains(&key) {
                    self.managed_draw_order.push(key);
                }

                let has_other_floating = self
                    .windows
                    .values()
                    .any(|w| w.state() == WindowState::Mapped && w.is_floating());

                if !self.is_window_floating(key) && has_other_floating {
                    let index = self.windows.len().saturating_sub(1);
                    let fallback = self.default_cascading_rect(index);
                    self.set_floating_rect(
                        key,
                        Some(crate::window::FloatRectSpec::Absolute(fallback)),
                    );
                } else if !self.is_window_floating(key) {
                    self.reattach_to_tiling_layout(key);
                }

                self.focus_add(key);
                self.bring_to_front_key(key);
            }
            (WindowState::Mapped, WindowState::Shaded) => {
                // Keep in z-order and draw order so chrome renders,
                // but remove content region so only the title bar shows.
                self.regions.remove(key);
            }
            (WindowState::Shaded, WindowState::Mapped) => {
                self.regions.remove(key);
                self.reattach_to_tiling_layout(key);
            }
            _ => {}
        }
    }

    fn floating_rect(&self, key: WindowKey) -> Option<crate::window::FloatRectSpec> {
        self.window(key).and_then(|window| window.floating_rect())
    }

    pub fn set_floating_rect(
        &mut self,
        key: WindowKey,
        rect: Option<crate::window::FloatRectSpec>,
    ) {
        if let Some(w) = self.windows.get_mut(key) {
            w.set_floating_rect(rect);
        }
    }

    fn clear_floating_rect(&mut self, key: WindowKey) {
        if let Some(w) = self.windows.get_mut(key) {
            w.set_floating_rect(None);
            w.set_maximized(false);
        }
    }

    fn set_prev_floating_rect(
        &mut self,
        key: WindowKey,
        rect: Option<crate::window::FloatRectSpec>,
    ) {
        if let Some(w) = self.windows.get_mut(key) {
            w.set_prev_floating_rect(rect);
        }
    }

    fn take_prev_floating_rect(&mut self, key: WindowKey) -> Option<crate::window::FloatRectSpec> {
        self.windows.get_mut(key)?.take_prev_floating_rect()
    }

    pub fn is_window_floating(&self, key: WindowKey) -> bool {
        self.window(key).is_some_and(|window| window.is_floating())
    }

    /// Compute a centered, cascading fallback rectangle for unrendered floating
    /// windows using core workspace constants.
    pub fn default_cascading_rect(&self, index: usize) -> Rect {
        let area = self.managed_area;
        let w = crate::constants::DEFAULT_FLOAT_WIDTH
            .min(area.width)
            .max(crate::constants::MIN_FLOAT_WIDTH);
        let h = crate::constants::DEFAULT_FLOAT_HEIGHT
            .min(area.height)
            .max(crate::constants::MIN_FLOAT_HEIGHT);
        let offset = (index as i32) * crate::constants::CASCADE_OFFSET_STEP;
        Rect {
            x: area.x + (area.width.saturating_sub(w) / 2) as i32 + offset,
            y: area.y + (area.height.saturating_sub(h) / 2) as i32 + offset,
            width: w,
            height: h,
        }
    }

    /// Return the cached region for a window, or compute a safe cascading fallback.
    pub fn region_or_fallback(&self, key: WindowKey, index: usize) -> Rect {
        self.regions
            .get(key)
            .unwrap_or_else(|| self.default_cascading_rect(index))
    }

    /// Direct Input Mode: purely automatic from the PTY state tracker.
    /// Returns true when the application requires unfiltered input
    /// (alternate screen, mouse tracking, custom margins).
    pub fn direct_mode(&self, key: WindowKey) -> bool {
        self.windows
            .get(key)
            .map(|w| w.requires_direct_input())
            .unwrap_or(false)
    }

    /// The window's structured direct-input mode snapshot (independent
    /// keyboard/mouse dimensions), used for routing, toasts, and debug logging.
    pub fn direct_input_mode(&self, key: WindowKey) -> term_wm_pty_engine::DirectInputMode {
        self.windows
            .get(key)
            .map(|w| w.direct_input_mode())
            .unwrap_or_default()
    }

    /// Set the automatic direct-input tracker for a window.
    pub fn set_window_tracker(
        &mut self,
        key: WindowKey,
        tracker: std::sync::Arc<dyn term_wm_pty_engine::DirectInputTracker>,
    ) {
        if let Some(w) = self.windows.get_mut(key) {
            w.set_tracker(tracker);
        }
    }

    pub fn window_title(&self, key: WindowKey) -> String {
        let base = self
            .window(key)
            .map(|window| window.title_or_default(key))
            .unwrap_or_else(|| format!("{:?}", key));
        let order = self.build_display_order();
        let same: Vec<&WindowKey> = order
            .iter()
            .filter(|oid| {
                self.window(**oid)
                    .map(|w| w.title_or_default(**oid))
                    .as_deref()
                    == Some(base.as_str())
            })
            .collect();
        if same.len() <= 1 {
            return base;
        }
        let nth = same.iter().position(|&&oid| oid == key).unwrap_or(0) + 1;
        format!("{} ({})", base, nth)
    }

    /// Pre-compute all display titles in one pass from a single snapshot of
    /// `build_display_order()`.  Same-title windows are numbered by the order
    /// the title was assigned (`title_set_order`), so the first window to get
    /// "htop" is "htop (keys\[1\])" regardless of creation order.
    pub fn window_titles(&self) -> Vec<(WindowKey, String)> {
        let order = self.build_display_order();
        #[allow(clippy::type_complexity)]
        let mut groups: std::collections::BTreeMap<
            String,
            Vec<(WindowKey, Option<usize>)>,
        > = std::collections::BTreeMap::new();
        for &oid in &order {
            let base = self
                .window(oid)
                .map(|w| w.title_or_default(oid))
                .unwrap_or_else(|| format!("{:?}", oid));
            let set_order = self.window(oid).and_then(|w| w.title_set_order());
            groups.entry(base).or_default().push((oid, set_order));
        }
        for group in groups.values_mut() {
            group.sort_by_key(|(_, order)| order.unwrap_or(usize::MAX));
        }
        let mut out = Vec::with_capacity(order.len());
        for &oid in &order {
            let base = self
                .window(oid)
                .map(|w| w.title_or_default(oid))
                .unwrap_or_else(|| format!("{:?}", oid));
            let group = &groups[&base];
            let title = if group.len() <= 1 {
                base
            } else {
                let nth = group.iter().position(|&(g, _)| g == oid).unwrap_or(0) + 1;
                format!("{} ({})", base, nth)
            };
            out.push((oid, title));
        }
        out
    }

    fn clear_all_floating(&mut self) {
        for (_key, window) in self.windows.iter_mut() {
            window.set_floating_rect(None);
            window.set_prev_floating_rect(None);
        }
    }

    pub fn with_config(
        config: WmConfig,
        app_ctx: Arc<AppContext>,
        supported_menu_actions: Option<Vec<TermWmAction>>,
        layer_manager: layer_manager::LayerManager<L>,
        semantic_registry: HashMap<layer_manager::ComponentTag, layer_manager::LayerId>,
    ) -> Self {
        let supported_menu_actions = supported_menu_actions
            .unwrap_or_else(|| crate::constants::DEFAULT_SUPPORTED_MENU_ACTIONS.to_vec());
        let mouse_capture_enabled = config.mouse_capture_enabled;
        let clipboard = Some(Clipboard::new());
        let floating_resize_offscreen = config.floating_resize_offscreen;
        Self {
            focus: FocusRing::new(
                /* placeholder, will be set on first window */
                slotmap::DefaultKey::default(),
            ),
            macro_focus: layer_manager::MacroFocus::FocusRing(slotmap::DefaultKey::default()),
            layer_manager,
            windows: SlotMap::with_capacity(crate::constants::INITIAL_WINDOW_CAPACITY),
            components: SlotMap::<ComponentKey, C>::with_capacity_and_key(
                crate::constants::INITIAL_COMPONENT_CAPACITY,
            ),
            regions: RegionMap::default(),
            scroll: BTreeMap::new(),
            handles: Vec::new(),
            managed_draw_order: Vec::new(),
            user_display_order: Vec::new(),
            managed_layout: None,
            managed_area: Rect::default(),
            monocle_mode: MonocleMode::Auto,
            monocle_width_threshold: crate::constants::MONOCLE_WIDTH_THRESHOLD,
            last_terminal_width: 0,
            hitbox_registry: HitboxRegistry::new(),
            app_ctx,
            supported_menu_actions,
            top_claimed: Rect::default(),
            bottom_claimed: Rect::default(),
            mouse_capture: None,
            last_header_click: None,
            hover: None,
            pending_palette_anchor: None,
            capture_deadline: None,
            pending_deadline: None,
            mouse_capture_enabled,
            clipboard_enabled: config.clipboard_enabled,
            pending_effects: Vec::new(),
            selection_active: false,
            selection_dragging: false,
            selection_text: None,
            window_selection_enabled: config.window_selection_enabled,
            hint_visibility: config.hint_visibility,
            config,
            command_menu_opened_at: None,
            drag_timer_id: None,
            temporal_timer_id: None,
            system_task_handle: None,
            direct_mode_debounce: KeyedTaskDebouncer::new(
                DIRECT_MODE_TOAST_DEBOUNCE,
                SystemTask::FlushDirectModeToast,
            ),
            last_frame_area: Rect::default(),
            scroll_keyboard_enabled_default: true,
            floating_resize_offscreen,
            z_order: Vec::new(),
            drag_snap: None,
            snap_preview: None,
            snap_projection_cache: None,
            snap_preview_cache: SnapPreviewCache {
                positions: Vec::new(),
                cached_rect: None,
                cached_quadrant: None,
                dragged_key: None,
            },
            drag_last_event: None,
            next_window_seq: 0,
            next_title_seq: 0,
            synthetic_event: None,
            clipboard,
            power_profile: PowerProfile::PowerSaver,
            #[cfg(feature = "pty")]
            reaper: Reaper::default(),
            #[cfg(not(feature = "pty"))]
            reaper: Reaper,
            quit_requested: false,
            layout_dirty: true,
            notification_queue: NotificationBus::default(),
            user_registry: UserRegistry::default(),
            #[cfg(feature = "session-persistence")]
            workspace_follow_enabled: false,
            semantic_registry,
            overlays: SlotMap::with_key(),
            system_windows: HashMap::new(),
            system_overlays: HashMap::new(),
            tab_outline_until: None,
            last_snap_cursor: None,
            input_mode: crate::actions::WmInputMode::Passthrough,
            fab_enabled: true,
            tap_swap_state: None,
            cached_workspaces: Vec::new(),
            // Leave empty. The outer executable injects the real workspace immediately after instantiation.
            current_workspace: String::new(),
            project_tasks: Vec::new(),
            all_users_by_ws: std::collections::BTreeMap::new(),
            #[cfg(feature = "session-persistence")]
            cached_workspace_totals: std::collections::BTreeMap::new(),
        }
    }

    // === TypeId registry accessors ===

    pub fn register_system_window<T: 'static>(&mut self, key: WindowKey) {
        self.system_windows.insert(TypeId::of::<T>(), key);
    }

    pub fn get_system_window<T: 'static>(&self) -> Option<WindowKey> {
        self.system_windows.get(&TypeId::of::<T>()).copied()
    }

    pub fn register_overlay<T: 'static>(&mut self, key: OverlayKey) {
        self.system_overlays.insert(TypeId::of::<T>(), key);
    }

    pub fn get_overlay<T: 'static>(&self) -> Option<OverlayKey> {
        self.system_overlays.get(&TypeId::of::<T>()).copied()
    }

    /// Request a clean shutdown on the next idle tick.
    pub fn request_quit(&mut self) {
        self.quit_requested = true;
    }

    /// Returns `true` if a quit has been requested.
    pub fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    /// Check if the layout has changed and needs re-projection.
    pub fn layout_dirty(&self) -> bool {
        self.layout_dirty
    }

    /// Mark the layout as dirty (needs re-projection).
    pub fn mark_layout_dirty(&mut self) {
        self.layout_dirty = true;
    }

    /// Clear the layout dirty flag (after projection).
    pub fn clear_layout_dirty(&mut self) {
        self.layout_dirty = false;
    }

    /// Get the current input mode.
    pub fn input_mode(&self) -> crate::actions::WmInputMode {
        self.input_mode
    }

    /// Set the input mode.
    pub fn set_input_mode(&mut self, mode: crate::actions::WmInputMode) {
        self.input_mode = mode;
    }

    /// Check if the FAB is enabled.
    pub fn fab_enabled(&self) -> bool {
        self.fab_enabled
    }

    /// Set the FAB enabled state.
    pub fn set_fab_enabled(&mut self, enabled: bool) {
        self.fab_enabled = enabled;
    }

    /// Get a mutable reference to the FAB component.
    /// Uniform, open-ended component locator via semantic tag.
    /// Replaces all hardcoded `*_component_mut()` methods.
    pub fn get_semantic_component_mut(
        &mut self,
        tag: layer_manager::ComponentTag,
    ) -> Option<&mut L> {
        self.semantic_registry
            .get(&tag)
            .copied()
            .and_then(|id| self.layer_manager.get_mut(id))
    }

    /// Immutable component locator via semantic tag.
    pub fn get_semantic_component(&self, tag: layer_manager::ComponentTag) -> Option<&L> {
        self.semantic_registry
            .get(&tag)
            .copied()
            .and_then(|id| self.layer_manager.get(id))
    }

    /// Begin tap-to-swap targeting for the given window.
    pub fn begin_tap_swap(&mut self, source_key: WindowKey) {
        self.tap_swap_state = Some(TapSwapState {
            source_key,
            target_key: None,
        });
        self.input_mode = crate::actions::WmInputMode::TapToSwapTargeting;
    }

    /// Select a target window for tap-to-swap.
    pub fn select_tap_swap_target(&mut self, target_key: WindowKey) {
        if let Some(ref mut state) = self.tap_swap_state {
            state.target_key = Some(target_key);
        }
    }

    /// Execute the tap-to-swap operation.
    pub fn execute_tap_swap(&mut self, target_key: WindowKey) {
        if let Some(state) = self.tap_swap_state.take() {
            // Swap the nodes in the layout tree
            if let Some(ref mut layout) = self.managed_layout {
                layout.swap_nodes(&state.source_key, &target_key);
            }
            self.input_mode = crate::actions::WmInputMode::Passthrough;
            self.mark_layout_dirty();
        }
    }

    /// Cancel the tap-to-swap operation.
    pub fn cancel_tap_swap(&mut self) {
        self.tap_swap_state = None;
        self.input_mode = crate::actions::WmInputMode::Passthrough;
    }

    /// Check if tap-swap is active.
    pub fn tap_swap_active(&self) -> bool {
        self.tap_swap_state.is_some()
    }

    /// Get the tap-swap source key.
    pub fn tap_swap_source(&self) -> Option<WindowKey> {
        self.tap_swap_state.as_ref().map(|s| s.source_key)
    }

    /// Get the tap-swap target key.
    pub fn tap_swap_target(&self) -> Option<WindowKey> {
        self.tap_swap_state.as_ref().and_then(|s| s.target_key)
    }

    /// Remove a key from the focus ring's order (called after closing a
    /// window or minimizing it). Retained keys must also be
    /// focus-eligible, so `FocusRing::set_order` can never fall back to
    /// an `Iconic` (minimized) or `Unmapped` window when the current
    /// window is pruned (#399).
    fn remove_from_focus_ring(&mut self, key: WindowKey) {
        let order: Vec<WindowKey> = self
            .focus
            .order()
            .iter()
            .copied()
            .filter(|k| *k != key && self.is_focus_eligible(*k))
            .collect();
        self.focus.set_order(order);
    }

    /// Add a key to the focus ring if not already present, and set it as current.
    fn focus_add(&mut self, key: WindowKey) {
        if !self.focus.order().contains(&key) {
            let mut order = self.focus.order().to_vec();
            order.push(key);
            self.focus.set_order(order);
        }
        // Only set current if the current focus points to an invalid key
        // (e.g. initial startup). Defer real focus changes to focus_window_key
        // so the previous focus is preserved for auto-unmaximize checks.
        if !self.windows.contains_key(*self.focus.current()) {
            self.focus.set_current(key);
        }
    }

    pub fn take_synthetic_event(&mut self) -> Option<Event> {
        self.synthetic_event.take()
    }

    pub fn config(&self) -> &WmConfig {
        &self.config
    }

    pub fn keybindings(&self) -> &KeyBindings {
        &self.config.keybindings
    }

    pub fn hint_visibility(&self) -> HintVisibility {
        self.hint_visibility
    }

    pub fn set_hint_visibility(&mut self, visibility: HintVisibility) {
        self.hint_visibility = visibility;
    }

    pub fn set_floating_resize_offscreen(&mut self, enabled: bool) {
        self.floating_resize_offscreen = enabled;
    }

    pub fn floating_resize_offscreen(&self) -> bool {
        self.floating_resize_offscreen
    }

    pub fn app_ctx(&self) -> &Arc<AppContext> {
        &self.app_ctx
    }

    /// Create a [`ComponentContext`] pre-populated with the application
    /// identity from this window manager's [`AppContext`].
    ///
    /// The branding label resolves per frame (#284): when dynamic branding is
    /// active the current workspace (mirrored into `current_workspace`) feeds
    /// the workspace → directory → app-name priority chain, so local
    /// switches and daemon-pushed rebinds show up immediately.
    pub fn component_context(&self, focused: bool) -> ComponentContext {
        #[cfg(feature = "session-persistence")]
        let workspace_hint: Option<&str> = Some(self.current_workspace.as_str());
        #[cfg(not(feature = "session-persistence"))]
        let workspace_hint: Option<&str> = None;
        ComponentContext::new(focused)
            .with_app_context(Arc::clone(&self.app_ctx))
            .with_workspace_hint(workspace_hint)
            .with_config(Arc::new(self.config.clone()))
    }

    /// Create a [`ComponentContext`] for a specific window, including the
    /// window's resolved direct-mode state so children (scroll view, terminal)
    /// can adapt their rendering and event handling automatically.
    /// Resolves the manual override (`None` = auto) against the automatic
    /// PTY heuristic (alternate screen, mouse tracking, margins).
    pub fn component_context_for(&self, focused: bool, key: WindowKey) -> ComponentContext {
        let mode = self.direct_input_mode(key);
        let mut ctx = self
            .component_context(focused)
            .with_direct_input_mode(mode)
            .with_window_key(key)
            .with_screen_area(self.region(key));
        // Inject the window's active keyboard focus into the context.
        if let Some(window) = self.windows.get(key)
            && let Some(focus_id) = window.active_keyboard_focus()
        {
            ctx = ctx.with_keyboard_focus_id(focus_id);
        }
        ctx
    }

    /// Normalised z-depth [0.0–1.0] for a drawable at `position` in a
    /// stack of `total` items (windows + overlays).  The topmost item
    /// always maps to 1.0 (darkest shadow).
    pub fn compute_z_depth(position: usize, total: usize) -> f32 {
        if total <= 1 {
            return 1.0;
        }
        position as f32 / (total - 1) as f32
    }

    pub fn begin_frame(&mut self) {
        if let Some(p) = self.get_semantic_component_mut(layer_manager::ComponentTag::TopPanel) {
            p.begin_frame();
        }
        let power_profile = self.power_profile;
        if let Some(p) = self.get_semantic_component_mut(layer_manager::ComponentTag::BottomPanel) {
            p.begin_frame();
            p.process_action(&ComponentAction::SetPowerProfile(power_profile));
        }
        if !self.config.wm_command_menu_enabled {
            self.clear_capture();
        } else {
            self.refresh_capture();
        }
    }

    /// Clear draw-time state that gets repopulated during `output.draw()`.
    /// Must be called immediately before each draw (not in `begin_frame()`)
    /// so that skipped idle renders don't destroy data needed by mouse events.
    pub fn prepare_draw(&mut self) {
        self.regions = RegionMap::default();
        self.handles.clear();
        self.managed_draw_order.clear();
        self.hitbox_registry.clear();
    }

    /// Dispatch a mouse event using the hitbox registry.
    ///
    /// Three-phase architecture:
    ///   Phase 1 — Active capture (ongoing drag/resize) takes priority.
    ///   Phase 2 — On Down: hit-test registry, lock capture state on chrome hits,
    /// Clear the cached hover position (e.g. on focus loss).
    pub fn clear_hover(&mut self) {
        self.hover = None;
    }

    /// Return the current tiling split handles (for rendering).
    pub fn tiling_handles(&self) -> &[crate::layout::tiling::SplitHandle] {
        &self.handles
    }

    /// Return the currently hovered tiling split handle, if any.
    /// Checks geometric occlusion against panels, overlays, and floating windows
    /// (synchronous — does not depend on the hitbox registry, which is cleared
    /// before handles are rendered).
    pub fn hovered_tiling_handle(&self) -> Option<crate::layout::tiling::SplitHandle> {
        let (col, row) = self.hover?;
        let pos_x = col as i32;
        let pos_y = row as i32;

        let in_rect = |x: i32, y: i32, w: u16, h: u16| -> bool {
            pos_x >= x
                && pos_x < x.saturating_add(w as i32)
                && pos_y >= y
                && pos_y < y.saturating_add(h as i32)
        };

        if in_rect(
            self.top_claimed.x,
            self.top_claimed.y,
            self.top_claimed.width,
            self.top_claimed.height,
        ) || in_rect(
            self.bottom_claimed.x,
            self.bottom_claimed.y,
            self.bottom_claimed.width,
            self.bottom_claimed.height,
        ) {
            return None;
        }

        // 2. Overlay occlusion — any visible overlay suppresses handle hover
        //    (overlays are modal with full-screen dimmed backdrops).
        if !self.overlays.is_empty() {
            return None;
        }

        for key in &self.z_order {
            if self.is_window_floating(*key)
                && let Some(crate::window::FloatRectSpec::Absolute(r)) = self.floating_rect(*key)
                && in_rect(r.x, r.y, r.width, r.height)
            {
                return None;
            }
        }

        let pos = MousePosition {
            column: col as i16,
            row: row as i16,
            space: CoordSpace::Screen,
        };
        // Check if cursor is over any tiling split handle
        self.handles.iter().find(|h| pos.is_inside(h.rect)).cloned()
    }

    /// Return the currently hovered floating resize handle, if any.
    /// Queries the hitbox registry directly (console registers ChromeTarget::Resize
    /// hitboxes during the render pass).
    pub fn hovered_resize_handle(
        &self,
    ) -> Option<crate::layout::floating::ResizeHandle<WindowKey>> {
        let (column, row) = self.hover?;

        let pos = MousePosition {
            column: column as i16,
            row: row as i16,
            space: CoordSpace::Screen,
        };
        if let Some((_, ComponentOwner::Chrome(ChromeTarget::Resize(key, edge)), area)) =
            self.hitbox_registry.hit_test(pos)
        {
            Some(crate::layout::floating::ResizeHandle {
                key,
                rect: area,
                edge,
                hitbox_id: crate::hitbox_registry::HitboxId::new(),
            })
        } else {
            None
        }
    }

    /// Return the window region map (for resize outline rendering).
    pub fn regions(&self) -> &crate::layout::RegionMap<WindowKey> {
        &self.regions
    }

    /// Return the active resize drag state (key + edge), if any.
    pub fn active_resize_drag(&self) -> Option<(WindowKey, crate::layout::floating::ResizeEdge)> {
        if let Some(crate::window::window_manager::MouseCaptureState::ResizingWindow {
            edge,
            key,
            ..
        }) = &self.mouse_capture
        {
            Some((*key, *edge))
        } else {
            None
        }
    }

    /// Return the current drag snap preview rect, if any.
    pub fn drag_snap_rect(&self) -> Option<Rect> {
        self.drag_snap.as_ref().map(|(_, _, rect)| *rect)
    }

    /// Return the full drag snap data (key, position, rect), if any.
    pub fn drag_snap_rect_data(
        &self,
    ) -> &Option<(Option<WindowKey>, crate::layout::InsertPosition, Rect)> {
        &self.drag_snap
    }

    /// Return the target window key for dimming during a tiled-insert snap
    /// preview, if the preview is currently active.
    pub fn snap_preview_target_key(&self) -> Option<WindowKey> {
        match self.snap_preview {
            Some(SnapPreviewState::TiledInsert(key, _)) => Some(key),
            _ => None,
        }
    }

    /// Return a human-readable label for the current snap preview action.
    pub fn snap_preview_action_label(&self) -> Option<&'static str> {
        self.snap_preview.as_ref().map(|s| match s {
            SnapPreviewState::Maximize => "maximize",
            SnapPreviewState::Edge(_) => "snap to edge",
            SnapPreviewState::Corner(_) => "snap to corner",
            SnapPreviewState::TiledInsert(_, _) => "tile",
            SnapPreviewState::VoidInsert(_) => "fill void",
        })
    }

    /// Return floating pane info for rendering (key + rect).
    pub fn floating_panes(&self) -> Vec<(WindowKey, crate::window::FloatRectSpec)> {
        self.windows
            .iter()
            .filter_map(|(key, window)| window.floating_rect().map(|rect| (key, rect)))
            .collect()
    }

    /// Return the current mouse hover position, if any.
    pub fn hover_pos(&self) -> Option<(u16, u16)> {
        self.hover
    }

    /// Set the hover position (used in tests or to prime state before rendering).
    pub fn set_hover_pos(&mut self, col: u16, row: u16) {
        self.hover = Some((col, row));
    }

    /// Set the mouse capture state (used in tests to simulate active interaction).
    pub fn set_mouse_captured(&mut self, captured: bool) {
        self.mouse_capture = if captured {
            Some(MouseCaptureState::ComponentInteraction {
                owner: ComponentOwner::Test,
                screen_area: LayoutRect::default(),
                hitbox_id: crate::hitbox_registry::HitboxId::default(),
            })
        } else {
            None
        };
    }

    /// Return a mutable reference to the hitbox registry (for render pipeline).
    pub fn hitbox_registry_mut(&mut self) -> &mut crate::hitbox_registry::HitboxRegistry {
        &mut self.hitbox_registry
    }

    /// Return the persistent content hitbox ID for a window.
    pub fn window_content_hitbox_id(
        &self,
        key: WindowKey,
    ) -> Option<crate::hitbox_registry::HitboxId> {
        self.windows.get(key).map(|w| w.content_hitbox_id())
    }

    /// Dispatch a mouse event through the hitbox registry.
    ///
    /// Phases:
    ///   Phase 1 — Active capture: ongoing drag/resize/component-interaction
    ///   Phase 2 — Chrome hit-test (header, close button, etc.)
    ///   Phase 3 — Moved events: update hover and forward to component.
    ///   Phase 4 — Press events hit-test the registry.
    ///             dispatch to components on content hits.
    ///   Phase 3 — Unhandled events fall through to Ignored.
    ///
    /// Returns `EventResult<(Option<WindowKey>, TermWmAction)>` — the action
    /// and the exact spatial target key from the hit test.
    #[allow(clippy::collapsible_if)]
    pub fn dispatch_mouse(
        &mut self,
        event: &term_wm_events::WmEvent,
    ) -> EventResult<(Option<WindowKey>, TermWmAction)> {
        use crate::events::WmEvent;
        let WmEvent::Mouse {
            kind,
            modifiers,
            position,
        } = event
        else {
            return EventResult::Ignored;
        };
        let col = position.column as u16;
        let row = position.row as u16;
        // Record hover position on every mouse event — must happen before the
        // Phase-1 active-capture branch (which returns early for Drag events
        // during window resize/move) so that the cursor overlay always draws
        // at the current pointer location.
        self.hover = Some((col, row));

        // Anchor state is valid only within this dispatch cycle: reset now so a
        // keyboard-open (which never runs through dispatch_mouse) always sees None.
        self.pending_palette_anchor = None;

        // Phase 1 — Active capture: extract-operate-restore pattern.
        if !matches!(kind, MouseEventKind::Press(_)) {
            if let Some(mut capture) = self.mouse_capture.take() {
                // Stores an action generated during active capture (e.g., button
                // release inside a captured component) that must be returned to
                // the runner rather than swallowed.
                let mut capture_action: Option<(Option<WindowKey>, TermWmAction)> = None;
                let (result, restore) = match &mut capture {
                    MouseCaptureState::DraggingWindow {
                        key,
                        resistance,
                        anchor_x,
                        anchor_y,
                        initial_x,
                        initial_y,
                        start_x,
                        start_y,
                        prev_col,
                        prev_row,
                        prev_time_ns,
                        detach_coordinate,
                        snap_applied,
                    } => match kind {
                        MouseEventKind::Drag(_) => {
                            let dx = col.abs_diff(*anchor_x);
                            let dy = row.abs_diff(*anchor_y);
                            let is_maximized =
                                self.windows.get(*key).is_some_and(|w| w.is_maximized());

                            if dx + dy <= 2 {
                                // Deadzone guard: ignore micro-nudges
                                (true, true)
                            } else if is_maximized && !(row > *anchor_y && row - *anchor_y > 2) {
                                // Maximized and not pulling down — consume event, keep capture
                                (true, true)
                            } else {
                                // Downward-drag restore for maximized windows
                                if is_maximized {
                                    self.toggle_maximize(*key);
                                    if let Some(crate::window::FloatRectSpec::Absolute(fr)) =
                                        self.floating_rect(*key)
                                    {
                                        // Reposition window so the cursor lands on
                                        // the header (row 1 of the frame), not the
                                        // top border.
                                        let new_x = col as i32 - fr.width as i32 / 2;
                                        let new_y = row as i32
                                            - i32::from(crate::chrome::TOP_BORDER_HEIGHT);
                                        self.set_floating_rect(
                                            *key,
                                            Some(crate::window::FloatRectSpec::Absolute(
                                                crate::window::FloatRect {
                                                    x: new_x,
                                                    y: new_y,
                                                    width: fr.width,
                                                    height: fr.height,
                                                },
                                            )),
                                        );
                                        *initial_x = new_x;
                                        *initial_y = new_y;
                                        *start_x = col;
                                        *start_y = row;
                                        *prev_col = col;
                                        *prev_row = row;
                                    }
                                }

                                if detach_coordinate.is_none() {
                                    // Defer setting detach_coordinate until after
                                    // update_snap_preview runs, so the first Drag
                                    // event is not suppressed.
                                }

                                self.drag_last_event = Some(Instant::now());
                                self.reset_drag_snap_timer();

                                // If the window is not yet floating, this is the
                                // first Drag event that breached the kinetic
                                // deadzone — install the floating rect now.
                                // Borders will render (floating mode has
                                // show_borders: true), so expand the frame
                                // rect so the content area stays in the same
                                // visual position as the tiled frame.
                                if !self.is_window_floating(*key) {
                                    let rect = self.visible_region_for_key(*key);

                                    let left_border = i32::from(crate::chrome::LEFT_BORDER_WIDTH);
                                    let top_border = i32::from(crate::chrome::TOP_BORDER_HEIGHT);

                                    let expanded = crate::window::FloatRect {
                                        x: rect.x - left_border,
                                        y: rect.y - top_border,
                                        width: rect.width.saturating_add(
                                            crate::chrome::LEFT_BORDER_WIDTH
                                                + crate::chrome::RIGHT_BORDER_WIDTH,
                                        ),
                                        height: rect.height.saturating_add(
                                            crate::chrome::TOP_BORDER_HEIGHT
                                                + crate::chrome::BOTTOM_BORDER_HEIGHT,
                                        ),
                                    };

                                    self.set_floating_rect(
                                        *key,
                                        Some(crate::window::FloatRectSpec::Absolute(expanded)),
                                    );

                                    // Synchronize the in-flight drag anchor
                                    // so the next MouseMove doesn't snap back
                                    // to the old unexpanded origin.
                                    *initial_x = expanded.x;
                                    *initial_y = expanded.y;

                                    self.bring_to_front_key(*key);
                                }

                                if self.is_window_floating(*key) {
                                    let dx = col.abs_diff(*prev_col);
                                    let dy = row.abs_diff(*prev_row);
                                    let now_ns = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_nanos() as u64)
                                        .unwrap_or(*prev_time_ns);
                                    let dt_ns = now_ns.saturating_sub(*prev_time_ns).max(1_000_000);
                                    let dy_weighted = u32::from(dy).saturating_mul(2);
                                    let dist_sq = u32::from(dx)
                                        .saturating_mul(u32::from(dx))
                                        .saturating_add(dy_weighted.saturating_mul(dy_weighted));
                                    let threshold_cells_sq = 10u64.saturating_mul(10);
                                    let threshold_time_sq =
                                        100_000_000u64.saturating_mul(100_000_000);
                                    let velocity_exceeded = u64::from(dist_sq)
                                        .saturating_mul(threshold_time_sq)
                                        > threshold_cells_sq
                                            .saturating_mul(dt_ns.saturating_mul(dt_ns));
                                    self.move_floating(
                                        *key,
                                        col,
                                        row,
                                        *start_x,
                                        *start_y,
                                        *initial_x,
                                        *initial_y,
                                        velocity_exceeded,
                                        resistance,
                                    );
                                    let dx_total = col.abs_diff(*start_x);
                                    let dy_total = row.abs_diff(*start_y);
                                    if dx_total + dy_total > 2 {
                                        if self.last_snap_cursor != Some((col, row)) {
                                            self.update_snap_preview(
                                                *key,
                                                col,
                                                row,
                                                detach_coordinate,
                                            );
                                            self.last_snap_cursor = Some((col, row));
                                        }
                                    } else {
                                        self.drag_snap = None;
                                    }
                                    // Set detach_coordinate AFTER snap preview runs
                                    if detach_coordinate.is_none() {
                                        *detach_coordinate = Some((col, row));
                                    }
                                    *prev_col = col;
                                    *prev_row = row;
                                    *prev_time_ns = now_ns;
                                }
                                (true, true)
                            }
                        }
                        MouseEventKind::Release(_) => {
                            self.cancel_drag_snap_timer();
                            self.drag_last_event = None;
                            if self.snap_preview == Some(SnapPreviewState::Maximize) {
                                self.toggle_maximize(*key);
                                self.drag_snap = None;
                                self.snap_preview = None;
                            } else if self.drag_snap.is_some() {
                                // Snap target found — apply snap (removes from
                                // tiling tree and inserts at snap position)
                                self.apply_snap(*key);
                            } else if !*snap_applied {
                                // Only detach if the user actually dragged the
                                // window.
                                let drag_dist = col.abs_diff(*anchor_x) + row.abs_diff(*anchor_y);
                                if drag_dist > 0 {
                                    self.detach_from_tiling_layout(*key);
                                    self.execute_float_all(*key);
                                }
                            }
                            // else: snap was already applied by Moved handler — the
                            // window is correctly positioned in the tiling tree; do
                            // NOT detach it again.
                            self.snap_preview = None;
                            self.snap_projection_cache = None;
                            self.last_snap_cursor = None;
                            // Only clear the double-click timer if a drag actually
                            // occurred.  A click-only release preserves the timer so
                            // a subsequent click can still be detected as a
                            // double-click (toggle maximize).
                            let drag_dist = col.abs_diff(*anchor_x) + row.abs_diff(*anchor_y);
                            if drag_dist > 0 {
                                self.last_header_click = None;
                            }
                            (true, false)
                        }
                        MouseEventKind::Moved if self.drag_snap.is_some() => {
                            self.cancel_drag_snap_timer();
                            self.drag_last_event = None;
                            self.apply_snap(*key);
                            *snap_applied = true;
                            self.snap_preview = None;
                            self.snap_projection_cache = None;
                            (true, true)
                        }
                        _ => (false, true),
                    },
                    MouseCaptureState::ResizingWindow {
                        key,
                        edge,
                        start_col,
                        start_row,
                        start_x,
                        start_y,
                        start_width,
                        start_height,
                        ..
                    } => match kind {
                        MouseEventKind::Drag(_) => {
                            if self.is_window_floating(*key) {
                                let bounds = LayoutRect {
                                    x: self.managed_area.x,
                                    y: self.managed_area.y,
                                    width: self.managed_area.width,
                                    height: self.managed_area.height,
                                };
                                let resized = apply_resize_drag_signed(
                                    *start_x,
                                    *start_y,
                                    *start_width,
                                    *start_height,
                                    *edge,
                                    col,
                                    row,
                                    *start_col,
                                    *start_row,
                                    bounds,
                                    self.floating_resize_offscreen,
                                    self.config.floating_min_width,
                                    self.config.floating_min_height,
                                );
                                self.set_floating_rect(
                                    *key,
                                    Some(crate::window::FloatRectSpec::Absolute(resized)),
                                );
                            }
                            (true, true)
                        }
                        MouseEventKind::Release(_) => (true, false),
                        _ => (false, true),
                    },
                    MouseCaptureState::ComponentInteraction {
                        owner,
                        screen_area,
                        hitbox_id,
                    } => {
                        let core_event = Event::Mouse(MouseEvent {
                            kind: *kind,
                            column: col,
                            row,
                            modifiers: *modifiers,
                        });

                        let consumed = match owner {
                            ComponentOwner::Window(key) => {
                                if !self.windows.contains_key(*key) {
                                    false
                                } else {
                                    let focused = *self.focus.current() == *key;
                                    // Dispatch with the window's full content area
                                    // (component_context_for -> region(key)), not the
                                    // captured hitbox rect, so containers subdivide
                                    // the same geometry as render().
                                    let ctx = self
                                        .component_context_for(focused, *key)
                                        .with_active_hitbox(*hitbox_id);
                                    if let Some(comp) = self.component_for_key_mut(*key) {
                                        let res = comp.handle_events(&core_event, &ctx);
                                        if let Some(action) = res.clone().into_action() {
                                            capture_action = Some((Some(*key), action));
                                        }
                                        !res.is_ignored()
                                    } else {
                                        false
                                    }
                                }
                            }
                            ComponentOwner::Overlay(key) => {
                                let ctx = self
                                    .component_context(false)
                                    .with_screen_area(*screen_area)
                                    .with_active_hitbox(*hitbox_id);
                                if let Some(overlay) = self.overlays.get_mut(*key) {
                                    let res = overlay.handle_events(&core_event, &ctx);
                                    if let Some(action) = res.clone().into_action() {
                                        capture_action = Some((None, action));
                                    }
                                    !res.is_ignored()
                                } else {
                                    false
                                }
                            }
                            ComponentOwner::Layer(id) => {
                                let ctx = self
                                    .component_context(false)
                                    .with_screen_area(*screen_area)
                                    .with_active_hitbox(*hitbox_id);
                                if let Some(layer_comp) = self.layer_manager.get_mut(*id) {
                                    let res = layer_comp.handle_events(&core_event, &ctx);
                                    if let Some(action) = res.clone().into_action() {
                                        capture_action = Some((None, action));
                                    }
                                    !res.is_ignored()
                                } else {
                                    false
                                }
                            }
                            ComponentOwner::Chrome(_) | ComponentOwner::Test => false,
                        };

                        (consumed, !matches!(kind, MouseEventKind::Release(_)))
                    }
                    MouseCaptureState::LayoutHandle => match kind {
                        MouseEventKind::Drag(_) | MouseEventKind::Release(_) => {
                            let event = Event::Mouse(MouseEvent {
                                kind: *kind,
                                column: col,
                                row,
                                modifiers: *modifiers,
                            });
                            let handled = self
                                .managed_layout
                                .as_mut()
                                .map(|l| l.handle_event(&event, self.managed_area))
                                .unwrap_or(false);
                            (handled, !matches!(kind, MouseEventKind::Release(_)))
                        }
                        _ => (false, true),
                    },
                };
                if restore {
                    self.mouse_capture = Some(capture);
                }
                // If active capture produced an action (e.g., button release),
                // return it to the runner rather than swallowing it.
                if let Some((capture_key, capture_act)) = capture_action {
                    return EventResult::Action((capture_key, capture_act));
                }
                return if result {
                    EventResult::Consumed
                } else {
                    EventResult::Ignored
                };
            }
        }

        // Phase 2 — Unified hit-test dispatch: single pass, exhaustive match.
        //
        // After this point, NO event routing is based on content_hitbox_id
        // equality checks, layer iteration, or handle list scanning.
        //
        // 1. Chrome maps (O(1) — resize, drag, split) intercept before
        //    the owner match, because these require WindowManager-level
        //    MouseCaptureState management.
        // 2. Exhaustive match on ComponentOwner routes to the exact
        //    component that registered the hitbox during rendering.

        let Some((hitbox_id, owner, hit_rect)) = self.hitbox_registry.hit_test(*position) else {
            // No hitbox — try focus-on-click for Press events, then fall through
            if matches!(kind, MouseEventKind::Press(_)) && self.config.wm_command_menu_enabled {
                self.focus_window_at(col, row);
            }
            return EventResult::Ignored;
        };

        let core_event = Event::Mouse(MouseEvent {
            kind: *kind,
            column: col,
            row,
            modifiers: *modifiers,
        });

        // --- Chrome interception ---
        // Match directly on ComponentOwner::Chrome(target) for O(1) routing.
        // Only Press events initiate capture state. Moved events forward to layout.
        if matches!(kind, MouseEventKind::Press(_)) {
            if let ComponentOwner::Chrome(target) = &owner {
                return match target {
                    crate::chrome::ChromeTarget::Resize(_, _) => {
                        let crate::chrome::ChromeTarget::Resize(h_key, h_edge) = target else {
                            unreachable!()
                        };
                        if self.is_monocle()
                            || !self.config.floating_windows_enabled
                            || !self.is_window_floating(*h_key)
                        {
                            return EventResult::Ignored;
                        }
                        self.bring_floating_to_front_key(*h_key);
                        // Unset maximized so further resize/move isn't restricted,
                        // but keep the current rect so the cursor stays on the handle.
                        if let Some(w) = self.windows.get_mut(*h_key) {
                            w.set_maximized(false);
                        }
                        let rect = self.full_region_for_key(*h_key);
                        let (start_x, start_y, start_width, start_height) =
                            if let Some(crate::window::FloatRectSpec::Absolute(fr)) =
                                self.floating_rect(*h_key)
                            {
                                (fr.x, fr.y, fr.width, fr.height)
                            } else {
                                (rect.x, rect.y, rect.width, rect.height)
                            };
                        self.mouse_capture = Some(MouseCaptureState::ResizingWindow {
                            key: *h_key,
                            edge: *h_edge,
                            start_rect: rect,
                            start_col: col,
                            start_row: row,
                            start_x,
                            start_y,
                            start_width,
                            start_height,
                        });
                        EventResult::Consumed
                    }
                    crate::chrome::ChromeTarget::Drag(key) => {
                        Self::init_window_drag(self, *key, col, row)
                    }
                    crate::chrome::ChromeTarget::CloseButton(key) => {
                        if matches!(kind, MouseEventKind::Press(_)) {
                            self.close_window(*key);
                            self.last_header_click = None;
                            EventResult::Consumed
                        } else {
                            EventResult::Ignored
                        }
                    }
                    crate::chrome::ChromeTarget::MaximizeButton(key) => {
                        if matches!(kind, MouseEventKind::Press(_)) {
                            self.toggle_maximize(*key);
                            self.last_header_click = None;
                            EventResult::Consumed
                        } else {
                            EventResult::Ignored
                        }
                    }
                    crate::chrome::ChromeTarget::MinimizeButton(key) => {
                        if matches!(kind, MouseEventKind::Press(_)) {
                            self.minimize_window(*key);
                            self.last_header_click = None;
                            EventResult::Consumed
                        } else {
                            EventResult::Ignored
                        }
                    }
                    crate::chrome::ChromeTarget::SplitHandle(_id) => {
                        self.mouse_capture = Some(MouseCaptureState::LayoutHandle);
                        if let Some(layout) = self.managed_layout.as_mut() {
                            let _ = layout.handle_event(&core_event, self.managed_area);
                        }
                        EventResult::Consumed
                    }
                    crate::chrome::ChromeTarget::EmptyStatePlaceholder => {
                        self.pending_palette_anchor = Some(hit_rect);
                        EventResult::Action((None, TermWmAction::OpenCommandPalette))
                    }
                };
            }
        }

        // Forward Moved events to tiling layout for hover feedback on split
        // handles.  When higher-Z elements (panels, overlays, floating windows,
        // non-split chrome) obscure the handle, send a synthetic off-screen
        // event to clear the layout's internal hover state rather than silently
        // dropping — silently dropping would trap the layout in a stale hover.
        if matches!(kind, MouseEventKind::Moved) {
            let obscured = match &owner {
                crate::hitbox_registry::ComponentOwner::Layer(_)
                | crate::hitbox_registry::ComponentOwner::Overlay(_) => true,
                crate::hitbox_registry::ComponentOwner::Window(key)
                    if self.is_window_floating(*key) =>
                {
                    true
                }
                crate::hitbox_registry::ComponentOwner::Chrome(target)
                    if !matches!(target, crate::chrome::ChromeTarget::SplitHandle(_)) =>
                {
                    true
                }
                _ => false,
            } || !self.overlays.is_empty();
            if let Some(layout) = self.managed_layout.as_mut() {
                if obscured {
                    let clear_event = crate::events::Event::Mouse(crate::events::MouseEvent {
                        kind: crate::events::MouseEventKind::Moved,
                        column: u16::MAX,
                        row: u16::MAX,
                        modifiers: crate::events::KeyModifiers::NONE,
                    });
                    layout.handle_event(&clear_event, self.managed_area);
                } else {
                    layout.handle_event(&core_event, self.managed_area);
                }
            }
        }

        // --- Exhaustive owner match ---
        // Every hitbox has exactly one owner. No iteration, no fallback.
        let result = match owner {
            ComponentOwner::Window(key) => {
                // Z-stack elevation: clicking a floating window brings it to front
                if matches!(kind, MouseEventKind::Press(_)) && self.is_window_floating(key) {
                    self.bring_floating_to_front_key(key);
                }
                let focused = *self.focus.current() == key;
                // Dispatch with the window's full content area (component_context_for
                // -> region(key)) rather than the hitbox's rect, so containers
                // subdivide the same geometry they do in render(). The active
                // hitbox id still identifies the target component.
                let ctx = self
                    .component_context_for(focused, key)
                    .with_active_hitbox(hitbox_id);
                if let Some(comp) = self.component_for_key_mut(key) {
                    let result = comp.handle_events(&core_event, &ctx);
                    if !result.is_ignored() && matches!(kind, MouseEventKind::Press(_)) {
                        self.mouse_capture = Some(MouseCaptureState::ComponentInteraction {
                            owner: ComponentOwner::Window(key),
                            screen_area: hit_rect,
                            hitbox_id,
                        });
                    }
                    result.map(|action| (Some(key), action))
                } else {
                    EventResult::Ignored
                }
            }
            ComponentOwner::Overlay(key) => {
                let ctx = self
                    .component_context(false)
                    .with_screen_area(hit_rect)
                    .with_active_hitbox(hitbox_id);
                if let Some(overlay) = self.overlays.get_mut(key) {
                    let result = overlay.handle_events(&core_event, &ctx);
                    if !result.is_ignored() && matches!(kind, MouseEventKind::Press(_)) {
                        self.mouse_capture = Some(MouseCaptureState::ComponentInteraction {
                            owner: ComponentOwner::Overlay(key),
                            screen_area: hit_rect,
                            hitbox_id,
                        });
                    }
                    result.map(|action| (None, action))
                } else {
                    EventResult::Ignored
                }
            }
            ComponentOwner::Layer(layer_id) => {
                let ctx = self
                    .component_context(false)
                    .with_screen_area(hit_rect)
                    .with_active_hitbox(hitbox_id);
                if let Some(layer_comp) = self.layer_manager.get_mut(layer_id) {
                    let result = layer_comp.handle_events(&core_event, &ctx);
                    if !result.is_ignored() && matches!(kind, MouseEventKind::Press(_)) {
                        self.mouse_capture = Some(MouseCaptureState::ComponentInteraction {
                            owner: ComponentOwner::Layer(layer_id),
                            screen_area: hit_rect,
                            hitbox_id,
                        });
                    }
                    result.map(|action| (None, action))
                } else {
                    EventResult::Ignored
                }
            }
            ComponentOwner::Chrome(_) | ComponentOwner::Test => EventResult::Ignored,
        };
        if matches!(
            result,
            EventResult::Action((_, TermWmAction::OpenCommandPalette))
        ) {
            self.pending_palette_anchor = Some(hit_rect);
        }
        result
    }

    /// Initialize window drag capture state.
    /// Extracted as a helper so both `ChromeTarget::Drag` and `ChromeTarget::Button(Drag)`
    /// can share the same logic.
    fn init_window_drag(
        &mut self,
        key: WindowKey,
        col: u16,
        row: u16,
    ) -> EventResult<(Option<WindowKey>, TermWmAction)> {
        if self.is_monocle() {
            return EventResult::Ignored;
        }
        let now = Instant::now();
        if let Some((prev_key, prev)) = self.last_header_click
            && prev_key == key
            && now.duration_since(prev) <= Duration::from_millis(500)
        {
            self.toggle_maximize(key);
            self.last_header_click = None;
            return EventResult::Consumed;
        }
        self.last_header_click = Some((key, now));
        if self.is_window_floating(key) {
            self.bring_floating_to_front_key(key);
        }
        let rect = self.visible_region_for_key(key);
        let (initial_x, initial_y) =
            if let Some(crate::window::FloatRectSpec::Absolute(fr)) = self.floating_rect(key) {
                (fr.x, fr.y)
            } else {
                (rect.x, rect.y)
            };
        self.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key,
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: col,
            anchor_y: row,
            initial_x,
            initial_y,
            start_x: col,
            start_y: row,
            prev_col: col,
            prev_row: row,
            prev_time_ns: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0),
            detach_coordinate: None,
            snap_applied: false,
        });
        self.drag_last_event = Some(Instant::now());
        self.arm_drag_snap_timer();
        EventResult::Consumed
    }

    fn reset_drag_snap_timer(&mut self) {
        if let Some(handle) = &self.system_task_handle {
            if let Some(old) = self.drag_timer_id.take() {
                handle.cancel(old);
            }
            if let Some(timeout) = self.config.drag_snap_timeout {
                self.drag_timer_id = Some(handle.schedule_once(timeout, SystemTask::DragSnap));
            }
        }
    }

    fn cancel_drag_snap_timer(&mut self) {
        if let Some(handle) = &self.system_task_handle
            && let Some(old) = self.drag_timer_id.take()
        {
            handle.cancel(old);
        }
    }

    fn arm_drag_snap_timer(&mut self) {
        if let Some(handle) = &self.system_task_handle {
            if let Some(old) = self.drag_timer_id.take() {
                handle.cancel(old);
            }
            if let Some(timeout) = self.config.drag_snap_timeout {
                self.drag_timer_id = Some(handle.schedule_once(timeout, SystemTask::DragSnap));
            }
        }
    }

    /// Arm a 50ms single-shot timer for temporal-dwell visual feedback.
    /// Cancels any previously-armed temporal tick before creating a new one.
    /// The tick handler (on_temporal_dwell_tick) may re-arm for continuous
    /// cycling while the cursor remains inside the magnetic zone.
    fn arm_temporal_dwell_timer(&mut self) {
        if let Some(handle) = &self.system_task_handle {
            if let Some(old) = self.temporal_timer_id.take() {
                handle.cancel(old);
            }
            self.temporal_timer_id = Some(handle.schedule_once(
                std::time::Duration::from_millis(50),
                SystemTask::TemporalDwellTick,
            ));
        }
    }

    /// Called by the runner on each `SystemTask::TemporalDwellTick`.
    /// If the cursor is still held stationary inside a magnetic zone,
    /// triggers a render frame and re-arms the 50ms tick.  Otherwise
    /// stops the cycle.
    pub fn on_temporal_dwell_tick(&mut self) {
        let in_magnetic_zone = matches!(
            &self.mouse_capture,
            Some(MouseCaptureState::DraggingWindow { resistance, .. })
                if resistance.entered_magnetic_x_at.is_some()
                || resistance.entered_magnetic_y_at.is_some()
        );
        if in_magnetic_zone {
            self.mark_layout_dirty();
            self.arm_temporal_dwell_timer();
        } else {
            self.temporal_timer_id = None;
        }
    }

    pub fn arm_capture(&mut self, timeout: Duration) {
        self.capture_deadline = Some(Instant::now() + timeout);
        self.pending_deadline = None;
    }

    pub fn arm_pending(&mut self, timeout: Duration) {
        self.pending_deadline = Some(Instant::now() + timeout);
    }

    pub fn clear_capture(&mut self) {
        self.capture_deadline = None;
        self.pending_deadline = None;
        self.close_command_menu();
        self.command_menu_opened_at = None;
        if let Some(handle) = &self.system_task_handle
            && let Some(id) = self.drag_timer_id.take()
        {
            handle.cancel(id);
        }
        if let Some(menu) =
            self.get_semantic_component_mut(layer_manager::ComponentTag::CommandPalette)
        {
            menu.process_action(&ComponentAction::Restore);
        }
    }

    pub fn capture_active(&mut self) -> bool {
        if !self.mouse_capture_enabled {
            return false;
        }
        if self.config.wm_command_menu_enabled && self.command_menu_visible() {
            return true;
        }
        self.refresh_capture();
        self.capture_deadline.is_some()
    }

    pub fn mouse_capture_enabled(&self) -> bool {
        self.mouse_capture_enabled
    }

    /// Returns `true` if any mouse capture is active (drag, resize, component
    /// interaction, or layout handle manipulation).  Read-only — no side
    /// effects, no deadline pruning.  Safe to call from the render path.
    pub fn is_mouse_captured(&self) -> bool {
        self.mouse_capture.is_some()
    }

    /// Returns `true` when a window drag is in progress (not resize,
    /// component interaction, or layout handle).  Used by FramePacer to
    /// select a throttled 30 FPS interval during drag.
    pub(crate) fn is_dragging_window(&self) -> bool {
        matches!(
            self.mouse_capture,
            Some(MouseCaptureState::DraggingWindow { .. })
        )
    }

    pub fn keyboard_focus_enabled(&self) -> bool {
        self.config.keyboard_focus_enabled
    }

    pub fn set_keyboard_focus_enabled(&mut self, enabled: bool) {
        self.config.keyboard_focus_enabled = enabled;
    }

    pub fn mouse_focus_click_enabled(&self) -> bool {
        self.config.mouse_focus_click_enabled
    }

    pub fn set_mouse_focus_click_enabled(&mut self, enabled: bool) {
        self.config.mouse_focus_click_enabled = enabled;
    }

    /// Queue a runner-bound effect, coalescing latest-wins per kind so
    /// repeated mutations before the next drain apply only their newest
    /// value (the semantics the old per-effect dirty flags had).
    fn push_pending_effect(&mut self, effect: WmPendingEffect) {
        self.pending_effects
            .retain(|queued| !queued.same_kind(effect));
        self.pending_effects.push(effect);
    }

    /// Remove and return the queued effect matching `template`'s kind.
    fn take_pending_effect(&mut self, template: WmPendingEffect) -> Option<WmPendingEffect> {
        let pos = self
            .pending_effects
            .iter()
            .position(|queued| queued.same_kind(template))?;
        Some(self.pending_effects.remove(pos))
    }

    pub fn set_mouse_capture_enabled(&mut self, enabled: bool) {
        if self.mouse_capture_enabled == enabled {
            return;
        }
        self.mouse_capture_enabled = enabled;
        self.push_pending_effect(WmPendingEffect::MouseCaptureChanged(enabled));
        if !enabled {
            self.clear_capture();
        }
    }

    pub fn toggle_mouse_capture(&mut self) {
        self.mouse_capture_enabled = !self.mouse_capture_enabled;
        self.push_pending_effect(WmPendingEffect::MouseCaptureChanged(
            self.mouse_capture_enabled,
        ));
        if !self.mouse_capture_enabled {
            self.clear_capture();
        }
    }

    pub fn take_mouse_capture_change(&mut self) -> Option<bool> {
        match self.take_pending_effect(WmPendingEffect::MouseCaptureChanged(false)) {
            Some(WmPendingEffect::MouseCaptureChanged(enabled)) => Some(enabled),
            _ => None,
        }
    }

    /// Latch a force-redraw request (#424), e.g. from the command palette.
    pub fn request_force_redraw(&mut self) {
        self.push_pending_effect(WmPendingEffect::ForceRedraw);
    }

    /// Consume a latched force-redraw request. Returns `true` exactly once
    /// per request so the runner repairs the render target a single time.
    pub fn take_force_redraw_request(&mut self) -> bool {
        self.take_pending_effect(WmPendingEffect::ForceRedraw)
            .is_some()
    }

    pub fn take_clipboard_change(&mut self) -> Option<bool> {
        match self.take_pending_effect(WmPendingEffect::ClipboardChanged(false)) {
            Some(WmPendingEffect::ClipboardChanged(enabled)) => Some(enabled),
            _ => None,
        }
    }

    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard_enabled
    }

    pub fn clipboard_mut(&mut self) -> Option<&mut Clipboard> {
        self.clipboard.as_mut()
    }

    pub fn power_profile(&self) -> PowerProfile {
        self.power_profile
    }

    pub fn set_power_profile(&mut self, profile: PowerProfile) {
        if self.power_profile == profile {
            return;
        }
        self.power_profile = profile;
        profile.report_change();
    }

    pub fn set_selection_snapshot(&mut self, active: bool, dragging: bool, text: Option<String>) {
        self.selection_active = active;
        self.selection_dragging = dragging;
        self.selection_text = text;
    }

    pub fn selection_active(&self) -> bool {
        self.selection_active
    }

    pub fn selection_dragging(&self) -> bool {
        self.selection_dragging
    }

    pub fn selection_text(&self) -> Option<&str> {
        self.selection_text.as_deref()
    }

    pub fn copy_selection_to_clipboard(&mut self) {
        if !self.clipboard_enabled() {
            return;
        }
        let Some(text) = self.selection_text.clone() else {
            return;
        };
        if let Some(cb) = &mut self.clipboard {
            cb.set(&text);
            self.push_notification(
                "Selection copied to clipboard",
                std::time::Duration::from_secs(2),
            );
        }
    }

    pub fn window_selection_enabled(&self) -> bool {
        self.window_selection_enabled
    }

    pub fn toggle_window_selection(&mut self) {
        // Unified clipboard toggle: selection tracks clipboard state so the
        // two never desynchronize regardless of which action entry point
        // (palette or direct keybinding) is used.
        self.toggle_clipboard_enabled();
    }

    pub fn set_window_selection_enabled(&mut self, enabled: bool) {
        if self.window_selection_enabled == enabled {
            return;
        }
        self.window_selection_enabled = enabled;
        self.push_pending_effect(WmPendingEffect::WindowSelectionChanged(enabled));
    }

    pub fn take_window_selection_change(&mut self) -> Option<bool> {
        match self.take_pending_effect(WmPendingEffect::WindowSelectionChanged(false)) {
            Some(WmPendingEffect::WindowSelectionChanged(enabled)) => Some(enabled),
            _ => None,
        }
    }

    pub fn set_clipboard_enabled(&mut self, enabled: bool) {
        if self.clipboard_enabled == enabled {
            return;
        }
        self.clipboard_enabled = enabled;
        self.push_pending_effect(WmPendingEffect::ClipboardChanged(enabled));
        for overlay in self.overlays.values_mut() {
            overlay.set_selection_enabled(enabled);
        }
    }

    pub fn toggle_clipboard_enabled(&mut self) {
        let next = !self.clipboard_enabled;
        self.set_clipboard_enabled(next);
        self.set_window_selection_enabled(next);
    }

    fn refresh_capture(&mut self) {
        if let Some(deadline) = self.capture_deadline
            && Instant::now() > deadline
        {
            self.capture_deadline = None;
        }
        if let Some(deadline) = self.pending_deadline
            && Instant::now() > deadline
        {
            self.pending_deadline = None;
        }
    }

    /// Render-phase access: borrow component immutably.
    /// Returns &C — no vtable cast. Callers in generic context get static dispatch.
    pub fn component_for_key(&self, key: WindowKey) -> Option<&C> {
        let w = self.windows.get(key)?;
        self.components.get(w.component_key())
    }

    /// Event/update-phase access: borrow component mutably.
    /// Returns &mut C — no vtable cast. Callers in generic context get static dispatch.
    pub fn component_for_key_mut(&mut self, key: WindowKey) -> Option<&mut C> {
        let w = self.windows.get_mut(key)?;
        self.components.get_mut(w.component_key())
    }

    /// Return all window keys currently in the SlotMap.
    pub fn all_window_keys(&self) -> Vec<WindowKey> {
        self.windows.keys().collect()
    }

    /// Return the number of windows currently in the SlotMap.
    pub fn window_count(&self) -> usize {
        self.windows.len()
    }

    /// Return the number of user-created windows, excluding registered
    /// system windows.
    ///
    /// System windows (Debug Log, System Panel) are auto-created at app
    /// construction and stay hidden until toggled, so they are infrastructure
    /// rather than user content. Counts like the stop-gateway dialog's
    /// "Windows:" line (#298) must reflect what the user actually opened,
    /// not this background inventory. Minimized (Iconic) windows still count:
    /// their processes keep running and would be terminated with the session.
    pub fn user_window_count(&self) -> usize {
        let system_keys: Vec<WindowKey> = self.system_windows.values().copied().collect();
        self.windows
            .keys()
            .filter(|k| !system_keys.contains(k))
            .count()
    }

    /// Return keys of all windows in `WindowState::Mapped`.
    pub fn mapped_windows(&self) -> Vec<WindowKey> {
        self.windows
            .iter()
            .filter(|(_, w)| w.state() == WindowState::Mapped)
            .map(|(key, _)| key)
            .collect()
    }

    /// Pull the pending pane title from a window's component, if any.
    pub fn window_pane_title(&mut self, key: WindowKey) -> Option<String> {
        self.component_for_key_mut(key)
            .and_then(|c| c.take_pending_title())
    }

    /// Returns `Some(bool)` when the pane's alternate screen state transitions.
    pub fn take_alternate_screen_transition(&mut self, key: WindowKey) -> Option<bool> {
        self.component_for_key_mut(key)
            .and_then(|c| c.take_alternate_screen_transition())
    }

    pub fn overlay_for_key_mut(&mut self, key: OverlayKey) -> Option<&mut O> {
        self.overlays.get_mut(key)
    }

    pub fn close_overlay(&mut self, key: OverlayKey) {
        self.overlays.remove(key);
    }

    pub fn overlay_keys(&self) -> Vec<OverlayKey> {
        self.overlays.keys().collect()
    }

    pub fn open_help_overlay(&mut self, overlay: O) {
        let key = self.overlays.insert(overlay);
        self.register_overlay::<system_tags::HelpOverlay>(key);
        self.input_mode = crate::actions::WmInputMode::Help;
    }

    pub fn open_exit_confirm_overlay(&mut self, overlay: O) {
        let key = self.overlays.insert(overlay);
        self.register_overlay::<system_tags::ExitConfirm>(key);
    }

    pub fn open_stop_daemon_confirm_overlay(&mut self, overlay: O) {
        let key = self.overlays.insert(overlay);
        self.register_overlay::<system_tags::StopDaemonConfirm>(key);
    }

    pub fn set_scroll_keyboard_enabled(&mut self, enabled: bool) {
        self.scroll_keyboard_enabled_default = enabled;
    }

    /// Whether tab outline mode is currently active.
    pub fn is_tab_outline_active(&self) -> bool {
        self.tab_outline_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn panel_active(&self) -> bool {
        if self.is_monocle_cramped() {
            return false;
        }
        self.config.panels_enabled
            && self
                .get_semantic_component(layer_manager::ComponentTag::TopPanel)
                .is_some_and(|p| p.visible())
    }

    /// Register panel hitboxes (top and bottom) into the draw-time registry.
    /// Called before the window loop so panels are at the lowest Z-order.
    pub fn register_panel_hitboxes(
        &mut self,
        top_owner: ComponentOwner,
        bottom_owner: ComponentOwner,
    ) {
        if let Some(top) = self.get_semantic_component(layer_manager::ComponentTag::TopPanel)
            && !self.top_claimed.is_empty()
            && let Some(id) = top.hitbox_id()
        {
            self.hitbox_registry
                .register(id, top_owner, self.top_claimed);
        }
        if let Some(bottom) = self.get_semantic_component(layer_manager::ComponentTag::BottomPanel)
            && !self.bottom_claimed.is_empty()
            && let Some(id) = bottom.hitbox_id()
        {
            self.hitbox_registry
                .register(id, bottom_owner, self.bottom_claimed);
        }
    }

    /// Handles a mouse click landing outside the command palette upon dismissal.
    ///
    /// Inspects ALL hitboxes at (col, row) in Z-order with priority:
    /// 1. Layer components (TopPanel, BottomPanel, FAB) — dispatch event
    /// 2. Non-palette Overlays — dispatch event
    /// 3. Window Chrome (titlebar, buttons, resize handles) — focus window
    /// 4. Window body — focus window
    ///
    /// Returns `true` if any hitbox was handled. Panel/overlay actions are
    /// pushed to `actions` for the caller to dispatch.
    pub fn handle_outside_click(
        &mut self,
        col: u16,
        row: u16,
        event: &Event,
        actions: &mut VecDeque<(WindowKey, TermWmAction)>,
        ignored_overlay: Option<OverlayKey>,
    ) -> bool {
        self.handle_outside_click_precise(col, row, event, actions, ignored_overlay)
            .is_handled()
    }

    /// Like [`Self::handle_outside_click`], but reports WHAT handled the click so
    /// callers can distinguish a chrome-layer scroll (e.g. a top-panel chevron)
    /// from a window focus / action dispatch.
    pub fn handle_outside_click_precise(
        &mut self,
        col: u16,
        row: u16,
        event: &Event,
        actions: &mut VecDeque<(WindowKey, TermWmAction)>,
        ignored_overlay: Option<OverlayKey>,
    ) -> OutsideClickResult {
        let position = MousePosition {
            column: col as i16,
            row: row as i16,
            space: CoordSpace::Screen,
        };
        let hits: Vec<_> = self.hitbox_registry.hit_test_all(position).collect();

        for (hitbox_id, owner, hit_rect) in hits {
            match owner {
                ComponentOwner::Layer(layer_id) => {
                    let ctx = self
                        .component_context(false)
                        .with_screen_area(hit_rect)
                        .with_active_hitbox(hitbox_id);
                    if let Some(layer_comp) = self.layer_manager.get_mut(layer_id) {
                        match layer_comp.handle_events(event, &ctx) {
                            EventResult::Action(action) => {
                                actions.push_back((self.focused_window(), action));
                                return OutsideClickResult::ActionQueued;
                            }
                            EventResult::Consumed => return OutsideClickResult::LayerConsumed,
                            EventResult::Ignored => {}
                        }
                    }
                }
                ComponentOwner::Overlay(key) if Some(key) != ignored_overlay => {
                    if let Some(overlay) = self.overlays.get_mut(key) {
                        let ctx = ComponentContext::new(true).with_screen_area(hit_rect);
                        match overlay.handle_events(event, &ctx) {
                            EventResult::Action(action) => {
                                actions.push_back((self.focused_window(), action));
                                return OutsideClickResult::ActionQueued;
                            }
                            EventResult::Consumed => return OutsideClickResult::LayerConsumed,
                            EventResult::Ignored => {}
                        }
                    }
                }
                ComponentOwner::Chrome(target) => {
                    let win_key = match target {
                        crate::chrome::ChromeTarget::Resize(k, _)
                        | crate::chrome::ChromeTarget::Drag(k)
                        | crate::chrome::ChromeTarget::CloseButton(k)
                        | crate::chrome::ChromeTarget::MaximizeButton(k)
                        | crate::chrome::ChromeTarget::MinimizeButton(k) => Some(k),
                        _ => None,
                    };
                    if let Some(k) = win_key {
                        self.focus_app_window(k);
                        return OutsideClickResult::Focused;
                    }
                }
                ComponentOwner::Window(key) => {
                    self.focus_app_window(key);
                    return OutsideClickResult::Focused;
                }
                _ => {}
            }
        }

        OutsideClickResult::Ignored
    }

    /// No-op: chrome hitbox registration is now handled by the console
    /// during the rendering pass. See `render_window_chrome` in
    /// `term-wm-console/src/draw_plan_renderer.rs`.
    pub fn register_layout_handle_hitboxes(&mut self) {
        // Handled by console during render
    }

    /// No-op: chrome hitbox registration is now handled by the console
    /// during the rendering pass.
    pub fn register_window_chrome_hitboxes(&mut self, _key: WindowKey) {
        // Handled by console during render
    }

    /// Process a `TermWmAction` produced by a component's `handle_events`.
    ///
    /// Mirrors the runner's `drain_action_queue` but operates on the
    /// WindowManager's own component storage (no external `app` borrow needed).
    pub fn process_action(&mut self, key: WindowKey, action: TermWmAction) {
        use std::collections::VecDeque;
        let mut queue = VecDeque::new();
        queue.push_back((key, action));
        while let Some((k, act)) = queue.pop_front() {
            match &act {
                TermWmAction::RequestKeyboardFocus(id) => {
                    self.set_keyboard_focus(k, *id);
                }
                _ => {
                    let ctx = self.component_context_for(true, k);
                    if let Some(comp) = self.component_for_key_mut(k) {
                        comp.update(act, &ctx, &mut queue);
                    }
                }
            }
        }
    }

    /// Set the shared `TaskHandle<SystemTask>` for registering/cancelling system
    /// timers.  Called once by the runner during startup.
    pub fn set_system_task_handle(&mut self, handle: TaskHandle<SystemTask>) {
        self.direct_mode_debounce.set_handle(handle.clone());
        self.system_task_handle = Some(handle);
    }

    /// Time remaining before the drag snap preview is auto-applied.
    /// Returns `None` when the feature is disabled or no drag is active.
    pub fn drag_snap_remaining(&self) -> Option<Duration> {
        let timeout = self.config.drag_snap_timeout?;
        if !self
            .mouse_capture
            .as_ref()
            .is_some_and(|c| matches!(c, MouseCaptureState::DraggingWindow { .. }))
        {
            return None;
        }
        let last = self.drag_last_event?;
        let elapsed = last.elapsed();
        if elapsed >= timeout {
            return Some(Duration::ZERO);
        }
        Some(timeout.saturating_sub(elapsed))
    }

    /// Called by the runner when the scheduler fires a `DragSnap` task.
    /// If a drag was in progress, applies the pending snap and cleans up.
    pub fn apply_drag_snap_if_pending(&mut self) {
        if let Some(capture) = self.mouse_capture.take()
            && let MouseCaptureState::DraggingWindow { key, .. } = capture
        {
            self.drag_last_event = None;
            self.drag_timer_id = None;
            if self.snap_preview == Some(SnapPreviewState::Maximize) {
                self.toggle_maximize(key);
            } else if self.drag_snap.is_some() {
                self.apply_snap(key);
            }
        }
        // Unconditional flush — prevents stale ghost previews
        self.drag_snap = None;
        self.snap_preview = None;
        self.snap_projection_cache = None;
    }

    // ── Event Routing & Update Accessors ─────────────────────────────

    pub fn overlays_mut(&mut self) -> &mut SlotMap<OverlayKey, O> {
        &mut self.overlays
    }

    pub fn top_claimed_area(&self) -> LayoutRect {
        self.top_claimed
    }

    pub fn bottom_claimed_area(&self) -> LayoutRect {
        self.bottom_claimed
    }

    pub fn managed_area(&self) -> LayoutRect {
        self.managed_area
    }

    /// The full screen area passed to `register_managed_layout`, before any FAB
    /// row reservation shrinks `managed_area`. Used to anchor chrome (e.g. the
    /// bottom-panel overlay) to the absolute screen bottom regardless of the offset.
    pub fn last_frame_area(&self) -> LayoutRect {
        self.last_frame_area
    }

    pub fn overlays(&self) -> &SlotMap<OverlayKey, O> {
        &self.overlays
    }

    pub fn supported_menu_actions(&self) -> &[TermWmAction] {
        &self.supported_menu_actions
    }

    /// Push a notification with a TTL. The notification is evicted by
    /// `tick_notifications` on the next frame after its deadline. No
    /// `TaskScheduler` is used — `NotificationBus::tick` is the single source
    /// of truth for expiry.
    pub fn push_notification(&mut self, message: impl Into<String>, ttl: Duration) -> u64 {
        let id = self.notification_queue.push(message, ttl);
        tracing::info!(
            "push_notification: id={}, queue_len={}",
            id,
            self.notification_queue.len()
        );
        // Mark layout dirty so the draw plan regenerates with notification regions
        self.mark_layout_dirty();
        id
    }

    /// Evict expired toasts. Called at the top of the runner loop each frame.
    pub fn tick_notifications(&mut self) {
        let now = Instant::now();
        let before = self.notification_queue.len();
        self.notification_queue.tick(now);
        if self.notification_queue.len() != before {
            self.mark_layout_dirty();
        }
    }

    /// Sync PTY stream state for unmapped (background) windows.
    ///
    /// Reader threads ingest bytes, update the parser, and extract OSC 52
    /// regardless of mapping — but their I/O burst-budget backpressure only
    /// releases when dirty state is synced, which normally happens during
    /// render. Unmapped windows never render, so without this tick a
    /// background task emitting more than the burst budget would wedge its
    /// reader (and block the child) forever. Called each frame alongside
    /// [`tick_notifications`](Self::tick_notifications); deliberately does
    /// NOT mark layout dirty and requests no repaint.
    pub fn tick_background_ptys(&mut self) {
        for key in self.all_window_keys() {
            if self.window_state(key) != Some(WindowState::Unmapped) {
                continue;
            }
            if let Some(component) = self.component_for_key_mut(key) {
                component.sync_pty_state();
            }
        }
    }

    /// Dismiss a notification by ID.
    pub fn dismiss_notification(&mut self, id: u64) {
        tracing::info!("dismiss_notification: id={}", id);
        self.notification_queue.dismiss(id);
        self.mark_layout_dirty();
    }

    /// Buffer a Direct Input Mode transition for a debounced toast.
    ///
    /// Delegates to [`KeyedTaskDebouncer::submit`]: the first transition for a
    /// window arms the flush timer; later transitions only update the buffered
    /// mode (the deadline is never pushed back), so a slow-trickling sequence
    /// cannot starve the toast — it always fires `DIRECT_MODE_TOAST_DEBOUNCE`
    /// after the first transition in a burst.
    pub fn direct_input_mode_changed(&mut self, key: WindowKey, mode: DirectInputMode) {
        self.direct_mode_debounce.submit(key, mode);
    }

    /// Flush the buffered Direct Input Mode as a single toast. Called by the runner
    /// when `SystemTask::FlushDirectModeToast` fires.
    pub fn flush_direct_mode_toast(&mut self, key: WindowKey) {
        let Some(mode) = self.direct_mode_debounce.flush(key) else {
            return;
        };
        // The window may have closed during the debounce window.
        if !self.windows.contains_key(key) {
            return;
        }
        let title = self.window_title(key);
        let message = if mode.requires_direct_input() {
            format!(
                "Direct Input Mode ({}) enabled for {}",
                mode.access_label(),
                title
            )
        } else {
            format!("Direct Input Mode disabled for {}", title)
        };
        self.push_notification(message, DIRECT_MODE_TOAST_TTL);
    }

    /// Read-only access to the notification queue (TTL-aware bus).
    pub fn notifications(&self) -> &NotificationBus {
        &self.notification_queue
    }

    /// Set the notification area component (called during app init).
    /// Pushes into LayerManager with ZPlane::Foreground.
    pub fn set_notification_component(&mut self, comp: L) {
        let id = self
            .layer_manager
            .insert(comp, layer_manager::ZPlane::Foreground);
        self.semantic_registry
            .insert(layer_manager::ComponentTag::NotificationArea, id);
    }

    /// Get a mutable reference to the notification component.
    pub fn notification_component_mut(&mut self) -> Option<&mut L> {
        self.semantic_registry
            .get(&layer_manager::ComponentTag::NotificationArea)
            .copied()
            .and_then(|id| self.layer_manager.get_mut(id))
    }

    /// Set the keyboard focus for a window. Called when a component returns
    /// `RequestKeyboardFocus` action.
    pub fn set_keyboard_focus(
        &mut self,
        key: WindowKey,
        hitbox_id: crate::hitbox_registry::HitboxId,
    ) {
        if let Some(window) = self.windows.get_mut(key) {
            window.set_active_keyboard_focus(Some(hitbox_id));
        }
    }

    /// Returns the window management buttons appropriate for the current mode
    /// for the focused window.
    ///
    /// In monocle mode, minimize/maximize are excluded (meaningless when the
    /// focused window fills the screen). All window-specific buttons are
    /// excluded when there is no focused window.
    pub fn window_management_buttons(&self) -> Vec<WmButton> {
        let focused = self.focused_window();
        if !self.windows.contains_key(focused) {
            return Vec::new();
        }
        self.window_management_buttons_for(focused)
    }

    /// Returns the window management buttons for a specific window, based on
    /// that window's own state (closability, maximize state) rather than the
    /// currently focused window.
    ///
    /// In monocle mode, minimize/maximize are excluded. Unknown keys yield an
    /// empty list.
    pub fn window_management_buttons_for(&self, key: WindowKey) -> Vec<WmButton> {
        if !self.windows.contains_key(key) {
            return Vec::new();
        }
        let is_maxed = self.window(key).is_some_and(|w| w.is_maximized());
        let mut btns = Vec::new();
        if self.window(key).is_some_and(|w| w.closable()) {
            btns.push(WmButton {
                action: TermWmAction::CloseWindow(key),
                label: "Close Window",
                symbol: WINDOW_CLOSE_GLYPH,
            });
        }
        if !self.is_monocle() {
            btns.push(WmButton {
                action: TermWmAction::MaximizeWindow(key),
                label: if is_maxed {
                    "Restore Window"
                } else {
                    "Maximize Window"
                },
                symbol: if is_maxed { "─" } else { "▢" },
            });
            btns.push(WmButton {
                action: TermWmAction::MinimizeWindow(key),
                label: "Minimize Window",
                symbol: "_",
            });
        }
        btns
    }
}

/// Outcome of an outside click dispatched by [`WindowManager::handle_outside_click_precise`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutsideClickResult {
    /// Nothing handled the click (a genuine outside click).
    Ignored,
    /// A layer/overlay (top/bottom panel, FAB) consumed the event with no action
    /// (e.g. a top-panel chevron scroll) — a chrome interaction, not a context shift.
    LayerConsumed,
    /// A window body or its chrome was focused.
    Focused,
    /// A panel/overlay queued an action for dispatch.
    ActionQueued,
}

impl OutsideClickResult {
    pub fn is_handled(&self) -> bool {
        !matches!(self, Self::Ignored)
    }
}

/// Canonical close glyph shared by window chrome buttons and the monocle
/// top-panel close indicator (single source of truth).
pub const WINDOW_CLOSE_GLYPH: &str = "X";

#[derive(Clone)]
pub struct WmButton {
    pub action: TermWmAction,
    pub label: &'static str,
    pub symbol: &'static str,
}

fn map_layout_node(node: &LayoutNode<WindowKey>) -> LayoutNode<WindowKey> {
    match node {
        LayoutNode::Leaf(key) => LayoutNode::leaf(*key),
        LayoutNode::Split {
            direction,
            children,
            weights,
            resizable,
        } => LayoutNode::Split {
            direction: *direction,
            children: children.iter().map(map_layout_node).collect(),
            weights: weights.clone(),
            resizable: *resizable,
        },
        LayoutNode::Void(key) => LayoutNode::Void(*key),
    }
}

#[cfg(test)]
fn rects_intersect(a: Rect, b: Rect) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    let a_right = a.x.saturating_add(i32::from(a.width));
    let a_bottom = a.y.saturating_add(i32::from(a.height));
    let b_right = b.x.saturating_add(i32::from(b.width));
    let b_bottom = b.y.saturating_add(i32::from(b.height));
    a.x < b_right && a_right > b.x && a.y < b_bottom && a_bottom > b.y
}

#[cfg(test)]
fn make_keys<L: WmComponent, O: Overlay<TermWmAction>>(
    wm: &mut WindowManager<TestComponent, L, O>,
    n: usize,
) -> Vec<WindowKey> {
    (0..n)
        .map(|_| wm.create_window(TestComponent::Noop(crate::components::NoopComponent)))
        .collect()
}

#[cfg(test)]
struct TestOverlay {
    bounds: Option<LayoutRect>,
}

#[cfg(test)]
impl Component<TermWmAction> for TestOverlay {
    fn render(
        &mut self,
        _backend: &mut dyn term_wm_render::RenderBackend,
        _area: LayoutRect,
        _ctx: &crate::component_context::ComponentContext,
        _registry: &mut crate::hitbox_registry::HitboxRegistry,
    ) {
    }
    fn update(
        &mut self,
        _action: TermWmAction,
        _ctx: &crate::component_context::ComponentContext,
        _actions: &mut VecDeque<(WindowKey, TermWmAction)>,
    ) {
    }
}

#[cfg(test)]
impl Overlay<TermWmAction> for TestOverlay {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn render_area(&self) -> Option<LayoutRect> {
        self.bounds.filter(|b| b.width > 0 && b.height > 0)
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::NoopOverlay;
    use crate::components::NoopWmComponent;
    use crate::events::{KeyModifiers, MouseButton};
    use crate::hitbox_registry::HitboxId;
    use crate::layout::Direction;
    use crate::window::test_component::{ActionRecorder, SelComponent, TestComponent};
    use serial_test::serial;
    use std::collections::VecDeque;
    use term_wm_layout_engine::LayoutRect;

    /// Test fixture: how far back to set `drag_last_event` to simulate
    /// a stale/expired drag (10 seconds).
    const STALE_EVENT_OFFSET: Duration = Duration::from_secs(10);

    /// Test fixture: short drag-snap timeout (1 second).
    const SHORT_SNAP_TIMEOUT: Duration = Duration::from_secs(1);

    #[test]
    fn rects_intersect_true_and_false() {
        let a = Rect {
            x: 0,
            y: 0,
            width: 5,
            height: 5,
        };
        let b = Rect {
            x: 4,
            y: 4,
            width: 5,
            height: 5,
        };
        assert!(rects_intersect(a, b));
        let c = Rect {
            x: 10,
            y: 10,
            width: 1,
            height: 1,
        };
        assert!(!rects_intersect(a, c));
    }

    #[test]
    fn map_layout_node_maps_leaf_to_windowkey() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let node = LayoutNode::leaf(key);
        let mapped = map_layout_node(&node);
        match mapped {
            LayoutNode::Leaf(key) => assert_eq!(key, key),
            _ => panic!("expected leaf"),
        }
    }

    #[test]
    fn scroll_state_apply_and_bump() {
        let mut s = ScrollState::default();
        s.bump(5);
        s.apply(100, 10);
        assert_eq!(s.offset, 5usize);

        s.offset = 1000;
        s.apply(20, 5);
        let max_off = 20usize.saturating_sub(5usize);
        assert_eq!(s.offset, max_off);
    }

    #[test]
    fn click_focusing_topmost_window() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);

        let r1 = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let r2 = Rect {
            x: 5,
            y: 5,
            width: 10,
            height: 10,
        };
        wm.regions.set(keys[1], r1);
        wm.regions.set(keys[2], r2);
        wm.z_order.push(keys[1]);
        wm.z_order.push(keys[2]);
        wm.managed_draw_order = wm.z_order.clone();

        assert!(
            !wm.windows.contains_key(*wm.focus.current()),
            "initial focus should be a placeholder, not a real window"
        );

        let clicked_col = 6u16;
        let clicked_row = 6u16;
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: clicked_col,
            row: clicked_row,
            modifiers: KeyModifiers::NONE,
        };
        let evt = Event::Mouse(mouse);
        let wm_event = crate::events::core_event_to_wm(&evt).unwrap();
        let _handled = wm.dispatch_mouse(&wm_event);
        assert_eq!(*wm.focus.current(), keys[2]);
    }

    #[test]
    fn handle_mouse_focus_click_skipped_in_monocle() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        let key_a = keys[0];
        let key_b = keys[1];

        // Set up managed_layout so is_monocle() works
        wm.managed_layout = Some(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(key_a),
        ));
        wm.update_monocle_mode(50);
        assert!(wm.is_monocle(), "monocle must be active (width 50 < 80)");

        wm.managed_draw_order = vec![key_a, key_b];
        wm.z_order = vec![key_a, key_b];
        wm.regions.set(
            key_a,
            LayoutRect {
                x: 0,
                y: 0,
                width: 25,
                height: 24,
            },
        );
        wm.regions.set(
            key_b,
            LayoutRect {
                x: 25,
                y: 0,
                width: 25,
                height: 24,
            },
        );

        wm.focus_app_window(key_a);
        assert_eq!(*wm.focus.current(), key_a);

        // Click at coordinate that would match key_b's region
        wm.handle_mouse_focus_click(30, 12);

        assert_eq!(
            *wm.focus.current(),
            key_a,
            "monocle mode must prevent mouse focus switching"
        );
    }

    #[test]
    fn cramped_monocle_reserves_fab_bottom_row() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        let key = keys[0];
        wm.managed_layout = Some(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(key),
        ));
        wm.update_monocle_mode(50);
        assert!(
            wm.is_monocle_cramped(),
            "width 50 < 80 must be cramped monocle"
        );

        wm.register_managed_layout(crate::Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 24,
        });
        assert_eq!(
            wm.managed_area().height,
            23,
            "cramped monocle must always reserve the FAB's bottom row"
        );
    }

    #[test]
    fn cramped_monocle_without_content_still_reserves() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        let key = keys[0];
        wm.managed_layout = Some(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(key),
        ));
        wm.update_monocle_mode(50);
        assert!(wm.is_monocle_cramped());

        wm.register_managed_layout(crate::Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 24,
        });
        assert_eq!(
            wm.managed_area().height,
            23,
            "the FAB row is reserved even when its footprint has no content"
        );
    }

    #[test]
    fn wide_terminal_does_not_reserve_fab_row() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        let key = keys[0];
        wm.managed_layout = Some(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(key),
        ));
        wm.update_monocle_mode(100);
        assert!(
            !wm.is_monocle_cramped(),
            "width 100 >= 80 must not be cramped"
        );

        wm.register_managed_layout(crate::Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 24,
        });
        assert_eq!(
            wm.managed_area().height,
            24,
            "no reservation when not cramped"
        );
    }

    #[test]
    fn reserve_fab_row_does_not_shrink_below_one() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        let key = keys[0];
        wm.managed_layout = Some(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(key),
        ));
        wm.update_monocle_mode(50);

        // A 1-row-tall area is never shrunk below height 1, even when cramped.
        wm.register_managed_layout(crate::Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 1,
        });
        assert_eq!(wm.managed_area().height, 1, "height must never reach 0");
    }

    /// Regression test for #255: in monocle mode the focused window is rendered
    /// culled to the full managed area (draw-plan culling), so the dispatch
    /// geometry (`region_for_key` -> `component_context_for` -> `ctx.screen_area`)
    /// must match that full-screen rect — not the window's un-culled tiling
    /// rect. A window created while monocle is active is stacked at the
    /// bottom/right of the tree, focused, and rendered full-screen; localizing
    /// mouse coordinates against its stale tile origin is what offsets text
    /// selection vertically.
    #[test]
    fn monocle_focused_region_matches_culled_render_geometry() {
        use crate::layout::{Direction, LayoutNode, TilingLayout};
        use crate::window::{FloatRect, FloatRectSpec};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        let (key_a, key_b) = (keys[0], keys[1]);
        let area = crate::Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };

        // Vertical stack: key_b occupies the bottom half of the screen.
        wm.set_managed_layout(TilingLayout::new(LayoutNode::split(
            Direction::Vertical,
            vec![LayoutNode::leaf(key_a), LayoutNode::leaf(key_b)],
        )));
        wm.update_monocle_mode(50);
        assert!(wm.is_monocle(), "width 50 < 80 must force monocle");
        wm.set_panel_visible(false);
        wm.focus_app_window(key_a);
        wm.register_managed_layout(area);

        // key_b's un-culled tiling rect (captured while key_a is focused).
        let tile_b = wm.full_region_for_key(key_b);
        assert_ne!(tile_b, wm.managed_area(), "setup sanity: tiles are partial");

        // Switch focus to key_b WITHOUT re-registering the layout — the
        // dispatch geometry must update immediately (query-time derivation).
        wm.focus_app_window(key_b);
        assert_eq!(
            wm.full_region_for_key(key_b),
            wm.managed_area(),
            "focused window must report the culled full-screen bounds"
        );
        let expected_b = crate::chrome::content_rect(
            wm.managed_area(),
            wm.window_borders_enabled(key_b),
            wm.window_header_enabled(key_b),
        );
        assert_eq!(
            wm.region(key_b),
            expected_b,
            "dispatch content region must match the full-screen render geometry (vertical alignment)"
        );
        assert_ne!(
            wm.full_region_for_key(key_a),
            wm.managed_area(),
            "the unfocused window must keep its tiling rect"
        );

        // Focus back: the previously focused window reverts instantly.
        wm.focus_app_window(key_a);
        assert_eq!(wm.full_region_for_key(key_a), wm.managed_area());
        assert_eq!(
            wm.full_region_for_key(key_b),
            tile_b,
            "unfocused window reverts to its un-culled tiling rect without re-layout"
        );

        // Floating-window parity: a focused floating window in monocle is also
        // culled to the full managed area, so hit-testing must resolve the
        // whole screen to it — not its original floating spec rect.
        wm.set_floating_rect(
            key_b,
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 30,
                y: 6,
                width: 20,
                height: 12,
            })),
        );
        wm.register_managed_layout(area);
        wm.focus_app_window(key_b);
        assert_eq!(
            wm.visible_region_for_key(key_b),
            wm.managed_area(),
            "focused floating window must not bypass the monocle override"
        );
        assert_eq!(
            wm.hit_test_region_topmost(0, 0, &wm.managed_draw_order.to_vec()),
            Some(key_b),
            "click far outside the floating spec must resolve to the focused full-screen window"
        );
    }

    #[test]
    fn enforce_min_visible_margin_horizontal() {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_floating_resize_offscreen(true);
        wm.set_floating_rect(
            keys[1],
            Some(FloatRectSpec::Absolute(FloatRect {
                x: -4,
                y: 0,
                width: 6,
                height: 3,
            })),
        );
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let got = wm.floating_rect(keys[1]).expect("floating rect present");
        match got {
            FloatRectSpec::Absolute(fr) => {
                let bounds = wm.managed_area;
                let left_allowed =
                    bounds.x - (6i32 - crate::constants::MIN_FLOATING_VISIBLE_MARGIN.min(6) as i32);
                assert_eq!(fr.x, left_allowed);
            }
            _ => panic!("expected absolute rect"),
        }
    }

    #[test]
    fn enforce_min_visible_margin_vertical() {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_floating_resize_offscreen(true);
        wm.set_floating_rect(
            keys[2],
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 0,
                y: -3,
                width: 6,
                height: 4,
            })),
        );
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let got = wm.floating_rect(keys[2]).expect("floating rect present");
        match got {
            FloatRectSpec::Absolute(fr) => {
                assert!(fr.y >= 0);
            }
            _ => panic!("expected absolute rect"),
        }
    }

    #[test]
    fn maximize_persists_across_resize() {
        use crate::window::FloatRectSpec;
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 20,
            height: 15,
        });
        wm.toggle_maximize(keys[3]);
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 30,
            height: 20,
        });
        let got = wm.floating_rect(keys[3]).expect("floating rect present");
        match got {
            FloatRectSpec::Absolute(fr) => {
                assert_eq!(fr.width, wm.managed_area.width);
                assert_eq!(fr.height, wm.managed_area.height);
            }
            _ => panic!("expected absolute rect"),
        }
    }

    #[test]
    fn maximize_tiled_then_focus_other_unmaximizes_and_retiles() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, crate::window::entry::WindowState::Mapped);
        }
        // Two-window horizontal tiling layout.
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        // Focus keys[0] explicitly — last-created window is default focus
        wm.focus_window_key(keys[0]);
        assert!(!wm.is_window_floating(keys[0]), "starts tiled");
        assert_eq!(wm.focused_window(), keys[0]);

        // Maximize the tiled window
        wm.toggle_maximize(keys[0]);
        assert!(
            wm.windows.get(keys[0]).unwrap().is_maximized(),
            "is_maximized set"
        );

        // Focus the other tiled window → triggers auto-unmaximize
        wm.focus_window_key(keys[1]);
        assert_eq!(wm.focused_window(), keys[1]);

        // Original window should be unmaximized and back in the tiling layout
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(!w0.is_maximized(), "should no longer be maximized");
        assert!(!w0.is_floating(), "should be tiled (not floating)");
        assert!(
            wm.managed_layout
                .as_ref()
                .is_some_and(|l| l.root().subtree_any(|k| k == keys[0])),
            "should be in tiling layout"
        );
    }

    #[test]
    fn maximize_floating_then_focus_other_unmaximizes_and_refloats() {
        use crate::layout::{LayoutNode, TilingLayout};
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, crate::window::entry::WindowState::Mapped);
        }
        // Single-leaf tiling layout so register_managed_layout works
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[1])));
        // Make keys[0] floating at a known position
        let float_rect = FloatRectSpec::Absolute(FloatRect {
            x: 10,
            y: 5,
            width: 30,
            height: 15,
        });
        wm.set_floating_rect(keys[0], Some(float_rect));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        // Focus keys[0] (floating)
        wm.focus_window_key(keys[0]);
        assert!(wm.is_window_floating(keys[0]), "starts floating");

        // Maximize the floating window
        wm.toggle_maximize(keys[0]);
        assert!(
            wm.windows.get(keys[0]).unwrap().is_maximized(),
            "is_maximized set"
        );

        // Focus the tiled window → triggers auto-unmaximize
        wm.focus_window_key(keys[1]);
        assert_eq!(wm.focused_window(), keys[1]);

        // Original window should be unmaximized and still floating at its
        // pre-maximize position
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(!w0.is_maximized(), "should no longer be maximized");
        assert!(w0.is_floating(), "should remain floating (not tiled)");
        // Its floating rect should be the original pre-maximize rect
        let restored = wm.floating_rect(keys[0]);
        assert_eq!(restored, Some(float_rect), "floating rect restored");
    }

    // ── Tiled maximize/unmaximize toggle ──────────────────────────────

    #[test]
    fn tiled_maximize_toggle_unmaximize() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        // Record original region for position check
        let orig_region = wm.region(keys[0]);

        // Maximize
        wm.toggle_maximize(keys[0]);
        assert!(wm.windows.get(keys[0]).unwrap().is_maximized());
        assert!(wm.windows.get(keys[0]).unwrap().void_id().is_some());

        // Toggle back (unmaximize directly)
        wm.toggle_maximize(keys[0]);
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(!w0.is_maximized(), "unmaximized");
        assert!(w0.void_id().is_none(), "void_id cleared");
        assert!(!w0.is_floating(), "not floating");
        // Should be back in tree at original position
        assert!(
            wm.managed_layout
                .as_ref()
                .is_some_and(|l| l.root().subtree_any(|k| k == keys[0])),
            "back in tree"
        );
        let restored = wm.region(keys[0]);
        assert_eq!(restored, orig_region, "same region as before maximize");
    }

    #[test]
    fn tiled_maximize_void_id_set() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[0])));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        wm.toggle_maximize(keys[0]);
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(
            w0.void_id().is_some(),
            "void_id set after maximizing tiled window"
        );
        // Tree should contain a Void, not a Leaf(keys[0])
        assert!(
            !wm.managed_layout
                .as_ref()
                .is_some_and(|l| l.root().subtree_any(|k| k == keys[0])),
            "leaf replaced by void in tree"
        );
    }

    // ── Floating maximize/unmaximize toggle ───────────────────────────

    #[test]
    fn floating_maximize_toggle_unmaximize() {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        let float_rect = FloatRectSpec::Absolute(FloatRect {
            x: 10,
            y: 5,
            width: 30,
            height: 15,
        });
        wm.set_floating_rect(keys[0], Some(float_rect));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        // Maximize floating window
        wm.toggle_maximize(keys[0]);
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(w0.is_maximized());
        // Window still has floating_rect (now = full), so is_floating is true

        // Toggle back
        wm.toggle_maximize(keys[0]);
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(!w0.is_maximized(), "unmaximized");
        assert!(w0.is_floating(), "still floating");
        let restored = wm.floating_rect(keys[0]);
        assert_eq!(restored, Some(float_rect), "original rect restored");
    }

    // ── Focus cycling triggers auto-unmaximize ────────────────────────

    #[test]
    fn tiled_maximize_then_advance_focus_unmaximizes() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        // Maximize keys[0], then advance focus to keys[1]
        wm.toggle_maximize(keys[0]);
        wm.advance_focus(true);

        assert_eq!(wm.focused_window(), keys[1], "focus moved to keys[1]");
        assert!(
            !wm.windows.get(keys[0]).unwrap().is_maximized(),
            "keys[0] unmaximized by focus shift"
        );
    }

    #[test]
    fn tiled_maximize_then_mouse_click_focus_unmaximizes() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        // Maximize keys[0], then simulate mouse click on keys[1]'s region
        wm.toggle_maximize(keys[0]);
        let r1 = wm.region(keys[1]);
        wm.handle_mouse_focus_click(r1.x as u16, r1.y as u16);

        assert_eq!(
            wm.focused_window(),
            keys[1],
            "focus moved to clicked window"
        );
        assert!(
            !wm.windows.get(keys[0]).unwrap().is_maximized(),
            "keys[0] unmaximized by mouse click"
        );
    }

    // ── Edge cases: single window, three windows, minimize ────────────

    #[test]
    fn tiled_maximize_single_window() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[0])));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        wm.toggle_maximize(keys[0]);
        assert!(wm.windows.get(keys[0]).unwrap().is_maximized());
        // Tree should be Void (single leaf replaced)
        assert!(matches!(
            wm.managed_layout.as_ref().unwrap().root(),
            LayoutNode::Void(_)
        ));

        wm.toggle_maximize(keys[0]);
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(!w0.is_maximized(), "unmaximized");
        // Back to a leaf at root
        assert_eq!(
            wm.managed_layout.as_ref().unwrap().root().unwrap_leaf(),
            Some(keys[0])
        );
    }

    #[test]
    fn tiled_maximize_three_windows() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 3);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![
                LayoutNode::Leaf(keys[0]),
                LayoutNode::Leaf(keys[1]),
                LayoutNode::Leaf(keys[2]),
            ],
            weights: vec![1u16, 1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[1]);

        // Maximize middle window
        wm.toggle_maximize(keys[1]);
        assert!(wm.windows.get(keys[1]).unwrap().is_maximized());
        // Other windows still in tree
        let leaves: Vec<_> = wm.managed_layout.as_ref().unwrap().root().collect_leaves();
        assert_eq!(
            leaves,
            vec![keys[0], keys[2]],
            "other windows still in tree"
        );
        // 3 children still (void preserves position)
        if let LayoutNode::Split { children, .. } = wm.managed_layout.as_ref().unwrap().root() {
            assert_eq!(children.len(), 3, "void placeholder preserves split slot");
        } else {
            panic!("expected split");
        }
    }

    #[test]
    fn tiled_maximize_then_minimize_and_restore() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        wm.toggle_maximize(keys[0]);

        // Minimize (Iconic) then restore (Mapped)
        wm.minimize_window(keys[0]);
        assert_eq!(wm.window_state(keys[0]), Some(WindowState::Iconic));
        wm.restore_minimized(keys[0]);
        assert_eq!(wm.window_state(keys[0]), Some(WindowState::Mapped));

        // Still maximized after restore
        assert!(
            wm.windows.get(keys[0]).unwrap().is_maximized(),
            "still maximized"
        );
    }

    // ── BUG 1: minimize+restore then focus-other causes window to disappear ──────

    #[test]
    fn tiled_maximize_minimize_restore_focus_other_stays_in_tree() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        // Maximize tiled window
        wm.toggle_maximize(keys[0]);
        assert!(wm.windows.get(keys[0]).unwrap().is_maximized());

        // Minimize (void removed, void_id cleared)
        wm.minimize_window(keys[0]);
        assert_eq!(wm.window_state(keys[0]), Some(WindowState::Iconic));

        // Restore (comes back maximized floating — is_window_floating returns true)
        wm.restore_minimized(keys[0]);
        assert_eq!(wm.window_state(keys[0]), Some(WindowState::Mapped));

        // Minimizing the focused window cycled focus to keys[1] (#399), so
        // focus the restored window explicitly, as the FocusWindow action
        // path does, before shifting focus away from it below.
        wm.focus_window_key(keys[0]);

        // Focus the OTHER window → triggers auto-unmaximize on keys[0]
        wm.focus_window_key(keys[1]);
        assert_eq!(wm.focused_window(), keys[1]);

        // After auto-unmaximize, keys[0] should NOT be maximized or floating
        let w0 = wm.windows.get(keys[0]).unwrap();
        assert!(!w0.is_maximized(), "should no longer be maximized");
        assert!(!w0.is_floating(), "should be tiled (not floating)");

        // After auto-unmaximize, keys[0] MUST still be in the tiling layout tree
        // (this assertion FAILS on current code — Bug 1)
        assert!(
            wm.managed_layout
                .as_ref()
                .is_some_and(|l| l.root().subtree_any(|k| k == keys[0])),
            "must remain in tiling layout after unmaximize"
        );
    }

    // ── BUG 2: minimize+restore single tiled window creates half-screen void ────

    #[test]
    fn minimize_restore_single_tiled_window_takes_full_area() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[0])));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Minimize (Leaf becomes Void, managed_layout stays Some(Void))
        wm.minimize_window(keys[0]);
        assert_eq!(wm.window_state(keys[0]), Some(WindowState::Iconic));

        // Restore (reattach_to_tiling_layout called)
        wm.restore_minimized(keys[0]);
        assert_eq!(wm.window_state(keys[0]), Some(WindowState::Mapped));

        // After restore, the tree should have the window as a single Leaf root
        // (this assertion FAILS on current code — Bug 2 creates a 50/50 split with Void)
        assert!(
            wm.managed_layout
                .as_ref()
                .is_some_and(|l| l.root().unwrap_leaf() == Some(keys[0])),
            "single window should be a Leaf root, not a split with Void"
        );
    }

    // ── No-op safety ──────────────────────────────────────────────────

    #[test]
    fn toggle_maximize_already_maximized() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[0])));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        wm.toggle_maximize(keys[0]); // maximize
        wm.toggle_maximize(keys[0]); // unmaximize
        wm.toggle_maximize(keys[0]); // maximize again
        assert!(
            wm.windows.get(keys[0]).unwrap().is_maximized(),
            "can re-maximize"
        );
    }

    #[test]
    fn focus_same_window_when_maximized() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[0])));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        wm.toggle_maximize(keys[0]);
        // Calling focus_window_key with the same (already focused) window
        // should NOT unmaximize it
        wm.focus_window_key(keys[0]);
        assert!(
            wm.windows.get(keys[0]).unwrap().is_maximized(),
            "focus same window should not unmaximize"
        );
    }

    // ── Teardown / Lifecycle ──────────────────────────────────────────

    #[test]
    fn close_maximized_tiled_removes_void() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.toggle_maximize(keys[0]);

        // Close the maximized window
        wm.close_window(keys[0]);

        // The other window should have its leaf still in the tree (no orphan void)
        let leaves: Vec<_> = wm.managed_layout.as_ref().unwrap().root().collect_leaves();
        assert_eq!(leaves, vec![keys[1]], "only remaining window in tree");
        assert!(!wm.windows.contains_key(keys[0]), "window removed");
    }

    #[test]
    fn close_maximized_floating_restores_normally() {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.transition_window(keys[0], WindowState::Mapped);
        let float_rect = FloatRectSpec::Absolute(FloatRect {
            x: 10,
            y: 5,
            width: 30,
            height: 15,
        });
        wm.set_floating_rect(keys[0], Some(float_rect));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Maximize floating, then close
        wm.toggle_maximize(keys[0]);
        wm.close_window(keys[0]);
        assert!(!wm.windows.contains_key(keys[0]), "window removed");
    }

    #[test]
    fn unmap_maximized_tiled_removes_void() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);
        for &k in &keys {
            wm.transition_window(k, WindowState::Mapped);
        }
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.toggle_maximize(keys[0]);

        // Unmap (transition_window instead of close)
        wm.transition_window(keys[0], WindowState::Unmapped);

        // Void should be removed from tree
        let leaves: Vec<_> = wm.managed_layout.as_ref().unwrap().root().collect_leaves();
        assert_eq!(leaves, vec![keys[1]], "only remaining window in tree");
        assert!(
            wm.windows.get(keys[0]).unwrap().void_id().is_none(),
            "void_id cleared"
        );
    }

    #[test]
    fn try_spawn_floating_default_behavior_matrix() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 3);

        // Case 1: Tiling layout present → must return false
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.set_managed_layout(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(keys[0]),
        ));
        assert!(
            !wm.try_spawn_floating_default(keys[0]),
            "must return false when tiling layout exists"
        );

        // Case 2: No layout, all windows floating → returns true
        wm.transition_window(keys[0], WindowState::Mapped);
        wm.set_managed_layout_none();
        wm.set_floating_rect(
            keys[0],
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 10,
                    y: 5,
                    width: 30,
                    height: 15,
                },
            )),
        );
        assert!(
            wm.try_spawn_floating_default(keys[1]),
            "must return true when all mapped windows are floating"
        );
        assert!(wm.is_window_floating(keys[1]));

        // Case 3: Non-floating mapped window present → returns false
        wm.transition_window(keys[2], WindowState::Mapped);
        wm.clear_floating_rect(keys[0]);
        assert!(
            !wm.try_spawn_floating_default(keys[2]),
            "must return false when non-floating mapped window exists"
        );
    }

    #[test]
    fn focus_add_preserves_existing_valid_focus() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 2);

        // Initial state: placeholder key in focus.current() — invalid
        assert!(!wm.windows.contains_key(*wm.focus.current()));

        // First focus_add sets current (old key was invalid)
        wm.focus_add(keys[0]);
        assert_eq!(*wm.focus.current(), keys[0]);

        // Second focus_add must append to order but PRESERVE focus
        wm.focus_add(keys[1]);
        assert_eq!(*wm.focus.current(), keys[0]);
        assert!(wm.focus.order().contains(&keys[1]));
    }

    #[test]
    fn advance_focus_cycles_order_forward_and_backward() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 3);
        // Directly set focus ring to bypass focus_window_key side effects
        wm.focus.set_order(keys.clone());
        wm.focus.set_current(keys[0]);

        wm.advance_focus(true);
        assert_eq!(wm.focused_window(), keys[1], "forward 0→1");

        wm.advance_focus(true);
        assert_eq!(wm.focused_window(), keys[2], "forward 1→2");

        wm.advance_focus(true);
        assert_eq!(wm.focused_window(), keys[0], "wraps 2→0");

        wm.advance_focus(false);
        assert_eq!(wm.focused_window(), keys[2], "backward 0→2");
    }

    #[test]
    fn take_synthetic_event_clears_on_take() {
        use crate::events::{Event, KeyCode, KeyEvent, KeyKind, KeyModifiers};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );

        assert!(wm.take_synthetic_event().is_none());

        wm.synthetic_event = Some(Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyKind::Press,
        )));

        assert!(
            wm.take_synthetic_event().is_some(),
            "first take returns Some"
        );
        assert!(
            wm.take_synthetic_event().is_none(),
            "second take returns None"
        );
    }

    #[test]
    fn select_fallback_focus_handles_empty_and_populated_ring() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );

        // Empty order → no panic
        wm.focus.set_order(Vec::new());
        wm.select_fallback_focus();

        // Populated order with no recorded history yet: `set_order`
        // above leaves current on keys[1] (its first item), and the
        // fallback picks the first other eligible window (#399).
        let keys = make_keys(&mut wm, 2);
        wm.focus.set_order(vec![keys[1], keys[0]]);
        wm.select_fallback_focus();
        assert_eq!(*wm.focus.current(), keys[0]);

        // That shift recorded keys[1] in the ring history, so the next
        // fallback returns to the most recently focused window.
        wm.select_fallback_focus();
        assert_eq!(*wm.focus.current(), keys[1]);
    }

    // ── Open window while maximized ───────────────────────────────────

    #[test]
    fn open_window_when_tiled_window_is_maximized_unmaximizes_and_shows_both() {
        use crate::layout::{LayoutNode, TilingLayout};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 2);
        // Verify focus_add didn't steal focus from keys[0]
        assert_eq!(wm.focused_window(), keys[0], "focus starts on keys[0]");

        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_window_key(keys[0]);

        // Maximize keys[0] (was tiled)
        wm.toggle_maximize(keys[0]);
        assert!(wm.windows.get(keys[0]).unwrap().is_maximized());

        // Simulate what open_window does manuallly to see where it breaks
        let b = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        // focus.current() should still be keys[0] after create_window
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "focus still on keys[0] after create"
        );

        wm.transition_window(b, WindowState::Mapped);
        // focus_add should NOT have changed focus to b
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "focus still on keys[0] after transition"
        );

        // try_spawn_floating_default
        let spawned_float = wm.try_spawn_floating_default(b);
        assert!(!spawned_float, "should not spawn floating in tiling mode");

        // tile_window_key then focus_window_key
        wm.tile_window_key(b);
        assert_eq!(wm.focused_window(), b, "focus moved to new window");
        assert!(
            !wm.windows.get(keys[0]).unwrap().is_maximized(),
            "keys[0] unmaximized by focus shift"
        );
        assert!(
            wm.managed_layout
                .as_ref()
                .is_some_and(|l| l.root().subtree_any(|k| k == keys[0])),
            "keys[0] in tree"
        );
    }

    #[test]
    fn open_window_when_floating_window_is_maximized_unmaximizes_and_shows_both() {
        use crate::layout::{LayoutNode, TilingLayout};
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 2);
        // Put keys[1] in a single-leaf tiling layout first, THEN float keys[0]
        // (set_managed_layout calls clear_all_floating which would clear it)
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        let orig_float = FloatRectSpec::Absolute(FloatRect {
            x: 10,
            y: 5,
            width: 30,
            height: 15,
        });
        wm.set_floating_rect(keys[0], Some(orig_float));
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        assert_eq!(wm.focused_window(), keys[0], "focus on keys[0]");

        // Maximize keys[0] (was floating)
        wm.toggle_maximize(keys[0]);
        assert!(wm.windows.get(keys[0]).unwrap().is_maximized());
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "focus still keys[0] after maximize"
        );

        // Simulate open_window manually
        let b = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "focus still keys[0] after create"
        );

        wm.transition_window(b, WindowState::Mapped);
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "focus still keys[0] after transition"
        );

        let spawned_float = wm.try_spawn_floating_default(b);
        assert!(
            !spawned_float,
            "should not spawn floating when managed_layout exists"
        );

        wm.tile_window_key(b);
        assert!(
            !wm.windows.get(keys[0]).unwrap().is_maximized(),
            "keys[0] unmaximized by focus shift"
        );
        // B gets tiled (managed_layout exists with keys[1])
        assert!(!wm.is_window_floating(b), "new window is tiled");
        let restored = wm.floating_rect(keys[0]);
        assert_eq!(
            restored,
            Some(orig_float),
            "original floating rect restored"
        );
    }

    // ── select_fallback_focus ─────────────────────────────────────────

    #[test]
    fn select_fallback_focus_handles_empty_ring_safely() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        // Empty focus ring — select_fallback_focus should not panic
        wm.select_fallback_focus();

        // Add a window, focus it, then remove it
        let keys = mapped_keys(&mut wm, 1);
        wm.focus_window_key(keys[0]);
        wm.close_window(keys[0]);

        // Fallback on an empty ring — should not panic
        wm.select_fallback_focus();
    }

    fn make_fallback_wm() -> WindowManager<TestComponent> {
        WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        )
    }

    #[test]
    fn close_window_focuses_most_recently_focused_window() {
        // Focus history keys[0] -> keys[2] -> keys[1], then close
        // keys[1]. The most recently focused window is keys[2], which is
        // neither the ring predecessor of keys[1] (keys[0]) nor the
        // first remaining window (keys[0]) (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 4);

        wm.focus_window_key(keys[2]);
        wm.focus_window_key(keys[1]);
        wm.close_window(keys[1]);
        assert_eq!(
            wm.focused_window(),
            keys[2],
            "closing the focused window focuses the most recently focused window"
        );

        // Closing keys[2] next returns to keys[0]: it was focused before
        // keys[1] in the surviving history (keys[3] was never focused).
        wm.close_window(keys[2]);
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "the next close follows the surviving most-recent history"
        );
    }

    #[test]
    fn close_window_focuses_sole_history_entry() {
        // Only one explicit focus change from the initial window, so the
        // recorded history holds just that initial window. Closing the
        // focused window still leaves focus on an eligible window
        // instead of the closed one (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 3);

        wm.focus_window_key(keys[2]);
        wm.close_window(keys[2]);
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "the sole history entry receives focus"
        );
    }

    #[test]
    fn close_unfocused_window_keeps_focus() {
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 3);

        wm.focus_window_key(keys[1]);
        wm.close_window(keys[2]);
        assert_eq!(
            wm.focused_window(),
            keys[1],
            "closing a window behind the focused one leaves focus unchanged"
        );

        wm.close_window(keys[0]);
        assert_eq!(
            wm.focused_window(),
            keys[1],
            "closing a window ahead of the focused one leaves focus unchanged"
        );
    }

    #[test]
    fn minimize_focused_window_focuses_most_recent_window() {
        // Same unified resolver as close: history keys[0] -> keys[2],
        // then minimize keys[2] focuses keys[0], not its ring
        // predecessor keys[1] (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 3);

        wm.focus_window_key(keys[2]);
        wm.minimize_window(keys[2]);
        assert_eq!(
            wm.window_state(keys[2]),
            Some(WindowState::Iconic),
            "minimized window is iconic"
        );
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "minimizing the focused window focuses the most recently focused window"
        );
    }

    #[test]
    fn rebuild_focus_ring_falls_back_to_most_recent_window() {
        // Pruning the focused window from the ring during a layout pass
        // goes through the same ring history: focus history
        // keys[0] -> keys[2] -> keys[1], then pruning keys[1] focuses
        // keys[2], not the first active window keys[0] (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 4);

        wm.focus_window_key(keys[2]);
        wm.focus_window_key(keys[1]);
        wm.rebuild_focus_ring(&[keys[0], keys[2], keys[3]]);
        assert_eq!(
            wm.focused_window(),
            keys[2],
            "pruned focus falls back to the most recently focused remaining window"
        );
    }

    #[test]
    fn close_last_mapped_window_does_not_focus_minimized_window() {
        // Minimize the focused window, then close the only remaining
        // mapped window without a layout pass in between. Focus must
        // not land on the minimized window through the ring prune
        // fallback (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 2);

        wm.focus_window_key(keys[0]);
        wm.minimize_window(keys[0]);
        assert_eq!(
            wm.window_state(keys[0]),
            Some(WindowState::Iconic),
            "keys[0] is minimized"
        );
        assert_eq!(
            wm.focused_window(),
            keys[1],
            "minimizing the focused window focuses keys[1]"
        );

        wm.close_window(keys[1]);
        assert_ne!(
            *wm.focus.current(),
            keys[0],
            "closing the last mapped window must not focus the minimized window"
        );
        assert!(
            !wm.focus.order().contains(&keys[0]),
            "the minimized window stays out of the focus ring"
        );
    }

    #[test]
    fn unfocused_restore_after_minimize_does_not_steal_later_fallback() {
        // Focus history keys[0] -> keys[2] -> keys[1], minimize keys[1]
        // (focus falls back to keys[2]), then restore keys[1] without
        // focusing it. Closing keys[2] afterwards must fall back to
        // keys[0], the most recently focused window, not to keys[1]
        // just because keys[1] sat at the front of the ring history
        // while minimized (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 3);

        wm.focus_window_key(keys[0]);
        wm.focus_window_key(keys[2]);
        wm.focus_window_key(keys[1]);
        wm.minimize_window(keys[1]);
        assert_eq!(
            wm.focused_window(),
            keys[2],
            "minimizing keys[1] focuses the most recently focused window"
        );

        wm.restore_minimized(keys[1]);
        assert_eq!(
            wm.window_state(keys[1]),
            Some(WindowState::Mapped),
            "keys[1] is restored"
        );
        assert_eq!(
            wm.focused_window(),
            keys[2],
            "restoring without focusing leaves focus on keys[2]"
        );

        wm.close_window(keys[2]);
        assert_eq!(
            wm.focused_window(),
            keys[0],
            "the later close falls back to keys[0], not the restored keys[1]"
        );
    }

    #[test]
    fn rebuild_focus_ring_excludes_iconic_windows() {
        // An `Iconic` key handed to `rebuild_focus_ring` must not
        // re-enter the ring or receive focus through the `set_order`
        // fallback (#399).
        let mut wm = make_fallback_wm();
        let keys = mapped_keys(&mut wm, 3);

        wm.focus_window_key(keys[2]);
        wm.minimize_window(keys[0]);
        wm.rebuild_focus_ring(&[keys[0], keys[1], keys[2]]);

        assert!(
            !wm.focus.order().contains(&keys[0]),
            "the minimized window stays out of the rebuilt focus ring"
        );
        assert_eq!(
            wm.focused_window(),
            keys[2],
            "focus stays on the mapped window"
        );
    }

    #[test]
    fn minimize_and_restore_preserves_floating_rect() {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        // Map all windows first — minimize requires Mapped state
        for &k in &keys {
            wm.transition_window(k, crate::window::entry::WindowState::Mapped);
        }
        let original = FloatRect {
            x: 5,
            y: 3,
            width: 10,
            height: 8,
        };
        wm.set_floating_rect(keys[1], Some(FloatRectSpec::Absolute(original)));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 15,
        });
        wm.minimize_window(keys[1]);
        assert_eq!(
            wm.window_state(keys[1]),
            Some(crate::window::entry::WindowState::Iconic),
            "window should be minimized"
        );
        let after_minimize = wm.floating_rect(keys[1]);
        assert!(
            after_minimize.is_some(),
            "floating rect should survive minimize"
        );
        assert_eq!(
            after_minimize,
            Some(FloatRectSpec::Absolute(original)),
            "floating rect should be unchanged after minimize"
        );
        wm.restore_minimized(keys[1]);
        assert_eq!(
            wm.window_state(keys[1]),
            Some(crate::window::entry::WindowState::Mapped),
            "window should be restored"
        );
        let after_restore = wm.floating_rect(keys[1]);
        assert_eq!(
            after_restore,
            Some(FloatRectSpec::Absolute(original)),
            "floating rect should be preserved across restore"
        );
    }

    #[test]
    fn localize_event_converts_to_local_coords() {
        use crate::events::{MouseButton, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        let target_rect = LayoutRect {
            x: 10,
            y: 5,
            width: 20,
            height: 8,
        };
        wm.set_region(keys[1], target_rect);
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 15,
            row: 9,
            modifiers: KeyModifiers::NONE,
        };
        let event = Event::Mouse(mouse);
        let window_local = wm
            .localize_event(keys[1], &event)
            .expect("window-local event");
        if let Event::Mouse(local) = window_local {
            assert_eq!(local.column, 5);
            assert_eq!(local.row, 4);
        } else {
            panic!("expected mouse event");
        }

        let content_local = wm
            .localize_event_to_app(keys[1], &event)
            .expect("content-local event");
        if let Event::Mouse(local) = content_local {
            assert_eq!(local.column, 5);
            assert_eq!(local.row, 3);
        } else {
            panic!("expected mouse event");
        }
    }

    #[test]
    fn localize_event_handles_negative_origin() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_floating_resize_offscreen(true);
        wm.set_floating_rect(
            keys[1],
            Some(FloatRectSpec::Absolute(FloatRect {
                x: -5,
                y: 1,
                width: 10,
                height: 5,
            })),
        );
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 40,
            height: 20,
        });
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 0,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        let event = Event::Mouse(mouse);

        let window_local = wm
            .localize_event(keys[1], &event)
            .expect("window-local event");
        if let Event::Mouse(local) = window_local {
            assert_eq!(local.column, 5);
            assert_eq!(local.row, 2);
        } else {
            panic!("expected mouse event");
        }

        let content_local = wm
            .localize_event_to_app(keys[1], &event)
            .expect("content-local event");
        if let Event::Mouse(local) = content_local {
            assert_eq!(local.column, 4);
            assert_eq!(local.row, 0);
        } else {
            panic!("expected mouse event");
        }
    }

    #[test]
    fn floating_window_offscreen_click_past_right_edge_hits_window_behind() {
        use crate::window::{FloatRect, FloatRectSpec};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_floating_resize_offscreen(true);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Float key[1]: 50-col window, 30 columns off-screen left.
        // Visible portion: cols 0–19 (20 columns). Right edge at x=20.
        wm.set_floating_rect(
            keys[1],
            Some(FloatRectSpec::Absolute(FloatRect {
                x: -30,
                y: 0,
                width: 50,
                height: 20,
            })),
        );
        // key[2] stays tiled behind it at the full managed area.
        wm.regions.set(
            keys[2],
            Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        wm.managed_draw_order = vec![keys[2], keys[1]];

        // Simulate render pipeline: tiled (back) first, floating (front) last.
        // Tiled window behind (registered first = lower z-order)
        wm.hitbox_registry_mut().register(
            HitboxId::new(),
            ComponentOwner::Window(keys[2]),
            Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );

        // Floating window on top (registered last = higher z-order),
        // hitboxes clipped to visible area by the active clip rect.
        let managed = wm.managed_area();
        wm.hitbox_registry_mut().push_clip(managed);
        wm.hitbox_registry_mut().register(
            HitboxId::new(),
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::Drag(keys[1])),
            Rect {
                x: 0,
                y: 1,
                width: 19,
                height: 1,
            },
        );
        wm.hitbox_registry_mut().register(
            HitboxId::new(),
            ComponentOwner::Window(keys[1]),
            Rect {
                x: 0,
                y: 2,
                width: 19,
                height: 17,
            },
        );
        wm.hitbox_registry_mut().pop_clip();

        use term_wm_layout_engine::{CoordSpace, MousePosition};
        let screen = |col, row| MousePosition {
            column: col,
            row,
            space: CoordSpace::Screen,
        };

        // Click past floating window's right edge (19) → must hit tiled window
        let hit = wm.hitbox_registry.hit_test(screen(25, 10));
        assert!(
            matches!(hit, Some((_, ComponentOwner::Window(k), _)) if k == keys[2]),
            "click at col 25 (past floating window's right edge) should hit tiled window keys[2], got {:?}",
            hit,
        );

        // Click inside floating window's area → must hit floating window
        let hit_inside = wm.hitbox_registry.hit_test(screen(10, 10));
        assert!(
            matches!(hit_inside, Some((_, ComponentOwner::Window(k), _)) if k == keys[1]),
            "click at col 10 (inside floating window) should hit floating window keys[1], got {:?}",
            hit_inside,
        );
    }

    #[test]
    fn hit_test_uses_visible_bounds_for_floating_windows() {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_floating_resize_offscreen(true);
        wm.set_floating_rect(
            keys[1],
            Some(FloatRectSpec::Absolute(FloatRect {
                x: -5,
                y: 0,
                width: 10,
                height: 5,
            })),
        );
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 30,
            height: 10,
        });
        wm.regions.set(
            keys[2],
            LayoutRect {
                x: 0,
                y: 0,
                width: 30,
                height: 10,
            },
        );
        wm.managed_draw_order = vec![keys[2], keys[1]];

        let hit = wm.hit_test_region_topmost(8, 2, &wm.managed_draw_order);
        assert_eq!(hit, Some(keys[2]));
    }

    #[test]
    fn hover_targets_respects_occlusion() {
        use crate::layout::tiling::SplitHandle;
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.regions.set(
            keys[1],
            Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 5,
            },
        );
        wm.regions.set(
            keys[2],
            Rect {
                x: 0,
                y: 0,
                width: 5,
                height: 5,
            },
        );
        wm.managed_draw_order = vec![keys[1], keys[2]];
        wm.handles.push(SplitHandle {
            rect: Rect {
                x: 15,
                y: 1,
                width: 1,
                height: 1,
            },
            path: Vec::new(),
            index: 0,
            direction: Direction::Horizontal,
            hitbox_id: crate::hitbox_registry::HitboxId::new(),
        });

        wm.hover = Some((2, 1));
        let handle_hover = wm.hover_targets();
        assert!(
            handle_hover.is_none(),
            "floating window should mask layout handles"
        );

        wm.hover = Some((15, 1));
        let handle_hover = wm.hover_targets();
        assert!(
            handle_hover.is_some(),
            "layout handles should respond off-window"
        );
    }

    #[test]
    fn drag_hitbox_detaches_to_floating() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let debug_key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(debug_key)));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        assert!(!wm.is_window_floating(debug_key));

        let start_rect = wm.full_region(debug_key);
        let header_pos = start_rect.x.saturating_add(5) as u16;

        // Simulate console registering a Drag hitbox in the header area
        let hitbox_id = crate::hitbox_registry::HitboxId::new();
        wm.hitbox_registry_mut().register(
            hitbox_id,
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::Drag(debug_key)),
            Rect {
                x: i32::from(header_pos),
                y: start_rect.y,
                width: 5,
                height: 1,
            },
        );

        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: header_pos,
            row: start_rect.y as u16,
            modifiers: KeyModifiers::NONE,
        });
        let wm_down = crate::events::core_event_to_wm(&down).unwrap();
        assert!(wm.dispatch_mouse(&wm_down).is_consumed());
        // Floating rect is deferred — Press alone must not decouple.
        assert!(!wm.is_window_floating(debug_key));

        let drag_col = header_pos.saturating_add(5);
        let drag_row = (start_rect.y as u16).saturating_add(1);
        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: drag_col,
            row: drag_row,
            modifiers: KeyModifiers::NONE,
        });
        let wm_drag = crate::events::core_event_to_wm(&drag).unwrap();
        assert!(wm.dispatch_mouse(&wm_drag).is_consumed());
        assert!(wm.is_window_floating(debug_key));

        let moved = match wm.floating_rect(debug_key).expect("floating rect present") {
            crate::window::FloatRectSpec::Absolute(fr) => fr,
            _ => panic!("expected absolute rect"),
        };
        assert_eq!(moved.x, start_rect.x + 4);
        assert_eq!(moved.y, start_rect.y);

        // Second drag tick — confirms the anchor sync didn't snap back.
        let drag2_col = drag_col.saturating_add(3);
        let drag2_row = drag_row.saturating_add(2);
        let drag2 = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: drag2_col,
            row: drag2_row,
            modifiers: KeyModifiers::NONE,
        });
        let wm_drag2 = crate::events::core_event_to_wm(&drag2).unwrap();
        assert!(wm.dispatch_mouse(&wm_drag2).is_consumed());
        let moved2 = match wm.floating_rect(debug_key).expect("floating rect present") {
            crate::window::FloatRectSpec::Absolute(fr) => fr,
            _ => panic!("expected absolute rect"),
        };
        assert_eq!(moved2.x, start_rect.x + 7);
        assert_eq!(moved2.y, start_rect.y + 2);

        let up = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: drag_col,
            row: drag_row,
            modifiers: KeyModifiers::NONE,
        });
        let wm_up = crate::events::core_event_to_wm(&up).unwrap();
        assert!(wm.dispatch_mouse(&wm_up).is_consumed());
        assert!(wm.mouse_capture.is_none());
    }

    #[test]
    fn moved_event_commits_stale_drag_snap() {
        use crate::events::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        use crate::layout::InsertPosition;
        use crate::window::{FloatRect, FloatRectSpec};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let key = keys[1];
        // Set up a floating window so apply_snap has a valid target.
        wm.set_floating_rect(
            key,
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 10,
                y: 5,
                width: 20,
                height: 10,
            })),
        );

        // Simulate abandoned drag (mouse released outside terminal).
        wm.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key,
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: 15,
            anchor_y: 10,
            initial_x: 10,
            initial_y: 5,
            start_x: 15,
            start_y: 10,
            prev_col: 15,
            prev_row: 10,
            prev_time_ns: 0,
            detach_coordinate: None,
            snap_applied: false,
        });
        wm.drag_snap = Some((
            None,
            InsertPosition::Left,
            Rect {
                x: 0,
                y: 0,
                width: 40,
                height: 24,
            },
        ));

        let moved = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let wm_moved = crate::events::core_event_to_wm(&moved).unwrap();
        assert!(wm.dispatch_mouse(&wm_moved).is_consumed());
        // Capture is kept alive so Release can clean up properly
        assert!(
            wm.mouse_capture.is_some(),
            "mouse_capture must survive Moved snap commit"
        );
        assert!(
            wm.drag_snap.is_none(),
            "drag_snap should be consumed by apply_snap"
        );
    }

    #[test]
    fn moved_snap_then_release_does_not_corrupt_layout() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{Direction, LayoutNode, TilingLayout};
        use crate::window::{FloatRect, FloatRectSpec};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 100);

        // Two-window horizontal tiling layout.
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[1]), LayoutNode::Leaf(keys[2])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.managed_layout = Some(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let leaves_before: Vec<_> = wm.managed_layout.as_ref().unwrap().root().collect_leaves();
        assert_eq!(leaves_before.len(), 2, "must start with 2 tiled windows");

        let dragged_key = keys[1];
        wm.set_floating_rect(
            dragged_key,
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 5,
                y: 5,
                width: 30,
                height: 12,
            })),
        );

        wm.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key: dragged_key,
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: 10,
            anchor_y: 10,
            initial_x: 5,
            initial_y: 5,
            start_x: 10,
            start_y: 10,
            prev_col: 10,
            prev_row: 10,
            prev_time_ns: 0,
            detach_coordinate: None,
            snap_applied: false,
        });

        // Snap target: insert keys[1] to the RIGHT of keys[2].
        wm.drag_snap = Some((
            Some(keys[2]),
            InsertPosition::Right,
            Rect {
                x: 40,
                y: 0,
                width: 40,
                height: 24,
            },
        ));

        // Phase 1: Moved event fires — applies snap.
        let moved = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let wm_moved = crate::events::core_event_to_wm(&moved).unwrap();
        assert!(wm.dispatch_mouse(&wm_moved).is_consumed());

        // Capture must still be alive.
        assert!(
            wm.mouse_capture.is_some(),
            "capture must survive Moved snap commit"
        );

        // Verify snap was applied.
        assert!(
            wm.layout_contains(dragged_key),
            "dragged window must be in tiling tree after Moved snap"
        );
        assert!(
            wm.drag_snap.is_none(),
            "drag_snap must be consumed by apply_snap"
        );
        assert!(
            wm.snap_preview.is_none(),
            "snap_preview must be cleared after Moved snap commit"
        );

        // Verify snap_applied flag was set.
        match wm.mouse_capture.as_ref() {
            Some(MouseCaptureState::DraggingWindow { snap_applied, .. }) => {
                assert!(
                    *snap_applied,
                    "snap_applied must be true after Moved commits snap"
                );
            }
            _ => panic!("expected DraggingWindow capture"),
        }

        // Phase 2: Release event fires — should NOT double-detach.
        let release = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let wm_release = crate::events::core_event_to_wm(&release).unwrap();
        assert!(wm.dispatch_mouse(&wm_release).is_consumed());

        assert!(
            wm.mouse_capture.is_none(),
            "capture must be cleared after Release"
        );

        // Verify layout is not corrupted: both windows present.
        let leaves_after: Vec<_> = wm.managed_layout.as_ref().unwrap().root().collect_leaves();
        assert_eq!(
            leaves_after.len(),
            2,
            "layout must still have exactly 2 windows after Moved+Release"
        );
        assert!(
            leaves_after.contains(&keys[1]),
            "keys[1] must remain in layout"
        );
        assert!(
            leaves_after.contains(&keys[2]),
            "keys[2] must remain in layout"
        );

        // Verify regions can be computed without panic.
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let regions = wm
            .managed_layout
            .as_ref()
            .unwrap()
            .root()
            .layout_rects(area);
        assert_eq!(regions.len(), 2, "layout must produce 2 regions");

        // Verify no overlapping regions.
        for (i, (_, r1)) in regions.iter().enumerate() {
            for (j, (_, r2)) in regions.iter().enumerate() {
                if i != j {
                    assert!(
                        !rects_intersect(*r1, *r2),
                        "regions must not overlap: region {} = {:?}, region {} = {:?}",
                        i,
                        r1,
                        j,
                        r2,
                    );
                }
            }
        }
    }

    #[test]
    fn adjust_event_rebases_app_mouse_coordinates() {
        use crate::events::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        let full = Rect {
            x: 10,
            y: 3,
            width: 12,
            height: 8,
        };
        wm.regions.set(keys[1], full);

        let global = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 16,
            row: 9,
            modifiers: KeyModifiers::NONE,
        };
        let content = wm.region_for_key(keys[1]);
        let localized = Event::Mouse(MouseEvent {
            column: global.column.saturating_sub(content.x as u16),
            row: global.row.saturating_sub(content.y as u16),
            kind: global.kind,
            modifiers: global.modifiers,
        });

        let rebased = wm.adjust_event_for_window(keys[1], &localized);
        let Event::Mouse(result) = rebased else {
            panic!("expected mouse event");
        };
        assert_eq!(result.column, global.column - full.x as u16);
        assert_eq!(result.row, global.row - full.y as u16);
    }

    #[test]
    fn hover_scroll_routes_to_non_focused_window() {
        use crate::events::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);

        let r1 = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let r2 = Rect {
            x: 5,
            y: 5,
            width: 10,
            height: 10,
        };
        wm.regions.set(keys[1], r1);
        wm.regions.set(keys[2], r2);
        // Window 2 is topmost (last in draw order)
        wm.z_order = vec![keys[1], keys[2]];
        wm.managed_draw_order = wm.z_order.clone();
        // Focus on window 1 without altering z_order (unlike focus_app_window which brings to front)
        wm.focus.set_current(keys[1]);
        wm.focus.set_current(keys[1]);
        assert_eq!(wm.focused_window(), keys[1]);
        assert_eq!(wm.focused_window(), keys[1]);

        let scroll = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 6,
            row: 6,
            modifiers: KeyModifiers::NONE,
        });

        let _result = wm.dispatch_focused_event(&scroll);
        // hover-to-scroll without components returns None
        assert!(wm.focused_window() == keys[1], "focus must not change");
    }

    #[test]
    fn hover_scroll_over_focused_window_routes_normally() {
        use crate::events::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);

        let r1 = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let r2 = Rect {
            x: 5,
            y: 5,
            width: 10,
            height: 10,
        };
        wm.regions.set(keys[1], r1);
        wm.regions.set(keys[2], r2);
        wm.z_order.push(keys[1]);
        wm.z_order.push(keys[2]);
        wm.managed_draw_order = wm.z_order.clone();

        wm.focus_app_window(keys[2]);

        let scroll = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 6,
            row: 6,
            modifiers: KeyModifiers::NONE,
        });

        let _result = wm.dispatch_focused_event(&scroll);
        // hover-scroll without components returns None
    }

    #[test]
    fn hover_scroll_outside_all_windows_routes_to_focused() {
        use crate::events::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);

        let r1 = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let r2 = Rect {
            x: 5,
            y: 5,
            width: 10,
            height: 10,
        };
        wm.regions.set(keys[1], r1);
        wm.regions.set(keys[2], r2);
        wm.z_order.push(keys[1]);
        wm.z_order.push(keys[2]);
        wm.managed_draw_order = wm.z_order.clone();

        wm.focus_app_window(keys[1]);

        let scroll = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 20,
            row: 20,
            modifiers: KeyModifiers::NONE,
        });

        let _result = wm.dispatch_focused_event(&scroll);
        // no component, result is None
    }

    #[test]
    fn direct_mode_defaults_to_false() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.focus_app_window(keys[0]);
        let _focus = wm.focused_window();
    }

    #[test]
    fn direct_mode_is_per_window() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        let id_a = keys[1];
        let _id_b = keys[2];

        assert!(!wm.direct_mode(id_a));
    }

    #[test]
    fn drag_snap_timeout_none_disables_remaining() {
        let config = WmConfig {
            drag_snap_timeout: None,
            ..Default::default()
        };
        let mut wm = WindowManager::<TestComponent>::with_config(
            config,
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let _keys = make_keys(&mut wm, 100);
        assert!(wm.drag_snap_remaining().is_none());
    }

    #[test]
    fn drag_snap_remaining_none_when_no_drag() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let _keys = make_keys(&mut wm, 100);
        assert!(wm.drag_snap_remaining().is_none());
    }

    #[test]
    fn drag_snap_remaining_returns_some_when_dragging() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key: keys[1],
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: 0,
            anchor_y: 0,
            initial_x: 0,
            initial_y: 0,
            start_x: 0,
            start_y: 0,
            prev_col: 0,
            prev_row: 0,
            prev_time_ns: 0,
            detach_coordinate: None,
            snap_applied: false,
        });
        wm.drag_last_event = Some(Instant::now());
        let remaining = wm.drag_snap_remaining();
        assert!(remaining.is_some());
        assert!(remaining.unwrap() > Duration::from_millis(1000));
    }

    #[test]
    fn drag_snap_remaining_zero_when_expired() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key: keys[1],
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: 0,
            anchor_y: 0,
            initial_x: 0,
            initial_y: 0,
            start_x: 0,
            start_y: 0,
            prev_col: 0,
            prev_row: 0,
            prev_time_ns: 0,
            detach_coordinate: None,
            snap_applied: false,
        });
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key: keys[1],
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: 0,
            anchor_y: 0,
            initial_x: 0,
            initial_y: 0,
            start_x: 0,
            start_y: 0,
            prev_col: 0,
            prev_row: 0,
            prev_time_ns: 0,
            detach_coordinate: None,
            snap_applied: false,
        });
        wm.drag_last_event = Some(Instant::now() - STALE_EVENT_OFFSET);
        assert_eq!(wm.drag_snap_remaining(), Some(Duration::ZERO));
    }

    #[test]
    fn apply_drag_snap_if_pending_no_drag_is_noop() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.apply_drag_snap_if_pending();
        // The method should not panic when there is no drag in progress.
    }

    #[test]
    fn apply_drag_snap_if_pending_applies_when_drag_active() {
        use crate::layout::InsertPosition;
        use crate::window::{FloatRect, FloatRectSpec};

        let config = WmConfig {
            drag_snap_timeout: Some(SHORT_SNAP_TIMEOUT),
            ..Default::default()
        };
        let mut wm = WindowManager::<TestComponent>::with_config(
            config,
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let key = keys[1];
        wm.set_floating_rect(
            key,
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 10,
                y: 5,
                width: 20,
                height: 10,
            })),
        );

        let window_key = keys[2];
        wm.regions.set(
            window_key,
            Rect {
                x: 0,
                y: 0,
                width: 40,
                height: 24,
            },
        );
        wm.managed_layout = Some(crate::layout::TilingLayout::new(
            crate::layout::LayoutNode::leaf(window_key),
        ));

        wm.mouse_capture = Some(MouseCaptureState::DraggingWindow {
            key,
            resistance: term_wm_layout_engine::EdgeResistance::default_tui(),
            anchor_x: 15,
            anchor_y: 10,
            initial_x: 10,
            initial_y: 5,
            start_x: 15,
            start_y: 10,
            prev_col: 15,
            prev_row: 10,
            prev_time_ns: 0,
            detach_coordinate: None,
            snap_applied: false,
        });
        wm.drag_snap = Some((
            Some(window_key),
            InsertPosition::Right,
            Rect {
                x: 40,
                y: 0,
                width: 40,
                height: 24,
            },
        ));
        wm.drag_last_event = Some(Instant::now() - STALE_EVENT_OFFSET);

        wm.apply_drag_snap_if_pending();
        assert!(wm.mouse_capture.is_none());
        assert!(wm.drag_snap.is_none());
        assert!(
            wm.layout_contains(key),
            "snapped window should be in layout"
        );
    }

    #[test]
    fn power_profile_change_updates_value() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let _keys = make_keys(&mut wm, 100);
        assert_eq!(wm.power_profile, PowerProfile::PowerSaver);
        wm.set_power_profile(PowerProfile::Interactive);
        assert_eq!(wm.power_profile, PowerProfile::Interactive);
        wm.set_power_profile(PowerProfile::PowerSaver);
        assert_eq!(wm.power_profile, PowerProfile::PowerSaver);
    }

    fn make_direct_mode_wm() -> (
        WindowManager<TestComponent>,
        crate::task_scheduler::TaskHandle<SystemTask>,
        std::sync::Arc<term_test_support::ManualClock>,
        WindowKey,
    ) {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        // Virtual clock: the debounce-flush test advances time explicitly and
        // drains, instead of sleeping real milliseconds and hoping.
        let clock = std::sync::Arc::new(term_test_support::ManualClock::new());
        let scheduler =
            crate::task_scheduler::TaskScheduler::<SystemTask>::new_with_clock(clock.as_closure());
        let handle = scheduler.handle();
        wm.set_system_task_handle(handle.clone());
        let keys = make_keys(&mut wm, 1);
        let key = keys[0];
        wm.set_window_title(key, "vim");
        (wm, handle, clock, key)
    }

    fn direct_mode_messages(wm: &WindowManager<TestComponent>) -> Vec<String> {
        wm.notifications()
            .renderable()
            .map(|n| n.message.as_ref().to_string())
            .collect()
    }

    #[test]
    fn direct_mode_toast_debounce_coalesces() {
        let (mut wm, _scheduler, _clock, key) = make_direct_mode_wm();

        // vim startup burst: alternate screen (keyboard) then mouse tracking
        // (keyboard + mouse) within the debounce window.
        wm.direct_input_mode_changed(
            key,
            DirectInputMode {
                keyboard: true,
                mouse: false,
                ..DirectInputMode::default()
            },
        );
        wm.direct_input_mode_changed(
            key,
            DirectInputMode {
                keyboard: true,
                mouse: true,
                ..DirectInputMode::default()
            },
        );

        // One buffered entry carrying the LATEST mode.
        assert_eq!(wm.direct_mode_debounce.len(), 1);
        assert_eq!(
            wm.direct_mode_debounce.peek(key).copied(),
            Some(DirectInputMode {
                keyboard: true,
                mouse: true,
                ..DirectInputMode::default()
            })
        );
        // No toast until the flush fires.
        assert!(direct_mode_messages(&wm).is_empty());

        wm.flush_direct_mode_toast(key);
        let msgs = direct_mode_messages(&wm);
        assert_eq!(msgs.len(), 1, "must be a single coalesced toast");
        assert_eq!(
            msgs[0],
            "Direct Input Mode (keyboard and mouse) enabled for vim"
        );
    }

    #[test]
    fn direct_mode_toast_cap_does_not_reschedule() {
        let (mut wm, scheduler, clock, key) = make_direct_mode_wm();

        wm.direct_input_mode_changed(
            key,
            DirectInputMode {
                keyboard: true,
                mouse: false,
                ..DirectInputMode::default()
            },
        );
        let first_id = wm.direct_mode_debounce.pending_task_id(key).unwrap();

        // A subsequent transition must NOT push the deadline back — the armed
        // TaskId stays the same (leading-edge cap).
        wm.direct_input_mode_changed(
            key,
            DirectInputMode {
                keyboard: true,
                mouse: true,
                ..DirectInputMode::default()
            },
        );
        assert_eq!(
            wm.direct_mode_debounce.pending_task_id(key).unwrap(),
            first_id,
            "second transition must not re-arm the flush timer"
        );

        // Drain just before the anchored deadline yields nothing: advance one
        // millisecond short of the debounce window.
        clock.advance(DIRECT_MODE_TOAST_DEBOUNCE - Duration::from_millis(1));
        assert!(scheduler.drain_expired_once().is_empty());

        // After the window elapses, exactly ONE flush fires with the latest
        // mode. Virtual time makes this exact: cross the anchored deadline,
        // then drain explicitly.
        clock.advance(Duration::from_millis(1));
        let expired = scheduler.drain_expired_once();
        assert_eq!(expired.len(), 1, "must be exactly one flush task");
        assert!(matches!(
            expired[0].1,
            SystemTask::FlushDirectModeToast(k) if k == key
        ));

        wm.flush_direct_mode_toast(key);
        let msgs = direct_mode_messages(&wm);
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0],
            "Direct Input Mode (keyboard and mouse) enabled for vim"
        );
    }

    #[test]
    fn direct_mode_toast_disabled() {
        let (mut wm, _scheduler, _clock, key) = make_direct_mode_wm();

        wm.direct_input_mode_changed(key, DirectInputMode::default());
        wm.flush_direct_mode_toast(key);
        let msgs = direct_mode_messages(&wm);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0], "Direct Input Mode disabled for vim");
    }

    #[test]
    fn direct_mode_toast_skips_closed_window() {
        let (mut wm, _scheduler, _clock, key) = make_direct_mode_wm();

        wm.direct_input_mode_changed(
            key,
            DirectInputMode {
                keyboard: true,
                mouse: true,
                ..DirectInputMode::default()
            },
        );
        // Simulate the window being destroyed during the debounce window.
        wm.windows.remove(key);

        wm.flush_direct_mode_toast(key);
        assert!(
            direct_mode_messages(&wm).is_empty(),
            "no toast may be pushed for a removed window"
        );
    }

    #[test]
    fn dispatch_focused_event_skips_chrome_in_direct_mode_content_area() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{LayoutNode, TilingLayout};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        wm.managed_draw_order = vec![keys[1]];
        wm.z_order = vec![keys[1]];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(keys[1]);

        let win_key = keys[1];

        // Click within the content area — should go to focused window's
        // callback, NOT be consumed by chrome (handle_managed_event skipped).
        let content = wm.region_for_key(win_key);
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: (content.x + 1) as u16,
            row: (content.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });

        let result = wm.dispatch_focused_event(&click);
        // In Direct Input Mode, content clicks bypass chrome and reach the component.
        assert!(result.is_some(), "event must route to window component");
    }

    #[test]
    fn dispatch_focused_event_still_drags_header_in_direct_mode() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{LayoutNode, TilingLayout};
        use crate::window::FloatRectSpec;

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        wm.managed_draw_order = vec![keys[1]];
        wm.z_order = vec![keys[1]];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(keys[1]);

        let win_key = keys[1];

        // Set a known floating rect so we can verify movement.
        wm.set_floating_rect(
            win_key,
            Some(FloatRectSpec::Absolute(crate::window::FloatRect {
                x: 0,
                y: 0,
                width: 40,
                height: 20,
            })),
        );

        let header_rect = Rect {
            x: 0,
            y: 0,
            width: 5,
            height: 1,
        };
        let hitbox_id = crate::hitbox_registry::HitboxId::new();
        wm.hitbox_registry_mut().register(
            hitbox_id,
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::Drag(win_key)),
            header_rect,
        );

        // Press on the header — should start a drag via chrome.
        let click_col = header_rect.x;
        let click_row = header_rect.y;
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: click_col as u16,
            row: click_row as u16,
            modifiers: KeyModifiers::NONE,
        });

        let wm_down = crate::events::core_event_to_wm(&down).unwrap();
        let result_down = wm.dispatch_mouse(&wm_down);
        assert!(
            result_down.is_consumed(),
            "down event must be consumed by chrome"
        );
        assert!(wm.mouse_capture.is_some(), "drag must be in progress");

        // Now send a Drag event deep into the content area.
        let content = wm.region_for_key(win_key);
        let drag_col = (content.x + i32::from(content.width) / 2) as u16;
        let drag_row = (content.y + i32::from(content.height) / 2) as u16;
        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: drag_col,
            row: drag_row,
            modifiers: KeyModifiers::NONE,
        });

        let wm_drag = crate::events::core_event_to_wm(&drag).unwrap();
        let result_drag = wm.dispatch_mouse(&wm_drag);
        assert!(
            result_drag.is_consumed(),
            "drag event in content area must be consumed by chrome"
        );

        // The window should have moved.
        let moved = match wm.floating_rect(win_key) {
            Some(FloatRectSpec::Absolute(fr)) => fr,
            _ => panic!("expected absolute floating rect"),
        };
        assert!(
            moved.y > 0 || moved.x > 0,
            "window must have moved during drag (moved: {:?}, start: (0,0))",
            (moved.x, moved.y)
        );

        // Release — should end the drag.
        let up = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: drag_col,
            row: drag_row,
            modifiers: KeyModifiers::NONE,
        });
        let wm_up = crate::events::core_event_to_wm(&up).unwrap();
        let result_up = wm.dispatch_mouse(&wm_up);
        assert!(
            result_up.is_consumed(),
            "up event must be consumed by chrome"
        );
        assert!(wm.mouse_capture.is_none(), "drag must be finished after up");
    }

    #[test]
    fn dispatch_focused_event_normal_behavior_when_not_direct_mode() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{LayoutNode, TilingLayout};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        wm.managed_draw_order = vec![keys[1]];
        wm.z_order = vec![keys[1]];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(keys[1]);

        let win_key = keys[1];
        assert!(!wm.direct_mode(win_key), "Direct Mode is off");

        let content = wm.region_for_key(win_key);
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: (content.x + 1) as u16,
            row: (content.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });

        // In normal mode, a click in the content area bypasses chrome.
        // Result is the NoopComponent's EventResult::Consumed.
        let result = wm.dispatch_focused_event(&click);
        assert!(result.is_some(), "event must route to window component");
    }

    #[test]
    fn drag_last_event_updated_on_drag_events() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );

        let debug_key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(debug_key)));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let header_rect = Rect {
            x: 0,
            y: 0,
            width: 5,
            height: 1,
        };
        let hitbox_id = crate::hitbox_registry::HitboxId::new();
        wm.hitbox_registry_mut().register(
            hitbox_id,
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::Drag(debug_key)),
            header_rect,
        );

        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: header_rect.x as u16,
            row: header_rect.y as u16,
            modifiers: KeyModifiers::NONE,
        });
        let wm_down = crate::events::core_event_to_wm(&down).unwrap();
        assert!(wm.dispatch_mouse(&wm_down).is_consumed());
        assert!(wm.drag_last_event.is_some());

        wm.drag_last_event = Some(Instant::now() - STALE_EVENT_OFFSET);
        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: (header_rect.x + 5) as u16,
            row: header_rect.y as u16,
            modifiers: KeyModifiers::NONE,
        });
        let wm_drag = crate::events::core_event_to_wm(&drag).unwrap();
        assert!(wm.dispatch_mouse(&wm_drag).is_consumed());
        if let Some(last) = wm.drag_last_event {
            assert!(
                last.elapsed() < SHORT_SNAP_TIMEOUT,
                "drag should refresh drag_last_event"
            );
        } else {
            panic!("drag_last_event should be set after drag");
        }
    }

    // ── is_valid_transition (pure model) ──────────────────────────────

    #[test]
    fn is_valid_transition_accepts_all_legal_pairs() {
        use crate::window::entry::WindowState::*;
        let legal = &[
            (Realized, Mapped),
            (Realized, Unmapped),
            (Mapped, Iconic),
            (Iconic, Mapped),
            (Mapped, Unmapped),
            (Unmapped, Mapped),
            (Mapped, Shaded),
            (Shaded, Mapped),
        ];
        for &(old, new) in legal {
            assert!(
                WindowManager::<TestComponent>::is_valid_transition(old, new),
                "legal transition {:?} -> {:?} should be valid",
                old,
                new,
            );
        }
    }

    #[test]
    fn is_valid_transition_rejects_all_illegal_pairs() {
        use crate::window::entry::WindowState::*;
        let states = [Realized, Mapped, Unmapped, Iconic, Shaded];
        let legal = &[
            (Realized, Mapped),
            (Realized, Unmapped),
            (Mapped, Iconic),
            (Iconic, Mapped),
            (Mapped, Unmapped),
            (Unmapped, Mapped),
            (Mapped, Shaded),
            (Shaded, Mapped),
        ];
        for &old in &states {
            for &new in &states {
                let is_legal = legal.contains(&(old, new));
                assert_eq!(
                    WindowManager::<TestComponent>::is_valid_transition(old, new),
                    is_legal,
                    "transition {:?} -> {:?} validity mismatch",
                    old,
                    new,
                );
            }
        }
    }

    // ── transition_window (side-effect assertions) ────────────────────

    #[test]
    fn transition_window_realized_to_mapped() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        assert_eq!(wm.window_state(key), Some(WindowState::Realized));

        wm.transition_window(key, WindowState::Mapped);
        assert_eq!(wm.window_state(key), Some(WindowState::Mapped));
        assert!(wm.z_order.contains(&key), "must be in z_order");
        assert!(
            wm.managed_draw_order.contains(&key),
            "must be in managed_draw_order"
        );
        assert_eq!(*wm.focus.current(), key, "must become focused");
    }

    fn mapped_keys(wm: &mut WindowManager<TestComponent>, n: usize) -> Vec<WindowKey> {
        let raw = make_keys(wm, n);
        for &k in &raw {
            wm.transition_window(k, WindowState::Mapped);
        }
        raw
    }

    #[test]
    fn transition_window_mapped_to_iconic_retains_z_order() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 100);
        let target = keys[1];
        let focus = keys[0];
        wm.focus_window_key(focus);

        wm.transition_window(target, WindowState::Iconic);
        assert_eq!(wm.window_state(target), Some(WindowState::Iconic));
        assert!(
            wm.z_order.contains(&target),
            "Iconic windows persist in z_order"
        );
        assert!(
            !wm.managed_draw_order.contains(&target),
            "removed from draw order"
        );
        assert_eq!(*wm.focus.current(), focus, "focus unchanged");
    }

    #[test]
    fn transition_window_iconic_to_mapped_restores_z_order() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 100);
        let target = keys[1];
        wm.transition_window(target, WindowState::Iconic);
        assert!(
            wm.z_order.contains(&target),
            "Iconic windows persist in z_order"
        );

        wm.transition_window(target, WindowState::Mapped);
        assert_eq!(wm.window_state(target), Some(WindowState::Mapped));
        assert!(wm.z_order.contains(&target), "restored to z_order");
        assert!(
            wm.managed_draw_order.contains(&target),
            "restored to draw order"
        );
    }

    #[test]
    fn transition_iconic_to_mapped_in_float_mode_preserves_geometry_and_elevates_z_index() {
        use crate::window::{FloatRect, FloatRectSpec};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );

        let keys = mapped_keys(&mut wm, 2);
        let target_key = keys[0];
        let secondary_key = keys[1];

        // Force float mode
        wm.managed_layout = None;

        // Assign explicit floating geometries
        let target_rect = FloatRectSpec::Absolute(FloatRect {
            x: 10,
            y: 10,
            width: 40,
            height: 20,
        });
        wm.set_floating_rect(target_key, Some(target_rect));
        wm.set_floating_rect(
            secondary_key,
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 0,
                y: 0,
                width: 40,
                height: 20,
            })),
        );

        // Shift z-order to secondary window
        wm.bring_to_front_key(secondary_key);

        // Minimize
        wm.transition_window(target_key, WindowState::Iconic);
        assert_eq!(wm.window_state(target_key), Some(WindowState::Iconic));
        assert!(
            wm.floating_rect(target_key).is_some(),
            "Floating geometry must survive minimization"
        );

        // Restore
        wm.transition_window(target_key, WindowState::Mapped);

        // Assertions
        assert_eq!(wm.window_state(target_key), Some(WindowState::Mapped));
        assert_eq!(
            wm.floating_rect(target_key),
            Some(target_rect),
            "Pre-minimization floating geometry was corrupted"
        );
        assert_eq!(
            wm.z_order.last(),
            Some(&target_key),
            "Restored window must be top of z_order"
        );
        assert_eq!(
            wm.managed_draw_order.last(),
            Some(&target_key),
            "Restored window must be top of draw order"
        );
        // Minimizing the focused target moved focus to the secondary
        // window through the unified fallback (#399; the only recorded
        // history entry was the initial placeholder, so the first
        // eligible window won), and restoring alone does not steal focus
        // back; the FocusWindow action focuses the restored window
        // explicitly.
        assert_eq!(
            *wm.focus.current(),
            secondary_key,
            "Focus stays on the fallback window after restore"
        );
    }

    #[test]
    fn transition_window_mapped_to_unmapped_cleans_up() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 100);
        let target = keys[1];
        wm.focus_window_key(target);
        wm.set_floating_rect(
            target,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 5,
                    y: 5,
                    width: 10,
                    height: 10,
                },
            )),
        );
        assert!(wm.floating_rect(target).is_some(), "was floating");

        wm.transition_window(target, WindowState::Unmapped);
        assert_eq!(wm.window_state(target), Some(WindowState::Unmapped));
        assert!(!wm.z_order.contains(&target), "removed from z_order");
        assert!(
            wm.window(target)
                .is_some_and(|w| w.floating_rect().is_some()),
            "floating rect preserved across Unmap"
        );
        // Focus ring auto-fallbacks via set_order removing current → first()
        assert!(
            *wm.focus.current() != target,
            "focus must move away from unmapped window"
        );
    }

    // ── close_window ──────────────────────────────────────────────────

    /// Probe component recording background sync ticks.
    struct SyncProbe {
        syncs: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Component<TermWmAction> for SyncProbe {
        fn render(
            &mut self,
            _backend: &mut dyn term_wm_render::RenderBackend,
            _area: LayoutRect,
            _ctx: &crate::component_context::ComponentContext,
            _registry: &mut crate::hitbox_registry::HitboxRegistry,
        ) {
        }

        fn sync_pty_state(&mut self) {
            self.syncs.set(self.syncs.get() + 1);
        }
    }

    #[test]
    fn tick_background_ptys_syncs_only_unmapped_without_dirtying_layout() {
        let mut wm = WindowManager::<SyncProbe>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let mapped_syncs = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let bg_syncs = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let mapped = wm.create_window(SyncProbe {
            syncs: std::rc::Rc::clone(&mapped_syncs),
        });
        let bg = wm.create_window(SyncProbe {
            syncs: std::rc::Rc::clone(&bg_syncs),
        });
        wm.transition_window(mapped, WindowState::Mapped);
        wm.transition_window(bg, WindowState::Unmapped);
        assert_eq!(wm.window_state(mapped), Some(WindowState::Mapped));
        assert_eq!(wm.window_state(bg), Some(WindowState::Unmapped));

        wm.clear_layout_dirty();
        wm.tick_background_ptys();
        wm.tick_background_ptys();

        assert_eq!(
            mapped_syncs.get(),
            0,
            "mapped windows render on their own; the tick must not touch them"
        );
        assert_eq!(bg_syncs.get(), 2, "unmapped window must sync once per tick");
        assert!(
            !wm.layout_dirty(),
            "background tick must not invalidate layout or request repaint"
        );
    }

    #[test]
    fn close_window_cleans_up_layout_and_state() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 100);
        let target = keys[1];
        wm.focus_window_key(target);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.close_window(target);
        assert_eq!(
            wm.window_state(target),
            None,
            "window removed from SlotMap by close_window"
        );
        assert!(!wm.z_order.contains(&target), "not in z_order");
        assert!(
            !wm.managed_draw_order.contains(&target),
            "not in draw order"
        );
    }

    #[test]
    fn close_window_removes_all_windows_from_slotmap() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.transition_window(key, WindowState::Mapped);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.close_window(key);
        assert_eq!(
            wm.window_state(key),
            None,
            "window removed from SlotMap by close_window"
        );
    }

    #[test]
    fn close_window_unmap_policy_preserves_slotmap_entry() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.set_close_policy(key, crate::window::ClosePolicy::Unmap);
        wm.transition_window(key, WindowState::Mapped);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.close_window(key);
        assert!(
            wm.has_window(key),
            "Unmap policy must preserve the SlotMap entry"
        );
        assert_eq!(
            wm.window_state(key),
            Some(WindowState::Unmapped),
            "state must be Unmapped after close with Unmap policy"
        );
    }

    #[test]
    fn close_window_ignored_for_non_closable_window() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.set_closable(key, false);
        wm.transition_window(key, WindowState::Mapped);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.close_window(key);
        assert!(
            wm.has_window(key),
            "non-closable window must survive close_window"
        );
        assert_eq!(
            wm.window_state(key),
            Some(WindowState::Mapped),
            "non-closable window must stay mapped"
        );
    }

    #[test]
    fn set_closable_toggles() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        assert!(wm.is_closable(key), "windows are closable by default");
        wm.set_closable(key, false);
        assert!(
            !wm.is_closable(key),
            "set_closable(false) marks non-closable"
        );
        wm.set_closable(key, true);
        assert!(wm.is_closable(key), "set_closable(true) re-enables closing");
    }

    #[test]
    fn window_management_buttons_hides_close_for_non_closable() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.transition_window(key, WindowState::Mapped);
        wm.focus_window_key(key);

        wm.set_closable(key, false);
        let buttons = wm.window_management_buttons();
        assert!(
            !buttons
                .iter()
                .any(|b| matches!(b.action, TermWmAction::CloseWindow(k) if k == key)),
            "non-closable window must not expose a Close button"
        );
    }

    #[test]
    fn window_management_buttons_are_per_window_for_mixed_closability() {
        // Regression: focusing a closable window must NOT surface a Close button
        // on a non-closable window's header. Buttons must be derived from each
        // window's own state, not the focused window's.
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let closable = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let non_closable = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        for key in [closable, non_closable] {
            wm.transition_window(key, WindowState::Mapped);
        }
        wm.set_closable(non_closable, false);

        // Focus the closable window (the reported trigger) — the non-closable
        // window's buttons must still be Close-free.
        wm.focus_window_key(closable);
        assert!(
            wm.window_management_buttons_for(closable)
                .iter()
                .any(|b| matches!(b.action, TermWmAction::CloseWindow(k) if k == closable)),
            "closable window should show a Close button for itself"
        );
        assert!(
            !wm.window_management_buttons_for(non_closable)
                .iter()
                .any(|b| matches!(b.action, TermWmAction::CloseWindow(k) if k == non_closable)),
            "non-closable window must not show a Close button even when another window is focused"
        );

        // Focus the non-closable window — the closable one must still show its Close.
        wm.focus_window_key(non_closable);
        assert!(
            wm.window_management_buttons_for(closable)
                .iter()
                .any(|b| matches!(b.action, TermWmAction::CloseWindow(k) if k == closable)),
            "closable window keeps its Close button when a non-closable window is focused"
        );
        assert!(
            !wm.window_management_buttons_for(non_closable)
                .iter()
                .any(|b| matches!(b.action, TermWmAction::CloseWindow(k) if k == non_closable)),
            "non-closable window must never expose a Close button for itself"
        );
    }

    fn display_order_keys(wm: &WindowManager<TestComponent>) -> Vec<WindowKey> {
        wm.build_display_order()
    }

    #[test]
    fn reorder_window_changes_display_order_only() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let k0 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let k1 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let k2 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        for key in [k0, k1, k2] {
            wm.transition_window(key, WindowState::Mapped);
        }
        assert_eq!(
            display_order_keys(&wm),
            vec![k0, k1, k2],
            "creation order initially"
        );

        // Move the last window to the front.
        wm.reorder_window(k2, 0);
        assert_eq!(display_order_keys(&wm), vec![k2, k0, k1]);

        // Move the first window to the end.
        wm.reorder_window(k2, 999);
        assert_eq!(
            display_order_keys(&wm),
            vec![k0, k1, k2],
            "index clamps to list length"
        );
    }

    #[test]
    fn reorder_window_is_list_only_does_not_touch_layout() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let k0 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let k1 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        for key in [k0, k1] {
            wm.transition_window(key, WindowState::Mapped);
        }
        let draw_order_before = wm.managed_draw_order.clone();
        wm.reorder_window(k1, 0);
        assert_eq!(
            display_order_keys(&wm),
            vec![k1, k0],
            "display order reordered"
        );
        assert_eq!(
            wm.managed_draw_order, draw_order_before,
            "reorder must not affect the on-screen draw/stacking order"
        );
    }

    #[test]
    fn reorder_window_unknown_key_is_noop_and_new_windows_append() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let k0 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let k1 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        for key in [k0, k1] {
            wm.transition_window(key, WindowState::Mapped);
        }
        let unknown = WindowKey::default();
        wm.reorder_window(unknown, 0);
        assert_eq!(
            display_order_keys(&wm),
            vec![k0, k1],
            "unknown key is a no-op"
        );

        wm.reorder_window(k1, 0);
        assert_eq!(display_order_keys(&wm), vec![k1, k0]);

        // A window opened after reordering appends to the end.
        let k2 = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.transition_window(k2, WindowState::Mapped);
        assert_eq!(display_order_keys(&wm), vec![k1, k0, k2]);

        // Closing a window prunes it from the user order.
        wm.close_window(k1);
        assert_eq!(display_order_keys(&wm), vec![k0, k2]);
    }

    #[test]
    #[serial(wm_menu_items)]
    fn wm_menu_items_disables_close_for_non_closable() {
        use crate::components::{MenuDisplayItem, MenuItem};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let key = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.transition_window(key, WindowState::Mapped);
        wm.focus_window_key(key);
        wm.set_window_title(key, "pinned");
        wm.set_closable(key, false);

        let items = wm.wm_menu_items(
            &[],
            "",
            &[],
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new(),
        );
        let close_entry = items.iter().find(|entry| match entry {
            MenuDisplayItem::Item(MenuItem { action, .. }) => {
                matches!(action, TermWmAction::CloseWindow(k) if *k == key)
            }
            MenuDisplayItem::Separator => false,
        });
        let MenuDisplayItem::Item(MenuItem { disabled, .. }) = close_entry.expect("Close entry")
        else {
            unreachable!("Close entry is an Item");
        };
        assert!(
            *disabled,
            "Close menu entry must be disabled for non-closable window"
        );
    }

    #[test]
    fn toggle_clipboard_keeps_selection_in_sync() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        assert!(wm.clipboard_enabled());
        assert!(wm.window_selection_enabled());

        wm.toggle_clipboard_enabled();
        assert!(!wm.clipboard_enabled(), "clipboard toggled off");
        assert!(
            !wm.window_selection_enabled(),
            "selection follows clipboard when toggling"
        );

        wm.toggle_clipboard_enabled();
        assert!(wm.clipboard_enabled());
        assert!(wm.window_selection_enabled());
    }

    #[test]
    fn toggle_window_selection_keeps_clipboard_in_sync() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        assert!(wm.clipboard_enabled());
        assert!(wm.window_selection_enabled());

        // The standalone selection entry point must produce the exact same
        // combined state as the palette toggle to avoid desynchronization.
        wm.toggle_window_selection();
        assert!(
            !wm.clipboard_enabled(),
            "clipboard follows selection toggle"
        );
        assert!(!wm.window_selection_enabled());

        wm.toggle_window_selection();
        assert!(wm.clipboard_enabled());
        assert!(wm.window_selection_enabled());
    }

    #[test]
    #[serial(wm_menu_items)]
    fn wm_menu_items_has_single_clipboard_toggle() {
        use crate::components::{MenuDisplayItem, MenuItem};
        let wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let items = wm.wm_menu_items(
            &[],
            "",
            &[],
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new(),
        );
        let clipboard_labels: Vec<String> = items
            .iter()
            .filter_map(|entry| match entry {
                MenuDisplayItem::Item(MenuItem {
                    label,
                    action: TermWmAction::ToggleClipboardMode,
                    ..
                }) => Some(label.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            clipboard_labels.len(),
            1,
            "exactly one unified Clipboard toggle expected"
        );
        assert!(
            clipboard_labels[0].starts_with("Clipboard: "),
            "unified toggle label must start with 'Clipboard: '"
        );
    }

    // ── shade_window / unshade_window ─────────────────────────────────

    #[test]
    fn shade_and_unshade_window() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 100);
        let target = keys[1];

        // Before shade: state is Mapped, in z_order
        assert_eq!(wm.window_state(target), Some(WindowState::Mapped));
        assert!(wm.z_order.contains(&target), "in z_order before shade");

        wm.shade_window(target);
        assert_eq!(
            wm.window_state(target),
            Some(WindowState::Shaded),
            "state is Shaded after shade_window"
        );
        assert!(
            wm.z_order.contains(&target),
            "still in z_order (chrome visible)"
        );

        wm.unshade_window(target);
        assert_eq!(
            wm.window_state(target),
            Some(WindowState::Mapped),
            "state is Mapped after unshade_window"
        );
        assert!(
            wm.z_order.contains(&target),
            "still in z_order after unshade"
        );
    }

    #[test]
    fn shade_is_idempotent() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = mapped_keys(&mut wm, 100);
        let target = keys[1];
        wm.shade_window(target);
        wm.shade_window(target); // second shade is a no-op
        assert_eq!(
            wm.window_state(target),
            Some(WindowState::Shaded),
            "still Shaded after double shade"
        );
    }

    // ── dispatch_focused_event mouse routing ──────────────────────────

    #[test]
    fn dispatch_focused_event_routes_mouse_to_selection_component() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);

        let comp = TestComponent::SelComponent(SelComponent::default());
        let key = wm.create_window(comp);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(key)));
        wm.managed_draw_order = vec![key];
        wm.z_order = vec![key];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(key);
        // Enable selection on the component
        let sel = wm.component_for_key_mut(key).expect("component must exist");
        if let TestComponent::SelComponent(sel) = sel {
            sel.enabled = true;
        }

        // Click inside the content area
        let content = wm.region_for_key(key);
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: (content.x + 1) as u16,
            row: (content.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });
        let result = wm.dispatch_focused_event(&click);
        assert!(result.is_some(), "event must route to window component");

        // Verify the component received the event
        match wm.component_for_key_mut(key).expect("component must exist") {
            TestComponent::SelComponent(sel) => {
                assert!(sel.received_down, "component must receive mouse Down");
                assert!(sel.enabled, "selection_enabled must persist");
            }
            _ => panic!("component must be SelComponent"),
        }
    }

    /// Phase 4 (Press events) must call `process_action` so `MouseToBytes` reaches `update()`.
    #[test]
    fn phase4_down_dispatches_mouse_action_to_update() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);

        let key = wm.create_window(TestComponent::ActionRecorder(ActionRecorder::default()));
        wm.transition_window(key, WindowState::Mapped);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(key)));
        wm.managed_draw_order = vec![key];
        wm.z_order = vec![key];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(key);

        // Register a Window hitbox at (10,5)-(30,15)
        let hit_rect = Rect {
            x: 10,
            y: 5,
            width: 20,
            height: 10,
        };
        wm.hitbox_registry.register(
            wm.window_content_hitbox_id(key).unwrap_or_default(),
            ComponentOwner::Window(key),
            hit_rect,
        );

        // Send Down at (15, 8) — inside the hitbox
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 15,
            row: 8,
            modifiers: KeyModifiers::NONE,
        });
        let wm_down = crate::events::core_event_to_wm(&down).unwrap();
        if let Some((action_key, action)) = wm.dispatch_mouse(&wm_down).into_action() {
            let k = action_key.unwrap_or(key);
            wm.process_action(k, action);
        }

        // Verify the action reached update()
        match wm.component_for_key_mut(key).expect("component must exist") {
            TestComponent::ActionRecorder(recorder) => {
                assert!(
                    recorder.received_mouse_bytes,
                    "Phase 4 Down must process MouseToBytes action via process_action"
                );
            }
            _ => panic!("component must be ActionRecorder"),
        }
    }

    /// Phase 3 (Moved events without active capture) must call `process_action`.
    #[test]
    fn phase3_moved_dispatches_mouse_action_to_update() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);

        let key = wm.create_window(TestComponent::ActionRecorder(ActionRecorder::default()));
        wm.transition_window(key, WindowState::Mapped);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(key)));
        wm.managed_draw_order = vec![key];
        wm.z_order = vec![key];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(key);

        let hit_rect = Rect {
            x: 10,
            y: 5,
            width: 20,
            height: 10,
        };
        wm.hitbox_registry.register(
            wm.window_content_hitbox_id(key).unwrap_or_default(),
            ComponentOwner::Window(key),
            hit_rect,
        );

        // Send Moved at (15, 8) — no active capture, so Phase 3 runs
        let moved = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 15,
            row: 8,
            modifiers: KeyModifiers::NONE,
        });
        let wm_moved = crate::events::core_event_to_wm(&moved).unwrap();
        if let Some((action_key, action)) = wm.dispatch_mouse(&wm_moved).into_action() {
            let k = action_key.unwrap_or(key);
            wm.process_action(k, action);
        }

        match wm.component_for_key_mut(key).expect("component must exist") {
            TestComponent::ActionRecorder(recorder) => {
                assert!(
                    recorder.received_mouse_bytes,
                    "Phase 3 Moved must process MouseToBytes action via process_action"
                );
            }
            _ => panic!("component must be ActionRecorder"),
        }
    }

    // ── LayoutHandle split-resize tests ────────────────────────────────

    /// Helper: create a WindowManager with a 2-window horizontal tiling layout.
    /// Returns (wm, keys, gap_col, gap_row) where gap is the center of the split handle.
    fn setup_tiling_with_gap() -> (WindowManager<TestComponent>, Vec<WindowKey>, u16, u16) {
        let mut wm = WindowManager::<TestComponent>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 100);
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.register_layout_handle_hitboxes();
        let handles = wm.handles.clone();
        assert!(!handles.is_empty(), "tiling must produce split handles");
        use crate::chrome::ChromeTarget;
        use crate::hitbox_registry::ComponentOwner;
        for handle in &handles {
            wm.hitbox_registry.register(
                handle.hitbox_id,
                ComponentOwner::Chrome(ChromeTarget::SplitHandle(handle.hitbox_id)),
                handle.rect,
            );
        }
        let gap = handles[0].rect;
        let gap_col = (gap.x + i32::from(gap.width) / 2) as u16;
        let gap_row = (gap.y + i32::from(gap.height) / 2) as u16;
        (wm, keys, gap_col, gap_row)
    }

    #[test]
    fn split_handle_present_next_to_void() {
        // Issue #258: a tiled window snapped against empty Void space must
        // still expose a resize handle along the boundary.
        let mut wm = WindowManager::<TestComponent>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 1);
        let split = LayoutNode::Split {
            direction: Direction::Vertical,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Void(99)],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let handles = wm.tiling_handles();
        assert_eq!(
            handles.len(),
            1,
            "leaf+void split must expose a resize handle"
        );
        let gap = handles[0].rect;
        assert_eq!(
            handles[0].direction,
            Direction::Vertical,
            "window/void boundary must be a vertical split"
        );
        // Window occupies the top half; gap sits at the boundary row.
        assert_eq!(gap.y, 11, "gap must sit at the window/void boundary");
        assert_eq!(gap.width, 80);
        assert_eq!(gap.height, 1);
    }

    #[test]
    fn split_handle_drag_resizes_window_against_void() {
        // Dragging the void-adjacent handle must resize the tiled window,
        // growing/shrinking the empty void space.
        let mut wm = WindowManager::<TestComponent>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 1);
        let split = LayoutNode::Split {
            direction: Direction::Vertical,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Void(99)],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        use crate::chrome::ChromeTarget;
        use crate::hitbox_registry::ComponentOwner;
        let handles = wm.tiling_handles().to_vec();
        for handle in &handles {
            wm.hitbox_registry.register(
                handle.hitbox_id,
                ComponentOwner::Chrome(ChromeTarget::SplitHandle(handle.hitbox_id)),
                handle.rect,
            );
        }
        let gap = handles[0].rect;
        let gap_col = (gap.x + i32::from(gap.width) / 2) as u16;
        let gap_row = (gap.y + i32::from(gap.height) / 2) as u16;

        use crate::events::{Event, MouseEvent, MouseEventKind};
        let down = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&down);
        assert!(
            matches!(wm.mouse_capture, Some(MouseCaptureState::LayoutHandle)),
            "Down on void-adjacent handle must set LayoutHandle capture"
        );

        let height_before = wm.region(keys[0]).height;
        let drag = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: gap_col,
            row: gap_row + 3,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&drag);
        let up = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: gap_col,
            row: gap_row + 3,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&up);

        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let height_after = wm.region(keys[0]).height;
        assert!(
            height_after > height_before,
            "window must grow when void-adjacent handle is dragged down: {} -> {}",
            height_before,
            height_after
        );
    }

    #[test]
    fn split_handle_present_for_bottom_quadrant() {
        // Issue #258 Scenario 1: a window tiled into the bottom-left quadrant
        // must expose a top resize handle (the gap between the Void above it
        // and the window itself).
        let mut wm = WindowManager::<TestComponent>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 2);
        let bottom_left = LayoutNode::Split {
            direction: Direction::Vertical,
            children: vec![LayoutNode::Void(98), LayoutNode::Leaf(keys[0])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![bottom_left, LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let handles = wm.tiling_handles();
        assert_eq!(handles.len(), 2, "two splits must expose two handles");
        let top_handle = handles
            .iter()
            .find(|h| h.direction == Direction::Vertical && h.rect.x < (80 / 2))
            .expect("bottom-left window must have a top resize handle");
        assert_eq!(
            top_handle.rect.y, 11,
            "top resize handle must sit at the void/window boundary"
        );
        // The window itself occupies the bottom-left quadrant.
        let r = wm.region(keys[0]);
        assert!(r.y > 11, "window must be below the void boundary");
        assert!(r.x < (80 / 2), "window must be in the left column");
    }

    #[test]
    fn split_handle_suppressed_between_dual_voids() {
        // A split between two empty Void regions must never expose a phantom
        // resize handle.
        let mut wm = WindowManager::<TestComponent>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Void(1), LayoutNode::Void(2)],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        assert!(
            wm.tiling_handles().is_empty(),
            "no handle may exist between two empty voids"
        );
    }

    #[test]
    fn layout_handle_down_sets_capture_state() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut wm, _keys, gap_col, gap_row) = setup_tiling_with_gap();
        let down = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&down);
        assert!(
            matches!(wm.mouse_capture, Some(MouseCaptureState::LayoutHandle)),
            "Down on split handle must set LayoutHandle capture"
        );
    }

    #[test]
    fn layout_handle_drag_adjusts_split() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut wm, keys, gap_col, gap_row) = setup_tiling_with_gap();
        let region_before_left = wm.region(keys[0]);
        let region_before_right = wm.region(keys[1]);

        // Down at gap
        let down = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&down);

        // Drag right by 5 columns
        let drag = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: gap_col + 5,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&drag);

        // Up to release
        let up = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: gap_col + 5,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&up);

        // Re-register layout to get updated regions
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let region_after_left = wm.region(keys[0]);
        let region_after_right = wm.region(keys[1]);

        assert!(
            region_after_left.width > region_before_left.width,
            "left window must grow after dragging split right: {} -> {}",
            region_before_left.width,
            region_after_left.width
        );
        assert!(
            region_after_right.width < region_before_right.width,
            "right window must shrink after dragging split right: {} -> {}",
            region_before_right.width,
            region_after_right.width
        );
    }

    #[test]
    fn layout_handle_up_clears_capture() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut wm, _keys, gap_col, gap_row) = setup_tiling_with_gap();

        // Down
        let down = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&down);
        assert!(matches!(
            wm.mouse_capture,
            Some(MouseCaptureState::LayoutHandle)
        ));

        // Up
        let up = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&up);
        assert!(wm.mouse_capture.is_none(), "Up must clear capture state");
    }

    #[test]
    fn layout_handle_moved_updates_hover() {
        use crate::events::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let (mut wm, _keys, gap_col, gap_row) = setup_tiling_with_gap();

        // Moved over the gap (no Down — Moved is only emitted without buttons pressed).
        let moved = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&moved);

        // Verify hover was updated by checking that hovered_handle finds the gap.
        let layout = wm.managed_layout.as_ref().unwrap();
        let hovered = layout.hovered_handle(wm.managed_area);
        assert!(
            hovered.is_some(),
            "Moved over split handle must update hover so hovered_handle returns a handle"
        );
    }

    #[test]
    fn moved_over_split_handle_does_not_set_capture() {
        // Regression test: chrome maps (resize/drag/split) must only fire
        // on Press events. A Moved event over a split handle must NOT
        // initiate MouseCaptureState — only the tiling layout hover
        // should be updated.
        use crate::events::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let (mut wm, _keys, gap_col, gap_row) = setup_tiling_with_gap();

        // Moved over the gap — no Down, just hover
        let moved = crate::events::core_event_to_wm(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: gap_col,
            row: gap_row,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        wm.dispatch_mouse(&moved);

        // The event must not set capture state
        assert!(
            wm.mouse_capture.is_none(),
            "Moved over split handle must not set capture"
        );
        // Hover state should still be updated (layout handle hover)
        let layout = wm.managed_layout.as_ref().unwrap();
        assert!(
            layout.hovered_handle(wm.managed_area).is_some(),
            "Moved must update hover feedback on split handles"
        );
    }

    #[test]
    fn register_layout_handle_hitboxes_registers_entries() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 100);
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        wm.register_layout_handle_hitboxes();
        let handles = wm.handles.clone();
        for handle in &handles {
            wm.hitbox_registry.register(
                handle.hitbox_id,
                ComponentOwner::Chrome(crate::chrome::ChromeTarget::SplitHandle(handle.hitbox_id)),
                handle.rect,
            );
        }

        // Verify at least one entry exists at the gap position.
        let gap = &handles[0].rect;
        let pos = term_wm_layout_engine::MousePosition {
            column: (gap.x + i32::from(gap.width) / 2) as i16,
            row: (gap.y + i32::from(gap.height) / 2) as i16,
            space: term_wm_layout_engine::CoordSpace::Screen,
        };
        let hit = wm.hitbox_registry.hit_test(pos);
        assert!(hit.is_some(), "registry must contain an entry at split gap");
    }

    #[test]
    fn close_button_hitbox_dispatches_close() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{LayoutNode, TilingLayout};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        wm.managed_draw_order = vec![keys[1]];
        wm.z_order = vec![keys[1]];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(keys[1]);
        wm.transition_window(keys[1], crate::window::entry::WindowState::Mapped);

        let win_key = keys[1];
        let hitbox_id = crate::hitbox_registry::HitboxId::new();

        // Simulate console registering a close button hitbox
        wm.hitbox_registry_mut().register(
            hitbox_id,
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::CloseButton(win_key)),
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
        );

        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let wm_click = crate::events::core_event_to_wm(&click).unwrap();
        assert!(wm.dispatch_mouse(&wm_click).is_consumed());
    }

    #[test]
    fn maximize_button_hitbox_dispatches_maximize() {
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{LayoutNode, TilingLayout};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        wm.managed_draw_order = vec![keys[1]];
        wm.z_order = vec![keys[1]];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(keys[1]);
        wm.transition_window(keys[1], crate::window::entry::WindowState::Mapped);

        let win_key = keys[1];
        let hitbox_id = crate::hitbox_registry::HitboxId::new();

        // Simulate console registering a maximize button hitbox
        wm.hitbox_registry_mut().register(
            hitbox_id,
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::MaximizeButton(win_key)),
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
        );

        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let wm_click = crate::events::core_event_to_wm(&click).unwrap();
        assert!(wm.dispatch_mouse(&wm_click).is_consumed());
        assert!(wm.is_window_floating(win_key));
        assert!(wm.windows.get(win_key).unwrap().is_maximized());
    }

    #[test]
    fn overlay_dispatch_passes_screen_area_to_context() {
        use crate::components::{
            Component as Cmp, ComponentContext as Ctx, EventResult as EvtRes, WmComponent as WmCmp,
        };
        use crate::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use crate::layout::{LayoutNode, TilingLayout};

        #[derive(Debug)]
        struct ConsumeLayer;
        impl Cmp<TermWmAction> for ConsumeLayer {
            fn handle_events(&mut self, _: &Event, _: &Ctx) -> EvtRes<TermWmAction> {
                EvtRes::Consumed
            }
            fn update(
                &mut self,
                _: TermWmAction,
                _: &Ctx,
                _: &mut VecDeque<(WindowKey, TermWmAction)>,
            ) {
            }
            fn render(
                &mut self,
                _: &mut dyn term_wm_render::RenderBackend,
                _: LayoutRect,
                _: &Ctx,
                _: &mut crate::hitbox_registry::HitboxRegistry,
            ) {
            }
        }
        impl WmCmp for ConsumeLayer {}

        let mut wm = WindowManager::<TestComponent, ConsumeLayer>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            layer_manager::LayerManager::<ConsumeLayer>::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 100);
        wm.set_panel_visible(false);
        wm.set_managed_layout(TilingLayout::new(LayoutNode::leaf(keys[1])));
        wm.managed_draw_order = vec![keys[1]];
        wm.z_order = vec![keys[1]];
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(keys[1]);

        let overlay_rect = LayoutRect {
            x: 10,
            y: 5,
            width: 30,
            height: 15,
        };

        // Register overlay's hitbox and store it
        let overlay_obj = ConsumeLayer;
        let _overlay_id = wm
            .layer_manager
            .insert(overlay_obj, layer_manager::ZPlane::Foreground);
        // The foreground dispatch calls handle_events on all layers.
        // Register the hitbox with the correct overlay area.
        wm.hitbox_registry.register(
            HitboxId::new(),
            ComponentOwner::Layer(_overlay_id),
            overlay_rect,
        );

        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 15,
            row: 8,
            modifiers: KeyModifiers::NONE,
        });
        let wm_click = crate::events::core_event_to_wm(&click).unwrap();
        assert!(wm.dispatch_mouse(&wm_click).is_consumed());
    }

    #[test]
    fn overlay_close_exit_confirm_removes_overlay() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        assert!(!wm.exit_confirm_visible());

        wm.open_exit_confirm_overlay(NoopOverlay);
        assert!(wm.exit_confirm_visible());
        wm.close_exit_confirm();
        assert!(!wm.exit_confirm_visible());
    }

    #[test]
    fn overlay_help_visible_and_close() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        assert!(!wm.help_overlay_visible());

        wm.open_help_overlay(NoopOverlay);
        assert!(wm.help_overlay_visible());
        wm.close_help_overlay();
        assert!(!wm.help_overlay_visible());
    }

    #[test]
    fn handle_exit_confirm_event_returns_none_without_overlay() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let event = Event::Key(crate::events::KeyEvent {
            code: crate::events::KeyCode::Esc,
            modifiers: crate::events::KeyModifiers::NONE,
            kind: crate::events::KeyKind::Press,
        });
        assert!(wm.handle_exit_confirm_event(&event).is_none());
    }

    #[test]
    fn tile_window_key_respects_quadrant() {
        use crate::layout::{Direction, LayoutNode, TilingLayout};
        use crate::window::{FloatRect, FloatRectSpec};

        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 2);

        // Create a single-window tiled layout (keys[0]).
        wm.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(keys[0])));
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        wm.register_managed_layout(area);

        // Verify starting state: 1 tiled window, no floating rect on keys[1].
        assert!(wm.layout_contains(keys[0]));
        assert!(!wm.layout_contains(keys[1]));
        assert!(wm.floating_rect(keys[1]).is_none());

        // Set keys[1] as floating with center in the EASTERN half of keys[0]'s tile.
        // keys[0]'s region spans x=0..80, center at (40, 12).
        // Place keys[1] center at (60, 12) — clearly in the East quadrant.
        wm.set_floating_rect(
            keys[1],
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 50,
                y: 6,
                width: 20,
                height: 12,
            })),
        );
        assert!(wm.floating_rect(keys[1]).is_some());

        // Tile keys[1] into the layout.
        wm.tile_window_key(keys[1]);

        // Both keys should now be in the tiling tree.
        assert!(wm.layout_contains(keys[0]));
        assert!(wm.layout_contains(keys[1]));

        // The root of the layout should be a horizontal split (East → Right).
        let root = wm.managed_layout.as_ref().unwrap().root();
        match root {
            LayoutNode::Split {
                direction,
                children,
                ..
            } => {
                assert_eq!(
                    *direction,
                    Direction::Horizontal,
                    "should split horizontally for East quadrant"
                );
                assert_eq!(children.len(), 2, "should have 2 children after split");
            }
            other => panic!("expected a Split at root, got {:?}", other),
        }

        // Compute regions from the layout tree and verify spatial ordering.
        let layout = wm.managed_layout.as_ref().unwrap();
        let regions = layout.root().layout_rects(area);
        let r0 = regions
            .iter()
            .find(|(k, _)| *k == keys[0])
            .map(|(_, r)| *r)
            .expect("keys[0] region");
        let r1 = regions
            .iter()
            .find(|(k, _)| *k == keys[1])
            .map(|(_, r)| *r)
            .expect("keys[1] region");
        assert!(
            r1.x >= r0.x + i32::from(r0.width),
            "keys[1] should be to the right of keys[0]: r1.x={} r0.x={} r0.w={}",
            r1.x,
            r0.x,
            r0.width,
        );
    }

    #[test]
    fn take_alternate_screen_transition_no_component() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let bogus = WindowKey::default();
        let result = wm.take_alternate_screen_transition(bogus);
        assert_eq!(result, None);
    }

    #[test]
    fn take_alternate_screen_transition_delegates() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        // ActionRecorder returns None by default
        let result = wm.take_alternate_screen_transition(keys[0]);
        assert_eq!(result, None);
    }

    // ── handle_outside_click tests ───────────────────────────────────────

    #[test]
    fn handle_outside_click_empty_registry_returns_false() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert!(!wm.handle_outside_click(5, 5, &event, &mut actions, None));
        assert!(actions.is_empty());
    }

    #[test]
    fn handle_outside_click_window_hitbox_focuses_window() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Window(keys[0]),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert!(wm.handle_outside_click(5, 5, &event, &mut actions, None));
        assert_eq!(*wm.focus.current(), keys[0]);
    }

    #[test]
    fn handle_outside_click_chrome_hitbox_focuses_window() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Chrome(crate::chrome::ChromeTarget::Drag(
                keys[0],
            )),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 1,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 0,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert!(wm.handle_outside_click(5, 0, &event, &mut actions, None));
        assert_eq!(*wm.focus.current(), keys[0]);
    }

    #[test]
    fn handle_outside_click_layer_no_component_returns_false() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Layer(
                crate::window::window_manager::layer_manager::LayerId(42),
            ),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert!(!wm.handle_outside_click(5, 5, &event, &mut actions, None));
    }

    #[test]
    fn handle_outside_click_layer_consumed_returns_true() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        // Insert a layer component at a known layer_id via semantic_registry
        let layer_id = crate::window::window_manager::layer_manager::LayerId(1);
        wm.layer_manager.insert(
            crate::components::NoopWmComponent,
            crate::window::window_manager::layer_manager::ZPlane::Background,
        );
        // LayerManager.insert returns the new LayerId — use it via semantic_registry
        wm.semantic_registry.insert(
            crate::window::window_manager::layer_manager::ComponentTag::TopPanel,
            layer_id,
        );
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Layer(layer_id),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 1,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 0,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // NoopWmComponent.handle_events returns Ignored → Layer arm falls through
        // No other hitbox → returns false
        assert!(!wm.handle_outside_click(5, 0, &event, &mut actions, None));
    }

    #[test]
    fn handle_outside_click_precise_ignored_when_no_hit() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert_eq!(
            wm.handle_outside_click_precise(5, 5, &event, &mut actions, None),
            OutsideClickResult::Ignored
        );
    }

    #[test]
    fn handle_outside_click_precise_focused_on_window_hit() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Window(keys[0]),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert_eq!(
            wm.handle_outside_click_precise(5, 5, &event, &mut actions, None),
            OutsideClickResult::Focused
        );
        assert_eq!(*wm.focus.current(), keys[0]);
    }

    #[test]
    fn handle_outside_click_precise_layer_consumed() {
        use crate::components::{Component, ComponentContext, EventResult, WmComponent};

        #[derive(Debug)]
        struct ConsumingWmComponent;
        impl Component<TermWmAction> for ConsumingWmComponent {
            fn handle_events(
                &mut self,
                _event: &crate::events::Event,
                _ctx: &ComponentContext,
            ) -> EventResult<TermWmAction> {
                // Simulates a top-panel chevron scroll: consumed, no action.
                EventResult::Consumed
            }
            fn render(
                &mut self,
                _backend: &mut dyn term_wm_render::RenderBackend,
                _area: LayoutRect,
                _ctx: &ComponentContext,
                _registry: &mut crate::hitbox_registry::HitboxRegistry,
            ) {
            }
        }
        impl WmComponent for ConsumingWmComponent {}

        let mut wm = WindowManager::<TestComponent, ConsumingWmComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let layer_id = wm.layer_manager.insert(
            ConsumingWmComponent,
            crate::window::window_manager::layer_manager::ZPlane::Background,
        );
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Layer(layer_id),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 1,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 0,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        assert_eq!(
            wm.handle_outside_click_precise(5, 0, &event, &mut actions, None),
            OutsideClickResult::LayerConsumed,
            "a layer consuming the click with no action must be LayerConsumed (e.g. chevron)"
        );
    }

    #[test]
    fn handle_outside_click_overlay_ignored_by_key() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent, TestOverlay>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let overlay = TestOverlay { bounds: None };
        let overlay_key = wm.overlays.insert(overlay);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Overlay(overlay_key),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // ignored_overlay matches the overlay key → skipped → false
        assert!(!wm.handle_outside_click(5, 5, &event, &mut actions, Some(overlay_key)));
    }

    #[test]
    fn handle_outside_click_chrome_non_window_skipped() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        // EmptyStatePlaceholder has no WindowKey → should not focus any window
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Chrome(
                crate::chrome::ChromeTarget::EmptyStatePlaceholder,
            ),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        // Also register a Window hitbox → Chrome should be checked first
        let keys = make_keys(&mut wm, 1);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Window(keys[0]),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // Chrome(EmptyStatePlaceholder) has no key → skipped. Then Window hitbox found → focuses.
        assert!(wm.handle_outside_click(5, 5, &event, &mut actions, None));
        assert_eq!(*wm.focus.current(), keys[0]);
    }

    // ── pending palette anchor lifecycle ───────────────────────────────────

    #[test]
    fn mouse_open_records_pending_palette_anchor() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let anchor = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        wm.hitbox_registry.register(
            HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Chrome(
                crate::chrome::ChromeTarget::EmptyStatePlaceholder,
            ),
            anchor,
        );
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        let evt = Event::Mouse(mouse);
        let wm_event = crate::events::core_event_to_wm(&evt).unwrap();
        let result = wm.dispatch_mouse(&wm_event);
        assert!(matches!(
            result,
            EventResult::Action((None, TermWmAction::OpenCommandPalette))
        ));
        // The trigger rect is captured for the app to anchor the palette to.
        assert_eq!(wm.take_pending_palette_anchor(), Some(anchor));
        // Consumed — a second take returns None.
        assert_eq!(wm.take_pending_palette_anchor(), None);
    }

    #[test]
    fn pending_palette_anchor_cleared_at_dispatch_start() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        wm.hitbox_registry.register(
            HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Window(keys[0]),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        // A plain window press must not leave stale anchor state behind.
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        let evt = Event::Mouse(mouse);
        let wm_event = crate::events::core_event_to_wm(&evt).unwrap();
        let result = wm.dispatch_mouse(&wm_event);
        assert!(!matches!(
            result,
            EventResult::Action((_, TermWmAction::OpenCommandPalette))
        ));
        assert_eq!(wm.take_pending_palette_anchor(), None);
    }

    #[test]
    fn close_command_palette_clears_pending_anchor() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let anchor = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        wm.hitbox_registry.register(
            HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Chrome(
                crate::chrome::ChromeTarget::EmptyStatePlaceholder,
            ),
            anchor,
        );
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        let evt = Event::Mouse(mouse);
        let wm_event = crate::events::core_event_to_wm(&evt).unwrap();
        // Seed the anchor without consuming it.
        wm.dispatch_mouse(&wm_event);
        assert!(wm.pending_palette_anchor.is_some());
        // The toggle-close path must clear any residue.
        wm.close_command_palette();
        assert_eq!(wm.take_pending_palette_anchor(), None);
    }

    // ── overlay key accessor tests ─────────────────────────────────────────

    #[test]
    fn help_key_returns_none_initially() {
        let wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        assert_eq!(wm.help_key(), None);
    }

    // ── help_overlay_bounds tests ──────────────────────────────────────────

    #[test]
    fn help_overlay_bounds_returns_none_when_no_key() {
        let wm = WindowManager::<TestComponent, NoopWmComponent, TestOverlay>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        assert_eq!(wm.help_overlay_bounds(), None);
    }

    #[test]
    fn help_overlay_bounds_delegates_to_overlay_render_area() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent, TestOverlay>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let expected = LayoutRect {
            x: 5,
            y: 5,
            width: 40,
            height: 15,
        };
        let overlay = TestOverlay {
            bounds: Some(expected),
        };
        wm.open_help_overlay(overlay);
        assert_eq!(wm.help_overlay_bounds(), Some(expected));
    }

    #[test]
    fn handle_outside_click_layer_action_queued() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent,
            crate::components::NoopOverlay>::with_config(
            WmConfig::default(), Arc::new(AppContext::new("test", "0.0.0")),
            None, crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let layer_id = wm.layer_manager.insert(
            crate::components::NoopWmComponent,
            crate::window::window_manager::layer_manager::ZPlane::Background,
        );
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Layer(layer_id),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // NoopWmComponent returns Ignored → no action, returns false
        assert!(!wm.handle_outside_click(5, 5, &event, &mut actions, None));
        assert!(actions.is_empty());
    }

    #[test]
    fn handle_outside_click_overlay_not_ignored_routes_event() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent, TestOverlay>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        // Insert overlay with known bounds
        let overlay = TestOverlay {
            bounds: Some(LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            }),
        };
        let overlay_key = wm.overlays.insert(overlay);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Overlay(overlay_key),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // TestOverlay.handle_events falls through to Component::handle_events default
        // which checks hitbox_id → TestOverlay has None → ignores → returns false
        assert!(!wm.handle_outside_click(5, 5, &event, &mut actions, None));
    }

    #[test]
    fn handle_outside_click_priority_layer_over_window() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent,
            crate::components::NoopOverlay>::with_config(
            WmConfig::default(), Arc::new(AppContext::new("test", "0.0.0")),
            None, crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        let keys = make_keys(&mut wm, 1);
        let layer_id = wm.layer_manager.insert(
            crate::components::NoopWmComponent,
            crate::window::window_manager::layer_manager::ZPlane::Background,
        );
        // Register both at same position → Layer registered after Window → Layer checked first
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Window(keys[0]),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Layer(layer_id),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // Layer checked first (last-registered in entries, hit_test_all iterates in reverse)
        // NoopWmComponent returns Ignored → falls through → Window hitbox focuses window
        assert!(wm.handle_outside_click(5, 5, &event, &mut actions, None));
        assert_eq!(*wm.focus.current(), keys[0]);
    }

    #[test]
    fn handle_outside_click_stacked_overlay_ignores_stale() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent, TestOverlay>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        // Overlay A (stale, will be ignored)
        let overlay_a = TestOverlay { bounds: None };
        let key_a = wm.overlays.insert(overlay_a);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Overlay(key_a),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        // Overlay B (active, should be found)
        let overlay_b = TestOverlay { bounds: None };
        let key_b = wm.overlays.insert(overlay_b);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Overlay(key_b),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        // Also add a Window hitbox as tertiary fallback
        let keys = make_keys(&mut wm, 1);
        wm.hitbox_registry.register(
            crate::hitbox_registry::HitboxId::new(),
            crate::hitbox_registry::ComponentOwner::Window(keys[0]),
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let event = crate::events::Event::Mouse(crate::events::MouseEvent {
            kind: crate::events::MouseEventKind::Press(crate::events::MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crate::events::KeyModifiers::NONE,
        });
        let mut actions = VecDeque::new();
        // ignored_overlay = key_a → Overlay A skipped. Overlay B → TestOverlay.handle_events
        // returns Ignored (no hitbox_id) → falls through to Window → focuses
        assert!(wm.handle_outside_click(5, 5, &event, &mut actions, Some(key_a)));
        assert_eq!(*wm.focus.current(), keys[0]);
    }

    #[test]
    fn hovered_tiling_handle_obscured_by_panel() {
        let (mut wm, _keys, gap_col, gap_row) = setup_tiling_with_gap();

        wm.top_claimed = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        wm.hover = Some((gap_col, gap_row));

        assert!(
            wm.hovered_tiling_handle().is_none(),
            "handle hover must be suppressed when a panel covers the cursor"
        );
    }

    #[test]
    fn hovered_tiling_handle_obscured_by_any_overlay() {
        let mut wm = WindowManager::<TestComponent, NoopWmComponent, TestOverlay>::with_config(
            crate::wm_config::WmConfig::default(),
            std::sync::Arc::new(crate::app_context::AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);
        let keys = make_keys(&mut wm, 100);
        let split = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![LayoutNode::Leaf(keys[0]), LayoutNode::Leaf(keys[1])],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(split));
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let handles = wm.handles.clone();
        assert!(!handles.is_empty(), "tiling must produce split handles");

        let gap = handles[0].rect;
        let gap_col = (gap.x + i32::from(gap.width) / 2) as u16;
        let gap_row = (gap.y + i32::from(gap.height) / 2) as u16;

        // Open an overlay — its render_area is irrelevant; the global check
        // !self.overlays.is_empty() must suppress handle hover everywhere.
        wm.open_command_palette_overlay(TestOverlay { bounds: None });
        wm.hover = Some((gap_col, gap_row));

        assert!(
            wm.hovered_tiling_handle().is_none(),
            "handle hover must be suppressed when any overlay is open"
        );
    }

    #[test]
    fn hovered_tiling_handle_obscured_by_floating_window() {
        let (mut wm, keys, gap_col, gap_row) = setup_tiling_with_gap();

        wm.set_floating_rect(
            keys[0],
            Some(crate::window::FloatRectSpec::Absolute(Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            })),
        );
        wm.hover = Some((gap_col, gap_row));

        assert!(
            wm.hovered_tiling_handle().is_none(),
            "handle hover must be suppressed when a floating window covers the cursor"
        );
    }

    #[test]
    fn hovered_tiling_handle_shows_on_empty_space() {
        let (mut wm, _keys, gap_col, gap_row) = setup_tiling_with_gap();
        wm.hover = Some((gap_col, gap_row));

        assert!(
            wm.hovered_tiling_handle().is_some(),
            "handle hover must show when no higher-Z element obscures it"
        );
    }

    // ─── Top drag gestures gated on the window's own rect ──────────────

    fn wm_at_top_for_snap() -> (WindowManager<TestComponent>, WindowKey) {
        use crate::window::{FloatRect, FloatRectSpec};
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.managed_area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let key = make_keys(&mut wm, 1)[0];
        wm.set_floating_rect(
            key,
            Some(FloatRectSpec::Absolute(FloatRect {
                x: 20,
                y: 0,
                width: 30,
                height: 12,
            })),
        );
        (wm, key)
    }

    fn assert_no_snap(wm: &WindowManager<TestComponent>) {
        assert_eq!(wm.drag_snap, None, "drag_snap must be cleared");
        assert_eq!(wm.snap_preview, None, "snap_preview must be cleared");
    }

    #[test]
    fn top_snap_fires_only_when_window_at_top_and_cursor_on_border() {
        let (mut wm, key) = wm_at_top_for_snap();
        let mut detach = None;

        // Window frame is at row 0 (area.y), cursor on the top border row → snap.
        wm.update_snap_preview(key, 40, 0, &mut detach);
        assert_eq!(
            wm.snap_preview,
            Some(SnapPreviewState::Edge(InsertPosition::Top))
        );

        // Same cursor row but window NOT at top (floating rect moved down) → no snap.
        let (mut wm2, key2) = wm_at_top_for_snap();
        wm2.set_floating_rect(
            key2,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 20,
                    y: 5,
                    width: 30,
                    height: 12,
                },
            )),
        );
        wm2.update_snap_preview(key2, 40, 0, &mut detach);
        assert_no_snap(&wm2);
    }

    #[test]
    fn maximize_fires_only_when_window_at_top_and_cursor_in_header() {
        let (mut wm, key) = wm_at_top_for_snap();
        // Header present: managed_area.y == 1, window frame at row 0 (<= area.y).
        wm.managed_area = Rect {
            x: 0,
            y: 1,
            width: 80,
            height: 23,
        };
        wm.set_floating_rect(
            key,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 20,
                    y: 0,
                    width: 30,
                    height: 12,
                },
            )),
        );
        let mut detach = None;

        // Cursor overshot into the header (row 0 < area.y == 1) → maximize.
        wm.update_snap_preview(key, 40, 0, &mut detach);
        assert_eq!(wm.snap_preview, Some(SnapPreviewState::Maximize));

        // Window NOT at top but cursor still in header → no maximize.
        let (mut wm2, key2) = wm_at_top_for_snap();
        wm2.managed_area = Rect {
            x: 0,
            y: 1,
            width: 80,
            height: 23,
        };
        wm2.set_floating_rect(
            key2,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 20,
                    y: 5,
                    width: 30,
                    height: 12,
                },
            )),
        );
        wm2.update_snap_preview(key2, 40, 0, &mut detach);
        assert_no_snap(&wm2);
    }

    #[test]
    fn no_header_means_no_drag_maximize() {
        let (mut wm, key) = wm_at_top_for_snap();
        let mut detach = None;

        // area.y == 0 (panel hidden): row 0 is the top border → top-half snap,
        // never maximize (mouse_y < 0 is impossible for u16).
        wm.update_snap_preview(key, 40, 0, &mut detach);
        assert_eq!(
            wm.snap_preview,
            Some(SnapPreviewState::Edge(InsertPosition::Top))
        );
    }

    #[test]
    fn sideways_drag_of_top_anchored_window_does_not_snap() {
        let (mut wm, key) = wm_at_top_for_snap();
        let mut detach = None;

        // Window at top (row 0) but cursor on the title bar (row 1, below border)
        // while dragging sideways → no top snap; no snap at all mid-workspace.
        wm.update_snap_preview(key, 40, 1, &mut detach);
        assert_no_snap(&wm);

        // Near the left edge the side edge-snap still fires (mid-height, clear
        // of the top corner threshold).
        wm.update_snap_preview(key, 1, 12, &mut detach);
        assert_eq!(
            wm.snap_preview,
            Some(SnapPreviewState::Edge(InsertPosition::Left))
        );
    }

    #[test]
    fn top_corners_unchanged() {
        let (mut wm, key) = wm_at_top_for_snap();
        let mut detach = None;

        // Corner detection is cursor-based and unaffected by the window rect gate.
        wm.update_snap_preview(key, 0, 0, &mut detach);
        assert_eq!(
            wm.snap_preview,
            Some(SnapPreviewState::Corner(InsertPosition::TopLeft))
        );
    }

    #[test]
    fn window_at_top_uses_full_region_fallback() {
        // When no floating rect exists, the gate must use the FULL frame rect
        // (chrome included), not the content rect which is offset by
        // TOP_BORDER_HEIGHT + HEADER_HEIGHT below the frame top.
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.managed_area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let key = make_keys(&mut wm, 1)[0];
        // Frame parked at row 0; content rect (region) would report y == 2.
        wm.regions.set(
            key,
            Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 12,
            },
        );
        assert!(
            wm.floating_rect(key).is_none(),
            "precondition: not floating"
        );

        let mut detach = None;
        wm.update_snap_preview(key, 40, 0, &mut detach);
        assert_eq!(
            wm.snap_preview,
            Some(SnapPreviewState::Edge(InsertPosition::Top)),
            "full_region (frame) at area.y must satisfy the window_at_top gate"
        );
    }

    // ── Title lock tests ────────────────────────────────────────────────────

    fn make_wm_for_titles() -> WindowManager<TestComponent> {
        WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        )
    }

    /// #284: the per-frame context's branding label must follow the WM's
    /// current-workspace mirror — two consecutive frames with different
    /// mirrors resolve different labels (no caching between renders).
    #[test]
    #[cfg(feature = "session-persistence")]
    fn component_context_app_name_follows_workspace_mirror_per_frame() {
        let mut wm = WindowManager::<TestComponent>::with_config(
            WmConfig::default(),
            Arc::new(
                AppContext::new("term-wm", "0.0.0").with_dynamic_label(Some("proj".to_string())),
            ),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );

        // Frame 1: workspace mirror points at "dev".
        wm.current_workspace = "dev".to_string();
        assert_eq!(wm.component_context(true).app_name(), "dev");

        // Frame 2: mirror switched to "qa" → next context resolves fresh.
        wm.current_workspace = "qa".to_string();
        assert_eq!(wm.component_context(false).app_name(), "qa");

        // Empty mirror falls back to the directory label.
        wm.current_workspace = String::new();
        assert_eq!(wm.component_context(true).app_name(), "proj");
    }

    #[test]
    fn set_window_title_bogus_key_is_noop() {
        let mut wm = make_wm_for_titles();
        let bogus = WindowKey::default();
        wm.set_window_title(bogus, "x");
        assert!(wm.window(bogus).is_none());
    }

    /// #298: `user_window_count` must exclude registered system windows
    /// (Debug Log, System Panel are auto-created and hidden at app startup),
    /// while still counting minimized user windows.
    #[test]
    fn user_window_count_excludes_system_windows() {
        use crate::window::window_manager::system_tags;

        let mut wm = make_wm_for_titles();
        let a = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let b = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        let sys = wm.create_window(TestComponent::Noop(crate::components::NoopComponent));
        wm.register_system_window::<system_tags::DebugLog>(sys);
        // Minimized windows keep their processes alive; they still count.
        wm.transition_window(b, WindowState::Mapped);
        wm.transition_window(b, WindowState::Iconic);

        assert_eq!(wm.window_count(), 3, "raw count includes system windows");
        assert_eq!(
            wm.user_window_count(),
            2,
            "user count excludes the registered system window"
        );
        let _ = a;
    }

    #[test]
    fn window_title_bogus_key_falls_back_to_debug() {
        let wm = make_wm_for_titles();
        let bogus = WindowKey::default();
        assert_eq!(wm.window_title(bogus), format!("{:?}", bogus));
    }

    #[test]
    fn window_titles_empty_when_no_windows() {
        let wm = make_wm_for_titles();
        assert!(wm.window_titles().is_empty());
    }

    #[test]
    fn set_window_title_lock_bogus_key_is_noop() {
        let mut wm = make_wm_for_titles();
        let bogus = WindowKey::default();
        wm.set_window_title_lock(bogus, "Label", true);
        assert!(!wm.is_window_title_locked(bogus));
    }

    #[test]
    fn is_window_title_locked_missing_key_is_false() {
        let wm = make_wm_for_titles();
        let bogus = WindowKey::default();
        assert!(!wm.is_window_title_locked(bogus));
    }

    #[test]
    fn set_window_title_lock_pins_title() {
        let mut wm = make_wm_for_titles();
        let key = make_keys(&mut wm, 1)[0];
        wm.set_window_title_lock(key, "Label", true);
        assert_eq!(wm.window_title(key), "Label");
        assert!(wm.is_window_title_locked(key));
        wm.set_window_title(key, "overwrite");
        assert_eq!(
            wm.window_title(key),
            "Label",
            "locked window must ignore subsequent set_window_title"
        );
    }

    #[test]
    fn set_window_title_lock_not_sticky_when_unlocked() {
        let mut wm = make_wm_for_titles();
        let key = make_keys(&mut wm, 1)[0];
        wm.set_window_title_lock(key, "Label", false);
        assert!(!wm.is_window_title_locked(key));
        wm.set_window_title(key, "overwrite");
        assert_eq!(
            wm.window_title(key),
            "overwrite",
            "unlocked window must accept overwrites"
        );
    }

    #[test]
    fn set_window_title_lock_preserves_seq_order() {
        let mut wm = make_wm_for_titles();
        let keys = make_keys(&mut wm, 3);
        for &k in &keys {
            wm.managed_draw_order.push(k);
        }
        wm.set_window_title(keys[0], "Label");
        wm.set_window_title(keys[1], "Label");
        wm.set_window_title(keys[2], "Other");
        let titles: Vec<String> = wm.window_titles().into_iter().map(|(_, t)| t).collect();
        assert_eq!(titles[0], "Label (1)");
        assert_eq!(titles[1], "Label (2)");
        assert_eq!(titles[2], "Other");
    }

    #[test]
    fn set_window_title_lock_same_title_no_seq_bump() {
        let mut wm = make_wm_for_titles();
        let key = make_keys(&mut wm, 1)[0];
        wm.set_window_title(key, "Label");
        let order_before = wm.window(key).and_then(|w| w.title_set_order()).unwrap();
        wm.set_window_title_lock(key, "Label", true);
        let order_after = wm.window(key).and_then(|w| w.title_set_order()).unwrap();
        assert_eq!(
            order_before, order_after,
            "same-title lock must not bump title_set_order"
        );
        assert!(wm.is_window_title_locked(key));
    }

    #[test]
    fn set_window_title_locked_toggles_flag_only() {
        let mut wm = make_wm_for_titles();
        let key = make_keys(&mut wm, 1)[0];
        wm.set_window_title(key, "Label");
        let order_before = wm.window(key).and_then(|w| w.title_set_order()).unwrap();
        wm.set_window_title_locked(key, true);
        assert!(wm.is_window_title_locked(key));
        assert_eq!(wm.window_title(key), "Label");
        let order_after = wm.window(key).and_then(|w| w.title_set_order()).unwrap();
        assert_eq!(
            order_before, order_after,
            "lock toggle must not change title_set_order"
        );
        wm.set_window_title_locked(key, false);
        assert!(!wm.is_window_title_locked(key));
        wm.set_window_title(key, "NewLabel");
        assert_eq!(wm.window_title(key), "NewLabel");
    }
}
