use alloc::vec;

use crate::{DeviceError, Volume};

use super::*;

const MAGIC: u32 = 0xc03b_3998;
const WORD: u32 = 0x4158_494f;
const UUID: [u8; 16] = *b"test journalUUID";
const SUPER: usize = 1024;
const SEQUENCE: u32 = u32::MAX;
const NOBLE: &[u8] = include_bytes!("../../tests/images/noble-4k.sparse");
const RESOLUTE: &[u8] = include_bytes!("../../tests/images/resolute-4k.sparse");
const INDEX: &[u8] = include_bytes!("../../tests/images/index-1k.sparse");
const FOREIGN_V3: &[u8] = include_bytes!("../../tests/images/journal-v3-1k.sparse");
const DIRTY: &[u8] = include_bytes!("../../tests/images/dirty-4k.sparse");

struct Disk {
    bytes: Vec<u8>,
    block_size: usize,
    reads: usize,
    budget: usize,
    fail: Option<usize>,
}

impl Disk {
    fn fixture(packed: &[u8]) -> Self {
        assert_eq!(&packed[..8], b"AXSPARSE");
        let count = little32(packed, 12);
        let size = u64::from_le_bytes(packed[16..24].try_into().unwrap());
        let mut bytes = vec![0; usize::try_from(size).unwrap()];
        let mut offset = 32;
        for _ in 0..count {
            let start = usize::try_from(u64::from_le_bytes(
                packed[offset..offset + 8].try_into().unwrap(),
            ))
            .unwrap();
            let len = little32(packed, offset + 8) as usize;
            offset += 12;
            bytes[start..start + len].copy_from_slice(&packed[offset..offset + len]);
            offset += len;
        }
        assert_eq!(offset, packed.len());
        let block_size = 1024 << little32(&bytes, SUPER + 0x18);
        Self {
            bytes,
            block_size,
            reads: 0,
            budget: 4096,
            fail: None,
        }
    }

    fn sb(&self) -> &[u8] {
        &self.bytes[SUPER..SUPER + 1024]
    }

