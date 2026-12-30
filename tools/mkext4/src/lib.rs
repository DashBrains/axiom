//! Deterministic ext4 images for host tests.

mod encode;
mod image;
mod sets;

pub use image::Image;
pub use sets::{Set, generate};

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

/// A dense copy of the small empty image for in-memory tests.
pub struct EmptyImage {
    image: Image,
    bytes: Vec<u8>,
}

impl EmptyImage {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn manifest(&self) -> &str {
        self.image.manifest()
    }
}

/// Builds the empty image with root, lost+found, and an internal journal.
pub fn empty(block_size: BlockSize) -> EmptyImage {
    let image = generate(Set::Empty, block_size);
    let bytes = image.dense();

    EmptyImage { image, bytes }
}
