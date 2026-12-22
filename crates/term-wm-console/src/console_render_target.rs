use std::io::{self, Stdout, Write};

use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste};
use crossterm::terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;

#[cfg(test)]
use ratatui::layout::Rect;
#[cfg(test)]
use ratatui::{TerminalOptions, Viewport};

use crate::RatatuiBackend;
use crate::RenderBackend;
use term_wm_core::io::RenderTarget;

#[cfg(test)]
use std::sync::{Arc, Mutex};

// Raw DECAWM off/on sequences. Suppresses eager last-column wrap on Windows
// console/ConPTY pipes where crossterm's WinAPI DisableLineWrap fails.
const DECAWM_OFF: &[u8] = b"\x1b[?7l";
const DECAWM_ON: &[u8] = b"\x1b[?7h";

/// Terminal render target backed by a crossterm/ratatui terminal.
///
/// Generic over the writer `W` (defaults to `Stdout`) so tests can inject
/// a `CaptureWriter` and verify the ANSI sequences produced by `enter()`
/// and `exit()`.
///
/// # Raw mode
///
/// [`manage_raw_mode`](Self::manage_raw_mode) controls whether `enter()` /
/// `exit()` call `crossterm::terminal::enable_raw_mode` / `disable_raw_mode`.
/// Defaults to `true` for production.  Set to `false` in `new_capturing()` so
/// tests can verify the ANSI byte stream without the test runner's OS state
/// being mutated.
pub struct ConsoleRenderTarget<W: Write = Stdout> {
    terminal: Terminal<CrosstermBackend<W>>,
    pub(crate) entered: bool,
    pub manage_raw_mode: bool,
    // Injectable so lifecycle tests never touch the process TTY or console.
    enable_raw_mode: fn() -> io::Result<()>,
    disable_raw_mode: fn() -> io::Result<()>,
    disable_mouse_capture: fn(&mut CrosstermBackend<W>) -> io::Result<()>,
}

const MOUSE_DISABLE_DELAY: std::time::Duration = std::time::Duration::from_millis(8);

fn disable_mouse_capture_default<W: Write>(backend: &mut CrosstermBackend<W>) -> io::Result<()> {
    execute!(backend, DisableMouseCapture)?;
    std::thread::sleep(MOUSE_DISABLE_DELAY);
    Ok(())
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
        let backend = CrosstermBackend::new(writer.clone());
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .expect("new_capturing");
        let mut rt = Self {
            terminal,
            entered: false,
            manage_raw_mode: true,
            enable_raw_mode: terminal::enable_raw_mode,
            disable_raw_mode: terminal::disable_raw_mode,
            disable_mouse_capture: disable_mouse_capture_default,
        };
        rt.manage_raw_mode = false;
        (rt, writer)
    }
}

impl<W: Write> ConsoleRenderTarget<W> {
    /// Create a render target with an arbitrary writer backend.
    pub fn with_writer(writer: W) -> io::Result<Self> {
        let backend = CrosstermBackend::new(writer);
        let terminal = Terminal::new(backend)?;
        Ok(Self {
            terminal,
            entered: false,
            manage_raw_mode: true,
            enable_raw_mode: terminal::enable_raw_mode,
            disable_raw_mode: terminal::disable_raw_mode,
            disable_mouse_capture: disable_mouse_capture_default,
        })
    }
}

impl<W: Write> RenderTarget for ConsoleRenderTarget<W> {
    fn enter(&mut self) -> io::Result<()> {
        if self.entered {
            return Ok(());
        }

        // Raw mode first: no output state touched yet, so failure is leak-free.
        if self.manage_raw_mode {
            (self.enable_raw_mode)()?;
        }

        // Set entered before writes so exit() rolls back partial init on error.
        self.entered = true;
        let init = (|| -> io::Result<()> {
            queue!(
                self.terminal.backend_mut(),
                EnterAlternateScreen,
                EnableBracketedPaste,
            )?;
            self.terminal.backend_mut().write_all(DECAWM_OFF)?;
            self.terminal.hide_cursor()?;
            self.terminal.backend_mut().flush()
        })();
        if let Err(err) = init {
            let _ = self.exit();
            return Err(err);
        }
        Ok(())
    }