    fn sb_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[SUPER..SUPER + 1024]
    }

    fn change_super(&mut self, edit: impl FnOnce(&mut [u8])) {
        edit(self.sb_mut());
        fix_super(self.sb_mut());
    }

    fn descriptor(&self) -> usize {
        (little32(self.sb(), 0x14) as usize + 1) * self.block_size
    }

    fn inode(&self, number: u32) -> usize {
        let per_group = little32(self.sb(), 0x28);
        let index = (number - 1) % per_group;
        let group = (number - 1) / per_group;
        let descriptor = self.descriptor() + group as usize * 64;
        let table = little32(&self.bytes, descriptor + 8) as usize;
        table * self.block_size + index as usize * usize::from(little16(self.sb(), 0x58))
    }

    fn change_inode(&mut self, number: u32, change: impl FnOnce(&mut [u8])) {
        let offset = self.inode(number);
        let size = usize::from(little16(self.sb(), 0x58));
        let volume_seed = self.volume_seed();
        let raw = &mut self.bytes[offset..offset + size];
        change(raw);
        let generation = little32(raw, 0x64);
        let seed = crc(
            volume_seed,
            [&number.to_le_bytes(), &generation.to_le_bytes()],
        );
        let high = little16(raw, 0x80) >= 4;
        raw[0x7c..0x7e].fill(0);
        if high {
            raw[0x82..0x84].fill(0);
        }
        let sum = crc(seed, [&*raw]).to_le_bytes();
        raw[0x7c..0x7e].copy_from_slice(&sum[..2]);
        if high {
            raw[0x82..0x84].copy_from_slice(&sum[2..]);
        }
    }

    fn volume_seed(&self) -> u32 {
        if little32(self.sb(), 0x60) & 0x2000 != 0 {
            little32(self.sb(), 0x270)
        } else {
            crc(u32::MAX, [&self.sb()[0x68..0x78]])
        }
    }

    fn journal_start(&self) -> usize {
        little32(&self.bytes, self.inode(8) + 0x28 + 20) as usize
    }

    fn block(&self, physical: usize) -> &[u8] {
        &self.bytes[physical * self.block_size..(physical + 1) * self.block_size]
    }

    fn block_mut(&mut self, physical: usize) -> &mut [u8] {
        &mut self.bytes[physical * self.block_size..(physical + 1) * self.block_size]
    }

    fn log(&mut self, logical: usize) -> &mut [u8] {
        self.block_mut(self.journal_start() + logical)
    }

    fn ours(&mut self, start: u32, sequence: u32) {
        let header = self.log(0);
        header[0x30..0x40].copy_from_slice(&UUID);
        put_be(header, 0x18, sequence);
        put_be(header, 0x1c, start);
        put_be(header, 0x28, 0x12);
        header[0x50] = 4;
        put_be(header, 0xf4, WORD);
        self.mark();
    }

    fn mark(&mut self) {
        let mut times = [0; 14];
        times[..10].copy_from_slice(&self.sb()[0x2c..0x36]);
        times[10..].copy_from_slice(&self.sb()[0x40..0x44]);
        let header = self.log(0);
        let mark = crc(u32::MAX, [&header[..0xf8], &times]);
        put_be(header, 0xf8, mark);
        seal(&mut header[..1024], 0xfc, u32::MAX);
    }

    fn dirty(&mut self) {
        self.change_super(|sb| {
            let flags = little32(sb, 0x60) | 4;
            put_le(sb, 0x60, flags);
            if little32(sb, 0x5c) & 0x1000 != 0 {
                let flags = little32(sb, 0x64) | 0x10000;
                put_le(sb, 0x64, flags);
            }
        });
        self.ours(1, SEQUENCE);
    }

    fn tx(&mut self, start: (usize, u32), images: &[(u64, &[u8])]) -> usize {
        let (at, sequence) = start;
        let size = self.block_size;
        let capacity = (size - 32) / 16;
        let mut next = at;
        for chunk in images.chunks(capacity) {
            record(self.log(next), 1, sequence);
            let descriptor = next;
            next += 1;
            let mut offset = 12;
            for (index, &(target, image)) in chunk.iter().enumerate() {
                let payload = self.log(next);
                payload.copy_from_slice(image);
                let escape = payload[..4] == MAGIC.to_be_bytes();
                if escape {
                    payload[..4].fill(0);
                }
                let tag_checksum =
                    crc(crc(u32::MAX, [&UUID]), [&sequence.to_be_bytes(), &*payload]);
                let tag = self.log(descriptor);
                let target = target.to_be_bytes();
                tag[offset..offset + 4].copy_from_slice(&target[4..]);
                tag[offset + 8..offset + 12].copy_from_slice(&target[..4]);
                put_be(
                    tag,
                    offset + 4,
                    u32::from(escape)
                        | if index == 0 { 0 } else { 2 }
                        | if index + 1 == chunk.len() { 8 } else { 0 },
                );
                put_be(tag, offset + 12, tag_checksum);
                offset += if index == 0 { 32 } else { 16 };
                next += 1;
            }
            seal(self.log(descriptor), size - 4, crc(u32::MAX, [&UUID]));
        }
        let commit = self.log(next);
        record(commit, 2, sequence);
        put_be(commit, 0x2c, WORD);
        put_be(commit, 0x34, 1_704_067_200);
        seal(commit, 0x10, crc(u32::MAX, [&UUID]));

        next + 1
    }

    fn reseal(&mut self, logical: usize, field: usize) {
        seal(self.log(logical), field, crc(u32::MAX, [&UUID]));
    }
}

