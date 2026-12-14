//! Flushes a [`TuiBuffer`] to a terminal (or any [`io::Write`] target) using
//! ratatui's cell diff and crossterm backend.
//!
//! [`TuiFrameRenderer`] keeps the previously drawn buffer and, on each draw,
//! asks ratatui's [`Buffer::diff`](TuiBuffer::diff) for the cells that changed
//! since the last frame and writes them through ratatui's [`CrosstermBackend`]
//! (which emits the minimal cursor-move + SGR + print sequence for each run).
//!
//! The first frame, and any frame whose dimensions differ from the previous one
//! (a resize), is painted in full: the screen is cleared and every non-blank
//! cell redrawn. Clearing is required for correctness because a terminal keeps
//! its old contents across a resize while the text reflows to a new width — a
//! plain diff would leave stale fragments behind. To keep that clear + repaint
//! from flickering, the whole frame is wrapped in a terminal *synchronized
//! update*, so a supporting terminal presents the cleared-and-repainted frame
//! atomically and never shows the blank intermediate state.
//!
//! Because it writes to a generic writer, it is exercised headlessly against an
//! in-memory buffer in tests rather than requiring a real tty.

use std::io::{self, Write};

use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::CellWidth;
use ratatui::crossterm::queue;
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::layout::Position;
use ratatui::style::Color;

use crate::elements::tui::TuiBuffer;

/// Levels of the 6x6x6 color cube in the xterm 256-color palette (indices 16..=231).
const XTERM_CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// Renders successive [`TuiBuffer`]s to a writer, emitting only the per-frame
/// diff. Construct one per output target and reuse it across frames so it can
/// track the previously painted buffer.
pub struct TuiFrameRenderer {
    previous_buffer: Option<TuiBuffer>,
    /// When false, RGB colors are mapped to the nearest xterm 256-color palette entry, since
    /// terminals without 24-bit color support silently drop RGB SGR sequences.
    truecolor: bool,
}

impl TuiFrameRenderer {
    pub fn new() -> Self {
        Self {
            previous_buffer: None,
            truecolor: true,
        }
    }

    pub fn with_truecolor(mut self, truecolor: bool) -> Self {
        self.truecolor = truecolor;
        self
    }

    /// Forgets the previously drawn buffer so the next [`draw`](Self::draw)
    /// repaints the whole frame (e.g. after the host terminal was cleared by
    /// something outside the renderer).
    pub fn reset(&mut self) {
        self.previous_buffer = None;
    }

    /// Draws `buffer` to `writer`, emitting either a full repaint (first frame
    /// or a size change) or just the cells that differ from the previous frame,
    /// then positions or hides the cursor and flushes. The whole frame is
    /// wrapped in a synchronized update so it is applied atomically.
    pub fn draw<W: Write>(
        &mut self,
        writer: &mut W,
        buffer: &TuiBuffer,
        cursor_position: Option<(u16, u16)>,
    ) -> io::Result<()> {
        let downsampled;
        let buffer = if self.truecolor {
            buffer
        } else {
            downsampled = downsample_to_256_colors(buffer);
            &downsampled
        };
        let mut backend = CrosstermBackend::new(writer);

        // Group the whole frame into one synchronized update so the terminal
        // applies it atomically — in particular, the clear + repaint on a
        // resize is presented as a single frame, never as a visible blank.
        queue!(backend, BeginSynchronizedUpdate)?;

        // First frame or a size change: clear, then diff against a blank buffer
        // of the new size. The clear overwrites the stale contents the terminal
        // keeps across a resize (the text reflows to a new width), which a plain
        // diff against the previous frame could not do.
        let repaint = self
            .previous_buffer
            .as_ref()
            .is_none_or(|previous| previous.area != buffer.area);
        let baseline = if repaint {
            backend.clear()?;
            TuiBuffer::empty(buffer.area)
        } else {
            self.previous_buffer
                .take()
                .expect("previous buffer present when not repainting")
        };

        // Paint continuation cells before each changed wide grapheme. Ratatui
        // omits style-only continuation diffs, while painting them afterward
        // can shift following cells or erase the grapheme. Keeping the wide
        // grapheme in its own batch also gives following cells a fresh MoveTo.
        let diff: Vec<_> = baseline.diff(buffer);
        let mut batch_start = 0;
        let mut index = 0;
        while index < diff.len() {
            let (wide_x, wide_y, cell) = diff[index];
            let wide_width = cell.cell_width();
            if wide_width <= 1 {
                index += 1;
                continue;
            }

            if batch_start < index {
                backend.draw(diff[batch_start..index].iter().copied())?;
            }

            let trailing_diff_end = index
                + 1
                + diff[index + 1..]
                    .iter()
                    .take_while(|(x, y, _)| *y == wide_y && *x < wide_x.saturating_add(wide_width))
                    .count();
            let trailing_cell_end = wide_x
                .saturating_add(wide_width)
                .min(buffer.area.x.saturating_add(buffer.area.width));
            if wide_x.saturating_add(1) < trailing_cell_end {
                backend.draw(
                    (wide_x.saturating_add(1)..trailing_cell_end)
                        .map(|x| (x, wide_y, &buffer[(x, wide_y)])),
                )?;
            }
            backend.draw(diff[index..=index].iter().copied())?;

            index = trailing_diff_end;
            batch_start = index;
        }
        if batch_start < diff.len() {
            backend.draw(diff[batch_start..].iter().copied())?;
        }

        match cursor_position {
            Some((x, y)) => {
                backend.set_cursor_position(Position::new(x, y))?;
                backend.show_cursor()?;
            }
            None => backend.hide_cursor()?,
        }

        queue!(backend, EndSynchronizedUpdate)?;
        Backend::flush(&mut backend)?;
        self.previous_buffer = Some(buffer.clone());
        Ok(())
    }
}

