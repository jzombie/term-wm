use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(test)]
thread_local! {
    static VISIBLE_ROW_CALL_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn visible_row_call_count_store(val: usize) {
    VISIBLE_ROW_CALL_COUNT.with(|c| c.set(val));
}

#[cfg(test)]
fn visible_row_call_count_load() -> usize {
    VISIBLE_ROW_CALL_COUNT.with(|c| c.get())
}

#[cfg(test)]
fn visible_row_call_count_inc() {
    VISIBLE_ROW_CALL_COUNT.with(|c| c.set(c.get() + 1));
}

use portable_pty::{CommandBuilder, PtySize};
use ratatui::style::{Color as TColor, Modifier, Style};
use term_wm_core::events::{
    Event, KeyCode, KeyKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use term_wm_vt100::MouseProtocolEncoding;

use crate::helpers::{
    color_to_ratatui, decorate_link_style, layout_rect_to_clipped_rect, localize_coordinate,
    localize_coordinate_clamped,
};
use term_wm_core::actions::{EventResult, TermWmAction};
use term_wm_core::components::{Component, ComponentContext, SelectionStatus};
use term_wm_core::hitbox_registry::HitboxId;
use term_wm_core::utils::linkifier::{LinkHandler, LinkOverlay, Linkifier, OverlaySignature};
use term_wm_core::utils::selectable_text::{
    DEFAULT_WORD_EXTRA_CHARS, LogicalPosition, SelectionController, SelectionHost, SelectionRange,
    SelectionViewport, find_word_bounds, handle_selection_mouse, maintain_selection_drag,
};
use term_wm_core::window::WindowKey;
use term_wm_layout_engine::LayoutRect;
use term_wm_pty_engine::input_encoding::{
    key_to_bytes, mouse_event_allowed, mouse_event_to_bytes, paste_to_bytes,
};
use term_wm_pty_engine::{Pane, PtyStatus};

/// Whether the user is forcing native text selection for a mouse event.
///
/// Shift is the universal override; on macOS Option (reported as `alt`) also
/// counts (iTerm2/Terminal.app convention). Alt is intentionally NOT an
/// override on Linux/Windows so SGR `Alt+Click`/`Alt+Drag` modifier bits keep
/// reaching the application (e.g. Emacs/Helix region selection).
///
/// Best-effort: when term-wm runs nested inside a host terminal, the host
/// intercepts Shift+mouse at its OS windowing layer before term-wm sees bytes,
/// so the override only applies to SGR mouse streams that actually reach us.
fn force_native_selection(modifiers: KeyModifiers) -> bool {
    modifiers.shift || (cfg!(target_os = "macos") && modifiers.alt)
}

/// SGR escape that dims the process-completion marker to bright black. The
/// formatting for the exit status line lives only here — never in the app layer.
const SGR_BRIGHT_BLACK: &str = "\x1b[90m";
/// SGR escape that resets all attributes after the completion marker.
const SGR_RESET: &str = "\x1b[0m";
/// Exit code convention for a process killed by SIGINT (128 + signal 2).
pub const SIGINT_EXIT_CODE: u32 = 130;
/// Windows exit code for Ctrl-C (STATUS_CONTROL_C_EXIT).
pub const WINDOWS_CTRL_C_EXIT_CODE: u32 = 3221225786;

pub struct TerminalComponent {
    hitbox_id: HitboxId,
    pane: RefCell<Box<dyn Pane>>,
    last_size: Cell<(u16, u16)>,
    linkifier: Linkifier,
    link_overlay: RefCell<LinkOverlay>,
    link_handler: Option<LinkHandler>,
    command_description: String,
    selection: RefCell<SelectionController>,
    selection_enabled: bool,
    last_scrollback: Cell<usize>,
    last_max_scrollback: Cell<usize>,
    /// `(alternate_screen, evicted_rows)` pair as of the last selection
    /// sync. The evicted-row counter is per grid in the parser (primary
    /// and alternate screen keep separate counters), so the mode must be
    /// stored alongside the count: a sync that observes a different mode
    /// than the baseline resets the baseline (and clears the selection,
    /// whose positions refer to the other grid) instead of subtracting
    /// counts across grids. `None` until the first sync, so output
    /// emitted before the first render does not retroactively shift a
    /// selection.
    last_scrollback_evicted_rows: Cell<Option<(bool, u64)>>,
    last_mode_suppressed_scroll: Cell<bool>,
    reported_alt_screen: Cell<bool>,
    window_key: Option<term_wm_core::window::WindowKey>,
    /// Characters treated as word characters in addition to alphanumeric +
    /// underscore, for double-click word selection. Default (empty) treats
    /// hyphens and other punctuation as word boundaries.
    word_extra_chars: String,
}

impl Component<TermWmAction> for TerminalComponent {
    fn on_mount(
        &mut self,
        key: term_wm_core::window::WindowKey,
        _app: &term_wm_core::app_context::AppContext,
    ) {
        self.window_key = Some(key);
    }

    fn handle_events(
        &mut self,
        event: &Event,
        ctx: &ComponentContext,
    ) -> EventResult<TermWmAction> {
        match event {
            Event::Key(key) => {
                // Standard ANSI/VT100 PTY streams are strictly unidirectional byte
                // triggers on key-down. Key releases are dropped because standard
                // terminal emulators do not emit release sequences, and passing them
                // through would send duplicate bytes or corrupt child process state.
                if key.kind == KeyKind::Release {
                    return EventResult::Ignored;
                }
                if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                    && key.modifiers.shift
                    && !ctx.keyboard_direct()
                {
                    let delta = if key.code == KeyCode::PageUp {
                        10isize
                    } else {
                        -10isize
                    };
                    return EventResult::Action(TermWmAction::Scroll(delta));
                }
                let app_cursor = self.pane.borrow().is_application_cursor_keys_active();
                let bytes = key_to_bytes(key, app_cursor);
                if bytes.is_empty() {
                    return EventResult::Ignored;
                }
                EventResult::Action(TermWmAction::KeyToBytes(bytes))
            }
            Event::Mouse(mouse) => {
                // Re-anchor stored selection rows to the live eviction
                // epoch before mouse handling writes new positions from
                // live pane state. Without this, a drag update processed
                // after streamed output evicted rows would store the
                // cursor in the new epoch while the anchor stayed in the
                // old one, and the next render sync would shift both.
                self.sync_selection_to_scrollback_evictions();
                let area = ctx.screen_area().unwrap_or_default();

                // Mouse capture is split from keyboard Direct Mode: the app
                // only captures the mouse when it explicitly requested mouse
                // tracking with a supported encoding (DECSET 1000/1002/1003 +
                // 1006). Otherwise the WM keeps native mouse handling (text
                // selection, right-click paste, link clicks) — this is what
                // keeps pico/nano selectable on the alternate screen.
                let app_captures_mouse = ctx.mouse_captured();

                // Shift (universal) or Option (macOS only) forces native text
                // selection even in a captured app. Best-effort: it only
                // applies to SGR mouse streams that reach term-wm — when
                // nested inside a host terminal, the host intercepts
                // Shift+mouse first and term-wm receives no bytes.
                let override_active = force_native_selection(mouse.modifiers);
                // Keep a native drag alive even if the override is released
                // mid-gesture so the selection isn't torn by a stray forward.
                let gesture_active = {
                    let selection = self.selection.borrow();
                    selection.button_down() || selection.is_dragging()
                };

                if !app_captures_mouse || override_active || gesture_active {
                    // Right-click paste (Windows Cmd/PS convention).
                    // Only when the WM owns the mouse — in a captured app
                    // right-click passes through to the running program.
                    match mouse.kind {
                        MouseEventKind::Press(MouseButton::Right)
                        | MouseEventKind::Drag(MouseButton::Right) => {
                            return EventResult::Consumed;
                        }
                        MouseEventKind::Release(MouseButton::Right) => {
                            return EventResult::Action(TermWmAction::PasteClipboard);
                        }
                        _ => {}
                    }

                    let selection_ready = self.selection_enabled;
                    if handle_selection_mouse(self, selection_ready, mouse, area) {
                        return EventResult::Consumed;
                    }
                    if self.try_handle_link_click(area, mouse) {
                        return EventResult::Consumed;
                    }
                    // While overriding (or mid native gesture) never forward.
                    return EventResult::Ignored;
                }

                let mut pane = self.pane.borrow_mut();
                let parser_arc = pane.shared_parser();
                let parser = parser_arc.lock().unwrap_or_else(|err| err.into_inner());
                let screen = parser.screen();
                let encoding = screen.mouse_protocol_encoding();

                match encoding {
                    MouseProtocolEncoding::Default | MouseProtocolEncoding::Sgr => {}
                    _ => return EventResult::Ignored,
                }

                let mode = screen.mouse_protocol_mode();
                if !mouse_event_allowed(mode, mouse.kind) {
                    return EventResult::Ignored;
                }
                let Some((local_col, local_row)) =
                    localize_coordinate(area, mouse.column, mouse.row)
                else {
                    return EventResult::Ignored;
                };
                let local = MouseEvent {
                    column: local_col,
                    row: local_row,
                    kind: mouse.kind,
                    modifiers: mouse.modifiers,
                };
                let bytes = mouse_event_to_bytes(&local, encoding);
                if bytes.is_empty() {
                    return EventResult::Ignored;
                }
                EventResult::Action(TermWmAction::MouseToBytes(bytes))
            }
            Event::Paste(text) => {
                let bracketed_paste = {
                    let mut pane = self.pane.borrow_mut();
                    let parser = pane.shared_parser();
                    let parser_lock = parser.lock().unwrap_or_else(|err| err.into_inner());
                    parser_lock.screen().bracketed_paste()
                };
                let bytes = paste_to_bytes(text.as_str(), bracketed_paste);
                EventResult::Action(TermWmAction::KeyToBytes(bytes))
            }
            _ => EventResult::Ignored,
        }
    }

    fn update(
        &mut self,
        action: TermWmAction,
        ctx: &ComponentContext,
        _actions: &mut VecDeque<(WindowKey, TermWmAction)>,
    ) {
        match action {
            TermWmAction::KeyToBytes(bytes) => {
                self.selection.borrow_mut().clear();
                self.pane.borrow_mut().set_scrollback(0);
                if let Some(handle) = ctx.scroll_handle() {
                    handle.scroll_vertical_to(usize::MAX);
                }
                if let Err(err) = self.pane.borrow_mut().write_bytes(&bytes) {
                    tracing::warn!(?err, "terminal input write failed");
                }
            }
            TermWmAction::Scroll(delta) => {
                self.scroll_scrollback(delta);
            }
            TermWmAction::MouseToBytes(bytes) => {
                if let Err(err) = self.pane.borrow_mut().write_bytes(&bytes) {
                    tracing::warn!(?err, "terminal mouse write failed");
                }
            }
            TermWmAction::ClipboardPaste(text) => {
                let bracketed_paste = {
                    let mut pane = self.pane.borrow_mut();
                    let parser = pane.shared_parser();
                    let parser_lock = parser.lock().unwrap_or_else(|err| err.into_inner());
                    parser_lock.screen().bracketed_paste()
                };
                let bytes = paste_to_bytes(text.as_str(), bracketed_paste);
                self.selection.borrow_mut().clear();
                self.pane.borrow_mut().set_scrollback(0);
                if let Some(handle) = ctx.scroll_handle() {
                    handle.scroll_vertical_to(usize::MAX);
                }
                if let Err(err) = self.pane.borrow_mut().write_bytes(&bytes) {
                    tracing::warn!(?err, "terminal paste write failed");
                }
            }
            _ => {}
        }
    }

    fn render(
        &mut self,
        backend: &mut dyn term_wm_render::RenderBackend,
        area: LayoutRect,
        ctx: &ComponentContext,
        registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
    ) {
        if !ctx.focused() {
            self.selection.borrow_mut().clear();
        }
        if area.height == 0 || area.width == 0 {
            return;
        }
        let size = (area.width, area.height);
        let resized = size != self.last_size.get();
        if resized {
            let mut pane = self.pane.borrow_mut();
            let _ = pane.resize(PtySize {
                rows: area.height,
                cols: area.width,
                pixel_width: 0,
                pixel_height: 0,
            });
            self.last_size.set(size);
        }
        // The render-local `area` is offscreen-local; `screen_area` is absolute.
        let screen_area_lr = ctx.screen_area().unwrap_or(LayoutRect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: area.height,
        });
        let _exited = self.pane.borrow_mut().has_exited();
        // Register this terminal's clickable area in the hitbox registry.
        // Use screen coordinates so hit_test matches screen-space mouse positions.
        if let Some(key) = ctx.window_key() {
            registry.register(
                self.hitbox_id,
                term_wm_core::hitbox_registry::ComponentOwner::Window(key),
                screen_area_lr,
            );
        }
        self.render_screen(backend, area, ctx, resized);
    }

    fn destroy(&mut self) {
        // Kill the child process on teardown so the OS reaps it.
        let _ = self.pane.get_mut().kill_child();
    }

    fn selection_status(&self) -> SelectionStatus {
        if !self.selection_enabled {
            return SelectionStatus::default();
        }
        self.sync_selection_to_scrollback_evictions();
        let sel = self.selection.borrow();
        SelectionStatus {
            active: sel.has_selection(),
            dragging: sel.is_dragging(),
        }
    }

    fn selection_text(&self) -> Option<String> {
        if !self.selection_enabled {
            return None;
        }
        // Single lock: sync the selection to the eviction epoch and read
        // the text from the same locked parser, so output processed
        // between two lock acquisitions cannot shift the copied lines
        // out from under the stored range. The retained scrollback
        // count is probed from this locked screen inside the extraction
        // (see `selection_text_for_range_locked`), not read from the
        // pane beforehand: a pre-lock `pane.max_scrollback()` probe
        // would take the parser lock a second time on probing panes
        // and could go stale if scrollback grew or cleared between
        // the two acquisitions.
        let mut pane = self.pane.borrow_mut();
        let parser_arc = pane.shared_parser();
        let mut parser = parser_arc.lock().unwrap_or_else(|err| err.into_inner());
        let (alt_screen, evicted_rows) = {
            let screen = parser.screen();
            (screen.alternate_screen(), screen.scrollback_evicted_rows())
        };
        self.sync_selection_to_evicted_count(alt_screen, evicted_rows);
        let range = self.selection.borrow().selection_range()?.normalized();
        if !range.is_non_empty() {
            return None;
        }
        Self::selection_text_for_range_locked(&mut parser, range)
    }

    fn clear_selection(&mut self) {
        self.selection.get_mut().clear();
    }

    fn paste(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        self.pane.borrow_mut().write_bytes(text.as_bytes()).is_ok()
    }

    fn take_pending_title(&mut self) -> Option<String> {
        self.pane.get_mut().take_pending_title()
    }

    fn sync_pty_state(&mut self) {
        // Render-free stream sync for unmapped windows: processes pending
        // terminal state, clears dirty, and wakes the reader's burst-budget
        // wait without touching layout, hitboxes, or repaint flags.
        self.pane.borrow_mut().sync_screen();
    }

    fn take_alternate_screen_transition(&mut self) -> Option<bool> {
        let current = self.pane.get_mut().alternate_screen();
        if current != self.reported_alt_screen.get() {
            self.reported_alt_screen.set(current);
            Some(current)
        } else {
            None
        }
    }

    fn set_selection_enabled(&mut self, enabled: bool) {
        if self.selection_enabled == enabled {
            return;
        }
        self.selection_enabled = enabled;
        if !enabled {
            self.selection.get_mut().clear();
        }
    }

    fn hitbox_id(&self) -> Option<HitboxId> {
        Some(self.hitbox_id)
    }
}

impl TerminalComponent {
    /// Return a reasonable default PTY size used when spawning a terminal
    /// when the caller doesn't need to pick a custom size.
    pub fn default_pty_size() -> PtySize {
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    /// Construct a terminal wrapper around any Pane implementation.
    pub fn from_pane(pane: Box<dyn Pane>) -> Self {
        Self {
            hitbox_id: HitboxId::new(),
            pane: RefCell::new(pane),
            last_size: Cell::new((80, 24)),
            linkifier: Linkifier::new(),
            link_overlay: RefCell::new(LinkOverlay::new()),
            link_handler: None,
            command_description: "pane-override".to_string(),
            selection: RefCell::new(SelectionController::new()),
            selection_enabled: false,
            last_scrollback: Cell::new(0),
            last_max_scrollback: Cell::new(0),
            last_scrollback_evicted_rows: Cell::new(None),
            last_mode_suppressed_scroll: Cell::new(false),
            reported_alt_screen: Cell::new(false),
            window_key: None,
            word_extra_chars: DEFAULT_WORD_EXTRA_CHARS.to_string(),
        }
    }

    /// Append a dimmed process-completion marker directly into the VT100 buffer.
    /// Safe to call after the child has exited (bypasses the closed PTY master).
    pub fn append_process_exit(&mut self, status: Option<&portable_pty::ExitStatus>) {
        let msg = match status {
            Some(st) => {
                if let Some(sig) = st.signal() {
                    format!("\r\n{SGR_BRIGHT_BLACK}[Process aborted: {sig}]{SGR_RESET}\r\n")
                } else if st.exit_code() == SIGINT_EXIT_CODE
                    || st.exit_code() == WINDOWS_CTRL_C_EXIT_CODE
                {
                    format!("\r\n{SGR_BRIGHT_BLACK}[Process aborted: Interrupted]{SGR_RESET}\r\n")
                } else if !st.success() {
                    format!(
                        "\r\n{SGR_BRIGHT_BLACK}[Process completed with exit code: {}]{SGR_RESET}\r\n",
                        st.exit_code()
                    )
                } else {
                    format!("\r\n{SGR_BRIGHT_BLACK}[Process completed]{SGR_RESET}\r\n")
                }
            }
            None => format!("\r\n{SGR_BRIGHT_BLACK}[Process connection dropped]{SGR_RESET}\r\n"),
        };
        let parser_arc = self.pane.borrow_mut().shared_parser();
        let mut parser = parser_arc.lock().unwrap_or_else(|err| err.into_inner());
        parser.process(msg.as_bytes());
    }

    pub fn write_bytes(&mut self, input: &[u8]) -> std::io::Result<()> {
        self.pane.get_mut().write_bytes(input)
    }

    /// Attach a callback to the underlying PTY's status event stream.
    /// Call after `open_window` so the closure can capture the known `WindowKey`.
    pub fn set_pty_callback<F>(&self, f: F)
    where
        F: Fn(term_wm_pty_engine::PtyStatus) + Send + Sync + 'static,
    {
        self.pane
            .borrow_mut()
            .set_status_callback(Some(Box::new(f)));
    }

    #[allow(clippy::collapsible_if)]
    pub fn has_exited(&mut self) -> bool {
        let pane = self.pane.get_mut();
        let exited = pane.has_exited();
        if exited {
            if let Some(status) = pane.take_exit_status()
                && !status.success()
            {
                tracing::error!(
                    "Terminal exited with error: {:?} (Command: {})",
                    status,
                    self.command_description
                );
            }
        }
        exited
    }

    /// Sync the pane's screen state (DSR responses, foreground polling) — the
    /// same per-frame call `render` makes. Exposed so callers (and tests) can
    /// drive exit detection without a full render pass.
    pub fn sync_screen(&mut self) {
        self.pane.borrow_mut().sync_screen();
    }

    pub fn exit_status(&self) -> Option<portable_pty::ExitStatus> {
        self.pane.borrow().exit_status()
    }

    /// Attempt to reap the child and populate exit_status without firing callbacks.
    /// Retries with brief backoff to allow the kernel to finalize process teardown
    /// after PTY pipe EOF. Returns true once the child has been reaped.
    pub fn try_reap(&mut self) -> bool {
        self.pane.borrow_mut().try_reap()
    }

    pub fn take_exit_status(&mut self) -> Option<portable_pty::ExitStatus> {
        self.pane.get_mut().take_exit_status()
    }

    pub fn bytes_received(&self) -> usize {
        self.pane.borrow().bytes_received()
    }

    pub fn last_bytes_text(&self) -> String {
        self.pane.borrow().last_bytes_text()
    }

    pub fn set_link_handler(&mut self, handler: Option<LinkHandler>) {
        self.link_handler = handler;
    }

    pub fn set_link_handler_fn<F>(&mut self, handler: F)
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        self.link_handler = Some(Arc::new(handler));
    }

    /// Direct access to internal state for testing scroll sync logic.
    #[cfg(test)]
    pub fn set_last_scrollback(&mut self, val: usize) {
        self.last_scrollback.set(val);
    }

    #[cfg(test)]
    pub fn set_last_max_scrollback(&mut self, val: usize) {
        self.last_max_scrollback.set(val);
    }

    /// Test-only: prime `last_size` so a subsequent `render` at a different
    /// area is treated as a resize (`resized == true` in the scroll sync).
    #[cfg(test)]
    pub fn set_last_size(&mut self, width: u16, height: u16) {
        self.last_size.set((width, height));
    }

    #[cfg(test)]
    pub fn last_mode_suppressed_scroll(&self) -> bool {
        self.last_mode_suppressed_scroll.get()
    }

    #[cfg(test)]
    pub fn pane_mut(&mut self) -> &mut Box<dyn Pane> {
        self.pane.get_mut()
    }

    pub fn take_pending_title(&mut self) -> Option<String> {
        self.pane.get_mut().take_pending_title()
    }

    fn render_screen(
        &self,
        backend: &mut dyn term_wm_render::RenderBackend,
        area: LayoutRect,
        ctx: &ComponentContext,
        resized: bool,
    ) {
        let screen_area = ctx.screen_area().unwrap_or(area);

        // 1. PULL EXTERNAL SCROLL STATE FIRST — apply scroll wheel changes
        //    to internal scrollback before drag maintenance uses them.
        let sb_before_drag = {
            let clipped = layout_rect_to_clipped_rect(area);
            let mut pane = self.pane.borrow_mut();

            if let Some(handle) = ctx.scroll_handle() {
                // Alt-screen apps own their scroll region; WM scroll
                // sync must stay suppressed even when focus (direct
                // mode) is briefly elsewhere, e.g. palette open.
                let suppress_scroll = ctx.keyboard_direct() || pane.alternate_screen();

                if suppress_scroll {
                    handle.set_content_size(clipped.width as usize, clipped.height as usize);
                    pane.set_scrollback(0);
                    self.last_mode_suppressed_scroll.set(true);
                } else {
                    let used = pane.max_scrollback();
                    handle.set_content_size(clipped.width as usize, used + clipped.height as usize);

                    if self.last_mode_suppressed_scroll.get() {
                        self.last_mode_suppressed_scroll.set(false);
                        pane.set_scrollback(0);
                        handle.scroll_vertical_to(usize::MAX);
                    } else {
                        let current_sb = pane.scrollback();
                        let view_offset = ctx.viewport().offset_y;
                        if current_sb == 0 {
                            if resized {
                                // Resize artifact: view_offset is stale (the
                                // ScrollView clamped it against old geometry
                                // before set_content_size ran). Stay at the tail
                                // so the prompt doesn't duplicate / jump up.
                                handle.scroll_vertical_to(usize::MAX);
                            } else if view_offset < self.last_max_scrollback.get().saturating_sub(1)
                            {
                                let target_sb = used.saturating_sub(view_offset);
                                pane.set_scrollback(target_sb);
                            } else {
                                handle.scroll_vertical_to(usize::MAX);
                            }
                        } else if current_sb != self.last_scrollback.get() {
                            let new_offset = used.saturating_sub(current_sb);
                            handle.scroll_vertical_to(new_offset);
                        } else {
                            let target_sb = used.saturating_sub(view_offset);
                            if target_sb != current_sb {
                                pane.set_scrollback(target_sb);
                            }
                        }
                    }
                    self.last_max_scrollback.set(used);
                }
            }
            pane.scrollback()
        };

        // 2a. PRE-SYNC THE SELECTION BEFORE DRAG MAINTENANCE reads live
        //     pane state. Maintenance writes the drag cursor from live
        //     scrollback/max values, so the stored anchor must first be
        //     re-anchored to the current eviction epoch (issue #422);
        //     otherwise anchor and cursor end up in different epochs and
        //     the snapshot sync in step 4 shifts both. Only an active
        //     drag rewrites positions here, so only then is the extra
        //     lock worthwhile.
        let drag_active = self.selection.borrow().is_dragging();
        if drag_active {
            self.sync_selection_to_scrollback_evictions();
        }

        // 2. MAINTAIN DRAG SELECTION — using accurate, freshly-pulled scroll state
        {
            let mut sel_guard = self.selection.borrow_mut();
            let mut dh = RenderDragHost {
                selection: &mut sel_guard,
                pane: &self.pane,
                viewport_width: area.width,
                viewport_height: area.height,
                word_extra_chars: &self.word_extra_chars,
            };
            maintain_selection_drag(&mut dh, screen_area);
        }

        // 3. PUSH INTERNAL AUTO-SCROLLS back to parent ScrollView
        //    (only if scrollback changed during drag maintenance above)
        let mut pane = self.pane.borrow_mut();
        let new_sb = pane.scrollback();
        if new_sb != sb_before_drag
            && !ctx.keyboard_direct()
            && let Some(handle) = ctx.scroll_handle()
        {
            let used = pane.max_scrollback();
            handle.scroll_vertical_to(used.saturating_sub(new_sb));
        }
        self.last_scrollback.set(new_sb);

        // 4. SNAPSHOT THE SCREEN AND RE-ANCHOR THE SELECTION TO IT,
        //    cloned once here, after drag maintenance and the scroll
        //    push-back above, and used as the render source below.
        //    Taking the clone after step 2 means an autoscroll triggered
        //    by drag maintenance is drawn this frame at its new offset
        //    (no one-frame lag, no highlight computed at the new offset
        //    drawn over the stale viewport), and syncing against this
        //    clone's mode and evicted-row count (instead of locking the
        //    parser separately) keeps the anchor, the highlight row
        //    base, and the rendered text in the same eviction epoch even
        //    if the reader thread processes more output later in the
        //    frame (issue #422). The clone is detached, so probing its
        //    scrollback length for the row base cannot disturb the pane.
        // Call sync_screen() to handle DSR, foreground polling.
        pane.sync_screen();
        // Clone screen once under lock then drop before heavy
        // iteration. Holding Arc<Mutex<Parser>> for O(rows*cols) blocks
        // the PTY reader's process(&buf) under heavy output and causes
        // the Windows deadlock when toggling tiling (resize) while the
        // CPU is saturated. `bytes_received` is read under the same lock
        // immediately before cloning, and the PTY reader increments it
        // only after processing under that lock, so the count stamped
        // into the link-overlay signature can never lead the cloned
        // screen contents.
        let parser_arc = pane.shared_parser();
        let (mut screen, bytes_seen, alt_screen_now, evicted_now) = {
            let parser = parser_arc.lock().unwrap_or_else(|err| err.into_inner());
            let bytes_seen = pane.bytes_received();
            let screen = parser.screen().clone();
            let alt_screen_now = screen.alternate_screen();
            let evicted_now = screen.scrollback_evicted_rows();
            (screen, bytes_seen, alt_screen_now, evicted_now)
        };
        let snapshot_offset = screen.scrollback();
        screen.set_scrollback(usize::MAX);
        let snapshot_used = screen.scrollback();
        screen.set_scrollback(snapshot_offset);
        let snapshot_row_base = snapshot_used.saturating_sub(snapshot_offset);
        self.sync_selection_to_evicted_count(alt_screen_now, evicted_now);

        // 5. Shadow to clipped Rect for ratatui rendering
        let area = layout_rect_to_clipped_rect(area);

        // Cursor visibility, the link-overlay signature, and the selection
        // row base all describe the snapshot actually being drawn, so they
        // come from the clone taken in step 4, not from live pane state
        // that may have moved on since (reader evictions after the
        // snapshot). `new_sb` above still feeds the scroll-sync baseline.
        let scrollback_value = snapshot_offset;
        let show_cursor = scrollback_value == 0;
        let selection_row_base = snapshot_row_base;
        let selection_range = if self.selection_enabled {
            self.selection
                .borrow()
                .selection_range()
                .filter(|r| r.is_non_empty())
                .map(|r| r.normalized())
        } else {
            None
        };
        let backend = crate::helpers::downcast_ratatui(backend);
        let buffer = &mut backend.buffer;

        let visible = area.intersection(buffer.area);
        if visible.width == 0 || visible.height == 0 {
            self.link_overlay.borrow_mut().clear();
            return;
        }

        let start_col = visible.x.saturating_sub(area.x);
        let start_row = visible.y.saturating_sub(area.y);

        // `screen` is the snapshot cloned in step 4; sync_screen() was
        // already called there before cloning, and `bytes_seen` was read
        // under the same lock immediately before the clone.

        let signature = OverlaySignature::new(
            bytes_seen,
            scrollback_value,
            area.width,
            area.height,
            start_row,
            start_col,
        );
        if !self.link_overlay.borrow().is_signature_current(&signature) {
            let viewport_height = area.height as usize;
            let viewport_width = area.width as usize;
            let mut row_data: Vec<(usize, usize, String, Vec<usize>)> =
                Vec::with_capacity(visible.height as usize);
            for row in start_row..start_row + visible.height {
                let viewport_row = row.saturating_sub(start_row) as usize;
                if viewport_row >= viewport_height {
                    continue;
                }
                #[cfg(test)]
                {
                    visible_row_call_count_inc();
                }
                let Some(vt_row) = screen.visible_row(row) else {
                    // No row data — fill with spaces
                    let mut line = String::with_capacity(visible.width as usize);
                    let mut offsets = Vec::with_capacity(visible.width as usize + 1);
                    offsets.push(0);
                    for _ in start_col..start_col + visible.width {
                        line.push(' ');
                        offsets.push(line.len());
                    }
                    row_data.push((viewport_row, start_col as usize, line, offsets));
                    continue;
                };
                let mut line = String::with_capacity(visible.width as usize);
                let mut offsets = Vec::with_capacity(visible.width as usize + 1);
                offsets.push(0);
                for col in start_col..start_col + visible.width {
                    let ch = vt_row
                        .get(col)
                        .and_then(|cell| cell.contents().chars().next())
                        .unwrap_or(' ');
                    line.push(ch);
                    offsets.push(line.len());
                }
                row_data.push((viewport_row, start_col as usize, line, offsets));
            }
            self.link_overlay.borrow_mut().update_view(
                signature,
                viewport_height,
                viewport_width,
                &row_data,
                &self.linkifier,
            );
        }

        let focused = ctx.focused();
        for row in start_row..start_row + visible.height {
            let cell_y = area.y.saturating_add(row);
            let viewport_row = row.saturating_sub(start_row) as usize;
            #[cfg(test)]
            {
                visible_row_call_count_inc();
            }
            let Some(vt_row) = screen.visible_row(row) else {
                continue;
            };
            for col in start_col..start_col + visible.width {
                let cell_x = area.x.saturating_add(col);
                let viewport_col = col.saturating_sub(start_col) as usize;

                if let Some(cell) = vt_row.get(col) {
                    let mut symbol = cell.contents().chars().next().unwrap_or(' ');
                    let (fg, bg) = resolve_colors(cell);
                    let mut style = Style::default();
                    if let Some(fg) = fg {
                        style = style.fg(fg);
                    }
                    if let Some(bg) = bg {
                        style = style.bg(bg);
                    }
                    if cell.bold() {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    if cell.dim() {
                        style = style.add_modifier(Modifier::DIM);
                    }
                    if cell.italic() {
                        style = style.add_modifier(Modifier::ITALIC);
                    }
                    if cell.underline() {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                    if cell.inverse() {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    if cell.is_wide_continuation() {
                        symbol = ' ';
                    }

                    let theme = ctx.config().theme;
                    if self
                        .link_overlay
                        .borrow()
                        .is_link_cell(viewport_row, viewport_col)
                    {
                        style = decorate_link_style(style, &theme);
                    }

                    if let Some(range) = selection_range {
                        let abs_row = selection_row_base.saturating_add(row as usize);
                        let abs_col = col as usize;
                        if range.contains(LogicalPosition::new(abs_row, abs_col)) {
                            style = style
                                .bg(color_to_ratatui(theme.selection_bg))
                                .fg(color_to_ratatui(theme.selection_fg));
                        }
                    }

                    if let Some(buf_cell) = buffer.cell_mut((cell_x, cell_y)) {
                        let mut buf = [0u8; 4];
                        if bg.is_none() {
                            buf_cell.reset();
                        }
                        let sym = symbol.encode_utf8(&mut buf);
                        buf_cell.set_symbol(sym).set_style(style);
                    }
                } else if let Some(buf_cell) = buffer.cell_mut((cell_x, cell_y)) {
                    buf_cell.reset();
                    buf_cell.set_symbol(" ");
                }
            }
        }

        // Clear dirty and notify reader thread via Condvar.
        // This is the primary mechanism for I/O burst budget backpressure.
        pane.clear_dirty_and_notify();

        if focused && !screen.hide_cursor() && show_cursor {
            let (row, col) = screen.cursor_position();
            if row < area.height
                && col < area.width
                && let Some(cell) = buffer.cell_mut((area.x + col, area.y + row))
            {
                cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
            }
        }
    }
}

/// RAII guard that saves and restores the vt100 scrollback position.
/// Guarantees restoration even on panic or early return.
struct ScrollbackGuard<'a> {
    screen: &'a mut term_wm_vt100::Screen,
    original_offset: usize,
}

impl<'a> ScrollbackGuard<'a> {
    fn new(screen: &'a mut term_wm_vt100::Screen) -> Self {
        let original_offset = screen.scrollback();
        Self {
            screen,
            original_offset,
        }
    }
}

impl<'a> Drop for ScrollbackGuard<'a> {
    fn drop(&mut self) {
        self.screen.set_scrollback(self.original_offset);
    }
}

/// Resolve the word bounds around `pos` in the pane's rendered grid. Mirrors
/// `selection_text_for_range` scrollback pagination: `max_scrollback` is read
/// before locking the parser, and `ScrollbackGuard` restores the parser's
/// scrollback on drop.
fn word_range_at_in_pane(
    pane: &RefCell<Box<dyn Pane>>,
    pos: LogicalPosition,
    extra_chars: &str,
) -> Option<SelectionRange> {
    let mut pane = pane.borrow_mut();
    let max_scrollback = pane.max_scrollback();
    let parser_arc = pane.shared_parser();
    let mut parser = parser_arc.lock().unwrap_or_else(|err| err.into_inner());
    let screen = parser.screen_mut();

    let (viewport_rows, cols) = screen.size();
    if viewport_rows == 0 || cols == 0 {
        return None;
    }

    let guard = ScrollbackGuard::new(screen);
    guard.screen.set_scrollback(max_scrollback);
    let vt100_max_scrollback = guard.screen.scrollback();
    let vt100_total_lines = vt100_max_scrollback + viewport_rows as usize;
    let offset_from_pane_to_vt100 = max_scrollback.saturating_sub(vt100_max_scrollback);

    let vt100_row = pos.row.saturating_sub(offset_from_pane_to_vt100);
    if vt100_row >= vt100_total_lines {
        return None;
    }
    let viewport_start = vt100_row.min(vt100_max_scrollback);
    let offset = vt100_max_scrollback.saturating_sub(viewport_start);
    guard.screen.set_scrollback(offset);
    let viewport_row = (vt100_row - viewport_start) as u16;
    if viewport_row >= viewport_rows {
        return None;
    }

    // Per-cell character stream; wide-continuation cells repeat the lead char
    // so wide glyphs count as word characters across both cells.
    let mut cells: Vec<Option<char>> = Vec::with_capacity(cols as usize);
    for col in 0..cols {
        match guard.screen.cell(viewport_row, col) {
            Some(c) if c.is_wide_continuation() => cells.push(cells.last().copied().flatten()),
            Some(c) => cells.push(c.contents().chars().next()),
            None => cells.push(None),
        }
    }
    if cells.is_empty() {
        return None;
    }
    let index = pos.column.min(cells.len().saturating_sub(1));
    let (start, end) = find_word_bounds(&cells, index, extra_chars);
    if start == end {
        return None;
    }
    Some(SelectionRange {
        start: LogicalPosition::new(pos.row, start),
        end: LogicalPosition::new(pos.row, end),
    })
}

impl SelectionViewport for TerminalComponent {
    fn selection_viewport(&self, area: LayoutRect) -> LayoutRect {
        area
    }

    fn logical_position_from_point(
        &mut self,
        area: LayoutRect,
        column: u16,
        row: u16,
    ) -> Option<LogicalPosition> {
        TerminalComponent::logical_position_from_point(self, area, column, row)
    }

    fn word_range_at(&mut self, pos: LogicalPosition) -> Option<SelectionRange> {
        word_range_at_in_pane(&self.pane, pos, &self.word_extra_chars)
    }

    fn scroll_selection_vertical(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        self.scroll_scrollback(-delta);
    }

    fn scroll_selection_horizontal(&mut self, _delta: isize) {}
}

impl SelectionHost for TerminalComponent {
    fn selection_controller(&mut self) -> &mut SelectionController {
        self.selection.get_mut()
    }
}

#[cfg(unix)]
pub fn default_shell() -> String {
    std::env::var("SHELL")
        .unwrap_or_else(|_| term_wm_core::constants::DEFAULT_SHELL_FALLBACK.to_string())
}

#[cfg(windows)]
pub fn default_shell() -> String {
    std::env::var("COMSPEC")
        .unwrap_or_else(|_| term_wm_core::constants::DEFAULT_SHELL_FALLBACK.to_string())
}

pub fn default_shell_command() -> CommandBuilder {
    let mut cmd = CommandBuilder::new(default_shell());
    if let Ok(cwd) = std::env::current_dir() {
        cmd.cwd(cwd);
    }

    cmd
}

impl TerminalComponent {
    /// Shift the stored selection by the number of scrollback rows the
    /// pane evicted since the last sync (issue #422). Selection rows are
    /// combined scrollback-plus-viewport indexes, and each eviction drops
    /// every retained line by one index, so without this shift a selection
    /// made in scrollback slides onto newer lines while output streams.
    /// Must run before any code writes new positions into the controller
    /// from live pane state (mouse drags, drag maintenance) or reads the
    /// stored range against live content, otherwise endpoints from
    /// different eviction epochs get shifted together. Idempotent within
    /// a frame: the baseline advances on every call.
    fn sync_selection_to_scrollback_evictions(&self) {
        // Read the mode and the counter from the same locked screen, so
        // the pair always describes one grid even if a full-screen app
        // toggles the alternate screen concurrently.
        let (alt_screen_now, evicted_now) = {
            let mut pane = self.pane.borrow_mut();
            let parser_arc = pane.shared_parser();
            let parser = parser_arc.lock().unwrap_or_else(|err| err.into_inner());
            let screen = parser.screen();
            (screen.alternate_screen(), screen.scrollback_evicted_rows())
        };
        self.sync_selection_to_evicted_count(alt_screen_now, evicted_now);
    }

    /// Baseline-advancing core of the eviction sync, taking the mode and
    /// count from a caller-held locked screen or snapshot so the render
    /// path can sync against the exact screen clone it is about to draw
    /// instead of locking the parser a second time (which would let
    /// output processed between the two locks desynchronize the
    /// highlight from the cloned text).
    ///
    /// The parser counter is per grid (see
    /// `Screen::scrollback_evicted_rows` in term-wm-vt100), so when the
    /// observed mode differs from the baseline mode the baseline resets
    /// without shifting and the selection clears: its stored positions
    /// address the other grid's content, and subtracting counts across
    /// grids would invent evictions that never happened on either grid
    /// (the phantom-shift half of issue #422 across an alternate-screen
    /// round trip).
    fn sync_selection_to_evicted_count(&self, alt_screen_now: bool, evicted_now: u64) {
        let delta = match self.last_scrollback_evicted_rows.get() {
            Some((previous_alt_screen, previous_count))
                if previous_alt_screen == alt_screen_now =>
            {
                evicted_now.saturating_sub(previous_count)
            }
            Some(_) => {
                self.selection.borrow_mut().clear();
                0
            }
            None => 0,
        };
        self.last_scrollback_evicted_rows
            .set(Some((alt_screen_now, evicted_now)));
        if delta > 0 {
            let shift = usize::try_from(delta).unwrap_or(usize::MAX);
            self.selection.borrow_mut().shift_selection_rows(shift);
        }
    }

    fn scroll_scrollback(&mut self, delta: isize) {
        let pane = self.pane.get_mut();
        let current = pane.scrollback() as isize;
        let next = (current + delta).clamp(0, pane.scrollback_len() as isize) as usize;
        pane.set_scrollback(next);
    }

    fn logical_position_from_point(
        &mut self,
        area: LayoutRect,
        column: u16,
        row: u16,
    ) -> Option<LogicalPosition> {
        let (local_col, local_row) = localize_coordinate_clamped(area, column, row)?;
        let pane = self.pane.get_mut();
        let scrollback_value = pane.scrollback();
        let used = pane.max_scrollback();
        let row_base = used.saturating_sub(scrollback_value);
        Some(LogicalPosition::new(
            row_base.saturating_add(local_row as usize),
            local_col as usize,
        ))
    }

    /// Extraction core of `selection_text`, running against a parser the
    /// caller already locked (and synced the selection against). The
    /// retained scrollback count is probed from this locked screen, so
    /// the pane coordinate mapping below uses the same epoch as the
    /// sync and the copied rows, with no second lock acquisition (some
    /// panes lock the parser internally to report `max_scrollback`,
    /// which would deadlock here, and a pre-lock read could go stale
    /// if scrollback grew or cleared in between).
    fn selection_text_for_range_locked(
        parser: &mut term_wm_vt100::Parser,
        range: SelectionRange,
    ) -> Option<String> {
        let screen = parser.screen_mut();

        let (viewport_rows, cols) = screen.size();
        if viewport_rows == 0 || cols == 0 {
            return None;
        }

        let guard = ScrollbackGuard::new(screen);

        // Probe the exact retained scrollback count from the locked
        // screen. `set_scrollback` clamps to the retained length, so
        // this is an O(1) field read even with `usize::MAX` (the render
        // snapshot probes its clone the same way); the guard restores
        // the original offset on drop, including on the early returns
        // below.
        guard.screen.set_scrollback(usize::MAX);
        let vt100_max_scrollback = guard.screen.scrollback();
        let vt100_total_lines = vt100_max_scrollback + viewport_rows as usize;

        // Stored selection rows are combined scrollback-plus-viewport
        // indexes (the eviction sync above keeps them in this locked
        // epoch), and panes report `max_scrollback` as the retained
        // count in that same space, so no pane-to-vt100 offset
        // translation is needed here.
        let mut end_row = range.end.row;
        let mut end_col = range.end.column;
        if end_col == 0 && end_row > range.start.row {
            end_row = end_row.saturating_sub(1);
            end_col = cols as usize;
        }

        let vt100_start_row = range.start.row;
        let vt100_end_row = end_row;

        // Clamp to actual vt100 bounds
        let vt100_start_row = vt100_start_row.min(vt100_total_lines.saturating_sub(1));
        let vt100_end_row = vt100_end_row.min(vt100_total_lines.saturating_sub(1));
        let start_col = range.start.column.min(cols as usize);
        let end_col = end_col.min(cols as usize);

        if vt100_end_row < vt100_start_row {
            return None;
        }

        let mut result = String::new();

        // Paginate using the combined vt100 coordinates
        for absolute_row in vt100_start_row..=vt100_end_row {
            let viewport_start = absolute_row.min(vt100_max_scrollback);
            let offset = vt100_max_scrollback - viewport_start;
            guard.screen.set_scrollback(offset);

            // `viewport_row` is the viewport-relative row index (0..height)
            // for `absolute_row` after the `set_scrollback(offset)` above —
            // the coordinate space `contents_between` / `row_wrapped` expect.
            let viewport_row = (absolute_row - viewport_start) as u16;

            // Bounds-guard BEFORE any screen query: never pass an out-of-range
            // row index to the grid, even defensively, so scrollback/resize
            // races cannot issue an out-of-bounds coordinate.
            if viewport_row >= viewport_rows {
                continue;
            }

            let col_start = if absolute_row == vt100_start_row {
                start_col as u16
            } else {
                0
            };

            let col_end = if absolute_row == vt100_end_row {
                end_col as u16
            } else {
                cols
            };

            let line =
                guard
                    .screen
                    .contents_between(viewport_row, col_start, viewport_row, col_end);

            // Soft-wrapped rows join with the following row (no `\n`).  Strip
            // trailing padding so terminal-width blank cells cannot leak into
            // the middle of a joined continuous string.
            let wrapped = guard.screen.row_wrapped(viewport_row);
            let line = if wrapped {
                line.trim_end_matches(' ').to_owned()
            } else {
                line
            };
            result.push_str(&line);

            // Only push `\n` after a row that is NOT soft-wrapped (and not the
            // last row).  `viewport_row` was validated in-bounds above.
            if absolute_row < vt100_end_row && !wrapped {
                result.push('\n');
            }
        }

        Some(result)
    }

    pub fn terminate(&mut self) {
        let _ = self.pane.get_mut().kill_child();
    }

    pub fn take_parts(
        &mut self,
    ) -> Option<(
        Box<dyn portable_pty::Child + Send + Sync>,
        std::thread::JoinHandle<()>,
    )> {
        self.pane.get_mut().take_parts()
    }

    pub fn set_status_callback(&mut self, cb: Option<Box<dyn Fn(PtyStatus) + Send + Sync>>) {
        self.pane.get_mut().set_status_callback(cb);
    }

    /// Configure extra characters treated as word characters for double-click
    /// word selection, in addition to alphanumeric + underscore. Default is
    /// empty, so punctuation like `-` acts as a word boundary.
    pub fn set_word_extra_chars(&mut self, chars: &str) {
        self.word_extra_chars = chars.to_string();
    }

    fn link_at_position(&self, area: LayoutRect, mouse: &MouseEvent) -> Option<String> {
        let (local_x, local_y) = localize_coordinate(area, mouse.column, mouse.row)?;
        self.link_overlay
            .borrow()
            .link_at(local_y as usize, local_x as usize)
    }

    fn try_handle_link_click(&mut self, area: LayoutRect, mouse: &MouseEvent) -> bool {
        if !matches!(mouse.kind, MouseEventKind::Press(MouseButton::Left)) {
            return false;
        }

        if let Some(url) = self.link_at_position(area, mouse)
            && self.invoke_link_handler(&url)
        {
            return true;
        }

        false
    }

    fn invoke_link_handler(&self, url: &str) -> bool {
        if let Some(handler) = &self.link_handler {
            handler(url)
        } else {
            webbrowser::open(url).is_ok()
        }
    }
}

/// Helper that bridges interior-mutability fields to the `SelectionViewport` /
/// `SelectionHost` traits so `maintain_selection_drag` can be called from
/// `render(&self)`.
struct RenderDragHost<'a> {
    selection: &'a mut SelectionController,
    pane: &'a RefCell<Box<dyn Pane>>,
    viewport_width: u16,
    viewport_height: u16,
    word_extra_chars: &'a str,
}

impl SelectionViewport for RenderDragHost<'_> {
    fn selection_viewport(&self, area: LayoutRect) -> LayoutRect {
        area
    }

    fn selection_viewport_offsets(&self) -> (usize, usize) {
        let mut pane = self.pane.borrow_mut();
        let scrollback = pane.scrollback();
        let used = pane.max_scrollback();
        (0, used.saturating_sub(scrollback))
    }

    fn selection_content_size(&self) -> (usize, usize) {
        let mut pane = self.pane.borrow_mut();
        let used = pane.max_scrollback();
        (
            self.viewport_width as usize,
            used + self.viewport_height as usize,
        )
    }

    fn logical_position_from_point(
        &mut self,
        area: LayoutRect,
        column: u16,
        row: u16,
    ) -> Option<LogicalPosition> {
        let (local_col, local_row) = localize_coordinate_clamped(area, column, row)?;
        let mut pane = self.pane.borrow_mut();
        let scrollback_value = pane.scrollback();
        let used = pane.max_scrollback();
        let row_base = used.saturating_sub(scrollback_value);
        Some(LogicalPosition::new(
            row_base.saturating_add(local_row as usize),
            local_col as usize,
        ))
    }

    fn word_range_at(&mut self, pos: LogicalPosition) -> Option<SelectionRange> {
        word_range_at_in_pane(self.pane, pos, self.word_extra_chars)
    }

    fn scroll_selection_vertical(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let mut pane = self.pane.borrow_mut();
        let current = pane.scrollback() as isize;
        let next = (current - delta).clamp(0, pane.scrollback_len() as isize) as usize;
        pane.set_scrollback(next);
    }

    fn scroll_selection_horizontal(&mut self, _delta: isize) {}
}

impl SelectionHost for RenderDragHost<'_> {
    fn selection_controller(&mut self) -> &mut SelectionController {
        self.selection
    }
}

