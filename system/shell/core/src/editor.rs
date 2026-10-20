//! Bounded, allocation-free line editor.
//!
//! - Printable ASCII (0x20–0x7E) is stored and echoed.
//! - Backspace (0x08) and DEL (0x7F) erase the last character with `\b \b`.
//! - `\r` or `\n` submits the line; `\r\n` counts as a single Enter.
//! - ANSI escape sequences (`ESC [ … final`, `ESC O x`, `ESC x`) are
//!   discarded, so arrow keys do not insert text.
//! - Every other control or non-ASCII byte is ignored.
//! - Printable input beyond the capacity is dropped without touching the
//!   buffer, and the line is then reported as [`Input::TooLong`] on Enter
//!   instead of being executed.

use core::fmt::Write;

use crate::command::emit;

const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7F;
const ESCAPE: u8 = 0x1B;

/// Outcome of feeding one byte.
#[derive(Debug, PartialEq, Eq)]
pub enum Input<'a> {
    /// The line is still being edited.
    Pending,
    /// Enter was pressed; the completed line (possibly empty).
    Line(&'a str),
    /// Enter was pressed after input overflowed the buffer; nothing to run.
    TooLong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    /// The previous byte was `\r`; a following `\n` is part of the same Enter.
    AfterCarriageReturn,
    /// After `ESC`.
    Escape,
    /// Inside `ESC [`, until a final byte (0x40-0x7E).
    ControlSequence,
    /// After `ESC O`; the next byte ends the sequence.
    SingleShift,
}

/// Line editor with room for `N` characters.
pub struct LineEditor<const N: usize> {
    buffer: [u8; N],
    len: usize,
    overflowed: bool,
    state: State,
}

impl<const N: usize> Default for LineEditor<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> LineEditor<N> {
    /// An editor with an empty line.
    pub const fn new() -> Self {
        Self {
            buffer: [0; N],
            len: 0,
            overflowed: false,
            state: State::Normal,
        }
    }

    /// Maximum characters per line.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Processes one input byte, writing any echo to `echo`.
    pub fn feed(&mut self, byte: u8, echo: &mut dyn Write) -> Input<'_> {
        let state = core::mem::replace(&mut self.state, State::Normal);