impl BlockRead for Disk {
    fn size(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read(&mut self, offset: u64, output: &mut [u8]) -> Result<(), DeviceError> {
        let index = usize::try_from(offset).unwrap();
        assert!(
            offset == 0 && output.len() == 4096
                || index.is_multiple_of(self.block_size) && output.len() == self.block_size
        );
        assert!(index + output.len() <= self.bytes.len());
        self.reads += 1;
        assert!(
            self.reads <= self.budget,
            "read count exceeded {}",
            self.budget
        );
        if self.fail == Some(self.reads) {
            return Err(DeviceError);
        }
        output.copy_from_slice(&self.bytes[index..index + output.len()]);
        Ok(())
    }
}

fn little16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn little32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn put_be(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn put_le(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

// Bitwise reference implementation kept independent of the crate's crc digest.
fn crc<const N: usize>(mut state: u32, pieces: [&[u8]; N]) -> u32 {
    for bytes in pieces {
        for &byte in bytes {
            state ^= u32::from(byte);
            for _ in 0..8 {
                let bit = state & 1;
                state = (state >> 1) ^ if bit == 0 { 0 } else { 0x82f6_3b78 };
            }
        }
    }

    state
}

fn seal(block: &mut [u8], field: usize, seed: u32) {
    put_be(block, field, 0);
    let sum = crc(seed, [&*block]);
    put_be(block, field, sum);
}

fn fix_super(sb: &mut [u8]) {
    let sum = crc(u32::MAX, [&sb[..0x3fc]]);
    put_le(sb, 0x3fc, sum);
}

fn record(block: &mut [u8], kind: u32, sequence: u32) {
    block.fill(0);
    put_be(block, 0, MAGIC);
    put_be(block, 4, kind);
    put_be(block, 8, sequence);
}

fn refuse(disk: &mut Disk, expected: Refusal) {
    disk.reads = 0;
    assert_eq!(prepare(disk).unwrap_err(), expected);
}

#[test]
fn clean_and_foreign_volumes_are_classified_without_replay() {
    for fixture in [NOBLE, RESOLUTE, INDEX] {
        let mut disk = Disk::fixture(fixture);
        let prepared = prepare(&mut disk).unwrap();
        assert_eq!(prepared.state, State::Clean { owned: false });
        assert!(prepared.images.is_empty());
        disk.ours(0, SEQUENCE);
        assert_eq!(
            prepare(&mut disk).unwrap().state,
            State::Clean { owned: true }
        );
    }

    for fixture in [DIRTY, FOREIGN_V3] {
        let mut foreign = Disk::fixture(fixture);
        refuse(&mut foreign, Refusal::NeedsRecovery);
    }
}

#[test]
fn debugfs_commit_is_foreign_even_with_an_unchanged_owned_header() {
    let mut disk = Disk::fixture(FOREIGN_V3);
    put_be(disk.log(0), 0xf4, WORD);
    disk.mark();
    refuse(&mut disk, Refusal::NeedsRecovery);
}

#[test]
fn orphan_recovery_state_always_requires_foreign_recovery() {
    for marked in [false, true] {
        let mut disk = Disk::fixture(NOBLE);
        disk.change_super(|sb| sb[0x3a] = 5);
        if marked {
            disk.ours(0, SEQUENCE);
        }
        assert_eq!(little32(disk.sb(), 0x60) & 4, 0);
        assert_eq!(little32(disk.sb(), 0x64) & 0x10000, 0);
        assert_eq!(little32(disk.sb(), 0xe8), 0);
        assert_eq!(&disk.log(0)[0x1c..0x20], &[0; 4]);
        refuse(&mut disk, Refusal::NeedsRecovery);
        assert!(matches!(
            Volume::mount(disk),
            Err(MountError::NeedsRecovery)
        ));
    }
}

#[test]
fn errors_precede_recovery_and_ownership() {
    let mut disk = Disk::fixture(NOBLE);
    disk.change_super(|sb| sb[0x3a] = 7);
    refuse(&mut disk, Refusal::HasErrors);

    disk.change_super(|sb| sb[0x3a] = 5);
    put_be(disk.log(0), 0x20, 1);
    refuse(&mut disk, Refusal::HasErrors);
    put_be(disk.log(0), 0x20, 0);
    disk.change_super(|sb| sb[0x3a] = 0);
    refuse(&mut disk, Refusal::NeedsRecovery);

    disk.ours(0, SEQUENCE);
    refuse(&mut disk, Refusal::Corrupted);
}

#[test]
fn feature_masks_and_writable_inode_limits_are_checked() {
    for (offset, required) in [(0x5c, 0x4_u32), (0x60, 0xc2_u32), (0x64, 0x44a_u32)] {
        for bit in (0..32_u32)
            .map(|shift| 1 << shift)
            .filter(|bit| required & bit != 0)
        {
            let mut disk = Disk::fixture(NOBLE);
            disk.change_super(|sb| {
                let flags = little32(sb, offset) & !bit;
                put_le(sb, offset, flags);
            });
            assert!(matches!(
                prepare(&mut disk),
                Err(Refusal::Unsupported | Refusal::Superblock(_))
            ));
        }
    }

    for (offset, mask) in [(0x5c, 0x200), (0x60, 0x10), (0x64, 0x200), (0x64, 0x10000)] {
        let mut disk = Disk::fixture(NOBLE);
        disk.change_super(|sb| {
            let flags = little32(sb, offset) | mask;
            put_le(sb, offset, flags);
        });
        assert!(matches!(
            prepare(&mut disk),
            Err(Refusal::Unsupported | Refusal::Superblock(_))
        ));
    }

    let mut disk = Disk::fixture(NOBLE);
    disk.change_super(|sb| sb[0x174] = 7);
    refuse(&mut disk, Refusal::Unsupported);
    let mut disk = Disk::fixture(NOBLE);
    disk.change_super(|sb| sb[0x15e..0x160].copy_from_slice(&129_u16.to_le_bytes()));
    refuse(&mut disk, Refusal::Corrupted);
}

#[test]
fn journal_header_checks_fields_and_mark_halves() {
    for (offset, value, expected) in [
        (0, 0, Refusal::Header),
        (4, 3, Refusal::Header),
        (0x0c, 1024, Refusal::Header),
        (0x10, 1023, Refusal::Header),
        (0x10, 1025, Refusal::Header),
        (0x14, 2, Refusal::Header),
        (0x1c, 1024, Refusal::Header),
        (0x20, 1, Refusal::HasErrors),
        (0x24, 1, Refusal::Unsupported),
        (0x28, 0x32, Refusal::Unsupported),
        (0x2c, 1, Refusal::Unsupported),
    ] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        put_be(disk.log(0), offset, value);
        disk.mark();
        refuse(&mut disk, expected);
    }

    for (offset, value) in [(0x50, 1), (0xfc, 0)] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        disk.log(0)[offset] ^= value | 1;
        refuse(&mut disk, Refusal::Header);
    }

    for offset in [0xf4, 0xf8] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        disk.log(0)[offset] ^= 1;
        if offset == 0xf4 {
            disk.mark();
        } else {
            seal(&mut disk.log(0)[..1024], 0xfc, u32::MAX);
        }
        refuse(&mut disk, Refusal::NeedsRecovery);
    }

