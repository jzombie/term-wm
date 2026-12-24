use std::time::Duration;

use crate::Rect;
use crate::actions::TermWmAction;
use crate::components::{Component, Overlay, WmComponent};
use crate::events::Event;

use super::WindowManager;
use crate::keybindings::ActionLayer;
use crate::layout::{InsertPosition, LayoutNode, LayoutPlan, RegionMap, SplitHandle, TilingLayout};
use crate::window::entry::WindowMode;
use crate::window::window_manager::Window;
use crate::window::{FloatRectSpec, WindowKey, WindowState};

/// Rows reserved for the FAB at the bottom of the screen in cramped monocle.
/// The focused window is given one fewer row so it never renders beneath the FAB.
const FAB_RESERVED_ROWS: u16 = 1;

/// Shrink `area` by the FAB's reserved bottom row when the FAB is shown in
/// cramped monocle. `height` is never shrunk below 1.
fn reserve_fab_row(area: Rect, cramped_monocle: bool) -> Rect {
    if cramped_monocle && area.height > 1 {
        let mut a = area;
        a.height = a.height.saturating_sub(FAB_RESERVED_ROWS);
        a
    } else {
        area
    }
}

impl<C: Component<TermWmAction>, L: WmComponent, O: Overlay<TermWmAction>> WindowManager<C, L, O> {
    pub fn scroll(&self, key: WindowKey) -> super::ScrollState {
        self.scroll.get(&key).copied().unwrap_or_default()
    }

    pub fn scroll_mut(&mut self, key: WindowKey) -> &mut super::ScrollState {
        self.scroll.entry(key).or_default()
    }

    pub fn scroll_offset(&self, key: WindowKey) -> usize {
        self.scroll(key).offset
    }

    pub fn reset_scroll(&mut self, key: WindowKey) {
        self.scroll_mut(key).reset();
    }

    pub fn apply_scroll(&mut self, key: WindowKey, total: usize, view: usize) {
        self.scroll_mut(key).apply(total, view);
    }

    pub fn set_region(&mut self, key: WindowKey, rect: Rect) {
        self.regions.set(key, rect);
    }

    pub fn full_region(&self, key: WindowKey) -> Rect {
        self.full_region_for_key(key)
    }

    pub fn region(&self, key: WindowKey) -> Rect {
        self.region_for_key(key)
    }

    pub(super) fn window_content_offset(&self, key: WindowKey) -> (u16, u16) {
        let full = self.full_region_for_key(key);
        let content = self.region_for_key(key);
        (
            content.x.saturating_sub(full.x) as u16,
            content.y.saturating_sub(full.y) as u16,
        )
    }

    pub fn adjust_event_for_window(&self, key: WindowKey, event: &Event) -> Event {
        if let Event::Mouse(mut mouse) = event.clone() {
            let (offset_x, offset_y) = self.window_content_offset(key);
            mouse.column = mouse.column.saturating_add(offset_x);
            mouse.row = mouse.row.saturating_add(offset_y);
            Event::Mouse(mouse)
        } else {
            event.clone()
        }
    }

    #[cfg(test)]
    pub fn localize_event_to_app(&self, key: WindowKey, event: &Event) -> Option<Event> {
        self.localize_event_content(key, event)
    }

    /// CATEGORY 2 — Unculled Coordinate Transformer (test-only).
    /// Translates screen coordinates to window-local coordinates. Never drops events.
    #[cfg(test)]
    pub fn localize_event(&self, key: WindowKey, event: &Event) -> Option<Event> {
        let Event::Mouse(mouse) = event else {
            return None;
        };
        let dest = self.window_dest(key, self.full_region_for_key(key));
        Some(Event::Mouse(mouse.to_clamped_origin(dest.x, dest.y)))
    }

    /// CATEGORY 2 — Unculled Coordinate Transformer.
    /// Translates screen coordinates to content-area-local coordinates (accounting
    /// for chrome offsets). Never drops events — PTY sessions must receive all input.
    pub(super) fn localize_event_content(&self, key: WindowKey, event: &Event) -> Option<Event> {
        let Event::Mouse(mouse) = event else {
            return None;
        };
        let dest = self.window_dest(key, self.full_region_for_key(key));
        let (offset_x, offset_y) = self.window_content_offset(key);
        let content_x = dest.x + i32::from(offset_x);
        let content_y = dest.y + i32::from(offset_y);
        Some(Event::Mouse(mouse.to_clamped_origin(content_x, content_y)))
    }

    /// Monocle renders the focused window culled to the full managed area
    /// (CoreEngine::project_draw_plan -> apply_monocle_culling). Guarded so a
    /// stale/unknown focus key can't inherit full-screen bounds.
    #[inline]
    fn monocle_region_override(&self, key: WindowKey) -> Option<Rect> {
        (self.is_monocle() && key == self.focused_window() && self.windows.contains_key(key))
            .then_some(self.managed_area)
    }

    pub fn full_region_for_key(&self, key: WindowKey) -> Rect {
        self.monocle_region_override(key)
            .unwrap_or_else(|| self.regions.get(key).unwrap_or_default())
    }

    pub(super) fn region_for_key(&self, key: WindowKey) -> Rect {
        let rect = self.full_region_for_key(key);
        if !self.config.chrome_enabled {
            return rect;
        }
        let area = if self.floating_resize_offscreen {
            rect
        } else {
            rect.visible_portion(self.managed_area)
        };
        crate::chrome::content_rect(
            area,
            self.window_borders_enabled(key),
            self.window_header_enabled(key),
        )
    }

    pub fn set_regions_from_layout(&mut self, layout: &LayoutNode<WindowKey>, area: Rect) {
        self.regions = RegionMap::default();
        for (key, rect) in layout.layout_rects(area) {
            self.regions.set(key, rect);
        }
    }

    pub fn register_tiling_layout(&mut self, layout: &TilingLayout<WindowKey>, area: Rect) {
        let (regions, handles) = (layout.regions(area), layout.handles(area));
        for (key, rect) in regions {
            self.regions.set(key, rect);
        }
        self.handles.extend(handles);
    }

