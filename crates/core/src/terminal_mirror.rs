//! Headless terminal and bounded active-screen redraw for the Rust port.

use std::fmt::{self, Write};
use std::time::Instant;

use alacritty_terminal::{
    event::VoidListener,
    grid::{Dimensions, Grid},
    index::{Column, Line},
    term::{
        Config, Term, TermMode,
        cell::{Cell, Flags},
    },
    vte::ansi::{Color, NamedColor, Processor},
};

use crate::terminal::dimensions;

mod boundary;
mod screen;
use boundary::Boundary;
use screen::Screen;

const SCROLLBACK: usize = 5000;
const MAX_REDRAW_BYTES: usize = 4_000_000;
// VTE's std parser stores an OSC payload in a Vec. Bound the incomplete
// sequence before it can grow with an unterminated remote control string.
const MAX_INCOMPLETE_BYTES: usize = 4096;

struct Size(usize, usize);

impl Size {
    fn new(cols: u16, rows: u16) -> Self {
        let size = dimensions(cols, rows);
        Self(size.cols.into(), size.rows.into())
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.1
    }
    fn screen_lines(&self) -> usize {
        self.1
    }
    fn columns(&self) -> usize {
        self.0
    }
}

pub struct Mirror {
    term: Term<VoidListener>,
    primary: Option<Grid<Cell>>,
    parser: Processor,
    boundary: Boundary,
    sequence: u64,
    resnapshot: bool,
}

#[derive(Debug)]
pub struct Redraw {
    pub text: String,
    pub sequence: u64,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RedrawError {
    IncompleteOutput,
    TooLarge,
}

impl fmt::Display for RedrawError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::IncompleteOutput => "Waiting for a complete terminal output boundary",
            Self::TooLarge => "Terminal redraw exceeds the configured size limit",
        })
    }
}
impl std::error::Error for RedrawError {}