/// Whether the host terminal advertises 24-bit color. `WARP_TUI_TRUECOLOR=0|1` overrides the
/// detection, because `COLORTERM` is often not forwarded over SSH.
pub fn terminal_supports_truecolor() -> bool {
    if let Ok(value) = std::env::var("WARP_TUI_TRUECOLOR") {
        return !matches!(value.trim(), "0" | "false" | "no" | "off");
    }
    let colorterm = std::env::var("COLORTERM").unwrap_or_default();
    let term = std::env::var("TERM").unwrap_or_default();
    matches!(colorterm.trim(), "truecolor" | "24bit") || term.contains("direct")
}

fn downsample_to_256_colors(buffer: &TuiBuffer) -> TuiBuffer {
    let mut downsampled = buffer.clone();
    for cell in &mut downsampled.content {
        cell.fg = to_256_color(cell.fg);
        cell.bg = to_256_color(cell.bg);
    }
    downsampled
}

fn to_256_color(color: Color) -> Color {
    match color {
        Color::Rgb(r, g, b) => Color::Indexed(rgb_to_xterm_256(r, g, b)),
        other => other,
    }
}

/// Picks the closer of the nearest color-cube entry and the nearest grayscale-ramp entry
/// (indices 232..=255, levels 8 + 10 * i).
pub(crate) fn rgb_to_xterm_256(r: u8, g: u8, b: u8) -> u8 {
    let nearest_cube_index = |value: u8| {
        XTERM_CUBE_LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, level)| level.abs_diff(value))
            .map_or(0, |(index, _)| index as u8)
    };
    let (ri, gi, bi) = (
        nearest_cube_index(r),
        nearest_cube_index(g),
        nearest_cube_index(b),
    );
    let cube_rgb = (
        XTERM_CUBE_LEVELS[ri as usize],
        XTERM_CUBE_LEVELS[gi as usize],
        XTERM_CUBE_LEVELS[bi as usize],
    );

    let average = (u16::from(r) + u16::from(g) + u16::from(b)) / 3;
    let gray_index = (average.saturating_sub(3) / 10).min(23) as u8;
    let gray_level = 8 + 10 * gray_index;

    let distance = |(cr, cg, cb): (u8, u8, u8)| {
        let d = |a: u8, b: u8| u32::from(a.abs_diff(b)).pow(2);
        d(cr, r) + d(cg, g) + d(cb, b)
    };
    if distance((gray_level, gray_level, gray_level)) < distance(cube_rgb) {
        232 + gray_index
    } else {
        16 + 36 * ri + 6 * gi + bi
    }
}

impl Default for TuiFrameRenderer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "renderer_tests.rs"]
mod tests;
