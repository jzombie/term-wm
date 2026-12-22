/// Enable or disable crossterm mouse capture by writing the corresponding
/// escape sequence to stdout. This is the single canonical implementation —
/// every event source (`ConsoleEventSource`, `BackgroundConsoleReader`, the
/// root `UnifiedEventSource`) delegates here so crossterm knowledge stays
/// contained in this crate.
pub fn set_mouse_capture(enabled: bool) -> std::io::Result<()> {
    // Step 1 — write the ANSI sequences so the *host* emulator routes mouse
    // input back to this process via SGR. On a Unix terminal this is all that
    // is needed. (Done via the injectable writer so the emitted bytes are
    // unit-testable; see `set_mouse_capture_with`.)
    set_mouse_capture_with(&mut std::io::stdout(), enabled)?;
    // Step 2 — platform-specific console input setup. On Windows the ANSI
    // alone is insufficient for a ConPTY child (see below).
    set_console_input_mode(enabled);
    Ok(())
}

/// (Windows) crossterm's Windows event reader only surfaces `MOUSE_EVENT_RECORD`s
/// when `ENABLE_MOUSE_INPUT` is enabled on the console input handle. When this
/// process is itself a ConPTY child (term-wm nested in term-wm, or inside a
/// term-session), the host routes mouse via SGR, yet the child's reader needs
/// this mode flag to see those records. `EnableMouseCapture`/`DisableMouseCapture`
/// report `is_ansi_code_supported() == false` on Windows, so executing them
/// calls `SetConsoleMode` directly without emitting ANSI. Best-effort: in
/// non-console contexts (tests, CI, embedded) `SetConsoleMode` simply fails and
/// is ignored. Split out of the shared ANSI path because it must target the
/// real console input handle, not an injected test writer.
#[cfg(windows)]
fn set_console_input_mode(enabled: bool) {
    use crossterm::ExecutableCommand as _;
    let mut stdout = std::io::stdout();
    let _ = if enabled {
        stdout.execute(crossterm::event::EnableMouseCapture)
    } else {
        stdout.execute(crossterm::event::DisableMouseCapture)
    };
}

/// (Non-Windows) The ANSI sequences alone are sufficient — there is no console
/// input mode to flip.
#[cfg(not(windows))]
fn set_console_input_mode(_enabled: bool) {}

/// Enable or disable crossterm mouse capture by writing the corresponding
/// escape sequence to `writer`. The writer is injected so tests can capture
/// the emitted bytes without touching a real terminal.
pub fn set_mouse_capture_with<W: std::io::Write>(
    writer: &mut W,
    enabled: bool,
) -> std::io::Result<()> {
    use crossterm::Command as _;

    struct Adapter<'a, W: std::io::Write> {
        inner: &'a mut W,
        res: std::io::Result<()>,
    }
    impl<W: std::io::Write> std::fmt::Write for Adapter<'_, W> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.inner.write_all(s.as_bytes()).map_err(|e| {
                self.res = Err(e);
                std::fmt::Error
            })
        }
    }

    // crossterm's `execute!` routes Enable/DisableMouseCapture through its
    // WinAPI backend on Windows (`is_ansi_code_supported` returns false for
    // these commands), so nothing would be written to `writer` there. Emit the
    // ANSI representation directly so the same bytes are produced on every
    // platform.
    let mut adapter = Adapter {
        inner: writer,
        res: Ok(()),
    };
    let result = if enabled {
        crossterm::event::EnableMouseCapture.write_ansi(&mut adapter)
    } else {
        crossterm::event::DisableMouseCapture.write_ansi(&mut adapter)
    };
    result.map_err(|_| match adapter.res {
        Ok(()) => std::io::Error::other("crossterm mouse capture command reported an error"),
        Err(e) => e,
    })
}

/// Drain delay after flushing mouse-disable, so SGR mouse reports
/// already in flight cannot be delivered after teardown.
const MOUSE_DISABLE_DELAY: std::time::Duration = std::time::Duration::from_millis(8);

fn enable_mouse_capture_default<W: std::io::Write>(writer: &mut W) -> std::io::Result<()> {
    use crossterm::QueueableCommand as _;
    writer.queue(crossterm::event::EnableMouseCapture)?;
    // crossterm's `EnableMouseCapture` on Windows only calls
    // `SetConsoleMode` (`is_ansi_code_supported()` returns false), so
    // it emits no ANSI. When this process runs inside a host emulator
    // (via ConPTY), the host therefore never sees the mouse-enable
    // request and never routes mouse events back. Write the ANSI
    // sequences explicitly (Windows-only; Unix crossterm already
    // writes them).
    #[cfg(windows)]
    set_mouse_capture_with(writer, true)?;
    Ok(())
}

