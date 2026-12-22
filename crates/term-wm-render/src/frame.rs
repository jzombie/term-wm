//! Shared ANSI frame emitter: the single wire serializer used by every
//! path that paints a cell grid to a real terminal (headed console,
//! headless session client, bench). Host-specific last-column wrap
//! handling lives here exactly once, driven by [`WrapPolicy`].

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crate::{DECAWM_OFF, DECAWM_ON, WrapPolicy};

// Opens every paint: synchronized-output begin, cursor hidden, SGR reset.
const FRAME_BEGIN: &[u8] = b"\x1b[?2026h\x1b[?25l\x1b[0m";
// Full-screen clear, emitted only when `clear_display` is set (resize).
const CLEAR_DISPLAY_SEQ: &[u8] = b"\x1b[2J";
// SGR reset: every emitted row opens with this; every paint closes with it.
const SGR_RESET: &[u8] = b"\x1b[0m";
// Erase to end of line with default background (issue #115 margin rule).
const ERASE_TO_EOL: &[u8] = b"\x1b[K";
// Cursor visibility sequences.
const CURSOR_HIDE_SEQ: &[u8] = b"\x1b[?25l";
const CURSOR_SHOW_SEQ: &[u8] = b"\x1b[?25h";
// Closes every paint: global SGR reset, then synchronized-output end. The
// reset guarantees a partial row can never leak styling onto the terminal.
const FRAME_END: &[u8] = b"\x1b[0m\x1b[?2026l";
// Frame buffer capacity reserve per cell (covers SGR/CUP overhead).
const RENDER_BUF_CELL_MULTIPLIER: usize = 3;
// Quiet period after the last committed paint before an idle settle
// repair may repaint (see `FrameCache::prepare_idle_settle`).
const SETTLE_QUIET: Duration = Duration::from_millis(100);

/// Normalized cell color, independent of the source grid's color type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Normalized cell style shared by every grid adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStyle {
    pub fg: FrameColor,
    pub bg: FrameColor,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub crossed_out: bool,
    pub hidden: bool,
}

/// One cell of a [`FrameGrid`]: glyph text, display width, and style.
pub struct FrameCell<'a> {
    pub symbol: &'a str,
    pub width: u16,
    pub style: FrameStyle,
}

/// Read-only cell grid consumed by [`render_frame`]. Adapters wrap each
/// source grid type (vt100 screen, ratatui buffer) so all paths emit
/// bytes through the one serializer in this module.
pub trait FrameGrid {
    /// Grid size as `(rows, cols)`.
    fn size(&self) -> (u16, u16);
    /// Cell at `(row, col)`, or `None` outside the grid.
    fn cell(&self, row: u16, col: u16) -> Option<FrameCell<'_>>;
    /// Raw cursor `(row, col)`. A column at or past the grid width
    /// signals a latched pending wrap (lazy-wrap hosts).
    fn cursor_position(&self) -> (u16, u16);
    /// Whether the cursor is hidden.
    fn hide_cursor(&self) -> bool;
}

/// Last-emitted paint snapshot for [`render_frame`].
///
/// Owned by the caller and threaded through every frame; never global,
/// so dropping it (session return, backend restart) forces a full
/// repaint on the next attach.
pub struct FrameCache {
    rows: u16,
    cols: u16,
    inner_rows: u16,
    inner_cols: u16,
    /// `row_hashes[row]` is the FxHash of the last-emitted payload of that
    /// target row (CUP prefix excluded). Comparison is one integer per row.
    row_hashes: Vec<u64>,
    /// Single reusable row-render buffer. The diff loop clears and reuses it
    /// for every row, so steady-state diffing performs zero allocations (the
    /// buffer grows once to the widest row).
    scratch: Vec<u8>,
    /// Accumulated CUP + row payloads for the current paint. Cleared and
    /// reused every frame, so frame assembly allocates nothing in steady
    /// state (capacity grows once to the largest paint).
    segments: Vec<u8>,
    /// Final frame bytes (header + segments + trailer). Cleared and reused
    /// every paint, like `segments`.
    frame_buf: Vec<u8>,
    /// Cursor position and visibility at the last paint; part of the diff key
    /// so cursor-only movement emits a minimal paint.
    last_cursor: ((u16, u16), bool),
    /// A non-settle paint committed under `EagerMargin` since the last
    /// settle repair (or `reset`); arms `prepare_idle_settle`.
    dirty_since_settle: bool,
    /// The next committed paint is a settle repair: it must not re-arm
    /// `dirty_since_settle`.
    settling: bool,
    /// When the last paint committed; gates settle repair on quiet.
    last_paint_at: Option<Instant>,
}

impl FrameCache {
    pub fn new() -> Self {
        Self {
            rows: 0,
            cols: 0,
            inner_rows: 0,
            inner_cols: 0,
            row_hashes: Vec::new(),
            scratch: Vec::new(),
            segments: Vec::new(),
            frame_buf: Vec::new(),
            last_cursor: ((0, 0), false),
            dirty_since_settle: false,
            settling: false,
            last_paint_at: None,
        }
    }

    /// Forget the last paint entirely: the next frame repaints fully.
    /// Used after lifecycle events that invalidate the host screen
    /// (enter alternate screen, repair clear).
    pub fn reset(&mut self) {
        self.rows = 0;
        self.cols = 0;
        self.inner_rows = 0;
        self.inner_cols = 0;
        self.row_hashes.clear();
        self.scratch.clear();
        self.segments.clear();
        self.frame_buf.clear();
        self.last_cursor = ((0, 0), false);
        self.dirty_since_settle = false;
        self.settling = false;
        self.last_paint_at = None;
    }

