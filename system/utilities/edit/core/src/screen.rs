//! Drawing on the terminal. The serial console has no way to report its
//! size, so the editor assumes a VT100-compatible terminal of
//! [`COLUMNS`] x [`ROWS`]: [`TEXT_ROWS`] rows of text, then a status line in
//! reverse video.
//!
//! Each frame is drawn whole: home, every row (cleared to its end), the
//! status line, then the cursor. One byte is one cell: printable ASCII shows
//! as itself, a tab as a space, and any other byte as `?` (the bytes are
//! kept as they are). The editor runs on the alternate screen, so the
//! terminal gets back what it showed before.

use core::fmt::{self, Write};

/// The terminal's width in cells.
pub const COLUMNS: usize = 80;
/// The terminal's height in rows.
pub const ROWS: usize = 24;
/// The rows that show text; the last row is the status line.
pub const TEXT_ROWS: usize = ROWS - 1;

/// What one frame shows.
pub struct Frame<'a> {
    /// The text from the first visible line on.
    pub text: &'a [u8],
    /// The first visible column of every line.
    pub left: usize,
    /// The status line (cut to the screen's width).
    pub status: &'a str,
    /// The cursor's zero-based row and column on the screen.
    pub cursor: (usize, usize),
}

/// How a byte of text is shown.
pub fn cell(byte: u8) -> char {
    match byte {
        0x20..=0x7e => char::from(byte),
        b'\t' => ' ',
        _ => '?',
    }
}

/// Switches to the alternate screen.
///
/// # Errors
///
/// Whatever `out` fails with.
pub fn enter(out: &mut impl Write) -> fmt::Result {
    out.write_str("\x1b[?1049h")
}

/// Leaves the alternate screen, with the cursor shown.
///
/// # Errors
///
/// Whatever `out` fails with.
pub fn leave(out: &mut impl Write) -> fmt::Result {
    out.write_str("\x1b[?25h\x1b[?1049l")
}

/// Draws one frame.
///
/// # Errors
///
/// Whatever `out` fails with.
pub fn draw(out: &mut impl Write, frame: &Frame<'_>) -> fmt::Result {
    out.write_str("\x1b[?25l\x1b[H")?;
    draw_text(out, frame)?;
    draw_status(out, frame.status)?;

    let (row, column) = frame.cursor;
    write!(
        out,
        "\x1b[m\x1b[{};{}H\x1b[?25h",
        row.min(ROWS - 1) + 1,
        column.min(COLUMNS - 1) + 1
    )
}

/// The text rows, then `~` for each row past the end of the text.
fn draw_text(out: &mut impl Write, frame: &Frame<'_>) -> fmt::Result {
    let mut lines = frame.text.split(|&b| b == b'\n');
    for _ in 0..TEXT_ROWS {
        match lines.next() {
            Some(line) => {
                for &byte in line.iter().skip(frame.left).take(COLUMNS) {
                    out.write_char(cell(byte))?;
                }
            }
            None => out.write_char('~')?,
        }
        out.write_str("\x1b[K\r\n")?;
    }

    Ok(())
}

/// The status line in reverse video, padded to its width. It stops one cell
/// short of the last column, so writing it never scrolls the screen.
fn draw_status(out: &mut impl Write, status: &str) -> fmt::Result {
    out.write_str("\x1b[7m")?;

    let mut width = 0;
    for character in status.chars().take(COLUMNS - 1) {
        out.write_char(character)?;
        width += 1;
    }
    for _ in width..COLUMNS - 1 {
        out.write_char(' ')?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows a frame leaves on a simple VT100 model of the screen.
    fn rows(output: &str) -> Vec<String> {
        let mut rows = vec![String::new(); ROWS];
        let mut row = 0;
        let mut chars = output.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\x1b' => {
                    // Skip the whole control sequence.
                    if chars.next() == Some('[') {
                        for c in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                break;
                            }
                        }
                    }
                }
                '\r' => {}
                '\n' => row += 1,
                c => rows[row].push(c),
            }
        }
        rows
    }

    #[test]
    fn draws_rows_tildes_status_and_cursor() {
        let mut out = String::new();
        let frame = Frame {
            text: b"one\ntwo\tx\x01\xff",
            left: 0,
            status: "status",
            cursor: (1, 2),
        };
        draw(&mut out, &frame).unwrap();
        let rows = rows(&out);
        assert_eq!(rows[0], "one");
        assert_eq!(rows[1], "two x??");
        assert!(rows[2..TEXT_ROWS].iter().all(|row| row == "~"));
        assert_eq!(rows[TEXT_ROWS].trim_end(), "status");
        assert_eq!(rows[TEXT_ROWS].chars().count(), COLUMNS - 1);
        assert!(out.ends_with("\x1b[m\x1b[2;3H\x1b[?25h"));
        assert_eq!(out.matches("\x1b[K\r\n").count(), TEXT_ROWS);
    }

    #[test]
    fn scrolls_horizontally_and_clips_to_the_screen() {
        let long: String = (0..200u8).map(|i| char::from(b'a' + i % 26)).collect();
        let mut out = String::new();
        let frame = Frame {
            text: long.as_bytes(),
            left: 100,
            status: &"s".repeat(300),
            cursor: (99, 999),
        };
        draw(&mut out, &frame).unwrap();
        let rows = rows(&out);
        assert_eq!(rows[0], long[100..180]);
        assert_eq!(rows[TEXT_ROWS].len(), COLUMNS - 1);
        assert!(
            out.ends_with("\x1b[24;80H\x1b[?25h"),
            "the cursor is clamped"
        );
    }

    #[test]
    fn the_alternate_screen_is_left_with_the_cursor_shown() {
        let mut out = String::new();
        enter(&mut out).unwrap();
        leave(&mut out).unwrap();
        assert_eq!(out, "\x1b[?1049h\x1b[?25h\x1b[?1049l");
    }
}
