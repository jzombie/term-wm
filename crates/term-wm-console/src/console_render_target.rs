use std::io::{self, Stdout, Write};

use crossterm::terminal;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::RatatuiBackend;
use crate::RenderBackend;
use term_wm_core::io::RenderTarget;

#[cfg(test)]
use std::sync::{Arc, Mutex};

use term_wm_crossterm_adapter::{TerminalSession, TerminalSessionOptions};
use term_wm_render::{BufferGrid, FrameCache, WrapPolicy};

/// Terminal render target writing frames to a real terminal.
///
/// Generic over the writer `W` (defaults to `Stdout`) so tests can inject
/// a `CaptureWriter` and verify the ANSI sequences produced by `enter()`
/// and `exit()`.
///
/// Composition happens in an owned ratatui [`Buffer`]; serialization goes
/// through the shared emitter in `term-wm-render`, so last-column
/// handling matches the headless path byte for byte. `draw()` writes
/// nothing before the emitter runs: when a frame is unchanged the
/// emitter writes zero bytes and returns without flushing, and `draw()`
/// leaves the writer untouched, so idle frames strand no bytes.
///
/// # Raw mode
///
/// The shared [`TerminalSession`] this target delegates lifecycle to
/// manages whether `enter()` / `exit()` call
/// `crossterm::terminal::enable_raw_mode` / `disable_raw_mode` (see
/// `TerminalSessionOptions::manage_raw_mode`). Production defaults manage
/// raw mode and bracketed paste; mouse-capture enable is owned by the
/// event source, while mouse disable on exit is managed here. Tests use
/// `new_capturing()` (raw mode unmanaged, hooks injectable on the
/// session) so the ANSI byte stream can be verified without the test
/// runner's OS state being mutated.
pub struct ConsoleRenderTarget<W: Write = Stdout> {
    session: TerminalSession<W>,
    buffer: Buffer,
    /// Fixed viewport for tests (`Some(80x24)` from `new_capturing`);
    /// `None` resolves the live terminal size on every `draw()`.
    fixed_area: Option<Rect>,
    frame_cache: FrameCache,
    /// Physical width from the last `draw()`, reused by idle settle
    /// repair so the repaint matches the composed buffer without a
    /// fresh size query.
    last_physical_cols: u16,
    pub wrap_policy: WrapPolicy,
}

impl ConsoleRenderTarget<Stdout> {
    /// Create a new render target writing to real stdout.
    pub fn new() -> io::Result<Self> {
        Self::with_writer(io::stdout())
    }
}

/// Staging buffer commits to flushed bytes only on `Write::flush()`,
/// mirroring line-buffered Stdout.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[derive(Clone, Default)]
pub struct CaptureWriter {
    staging: Arc<Mutex<Vec<u8>>>,
    flushed: Arc<Mutex<Vec<u8>>>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl CaptureWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes committed by `flush()` so far.
    pub fn bytes(&self) -> Vec<u8> {
        self.flushed.lock().unwrap().clone()
    }