    /// Arm a one-shot settle repair when output has gone quiet.
    ///
    /// Eager-clear hosts only: a paint that landed mid-frame during a
    /// repaint flood can leave a row displaced on the host while the
    /// snapshot is correct, and the diff would then suppress its repair
    /// indefinitely. When at least [`SETTLE_QUIET`] elapsed since the
    /// last committed EagerMargin paint, forget the snapshot and mark
    /// the next paint as the settle repair (which does not re-arm).
    /// Returns `false` unconditionally for [`WrapPolicy::Lazy`] and
    /// whenever nothing is pending or output is still active, so idle
    /// ticks on lazy/SSH paths emit zero bytes. Callers invoke this on
    /// their idle cadence (headless tick, headed idle tick via
    /// `RenderTarget::settle_idle`); the quiet gate makes frequent
    /// calls harmless no-ops.
    pub fn prepare_idle_settle(&mut self, policy: WrapPolicy, now: Instant) -> bool {
        if !matches!(policy, WrapPolicy::EagerMargin) || !self.dirty_since_settle {
            return false;
        }
        let quiet = self
            .last_paint_at
            .is_some_and(|at| now.duration_since(at) >= SETTLE_QUIET);
        if !quiet {
            return false;
        }
        self.reset();
        self.settling = true;
        true
    }

    /// Remaining quiet time before a pending settle repair may run, or
    /// `None` when no repair is armed (Lazy policy, disarmed cache, or
    /// no committed paint yet). Event loops fold this into their poll
    /// timeout so they wake when the quiet window expires instead of
    /// sleeping past it.
    pub fn time_until_settle(&self, policy: WrapPolicy, now: Instant) -> Option<Duration> {
        if !matches!(policy, WrapPolicy::EagerMargin) || !self.dirty_since_settle {
            return None;
        }
        let at = self.last_paint_at?;
        let elapsed = now.checked_duration_since(at).unwrap_or_default();
        Some(SETTLE_QUIET.saturating_sub(elapsed))
    }

    /// Reset the snapshot for a `rows`-tall viewport. Explicitly `clear()`s
    /// and `resize()`s so geometry growth can never panic on out-of-bounds
    /// row access; the next paint repaints fully and repopulates the hashes.
    fn invalidate(&mut self, rows: u16) {
        self.row_hashes.clear();
        self.row_hashes.resize(rows as usize, 0);
        self.scratch.clear();
        self.last_cursor = ((0, 0), false);
    }
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::new()
    }
}

fn apply_sgr(out: &mut Vec<u8>, style: &FrameStyle) -> io::Result<()> {
    write!(out, "\x1b[0m")?;
    if style.bold {
        write!(out, "\x1b[1m")?;
    }
    if style.dim {
        write!(out, "\x1b[2m")?;
    }
    if style.italic {
        write!(out, "\x1b[3m")?;
    }
    if style.underline {
        write!(out, "\x1b[4m")?;
    }
    if style.inverse {
        write!(out, "\x1b[7m")?;
    }
    if style.crossed_out {
        write!(out, "\x1b[9m")?;
    }
    if style.hidden {
        write!(out, "\x1b[8m")?;
    }
    match style.fg {
        FrameColor::Indexed(i) => write!(out, "\x1b[38;5;{}m", i)?,
        FrameColor::Rgb(r, g, b) => write!(out, "\x1b[38;2;{};{};{}m", r, g, b)?,
        FrameColor::Default => {}
    }
    match style.bg {
        FrameColor::Indexed(i) => write!(out, "\x1b[48;5;{}m", i)?,
        FrameColor::Rgb(r, g, b) => write!(out, "\x1b[48;2;{};{};{}m", r, g, b)?,
        FrameColor::Default => {}
    }
    Ok(())
}

/// 64-bit FxHash over row bytes (same rotate-xor-multiply mixing as
/// `rustc-hash`'s `FxHasher`, dependency-free, stable-only constructs).
/// Non-cryptographic: it only compares self-rendered row payloads, so a
/// collision merely delays one row until the next full repaint (resize or
/// `clear_display`).
fn row_hash(bytes: &[u8]) -> u64 {
    const FX_MULT: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut hash: u64 = 0;
    let mut i = 0;
    while i + 8 <= bytes.len() {
        let word = u64::from_ne_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(FX_MULT);
        i += 8;
    }
    if i < bytes.len() {
        let mut padded = [0u8; 8];
        let mut j = 0;
        while i < bytes.len() {
            padded[j] = bytes[i];
            i += 1;
            j += 1;
        }
        hash = (hash.rotate_left(5) ^ u64::from_ne_bytes(padded)).wrapping_mul(FX_MULT);
    }
    hash
}