    for offset in [0x2c, 0x30, 0x34, 0x40] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        disk.change_super(|sb| sb[offset] ^= 1);
        refuse(&mut disk, Refusal::NeedsRecovery);
    }
}

#[test]
fn checks_journal_inode_and_its_backup_before_scanning() {
    let mut disk = Disk::fixture(NOBLE);
    let inode = disk.inode(8);
    disk.bytes[inode + 0x7c] ^= 1;
    refuse(&mut disk, Refusal::Metadata(Corruption::Inode(8)));

    for offset in [0xe0, 0xe4] {
        let mut disk = Disk::fixture(NOBLE);
        disk.change_super(|sb| put_le(sb, offset, 7));
        refuse(&mut disk, Refusal::Corrupted);
    }

    for (offset, value) in [
        (0x28, 0),
        (0x28 + 12, 1),
        (0x28 + 20, 1),
        (0x28 + 20, 20),
        (0x28 + 20, u32::MAX),
    ] {
        let mut disk = Disk::fixture(NOBLE);
        disk.change_inode(8, |inode| put_le(inode, offset, value));
        let inode = disk.inode(8);
        let root: [u8; 60] = disk.bytes[inode + 0x28..inode + 0x64].try_into().unwrap();
        disk.change_super(|sb| sb[0x10c..0x148].copy_from_slice(&root));
        refuse(&mut disk, Refusal::Metadata(Corruption::Inode(8)));
    }

    let mut disk = Disk::fixture(NOBLE);
    disk.change_super(|sb| sb[0x10c + 59] ^= 1);
    refuse(&mut disk, Refusal::Metadata(Corruption::Inode(8)));
}

#[test]
fn checks_and_unescapes_committed_images_in_sequence() {
    let mut disk = Disk::fixture(INDEX);
    disk.dirty();
    let mut first = vec![5; disk.block_size];
    first[..4].copy_from_slice(&MAGIC.to_be_bytes());
    let second = vec![7; disk.block_size];
    let next = disk.tx((1, SEQUENCE), &[(5000, &first), (5001, &second)]);
    disk.tx((next, 0), &[(5001, &first)]);

    let prepared = prepare(&mut disk).unwrap();
    assert_eq!(prepared.state, State::Ours);
    assert_eq!(prepared.images.len(), 2);
    for (image, block) in prepared.images.iter().zip([5000, 5001]) {
        assert_eq!(image.block, block);
        assert_eq!(image.bytes, first);
    }
}