    /// Bytes written but not yet flushed.
    pub fn pending_bytes(&self) -> Vec<u8> {
        self.staging.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.staging.lock().unwrap().clear();
        self.flushed.lock().unwrap().clear();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.staging.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut staging = self.staging.lock().unwrap();
        self.flushed.lock().unwrap().append(&mut staging);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl ConsoleRenderTarget<CaptureWriter> {
    /// Create a test render target backed by a `CaptureWriter`.
    ///
    /// Disables raw mode management so tests can verify the ANSI byte
    /// stream without mutating the test runner's OS terminal state.
    ///
    /// Uses a fixed viewport (80×24) instead of querying the real terminal
    /// size so the constructor works in CI where no terminal is attached.
    pub fn new_capturing() -> (Self, CaptureWriter) {
        let writer = CaptureWriter::new();
        let area = Rect::new(0, 0, 80, 24);
        let rt = Self {
            session: TerminalSession::new(
                writer.clone(),
                TerminalSessionOptions {
                    manage_raw_mode: false,
                    enable_mouse_capture: false,
                    disable_mouse_capture_on_exit: false,
                    enable_bracketed_paste: true,
                },
            ),
            buffer: Buffer::empty(area),
            fixed_area: Some(area),
            wrap_policy: WrapPolicy::production(),
            frame_cache: FrameCache::new(),
            last_physical_cols: area.width,
        };
        (rt, writer)
    }
}

impl<W: Write> ConsoleRenderTarget<W> {
    /// Create a render target with an arbitrary writer backend.
    pub fn with_writer(writer: W) -> io::Result<Self> {
        Ok(Self {
            session: TerminalSession::new(
                writer,
                TerminalSessionOptions {
                    manage_raw_mode: true,
                    enable_mouse_capture: false,
                    disable_mouse_capture_on_exit: true,
                    enable_bracketed_paste: true,
                },
            ),
            buffer: Buffer::empty(Rect::default()),
            fixed_area: None,
            wrap_policy: WrapPolicy::production(),
            frame_cache: FrameCache::new(),
            last_physical_cols: 0,
        })
    }

    /// Physical terminal size: the fixed test area, or the live
    /// terminal query.
    fn physical_size(&self) -> io::Result<(u16, u16)> {
        match self.fixed_area {
            Some(area) => Ok((area.width, area.height)),
            None => terminal::size(),
        }
    }

    /// Layout area at the policy's usable width. A 1-column terminal
    /// still lays out 1 column; the serializer blanks it.
    fn usable_area(&self, physical: (u16, u16)) -> Rect {
        let (width, height) = physical;
        let usable = self.wrap_policy.usable_cols(width);
        let width = if width > 0 { usable.max(1) } else { 0 };
        Rect::new(0, 0, width, height)
    }

    /// Settle repair at an explicit instant (tests drive a fixed clock
    /// instead of sleeping). Re-emits the last composed buffer without
    /// re-running layout when the quiet gate arms.
    fn settle_idle_at(&mut self, now: std::time::Instant) -> io::Result<bool> {
        if !self.frame_cache.prepare_idle_settle(self.wrap_policy, now) {
            return Ok(false);
        }
        let area = self.buffer.area;
        // The serializer receives the physical width cached by the last
        // draw (not the usable buffer width, and no fresh size query)
        // so it erases the dead final column instead of shrinking the
        // painted width a second time.
        let physical_cols = self.last_physical_cols;
        let painted = term_wm_render::render_frame(
            self.session.writer_mut(),
            &BufferGrid(&self.buffer),
            area.height,
            physical_cols,
            false,
            &mut self.frame_cache,
            self.wrap_policy,
        )?;
        Ok(painted)
    }
}

impl<W: Write> RenderTarget for ConsoleRenderTarget<W> {
    fn enter(&mut self) -> io::Result<()> {
        self.session.enter()?;
        self.frame_cache.reset();
        Ok(())
    }

    fn exit(&mut self) -> io::Result<()> {
        self.session.exit()
    }

    fn draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut dyn RenderBackend),
    {
        let physical = self.physical_size()?;
        self.last_physical_cols = physical.0;
        let area = self.usable_area(physical);
        let resized = self.buffer.area != area;
        if resized {
            self.buffer.resize(area);
        }
        self.buffer.reset();
        // Zero-allocation sentinel: the placeholder is dropped three
        // lines later when the composed buffer moves back, so it must
        // not allocate a full-frame Vec<Cell>. If `f` panics, `self.buffer`
        // keeps the 0x0 sentinel and the next draw() sees `resized`.
        let buffer = std::mem::replace(&mut self.buffer, Buffer::empty(Rect::default()));
        let mut backend = RatatuiBackend::new_simple(buffer, area);
        f(&mut backend);
        self.buffer = backend.buffer;
        // A resize passes `clear_display` so the emitter's clear lands
        // inside the synchronized-output frame, not as a bare sequence.
        // Physical width goes to the serializer so the dead final
        // column is erased; the buffer itself is usable-width.
        term_wm_render::render_frame(
            self.session.writer_mut(),
            &BufferGrid(&self.buffer),
            area.height,
            physical.0,
            resized,
            &mut self.frame_cache,
            self.wrap_policy,
        )?;
        Ok(())
    }

    fn repair(&mut self) -> io::Result<()> {
        self.session.repair()?;
        self.frame_cache.reset();
        Ok(())
    }

    fn settle_idle(&mut self) -> io::Result<bool> {
        self.settle_idle_at(std::time::Instant::now())
    }

    fn time_until_settle(&self) -> Option<std::time::Duration> {
        self.frame_cache
            .time_until_settle(self.wrap_policy, std::time::Instant::now())
    }
}

impl<W: Write> Drop for ConsoleRenderTarget<W> {
    fn drop(&mut self) {
        let _ = self.exit();
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static FAIL_ENABLE_CALLS: Cell<usize> = const { Cell::new(0) };
        static OK_ENABLE_CALLS: Cell<usize> = const { Cell::new(0) };
        static OK_DISABLE_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    macro_rules! bump {
        ($counter:ident) => {
            $counter.with(|c| c.set(c.get() + 1))
        };
    }

    macro_rules! calls {
        ($counter:ident) => {
            $counter.with(|c| c.get())
        };
    }

    macro_rules! reset {
        ($counter:ident) => {
            $counter.with(|c| c.set(0))
        };
    }

    fn failing_enable_raw() -> io::Result<()> {
        bump!(FAIL_ENABLE_CALLS);
        Err(io::Error::other("injected raw-mode failure"))
    }

    fn counting_enable_raw() -> io::Result<()> {
        bump!(OK_ENABLE_CALLS);
        Ok(())
    }

    fn counting_disable_raw() -> io::Result<()> {
        bump!(OK_DISABLE_CALLS);
        Ok(())
    }

    /// Writer that records every attempted write and fails on the cursor-hide
    /// sequence, to force a mid-`enter()` write failure.
    struct FailOnHideWriter {
        attempted: Arc<Mutex<Vec<u8>>>,
    }

    impl FailOnHideWriter {
        fn new() -> (Self, Arc<Mutex<Vec<u8>>>) {
            let attempted = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    attempted: attempted.clone(),
                },
                attempted,
            )
        }
    }