/// Resolve a grid cell to ratatui colors using cell-local attributes only.
///
/// A cell whose color is `Default` maps to `None` (the terminal default),
/// regardless of which SGR attributes the child happens to have left active
/// at frame time. Falling back to the screen's live active colors instead
/// repaints every default cell with the trailing SGR state (issue #115:
/// PowerShell leaves yellow active, so all surrounding text turned yellow).
/// The emulator already stores BCE-correct per-cell colors at write time,
// so the renderer must not reinterpret them afterwards.
#[allow(dead_code)]
fn resolve_colors(cell: &term_wm_vt100::Cell) -> (Option<TColor>, Option<TColor>) {
    let mut fg = resolve_color(cell.fgcolor());
    let bg = resolve_color(cell.bgcolor());
    if cell.bold() {
        fg = brighten_indexed(fg);
    }
    (fg, bg)
}

fn vt_color_to_ratatui(color: term_wm_vt100::Color) -> Option<TColor> {
    #[allow(unused_imports)]
    use term_wm_core::term_color::map_rgb_to_color;
    match color {
        term_wm_vt100::Color::Default => None,
        term_wm_vt100::Color::Idx(idx) => Some(TColor::Indexed(idx)),
        term_wm_vt100::Color::Rgb(r, g, b) => Some(crate::helpers::map_rgb_to_ratatui(r, g, b)),
    }
}

