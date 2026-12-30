use ext4::{
    BlockRead, Corruption, DeviceError, FeatureWord, FeatureWords, Health, MountError,
    SuperblockField, Unsupported, Volume, VolumeInfo,
};
use mkext4::{BlockSize, empty};

struct Device {
    prefix: Vec<u8>,
    size: u64,
    reads: usize,
    fail_read: bool,
}

impl Device {
    fn new(block_size: BlockSize) -> Self {
        let image = empty(block_size);
        Self {
            prefix: image.bytes()[..4096].to_vec(),
            size: image.bytes().len() as u64,
            reads: 0,
            fail_read: false,
        }
    }

    fn sb(&mut self) -> &mut [u8] {
        &mut self.prefix[1024..2048]
    }

    fn word(&mut self, offset: usize, value: u32) {
        self.sb()[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn half(&mut self, offset: usize, value: u16) {
        self.sb()[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn checksum(&mut self) {
        // This test-only reference loop also works when the reader skips a check.
        let mut crc = u32::MAX;
        for &byte in &self.sb()[..0x3fc] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1));
            }
        }
        self.word(0x3fc, crc);
    }

    fn inspect(&mut self) -> Result<VolumeInfo, MountError> {
        let reads = self.reads;
        let result = Volume::inspect(self);
        assert_eq!(self.reads - reads, usize::from(self.size >= 4096));
        result
    }

    fn checked(&mut self) -> Result<VolumeInfo, MountError> {
        self.checksum();
        self.inspect()
    }

    fn blocks(&mut self, count: u64) {
        let bytes = count.to_le_bytes();
        self.sb()[0x04..0x08].copy_from_slice(&bytes[..4]);
        self.sb()[0x150..0x154].copy_from_slice(&bytes[4..]);
    }

    fn blocks_per_group(&mut self, count: u32) {
        self.word(0x20, count);
        self.word(0x24, count);
    }
}

impl BlockRead for Device {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        assert_eq!((offset, buffer.len()), (0, 4096));
        assert!(self.size >= 4096);
        self.reads += 1;
        if self.fail_read {
            return Err(DeviceError);
        }

        buffer.copy_from_slice(&self.prefix);
        Ok(())
    }
}

fn corrupted(field: SuperblockField) -> MountError {
    MountError::Corrupted(Corruption::Superblock(field))
}

#[test]
fn reports_identity_and_geometry_for_all_block_sizes() {
    for size in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        let mut device = Device::new(size);
        device.sb()[0x78..0x7b].copy_from_slice(&[b'x', 0, 0xff]);
        assert_eq!(
            device.checked(),
            Ok(VolumeInfo {
                uuid: *b"AXIOM-MKEXT4-001",
                label: [b'x', 0, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                block_size: u32::from(size.bytes()),
                block_count: 2048,
                inode_count: 128,
                features: FeatureWords {
                    compatible: 0xc,
                    incompatible: 0x2c2,
                    read_only_compatible: 0x46b,
                },
                metadata_checksummed: true,
                health: Health::Clean,
            })
        );
    }
}

#[test]
fn device_size_boundary_and_read_retry() {
    let mut device = Device::new(BlockSize::KiB4);
    device.size = 4095;
    device.fail_read = true;
    assert_eq!(device.inspect(), Err(MountError::TooSmall));

    device.size += 1;
    assert_eq!(device.inspect(), Err(MountError::Device));
    device.fail_read = false;
    device.blocks(1);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::DescriptorTable))
    );

    device.size = 8192;
    device.blocks(2);
    assert_eq!(device.checked().unwrap().block_count, 2);
}

