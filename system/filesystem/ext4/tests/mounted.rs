use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use ext4::checksum::{self, InodeSeed, MetadataSeed};
use ext4::{
    AccessList, AttributeAt, AttributeStep, BlockRead, Corruption, DeviceError, DirStep, Error,
    Inode, InodeId, InodeNumber, Kind, Lookup, LookupQuery, MountError, ReadAt, Unsupported,
    Volume,
};
use mkext4::{BlockSize, Image, Set, generate};

#[derive(Default)]
struct Reads {
    offsets: Vec<u64>,
    fail: Option<usize>,
}

#[derive(Clone)]
struct Disk {
    image: Rc<Image>,
    changed: BTreeMap<u64, Vec<u8>>,
    size: u64,
    bs: usize,
    reads: Rc<RefCell<Reads>>,
}

impl Disk {
    fn new(set: Set, size: BlockSize) -> Self {
        let image = generate(set, size);
        Self {
            size: image.size(),
            image: Rc::new(image),
            changed: BTreeMap::new(),
            bs: usize::from(size.bytes()),
            reads: Rc::default(),
        }
    }

    fn block(&self, number: u64) -> Vec<u8> {
        if let Some(bytes) = self.changed.get(&number) {
            return bytes.clone();
        }
        let mut bytes = vec![0; self.bs];
        let offset = number * self.bs as u64;
        if offset < self.image.size() {
            self.image
                .read(offset, &mut bytes)
                .unwrap_or_else(|error| panic!("{error}"));
        }

        bytes
    }

    fn edit(&mut self, block: u64, edit: impl FnOnce(&mut [u8])) {
        let mut bytes = self.block(block);
        edit(&mut bytes);
        self.changed.insert(block, bytes);
    }

    fn sb(&mut self, edit: impl FnOnce(&mut [u8])) {
        let block = u64::from(self.bs == 1024);
        let start = if block == 1 { 0 } else { 1024 };
        self.edit(block, |bytes| {
            let sb: &mut [u8; 1024] = (&mut bytes[start..start + 1024])
                .try_into()
                .unwrap_or_else(|_| panic!("fixed superblock range"));
            edit(sb);
            let sum = checksum::superblock(sb);
            word(sb, 0x3fc, sum);
        });
    }

    fn seed(&self) -> MetadataSeed {
        let (block, start) = if self.bs == 1024 { (1, 0) } else { (0, 1024) };
        let bytes = self.block(block);
        let mut uuid = [0; 16];
        uuid.copy_from_slice(&bytes[start + 0x68..start + 0x78]);
        MetadataSeed::from_uuid(&uuid)
    }

    fn descriptor_block(&self) -> u64 {
        1 + u64::from(self.bs == 1024)
    }

    fn descriptor(&self, group: u32) -> Vec<u8> {
        let offset = group as usize * 64;
        let block = self.descriptor_block() + (offset / self.bs) as u64;
        let at = offset % self.bs;
        self.block(block)[at..at + 64].to_vec()
    }

    fn edit_descriptor(&mut self, group: u32, edit: impl FnOnce(&mut [u8])) {
        let seed = self.seed();
        let offset = group as usize * 64;
        let block = self.descriptor_block() + (offset / self.bs) as u64;
        let at = offset % self.bs;
        self.edit(block, |bytes| {
            let record = &mut bytes[at..at + 64];
            edit(record);
            let sum = seed
                .descriptor(group, record)
                .unwrap_or_else(|| panic!("descriptor length"));
            half(record, 0x1e, sum);
        });
    }

    fn inode_location(&self, number: u32) -> (u64, usize) {
        let group = (number - 1) / 128;
        let index = (number - 1) as usize % 128 * 256;
        let desc = self.descriptor(group);
        let table = u64::from(le32(&desc, 8)) | (u64::from(le32(&desc, 0x28)) << 32);

        (table + (index / self.bs) as u64, index % self.bs)
    }

    fn raw_inode(&self, number: u32) -> Vec<u8> {
        let (block, at) = self.inode_location(number);
        self.block(block)[at..at + 256].to_vec()
    }

    fn edit_inode(&mut self, number: u32, edit: impl FnOnce(&mut [u8])) {
        let (block, at) = self.inode_location(number);
        let seed = self.seed();
        self.edit(block, |bytes| {
            let inode = &mut bytes[at..at + 256];
            edit(inode);
            let extra = le16(inode, 0x80);
            let generation = le32(inode, 0x64);
            let sum = seed
                .inode(number, generation)
                .record(inode, extra)
                .unwrap_or_else(|| panic!("inode length"))
                .to_le_bytes();
            inode[0x7c..0x7e].copy_from_slice(&sum[..2]);
            if extra >= 4 {
                inode[0x82..0x84].copy_from_slice(&sum[2..]);
            }
        });
    }

    fn file_seed(&self, number: u32) -> InodeSeed {
        self.seed()
            .inode(number, le32(&self.raw_inode(number), 0x64))
    }
}

impl BlockRead for Disk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let mut trace = self.reads.borrow_mut();
        assert!(offset + buffer.len() as u64 <= self.size);
        assert!(
            (offset == 0 && buffer.len() == 4096)
                || (offset.is_multiple_of(self.bs as u64) && buffer.len() == self.bs)
        );
        trace.offsets.push(offset);
        if trace.fail == Some(trace.offsets.len()) {
            buffer.fill(0xee);
            return Err(DeviceError);
        }
        for (index, out) in buffer.chunks_exact_mut(self.bs).enumerate() {
            let block = offset / self.bs as u64 + index as u64;
            out.copy_from_slice(&self.block(block));
        }

        Ok(())
    }
}

fn half(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn word(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from(le16(bytes, at)) | (u32::from(le16(bytes, at + 2)) << 16)
}

fn mounted(disk: Disk) -> Volume<Disk> {
    Volume::mount(disk).unwrap_or_else(|error| panic!("{error}"))
}

fn find(volume: &mut Volume<Disk>, dir: &Inode, name: &[u8]) -> Inode {
    let mut from = dir.dir_position(0);
    loop {
        match volume
            .lookup(LookupQuery { dir, name, from })
            .unwrap_or_else(|error| panic!("{error}"))
        {
            Lookup::Found(entry) => {
                return volume
                    .inode(entry.inode)
                    .unwrap_or_else(|error| panic!("{error}"));
            }
            Lookup::More(next) => {
                assert!(next.offset() > from.offset());
                from = next;
            }
            Lookup::NotFound => panic!("missing fixture name {name:?}"),
        }
    }
}

fn mount_error(disk: Disk) -> MountError {
    Volume::mount(disk)
        .err()
        .unwrap_or_else(|| panic!("bad image mounted"))
}

#[test]
fn opens_every_generated_image_at_each_block_size() {
    for bs in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        for set in [
            Set::Empty,
            Set::Tree,
            Set::Names,
            Set::Attributes,
            Set::Sparse,
            Set::Groups,
        ] {
            let mut volume = mounted(Disk::new(set, bs));
            let root = volume.root().unwrap();
            assert_eq!(root.metadata().kind, Kind::Directory);
            assert_eq!(volume.info().block_size, u32::from(bs.bytes()));
            assert_eq!(
                find(&mut volume, &root, b"lost+found").id().number,
                InodeNumber(11)
            );
        }
    }
}

#[test]
fn metadata_file_bytes_links_and_positions() {
    let mut volume = mounted(Disk::new(Set::Tree, BlockSize::KiB4));
    let root = volume.root().unwrap();
    let file = find(&mut volume, &root, b"file");
    let meta = file.metadata();
    assert_eq!(
        (meta.uid, meta.gid, meta.links, meta.mode),
        (65_543, 131_081, Some(2), 0o640)
    );
    assert_eq!((meta.changed.seconds, meta.changed.nanoseconds), (-16, 30));
    assert_eq!(
        (meta.modified.seconds, meta.modified.nanoseconds),
        (1_i64 << 31, 1)
    );
    assert_eq!(find(&mut volume, &root, b"hard-link").id(), file.id());
    assert_eq!(
        volume.inode_checked(InodeId {
            generation: 38,
            ..file.id()
        }),
        Err(Error::NotFound)
    );

    let mut bytes = [0; 32];
    let count = volume
        .read(
            ReadAt {
                file: &file,
                offset: 6,
            },
            &mut bytes,
        )
        .unwrap();
    assert_eq!(&bytes[..count], b"ext4\0example\n");
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: file.metadata().size
            },
            &mut bytes
        ),
        Ok(0)
    );
    assert_eq!(
        volume.read(
            ReadAt {
                file: &root,
                offset: 0
            },
            &mut bytes
        ),
        Err(Error::NotFile)
    );
    assert_eq!(volume.read_link(&file, &mut bytes), Err(Error::NotSymlink));

    for (name, len) in [
        (b"fast-link".as_slice(), 59),
        (b"extent-link", 60),
        (b"fast-attr", 59),
        (b"extent-attr", 60),
    ] {
        let link = find(&mut volume, &root, name);
        let mut target = [0x42; 64];
        assert_eq!(
            volume.read_link(&link, &mut target[..len - 1]),
            Err(Error::BufferTooSmall { needed: len })
        );
        assert_eq!(target, [0x42; 64]);
        assert_eq!(volume.read_link(&link, &mut target), Ok(len));
        assert!(target[..len].iter().all(|&byte| byte == b'x'));
    }

    let chr = find(&mut volume, &root, b"char");
    let device = chr.metadata().device.unwrap();
    assert_eq!((device.major, device.minor), (257, 0x12345));
    let sub = find(&mut volume, &root, b"directory");
    assert_eq!(
        volume.read_dir(&root, sub.dir_position(0)),
        Err(Error::InvalidPosition)
    );
    assert_eq!(
        volume.read_dir(&root, root.dir_position(1)),
        Err(Error::InvalidPosition)
    );
    assert_eq!(
        volume.read_dir(&root, root.dir_position(root.metadata().size)),
        Ok(DirStep::End)
    );
    let mut another = mounted(Disk::new(Set::Tree, BlockSize::KiB4));
    let other_root = another.root().unwrap();
    assert_eq!(
        volume.read_dir(&root, other_root.dir_position(0)),
        Err(Error::WrongVolume)
    );
    assert_eq!(
        another.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Err(Error::WrongVolume)
    );
}