fn disable_mouse_capture_default<W: std::io::Write>(writer: &mut W) -> std::io::Result<()> {
    use crossterm::QueueableCommand as _;
    writer.queue(crossterm::event::DisableMouseCapture)?;
    // Mirror the enable fix (Windows-only): emit the ANSI mouse-disable
    // so a host emulator stops routing mouse input to this process.
    #[cfg(windows)]
    set_mouse_capture_with(writer, false)?;
    writer.flush()?;
    std::thread::sleep(MOUSE_DISABLE_DELAY);
    Ok(())
}

/// Options for [`TerminalSession`]: which parts of the canonical
/// enter/exit sequences this process owns. Mode ownership legitimately
/// differs per entrypoint (the headed WM event source owns mouse
/// enable, the session client owns the whole lifecycle, bench owns
/// raw mode but not bracketed paste); the sequences themselves do not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSessionOptions {
    /// Enable raw mode on enter and disable it on exit (after flushing).
    pub manage_raw_mode: bool,
    /// Queue `EnableMouseCapture` on enter (plus the Windows ANSI
    /// mouse-enable sequences crossterm omits there).
    pub enable_mouse_capture: bool,
    /// Run the mouse-disable step (flushed, with drain delay) on exit.
    pub disable_mouse_capture_on_exit: bool,
    /// Queue bracketed-paste enable/disable with enter/exit.
    pub enable_bracketed_paste: bool,
}

impl Default for TerminalSessionOptions {
    fn default() -> Self {
        Self {
            manage_raw_mode: true,
            enable_mouse_capture: false,
            disable_mouse_capture_on_exit: false,
            enable_bracketed_paste: false,
        }
    }
}

/// The single shared host-terminal lifecycle used by the headed
/// console target, the headless session client, and the bench binary,
/// so init/teardown sequences cannot drift between modes.
///
/// Canonical enter: raw mode (when managed) -> `EnterAlternateScreen`
/// -> optional bracketed paste -> optional mouse capture ->
/// [`DECAWM_OFF`](term_wm_render::DECAWM_OFF) -> `Hide` -> one flush,
/// rolling back via `exit()` on any write error.
///
/// Canonical exit: optional mouse disable (flushed, drain delay) ->
/// optional bracketed paste off -> `Clear(All)` -> `LeaveAlternateScreen`
/// -> [`DECAWM_ON`](term_wm_render::DECAWM_ON) -> `Show` -> flush ->
/// raw mode off. Flushing before `disable_raw_mode` matters on
/// Windows, where the mode change can alter console output flags.
///
/// The hook fields are injectable so tests never touch the
/// process console.
pub struct TerminalSession<W: std::io::Write> {
    writer: W,
    pub options: TerminalSessionOptions,
    entered: bool,
    pub enable_raw_mode: fn() -> std::io::Result<()>,
    pub disable_raw_mode: fn() -> std::io::Result<()>,
    pub enable_mouse_capture: fn(&mut W) -> std::io::Result<()>,
    pub disable_mouse_capture: fn(&mut W) -> std::io::Result<()>,
}

impl<W: std::io::Write> TerminalSession<W> {
    pub fn new(writer: W, options: TerminalSessionOptions) -> Self {
        Self {
            writer,
            options,
            entered: false,
            enable_raw_mode: crossterm::terminal::enable_raw_mode,
            disable_raw_mode: crossterm::terminal::disable_raw_mode,
            enable_mouse_capture: enable_mouse_capture_default,
            disable_mouse_capture: disable_mouse_capture_default,
        }
    }

    pub fn is_entered(&self) -> bool {
        self.entered
    }

    pub fn writer_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    pub fn enter(&mut self) -> std::io::Result<()> {
        use crossterm::QueueableCommand as _;

        if self.entered {
            return Ok(());
        }

        // Raw mode first: no output state touched yet, so failure is leak-free.
        if self.options.manage_raw_mode {
            (self.enable_raw_mode)()?;
        }

        // Set entered before writes so exit() rolls back partial init on error.
        self.entered = true;
        let init = (|| -> std::io::Result<()> {
            self.writer
                .queue(crossterm::terminal::EnterAlternateScreen)?;
            if self.options.enable_bracketed_paste {
                self.writer.queue(crossterm::event::EnableBracketedPaste)?;
            }
            if self.options.enable_mouse_capture {
                (self.enable_mouse_capture)(&mut self.writer)?;
            }
            // Suppress eager last-column wrap before the first frame paints.
            self.writer.write_all(term_wm_render::DECAWM_OFF)?;
            self.writer.queue(crossterm::cursor::Hide)?;
            self.writer.flush()
        })();
        if let Err(err) = init {
            let _ = self.exit();
            return Err(err);
        }
        Ok(())
    }

