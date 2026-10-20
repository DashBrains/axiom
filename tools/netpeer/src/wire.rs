//! Reading and writing the fixed-width fields of frames.
//!
//! Guest frames are untrusted, so parsers read them through [`Reader`]
//! (every read can fail) instead of indexing. The `wire_*` functions turn a
//! length into a wire field; the peer's frames are far shorter than the
//! fields' maxima, so a longer one saturates.

/// A cursor over bytes that reads big-endian fields.
pub(crate) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    /// The next `length` bytes, or `None` if fewer remain.
    pub(crate) fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.rest.split_at_checked(length)?;
        self.rest = rest;

        Some(taken)
    }

    /// The next `N` bytes, or `None` if fewer remain.
    pub(crate) fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (taken, rest) = self.rest.split_first_chunk::<N>()?;
        self.rest = rest;

        Some(*taken)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        let [byte] = self.array()?;

        Some(byte)
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_be_bytes)
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_be_bytes)
    }

    /// Everything not read yet.
    pub(crate) fn rest(self) -> &'a [u8] {
        self.rest
    }
}

/// `length` as a one-byte wire field.
pub(crate) fn wire_u8(length: usize) -> u8 {
    u8::try_from(length).unwrap_or(u8::MAX)
}

/// `length` as a two-byte wire field.
pub(crate) fn wire_u16(length: usize) -> u16 {
    u16::try_from(length).unwrap_or(u16::MAX)
}

/// `length` as a four-byte wire field (a sequence number's span).
pub(crate) fn wire_u32(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_fields_in_order_and_stops_at_the_end() {
        let mut reader = Reader::new(&[1, 2, 3, 4, 5, 6]);

        assert_eq!(reader.u8(), Some(1));
        assert_eq!(reader.u16(), Some(0x0203));
        assert_eq!(reader.array(), Some([4, 5]));
        assert_eq!(reader.take(2), None);
        assert_eq!(reader.u16(), None);
        assert_eq!(reader.u32(), None);
        assert_eq!(reader.take(1), Some(&[6][..]));
        assert_eq!(reader.u8(), None);
        assert!(reader.rest().is_empty());
    }

    #[test]
    fn reads_a_four_byte_field() {
        let mut reader = Reader::new(&[0, 1, 0, 2, 9]);

        assert_eq!(reader.u32(), Some(0x0001_0002));
        assert_eq!(reader.rest(), &[9]);
    }

    #[test]
    fn lengths_saturate_in_their_fields() {
        assert_eq!(wire_u8(255), 255);
        assert_eq!(wire_u8(256), 255);
        assert_eq!(wire_u16(70_000), u16::MAX);
        assert_eq!(wire_u32(7), 7);
    }
}