#[test]
fn each_feature_bit_set_and_clear() {
    let mut device = Device::new(BlockSize::KiB4);
    let defaults = [0xc, 0x2c2, 0x46b];
    for (word_index, base) in defaults.into_iter().enumerate() {
        let offset = 0x5c + 4 * word_index;
        for bit in 0..32 {
            let mask = 1u32 << bit;
            for set in [false, true] {
                let word = if set { base | mask } else { base & !mask };
                device.word(offset, word);
                let expected = match (word_index, mask, set) {
                    (1, 0x2 | 0x40, false) => Some(Unsupported::MissingFeatures(mask).into()),
                    (1, 0x2 | 0x4 | 0x40 | 0x80 | 0x200 | 0x2000, true) => None,
                    (1, _, true) => Some(
                        Unsupported::Features {
                            word: FeatureWord::Incompatible,
                            bits: mask,
                        }
                        .into(),
                    ),
                    (2, 0x10, true) => Some(corrupted(SuperblockField::FeatureCombination)),
                    (2, 0x200, true) => Some(
                        Unsupported::Features {
                            word: FeatureWord::ReadOnlyCompatible,
                            bits: mask,
                        }
                        .into(),
                    ),
                    _ => None,
                };

                let result = device.checked();
                if let Some(error) = expected {
                    assert_eq!(
                        result,
                        Err(error),
                        "word {word_index}, bit {bit}, set {set}"
                    );
                    continue;
                }

                let info = result.unwrap();
                let observed = match word_index {
                    0 => info.features.compatible,
                    1 => info.features.incompatible,
                    2 => info.features.read_only_compatible,
                    _ => unreachable!(),
                };
                assert_eq!(observed, word);
                let recovery = set && matches!((word_index, mask), (1, 0x4) | (2, 0x10000));
                assert_eq!(
                    info.health,
                    if recovery {
                        Health::NeedsRecovery
                    } else {
                        Health::Clean
                    }
                );
                assert_eq!(
                    info.metadata_checksummed,
                    word_index != 2 || word & 0x400 != 0
                );
            }
        }
        device.word(offset, base);
    }
}

#[test]
fn checksum_combinations_and_external_journal() {
    let mut device = Device::new(BlockSize::KiB4);
    device.word(0x64, 0x07b);
    device.sb()[0x175] = 42;
    device.word(0xe0, 0);
    assert!(!device.inspect().unwrap().metadata_checksummed);

    device.word(0x60, 0x22c2);
    assert_eq!(
        device.inspect(),
        Err(corrupted(SuperblockField::FeatureCombination))
    );

    device.word(0x64, 0x46b);
    assert_eq!(
        device.inspect(),
        Err(corrupted(SuperblockField::ChecksumType))
    );
    device.sb()[0x175] = 1;
    assert_eq!(device.checked().unwrap().health, Health::Clean);
}

#[test]
fn reports_first_failure_in_check_order() {
    let mut device = Device::new(BlockSize::KiB4);
    device.fail_read = true;
    device.half(0x38, 0);
    device.word(0x4c, 2);
    device.word(0x48, 1);
    device.sb()[0x175] = 0;
    device.word(0x60, 0x8000_22c2);
    device.word(0x64, 0x47b);
    device.word(0x18, 3);
    device.half(0x3a, 6);

    assert_eq!(device.inspect(), Err(MountError::Device));
    device.fail_read = false;
    assert_eq!(device.inspect(), Err(MountError::NotExt4));
    device.half(0x38, 0xef53);
    assert_eq!(device.inspect(), Err(Unsupported::Revision(2).into()));
    device.word(0x4c, 1);
    assert_eq!(device.inspect(), Err(Unsupported::Creator(1).into()));
    device.word(0x48, 0);
    assert_eq!(
        device.inspect(),
        Err(corrupted(SuperblockField::ChecksumType))
    );
    device.sb()[0x175] = 1;
    assert_eq!(device.inspect(), Err(corrupted(SuperblockField::Checksum)));
    assert_eq!(
        device.checked(),
        Err(Unsupported::Features {
            word: FeatureWord::Incompatible,
            bits: 0x8000_0000
        }
        .into())
    );
    device.word(0x60, 0x22c2);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::FeatureCombination))
    );
    device.word(0x64, 0x46b);
    assert_eq!(device.checked(), Err(Unsupported::LogBlockSize(3).into()));
    device.word(0x18, 2);
    assert_eq!(device.checked().unwrap().health, Health::NeedsRecovery);
    device.half(0x3a, 2);
    assert_eq!(device.checked().unwrap().health, Health::HasErrors);
    device.half(0x3a, 0);
    assert_eq!(device.checked().unwrap().health, Health::NotClean);
    device.half(0x3a, 1);
    assert_eq!(device.checked().unwrap().health, Health::Clean);
}

#[test]
fn last_orphan_outranks_errors_even_when_marked_clean() {
    let mut device = Device::new(BlockSize::KiB4);
    device.half(0x3a, 3);
    assert_eq!(device.checked().unwrap().health, Health::HasErrors);
    device.word(0xe8, 1);
    assert_eq!(device.checked().unwrap().health, Health::NeedsRecovery);
}