        match state {
            State::Escape => {
                self.state = match byte {
                    b'[' => State::ControlSequence,
                    b'O' => State::SingleShift,
                    _ => State::Normal,
                };
                Input::Pending
            }
            State::ControlSequence => {
                let is_final_byte = (0x40..=0x7E).contains(&byte);
                if !is_final_byte {
                    self.state = State::ControlSequence;
                }
                Input::Pending
            }
            State::SingleShift => Input::Pending,
            State::AfterCarriageReturn if byte == b'\n' => Input::Pending,
            State::AfterCarriageReturn | State::Normal => self.edit(byte, echo),
        }
    }

    /// Applies a byte outside any escape sequence.
    fn edit(&mut self, byte: u8, echo: &mut dyn Write) -> Input<'_> {
        match byte {
            b'\r' | b'\n' => {
                if byte == b'\r' {
                    self.state = State::AfterCarriageReturn;
                }
                emit(echo, format_args!("\n"));

                return self.submit();
            }
            BACKSPACE | DELETE => {
                if self.len > 0 {
                    self.len -= 1;
                    emit(echo, format_args!("\x08 \x08"));
                }
            }
            ESCAPE => self.state = State::Escape,
            0x20..=0x7E => self.insert(byte, echo),
            _ => {}
        }

        Input::Pending
    }

    /// Stores a printable byte and echoes it, or marks the line overflowed
    /// when the buffer is full.
    fn insert(&mut self, byte: u8, echo: &mut dyn Write) {
        let Some(slot) = self.buffer.get_mut(self.len) else {
            self.overflowed = true;
            return;
        };

        *slot = byte;
        self.len += 1;
        emit(echo, format_args!("{}", char::from(byte)));
    }

    /// Ends the line: hands it out, or reports that it overflowed, and
    /// starts an empty one.
    fn submit(&mut self) -> Input<'_> {
        let len = self.len;
        let overflowed = self.overflowed;
        self.len = 0;
        self.overflowed = false;

        if overflowed {
            return Input::TooLong;
        }

        // Only printable ASCII is ever stored, so this is always valid UTF-8.
        let line = self.buffer.get(..len).unwrap_or(&[]);

        core::str::from_utf8(line).map_or(Input::Line(""), Input::Line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `bytes` and returns the echo plus every non-pending outcome.
    fn run<const N: usize>(
        editor: &mut LineEditor<N>,
        bytes: &[u8],
    ) -> (String, Vec<Result<String, ()>>) {
        let mut echo = String::new();
        let mut outcomes = Vec::new();
        for &byte in bytes {
            match editor.feed(byte, &mut echo) {
                Input::Pending => {}
                Input::Line(line) => outcomes.push(Ok(line.to_string())),
                Input::TooLong => outcomes.push(Err(())),
            }
        }
        (echo, outcomes)
    }

    #[test]
    fn printable_input_is_echoed_and_submitted() {
        let mut editor = LineEditor::<16>::new();
        let (echo, lines) = run(&mut editor, b"echo hi\r");
        assert_eq!(echo, "echo hi\n");
        assert_eq!(lines, [Ok("echo hi".to_string())]);
    }

    #[test]
    fn backspace_and_delete_erase_one_character() {
        let mut editor = LineEditor::<16>::new();
        let (echo, lines) = run(&mut editor, b"ab\x08c\x7fd\r");
        assert_eq!(lines, [Ok("ad".to_string())]);
        assert_eq!(echo, "ab\x08 \x08c\x08 \x08d\n");
    }

    #[test]
    fn backspace_on_empty_line_does_nothing() {
        let mut editor = LineEditor::<16>::new();
        let (echo, lines) = run(&mut editor, b"\x08\x7fx\r");
        assert_eq!(echo, "x\n");
        assert_eq!(lines, [Ok("x".to_string())]);
    }

    #[test]
    fn crlf_is_one_enter_but_lf_alone_and_cr_alone_submit() {
        let mut editor = LineEditor::<16>::new();
        let (_, lines) = run(&mut editor, b"a\r\nb\nc\r\r");
        assert_eq!(
            lines,
            [
                Ok("a".to_string()),
                Ok("b".to_string()),
                Ok("c".to_string()),
                Ok(String::new())
            ]
        );
    }

    #[test]
    fn empty_line_is_submitted_empty() {
        let mut editor = LineEditor::<16>::new();
        let (_, lines) = run(&mut editor, b"\r");
        assert_eq!(lines, [Ok(String::new())]);
    }

    #[test]
    fn control_and_non_ascii_bytes_are_ignored() {
        let mut editor = LineEditor::<16>::new();
        let (echo, lines) = run(&mut editor, b"a\x00\x07\tb\x80\xffc\r");
        assert_eq!(echo, "abc\n");
        assert_eq!(lines, [Ok("abc".to_string())]);
    }

    #[test]
    fn escape_sequences_are_discarded() {
        let mut editor = LineEditor::<16>::new();
        // Up arrow (CSI), a CSI with parameters, an SS3 arrow, and ESC + byte.
        let (echo, lines) = run(&mut editor, b"a\x1b[Ab\x1b[1;5Cc\x1bOAd\x1bxe\r");
        assert_eq!(echo, "abcde\n");
        assert_eq!(lines, [Ok("abcde".to_string())]);
    }

    #[test]
    fn full_buffer_is_accepted() {
        let mut editor = LineEditor::<4>::new();
        let (_, lines) = run(&mut editor, b"abcd\r");
        assert_eq!(lines, [Ok("abcd".to_string())]);
    }

    #[test]
    fn overflow_is_reported_and_not_executed() {
        let mut editor = LineEditor::<4>::new();
        let (echo, lines) = run(&mut editor, b"abcdefgh\r");
        assert_eq!(echo, "abcd\n", "dropped bytes are not echoed");
        assert_eq!(lines, [Err(())]);
    }

    #[test]
    fn overflow_stays_reported_even_after_backspace() {
        let mut editor = LineEditor::<4>::new();
        let (_, lines) = run(&mut editor, b"abcde\x08\x08\r");
        assert_eq!(lines, [Err(())]);
    }

    #[test]
    fn editor_recovers_after_overflow() {
        let mut editor = LineEditor::<4>::new();
        let (_, lines) = run(&mut editor, b"abcdefgh\rok\r");
        assert_eq!(lines, [Err(()), Ok("ok".to_string())]);
    }

    #[test]
    fn repeated_lines_do_not_leak_state() {
        let mut editor = LineEditor::<8>::new();
        let (_, lines) = run(&mut editor, b"first\rsecond\rx\r");
        assert_eq!(
            lines,
            [
                Ok("first".to_string()),
                Ok("second".to_string()),
                Ok("x".to_string())
            ]
        );
    }
}
