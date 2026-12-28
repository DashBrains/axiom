//! The editing state machine: one buffer, a cursor, a view, and three
//! modes. Keys go in through [`Editor::handle`], which edits the text and
//! returns what the program must do ([`Request`]): save, or quit. File I/O
//! stays with the program; it reports back through [`Editor::saved`].
//!
//! - **Edit:** characters, Enter, Backspace, Delete, arrows, Home/End,
//!   PageUp/PageDown; Ctrl-S saves, Ctrl-W saves as, Ctrl-Q quits.
//! - **Save as:** the status line takes a path (starting from the current
//!   one); Enter saves, Ctrl-C or Escape cancels.
//! - **Quit with unsaved changes:** the first Ctrl-Q only warns; a second
//!   one quits. Any other key cancels the warning and is handled as usual.
//!
//! The buffer never grows: an insert into a full buffer is refused and
//! reported, and nothing changes.

use core::fmt::{self, Write};

use crate::Line;
use crate::file::{Loaded, Path, SaveError, Saved, describe, temp_path};
use crate::keys::Key;
use crate::screen::{self, COLUMNS, Frame, TEXT_ROWS};
use crate::text::Text;

/// What the program must do after a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    None,
    /// Save the text as [`Editor::target`], then call [`Editor::saved`].
    Save,
    Quit,
}

/// What keys currently mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Edit,
    SaveAs,
    ConfirmQuit,
}

/// A status-line message (the screen shows what fits).
pub type Message = Line<{ 2 * COLUMNS }>;

/// Which way a vertical move goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Up,
    Down,
}

/// The editor: the text, the cursor, the view, and the mode.
pub struct Editor<'a> {
    text: Text<'a>,
    cursor: usize,
    /// The column vertical moves aim for.
    goal: usize,
    /// The first visible line, and the first visible column.
    top: usize,
    left: usize,
    dirty: bool,
    mode: Mode,
    /// The file's name; empty until it has one.
    path: Path,
    /// The save-as prompt's input.
    input: Path,
    /// Where the requested save goes.
    target: Path,
    message: Message,
}

impl<'a> Editor<'a> {
    /// An editor over `buffer`, holding what loading found: the first `len`
    /// bytes of `buffer` for [`Loaded::Existing`], nothing for
    /// [`Loaded::New`]. `path` is the file's name, empty for none.
    pub fn new(buffer: &'a mut [u8], loaded: Loaded, path: &str) -> Self {
        let len = match loaded {
            Loaded::Existing(len) => len,
            Loaded::New => 0,
        };
        let mut editor = Self {
            text: Text::new(buffer, len),
            cursor: 0,
            goal: 0,
            top: 0,
            left: 0,
            dirty: false,
            mode: Mode::Edit,
            path: Path::from(path).unwrap_or_default(),
            input: Path::new(),
            target: Path::new(),
            message: Message::new(),
        };

        if editor.path.is_empty() {
            write!(editor.message, "new buffer");
        } else {
            match loaded {
                Loaded::Existing(_) => write!(editor.message, "{} bytes", editor.text.len()),
                Loaded::New => write!(editor.message, "new file"),
            }
        }
        write!(editor.message, "; Ctrl-S save, Ctrl-W save as, Ctrl-Q quit");

        editor
    }

    /// The text.
    pub fn text(&self) -> &[u8] {
        self.text.as_bytes()
    }

    /// The file's name; empty until it has one.
    pub fn path(&self) -> &str {
        self.path.as_str()
    }

    /// Where the requested save goes.
    pub fn target(&self) -> &str {
        self.target.as_str()
    }

    /// Whether the text has changes that are not saved.
    pub const fn dirty(&self) -> bool {
        self.dirty
    }

    /// What keys currently mean.
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// The cursor's byte offset in the text.
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// The message the last key left, empty for none.
    pub fn message(&self) -> &str {
        self.message.as_str()
    }

    /// Handles one key.
    pub fn handle(&mut self, key: Key) -> Request {
        self.message.clear();

        match self.mode {
            Mode::Edit => self.edit(key),
            Mode::SaveAs => self.prompt(key),
            Mode::ConfirmQuit => self.confirm_quit(key),
        }
    }