#[test]
fn byte_names_and_resumable_lookup() {
    let disk = Disk::new(Set::Names, BlockSize::KiB1);
    let reads = disk.reads.clone();
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    let before = reads.borrow().offsets.len();
    for name in [b"".as_slice(), b"slash/name", b"zero\0byte", &[b'x'; 256]] {
        assert_eq!(
            volume.lookup(LookupQuery {
                dir: &root,
                name,
                from: root.dir_position(0)
            }),
            Err(Error::InvalidName)
        );
    }
    assert_eq!(reads.borrow().offsets.len(), before);

    for name in [
        b"a".as_slice(),
        b"bad\xff\xfe",
        b"line\nbreak",
        &[b'b'; 255],
    ] {
        assert_eq!(find(&mut volume, &root, name).id().number, InodeNumber(12));
    }
    let mut from = root.dir_position(0);
    let mut resumed = false;
    loop {
        match volume
            .lookup(LookupQuery {
                dir: &root,
                name: b"not-present",
                from,
            })
            .unwrap()
        {
            Lookup::More(next) => {
                assert!(next.offset() > from.offset());
                from = next;
                resumed = true;
            }
            Lookup::NotFound => break,
            Lookup::Found(_) => panic!("unexpected match"),
        }
    }
    assert!(resumed);
    let mut from = root.dir_position(0);
    let mut count = 0;
    loop {
        match volume.read_dir(&root, from).unwrap() {
            DirStep::Entry { next, .. } => {
                assert!(next.offset() > from.offset());
                count += 1;
                from = next;
            }
            DirStep::More(next) => from = next,
            DirStep::End => break,
        }
    }
    assert_eq!(count, 403);
}

#[test]
fn sparse_reads_keep_holes_and_unwritten_extents_zero() {
    let disk = Disk::new(Set::Sparse, BlockSize::KiB1);
    let reads = disk.reads.clone();
    let raw = disk.raw_inode(12);
    assert_eq!(le16(&raw, 0x2e), 2);
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert!(file.metadata().size > 4 * (1_u64 << 30));

    let mut bytes = vec![0xff; 65 * 1024];
    let n = volume
        .read(
            ReadAt {
                file: &file,
                offset: 0,
            },
            &mut bytes,
        )
        .unwrap();
    assert!(n > 0 && n < 64 * 1024);
    assert_eq!(&bytes[..1024], &[1; 1024]);
    assert_eq!(&bytes[1024..2048], &[0; 1024]);
    assert_eq!(&bytes[2048..3072], &[3; 1024]);

    let offset = 3000 * 1024;
    let from = reads.borrow().offsets.len();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset
            },
            &mut bytes[..1024]
        ),
        Ok(1024)
    );
    assert_eq!(&bytes[..1024], &[0; 1024]);
    assert!(reads.borrow().offsets.len() - from <= 2);
    let size = file.metadata().size;
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: size - 1
            },
            &mut bytes[..2]
        ),
        Ok(1)
    );
    assert_ne!(bytes[0], 0);
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: size
            },
            &mut bytes
        ),
        Ok(0)
    );
}

#[test]
fn attributes_preserve_namespaces_and_read_all_or_nothing() {
    let mut volume = mounted(Disk::new(Set::Attributes, BlockSize::KiB2));
    let root = volume.root().unwrap();
    let file = find(&mut volume, &root, b"xattrs");
    assert_eq!(file.metadata().access_list, AccessList::Absent);
    let dir = find(&mut volume, &root, b"acl");
    assert_eq!(dir.metadata().access_list, AccessList::Present);
    assert_eq!(dir.metadata().default_access_list, AccessList::Present);
    let mut start = file.attributes();
    let mut bytes = [0xa5; 4096];
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &file,
                at: start
            },
            &mut bytes[..1]
        ),
        Err(Error::BufferTooSmall { needed: 12 })
    );
    assert_eq!(bytes[0], 0xa5);
    let mut values = BTreeMap::new();
    while let AttributeStep::Entry {
        name,
        value_len,
        next,
    } = volume
        .attribute(
            AttributeAt {
                inode: &file,
                at: start,
            },
            &mut bytes,
        )
        .unwrap()
    {
        values.insert(
            (name.prefix, name.bytes().to_vec()),
            bytes[..value_len].to_vec(),
        );
        start = next;
    }
    assert_eq!(values.len(), 4);
    assert_eq!(
        values.get(&(1, b"small".to_vec())).unwrap(),
        b"inline\0value"
    );
    assert_eq!(
        values.get(&(4, b"small".to_vec())).unwrap(),
        b"external\0value"
    );
    assert!(values.get(&(1, b"empty".to_vec())).unwrap().is_empty());
    assert_eq!(values.get(&(1, b"block".to_vec())).unwrap(), &[b'Z'; 256]);
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &dir,
                at: start
            },
            &mut bytes
        ),
        Err(Error::InvalidPosition)
    );
    let mut other = mounted(Disk::new(Set::Attributes, BlockSize::KiB2));
    let other_dir = other.inode(dir.id().number).unwrap();
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &dir,
                at: other_dir.attributes()
            },
            &mut bytes
        ),
        Err(Error::WrongVolume)
    );
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &other_dir,
                at: other_dir.attributes()
            },
            &mut bytes
        ),
        Err(Error::WrongVolume)
    );
}

#[test]
fn mount_health_precedes_root_validation() {
    for (state, incompatible, expected) in [
        (7, 0x2c6, MountError::NeedsRecovery),
        (3, 0x2c2, MountError::HasErrors),
        (0, 0x2c2, MountError::NotClean),
        (1, 0x2c2, MountError::Corrupted(Corruption::Inode(2))),
    ] {
        let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
        disk.sb(|sb| {
            half(sb, 0x3a, state);
            word(sb, 0x60, incompatible);
        });
        disk.edit_inode(2, |bytes| half(bytes, 0, 0o100644));
        assert_eq!(mount_error(disk), expected);
    }

    let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
    disk.sb(|bytes| word(bytes, 0xe0, 2));
    assert_eq!(
        mount_error(disk),
        MountError::Corrupted(Corruption::Inode(2))
    );
}

#[test]
fn descriptors_reject_overlap_reserved_blocks_and_bad_counts() {
    for (field, value) in [(0, 1), (4, 1), (8, 1), (8, 2047), (4, 2), (8, 3)] {
        let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
        disk.edit_descriptor(0, |desc| word(desc, field, value));
        assert_eq!(
            mount_error(disk),
            MountError::Corrupted(Corruption::Descriptor(1)),
            "field {field} value {value}"
        );
    }

    let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
    disk.edit_descriptor(0, |desc| half(desc, 0x1c, 129));
    assert_eq!(
        mount_error(disk),
        MountError::Corrupted(Corruption::Descriptor(1))
    );
    let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
    disk.edit(1, |desc| desc[0x1e] ^= 1);
    assert_eq!(
        mount_error(disk),
        MountError::Corrupted(Corruption::Descriptor(1))
    );

    let mut disk = Disk::new(Set::Groups, BlockSize::KiB4);
    disk.sb(|sb| word(sb, 0x60, 0xc2));
    let mut volume = mounted(disk);
    assert_eq!(
        volume.inode(InodeNumber(129)),
        Err(Corruption::Descriptor(1).into())
    );

    let mut disk = Disk::new(Set::Groups, BlockSize::KiB1);
    let backup = 8193;
    disk.edit_descriptor(1, |desc| word(desc, 4, backup));
    assert_eq!(
        mounted(disk).inode(InodeNumber(129)),
        Err(Corruption::Descriptor(2).into())
    );

    // sparse_super2 makes group 1 ordinary when it is absent from the list.
    let mut disk = Disk::new(Set::Groups, BlockSize::KiB1);
    disk.sb(|sb| word(sb, 0x5c, 0x20c));
    let bitmap = u64::from(le32(&disk.descriptor(1), 4));
    let moved = disk.block(bitmap);
    disk.changed.insert(u64::from(backup), moved);
    disk.edit_descriptor(1, |desc| word(desc, 4, backup));
    assert!(mounted(disk).inode(InodeNumber(129)).is_ok());
}

#[test]
fn freed_hidden_and_unused_inode_checks_precede_record_reads() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    let bitmap = u64::from(le32(&disk.descriptor(0), 4));
    let seed = disk.seed();
    disk.edit(bitmap, |bytes| bytes[1] &= !(1 << 3));
    let sum = seed.inode_bitmap(&disk.block(bitmap)[..16]).to_le_bytes();
    disk.edit_descriptor(0, |desc| {
        desc[0x1a..0x1c].copy_from_slice(&sum[..2]);
        desc[0x3a..0x3c].copy_from_slice(&sum[2..]);
    });
    assert_eq!(mounted(disk).inode(InodeNumber(12)), Err(Error::NotFound));

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit(bitmap, |bytes| bytes[1] &= !(1 << 3));
    assert_eq!(
        mount_error(disk),
        MountError::Corrupted(Corruption::InodeBitmap(bitmap))
    );

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_descriptor(0, |desc| half(desc, 0x1c, 117));
    let mut volume = mounted(disk);
    assert_eq!(volume.inode(InodeNumber(12)), Err(Error::NotFound));
    assert!(volume.inode(InodeNumber(11)).is_ok());

    let mut disk = Disk::new(Set::Groups, BlockSize::KiB4);
    disk.edit_descriptor(1, |desc| half(desc, 0x12, 5));
    assert_eq!(mounted(disk).inode(InodeNumber(129)), Err(Error::NotFound));
    let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
    disk.edit_descriptor(0, |desc| half(desc, 0x12, 5));
    assert_eq!(
        mount_error(disk),
        MountError::Corrupted(Corruption::Inode(2))
    );

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.sb(|sb| {
        word(sb, 0x5c, 0x100c);
        word(sb, 0x64, 0x256b);
        for (field, number) in [
            (0xe0, 12),
            (0x280, 13),
            (0x240, 14),
            (0x244, 15),
            (0x26c, 16),
        ] {
            word(sb, field, number);
        }
    });
    let mut volume = mounted(disk);
    for number in [0, 1, 3, 7, 8, 10, 12, 13, 14, 15, 16, 129] {
        assert_eq!(
            volume.inode(InodeNumber(number)),
            Err(Error::NotFound),
            "inode {number}"
        );
    }
    assert!(volume.inode(InodeNumber(11)).is_ok());
    assert!(volume.inode(InodeNumber(17)).is_ok());
}

