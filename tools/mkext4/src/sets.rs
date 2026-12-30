//! Contents of the deterministic ext4 test sets.
//! Format sources: "Directory Entries" and "Journal (jbd2)", Linux ext4
//! documentation, read 2026-12-29.

use std::fmt::Write as _;

use crate::BlockSize;
use crate::encode::{Attribute, Extent, Kind, Node, Time, crc32c, hex, u16_at, u32_at};
use crate::image::{Builder, Image, JOURNAL, JOURNAL_BLOCKS, LOST_FOUND, ROOT, journal_header};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Set {
    Empty,
    Tree,
    Names,
    Attributes,
    Sparse,
    Groups,
}

impl Set {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "empty" => Some(Self::Empty),
            "tree" => Some(Self::Tree),
            "names" => Some(Self::Names),
            "attributes" => Some(Self::Attributes),
            "sparse" => Some(Self::Sparse),
            "groups" => Some(Self::Groups),
            _ => None,
        }
    }
}

/// Creates an image from one of the fixed ext4 test recipes.
pub fn generate(set: Set, size: BlockSize) -> Image {
    let total = match set {
        Set::Sparse => 4096,
        Set::Groups => 2 * u32::from(size.bytes()) * 8 + 1000,
        Set::Empty | Set::Tree | Set::Names | Set::Attributes => 2048,
    };
    let mut image = Builder::new(size, total);
    let mut root = Directory::new(ROOT, ROOT);
    root.links += 1;
    root.add((LOST_FOUND, 2), b"lost+found");
    directory(
        &mut image,
        Directory::new(LOST_FOUND, ROOT),
        DirMetadata {
            mode: 0o700,
            inline: Vec::new(),
        },
    );

    let mut journal = Node::new(JOURNAL, Kind::Regular, 0o600);
    journal.size = u64::from(size.bytes()) * u64::from(JOURNAL_BLOCKS);
    let journal_first = image.allocate(JOURNAL_BLOCKS);
    journal
        .extents
        .push(Extent::data(0, journal_first, JOURNAL_BLOCKS));
    let header = journal_header(size);
    image.block_mut(journal_first)[..header.len()].copy_from_slice(&header);
    store(&mut image, journal);

    match set {
        Set::Empty => {}
        Set::Tree => tree(&mut image, &mut root),
        Set::Names => names(&mut image, &mut root),
        Set::Attributes => attributes(&mut image, &mut root),
        Set::Sparse => sparse(&mut image, &mut root),
        Set::Groups => groups(&mut image, &mut root),
    }
    directory(
        &mut image,
        root,
        DirMetadata {
            mode: 0o755,
            inline: Vec::new(),
        },
    );

    image.finish()
}

fn store(builder: &mut Builder, mut node: Node) {
    node.store(builder);
    builder.nodes.push(node);
}

#[expect(
    clippy::expect_used,
    reason = "fixed file and link recipes fit a block and write only to a String"
)]
fn content(builder: &mut Builder, node: &mut Node, bytes: &[u8]) {
    node.size = bytes.len() as u64;
    if !bytes.is_empty() {
        let block = builder.allocate(1);
        builder.block_mut(block)[..bytes.len()].copy_from_slice(bytes);
        node.extents.push(Extent::data(0, block, 1));
    }

    let expected = if bytes.is_empty() {
        "-".to_string()
    } else {
        hex(bytes)
    };
    writeln!(builder.manifest, "data {} {expected}", node.number).expect("String");
}

#[expect(clippy::expect_used, reason = "writing to String cannot fail")]
fn tree(builder: &mut Builder, root: &mut Directory) {
    let mut file = Node::new(12, Kind::Regular, 0o640);
    file.uid = 65_543;
    file.gid = 131_081;
    file.generation = 37;
    file.times[1] = Time {
        low: 0xffff_fff0,
        extra: 120,
    };
    file.times[2] = Time {
        low: 0x8000_0000,
        extra: 5,
    };
    file.links = 2;
    root.add((12, 1), b"file");
    root.add((12, 1), b"hard-link");
    content(builder, &mut file, b"Axiom\next4\0example\n");
    store(builder, file);

    let mut file = Node::new(13, Kind::Regular, 0o644);
    root.add((13, 1), b"empty");
    content(builder, &mut file, &[]);
    store(builder, file);

    for (number, length, with_attribute, name) in [
        (14, 59, false, b"fast-link".as_slice()),
        (15, 60, false, b"extent-link".as_slice()),
        (16, 59, true, b"fast-attr".as_slice()),
        (17, 60, true, b"extent-attr".as_slice()),
    ] {
        let mut node = Node::new(number, Kind::Symlink, 0o777);
        let bytes = vec![b'x'; length];
        root.add((number, 7), name);
        if length == 59 {
            node.size = length as u64;
            writeln!(builder.manifest, "link {number} {}", hex(&bytes)).expect("String");
            node.fast_link = Some(bytes);
        } else {
            content(builder, &mut node, &bytes);
        }
        if with_attribute {
            node.external.push(Attribute {
                prefix: 1,
                name: b"target",
                value: b"link".to_vec(),
            });
        }
        store(builder, node);
    }

    for (number, kind, hint, name) in [
        (
            18,
            Kind::Character {
                major: 257,
                minor: 0x12345,
            },
            3,
            b"char".as_slice(),
        ),
        (
            19,
            Kind::Block {
                major: 259,
                minor: 19,
            },
            4,
            b"block".as_slice(),
        ),
        (20, Kind::Fifo, 5, b"pipe".as_slice()),
        (21, Kind::Socket, 6, b"socket".as_slice()),
    ] {
        root.add((number, hint), name);
        store(builder, Node::new(number, kind, 0o600));
    }

    root.add((22, 2), b"directory");
    root.links += 1;
    let mut dir = Directory::new(22, ROOT);
    dir.add((23, 1), b"nested");
    directory(
        builder,
        dir,
        DirMetadata {
            mode: 0o750,
            inline: Vec::new(),
        },
    );
    let mut nested = Node::new(23, Kind::Regular, 0o600);
    content(builder, &mut nested, b"nested\n");
    store(builder, nested);
}