impl Mirror {
    pub fn new(cols: u16, rows: u16) -> Self {
        let config = Config {
            scrolling_history: SCROLLBACK,
            osc52: alacritty_terminal::term::Osc52::Disabled,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &Size::new(cols, rows), VoidListener),
            primary: None,
            parser: Processor::new(),
            boundary: Boundary::default(),
            sequence: 0,
            resnapshot: false,
        }
    }

    /// The sequence counts PTY chunks, not redraws. The caller serializes feed,
    /// resize and subscription admission on the same owner task.
    pub fn feed(&mut self, bytes: &[u8]) -> u64 {
        if !bytes.is_empty() {
            // A dropped sequence invalidates the current display. Drop output
            // until the fresh snapshot is taken, rather than parsing the
            // continuation of an unterminated control string as ground text.
            if self.resnapshot {
                self.sequence += 1;
                return self.sequence;
            }
            self.flush_expired_sync(Instant::now());
            let mut offset = 0;
            while offset < bytes.len() {
                // At the limit, drop the rest of this feed and ask subscribers
                // to resnapshot. The next parser starts at a clean boundary;
                // no incomplete payload is retained across that reset.
                if !self.boundary.complete() && self.boundary.pending_bytes >= MAX_INCOMPLETE_BYTES
                {
                    self.drop_incomplete();
                    break;
                }
                let room = if self.boundary.complete() {
                    MAX_INCOMPLETE_BYTES
                } else {
                    MAX_INCOMPLETE_BYTES - self.boundary.pending_bytes
                };
                let end = offset + (bytes.len() - offset).min(room);
                self.parser.advance(
                    &mut Screen {
                        term: &mut self.term,
                        primary: &mut self.primary,
                    },
                    &bytes[offset..end],
                );
                self.boundary.observe(&bytes[offset..end]);
                offset = end;
                if !self.boundary.complete() && self.boundary.pending_bytes >= MAX_INCOMPLETE_BYTES
                {
                    self.drop_incomplete();
                    break;
                }
            }
            self.sequence += 1;
        }
        self.sequence
    }

    fn drop_incomplete(&mut self) {
        // ponytail: reset the display on overflow; a lossless bounded discard
        // parser is needed if pathological controls must preserve the grid.
        let (cols, rows) = self.dimensions();
        self.reset(cols, rows);
        self.resnapshot = true;
    }

    pub(crate) fn needs_resnapshot(&self) -> bool {
        self.resnapshot
    }

    pub(crate) fn dimensions(&self) -> (u16, u16) {
        let grid = self.term.grid();
        (grid.columns() as u16, grid.screen_lines() as u16)
    }

    /// A replacement PTY starts a new screen and parser, but subscribers
    /// still observe the same ordered stream of chunks.
    pub(crate) fn reset(&mut self, cols: u16, rows: u16) {
        *self = Self {
            sequence: self.sequence,
            ..Self::new(cols, rows)
        };
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let size = Size::new(cols, rows);
        if let Some(primary) = &mut self.primary {
            primary.resize(true, size.screen_lines(), size.columns());
        }
        self.term.resize(size);
    }

    fn flush_expired_sync(&mut self, now: Instant) {
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| deadline <= now)
        {
            self.parser.stop_sync(&mut Screen {
                term: &mut self.term,
                primary: &mut self.primary,
            });
        }
    }

    /// Paints both buffers, the active cursor and retained scrollback into a fresh emulator.
    /// Retry after new output or a synchronized-update timeout on IncompleteOutput.
    pub fn redraw(&mut self) -> Result<Redraw, RedrawError> {
        self.redraw_at(Instant::now())
    }

    fn redraw_at(&mut self, now: Instant) -> Result<Redraw, RedrawError> {
        self.paint(now, true)
    }

    pub(crate) fn viewport(&mut self) -> Result<Redraw, RedrawError> {
        self.paint(Instant::now(), false)
    }

    fn paint(&mut self, now: Instant, history: bool) -> Result<Redraw, RedrawError> {
        // Consume the drop barrier only when a fresh snapshot is admitted.
        self.resnapshot = false;
        self.flush_expired_sync(now);
        if !self.boundary.complete() || self.parser.sync_timeout().sync_timeout().is_some() {
            return Err(RedrawError::IncompleteOutput);
        }
        let grid = self.term.grid();
        let mode = *self.term.mode();
        let mut text = String::new();
        let line_wrap = mode.contains(TermMode::LINE_WRAP);
        if let Some(primary) = &self.primary {
            write_grid(&mut text, primary, line_wrap, history)?;
            // Let the display terminal save the reconstructed primary cursor.
            // Its alternate cursor initially inherits that position and style.
            text.push_str("\x1b[?1049h\x1b[0m\x1b[H");
        }
        write_grid(&mut text, grid, line_wrap, history)?;
        for (flag, sequence) in [
            (TermMode::APP_CURSOR, "\x1b[?1h"),
            (TermMode::APP_KEYPAD, "\x1b="),
            (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h"),
            (TermMode::MOUSE_DRAG, "\x1b[?1002h"),
            (TermMode::MOUSE_MOTION, "\x1b[?1003h"),
            (TermMode::UTF8_MOUSE, "\x1b[?1005h"),
            (TermMode::SGR_MOUSE, "\x1b[?1006h"),
            (TermMode::FOCUS_IN_OUT, "\x1b[?1004h"),
            (TermMode::BRACKETED_PASTE, "\x1b[?2004h"),
            (TermMode::INSERT, "\x1b[4h"),
            (TermMode::LINE_FEED_NEW_LINE, "\x1b[20h"),
        ] {
            if mode.contains(flag) {
                text.push_str(sequence);
            }
        }
        if !mode.contains(TermMode::SHOW_CURSOR) {
            text.push_str("\x1b[?25l");
        }
        if !mode.contains(TermMode::LINE_WRAP) {
            text.push_str("\x1b[?7l");
        }
        if !mode.contains(TermMode::ALTERNATE_SCROLL) {
            text.push_str("\x1b[?1007l");
        }
        if text.len() > MAX_REDRAW_BYTES {
            return Err(RedrawError::TooLarge);
        }
        Ok(Redraw {
            text,
            sequence: self.sequence,
            cols: grid.columns() as u16,
            rows: grid.screen_lines() as u16,
        })
    }
}