#[test]
fn inode_size_time_and_flags_are_checked_independently() {
    for (field, value) in [(0, 0x3456), (0x1a, 0), (0x80, 3), (0x80, 132)] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| half(inode, field, value));
        assert_eq!(
            mounted(disk).inode(InodeNumber(12)),
            Err(Corruption::Inode(12).into())
        );
    }

    for (nanos, okay) in [(999_999_999, true), (1_000_000_000, false)] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| word(inode, 0x84, nanos << 2));
        let result = mounted(disk).inode(InodeNumber(12));
        assert_eq!(result.is_ok(), okay);
    }

    for (low, okay) in [(0, true), (1, false)] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| {
            word(inode, 4, low);
            word(inode, 0x6c, 4096);
        });
        let result = mounted(disk).inode(InodeNumber(12));
        assert_eq!(result.is_ok(), okay);
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(14, |inode| word(inode, 0x6c, 1));
    assert_eq!(
        mounted(disk).inode(InodeNumber(14)),
        Err(Corruption::Inode(14).into())
    );

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    let (block, offset) = disk.inode_location(12);
    disk.edit(block, |bytes| bytes[offset + 0x7c] ^= 1);
    assert_eq!(
        mounted(disk).inode(InodeNumber(12)),
        Err(Corruption::Inode(12).into())
    );

    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    disk.edit_inode(12, |inode| word(inode, 0x20, 0x180000));
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    let mut bytes = [0; 32];
    assert_eq!(file.metadata().access_list, AccessList::Unknown);
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Err(Unsupported::InodeFlags(0x100000).into())
    );
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &file,
                at: file.attributes()
            },
            &mut bytes
        ),
        Err(Unsupported::InodeFlags(0x100000).into())
    );

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(12, |inode| word(inode, 0x20, 0));
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Err(Unsupported::BlockMapped.into())
    );
}

fn checksum_extent(bytes: &mut [u8], seed: InodeSeed) {
    let tail = 12 + 12 * usize::from(le16(bytes, 4));
    let sum = seed.block_prefix(&bytes[..tail]);
    word(bytes, tail, sum);
}

#[test]
fn external_extent_checksum_and_parent_depth_are_enforced() {
    let mut disk = Disk::new(Set::Sparse, BlockSize::KiB2);
    let first = u64::from(le32(&disk.raw_inode(12), 0x38));
    let first_leaf = u64::from(le32(&disk.block(first), 0x10));
    let physical = first_leaf;
    disk.edit(physical, |bytes| {
        let tail = 12 + 12 * usize::from(le16(bytes, 4));
        bytes[tail] ^= 1;
    });
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    let mut bytes = [0; 17];
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Err(Corruption::Extent(physical).into())
    );

    let mut disk = Disk::new(Set::Sparse, BlockSize::KiB2);
    let seed = disk.file_seed(12);
    disk.edit(first, |bytes| {
        word(bytes, 0x10, u32::try_from(first).unwrap());
        checksum_extent(bytes, seed);
    });
    let reads = disk.reads.clone();
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    let before = reads.borrow().offsets.len();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Err(Corruption::Extent(first).into())
    );
    assert!(reads.borrow().offsets.len() - before <= 2);

    let mut disk = Disk::new(Set::Sparse, BlockSize::KiB2);
    let seed = disk.file_seed(12);
    disk.edit(first_leaf, |bytes| {
        half(bytes, 6, 1);
        checksum_extent(bytes, seed);
    });
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Err(Corruption::Extent(first_leaf).into())
    );
}

#[test]
fn extent_root_bounds_and_order() {
    for (at, value) in [
        (0x28, 0),
        (0x2a, 5),
        (0x2c, 0),
        (0x2c, 5),
        (0x2e, 6),
        (0x38, 0),
    ] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| half(inode, at, value));
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 0
                },
                &mut [0; 1]
            ),
            Err(Corruption::Inode(12).into())
        );
    }

    for replacement in [0, 1, 2048] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| word(inode, 0x3c, replacement));
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 0
                },
                &mut [0; 1]
            ),
            Err(Corruption::Inode(12).into())
        );
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(12, |inode| {
        half(inode, 0x2a, 2);
        word(inode, 0x40, 0);
        half(inode, 0x44, 1);
        word(inode, 0x48, 2000);
    });
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut [0; 1]
        ),
        Err(Corruption::Inode(12).into())
    );
}

#[test]
fn initialized_extent_length_limit_and_logical_address_limit() {
    for (len, initialized) in [(32768, true), (32769, false)] {
        let mut disk = Disk::new(Set::Groups, BlockSize::KiB4);
        disk.sb(|sb| word(sb, 0x5c, 0x20c));
        disk.edit_inode(129, |inode| {
            half(inode, 0x38, len);
            word(inode, 0x3c, 32768);
        });
        disk.edit(32768, |block| block[0] = 0xab);
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(129)).unwrap();
        let mut byte = [0];
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 0
                },
                &mut byte
            ),
            Ok(1)
        );
        assert_eq!(byte[0], if initialized { 0xab } else { 0 });
    }

    for (len, valid) in [(1, true), (2, false)] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| {
            word(inode, 4, 0);
            word(inode, 0x6c, 4096);
            word(inode, 0x34, u32::MAX);
            half(inode, 0x38, len);
        });
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        let offset = u64::from(u32::MAX) * 4096;
        let outcome = volume.read(
            ReadAt {
                file: &file,
                offset,
            },
            &mut [0; 1],
        );
        assert_eq!(
            outcome,
            if valid {
                Ok(1)
            } else {
                Err(Corruption::Inode(12).into())
            }
        );
    }
}

fn leaf_checksum(bytes: &mut [u8], seed: InodeSeed) {
    let tail = bytes.len() - 12;
    half(bytes, tail + 4, 12);
    bytes[tail + 7] = 0xde;
    let sum = seed.block_prefix(&bytes[..tail]);
    word(bytes, tail + 8, sum);
}

#[test]
fn leaf_records_check_lengths_names_numbers_and_tail() {
    for damage in 0..9 {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(2), 0x3c));
        let seed = disk.file_seed(2);
        disk.edit(block, |bytes| {
            match damage {
                0 => half(bytes, 4, 0),
                1 => half(bytes, 4, 13),
                2 => word(bytes, 0, 8),
                3 => bytes[8] = b'/',
                4 => bytes[7] = 0,
                5 => bytes[7] = 8,
                6 => bytes[6] = 255,
                7 => bytes[20] = b'a',
                8 => half(bytes, 4, 4096),
                _ => unreachable!(),
            }
            leaf_checksum(bytes, seed);
        });
        let mut volume = mounted(disk);
        let root = volume.root().unwrap();
        assert_eq!(
            volume.read_dir(&root, root.dir_position(0)),
            Err(Corruption::Directory(block).into())
        );
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    let block = u64::from(le32(&disk.raw_inode(2), 0x3c));
    disk.edit(block, |bytes| bytes[4096 - 5] = 0xdf);
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert_eq!(
        volume.read_dir(&root, root.dir_position(0)),
        Err(Corruption::Directory(block).into())
    );
}

fn checksum_index(bytes: &mut [u8], start: usize, seed: InodeSeed) {
    let limit = usize::from(le16(bytes, start));
    let count = usize::from(le16(bytes, start + 2));
    let at = start + 8 * limit;
    let tail = bytes[at..at + 8]
        .try_into()
        .unwrap_or_else(|_| panic!("tail size"));
    let checksum = seed.directory_index(&bytes[..start + 8 * count], &tail);
    word(bytes, at + 4, checksum);
}

fn indexed_leaf_fixture() -> (Disk, u64) {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB1);
    let root = u64::from(le32(&disk.raw_inode(2), 0x3c));
    let seed = disk.file_seed(2);
    disk.edit_inode(2, |bytes| {
        word(bytes, 4, 2048);
        word(bytes, 0x20, 0x81000);
        half(bytes, 0x38, 2);
    });
    disk.edit(root, |bytes| {
        bytes[24..].fill(0);
        half(bytes, 16, 1024 - 12);
        bytes[0x1d] = 8;
        bytes[0x1e] = 1;
        half(bytes, 0x20, 123);
        half(bytes, 0x22, 1);
        word(bytes, 0x24, 1);
        checksum_index(bytes, 0x20, seed);
    });
    disk.edit(root + 1, |bytes| {
        bytes.fill(0);
        word(bytes, 0, 12);
        half(bytes, 4, 1024 - 12);
        bytes[6..9].copy_from_slice(&[1, 1, b'z']);
        leaf_checksum(bytes, seed);
    });

    (disk, root)
}

#[test]
fn index_list_is_authoritative_and_a_cycle_is_never_followed() {
    let (disk, root_block) = indexed_leaf_fixture();
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    let query = LookupQuery {
        dir: &root,
        name: b"z",
        from: root.dir_position(0),
    };
    assert_eq!(
        volume.lookup(query),
        Err(Corruption::Directory(root_block + 1).into())
    );

    let (mut disk, root_block) = indexed_leaf_fixture();
    let seed = disk.file_seed(2);
    disk.edit(root_block + 1, |bytes| {
        bytes.fill(0);
        half(bytes, 4, 1024);
        half(bytes, 8, 126);
        half(bytes, 10, 1);
        word(bytes, 12, 1);
        checksum_index(bytes, 8, seed);
    });
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert_eq!(
        volume.lookup(LookupQuery {
            dir: &root,
            name: b"z",
            from: root.dir_position(0)
        }),
        Ok(Lookup::NotFound)
    );
    assert_eq!(
        volume.read_dir(&root, root.dir_position(1025)),
        Err(Error::InvalidPosition)
    );
}

#[test]
fn indexed_root_checks_count_limit_child_and_header() {
    for (field, bytes) in [
        (0x1d, vec![7]),
        (0x1e, vec![2]),
        (0x1f, vec![1]),
        (0x20, 124_u16.to_le_bytes().to_vec()),
        (0x22, vec![0, 0]),
        (0x24, vec![0, 0, 0, 0]),
        (0x24, vec![2, 0, 0, 0]),
    ] {
        let (mut disk, block) = indexed_leaf_fixture();
        let seed = disk.file_seed(2);
        disk.edit(block, |raw| {
            raw[field..field + bytes.len()].copy_from_slice(&bytes);
            if field != 0x20 {
                checksum_index(raw, 0x20, seed);
            }
        });
        let mut volume = mounted(disk);
        let root = volume.root().unwrap();
        assert_eq!(
            volume.read_dir(&root, root.dir_position(0)),
            Err(Corruption::Directory(block).into()),
            "field {field}"
        );
    }
}

#[test]
fn attribute_checks_cover_headers_bounds_and_cross_area_duplicates() {
    for damage in 0..8 {
        let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(12), 0x68));
        let seed = disk.seed();
        disk.edit(block, |bytes| {
            match damage {
                0 => word(bytes, 0, 0),
                1 => word(bytes, 4, 0),
                2 => word(bytes, 8, 2),
                3 => half(bytes, 34, 30),
                4 => word(bytes, 36, 2),
                5 => word(bytes, 40, 4097),
                6 => bytes[32] = 0,
                7 => bytes[57] = 1, // trusted.small becomes user.small
                _ => unreachable!(),
            }
            let sum = seed.attribute_block(block, bytes).unwrap();
            word(bytes, 0x10, sum);
        });
        assert_eq!(
            mounted(disk).inode(InodeNumber(12)),
            Err(Corruption::AttributeBlock(block).into()),
            "damage {damage}"
        );
    }

    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    let block = u64::from(le32(&disk.raw_inode(12), 0x68));
    disk.edit(block, |bytes| bytes[0x10] ^= 1);
    assert_eq!(
        mounted(disk).inode(InodeNumber(12)),
        Err(Corruption::AttributeBlock(block).into())
    );

    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    disk.edit_inode(12, |bytes| word(bytes, 0x68, 1));
    assert_eq!(
        mounted(disk).inode(InodeNumber(12)),
        Err(Corruption::AttributeBlock(1).into())
    );

    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    disk.edit_inode(12, |bytes| half(bytes, 164 + 24 + 2, u16::MAX));
    assert!(
        mounted(disk).inode(InodeNumber(12)).is_ok(),
        "zero-length values ignore their offsets"
    );
}