    pub fn exit(&mut self) -> std::io::Result<()> {
        use crossterm::QueueableCommand as _;

        if !self.entered {
            return Ok(());
        }
        self.entered = false;

        // A failed step must not skip the remaining teardown (raw mode in
        // particular): record the first error and keep going.
        fn record<T>(result: &mut std::io::Result<()>, step: std::io::Result<T>) {
            if result.is_ok() {
                *result = step.map(|_| ());
            }
        }
        let mut result: std::io::Result<()> = Ok(());

        if self.options.disable_mouse_capture_on_exit {
            record(&mut result, (self.disable_mouse_capture)(&mut self.writer));
        }
        if self.options.enable_bracketed_paste {
            record(
                &mut result,
                self.writer.queue(crossterm::event::DisableBracketedPaste),
            );
        }
        // Clear the alternate screen immediately before leaving it so the
        // terminal returns to the primary screen free of this UI's data.
        record(
            &mut result,
            self.writer.queue(crossterm::terminal::Clear(
                crossterm::terminal::ClearType::All,
            )),
        );
        record(
            &mut result,
            self.writer.queue(crossterm::terminal::LeaveAlternateScreen),
        );
        // Restore primary-screen autowrap in case teardown interrupted a frame.
        record(
            &mut result,
            self.writer.write_all(term_wm_render::DECAWM_ON),
        );
        record(&mut result, self.writer.queue(crossterm::cursor::Show));
        // Flush before disabling raw mode: on Windows the mode change can
        // alter console output flags and strand the queued sequences.
        record(&mut result, self.writer.flush());

        if self.options.manage_raw_mode {
            record(&mut result, (self.disable_raw_mode)());
        }
        result
    }

    /// Clear the screen and hide the cursor without leaving the
    /// alternate screen or toggling raw mode (which would cause flicker).
    pub fn repair(&mut self) -> std::io::Result<()> {
        use crossterm::QueueableCommand as _;
        self.writer.write_all(term_wm_render::DECAWM_OFF)?;
        self.writer.queue(crossterm::terminal::Clear(
            crossterm::terminal::ClearType::All,
        ))?;
        self.writer.queue(crossterm::cursor::Hide)?;
        self.writer.flush()
    }
}

impl<W: std::io::Write> Drop for TerminalSession<W> {
    fn drop(&mut self) {
        let _ = self.exit();
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn ok_hook() -> std::io::Result<()> {
        Ok(())
    }

    thread_local! {
        static EVENT_LOG: std::cell::RefCell<Vec<&'static str>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    struct LoggingWriter;

    impl std::io::Write for LoggingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            EVENT_LOG.with(|log| log.borrow_mut().push("flush"));
            Ok(())
        }
    }

    fn logging_disable_raw() -> std::io::Result<()> {
        EVENT_LOG.with(|log| log.borrow_mut().push("disable_raw"));
        Ok(())
    }

    /// Windows-critical ordering: `exit()` must flush the queued
    /// teardown sequences while VT output is still configured, before
    /// `disable_raw_mode` can alter console flags and strand them.
    #[test]
    fn exit_flushes_before_disabling_raw_mode() {
        EVENT_LOG.with(|log| log.borrow_mut().clear());
        let mut session = TerminalSession::new(
            LoggingWriter,
            TerminalSessionOptions {
                manage_raw_mode: true,
                enable_mouse_capture: false,
                disable_mouse_capture_on_exit: false,
                enable_bracketed_paste: false,
            },
        );
        session.enable_raw_mode = ok_hook;
        session.disable_raw_mode = logging_disable_raw;
        session.enter().unwrap();
        EVENT_LOG.with(|log| log.borrow_mut().clear());

        session.exit().unwrap();
        let log = EVENT_LOG.with(|log| log.borrow().clone());
        let flush_pos = log
            .iter()
            .position(|event| *event == "flush")
            .expect("exit() must flush the writer");
        let raw_pos = log
            .iter()
            .position(|event| *event == "disable_raw")
            .expect("exit() must disable raw mode");
        assert!(
            flush_pos < raw_pos,
            "writer flush must be recorded strictly before disable_raw_mode: {log:?}"
        );
    }