    impl Write for FailOnHideWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.attempted.lock().unwrap().extend_from_slice(buf);
            if buf.windows(b"\x1b[?25l".len()).any(|w| w == b"\x1b[?25l") {
                return Err(io::Error::other("injected hide failure"));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Tests that `enter()` writes `\x1b[?2004h` (bracketed paste enable).
    /// Under `cargo test` stdin is a pipe, so `is_terminal()` returns false
    /// and the raw-mode OS call is skipped — only the ANSI output matters.
    #[test]
    fn enter_writes_bracketed_paste_enable() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        let bytes = writer.bytes();
        assert!(
            bytes
                .windows(b"\x1b[?2004h".len())
                .any(|w| w == b"\x1b[?2004h"),
            "enter() must write bracketed paste enable \\x1b[?2004h. \
             Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// Tests that `exit()` writes `\x1b[?2004l` (bracketed paste disable).
    /// Must call `enter()` first so the `entered` guard allows `exit()` to
    /// run its full body.
    #[test]
    fn exit_writes_bracketed_paste_disable() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        // Must call real enter() so crossterm saves initial terminal state
        rt.enter().expect("enter must succeed");
        // Clear the capture buffer so we only assert on exit's output
        writer.clear();
        rt.exit().expect("exit must succeed");
        let bytes = writer.bytes();
        assert!(
            bytes
                .windows(b"\x1b[?2004l".len())
                .any(|w| w == b"\x1b[?2004l"),
            "exit() must write bracketed paste disable \\x1b[?2004l. \
             Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// Tests that `exit()` writes `\x1b[2J` (clear screen) immediately before
    /// `\x1b[?1049l` (leave alternate screen), so the term-wm UI is erased
    /// before the terminal restores the primary screen.
    #[test]
    fn exit_writes_clear_screen_before_leave_alternate_screen() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        // Must call real enter() so crossterm saves initial terminal state
        rt.enter().expect("enter must succeed");
        // Clear the capture buffer so we only assert on exit's output
        writer.clear();
        rt.exit().expect("exit must succeed");
        let bytes = writer.bytes();
        let clear_pos = bytes
            .windows(b"\x1b[2J".len())
            .position(|w| w == b"\x1b[2J")
            .expect("exit() must write clear screen \\x1b[2J");
        let leave_pos = bytes
            .windows(b"\x1b[?1049l".len())
            .position(|w| w == b"\x1b[?1049l")
            .expect("exit() must write leave alternate screen \\x1b[?1049l");
        assert!(
            clear_pos < leave_pos,
            "clear screen must be emitted before LeaveAlternateScreen. \
             Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// Tests that the full `enter()` → `exit()` lifecycle writes both
    /// the enable and disable sequences.
    #[test]
    fn enter_and_exit_roundtrip_contains_both_sequences() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter");
        rt.exit().expect("exit");
        let bytes = writer.bytes();
        assert!(
            bytes
                .windows(b"\x1b[?2004h".len())
                .any(|w| w == b"\x1b[?2004h"),
            "enter/exit roundtrip must contain enable \\x1b[?2004h"
        );
        assert!(
            bytes
                .windows(b"\x1b[?2004l".len())
                .any(|w| w == b"\x1b[?2004l"),
            "enter/exit roundtrip must contain disable \\x1b[?2004l"
        );
    }

    #[test]
    fn enter_writes_decawm_off() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        let bytes = writer.bytes();
        let enter_pos = bytes
            .windows(b"\x1b[?1049h".len())
            .position(|w| w == b"\x1b[?1049h")
            .expect("enter() must write \\x1b[?1049h");
        let decawm_pos = bytes
            .windows(b"\x1b[?7l".len())
            .position(|w| w == b"\x1b[?7l")
            .expect("enter() must write \\x1b[?7l to disable autowrap");
        assert!(
            decawm_pos > enter_pos,
            "autowrap must be disabled after entering the alternate screen. \
             Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            writer.pending_bytes().is_empty(),
            "enter() must flush DECAWM_OFF, not leave it buffered: {:?}",
            String::from_utf8_lossy(&writer.pending_bytes())
        );
    }

    #[test]
    fn exit_writes_decawm_on_after_leave_alternate_screen() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        rt.draw(|_| {}).expect("draw must succeed");
        writer.clear();
        rt.exit().expect("exit must succeed");
        let bytes = writer.bytes();
        let leave_pos = bytes
            .windows(b"\x1b[?1049l".len())
            .position(|w| w == b"\x1b[?1049l")
            .expect("exit() must write \\x1b[?1049l");
        let decawm_pos = bytes
            .windows(b"\x1b[?7h".len())
            .position(|w| w == b"\x1b[?7h")
            .expect("exit() must write \\x1b[?7h to re-enable autowrap");
        assert!(
            decawm_pos > leave_pos,
            "autowrap must be re-enabled after leaving the alternate screen. \
             Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            writer.pending_bytes().is_empty(),
            "exit() must flush DECAWM_ON, not rely on a later flush: {:?}",
            String::from_utf8_lossy(&writer.pending_bytes())
        );
        // Dropping the target must not re-emit teardown: Drop calls
        // exit(), which early-returns because `entered` is already false.
        writer.clear();
        drop(rt);
        assert!(
            writer.bytes().is_empty() && writer.pending_bytes().is_empty(),
            "drop after exit() must write nothing: flushed {:?}, pending {:?}",
            String::from_utf8_lossy(&writer.bytes()),
            String::from_utf8_lossy(&writer.pending_bytes())
        );
    }

    #[test]
    fn draw_does_not_toggle_decawm() {
        // DECAWM is owned by the vt100 parser and the enter/exit
        // lifecycle (enter writes ?7l once); per-frame painting must
        // not toggle it.
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        writer.clear();
        rt.draw(|_| {}).expect("draw must succeed");
        let bytes = writer.bytes();
        assert!(
            !bytes.windows(b"\x1b[?7".len()).any(|w| w == b"\x1b[?7"),
            "draw() must not toggle DECAWM (lifecycle owns it). \
             Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            writer.pending_bytes().is_empty(),
            "draw() must leave no unflushed bytes buffered: {:?}",
            String::from_utf8_lossy(&writer.pending_bytes())
        );
    }

    #[test]
    fn idle_draw_writes_and_flushes_nothing() {
        // Regression: an unchanged frame must not strand pre-frame
        // escape bytes in the writer. The second draw paints the same
        // blank buffer, the emitter returns Ok(false) without writing
        // or flushing, and draw() must leave the writer untouched.
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        rt.draw(|_| {}).expect("first draw must succeed");
        writer.clear();
        rt.draw(|_| {}).expect("idle draw must succeed");
        assert!(
            writer.bytes().is_empty(),
            "idle draw() must commit no bytes: {:?}",
            String::from_utf8_lossy(&writer.bytes())
        );
        assert!(
            writer.pending_bytes().is_empty(),
            "idle draw() must strand no unflushed bytes: {:?}",
            String::from_utf8_lossy(&writer.pending_bytes())
        );
    }

    #[test]
    fn settle_idle_repaints_once_after_quiet_without_draw() {
        // Settle repair runs from the idle tick, not from draw(): after
        // the quiet window elapses with no draw() call, settle_idle()
        // repaints the last composed buffer exactly once.
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.wrap_policy = WrapPolicy::EagerMargin;
        rt.enter().expect("enter must succeed");
        rt.draw(|backend| {
            let backend = backend
                .as_any_mut()
                .downcast_mut::<RatatuiBackend>()
                .expect("ratatui backend");
            backend
                .buffer_mut()
                .set_string(0, 0, "X", ratatui::style::Style::default());
        })
        .expect("draw must succeed");
        writer.clear();
        // Fixed future instant: the quiet window is elapsed by
        // construction, with no wall-clock sleep.
        let later = std::time::Instant::now() + std::time::Duration::from_millis(500);
        assert!(
            rt.settle_idle_at(later).expect("settle_idle must succeed"),
            "settle repair must repaint after the quiet window"
        );
        assert!(
            !writer.bytes().is_empty(),
            "settle repair must emit a repaint: {:?}",
            String::from_utf8_lossy(&writer.bytes())
        );
        writer.clear();
        assert!(
            !rt.settle_idle_at(later)
                .expect("second settle_idle must succeed"),
            "second settle_idle must be a no-op"
        );
        assert!(
            writer.bytes().is_empty(),
            "second settle_idle must emit nothing: {:?}",
            String::from_utf8_lossy(&writer.bytes())
        );
    }

    #[test]
    fn enter_raw_mode_failure_emits_no_sequences() {
        reset!(FAIL_ENABLE_CALLS);
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.session.options.manage_raw_mode = true;
        rt.session.enable_raw_mode = failing_enable_raw;
        rt.session.disable_raw_mode = counting_disable_raw;
        rt.session.disable_mouse_capture = |_| Ok(());
        assert!(rt.enter().is_err(), "enter() must fail when raw mode fails");
        assert_eq!(calls!(FAIL_ENABLE_CALLS), 1);
        assert!(
            !rt.session.is_entered(),
            "failed raw-mode acquisition must not mark the target entered"
        );
        assert!(
            writer.bytes().is_empty() && writer.pending_bytes().is_empty(),
            "enter() must emit no sequences when raw mode acquisition fails"
        );
    }

    #[test]
    fn enter_write_failure_rolls_back() {
        reset!(OK_ENABLE_CALLS);
        reset!(OK_DISABLE_CALLS);
        let (writer, attempted) = FailOnHideWriter::new();
        let area = Rect::new(0, 0, 80, 24);
        let mut session = TerminalSession::new(
            writer,
            TerminalSessionOptions {
                manage_raw_mode: true,
                enable_mouse_capture: false,
                disable_mouse_capture_on_exit: true,
                enable_bracketed_paste: true,
            },
        );
        session.enable_raw_mode = counting_enable_raw;
        session.disable_raw_mode = counting_disable_raw;
        session.disable_mouse_capture = |_| Ok(());
        let mut rt = ConsoleRenderTarget {
            session,
            buffer: Buffer::empty(area),
            fixed_area: Some(area),
            wrap_policy: WrapPolicy::production(),
            frame_cache: FrameCache::new(),
            last_physical_cols: area.width,
        };
        assert!(rt.enter().is_err(), "enter() must fail when a write fails");
        assert!(
            !rt.session.is_entered(),
            "rollback must clear the entered flag"
        );
        assert_eq!(calls!(OK_ENABLE_CALLS), 1);
        assert_eq!(
            calls!(OK_DISABLE_CALLS),
            1,
            "rollback must restore raw mode"
        );
        let attempted = attempted.lock().unwrap();
        let leave_pos = attempted
            .windows(b"\x1b[?1049l".len())
            .position(|w| w == b"\x1b[?1049l")
            .expect("rollback must attempt to leave the alternate screen");
        let decawm_pos = attempted
            .windows(b"\x1b[?7h".len())
            .position(|w| w == b"\x1b[?7h")
            .expect("rollback must emit DECAWM_ON");
        assert!(
            attempted
                .windows(b"\x1b[?7l".len())
                .any(|w| w == b"\x1b[?7l"),
            "the failed enter() must have written DECAWM_OFF first"
        );
        assert!(
            decawm_pos > leave_pos,
            "rollback must re-enable autowrap after leaving the alternate screen"
        );
    }

    #[test]
    fn repair_writes_and_flushes_decawm_off() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        writer.clear();
        rt.repair().expect("repair must succeed");
        let bytes = writer.bytes();
        assert!(
            bytes.windows(b"\x1b[?7l".len()).any(|w| w == b"\x1b[?7l"),
            "repair() must emit \\x1b[?7l. Captured bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            writer.pending_bytes().is_empty(),
            "repair() must flush DECAWM_OFF: {:?}",
            String::from_utf8_lossy(&writer.pending_bytes())
        );
    }

