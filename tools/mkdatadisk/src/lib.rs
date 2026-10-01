//! The disposable test data disk (M13; ADR 0016): a fixture that the host
//! tool writes and the kernel's `block` test case reads back.
//!
//! - **Sector 0:** a header: magic `AXIOM-DATA-DISK\0`, version `u32` = 1,
//!   reserved `u32` = 0, sector count `u64`, first scratch sector `u64`; the
//!   rest is zero.
//! - **Sectors 1 to `SCRATCH_START - 1`:** a pattern that differs in every
//!   sector, so a read from the wrong place is caught.
//! - **The last `SCRATCH_SECTORS`:** zeroed, for write tests.
//!
//! The image is deterministic. QEMU attaches it with the serial
//! `axiom-data`, which is what the kernel requires before it allows writes.

#![no_std]

pub const SECTOR_SIZE: usize = 512;
/// 1 MiB.
pub const SECTORS: u64 = 2048;
pub const SCRATCH_SECTORS: u64 = 16;
pub const SCRATCH_START: u64 = SECTORS - SCRATCH_SECTORS;
pub const MAGIC: [u8; 16] = *b"AXIOM-DATA-DISK\0";
pub const VERSION: u32 = 1;
/// The serial QEMU gives the disk, and the kernel's write gate.
pub const SERIAL: &[u8] = b"axiom-data";

/// The expected contents of sector `number`.
pub fn sector(number: u64, out: &mut [u8; SECTOR_SIZE]) {
    out.fill(0);
    if number == 0 {
        out[..16].copy_from_slice(&MAGIC);
        out[16..20].copy_from_slice(&VERSION.to_le_bytes());
        out[24..32].copy_from_slice(&SECTORS.to_le_bytes());
        out[32..40].copy_from_slice(&SCRATCH_START.to_le_bytes());
        return;
    }
    if number >= SCRATCH_START {
        return;
    }
    out[..8].copy_from_slice(&number.to_le_bytes());
    for (index, byte) in out.iter_mut().enumerate().skip(8) {
        let mixed =
            (number as u32).wrapping_mul(0x9e37_79b9) ^ (index as u32).wrapping_mul(0x85eb_ca6b);
        *byte = (mixed >> 13) as u8;
    }
}

/// Whether `bytes` is this fixture's header.
pub fn is_header(bytes: &[u8; SECTOR_SIZE]) -> bool {
    let mut expected = [0u8; SECTOR_SIZE];
    sector(0, &mut expected);
    *bytes == expected
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::collections::HashSet;
    use std::vec::Vec;

    use super::*;

    #[test]
    fn every_data_sector_is_distinct_and_numbered() {
        let mut seen = HashSet::new();
        let mut bytes = [0u8; SECTOR_SIZE];
        for number in 1..SCRATCH_START {
            sector(number, &mut bytes);
            assert_eq!(u64::from_le_bytes(bytes[..8].try_into().unwrap()), number);
            assert!(seen.insert(bytes.to_vec()), "sector {number} repeats");
        }
    }

    #[test]
    fn header_and_scratch() {
        let mut bytes = [0u8; SECTOR_SIZE];
        sector(0, &mut bytes);
        assert!(is_header(&bytes));
        bytes[3] ^= 1;
        assert!(!is_header(&bytes));
        sector(SCRATCH_START, &mut bytes);
        assert!(bytes.iter().all(|&b| b == 0));
        sector(SECTORS - 1, &mut bytes);
        assert!(bytes.iter().all(|&b| b == 0));
        let mut one = [0u8; SECTOR_SIZE];
        sector(1, &mut one);
        let ones: Vec<u8> = one.to_vec();
        assert_ne!(ones, [0u8; SECTOR_SIZE].to_vec());
    }
}
