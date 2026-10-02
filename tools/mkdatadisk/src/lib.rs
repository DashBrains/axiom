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

/// The FAT32 data volume (M14; ADR 0017): what `tools/mkfatdisk` builds,
/// and what the kernel's file-system cases expect to read.
pub mod fat {
    /// 34 MiB: a whole-disk FAT32 volume just above the 65,525-cluster
    /// minimum with 512-byte clusters.
    pub const SECTORS: u32 = 69_632;
    pub const CLUSTER_BYTES: u32 = 512;
    pub const VOLUME_ID: u32 = 0x4158_494f;
    pub const LABEL: [u8; 11] = *b"AXIOM DATA ";

    pub const HELLO: &[u8] = b"hello from the data disk\n";
    pub const README: &[u8] = b"This volume is the Axiom FAT32 test fixture.\n";
    pub const TODO: &[u8] = b"read the FAT\n";
    pub const DEEP: &[u8] = b"deep\n";
    pub const LONG: &[u8] = b"long\n";
    /// Longer than the VFS's 64-byte name limit: shown by its 8.3 alias.
    pub const LONG_NAME: &str =
        "a-name-that-is-longer-than-sixty-four-bytes-and-so-cannot-be-shown.txt";
    /// Its 8.3 alias, as `fatfs` generates it.
    pub const LONG_ALIAS: &str = "A-NAME~1.TXT";
    /// 100,000 bytes: 196 clusters.
    pub const BIG_LEN: usize = 100_000;
    /// `fragmented.bin` is written in two halves around `between.bin`, so
    /// its cluster chain is not contiguous.
    pub const FRAGMENT_HALF: usize = 3_000;
    pub const BETWEEN_LEN: usize = 2_000;

    /// A byte of a seeded pattern; every file's pattern differs.
    pub const fn pattern(seed: u8, index: usize) -> u8 {
        (index as u8).wrapping_mul(31).wrapping_add(seed) ^ (index >> 9) as u8
    }

    pub const BIG_SEED: u8 = 1;
    pub const FRAGMENT_SEEDS: (u8, u8) = (2, 4);
    pub const BETWEEN_SEED: u8 = 3;

    /// Byte `index` of `fragmented.bin`.
    pub const fn fragmented(index: usize) -> u8 {
        if index < FRAGMENT_HALF {
            pattern(FRAGMENT_SEEDS.0, index)
        } else {
            pattern(FRAGMENT_SEEDS.1, index - FRAGMENT_HALF)
        }
    }

    /// Free clusters on the nearly-full variant (`mkfatdisk --nearly-full`)
    /// that the `fat-write` case writes to.
    pub const NEARLY_FULL_FREE: u32 = 64;

    /// The root directory, in creation (and so disk) order.
    pub const ROOT: [&str; 10] = [
        "hello.txt",
        "README.TXT",
        "empty.txt",
        "big.bin",
        "fragmented.bin",
        "between.bin",
        LONG_ALIAS,
        "notes",
        "docs",
        "bin",
    ];
}