    fn edit(&mut self, key: Key) -> Request {
        match key {
            Key::Char(byte) => self.insert(byte),
            Key::Enter => self.insert(b'\n'),
            Key::Backspace => self.backspace(),
            Key::Delete => {
                if self.text.remove(self.cursor).is_some() {
                    self.changed();
                }
            }
            Key::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                self.goal = self.column();
            }
            Key::Right => {
                self.cursor = (self.cursor + 1).min(self.text.len());
                self.goal = self.column();
            }
            Key::Home => {
                self.cursor = self.text.line_start(self.cursor);
                self.goal = 0;
            }
            Key::End => {
                self.cursor = self.text.line_end(self.cursor);
                self.goal = self.column();
            }
            Key::Up => self.vertical(1, Direction::Up),
            Key::Down => self.vertical(1, Direction::Down),
            Key::PageUp => self.vertical(TEXT_ROWS, Direction::Up),
            Key::PageDown => self.vertical(TEXT_ROWS, Direction::Down),
            Key::Save if self.path.is_empty() => self.start_prompt(),
            Key::Save => {
                self.target = self.path.clone();
                return Request::Save;
            }
            Key::SaveAs => self.start_prompt(),
            Key::Quit if self.dirty => {
                self.mode = Mode::ConfirmQuit;
                write!(
                    self.message,
                    "unsaved changes: Ctrl-Q again discards them, any other key keeps editing"
                );
            }
            Key::Quit => return Request::Quit,
            Key::Cancel => {}
        }

        Request::None
    }

    /// The second key after the unsaved-changes warning.
    fn confirm_quit(&mut self, key: Key) -> Request {
        if key == Key::Quit {
            return Request::Quit;
        }

        self.mode = Mode::Edit;
        if key == Key::Cancel {
            write!(self.message, "quit cancelled");
            return Request::None;
        }

        self.edit(key)
    }

    fn insert(&mut self, byte: u8) {
        if self.text.insert(self.cursor, byte).is_err() {
            write!(
                self.message,
                "buffer full ({} bytes): nothing inserted",
                self.text.capacity()
            );
            return;
        }

        self.cursor += 1;
        self.changed();
    }

    fn backspace(&mut self) {
        let Some(before) = self.cursor.checked_sub(1) else {
            return;
        };

        if self.text.remove(before).is_some() {
            self.cursor = before;
            self.changed();
        }
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.goal = self.column();
    }

    fn column(&self) -> usize {
        self.cursor - self.text.line_start(self.cursor)
    }

    /// Moves `lines` lines in `direction`, aiming for the goal column.
    fn vertical(&mut self, lines: usize, direction: Direction) {
        for _ in 0..lines {
            let start = self.text.line_start(self.cursor);
            let end = self.text.line_end(self.cursor);
            let next_start = match direction {
                Direction::Down if end >= self.text.len() => break,
                Direction::Down => end + 1,
                Direction::Up if start == 0 => break,
                Direction::Up => self.text.line_start(start - 1),
            };
            let next_end = self.text.line_end(next_start);

            self.cursor = next_start + self.goal.min(next_end - next_start);
        }
    }

    fn start_prompt(&mut self) {
        self.mode = Mode::SaveAs;
        self.input = self.path.clone();
    }

    fn prompt(&mut self, key: Key) -> Request {
        match key {
            Key::Char(byte) if byte != b'\t' => {
                let mut encoded = [0u8; 4];
                let text = char::from(byte).encode_utf8(&mut encoded);
                if !self.input.push_str(text) {
                    write!(self.message, "path too long");
                }
            }
            Key::Backspace => self.input.pop(),
            Key::Enter => {
                self.mode = Mode::Edit;
                if self.input.is_empty() {
                    write!(self.message, "save cancelled");
                    return Request::None;
                }

                self.target = self.input.clone();
                return Request::Save;
            }
            Key::Cancel | Key::Quit => {
                self.mode = Mode::Edit;
                write!(self.message, "save cancelled");
            }
            Key::Char(_)
            | Key::Delete
            | Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Save
            | Key::SaveAs => {}
        }

        Request::None
    }

    /// Records how the requested save went.
    pub fn saved(&mut self, outcome: Result<Saved, SaveError>) {
        self.message.clear();

        match outcome {
            Ok(saved) => self.record_saved(saved),
            Err(error) => self.record_save_failed(error),
        }
    }

    fn record_saved(&mut self, saved: Saved) {
        self.path = self.target.clone();
        self.dirty = false;
        write!(
            self.message,
            "saved {} bytes to {}",
            saved.bytes,
            self.path.as_str()
        );

        if let Err(error) = saved.synced {
            write!(self.message, ", but the sync failed: {}", describe(error));
        }
    }

    fn record_save_failed(&mut self, failure: SaveError) {
        let (file_state, temp_state) = if failure.may_have_replaced() {
            ("may have been replaced", "may have left")
        } else {
            ("is unchanged", "left")
        };
        write!(
            self.message,
            "save failed: {failure}; {} {file_state}",
            self.target.as_str()
        );

        let left_behind = failure
            .left_behind
            .and_then(|n| temp_path(self.target.as_str(), n));
        if let Some(temp) = left_behind {
            write!(self.message, " ({temp_state} {})", temp.as_str());
        }
    }

    /// What the status line shows: the prompt, else the message, else the
    /// file's state.
    fn status(&self, out: &mut Message) {
        if self.mode == Mode::SaveAs {
            write!(out, "save as: {}", self.input.as_str());
            return;
        }
        if !self.message.is_empty() {
            write!(out, "{}", self.message.as_str());
            return;
        }

        let (line, column) = self.text.position(self.cursor);
        let name = if self.path.is_empty() {
            "[no name]"
        } else {
            self.path.as_str()
        };
        let modified = if self.dirty { " [modified]" } else { "" };
        write!(
            out,
            "{name}{modified}  line {}, column {}  ({} bytes)",
            line + 1,
            column + 1,
            self.text.len()
        );
    }

    /// Moves the view the least that shows the cursor at `line` and
    /// `column`.
    fn scroll_to(&mut self, line: usize, column: usize) {
        if line < self.top {
            self.top = line;
        } else if line >= self.top + TEXT_ROWS {
            self.top = line + 1 - TEXT_ROWS;
        }

        if column < self.left {
            self.left = column;
        } else if column >= self.left + COLUMNS {
            self.left = column + 1 - COLUMNS;
        }
    }

    /// Scrolls the cursor into view and draws the screen.
    ///
    /// # Errors
    ///
    /// Whatever `out` fails with.
    pub fn render(&mut self, out: &mut impl Write) -> fmt::Result {
        let (line, column) = self.text.position(self.cursor);
        self.scroll_to(line, column);

        let mut status = Message::new();
        self.status(&mut status);
        let cursor = match self.mode {
            Mode::SaveAs => (TEXT_ROWS, "save as: ".len() + self.input.len()),
            Mode::Edit | Mode::ConfirmQuit => (line - self.top, column - self.left),
        };
        let first = self.text.line_offset(self.top);
        let frame = Frame {
            text: self.text.as_bytes().get(first..).unwrap_or(&[]),
            left: self.left,
            status: status.as_str(),
            cursor,
        };

        screen::draw(out, &frame)
    }
}

