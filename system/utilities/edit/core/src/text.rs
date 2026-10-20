//! The text buffer: bytes in a fixed region, edited in place. Lines end at
//! `\n`; the last line has no terminator. Every position is a byte offset
//! in `0..=len`, and every operation clamps rather than panics.

/// The buffer is full; nothing was inserted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

/// The text and its length; `bytes.len()` is the capacity.
pub struct Text<'a> {
    bytes: &'a mut [u8],
    len: usize,
}

impl<'a> Text<'a> {
    /// A buffer over `bytes` whose first `len` bytes are the text.
    pub fn new(bytes: &'a mut [u8], len: usize) -> Self {
        let len = len.min(bytes.len());
        Self { bytes, len }
    }

    /// The text.
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }

    /// The length of the text in bytes.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether there is no text.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The most bytes the text can hold.
    pub fn capacity(&self) -> usize {
        self.bytes.len()
    }

    /// Inserts `byte` at `at` (clamped to the end).
    ///
    /// # Errors
    ///
    /// [`Full`] if the text already fills the capacity; nothing changes.
    pub fn insert(&mut self, at: usize, byte: u8) -> Result<(), Full> {
        if self.len >= self.bytes.len() {
            return Err(Full);
        }

        let at = at.min(self.len);
        self.bytes.copy_within(at..self.len, at + 1);
        if let Some(slot) = self.bytes.get_mut(at) {
            *slot = byte;
        }
        self.len += 1;

        Ok(())
    }

    /// Removes and returns the byte at `at`, if there is one.
    pub fn remove(&mut self, at: usize) -> Option<u8> {
        let byte = *self.as_bytes().get(at)?;
        self.bytes.copy_within(at + 1..self.len, at);
        self.len -= 1;

        Some(byte)
    }

    /// The start of the line holding `at`.
    pub fn line_start(&self, at: usize) -> usize {
        let at = at.min(self.len);
        self.as_bytes()
            .get(..at)
            .and_then(|before| before.iter().rposition(|&b| b == b'\n'))
            .map_or(0, |newline| newline + 1)
    }

    /// The end of the line holding `at`: its `\n`, or the end of the text.
    pub fn line_end(&self, at: usize) -> usize {
        let at = at.min(self.len);
        self.as_bytes()
            .get(at..)
            .and_then(|after| after.iter().position(|&b| b == b'\n'))
            .map_or(self.len, |newline| at + newline)
    }

    /// The zero-based line and column of `at`.
    pub fn position(&self, at: usize) -> (usize, usize) {
        let at = at.min(self.len);
        let line = self
            .as_bytes()
            .get(..at)
            .map_or(0, |before| before.iter().filter(|&&b| b == b'\n').count());

        (line, at - self.line_start(at))
    }

    /// The offset where line `line` starts, or the start of the last line
    /// if there are fewer.
    pub fn line_offset(&self, line: usize) -> usize {
        if line == 0 {
            return 0;
        }

        let mut newlines_left = line;
        for (index, &byte) in self.as_bytes().iter().enumerate() {
            if byte != b'\n' {
                continue;
            }

            newlines_left -= 1;
            if newlines_left == 0 {
                return index + 1;
            }
        }

        self.line_start(self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_and_removes_in_place_within_the_capacity() {
        let mut storage = [0u8; 4];
        let mut text = Text::new(&mut storage, 0);
        assert_eq!(text.insert(0, b'b'), Ok(()));
        assert_eq!(text.insert(0, b'a'), Ok(()));
        assert_eq!(text.insert(99, b'd'), Ok(()));
        assert_eq!(text.insert(2, b'c'), Ok(()));
        assert_eq!(text.as_bytes(), b"abcd");
        assert_eq!(text.insert(0, b'x'), Err(Full));
        assert_eq!(text.as_bytes(), b"abcd", "a refused insert changes nothing");
        assert_eq!(text.remove(1), Some(b'b'));
        assert_eq!(text.remove(3), None);
        assert_eq!(text.as_bytes(), b"acd");
        assert_eq!(Text::new(&mut [0u8; 2], 9).len(), 2, "lengths are clamped");
    }

    #[test]
    fn line_arithmetic() {
        let mut storage = *b"ab\n\ncde\nf";
        let text = Text::new(&mut storage, 9);
        assert_eq!((text.line_start(0), text.line_end(0)), (0, 2));
        assert_eq!((text.line_start(3), text.line_end(3)), (3, 3));
        assert_eq!((text.line_start(6), text.line_end(6)), (4, 7));
        assert_eq!((text.line_start(9), text.line_end(9)), (8, 9));
        assert_eq!(text.position(0), (0, 0));
        assert_eq!(text.position(2), (0, 2));
        assert_eq!(text.position(3), (1, 0));
        assert_eq!(text.position(6), (2, 2));
        assert_eq!(text.position(99), (3, 1));
        assert_eq!(
            (0..5)
                .map(|line| text.line_offset(line))
                .collect::<Vec<_>>(),
            [0, 3, 4, 8, 8]
        );
        let empty = Text::new(&mut [], 0);
        assert_eq!((empty.position(0), empty.line_offset(3)), ((0, 0), 0));
    }
}
