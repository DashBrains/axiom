//! Changes of names that must be refused, with nothing written, and directories
//! that only other tools make.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::names::{Create, Link, NewNode, Remove, Rename};
use super::super::orphans::Usage;
use super::super::scan::{Answer, Question, ScanId};
use super::super::write::Reserve;
use super::super::{Cause, WriteError};
use super::bytes::{le16, le32, put16, put32};
use super::directories::long_name;
use super::disk::{Image, span};
use super::files::{
    HUGE, NOBLE, change_record, change_superblock, free_blocks, number_of, put_tail, settle,
    unpack, volume,
};
use super::life::Life;
use super::limits::state;
use super::names::{At, NewFile};
use super::walk::{Layout, walk};
use crate::{Corruption, InodeId, Timestamp, Unsupported};

fn opened(image: Image, stream: u64) -> Life {
    let mut life = Life::new(image, stream);
    life.open().unwrap();

    life
}

/// Asks for a change, and checks that it leaves nothing behind.
pub(super) fn refused<T: core::fmt::Debug + PartialEq>(
    life: &mut Life,
    want: WriteError,
    call: impl FnOnce(&mut Life) -> Result<T, WriteError>,
) {
    let before = state(life);
    assert_eq!(call(life), Err(want));
    assert_eq!(state(life), before, "{want:?}");
}

#[test]
fn names_and_targets_are_checked() {
    let mut life = opened(volume("list-1k"), 701);
    let root = life.root();
    let long = vec![b'x'; 256];
    for name in [&b""[..], b".", b"..", b"a/b", b"/", b"a\0", &long] {
        refused(&mut life, WriteError::InvalidName, |life| {
            life.create((root, name), NewNode::File)
        });
    }
    let file = life.planted_root("empty");
    let link = life.planted_root("short");
    for id in [file, link] {
        refused(&mut life, WriteError::NotDirectory, |life| {
            life.create((id, b"x"), NewNode::File)
        });
    }
    let block = vec![b'x'; 1024];
    for target in [&b""[..], b"a\0b", &block] {
        refused(&mut life, WriteError::InvalidTarget, |life| {
            life.create((root, b"x"), NewNode::Symlink(target))
        });
    }
    refused(&mut life, WriteError::InvalidMode, |life| {
        let new = NewFile {
            mode: 0o10000,
            ..NewNode::File.into()
        };
        life.create((root, b"x"), new)
    });

    // What a name can be at most, and bytes that are no text.
    for name in [&long[1..], b"\xff\xfe", b"...", b" "] {
        life.create((root, name), NewNode::File).unwrap();
        life.remove((root, name), Usage::InUse).unwrap();
    }
    life.unmount().unwrap();
}

#[test]
fn protected_files_and_lists_refuse_names() {
    let mut image = volume("file-1k");
    let mut life = opened(image.clone(), 702);
    let root = life.root();
    for name in [&b"immutable"[..], b"appending", b"other"] {
        life.create((root, name), NewNode::Directory).unwrap();
    }
    let two = life.create((root, b"two"), NewNode::File).unwrap();
    life.link((root, b"names"), two).unwrap();
    life.unmount().unwrap();
    image = life.drive.image().flatten();
    for (name, flag) in [("immutable", 0x10), ("appending", 0x20), ("two", 0x10)] {
        let number = number_of(&image, name);
        change_record(&mut image, number, |record| record[0x20] |= flag);
    }
    let mut life = opened(image, 703);
    let protected = WriteError::Protected;
    let other = life.planted_root("other");
    for name in ["immutable", "appending"] {
        let id = life.planted_root(name);
        refused(&mut life, protected, |life| {
            life.create((id, b"x"), NewNode::File)
        });
        refused(&mut life, protected, |life| {
            life.rename([(root, b"empty"), (id, b"x")], Usage::InUse)
        });
        refused(&mut life, protected, |life| {
            life.remove((root, name.as_bytes()), Usage::InUse)
        });
        refused(&mut life, protected, |life| life.drop_index(id));
        refused(&mut life, protected, |life| {
            life.rename([(root, name.as_bytes()), (root, b"x")], Usage::InUse)
        });
        refused(&mut life, protected, |life| {
            life.rename([(root, name.as_bytes()), (other, b"x")], Usage::InUse)
        });
    }
    for name in ["fixed", "append", "two"] {
        let id = life.planted_root(name);
        refused(&mut life, protected, |life| life.link((root, b"x"), id));
        refused(&mut life, protected, |life| {
            life.rename([(root, b"empty"), (root, name.as_bytes())], Usage::InUse)
        });
        refused(&mut life, protected, |life| {
            life.remove((root, name.as_bytes()), Usage::InUse)
        });
    }

    // A directory whose new files would get a default access list.
    let mut life = opened(Image::new(unpack(NOBLE)), 704);
    let root = life.root();
    let tree = life.planted_root("tree");
    refused(&mut life, WriteError::AccessList, |life| {
        life.create((tree, b"x"), NewNode::File)
    });
    // A name for a file that exists gets none.
    let file = life.create((root, b"x"), NewNode::File).unwrap();
    life.link((tree, b"y"), file).unwrap();
    life.rename([(root, b"x"), (tree, b"x")], Usage::InUse)
        .unwrap();
    life.unmount().unwrap();
}

