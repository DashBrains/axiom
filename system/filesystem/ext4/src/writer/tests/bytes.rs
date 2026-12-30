//! Fields and checksums, written again for the tests.

const TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index: u32 = 0;
    while index < 256 {
        let mut value = index;
        let mut bit = 0;
        while bit < 8 {
            value = (value >> 1) ^ if value & 1 == 0 { 0 } else { 0x82f6_3b78 };
            bit += 1;
        }
        table[index as usize] = value;
        index += 1;
    }
    table
};

#[expect(
    clippy::cast_lossless,
    reason = "a call for each byte takes most of the time of a debug build"
)]
pub(super) fn crc(mut state: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        state = (state >> 8) ^ TABLE[((state ^ byte as u32) & 0xff) as usize];
    }

    state
}

pub(super) fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub(super) fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub(super) fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub(super) fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn put_be(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

/// The two 16-bit halves of a field.
pub(super) fn split16(bytes: &[u8], low: usize, high: usize) -> u32 {
    u32::from(le16(bytes, low)) | (u32::from(le16(bytes, high)) << 16)
}

pub(super) fn put_split(bytes: &mut [u8], [low, high]: [usize; 2], value: u32) {
    let [a, b, c, d] = value.to_le_bytes();
    bytes[low..low + 2].copy_from_slice(&[a, b]);
    bytes[high..high + 2].copy_from_slice(&[c, d]);
}

/// xorshift64, so that every run is the same.
#[derive(Clone)]
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(stream: u64) -> Self {
        Self(0x4158_494f_4d43_5253 ^ stream.wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;

        self.0
    }

    pub(super) fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }
}