#[test]
fn device_failures_can_be_retried_at_each_read() {
    let disk = Disk::new(Set::Empty, BlockSize::KiB4);
    let reads = disk.reads.clone();
    let _volume = mounted(disk);
    let mount_reads = reads.borrow().offsets.len();
    assert_eq!(mount_reads, 4);
    for number in 1..=mount_reads {
        let disk = Disk::new(Set::Empty, BlockSize::KiB4);
        disk.reads.borrow_mut().fail = Some(number);
        assert_eq!(mount_error(disk), MountError::Device);
    }

    for fail_after in 1..=3 {
        let disk = Disk::new(Set::Sparse, BlockSize::KiB2);
        let reads = disk.reads.clone();
        let mut volume = mounted(disk);
        let inode = volume.inode(InodeNumber(12)).unwrap();
        let read_count = reads.borrow().offsets.len();
        reads.borrow_mut().fail = Some(read_count + fail_after);
        let mut data = [0; 31];
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &inode,
                    offset: 0
                },
                &mut data
            ),
            Err(Error::Device)
        );
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &inode,
                    offset: 0
                },
                &mut data
            ),
            Ok(31)
        );
        assert_eq!(data, [1; 31]);
    }

    let disk = Disk::new(Set::Attributes, BlockSize::KiB2);
    let reads = disk.reads.clone();
    let mut volume = mounted(disk);
    let read_count = reads.borrow().offsets.len();
    reads.borrow_mut().fail = Some(read_count + 2); // inode table, then external attributes
    assert_eq!(volume.inode(InodeNumber(12)), Err(Error::Device));
    assert!(volume.inode(InodeNumber(12)).is_ok());
}

#[test]
fn group_descriptor_uses_high_addresses_for_table_bitmap_extent_and_attributes() {
    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    let high = 1_u64 << 32;
    let group = 131_072;
    let number = group * 128 + 1;

    let root = disk.raw_inode(2);
    let root_data = disk.block(u64::from(le32(&root, 0x3c)));
    let old_descriptor = disk.descriptor(0);
    let bitmap = disk.block(u64::from(le32(&old_descriptor, 4)));
    let old_file = disk.raw_inode(12);
    let attributes = disk.block(u64::from(le32(&old_file, 0x68)));

    disk.size = (high + 32_768) * 4096;
    disk.sb(|sb| {
        word(sb, 0x04, 32_768);
        word(sb, 0x150, 1);
        word(sb, 0, (group + 1) * 128);
    });
    disk.changed.insert(2101, bitmap);
    disk.edit_descriptor(0, |desc| {
        word(desc, 0, 2100);
        word(desc, 4, 2101);
        word(desc, 8, 2102);
    });
    disk.edit(2102, |bytes| bytes[256..512].copy_from_slice(&root));
    disk.changed.insert(2111, root_data);
    disk.edit_inode(2, |bytes| word(bytes, 0x3c, 2111));

    let seed = disk.seed();
    let mut bitmap = vec![0; 4096];
    bitmap[0] = 1;
    let bitmap_checksum = seed.inode_bitmap(&bitmap[..16]).to_le_bytes();
    disk.changed.insert(high + 2, bitmap);
    disk.edit_descriptor(group, |desc| {
        word(desc, 0, 1);
        word(desc, 4, 2);
        word(desc, 8, 3);
        word(desc, 0x20, 1);
        word(desc, 0x24, 1);
        word(desc, 0x28, 1);
        half(desc, 0x1c, 127);
        desc[0x1a..0x1c].copy_from_slice(&bitmap_checksum[..2]);
        desc[0x3a..0x3c].copy_from_slice(&bitmap_checksum[2..]);
    });

    disk.edit(high + 3, |bytes| bytes[..256].copy_from_slice(&old_file));
    disk.edit_inode(number, |bytes| {
        word(bytes, 4, 1);
        word(bytes, 0x68, 12);
        half(bytes, 0x76, 1);
        bytes[0x34..0x64].fill(0);
        half(bytes, 0x2e, 1);
        word(bytes, 0x38, 13);
        half(bytes, 0x3c, 1);
    });
    disk.changed.insert(high + 12, attributes);
    disk.edit(high + 12, |bytes| {
        let sum = seed
            .attribute_block(high + 12, bytes)
            .unwrap_or_else(|| panic!("valid test attribute block"));
        word(bytes, 0x10, sum);
    });
    let inode_seed = disk.file_seed(number);
    disk.edit(high + 13, |bytes| {
        half(bytes, 0, 0xf30a);
        half(bytes, 2, 1);
        half(bytes, 4, 340);
        half(bytes, 0x10, 1);
        half(bytes, 0x12, 1);
        word(bytes, 0x14, 14);
        checksum_extent(bytes, inode_seed);
    });
    disk.edit(high + 14, |bytes| bytes[0] = 0xba);

    let reads = disk.reads.clone();
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(number)).unwrap();
    let mut data = [0; 256];
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut data
        ),
        Ok(1)
    );
    assert_eq!(data[0], 0xba);
    let mut pos = file.attributes();
    for _ in 0..2 {
        let AttributeStep::Entry { next, .. } = volume
            .attribute(
                AttributeAt {
                    inode: &file,
                    at: pos,
                },
                &mut data,
            )
            .unwrap()
        else {
            panic!("missing inline attributes");
        };
        pos = next;
    }
    let AttributeStep::Entry {
        name, value_len, ..
    } = volume
        .attribute(
            AttributeAt {
                inode: &file,
                at: pos,
            },
            &mut data,
        )
        .unwrap()
    else {
        panic!("missing external attribute");
    };
    assert_eq!(name.bytes(), b"block");
    assert_eq!(value_len, 256);
    assert_eq!(data, [b'Z'; 256]);
    for block in [high + 2, high + 3, high + 12, high + 13, high + 14] {
        assert!(
            reads.borrow().offsets.contains(&(block * 4096)),
            "block {block}"
        );
    }
    assert!(reads.borrow().offsets.contains(&(2049 * 4096)));
}

#[test]
fn read_data_block_limit_counts_a_partial_first_block() {
    let mut disk = Disk::new(Set::Groups, BlockSize::KiB4);
    disk.sb(|sb| word(sb, 0x5c, 0x20c));
    disk.edit_inode(129, |inode| {
        word(inode, 4, 66 * 4096);
        half(inode, 0x38, 66);
        word(inode, 0x3c, 32768);
    });
    let reads = disk.reads.clone();
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(129)).unwrap();
    let before = reads.borrow().offsets.len();
    let mut bytes = vec![0; 65 * 4096];
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 17
            },
            &mut bytes
        ),
        Ok(64 * 4096 - 17)
    );
    assert_eq!(reads.borrow().offsets.len() - before, 64);
}

#[test]
fn link_size_boundaries_and_unsupported_block_maps() {
    for (number, length, valid) in [
        (14, 0, false),
        (14, 59, true),
        (14, 60, false),
        (15, 0, false),
        (15, 4096, true),
        (15, 4097, false),
    ] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(15), 0x3c));
        disk.edit(block, |bytes| bytes.fill(b'x'));
        disk.edit_inode(number, |bytes| {
            word(bytes, 4, length);
            if number == 14 {
                bytes[0x28..0x64].fill(b'x');
            }
        });
        let reads = disk.reads.clone();
        let mut volume = mounted(disk);
        let link = volume.inode(InodeNumber(number)).unwrap();
        let before = reads.borrow().offsets.len();
        let mut buffer = vec![0; 4096];
        let result = volume.read_link(&link, &mut buffer);
        assert_eq!(
            result,
            if valid {
                Ok(length as usize)
            } else {
                Err(Corruption::Inode(number).into())
            }
        );
        if !valid {
            assert_eq!(reads.borrow().offsets.len(), before);
        }
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(14, |bytes| bytes[0x29] = 0);
    disk.edit_inode(16, |bytes| word(bytes, 0x1c, 0));
    disk.edit_inode(15, |bytes| half(bytes, 0x38, 0x8001));
    let mut volume = mounted(disk);
    for (number, error) in [
        (14, Corruption::Inode(14).into()),
        (15, Corruption::Inode(15).into()),
        (16, Unsupported::BlockMapped.into()),
    ] {
        let link = volume.inode(InodeNumber(number)).unwrap();
        assert_eq!(volume.read_link(&link, &mut [0; 60]), Err(error));
    }
}

#[test]
fn extent_depth_five_and_external_entry_capacity_boundaries() {
    for (maximum, valid) in [(340, true), (341, false)] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        let seed = disk.file_seed(12);
        disk.edit_inode(12, |bytes| {
            half(bytes, 0x2e, 5);
            word(bytes, 0x38, 2000);
            half(bytes, 0x3c, 0);
            half(bytes, 0x3e, 0);
        });
        for index in 0..5_u16 {
            disk.edit(2000 + u64::from(index), |bytes| {
                half(bytes, 0, 0xf30a);
                half(bytes, 2, 1);
                half(bytes, 4, if index == 4 { maximum } else { 340 });
                half(bytes, 6, 4 - index);
                if index == 4 {
                    half(bytes, 16, 1);
                    word(bytes, 20, 2005);
                } else {
                    word(bytes, 16, 2001 + u32::from(index));
                }
                if index != 4 || valid {
                    checksum_extent(bytes, seed);
                }
            });
        }
        disk.edit(2005, |bytes| bytes[0] = 0x42);
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        let mut byte = [0];
        let result = volume.read(
            ReadAt {
                file: &file,
                offset: 0,
            },
            &mut byte,
        );
        if valid {
            assert_eq!(result, Ok(1));
            assert_eq!(byte, [0x42]);
        } else {
            assert_eq!(result, Err(Corruption::Extent(2004).into()));
        }
    }
}