    fn pos(bytes: &[u8], seq: &[u8]) -> usize {
        bytes
            .windows(seq.len())
            .position(|w| w == seq)
            .unwrap_or_else(|| {
                panic!(
                    "sequence {seq:?} missing in {:?}",
                    String::from_utf8_lossy(bytes)
                )
            })
    }

    /// The canonical enter/exit sequences all entrypoints share:
    /// enter alt screen -> paste -> mouse -> DECAWM off -> hide;
    /// exit paste off -> clear -> leave alt screen -> DECAWM on -> show.
    #[test]
    fn terminal_session_enter_exit_canonical_sequence() {
        let mut session = TerminalSession::new(
            Vec::new(),
            TerminalSessionOptions {
                manage_raw_mode: true,
                enable_mouse_capture: true,
                disable_mouse_capture_on_exit: true,
                enable_bracketed_paste: true,
            },
        );
        session.enable_raw_mode = ok_hook;
        session.disable_raw_mode = ok_hook;
        // Writer-only ANSI stubs: the defaults invoke Win32 console
        // APIs on Windows (and the disable default sleeps 8ms).
        session.enable_mouse_capture = |w| set_mouse_capture_with(w, true);
        session.disable_mouse_capture = |w| set_mouse_capture_with(w, false);

        session.enter().unwrap();
        let after_enter_len = session.writer_mut().len();
        session.enter().unwrap();
        assert_eq!(
            session.writer_mut().len(),
            after_enter_len,
            "second enter() must be a no-op"
        );

        session.exit().unwrap();
        let after_exit_len = session.writer_mut().len();
        session.exit().unwrap();
        assert_eq!(
            session.writer_mut().len(),
            after_exit_len,
            "second exit() must be a no-op"
        );

        let buf = session.writer_mut().clone();
        assert!(
            pos(&buf, b"\x1b[?1049h") < pos(&buf, b"\x1b[?2004h")
                && pos(&buf, b"\x1b[?2004h") < pos(&buf, b"\x1b[?1000h")
                && pos(&buf, b"\x1b[?1000h") < pos(&buf, b"\x1b[?7l")
                && pos(&buf, b"\x1b[?7l") < pos(&buf, b"\x1b[?25l"),
            "enter order must be alt-screen, paste, mouse, DECAWM off, hide: {:?}",
            String::from_utf8_lossy(&buf)
        );
        assert!(
            pos(&buf, b"\x1b[?2004l") < pos(&buf, b"\x1b[2J")
                && pos(&buf, b"\x1b[2J") < pos(&buf, b"\x1b[?1049l")
                && pos(&buf, b"\x1b[?1049l") < pos(&buf, b"\x1b[?7h")
                && pos(&buf, b"\x1b[?7h") < pos(&buf, b"\x1b[?25h"),
            "exit order must be paste off, clear, leave alt screen, DECAWM on, show: {:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    #[test]
    fn test_set_mouse_capture_writes_sequences() {
        let mut buf = Vec::new();
        set_mouse_capture_with(&mut buf, true).unwrap();
        assert!(
            buf.windows(b"\x1b[?1000h".len())
                .any(|w| w == b"\x1b[?1000h"),
            "EnableMouseCapture must emit \\x1b[?1000h; got {:?}",
            String::from_utf8_lossy(&buf)
        );

        buf.clear();
        set_mouse_capture_with(&mut buf, false).unwrap();
        assert!(
            buf.windows(b"\x1b[?1000l".len())
                .any(|w| w == b"\x1b[?1000l"),
            "DisableMouseCapture must emit \\x1b[?1000l; got {:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    /// Regression guard: the emitted bytes must match crossterm's canonical
    /// `write_ansi` output exactly. A past "optimization" hardcoded the bytes and
    /// silently dropped sequences nested parsers rely on (e.g. `\x1b[?1003h`
    /// any-motion), breaking mouse tracking inside nested term-wm instances. This
    /// pins the contract so any future deviation fails.
    #[test]
    fn test_set_mouse_capture_matches_crossterm_canonical() {
        fn crossterm_canonical(enabled: bool) -> Vec<u8> {
            use crossterm::Command as _;
            struct Sink(Vec<u8>);
            impl std::fmt::Write for Sink {
                fn write_str(&mut self, s: &str) -> std::fmt::Result {
                    self.0.extend_from_slice(s.as_bytes());
                    Ok(())
                }
            }
            let mut sink = Sink(Vec::new());
            if enabled {
                crossterm::event::EnableMouseCapture
                    .write_ansi(&mut sink)
                    .expect("enable write_ansi");
            } else {
                crossterm::event::DisableMouseCapture
                    .write_ansi(&mut sink)
                    .expect("disable write_ansi");
            }
            sink.0
        }

        for enabled in [true, false] {
            let mut actual = Vec::new();
            set_mouse_capture_with(&mut actual, enabled).expect("set_mouse_capture_with");
            assert_eq!(
                actual,
                crossterm_canonical(enabled),
                "set_mouse_capture_with({enabled}) must emit crossterm's exact canonical bytes"
            );
        }

        // Belt and suspenders: the any-motion sequence nested parsers depend on.
        let mut actual = Vec::new();
        set_mouse_capture_with(&mut actual, true).unwrap();
        assert!(
            actual
                .windows(b"\x1b[?1003h".len())
                .any(|w| w == b"\x1b[?1003h"),
            "EnableMouseCapture must emit the any-motion \\x1b[?1003h that nested parsers rely on"
        );
    }

    /// Windows regression guard: `set_mouse_capture` must flip the mouse-input
    /// flags on the console input handle, not merely write ANSI. Requires a real
    /// console (stdin is a terminal); skips in CI/piped contexts where
    /// `GetConsoleMode` cannot succeed. (The CI-runnable, spawned-ConPTY
    /// equivalent — which also asserts the exact mode — is
    /// `tests/nested_mouse.rs`.)
    #[test]
    #[cfg(windows)]
    fn test_set_mouse_capture_toggles_console_mouse_input_mode() {
        use std::io::IsTerminal as _;
        use std::os::windows::io::AsRawHandle as _;

        // The exact flags crossterm's `enable_mouse_capture` sets (all three are
        // required for the reader to surface MOUSE_EVENT_RECORDs). Nested mouse
        // only works when the mode is *replaced* with exactly these, clearing
        // ENABLE_VIRTUAL_TERMINAL_INPUT — see tests/nested_mouse.rs.
        const MOUSE_INPUT_FLAGS: u32 = 0x0010 | 0x0080 | 0x0008;

        unsafe extern "system" {
            fn GetConsoleMode(h: *mut std::ffi::c_void, mode: *mut u32) -> i32;
            fn SetConsoleMode(h: *mut std::ffi::c_void, mode: u32) -> i32;
        }

        if !std::io::stdin().is_terminal() {
            eprintln!("skipping: stdin is not a console (CI / piped)");
            return;
        }

        fn input_mode() -> Option<u32> {
            let mut mode = 0u32;
            // SAFETY: stdin's handle is the console input handle; GetConsoleMode
            // validates it and reports failure via the return value.
            let ok = unsafe { GetConsoleMode(std::io::stdin().as_raw_handle(), &mut mode) };
            if ok == 0 { None } else { Some(mode) }
        }

        let original = input_mode().expect("GetConsoleMode failed on a terminal stdin");

        // Enable must replace the mode with exactly the mouse flags (0x98),
        // clearing ENABLE_VIRTUAL_TERMINAL_INPUT — the load-bearing behavior for
        // nested mouse reception.
        set_mouse_capture(true).expect("enable must succeed");
        let enabled_mode = input_mode().expect("GetConsoleMode after enable");
        assert_eq!(
            enabled_mode, MOUSE_INPUT_FLAGS,
            "enable must replace the mode with exactly the mouse flags \
             (0x{MOUSE_INPUT_FLAGS:x}); mode={enabled_mode:#010x}"
        );

        // crossterm's `DisableMouseCapture` restores the *original* console mode
        // (captured at the first enable) rather than unconditionally clearing
        // the mouse flags. So disable must return the mode to exactly what we
        // observed at the start.
        set_mouse_capture(false).expect("disable must succeed");
        let disabled_mode = input_mode().expect("GetConsoleMode after disable");
        assert_eq!(
            disabled_mode, original,
            "disable must restore the pre-enable console mode"
        );

        // Restore defensively (crossterm's disable already restores the original
        // mode, but guarantee the console is untouched if the assertions changed
        // behavior on this platform).
        // SAFETY: stdin is a terminal console (checked above); restoring a mode
        // we successfully read is valid.
        unsafe {
            SetConsoleMode(std::io::stdin().as_raw_handle(), original);
        }
    }
}