/// Render one target row's payload into `scratch` (no allocation; the caller
/// clears first). The row is self-contained: it opens with an SGR reset and
/// tracks style locally, so an isolated partial repaint can never inherit
/// stale SGR state from another frame. Truncation and margin clearing
/// follow issue #115 as before.
fn render_row_bytes<G: FrameGrid + ?Sized>(
    grid: &G,
    row: u16,
    render_cols: u16,
    cols: u16,
    eager_margin: bool,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    scratch.extend_from_slice(SGR_RESET);
    let mut active_style = FrameStyle::default();

    let mut col: u16 = 0;
    while col < render_cols {
        let cell_opt = grid.cell(row, col);
        let (contents, width) = match &cell_opt {
            Some(cell) => (cell.symbol, cell.width.max(1)),
            None => ("", 1),
        };

        // Margin sanitation: clear right margin before writing the cell that
        // touches or passes the right edge. Placing erase here (while the
        // cursor is still at col) avoids cursor-inclusive erasure of the cell.
        if col.saturating_add(width) >= render_cols {
            scratch.extend_from_slice(SGR_RESET);
            scratch.extend_from_slice(ERASE_TO_EOL);
            active_style = FrameStyle::default();
        }

        let style = cell_opt.map_or(FrameStyle::default(), |cell| cell.style);
        if style != active_style {
            apply_sgr(scratch, &style)?;
            active_style = style;
        }

        // Eager-margin hosts never print into the final column (see
        // [`WrapPolicy::EagerMargin`]); a wide glyph straddling the
        // margin boundary would occupy it, so it degrades to a space
        // and ends the row.
        let crosses_margin = eager_margin && col.saturating_add(width) > render_cols;
        if contents.is_empty() || crosses_margin {
            scratch.push(b' ');
        } else {
            scratch.extend_from_slice(contents.as_bytes());
        }

        col = if crosses_margin {
            render_cols
        } else {
            col.saturating_add(width)
        };
    }

    // Trailing margin clear, only when the target viewport extends past the
    // rendered content. The cursor moves strictly past the last content cell
    // (1-based column render_cols + 1; EL0 is cursor-inclusive, so clearing
    // at render_cols would erase the boundary character) and clears with
    // default background: the margin lies outside the inner application and
    // must never inherit content colors such as the PowerShell yellow from
    // issue #115.
    if render_cols < cols {
        write!(
            scratch,
            "\x1b[{};{}H",
            row.saturating_add(1),
            render_cols.saturating_add(1)
        )?;
        scratch.extend_from_slice(SGR_RESET);
        scratch.extend_from_slice(ERASE_TO_EOL);
        active_style = FrameStyle::default();
    }

    // The tracker is function-local; restore it to the wire state (default
    // attributes are active after the unconditional opening reset and any
    // resets above) so the final assert documents the invariant.
    if active_style != FrameStyle::default() {
        scratch.extend_from_slice(SGR_RESET);
        active_style = FrameStyle::default();
    }
    debug_assert_eq!(active_style, FrameStyle::default());
    Ok(())
}

/// Append cursor restoration with DECAWM pending-wrap reconstruction
/// (issue #115). `cursor_position()` is 0-based while CUP is 1-based. The
/// source grid latches pending-wrap only when the cursor reaches the grid
/// width (with DECAWM off the cursor clamps to the margin instead), so
/// reconstruction requires a genuine latch (cur_col >= grid cols) at full
/// width (render_cols == grid cols): a cursor parked inside a
/// truncated-away region is an ordinary position, not a latch. Every CUP
/// clears the latch in the receiver, so the latch is rebuilt by printing
/// into the final column with DECAWM on. SGR resets are non-motion
/// sequences and preserve the latch. DECAWM mode itself persists across
/// CUP, so the single ?7h below covers the reconstruction too. Callers
/// pass `reconstruct_pending_wrap: false` under [`WrapPolicy::EagerMargin`].
#[allow(clippy::too_many_arguments)]
fn append_cursor_trailer<G: FrameGrid + ?Sized>(
    buf: &mut Vec<u8>,
    grid: &G,
    inner_cols: u16,
    render_rows: u16,
    render_cols: u16,
    rows: u16,
    cols: u16,
    reconstruct_pending_wrap: bool,
    eager_margin: bool,
) -> io::Result<()> {
    buf.extend_from_slice(DECAWM_ON);
    buf.extend_from_slice(SGR_RESET);
    let (cur_row, cur_col) = grid.cursor_position();
    // Skip pending-wrap reconstruction on eager-wrap hosts to avoid wrapping/scrolling.
    if reconstruct_pending_wrap
        && cur_col >= inner_cols
        && render_cols == inner_cols
        && render_cols > 0
        && cur_row < render_rows
    {
        // Pending wrap: address the final column (1-based column == width),
        // then re-emit the boundary cell so the receiver latches
        // pending-wrap exactly like the source. When a double-width
        // character touches the margin, the glyph lives in the preceding
        // cell while the boundary cell is an empty continuation: re-emit
        // from the glyph cell, since printing a space over the continuation
        // would destroy the character. A genuinely blank boundary still
        // needs a printable byte to advance the state machine, so only then
        // fall back to a space.
        let boundary_col = render_cols.saturating_sub(1);
        let boundary = grid.cell(cur_row, boundary_col);
        let wide_start = if boundary_col > 0 {
            grid.cell(cur_row, boundary_col.saturating_sub(1))
        } else {
            None
        };
        let reemit_wide = matches!(
            (&boundary, &wide_start),
            (Some(boundary), Some(prev))
                if boundary.symbol.is_empty() && prev.width == 2
        );
        // emit_col is the 0-based column to position at; the CUP below
        // adds one for 1-based ANSI addressing, so the normal case lands
        // on 1-based render_cols (the final column) and the wide case on
        // 1-based render_cols - 1 (the glyph start cell).
        let (emit_col, emit_cell) = if reemit_wide {
            (boundary_col.saturating_sub(1), wide_start)
        } else {
            (boundary_col, boundary)
        };
        write!(
            buf,
            "\x1b[{};{}H",
            cur_row.saturating_add(1),
            emit_col.saturating_add(1)
        )?;
        let style = emit_cell
            .as_ref()
            .map_or(FrameStyle::default(), |cell| cell.style);
        if style != FrameStyle::default() {
            apply_sgr(buf, &style)?;
        }
        match emit_cell {
            Some(cell) if !cell.symbol.is_empty() => {
                buf.extend_from_slice(cell.symbol.as_bytes());
            }
            _ => {
                buf.push(b' ');
            }
        }
        // Terminate the re-emitted rendition: without this reset the
        // boundary cell attributes leak into all subsequent output, which is
        // the full-window color bleed from issue #115.
        buf.extend_from_slice(SGR_RESET);
    } else {
        let cup_row = cur_row.min(rows.saturating_sub(1));
        // EagerMargin leaves the final column blank, so the cursor
        // clamps to the last painted column instead of parking in the
        // erased margin.
        let cup_limit = if eager_margin {
            render_cols.saturating_sub(1)
        } else {
            cols.saturating_sub(1)
        };
        let cup_col = cur_col.min(cup_limit);
        write!(
            buf,
            "\x1b[{};{}H",
            cup_row.saturating_add(1),
            cup_col.saturating_add(1)
        )?;
    }
    Ok(())
}

