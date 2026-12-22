#![doc = include_str!("../README.md")]

/// Opaque render backend trait with downcasting capability.
/// Core crate defines this trait; UI crates downcast to concrete implementations.
/// This enables true backend independence — core compiles without Ratatui.
pub trait RenderBackend: std::any::Any {
    /// Downcast to concrete backend type.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// Returns a zero-initialized persistent mask slice sized to the current buffer.
    /// The mask is a flat `Vec<u8>` that decouples conditional string checks from
    /// bitwise buffer mutation — enabling SIMD-friendly two-pass rendering.
    /// Allocates only when the buffer grows; zero allocations in steady state.
    fn acquire_mask(&mut self) -> &mut [u8];
}

/// Abstraction over the terminal output backend.
/// Uses trait objects (dyn) at the compositor boundary for runtime flexibility.
/// Performance: vtable indirection is dispatched once per frame/window, not per cell.
pub trait RenderTarget {
    fn enter(&mut self) -> std::io::Result<()>;
    fn exit(&mut self) -> std::io::Result<()>;
    fn draw<F>(&mut self, f: F) -> std::io::Result<()>
    where
        F: FnOnce(&mut dyn RenderBackend);
    fn repair(&mut self) -> std::io::Result<()> {
        self.exit()?;
        self.enter()
    }

    /// Idle settle repair hook, invoked from the event loop's idle tick
    /// (never from active `draw` calls). Returns `true` when a settle
    /// repaint was emitted. Default: no-op for backends without a
    /// diff cache to repair.
    fn settle_idle(&mut self) -> std::io::Result<bool> {
        Ok(false)
    }

    /// Remaining quiet time before a pending settle repair may run, for
    /// folding into the event loop poll timeout. Default: no deadline.
    fn time_until_settle(&self) -> Option<std::time::Duration> {
        None
    }
}

/// DECAWM autowrap-off (`CSI ? 7 l`): suppresses eager last-column wrap
/// on Windows console/ConPTY hosts. Raw bytes are used because
/// crossterm's WinAPI `DisableLineWrap` fails on those hosts.
pub const DECAWM_OFF: &[u8] = b"\x1b[?7l";

/// DECAWM autowrap-on sequence (`CSI ? 7 h`), restoring the mode
/// disabled by [`DECAWM_OFF`] before teardown or cursor placement.
pub const DECAWM_ON: &[u8] = b"\x1b[?7h";

/// Write [`DECAWM_OFF`] to `writer`, disabling autowrap for subsequent
/// full-width row payloads.
pub fn disable_autowrap<W: std::io::Write + ?Sized>(writer: &mut W) -> std::io::Result<()> {
    writer.write_all(DECAWM_OFF)
}

/// Write [`DECAWM_ON`] to `writer`, restoring autowrap disabled by
/// [`disable_autowrap`].
pub fn enable_autowrap<W: std::io::Write + ?Sized>(writer: &mut W) -> std::io::Result<()> {
    writer.write_all(DECAWM_ON)
}

pub mod frame;

#[cfg(feature = "ratatui")]
pub use frame::BufferGrid;
pub use frame::{FrameCache, FrameCell, FrameColor, FrameGrid, FrameStyle, render_frame};

/// Host wrap policy shared by every renderer that writes frames to a
/// real terminal (headed console, headless session client, bench), so
/// last-column handling is defined in exactly one place. The two
/// behaviors are mutually exclusive by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapPolicy {
    /// Lazy-wrap hosts: rebuild the receiver's pending-wrap latch by
    /// re-printing the boundary cell when the cursor sits at the margin.
    Lazy,
    /// Eager-wrap / classic-conhost hosts: after each write into the
    /// terminal's final column, emit [`EAGER_WRAP_CLEAR`] (`CSI D`, CR,
    /// and [`DECAWM_OFF`]) to clear the pending wrap conhost leaves
    /// behind (its CUP handling does not clear it, displacing the next
    /// row's first printable character to the last column), clamp the
    /// cursor via CUP without re-printing, and emit row segments
    /// bottom-to-top so a ConPTY buffer cursor never rests at the
    /// start of the row below a just-filled (wrapped) row when a
    /// mid-frame paint lands during a repaint flood.
    EagerClear,
}

impl WrapPolicy {
    /// Policy for the compiled target OS: Windows hosts get the
    /// eager-wrap treatment, all others lazy-wrap reconstruction.
    pub const fn production() -> Self {
        if cfg!(windows) {
            Self::EagerClear
        } else {
            Self::Lazy
        }
    }
}

/// Canonical eager-wrap clearing sequence emitted immediately after a
/// write into the terminal's final column: cursor-backward-one
/// (`CSI D`), carriage return, then [`DECAWM_OFF`]. `CSI D` and CR are
/// DEC resetting operations that clear pending wrap on hosts whose CUP
/// handling leaves it set (CR is the legacy conhost path). This is the
/// single definition every renderer and downstream test must use; do
/// not hardcode the constituent bytes elsewhere.
pub const EAGER_WRAP_CLEAR: &[u8] = b"\x1b[D\r\x1b[?7l";

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    #[test]
    fn helpers_accept_dyn_write() {
        let mut buf: Vec<u8> = Vec::new();
        let writer: &mut dyn std::io::Write = &mut buf;
        super::disable_autowrap(writer).unwrap();
        super::enable_autowrap(writer).unwrap();
        let mut expected = super::DECAWM_OFF.to_vec();
        expected.extend_from_slice(super::DECAWM_ON);
        assert_eq!(buf, expected);
    }
}
