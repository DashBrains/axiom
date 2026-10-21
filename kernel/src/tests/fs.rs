//! `test-fs`: the RAM file system through file syscalls from ring 3.
//!
//! Through the syscall proxy, a process holding only a delegated root
//! directory handle:
//! - creates directories and files;
//! - writes across user-page, kernel-buffer, and block boundaries;
//! - seeks and reads back identical bytes;
//! - truncates, lists, appends, and shares offsets between duplicates;
//! - renames, and unlinks a file while it is open;
//! - closes everything.
//!
//! Closing the last handle reclaims each open-file description, and every
//! count returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::fs::{APPEND, CREATE, DIRECTORY, EXCLUSIVE, NodeKind, SEEK_CURRENT, SEEK_END, SEEK_SET};
use abi::{AxiomError, ObjectKind, Rights, user};
use alloc::string::String;
use alloc::vec::Vec;

use crate::console::println;
use crate::filesystem;
use crate::objects;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy, pattern};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
/// Bytes written: over two block boundaries (4096, 8192).
const LENGTH: usize = 9000;
/// Write size per syscall: under the 1024-byte limit, uneven so chunks
/// straddle block boundaries.
const CHUNK: usize = 1000;

fn files_live() -> usize {
    objects::stats().live(ObjectKind::File)
}

fn entries(list: &[(String, NodeKind)]) -> Vec<(&str, NodeKind)> {
    list.iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect()
}