#[test]
fn unchecked_empty_leaf_stays_a_leaf_when_the_index_lists_another_block() {
    let (mut disk, block) = indexed_leaf_fixture();
    disk.sb(|sb| word(sb, 0x64, 0x6b));
    disk.edit_inode(2, |bytes| {
        word(bytes, 4, 3072);
        half(bytes, 0x38, 3);
    });
    disk.edit(block, |bytes| word(bytes, 0x24, 2));
    disk.edit(block + 1, |bytes| {
        word(bytes, 0, 0);
        half(bytes, 4, 1024);
        bytes[6] = 203;
    });
    disk.edit(block + 2, |bytes| {
        half(bytes, 4, 1024);
        half(bytes, 8, 127);
        half(bytes, 10, 1);
        word(bytes, 12, 1);
    });
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert_eq!(
        volume.read_dir(&root, root.dir_position(1024)),
        Ok(DirStep::End)
    );
}

#[test]
fn directory_size_and_unwritten_directory_are_refused() {
    for size in [0, 4097] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(2, |bytes| word(bytes, 4, size));
        let mut volume = mounted(disk);
        let root = volume.root().unwrap();
        assert_eq!(
            volume.read_dir(&root, root.dir_position(0)),
            Err(Corruption::Inode(2).into())
        );
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(2, |bytes| half(bytes, 0x38, 32769));
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert_eq!(
        volume.read_dir(&root, root.dir_position(0)),
        Err(Corruption::Inode(2).into())
    );
}

#[test]
fn without_descriptor_checksums_unused_inode_hints_are_ignored() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.sb(|sb| word(sb, 0x64, 0x6b));
    disk.edit_descriptor(0, |desc| {
        half(desc, 0x12, 5);
        half(desc, 0x1c, 128);
    });
    let mut volume = mounted(disk);
    assert!(volume.inode(InodeNumber(12)).is_ok());
}

#[test]
fn multiblock_extent_advances_the_physical_block_on_partial_and_whole_reads() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(12, |inode| {
        word(inode, 4, 3 * 4096);
        half(inode, 0x38, 3);
        word(inode, 0x3c, 2000);
    });
    for (physical, byte) in [(2000, 0x41), (2001, 0x42), (2002, 0x43)] {
        disk.edit(physical, |block| block.fill(byte));
    }
    let reads = disk.reads.clone();
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    let before = reads.borrow().offsets.len();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut []
        ),
        Ok(0)
    );
    assert_eq!(reads.borrow().offsets.len(), before);
    let mut bytes = vec![0; 3 * 4096];
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Ok(3 * 4096)
    );
    for (chunk, byte) in bytes.as_chunks::<4096>().0.iter().zip([0x41, 0x42, 0x43]) {
        assert!(chunk.iter().all(|&actual| actual == byte));
    }
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 1
            },
            &mut bytes[..4096]
        ),
        Ok(4096)
    );
    assert_eq!(&bytes[..4095], &[0x41; 4095]);
    assert_eq!(bytes[4095], 0x42);
}

fn extent_fixture() -> Disk {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    let seed = disk.file_seed(12);
    disk.edit_inode(12, |inode| {
        word(inode, 4, 8 * 4096);
        half(inode, 0x2a, 2);
        half(inode, 0x2e, 1);
        inode[0x34..0x64].fill(0);
        word(inode, 0x34, 1);
        word(inode, 0x38, 2000);
        word(inode, 0x40, 4);
        word(inode, 0x44, 2001);
    });
    for (block, logical, physical) in [(2000, 2, 2010), (2001, 4, 2011)] {
        disk.edit(block, |bytes| {
            half(bytes, 0, 0xf30a);
            half(bytes, 2, 1);
            half(bytes, 4, 340);
            word(bytes, 12, logical);
            half(bytes, 16, 1);
            word(bytes, 20, physical);
            checksum_extent(bytes, seed);
        });
    }
    disk.edit(2010, |bytes| bytes.fill(10));
    disk.edit(2011, |bytes| bytes.fill(11));

    disk
}

#[test]
fn holes_end_at_the_next_key_or_extent() {
    let mut volume = mounted(extent_fixture());
    let file = volume.inode(InodeNumber(12)).unwrap();
    let mut bytes = vec![0xff; 5 * 4096];
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut bytes
        ),
        Ok(5 * 4096)
    );
    for (block, expected) in bytes.as_chunks::<4096>().0.iter().zip([0, 0, 10, 0, 11]) {
        assert!(block.iter().all(|&byte| byte == expected));
    }
}

#[test]
fn extent_index_checks_each_key_and_each_child_range() {
    for (offset, value) in [(0x40, 1), (0x40, 0), (0x38, 1), (0x44, 2048)] {
        let mut disk = extent_fixture();
        disk.edit_inode(12, |bytes| word(bytes, offset, value));
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 4096
                },
                &mut [0; 1]
            ),
            Err(Corruption::Inode(12).into())
        );
    }

    for (offset, value) in [(12, 0), (12, 4), (20, 1), (20, 2048)] {
        let mut disk = extent_fixture();
        let seed = disk.file_seed(12);
        disk.edit(2000, |bytes| {
            word(bytes, offset, value);
            checksum_extent(bytes, seed);
        });
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 4096
                },
                &mut [0; 1]
            ),
            Err(Corruption::Extent(2000).into())
        );
    }

    for (at, value) in [(2, 0), (4, 0), (16, 0), (16, 3)] {
        let mut disk = extent_fixture();
        let seed = disk.file_seed(12);
        disk.edit(2000, |bytes| {
            half(bytes, at, value);
            checksum_extent(bytes, seed);
        });
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 4096
                },
                &mut [0; 1]
            ),
            Err(Corruption::Extent(2000).into())
        );
    }

    let mut disk = extent_fixture();
    disk.edit_inode(12, |bytes| half(bytes, 0x2a, 0));
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut [0; 1]
        ),
        Err(Corruption::Inode(12).into())
    );
}

#[test]
fn backup_metadata_is_excluded_from_every_group_in_an_extent_range() {
    for (mode, group, length, bias, named) in [
        (0x46b, 3, 1, 0_i32, false),
        (0x46b, 5, 1, 0, false),
        (0x46b, 7, 1, 0, false),
        (0x46a, 2, 1, 0, false),
        (0x46b, 4, 1, 0, true),
        (0x46b, 6, 1, 0, true),
        (0x46b, 5, 2, -1, false),
        (0x46b, 7, 32768, 1, false),
    ] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.size = 10 * 32768 * 4096;
        disk.sb(|bytes| {
            word(bytes, 0, 10 * 128);
            word(bytes, 4, 10 * 32768);
            word(bytes, 0x64, mode);
            if named {
                word(bytes, 0x5c, 0x20c);
                word(bytes, 0x24c, 4);
                word(bytes, 0x250, 6);
            }
        });
        let physical = u32::try_from(group * 32768 + bias).unwrap();
        disk.edit_inode(12, |bytes| {
            half(bytes, 0x38, length);
            word(bytes, 0x3c, physical);
        });
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 0
                },
                &mut [0; 1]
            ),
            Err(Corruption::Inode(12).into()),
            "group {group}, bias {bias}, length {length}, flags {mode:#x}"
        );
    }
}

#[test]
fn directory_leaf_rejects_each_dot_rule_and_checksum_tail_field() {
    for damage in 0..9 {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(2), 0x3c));
        let seed = disk.file_seed(2);
        disk.edit(block, |bytes| {
            let tail = 4096 - 12;
            match damage {
                0 => word(bytes, 0, 11),
                1 => bytes[19] = 1,
                2 => word(bytes, 0, 0),
                3 => {
                    bytes[30] = 1;
                    bytes[32] = b'.';
                }
                4 => half(bytes, 4, 4084),
                5..=8 => {}
                _ => unreachable!(),
            }
            leaf_checksum(bytes, seed);
            match damage {
                5 => word(bytes, tail, 1),
                6 => half(bytes, tail + 4, 8),
                7 => bytes[tail + 6] = 1,
                8 => bytes[tail + 8] ^= 1,
                _ => {}
            }
        });
        let mut volume = mounted(disk);
        let root = volume.root().unwrap();
        assert_eq!(
            volume.read_dir(&root, root.dir_position(0)),
            Err(Corruption::Directory(block).into()),
            "damage {damage}"
        );
    }
}

#[test]
fn directory_index_checks_root_records_and_interior_headers_and_sums() {
    for damage in 0..7 {
        let (mut disk, root) = indexed_leaf_fixture();
        let seed = disk.file_seed(2);
        let interior = root + 1;
        disk.edit(interior, |bytes| {
            bytes.fill(0);
            half(bytes, 4, 1024);
            half(bytes, 8, 126);
            half(bytes, 10, 1);
            word(bytes, 12, 1);
            match damage {
                0 => bytes[6] = 1,
                1 => half(bytes, 4, 1020),
                2 => word(bytes, 12, 2),
                _ => {}
            }
            checksum_index(bytes, 8, seed);
            if damage == 3 {
                bytes[1020] ^= 1;
            }
        });
        disk.edit(root, |bytes| {
            match damage {
                4 => half(bytes, 4, 16),
                5 => half(bytes, 16, 1008),
                6 => word(bytes, 0x18, 1),
                _ => {}
            }
            checksum_index(bytes, 32, seed);
        });
        let mut volume = mounted(disk);
        let dir = volume.root().unwrap();
        let expected = if damage < 4 { interior } else { root };
        assert_eq!(
            volume.read_dir(&dir, dir.dir_position(1024)),
            Err(Corruption::Directory(expected).into()),
            "damage {damage}"
        );
    }
}

#[test]
fn dir_positions_and_index_level_zero_use_the_correct_parser() {
    let (mut disk, block) = indexed_leaf_fixture();
    let seed = disk.file_seed(2);
    disk.edit(block, |bytes| {
        bytes[0x1e] = 0;
        checksum_index(bytes, 32, seed);
    });
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert!(matches!(
        volume.lookup(LookupQuery {
            dir: &root,
            from: root.dir_position(0),
            name: b"z"
        }),
        Ok(Lookup::Found(_))
    ));
    for pos in [1, root.metadata().size + 1] {
        assert_eq!(
            volume.read_dir(&root, root.dir_position(pos)),
            Err(Error::InvalidPosition)
        );
    }

    let mut volume = mounted(Disk::new(Set::Tree, BlockSize::KiB4));
    let root = volume.root().unwrap();
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(
        volume.read_dir(&file, file.dir_position(0)),
        Err(Error::NotDirectory)
    );
    assert_eq!(
        volume.lookup(LookupQuery {
            dir: &root,
            from: root.dir_position(12),
            name: b"."
        }),
        Ok(Lookup::NotFound)
    );

    let (mut disk, block) = indexed_leaf_fixture();
    disk.edit(block, |bytes| bytes[1020] ^= 1);
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert_eq!(
        volume.read_dir(&root, root.dir_position(0)),
        Err(Corruption::Directory(block).into())
    );
}

