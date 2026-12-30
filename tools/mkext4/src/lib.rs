//! Deterministic ext4 images for host tests.

mod empty;
mod encode;

pub use empty::{EmptyImage, empty};

/// The filesystem block sizes used by the test images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockSize {
    KiB1,
    KiB2,
    KiB4,
}

impl BlockSize {
    pub fn bytes(self) -> u16 {
        1024 << self.log()
    }

    fn log(self) -> u32 {
        match self {
            Self::KiB1 => 0,
            Self::KiB2 => 1,
            Self::KiB4 => 2,
        }
    }
}
