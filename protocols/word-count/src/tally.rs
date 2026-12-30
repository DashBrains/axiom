//! The count behind both operations.

use crate::Counts;

/// Bytes read at once.
const PIECE: usize = 1024;

/// Counts lines, words, and bytes as they come.
#[derive(Debug)]
pub struct Tally {
    counts: Counts,
    in_word: bool,
}

impl Tally {
    /// Nothing counted yet.
    pub const fn new() -> Self {
        Self {
            counts: Counts {
                lines: 0,
                words: 0,
                bytes: 0,
            },
            in_word: false,
        }
    }

    /// What was counted so far.
    pub const fn counts(&self) -> Counts {
        self.counts
    }

    /// Counts one byte.
    pub const fn add(&mut self, byte: u8) {
        self.counts.bytes += 1;
        if byte == b'\n' {
            self.counts.lines += 1;
        }

        let space = byte.is_ascii_whitespace();
        if !space && !self.in_word {
            self.counts.words += 1;
        }
        self.in_word = !space;
    }

    /// Counts what `read` gives until it gives nothing, and at most `most`
    /// bytes. `read` fills the start of its buffer and returns how much.
    /// Whoever can feed `read` without end cannot keep the count going.
    ///
    /// # Errors
    ///
    /// The first error of `read`. What came before it stays counted.
    pub fn read_up_to<E>(
        &mut self,
        most: u64,
        mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
    ) -> Result<(), E> {
        let mut buffer = [0; PIECE];
        let mut left = most;

        while left > 0 {
            let room = usize::try_from(left).unwrap_or(PIECE).min(PIECE);
            let (piece, _) = buffer.split_at_mut(room);
            let length = read(piece)?.min(room);
            if length == 0 {
                break;
            }

            for &byte in piece.iter().take(length) {
                self.add(byte);
            }
            left -= length as u64;
        }

        Ok(())
    }
}

impl Default for Tally {
    fn default() -> Self {
        Self::new()
    }
}