    #[test]
    fn draw_eager_margin_leaves_final_column_blank() {
        // Headed path under the eager-margin policy: row 0 fills the
        // final column in the buffer, but the final column glyph (X)
        // must never print, so row 0 cannot leave pending wrap behind
        // for row 1. Segments emit bottom-to-top, so row 1 first.
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.wrap_policy = WrapPolicy::EagerMargin;
        rt.enter().expect("enter must succeed");
        writer.clear();
        rt.draw(|backend| {
            let backend = backend
                .as_any_mut()
                .downcast_mut::<RatatuiBackend>()
                .expect("ratatui backend");
            let buffer = backend.buffer_mut();
            buffer.set_string(
                0,
                0,
                format!("{}X", "A".repeat(79)),
                ratatui::style::Style::default(),
            );
            buffer.set_string(0, 1, "Y", ratatui::style::Style::default());
        })
        .expect("draw must succeed");
        let bytes = writer.bytes();
        // 78 contiguous As, then margin erase, then the 79th A in the
        // last painted column after the erase.
        assert!(
            bytes.windows(78).any(|w| w == b"A".repeat(78).as_slice()),
            "row 0 margin-limited payload must print: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !bytes.contains(&b'X'),
            "final column glyph must never print: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            bytes
                .windows(b"\x1b[1;80H\x1b[0m\x1b[K".len())
                .any(|w| w == b"\x1b[1;80H\x1b[0m\x1b[K"),
            "row 0 final column must be erased in place, not printed: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !bytes.windows(b"\x1b[D".len()).any(|w| w == b"\x1b[D") && !bytes.contains(&b'\r'),
            "no wrap-clearing bytes may appear: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        let row2_cup = bytes
            .windows(b"\x1b[2;1H".len())
            .position(|w| w == b"\x1b[2;1H")
            .expect("row 1 CUP");
        let y_pos = bytes[row2_cup..]
            .windows(1)
            .position(|w| w == b"Y")
            .map(|pos| pos.saturating_add(row2_cup))
            .expect("row 1 first glyph");
        let row1_cup = bytes
            .windows(b"\x1b[1;1H".len())
            .position(|w| w == b"\x1b[1;1H")
            .expect("row 0 CUP");
        assert!(
            row2_cup < y_pos && y_pos < row1_cup,
            "eager-margin segments must emit bottom-to-top: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            writer.pending_bytes().is_empty(),
            "draw() must commit the whole frame in one flush: {:?}",
            String::from_utf8_lossy(&writer.pending_bytes())
        );
    }

    /// Tests that calling `enter()` twice does not write additional bytes
    /// — the `entered` guard on the second call should skip the body.
    #[test]
    fn double_enter_is_idempotent() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("first enter");
        let first_len = writer.bytes().len();
        assert!(first_len > 0, "first enter() must write something");
        rt.enter().expect("second enter (should be no-op)");
        assert_eq!(
            writer.bytes().len(),
            first_len,
            "second enter() must not write additional bytes"
        );
    }
}