/// Scans that answer another question, and those that are not complete.
#[test]
fn a_change_takes_only_its_own_scans() {
    let mut life = opened(volume("list-1k"), 705);
    let root = life.root();
    let ids = [b"a", b"b", b"c"].map(|name| life.create((root, name), NewNode::Directory).unwrap());
    let [a, b, c] = ids;
    let file = life.create((a, b"f"), NewNode::File).unwrap();
    life.create((c, b"g"), NewNode::File).unwrap();
    let handle = life.handle(file);
    let now = life.now();
    let find = |life: &mut Life, at| life.find(at).unwrap();
    let directory = find(&mut life, (root, b"a"));
    let named = find(&mut life, (a, b"f"));
    let free = find(&mut life, (a, b"x"));
    let elsewhere = find(&mut life, (b, b"x"));
    let other = find(&mut life, (root, b"b"));
    let empty_b = life.find_empty(b).unwrap();
    let not_empty = life.find_empty(c).unwrap();
    let taken = find(&mut life, (root, b"c"));
    let apart = life.find_apart(a, b).unwrap();
    let below = life.find_apart(a, a).unwrap();
    let mut second = opened(volume("list-1k"), 705);
    let foreign = second.find((second.root(), b"empty")).unwrap();
    let volume = life.volume.as_mut().unwrap();
    let question = Question::Find {
        directory: volume.root(),
        name: b"new",
    };
    let begun = volume.scan(question).unwrap();
    let before = state(&life);
    let live = life.volume.as_ref().unwrap().scans.len();
    let volume = life.volume.as_mut().unwrap();

    let create = |scan| Create {
        scan,
        node: NewNode::File,
        mode: 0,
        uid: 0,
        gid: 0,
        reserve: Reserve::Keep,
        now,
    };
    for scan in [begun, empty_b, apart] {
        assert_eq!(volume.create(create(scan)), Err(WriteError::WrongScan));
    }
    assert_eq!(volume.create(create(named)), Err(WriteError::Exists));
    let link = |scan| Link {
        scan,
        file: handle,
        reserve: Reserve::Keep,
        now,
    };
    for scan in [begun, not_empty, below] {
        assert_eq!(volume.link(link(scan)), Err(WriteError::WrongScan));
    }

    let remove = |scan, empty| Remove {
        scan,
        empty,
        usage: Usage::InUse,
        now,
    };
    for (scan, empty, error) in [
        (begun, None, WriteError::WrongScan),
        (free, None, WriteError::NotFound),
        (directory, None, WriteError::IsDirectory),
        // Empty is another directory, or the scan had another question.
        (directory, Some(empty_b), WriteError::WrongScan),
        (directory, Some(apart), WriteError::WrongScan),
        (taken, Some(not_empty), WriteError::NotEmpty),
        // A file needs no such scan.
        (named, Some(empty_b), WriteError::WrongScan),
    ] {
        assert_eq!(volume.remove(remove(scan, empty)), Err(error));
    }
    let elsewhere_mounted = Err(WriteError::WrongVolume);
    for (scan, empty) in [(foreign, None), (named, Some(foreign))] {
        assert_eq!(volume.remove(remove(scan, empty)), elsewhere_mounted);
    }

    let rename = |from, to, [empty, ancestry]: [Option<ScanId>; 2]| Rename {
        from,
        to,
        empty,
        ancestry,
        usage: Usage::InUse,
        reserve: Reserve::Keep,
        now,
    };
    let wrong = WriteError::WrongScan;
    for (change, error) in [
        (rename(free, elsewhere, [None; 2]), WriteError::NotFound),
        (rename(begun, elsewhere, [None; 2]), wrong),
        (rename(named, begun, [None; 2]), wrong),
        (rename(empty_b, elsewhere, [None; 2]), wrong),
        (rename(named, other, [None; 2]), WriteError::IsDirectory),
        (
            rename(directory, named, [None; 2]),
            WriteError::NotDirectory,
        ),
        // A directory needs a scan of the one that it replaces.
        (rename(directory, other, [None; 2]), wrong),
        (rename(directory, other, [Some(not_empty), None]), wrong),
        (
            rename(directory, taken, [Some(not_empty), None]),
            WriteError::NotEmpty,
        ),
        // And one of the way to the root, for the right directories.
        (rename(directory, elsewhere, [None; 2]), wrong),
        (rename(directory, elsewhere, [None, Some(below)]), wrong),
        (rename(directory, free, [None, Some(apart)]), wrong),
        (
            rename(directory, free, [None, Some(below)]),
            WriteError::BelowItself,
        ),
        // Scans that nothing asks for.
        (rename(named, elsewhere, [Some(empty_b), None]), wrong),
        (rename(named, elsewhere, [None, Some(apart)]), wrong),
        (
            rename(directory, other, [Some(empty_b), Some(apart)]),
            wrong,
        ),
        // Two names of one file need none either.
        (rename(named, named, [Some(empty_b), None]), wrong),
        (rename(named, named, [None, Some(apart)]), wrong),
        (
            rename(named, named, [Some(foreign), None]),
            WriteError::WrongVolume,
        ),
        (
            rename(named, elsewhere, [None, Some(foreign)]),
            WriteError::WrongVolume,
        ),
    ] {
        assert_eq!(volume.rename(change), Err(error), "{change:?}");
    }

    assert_eq!(volume.scans.len(), live);
    assert_eq!(state(&life), before);
    // The right ones work after all this.
    let volume = life.volume.as_mut().unwrap();
    let change = rename(directory, elsewhere, [None, Some(apart)]);
    assert_eq!(volume.rename(change), Ok(None));
    assert_eq!(volume.continue_scan(begun), Err(WriteError::Stale));
    life.unmount().unwrap();
    walk(&life.drive.image()).unwrap();
}