    pub fn set_managed_layout(&mut self, layout: TilingLayout<WindowKey>) {
        self.managed_layout = Some(TilingLayout::new(super::map_layout_node(layout.root())));
        self.clear_all_floating();
    }

    pub fn set_managed_layout_none(&mut self) {
        if self.managed_layout.is_none() {
            return;
        }
        self.managed_layout = None;
    }

    /// Update borders and store terminal width for monocle auto-detection.
    /// Called every render frame.
    /// Update borders and store terminal width for monocle auto-detection.
    /// Called every render frame.
    pub fn update_monocle_mode(&mut self, terminal_width: u16) {
        let old_monocle = self.is_monocle();
        self.last_terminal_width = terminal_width;
        if let Some(ref mut layout) = self.managed_layout {
            layout.update_monocle_state(terminal_width);
        }

        let monocle = self.is_monocle();
        if self.monocle_mode == super::MonocleMode::Auto && old_monocle != monocle {
            let status = if monocle { "enabled" } else { "disabled" };
            self.push_notification(
                format!("Monocle mode (auto): {status}"),
                Duration::from_secs(3),
            );
        }
    }

    /// Check if monocle mode is active.
    pub fn is_monocle(&self) -> bool {
        match self.monocle_mode {
            super::MonocleMode::On => true,
            super::MonocleMode::Off => false,
            super::MonocleMode::Auto => {
                self.last_terminal_width > 0
                    && self.last_terminal_width < self.monocle_width_threshold
            }
        }
    }

    /// True only for cramped monocle (auto or on a narrow viewport) where
    /// panels should render as overlays.  Manual monocle on a wide viewport
    /// leaves panels in their normal embedded position.
    pub fn is_monocle_cramped(&self) -> bool {
        match self.monocle_mode {
            super::MonocleMode::Auto => {
                self.last_terminal_width > 0
                    && self.last_terminal_width < self.monocle_width_threshold
            }
            super::MonocleMode::On => {
                self.last_terminal_width > 0
                    && self.last_terminal_width < self.monocle_width_threshold
            }
            super::MonocleMode::Off => false,
        }
    }

    /// True when the top panel draws as an overlay instead of claiming
    /// layout rows: cramped monocle with no tab outline active. This is
    /// the single predicate the render paths share, so the embedded pass
    /// in `render_panels` and the overlay pass in `render_overlays` can
    /// never drift apart (#389).
    pub fn renders_top_panel_as_overlay(&self) -> bool {
        self.is_monocle_cramped() && !self.is_tab_outline_active()
    }

    /// Cycle monocle mode: Auto → On → Off → Auto.
    pub fn toggle_monocle(&mut self) {
        self.monocle_mode = self.monocle_mode.cycle();
        self.push_notification(
            format!("Monocle mode: {}", self.monocle_mode.label()),
            Duration::from_secs(3),
        );
    }

    /// Evaluates the dominant [`WindowMode`] for a given window to resolve chrome rules.
    ///
    /// ### Precedence Hierarchy
    /// 1. **`Maximized`**: Local window override — user explicitly expanded this window.
    /// 2. **`Monocle`**: Global layout constraint — workspace-wide mode overrides
    ///    per-window floating chrome when active.
    /// 3. **`Floating`**: Local window override — user dragged window out of layout tree.
    /// 4. **`Tiled`**: Default fallthrough for managed windows in the layout tree.
    pub fn window_mode(&self, w: &Window) -> WindowMode {
        if w.is_maximized() {
            WindowMode::Maximized
        } else if self.is_monocle() {
            WindowMode::Monocle
        } else if w.is_floating() {
            WindowMode::Floating
        } else {
            WindowMode::Tiled
        }
    }

    /// Single read boundary for border rendering.
    pub fn window_borders_enabled(&self, key: WindowKey) -> bool {
        self.window(key)
            .map(|w| {
                w.chrome_config()
                    .rules_for(self.window_mode(w))
                    .show_borders
            })
            .unwrap_or(false)
    }

    /// Single read boundary for header rendering.
    pub fn window_header_enabled(&self, key: WindowKey) -> bool {
        self.window(key)
            .map(|w| w.chrome_config().rules_for(self.window_mode(w)).show_header)
            .unwrap_or(false)
    }

    /// Handle mouse-click focus switching.
    ///
    /// In non-monocle mode, finds the topmost window under `(col, row)` and
    /// focuses it.  In monocle mode this is a no-op because the focused window
    /// fills the screen and clicking should not switch to a different window.
    /// Must only be called for `MouseEventKind::Press` events.
    pub fn handle_mouse_focus_click(&mut self, col: u16, row: u16) {
        if self.is_monocle() || !self.mouse_focus_click_enabled() {
            return;
        }
        let targets = self.managed_draw_order_all().to_vec();
        for &key in targets.iter().rev() {
            let rect = self.full_region_for_key(key);
            if rect.width > 0 && rect.height > 0 && crate::layout::rect_contains(rect, col, row) {
                self.focus_app_window(key);
                break;
            }
        }
    }

    pub fn set_panel_visible(&mut self, visible: bool) {
        if let Some(p) =
            self.get_semantic_component_mut(super::layer_manager::ComponentTag::TopPanel)
        {
            p.set_visible(visible);
        }
    }

    pub fn set_panel_height(&mut self, _height: u16) {
        // Height is determined by the component's consume_area; no-op here
    }

    /// Compute the keybinding hints to display in the bottom panel for the
    /// current input mode.
    ///
    /// Honors `hint_visibility` (non-`Always` → empty) and
    /// `wm_command_menu_enabled`. When the command menu is enabled, hints are
    /// filtered to the active `ActionLayer` (CommandPalette / Help / Global)
    /// derived from `input_mode`, so opening the Command Palette shows only
    /// palette-layer shortcuts.
    pub fn bottom_panel_hints(&self) -> Vec<(TermWmAction, Vec<String>)> {
        match self.hint_visibility {
            crate::wm_config::HintVisibility::Always => {
                if self.config.wm_command_menu_enabled {
                    let layer = match self.input_mode {
                        crate::actions::WmInputMode::CommandPalette => ActionLayer::CommandPalette,
                        crate::actions::WmInputMode::Help => ActionLayer::Help,
                        _ => ActionLayer::Global,
                    };
                    self.keybindings()
                        .bottom_hints_for_layer(crate::constants::MAX_BOTTOM_HINTS, layer)
                } else {
                    self.keybindings()
                        .bottom_hints(crate::constants::MAX_BOTTOM_HINTS)
                }
            }
            _ => Vec::new(),
        }
    }

