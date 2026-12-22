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
    /// Eager-wrap / classic-conhost hosts: never print into the
    /// terminal's final column (paint at most `cols - 1` columns and
    /// blank the final column with erase-to-EOL), so no row ever
    /// enters the pending-wrap/wrapped state these hosts fail to
    /// clear on CUP, which would displace the next row's first
    /// printable character to the last column. Row segments emit
    /// bottom-to-top, and the cursor clamps via CUP without
    /// re-printing.
    EagerMargin,
}

impl WrapPolicy {
    /// Policy for the compiled target OS: Windows hosts get the
    /// eager-wrap treatment, all others lazy-wrap reconstruction.
    pub const fn production() -> Self {
        if cfg!(windows) {
            Self::EagerMargin
        } else {
            Self::Lazy
        }
    }

    /// Columns layout and PTY sizing may occupy on a terminal of
    /// physical width `cols`. Upstream producers size buffers, panes,
    /// and PTYs to this width so nothing interactive lands in the
    /// final column the serializer leaves blank; the serializer
    /// itself still receives the physical width so it can erase that
    /// column. A 1-column terminal yields 0 under [`Self::EagerMargin`]
    /// (nothing can paint without entering pending wrap).
    pub const fn usable_cols(self, cols: u16) -> u16 {
        match self {
            Self::Lazy => cols,
            Self::EagerMargin => cols.saturating_sub(1),
        }
    }
}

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

    #[test]
    fn usable_cols_matches_policy() {
        use super::WrapPolicy;
        assert_eq!(WrapPolicy::Lazy.usable_cols(0), 0);
        assert_eq!(WrapPolicy::Lazy.usable_cols(1), 1);
        assert_eq!(WrapPolicy::Lazy.usable_cols(80), 80);
        assert_eq!(WrapPolicy::EagerMargin.usable_cols(0), 0);
        assert_eq!(WrapPolicy::EagerMargin.usable_cols(1), 0);
        assert_eq!(WrapPolicy::EagerMargin.usable_cols(80), 79);
    }
}