fn resolve_color(color: term_wm_vt100::Color) -> Option<TColor> {
    // Default maps to Reset (No Color), which ratatui treats as inherit /
    // transparent. Explicit colors pass through unchanged.
    vt_color_to_ratatui(color)
}

fn brighten_indexed(color: Option<TColor>) -> Option<TColor> {
    match color {
        Some(TColor::Indexed(idx)) if idx < 8 => Some(TColor::Indexed(idx + 8)),
        _ => color,
    }
}

/// Simulated terminal pane for testing scroll synchronization logic without a
/// real PTY process.
///
/// Also tracks written bytes so paste-forwarding tests can verify the exact
/// byte sequence written to the child PTY (wrapped vs. raw).
#[cfg(test)]
struct TestPane {
    parser: std::sync::Arc<std::sync::Mutex<term_wm_vt100::Parser>>,
    current_scrollback: usize,
    max_sb: usize,
    /// When set, `max_scrollback` reports this simulated used value
    /// instead of probing the parser. Scroll-sync tests use it to
    /// simulate a populated scrollback on an otherwise empty parser;
    /// selection tests use the default probing behavior, matching the
    /// real `Pty` pane.
    reported_max_scrollback: Option<usize>,
    alt_screen: bool,
    pending_title: Option<String>,
    kill_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    sync_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    written_bytes: Vec<u8>,
}

