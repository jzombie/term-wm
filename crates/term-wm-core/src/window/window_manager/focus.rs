use crate::components::{Component, Overlay, WmComponent};
use crate::events::{Event, MouseEventKind};

use super::WindowManager;
use crate::actions::{EventResult, TermWmAction};
use crate::window::WindowKey;
use crate::window::entry::WindowState;

impl<C: Component<TermWmAction>, L: WmComponent, O: Overlay<TermWmAction>> WindowManager<C, L, O> {
    pub fn set_focus_order(&mut self, order: Vec<WindowKey>) {
        self.focus.set_order(order);
    }

    pub fn set_focus(&mut self, key: WindowKey) {
        self.focus.set_current(key);
    }

    pub fn focused_window(&self) -> WindowKey {
        *self.focus.current()
    }

    pub fn focused_window_event(&self, event: &Event) -> Option<(WindowKey, Event)> {
        let window_key = self.focused_window();
        let localized = self
            .localize_event_content(window_key, event)
            .unwrap_or_else(|| event.clone());
        Some((window_key, localized))
    }

    /// Route an event to the focused window's component, returning EventResult.
    /// Returns None if no focused window could be determined.
    ///
    /// NOTE: Mouse events are dispatched entirely through `dispatch_mouse()`.
    /// This function handles keyboard events for WM-stored components.
    pub fn dispatch_focused_event(
        &mut self,
        event: &Event,
    ) -> Option<(WindowKey, EventResult<TermWmAction>)> {
        let (window_key, localized) = self.focused_window_event(event)?;
        let adjusted = self.adjust_event_for_window(window_key, &localized);
        let ctx = self.component_context_for(true, window_key);
        self.component_for_key_mut(window_key)
            .map(|c| (window_key, c.handle_events(&adjusted, &ctx)))
    }

    pub fn focus_app_window(&mut self, key: WindowKey) {
        self.focus_window_key(key);
    }

    pub fn focus_window_key(&mut self, key: WindowKey) {
        // If the currently focused window is maximized and we are switching to
        // a different window, unmaximize it so the target window is not hidden
        // behind the full-area floating overlay.
        let prev_focus = *self.focus.current();
        if prev_focus != key && self.window(prev_focus).is_some_and(|w| w.is_maximized()) {
            self.toggle_maximize(prev_focus);
        }

        self.focus.set_current(key);
        self.bring_to_front_key(key);
        self.mark_layout_dirty();

        self.refresh_palette_items();
    }

    #[expect(dead_code)]
    pub(super) fn unmaximize_window(&mut self, key: WindowKey) {
        use crate::window::FloatRectSpec;
        let full = FloatRectSpec::Absolute(crate::window::FloatRect {
            x: self.managed_area.x,
            y: self.managed_area.y,
            width: self.managed_area.width,
            height: self.managed_area.height,
        });
        if let Some(current) = self.floating_rect(key)
            && current == full
        {
            if let Some(prev) = self.take_prev_floating_rect(key) {
                self.set_floating_rect(key, Some(prev));
            } else {
                self.clear_floating_rect(key);
            }
            if let Some(w) = self.windows.get_mut(key) {
                w.set_maximized(true);
            }
        }
    }

    pub(super) fn rebuild_focus_ring(&mut self, active_keys: &[WindowKey]) {
        use std::collections::BTreeSet;
        if active_keys.is_empty() {
            self.focus.set_order(Vec::new());
            return;
        }
        // Only focus-eligible windows may enter the ring: an `Iconic` or
        // `Unmapped` key passed in `active_keys` must never become the
        // `set_order` fallback focus (#399).
        let active: BTreeSet<_> = active_keys
            .iter()
            .copied()
            .filter(|key| self.is_focus_eligible(*key))
            .collect();
        let mut next_order: Vec<WindowKey> = Vec::with_capacity(active.len());
        let mut seen: BTreeSet<WindowKey> = BTreeSet::new();

        for &key in self.focus.order() {
            if active.contains(&key) && seen.insert(key) {
                next_order.push(key);
            }
        }
        for &key in active_keys {
            if active.contains(&key) && seen.insert(key) {
                next_order.push(key);
            }
        }
        // `set_order` is the single prune handler: when the focused
        // window leaves the ring it falls back to the most recently
        // focused remaining window recorded in the ring history (#399).
        self.focus.set_order(next_order);
    }

