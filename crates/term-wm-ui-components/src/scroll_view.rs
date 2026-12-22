use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use ratatui::prelude::Rect;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};
use term_wm_core::events::{Event, MouseEvent, MouseEventKind};

// NOTE: Only used in the render() path where coordinates are always on-screen
// (safe to convert to unsigned Rect). Event handling paths must never use this
// because screen_area() may contain negative coordinates.
use crate::helpers::layout_rect_to_clipped_rect;
use ratatui::widgets::StatefulWidget;
use term_wm_core::actions::{EventResult, TermWmAction};
use term_wm_core::component_context::{ScrollBounds, ScrollHandle};
use term_wm_core::components::{Component, ComponentContext, SelectionStatus};
use term_wm_core::window::WindowKey;
use term_wm_layout_engine::LayoutRect;

/// Minimum scrollbar thumb size in cells.
const MIN_THUMB_SIZE: i32 = 1;

/// Thumb glyph for horizontal scrollbars (lower half block). Grounds the
/// thumb to the bottom edge of the row, keeping the track visible above it.
const HORIZONTAL_SCROLLBAR_THUMB: &str = "▄";

// --- Scroll Logic Helpers (Public API) ---

#[derive(Debug, Default, Clone)]
pub struct ScrollbarDrag {
    pub dragging: bool,
    /// Distance (in cells) from the top/left of the thumb to the cursor when drag started.
    drag_anchor: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbarAxis {
    Vertical,
    Horizontal,
}

impl ScrollbarDrag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `Some(new_offset)` if a scroll event occurred.
    ///
    /// Track math matches ratatui's `rounding_divide` exactly: `available_track =
    /// round(max_offset * track / total)` not `track_len - thumb_size`, so the
    /// thumb never drifts from the cursor during drag.  The 1-cell hit-test
    /// tolerance absorbs `rounding_divide` truncation artifacts.
    pub fn handle_mouse(
        &mut self,
        mouse: &MouseEvent,
        area: LayoutRect,
        total: usize,
        view: usize,
        current_offset: usize,
        axis: ScrollbarAxis,
    ) -> Option<usize> {
        let max_offset = total.saturating_sub(view);
        if max_offset == 0 || view == 0 || area.width == 0 || area.height == 0 {
            self.dragging = false;
            return None;
        }

        let (mouse_pos, area_start, track_len) = match axis {
            ScrollbarAxis::Vertical => (i32::from(mouse.row), area.y, i32::from(area.height)),
            ScrollbarAxis::Horizontal => (i32::from(mouse.column), area.x, i32::from(area.width)),
        };

        let thumb_size = ((view as f64 * track_len as f64) / total as f64).round() as i32;
        let thumb_size = thumb_size.clamp(MIN_THUMB_SIZE, track_len);
        let available_track =
            ((max_offset as f64 * track_len as f64) / total as f64).round() as i32;

        if available_track <= 0 {
            return None;
        }

        let current_thumb_rel =
            ((current_offset as f64 * track_len as f64) / total as f64).round() as i32;
        let mouse_rel = mouse_pos - area_start;

        let on_scrollbar = match axis {
            ScrollbarAxis::Vertical => {
                let sb_col = area
                    .x
                    .saturating_add(i32::from(area.width.saturating_sub(1)));
                i32::from(mouse.column) == sb_col && mouse_rel >= 0 && mouse_rel < track_len
            }
            ScrollbarAxis::Horizontal => {
                let sb_row = area
                    .y
                    .saturating_add(i32::from(area.height.saturating_sub(1)));
                i32::from(mouse.row) == sb_row && mouse_rel >= 0 && mouse_rel < track_len
            }
        };

        match mouse.kind {
            MouseEventKind::Press(_) if on_scrollbar => {
                if mouse_rel >= current_thumb_rel - 1 && mouse_rel <= current_thumb_rel + thumb_size
                {
                    self.dragging = true;
                    self.drag_anchor = mouse_rel - current_thumb_rel;
                    Some(current_offset)
                } else {
                    self.dragging = true;
                    self.drag_anchor = thumb_size / 2;
                    let target_thumb_rel = (mouse_rel - self.drag_anchor).clamp(0, available_track);
                    let new_off = ((target_thumb_rel as f64 / available_track as f64)
                        * max_offset as f64)
                        .round() as usize;
                    Some(new_off.min(max_offset))
                }
            }

            MouseEventKind::Drag(_) if self.dragging => {
                let target_thumb_rel = (mouse_rel - self.drag_anchor).clamp(0, available_track);
                let new_off = ((target_thumb_rel as f64 / available_track as f64)
                    * max_offset as f64)
                    .round() as usize;
                Some(new_off.min(max_offset))
            }

            MouseEventKind::Release(_) if self.dragging => {
                self.dragging = false;
                None
            }

            _ => None,
        }
    }
}

// --- Rendering Helpers ---

pub fn render_scrollbar(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    total: usize,
    view: usize,
    offset: usize,
) {
    if total <= view || view == 0 || area.height == 0 {
        return;
    }
    let content_len = total.saturating_sub(view).saturating_add(1).max(1);
    let mut state = ScrollbarState::new(content_len)
        .position(offset.min(content_len.saturating_sub(1)))
        .viewport_content_length(view.max(1));
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight);
    scrollbar.render(area, buffer, &mut state);
}

pub fn render_scrollbar_oriented(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    total: usize,
    view: usize,
    offset: usize,
    orientation: ScrollbarOrientation,
) {
    if total <= view || view == 0 || area.width == 0 || area.height == 0 {
        return;
    }
    let content_len = total.saturating_sub(view).saturating_add(1).max(1);
    let mut state = ScrollbarState::new(content_len)
        .position(offset.min(content_len.saturating_sub(1)))
        .viewport_content_length(view.max(1));
    let scrollbar = match orientation {
        ScrollbarOrientation::HorizontalBottom | ScrollbarOrientation::HorizontalTop => {
            Scrollbar::new(orientation).thumb_symbol(HORIZONTAL_SCROLLBAR_THUMB)
        }
        _ => Scrollbar::new(orientation),
    };
    scrollbar.render(area, buffer, &mut state);
}

/// Prepare an overlaid scrollbar rect for painting. Wide glyphs span
/// two columns on one row, so per row: blank a width-2 lead cell
/// immediately left of the rect (its continuation cell is the rect's
/// first cell, about to be overwritten), reset a cell immediately
/// right of the rect when the rect's last cell is a width-2 lead
/// (its continuation would otherwise stay orphaned as `Skip`), then
/// reset the rect's own cells. Styles of scrubbed neighbors survive.
fn scrub_overlay_rect(buffer: &mut ratatui::buffer::Buffer, rect: Rect) {
    use unicode_width::UnicodeWidthStr;
    let rect = rect.intersection(buffer.area);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let right_x = rect.x.saturating_add(rect.width);
    let last_x = right_x.saturating_sub(1);
    for y in rect.y..rect.y.saturating_add(rect.height) {
        if rect.x > buffer.area.x {
            let lx = rect.x - 1;
            let left_wide = buffer
                .cell((lx, y))
                .is_some_and(|c| UnicodeWidthStr::width(c.symbol()) > 1);
            if left_wide && let Some(prev) = buffer.cell_mut((lx, y)) {
                prev.set_symbol(" ");
            }
        }
        let right_wide = buffer
            .cell((last_x, y))
            .is_some_and(|c| UnicodeWidthStr::width(c.symbol()) > 1);
        if right_wide
            && right_x < buffer.area.right()
            && let Some(next) = buffer.cell_mut((right_x, y))
        {
            let style = next.style();
            next.reset();
            next.set_style(style);
        }
        for x in rect.x..right_x {
            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.reset();
            }
        }
    }
}