/// A new link count for a file with one name. The names do not match it, so
/// nothing walks the volume.
fn with_links(image: &Image, names: &[(&str, u16)]) -> Image {
    let mut image = image.clone();
    let numbers: Vec<_> = names
        .iter()
        .map(|&(name, links)| (number_of(&image, name), links))
        .collect();
    for (number, links) in numbers {
        change_record(&mut image, number, |record| put16(record, 0x1a, links));
    }

    image
}

#[test]
fn a_file_has_65000_names_at_most() {
    let whole = volume("list-1k");
    let tree = walk(&whole).unwrap().tree;
    let image = with_links(&whole, &[("empty", 64_998), ("short", 65_001)]);
    let mut life = Life::with_tree(image.clone(), with_model(&tree, &image), 706);
    life.open().unwrap();
    let root = life.root();
    let [file, more] = ["empty", "short"].map(|name| life.planted_root(name));
    for name in [b"a", b"b"] {
        life.link((root, name), file).unwrap();
    }
    refused(&mut life, WriteError::TooManyLinks, |life| {
        life.link((root, b"c"), file)
    });
    refused(&mut life, WriteError::TooManyLinks, |life| {
        life.link((root, b"c"), more)
    });
    // Moving one adds none.
    life.rename([(root, b"a"), (root, b"c")], Usage::InUse)
        .unwrap();
    life.remove((root, b"b"), Usage::InUse).unwrap();
    life.link((root, b"b"), file).unwrap();
    let handle = life.handle(file);
    let inode = life.volume.as_mut().unwrap().inode(handle).unwrap();
    assert_eq!(inode.metadata.links, Some(65_000));
}

/// The model of a volume whose link counts were changed.
fn with_model(tree: &super::walk::Tree, image: &Image) -> super::walk::Tree {
    let layout = Layout::read(image);
    let mut tree = tree.clone();
    for (&number, node) in &mut tree.nodes {
        let node = alloc::rc::Rc::make_mut(node);
        node.links = le16(&layout.record(image, number), 0x1a);
    }

    tree
}

