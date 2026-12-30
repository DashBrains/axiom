//! Fields and checksums, written again for the tests.

/// What each value of a byte adds to a checksum, with 0 to 7 bytes behind it.
static TABLE: [[u32; 256]; 8] = {
    let mut tables = [[0; 256]; 8];
    let mut index = 0;
    let mut byte: u32 = 0;
    while index < 256 {
        let mut value = byte;
        let mut bit = 0;
        while bit < 8 {
            value = (value >> 1) ^ if value & 1 == 0 { 0 } else { 0x82f6_3b78 };
            bit += 1;
        }
        tables[0][index] = value;
        index += 1;
        byte += 1;
    }
    let mut behind = 1;
    while behind < 8 {
        let mut index = 0;
        while index < 256 {
            let value: u32 = tables[behind - 1][index];
            tables[behind][index] = (value >> 8) ^ tables[0][(value & 0xff) as usize];
            index += 1;
        }
        behind += 1;
    }
    tables
};

/// Takes 8 bytes at a time, because checksums need most of the time of the
/// tests.
pub(super) fn crc(mut state: u32, bytes: &[u8]) -> u32 {
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        let [a, b, c, d] = state.to_le_bytes();
        state = TABLE[7][usize::from(word[0] ^ a)]
            ^ TABLE[6][usize::from(word[1] ^ b)]
            ^ TABLE[5][usize::from(word[2] ^ c)]
            ^ TABLE[4][usize::from(word[3] ^ d)]
            ^ TABLE[3][usize::from(word[4])]
            ^ TABLE[2][usize::from(word[5])]
            ^ TABLE[1][usize::from(word[6])]
            ^ TABLE[0][usize::from(word[7])];
    }
    for &byte in rest {
        let [low, ..] = state.to_le_bytes();
        state = (state >> 8) ^ TABLE[0][usize::from(low ^ byte)];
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