/// Unclipped scrollbar hit/paint rects (signed screen coordinates).
/// The vertical bar hugs the area's last column and spans the inner
/// height; the horizontal bar mirrors it. In overlay mode with both
/// bars active each surrenders the shared corner cell. Zero-length
/// results (1-cell axis shrunk by the corner rule) become `None`.
#[allow(clippy::too_many_arguments)]
fn scrollbar_layout_rects(
    reserve_space: bool,
    area: LayoutRect,
    inner_area: LayoutRect,
    show_v: bool,
    show_h: bool,
) -> (Option<LayoutRect>, Option<LayoutRect>) {
    let both_overlay = !reserve_space && show_v && show_h;
    let v = (show_v && area.width > 0).then(|| LayoutRect {
        x: area
            .x
            .saturating_add(i32::from(area.width.saturating_sub(1))),
        y: inner_area.y,
        width: 1,
        height: if both_overlay {
            inner_area.height.saturating_sub(1)
        } else {
            inner_area.height
        },
    });
    let h = (show_h && area.height > 0).then(|| LayoutRect {
        x: inner_area.x,
        y: area
            .y
            .saturating_add(i32::from(area.height.saturating_sub(1))),
        width: if both_overlay {
            inner_area.width.saturating_sub(1)
        } else {
            inner_area.width
        },
        height: 1,
    });
    (v.filter(|r| r.height > 0), h.filter(|r| r.width > 0))
}

// --- Internal Math ---

#[allow(dead_code)]
fn scrollbar_offset_from_row(row: u16, area: LayoutRect, total: usize, view: usize) -> usize {
    let content_len = total.saturating_sub(view).saturating_add(1).max(1);
    let max_offset = content_len.saturating_sub(1);
    if max_offset == 0 || area.height <= 1 {
        return 0;
    }
    let rel = i32::from(row)
        .saturating_sub(area.y)
        .min(i32::from(area.height.saturating_sub(1))) as u16;
    let ratio = f64::from(rel) / f64::from(area.height.saturating_sub(1));
    (ratio * max_offset as f64).round() as usize
}

#[allow(dead_code)]
fn scrollbar_offset_from_col(col: u16, area: LayoutRect, total: usize, view: usize) -> usize {
    let content_len = total.saturating_sub(view).saturating_add(1).max(1);
    let max_offset = content_len.saturating_sub(1);
    if max_offset == 0 || area.width <= 1 {
        return 0;
    }
    let rel = i32::from(col)
        .saturating_sub(area.x)
        .min(i32::from(area.width.saturating_sub(1))) as u16;
    let ratio = f64::from(rel) / f64::from(area.width.saturating_sub(1));
    (ratio * max_offset as f64).round() as usize
}

#[allow(dead_code)]
fn rect_contains(rect: LayoutRect, column: u16, row: u16) -> bool {
    if rect.width == 0 || rect.height == 0 {
        return false;
    }
    let col = i32::from(column);
    let row_val = i32::from(row);
    let max_x = rect.x.saturating_add(i32::from(rect.width));
    let max_y = rect.y.saturating_add(i32::from(rect.height));
    col >= rect.x && col < max_x && row_val >= rect.y && row_val < max_y
}

// --- ScrollView Component Wrapper ---

/// Controls which keyboard scroll events the `ScrollViewComponent` intercepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollKeyMode {
    /// No keyboard scroll interception — all keys fall through to the child.
    None,
    /// Only PageUp/PageDown/Home/End are intercepted for scrolling.
    /// Up/Down/arrow keys fall through to the child (terminal shell history).
    PaginationOnly,
    /// Full keyboard scroll: Up/Down/PageUp/PageDown/Home/End.
    /// Used by help overlay, keybindings overlay, debug log.
    Full,
}

#[derive(Debug)]
pub struct ScrollViewComponent<C> {
    pub content: RefCell<C>,
    scroll_state: Rc<RefCell<ScrollBounds>>,
    v_drag: ScrollbarDrag,
    h_drag: ScrollbarDrag,
    keyboard_mode: ScrollKeyMode,
    /// Reserve a 1-cell lane for the scrollbar by shrinking the child
    /// area. Terminal panes disable this: resizing their PTY whenever
    /// focus (direct-input) flips would force the hosted app through
    /// a ±1-column resize and repaint cycle. Their scrollbar overlays
    /// the last column instead.
    reserve_scrollbar_space: bool,
}

impl<C: Component<TermWmAction>> ScrollViewComponent<C> {
    pub fn new(content: C) -> Self {
        Self {
            content: RefCell::new(content),
            scroll_state: Rc::new(RefCell::new(ScrollBounds::default())),
            v_drag: ScrollbarDrag::new(),
            h_drag: ScrollbarDrag::new(),
            keyboard_mode: ScrollKeyMode::Full,
            reserve_scrollbar_space: true,
        }
    }

    pub fn set_keyboard_mode(&mut self, mode: ScrollKeyMode) {
        self.keyboard_mode = mode;
    }

    /// Opt out of reserving a scrollbar lane (see the field doc).
    pub fn set_reserve_scrollbar_space(&mut self, reserve: bool) {
        self.reserve_scrollbar_space = reserve;
    }

    pub fn set_sticky_bottom(&mut self, sticky: bool) {
        self.scroll_state.borrow_mut().sticky_bottom = sticky;
    }

    pub fn scroll_handle(&self) -> ScrollHandle {
        ScrollHandle {
            scroll: self.scroll_state.clone(),
        }
    }

    pub(crate) fn compute_layout(
        &self,
        area: LayoutRect,
        needs_vertical: bool,
        needs_horizontal: bool,
    ) -> LayoutRect {
        let mut view_w = area.width;
        let mut view_h = area.height;

        if needs_vertical && self.reserve_scrollbar_space && view_w > 0 {
            view_w = view_w.saturating_sub(1);
        }
        if needs_horizontal && self.reserve_scrollbar_space && view_h > 0 {
            view_h = view_h.saturating_sub(1);
        }

        LayoutRect {
            x: area.x,
            y: area.y,
            width: view_w,
            height: view_h,
        }
    }

    fn on_mouse(&mut self, event: &Event, ctx: &ComponentContext) -> EventResult<TermWmAction> {
        let Event::Mouse(mouse) = event else {
            return EventResult::Ignored;
        };
        let state = self.scroll_state.borrow();
        let content_h = state.content_height;
        let content_w = state.content_width;
        drop(state);

        let sa = ctx.screen_area().unwrap_or_default();
        let state = self.scroll_state.borrow();
        let va = self.compute_layout(sa, state.last_needs_vertical, state.last_needs_horizontal);
        drop(state);

        // Vertical scrollbar: assumes it is immediately to the right of viewport
        let current_off_y = self.scroll_state.borrow().offset_y;
        let current_off_x = { self.scroll_state.borrow().offset_x };
        let show_v = va.width > 0 && va.height > 0 && content_h > va.height as usize;
        let show_h = va.width > 0 && va.height > 0 && content_w > va.width as usize;
        let (sb_v, sb_h) =
            scrollbar_layout_rects(self.reserve_scrollbar_space, sa, va, show_v, show_h);
        if let Some(sb_area) = sb_v
            && let Some(new_off) = self.v_drag.handle_mouse(
                mouse,
                sb_area,
                content_h,
                va.height as usize,
                current_off_y,
                ScrollbarAxis::Vertical,
            )
        {
            let mut st = self.scroll_state.borrow_mut();
            st.offset_y = new_off;
            st.pending_offset_y = Some(new_off);
            return EventResult::Consumed;
        }

        if let Some(sb_area) = sb_h
            && let Some(new_off) = self.h_drag.handle_mouse(
                mouse,
                sb_area,
                content_w,
                va.width as usize,
                current_off_x,
                ScrollbarAxis::Horizontal,
            )
        {
            let mut st = self.scroll_state.borrow_mut();
            st.offset_x = new_off;
            st.pending_offset_x = Some(new_off);
            return EventResult::Consumed;
        }

        // Wheel follows the mouse-capture decision, not keyboard direct mode:
        // when the app has NOT captured the mouse, the WM owns the wheel
        // (native scrollback/viewport scroll) — even on the alternate screen.
        // When the app HAS captured the mouse, the wheel falls through to the
        // terminal for encoding and forwarding to the PTY app.
        if !ctx.mouse_captured() {
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    return EventResult::Action(TermWmAction::ScrollView(-3));
                }
                MouseEventKind::ScrollDown => {
                    return EventResult::Action(TermWmAction::ScrollView(3));
                }
                _ => {}
            }
        }

        let handle = self.scroll_handle();
        let info = handle.info();
        let child_ctx = ctx.with_viewport(info, Some(handle));
        self.content.borrow_mut().handle_events(event, &child_ctx)
    }

    fn on_key(&mut self, event: &Event, ctx: &ComponentContext) -> EventResult<TermWmAction> {
        let handle = self.scroll_handle();
        let info = handle.info();
        let child_ctx = ctx.with_viewport(info, Some(handle));

        if self.keyboard_mode != ScrollKeyMode::None
            && ctx.focused()
            && !ctx.keyboard_direct()
            && let Event::Key(key) = event
            && key.kind == term_wm_core::events::KeyKind::Press
        {
            let kb = &ctx.config().keybindings;

            // Pagination-level scrolling (active in PaginationOnly and Full)
            if kb.matches(TermWmAction::ScrollPageUp, key) {
                let height = self.scroll_state.borrow().height as isize;
                return EventResult::Action(TermWmAction::ScrollView(-height));
            } else if kb.matches(TermWmAction::ScrollPageDown, key) {
                let height = self.scroll_state.borrow().height as isize;
                return EventResult::Action(TermWmAction::ScrollView(height));
            } else if kb.matches(TermWmAction::ScrollHome, key) {
                return EventResult::Action(TermWmAction::ScrollToTop);
            } else if kb.matches(TermWmAction::ScrollEnd, key) {
                return EventResult::Action(TermWmAction::ScrollToBottom);
            }

            // Full mode also intercepts ScrollUp/ScrollDown for line scrolling.
            // The default keybindings bind ScrollUp/ScrollDown to both
            // Shift+Up/Down and bare Up/Down (see KeyBindings::default).
            if self.keyboard_mode == ScrollKeyMode::Full {
                if kb.matches(TermWmAction::ScrollUp, key) {
                    return EventResult::Action(TermWmAction::ScrollView(-1));
                } else if kb.matches(TermWmAction::ScrollDown, key) {
                    return EventResult::Action(TermWmAction::ScrollView(1));
                }
            }
        }

        self.content.borrow_mut().handle_events(event, &child_ctx)
    }
}