    pub fn register_managed_layout(&mut self, area: Rect) {
        self.last_frame_area = area;
        // Show CommandPalette-filtered hints when the command palette is open,
        // Global-only hints when closed.
        let hints = self.bottom_panel_hints();
        if let Some(p) =
            self.get_semantic_component_mut(super::layer_manager::ComponentTag::BottomPanel)
        {
            p.process_action(&crate::components::ComponentAction::SetKeybindingHints(
                hints,
            ));
        }
        // Compute whether the panel should be active from config + visibility,
        // BEFORE calling consume_area (which needs this state to claim space).
        // In cramped monocle, panels never claim space.
        let panel_active = !self.is_monocle_cramped()
            && self.config.panels_enabled
            && self
                .get_semantic_component(super::layer_manager::ComponentTag::TopPanel)
                .is_some_and(|p| p.visible());
        // Push active state to the component so consume_area claims the right space
        if let Some(p) =
            self.get_semantic_component_mut(super::layer_manager::ComponentTag::TopPanel)
        {
            p.process_action(&crate::components::ComponentAction::SetPanelActive(
                panel_active,
            ));
        }
        let has_hints = if let Some(p) =
            self.get_semantic_component(super::layer_manager::ComponentTag::BottomPanel)
        {
            if let crate::components::ComponentResponse::Hints(h) =
                p.query(&crate::components::ComponentQuery::KeybindingHints)
            {
                !h.is_empty()
            } else {
                false
            }
        } else {
            false
        };
        let bottom_h = if self.is_monocle_cramped() {
            // Cramped monocle — panels overlay on demand
            0
        } else if has_hints || panel_active {
            1u16
        } else {
            0
        };
        let (top_rect, after_top) = if let Some(p) =
            self.get_semantic_component_mut(super::layer_manager::ComponentTag::TopPanel)
        {
            let (claimed, rest) = p.consume_area(area);
            (claimed, rest)
        } else {
            (Rect::default(), area)
        };
        self.top_claimed = top_rect;
        let (bottom_rect, managed_area) = if let Some(p) =
            self.get_semantic_component_mut(super::layer_manager::ComponentTag::BottomPanel)
        {
            let bottom = Rect {
                x: after_top.x,
                y: after_top
                    .y
                    .saturating_add(i32::from(after_top.height))
                    .saturating_sub(i32::from(bottom_h)),
                width: after_top.width,
                height: bottom_h,
            };
            let managed = Rect {
                x: after_top.x,
                y: after_top.y,
                width: after_top.width,
                height: after_top.height.saturating_sub(bottom_h),
            };
            p.consume_area(bottom);
            (bottom, managed)
        } else {
            (Rect::default(), after_top)
        };
        self.bottom_claimed = bottom_rect;
        let prev_managed = self.managed_area;
        // Cramped monocle: the FAB overlays the bottom-right of the screen, so
        // the bottom row is always reserved for it and the PTY resizes to the
        // shorter area. Apps format status lines above the row natively and no
        // frame can draw app content under the FAB's footprint.
        let apply_padding = self.is_monocle_cramped();
        self.managed_area = reserve_fab_row(managed_area, apply_padding);
        // First real frame: the true viewport is now known. If no tiling layout
        // was built yet (startup windows were tiled lazily, not at 0x0), build
        // the tree now from the mapped, non-floating windows in creation order
        // so orientation matches the actual aspect ratio.
        if self.managed_layout.is_none()
            && self.managed_area.width > 0
            && self.managed_area.height > 0
        {
            let mut tiled: Vec<WindowKey> = self
                .windows
                .iter()
                .filter(|(_, w)| w.state() == WindowState::Mapped && !w.is_floating())
                .map(|(k, _)| k)
                .collect();
            tiled.sort_by_key(|k| self.windows.get(*k).map_or(0, Window::creation_order));
            if let Some(first) = tiled.first().copied() {
                let mut layout = TilingLayout::new(LayoutNode::leaf(first));
                for key in tiled.iter().skip(1) {
                    layout.insert_window_balanced(*key, self.managed_area);
                }
                self.managed_layout = Some(layout);
            }
        }
        if prev_managed.width > 0 && prev_managed.height > 0 {
            let prev_full = FloatRectSpec::Absolute(crate::window::FloatRect {
                x: prev_managed.x,
                y: prev_managed.y,
                width: prev_managed.width,
                height: prev_managed.height,
            });
            let new_full = FloatRectSpec::Absolute(crate::window::FloatRect {
                x: self.managed_area.x,
                y: self.managed_area.y,
                width: self.managed_area.width,
                height: self.managed_area.height,
            });
            for (_id, window) in self.windows.iter_mut() {
                if window.floating_rect() == Some(prev_full) {
                    window.set_floating_rect(Some(new_full));
                }
            }
        }
        self.clamp_floating_to_bounds();
        let z_snapshot = self.z_order.clone();
        let mut active_keys: Vec<WindowKey> = Vec::new();

        if let Some(layout) = self.managed_layout.as_ref() {
            let regions = layout.regions(self.managed_area);
            let handles = layout.handles(self.managed_area);
            for (key, rect) in &regions {
                // Skip stale keys no longer in the SlotMap (e.g. after
                // finalize_window_removal).  These would otherwise be
                // re-added to z_order / managed_draw_order and render
                // with a "DefaultKey(NvM)" fallback title.
                if self.window(*key).is_none() {
                    continue;
                }
                if self.is_window_floating(*key) {
                    continue;
                }
                if self.window_state(*key) == Some(WindowState::Iconic)
                    || self.window_state(*key) == Some(WindowState::Unmapped)
                {
                    continue;
                }
                self.regions.set(*key, *rect);
                active_keys.push(*key);
            }
            // A side is eligible when it is empty Void space (no leaves) or a
            // subtree containing at least one tiled window. Sides whose only
            // windows are floating are resized via floating chrome, never the
            // tiling split handles.
            let side_ok = |node: &LayoutNode<WindowKey>| {
                !node.subtree_any(|_| true) || node.subtree_any(|key| !self.is_window_floating(key))
            };
            let has_tiled = |node: &LayoutNode<WindowKey>| {
                node.subtree_any(|key| !self.is_window_floating(key))
            };
            let filtered_handles: Vec<SplitHandle> = handles
                .into_iter()
                .filter(|handle| {
                    let Some(LayoutNode::Split { children, .. }) =
                        layout.root().node_at_path(&handle.path)
                    else {
                        return false;
                    };
                    let left = children.get(handle.index);
                    let right = children.get(handle.index + 1);
                    // Both sides must be eligible, and at least one side must
                    // hold a real tiled window — a [Void, Void] split must
                    // never expose a phantom handle between two empty regions.
                    left.is_some_and(side_ok)
                        && right.is_some_and(side_ok)
                        && (left.is_some_and(has_tiled) || right.is_some_and(has_tiled))
                })
                .collect();
            self.handles.extend(filtered_handles);
        }
        let mut floating_keys: Vec<WindowKey> = self
            .windows
            .iter()
            .filter_map(|(key, window)| {
                if window.is_floating()
                    && window.state() != WindowState::Iconic
                    && window.state() != WindowState::Unmapped
                {
                    Some(key)
                } else {
                    None
                }
            })
            .collect();
        floating_keys.sort_by_key(|key| {
            z_snapshot
                .iter()
                .position(|existing| existing == key)
                .unwrap_or(usize::MAX)
        });
        for floating_key in floating_keys {
            let Some(spec) = self.floating_rect(floating_key) else {
                continue;
            };

            let visible = self.visible_rect_from_spec(spec);
            self.regions.set(floating_key, visible);
            //
            // Resize handle hitboxes are registered by the console during render.
            active_keys.push(floating_key);
        }

        // Retain only windows that are not Unmapped — uses window_state authority,
        // not geometric active_keys, to avoid purging Iconic/Shaded from z_order.
        self.z_order = self
            .z_order
            .iter()
            .filter(|k| {
                self.window_state(**k)
                    .is_some_and(|s| s != WindowState::Unmapped)
            })
            .copied()
            .collect();
        for &key in &active_keys {
            if !self.z_order.contains(&key) {
                self.z_order.push(key);
            }
        }
        self.bifurcate_draw_order();
        self.rebuild_focus_ring(&active_keys);
        let focused = *self.focus.current();
        if self.z_order.last().copied() != Some(focused) {
            self.focus_window_key(focused);
        }
        // Mark layout as dirty so CoreEngine::project_draw_plan regenerates
        // the draw plan on the next frame — without this, tiling resizes and
        // other layout mutations use stale region bounds.
        self.mark_layout_dirty();
    }