#[cfg(test)]
impl TestPane {
    fn new(max_sb: usize) -> Self {
        Self {
            parser: std::sync::Arc::new(std::sync::Mutex::new(term_wm_vt100::Parser::new(
                24, 80, max_sb,
            ))),
            current_scrollback: 0,
            max_sb,
            reported_max_scrollback: None,
            alt_screen: false,
            pending_title: None,
            kill_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            sync_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            written_bytes: Vec::new(),
        }
    }

    fn with_kill_tracker(max_sb: usize) -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let kill_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pane = Self {
            parser: std::sync::Arc::new(std::sync::Mutex::new(term_wm_vt100::Parser::new(
                24, 80, max_sb,
            ))),
            current_scrollback: 0,
            max_sb,
            reported_max_scrollback: None,
            alt_screen: false,
            pending_title: None,
            kill_count: std::sync::Arc::clone(&kill_count),
            sync_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            written_bytes: Vec::new(),
        };
        (pane, kill_count)
    }

    /// Pane whose `max_scrollback` reports `max_sb` as the used
    /// scrollback length regardless of parser contents. For scroll-sync
    /// tests that prime the sync arithmetic with a simulated used value
    /// on an empty parser.
    fn with_simulated_max(max_sb: usize) -> Self {
        let mut pane = Self::new(max_sb);
        pane.reported_max_scrollback = Some(max_sb);
        pane
    }

    fn set_scrollback_value(&mut self, val: usize) {
        self.current_scrollback = val.min(self.max_sb);
    }

    fn write_to_parser(&mut self, bytes: &[u8]) {
        let mut parser = self.parser.lock().unwrap_or_else(|err| err.into_inner());
        parser.process(bytes);
    }

    fn set_parser_size(&mut self, rows: u16, cols: u16) {
        let mut parser = self.parser.lock().unwrap_or_else(|err| err.into_inner());
        parser.screen_mut().set_size(rows, cols);
    }

    #[allow(dead_code)]
    fn set_pending_title(&mut self, title: &str) {
        self.pending_title = Some(title.to_string());
    }
}

#[cfg(test)]
impl Pane for TestPane {
    fn resize(&mut self, size: PtySize) -> term_wm_pty_engine::PtyResult<()> {
        self.set_parser_size(size.rows, size.cols);
        Ok(())
    }

    fn has_exited(&mut self) -> bool {
        false
    }

    fn alternate_screen(&mut self) -> bool {
        // Tests fake the alternate screen either through the field or by
        // feeding real escape sequences to the parser; either signal
        // means it is active, so report the two channels as one.
        self.alt_screen
            || self
                .parser
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .screen()
                .alternate_screen()
    }

    fn requires_app_routing(&self) -> bool {
        self.alt_screen
    }

    fn scrollback(&mut self) -> usize {
        self.current_scrollback
    }

    fn set_scrollback(&mut self, rows: usize) {
        self.current_scrollback = rows.min(self.max_sb);
    }

    fn write_bytes(&mut self, input: &[u8]) -> std::io::Result<()> {
        self.written_bytes.extend_from_slice(input);
        Ok(())
    }

    fn shared_parser(&mut self) -> std::sync::Arc<std::sync::Mutex<term_wm_vt100::Parser>> {
        self.parser.clone()
    }

    fn max_scrollback(&mut self) -> usize {
        // Like the real `Pty` pane, probe the parser for the exact
        // retained count (selection rows are combined indexes into
        // retained-plus-viewport space). Tests simulating a used
        // scrollback on an empty parser opt into the reported override
        // via `with_simulated_max`.
        if let Some(reported) = self.reported_max_scrollback {
            return reported;
        }
        let mut parser = self.parser.lock().unwrap_or_else(|err| err.into_inner());
        let screen = parser.screen_mut();
        let original_offset = screen.scrollback();
        screen.set_scrollback(usize::MAX);
        let retained = screen.scrollback();
        screen.set_scrollback(original_offset);
        retained
    }

    fn scrollback_len(&self) -> usize {
        0
    }

    fn take_exit_status(&mut self) -> Option<portable_pty::ExitStatus> {
        None
    }

    fn exit_status(&self) -> Option<portable_pty::ExitStatus> {
        None
    }

    fn bytes_received(&self) -> usize {
        0
    }

    fn last_bytes_text(&self) -> String {
        String::from_utf8_lossy(&self.written_bytes).to_string()
    }

    fn kill_child(&mut self) -> term_wm_pty_engine::PtyResult<()> {
        self.kill_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn take_pending_title(&mut self) -> Option<String> {
        self.pending_title.take()
    }

    fn sync_screen(&mut self) {
        self.sync_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::cell::RefCell;
    use std::rc::Rc;
    use term_wm_core::component_context::ScrollHandle;
    use term_wm_layout_engine::LayoutRect;

    fn make_ctx(view_offset: usize, handle: ScrollHandle) -> ComponentContext {
        ComponentContext::default().with_viewport(
            term_wm_core::component_context::ScrollViewport {
                offset_x: 0,
                offset_y: view_offset,
                width: 80,
                height: 24,
            },
            Some(handle),
        )
    }

    fn make_handle() -> (
        ScrollHandle,
        Rc<RefCell<term_wm_core::component_context::ScrollBounds>>,
    ) {
        let shared = Rc::new(RefCell::new(
            term_wm_core::component_context::ScrollBounds {
                offset_x: 0,
                offset_y: 0,
                width: 80,
                height: 24,
                content_width: 80,
                content_height: 24,
                pending_offset_x: None,
                pending_offset_y: None,
                sticky_bottom: false,
                last_needs_vertical: false,
                last_needs_horizontal: false,
            },
        ));
        (
            ScrollHandle {
                scroll: shared.clone(),
            },
            shared,
        )
    }

    fn run_sync(
        term: &mut TerminalComponent,
        view_offset: usize,
    ) -> (
        Rc<RefCell<term_wm_core::component_context::ScrollBounds>>,
        usize,
    ) {
        let (handle, shared) = make_handle();
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        let ctx = make_ctx(view_offset, handle);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        let sb = term.pane_mut().scrollback();
        (shared, sb)
    }

    fn run_sync_with_handle(
        term: &mut TerminalComponent,
        shared: &Rc<RefCell<term_wm_core::component_context::ScrollBounds>>,
    ) -> usize {
        let handle = ScrollHandle {
            scroll: shared.clone(),
        };
        let view_offset = shared.borrow().offset_y;
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        let ctx = make_ctx(view_offset, handle);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        term.pane_mut().scrollback()
    }

    // --- Destroy / kill tests ---

    #[test]
    fn sync_pty_state_forwards_to_pane_sync_screen() {
        let pane = TestPane::new(200);
        let sync_count = std::sync::Arc::clone(&pane.sync_count);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        Component::<TermWmAction>::sync_pty_state(&mut term);
        Component::<TermWmAction>::sync_pty_state(&mut term);
        assert_eq!(
            sync_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "each background tick must sync the pane exactly once"
        );
    }

    #[test]
    fn destroy_calls_kill_child() {
        let (pane, kill_count) = TestPane::with_kill_tracker(200);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.destroy();
        assert!(
            kill_count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "destroy() must call pane.kill_child()"
        );
    }

    // --- Scroll sync tests ---

    #[test]
    fn scroll_sync_current_sb_zero_genuine_scroll_syncs_scrollback() {
        // current_sb=0, resized=false, view_offset < last_max_scrollback - 1
        // Expect: set_scrollback is called (scrollback becomes non-zero)
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.set_last_scrollback(0);
        // last_max_scrollback was 100 from previous render, viewport is at offset 50
        term.set_last_max_scrollback(100);
        let (shared, sb) = run_sync(&mut term, 50);
        assert!(sb > 0, "should have scrolled back from viewport offset");
        let max_sb = term.pane_mut().max_scrollback();
        assert_eq!(
            sb,
            max_sb.saturating_sub(50),
            "scrollback should equal used - view_offset"
        );
        // handle should NOT have scroll_vertical_to (set_content_size doesn't set pending)
        assert_eq!(
            shared.borrow().offset_y,
            0,
            "viewport offset should be 0 (set by content_size init)"
        );
        assert!(
            shared.borrow().pending_offset_y.is_none(),
            "scroll_vertical_to should not have been called"
        );
    }

    #[test]
    fn scroll_sync_current_sb_zero_resize_follows_tail() {
        // A resize leaves view_offset stale (the ScrollView clamped it against
        // old geometry before set_content_size ran), so a low offset here is NOT
        // a user scroll. With current_sb==0, stay at the tail.
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(100);
        // Force render to see a size change (79x24 → 80x24) → resized=true.
        term.set_last_size(79, 24);
        let (shared, sb) = run_sync(&mut term, 50);
        assert_eq!(sb, 0, "must remain at the tail after a resize");
        assert!(
            shared.borrow().pending_offset_y.is_some(),
            "scroll_vertical_to(max) must re-pin the viewport to the bottom"
        );
    }

    #[test]
    fn scroll_sync_current_sb_zero_view_offset_at_last_max_follows_tail() {
        // current_sb=0, view_offset >= last_max_scrollback - 1
        // Expect: scroll_vertical_to(usize::MAX) is called
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(100);
        let (shared, sb) = run_sync(&mut term, 99);
        assert_eq!(sb, 0, "should remain at bottom");
        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(200),
            "viewport should be scrolled to max (200)"
        );
    }

    #[test]
    fn scroll_sync_current_sb_zero_view_offset_greater_than_last_max_follows_tail() {
        // view_offset > last_max_scrollback - 1 also triggers follow-tail
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(100);
        let (shared, sb) = run_sync(&mut term, 150);
        assert_eq!(sb, 0, "should remain at bottom");
        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(200),
            "viewport should be scrolled to max"
        );
    }