/// Render one frame of `grid` to the attached terminal.
///
/// The frame is diffed against the last paint recorded in `cache`: only rows
/// whose rendered bytes changed are emitted, each self-contained (opens with
/// an SGR reset, tracks style locally) so a partial paint can never inherit
/// stale styling. Returns `true` when bytes were written, `false` when the
/// grid was unchanged and nothing was emitted (idle ticks cost zero wire
/// bytes). Geometry changes and `clear_display` repaint fully through the
/// same unified path. Every paint closes with a global SGR reset so no row
/// can leak styling onto the terminal (issue #400); margin, pending-wrap,
/// wide-char and truncation rules follow issue #115 as before. The whole
/// frame commits with a single `flush()`.
#[allow(clippy::too_many_arguments)]
pub fn render_frame<W: Write + ?Sized, G: FrameGrid + ?Sized>(
    out: &mut W,
    grid: &G,
    rows: u16,
    cols: u16,
    clear_display: bool,
    cache: &mut FrameCache,
    policy: WrapPolicy,
) -> io::Result<bool> {
    render_frame_at(
        out,
        grid,
        rows,
        cols,
        clear_display,
        cache,
        policy,
        Instant::now(),
    )
}

/// [`render_frame`] with an explicit commit timestamp. The timestamp
/// stamps the settle-repair quiet window (`last_paint_at`); production
/// callers use [`render_frame`], tests pass a fixed instant so the
/// settle state machine is scheduling-independent.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_frame_at<W: Write + ?Sized, G: FrameGrid + ?Sized>(
    out: &mut W,
    grid: &G,
    rows: u16,
    cols: u16,
    clear_display: bool,
    cache: &mut FrameCache,
    policy: WrapPolicy,
    now: Instant,
) -> io::Result<bool> {
    let reconstruct_pending_wrap = matches!(policy, WrapPolicy::Lazy);
    let eager_margin = matches!(policy, WrapPolicy::EagerMargin);

    // Truncate the inner grid to the target viewport (issue #115): when a
    // nested grid is wider than the outer window, emitting past the outer
    // width would clamp excess cells into the margin column of the receiving
    // parser and duplicate the boundary color there. Eager-margin hosts
    // additionally leave the final column unprinted (blanked by the
    // trailing erase in `render_row_bytes`), so no row enters pending
    // wrap on hosts that fail to clear it on CUP.
    let (inner_rows, inner_cols) = grid.size();
    let render_rows = inner_rows.min(rows);
    let render_cols = inner_cols.min(policy.usable_cols(cols));

    // A geometry change (target or inner) or an explicit clear invalidates the
    // snapshot: repaint everything through the same unified path below. An
    // empty cache (fresh `FrameCache::new()`) takes this path too, so the
    // first paint populates all hashes.
    let full = clear_display
        || cache.rows != rows
        || cache.cols != cols
        || cache.inner_rows != inner_rows
        || cache.inner_cols != inner_cols
        || cache.row_hashes.len() != rows as usize;
    if full {
        cache.invalidate(rows);
        cache.rows = rows;
        cache.cols = cols;
        cache.inner_rows = inner_rows;
        cache.inner_cols = inner_cols;
        // Reserve once per geometry: steady-state paints reuse the capacity.
        let frame_cap = (rows as usize)
            .saturating_mul(cols as usize)
            .saturating_mul(RENDER_BUF_CELL_MULTIPLIER);
        cache.segments.reserve(frame_cap);
        cache.frame_buf.reserve(frame_cap.saturating_add(128));
    }

    // Diff and accumulate in one pass over the reused scratch buffer into the
    // reused segments buffer: no per-row allocations and no retained
    // full-frame copy. `full` forces every row through (never compare against
    // the zeroed hashes, which a real payload could theoretically match).
    //
    // Paint bottom-to-top under EagerMargin (mid-frame paint guard,
    // microsoft/terminal #17270).
    cache.segments.clear();
    let mut render_one_row = |row: u16| -> io::Result<()> {
        cache.scratch.clear();
        if row < render_rows {
            render_row_bytes(
                grid,
                row,
                render_cols,
                cols,
                eager_margin,
                &mut cache.scratch,
            )?;
        } else {
            // Target rows with no grid content stay blank under default
            // attributes.
            cache.scratch.extend_from_slice(SGR_RESET);
            cache.scratch.extend_from_slice(ERASE_TO_EOL);
        }
        let hash = row_hash(&cache.scratch);
        if full || cache.row_hashes[row as usize] != hash {
            write!(cache.segments, "\x1b[{};1H", row.saturating_add(1))?;
            cache.segments.extend_from_slice(&cache.scratch);
            cache.row_hashes[row as usize] = hash;
        }
        Ok(())
    };
    if eager_margin {
        for row in (0..rows).rev() {
            render_one_row(row)?;
        }
    } else {
        for row in 0..rows {
            render_one_row(row)?;
        }
    }

    let cursor = (grid.cursor_position(), grid.hide_cursor());
    if cache.segments.is_empty() && cursor == cache.last_cursor {
        // Nothing changed: emit zero bytes so the 100 ms idle timer costs no
        // wire traffic and no allocation churn. `out` is untouched and no
        // flush occurs.
        cache.settling = false;
        return Ok(false);
    }

    cache.frame_buf.clear();
    cache.frame_buf.extend_from_slice(FRAME_BEGIN);
    if clear_display {
        cache.frame_buf.extend_from_slice(CLEAR_DISPLAY_SEQ);
    }
    cache.frame_buf.extend_from_slice(DECAWM_OFF);
    cache.frame_buf.extend_from_slice(&cache.segments);
    append_cursor_trailer(
        &mut cache.frame_buf,
        grid,
        inner_cols,
        render_rows,
        render_cols,
        rows,
        cols,
        reconstruct_pending_wrap,
        eager_margin,
    )?;
    if grid.hide_cursor() {
        cache.frame_buf.extend_from_slice(CURSOR_HIDE_SEQ);
    } else {
        cache.frame_buf.extend_from_slice(CURSOR_SHOW_SEQ);
    }
    cache.frame_buf.extend_from_slice(FRAME_END);

    cache.last_cursor = cursor;
    out.write_all(&cache.frame_buf)?;
    out.flush()?;
    cache.last_paint_at = Some(now);
    if cache.settling {
        cache.settling = false;
    } else if eager_margin {
        cache.dirty_since_settle = true;
    }
    Ok(true)
}