    /// Returns the full draw order including both app and system windows.
    pub fn managed_draw_order_all(&self) -> &[WindowKey] {
        &self.managed_draw_order
    }

    pub fn build_display_order(&self) -> Vec<WindowKey> {
        let in_display_set = |window: &super::Window, key: WindowKey| {
            self.managed_draw_order.contains(&key) || window.state() == WindowState::Iconic
        };

        let mut out: Vec<WindowKey> = Vec::new();
        // A user-defined order (drag-to-reorder in the top panel) takes
        // precedence; fall back to creation order when none is set.
        if !self.user_display_order.is_empty() {
            for key in &self.user_display_order {
                if let Some(window) = self.windows.get(*key)
                    && in_display_set(window, *key)
                    && !out.contains(key)
                {
                    out.push(*key);
                }
            }
        }

        // Append any remaining display-set windows not yet listed, in creation
        // order (covers newly opened windows and windows never reordered).
        let mut ordered: Vec<(WindowKey, &super::Window)> = self.windows.iter().collect();
        ordered.sort_by_key(|(_, window)| window.creation_order());
        for (key, window) in ordered {
            if !out.contains(&key) && in_display_set(window, key) {
                out.push(key);
            }
        }
        out
    }

    pub fn set_window_title(&mut self, key: WindowKey, title: impl Into<String>) {
        if self.window(key).is_some_and(|w| w.is_title_locked()) {
            return;
        }
        let title = title.into();
        let prev = self
            .window(key)
            .and_then(|w| w.title().map(|t| t.to_string()));
        if prev.as_deref() != Some(&title)
            && let Some(window) = self.windows.get_mut(key)
        {
            let seq = self.next_title_seq;
            self.next_title_seq = self.next_title_seq.saturating_add(1);
            window.set_title(Some(title));
            window.set_title_set_order(Some(seq));
        }
    }

    pub fn set_window_title_lock(
        &mut self,
        key: WindowKey,
        title: impl Into<String>,
        locked: bool,
    ) {
        let title = title.into();
        if let Some(window) = self.windows.get_mut(key) {
            if window.title() == Some(title.as_str()) {
                window.set_title_locked_flag(locked);
                return;
            }
            let seq = self.next_title_seq;
            self.next_title_seq = self.next_title_seq.saturating_add(1);
            window.set_title_locked(Some(title), locked);
            window.set_title_set_order(Some(seq));
        }
    }

    pub fn set_window_title_locked(&mut self, key: WindowKey, locked: bool) {
        if let Some(window) = self.windows.get_mut(key) {
            window.set_title_locked_flag(locked);
        }
    }

    pub fn is_window_title_locked(&self, key: WindowKey) -> bool {
        self.window(key).is_some_and(|w| w.is_title_locked())
    }

    pub fn set_regions_from_plan(&mut self, plan: &LayoutPlan<WindowKey>, area: Rect) {
        let plan_regions = plan.regions(area);
        self.regions = RegionMap::default();
        for key in plan_regions.ids() {
            if let Some(rect) = plan_regions.get(key) {
                self.regions.set(key, rect);
            }
        }
    }