#[test]
fn inode_field_thresholds_and_link_counts_follow_the_feature_bits() {
    for (extra, expected_creation) in [
        (0, None),
        (4, None),
        (20, Some(17)),
        (24, Some(17 + (1_i64 << 32))),
    ] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |bytes| {
            half(bytes, 0x80, extra);
            word(bytes, 0x90, 17);
            word(bytes, 0x94, 9);
            word(bytes, 0x84, 7);
            word(bytes, 0x88, 12);
            word(bytes, 0x8c, 20);
            if extra == 0 {
                bytes[0x82..0x84].fill(0);
            } else if extra < 28 {
                let after = 128 + usize::from(extra);
                bytes[after..after + 4].fill(0);
            }
        });
        let mut volume = mounted(disk);
        let inode = volume.inode(InodeNumber(12)).unwrap();
        let meta = inode.metadata();
        assert_eq!(
            meta.created.map(|created| created.seconds),
            expected_creation
        );
        if extra >= 16 {
            assert_eq!(meta.accessed.nanoseconds, 5);
            assert_eq!(meta.modified.nanoseconds, 3);
        } else {
            assert_eq!(meta.changed.seconds, -16);
            assert_eq!(meta.changed.nanoseconds, 0);
        }
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(12, |bytes| {
        half(bytes, 0x80, 4);
        bytes[132..136].fill(0);
    });
    let (block, at) = disk.inode_location(12);
    disk.edit(block, |bytes| bytes[at + 0x82] ^= 1);
    assert_eq!(
        mounted(disk).inode(InodeNumber(12)),
        Err(Corruption::Inode(12).into())
    );

    for (flags, expected) in [(0x46b, None), (0x44b, Some(1))] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.sb(|sb| word(sb, 0x64, flags));
        disk.edit_inode(2, |bytes| half(bytes, 0x1a, 1));
        assert_eq!(mounted(disk).root().unwrap().metadata().links, expected);
    }
}

#[test]
fn huge_symlink_units_and_old_device_numbers_are_decoded() {
    for (feature, flag, count, high, expected) in [
        (0x46b, 0x40000, 1, 0, Ok(59)),
        (0x46b, 0, 8, 0, Ok(59)),
        (0x46b, 0x40000, 1, 1, Err(Unsupported::BlockMapped.into())),
        (0x463, 0x40000, 8, 1, Ok(59)),
    ] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.sb(|sb| word(sb, 0x64, feature));
        disk.edit_inode(16, |bytes| {
            word(bytes, 0x20, flag);
            word(bytes, 0x1c, count);
            half(bytes, 0x74, high);
        });
        let mut volume = mounted(disk);
        let inode = volume.inode(InodeNumber(16)).unwrap();
        assert_eq!(volume.read_link(&inode, &mut [0; 60]), expected);
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(18, |bytes| {
        word(bytes, 0x28, 0x2a07);
        word(bytes, 0x2c, 0);
    });
    let mut volume = mounted(disk);
    let inode = volume.inode(InodeNumber(18)).unwrap();
    let device = inode.metadata().device.unwrap();
    assert_eq!((device.major, device.minor), (42, 7));
}

#[test]
fn every_inode_flag_is_classified_for_file_content() {
    let allowed = 0x2000_0000
        | 0x0040_0000
        | 0x000f_d400
        | 0x0080
        | 0x0040
        | 0x0020
        | 0x0010
        | 0x0008
        | 0x0002
        | 0x0001;
    for shift in 0..32 {
        let bit = 1_u32 << shift;
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |bytes| word(bytes, 0x20, 0x80000 | bit));
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        let result = volume.read(
            ReadAt {
                file: &file,
                offset: 0,
            },
            &mut [0; 1],
        );
        if bit & allowed != 0 {
            assert_eq!(result, Ok(1), "flag {bit:#x}");
        } else {
            assert_eq!(
                result,
                Err(Unsupported::InodeFlags(bit).into()),
                "flag {bit:#x}"
            );
        }
    }

    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(14, |bytes| word(bytes, 0x20, 0x800));
    disk.edit_inode(2, |bytes| word(bytes, 0x20, 0x1008_0000));
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    let link = volume.inode(InodeNumber(14)).unwrap();
    assert_eq!(
        volume.read_link(&link, &mut [0; 60]),
        Err(Unsupported::InodeFlags(0x800).into())
    );
    assert_eq!(
        volume.read_dir(&root, root.dir_position(0)),
        Err(Unsupported::InodeFlags(0x1000_0000).into())
    );

    let mut other = mounted(Disk::new(Set::Tree, BlockSize::KiB4));
    let valid = other.inode(InodeNumber(14)).unwrap();
    assert_eq!(
        volume.read_link(&valid, &mut [0; 60]),
        Err(Error::WrongVolume)
    );
}

#[test]
fn unused_high_half_and_bitmap_in_table_are_checked() {
    for (field, new) in [(0, 4), (0x30, 0x10000)] {
        let mut disk = Disk::new(Set::Empty, BlockSize::KiB4);
        disk.edit_descriptor(0, |bytes| word(bytes, field, new));
        assert_eq!(
            mount_error(disk),
            MountError::Corrupted(Corruption::Descriptor(1))
        );
    }
}

#[test]
fn hidden_inode_fields_are_enabled_only_by_their_features() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.sb(|sb| {
        word(sb, 0x5c, 8);
        for (field, inode) in [
            (0xe0, 12),
            (0x280, 13),
            (0x240, 14),
            (0x244, 15),
            (0x26c, 16),
        ] {
            word(sb, field, inode);
        }
    });
    let mut volume = mounted(disk);
    for number in 12..=16 {
        assert!(volume.inode(InodeNumber(number)).is_ok());
    }
}

#[test]
fn attribute_order_duplicates_and_value_terminator_are_checked() {
    for (offset, value) in [(40, 4_u32), (0, 0), (2, 72), (3, 0)] {
        let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
        let physical = u64::from(le32(&disk.raw_inode(12), 0x68));
        let seed = disk.seed();
        disk.edit(physical, |bytes| {
            match offset {
                40 => word(bytes, 40, value),
                0 => bytes[33] = 6,
                2 => half(bytes, 34, 82),
                3 => {
                    let first = bytes[32..56].to_vec();
                    bytes[56..80].copy_from_slice(&first);
                }
                _ => unreachable!(),
            }
            let sum = seed.attribute_block(physical, bytes).unwrap();
            word(bytes, 0x10, sum);
        });
        let inode = mounted(disk).inode(InodeNumber(12));
        if offset == 40 {
            assert!(inode.is_ok());
        } else {
            assert_eq!(inode, Err(Corruption::AttributeBlock(physical).into()));
        }
    }

    for damage in 0..3 {
        let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
        disk.edit_inode(12, |bytes| match damage {
            0 => word(bytes, 160, 0xbaad),
            1 => bytes[204..209].copy_from_slice(b"small"),
            2 => half(bytes, 166, 50),
            _ => unreachable!(),
        });
        assert_eq!(
            mounted(disk).inode(InodeNumber(12)),
            Err(Corruption::Inode(12).into())
        );
    }

    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    disk.edit_inode(12, |bytes| word(bytes, 0x68, 2048));
    assert_eq!(
        mounted(disk).inode(InodeNumber(12)),
        Err(Corruption::AttributeBlock(2048).into())
    );
}

#[test]
fn attribute_extra_zero_and_named_acl_prefixes_do_not_imply_an_access_list() {
    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    disk.edit_inode(12, |bytes| {
        bytes.copy_within(160..256, 128);
        half(bytes, 128, 0);
    });
    let mut volume = mounted(disk);
    let inode = volume.inode(InodeNumber(12)).unwrap();
    let mut bytes = [0; 256];
    let step = volume
        .attribute(
            AttributeAt {
                inode: &inode,
                at: inode.attributes(),
            },
            &mut bytes,
        )
        .unwrap();
    let AttributeStep::Entry { name, .. } = step else {
        panic!("missing block attribute")
    };
    assert_eq!(name.bytes(), b"block");

    let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
    disk.edit_inode(12, |bytes| bytes[165] = 2);
    disk.edit_inode(13, |bytes| bytes[165] = 8);
    let mut volume = mounted(disk);
    let inode = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(inode.metadata().access_list, AccessList::Absent);
    let inode = volume.inode(InodeNumber(13)).unwrap();
    assert_eq!(inode.metadata().default_access_list, AccessList::Present);
    let step = volume
        .attribute(
            AttributeAt {
                inode: &inode,
                at: inode.attributes(),
            },
            &mut bytes,
        )
        .unwrap();
    let AttributeStep::Entry { name, .. } = step else {
        panic!("missing rich attribute")
    };
    assert_eq!((name.prefix, name.bytes()), (8, b"".as_slice()));
}

fn retry<T>(mut call: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    match call() {
        Err(Error::Device) => call(),
        result => result,
    }
}

fn walk_set(disk: Disk) -> (Vec<String>, usize) {
    let reads = disk.reads.clone();
    let mut volume = match Volume::mount(disk.clone()) {
        Err(MountError::Device) => mounted(disk),
        Ok(volume) => volume,
        Err(error) => panic!("{error}"),
    };
    let mut transcript = Vec::new();
    let mut pending = vec![InodeNumber(2)];
    let mut visited = BTreeMap::new();
    let bs = volume.info().block_size as usize;
    while let Some(number) = pending.pop() {
        if visited.insert(number.0, ()).is_some() {
            continue;
        }
        let inode =
            retry(|| volume.inode(number)).unwrap_or_else(|e| panic!("inode {number:?}: {e}"));
        transcript.push(format!("{:?} {:?}", inode.id(), inode.metadata()));
        let mut bytes = vec![0; 2 * bs];
        match inode.metadata().kind {
            Kind::Directory => {
                let mut from = inode.dir_position(0);
                loop {
                    match retry(|| volume.read_dir(&inode, from))
                        .unwrap_or_else(|e| panic!("read_dir {number:?}: {e}"))
                    {
                        DirStep::Entry { entry, next } => {
                            pending.push(entry.inode);
                            transcript.push(format!("{entry:?}"));
                            assert!(next.offset() > from.offset());
                            from = next;
                        }
                        DirStep::More(next) => {
                            assert!(next.offset() > from.offset());
                            from = next;
                        }
                        DirStep::End => break,
                    }
                }
                let mut from = inode.dir_position(0);
                loop {
                    match retry(|| {
                        volume.lookup(LookupQuery {
                            dir: &inode,
                            from,
                            name: b"not-a-real-entry",
                        })
                    })
                    .unwrap_or_else(|e| panic!("lookup {number:?}: {e}"))
                    {
                        Lookup::NotFound => break,
                        Lookup::More(next) => {
                            assert!(next.offset() > from.offset());
                            from = next;
                        }
                        Lookup::Found(entry) => panic!("unexpected entry {entry:?}"),
                    }
                }
            }
            Kind::File => {
                for offset in [0, 3, inode.metadata().size.saturating_sub(13)] {
                    let count = retry(|| {
                        volume.read(
                            ReadAt {
                                file: &inode,
                                offset,
                            },
                            &mut bytes,
                        )
                    })
                    .unwrap_or_else(|e| panic!("read {number:?}: {e}"));
                    let sum = bytes[..count]
                        .iter()
                        .fold(0_u64, |sum, &byte| sum.rotate_left(5) ^ u64::from(byte));
                    transcript.push(format!("{count} {sum}"));
                }
            }
            Kind::Symlink => {
                let length = retry(|| volume.read_link(&inode, &mut bytes))
                    .unwrap_or_else(|e| panic!("link {number:?}: {e}"));
                transcript.push(format!("{:?}", &bytes[..length]));
            }
            Kind::CharacterDevice | Kind::BlockDevice | Kind::Fifo | Kind::Socket => {}
        }
        let mut at = inode.attributes();
        while let AttributeStep::Entry {
            name,
            value_len,
            next,
        } = retry(|| volume.attribute(AttributeAt { inode: &inode, at }, &mut bytes))
            .unwrap_or_else(|e| panic!("attribute {number:?}: {e}"))
        {
            transcript.push(format!("{name:?} {:?}", &bytes[..value_len]));
            at = next;
        }
    }
    let count = reads.borrow().offsets.len();

    (transcript, count)
}