/// [`FrameGrid`] adapter over a ratatui [`ratatui::buffer::Buffer`]:
/// normalizes cell symbols, widths, and styles for [`render_frame`].
/// Behind the optional `ratatui` feature so headed (console) and
/// bench builds share this one adapter without coupling every
/// `term-wm-render` consumer to ratatui.
#[cfg(feature = "ratatui")]
pub struct BufferGrid<'a>(pub &'a ratatui::buffer::Buffer);

#[cfg(feature = "ratatui")]
fn buffer_color(color: ratatui::style::Color) -> FrameColor {
    use ratatui::style::Color;
    match color {
        Color::Reset => FrameColor::Default,
        Color::Black => FrameColor::Indexed(0),
        Color::Red => FrameColor::Indexed(1),
        Color::Green => FrameColor::Indexed(2),
        Color::Yellow => FrameColor::Indexed(3),
        Color::Blue => FrameColor::Indexed(4),
        Color::Magenta => FrameColor::Indexed(5),
        Color::Cyan => FrameColor::Indexed(6),
        Color::Gray => FrameColor::Indexed(7),
        Color::DarkGray => FrameColor::Indexed(8),
        Color::LightRed => FrameColor::Indexed(9),
        Color::LightGreen => FrameColor::Indexed(10),
        Color::LightYellow => FrameColor::Indexed(11),
        Color::LightBlue => FrameColor::Indexed(12),
        Color::LightMagenta => FrameColor::Indexed(13),
        Color::LightCyan => FrameColor::Indexed(14),
        Color::White => FrameColor::Indexed(15),
        Color::Rgb(r, g, b) => FrameColor::Rgb(r, g, b),
        Color::Indexed(i) => FrameColor::Indexed(i),
    }
}