    pub fn hit_test_region(&self, column: u16, row: u16, ids: &[WindowKey]) -> Option<WindowKey> {
        for key in ids {
            let rect = self.visible_region_for_key(*key);
            if rect.width > 0 && rect.height > 0 && crate::layout::rect_contains(rect, column, row)
            {
                return Some(*key);
            }
        }
        None
    }

    pub(super) fn hit_test_region_topmost(
        &self,
        column: u16,
        row: u16,
        ids: &[WindowKey],
    ) -> Option<WindowKey> {
        for key in ids.iter().rev() {
            let rect = self.visible_region_for_key(*key);
            if rect.width > 0 && rect.height > 0 && crate::layout::rect_contains(rect, column, row)
            {
                return Some(*key);
            }
        }
        None
    }

    pub fn window_draw_plan(
        &mut self,
        _frame: &mut dyn term_wm_render::RenderBackend,
    ) -> Vec<super::DrawTask> {
        let mut plan = Vec::new();
        let focused_window = self.focus.current();
        let _total = self.managed_draw_order.len() as f32;
        let num_app = self.managed_draw_order.len();
        for (i, &key) in self.managed_draw_order.iter().enumerate() {
            let full = self.full_region_for_key(key);
            if full.width == 0 || full.height == 0 {
                continue;
            }
            let dest = self.window_dest(key, full);
            // Content area equals full area — the console crate clips
            // chrome regions during its own rendering pass.
            let inner = full;
            if inner.width == 0 || inner.height == 0 {
                continue;
            }
            let z = Self::compute_z_depth(i, num_app);
            plan.push(super::DrawTask::App(super::WindowDrawContext {
                key,
                surface: super::WindowSurface {
                    full,
                    inner,
                    dest,
                    draw_shadow: self.is_window_floating(key) && self.config.shadow_enabled,
                    z_depth: z,
                },
                focused: *focused_window == key,
            }));
        }

        plan
    }

    #[allow(dead_code)]
    pub(super) fn hover_targets(&self) -> Option<&SplitHandle> {
        let (column, row) = self.hover?;
        let topmost = self.hit_test_region_topmost(column, row, &self.managed_draw_order);
        if topmost.is_none() {
            self.handles
                .iter()
                .find(|handle| crate::layout::rect_contains(handle.rect, column, row))
        } else {
            None
        }
    }

    pub fn window_dest(&self, key: WindowKey, fallback: Rect) -> crate::window::FloatRect {
        if let Some(spec) = self.floating_rect(key) {
            spec.resolve_signed(self.managed_area)
        } else {
            crate::window::FloatRect {
                x: fallback.x,
                y: fallback.y,
                width: fallback.width,
                height: fallback.height,
            }
        }
    }

    pub(super) fn visible_rect_from_spec(&self, spec: FloatRectSpec) -> Rect {
        spec.resolve_signed(self.managed_area)
            .visible_portion(self.managed_area)
    }

    pub(super) fn visible_region_for_key(&self, key: WindowKey) -> Rect {
        self.monocle_region_override(key)
            .or_else(|| {
                self.floating_rect(key)
                    .map(|spec| self.visible_rect_from_spec(spec))
            })
            .unwrap_or_else(|| self.regions.get(key).unwrap_or_default())
    }

    pub(super) fn clamp_floating_to_bounds(&mut self) {
        use crate::constants::MIN_FLOATING_VISIBLE_MARGIN;

        let bounds = self.managed_area;
        if bounds.width == 0 || bounds.height == 0 {
            return;
        }
        let allow_offscreen = self.floating_resize_offscreen;
        let min_width = self.config.floating_min_width;
        let min_height = self.config.floating_min_height;
        // The per-window clamp math lives in the layout engine; this wrapper
        // only iterates the WM's floating windows and applies the results.
        for window in self.windows.values_mut() {
            let Some(FloatRectSpec::Absolute(fr)) = window.floating_rect() else {
                continue;
            };
            let clamped = term_wm_layout_engine::clamp_floating_to_bounds(
                fr,
                bounds,
                MIN_FLOATING_VISIBLE_MARGIN,
                allow_offscreen,
                min_width,
                min_height,
            );
            window.set_floating_rect(Some(FloatRectSpec::Absolute(clamped)));
        }
    }

    /// Rebuild `managed_draw_order` from `z_order` with strict layer separation:
    /// all tiled windows first (back), then all floating windows (front).
    pub(super) fn bifurcate_draw_order(&mut self) {
        let mut bifurcated = Vec::with_capacity(self.z_order.len());
        for &key in &self.z_order {
            if !self.is_window_floating(key) {
                bifurcated.push(key);
            }
        }
        for &key in &self.z_order {
            if self.is_window_floating(key) {
                bifurcated.push(key);
            }
        }
        self.managed_draw_order = bifurcated;
    }

    pub fn bring_to_front(&mut self, key: WindowKey) {
        self.bring_to_front_key(key);
    }

    pub(super) fn bring_to_front_key(&mut self, key: WindowKey) {
        if !self.is_window_floating(key) {
            return;
        }
        if let Some(pos) = self.z_order.iter().position(|&x| x == key) {
            let item = self.z_order.remove(pos);
            self.z_order.push(item);
        }
        self.bifurcate_draw_order();
    }

    pub(super) fn bring_floating_to_front_key(&mut self, key: WindowKey) {
        self.bring_to_front_key(key);
    }

    #[expect(dead_code)]
    pub(super) fn bring_floating_to_front(&mut self, key: WindowKey) {
        self.bring_floating_to_front_key(key);
    }

    /// Remove a window from the tiling layout.
    /// Idempotent — safe to call even if already detached.
    pub(super) fn detach_from_tiling_layout(&mut self, key: WindowKey) {
        // Capture void_id before the mutable layout borrow
        let void_id = self.window(key).and_then(|w| w.void_id());
        if let Some(ref mut layout) = self.managed_layout {
            if let Some(vid) = void_id {
                layout.remove_void_by_id(vid);
                if let Some(w) = self.windows.get_mut(key) {
                    w.clear_void_id();
                }
            } else if layout.root().unwrap_leaf() == Some(key) {
                // Single-leaf root — nullify the entire layout tree
                self.managed_layout = None;
            } else {
                let _ = layout.root_mut().remove_leaf(key);
                layout.root_mut().cleanup_after_removal();
                // If the tree was a single leaf matching key, remove_leaf
                // cannot remove it.  Clear it explicitly to prevent stale
                // leaves from persisting in the tree.
                layout.root_mut().clear_leaf(key);
            }
        }
    }