#[test]
fn cluster_and_first_data_block_rules() {
    for (size, invalid_first) in [(BlockSize::KiB1, 0), (BlockSize::KiB4, 1)] {
        let mut device = Device::new(size);
        let log = if size == BlockSize::KiB1 { 0 } else { 2 };
        device.word(0x1c, log + 1);
        assert_eq!(device.checked(), Err(corrupted(SuperblockField::Clusters)));
        device.word(0x1c, log);
        device.word(0x24, u32::from(size.bytes()) * 8 - 1);
        assert_eq!(device.checked(), Err(corrupted(SuperblockField::Clusters)));
        device.word(0x24, u32::from(size.bytes()) * 8);
        device.word(0x14, invalid_first);
        assert_eq!(
            device.checked(),
            Err(corrupted(SuperblockField::FirstDataBlock))
        );

        device.word(0x14, 1 - invalid_first);
        device.blocks(u64::from(1 - invalid_first));
        assert_eq!(
            device.checked(),
            Err(corrupted(SuperblockField::BlockCount))
        );
    }
}

#[test]
fn volume_byte_count_and_64bit_rules() {
    let mut device = Device::new(BlockSize::KiB4);
    device.size -= 1;
    assert_eq!(
        device.inspect(),
        Err(corrupted(SuperblockField::BlockCount))
    );
    device.size += 1;
    assert!(device.inspect().is_ok());

    device.blocks(u64::MAX);
    device.size = u64::MAX;
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::BlockCount))
    );

    device.blocks((1 << 32) + 2048);
    device.word(0x60, 0x242);
    device.half(0xfe, 64);
    assert_eq!(device.checked().unwrap().block_count, 2048);
    device.half(0xfe, 0);
    assert_eq!(device.checked().unwrap().block_count, 2048);

    device.word(0x60, 0x2c2);
    device.word(0, 131_073 * 128);
    device.half(0xfe, 64);
    assert_eq!(device.checked().unwrap().block_count, (1 << 32) + 2048);
    device.half(0xfe, 65);
    assert_eq!(
        device.checked(),
        Err(Unsupported::DescriptorSize(65).into())
    );
}

#[test]
fn group_and_inode_size_bounds() {
    for size in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        let mut device = Device::new(size);
        let bs = u32::from(size.bytes());
        let capacity = 8 * bs;
        device.blocks(256 + u64::from(size == BlockSize::KiB1));

        for (count, accepted) in [
            (0, false),
            (248, false),
            (255, false),
            (256, true),
            (257, false),
            (capacity, true),
            (capacity + 1, false),
            (capacity + 8, false),
        ] {
            device.blocks_per_group(count);
            let result = device.checked();
            if accepted {
                assert!(
                    result.is_ok(),
                    "{size:?} blocks per group {count}: {result:?}"
                );
            } else {
                assert_eq!(result, Err(corrupted(SuperblockField::BlocksPerGroup)));
            }
        }
        device.blocks_per_group(capacity);
        for (inode_size, accepted) in [
            (64, false),
            (127, false),
            (128, true),
            (129, false),
            (size.bytes(), true),
            (size.bytes() + 1, false),
            (2 * size.bytes(), false),
        ] {
            device.half(0x58, inode_size);
            device.half(0x15c, 0);
            let result = device.checked();
            if accepted {
                assert!(result.is_ok());
            } else {
                assert_eq!(result, Err(Unsupported::InodeSize(inode_size).into()));
            }
        }
        device.half(0x58, size.bytes() / 4);
        for (count, accepted) in [
            (0, false),
            (1, false),
            (4, false),
            (7, false),
            (8, true),
            (capacity, true),
            (capacity + 1, false),
            (capacity + 8, false),
        ] {
            device.word(0x28, count);
            device.word(0, 3 * count);
            // With three groups, four inodes per group would satisfy the
            // reserved-inode and inode-table alignment rules.
            device.blocks(u64::from(2 * capacity + 1) + u64::from(size == BlockSize::KiB1));
            device.size = u64::MAX;
            let result = device.checked();
            if accepted {
                assert!(result.is_ok());
            } else {
                assert_eq!(result, Err(corrupted(SuperblockField::InodesPerGroup)));
            }
        }

        device.half(0x58, 128);
        device.word(0x28, bs / 128 + 8);
        device.word(0, 3 * (bs / 128 + 8));
        if bs > 1024 {
            assert_eq!(
                device.checked(),
                Err(corrupted(SuperblockField::InodesPerGroup))
            );
        }
    }
}