fn names(builder: &mut Builder, root: &mut Directory) {
    let mut file = Node::new(12, Kind::Regular, 0o600);
    file.links = 400;
    content(builder, &mut file, b"all names refer to this inode\n");
    store(builder, file);

    for name in [
        b"a".as_slice(),
        b"bad\xff\xfe",
        b"line\nbreak",
        &[b'b'; 255],
    ] {
        root.add((12, 1), name);
    }
    for index in 0_usize..396 {
        let mut name = format!("name-{index:03}-").into_bytes();
        let length = 9 + (index % 247);
        name.resize(length, b'z');
        root.add((12, 1), &name);
        if index.is_multiple_of(60) {
            root.add((0, 1), b"old-entry");
        }
    }
}

fn attributes(builder: &mut Builder, root: &mut Directory) {
    let mut xattr = Node::new(12, Kind::Regular, 0o640);
    content(builder, &mut xattr, b"attributes\n");
    xattr.inline.push(Attribute {
        prefix: 1,
        name: b"small",
        value: b"inline\x00value".to_vec(),
    });
    xattr.inline.push(Attribute {
        prefix: 1,
        name: b"empty",
        value: Vec::new(),
    });
    xattr.external.push(Attribute {
        prefix: 1,
        name: b"block",
        value: vec![b'Z'; 256],
    });
    xattr.external.push(Attribute {
        prefix: 4,
        name: b"small",
        value: b"external\x00value".to_vec(),
    });
    root.add((12, 1), b"xattrs");
    store(builder, xattr);

    root.add((13, 2), b"acl");
    root.links += 1;
    directory(
        builder,
        Directory::new(13, ROOT),
        DirMetadata {
            mode: 0o750,
            inline: vec![
                Attribute {
                    prefix: 2,
                    name: b"",
                    value: acl(7, 5, 0),
                },
                Attribute {
                    prefix: 3,
                    name: b"",
                    value: acl(7, 5, 0),
                },
            ],
        },
    );
}

fn acl(owner: u16, group: u16, other: u16) -> Vec<u8> {
    let mut value = 1_u32.to_le_bytes().to_vec();
    for (tag, permissions) in [(1_u16, owner), (4, group), (32, other)] {
        value.extend(tag.to_le_bytes());
        value.extend(permissions.to_le_bytes());
    }

    value
}

#[expect(
    clippy::expect_used,
    reason = "fixed sparse offsets fit their types and writing to String cannot fail"
)]
fn sparse(builder: &mut Builder, root: &mut Directory) {
    let mut file = Node::new(12, Kind::Regular, 0o644);
    let bs = u64::from(builder.size.bytes());
    file.size = 5 * (1_u64 << 30) + bs / 2;
    root.add((file.number, 1), b"sparse");

    for logical in (0..2800).step_by(2) {
        let physical = builder.allocate(1);
        builder.block_mut(physical).fill(sparse_pattern(logical));
        file.extents.push(Extent::data(logical, physical, 1));
    }
    let unwritten = 3000;
    let physical = builder.allocate(1);
    builder.block_mut(physical).fill(0xa5);
    file.extents.push(Extent {
        logical: unwritten,
        physical,
        len: 1,
        unwritten: true,
    });

    let last = u32::try_from(file.size / bs).expect("file size fits logical blocks");
    let physical = builder.allocate(1);
    builder.block_mut(physical).fill(sparse_pattern(last));
    file.extents.push(Extent::data(last, physical, 1));
    let beyond = builder.allocate(1);
    file.extents.push(Extent {
        logical: last + 2,
        physical: beyond,
        len: 1,
        unwritten: true,
    });

    for boundary in [
        bs,
        2 * bs,
        u64::from(unwritten) * bs,
        u64::from(unwritten + 1) * bs,
        u64::from(last) * bs,
        file.size,
        u64::from(last + 2) * bs,
    ] {
        for offset in [boundary.saturating_sub(4096), boundary] {
            let end = file.size.min(offset + 4096);
            let sample: Vec<u8> = (offset..end)
                .map(|byte| {
                    let block = u32::try_from(byte / bs).expect("file size fits logical blocks");
                    if (block < 2800 && block.is_multiple_of(2)) || block == last {
                        sparse_pattern(block)
                    } else {
                        0
                    }
                })
                .collect();
            let expected = if sample.is_empty() {
                "-".to_string()
            } else {
                hex(&sample)
            };
            writeln!(
                builder.manifest,
                "window {} {offset} {expected}",
                file.number
            )
            .expect("String");
        }
    }
    store(builder, file);
}

