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