    fn exit(&mut self) -> io::Result<()> {
        if !self.entered {
            return Ok(());
        }
        self.entered = false;

        // A failed step must not skip the remaining teardown (raw mode in
        // particular): record the first error and keep going.
        fn record<T>(result: &mut io::Result<()>, step: io::Result<T>) {
            if result.is_ok() {
                *result = step.map(|_| ());
            }
        }
        let mut result: io::Result<()> = Ok(());

        // On Windows, DisableMouseCapture overrides is_ansi_code_supported()
        // to false, forcing execute_winapi() which touches the real console.
        // Guard it behind manage_raw_mode so tests (CaptureWriter) don't
        // interact with the OS console.
        if self.manage_raw_mode {
            record(
                &mut result,
                (self.disable_mouse_capture)(self.terminal.backend_mut()),
            );
        }

        // write_ansi() — always write so tests verify the byte stream.
        // Clear the alternate screen immediately before leaving it so the
        // terminal returns to the primary screen free of term-wm's UI data.
        record(
            &mut result,
            queue!(
                self.terminal.backend_mut(),
                DisableBracketedPaste,
                Clear(ClearType::All),
                LeaveAlternateScreen,
            ),
        );
        record(
            &mut result,
            self.terminal.backend_mut().write_all(DECAWM_ON),
        );
        record(&mut result, self.terminal.show_cursor());
        record(&mut result, self.terminal.backend_mut().flush());

        if self.manage_raw_mode {
            record(&mut result, (self.disable_raw_mode)());
        }
        result
    }

    fn draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut dyn RenderBackend),
    {
        // Re-asserted per frame so a terminal reset cannot re-enable wrap.
        self.terminal.backend_mut().write_all(DECAWM_OFF)?;
        self.terminal
            .draw(move |frame| {
                let area = frame.area();
                let buffer = std::mem::replace(frame.buffer_mut(), Buffer::empty(area));
                let mut backend = RatatuiBackend::new_simple(buffer, area);
                f(&mut backend);
                *frame.buffer_mut() = backend.buffer;
            })
            .map(|_| ())
            .map_err(|err| io::Error::other(err.to_string()))
    }

    fn repair(&mut self) -> io::Result<()> {
        // Clear the screen and hide cursor without leaving alternate
        // screen or toggling raw mode (which would cause flicker).
        self.terminal.backend_mut().write_all(DECAWM_OFF)?;
        queue!(self.terminal.backend_mut(), Clear(ClearType::All))?;
        self.terminal.hide_cursor()?;
        self.terminal.backend_mut().flush()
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
        // Dropping the target must not emit a stray cursor-show from
        // ratatui's Terminal::drop: exit() goes through show_cursor(), which
        // keeps the terminal's hidden-cursor tracking in sync.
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
    fn draw_reasserts_decawm_off() {
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.enter().expect("enter must succeed");
        writer.clear();
        rt.draw(|_| {}).expect("draw must succeed");
        let bytes = writer.bytes();
        assert!(
            bytes.windows(b"\x1b[?7l".len()).any(|w| w == b"\x1b[?7l"),
            "draw() must re-assert \\x1b[?7l at frame start. \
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
    fn enter_raw_mode_failure_emits_no_sequences() {
        reset!(FAIL_ENABLE_CALLS);
        let (mut rt, writer) = ConsoleRenderTarget::new_capturing();
        rt.manage_raw_mode = true;
        rt.enable_raw_mode = failing_enable_raw;
        rt.disable_raw_mode = counting_disable_raw;
        rt.disable_mouse_capture = |_| Ok(());
        assert!(rt.enter().is_err(), "enter() must fail when raw mode fails");
        assert_eq!(calls!(FAIL_ENABLE_CALLS), 1);
        assert!(
            !rt.entered,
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
        let backend = CrosstermBackend::new(writer);
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .expect("test terminal");
        let mut rt = ConsoleRenderTarget {
            terminal,
            entered: false,
            manage_raw_mode: true,
            enable_raw_mode: counting_enable_raw,
            disable_raw_mode: counting_disable_raw,
            disable_mouse_capture: |_| Ok(()),
        };
        assert!(rt.enter().is_err(), "enter() must fail when a write fails");
        assert!(!rt.entered, "rollback must clear the entered flag");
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