impl<C: Component<TermWmAction>> Component<TermWmAction> for ScrollViewComponent<C> {
    fn render(
        &mut self,
        backend: &mut dyn term_wm_render::RenderBackend,
        area: LayoutRect,
        ctx: &ComponentContext,
        registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
    ) {
        let backend = crate::helpers::downcast_ratatui(backend);
        if area.width == 0 || area.height == 0 {
            return;
        }
        let max_attempts = 3;
        let mut attempt = 0;

        let mut needs_vertical = {
            let st = self.scroll_state.borrow();
            st.last_needs_vertical
        };
        let mut needs_horizontal = {
            let st = self.scroll_state.borrow();
            st.last_needs_horizontal
        };

        // Discarded passes must not leak hitboxes: roll the registry
        // back alongside the buffer reset on every retry.
        let hitbox_checkpoint = registry.checkpoint();
        loop {
            // Retry passes re-render the child at a different size into
            // the same buffer. Clear the area first so cells from the
            // previous pass (e.g. in a just-released scrollbar lane)
            // cannot survive into the final composition.
            if attempt > 0 {
                registry.rollback(hitbox_checkpoint);
                let area_rect = layout_rect_to_clipped_rect(area);
                let visible = area_rect.intersection(backend.buffer.area);
                for y in visible.y..visible.y.saturating_add(visible.height) {
                    for x in visible.x..visible.x.saturating_add(visible.width) {
                        if let Some(cell) = backend.buffer.cell_mut((x, y)) {
                            cell.reset();
                        }
                    }
                }
            }
            let inner_area = self.compute_layout(area, needs_vertical, needs_horizontal);

            {
                let mut state = self.scroll_state.borrow_mut();
                state.width = inner_area.width as usize;
                state.height = inner_area.height as usize;

                let max_x = state.content_width.saturating_sub(state.width);
                let max_y = state.content_height.saturating_sub(state.height);
                if let Some(off) = state.pending_offset_x.take() {
                    state.offset_x = off.min(max_x);
                } else {
                    state.offset_x = state.offset_x.min(max_x);
                }
                if let Some(off) = state.pending_offset_y.take() {
                    state.offset_y = off.min(max_y);
                } else {
                    state.offset_y = state.offset_y.min(max_y);
                }
            }

            let handle = self.scroll_handle();
            let info = handle.info();
            let child_ctx = ctx.with_viewport(info, Some(handle));

            // Clip in SCREEN coordinates: hitbox registrations are absolute
            // (`ctx.screen_area()`), but `inner_area` is the local render rect.
            // Clipping an absolute registration against a local rect culled every
            // hitbox inside a nested scroll view (e.g. the embedded terminal).
            let sa = ctx.screen_area().unwrap_or(area);
            let clip_screen = LayoutRect {
                x: sa.x.saturating_add(inner_area.x.saturating_sub(area.x)),
                y: sa.y.saturating_add(inner_area.y.saturating_sub(area.y)),
                width: inner_area.width,
                height: inner_area.height,
            };

            // 4. Render Child
            registry.push_clip(clip_screen);
            self.content
                .borrow_mut()
                .render(backend, inner_area, &child_ctx, registry);
            registry.pop_clip();

            let state = self.scroll_state.borrow();
            let content_w = state.content_width;
            let content_h = state.content_height;
            let off_x = state.offset_x;
            let off_y = state.offset_y;
            drop(state);

            // Detect if the child's measurement triggered a sticky auto-scroll
            let offset_changed = off_x != info.offset_x || off_y != info.offset_y;

            // Passive bounds for scrollbar transitions — no probe renders.
            if needs_vertical {
                if content_h <= inner_area.height as usize {
                    needs_vertical = false;
                    attempt += 1;
                    continue;
                }
            } else {
                if inner_area.height > 0 && content_h > inner_area.height as usize {
                    needs_vertical = true;
                    attempt += 1;
                    continue;
                }
            }
            if needs_horizontal {
                if content_w <= inner_area.width as usize {
                    needs_horizontal = false;
                    attempt += 1;
                    continue;
                }
            } else {
                if inner_area.width > 0 && content_w > inner_area.width as usize {
                    needs_horizontal = true;
                    attempt += 1;
                    continue;
                }
            }

            let has_vertical_reserved = inner_area.width < area.width;
            let has_horizontal_reserved = inner_area.height < area.height;

            let drop_vertical = has_vertical_reserved && !needs_vertical && area.width > 0;
            let drop_horizontal = has_horizontal_reserved && !needs_horizontal && area.height > 0;
            // Without reservation the child size never changes, so a
            // scrollbar transition needs no retry pass.
            let retry_vertical = self.reserve_scrollbar_space
                && ((needs_vertical && !has_vertical_reserved && area.width > 0) || drop_vertical);
            let retry_horizontal = self.reserve_scrollbar_space
                && ((needs_horizontal && !has_horizontal_reserved && area.height > 0)
                    || drop_horizontal);

            // Trigger a re-render in the exact same frame if offsets snapped
            if (retry_vertical || retry_horizontal || offset_changed) && attempt + 1 < max_attempts
            {
                attempt += 1;
                continue;
            }

            // Persist scrollbar state for next frame
            {
                let mut st = self.scroll_state.borrow_mut();
                st.last_needs_vertical = needs_vertical;
                st.last_needs_horizontal = needs_horizontal;
            }

            if !ctx.keyboard_direct() {
                // Unclipped bar rects first, then clip each against the
                // buffer: partially or fully off-screen areas must
                // paint only their visible slice, never bleed onto
                // unrelated cells.
                let show_v = needs_vertical && inner_area.width > 0 && inner_area.height > 0;
                let show_h = needs_horizontal && inner_area.width > 0 && inner_area.height > 0;
                let (sb_v, sb_h) = scrollbar_layout_rects(
                    self.reserve_scrollbar_space,
                    area,
                    inner_area,
                    show_v,
                    show_h,
                );
                if let Some(sb_layout) = sb_v {
                    let sb_area =
                        layout_rect_to_clipped_rect(sb_layout).intersection(backend.buffer.area);
                    if sb_area.width > 0 && sb_area.height > 0 {
                        if !self.reserve_scrollbar_space {
                            scrub_overlay_rect(&mut backend.buffer, sb_area);
                        }
                        render_scrollbar_oriented(
                            &mut backend.buffer,
                            sb_area,
                            content_h,
                            inner_area.height as usize,
                            off_y,
                            ScrollbarOrientation::VerticalRight,
                        );
                    }
                }

                if let Some(sb_layout) = sb_h {
                    let sb_area =
                        layout_rect_to_clipped_rect(sb_layout).intersection(backend.buffer.area);
                    if sb_area.width > 0 && sb_area.height > 0 {
                        if !self.reserve_scrollbar_space {
                            scrub_overlay_rect(&mut backend.buffer, sb_area);
                        }
                        render_scrollbar_oriented(
                            &mut backend.buffer,
                            sb_area,
                            content_w,
                            inner_area.width as usize,
                            off_x,
                            ScrollbarOrientation::HorizontalBottom,
                        );
                    }
                }
            }

            break;
        }
    }