#[test]
fn scan_stops_before_a_bad_descriptor_or_commit_and_never_resumes() {
    for (logical, offset) in [(1, 0), (1, 8), (1, 4092), (3, 0), (3, 8), (3, 0x10)] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        let data = vec![7; disk.block_size];
        let next = disk.tx((1, SEQUENCE), &[(4000, &data)]);
        disk.tx((next, 0), &[(3999, &data)]);
        disk.log(logical)[offset] ^= 1;
        disk.log(2)[0] ^= 1;
        assert!(prepare(&mut disk).unwrap().images.is_empty());
    }
}

#[test]
fn valid_foreign_commit_has_priority_over_bad_tags() {
    let mut disk = Disk::fixture(NOBLE);
    disk.dirty();
    let data = vec![7; disk.block_size];
    disk.tx((1, SEQUENCE), &[(4000, &data)]);
    disk.log(2)[0] ^= 1;
    put_be(disk.log(3), 0x2c, 0);
    disk.reseal(3, 0x10);
    refuse(&mut disk, Refusal::NeedsRecovery);

    put_be(disk.log(3), 0x2c, WORD);
    disk.reseal(3, 0x10);
    refuse(&mut disk, Refusal::Log);
}

#[test]
fn checked_log_fields_reject_damage() {
    for (offset, value) in [(0x0c, 1), (0x0d, 1), (0x38, 1_000_000_000)] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        disk.tx((1, SEQUENCE), &[(4000, &vec![0; disk.block_size])]);
        if offset == 0x38 {
            put_be(disk.log(3), offset, value);
        } else {
            disk.log(3)[offset] = u8::try_from(value).unwrap();
        }
        disk.reseal(3, 0x10);
        refuse(&mut disk, Refusal::Log);
    }

    for (offset, value) in [
        (12, u32::MAX),
        (16, 0xc),
        (16, 0x18),
        (20, 1),
        (24, 0),
        (28, 1),
    ] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        disk.tx((1, SEQUENCE), &[(4000, &vec![0; disk.block_size])]);
        put_be(disk.log(1), offset, value);
        disk.reseal(1, 4092);
        refuse(&mut disk, Refusal::Log);
    }

    let mut disk = Disk::fixture(NOBLE);
    disk.dirty();
    record(disk.log(1), 5, SEQUENCE);
    disk.reseal(1, 4092);
    refuse(&mut disk, Refusal::Log);
    disk.log(1)[4092] ^= 1;
    assert!(prepare(&mut disk).unwrap().images.is_empty());
}

#[test]
fn refuses_an_image_that_changes_journal_inode_or_table_address() {
    let mut disk = Disk::fixture(NOBLE);
    disk.dirty();
    let inode = disk.inode(8);
    let block = inode / disk.block_size;
    let mut image = disk.block(block).to_vec();
    image[inode % disk.block_size + 0x64] ^= 1;
    disk.tx((1, SEQUENCE), &[(block as u64, &image)]);
    refuse(&mut disk, Refusal::Metadata(Corruption::Inode(8)));

    let desc = disk.descriptor() / disk.block_size;
    let mut image = disk.block(desc).to_vec();
    image[8] ^= 1;
    disk.tx((1, SEQUENCE), &[(desc as u64, &image)]);
    refuse(
        &mut disk,
        Refusal::Metadata(Corruption::Descriptor(desc as u64)),
    );

    let journal = disk.journal_start();
    disk.tx((1, SEQUENCE), &[(journal as u64, &image)]);
    refuse(&mut disk, Refusal::Log);
}

#[test]
fn checks_the_descriptor_and_orphan_file_from_the_overlay() {
    let mut disk = Disk::fixture(RESOLUTE);
    disk.dirty();
    let number = little32(disk.sb(), 0x280);
    let orphan = little32(&disk.bytes, disk.inode(number) + 0x28 + 20) as usize;
    let valid = disk.block(orphan).to_vec();
    disk.block_mut(orphan)[0] ^= 1;
    disk.tx((1, SEQUENCE), &[(orphan as u64, &valid)]);
    assert_eq!(prepare(&mut disk).unwrap().images[0].bytes, valid);

    let bad = disk.block(orphan).to_vec();
    disk.block_mut(orphan).copy_from_slice(&valid);
    disk.tx((1, SEQUENCE), &[(orphan as u64, &bad)]);
    refuse(&mut disk, Refusal::Metadata(Corruption::Inode(number)));

    let desc = disk.descriptor() / disk.block_size;
    let mut bad = disk.block(desc).to_vec();
    bad[0x1e] ^= 1;
    disk.tx((1, SEQUENCE), &[(desc as u64, &bad)]);
    refuse(
        &mut disk,
        Refusal::Metadata(Corruption::Descriptor(desc as u64)),
    );
}

