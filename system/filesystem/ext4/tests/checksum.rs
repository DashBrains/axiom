use ext4::checksum::{MetadataSeed, legacy_descriptor, superblock};

const UUID_SEED: &[u8; 10_048] = include_bytes!("vectors/uuid-seed.bin");
const STORED_SEED: &[u8; 10_048] = include_bytes!("vectors/stored-seed.bin");
const LEGACY_32: &[u8; 48] = include_bytes!("vectors/legacy-32.bin");
const LEGACY_64: &[u8; 80] = include_bytes!("vectors/legacy-64.bin");
const SHORT: &[u8; 432] = include_bytes!("vectors/short.bin");

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from(le16(bytes, offset)) | (u32::from(le16(bytes, offset + 2)) << 16)
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    let mut value = [0; N];
    value.copy_from_slice(&bytes[offset..offset + N]);
    value
}

#[test]
fn crc32c_matches_every_structure_with_both_seeds() {
    for vector in [UUID_SEED, STORED_SEED] {
        let sb = field::<1024>(vector, 0);
        let from_uuid = MetadataSeed::from_uuid(&field(&sb, 0x68));
        let seed = if le32(&sb, 0x60) & 0x2000 != 0 {
            let stored = MetadataSeed::from_stored(le32(&sb, 0x270));
            assert_ne!(stored, from_uuid);
            stored
        } else {
            from_uuid
        };
        assert_eq!(superblock(&sb), le32(&sb, 0x3fc));

        let descriptor = &vector[1024..1088];
        assert_eq!(seed.descriptor(0, descriptor), Some(le16(descriptor, 0x1e)));
        let bitmap_checksum =
            u32::from(le16(descriptor, 0x1a)) | (u32::from(le16(descriptor, 0x3a)) << 16);
        assert_eq!(seed.inode_bitmap(&vector[1088..1344]), bitmap_checksum);

        let file = &vector[1344..1600];
        let directory = &vector[1600..1856];
        for (number, inode) in [(12, file), (13, directory)] {
            let inode_seed = seed.inode(number, le32(inode, 0x64));
            let expected = u32::from(le16(inode, 0x7c)) | (u32::from(le16(inode, 0x82)) << 16);
            assert_eq!(inode_seed.record(inode, le16(inode, 0x80)), Some(expected));
        }

        let extent = &vector[1856..3904];
        let tail_start = 12 + 12 * usize::from(le16(extent, 4));
        assert_eq!(tail_start, 2040);
        let file_seed = seed.inode(12, le32(file, 0x64));
        assert_eq!(
            file_seed.block_prefix(&extent[..tail_start]),
            le32(extent, tail_start)
        );

        let attributes = &vector[3904..5952];
        let physical = u64::from(le32(file, 0x68));
        assert_eq!(
            seed.attribute_block(physical, attributes),
            Some(le32(attributes, 0x10))
        );

        let directory_seed = seed.inode(13, le32(directory, 0x64));
        let root = &vector[5952..8000];
        let limit = usize::from(le16(root, 0x20));
        let count = usize::from(le16(root, 0x22));
        assert!(count < limit);
        let tail = field::<8>(root, 0x20 + 8 * limit);
        assert_eq!(
            directory_seed.directory_index(&root[..0x20 + 8 * count], &tail),
            le32(&tail, 4)
        );

        let leaf = &vector[8000..];
        assert_eq!(directory_seed.block_prefix(&leaf[..2036]), le32(leaf, 2044));
    }
}

#[test]
fn narrow_inode_and_bitmap_checksums_match() {
    let seed = MetadataSeed::from_uuid(&field(SHORT, 0));
    let descriptor = &SHORT[16..48];
    let bitmap = &SHORT[48..304];
    let inode = &SHORT[304..];
    let bitmap_sum = seed.inode_bitmap(bitmap);
    assert_eq!(le16(&bitmap_sum.to_le_bytes(), 0), le16(descriptor, 0x1a));
    let sum = seed.inode(2, le32(inode, 0x64)).record(inode, 0).unwrap();
    assert_eq!(le16(&sum.to_le_bytes(), 0), le16(inode, 0x7c));
}

#[test]
fn crc16_matches_both_descriptor_widths() {
    for vector in [LEGACY_32.as_slice(), LEGACY_64.as_slice()] {
        let uuid = field(vector, 0);
        let descriptor = &vector[16..];
        assert_eq!(
            legacy_descriptor(&uuid, 1, descriptor),
            Some(le16(descriptor, 0x1e))
        );
    }
}

#[test]
fn narrow_checksum_on_a_full_size_inode_without_extra_fields() {
    let seed = MetadataSeed::from_uuid(&field(UUID_SEED, 0x68));
    let inode = include_bytes!("vectors/reserved-inode.bin");
    assert_eq!(le16(inode, 0x80), 0);
    let sum = seed.inode(1, le32(inode, 0x64)).record(inode, 0).unwrap();
    assert_eq!(le16(&sum.to_le_bytes(), 0), le16(inode, 0x7c));
}

#[test]
fn narrow_descriptor_checksum_covers_nonzero_group_number_in_disk_order() {
    let seed = MetadataSeed::from_uuid(&field(SHORT, 0));
    let first = &SHORT[16..48];
    assert_eq!(seed.descriptor(0, first), Some(le16(first, 0x1e)));
    let second = include_bytes!("vectors/descriptor32.bin");
    assert_eq!(seed.descriptor(1, second), Some(le16(second, 0x1e)));
}