    fn handle_events(
        &mut self,
        event: &Event,
        ctx: &ComponentContext,
    ) -> EventResult<TermWmAction> {
        match event {
            Event::Mouse(_) => self.on_mouse(event, ctx),
            Event::Key(_) => self.on_key(event, ctx),
            Event::Paste(_) => {
                let handle = self.scroll_handle();
                let info = handle.info();
                let child_ctx = ctx.with_viewport(info, Some(handle));
                self.content.borrow_mut().handle_events(event, &child_ctx)
            }
            _ => EventResult::Ignored,
        }
    }

    fn update(
        &mut self,
        action: TermWmAction,
        ctx: &ComponentContext,
        actions: &mut VecDeque<(WindowKey, TermWmAction)>,
    ) {
        match action {
            TermWmAction::ScrollView(delta) => {
                let mut st = self.scroll_state.borrow_mut();
                if delta < 0 {
                    st.offset_y = st.offset_y.saturating_sub(delta.unsigned_abs());
                } else {
                    let max = st.content_height.saturating_sub(st.height);
                    st.offset_y = (st.offset_y + delta as usize).min(max);
                }
                st.pending_offset_y = Some(st.offset_y);
            }
            TermWmAction::ScrollToTop => {
                let mut st = self.scroll_state.borrow_mut();
                st.offset_y = 0;
                st.pending_offset_y = Some(0);
            }
            TermWmAction::ScrollToBottom => {
                let mut st = self.scroll_state.borrow_mut();
                st.offset_y = st.content_height.saturating_sub(st.height);
                st.pending_offset_y = Some(st.offset_y);
            }
            _ => {
                // 3. Create context with ScrollHandle
                let handle = self.scroll_handle();
                let info = handle.info();
                let child_ctx = ctx.with_viewport(info, Some(handle));
                self.content
                    .borrow_mut()
                    .update(action, &child_ctx, actions);
            }
        }
    }

    fn destroy(&mut self) {
        self.content.borrow_mut().destroy();
    }

    fn selection_status(&self) -> SelectionStatus {
        self.content.borrow().selection_status()
    }

    fn selection_text(&self) -> Option<String> {
        self.content.borrow().selection_text()
    }

    fn take_pending_title(&mut self) -> Option<String> {
        self.content.borrow_mut().take_pending_title()
    }

    fn take_alternate_screen_transition(&mut self) -> Option<bool> {
        self.content.borrow_mut().take_alternate_screen_transition()
    }

    fn clear_selection(&mut self) {
        self.content.borrow_mut().clear_selection();
    }

    fn set_selection_enabled(&mut self, enabled: bool) {
        self.content.borrow_mut().set_selection_enabled(enabled);
    }