/// Takes reads of any size, unlike `Disk`, which checks the planner's own.
struct Flat(Vec<u8>);

impl BlockRead for Flat {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }

    fn read(&mut self, offset: u64, output: &mut [u8]) -> Result<(), DeviceError> {
        let start = usize::try_from(offset).unwrap();
        output.copy_from_slice(&self.0[start..start + output.len()]);
        Ok(())
    }
}

#[test]
fn the_overlay_answers_a_read_of_any_size_from_the_images() {
    let size = 1024;
    let mut disk = Flat((0_u8..=250).cycle().take(12 * size).collect());
    let mut images = Images::default();
    let mut expected = disk.0.clone();
    for block in [2, 3, 6] {
        let image = vec![0xa0 + u8::try_from(block).unwrap(); size];
        images.insert(block as u64, &image).unwrap();
        expected[block * size..(block + 1) * size].copy_from_slice(&image);
    }
    let mut overlay = Overlay {
        device: &mut disk,
        images: &images,
        block_size: size,
    };
    for (offset, length) in [
        (0, 4 * size),
        (2 * size, size),
        (4 * size, 2 * size),
        (2 * size + 100, 60),
        (3 * size - 7, 3 * size + 20),
        (0, 9 * size),
    ] {
        let mut bytes = vec![0; length];
        overlay.read(offset as u64, &mut bytes).unwrap();
        assert!(
            bytes == expected[offset..offset + length],
            "{offset} {length}"
        );
    }
}

#[test]
fn the_message_for_foreign_changes_is_one_sentence_after_another() {
    let message = alloc::string::ToString::to_string(&Refusal::NeedsRecovery);
    assert_eq!(
        message,
        "This ext4 volume has unfinished changes from another system. Mount and unmount it there, \
         or run e2fsck, and try again."
    );
}

#[test]
fn torn_superblock_needs_an_unchanged_identity_and_valid_last_image() {
    for start in [0, 1] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        disk.ours(start, SEQUENCE);
        let sequence = if start == 0 { SEQUENCE - 1 } else { SEQUENCE };
        let mut image = disk.block(0).to_vec();
        disk.sb_mut()[0x3fc] ^= 1;
        refuse(&mut disk, Refusal::Corrupted);

        disk.tx((1, sequence), &[(0, &image)]);
        let prepared = prepare(&mut disk).unwrap();
        assert_eq!(prepared.images[0].bytes, image);

        image[SUPER + 0x68] ^= 1;
        fix_super(&mut image[SUPER..SUPER + 1024]);
        disk.tx((1, sequence), &[(0, &image)]);
        refuse(&mut disk, Refusal::Corrupted);
        image[SUPER + 0x68] ^= 1;
        fix_super(&mut image[SUPER..SUPER + 1024]);

        image[SUPER + 0x3a] = 2;
        fix_super(&mut image[SUPER..SUPER + 1024]);
        disk.tx((1, sequence), &[(0, &image)]);
        refuse(&mut disk, Refusal::HasErrors);

        disk.log(0)[0xf8] ^= 1;
        seal(&mut disk.log(0)[..1024], 0xfc, u32::MAX);
        refuse(&mut disk, Refusal::NeedsRecovery);
    }
}

#[test]
fn checks_recovery_limits_and_propagates_failed_device_reads() {
    let mut disk = Disk::fixture(INDEX);
    disk.dirty();
    let data = vec![9; disk.block_size];
    let images: Vec<(u64, &[u8])> = (5000..5128).map(|place| (place, data.as_slice())).collect();
    let next = disk.tx((1, SEQUENCE), &images);
    disk.tx((next, 0), &images);
    assert_eq!(prepare(&mut disk).unwrap().images.len(), 128);
    let reads = disk.reads;
    for read in 1..=reads {
        disk.fail = Some(read);
        refuse(&mut disk, Refusal::Device);
    }
    disk.fail = None;
    disk.log(next)[0] = 0;
    disk.tx((1, SEQUENCE), &[(4000, &data), (4001, &data)]);
    assert_eq!(prepare(&mut disk).unwrap().images.len(), 2);

    let images: Vec<(u64, &[u8])> = (5000..5129).map(|place| (place, data.as_slice())).collect();
    disk.tx((1, SEQUENCE), &images);
    refuse(&mut disk, Refusal::Log);
}