fn sparse_pattern(logical: u32) -> u8 {
    (logical % 251 + 1).to_le_bytes()[0]
}

#[expect(clippy::expect_used, reason = "writing to String cannot fail")]
fn groups(builder: &mut Builder, root: &mut Directory) {
    for (group, bytes, name) in [
        (1, b"backup group\n".as_slice(), b"group-one".as_slice()),
        (2, b"short group\n".as_slice(), b"group-two".as_slice()),
    ] {
        let number = 128 * group + 1;
        let mut node = Node::new(number, Kind::Regular, 0o644);
        let block = builder.allocate_group(group);
        builder.block_mut(block)[..bytes.len()].copy_from_slice(bytes);
        node.size = bytes.len() as u64;
        node.extents.push(Extent::data(0, block, 1));
        root.add((number, 1), name);
        writeln!(builder.manifest, "data {number} {}", hex(bytes)).expect("String");
        store(builder, node);
    }
}

struct Directory {
    number: u32,
    links: u16,
    entries: Vec<Dirent>,
}

struct Dirent {
    inode: u32,
    kind: u8,
    name: Vec<u8>,
}

impl Directory {
    fn new(number: u32, parent: u32) -> Self {
        let mut dir = Self {
            number,
            links: 2,
            entries: Vec::new(),
        };
        dir.add((number, 2), b".");
        dir.add((parent, 2), b"..");

        dir
    }

    fn add(&mut self, (inode, kind): (u32, u8), name: &[u8]) {
        self.entries.push(Dirent {
            inode,
            kind,
            name: name.to_vec(),
        });
    }
}

#[expect(
    clippy::expect_used,
    reason = "directory recipe names and offsets fit their fields"
)]
fn directory(builder: &mut Builder, dir: Directory, metadata: DirMetadata) {
    let DirMetadata { mode, inline } = metadata;
    let size = usize::from(builder.size.bytes());
    let payload = size - 12;
    let mut node = Node::new(dir.number, Kind::Directory, mode);
    node.links = dir.links;
    node.inline = inline;
    let seed = node.seed(builder.seed);
    let mut first = 0;
    let mut last = 0;
    while first < dir.entries.len() {
        let mut used = 0;
        while let Some(entry) = dir.entries.get(last) {
            let cost = 8 + entry.name.len().next_multiple_of(4);
            if used + cost > payload {
                break;
            }
            last += 1;
            used += cost;
        }
        let physical = builder.allocate(1);
        let logical = u32::try_from(node.extents.len()).expect("directory block count fits");
        node.extents.push(Extent::data(logical, physical, 1));
        let block = builder.block_mut(physical);
        let mut offset = 0;
        for (index, entry) in dir.entries[first..last].iter().enumerate() {
            let len = if first + index + 1 == last {
                payload - offset
            } else {
                8 + entry.name.len().next_multiple_of(4)
            };
            u32_at(block, offset, entry.inode);
            u16_at(
                block,
                offset + 4,
                u16::try_from(len).expect("record length fits"),
            );
            block[offset + 6] = u8::try_from(entry.name.len()).expect("name length fits");
            block[offset + 7] = entry.kind;
            block[offset + 8..offset + 8 + entry.name.len()].copy_from_slice(&entry.name);
            offset += len;
        }

        let checksum = crc32c(seed, [&block[..payload]]);
        u16_at(block, payload + 4, 12);
        block[payload + 7] = 0xde;
        u32_at(block, payload + 8, checksum);
        first = last;
    }
    node.size = node.extents.len() as u64 * size as u64;
    for entry in dir.entries.iter().filter(|entry| entry.inode != 0) {
        writeln!(
            builder.manifest,
            "dir {} {} {} {}",
            dir.number,
            entry.inode,
            entry.kind,
            hex(&entry.name)
        )
        .expect("String");
    }
    store(builder, node);
}

struct DirMetadata {
    mode: u16,
    inline: Vec<Attribute>,
}