#[cfg(test)]
mod tests {
    use abi::AxiomError;

    use super::*;
    use crate::file::Step;
    use crate::keys::{CTRL_Q, CTRL_S, CTRL_W, Decoder};

    /// Feeds raw console bytes; returns the requests made.
    fn type_bytes(editor: &mut Editor<'_>, bytes: &[u8]) -> Vec<Request> {
        let mut decoder = Decoder::new();
        let mut requests = Vec::new();
        for &byte in bytes {
            decoder.feed(byte, &mut |key| {
                let request = editor.handle(key);
                if request != Request::None {
                    requests.push(request);
                }
            });
        }
        requests
    }

    fn editor<'a>(buffer: &'a mut [u8], text: &[u8]) -> Editor<'a> {
        buffer[..text.len()].copy_from_slice(text);
        Editor::new(buffer, Loaded::Existing(text.len()), "notes.txt")
    }

    #[test]
    fn typing_moving_and_deleting() {
        let mut buffer = [0u8; 256];
        let mut e = editor(&mut buffer, b"read the FAT\n");
        assert!(!e.dirty());
        // End of line 1, then a new line, then back up and edit.
        type_bytes(
            &mut e,
            b"\x1b[F twice\rdone\x1b[A\x1b[H\x1b[3~R\x1b[C\x1b[C\x7f",
        );
        assert_eq!(e.text(), b"Red the FAT twice\ndone\n");
        assert!(e.dirty());
        type_bytes(&mut e, b"\x1b[B\x1b[B\x1b[Fx");
        assert_eq!(e.text(), b"Red the FAT twice\ndone\nx");
    }

    #[test]
    fn vertical_moves_keep_the_goal_column() {
        let mut buffer = [0u8; 256];
        let mut e = editor(&mut buffer, b"long line here\nab\nanother long line");
        type_bytes(&mut e, b"\x1b[F\x1b[D\x1b[D");
        assert_eq!(e.cursor(), 12);
        type_bytes(&mut e, b"\x1b[B");
        assert_eq!(e.cursor(), 17, "clamped to the short line's end");
        type_bytes(&mut e, b"\x1b[B");
        assert_eq!(e.cursor(), 18 + 12, "back at the goal column");
        type_bytes(&mut e, b"\x1b[B\x1b[B\x1b[5~");
        assert_eq!(e.cursor(), 12, "page up stops at the first line");
        type_bytes(&mut e, b"\x1b[6~");
        assert_eq!(e.cursor(), 30, "page down stops at the last line");
        type_bytes(&mut e, b"\x1b[D".repeat(40).as_slice());
        assert_eq!(e.cursor(), 0, "left stops at the start");
        type_bytes(&mut e, b"\x1b[C".repeat(60).as_slice());
        assert_eq!(e.cursor(), 35, "right stops at the end");
        assert!(!e.dirty(), "moving changes nothing");
    }

    #[test]
    fn a_full_buffer_refuses_inserts_and_says_so() {
        let mut buffer = [0u8; 8];
        let mut e = editor(&mut buffer, b"abcdef");
        type_bytes(&mut e, b"12345");
        assert_eq!(e.text(), b"12abcdef");
        assert_eq!(e.message(), "buffer full (8 bytes): nothing inserted");
        type_bytes(&mut e, b"\r");
        assert_eq!(e.text(), b"12abcdef", "Enter is an insert too");
        type_bytes(&mut e, b"\x7fZ");
        assert_eq!(e.text(), b"1Zabcdef");
    }

    #[test]
    fn quitting_with_unsaved_changes_takes_a_second_ctrl_q() {
        let mut buffer = [0u8; 64];
        let mut e = editor(&mut buffer, b"");
        assert_eq!(
            type_bytes(&mut e, &[CTRL_Q]),
            [Request::Quit],
            "clean: quits at once"
        );
        let mut e = editor(&mut buffer, b"");
        assert_eq!(type_bytes(&mut e, &[b'x', CTRL_Q]), []);
        assert_eq!(e.mode(), Mode::ConfirmQuit);
        assert!(e.message().starts_with("unsaved changes"));
        // Another key keeps editing, and is not lost.
        assert_eq!(type_bytes(&mut e, b"y"), []);
        assert_eq!((e.mode(), e.text()), (Mode::Edit, &b"xy"[..]));
        assert_eq!(type_bytes(&mut e, &[CTRL_Q, 0x03]), []);
        assert_eq!(e.message(), "quit cancelled");
        assert_eq!(type_bytes(&mut e, &[CTRL_Q, CTRL_Q]), [Request::Quit]);
    }

    #[test]
    fn save_and_save_as_report_back() {
        let mut buffer = [0u8; 64];
        let mut e = editor(&mut buffer, b"hi");
        type_bytes(&mut e, b"\x1b[F!");
        assert_eq!(type_bytes(&mut e, &[CTRL_S]), [Request::Save]);
        assert_eq!(e.target(), "notes.txt");
        e.saved(Ok(Saved {
            bytes: 3,
            synced: Ok(()),
        }));
        assert!(!e.dirty());
        assert_eq!(e.message(), "saved 3 bytes to notes.txt");
        // Save as: edit the prompt (it starts from the current name).
        type_bytes(&mut e, b"?");
        type_bytes(&mut e, &[CTRL_W]);
        assert_eq!(e.mode(), Mode::SaveAs);
        let requests = type_bytes(&mut e, b"\x7f\x7f\x7fmd\r");
        assert_eq!(requests, [Request::Save]);
        assert_eq!(e.target(), "notes.md");
        assert_eq!(e.path(), "notes.txt", "the name changes only on success");
        e.saved(Err(SaveError {
            step: Step::Write,
            error: AxiomError::NoSpace,
            left_behind: None,
        }));
        assert!(e.dirty(), "a failed save keeps the buffer dirty");
        assert_eq!(e.text(), b"hi!?");
        assert_eq!(
            e.message(),
            "save failed: no space left on the disk; notes.md is unchanged"
        );
        assert_eq!(e.path(), "notes.txt");
        e.saved(Ok(Saved {
            bytes: 4,
            synced: Err(AxiomError::Io),
        }));
        assert_eq!(e.path(), "notes.md");
        assert_eq!(
            e.message(),
            "saved 4 bytes to notes.md, but the sync failed: I/O error, disk now read-only"
        );
        // Cancelling, and an empty name.
        type_bytes(&mut e, &[CTRL_W, 0x03]);
        assert_eq!((e.mode(), e.message()), (Mode::Edit, "save cancelled"));
        type_bytes(&mut e, &[CTRL_W]);
        type_bytes(&mut e, b"\x7f".repeat(20).as_slice());
        assert_eq!(type_bytes(&mut e, b"\r"), []);
        assert_eq!(e.message(), "save cancelled");
    }

    #[test]
    fn an_unnamed_buffer_asks_for_a_name() {
        let mut buffer = [0u8; 64];
        let mut e = Editor::new(&mut buffer, Loaded::New, "");
        assert!(e.message().starts_with("new buffer"));
        type_bytes(&mut e, b"x");
        assert_eq!(type_bytes(&mut e, &[CTRL_S]), []);
        assert_eq!(e.mode(), Mode::SaveAs);
        assert_eq!(type_bytes(&mut e, b"a.txt\r"), [Request::Save]);
        assert_eq!(e.target(), "a.txt");
    }

    #[test]
    fn a_save_that_may_have_replaced_the_file_says_so() {
        let mut buffer = [0u8; 64];
        let mut e = editor(&mut buffer, b"x");
        type_bytes(&mut e, b"y");
        type_bytes(&mut e, &[CTRL_S]);

        e.saved(Err(SaveError {
            step: Step::Rename,
            error: AxiomError::Io,
            left_behind: Some(0),
        }));

        assert!(e.dirty(), "an unconfirmed save keeps the buffer dirty");
        assert_eq!(
            e.message(),
            "save failed: I/O error, disk now read-only; notes.txt may have been replaced \
             (may have left .edit-0.tmp)"
        );
    }

    #[test]
    fn the_left_behind_temporary_file_is_named() {
        let mut buffer = [0u8; 64];
        let mut e = editor(&mut buffer, b"x");
        type_bytes(&mut e, &[CTRL_S]);
        e.saved(Err(SaveError {
            step: Step::Write,
            error: AxiomError::Io,
            left_behind: Some(0),
        }));
        assert!(
            e.message().ends_with("(left .edit-0.tmp)"),
            "{}",
            e.message()
        );
    }

    #[test]
    fn the_view_follows_the_cursor() {
        let mut text = Vec::new();
        for line in 0..60 {
            text.extend(format!("line {line:02} {}\n", "x".repeat(line * 3)).bytes());
        }
        let mut buffer = vec![0u8; 8192];
        let mut e = editor(&mut buffer, &text);
        let mut out = String::new();
        type_bytes(&mut e, b"\x1b[6~\x1b[6~\x1b[F");
        e.render(&mut out).unwrap();
        // Line 47 (row 23 of the view starting at line 24) is 146 bytes
        // long; the cursor is at its end.
        assert_eq!((e.top, e.left), (24, 146 + 1 - COLUMNS));
        assert!(out.ends_with("\x1b[m\x1b[23;80H\x1b[?25h"), "{out:?}");
        assert!(out.contains("line 47, column 147"));
        type_bytes(&mut e, b"\x1b[5~\x1b[5~\x1b[5~\x1b[H");
        out.clear();
        e.render(&mut out).unwrap();
        assert_eq!((e.top, e.left), (0, 0));
        assert!(out.ends_with("\x1b[1;1H\x1b[?25h"));
    }

    #[test]
    fn the_status_line_shows_the_prompt_and_the_state() {
        let mut buffer = [0u8; 64];
        let mut e = editor(&mut buffer, b"ab\ncd");
        let mut out = String::new();
        type_bytes(&mut e, b"\x1b[Bx");
        e.render(&mut out).unwrap();
        assert!(out.contains("notes.txt [modified]  line 2, column 2  (6 bytes)"));
        type_bytes(&mut e, &[CTRL_W]);
        out.clear();
        e.render(&mut out).unwrap();
        assert!(out.contains("save as: notes.txt"));
        assert!(
            out.ends_with("\x1b[24;19H\x1b[?25h"),
            "the cursor is in the prompt"
        );
    }
}
