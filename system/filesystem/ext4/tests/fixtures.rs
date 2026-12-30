#[path = "support/sparse.rs"]
mod sparse;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use ext4::{
    AccessList, AttributeAt, AttributeStep, DeviceNumber, DirStep, Error, FeatureWord, Health,
    Inode, InodeMetadata, InodeNumber, Kind, Lookup, LookupQuery, MountError, ReadAt, Timestamp,
    Unsupported, Volume,
};

use sparse::{Sparse, fixture, images_dir};

const FIXTURES: &[(&str, u64)] = &[
    ("noble-4k", 16),
    ("resolute-4k", 16),
    ("index-1k", 16),
    ("index-nocsum-1k", 8),
    ("frag-2k", 8),
    ("old-4k", 8),
    ("inode128-csum-4k", 8),
    ("uninit-1k", 24),
    ("odd-4k", 8),
    ("dirty-4k", 8),
    ("journal-v3-1k", 8),
    ("crash-list-1k", 8),
    ("crash-file-1k", 8),
    ("crash-list-4k", 8),
    ("crash-file-4k", 8),
    ("sb-bigalloc", 0),
    ("sb-meta_bg", 0),
    ("sb-mmp", 0),
    ("sb-ea_inode", 0),
    ("sb-large_dir", 0),
    ("sb-inline_data", 0),
    ("sb-encrypt", 0),
    ("sb-casefold", 0),
    ("sb-ext3", 0),
    ("sb-journal_dev", 0),
];

fn num<T: core::str::FromStr>(text: &str) -> T {
    text.parse()
        .unwrap_or_else(|_| panic!("invalid number {text}"))
}

fn hex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    let (digits, odd) = text.as_bytes().as_chunks::<2>();
    assert!(odd.is_empty(), "odd hex length {text}");
    digits
        .iter()
        .map(|digits| {
            let raw = str::from_utf8(digits).unwrap_or_else(|_| panic!("invalid hex {text}"));
            u8::from_str_radix(raw, 16).unwrap_or_else(|_| panic!("invalid hex {text}"))
        })
        .collect()
}

fn hex_word(text: &str) -> u32 {
    u32::from_str_radix(text, 16).unwrap_or_else(|_| panic!("invalid hex {text}"))
}

fn timestamp(raw: &str) -> Timestamp {
    let (seconds, extra) = raw.split_once(':').unwrap_or((raw, "0"));
    let extra = hex_word(extra);
    let seconds = i64::from(i32::from_ne_bytes(hex_word(seconds).to_ne_bytes()))
        + (i64::from(extra & 3) << 32);

    Timestamp {
        seconds,
        nanoseconds: extra >> 2,
    }
}

fn mode(raw: &str) -> u16 {
    u16::from_str_radix(raw, 8).unwrap_or_else(|_| panic!("invalid mode {raw}"))
}

fn kind(raw: &str) -> Kind {
    match raw {
        "regular" | "1" => Kind::File,
        "directory" | "2" => Kind::Directory,
        "character" | "3" => Kind::CharacterDevice,
        "block" | "4" => Kind::BlockDevice,
        "FIFO" | "5" => Kind::Fifo,
        "socket" | "6" => Kind::Socket,
        "symlink" | "7" => Kind::Symlink,
        other => panic!("invalid kind {other}"),
    }
}

type AttrKey = (u8, Vec<u8>);
type Entry = (InodeNumber, Kind, Vec<u8>);

fn attr_name(raw: &str) -> AttrKey {
    match raw {
        "system.posix_acl_access" => (2, Vec::new()),
        "system.posix_acl_default" => (3, Vec::new()),
        other => {
            let (prefix, name) = other
                .split_once('.')
                .unwrap_or_else(|| panic!("invalid attribute {other}"));
            let number = match prefix {
                "user" => 1,
                "trusted" => 4,
                "security" => 6,
                _ => panic!("unexpected namespace {prefix}"),
            };
            (number, name.as_bytes().to_vec())
        }
    }
}