pub(super) fn run() {
    let root = objects::boot_handles().expect("boot handles").root;
    let baseline = counts();
    let data_at_start = filesystem::usage().expect("fs usage").data_bytes;
    let (mut p, handles) = Proxy::new(&[(root, Rights::READ | Rights::WRITE | Rights::DUPLICATE)]);
    let dir = handles[0];

    // Directories and a file.
    p.mkdir(dir, "docs").expect("mkdir docs");
    p.mkdir(dir, "/docs/sub/").expect("mkdir docs/sub");
    let file = p
        .open(
            dir,
            "docs/notes.txt",
            CREATE | EXCLUSIVE | READ | WRITE | DUP,
        )
        .expect("create notes.txt");
    println!("fs: created docs, docs/sub, and docs/notes.txt");

    // Write from a user buffer that starts 96 bytes before a page boundary,
    // so each chunk crosses user pages, and the file crosses blocks.
    let data = pattern(LENGTH, 5);
    let source = DATA + user::PAGE_SIZE - 96;
    for chunk in data.chunks(CHUNK) {
        assert_eq!(p.write_file(file, source, chunk), Ok(chunk.len() as u64));
    }
    let stat = p.stat(file).expect("stat");
    assert_eq!((stat.kind, stat.size), (NodeKind::File, LENGTH as u64));
    assert_eq!(p.seek(file, 0, SEEK_CURRENT), Ok(LENGTH as u64));
    println!("fs: wrote {LENGTH} bytes in {CHUNK}-byte writes across page and block boundaries");

    // Seek back and read it all in uneven pieces.
    assert_eq!(p.seek(file, 0, SEEK_SET), Ok(0));
    let mut back = Vec::new();
    loop {
        let piece = p.read_file(file, DATA + 4000, 700).expect("read");
        if piece.is_empty() {
            break;
        }
        back.extend_from_slice(&piece);
    }
    assert!(back == data, "read-back differs");

    // A read straddling a block boundary, and seeks from each origin.
    assert_eq!(p.seek(file, 4090, SEEK_SET), Ok(4090));
    assert_eq!(p.read_file(file, DATA, 12).expect("read"), data[4090..4102]);
    assert_eq!(p.seek(file, -10, SEEK_END), Ok(LENGTH as u64 - 10));
    assert_eq!(p.seek(file, 4, SEEK_CURRENT), Ok(LENGTH as u64 - 6));
    assert_eq!(
        p.read_file(file, DATA, 100).expect("read"),
        data[LENGTH - 6..]
    );
    assert_eq!(p.read_file(file, DATA, 100).expect("read at end"), []);
    assert_eq!(p.seek(file, -1, SEEK_SET), Err(AxiomError::InvalidArgument));
    println!("fs: seek and read returned identical bytes, including across a block boundary");

    // Truncate down, then up: the regained bytes are zero.
    p.truncate(file, 5000).expect("truncate down");
    assert_eq!(p.stat(file).expect("stat").size, 5000);
    p.truncate(file, 6000).expect("truncate up");
    assert_eq!(p.seek(file, 4990, SEEK_SET), Ok(4990));
    let tail = p.read_file(file, DATA, 100).expect("read");
    assert_eq!(tail.len(), 100);
    assert_eq!(tail[..10], data[4990..5000]);
    assert!(tail[10..].iter().all(|&byte| byte == 0));

    // A write past the end leaves a hole that reads as zero.
    assert_eq!(p.seek(file, 20000, SEEK_SET), Ok(20000));
    assert_eq!(p.write_file(file, DATA, b"tail"), Ok(4));
    assert_eq!(p.stat(file).expect("stat").size, 20004);
    assert_eq!(p.seek(file, 12000, SEEK_SET), Ok(12000));
    assert!(
        p.read_file(file, DATA, 1000)
            .expect("read hole")
            .iter()
            .all(|&byte| byte == 0)
    );
    let usage = filesystem::usage().expect("fs usage");
    assert_eq!(
        usage.data_bytes - data_at_start,
        3 * vfs::BLOCK_SIZE as u64,
        "the hole has no blocks"
    );
    println!(
        "fs: truncate shrank and extended with zeros; a hole after a sparse write reads as zero"
    );

    // Listing, in name order.
    assert_eq!(
        entries(&p.list(dir).expect("list root")),
        [
            ("bin", NodeKind::Directory),
            ("disk", NodeKind::Directory),
            ("docs", NodeKind::Directory)
        ]
    );
    let docs = p.open(dir, "docs", READ | DIRECTORY).expect("open docs");
    assert_eq!(
        entries(&p.list(docs).expect("list docs")),
        [("notes.txt", NodeKind::File), ("sub", NodeKind::Directory)]
    );
    assert_eq!(p.stat(docs).expect("stat docs").size, 2);
    println!("fs: listed / and docs in name order");

    // Descriptions: an appender, a duplicate sharing the offset, and a
    // second open with its own offset.
    let appender = p
        .open(dir, "docs/notes.txt", WRITE | APPEND)
        .expect("open append");
    assert_eq!(p.seek(appender, 0, SEEK_SET), Ok(0));
    assert_eq!(p.write_file(appender, DATA, b"!!"), Ok(2));
    assert_eq!(p.stat(file).expect("stat").size, 20006);
    let duplicate = p.duplicate(file, Rights::READ).expect("duplicate");
    let other = p.open(dir, "docs/notes.txt", READ).expect("second open");
    assert_eq!(p.seek(file, 0, SEEK_SET), Ok(0));
    assert_eq!(p.read_file(duplicate, DATA, 8).expect("read"), data[..8]);
    assert_eq!(
        p.seek(file, 0, SEEK_CURRENT),
        Ok(8),
        "duplicates share the offset"
    );
    assert_eq!(
        p.seek(other, 0, SEEK_CURRENT),
        Ok(0),
        "a second open has its own"
    );
    assert_eq!(files_live(), 3, "file + duplicate share one description");
    println!("fs: append wrote at the end; a duplicate shares the offset; a second open does not");

    // Rename, then unlink while open: the handles keep the data.
    p.rename(dir, "docs/notes.txt", "docs/sub/moved.txt")
        .expect("rename");
    assert_eq!(
        p.open(dir, "docs/notes.txt", READ),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        entries(&p.list(docs).expect("list docs")),
        [("sub", NodeKind::Directory)]
    );
    let nodes_before = filesystem::usage().expect("usage").nodes;
    p.unlink(dir, "docs/sub/moved.txt").expect("unlink");
    assert_eq!(
        filesystem::usage().expect("usage").nodes,
        nodes_before,
        "still open"
    );
    assert_eq!(p.seek(other, 0, SEEK_SET), Ok(0));
    assert_eq!(p.read_file(other, DATA, 16).expect("read"), data[..16]);
    println!("fs: renamed into docs/sub; an unlinked file stays readable while open");

    // Closing handles: each description is reclaimed with its last handle,
    // and the unlinked node with its last description.
    p.close(file).expect("close file");
    assert_eq!(files_live(), 3, "the duplicate still holds the description");
    p.close(duplicate).expect("close duplicate");
    assert_eq!(files_live(), 2);
    p.close(appender).expect("close appender");
    assert_eq!(files_live(), 1);
    assert_eq!(filesystem::usage().expect("usage").nodes, nodes_before);
    p.close(other).expect("close other");
    assert_eq!(files_live(), 0);
    assert_eq!(filesystem::usage().expect("usage").nodes, nodes_before - 1);
    assert_eq!(p.close(other), Err(AxiomError::InvalidHandle));
    println!("fs: closing the last handle reclaimed each description, then the unlinked file");

    p.rmdir(dir, "docs/sub").expect("rmdir sub");
    assert_eq!(p.rmdir(dir, "docs"), Ok(()), "open but empty");
    p.close(docs).expect("close docs");
    filesystem::check().expect("consistent tree");
    drop(p);
    assert_eq!(counts(), baseline, "every count back at baseline");
    println!("test fs: ok, tree consistent and counts at baseline");
}