#[test]
fn fuzzes_header_descriptor_images_and_commit_with_a_fixed_read_bound() {
    let mut disk = Disk::fixture(NOBLE);
    disk.dirty();
    let data = vec![7; disk.block_size];
    disk.tx((1, SEQUENCE), &[(4000, &data)]);
    let mut random = 0x4158_494f_4d43_5253_u64;
    disk.budget = 24;
    for iteration in 0..2048 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let logical = iteration % 4;
        let limit = if logical == 0 { 1024 } else { disk.block_size };
        let at = usize::try_from(random % limit as u64).unwrap();
        let bit = 1 << ((random >> 16) & 7);
        disk.log(logical)[at] ^= bit;
        disk.reads = 0;
        if let Ok(result) = prepare(&mut disk) {
            assert!(
                matches!(logical, 1 | 3),
                "mutation {iteration} {logical}:{at}"
            );
            assert!(
                result.images.is_empty(),
                "mutation {iteration} {logical}:{at}"
            );
        }
        disk.log(logical)[at] ^= bit;
    }
}

#[test]
fn refuses_a_checksum_valid_descriptor_with_counts_outside_its_group() {
    for offset in [0x0c, 0x0e] {
        let mut disk = Disk::fixture(NOBLE);
        disk.dirty();
        let seed = disk.volume_seed();
        let desc = disk.descriptor() / disk.block_size;
        let mut image = disk.block(desc).to_vec();
        image[offset..offset + 2].fill(0xff);
        image[0x1e..0x20].fill(0);
        let sum = crc(seed, [&0u32.to_le_bytes(), &image[..64]]).to_le_bytes();
        image[0x1e..0x20].copy_from_slice(&sum[..2]);
        disk.tx((1, SEQUENCE), &[(desc as u64, &image)]);
        refuse(
            &mut disk,
            Refusal::Metadata(Corruption::Descriptor(desc as u64)),
        );
    }
}

#[test]
fn journals_can_have_external_extents_but_cannot_replay_over_them() {
    let mut disk = Disk::fixture(NOBLE);
    disk.dirty();
    let physical = 3500;
    let seed = disk.volume_seed();
    let inode = disk.inode(8);
    let root: [u8; 60] = disk.bytes[inode + 0x28..inode + 0x64].try_into().unwrap();
    let generation = little32(&disk.bytes, inode + 0x64);
    let size = disk.block_size;
    let mut external = vec![0; size];
    external[..root.len()].copy_from_slice(&root);
    let checksum = crc(
        seed,
        [
            &8u32.to_le_bytes(),
            &generation.to_le_bytes(),
            &external[..60],
        ],
    );
    put_le(&mut external, 60, checksum);
    disk.block_mut(physical).copy_from_slice(&external);
    disk.change_inode(8, |inode| {
        let extent = &mut inode[0x28..0x64];
        extent[2..4].copy_from_slice(&1_u16.to_le_bytes());
        extent[6..8].copy_from_slice(&1_u16.to_le_bytes());
        extent[12..].fill(0);
        put_le(extent, 16, u32::try_from(physical).unwrap());
    });
    let root: [u8; 60] = disk.bytes[inode + 0x28..inode + 0x64].try_into().unwrap();
    disk.change_super(|sb| sb[0x10c..0x148].copy_from_slice(&root));
    assert_eq!(prepare(&mut disk).unwrap().state, State::Ours);
    disk.block_mut(physical)[60] ^= 1;
    refuse(&mut disk, Refusal::Metadata(Corruption::Inode(8)));
    disk.block_mut(physical)[60] ^= 1;

    // The fixture's log is still in its original physical extent.
    let start = little32(&external, 20) as usize;
    let mut original = Disk::fixture(NOBLE);
    original.dirty();
    original.tx((1, SEQUENCE), &[(physical as u64, &external)]);
    for logical in 1..4 {
        disk.block_mut(start + logical)
            .copy_from_slice(original.log(logical));
    }
    refuse(&mut disk, Refusal::Log);
}