    /// Whether `key` can receive focus: the window still exists and is not
    /// `Unmapped` or `Iconic` (minimized), so it is not hidden from the user.
    pub(super) fn is_focus_eligible(&self, key: WindowKey) -> bool {
        self.window(key)
            .is_some_and(|w| !matches!(w.state(), WindowState::Unmapped | WindowState::Iconic))
    }

    pub(crate) fn advance_focus(&mut self, forward: bool) {
        if self.focus.order().is_empty() {
            return;
        }
        // Capture the pre-advance focus so we can unmaximize it if the
        // focus actually changes to a different window below.
        let prev_focus = *self.focus.current();
        self.focus.advance(forward);
        let focused = *self.focus.current();
        if prev_focus != focused && self.window(prev_focus).is_some_and(|w| w.is_maximized()) {
            self.toggle_maximize(prev_focus);
        }
        self.focus_window_key(focused);
        self.set_tab_outline_mode(crate::constants::TAB_OUTLINE_DURATION);
    }

    /// Move focus away from the current window, which is closing,
    /// unmapping, minimizing, or exiting (shell exit funnels through
    /// `close_window` into the same unmap transition), to the most
    /// recently focused eligible window instead of the first window
    /// (#399). History is recorded centrally by the focus ring on every
    /// focus change, so every departure path resolves through this one
    /// resolver. When no history entry is eligible (for example focus
    /// was set without recorded history), fall back to the first
    /// eligible window in the ring.
    pub(super) fn select_fallback_focus(&mut self) {
        let departing = *self.focus.current();
        let eligible =
            |candidate: &WindowKey| *candidate != departing && self.is_focus_eligible(*candidate);
        let fallback = self
            .focus
            .history()
            .iter()
            .find(|candidate| eligible(candidate))
            .copied()
            .or_else(|| {
                self.focus
                    .order()
                    .iter()
                    .find(|candidate| eligible(candidate))
                    .copied()
            });
        if let Some(fallback) = fallback {
            self.focus.set_current(fallback);
        }
    }

    pub fn handle_focus_event(&mut self, event: &Event) -> bool {
        match event {
            Event::Key(key) => {
                if !self.keyboard_focus_enabled() {
                    return false;
                }
                let kb = self.keybindings();
                if kb.matches(TermWmAction::FocusNext, key) {
                    self.advance_focus(true);
                    true
                } else if kb.matches(TermWmAction::FocusPrev, key) {
                    self.advance_focus(false);
                    true
                } else {
                    false
                }
            }
            Event::Mouse(mouse) => {
                self.hover = Some((mouse.column, mouse.row));
                match mouse.kind {
                    MouseEventKind::Press(_) => {
                        if self.config.wm_command_menu_enabled
                            && !self.managed_draw_order.is_empty()
                        {
                            let hit = self.hit_test_region_topmost(
                                mouse.column,
                                mouse.row,
                                &self.managed_draw_order,
                            );
                            if let Some(key) = hit {
                                self.focus_window_key(key);
                                return true;
                            }
                            return false;
                        }
                        let hit =
                            self.hit_test_region(mouse.column, mouse.row, &self.managed_draw_order);
                        if let Some(hit) = hit {
                            self.focus_window_key(hit);
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    #[expect(dead_code)]
    pub(super) fn focus_for_region(&self, key: WindowKey) -> Option<WindowKey> {
        if *self.focus.current() == key {
            Some(key)
        } else {
            self.focus.order().iter().copied().find(|&k| k == key)
        }
    }
}
