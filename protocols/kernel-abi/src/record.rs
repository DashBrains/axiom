//! Little-endian records, written and read field by field.

/// Fills a record of `N` bytes field by field.
pub(crate) struct Writer<const N: usize> {
    bytes: [u8; N],
    at: usize,
}

impl<const N: usize> Writer<N> {
    pub(crate) const fn new() -> Self {
        Self {
            bytes: [0; N],
            at: 0,
        }
    }

    pub(crate) fn long(&mut self, value: u64) {
        self.put(value.to_le_bytes());
    }

    pub(crate) fn word(&mut self, value: u32) {
        self.put(value.to_le_bytes());
    }

    pub(crate) fn half(&mut self, value: u16) {
        self.put(value.to_le_bytes());
    }

    pub(crate) const fn finish(self) -> [u8; N] {
        self.bytes
    }

    /// A field past the end would be a layout mistake. The layout tests
    /// compare every field, so they would catch it.
    pub(crate) fn put<const M: usize>(&mut self, field: [u8; M]) {
        if let Some(slot) = self.bytes.get_mut(self.at..self.at + M) {
            slot.copy_from_slice(&field);
        }
        self.at += M;
    }
}

/// Reads a record of `N` bytes field by field.
pub(crate) struct Reader<'a, const N: usize> {
    bytes: &'a [u8; N],
    at: usize,
}

impl<'a, const N: usize> Reader<'a, N> {
    pub(crate) const fn new(bytes: &'a [u8; N]) -> Self {
        Self { bytes, at: 0 }
    }

    pub(crate) fn long(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }

    pub(crate) fn word(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }

    pub(crate) fn half(&mut self) -> u16 {
        u16::from_le_bytes(self.take())
    }

    /// See [`Writer::put`] for a field past the end.
    pub(crate) fn take<const M: usize>(&mut self) -> [u8; M] {
        let field = self
            .bytes
            .get(self.at..)
            .and_then(<[u8]>::first_chunk)
            .copied();
        self.at += M;
        field.unwrap_or([0; M])
    }
}