#[derive(Default)]
struct Expected {
    metadata: BTreeMap<u32, (InodeMetadata, u32)>,
    contents: BTreeMap<u32, BTreeMap<usize, Vec<u8>>>,
    links: BTreeMap<u32, Vec<u8>>,
    directories: BTreeMap<u32, Vec<Entry>>,
    attributes: BTreeMap<u32, BTreeMap<AttrKey, Vec<u8>>>,
    unsupported: BTreeMap<u32, Unsupported>,
}

impl Expected {
    fn parse(list: &str) -> Self {
        let mut expected = Self::default();
        for row in list.lines().skip(1) {
            let fields: Vec<_> = row.split_whitespace().collect();
            match fields.as_slice() {
                [
                    "inode",
                    number,
                    t,
                    m,
                    generation,
                    uid,
                    gid,
                    size,
                    links,
                    _flags,
                    major,
                    minor,
                    access,
                    change,
                    modification,
                    creation,
                ] => {
                    let kind = kind(t);
                    let special = matches!(kind, Kind::CharacterDevice | Kind::BlockDevice);
                    let meta = InodeMetadata {
                        kind,
                        mode: mode(m),
                        uid: num(uid),
                        gid: num(gid),
                        size: num(size),
                        links: Some(num(links)),
                        accessed: timestamp(access),
                        changed: timestamp(change),
                        modified: timestamp(modification),
                        created: (*creation != "-").then(|| timestamp(creation)),
                        device: special.then(|| DeviceNumber {
                            major: num(major),
                            minor: num(minor),
                        }),
                        access_list: AccessList::Absent,
                        default_access_list: AccessList::Absent,
                    };
                    assert!(
                        expected
                            .metadata
                            .insert(num(number), (meta, num(generation)))
                            .is_none()
                    );
                }
                ["dir", parent, ino, ty, name] => {
                    expected.directories.entry(num(parent)).or_default().push((
                        InodeNumber(num(ino)),
                        kind(ty),
                        hex(name),
                    ));
                }
                ["link", ino, target] => {
                    assert!(expected.links.insert(num(ino), hex(target)).is_none());
                }
                ["attribute", ino, name, value] => {
                    assert!(
                        expected
                            .attributes
                            .entry(num(ino))
                            .or_default()
                            .insert(attr_name(name), hex(value))
                            .is_none()
                    );
                }
                ["data", ino, offset, bytes] => {
                    assert!(
                        expected
                            .contents
                            .entry(num(ino))
                            .or_default()
                            .insert(num(offset), hex(bytes))
                            .is_none()
                    );
                }
                ["unsupported", ino, "verity"] => {
                    let error = Unsupported::InodeFlags(0x10_0000);
                    assert!(expected.unsupported.insert(num(ino), error).is_none());
                }
                ["unsupported", ino, "block-map"] => {
                    let error = Unsupported::BlockMapped;
                    assert!(expected.unsupported.insert(num(ino), error).is_none());
                }
                _ => panic!("invalid fixture manifest row {row}"),
            }
        }

        expected.check_references();
        for (&ino, (meta, _)) in &mut expected.metadata {
            if expected.unsupported.get(&ino) == Some(&Unsupported::InodeFlags(0x10_0000)) {
                meta.access_list = AccessList::Unknown;
                meta.default_access_list = AccessList::Unknown;
            } else if let Some(attributes) = expected.attributes.get(&ino) {
                if attributes.contains_key(&(2, Vec::new())) {
                    meta.access_list = AccessList::Present;
                }
                if attributes.contains_key(&(3, Vec::new())) {
                    meta.default_access_list = AccessList::Present;
                }
            }
        }

        expected
    }