#[test]
fn every_set_retries_every_read_even_after_a_failed_eviction() {
    for set in [
        Set::Empty,
        Set::Tree,
        Set::Names,
        Set::Attributes,
        Set::Sparse,
        Set::Groups,
    ] {
        let clean = Disk::new(set, BlockSize::KiB1);
        let (reference, count) = walk_set(clean.clone());
        if set == Set::Names {
            assert!(count > 32, "the directory walk must evict metadata");
        }
        for fail_at in 1..=count {
            let mut disk = clean.clone();
            disk.reads = Rc::default();
            disk.reads.borrow_mut().fail = Some(fail_at);
            let (transcript, read_count) = walk_set(disk);
            assert!(read_count >= fail_at);
            assert_eq!(transcript, reference, "{set:?}, failed read {fail_at}");
        }
    }
}

#[test]
fn read_reserves_the_largest_extent_cost_before_each_unit() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    let seed = disk.file_seed(12);
    disk.edit_inode(12, |inode| {
        word(inode, 4, 80 * 4096);
        half(inode, 0x2e, 3);
        word(inode, 0x38, 2000);
        word(inode, 0x3c, 0);
    });
    for (depth, block) in [(2, 2000), (1, 2001), (0, 2002)] {
        disk.edit(block, |bytes| {
            half(bytes, 0, 0xf30a);
            half(bytes, 2, if depth == 0 { 64 } else { 1 });
            half(bytes, 4, 340);
            half(bytes, 6, depth);
            if depth == 0 {
                for logical in 0..64_u32 {
                    let at = 12 + logical as usize * 12;
                    word(bytes, at, logical);
                    half(bytes, at + 4, 1);
                    word(bytes, at + 8, 2010);
                }
            } else {
                word(
                    bytes,
                    16,
                    u32::try_from(block + 1).unwrap_or_else(|_| panic!("fixture address fits")),
                );
            }
            checksum_extent(bytes, seed);
        });
    }
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    let mut buffer = vec![0; 64 * 4096];
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 0
            },
            &mut buffer
        ),
        Ok(21 * 4096)
    );
}

#[test]
fn empty_directory_roots_and_excess_extent_entries_are_rejected() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(2, |bytes| half(bytes, 0x2a, 0));
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    assert_eq!(
        volume.read_dir(&root, root.dir_position(0)),
        Err(Corruption::Inode(2).into())
    );

    let mut disk = extent_fixture();
    disk.sb(|bytes| word(bytes, 0x64, 0x6b));
    disk.edit(2000, |bytes| {
        half(bytes, 4, 1);
        half(bytes, 2, 2);
        word(bytes, 24, 3);
        half(bytes, 28, 1);
        word(bytes, 32, 2010);
    });
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(
        volume.read(
            ReadAt {
                file: &file,
                offset: 8192
            },
            &mut [0; 1]
        ),
        Err(Corruption::Extent(2000).into())
    );
}

fn read_first(disk: Disk, number: u32) -> Result<usize, Error> {
    let mut volume = mounted(disk);
    let file = volume
        .inode(InodeNumber(number))
        .unwrap_or_else(|error| panic!("{error}"));
    volume.read(
        ReadAt {
            file: &file,
            offset: 0,
        },
        &mut [0; 1],
    )
}

fn list_first(disk: Disk) -> Result<DirStep, Error> {
    let mut volume = mounted(disk);
    let root = volume.root().unwrap_or_else(|error| panic!("{error}"));
    volume.read_dir(&root, root.dir_position(0))
}

/// Makes room for a larger descriptor table in group 0.
fn move_group_metadata(disk: &mut Disk) {
    for (field, block) in [(0, 2040), (4, 2041), (8, 2032)] {
        let from = u64::from(le32(&disk.descriptor(0), field));
        let count = if field == 8 { 8 } else { 1 };
        for index in 0..count {
            let bytes = disk.block(from + index);
            disk.changed.insert(u64::from(block) + index, bytes);
        }
        disk.edit_descriptor(0, |desc| word(desc, field, block));
    }
}

#[test]
fn fixed_metadata_has_exact_bounds() {
    // Block 1 is the descriptor table. Three reserved blocks follow it.
    for (physical, result) in [(4, Err(Corruption::Inode(12).into())), (5, Ok(1))] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.sb(|sb| half(sb, 0xce, 3));
        move_group_metadata(&mut disk);
        disk.edit_inode(12, |inode| word(inode, 0x3c, physical));
        assert_eq!(read_first(disk, 12), result, "block {physical}");
    }

    // Block 0 lies before the first group of a volume with 1 KiB blocks.
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB1);
    disk.edit_inode(12, |inode| word(inode, 0x3c, 0));
    assert_eq!(read_first(disk, 12), Err(Corruption::Inode(12).into()));

    // An extent may end where a group with a backup begins.
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.size = 10 * 32768 * 4096;
    disk.sb(|sb| {
        word(sb, 0, 10 * 128);
        word(sb, 4, 10 * 32768);
    });
    disk.edit_inode(12, |inode| word(inode, 0x3c, 5 * 32768 - 1));
    assert_eq!(read_first(disk, 12), Ok(1));
}

#[test]
fn without_flexible_groups_metadata_ends_inside_its_group() {
    for flexible in [true, false] {
        let mut disk = Disk::new(Set::Groups, BlockSize::KiB4);
        let bitmap = disk.block(u64::from(le32(&disk.descriptor(0), 0)));
        // Move the block bitmap of group 0 into group 2.
        disk.changed.insert(65_600, bitmap);
        disk.edit_descriptor(0, |desc| word(desc, 0, 65_600));
        if !flexible {
            disk.sb(|sb| word(sb, 0x60, 0xc2));
        }
        assert_eq!(
            Volume::mount(disk).err(),
            (!flexible).then_some(MountError::Corrupted(Corruption::Descriptor(1)))
        );
    }
}

#[test]
fn inode_mode_keeps_special_bits_and_time_keeps_both_epoch_bits() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(12, |inode| {
        half(inode, 0, 0o107_641);
        word(inode, 0x84, 3);
    });
    let inode = mounted(disk).inode(InodeNumber(12)).unwrap();
    assert_eq!(inode.metadata().mode, 0o7641);
    assert_eq!(inode.metadata().changed.seconds, -16 + (3_i64 << 32));
}

#[test]
fn an_empty_extent_root_still_needs_room_for_an_entry() {
    for (maximum, result) in [(0, Err(Corruption::Inode(12).into())), (1, Ok(1))] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| {
            half(inode, 0x2a, 0);
            half(inode, 0x2c, maximum);
        });
        assert_eq!(read_first(disk, 12), result, "maximum {maximum}");
    }
}

#[test]
fn directory_records_follow_each_length_and_name_rule() {
    for damage in 0..10 {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(2), 0x3c));
        let seed = disk.file_seed(2);
        disk.edit(block, |bytes| {
            match damage {
                0 => {
                    // Unused records, so only their lengths are checked.
                    bytes[24..4084].fill(0xff);
                    word(bytes, 24, 0);
                    half(bytes, 28, 8);
                    word(bytes, 32, 0);
                    half(bytes, 36, 4084 - 32);
                }
                1 | 2 => {
                    let first = if damage == 1 { 4 } else { 10 };
                    bytes[24..].fill(0);
                    half(bytes, 28, first);
                    half(bytes, 24 + usize::from(first) + 4, 4084 - 24 - first);
                }
                3 => bytes[33] = 0,
                4 => bytes[7] = 1,
                5 => bytes[8] = b'x',
                6 => bytes[30] = 0,
                7 => word(bytes, 24, 8),   // the journal
                8 => word(bytes, 24, 129), // above the inode count
                9 => {
                    // The last record runs past the end by one record header.
                    let mut at = 0;
                    while at + usize::from(le16(bytes, at + 4)) < 4084 {
                        at += usize::from(le16(bytes, at + 4));
                    }
                    let length = le16(bytes, at + 4);
                    half(bytes, at + 4, length + 8);
                }
                _ => unreachable!(),
            }
            leaf_checksum(bytes, seed);
        });
        let result = list_first(disk);
        if damage == 0 {
            assert!(result.is_ok(), "unused records are not read");
        } else {
            assert_eq!(
                result,
                Err(Corruption::Directory(block).into()),
                "damage {damage}"
            );
        }
    }
}

#[test]
fn index_blocks_check_dots_counts_and_capacity_without_checksums() {
    for damage in 0..8 {
        let (mut disk, block) = indexed_leaf_fixture();
        disk.sb(|sb| word(sb, 0x64, 0x6b));
        disk.edit(block + 1, |bytes| {
            bytes.fill(0);
            half(bytes, 4, 1024);
            half(bytes, 8, 127);
            half(bytes, 10, 1);
            word(bytes, 12, 1);
            match damage {
                6 => word(bytes, 0, 12),
                7 => half(bytes, 8, 128),
                _ => {}
            }
        });
        disk.edit(block, |bytes| {
            half(bytes, 16, 1012);
            half(bytes, 0x20, 124);
            for entry in 1..4 {
                word(bytes, 0x24 + 8 * entry, 1);
            }
            match damage {
                0 => {}
                1 => word(bytes, 0, 11),
                2 => bytes[19] = 1,
                3 => half(bytes, 0x20, 125),
                4 => {
                    half(bytes, 0x20, 2);
                    half(bytes, 0x22, 3);
                }
                5 => bytes[20] = b'x',
                _ => {}
            }
        });
        let mut volume = mounted(disk);
        let root = volume.root().unwrap();
        let result = volume.read_dir(&root, root.dir_position(1024));
        let bad = if damage > 5 { block + 1 } else { block };
        if damage == 0 {
            assert_eq!(result, Ok(DirStep::End));
        } else {
            assert_eq!(
                result,
                Err(Corruption::Directory(bad).into()),
                "damage {damage}"
            );
        }
    }
}