fn write_grid(
    text: &mut String,
    grid: &Grid<Cell>,
    line_wrap: bool,
    history: bool,
) -> Result<(), RedrawError> {
    let default = Cell::default();
    let default_style = Style::from(&default);
    let mut style = Style::from(&default);
    let last_line = grid.screen_lines() as i32 - 1;
    let width = grid.columns();
    let mut continuation = false;
    // Streaming complete lines through the display is what creates real
    // browser scrollback. A soft-wrap must wrap naturally, not via CRLF.
    let first_line = if history {
        -(grid.history_size() as i32)
    } else {
        0
    };
    for line in first_line..=last_line {
        let row = &grid[Line(line)];
        let edge = &row[Column(width - 1)];
        let soft_wrap = edge.flags.contains(Flags::WRAPLINE);
        let printed = if soft_wrap && edge.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            // Wrapping a wide glyph in the next row creates this spacer itself.
            width - 1
        } else {
            let used = (0..width)
                .rfind(|&col| row[Column(col)] != default)
                .map_or(0, |i| i + 1);
            used.max(usize::from(continuation))
        };
        for col in 0..printed {
            write_cell(text, &row[Column(col)], &mut style)?;
        }
        if !soft_wrap {
            if style != default_style {
                default_style.write_to(text);
                style = Style::from(&default);
            }
            if printed < width {
                text.push_str("\x1b[K");
            }
            if line != last_line {
                text.push_str("\r\n");
            }
        }
        continuation = soft_wrap;
        if text.len() > MAX_REDRAW_BYTES {
            return Err(RedrawError::TooLarge);
        }
    }

    let cursor = &grid.cursor;
    let point = cursor.point;
    let mut column = point.column.0;
    let pending_wrap = line_wrap && cursor.input_needs_wrap && column == width - 1;
    if pending_wrap && grid[point].flags.contains(Flags::WIDE_CHAR_SPACER) {
        column -= 1;
    }
    write!(text, "\x1b[{};{}H", point.line.0 + 1, column + 1).unwrap();
    if pending_wrap {
        // Explicit cursor moves clear the pending wrap in the display terminal.
        // Paint the edge cell again so its next printable character wraps.
        write_cell(
            text,
            &grid[alacritty_terminal::index::Point::new(point.line, Column(column))],
            &mut style,
        )?;
    }
    Style::from(&cursor.template).write_to(text);
    Ok(())
}

fn write_cell(text: &mut String, cell: &Cell, style: &mut Style) -> Result<(), RedrawError> {
    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
        return Ok(());
    }
    let next_style = Style::from(cell);
    if next_style != *style {
        next_style.write_to(text);
        *style = next_style;
    }
    // The grid stores a literal tab at the start of a tab stop; its remaining
    // columns are already cells in this row. Never replay the tab as a control.
    text.push(if cell.c.is_control() { ' ' } else { cell.c });
    for &c in cell.zerowidth().unwrap_or_default() {
        if !c.is_control() {
            text.push(c);
        }
        if text.len() > MAX_REDRAW_BYTES {
            return Err(RedrawError::TooLarge);
        }
    }
    if text.len() > MAX_REDRAW_BYTES {
        return Err(RedrawError::TooLarge);
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Style {
    fg: Color,
    bg: Color,
    flags: Flags,
    underline: Option<Color>,
}

impl From<&Cell> for Style {
    fn from(cell: &Cell) -> Self {
        Self {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags
                - (Flags::WIDE_CHAR
                    | Flags::WIDE_CHAR_SPACER
                    | Flags::LEADING_WIDE_CHAR_SPACER
                    | Flags::WRAPLINE),
            underline: cell.underline_color(),
        }
    }
}

impl Style {
    fn write_to(&self, text: &mut String) {
        text.push_str("\x1b[0");
        for (flag, code) in [
            (Flags::BOLD, ";1"),
            (Flags::DIM, ";2"),
            (Flags::ITALIC, ";3"),
            (Flags::UNDERLINE, ";4"),
            (Flags::DOUBLE_UNDERLINE, ";4:2"),
            (Flags::UNDERCURL, ";4:3"),
            (Flags::DOTTED_UNDERLINE, ";4:4"),
            (Flags::DASHED_UNDERLINE, ";4:5"),
            (Flags::INVERSE, ";7"),
            (Flags::HIDDEN, ";8"),
            (Flags::STRIKEOUT, ";9"),
        ] {
            if self.flags.contains(flag) {
                text.push_str(code);
            }
        }
        write_color(text, self.fg, 38);
        write_color(text, self.bg, 48);
        if let Some(color) = self.underline {
            write_color(text, color, 58);
        }
        text.push('m');
    }
}

fn write_color(text: &mut String, color: Color, base: u8) {
    match color {
        Color::Spec(rgb) => write!(text, ";{base};2;{};{};{}", rgb.r, rgb.g, rgb.b).unwrap(),
        Color::Indexed(index) => write!(text, ";{base};5;{index}").unwrap(),
        Color::Named(named) if named <= NamedColor::BrightWhite => {
            let index = named as u8;
            if base == 58 {
                write!(text, ";58;5;{index}").unwrap();
            } else {
                let code = base - 8 + index % 8 + if index >= 8 { 60 } else { 0 };
                write!(text, ";{code}").unwrap();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