    /// Refuses rows that no `inode` row covers, which `verify` would skip.
    fn check_references(&self) {
        let is = |number: &u32, wanted: Kind| {
            let (meta, _) = self
                .metadata
                .get(number)
                .unwrap_or_else(|| panic!("no inode row for {number}"));
            assert_eq!(meta.kind, wanted, "inode {number}");
        };

        for (parent, entries) in &self.directories {
            is(parent, Kind::Directory);
            for (child, kind, _) in entries {
                is(&child.0, *kind);
            }
        }
        for number in self.contents.keys().chain(self.unsupported.keys()) {
            is(number, Kind::File);
        }
        for number in self.links.keys() {
            is(number, Kind::Symlink);
        }
        for number in self.attributes.keys() {
            assert!(
                self.metadata.contains_key(number),
                "no inode row for {number}"
            );
        }
    }

    fn verify(&self, volume: &mut Volume<&Sparse>) {
        assert!(!self.metadata.is_empty());
        for (&number, (meta, generation)) in &self.metadata {
            let inode = volume
                .inode(InodeNumber(number))
                .unwrap_or_else(|error| panic!("inode {number}: {error}"));
            assert_eq!(inode.metadata(), meta, "inode {number}");
            assert_eq!(inode.id().generation, *generation);
            match meta.kind {
                Kind::File => self.verify_file(volume, &inode),
                Kind::Directory => self.verify_directory(volume, &inode),
                Kind::Symlink => {
                    let target = &self.links[&number];
                    let mut out = vec![0; target.len()];
                    assert_eq!(volume.read_link(&inode, &mut out), Ok(target.len()));
                    assert_eq!(&out, target);
                }
                Kind::CharacterDevice | Kind::BlockDevice | Kind::Fifo | Kind::Socket => {}
            }
            self.verify_attributes(volume, &inode);
        }
    }

    fn verify_file(&self, volume: &mut Volume<&Sparse>, inode: &Inode) {
        let number = inode.id().number.0;
        if let Some(error) = self.unsupported.get(&number) {
            assert_eq!(
                volume.read(
                    ReadAt {
                        file: inode,
                        offset: 0
                    },
                    &mut [0]
                ),
                Err((*error).into())
            );
            return;
        }

        let size = usize::try_from(inode.metadata().size).unwrap_or_else(|_| panic!("file size"));
        assert!(size <= 1024 * 1024);
        let mut bytes = vec![0; size];
        if let Some(records) = self.contents.get(&number) {
            for (&offset, data) in records {
                bytes[offset..offset + data.len()].copy_from_slice(data);
            }
        }
        let mut offset = 0;
        let mut buffer = vec![0; 65 * volume.info().block_size as usize];
        while offset < size {
            let count = volume
                .read(
                    ReadAt {
                        file: inode,
                        offset: offset as u64,
                    },
                    &mut buffer,
                )
                .unwrap_or_else(|error| panic!("file {number}: {error}"));
            assert!(count != 0);
            assert_eq!(
                buffer[..count],
                bytes[offset..offset + count],
                "file {number}, offset {offset}"
            );
            offset += count;
        }
        assert_eq!(
            volume.read(
                ReadAt {
                    file: inode,
                    offset: offset as u64
                },
                &mut buffer
            ),
            Ok(0)
        );
    }