#[test]
fn a_local_position_does_not_admit_an_inode_of_another_mount() {
    let mut volume = mounted(Disk::new(Set::Tree, BlockSize::KiB4));
    let mut other = mounted(Disk::new(Set::Tree, BlockSize::KiB4));
    let local = volume.root().unwrap();
    let foreign = other.root().unwrap();
    assert_eq!(
        volume.read_dir(&foreign, local.dir_position(0)),
        Err(Error::WrongVolume)
    );
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &foreign,
                at: local.attributes()
            },
            &mut []
        ),
        Err(Error::WrongVolume)
    );
}

#[test]
fn block_attributes_are_ordered_by_name_length_before_name() {
    for (names, valid) in [
        ([b"z".as_slice(), b"aa"], true),
        ([b"aa", b"z"], false),
        ([b"aa", b"ab"], true),
        ([b"ab", b"aa"], false),
    ] {
        let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(12), 0x68));
        let seed = disk.seed();
        disk.edit(block, |bytes| {
            bytes[32..].fill(0);
            for (at, name) in [32, 52].into_iter().zip(names) {
                bytes[at] = u8::try_from(name.len()).unwrap();
                bytes[at + 1] = 1;
                bytes[at + 16..at + 16 + name.len()].copy_from_slice(name);
            }
            let sum = seed.attribute_block(block, bytes).unwrap();
            word(bytes, 0x10, sum);
        });
        let result = mounted(disk).inode(InodeNumber(12));
        if valid {
            assert!(result.is_ok(), "{names:?}");
        } else {
            assert_eq!(result, Err(Corruption::AttributeBlock(block).into()));
        }
    }
}

#[test]
fn an_inode_filled_by_its_extra_fields_has_no_attributes() {
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    disk.edit_inode(12, |inode| half(inode, 0x80, 128));
    let mut volume = mounted(disk);
    let file = volume.inode(InodeNumber(12)).unwrap();
    assert_eq!(file.metadata().access_list, AccessList::Absent);
    assert_eq!(
        volume.attribute(
            AttributeAt {
                inode: &file,
                at: file.attributes()
            },
            &mut []
        ),
        Ok(AttributeStep::End)
    );
}

#[test]
fn inner_index_keys_stay_inside_the_range_of_the_parent() {
    for (keys, valid) in [([4, 6], true), ([3, 6], false), ([4, 8], false)] {
        let mut disk = extent_fixture();
        let seed = disk.file_seed(12);
        disk.edit_inode(12, |inode| {
            half(inode, 0x2e, 2);
            word(inode, 0x34, 4);
            word(inode, 0x40, 8);
        });
        disk.edit(2000, |bytes| {
            half(bytes, 2, 2);
            half(bytes, 6, 1);
            for (at, key) in [12, 24].into_iter().zip(keys) {
                word(bytes, at, key);
                word(bytes, at + 4, 2001);
                word(bytes, at + 8, 0);
            }
            checksum_extent(bytes, seed);
        });
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        let mut byte = [0];
        let result = volume.read(
            ReadAt {
                file: &file,
                offset: 4 * 4096,
            },
            &mut byte,
        );
        if valid {
            assert_eq!((result, byte), (Ok(1), [11]));
        } else {
            assert_eq!(result, Err(Corruption::Extent(2000).into()), "{keys:?}");
        }
    }
}

#[test]
fn only_the_system_prefixes_have_an_empty_name() {
    for prefix in 1..=9 {
        let mut disk = Disk::new(Set::Attributes, BlockSize::KiB4);
        let block = u64::from(le32(&disk.raw_inode(12), 0x68));
        let seed = disk.seed();
        disk.edit(block, |bytes| {
            bytes[32..].fill(0);
            bytes[33] = prefix;
            word(bytes, 44, 1); // a hash, so that the entry is not the end
            let sum = seed.attribute_block(block, bytes).unwrap();
            word(bytes, 0x10, sum);
        });
        let result = mounted(disk).inode(InodeNumber(12));
        if matches!(prefix, 2 | 3 | 8) {
            assert!(result.is_ok(), "prefix {prefix}");
        } else {
            assert_eq!(
                result,
                Err(Corruption::AttributeBlock(block).into()),
                "prefix {prefix}"
            );
        }
    }
}

#[test]
fn a_child_has_exactly_one_level_less_than_its_parent() {
    // The keys and blocks are valid, so only the depth is wrong. The first tree
    // points to itself. The second ends one level early.
    for depth in [1, 0] {
        let mut disk = extent_fixture();
        let seed = disk.file_seed(12);
        disk.edit_inode(12, |inode| {
            half(inode, 0x2a, 1);
            half(inode, 0x2e, 2);
        });
        disk.edit(2000, |bytes| {
            half(bytes, 6, depth);
            word(bytes, 12, 1);
            if depth == 1 {
                word(bytes, 16, 2000);
                word(bytes, 20, 0);
            }
            checksum_extent(bytes, seed);
        });
        let mut volume = mounted(disk);
        let file = volume.inode(InodeNumber(12)).unwrap();
        assert_eq!(
            volume.read(
                ReadAt {
                    file: &file,
                    offset: 4096
                },
                &mut [0; 1]
            ),
            Err(Corruption::Extent(2000).into()),
            "depth {depth}"
        );
    }
}

#[test]
fn an_extent_root_is_at_most_five_levels_above_its_leaves() {
    for (depth, result) in [(5_u16, Ok(1)), (6, Err(Corruption::Inode(12).into()))] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        let seed = disk.file_seed(12);
        disk.edit_inode(12, |inode| {
            half(inode, 0x2e, depth);
            word(inode, 0x38, 2000);
            word(inode, 0x3c, 0);
        });
        for level in 0..depth {
            let block = 2000 + u32::from(level);
            disk.edit(u64::from(block), |bytes| {
                half(bytes, 0, 0xf30a);
                half(bytes, 2, 1);
                half(bytes, 4, 340);
                half(bytes, 6, depth - 1 - level);
                if level + 1 == depth {
                    half(bytes, 16, 1);
                    word(bytes, 20, 2010);
                } else {
                    word(bytes, 16, block + 1);
                }
                checksum_extent(bytes, seed);
            });
        }
        assert_eq!(read_first(disk, 12), result, "depth {depth}");
    }
}

#[test]
fn the_extra_inode_size_is_a_multiple_of_four() {
    for (extra, valid) in [(4, true), (6, false), (8, true)] {
        let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
        disk.edit_inode(12, |inode| {
            inode[0x84..].fill(0);
            half(inode, 0x80, extra);
        });
        let result = mounted(disk).inode(InodeNumber(12));
        if valid {
            assert!(result.is_ok(), "extra size {extra}");
        } else {
            assert_eq!(result, Err(Corruption::Inode(12).into()));
        }
    }
}

#[test]
fn an_unused_record_of_four_bytes_is_refused() {
    // The next record then starts at the length field, so its inode number
    // is 65,540. That number must exist, or another rule refuses the block.
    let groups = 513;
    let mut disk = Disk::new(Set::Tree, BlockSize::KiB4);
    move_group_metadata(&mut disk);
    disk.size = u64::from(groups) * 32768 * 4096;
    disk.sb(|sb| {
        word(sb, 0, groups * 128);
        word(sb, 4, groups * 32768);
    });
    let old = u64::from(le32(&disk.raw_inode(2), 0x3c));
    let mut bytes = disk.block(old);
    bytes[24..].fill(0);
    bytes[28..37].copy_from_slice(&[4, 0, 1, 0, 0, 0, 1, 1, b'x']);
    half(&mut bytes, 32, 4084 - 28);
    leaf_checksum(&mut bytes, disk.file_seed(2));
    disk.changed.insert(2045, bytes);
    disk.edit_inode(2, |inode| word(inode, 0x3c, 2045));
    assert_eq!(list_first(disk), Err(Corruption::Directory(2045).into()));
}

#[test]
fn the_index_root_is_checked_before_another_block_uses_it() {
    let (mut disk, block) = indexed_leaf_fixture();
    disk.edit(block, |bytes| bytes[1020] ^= 1);
    let mut volume = mounted(disk);
    let root = volume.root().unwrap();
    for _ in 0..2 {
        assert_eq!(
            volume.read_dir(&root, root.dir_position(1024)),
            Err(Corruption::Directory(block).into())
        );
    }
}

#[test]
fn a_shared_extent_block_is_checked_for_each_inode() {
    let mut disk = extent_fixture();
    let fields = disk.raw_inode(12)[0x28..0x64].to_vec();
    disk.edit_inode(13, |inode| {
        word(inode, 4, 8 * 4096);
        word(inode, 0x20, 0x80000);
        inode[0x28..0x64].copy_from_slice(&fields);
    });
    let mut volume = mounted(disk);
    let mut bytes = [0; 1];
    let offset = 2 * 4096;

    let owner = volume.inode(InodeNumber(12)).unwrap();
    let at = ReadAt {
        file: &owner,
        offset,
    };
    assert_eq!(volume.read(at, &mut bytes), Ok(1));
    let other = volume.inode(InodeNumber(13)).unwrap();
    let at = ReadAt {
        file: &other,
        offset,
    };
    assert_eq!(
        volume.read(at, &mut bytes),
        Err(Corruption::Extent(2000).into())
    );
}

#[test]
fn a_shared_inode_bitmap_is_checked_for_each_group() {
    let mut disk = Disk::new(Set::Groups, BlockSize::KiB4);
    let shared = le32(&disk.descriptor(0), 4);
    disk.edit_descriptor(1, |desc| {
        word(desc, 4, shared);
        desc[0x1a] ^= 1;
    });
    let mut volume = mounted(disk);

    assert!(volume.inode(InodeNumber(11)).is_ok());
    assert_eq!(
        volume.inode(InodeNumber(129)),
        Err(Corruption::InodeBitmap(u64::from(shared)).into())
    );
}

#[test]
fn errors_give_their_cause_as_the_source() {
    use std::error::Error as _;

    let corruption = Corruption::Inode(12);
    let unsupported = Unsupported::BlockMapped;
    for (error, cause) in [
        (Error::from(corruption), Some(corruption.to_string())),
        (Error::from(unsupported), Some(unsupported.to_string())),
        (Error::Device, None),
        (Error::NotFound, None),
    ] {
        assert_eq!(error.source().map(ToString::to_string), cause);
    }
}