#[test]
fn a_directory_with_many_directories_loses_its_count() {
    const DIR_NLINK: u32 = 0x20;
    let mut whole = volume("file-4k");
    let mut life = opened(whole.clone(), 707);
    let root = life.root();
    let many = life.create((root, b"many"), NewNode::Directory).unwrap();
    life.create((many, b"old"), NewNode::Directory).unwrap();
    life.create((root, b"moved"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    whole = life.drive.image().flatten();
    let tree = walk(&whole).unwrap().tree;

    let links = |life: &mut Life| {
        let handle = life.handle(life.planted_root("many"));
        life.volume
            .as_mut()
            .unwrap()
            .inode(handle)
            .unwrap()
            .metadata
            .links
    };
    for has_feature in [true, false] {
        let mut image = with_links(&whole, &[("many", 64_999)]);
        change_superblock(&mut image, |sb| {
            let features = le32(sb, 0x64) & !DIR_NLINK;
            put32(sb, 0x64, features | if has_feature { DIR_NLINK } else { 0 });
        });
        let mut life = Life::with_tree(image.clone(), with_model(&tree, &image), 708);
        life.open().unwrap();
        let root = life.root();
        let many = life.planted_root("many");
        life.create((many, b"a"), NewNode::Directory).unwrap();
        assert_eq!(links(&mut life), Some(65_000));
        life.create((many, b"file"), NewNode::File).unwrap();
        let into: [At<'_>; 2] = [(root, b"moved"), (many, b"moved")];
        if !has_feature {
            refused(&mut life, WriteError::TooManyLinks, |life| {
                life.create((many, b"b"), NewNode::Directory)
            });
            refused(&mut life, WriteError::TooManyLinks, |life| {
                life.rename(into, Usage::InUse)
            });
            // In the place of another one there is room.
            life.rename([(root, b"moved"), (many, b"a")], Usage::InUse)
                .unwrap();
            assert_eq!(links(&mut life), Some(65_000));
            counts_down(&whole, &tree);
            continue;
        }

        life.rename(into, Usage::InUse).unwrap();
        // Without a count, and it stays so.
        assert_eq!(links(&mut life), None);
        life.create((many, b"b"), NewNode::Directory).unwrap();
        for name in [&b"a"[..], b"b", b"moved", b"old"] {
            life.remove((many, name), Usage::InUse).unwrap();
            assert_eq!(links(&mut life), None);
        }
        // Such a directory can go like any other.
        life.remove((many, b"file"), Usage::InUse).unwrap();
        life.remove((root, b"many"), Usage::InUse).unwrap();
        life.unmount().unwrap();
        life.open().unwrap();
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
    }
}

/// A directory with a count that is too high for Axiom loses directories, and
/// gets no more. One with a count of 1 is damaged without `dir_nlink`.
fn counts_down(image: &Image, tree: &super::walk::Tree) {
    const DIR_NLINK: u32 = 0x20;
    let with_count = |links| {
        let mut image = with_links(image, &[("many", links)]);
        change_superblock(&mut image, |sb| {
            let features = le32(sb, 0x64) & !DIR_NLINK;
            put32(sb, 0x64, features);
        });
        image
    };
    let image = with_count(65_002);
    let mut life = Life::with_tree(image.clone(), with_model(tree, &image), 721);
    life.open().unwrap();
    let many = life.planted_root("many");
    refused(&mut life, WriteError::TooManyLinks, |life| {
        life.create((many, b"b"), NewNode::Directory)
    });
    life.remove((many, b"old"), Usage::InUse).unwrap();
    assert_eq!(life.tree().nodes[&many.number.0].links, 65_001);
    life.create((many, b"file"), NewNode::File).unwrap();

    let image = with_count(1);
    for node in [NewNode::Directory, NewNode::File] {
        let mut life = Life::with_tree(image.clone(), with_model(tree, &image), 722);
        life.open().unwrap();
        let damage = WriteError::Corrupted(Corruption::Inode(many.number.0));
        assert_eq!(life.create((many, b"b"), node), Err(damage));
    }
}

/// Another parent changes the content of a directory, and another name does not.
#[test]
fn a_directory_with_journaled_data_keeps_its_parent() {
    const JOURNAL_DATA: u32 = 0x4000;
    let mut life = opened(volume("list-1k"), 724);
    let root = life.root();
    for name in [b"d", b"e"] {
        life.create((root, name), NewNode::Directory).unwrap();
    }
    life.unmount().unwrap();
    let mut image = life.drive.image().flatten();
    let number = number_of(&image, "d");
    change_record(&mut image, number, |record| {
        put32(record, 0x20, le32(record, 0x20) | JOURNAL_DATA);
    });
    let mut life = opened(image, 725);
    let other = life.planted_root("e");
    let unsupported = WriteError::Unsupported(Unsupported::InodeFlags(JOURNAL_DATA));
    refused(&mut life, unsupported, |life| {
        life.rename([(root, b"d"), (other, b"d")], Usage::InUse)
    });
    life.rename([(root, b"d"), (root, b"f")], Usage::InUse)
        .unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// The inode counts whole blocks and not sectors.
#[test]
fn a_directory_that_counts_blocks_grows() {
    let mut life = opened(volume("list-1k"), 726);
    let root = life.root();
    life.create((root, b"d"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    let mut image = life.drive.image().flatten();
    let number = number_of(&image, "d");
    change_record(&mut image, number, |record| {
        put32(record, 0x20, le32(record, 0x20) | HUGE);
        put32(record, 0x1c, 1);
    });
    let mut life = opened(image, 727);
    let [d, file] = ["d", "empty"].map(|name| life.planted_root(name));
    for number in 0..4 {
        life.link((d, &long_name(number)), file).unwrap();
    }
    assert_eq!(life.tree().nodes[&d.number.0].size, 2048);
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// A full block has no room for the new name, even without the old one.
#[test]
fn a_longer_name_makes_a_directory_grow() {
    for old in [&b"a"[..], b"b"] {
        let mut life = opened(volume("list-1k"), 723);
        let root = life.root();
        let d = life.create((root, b"d"), NewNode::Directory).unwrap();
        for name in [b"a", b"b"] {
            life.create((d, name), NewNode::File).unwrap();
        }
        let file = life.planted_root("empty");
        for number in 0..3 {
            life.link((d, &long_name(number)), file).unwrap();
        }
        let id = life.at((d, old)).unwrap();
        let free = |life: &Life| life.volume.as_ref().unwrap().stats().free_blocks;
        let before = free(&life);
        life.rename([(d, old), (d, &long_name(9))], Usage::InUse)
            .unwrap();
        assert_eq!(free(&life), before - 1);
        assert_eq!(life.at((d, &long_name(9))), Some(id));
        life.list(d).unwrap();
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
    }
}

/// The volume has no free inode.
#[test]
fn a_volume_without_inodes_refuses_only_new_files() {
    let mut life = opened(volume("list-1k"), 709);
    let root = life.root();
    let id = life.create((root, b"d"), NewNode::Directory).unwrap();
    let free = |life: &Life| life.volume.as_ref().unwrap().stats().free_inodes;
    let mut count = 0;
    while free(&life) > 0 {
        life.create((id, format!("{count}").as_bytes()), NewNode::File)
            .unwrap();
        count += 1;
    }
    for node in [NewNode::File, NewNode::Directory, NewNode::Symlink(b"x")] {
        refused(&mut life, WriteError::NoSpace, |life| {
            life.create((root, b"x"), node)
        });
    }
    let file = life.at((id, b"0")).unwrap();
    life.link((root, b"x"), file).unwrap();
    life.rename([(id, b"1"), (root, b"y")], Usage::InUse)
        .unwrap();
    let gone = life.remove((id, b"2"), Usage::Unused).unwrap().unwrap();
    // Its inode is free only after the last step.
    refused(&mut life, WriteError::NoSpace, |life| {
        life.create((root, b"z"), NewNode::File)
    });
    life.release(gone).unwrap();
    life.create((root, b"z"), NewNode::File).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// The records of a block, each with its start, length, and name.
fn records(life: &mut Life, id: InodeId) -> Vec<(usize, usize, Option<String>)> {
    let file = life.handle(id);
    let block = life.directory_blocks(file).unwrap().remove(0);
    let mut found = Vec::new();
    let mut at = 0;
    while at < block.len() - 12 {
        let length = usize::from(le16(&block, at + 4));
        let name = &block[at + 8..at + 8 + usize::from(block[at + 6])];
        let name = String::from_utf8(name.to_vec()).unwrap();
        found.push((at, length, (le32(&block, at) != 0).then_some(name)));
        at += length;
    }

    found
}

/// Where new names go: into the slack of a live record, into a removed first
/// record, and exactly into a gap of their size.
#[test]
fn a_new_name_takes_the_first_bytes_that_are_enough() {
    let mut life = opened(volume("list-1k"), 710);
    let root = life.root();
    let id = life.create((root, b"d"), NewNode::Directory).unwrap();
    let file = life.create((root, b"f"), NewNode::File).unwrap();
    let names = |life: &mut Life| {
        let found = records(life, id);
        found
            .into_iter()
            .skip(2)
            .map(|(at, length, name)| (at, length, name.unwrap_or_default()))
            .collect::<Vec<_>>()
    };
    let own = |entries: &[(usize, usize, &str)]| -> Vec<_> {
        let owned = |&(at, length, name): &(usize, usize, &str)| (at, length, name.into());
        entries.iter().map(owned).collect()
    };
    for name in [&b"aaaa"[..], b"bbbbb", b"c"] {
        life.link((id, name), file).unwrap();
    }
    let start = [(24, 12, "aaaa"), (36, 16, "bbbbb"), (52, 960, "c")];
    assert_eq!(names(&mut life), own(&start));
    // The record in front takes the bytes, and gives them to a name that fits.
    life.remove((id, b"bbbbb"), Usage::InUse).unwrap();
    let merged = [(24, 28, "aaaa"), (52, 960, "c")];
    assert_eq!(names(&mut life), own(&merged));
    life.link((id, b"too long!"), file).unwrap();
    life.link((id, b"8 bytes."), file).unwrap();
    let filled = [
        (24, 12, "aaaa"),
        (36, 16, "8 bytes."),
        (52, 12, "c"),
        (64, 948, "too long!"),
    ];
    assert_eq!(names(&mut life), own(&filled));

    // 1,012 bytes: three long names of 264, and one of 220 with 212 bytes.
    let other = life.create((root, b"e"), NewNode::Directory).unwrap();
    for number in 0..3 {
        life.link((other, &long_name(number)), file).unwrap();
    }
    let last = [b'z'; 188];
    let size = |life: &Life| life.tree().nodes[&other.number.0].size;
    life.link((other, &last), file).unwrap();
    assert_eq!(size(&life), 1024);
    // Not even one byte fits now. The new block begins with this name.
    life.link((other, b"q"), file).unwrap();
    life.link((other, b"r"), file).unwrap();
    assert_eq!(size(&life), 2048);
    life.remove((other, b"q"), Usage::InUse).unwrap();
    // Its record stays without an inode, too short for this name, and then it
    // is used again.
    life.link((other, b"longer"), file).unwrap();
    life.link((other, b"s"), file).unwrap();
    let handle = life.handle(other);
    let block = life.directory_blocks(handle).unwrap().remove(1);
    assert_eq!((le16(&block, 4), &block[8..9]), (12, &b"s"[..]));
    life.list(other).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// A volume with `/d/sub`, with one change to the block of a directory.
fn damaged(whole: &Image, name: &str, change: &dyn Fn(&mut [u8])) -> Image {
    let mut image = whole.clone();
    let layout = Layout::read(&image);
    let number = number_of(&image, name);
    let seed = layout.inode_seed(number, &layout.record(&image, number));
    let block = layout.blocks_of(&image, number)[0];
    image.edit(span(block * layout.block, layout.block), |bytes| {
        change(bytes);
        put_tail(bytes, seed);
    });

    image
}

/// Damage that a scan or a change finds. None of it is written over.
#[test]
fn a_damaged_directory_takes_no_change() {
    let mut life = opened(volume("list-1k"), 711);
    let root = life.root();
    let d = life.create((root, b"d"), NewNode::Directory).unwrap();
    let sub = life.create((d, b"sub"), NewNode::Directory).unwrap();
    let file = life.create((d, b"file"), NewNode::File).unwrap();
    life.unmount().unwrap();
    let whole = life.drive.image().flatten();
    let walked = walk(&whole).unwrap();
    // `.`, `..`, and `sub` have 12 bytes each.
    type Change<'a> = &'a dyn Fn(&mut [u8]);
    type Call = fn(&mut Life, InodeId) -> Result<(), WriteError>;
    let remove: Call = |life, d| life.remove((d, b"sub"), Usage::InUse).map(drop);
    let rename: Call = |life, d| {
        let root = life.root();
        life.rename([(d, b"sub"), (root, b"x")], Usage::InUse)
            .map(drop)
    };
    let inode = |id: InodeId| Corruption::Inode(id.number.0);
    let layout = Layout::read(&whole);
    let block = layout.blocks_of(&whole, sub.number.0)[0] as u64;
    let free = file.number.0 + 1;
    let wrong_type: Change<'_> = &|bytes| bytes[24 + 7] = 1;
    let free_inode: Change<'_> = &|bytes| put32(bytes, 24, free);
    let to_root: Change<'_> = &|bytes| put32(bytes, 12, 2);
    let to_itself: Change<'_> = &|bytes| put32(bytes, 12, sub.number.0);
    let to_file: Change<'_> = &|bytes| put32(bytes, 12, file.number.0);
    let cases: [(&str, &str, Change<'_>, Call, Corruption, bool); 6] = [
        ("type", "d", wrong_type, remove, inode(sub), false),
        (
            "free inode",
            "d",
            free_inode,
            remove,
            Corruption::Inode(free),
            false,
        ),
        // `..` names another directory than the one with the entry.
        ("wrong parent", "d/sub", to_root, remove, inode(sub), true),
        (
            "old parent",
            "d/sub",
            to_root,
            rename,
            Corruption::Directory(block),
            true,
        ),
        ("itself", "d/sub", to_itself, remove, inode(sub), true),
        ("a file", "d/sub", to_file, remove, inode(sub), true),
    ];
    for (what, name, change, call, damage, freezes) in cases {
        let image = damaged(&whole, name, change);
        let mut life = Life::damaged(&image, &walked, 712);
        life.open().unwrap();
        let error = call(&mut life, d).unwrap_err();
        let WriteError::Corrupted(found) = error else {
            panic!("{what}: {error:?}");
        };
        assert_eq!(found, damage, "{what}");
        let frozen = life.volume.as_ref().unwrap().waiting().frozen;
        assert_eq!(frozen, freezes.then_some(Cause::Corrupted(found)), "{what}");
        let after = life.drive.image();
        for (offset, _) in after.changes() {
            // Only the journal and the superblock have new bytes.
            let known = layout.log_place(offset).is_some() || (1024..2048).contains(&offset);
            assert!(
                known || after.bytes(offset, 512) == image.bytes(offset, 512),
                "{what}: {offset}"
            );
        }
    }
}

/// Counts of links that do not match the entries.
#[test]
fn a_wrong_count_of_directories_is_damage() {
    let mut life = opened(volume("file-1k"), 718);
    let root = life.root();
    let d = life.create((root, b"d"), NewNode::Directory).unwrap();
    let sub = life.create((d, b"sub"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    let whole = life.drive.image().flatten();
    let walked = walk(&whole).unwrap();
    for (name, links, id) in [("d/sub", 3, sub), ("d", 2, d)] {
        let image = with_links(&whole, &[(name, links)]);
        let mut life = Life::damaged(&image, &walked, 719);
        life.open().unwrap();
        let damage = Corruption::Inode(id.number.0);
        let error = life.remove((d, b"sub"), Usage::InUse).map(drop);
        assert_eq!(error, Err(WriteError::Corrupted(damage)), "{name}");
        let frozen = life.volume.as_ref().unwrap().waiting().frozen;
        assert_eq!(frozen, Some(Cause::Corrupted(damage)), "{name}");
    }
}

/// Two directories that name each other as the parent. No scan runs forever.
#[test]
fn a_ring_of_parents_is_damage() {
    let mut life = opened(volume("file-1k"), 713);
    let root = life.root();
    let mut ids = Vec::from([root]);
    for _ in 0..9 {
        let parent = ids[ids.len() - 1];
        ids.push(life.create((parent, b"d"), NewNode::Directory).unwrap());
    }
    let other = life.create((root, b"other"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    let whole = life.drive.image().flatten();
    let walked = walk(&whole).unwrap();
    // The parent of the first is one of those below it.
    for ring in 1..=9 {
        let back = ids[ring].number.0;
        let image = damaged(&whole, "d", &|bytes| put32(bytes, 12, back));
        let mut life = Life::damaged(&image, &walked, 714);
        life.open().unwrap();
        let [moved, target] = [other, ids[9]].map(|id| life.handle(id));
        let error = life.ask(Question::Ancestry { moved, target });
        assert!(
            matches!(error, Err(WriteError::Corrupted(Corruption::Inode(_)))),
            "{error:?}"
        );
        assert_eq!(life.volume.as_ref().unwrap().waiting().frozen, None);
    }

    // A parent that is a file.
    let file = number_of(&whole, "empty");
    let image = damaged(&whole, "d", &|bytes| put32(bytes, 12, file));
    let mut life = Life::damaged(&image, &walked, 714);
    life.open().unwrap();
    let [moved, target] = [other, ids[9]].map(|id| life.handle(id));
    let error = life.ask(Question::Ancestry { moved, target });
    let damage = WriteError::Corrupted(Corruption::Inode(file));
    assert_eq!(error.unwrap_err(), damage);
}

/// A block of a directory that lies in the journal, with sound bytes.
#[test]
fn a_directory_in_fixed_metadata_is_not_changed() {
    let mut life = opened(volume("list-1k"), 720);
    let root = life.root();
    let d = life.create((root, b"d"), NewNode::Directory).unwrap();
    life.create((d, b"sub"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    let whole = life.drive.image().flatten();
    let walked = walk(&whole).unwrap();
    let layout = Layout::read(&whole);
    let place = layout.journal[layout.journal.len() - 1];
    let block = layout.blocks_of(&whole, d.number.0)[0];
    let mut image = whole.clone();
    let bytes = whole.bytes(block * layout.block, layout.block);
    image.write(place * layout.block, &bytes);
    change_record(&mut image, d.number.0, |record| {
        put32(record, 0x3c, u32::try_from(place).unwrap());
    });
    // The same place behind the end, where the directory would grow.
    let mut behind = with_block_behind(&whole, 1);
    change_record(&mut behind, d.number.0, |record| {
        put32(record, 0x48, u32::try_from(place).unwrap());
    });
    type Call = fn(&mut Life, InodeId) -> Result<(), WriteError>;
    let cases: [(&Image, Call); 3] = [
        (&image, |life, d| {
            life.create((d, b"x"), NewNode::File).map(drop)
        }),
        (&image, |life, d| {
            life.remove((d, b"sub"), Usage::InUse).map(drop)
        }),
        (&behind, |life, d| {
            (0..9).try_for_each(|number| {
                let name = long_name(number);
                life.create((d, &name), NewNode::File).map(drop)
            })
        }),
    ];
    for (image, call) in cases {
        let mut life = Life::damaged(image, &walked, 721);
        life.open().unwrap();
        let error = call(&mut life, d).unwrap_err();
        assert!(matches!(error, WriteError::Corrupted(_)), "{error:?}");
        assert!(life.volume.as_ref().unwrap().waiting().frozen.is_some());
        let directory = life.handle(d);
        let inode = life.volume.as_mut().unwrap().inode(directory).unwrap();
        assert_eq!(inode.metadata.size, layout.block as u64);
        let at = (place * layout.block, layout.block);
        assert_eq!(
            life.drive.image().bytes(at.0, at.1),
            image.bytes(at.0, at.1)
        );
    }
}

/// Gives a directory a whole block behind its end, as `fallocate` of another
/// tool can. The length of its extent also tells whether it is written.
fn with_block_behind(whole: &Image, length: u16) -> Image {
    let mut image = whole.clone();
    let layout = Layout::read(&image);
    let number = number_of(&image, "d");
    let first = layout.blocks_of(&image, number)[0];
    let free = free_blocks(&image);
    let block = *free.iter().find(|&&block| block > first + 1).unwrap();
    image.write(block * layout.block, &vec![0xa5; layout.block]);
    change_record(&mut image, number, |record| {
        put16(record, 0x2a, 2);
        let entry = 0x28 + 24;
        put32(record, entry, 1);
        put16(record, entry + 4, length);
        put16(record, entry + 6, 0);
        put32(record, entry + 8, u32::try_from(block).unwrap());
        let units = u32::try_from(layout.block / 512 * 2).unwrap();
        put32(record, 0x1c, units);
    });
    settle(&mut image);

    image.flatten()
}

#[test]
fn a_directory_uses_a_block_behind_its_end() {
    let mut life = opened(volume("list-1k"), 715);
    let root = life.root();
    life.create((root, b"d"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    let whole = life.drive.image().flatten();
    for length in [1, 32769] {
        let mut life = opened(with_block_behind(&whole, length), 716);
        let root = life.root();
        let d = life.planted_root("d");
        let file = life.planted_root("empty");
        let free = |life: &Life| life.volume.as_ref().unwrap().stats().free_blocks;
        let before = free(&life);
        // The block is not free, so the reserve does not matter.
        let reserved = life.volume.as_ref().unwrap().reserved_blocks;
        life.volume.as_mut().unwrap().reserved_blocks = before + 1;
        for number in 0..6 {
            life.link((d, &long_name(number)), file).unwrap();
        }
        assert_eq!(free(&life), before);
        refused(&mut life, WriteError::NoSpace, |life| {
            life.link((d, &long_name(6)), file)
        });
        life.volume.as_mut().unwrap().reserved_blocks = reserved;
        life.link((d, &long_name(6)), file).unwrap();
        assert_eq!(free(&life), before - 1);
        life.list(d).unwrap();
        assert_eq!(life.at((root, b"d")), Some(d));
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
    }
}

/// The root of the tree has four entries, and the last one has two unwritten
/// blocks behind the end. To use one takes a node, and that can come from the
/// reserve.
#[test]
fn a_node_for_a_block_behind_the_end_can_take_the_reserve() {
    let mut life = opened(volume("list-1k"), 728);
    let root = life.root();
    let d = life.create((root, b"d"), NewNode::Directory).unwrap();
    life.unmount().unwrap();
    let mut image = life.drive.image().flatten();
    let layout = Layout::read(&image);
    let free = free_blocks(&image);
    let start = layout.blocks_of(&image, d.number.0)[0] + 1;
    let far: Vec<_> = free
        .windows(2)
        .filter(|pair| pair[0] > start && pair[1] == pair[0] + 1)
        .step_by(3)
        .take(3)
        .map(|pair| pair[0])
        .collect();
    change_record(&mut image, d.number.0, |record| {
        put16(record, 0x2a, 4);
        for (index, (&block, length)) in far.iter().zip([32769, 32769, 32770]).enumerate() {
            let entry = 0x28 + 24 + 12 * index;
            put32(record, entry, 1 + u32::try_from(index).unwrap());
            put16(record, entry + 4, length);
            put16(record, entry + 6, 0);
            put32(record, entry + 8, u32::try_from(block).unwrap());
        }
        let units = u32::try_from(layout.block / 512 * 5).unwrap();
        put32(record, 0x1c, units);
    });
    settle(&mut image);

    let mut life = opened(image.flatten(), 729);
    let file = life.planted_root("empty");
    let free = |life: &Life| life.volume.as_ref().unwrap().stats().free_blocks;
    let before = free(&life);
    life.volume.as_mut().unwrap().reserved_blocks = before + 1;
    for number in 0..10 {
        life.link((d, &long_name(number)), file).unwrap();
    }
    assert_eq!(free(&life), before - 1);
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// A file without a name takes none, and neither does a directory.
#[test]
fn what_lost_its_last_name_takes_no_new_one() {
    let mut life = opened(volume("list-4k"), 717);
    let root = life.root();
    let file = life.create((root, b"f"), NewNode::File).unwrap();
    let directory = life.create((root, b"d"), NewNode::Directory).unwrap();
    for name in [b"f", b"d"] {
        life.remove((root, name), Usage::InUse).unwrap();
    }
    refused(&mut life, WriteError::NotFound, |life| {
        life.link((root, b"x"), file)
    });
    for node in [NewNode::File, NewNode::Directory] {
        refused(&mut life, WriteError::NotFound, |life| {
            life.create((directory, b"x"), node)
        });
    }
    let other = life.planted_root("empty");
    refused(&mut life, WriteError::NotFound, |life| {
        life.link((directory, b"x"), other)
    });
    refused(&mut life, WriteError::NotFound, |life| {
        life.rename([(root, b"empty"), (directory, b"x")], Usage::InUse)
    });
    // It can still be listed, and has only its two entries.
    let handle = life.handle(directory);
    let answer = life.ask(Question::Empty { directory: handle }).unwrap().1;
    assert_eq!(answer, Answer::Empty);
    // No way leads from it to the root, which is no damage.
    let moved = life.create((root, b"moved"), NewNode::Directory).unwrap();
    let ends = [life.handle(moved), handle];
    for [moved, target] in [ends, [ends[1], ends[0]]] {
        let way = life.ask(Question::Ancestry { moved, target });
        assert_eq!(way.map(drop), Err(WriteError::NotFound));
    }
    for id in [file, directory] {
        while life.release(id).unwrap() == super::super::volume::Progress::More {}
        let gone = life.handle(id);
        let volume = life.volume.as_mut().unwrap();
        assert_eq!(volume.inode(gone).map(drop), Err(WriteError::Stale));
        assert_eq!(volume.handle(id.number).map(drop), Err(WriteError::Stale));
    }
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

#[test]
fn reads_check_their_kind_of_file() {
    let mut life = opened(volume("file-4k"), 718);
    let root = life.root();
    let file = life.planted_root("empty");
    let link = life
        .create((root, b"l"), NewNode::Symlink(&[b't'; 70]))
        .unwrap();
    let [root, file, link] = [root, file, link].map(|id| life.handle(id));
    let volume = life.volume.as_mut().unwrap();
    let start = volume.inode(root).unwrap().dir_position(0);
    let mut buffer = [0; 80];
    assert_eq!(
        volume.read_dir(file, start).map(drop),
        Err(WriteError::NotDirectory)
    );
    assert_eq!(
        volume.lookup((root, b"a/b"), start).map(drop),
        Err(WriteError::InvalidName)
    );
    assert_eq!(
        volume.read_link(root, &mut buffer),
        Err(WriteError::NotSymlink)
    );
    assert_eq!(
        volume.read_link(link, &mut buffer[..69]),
        Err(WriteError::BufferTooSmall { needed: 70 })
    );
    assert_eq!(volume.read_link(link, &mut buffer), Ok(70));
    let now = Timestamp {
        seconds: 1 << 34,
        nanoseconds: 0,
    };
    assert_eq!(volume.drop_index(root, now), Err(WriteError::InvalidTime));
}