    fn paste(&mut self, text: &str) -> bool {
        self.content.borrow_mut().paste(text)
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use term_wm_core::events::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use term_wm_layout_engine::LayoutRect;

    #[test]
    fn scrollbar_offset_from_row_edges() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 5,
            height: 10,
        };
        let total = 100usize;
        let view = 10usize;
        let top = scrollbar_offset_from_row(0, area, total, view);
        let bottom = scrollbar_offset_from_row(area.height - 1, area, total, view);
        assert_eq!(top, 0);
        let max_offset = total
            .saturating_sub(view)
            .saturating_add(1)
            .saturating_sub(1);
        assert!(bottom <= max_offset);
    }

    #[test]
    fn horizontal_scrollbar_uses_bottom_half_block_thumb() {
        let area = ratatui::layout::Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 1,
        };
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let total = 100usize;
        let view = 10usize;
        // Position so the thumb sits near the start of the track.
        render_scrollbar_oriented(
            &mut buf,
            area,
            total,
            view,
            0,
            ScrollbarOrientation::HorizontalBottom,
        );

        let mut thumb_cols = Vec::new();
        let mut track_cols = Vec::new();
        for col in area.x..area.x + area.width {
            if let Some(cell) = buf.cell((col, area.y)) {
                match cell.symbol() {
                    "▄" => thumb_cols.push(col),
                    "═" => track_cols.push(col),
                    _ => {}
                }
            }
        }
        assert!(
            !thumb_cols.is_empty(),
            "horizontal scrollbar should render a ▄ thumb, got: {:?}",
            buf.content.iter().map(|c| c.symbol()).collect::<Vec<_>>()
        );
        assert!(
            !track_cols.is_empty(),
            "horizontal scrollbar should render a ═ track, got: {:?}",
            buf.content.iter().map(|c| c.symbol()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn drag_handle_mouse_lifecycle() {
        let mut drag = ScrollbarDrag::new();
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 4,
            height: 6,
        };
        let total = 20usize;
        let view = 5usize;
        let scrollbar_x =
            area.x
                .saturating_add(i32::from(area.width.saturating_sub(1))) as u16;
        use term_wm_core::events::KeyModifiers;
        let down = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: scrollbar_x,
            row: (area.y + 1) as u16,
            modifiers: KeyModifiers::NONE,
        };
        let resp = drag.handle_mouse(&down, area, total, view, 0, ScrollbarAxis::Vertical);
        assert!(resp.is_some());
        assert!(drag.dragging);
        let current_off = resp.unwrap();

        let drag_evt = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: scrollbar_x,
            row: (area.y + 2) as u16,
            modifiers: KeyModifiers::NONE,
        };
        let resp2 = drag.handle_mouse(
            &drag_evt,
            area,
            total,
            view,
            current_off,
            ScrollbarAxis::Vertical,
        );
        assert!(resp2.is_some());
        assert!(drag.dragging);

        let up = MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: scrollbar_x,
            row: (area.y + 2) as u16,
            modifiers: KeyModifiers::NONE,
        };
        let resp3 = drag.handle_mouse(&up, area, total, view, current_off, ScrollbarAxis::Vertical);
        assert!(resp3.is_none());
        assert!(!drag.dragging);
    }

    #[test]
    fn horizontal_drag_handle_mouse_lifecycle() {
        let mut drag = ScrollbarDrag::new();
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 8,
            height: 4,
        };
        let total = 40usize;
        let view = 6usize;
        let scrollbar_y =
            area.y
                .saturating_add(i32::from(area.height.saturating_sub(1))) as u16;
        use term_wm_core::events::KeyModifiers;
        let down = MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: (area.x + 2) as u16,
            row: scrollbar_y,
            modifiers: KeyModifiers::NONE,
        };
        let resp = drag.handle_mouse(&down, area, total, view, 0, ScrollbarAxis::Horizontal);
        assert!(resp.is_some());
        assert!(drag.dragging);
        let current_off = resp.unwrap();

        let drag_evt = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: (area.x + 4) as u16,
            row: scrollbar_y,
            modifiers: KeyModifiers::NONE,
        };
        let resp2 = drag.handle_mouse(
            &drag_evt,
            area,
            total,
            view,
            current_off,
            ScrollbarAxis::Horizontal,
        );
        assert!(resp2.is_some());
        assert!(drag.dragging);

        let up = MouseEvent {
            kind: MouseEventKind::Release(MouseButton::Left),
            column: (area.x + 4) as u16,
            row: scrollbar_y,
            modifiers: KeyModifiers::NONE,
        };
        let resp3 = drag.handle_mouse(
            &up,
            area,
            total,
            view,
            current_off,
            ScrollbarAxis::Horizontal,
        );
        assert!(resp3.is_none());
        assert!(!drag.dragging);
    }

    // ── ScrollbarDrag regression tests ────────────────────────────

    const SB_TOTAL: usize = 100;
    const SB_VIEW: usize = 20;
    const SB_H: i32 = 30;

    fn sb_area() -> LayoutRect {
        LayoutRect {
            x: 79,
            y: 0,
            width: 1,
            height: SB_H as u16,
        }
    }

    fn mouse_event(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn scrollbar_press_on_thumb_does_not_jump() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        // offset 30 → thumb at row 30/80 * (30-4) ≈ row 9
        let offset = 30usize;
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 10);
        let resp = drag.handle_mouse(
            &down,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert_eq!(resp, Some(offset));
        assert!(drag.dragging);
    }

    #[test]
    fn scrollbar_press_on_thumb_edge_with_tolerance_does_not_jump() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let offset = 30usize;
        // Strict math: thumb starts at rel row 9. Click at row 8 (1 cell above, inside tolerance).
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 8);
        let resp = drag.handle_mouse(
            &down,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert_eq!(
            resp,
            Some(offset),
            "1-cell tolerance should absorb edge click"
        );
        assert!(drag.dragging);
    }

    #[test]
    fn scrollbar_press_outside_tolerance_jumps() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let offset = 30usize;
        // Click at row 7 (2 cells above strict math, 1 cell outside tolerance).
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 7);
        let resp = drag.handle_mouse(
            &down,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert!(
            resp.is_some_and(|o| o < offset),
            "clicking outside tolerance should jump"
        );
        assert!(drag.dragging);
    }

    #[test]
    fn scrollbar_press_in_track_jumps() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let offset = 0usize;
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 20);
        let resp = drag.handle_mouse(
            &down,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert!(resp.is_some_and(|o| o > offset));
        assert!(drag.dragging);
    }

    #[test]
    fn scrollbar_drag_tracks_cursor_1to1() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let offset = 0usize;
        let press = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 2);
        let r1 = drag.handle_mouse(
            &press,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert_eq!(r1, Some(offset));
        let drag_evt = mouse_event(MouseEventKind::Drag(MouseButton::Left), 79, 5);
        let r2 = drag.handle_mouse(
            &drag_evt,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert!(r2.is_some_and(|o| o > offset));
        assert!(drag.dragging);
    }

    #[test]
    fn scrollbar_release_ends_drag() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let offset = 0usize;
        let press = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 1);
        drag.handle_mouse(
            &press,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert!(drag.dragging);
        let up = mouse_event(MouseEventKind::Release(MouseButton::Left), 79, 5);
        let r = drag.handle_mouse(
            &up,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Vertical,
        );
        assert!(r.is_none());
        assert!(!drag.dragging);
    }

    #[test]
    fn scrollbar_drag_to_bottom_reaches_max_offset() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let total = SB_TOTAL;
        let view = SB_VIEW;
        let max_offset = total - view;
        // Press on thumb at mouse_rel=2 (middleish of thumb)
        let press = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 3);
        let r1 = drag.handle_mouse(&press, area, total, view, 0, ScrollbarAxis::Vertical);
        assert_eq!(r1, Some(0));
        assert!(drag.dragging);
        // Drag to the very bottom cell of the track (mouse_rel = SB_H - 1)
        let drag_evt = mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            79,
            (SB_H - 1) as u16,
        );
        let r2 = drag.handle_mouse(&drag_evt, area, total, view, 0, ScrollbarAxis::Vertical);
        assert_eq!(
            r2,
            Some(max_offset),
            "dragging to bottom should reach max_offset={max_offset}"
        );
    }

    #[test]
    fn scrollbar_press_outside_area_ignored() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 78, 5);
        let resp = drag.handle_mouse(&down, area, SB_TOTAL, SB_VIEW, 0, ScrollbarAxis::Vertical);
        assert!(resp.is_none());
        assert!(!drag.dragging);
    }

    #[test]
    fn scrollbar_drag_without_press_ignored() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let evt = mouse_event(MouseEventKind::Drag(MouseButton::Left), 79, 5);
        let resp = drag.handle_mouse(&evt, area, SB_TOTAL, SB_VIEW, 0, ScrollbarAxis::Vertical);
        assert!(resp.is_none());
        assert!(!drag.dragging);
    }

    #[test]
    fn scrollbar_no_content_no_scroll() {
        let mut drag = ScrollbarDrag::new();
        let area = sb_area();
        let evt = mouse_event(MouseEventKind::Press(MouseButton::Left), 79, 5);
        let resp = drag.handle_mouse(&evt, area, SB_VIEW, SB_VIEW, 0, ScrollbarAxis::Vertical);
        assert!(resp.is_none());
        assert!(!drag.dragging);
    }

    #[test]
    fn scrollbar_horizontal_press_on_thumb_does_not_jump() {
        let mut drag = ScrollbarDrag::new();
        let area = LayoutRect {
            x: 0,
            y: 29,
            width: 80,
            height: 1,
        };
        // offset 40 → thumb at col (40/80 * 64) = 32, size 16 → cols 32-47
        let offset = 40usize;
        // Click at col 40, well within the thumb
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 40, 29);
        let resp = drag.handle_mouse(
            &down,
            area,
            SB_TOTAL,
            SB_VIEW,
            offset,
            ScrollbarAxis::Horizontal,
        );
        assert_eq!(resp, Some(offset));
        assert!(drag.dragging);
    }

    #[test]
    fn scrollbar_horizontal_press_outside_ignored() {
        let mut drag = ScrollbarDrag::new();
        let area = LayoutRect {
            x: 0,
            y: 29,
            width: 80,
            height: 1,
        };
        let down = mouse_event(MouseEventKind::Press(MouseButton::Left), 30, 28);
        let resp = drag.handle_mouse(&down, area, SB_TOTAL, SB_VIEW, 0, ScrollbarAxis::Horizontal);
        assert!(resp.is_none());
        assert!(!drag.dragging);
    }

    #[test]
    fn rect_contains_edge_cases() {
        let r = LayoutRect {
            x: 0,
            y: 0,
            width: 0,
            height: 3,
        };
        assert!(!rect_contains(r, 0, 0));
        let r2 = LayoutRect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        assert!(rect_contains(r2, 1, 1));
        assert!(!rect_contains(r2, 3, 1));
    }

    struct EventRecorder {
        received_scroll: bool,
    }
    impl Component<TermWmAction> for EventRecorder {
        fn render(
            &mut self,
            _backend: &mut dyn term_wm_render::RenderBackend,
            _area: LayoutRect,
            _ctx: &ComponentContext,
            _registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
        ) {
        }
        fn handle_events(
            &mut self,
            event: &Event,
            _ctx: &ComponentContext,
        ) -> EventResult<TermWmAction> {
            if matches!(event, Event::Mouse(m)
                if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
            ) {
                self.received_scroll = true;
            }
            if matches!(event, Event::Key(_)) {
                self.received_scroll = true;
            }
            EventResult::Ignored
        }
    }

    struct SelectableRecorder {
        selection_enabled: bool,
        selection_active: bool,
    }
    impl Component<TermWmAction> for SelectableRecorder {
        fn render(
            &mut self,
            _backend: &mut dyn term_wm_render::RenderBackend,
            _area: LayoutRect,
            _ctx: &ComponentContext,
            _registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
        ) {
        }
        fn handle_events(
            &mut self,
            _event: &Event,
            _ctx: &ComponentContext,
        ) -> EventResult<TermWmAction> {
            EventResult::Ignored
        }
        fn selection_status(&self) -> SelectionStatus {
            SelectionStatus {
                active: self.selection_active,
                dragging: false,
            }
        }
        fn set_selection_enabled(&mut self, enabled: bool) {
            self.selection_enabled = enabled;
        }
    }

    #[test]
    fn scroll_view_set_selection_enabled_delegates_to_inner() {
        let mut sv = ScrollViewComponent::new(SelectableRecorder {
            selection_enabled: false,
            selection_active: false,
        });

        // Initially disabled
        assert!(!sv.content.borrow().selection_enabled);

        // Enable via ScrollViewComponent's set_selection_enabled
        sv.set_selection_enabled(true);
        assert!(sv.content.borrow().selection_enabled);

        // Disable again
        sv.set_selection_enabled(false);
        assert!(!sv.content.borrow().selection_enabled);
    }

    #[test]
    fn scroll_view_consumes_scroll_in_normal_mode() {
        use term_wm_core::events::KeyModifiers;

        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });

        let ctx = ComponentContext::new(true);
        let scroll_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let consumed = sv.handle_events(&scroll_down, &ctx);
        assert!(
            !consumed.is_ignored(),
            "scroll must be consumed in normal mode"
        );
    }

    #[test]
    fn scroll_view_passes_scroll_in_direct_mode() {
        use term_wm_core::events::KeyModifiers;

        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });

        let ctx = ComponentContext::new(true).with_direct_mode(true);
        let scroll_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let consumed = sv.handle_events(&scroll_down, &ctx);
        assert!(
            consumed.is_ignored(),
            "scroll must NOT be consumed in Direct Mode"
        );
        assert!(
            sv.content.borrow().received_scroll,
            "scroll must reach child component in Direct Mode"
        );
    }

    /// Wheel follows the mouse-capture decision, not keyboard direct mode: an
    /// alt-screen app WITHOUT mouse tracking (pico/nano) keeps native wheel
    /// scrolling — no black-hole where both components drop the event.
    #[test]
    fn scroll_view_wheel_follows_mouse_capture() {
        use term_wm_core::events::KeyModifiers;
        use term_wm_pty_engine::DirectInputMode;

        // Alt-screen, no mouse capture: wheel must be handled natively.
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        let ctx = ComponentContext::new(true).with_direct_input_mode(DirectInputMode {
            keyboard: true,
            mouse: false,
            ..DirectInputMode::default()
        });
        let scroll_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let result = sv.handle_events(&scroll_down, &ctx);
        assert!(
            !result.is_ignored(),
            "wheel must be handled natively when the app has not captured the mouse, got {:?}",
            result
        );
        assert!(
            !sv.content.borrow().received_scroll,
            "wheel must NOT reach the child when the app has not captured the mouse"
        );

        // Captured mouse: wheel falls through to the child for forwarding.
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        let ctx = ComponentContext::new(true).with_direct_input_mode(DirectInputMode {
            keyboard: true,
            mouse: true,
            ..DirectInputMode::default()
        });
        let result = sv.handle_events(&scroll_down, &ctx);
        assert!(
            result.is_ignored(),
            "wheel must fall through when the app captured the mouse, got {:?}",
            result
        );
        assert!(
            sv.content.borrow().received_scroll,
            "wheel must reach the child when the app captured the mouse"
        );
    }

    #[test]
    fn non_scroll_mouse_events_unaffected_by_direct_mode() {
        use term_wm_core::events::KeyModifiers;

        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });

        let ctx_dm = ComponentContext::new(true).with_direct_mode(true);
        let ctx_normal = ComponentContext::new(true);

        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Press(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });

        let consumed_dm = sv.handle_events(&click, &ctx_dm);
        assert!(
            !consumed_dm.is_consumed(),
            "non-scroll click should not be consumed regardless"
        );

        sv.content.borrow_mut().received_scroll = false;
        let consumed_normal = sv.handle_events(&click, &ctx_normal);
        assert!(
            !consumed_normal.is_consumed(),
            "non-scroll click should not be consumed in normal mode either"
        );
    }

    #[test]
    fn scroll_view_pagination_mode_intercepts_pageup_pagedown() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::PaginationOnly);

        let ctx = ComponentContext::new(true);
        let page_up = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::PageUp,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&page_up, &ctx);
        assert!(
            matches!(result, EventResult::Action(TermWmAction::ScrollView(_))),
            "PaginationOnly must intercept PageUp"
        );

        sv.content.borrow_mut().received_scroll = false;
        let page_down = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::PageDown,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&page_down, &ctx);
        assert!(
            matches!(result, EventResult::Action(TermWmAction::ScrollView(_))),
            "PaginationOnly must intercept PageDown"
        );
    }

    #[test]
    fn scroll_view_pagination_mode_passes_up_down() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::PaginationOnly);

        let ctx = ComponentContext::new(true);
        let up = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::Up,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&up, &ctx);
        assert!(
            result.is_ignored(),
            "PaginationOnly must NOT intercept Up — should fall through to child"
        );
        assert!(
            sv.content.borrow().received_scroll,
            "Up must reach the child component"
        );
    }

    #[test]
    fn scroll_view_full_mode_intercepts_arrow_keys() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::Full);

        let ctx = ComponentContext::new(true);

        let up = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::Up,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&up, &ctx);
        assert!(
            !result.is_ignored(),
            "Full mode must intercept Up for scrolling"
        );
        assert!(
            matches!(result, EventResult::Action(TermWmAction::ScrollView(-1))),
            "Up should produce ScrollView(-1)"
        );
        assert!(
            !sv.content.borrow().received_scroll,
            "Up must NOT reach the child component"
        );

        sv.content.borrow_mut().received_scroll = false;
        let down = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::Down,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&down, &ctx);
        assert!(!result.is_ignored(), "Full mode must intercept Down");
        assert!(
            matches!(result, EventResult::Action(TermWmAction::ScrollView(1))),
            "Down should produce ScrollView(1)"
        );
        assert!(
            !sv.content.borrow().received_scroll,
            "Down must NOT reach the child component"
        );
    }

    #[test]
    fn scroll_view_full_mode_intercepts_pagination_keys() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::Full);

        let ctx = ComponentContext::new(true);

        let home = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::Home,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&home, &ctx);
        assert!(
            matches!(result, EventResult::Action(TermWmAction::ScrollToTop)),
            "Full mode must intercept Home"
        );
    }

    #[test]
    fn scroll_view_modifier_chords_pass_through() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::Full);

        let ctx = ComponentContext::new(true);

        // Ctrl+Up should NOT be intercepted (default keybinding has NONE modifier)
        let ctrl_up = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::Up,
            term_wm_core::events::KeyModifiers {
                shift: false,
                control: true,
                alt: false,
            },
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&ctrl_up, &ctx);
        assert!(
            result.is_ignored(),
            "Ctrl+Up must fall through — modifier mismatch"
        );

        sv.content.borrow_mut().received_scroll = false;
        // Shift+PageUp should NOT be intercepted (default binding has NONE modifier)
        let shift_pgup = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::PageUp,
            term_wm_core::events::KeyModifiers {
                shift: true,
                control: false,
                alt: false,
            },
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&shift_pgup, &ctx);
        assert!(
            result.is_ignored(),
            "Shift+PageUp must fall through — modifier mismatch"
        );
    }

    #[test]
    fn scroll_view_direct_mode_passes_all_keys() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::Full);

        let ctx = ComponentContext::new(true).with_direct_mode(true);

        let page_up = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::PageUp,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&page_up, &ctx);
        assert!(
            result.is_ignored(),
            "Direct Mode must pass all keys through"
        );
        assert!(
            sv.content.borrow().received_scroll,
            "key must reach child in Direct Mode"
        );
    }

    #[test]
    fn scroll_view_none_mode_passes_all_keys() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_keyboard_mode(ScrollKeyMode::None);

        let ctx = ComponentContext::new(true);

        let page_up = Event::Key(term_wm_core::events::KeyEvent::new(
            term_wm_core::events::KeyCode::PageUp,
            term_wm_core::events::KeyModifiers::NONE,
            term_wm_core::events::KeyKind::Press,
        ));
        let result = sv.handle_events(&page_up, &ctx);
        assert!(result.is_ignored(), "None mode must pass all keys through");
        assert!(
            sv.content.borrow().received_scroll,
            "key must reach child in None mode"
        );
    }

    #[test]
    fn sticky_bottom_snaps_when_at_bottom() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_sticky_bottom(true);

        let handle = sv.scroll_handle();

        // Simulate viewport dimensions (normally set by the render loop)
        {
            let mut st = sv.scroll_state.borrow_mut();
            st.width = 80;
            st.height = 10;
        }

        // Set initial content: 100 lines, viewport shows 10
        handle.set_content_size(80, 100);
        // Scroll to the bottom (offset 90 = 100 - 10)
        handle.scroll_vertical_to(usize::MAX);
        assert_eq!(handle.info().offset_y, 90, "should be at bottom");

        // Content grows to 110 lines — sticky_bottom should snap to new bottom
        handle.set_content_size(80, 110);
        assert_eq!(
            handle.info().offset_y,
            100,
            "should snap to new bottom (110 - 10 = 100)"
        );
    }

    #[test]
    fn sticky_bottom_stays_when_scrolled_up() {
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_sticky_bottom(true);

        let handle = sv.scroll_handle();

        // Simulate viewport dimensions
        {
            let mut st = sv.scroll_state.borrow_mut();
            st.width = 80;
            st.height = 10;
        }

        // Set initial content: 100 lines, viewport shows 10
        handle.set_content_size(80, 100);
        // Scroll to offset 50 (middle)
        handle.scroll_vertical_to(50);
        assert_eq!(handle.info().offset_y, 50, "should be at offset 50");

        // Content grows to 110 lines — sticky_bottom should NOT move us
        handle.set_content_size(80, 110);
        assert_eq!(
            handle.info().offset_y,
            50,
            "should stay at offset 50 when not at bottom"
        );
    }

    #[test]
    fn sticky_bottom_disabled_no_snap() {
        let sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        // sticky_bottom defaults to false
        let handle = sv.scroll_handle();

        // Simulate viewport dimensions
        {
            let mut st = sv.scroll_state.borrow_mut();
            st.width = 80;
            st.height = 10;
        }

        // Set initial content: 100 lines, viewport shows 10
        handle.set_content_size(80, 100);
        // Scroll to the bottom
        handle.scroll_vertical_to(usize::MAX);
        assert_eq!(handle.info().offset_y, 90, "should be at bottom");

        // Content grows — with sticky_bottom disabled, offset should NOT change
        handle.set_content_size(80, 110);
        assert_eq!(
            handle.info().offset_y,
            90,
            "should stay at old bottom when sticky_bottom is false"
        );
    }

    #[test]
    fn delegates_alternate_screen_transition_to_child() {
        let child = term_wm_core::window::test_component::ActionRecorder::default();
        let mut sv = ScrollViewComponent::new(child);
        // ActionRecorder returns None by default
        let result = Component::<TermWmAction>::take_alternate_screen_transition(&mut sv);
        assert_eq!(result, None);
    }

    #[test]
    fn delegates_alternate_screen_transition_returns_none() {
        let child = term_wm_core::window::test_component::ActionRecorder::default();
        let mut sv = ScrollViewComponent::new(child);
        let r1 = Component::<TermWmAction>::take_alternate_screen_transition(&mut sv);
        assert_eq!(r1, None);
        let r2 = Component::<TermWmAction>::take_alternate_screen_transition(&mut sv);
        assert_eq!(r2, None);
    }

    #[test]
    fn scrollbar_persistent_state_tracks_overflow() {
        let sv = ScrollViewComponent::new(
            term_wm_core::window::test_component::ActionRecorder::default(),
        );
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };

        assert!(!sv.scroll_state.borrow().last_needs_vertical);

        let inner = sv.compute_layout(area, false, false);
        assert_eq!(inner.width, 80);

        let inner = sv.compute_layout(area, true, false);
        assert_eq!(inner.width, 79);
    }

    struct WidthRecorder {
        last_width: u16,
    }
    impl Component<TermWmAction> for WidthRecorder {
        fn render(
            &mut self,
            _backend: &mut dyn term_wm_render::RenderBackend,
            area: LayoutRect,
            _ctx: &ComponentContext,
            _registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
        ) {
            self.last_width = area.width;
        }
        fn handle_events(
            &mut self,
            _event: &Event,
            _ctx: &ComponentContext,
        ) -> EventResult<TermWmAction> {
            EventResult::Ignored
        }
    }

    #[test]
    fn reserve_scrollbar_space_false_keeps_child_full_width() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = term_wm_core::components::ComponentContext::new(true);
        for reserve in [true, false] {
            let mut sv = ScrollViewComponent::new(WidthRecorder { last_width: 0 });
            sv.set_reserve_scrollbar_space(reserve);
            sv.scroll_state.borrow_mut().content_width = 80;
            sv.scroll_state.borrow_mut().content_height = 100;
            let inner = sv.compute_layout(area, true, false);
            assert_eq!(
                inner.width,
                if reserve { 79 } else { 80 },
                "reserve={reserve}"
            );
            let rect = crate::helpers::layout_rect_to_clipped_rect(area);
            let buffer = ratatui::buffer::Buffer::empty(rect);
            let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
            let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
            sv.render(&mut backend, area, &ctx, &mut registry);
            assert_eq!(
                sv.content.borrow().last_width,
                inner.width,
                "child rendered width reserve={reserve}"
            );
        }
    }

    struct WideGlyphWriter;
    impl Component<TermWmAction> for WideGlyphWriter {
        fn render(
            &mut self,
            backend: &mut dyn term_wm_render::RenderBackend,
            area: LayoutRect,
            _ctx: &ComponentContext,
            _registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
        ) {
            let backend = crate::helpers::downcast_ratatui(backend);
            // Width-2 glyph whose continuation cell is the last column.
            backend.buffer.set_string(
                area.x
                    .saturating_add(i32::from(area.width.saturating_sub(2))) as u16,
                area.y.saturating_add(2) as u16,
                "漢",
                ratatui::style::Style::default(),
            );
        }
        fn handle_events(
            &mut self,
            _event: &Event,
            _ctx: &ComponentContext,
        ) -> EventResult<TermWmAction> {
            EventResult::Ignored
        }
    }

    struct WideAt {
        column: u16,
        row: u16,
        bg: ratatui::style::Color,
    }
    impl Component<TermWmAction> for WideAt {
        fn render(
            &mut self,
            backend: &mut dyn term_wm_render::RenderBackend,
            _area: LayoutRect,
            _ctx: &ComponentContext,
            _registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
        ) {
            let backend = crate::helpers::downcast_ratatui(backend);
            // Mirror TerminalComponent: per-cell symbol+style, with the
            // continuation cell styled alike and marked Skip.
            let style = ratatui::style::Style::default().bg(self.bg);
            if let Some(lead) = backend.buffer.cell_mut((self.column, self.row)) {
                lead.set_symbol("漢").set_style(style);
            }
            if let Some(cont) = backend.buffer.cell_mut((self.column + 1, self.row)) {
                cont.set_symbol(" ").set_style(style);
                cont.set_diff_option(ratatui::buffer::CellDiffOption::Skip);
            }
        }
        fn handle_events(
            &mut self,
            _event: &Event,
            _ctx: &ComponentContext,
        ) -> EventResult<TermWmAction> {
            EventResult::Ignored
        }
    }

    #[test]
    fn overlay_horizontal_bar_preserves_wide_glyph_on_row_above() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = ComponentContext::new(true);
        let mut sv = ScrollViewComponent::new(WideAt {
            column: 10,
            row: 8,
            bg: ratatui::style::Color::Reset,
        });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_width = 200;
        sv.scroll_state.borrow_mut().content_height = 10;
        let rect = crate::helpers::layout_rect_to_clipped_rect(area);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);
        assert_eq!(
            backend.buffer.cell((10, 8)).expect("glyph cell").symbol(),
            "漢",
            "row above the horizontal bar must not be scrubbed"
        );
    }

    #[test]
    fn overlay_corner_continuation_loses_skip_keeps_bg() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = ComponentContext::new(true);
        let mut sv = ScrollViewComponent::new(WideAt {
            column: 78,
            row: 9,
            bg: ratatui::style::Color::Red,
        });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_width = 200;
        sv.scroll_state.borrow_mut().content_height = 100;
        let rect = crate::helpers::layout_rect_to_clipped_rect(area);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);

        let corner = backend.buffer.cell((79, 9)).expect("corner cell");
        assert_eq!(corner.symbol(), " ");
        assert_eq!(
            corner.diff_option,
            ratatui::buffer::CellDiffOption::None,
            "orphaned continuation must lose its Skip flag"
        );
        assert_eq!(
            corner.bg,
            ratatui::style::Color::Red,
            "corner keeps the wide glyph's background"
        );
        let bar = backend.buffer.cell((78, 9)).expect("bar cell");
        assert!(
            ["═", "▄", "◄", "►"].contains(&bar.symbol()),
            "bar paints over the lead cell, got {:?}",
            bar.symbol()
        );
    }

    #[test]
    fn off_screen_left_paints_no_phantom_scrollbar() {
        let area = LayoutRect {
            x: -85,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = ComponentContext::new(true);
        let mut sv = ScrollViewComponent::new(WidthRecorder { last_width: 0 });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_height = 100;
        let rect = Rect::new(0, 0, 80, 24);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);
        for y in 0..24 {
            assert_eq!(
                backend.buffer.cell((0, y)).expect("column 0 cell").symbol(),
                " ",
                "row {y}: fully off-screen area must not paint at column 0"
            );
        }
    }

    #[test]
    fn partially_off_screen_top_clips_vertical_bar() {
        let area = LayoutRect {
            x: 0,
            y: -4,
            width: 80,
            height: 10,
        };
        let ctx = ComponentContext::new(true);
        let mut sv = ScrollViewComponent::new(WidthRecorder { last_width: 0 });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_height = 100;
        let rect = Rect::new(0, 0, 80, 24);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);
        let glyphs = ["║", "█", "▲", "▼"];
        assert!(
            (0..6).any(|y| {
                let s = backend.buffer.cell((79, y)).expect("bar cell").symbol();
                glyphs.contains(&s)
            }),
            "visible slice of the bar is painted"
        );
        for y in 6..24 {
            assert!(
                !glyphs.contains(&backend.buffer.cell((79, y)).expect("cell").symbol()),
                "row {y}: bar must stop at the window's visible bottom edge"
            );
        }
    }

    #[test]
    fn overlay_scrollbar_scrubs_wide_glyph_lead() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = term_wm_core::components::ComponentContext::new(true);
        let mut sv = ScrollViewComponent::new(WideGlyphWriter);
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_width = 80;
        sv.scroll_state.borrow_mut().content_height = 100;
        let rect = crate::helpers::layout_rect_to_clipped_rect(area);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);

        let lead = backend.buffer.cell((78, 2)).expect("lead cell");
        assert_eq!(lead.symbol(), " ", "wide lead must be scrubbed to a space");
        let bar = backend.buffer.cell((79, 2)).expect("scrollbar cell");
        assert_ne!(bar.symbol(), "漢", "scrollbar cell keeps its own glyph");
        assert!(
            ["║", "█", "▲", "▼"].contains(&bar.symbol()),
            "expected scrollbar glyph, got {:?}",
            bar.symbol()
        );

        let mut out: Vec<u8> = Vec::new();
        term_wm_render::render_frame(
            &mut out,
            &term_wm_render::BufferGrid(&backend.buffer),
            10,
            80,
            false,
            &mut term_wm_render::FrameCache::new(),
            term_wm_render::WrapPolicy::Lazy,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(
            !text.contains("漢"),
            "serializer must not emit the wide glyph"
        );
        assert!(
            text.contains('║') || text.contains('█'),
            "serializer must emit the scrollbar glyph"
        );
    }

    #[test]
    fn overlay_both_bars_leave_corner_unclaimed() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = term_wm_core::components::ComponentContext::new(true);
        let mut sv = ScrollViewComponent::new(WidthRecorder { last_width: 0 });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_width = 200;
        sv.scroll_state.borrow_mut().content_height = 100;
        let rect = crate::helpers::layout_rect_to_clipped_rect(area);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);

        let corner = backend.buffer.cell((79, 9)).expect("corner cell");
        assert_eq!(corner.symbol(), " ", "corner stays child content");
        let vbar = backend.buffer.cell((79, 8)).expect("vertical bar cell");
        assert!(
            ["║", "█", "▲", "▼"].contains(&vbar.symbol()),
            "vertical bar present above corner, got {:?}",
            vbar.symbol()
        );
        let hbar = backend.buffer.cell((78, 9)).expect("horizontal bar cell");
        assert!(
            ["═", "▄", "◄", "►"].contains(&hbar.symbol()),
            "horizontal bar present left of corner, got {:?}",
            hbar.symbol()
        );
    }

    #[test]
    fn overlay_scrollbar_click_drags_and_fits_content_forwards() {
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = ComponentContext::new(true).with_screen_area(area);
        let press = |column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Press(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        // Overflow: last-column press drives the scrollbar drag.
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_width = 80;
        sv.scroll_state.borrow_mut().content_height = 100;
        sv.scroll_state.borrow_mut().last_needs_vertical = true;
        let res = sv.handle_events(&press(79, 5), &ctx);
        assert!(!res.is_ignored(), "overlay press must be consumed");
        let drag = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 79,
            row: 9,
            modifiers: KeyModifiers::NONE,
        });
        let res = sv.handle_events(&drag, &ctx);
        assert!(!res.is_ignored(), "overlay drag must be consumed");
        assert!(
            sv.scroll_state.borrow().offset_y > 0,
            "drag to bottom cell moves the offset"
        );

        // Content fits: the same press forwards to the child.
        let mut sv = ScrollViewComponent::new(EventRecorder {
            received_scroll: false,
        });
        sv.set_reserve_scrollbar_space(false);
        sv.scroll_state.borrow_mut().content_width = 80;
        sv.scroll_state.borrow_mut().content_height = 10;
        let res = sv.handle_events(&press(79, 5), &ctx);
        assert!(res.is_ignored(), "fitting content forwards the press");
        assert_eq!(sv.scroll_state.borrow().pending_offset_y, None);
    }

    struct HitboxRecorder {
        last_width: u16,
    }
    impl Component<TermWmAction> for HitboxRecorder {
        fn render(
            &mut self,
            _backend: &mut dyn term_wm_render::RenderBackend,
            area: LayoutRect,
            _ctx: &ComponentContext,
            registry: &mut term_wm_core::hitbox_registry::HitboxRegistry,
        ) {
            self.last_width = area.width;
            registry.register(
                term_wm_core::hitbox_registry::HitboxId::new(),
                term_wm_core::hitbox_registry::ComponentOwner::Test,
                LayoutRect {
                    x: area.x,
                    y: area.y,
                    width: area.width,
                    height: 1,
                },
            );
        }
        fn handle_events(
            &mut self,
            _event: &Event,
            _ctx: &ComponentContext,
        ) -> EventResult<TermWmAction> {
            EventResult::Ignored
        }
    }

    #[test]
    fn retry_pass_rolls_back_stale_hitboxes() {
        use term_wm_layout_engine::{CoordSpace, MousePosition};
        let pos = |column: i16| MousePosition {
            column,
            row: 0,
            space: CoordSpace::Screen,
        };
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = ComponentContext::new(true).with_screen_area(area);
        let mut sv = ScrollViewComponent::new(HitboxRecorder { last_width: 0 });
        // Reserved (default): pass 0 renders at width 80, overflow
        // flips needs_vertical, pass 1 re-renders at width 79.
        sv.scroll_state.borrow_mut().content_width = 80;
        sv.scroll_state.borrow_mut().content_height = 100;
        let rect = crate::helpers::layout_rect_to_clipped_rect(area);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);

        assert_eq!(sv.content.borrow().last_width, 79);
        assert_eq!(registry.len(), 1, "pass-0 hitbox must be rolled back");
        assert!(
            registry.hit_test(pos(78)).is_some(),
            "final pass hitbox covers its last column"
        );
        assert!(
            registry.hit_test(pos(79)).is_none(),
            "discarded pass-0 hitbox must not survive at column 79"
        );
    }

    #[test]
    fn zero_area_render_paints_nothing() {
        let ctx = ComponentContext::new(true);
        for area in [
            LayoutRect {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            },
            LayoutRect {
                x: 0,
                y: 0,
                width: 80,
                height: 0,
            },
        ] {
            let mut sv = ScrollViewComponent::new(WidthRecorder { last_width: 0 });
            sv.set_reserve_scrollbar_space(false);
            sv.scroll_state.borrow_mut().content_width = 200;
            sv.scroll_state.borrow_mut().content_height = 100;
            let rect = crate::helpers::layout_rect_to_clipped_rect(area);
            let buffer = ratatui::buffer::Buffer::empty(rect);
            let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
            let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
            sv.render(&mut backend, area, &ctx, &mut registry);
            assert_eq!(sv.content.borrow().last_width, 0);
            assert_eq!(registry.len(), 0);
        }
    }

    #[test]
    fn scrollbar_off_transition_when_content_fits() {
        let mut sv = ScrollViewComponent::new(
            term_wm_core::window::test_component::ActionRecorder::default(),
        );
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 80,
            height: 10,
        };
        let ctx = term_wm_core::components::ComponentContext::new(true);

        sv.scroll_state.borrow_mut().last_needs_vertical = true;
        sv.scroll_state.borrow_mut().content_width = 80;
        sv.scroll_state.borrow_mut().content_height = 9;

        let rect = crate::helpers::layout_rect_to_clipped_rect(area);
        let buffer = ratatui::buffer::Buffer::empty(rect);
        let mut backend = term_wm_console::RatatuiBackend::new_simple(buffer, rect);
        let mut registry = term_wm_core::hitbox_registry::HitboxRegistry::new();
        sv.render(&mut backend, area, &ctx, &mut registry);

        assert!(
            !sv.scroll_state.borrow().last_needs_vertical,
            "ScrollViewComponent::render() must flip scrollbar OFF when content fits at W-1"
        );
    }
}
