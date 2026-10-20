//! The logic of `edit`, the Axiom text editor, kept apart from the program
//! so the host can test it:
//!
//! - [`text`]: the bounded text buffer (bytes, with line arithmetic);
//! - [`keys`]: decoding raw console bytes, escape sequences included, into
//!   keys;
//! - [`screen`]: drawing a frame with ANSI sequences on a fixed 80x24
//!   terminal;
//! - [`editor`]: the editing state machine (cursor, view, prompts, the
//!   dirty-buffer warning);
//! - [`file`]: loading and saving through a [`file::Storage`], with a
//!   temporary file and a rename.
//!
//! Everything is `no_std` and allocation-free: the program supplies the
//! buffer, and the core never grows it.

#![cfg_attr(not(test), no_std)]

pub mod editor;
pub mod file;
pub mod keys;
pub mod screen;
pub mod text;

use core::fmt;

/// The most bytes a file, and so the buffer, may hold.
pub const MAX_BYTES: usize = 64 * 1024;

/// A fixed-capacity string. Writes beyond the capacity are dropped, whole
/// characters at a time, so the contents stay valid UTF-8.
#[derive(Clone)]
pub struct Line<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Line<N> {
    /// An empty line.
    pub const fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    /// A line holding `text`, or `None` if it does not fit.
    pub fn from(text: &str) -> Option<Self> {
        let mut line = Self::new();
        line.push_str(text).then_some(line)
    }

    /// The line's text.
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or("")
    }

    /// The length of the text in bytes.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the line holds no text.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Empties the line.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Appends all of `text`, or nothing; returns whether it fit.
    pub fn push_str(&mut self, text: &str) -> bool {
        let end = self.len + text.len();
        match self.bytes.get_mut(self.len..end) {
            Some(slot) => {
                slot.copy_from_slice(text.as_bytes());
                self.len = end;
                true
            }
            None => false,
        }
    }

    /// Removes the last character, if any.
    pub fn pop(&mut self) {
        if let Some(last) = self.as_str().chars().next_back() {
            self.len -= last.len_utf8();
        }
    }

    /// Appends formatted text, dropping what does not fit.
    ///
    /// Shadows [`fmt::Write::write_fmt`] so that `write!(line, ...)` has
    /// nothing to handle: writing to a line cannot fail.
    pub fn write_fmt(&mut self, args: fmt::Arguments<'_>) {
        // `write_str` below never fails, so an error could only come from
        // a `Display` impl, which then loses just its own text.
        fmt::Write::write_fmt(self, args).unwrap_or_default();
    }
}

impl<const N: usize> fmt::Debug for Line<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl<const N: usize> PartialEq for Line<N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl<const N: usize> Eq for Line<N> {}

impl<const N: usize> Default for Line<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> fmt::Write for Line<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            let mut encoded = [0u8; 4];
            if !self.push_str(character.encode_utf8(&mut encoded)) {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_truncate_on_character_boundaries() {
        let mut line: Line<5> = Line::new();
        write!(line, "abé€x");
        assert_eq!(line.as_str(), "abé");
        line.pop();
        assert_eq!(line.as_str(), "ab");
        assert!(!line.push_str("abcd"));
        assert_eq!(line.as_str(), "ab");
        assert!(Line::<3>::from("abcd").is_none());
    }
}