    #[test]
    fn scroll_sync_current_sb_changed_from_last_pushes_to_viewport() {
        // current_sb != last_scrollback — push internal scrollback to viewport
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.pane_mut().set_scrollback(50);
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(200);
        let (shared, sb) = run_sync(&mut term, 0);
        assert_eq!(sb, 50, "scrollback unchanged by sync");
        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(150),
            "viewport should show offset = used - scrollback = 200-50"
        );
    }

    #[test]
    fn scroll_sync_current_sb_matches_last_syncs_from_viewport() {
        // current_sb == last_scrollback > 0 — sync from viewport
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.pane_mut().set_scrollback(50);
        term.set_last_scrollback(50);
        term.set_last_max_scrollback(200);
        // viewport at offset 100 means target_sb = 200-100 = 100
        let (shared, sb) = run_sync(&mut term, 100);
        assert_eq!(sb, 100, "should sync scrollback from viewport offset");
        assert_eq!(
            shared.borrow().pending_offset_y,
            None,
            "viewport should NOT be scrolled"
        );
    }

    #[test]
    fn scroll_sync_current_sb_matches_last_viewport_same_does_nothing() {
        // current_sb == last_scrollback AND target_sb == current_sb — no-op
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.pane_mut().set_scrollback(100);
        term.set_last_scrollback(100);
        term.set_last_max_scrollback(200);
        // viewport offset 100 → target_sb = 200-100 = 100 → same as current → no-op
        let (shared, sb) = run_sync(&mut term, 100);
        assert_eq!(sb, 100, "scrollback unchanged");
        assert!(
            shared.borrow().pending_offset_y.is_none(),
            "viewport unchanged"
        );
    }

    #[test]
    fn scroll_sync_alternate_screen_skips_sync() {
        // When alternate_screen is true, the entire sync block is skipped
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        term.pane_mut().set_scrollback(50);
        term.set_last_scrollback(50);
        term.set_last_max_scrollback(200);
        // Hack: need a way to set alt_screen — TestPane controls it
        // TestPane is private to this module, so we need to access it via pane_mut
        // But pane_mut returns &mut Box<dyn Pane>, not &mut TestPane...
        // We need to downcast or add a method.
        // Instead, let's use a different approach: make a TestPane, set alt_screen,
        // then call sync logic directly
        let mut pane = TestPane::new(200);
        pane.alt_screen = true;
        pane.set_scrollback(50);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.set_last_scrollback(50);
        term.set_last_max_scrollback(200);
        let (handle, shared) = make_handle();
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        let ctx = make_ctx(100, handle).with_direct_mode(true);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        let sb = term.pane_mut().scrollback();
        assert_eq!(sb, 0, "scrollback cleared during alt screen");
        assert!(
            shared.borrow().pending_offset_y.is_none(),
            "viewport should NOT be touched during alt screen"
        );
        assert_eq!(
            shared.borrow().content_height,
            24,
            "content size set to viewport height during alt screen"
        );
    }

    #[test]
    fn scroll_sync_current_sb_zero_view_offset_zero_content_grows() {
        // Empty pane, 0 max_scrollback, content just started filling
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(0);
        let (shared, sb) = run_sync(&mut term, 0);
        assert_eq!(sb, 0, "should stay at bottom");
        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(0),
            "viewport should be at 0 (max of 0)"
        );
    }

    #[test]
    fn scroll_sync_user_scrolls_up_then_content_added() {
        // User scrolled up to offset 50, then content grew from 100 to 200
        // current_sb=0, view_offset=50, last_max_scrollback=100
        // Expect: sync from viewport since view_offset < last_max
        let pane = TestPane::with_simulated_max(200);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(100);
        let (shared, sb) = run_sync(&mut term, 50);
        assert_eq!(sb, 150, "scrollback = used(200) - view_offset(50)");
        assert!(
            shared.borrow().pending_offset_y == Some(0)
                || shared.borrow().pending_offset_y.is_none(),
            "viewport offset should be set by set_content_size, not scroll_vertical_to"
        );
    }

    #[test]
    fn scroll_sync_two_renders_user_scrolls_then_stays_synced() {
        // First render: at bottom, content grows from 0 to 100
        let pane = TestPane::with_simulated_max(100);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let (handle, shared) = make_handle();
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        let ctx = make_ctx(0, handle);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        // After first render, last_max=100, last_sb=0, viewport at max (offset=100)
        let sb2 = run_sync_with_handle(&mut term, &shared);
        assert_eq!(sb2, 0, "at bottom");
        assert_eq!(shared.borrow().offset_y, 100, "viewport at max");
    }

    #[test]
    fn scroll_sync_user_manually_drags_scrollbar() {
        // User drags scrollbar, viewport offset changes independently
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(100)));
        term.set_last_scrollback(0);
        term.set_last_max_scrollback(100);
        // view_offset=30, but last_max was 100
        let (_, sb) = run_sync(&mut term, 30);
        assert_eq!(sb, 70, "scrollback = 100 - 30 = 70");
    }

    #[test]
    fn scroll_sync_user_at_bottom_content_grows_pane_updated() {
        // User at bottom (current_sb=0, view_offset at max), content grows
        // from 100 to 200 between render 1 and render 2
        let pane = TestPane::with_simulated_max(100);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let _ = run_sync(&mut term, 100);
        // Now grow content: we need a new pane, since TestPane has fixed max_sb
        let mut pane2 = TestPane::with_simulated_max(200);
        pane2.set_scrollback_value(0);
        let mut term2 = TerminalComponent::from_pane(Box::new(pane2));
        term2.set_last_scrollback(0);
        term2.set_last_max_scrollback(100);
        let (shared, sb) = run_sync(&mut term2, 100);
        assert_eq!(sb, 0, "at bottom");
        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(200),
            "viewport should follow to new max"
        );
    }

    #[test]
    fn vt_color_and_resolve_color() {
        assert_eq!(vt_color_to_ratatui(term_wm_vt100::Color::Default), None);
        assert_eq!(
            vt_color_to_ratatui(term_wm_vt100::Color::Idx(5)),
            Some(TColor::Indexed(5))
        );
        // RGB passthrough depends on COLORTERM truecolor support;
        // on terminals without it, term_wm_vt100::Color::Rgb maps to a nearest
        // indexed color. Assert the function produces *some* color.
        assert!(vt_color_to_ratatui(term_wm_vt100::Color::Rgb(1, 2, 3)).is_some());

        // resolve_color: Default always maps to None (terminal default),
        // independent of any SGR the child left active (issue #115).
        assert_eq!(resolve_color(term_wm_vt100::Color::Default), None);
        assert_eq!(
            resolve_color(term_wm_vt100::Color::Idx(7)),
            Some(TColor::Indexed(7))
        );
    }

    #[test]
    fn unreset_trailing_sgr_does_not_recolor_earlier_cells() {
        // Issue #115: the child may leave an SGR color active at end of
        // output (PowerShell `dir` leaves yellow active). Cells written
        // before the SGR must keep default colors; only cells written while
        // the SGR was active may carry it.
        let mut pane = TestPane::new(0);
        pane.write_to_parser(b"plain\x1b[33myellow");
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let (handle, _shared) = make_handle();
        let ctx = make_ctx(0, handle);
        let area = Rect::new(0, 0, 80, 24);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(
            backend.buffer.cell((0, 0)).expect("cell").fg,
            TColor::Reset,
            "cells written before the SGR must keep the default foreground",
        );
        assert_eq!(
            backend.buffer.cell((4, 0)).expect("cell").fg,
            TColor::Reset,
            "cells written before the SGR must keep the default foreground",
        );
        assert_eq!(
            backend.buffer.cell((5, 0)).expect("cell").fg,
            TColor::Indexed(3),
            "cells written while the SGR was active must carry it",
        );
    }

    #[test]
    fn brighten_indexed_moves_0_7_to_8_15() {
        assert_eq!(
            brighten_indexed(Some(TColor::Indexed(0))),
            Some(TColor::Indexed(8))
        );
        assert_eq!(
            brighten_indexed(Some(TColor::Indexed(7))),
            Some(TColor::Indexed(15))
        );
        // values >=8 unchanged
        assert_eq!(
            brighten_indexed(Some(TColor::Indexed(8))),
            Some(TColor::Indexed(8))
        );
        assert_eq!(brighten_indexed(None), None);
    }

    #[test]
    fn scroll_sync_prevents_stuck_at_top_on_fill() {
        let pane = TestPane::new(0);
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let (shared, _) = run_sync(&mut term, 0);
        assert_eq!(
            shared.borrow().offset_y,
            0,
            "empty pane should leave viewport at 0"
        );
        let pane2 = TestPane::with_simulated_max(100);
        let mut term2 = TerminalComponent::from_pane(Box::new(pane2));
        term2.set_last_scrollback(0);
        term2.set_last_max_scrollback(0);
        let (shared2, sb) = run_sync(&mut term2, 0);
        assert_eq!(sb, 0, "content-filled pane should stay at bottom");
        assert_eq!(
            shared2.borrow().offset_y,
            100,
            "viewport should follow new content to max"
        );
    }

    #[test]
    fn selection_stays_on_original_text_when_stream_evicts_scrollback() {
        // Issue #422: with a full scrollback, each appended line evicts the
        // oldest retained line, so every retained line's combined index
        // drops by one. A selection stored as combined indexes must shift
        // with its lines instead of sliding onto newer text.
        let mut pane = TestPane::new(5);
        pane.set_parser_size(3, 10);
        let mut initial = String::new();
        for i in 0..10 {
            initial.push_str(&format!("LINE{:02}\r\n", i));
        }
        pane.write_to_parser(initial.as_bytes());
        let parser = pane.parser.clone();
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;

        // Retained combined rows after LINE00..LINE09 with capacity 5 and a
        // 3-row viewport: scrollback LINE03..LINE07, rows LINE08, LINE09,
        // blank. LINE05 is combined row 2 and LINE06 is row 3.
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(2, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(3, 6));
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "selection before streaming appends"
        );

        // Stream two more lines: LINE03 and LINE04 are evicted, LINE05 and
        // LINE06 move to combined rows 0 and 1.
        parser.lock().unwrap().process(b"LINE10\r\nLINE11\r\n");
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "selection must stay on the originally selected lines after evictions"
        );

        // A render pass must not shift the selection a second time.
        let area = Rect::new(0, 0, 10, 3);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        let ctx = ComponentContext::new(true);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 3,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "render must not shift the selection twice"
        );
    }

    #[test]
    fn drag_update_after_evictions_without_render_does_not_double_shift() {
        // Issue #422 mouse path: streamed output can evict scrollback rows
        // between renders. The drag update that arrives next writes its
        // cursor from live pane state, so evictions must sync at mouse
        // entry; otherwise the anchor stays in the old epoch, the cursor
        // lands in the new one, and the next render shifts both again.
        // TestPane reports a fake scrolled viewport through its own
        // scrollback field: setting it to 2 puts combined rows 3.. on
        // screen rows 0.., matching the parser rows after the evictions.
        let mut pane = TestPane::new(5);
        pane.set_parser_size(3, 10);
        let mut initial = String::new();
        for i in 0..10 {
            initial.push_str(&format!("LINE{:02}\r\n", i));
        }
        pane.write_to_parser(initial.as_bytes());
        let parser = pane.parser.clone();
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;
        // Establish the eviction baseline before the drag starts.
        assert_eq!(term.selection_text(), None);

        let ctx = ComponentContext::new(true).with_screen_area(LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 3,
        });
        // Screen row 0 maps to logical row 5 (max_scrollback 5 minus
        // scrollback 0): combined row 5 is LINE08. Dragging to screen
        // row 1, column 6 selects through LINE09.
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), 0, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Drag(MouseButton::Left), 6, 1),
            &ctx,
        );
        assert_eq!(
            term.selection_text(),
            Some("LINE08\nLINE09".to_string()),
            "drag selection before streaming appends"
        );

        // Stream two more lines without rendering: LINE03 and LINE04 are
        // evicted, so LINE08 and LINE09 move to combined rows 3 and 4.
        parser.lock().unwrap().process(b"LINE10\r\nLINE11\r\n");
        term.pane_mut().set_scrollback(2);

        // Drag update at the same screen point. In the scrolled viewport
        // that point is now combined row 4 (LINE09).
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Drag(MouseButton::Left), 6, 1),
            &ctx,
        );
        assert_eq!(
            term.selection_text(),
            Some("LINE08\nLINE09".to_string()),
            "mouse entry must re-anchor the anchor before writing the cursor"
        );

        // The next render must not shift the already-current cursor again.
        let area = Rect::new(0, 0, 10, 3);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 3,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(
            term.selection_text(),
            Some("LINE08\nLINE09".to_string()),
            "render after the drag update must not double-shift the cursor"
        );
    }

    #[test]
    fn selection_survives_alternate_screen_round_trip_without_phantom_shift() {
        // Alternate-screen counter guard: the parser eviction counter is
        // per grid (primary N, alternate 0), so a sync that ignored the
        // mode would store 0 on alt entry and compute a phantom delta
        // of N on exit, shifting the selection by N rows with zero
        // actual evictions. A mode switch instead resets the baseline
        // and clears positions that address the other grid.
        fn render_once(term: &mut TerminalComponent) {
            let area = Rect::new(0, 0, 10, 3);
            let buffer = Buffer::empty(area);
            let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
            let ctx = ComponentContext::new(true);
            term.render(
                &mut backend,
                LayoutRect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 3,
                },
                &ctx,
                &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
            );
        }

        let mut pane = TestPane::new(5);
        pane.set_parser_size(3, 10);
        let mut initial = String::new();
        for i in 0..10 {
            initial.push_str(&format!("LINE{:02}\r\n", i));
        }
        pane.write_to_parser(initial.as_bytes());
        let parser = pane.parser.clone();
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;

        // Same retained layout as the stream-eviction test above:
        // LINE05 and LINE06 are combined rows 2 and 3, and the primary
        // grid has already evicted rows before the first sync.
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(2, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(3, 6));
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "selection before entering the alternate screen"
        );

        // Enter the alternate screen (a full-screen app) and render:
        // the stored selection addresses the primary grid, so the sync
        // clears it instead of shifting by the counter difference.
        parser.lock().unwrap().process(b"\x1b[?1049h");
        render_once(&mut term);
        assert_eq!(
            term.selection_text(),
            None,
            "selection must clear when the active grid switches"
        );

        // Leave again and render to re-sync against the primary grid.
        // No evictions happened on the primary grid during the
        // excursion, so re-selecting the same lines must land on the
        // same text (a phantom delta would shift the new selection).
        parser.lock().unwrap().process(b"\x1b[?1049l");
        render_once(&mut term);
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(2, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(3, 6));
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "no phantom shift after an alternate-screen round trip"
        );

        // Normal eviction sync still works after the round trip: one
        // more streamed line evicts LINE03, and a render must not shift
        // the selection a second time.
        parser.lock().unwrap().process(b"LINE10\r\n");
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "selection stays on its lines after post-round-trip evictions"
        );
        render_once(&mut term);
        assert_eq!(
            term.selection_text(),
            Some("LINE05\nLINE06".to_string()),
            "render after the round trip must not shift twice"
        );
    }

    // --- Selection text extraction tests ---

    /// Helper: creates a TerminalComponent with a TestPane containing known content.
    /// Returns (term, row_base) where row_base = max_scrollback - scrollback
    /// so tests can compute correct logical positions for visible row N as row_base + N.
    fn make_term_with_content(
        width: u16,
        height: u16,
        max_sb: usize,
        text: &str,
    ) -> (TerminalComponent, usize) {
        let mut pane = TestPane::new(max_sb);
        pane.set_parser_size(height, width);
        pane.write_to_parser(text.as_bytes());
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;
        let row_base = term.pane.borrow_mut().max_scrollback();
        (term, row_base)
    }

    #[test]
    fn selection_text_single_line_ascii() {
        let (term, rb) = make_term_with_content(80, 24, 2000, "Hello World");
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb, 11));
        let text = term.selection_text();
        assert_eq!(text, Some("Hello World".to_string()));
    }

    #[test]
    fn selection_text_multi_line_crlf() {
        let (term, rb) = make_term_with_content(80, 24, 2000, "Line one\r\nLine two\r\nLine three");
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb + 2, 5));
        let text = term.selection_text();
        assert_eq!(text, Some("Line one\nLine two\nLine ".to_string()));
    }

    #[test]
    fn selection_text_end_col_zero_adjustment() {
        let (term, rb) =
            make_term_with_content(80, 24, 2000, "First line of content\r\nSecond line here");
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 5));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb + 1, 0));
        let text = term.selection_text();
        assert_eq!(text, Some(" line of content".to_string()));
    }

    #[test]
    fn selection_text_full_row() {
        let (term, rb) =
            make_term_with_content(80, 24, 2000, "The quick brown fox jumps over the lazy dog");
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb, 80));
        let text = term.selection_text();
        assert_eq!(
            text,
            Some("The quick brown fox jumps over the lazy dog".to_string())
        );
    }

    #[test]
    fn selection_text_wide_chars() {
        let (term, rb) = make_term_with_content(80, 24, 2000, "Hello 世界 World");
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb, 19));
        let text = term.selection_text();
        assert!(text.is_some(), "should have selection text");
        let t = text.unwrap();
        assert!(t.contains("世界"), "should include CJK chars: got {:?}", t);
    }

    #[test]
    fn selection_text_clipboard_full_26_chars() {
        let (term, rb) = make_term_with_content(80, 24, 2000, "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb, 26));
        let text = term.selection_text();
        assert_eq!(
            text,
            Some("ABCDEFGHIJKLMNOPQRSTUVWXYZ".to_string()),
            "should copy all 26 chars, got: {:?}",
            text
        );
    }

    /// Selection within scrollback region using a small max_sb that fills quickly.
    /// This exercises the paginated extraction loop where absolute_row falls
    /// entirely in scrollback (not viewport), testing offset_from_pane_to_vt100.
    #[test]
    fn selection_text_in_scrollback_with_small_max_sb() {
        let max_sb = 30;
        let width = 80u16;
        let height = 24u16;
        // Fill 50 lines so scrollback is maxed out at 30
        let text: String = (1..=50)
            .map(|i| format!("line {:02} data", i))
            .collect::<Vec<_>>()
            .join("\r\n");

        let mut pane = TestPane::new(max_sb);
        pane.set_parser_size(height, width);
        pane.write_to_parser(text.as_bytes());
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;

        // row_base = max_scrollback = 30
        let rb = max_sb;

        // Select lines 5-8 in the scrollback region (well above viewport)
        // These are the 5th through 8th most recent lines in the buffer.
        // Lines in order from oldest to newest in scrollback (index 0 = oldest):
        // line 01, line 02, ..., line 30 (scrollback)
        // line 31..50 (in viewport, but we select in scrollback)
        // row_base=30 means row 30 = viewport row 0, row 29 = scrollback bottom, row 0 = scrollback top
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb - 8, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb - 5, 13));

        let text = term.selection_text();
        assert!(text.is_some(), "should extract text from scrollback region");
        let t = text.unwrap();
        // The 4 lines (indices rb-8 through rb-5) should contain unique line identifiers
        assert!(
            t.contains("line"),
            "scrollback selection must contain 'line', got: {:?}",
            t
        );
        let line_count = t.lines().count();
        assert_eq!(line_count, 4, "should span 4 lines, got {}", line_count);
    }

    /// A soft-wrapped long line (50 chars at width 20 spans 3 rows) must copy
    /// back as one continuous string with no `\n` at the wrap points.
    #[test]
    fn selection_text_wrapped_long_line_is_continuous() {
        let (term, rb) = make_term_with_content(20, 24, 2000, &"a".repeat(50));
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb + 2, 10));
        let text = term.selection_text();
        assert_eq!(
            text,
            Some("a".repeat(50)),
            "wrapped line must join without newlines, got: {:?}",
            text
        );
    }

    /// A wrapped line followed by a real `\r\n` joins inside the wrap but keeps
    /// the `\n` at the genuine line break.
    #[test]
    fn selection_text_wrapped_line_then_real_newline_keeps_break() {
        let (term, rb) =
            make_term_with_content(20, 24, 2000, &format!("{}\r\nsecond", "a".repeat(50)));
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb + 3, 6));
        let text = term.selection_text();
        assert_eq!(
            text,
            Some(format!("{}\nsecond", "a".repeat(50))),
            "wrap seam joins, real break keeps \\n, got: {:?}",
            text
        );
    }

    /// Wrap seams inside scrollback must also join: the paginated
    /// `set_scrollback(offset)` -> `row_wrapped(viewport_row)` ordering stays
    /// correct for rows that scrolled off the viewport.
    #[test]
    fn selection_text_wrapped_rows_in_scrollback() {
        let max_sb = 10;
        let width = 20u16;
        let height = 24u16;
        // 30 lines of 50 chars at width 20 = 90 rows; scrollback maxes out at
        // 10 rows (the newest scrolled-off rows).  With a full scrollback the
        // pane-to-vt100 offset is 0, so selection rows map 1:1 to the
        // scrollback+viewport window (row 0 = oldest retained scrollback row).
        let text = (0..30)
            .map(|_| "L".repeat(50))
            .collect::<Vec<_>>()
            .join("\r\n");

        let mut pane = TestPane::new(max_sb);
        pane.set_parser_size(height, width);
        pane.write_to_parser(text.as_bytes());
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;

        // Window rows 1-2 are a wrap seam inside scrollback (row 1 is
        // soft-wrapped onto row 2) -> joins with no `\n`.
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(1, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(2, 20));
        let seam = term.selection_text();
        assert_eq!(
            seam,
            Some("L".repeat(40)),
            "scrollback wrap seam must join without newline, got: {:?}",
            seam
        );

        // Window rows 2-4: a wrapped pair (rows 2-3) then a real line break
        // after row 3 -> joins inside the wrap, keeps `\n` at the real break.
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(2, 0));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(4, 20));
        let break_text = term.selection_text();
        assert_eq!(
            break_text,
            Some(format!("{}\n{}", "L".repeat(30), "L".repeat(20))),
            "scrollback seam joins, real break keeps \\n, got: {:?}",
            break_text
        );
    }

    /// A selection that ends mid-continuation (inside a wrapped pair) stays
    /// continuous up to the end column.
    #[test]
    fn selection_text_wrapped_partial_selection_mid_continuation() {
        let (term, rb) = make_term_with_content(20, 24, 2000, &"a".repeat(30));
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 15));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb + 1, 10));
        let text = term.selection_text();
        assert_eq!(
            text,
            Some("a".repeat(15)),
            "partial selection across a wrap seam must stay continuous, got: {:?}",
            text
        );
    }

    /// A zero-length selection (click without drag) must return None.
    #[test]
    fn selection_text_empty_range_returns_none() {
        let (term, rb) = make_term_with_content(80, 24, 2000, "Hello World");
        // Click at a single position without dragging — start == end
        term.selection
            .borrow_mut()
            .begin_drag(LogicalPosition::new(rb, 5));
        term.selection
            .borrow_mut()
            .update_drag(LogicalPosition::new(rb, 5));
        let text = term.selection_text();
        assert!(text.is_none(), "zero-length selection must return None");
    }

    #[test]
    fn mouse_selection_works_through_handle_events() {
        use term_wm_core::components::ComponentContext;
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let ctx = ComponentContext::new(true).with_screen_area(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Verify selection is enabled
        assert!(term.selection_enabled, "selection_enabled must be true");

        // Mouse Down at column 1, row 0 — handle_selection_mouse prepares
        // the drag anchor (sets button_down=true) but returns false.
        // The event falls through to PTY mouse encoding which returns
        // Ignored if the PTY hasn't enabled mouse protocol. That's OK —
        // the anchor is set and the next Drag will activate selection.
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let _result = term.handle_events(&down, &ctx);
        // Verify that the drag anchor was prepared
        assert!(
            term.selection.borrow().button_down(),
            "button_down should be set after Down"
        );

        // Mouse Drag to column 5, row 0 — activates selection
        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 5,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let drag_result = term.handle_events(&drag, &ctx);
        assert!(
            drag_result.is_consumed(),
            "Drag should be consumed by selection: got {:?}",
            drag_result
        );

        // Mouse Up — finalizes selection
        let up = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: 5,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let up_result = term.handle_events(&up, &ctx);
        assert!(
            !up_result.is_ignored(),
            "Up should not be ignored after drag: got {:?}",
            up_result
        );

        // Verify the selection text (cols 1-5 → "ello" from "Hello World")
        let status = term.selection_status();
        assert!(status.active, "selection should be active after up");
        let text = term.selection_text();
        assert_eq!(
            text,
            Some("ello".to_string()),
            "should select 'ello' (cols 1-5 of row 0), got: {:?}",
            text
        );
    }

    #[test]
    fn mouse_selection_via_dispatch_focused_event() {
        use std::sync::Arc;
        use term_wm_core::app_context::AppContext;
        use term_wm_core::components::{Component, NoopOverlay, NoopWmComponent};
        use term_wm_core::config::AppBuilder;
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let (term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let mut sv = crate::scroll_view::ScrollViewComponent::new(term);
        sv.set_selection_enabled(true);
        sv.set_keyboard_mode(crate::scroll_view::ScrollKeyMode::PaginationOnly);

        let mut wm: term_wm_core::window::WindowManager<
            crate::scroll_view::ScrollViewComponent<TerminalComponent>,
            NoopWmComponent,
            NoopOverlay,
        > = AppBuilder::<NoopWmComponent>::new()
            .app_ctx(Arc::new(AppContext::new("test", "0.0.0")))
            .build()
            .expect("test build");
        wm.set_panel_visible(false);

        let key = wm.create_window(sv);
        let raw = wm.component_for_key_mut(key).unwrap();
        // The component inside the Window IS our ScrollViewComponent.
        // Verify set_selection_enabled works through the trait.
        raw.set_selection_enabled(true);

        // Set up managed layout so focus can route events
        let layout =
            term_wm_core::layout::TilingLayout::new(term_wm_core::layout::LayoutNode::leaf(key));
        wm.set_managed_layout(layout);
        wm.register_managed_layout(term_wm_layout_engine::LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(key);

        // Simulate rendering to set last_area on the terminal
        use term_wm_core::components::ComponentContext;
        let area = wm.region(key);
        let buffer = ratatui::buffer::Buffer::empty(ratatui::prelude::Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let mut backend = term_wm_console::RatatuiBackend::new_simple(
            buffer,
            ratatui::prelude::Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let ctx = ComponentContext::new(true);
        if let Some(comp) = wm.component_for_key_mut(key) {
            comp.render(
                &mut backend,
                area,
                &ctx,
                &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
            );
        }

        // Now send a mouse event — it should reach the terminal and be consumed by selection
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: (area.x + 1) as u16,
            row: (area.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });
        let result_down = wm.dispatch_focused_event(&down);
        assert!(
            result_down.is_some(),
            "down must route to component, got None"
        );

        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: (area.x + 5) as u16,
            row: (area.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });
        let result_drag = wm.dispatch_focused_event(&drag);
        assert!(
            result_drag.as_ref().is_some_and(|(_, r)| r.is_consumed()),
            "drag must be consumed by selection, got {:?}",
            result_drag.map(|(_, r)| r)
        );
    }

    #[test]
    fn mouse_selection_active_in_direct_mode_without_mouse_capture() {
        use std::sync::Arc;
        use term_wm_core::app_context::AppContext;
        use term_wm_core::components::{Component, NoopOverlay, NoopWmComponent};
        use term_wm_core::config::AppBuilder;
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use term_wm_pty_engine::{DirectInputMode, DirectInputTracker};

        // Keyboard-only direct mode: alternate screen WITHOUT mouse tracking —
        // the pico/nano scenario. Native text selection must keep working.
        struct KeyboardDirectOnly;
        impl DirectInputTracker for KeyboardDirectOnly {
            fn direct_input_mode(&self) -> DirectInputMode {
                DirectInputMode {
                    keyboard: true,
                    mouse: false,
                    ..DirectInputMode::default()
                }
            }
        }

        let (term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let mut sv = crate::scroll_view::ScrollViewComponent::new(term);
        sv.set_selection_enabled(true);
        sv.set_keyboard_mode(crate::scroll_view::ScrollKeyMode::PaginationOnly);

        let mut wm: term_wm_core::window::WindowManager<
            crate::scroll_view::ScrollViewComponent<TerminalComponent>,
            NoopWmComponent,
            NoopOverlay,
        > = AppBuilder::<NoopWmComponent>::new()
            .app_ctx(Arc::new(AppContext::new("test", "0.0.0")))
            .build()
            .expect("test build");
        wm.set_panel_visible(false);

        let key = wm.create_window(sv);
        let raw = wm.component_for_key_mut(key).unwrap();
        raw.set_selection_enabled(true);

        let layout =
            term_wm_core::layout::TilingLayout::new(term_wm_core::layout::LayoutNode::leaf(key));
        wm.set_managed_layout(layout);
        wm.register_managed_layout(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        wm.focus_app_window(key);
        wm.set_window_tracker(key, Arc::new(KeyboardDirectOnly));
        assert!(wm.direct_mode(key));
        assert!(!wm.direct_input_mode(key).mouse);

        // Render to set last_area
        use term_wm_core::components::ComponentContext;
        use term_wm_layout_engine::LayoutRect;
        let area = wm.region(key);
        let buffer = ratatui::buffer::Buffer::empty(ratatui::prelude::Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let mut backend = term_wm_console::RatatuiBackend::new_simple(
            buffer,
            ratatui::prelude::Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
        );
        let ctx = ComponentContext::new(true);
        if let Some(comp) = wm.component_for_key_mut(key) {
            comp.render(
                &mut backend,
                area,
                &ctx,
                &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
            );
        }

        // In keyboard-direct mode WITHOUT mouse capture, a Down+Drag must be
        // consumed by native selection (the pico/nano fix).
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: (area.x + 1) as u16,
            row: (area.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });
        let result_down = wm.dispatch_focused_event(&down);
        assert!(
            result_down.is_some(),
            "down must route to component in Direct Mode, got None"
        );
        let (_, down_evt) = result_down.unwrap();
        assert!(
            down_evt.is_consumed(),
            "down must be consumed by native selection when the app has not captured the mouse, got {:?}",
            down_evt
        );

        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: (area.x + 5) as u16,
            row: (area.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        });
        let result_drag = wm.dispatch_focused_event(&drag);
        assert!(
            result_drag.is_some(),
            "drag must route to component in Direct Mode, got None"
        );
        let (_, drag_evt) = result_drag.unwrap();
        assert!(
            drag_evt.is_consumed(),
            "drag must be consumed by native selection, got {:?}",
            drag_evt
        );

        // Verify a selection was made
        let sel_status = wm
            .component_for_key(key)
            .map(|c| c.selection_status())
            .unwrap();
        assert!(
            sel_status.active,
            "selection should be active after a native drag in keyboard-direct mode"
        );
    }

    /// In Direct Mode, mouse Down must skip selection and go to PTY encoding.
    #[test]
    fn direct_mode_mouse_down_skips_selection() {
        use term_wm_core::actions::TermWmAction;
        use term_wm_core::components::{ComponentContext, EventResult};
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut pane = TestPane::new(2000);
        pane.set_parser_size(24, 80);
        pane.write_to_parser(b"Hello World");
        // Enable VT200 mouse mode so mouse_event_allowed() returns true
        pane.write_to_parser(b"\x1b[?1000h");
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.set_selection_enabled(true);

        // Captured ctx (mouse_captured = true via with_direct_mode) — selection
        // skipped, PTY encoding expected.
        let ctx = ComponentContext::new(true)
            .with_direct_mode(true)
            .with_screen_area(LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            });

        // Down inside the area — selection must NOT consume it
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        let result = term.handle_events(&down, &ctx);
        match result {
            EventResult::Action(TermWmAction::MouseToBytes(_)) => {}
            other => panic!(
                "in Direct Mode, Down must produce MouseToBytes (PTY), got {:?}",
                other
            ),
        }
    }

    /// When the app has NOT captured the mouse, native selection consumes the
    /// drag regardless of context (the pico/nano fix at the component level).
    #[test]
    fn mouse_selection_consumes_drag_when_not_captured() {
        use term_wm_core::components::{ComponentContext, EventResult};
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        term.set_selection_enabled(true);
        let ctx = ComponentContext::new(true).with_screen_area(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Send Down first to set button_down (required for Drag consumption)
        let down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        let result_down = term.handle_events(&down, &ctx);
        assert!(
            matches!(result_down, EventResult::Consumed),
            "Down must be consumed by native selection when not captured, got {:?}",
            result_down
        );

        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 10,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        let result_drag = term.handle_events(&drag, &ctx);
        assert!(
            matches!(result_drag, EventResult::Consumed),
            "Drag must be consumed by native selection when not captured, got {:?}",
            result_drag
        );
    }

    /// Shift (universal) or Option (macOS) forces native selection even in a
    /// captured app — Press/Drag must be consumed instead of forwarded.
    #[test]
    fn mouse_override_forces_native_selection_in_captured_app() {
        use term_wm_core::components::{ComponentContext, EventResult};
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let shift = KeyModifiers {
            shift: true,
            control: false,
            alt: false,
        };

        let mut pane = TestPane::new(2000);
        pane.set_parser_size(24, 80);
        pane.write_to_parser(b"Hello World");
        // App captured the mouse (1002h → ButtonMotion).
        pane.write_to_parser(b"\x1b[?1002h");
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.set_selection_enabled(true);

        let ctx = ComponentContext::new(true)
            .with_direct_mode(true)
            .with_screen_area(LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            });

        // Shift + Down must be consumed by native selection, not forwarded.
        let shift_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: shift,
        });
        let result = term.handle_events(&shift_down, &ctx);
        assert!(
            matches!(result, EventResult::Consumed),
            "Shift+Down must be consumed by native selection in a captured app, got {:?}",
            result
        );

        // Shift + Drag continues the native gesture.
        let shift_drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 10,
            row: 2,
            modifiers: shift,
        });
        let result_drag = term.handle_events(&shift_drag, &ctx);
        assert!(
            matches!(result_drag, EventResult::Consumed),
            "Shift+Drag must be consumed by native selection in a captured app, got {:?}",
            result_drag
        );
    }

    /// Option/Alt is only an override on macOS; on Linux/Windows it must pass
    /// through as an SGR modifier bit.
    #[test]
    fn force_native_selection_modifier_policy() {
        use term_wm_core::events::KeyModifiers;

        let shift = KeyModifiers {
            shift: true,
            control: false,
            alt: false,
        };
        let alt = KeyModifiers {
            shift: false,
            control: false,
            alt: true,
        };
        let control = KeyModifiers {
            shift: false,
            control: true,
            alt: false,
        };

        assert!(force_native_selection(shift));
        if cfg!(target_os = "macos") {
            assert!(force_native_selection(alt));
        } else {
            assert!(!force_native_selection(alt));
        }
        assert!(!force_native_selection(control));
        assert!(!force_native_selection(KeyModifiers::NONE));
    }

    // ── Right-Click Paste Tests ────────────────────────────────────────
    //
    // These tests verify that right-click mouse events are intercepted by
    // TerminalComponent::handle_events and produce PasteClipboard (in
    // normal mode) or pass through to PTY encoding (in Direct Mode).

    /// Right-click Release in normal mode must produce
    /// PasteClipboard; Press and Drag must be consumed (not forwarded
    /// to the PTY).
    #[test]
    fn right_click_paste_in_normal_mode() {
        use term_wm_core::actions::TermWmAction;
        use term_wm_core::components::{ComponentContext, EventResult};
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let ctx = ComponentContext::new(true).with_screen_area(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });

        // Right-click Press — must be consumed (intercepted before PTY)
        let press = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Right),
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let press_result = term.handle_events(&press, &ctx);
        assert!(
            matches!(press_result, EventResult::Consumed),
            "right-click Press must be Consumed, got {:?}",
            press_result
        );

        // Right-click Drag — must be consumed
        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Right),
            column: 15,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let drag_result = term.handle_events(&drag, &ctx);
        assert!(
            matches!(drag_result, EventResult::Consumed),
            "right-click Drag must be Consumed, got {:?}",
            drag_result
        );

        // Right-click Release — must produce PasteClipboard
        let release = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Right),
            column: 15,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let release_result = term.handle_events(&release, &ctx);
        assert!(
            matches!(
                release_result,
                EventResult::Action(TermWmAction::PasteClipboard)
            ),
            "right-click Release must produce PasteClipboard, got {:?}",
            release_result
        );
    }

    /// Right-click in Direct Mode must NOT produce PasteClipboard — it
    /// must pass through to PTY encoding (MouseToBytes when the PTY has
    /// enabled mouse tracking).
    #[test]
    fn right_click_in_direct_mode_passes_through() {
        use term_wm_core::actions::TermWmAction;
        use term_wm_core::components::{ComponentContext, EventResult};
        use term_wm_core::events::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut pane = TestPane::new(2000);
        pane.set_parser_size(24, 80);
        pane.write_to_parser(b"Hello World");
        // Enable mouse tracking so the event would produce MouseToBytes
        pane.write_to_parser(b"\x1b[?1000h");
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.set_selection_enabled(true);

        let ctx = ComponentContext::new(true)
            .with_direct_mode(true)
            .with_screen_area(LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            });

        // Right-click Release in Direct Mode — must NOT be PasteClipboard
        let release = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Right),
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let result = term.handle_events(&release, &ctx);
        assert!(
            !matches!(result, EventResult::Action(TermWmAction::PasteClipboard)),
            "right-click Release in Direct Mode must NOT produce PasteClipboard, got {:?}",
            result
        );
        // With mouse tracking enabled, Release should produce MouseToBytes
        assert!(
            matches!(result, EventResult::Action(TermWmAction::MouseToBytes(_))),
            "right-click Release in Direct Mode should produce MouseToBytes, got {:?}",
            result
        );

        // Right-click Press in Direct Mode — also not consumed/paste-intercepted
        let press = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Right),
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let press_result = term.handle_events(&press, &ctx);
        assert!(
            !matches!(press_result, EventResult::Consumed),
            "right-click Press in Direct Mode must NOT be Consumed, got {:?}",
            press_result
        );
    }

    // ── Bracketed Paste Tests ──────────────────────────────────────────
    //
    // These tests verify that TerminalComponent::handle_events correctly
    // wraps paste text in bracketed escape sequences (\x1b[200~...\x1b[201~)
    // only when the child PTY has explicitly enabled bracketed paste mode
    // by sending \x1b[?2004h (DECSET 2004).
    //
    // If the child has NOT enabled bracketed paste, the paste text must be
    // forwarded as raw bytes — wrapping would cause legacy shells to
    // display rogue "~" characters (the vt100 parser consumes \x1b[200 but
    // lets the trailing ~ through as a literal).

    /// When the child PTY has bracketed paste enabled (DECSET 2004), the
    /// paste text must be wrapped in \x1b[200~ ... \x1b[201~ so the child
    /// (e.g. opencode, vim, nano) can recognize it as a bulk paste rather
    /// than a keystroke flood.
    #[test]
    fn paste_wraps_in_bracketed_when_child_enabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        // Simulate the child sending \x1b[?2004h (DECSET 2004) to enable
        // bracketed paste mode.  The vt100 parser tracks this as
        // screen().bracketed_paste().
        {
            let parser = term.pane.borrow_mut().shared_parser();
            parser
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .process(b"\x1b[?2004h");
        }

        let ctx = ComponentContext::default();
        let event = Event::Paste("hello".to_string());
        let result = term.handle_events(&event, &ctx);

        // Must produce KeyToBytes with bracketed markers wrapping the text
        match result {
            EventResult::Action(TermWmAction::KeyToBytes(bytes)) => {
                assert_eq!(
                    bytes, b"\x1b[200~hello\x1b[201~",
                    "paste must be wrapped in bracketed markers when child has DECSET 2004 enabled"
                );
            }
            other => panic!("expected Action(KeyToBytes), got {:?}", other),
        }
    }

    /// When the child PTY has NOT enabled bracketed paste, the paste text
    /// must be forwarded as raw bytes.  Wrapping would cause legacy shells
    /// (bash, zsh without bracketed-paste support) to display stray "~"
    /// characters on screen.
    #[test]
    fn paste_sends_raw_when_child_disabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));
        // Deliberately do NOT send \x1b[?2004h — bracketed_paste defaults
        // to false in the vt100 parser.

        let ctx = ComponentContext::default();
        let event = Event::Paste("hello".to_string());
        let result = term.handle_events(&event, &ctx);

        // Must produce KeyToBytes with raw text (no bracketed wrapping)
        match result {
            EventResult::Action(TermWmAction::KeyToBytes(bytes)) => {
                assert_eq!(
                    bytes, b"hello",
                    "paste must be raw bytes when child has not enabled DECSET 2004"
                );
            }
            other => panic!("expected Action(KeyToBytes), got {:?}", other),
        }
    }

    /// Without bracketed paste, pasted LF newlines must become CR — the byte
    /// terminals send for Enter — so raw-mode editors (e.g. classic pico) that
    /// ignore a lone LF still insert line breaks. This matches the behavior of
    /// mainstream terminal emulators and of term-wm's own Enter key encoding.
    #[test]
    fn paste_sends_cr_for_lf_when_child_disabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));
        // Deliberately do NOT send \x1b[?2004h — bracketed_paste defaults to false.

        let ctx = ComponentContext::default();
        let event = Event::Paste("line1\nline2".to_string());
        let result = term.handle_events(&event, &ctx);

        match result {
            EventResult::Action(TermWmAction::KeyToBytes(bytes)) => {
                assert_eq!(
                    bytes, b"line1\rline2",
                    "unbracketed paste must convert LF newlines to CR, got {:?}",
                    bytes
                );
            }
            other => panic!("expected Action(KeyToBytes), got {:?}", other),
        }
    }

    /// Without bracketed paste, CRLF line endings must collapse to a single CR
    /// (no double-newline insertion) for Windows-sourced clipboard text.
    #[test]
    fn paste_collapses_crlf_when_child_disabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        let ctx = ComponentContext::default();
        let event = Event::Paste("line1\r\nline2".to_string());
        let result = term.handle_events(&event, &ctx);

        match result {
            EventResult::Action(TermWmAction::KeyToBytes(bytes)) => {
                assert_eq!(
                    bytes, b"line1\rline2",
                    "unbracketed paste must collapse CRLF to a single CR, got {:?}",
                    bytes
                );
            }
            other => panic!("expected Action(KeyToBytes), got {:?}", other),
        }
    }

    /// With bracketed paste enabled, multi-line pastes are sent verbatim
    /// (LF preserved inside the markers) so the app can insert the text
    /// literally without any newline translation.
    #[test]
    fn paste_keeps_verbatim_when_child_enabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        // Simulate the child sending \x1b[?2004h (DECSET 2004).
        {
            let parser = term.pane.borrow_mut().shared_parser();
            parser
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .process(b"\x1b[?2004h");
        }

        let ctx = ComponentContext::default();
        let event = Event::Paste("line1\nline2".to_string());
        let result = term.handle_events(&event, &ctx);

        match result {
            EventResult::Action(TermWmAction::KeyToBytes(bytes)) => {
                assert_eq!(
                    bytes, b"\x1b[200~line1\nline2\x1b[201~",
                    "bracketed paste must keep LF verbatim inside markers, got {:?}",
                    bytes
                );
            }
            other => panic!("expected Action(KeyToBytes), got {:?}", other),
        }
    }

    /// Even when bracketed paste is enabled, the wrapping must include the
    /// full bracketed start/end markers (including the trailing ~ in
    /// \x1b[200~ and \x1b[201~).  A common bug is sending \x1b[200~ but
    /// forgetting to include the final "~" tilde character.
    #[test]
    fn paste_wrapping_includes_trailing_tilde() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        // Enable bracketed paste on the child's parser
        {
            let parser = term.pane.borrow_mut().shared_parser();
            parser
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .process(b"\x1b[?2004h");
        }

        let ctx = ComponentContext::default();
        let event = Event::Paste("test".to_string());
        let result = term.handle_events(&event, &ctx);

        // Verify the wrapped bytes end with \x1b[201~ (including the ~)
        match result {
            EventResult::Action(TermWmAction::KeyToBytes(bytes)) => {
                assert!(
                    bytes.ends_with(b"\x1b[201~"),
                    "wrapped bytes must end with \\x1b[201~, got {:?}",
                    bytes
                );
                assert!(
                    bytes.starts_with(b"\x1b[200~"),
                    "wrapped bytes must start with \\x1b[200~, got {:?}",
                    bytes
                );
            }
            other => panic!("expected Action(KeyToBytes), got {:?}", other),
        }
    }

    /// Full pipeline test: verify that when handle_events produces a
    /// KeyToBytes action, calling update() actually writes those bytes
    /// to the pane (the real PTY or TestPane).
    #[test]
    fn paste_full_pipeline_writes_to_pane() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        // Enable bracketed paste on the child's parser
        {
            let mut pane = term.pane.borrow_mut();
            let parser = pane.shared_parser();
            parser
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .process(b"\x1b[?2004h");
        }

        let ctx = ComponentContext::default();
        let event = Event::Paste("data".to_string());
        let result = term.handle_events(&event, &ctx);

        // Extract the bytes from the action and feed them into update
        if let EventResult::Action(TermWmAction::KeyToBytes(expected)) = result {
            let mut queue = std::collections::VecDeque::new();
            term.update(TermWmAction::KeyToBytes(expected.clone()), &ctx, &mut queue);

            // Verify the pane received exactly the wrapped bytes by checking
            // the last_written field through the Pane trait method
            let written = term.pane.borrow_mut().last_bytes_text();
            assert_eq!(
                written, "\x1b[200~data\x1b[201~",
                "wrapped paste bytes must be written to the pane"
            );
        } else {
            panic!("expected Action(KeyToBytes), got {:?}", result);
        }
    }

    /// When the child has not enabled bracketed paste, the full pipeline
    /// must write raw bytes (no wrapping) to the pane.
    #[test]
    fn paste_full_pipeline_raw_when_disabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));
        // No \x1b[?2004h — bracketed_paste defaults to false

        let ctx = ComponentContext::default();
        let event = Event::Paste("raw".to_string());
        let result = term.handle_events(&event, &ctx);

        if let EventResult::Action(TermWmAction::KeyToBytes(expected)) = result {
            let mut queue = std::collections::VecDeque::new();
            term.update(TermWmAction::KeyToBytes(expected.clone()), &ctx, &mut queue);

            let written = term.pane.borrow_mut().last_bytes_text();
            assert_eq!(
                written, "raw",
                "raw bytes (no bracketed wrapping) must be written to the pane when child has not enabled DECSET 2004"
            );
        } else {
            panic!("expected Action(KeyToBytes), got {:?}", result);
        }
    }

    /// ClipboardPaste with bracketed paste enabled wraps the text in
    /// \x1b[200~...\x1b[201~ markers before writing to the pane.
    #[test]
    fn clipboard_paste_wraps_when_bracketed_enabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        // Enable bracketed paste on the child's parser
        {
            let parser = term.pane.borrow_mut().shared_parser();
            parser
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .process(b"\x1b[?2004h");
        }

        let ctx = ComponentContext::default();
        let mut queue = std::collections::VecDeque::new();
        term.update(
            TermWmAction::ClipboardPaste("clip".to_string()),
            &ctx,
            &mut queue,
        );

        let written = term.pane.borrow_mut().last_bytes_text();
        assert_eq!(
            written, "\x1b[200~clip\x1b[201~",
            "ClipboardPaste must wrap in bracketed markers when DECSET 2004 is enabled"
        );
    }

    /// ClipboardPaste without bracketed paste writes raw bytes to the pane.
    #[test]
    fn clipboard_paste_raw_when_bracketed_disabled() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        let ctx = ComponentContext::default();
        let mut queue = std::collections::VecDeque::new();
        term.update(
            TermWmAction::ClipboardPaste("raw".to_string()),
            &ctx,
            &mut queue,
        );

        let written = term.pane.borrow_mut().last_bytes_text();
        assert_eq!(
            written, "raw",
            "ClipboardPaste must write raw bytes when DECSET 2004 is not enabled"
        );
    }

    /// ClipboardPaste with empty text is a no-op (no bytes written).
    #[test]
    fn clipboard_paste_empty_text_is_noop() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(0)));

        let ctx = ComponentContext::default();
        let mut queue = std::collections::VecDeque::new();
        term.update(
            TermWmAction::ClipboardPaste(String::new()),
            &ctx,
            &mut queue,
        );

        let written = term.pane.borrow_mut().last_bytes_text();
        assert_eq!(
            written, "",
            "ClipboardPaste with empty text must write nothing"
        );
    }

    #[test]
    fn key_to_bytes_scrolls_to_bottom() {
        let shared = Rc::new(std::cell::RefCell::new(
            term_wm_core::component_context::ScrollBounds {
                offset_x: 0,
                offset_y: 50,
                width: 80,
                height: 24,
                content_width: 80,
                content_height: 200,
                pending_offset_x: None,
                pending_offset_y: None,
                sticky_bottom: false,
                last_needs_vertical: false,
                last_needs_horizontal: false,
            },
        ));
        let handle = ScrollHandle {
            scroll: shared.clone(),
        };
        let ctx = make_ctx(50, handle);
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        let mut queue = std::collections::VecDeque::new();

        term.update(TermWmAction::KeyToBytes(vec![b'a']), &ctx, &mut queue);

        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(176),
            "KeyToBytes must scroll viewport to bottom"
        );
    }

    #[test]
    fn clipboard_paste_scrolls_to_bottom() {
        let shared = Rc::new(std::cell::RefCell::new(
            term_wm_core::component_context::ScrollBounds {
                offset_x: 0,
                offset_y: 50,
                width: 80,
                height: 24,
                content_width: 80,
                content_height: 200,
                pending_offset_x: None,
                pending_offset_y: None,
                sticky_bottom: false,
                last_needs_vertical: false,
                last_needs_horizontal: false,
            },
        ));
        let handle = ScrollHandle {
            scroll: shared.clone(),
        };
        let ctx = make_ctx(50, handle);
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        let mut queue = std::collections::VecDeque::new();

        term.update(
            TermWmAction::ClipboardPaste("hello".into()),
            &ctx,
            &mut queue,
        );

        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(176),
            "ClipboardPaste must scroll viewport to bottom"
        );
    }

    #[test]
    fn transition_returns_some_true_on_enter() {
        let mut pane = TestPane::new(200);
        pane.alt_screen = true;
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let result = Component::<TermWmAction>::take_alternate_screen_transition(&mut term);
        assert_eq!(result, Some(true));
    }

    #[test]
    fn transition_returns_some_false_on_exit() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        term.reported_alt_screen.set(true);
        // Alt screen is false by default on TestPane
        let result = Component::<TermWmAction>::take_alternate_screen_transition(&mut term);
        assert_eq!(result, Some(false));
    }

    #[test]
    fn transition_returns_none_when_unchanged() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        // reported_alt_screen is false, TestPane alt_screen is false
        let r1 = Component::<TermWmAction>::take_alternate_screen_transition(&mut term);
        assert_eq!(r1, None);
        let r2 = Component::<TermWmAction>::take_alternate_screen_transition(&mut term);
        assert_eq!(r2, None);
    }

    #[test]
    fn render_screen_entering_direct_mode_suppresses_scroll() {
        let (handle, shared) = make_handle();
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        let ctx = make_ctx(0, handle).with_direct_mode(true);
        let area = Rect::new(0, 0, 80, 24);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(shared.borrow().content_height, 24, "content = viewport");
        assert_eq!(term.pane_mut().scrollback(), 0, "scrollback cleared");
        assert!(term.last_mode_suppressed_scroll(), "suppress flag set");
    }

    #[test]
    fn render_screen_entering_alt_screen_suppresses_scroll() {
        let (handle, shared) = make_handle();
        let mut pane = TestPane::new(200);
        pane.alt_screen = true;
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let ctx = make_ctx(0, handle).with_direct_mode(true);
        let area = Rect::new(0, 0, 80, 24);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(shared.borrow().content_height, 24, "content = viewport");
        assert_eq!(term.pane_mut().scrollback(), 0, "scrollback cleared");
        assert!(term.last_mode_suppressed_scroll(), "suppress flag set");
    }

    #[test]
    fn render_screen_alt_screen_without_direct_suppresses_scroll() {
        // Palette open drops direct mode; an alt-screen app must still
        // not engage WM scroll sync (which would resize its PTY).
        let (handle, shared) = make_handle();
        let mut pane = TestPane::new(200);
        pane.alt_screen = true;
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        let ctx = make_ctx(0, handle);
        let area = Rect::new(0, 0, 80, 24);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(shared.borrow().content_height, 24, "content = viewport");
        assert_eq!(term.pane_mut().scrollback(), 0, "scrollback cleared");
        assert!(term.last_mode_suppressed_scroll(), "suppress flag set");
    }

    #[test]
    fn render_screen_exit_suppressed_mode_anchors_to_bottom() {
        let (handle, shared) = make_handle();
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::with_simulated_max(200)));
        term.last_mode_suppressed_scroll.set(true);
        term.set_last_max_scrollback(200);
        // Normal mode, no alt screen, no Direct Mode
        let ctx = make_ctx(0, handle);
        let area = Rect::new(0, 0, 80, 24);
        let buffer = Buffer::empty(area);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, area);
        term.render(
            &mut backend,
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            &ctx,
            &mut term_wm_core::hitbox_registry::HitboxRegistry::new(),
        );
        assert_eq!(
            shared.borrow().pending_offset_y,
            Some(200),
            "scroll to bottom"
        );
        assert_eq!(term.pane_mut().scrollback(), 0, "scrollback at bottom");
        assert!(!term.last_mode_suppressed_scroll(), "suppress flag cleared");
    }

    #[test]
    fn shrink_then_expand_no_duplication() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(200)));
        let area30 = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 30,
        };
        let area24 = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let (handle, _shared) = make_handle();
        let ctx30 = ComponentContext::new(true).with_viewport(
            term_wm_core::component_context::ScrollViewport {
                offset_x: 0,
                offset_y: 0,
                width: 80,
                height: 30,
            },
            Some(handle.clone()),
        );
        let ctx24 = ComponentContext::new(true).with_viewport(
            term_wm_core::component_context::ScrollViewport {
                offset_x: 0,
                offset_y: 0,
                width: 80,
                height: 24,
            },
            Some(handle.clone()),
        );

        let mut pane = term.pane.borrow_mut();
        for i in 0..30 {
            pane.write_bytes(format!("line {}\r\n", i).as_bytes()).ok();
        }
        pane.write_bytes(b"DUPLICHECK").ok();
        drop(pane);

        let mut render_fn = |area: LayoutRect, ctx: &ComponentContext| {
            let rect = crate::helpers::layout_rect_to_clipped_rect(area);
            let buffer = ratatui::buffer::Buffer::empty(rect);
            let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
            let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
            term.render(&mut backend, area, ctx, &mut registry);
        };
        render_fn(area30, &ctx30);
        render_fn(area24, &ctx24);
        render_fn(area30, &ctx30);

        let pane = term.pane_mut();
        let shared_parser = pane.shared_parser();
        let parser = shared_parser.lock().unwrap_or_else(|err| err.into_inner());
        let count = parser.screen().contents().matches("DUPLICHECK").count();
        assert!(
            count < 2,
            "marker must not be duplicated (got {count} occurrences, expected 0 or 1)"
        );
    }

    #[test]
    fn append_process_exit_success_shows_completed_label() {
        use portable_pty::ExitStatus;

        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(24)));
        let status = ExitStatus::with_exit_code(0);
        term.append_process_exit(Some(&status));

        let parser = term.pane.borrow_mut().shared_parser();
        let parser = parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen().contents();
        assert!(
            screen.contains("[Process completed]"),
            "success exit must show '[Process completed]', got: {screen}"
        );
        assert!(
            !screen.contains("exit code"),
            "success exit must NOT show exit code, got: {screen}"
        );
    }

    #[test]
    fn append_process_exit_failure_shows_exit_code() {
        use portable_pty::ExitStatus;

        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(24)));
        let status = ExitStatus::with_exit_code(3);
        term.append_process_exit(Some(&status));

        let parser = term.pane.borrow_mut().shared_parser();
        let parser = parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen().contents();
        assert!(
            screen.contains("[Process completed with exit code: 3]"),
            "non-zero exit must show exit code, got: {screen}"
        );
    }

    #[test]
    fn append_process_exit_none_shows_connection_dropped() {
        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(24)));
        term.append_process_exit(None);

        let parser = term.pane.borrow_mut().shared_parser();
        let parser = parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen().contents();
        assert!(
            screen.contains("[Process connection dropped]"),
            "None status must show '[Process connection dropped]', got: {screen}"
        );
        assert!(
            !screen.contains("exit code"),
            "None status must NOT show exit code, got: {screen}"
        );
    }

    #[test]
    fn append_process_exit_signal_shows_aborted_label() {
        use portable_pty::ExitStatus;

        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(24)));
        let status = ExitStatus::with_signal("Terminated");
        term.append_process_exit(Some(&status));

        let parser = term.pane.borrow_mut().shared_parser();
        let parser = parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen().contents();
        assert!(
            screen.contains("[Process aborted: Terminated]"),
            "signal death must show '[Process aborted: Terminated]', got: {screen}"
        );
        assert!(
            !screen.contains("exit code"),
            "signal death must NOT show exit code, got: {screen}"
        );
    }

    #[test]
    fn append_process_exit_sigint_code_shows_aborted_label() {
        use portable_pty::ExitStatus;

        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(24)));
        let status = ExitStatus::with_exit_code(SIGINT_EXIT_CODE);
        term.append_process_exit(Some(&status));

        let parser = term.pane.borrow_mut().shared_parser();
        let parser = parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen().contents();
        assert!(
            screen.contains("[Process aborted: Interrupted]"),
            "exit code 130 must show '[Process aborted: Interrupted]', got: {screen}"
        );
        assert!(
            !screen.contains("exit code"),
            "exit code 130 must NOT show 'exit code', got: {screen}"
        );
    }

    #[test]
    fn append_process_exit_windows_ctrl_c_shows_aborted_label() {
        use portable_pty::ExitStatus;

        let mut term = TerminalComponent::from_pane(Box::new(TestPane::new(24)));
        let status = ExitStatus::with_exit_code(WINDOWS_CTRL_C_EXIT_CODE);
        term.append_process_exit(Some(&status));

        let parser = term.pane.borrow_mut().shared_parser();
        let parser = parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen().contents();
        assert!(
            screen.contains("[Process aborted: Interrupted]"),
            "Windows Ctrl-C exit code must show '[Process aborted: Interrupted]', got: {screen}"
        );
        assert!(
            !screen.contains("exit code"),
            "Windows Ctrl-C exit code must NOT show 'exit code', got: {screen}"
        );
    }

    // --- Double-click word selection tests ---

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> Event {
        use term_wm_core::events::{KeyModifiers, MouseEvent};
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn double_click(term: &mut TerminalComponent, ctx: &ComponentContext, col: u16, row: u16) {
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), col, row),
            ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Release(MouseButton::Left), col, row),
            ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), col, row),
            ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Release(MouseButton::Left), col, row),
            ctx,
        );
    }

    fn screen_ctx() -> ComponentContext {
        ComponentContext::new(true).with_screen_area(LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        })
    }

    #[test]
    fn double_click_selects_word() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let ctx = screen_ctx();
        double_click(&mut term, &ctx, 1, 0);
        assert_eq!(
            term.selection_text(),
            Some("Hello".to_string()),
            "double-click must select the full word"
        );
    }

    #[test]
    fn double_click_underscore_word() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "hello_world foo bar");
        let ctx = screen_ctx();
        double_click(&mut term, &ctx, 1, 0);
        assert_eq!(
            term.selection_text(),
            Some("hello_world".to_string()),
            "underscore joins the word"
        );
    }

    #[test]
    fn double_click_on_whitespace_noop() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let ctx = screen_ctx();
        double_click(&mut term, &ctx, 5, 0);
        assert_eq!(
            term.selection_text(),
            None,
            "whitespace double-click selects nothing"
        );
    }

    #[test]
    fn word_drag_extends_right() {
        use term_wm_core::events::{MouseButton, MouseEventKind};
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World foo bar");
        let ctx = screen_ctx();
        // Double-click "World" (cols 6..11).
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), 6, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Release(MouseButton::Left), 6, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), 6, 0),
            &ctx,
        );
        // Drag right onto "bar" (cols 16..19).
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Drag(MouseButton::Left), 17, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Release(MouseButton::Left), 17, 0),
            &ctx,
        );
        assert_eq!(
            term.selection_text(),
            Some("World foo bar".to_string()),
            "word drag right selects through the target word"
        );
    }

    #[test]
    fn word_drag_extends_left() {
        use term_wm_core::events::{MouseButton, MouseEventKind};
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let ctx = screen_ctx();
        // Double-click "World" (cols 6..11).
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), 6, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Release(MouseButton::Left), 6, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Press(MouseButton::Left), 6, 0),
            &ctx,
        );
        // Drag left into "Hello" (cols 0..5).
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Drag(MouseButton::Left), 3, 0),
            &ctx,
        );
        let _ = term.handle_events(
            &mouse_event(MouseEventKind::Release(MouseButton::Left), 3, 0),
            &ctx,
        );
        assert_eq!(
            term.selection_text(),
            Some("Hello World".to_string()),
            "word drag left selects back through the anchor word's start"
        );
    }

    #[test]
    fn double_click_wide_chars() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello 世界 World");
        let ctx = screen_ctx();
        // 世's lead cell is at column 6.
        double_click(&mut term, &ctx, 6, 0);
        let text = term.selection_text();
        assert!(
            text.is_some(),
            "wide-char double-click should select a word"
        );
        assert!(
            text.as_ref().unwrap().contains("世界"),
            "word should include both CJK chars, got: {:?}",
            text
        );
    }

    #[test]
    fn double_click_selects_word_in_scrollback() {
        let max_sb = 30;
        let width = 80u16;
        let height = 24u16;
        let text: String = (1..=50)
            .map(|i| format!("line {:02} data", i))
            .collect::<Vec<_>>()
            .join("\r\n");
        let mut pane = TestPane::new(max_sb);
        pane.set_parser_size(height, width);
        pane.write_to_parser(text.as_bytes());
        let mut term = TerminalComponent::from_pane(Box::new(pane));
        term.selection_enabled = true;
        // Scroll up 10 rows so the viewport shows scrollback; content row 22
        // ("line 23 data") is then viewport row 2.
        term.pane.borrow_mut().set_scrollback(10);
        let ctx = screen_ctx();
        double_click(&mut term, &ctx, 1, 2);
        assert_eq!(
            term.selection_text(),
            Some("line".to_string()),
            "double-click in a scrolled-up row selects the word"
        );
    }

    #[test]
    fn double_click_in_direct_mode_skips_selection() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "Hello World");
        let ctx = ComponentContext::new(true)
            .with_screen_area(LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            })
            .with_direct_mode(true);
        double_click(&mut term, &ctx, 1, 0);
        assert_eq!(
            term.selection_text(),
            None,
            "mouse-captured (Direct Input Mode) apps must keep selection disabled"
        );
    }

    #[test]
    fn double_click_selects_word_with_dashes_as_boundary() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "foo-bar baz");
        let ctx = screen_ctx();
        // 'bar' starts at column 4; the dash at column 3 is a boundary.
        double_click(&mut term, &ctx, 5, 0);
        assert_eq!(
            term.selection_text(),
            Some("bar".to_string()),
            "kebab-case must split on '-' by default"
        );
    }

    #[test]
    fn double_click_selects_flag_word_not_dashes() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "--verbose");
        let ctx = screen_ctx();
        // 'verbose' starts at column 2; the leading dashes are boundaries.
        double_click(&mut term, &ctx, 4, 0);
        assert_eq!(
            term.selection_text(),
            Some("verbose".to_string()),
            "--verbose must select 'verbose', not the dashes"
        );
    }

    #[test]
    fn double_click_selects_kebab_case_when_configured() {
        let (mut term, _rb) = make_term_with_content(80, 24, 2000, "foo-bar baz");
        term.set_word_extra_chars("-");
        let ctx = screen_ctx();
        double_click(&mut term, &ctx, 5, 0);
        assert_eq!(
            term.selection_text(),
            Some("foo-bar".to_string()),
            "with '-' configured, kebab-case selects as one word"
        );
    }

    #[test]
    fn test_visible_row_lookup_is_hoisted() {
        let rows = 24;
        let cols = 80;
        super::visible_row_call_count_store(0);
        let (mut term, _rb) =
            make_term_with_content(cols, rows, 1000, &"X".repeat(cols as usize * rows as usize));
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: cols,
            height: rows,
        };
        let rect = ratatui::layout::Rect::new(0, 0, cols, rows);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let ctx =
            term_wm_core::component_context::ComponentContext::new(true).with_screen_area(area);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        term.render(&mut backend, area, &ctx, &mut registry);
        let calls = super::visible_row_call_count_load();
        // Two loops (link overlay + cell render) each hoisted to once per row
        let expected = rows as usize * 2;
        assert_eq!(
            calls, expected,
            "visible_row() was called {calls} times instead of {expected}. Hoisting regression detected!"
        );
        // Ensure not quadratic (rows*cols = 1920 would indicate per-cell lookup)
        assert!(
            calls < rows as usize * 3,
            "visible_row() calls {calls} suggest per-cell lookup (quadratic)"
        );
    }

    /// Regression for Windows deadlock: ToggleTiling triggers Pty::resize while
    /// `cargo test --all-features` floods the PTY (burst budget). The old
    /// `render_screen` held `shared_parser` for O(rows*cols) per-cell styling,
    /// starving the reader's `process()` and the `pending_resize` wake (which
    /// on Windows was only `CancelSynchronousIo`, not `cvar.notify`). This test
    /// floods the parser on a background thread while repeatedly rendering and
    /// resizing — it must complete within 2s or it has deadlocked.
    #[test]
    fn render_does_not_deadlock_under_heavy_output_and_resize() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let (mut term, _rb) = make_term_with_content(80, 24, 1000, &"X".repeat(80 * 24));
        let parser_arc = term.pane.borrow_mut().shared_parser();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let flood = std::thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                if let Ok(mut p) = parser_arc.try_lock() {
                    p.process(b"cargo test --all-features flooding output with --all-features\n");
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        });
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rect = Rect::new(0, 0, 80, 24);
        let start = std::time::Instant::now();
        for _ in 0..100 {
            let buffer = Buffer::empty(rect);
            let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
            let ctx =
                term_wm_core::component_context::ComponentContext::new(true).with_screen_area(area);
            let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
            term.render(&mut backend, area, &ctx, &mut registry);
            // Simulate ToggleTiling resize storm (80x24 -> 100x30 -> back)
            let _ = term.pane.borrow_mut().resize(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            });
            term.pane.borrow_mut().sync_screen();
            let _ = term.pane.borrow_mut().resize(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            });
            term.pane.borrow_mut().sync_screen();
            if start.elapsed() > std::time::Duration::from_secs(2) {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        flood.join().expect("flood thread");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "deadlock: render+resize starved by flood (elapsed {:?})",
            start.elapsed()
        );
    }
}