    /// Re-insert a window into the tiling layout.
    ///
    /// Spatially-aware: uses the window's floating position to determine
    /// the correct insertion target and split direction. Falls back to
    /// `current_focus` + `Right` only when no floating rect is available.
    pub(super) fn reattach_to_tiling_layout(&mut self, key: WindowKey) {
        use crate::layout::LayoutNode;
        if self.layout_contains(key) {
            return;
        }
        if self.managed_layout.is_none() {
            self.managed_layout = Some(TilingLayout::new(LayoutNode::leaf(key)));
            return;
        }

        // Capture state before mutable borrow of managed_layout
        let current_focus = *self.focus.current();
        let floating_info = self
            .window(key)
            .and_then(|w| w.floating_rect())
            .map(|spec| spec.resolve(self.managed_area));

        let Some(layout) = self.managed_layout.as_mut() else {
            return;
        };

        // 1. SPATIAL PLACEMENT — explicit coordinates preempt hole-filling
        if let Some(rect) = floating_info {
            let (cx, cy) = rect.center();
            let regions = layout.regions(self.managed_area);
            let weight = crate::constants::CELL_ASPECT_RATIO;
            if let Some((target_key, target_rect)) =
                term_wm_layout_engine::resolve_target(cx, cy, &regions, weight)
            {
                let quad =
                    term_wm_layout_engine::detect_quadrant(cx as u16, cy as u16, &target_rect);
                let pos = quad.to_insert_position();
                let inserted = layout.root_mut().insert_leaf(target_key, key, pos);
                if !inserted {
                    layout.split_root(key, pos);
                }
                return;
            }
        }

        // 2. UNIFIED TOPOLOGICAL FALLBACK — fill voids before splitting
        if layout.consume_first_void(key, self.managed_area) {
            return;
        }

        // 3. ABSOLUTE FALLBACK — window was never floating, no voids — use current_focus
        if current_focus == key {
            layout.split_root(key, InsertPosition::Right);
            return;
        }
        let inserted = layout
            .root_mut()
            .insert_leaf(current_focus, key, InsertPosition::Right);
        if !inserted {
            layout.split_root(key, InsertPosition::Right);
        }
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_context::AppContext;
    use crate::components::NoopComponent;
    use crate::events::{Event, MouseEvent, MouseEventKind};
    use crate::wm_config::WmConfig;
    use std::sync::Arc;

    fn make_wm() -> WindowManager<NoopComponent> {
        let mut wm = WindowManager::<NoopComponent>::with_config(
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
        wm
    }

    fn actions_in_hints(hints: &[(TermWmAction, Vec<String>)]) -> Vec<TermWmAction> {
        hints.iter().map(|(action, _)| action.clone()).collect()
    }

    #[test]
    fn bottom_panel_hints_global_by_default() {
        let wm = make_wm();
        let hints = wm.bottom_panel_hints();
        let actions = actions_in_hints(&hints);
        assert!(
            actions.contains(&TermWmAction::OpenCommandPalette),
            "default (passthrough) mode should include the Global OpenCommandPalette action, got {actions:?}"
        );
        assert!(!hints.is_empty());
    }

    #[test]
    fn bottom_panel_hints_command_palette_layer_when_palette_open() {
        let mut wm = make_wm();
        wm.open_command_palette_overlay(crate::components::NoopOverlay);
        assert_eq!(wm.input_mode, crate::actions::WmInputMode::CommandPalette);
        let hints = wm.bottom_panel_hints();
        let actions = actions_in_hints(&hints);
        assert!(
            !actions.contains(&TermWmAction::OpenCommandPalette),
            "palette mode should exclude the Global OpenCommandPalette action, got {actions:?}"
        );
        assert!(
            actions.contains(&TermWmAction::FocusNext),
            "palette mode should include a CommandPalette-layer action, got {actions:?}"
        );
    }

    #[test]
    fn bottom_panel_hints_empty_when_hint_visibility_not_always() {
        let mut wm = make_wm();
        wm.set_hint_visibility(crate::wm_config::HintVisibility::OnDemand);
        assert!(wm.bottom_panel_hints().is_empty());
    }

    #[test]
    fn bottom_panel_hints_unfiltered_when_command_menu_disabled() {
        let mut wm = make_wm();
        wm.config.wm_command_menu_enabled = false;
        wm.open_command_palette_overlay(crate::components::NoopOverlay);
        let hints = wm.bottom_panel_hints();
        let actions = actions_in_hints(&hints);
        assert!(
            actions.contains(&TermWmAction::OpenCommandPalette),
            "with the command menu disabled, hints should be unfiltered (include Global actions), got {actions:?}"
        );
    }

    #[test]
    fn cramped_monocle_always_reserves_fab_row() {
        let mut wm = make_wm();
        // Narrow viewport triggers cramped monocle under the default Auto mode.
        wm.update_monocle_mode(40);
        assert!(wm.is_monocle_cramped());
        // The row is reserved unconditionally so no
        // frame can draw app content under the FAB's footprint.
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 24,
        });
        assert_eq!(
            wm.managed_area().height,
            23,
            "FAB row must be reserved even with no detected content"
        );
    }

