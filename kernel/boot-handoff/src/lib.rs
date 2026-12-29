//! Record passed from the Axiom loader to the kernel.

#![no_std]

use core::mem::{align_of, offset_of, size_of};

const MAGIC: [u8; 8] = *b"AXIOMBT\0";
const VERSION: u32 = 0;
const HEADER_BYTES: u32 = 16;

/// Version-zero boot record. The loader passes its physical address in x0.
/// The kernel reads the header before retaining or reclaiming any memory.
#[repr(C)]
pub struct BootHandoff {
    magic: [u8; 8],
    version_le: u32,
    size_le: u32,
}

const _: () = {
    assert!(size_of::<BootHandoff>() == HEADER_BYTES as usize);
    assert!(align_of::<BootHandoff>() <= 8);
    assert!(offset_of!(BootHandoff, version_le) == 8);
    assert!(offset_of!(BootHandoff, size_le) == 12);
};

impl BootHandoff {
    /// The complete record for the current version.
    pub const V0: Self = Self {
        magic: MAGIC,
        version_le: VERSION.to_le(),
        size_le: HEADER_BYTES.to_le(),
    };

    /// Whether the header names the current version and has the prescribed size.
    #[must_use]
    pub fn is_supported(&self) -> bool {
        self.magic == MAGIC
            && u32::from_le(self.version_le) == VERSION
            && u32::from_le(self.size_le) == HEADER_BYTES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_supported_headers() {
        assert!(BootHandoff::V0.is_supported());
        assert!(
            !BootHandoff {
                magic: [0; 8],
                ..BootHandoff::V0
            }
            .is_supported()
        );
        assert!(
            !BootHandoff {
                version_le: 1_u32.to_le(),
                ..BootHandoff::V0
            }
            .is_supported()
        );
        assert!(
            !BootHandoff {
                size_le: (HEADER_BYTES - 1).to_le(),
                ..BootHandoff::V0
            }
            .is_supported()
        );
        assert!(
            !BootHandoff {
                size_le: (HEADER_BYTES + 1).to_le(),
                ..BootHandoff::V0
            }
            .is_supported()
        );
    }
}