    fn verify_directory(&self, volume: &mut Volume<&Sparse>, dir: &Inode) {
        let wanted = &self.directories[&dir.id().number.0];
        let mut position = dir.dir_position(0);
        let mut count = 0;
        loop {
            match volume
                .read_dir(dir, position)
                .unwrap_or_else(|error| panic!("directory {:?}: {error}", dir.id()))
            {
                DirStep::Entry { entry, next } => {
                    let expected = wanted
                        .get(count)
                        .unwrap_or_else(|| panic!("unexpected directory entry {:?}", entry.name()));
                    assert_eq!(
                        (entry.inode, entry.kind, entry.name()),
                        (expected.0, expected.1, expected.2.as_slice())
                    );
                    assert!(next.offset() > position.offset());
                    position = next;
                    count += 1;
                }
                DirStep::More(next) => {
                    assert!(next.offset() > position.offset());
                    position = next;
                }
                DirStep::End => break,
            }
        }
        assert_eq!(count, wanted.len());

        for index in [0, wanted.len() / 2, wanted.len() - 1] {
            let (number, kind, name) = &wanted[index];
            let mut from = dir.dir_position(0);
            loop {
                match volume
                    .lookup(LookupQuery { dir, from, name })
                    .unwrap_or_else(|error| panic!("{error}"))
                {
                    Lookup::Found(entry) => {
                        assert_eq!(
                            (entry.inode, entry.kind, entry.name()),
                            (*number, *kind, name.as_slice())
                        );
                        break;
                    }
                    Lookup::More(next) => {
                        assert!(next.offset() > from.offset());
                        from = next;
                    }
                    Lookup::NotFound => panic!("missing entry {name:?}"),
                }
            }
        }
    }

    fn verify_attributes(&self, volume: &mut Volume<&Sparse>, inode: &Inode) {
        let mut bytes = vec![0; 4096];
        let mut position = inode.attributes();
        let number = inode.id().number.0;
        if let Some(Unsupported::InodeFlags(flags)) = self.unsupported.get(&number) {
            assert_eq!(
                volume.attribute(
                    AttributeAt {
                        inode,
                        at: position
                    },
                    &mut bytes
                ),
                Err(Error::Unsupported(Unsupported::InodeFlags(*flags)))
            );
            return;
        }

        let mut actual = BTreeMap::new();
        while let AttributeStep::Entry {
            name,
            value_len,
            next,
        } = volume
            .attribute(
                AttributeAt {
                    inode,
                    at: position,
                },
                &mut bytes,
            )
            .unwrap_or_else(|error| panic!("inode {number}: {error}"))
        {
            assert!(
                actual
                    .insert(
                        (name.prefix, name.bytes().to_vec()),
                        bytes[..value_len].to_vec()
                    )
                    .is_none()
            );
            position = next;
        }
        if let Some(attributes) = self.attributes.get(&number) {
            assert_eq!(actual, *attributes);
        } else {
            assert!(actual.is_empty());
        }
    }
}

fn unsupported(name: &str) -> MountError {
    let (word, bits) = match name {
        "sb-bigalloc" => (FeatureWord::ReadOnlyCompatible, 0x200),
        "sb-meta_bg" => (FeatureWord::Incompatible, 0x10),
        "sb-mmp" => (FeatureWord::Incompatible, 0x100),
        "sb-ea_inode" => (FeatureWord::Incompatible, 0x400),
        "sb-large_dir" => (FeatureWord::Incompatible, 0x4000),
        "sb-inline_data" => (FeatureWord::Incompatible, 0x8000),
        "sb-encrypt" => (FeatureWord::Incompatible, 0x10000),
        "sb-casefold" => (FeatureWord::Incompatible, 0x20000),
        "sb-ext3" => return Unsupported::MissingFeatures(0x40).into(),
        "sb-journal_dev" => return Unsupported::MissingFeatures(0x42).into(),
        _ => panic!("unknown superblock fixture {name}"),
    };
    Unsupported::Features { word, bits }.into()
}

#[test]
fn e2fsprogs_fixtures_match_their_independent_manifests() {
    for &(name, _) in FIXTURES {
        let disk = fixture(name);
        let list = fs::read_to_string(images_dir().join(format!("{name}.list"))).unwrap();
        let mount = list.lines().next();
        if mount != Some("mount clean") {
            assert_eq!(list.lines().count(), 1, "{name}");
        }
        match mount {
            Some("mount clean") => {
                println!("checking {name}");
                let mut volume =
                    Volume::mount(&disk).unwrap_or_else(|error| panic!("{name}: {error}"));
                Expected::parse(&list).verify(&mut volume);
            }
            Some("mount needs-recovery") => {
                assert_eq!(
                    Volume::inspect(&mut &disk).unwrap().health,
                    Health::NeedsRecovery
                );
                assert_eq!(Volume::mount(&disk).err(), Some(MountError::NeedsRecovery));
            }
            Some("mount unsupported") => {
                assert_eq!(
                    Volume::mount(&disk).err(),
                    Some(unsupported(name)),
                    "{name}"
                );
            }
            _ => panic!("missing mount expectation for {name}"),
        }
    }
}