    #[test]
    fn startup_two_windows_stack_vertically_on_tall_area() {
        // Unseeded WM: managed_area is 0x0 until the first frame registers it.
        let config = WmConfig {
            chrome_enabled: false,
            ..Default::default()
        };
        let mut wm = WindowManager::<NoopComponent>::with_config(
            config,
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);

        let k0 = wm.create_window(NoopComponent);
        let k1 = wm.create_window(NoopComponent);
        wm.transition_window(k0, WindowState::Mapped);
        wm.transition_window(k1, WindowState::Mapped);

        // Startup tiling must be deferred while the viewport is unmeasured,
        // otherwise the tree is baked against the 80x24 fallback (horizontal).
        assert!(wm.managed_layout.is_none());
        assert!(wm.tile_window(k0));
        assert!(
            wm.managed_layout.is_none(),
            "layout must stay deferred while managed_area is 0x0"
        );
        assert!(wm.tile_window(k1));
        assert!(wm.managed_layout.is_none());

        // First real frame: tall, narrow viewport (35x100).
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 35,
            height: 100,
        });

        assert!(wm.managed_layout.is_some(), "layout built on first frame");
        assert!(wm.layout_contains(k0));
        assert!(wm.layout_contains(k1));

        let r0 = wm.region(k0);
        let r1 = wm.region(k1);
        assert_eq!(r0.x, 0, "left window starts at column 0");
        assert_eq!(r1.x, 0, "right window starts at column 0");
        assert_eq!(r0.width, 35, "left window spans full width");
        assert_eq!(r1.width, 35, "right window spans full width");
        assert!(
            r0.y < r1.y,
            "windows must stack vertically on a tall viewport"
        );
    }

    #[test]
    fn three_windows_on_wide_area_do_not_form_narrow_columns() {
        // Regression: on a wide 120x24 viewport, the third window lands in a
        // half-screen column (60x24). It must stack there rather than split
        // side-by-side into narrow full-height strips.
        let config = WmConfig {
            chrome_enabled: false,
            ..Default::default()
        };
        let mut wm = WindowManager::<NoopComponent>::with_config(
            config,
            Arc::new(AppContext::new("test", "0.0.0")),
            None,
            crate::window::LayerManager::new(),
            std::collections::HashMap::new(),
        );
        wm.set_panel_visible(false);

        let k0 = wm.create_window(NoopComponent);
        let k1 = wm.create_window(NoopComponent);
        let k2 = wm.create_window(NoopComponent);
        wm.transition_window(k0, WindowState::Mapped);
        wm.transition_window(k1, WindowState::Mapped);
        wm.transition_window(k2, WindowState::Mapped);

        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 24,
        });

        let regions = [wm.region(k0), wm.region(k1), wm.region(k2)];
        for r in &regions {
            assert!(
                r.width >= 38,
                "no window may be a narrow strip, got width {}",
                r.width
            );
        }
        let xs: std::collections::HashSet<i32> = regions.iter().map(|r| r.x).collect();
        assert!(
            xs.len() < 3,
            "windows must share a column rather than all sit side-by-side"
        );
    }

    #[test]
    fn register_managed_layout_retains_iconic_windows_in_z_order() {
        let mut wm = make_wm();

        let key_a = wm.create_window(NoopComponent);
        let key_b = wm.create_window(NoopComponent);
        wm.transition_window(key_a, WindowState::Mapped);
        wm.transition_window(key_b, WindowState::Mapped);

        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        assert!(wm.z_order.contains(&key_a));
        assert!(wm.z_order.contains(&key_b));

        // Minimize window A -> Iconic state (produces no active geometry in tiling tree)
        wm.minimize_window(key_a);
        assert_eq!(wm.window_state(key_a), Some(WindowState::Iconic));

        // Re-run layout pass
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Assert: Iconic window A MUST remain in z_order tracking
        assert!(
            wm.z_order.contains(&key_a),
            "Iconic window must not be purged from z_order during geometric layout registration"
        );

        // Unmap window B -> Unmapped state
        wm.transition_window(key_b, WindowState::Unmapped);
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Assert: Only Unmapped windows are pruned
        assert!(
            !wm.z_order.contains(&key_b),
            "Unmapped window must be pruned from z_order"
        );
        assert!(
            wm.z_order.contains(&key_a),
            "Iconic window must still be present"
        );
    }

    #[test]
    fn single_leaf_minimization_nullifies_layout() {
        let mut wm = make_wm();

        // 1. Tile single window A
        let key = wm.create_window(NoopComponent);
        wm.transition_window(key, WindowState::Mapped);
        wm.tile_window_key(key);

        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        assert!(
            wm.managed_layout.is_some(),
            "must have layout after first tile"
        );

        // 2. Minimize window A
        wm.minimize_window(key);
        assert_eq!(wm.window_state(key), Some(WindowState::Iconic));

        // Assert: managed_layout is explicitly None (root nullified, no root Void leftover)
        assert!(
            wm.managed_layout.is_none(),
            "single-leaf minimization must nullify layout tree to None"
        );

        // 3. Restore window A
        wm.restore_minimized(key);
        assert_eq!(wm.window_state(key), Some(WindowState::Mapped));

        // Assert: Window A reattaches as a clean root Leaf (no 50/50 split with Void)
        assert!(
            wm.managed_layout.is_some(),
            "must have layout after restore"
        );
        if let Some(ref layout) = wm.managed_layout {
            assert_eq!(
                layout.root().unwrap_leaf(),
                Some(key),
                "restored window must be the fresh root leaf"
            );
            assert!(
                layout.void_regions(wm.managed_area).is_empty(),
                "restored root layout must contain zero void dead space"
            );
        }
    }

    #[test]
    fn reattach_spatial_intent_preempts_void_consumption() {
        let mut wm = make_wm();

        let key_a = wm.create_window(NoopComponent);
        let key_b = wm.create_window(NoopComponent);
        wm.transition_window(key_a, WindowState::Mapped);
        wm.transition_window(key_b, WindowState::Mapped);

        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Force a Void on the left, Leaf(A) on the right in managed_layout
        let root = LayoutNode::Split {
            direction: crate::layout::Direction::Horizontal,
            children: vec![LayoutNode::Void(99), LayoutNode::leaf(key_a)],
            weights: vec![1u16, 1u16],
            resizable: true,
        };
        wm.set_managed_layout(TilingLayout::new(root));

        // Position window B explicitly over window A's region (right half of screen: x=50, y=10)
        let b_rect = crate::window::FloatRectSpec::Absolute(crate::window::FloatRect {
            x: 50,
            y: 10,
            width: 20,
            height: 10,
        });
        wm.set_floating_rect(key_b, Some(b_rect));

        // Reattach B to tiling layout
        wm.reattach_to_tiling_layout(key_b);

        // Assert: B split adjacent to A (right side) based on spatial floating_info,
        // rather than teleporting to fill the Void on the far left.
        let layout = wm.managed_layout.as_ref().unwrap();
        let right_sub = layout
            .root()
            .node_at_path(&[1])
            .expect("Right child must exist");
        assert!(
            right_sub.collect_leaves().contains(&key_b),
            "Window B must split window A's leaf on the right due to spatial placement rules"
        );
    }

    #[test]
    fn localize_event_inside_window() {
        let mut wm = make_wm();
        let key = wm.create_window(NoopComponent);
        wm.set_floating_rect(
            key,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 10,
                    y: 5,
                    width: 40,
                    height: 20,
                },
            )),
        );
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let mouse = MouseEvent {
            kind: MouseEventKind::Press(crate::events::MouseButton::Left),
            modifiers: crate::events::KeyModifiers::NONE,
            column: 25,
            row: 10,
        };
        let result = wm.localize_event(key, &Event::Mouse(mouse));
        let translated = result.expect("should translate inside window");
        if let Event::Mouse(m) = translated {
            assert_eq!(m.column, 15);
            assert_eq!(m.row, 5);
        } else {
            panic!("expected Mouse event");
        }
    }

    #[test]
    fn localize_event_content_uses_content_region() {
        let mut wm = make_wm();
        let key = wm.create_window(NoopComponent);
        wm.set_floating_rect(
            key,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 10,
                    y: 5,
                    width: 40,
                    height: 20,
                },
            )),
        );
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Click on the visible portion of a window with chrome offset
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(crate::events::MouseButton::Left),
            modifiers: crate::events::KeyModifiers::NONE,
            column: 12,
            row: 8,
        };
        let result = wm.localize_event_content(key, &Event::Mouse(mouse));
        // Should return a translated event (content region exists)
        assert!(result.is_some());
    }

    #[test]
    fn localize_event_content_offscreen_negative_origin() {
        let mut wm = make_wm();
        let key = wm.create_window(NoopComponent);
        wm.set_floating_rect(
            key,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: -10,
                    y: -5,
                    width: 40,
                    height: 20,
                },
            )),
        );
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Click at screen (0, 0) which is on the visible portion of the offscreen window
        let mouse = MouseEvent {
            kind: MouseEventKind::Press(crate::events::MouseButton::Left),
            modifiers: crate::events::KeyModifiers::NONE,
            column: 0,
            row: 0,
        };
        let result = wm.localize_event_content(key, &Event::Mouse(mouse));
        // With chrome offset, content starts at dest + offset.
        // dest = (-10, -5), offset = (0, 0) → content_area.x = -10
        // to_local_offset computes v_x = 0 - (-10) + 0 = 10 → local coord (10, ...)
        assert!(result.is_some());
    }

    #[test]
    fn localize_event_content_negative_origin() {
        let mut wm = make_wm();
        let key = wm.create_window(NoopComponent);
        wm.set_floating_rect(
            key,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: -5,
                    y: -5,
                    width: 40,
                    height: 20,
                },
            )),
        );
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let mouse = MouseEvent {
            kind: MouseEventKind::Press(crate::events::MouseButton::Left),
            modifiers: crate::events::KeyModifiers::NONE,
            column: 0,
            row: 0,
        };
        let result = wm.localize_event_content(key, &Event::Mouse(mouse));
        // dest.x = -5, offset_x = 0 → content_x = -5
        // v_x = 0 - (-5) = 5 → should map correctly
        assert!(result.is_some());
    }

    #[test]
    fn localize_event_content_with_chrome_offset() {
        let mut wm = make_wm();
        let key = wm.create_window(NoopComponent);
        wm.set_floating_rect(
            key,
            Some(crate::window::FloatRectSpec::Absolute(
                crate::window::FloatRect {
                    x: 10,
                    y: 5,
                    width: 40,
                    height: 20,
                },
            )),
        );
        wm.register_managed_layout(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        let mouse = MouseEvent {
            kind: MouseEventKind::Press(crate::events::MouseButton::Left),
            modifiers: crate::events::KeyModifiers::NONE,
            column: 15,
            row: 8,
        };
        let result = wm.localize_event_content(key, &Event::Mouse(mouse));
        assert!(result.is_some());
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod window_mode_tests {
    use super::*;
    use crate::app_context::AppContext;
    use crate::components::NoopComponent;
    use crate::window::window_manager::MonocleMode;
    use crate::window::window_manager::Window;
    use crate::window::{ComponentKey, FloatRectSpec};
    use crate::wm_config::WmConfig;
    use std::sync::Arc;

    fn make_wm() -> WindowManager<NoopComponent> {
        let mut wm = WindowManager::<NoopComponent>::with_config(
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
        wm
    }

    fn window(key_idx: usize) -> Window {
        Window::new(key_idx, ComponentKey::default())
    }

    #[test]
    fn test_window_mode_precedence() {
        let mut wm = make_wm();
        let mut w = window(1);

        // 1. Base state: Tiled (no flags set)
        assert_eq!(wm.window_mode(&w), WindowMode::Tiled);

        // 2. Floating only: Floating
        w.set_floating_rect(Some(FloatRectSpec::Absolute(Default::default())));
        assert_eq!(wm.window_mode(&w), WindowMode::Floating);

        // 3. Monocle only (non-floating): Monocle
        w.set_floating_rect(None);
        wm.monocle_mode = MonocleMode::On;
        assert_eq!(wm.window_mode(&w), WindowMode::Monocle);

        // 4. Floating + Monocle: Monocle takes precedence
        w.set_floating_rect(Some(FloatRectSpec::Absolute(Default::default())));
        assert_eq!(
            wm.window_mode(&w),
            WindowMode::Monocle,
            "Monocle layout must take precedence over floating chrome rules"
        );

        // 5. Maximized + Floating + Monocle: Maximized takes precedence
        w.set_maximized(true);
        assert_eq!(
            wm.window_mode(&w),
            WindowMode::Maximized,
            "Maximized state must take precedence over all other modes"
        );
    }
}