#[test]
fn recovery_keeps_up_to_256_distinct_images_and_checks_every_tag() {
    let mut disk = Disk::fixture(INDEX);
    disk.dirty();
    let bytes = vec![49; disk.block_size];
    let first: Vec<(u64, &[u8])> = (5000..5128)
        .map(|block| (block, bytes.as_slice()))
        .collect();
    let second: Vec<(u64, &[u8])> = (5128..5256)
        .map(|block| (block, bytes.as_slice()))
        .collect();
    let next = disk.tx((1, SEQUENCE), &first);
    let next = disk.tx((next, 0), &second);
    let end = disk.tx((next, 1), &[(5000, &bytes)]);
    assert_eq!(prepare(&mut disk).unwrap().images.len(), 256);

    disk.log(2)[0] ^= 1;
    refuse(&mut disk, Refusal::Log);
    disk.log(2)[0] ^= 1;
    disk.tx((end, 2), &[(5256, &bytes)]);
    refuse(&mut disk, Refusal::Log);
}

#[test]
fn torn_orphan_file_superblocks_require_paired_feature_flags() {
    let mut disk = Disk::fixture(RESOLUTE);
    disk.dirty();
    let mut image = disk.block(0).to_vec();
    let flags = little32(&image, SUPER + 0x64) & !0x10000;
    put_le(&mut image, SUPER + 0x64, flags);
    fix_super(&mut image[SUPER..SUPER + 1024]);
    disk.sb_mut()[0x3fc] ^= 1;
    disk.tx((1, SEQUENCE), &[(0, &image)]);
    refuse(&mut disk, Refusal::Corrupted);
}

#[test]
fn the_last_log_block_can_commit_but_a_descriptor_cannot_wrap() {
    let mut disk = Disk::fixture(INDEX);
    disk.dirty();
    let mut next = 1;
    let mut sequence = SEQUENCE;
    let last = (disk.bytes.len() / disk.block_size - 1) as u64;
    let data = vec![4; disk.block_size];
    for _ in 0..341 {
        next = disk.tx((next, sequence), &[(last, &data)]);
        sequence = sequence.wrapping_add(1);
    }
    assert_eq!(next, 1024);
    let images = prepare(&mut disk).unwrap().images;
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].block, last);

    let mut descriptor = disk.log(1).to_vec();
    put_be(&mut descriptor, 8, sequence.wrapping_sub(1));
    let tail = descriptor.len() - 4;
    seal(&mut descriptor, tail, crc(u32::MAX, [&UUID]));
    disk.log(next - 1).copy_from_slice(&descriptor);
    refuse(&mut disk, Refusal::Log);
}

#[test]
fn torn_flag_transaction_selects_what_follows_repair() {
    for (home_flags, expected) in [(0, State::Ours), (4, State::RepairThenMount)] {
        let mut disk = Disk::fixture(RESOLUTE);
        disk.change_super(|sb| {
            let incompat = little32(sb, 0x60) | home_flags;
            let ro = little32(sb, 0x64) | if home_flags == 0 { 0 } else { 0x10000 };
            put_le(sb, 0x60, incompat);
            put_le(sb, 0x64, ro);
        });
        disk.ours(0, SEQUENCE);
        let mut image = disk.block(0).to_vec();
        let incompat = little32(&image, SUPER + 0x60) ^ 4;
        let ro = little32(&image, SUPER + 0x64) ^ 0x10000;
        put_le(&mut image, SUPER + 0x60, incompat);
        put_le(&mut image, SUPER + 0x64, ro);
        fix_super(&mut image[SUPER..SUPER + 1024]);
        disk.sb_mut()[0x3fc] ^= 1;
        disk.tx((1, SEQUENCE - 1), &[(0, &image)]);

        let prepared = prepare(&mut disk).unwrap();
        assert_eq!(prepared.state, expected);
        assert_eq!(prepared.images.len(), 1);
        assert_eq!(prepared.images[0].bytes, image);

        if expected == State::RepairThenMount {
            disk.ours(1, SEQUENCE);
            disk.tx((1, SEQUENCE), &[(0, &image)]);
            refuse(&mut disk, Refusal::Corrupted);
        }
    }
}