#[test]
fn one_kib_groups_exclude_the_zero_block_and_use_narrow_descriptors() {
    let mut device = Device::new(BlockSize::KiB1);
    device.size = u64::MAX;
    for full_groups in [1, 2] {
        device.blocks(1 + u64::from(full_groups) * 8192);
        device.word(0, full_groups * 128);
        assert!(device.checked().is_ok());
        device.blocks(2 + u64::from(full_groups) * 8192);
        assert_eq!(
            device.checked(),
            Err(corrupted(SuperblockField::InodeCount))
        );
    }

    device.blocks(4);
    device.word(0, 128);
    device.half(0xce, 1);
    assert!(device.checked().is_ok());
    device.half(0xce, 2);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::DescriptorTable))
    );

    device.half(0xce, 0);
    device.word(0x60, 0x242);
    device.blocks_per_group(256);
    let max_groups = 255 * 32;
    device.blocks(1 + u64::from(max_groups) * 256);
    device.word(0, max_groups * 128);
    assert!(device.checked().is_ok());
    device.blocks(2 + u64::from(max_groups) * 256);
    device.word(0, (max_groups + 1) * 128);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::DescriptorTable))
    );
}

#[test]
fn missing_features_precede_refused_incompatible_bits_and_bigalloc() {
    let mut device = Device::new(BlockSize::KiB4);
    device.word(0x60, 0x8000_0282);
    device.word(0x64, 0x66b);
    assert_eq!(
        device.checked(),
        Err(Unsupported::MissingFeatures(0x40).into())
    );

    device.word(0x60, 0x8000_02c2);
    assert_eq!(
        device.checked(),
        Err(Unsupported::Features {
            word: FeatureWord::Incompatible,
            bits: 0x8000_0000
        }
        .into())
    );

    device.word(0x60, 0x2c2);
    assert_eq!(
        device.checked(),
        Err(Unsupported::Features {
            word: FeatureWord::ReadOnlyCompatible,
            bits: 0x200
        }
        .into())
    );
}

#[test]
fn group_and_inode_counts_fit_u32() {
    let mut device = Device::new(BlockSize::KiB4);
    device.size = u64::MAX;
    device.blocks_per_group(256);
    device.word(0x28, 16);

    device.blocks(u64::from(u32::MAX) * 256);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::InodeCount))
    );
    device.blocks(u64::from(u32::MAX) * 256 + 1);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::GroupCount))
    );

    device.blocks(u64::from(u32::MAX / 16) * 256);
    device.word(0, (u32::MAX / 16) * 16);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::DescriptorTable))
    );
    device.blocks(u64::from(u32::MAX / 16) * 256 + 1);
    device.word(0, 0);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::InodeCount))
    );

    device.blocks(513);
    device.word(0, 48);
    assert!(device.checked().is_ok());
    device.word(0, 49);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::InodeCount))
    );
}

#[test]
fn inode_fields_and_descriptor_table_boundaries() {
    let mut device = Device::new(BlockSize::KiB4);
    for (number, accepted) in [(10, false), (11, true), (128, true), (129, false)] {
        device.word(0x54, number);
        let result = device.checked();
        if accepted {
            assert!(result.is_ok());
        } else {
            assert_eq!(
                result,
                Err(corrupted(SuperblockField::FirstUnreservedInode))
            );
        }
    }
    device.word(0x54, 11);
    device.half(0x15c, 128);
    assert!(device.checked().is_ok());
    device.half(0x15c, 129);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::ExtraInodeSize))
    );
    device.word(0x64, 0x42b);

    device.half(0xce, 2046);
    assert!(device.checked().is_ok());
    device.half(0xce, 2047);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::DescriptorTable))
    );

    device.half(0xce, 0);
    let max_groups = (32768 - 1) * 64;
    device.size = u64::MAX;
    device.blocks(u64::from(max_groups) * 32768);
    device.word(0, max_groups * 128);
    assert!(device.checked().is_ok());
    device.blocks(u64::from(max_groups) * 32768 + 1);
    device.word(0, (max_groups + 1) * 128);
    assert_eq!(
        device.checked(),
        Err(corrupted(SuperblockField::DescriptorTable))
    );
}
