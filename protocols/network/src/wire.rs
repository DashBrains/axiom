//! Bounds-checked reading of the protocol's little-endian fields.

/// A cursor over received bytes. Every read either returns the field or
/// `None` when too few bytes remain, so a decoder never indexes.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    pub(crate) fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (field, rest) = self.bytes.split_first_chunk::<N>()?;
        self.bytes = rest;

        Some(*field)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        let [byte] = self.take()?;

        Some(byte)
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    /// A byte that is 0 or 1; anything else is `None`.
    pub(crate) fn flag(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// `N` consecutive `u32` values.
    pub(crate) fn words<const N: usize>(&mut self) -> Option<[u32; N]> {
        let mut words = [0; N];
        for word in &mut words {
            *word = self.u32()?;
        }

        Some(words)
    }

    /// Everything not yet read.
    pub(crate) const fn rest(self) -> &'a [u8] {
        self.bytes
    }

    /// `Some` only if every byte was read.
    pub(crate) const fn finish(self) -> Option<()> {
        if self.bytes.is_empty() {
            Some(())
        } else {
            None
        }
    }
}