#[cfg(feature = "ratatui")]
impl FrameGrid for BufferGrid<'_> {
    fn size(&self) -> (u16, u16) {
        (self.0.area.height, self.0.area.width)
    }

    fn cell(&self, row: u16, col: u16) -> Option<FrameCell<'_>> {
        let x = self.0.area.x.saturating_add(col);
        let y = self.0.area.y.saturating_add(row);
        let cell = self.0.cell((x, y))?;
        // Ratatui marks wide-grapheme continuation cells (and cells the
        // app explicitly skips) with `CellDiffOption::Skip`. Returning
        // `None` renders them as a blank default cell instead of
        // painting an orphaned continuation as a live glyph, matching
        // how the emitter handles empty cells everywhere else.
        if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
            return None;
        }
        let symbol = cell.symbol();
        let width = if symbol.is_empty() {
            1
        } else {
            unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16
        };
        let modifier = cell.modifier;
        Some(FrameCell {
            symbol,
            width,
            style: FrameStyle {
                fg: buffer_color(cell.fg),
                bg: buffer_color(cell.bg),
                bold: modifier.contains(ratatui::style::Modifier::BOLD),
                dim: modifier.contains(ratatui::style::Modifier::DIM),
                italic: modifier.contains(ratatui::style::Modifier::ITALIC),
                underline: modifier.contains(ratatui::style::Modifier::UNDERLINED),
                inverse: modifier.contains(ratatui::style::Modifier::REVERSED),
                crossed_out: modifier.contains(ratatui::style::Modifier::CROSSED_OUT),
                hidden: modifier.contains(ratatui::style::Modifier::HIDDEN),
            },
        })
    }

    fn cursor_position(&self) -> (u16, u16) {
        (0, 0)
    }

    fn hide_cursor(&self) -> bool {
        true
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Minimal ASCII grid for emitter tests.
    struct TestGrid {
        rows: Vec<String>,
        cursor: (u16, u16),
        hide_cursor: bool,
    }

    impl FrameGrid for TestGrid {
        fn size(&self) -> (u16, u16) {
            // Display width (char columns, wide chars counting 2), like
            // a real grid; ASCII rows are unaffected.
            let cols = self.rows.first().map_or(0, |row| {
                row.chars()
                    .map(|ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1) as u16)
                    .sum()
            });
            (self.rows.len() as u16, cols)
        }

        fn cell(&self, row: u16, col: u16) -> Option<FrameCell<'_>> {
            let text = self.rows.get(row as usize)?;
            // Display-column addressing: walk chars accumulating widths
            // so a wide glyph is returned at its starting column.
            let mut cur: u16 = 0;
            for (byte_idx, ch) in text.char_indices() {
                let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
                if cur == col {
                    return Some(FrameCell {
                        symbol: &text[byte_idx..byte_idx + ch.len_utf8()],
                        width: width.max(1),
                        style: FrameStyle::default(),
                    });
                }
                cur = cur.saturating_add(width);
                if cur > col {
                    return None; // continuation column of a wide glyph
                }
            }
            None
        }

        fn cursor_position(&self) -> (u16, u16) {
            self.cursor
        }

        fn hide_cursor(&self) -> bool {
            self.hide_cursor
        }
    }

    /// Writer that commits staged bytes only on `flush()` and counts flushes.
    #[derive(Clone, Default)]
    struct CountingWriter {
        staging: Arc<Mutex<Vec<u8>>>,
        flushed: Arc<Mutex<Vec<u8>>>,
        flushes: Arc<Mutex<usize>>,
    }

    impl CountingWriter {
        fn flushed(&self) -> Vec<u8> {
            self.flushed.lock().unwrap().clone()
        }

        fn pending(&self) -> Vec<u8> {
            self.staging.lock().unwrap().clone()
        }

        fn flush_count(&self) -> usize {
            *self.flushes.lock().unwrap()
        }
    }

    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.staging.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            *self.flushes.lock().unwrap() += 1;
            self.flushed
                .lock()
                .unwrap()
                .append(&mut self.staging.lock().unwrap());
            Ok(())
        }
    }

    fn grid(rows: &[&str], cursor: (u16, u16)) -> TestGrid {
        TestGrid {
            rows: rows.iter().map(|row| (*row).to_string()).collect(),
            cursor,
            hide_cursor: true,
        }
    }

    #[test]
    fn eager_margin_never_prints_final_column() {
        // Eager-margin hosts paint at most cols - 1 columns: final
        // column glyphs (D, H) never print, the final column is blanked
        // by erase-to-EOL inside each row segment instead, and segments
        // emit bottom-to-top (row 1 before row 0). No row enters the
        // pending-wrap state these hosts fail to clear on CUP.
        let grid = grid(&["ABCD", "EFGH"], (0, 0));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        let painted = render_frame(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
        )
        .unwrap();
        assert!(painted);
        let bytes = writer.flushed();
        let text = String::from_utf8_lossy(&bytes);
        // Margin sanitation splits each payload (erase, then the last
        // painted glyph), so ABC/EFG never appear contiguously; the
        // last painted glyph is instead followed by the margin CUP.
        assert!(
            bytes.windows(b"AB".len()).any(|w| w == b"AB"),
            "row 0 margin-limited payload must print: {text:?}"
        );
        assert!(
            bytes.windows(b"EF".len()).any(|w| w == b"EF"),
            "row 1 margin-limited payload must print: {text:?}"
        );
        assert!(
            bytes
                .windows(b"C\x1b[1;4H".len())
                .any(|w| w == b"C\x1b[1;4H"),
            "row 0 last painted glyph must print before the margin erase: {text:?}"
        );
        assert!(
            bytes
                .windows(b"G\x1b[2;4H".len())
                .any(|w| w == b"G\x1b[2;4H"),
            "row 1 last painted glyph must print before the margin erase: {text:?}"
        );
        assert!(
            !bytes.windows(b"ABCD".len()).any(|w| w == b"ABCD"),
            "row 0 final column glyph must never print: {text:?}"
        );
        assert!(
            !bytes.windows(b"EFGH".len()).any(|w| w == b"EFGH"),
            "row 1 final column glyph must never print: {text:?}"
        );
        assert!(
            !bytes.contains(&b'D'),
            "no final column glyph or CSI D may appear: {text:?}"
        );
        assert!(
            !bytes.contains(&b'\r'),
            "no carriage return may appear: {text:?}"
        );
        for row_cup in [
            b"\x1b[1;4H\x1b[0m\x1b[K".as_slice(),
            b"\x1b[2;4H\x1b[0m\x1b[K".as_slice(),
        ] {
            assert!(
                bytes.windows(row_cup.len()).any(|w| w == row_cup),
                "final column must be erased in place, not printed: {text:?}"
            );
        }
        let row2_cup = bytes
            .windows(b"\x1b[2;1H".len())
            .position(|w| w == b"\x1b[2;1H")
            .expect("row 2 CUP");
        let row1_cup = bytes
            .windows(b"\x1b[1;1H".len())
            .position(|w| w == b"\x1b[1;1H")
            .expect("row 1 CUP");
        let e_pos = bytes.windows(1).position(|w| w == b"E").expect("E glyph");
        let g_pos = bytes.windows(1).position(|w| w == b"G").expect("G glyph");
        // Bottom-to-top: row 1's segment lands before row 0's segment, so
        // the buffer cursor never rests at the start of the row below a
        // just-filled row when a paint lands mid-frame.
        assert!(
            row2_cup < e_pos && e_pos < g_pos && g_pos < row1_cup,
            "eager-margin segments must emit bottom-to-top: {text:?}"
        );
        assert_eq!(writer.flush_count(), 1, "one frame, one flush");
        assert!(writer.pending().is_empty(), "no bytes left unflushed");
    }

    #[test]
    fn eager_margin_emits_no_backward_step_on_narrower_rows() {
        // Content narrower than the target never touches the final
        // column of the terminal, so no backward step may appear.
        let grid = grid(&["AB", "EF"], (0, 0));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        render_frame(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
        )
        .unwrap();
        let bytes = writer.flushed();
        assert!(
            !bytes.windows(b"\x1b[D".len()).any(|w| w == b"\x1b[D"),
            "no final-column write, no backward step: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !bytes.contains(&b'\r'),
            "no wrap-clearing bytes may leak on narrower rows: {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    #[test]
    fn eager_margin_wide_glyph_crossing_margin_degrades_to_space() {
        // Width-2 glyph at col 2 on a 1x4 grid (render_cols == 3): it
        // would occupy the final column, so it degrades to a space in
        // the last painted column and the row ends; the final column
        // is erased, never printed into.
        let grid = grid(&["AB\u{4e2d}"], (0, 0));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        let painted = render_frame(
            &mut writer,
            &grid,
            1,
            4,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
        )
        .unwrap();
        assert!(painted);
        let bytes = writer.flushed();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !bytes
                .windows("\u{4e2d}".len())
                .any(|w| w == "\u{4e2d}".as_bytes()),
            "wide glyph crossing the margin must never print: {text:?}"
        );
        assert!(
            bytes
                .windows(b"\x1b[K \x1b[1;4H\x1b[0m\x1b[K".len())
                .any(|w| w == b"\x1b[K \x1b[1;4H\x1b[0m\x1b[K"),
            "space must fill the last painted column, then erase the final column: {text:?}"
        );
    }

    #[test]
    fn eager_margin_single_column_terminal_paints_nothing() {
        // cols == 1 gives render_cols == 0: the row loop never runs,
        // zero printable glyphs are emitted, and only the trailing
        // erase of the sole column appears.
        let grid = grid(&["A"], (0, 0));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        let painted = render_frame(
            &mut writer,
            &grid,
            1,
            1,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
        )
        .unwrap();
        assert!(painted);
        let bytes = writer.flushed();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !bytes.contains(&b'A'),
            "no printable glyph may appear on a 1-column eager-margin terminal: {text:?}"
        );
        assert!(
            bytes
                .windows(b"\x1b[1;1H\x1b[0m\x1b[K".len())
                .any(|w| w == b"\x1b[1;1H\x1b[0m\x1b[K"),
            "the sole column must be erased in place: {text:?}"
        );
    }

    #[test]
    fn eager_margin_idle_settle_repaints_once_after_quiet() {
        // Fixed clock throughout: every stamp and query derives from
        // t0, so scheduling cannot skew the quiet window.
        let grid = grid(&["ABCD", "EFGH"], (0, 0));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        let t0 = Instant::now();
        let painted = render_frame_at(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
            t0,
        )
        .unwrap();
        assert!(painted);
        // Wake-up deadline: exactly the remaining quiet window.
        assert_eq!(
            cache.time_until_settle(WrapPolicy::EagerMargin, t0 + Duration::from_millis(10)),
            Some(Duration::from_millis(90))
        );
        assert_eq!(
            cache.time_until_settle(WrapPolicy::Lazy, t0 + Duration::from_millis(10)),
            None
        );
        // Output still active: no settle yet.
        assert!(
            !cache.prepare_idle_settle(WrapPolicy::EagerMargin, t0 + Duration::from_millis(10))
        );
        // Quiet past the settle window: armed exactly once.
        assert!(
            cache.prepare_idle_settle(WrapPolicy::EagerMargin, t0 + Duration::from_millis(500))
        );
        let before = writer.flushed().len();
        let painted = render_frame_at(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
            t0 + Duration::from_millis(500),
        )
        .unwrap();
        assert!(painted, "settle paint must repaint every row");
        assert!(writer.flushed().len() > before);
        // The settle paint consumed the repair: no deadline remains, a
        // second idle settle arms nothing, zero bytes are emitted.
        assert_eq!(
            cache.time_until_settle(WrapPolicy::EagerMargin, t0 + Duration::from_secs(60)),
            None
        );
        assert!(!cache.prepare_idle_settle(WrapPolicy::EagerMargin, t0 + Duration::from_secs(60)));
        let before = writer.flushed().len();
        let painted = render_frame_at(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::EagerMargin,
            t0 + Duration::from_secs(60),
        )
        .unwrap();
        assert!(!painted, "unchanged grid after settle must emit nothing");
        assert_eq!(writer.flushed().len(), before);
    }

    #[test]
    fn lazy_idle_settle_never_repaints() {
        let grid = grid(&["ABCD", "EFGH"], (0, 0));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        let t0 = Instant::now();
        let painted = render_frame_at(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::Lazy,
            t0,
        )
        .unwrap();
        assert!(painted);
        // Lazy paints never arm settle repair, on either policy query.
        assert_eq!(
            cache.time_until_settle(WrapPolicy::EagerMargin, t0 + Duration::from_millis(10)),
            None
        );
        assert!(!cache.prepare_idle_settle(WrapPolicy::Lazy, t0 + Duration::from_secs(60)));
        assert!(!cache.prepare_idle_settle(WrapPolicy::EagerMargin, t0 + Duration::from_secs(60)));
        let before = writer.flushed().len();
        let painted = render_frame_at(
            &mut writer,
            &grid,
            2,
            4,
            false,
            &mut cache,
            WrapPolicy::Lazy,
            t0 + Duration::from_secs(60),
        )
        .unwrap();
        assert!(!painted, "unchanged grid must emit nothing");
        assert_eq!(writer.flushed().len(), before);
    }

    #[test]
    fn cache_invalidate_resizes_for_growth() {
        let mut cache = FrameCache::new();
        cache.invalidate(2);
        assert_eq!(cache.row_hashes.len(), 2);
        cache.invalidate(6);
        assert_eq!(
            cache.row_hashes.len(),
            6,
            "growth must resize without panicking"
        );
        cache.invalidate(1);
        assert_eq!(cache.row_hashes.len(), 1);
        cache.reset();
        assert!(cache.row_hashes.is_empty(), "reset must forget the paint");
    }

    #[test]
    fn lazy_policy_reconstructs_pending_wrap_without_clearing() {
        // Cursor latched at col == cols: the trailer re-prints the
        // boundary cell; no CUB clearing sequence is emitted.
        let grid = grid(&["ABCD"], (0, 4));
        let mut writer = CountingWriter::default();
        let mut cache = FrameCache::new();
        render_frame(
            &mut writer,
            &grid,
            1,
            4,
            false,
            &mut cache,
            WrapPolicy::Lazy,
        )
        .unwrap();
        let bytes = writer.flushed();
        assert!(
            !bytes.windows(b"\x1b[D".len()).any(|w| w == b"\x1b[D"),
            "lazy policy must not emit the backward clearing step: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            bytes.windows(b"\x1b[1;4H".len()).any(|w| w == b"\x1b[1;4H"),
            "trailer must CUP to the final column to rebuild the latch: {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(all(test, feature = "ratatui"))]
mod buffer_grid_tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};

    #[test]
    fn buffer_grid_maps_colors_and_modifiers() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        {
            let a = buffer.cell_mut((0, 0)).expect("cell a");
            a.set_symbol("A");
            a.fg = Color::Red;
            a.bg = Color::Indexed(42);
            a.modifier = Modifier::BOLD
                | Modifier::DIM
                | Modifier::ITALIC
                | Modifier::UNDERLINED
                | Modifier::REVERSED
                | Modifier::CROSSED_OUT
                | Modifier::HIDDEN;
            let b = buffer.cell_mut((1, 0)).expect("cell b");
            b.set_symbol("B");
            b.fg = Color::Rgb(1, 2, 3);
            b.bg = Color::Blue;
        }
        let grid = BufferGrid(&buffer);
        let a = grid.cell(0, 0).expect("grid cell a");
        assert_eq!(
            a.style.fg,
            FrameColor::Indexed(1),
            "named red must map to indexed 1"
        );
        assert_eq!(
            a.style.bg,
            FrameColor::Indexed(42),
            "indexed bg must pass through"
        );
        assert!(
            a.style.bold
                && a.style.dim
                && a.style.italic
                && a.style.underline
                && a.style.inverse
                && a.style.crossed_out
                && a.style.hidden,
            "every modifier bit must map: {:?}",
            a.style
        );
        let b = grid.cell(0, 1).expect("grid cell b");
        assert_eq!(
            b.style.fg,
            FrameColor::Rgb(1, 2, 3),
            "RGB fg must pass through"
        );
        assert_eq!(
            b.style.bg,
            FrameColor::Indexed(4),
            "named blue must map to indexed 4"
        );
    }

    #[test]
    fn buffer_grid_skip_cells_are_none_and_stale_glyphs_never_emit() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer.cell_mut((0, 0)).expect("cell x").set_symbol("X");
        let stale = buffer.cell_mut((1, 0)).expect("cell stale");
        stale.set_symbol("Y");
        stale.set_diff_option(ratatui::buffer::CellDiffOption::Skip);

        let grid = BufferGrid(&buffer);
        assert!(
            grid.cell(0, 1).is_none(),
            "skipped continuation cells must surface as None"
        );

        let mut out: Vec<u8> = Vec::new();
        let mut cache = FrameCache::new();
        render_frame(&mut out, &grid, 1, 2, false, &mut cache, WrapPolicy::Lazy).unwrap();
        assert!(
            out.windows(1).any(|w| w == b"X"),
            "live glyph must emit: {:?}",
            String::from_utf8_lossy(&out)
        );
        assert!(
            !out.windows(1).any(|w| w == b"Y"),
            "stale skipped glyph must never emit: {:?}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn buffer_grid_nonzero_area_offset_maps_relative_coordinates() {
        let area = Rect::new(3, 2, 4, 2);
        let mut buffer = Buffer::empty(area);
        buffer.set_string(3, 2, "AB", ratatui::style::Style::default());
        buffer.set_string(6, 3, "Z", ratatui::style::Style::default());

        let grid = BufferGrid(&buffer);
        assert_eq!(grid.size(), (2, 4), "size is (height, width) of the area");
        assert_eq!(grid.cell(0, 0).expect("origin cell").symbol, "A");
        assert_eq!(grid.cell(0, 1).expect("second cell").symbol, "B");
        assert_eq!(
            grid.cell(1, 3).expect("offset last cell").symbol,
            "Z",
            "(row, col) must map to (area.y + row, area.x + col)"
        );
    }
}