#[test]
fn fixture_sizes_and_counts_match_the_index() {
    let root = images_dir();
    let mut total_bytes = 0_u64;
    for file in fs::read_dir(&root).unwrap() {
        let file = file.unwrap();
        let metadata = file.metadata().unwrap();
        assert!(metadata.is_file(), "unexpected directory in fixtures");
        total_bytes += metadata.len();
    }
    assert!(
        total_bytes <= 1_572_864,
        "fixture directory is {total_bytes} bytes"
    );

    let list = fs::read_to_string(root.join("size.index")).unwrap();
    let mut names = BTreeSet::new();
    for line in list.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [file, decoded, records, packed] = fields.as_slice() else {
            panic!("invalid size row {line}")
        };
        let name = file.strip_suffix(".sparse").unwrap();
        let &(_, mib) = FIXTURES.iter().find(|&&(label, _)| label == name).unwrap();
        assert!(names.insert(name));
        let expected_size = if mib == 0 { 4096 } else { mib * 1024 * 1024 };
        let disk = fixture(name);
        assert_eq!(
            disk.counts(),
            (expected_size, num(records), num(packed)),
            "{name}"
        );
        assert_eq!(num::<u64>(decoded), expected_size);
    }
    assert_eq!(names.len(), FIXTURES.len());
}

#[test]
fn the_readme_names_the_hash_of_every_volume() {
    let readme = fs::read_to_string(images_dir().join("README.md")).unwrap();
    let sums = fs::read_to_string(images_dir().join("SHA256SUMS")).unwrap();
    let mut volumes = 0;
    for (hash, file) in sums.lines().filter_map(|line| line.split_once("  ")) {
        if let Some(name) = file.strip_suffix(".sparse") {
            assert!(
                readme
                    .lines()
                    .any(|row| { row.starts_with(&format!("| `{name}` |")) && row.contains(hash) }),
                "{name}"
            );
            volumes += 1;
        }
    }
    assert_eq!(volumes, FIXTURES.len());
}

#[test]
fn sparse_device_checks_byte_ranges_without_expanding_the_image() {
    let sparse = fixture("noble-4k");
    let (size, _, _) = sparse.counts();
    let mut buffer = [0xff; 1024];
    sparse.read_at(size - 1024, &mut buffer).unwrap();
    assert_eq!(buffer, [0; 1024]);
    assert!(sparse.read_at(size - 1023, &mut buffer).is_err());
    assert!(sparse.read_at(u64::MAX, &mut buffer).is_err());
    assert!(Sparse::parse(vec![0; 32]).is_err());
}

#[test]
fn legacy_group_descriptor_crc_is_checked_at_mount() {
    use ext4::{BlockRead, Corruption, DeviceError};

    struct Fault<'a>(&'a Sparse);

    impl BlockRead for Fault<'_> {
        fn size(&self) -> u64 {
            self.0.counts().0
        }

        fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), DeviceError> {
            self.0.read_at(offset, bytes)?;
            if offset == 2048 {
                bytes[0x1e] ^= 1;
            }
            Ok(())
        }
    }

    let disk = fixture("uninit-1k");
    assert!(Volume::mount(&disk).is_ok());
    assert_eq!(
        Volume::mount(Fault(&disk)).err(),
        Some(MountError::Corrupted(Corruption::Descriptor(2)))
    );
}
