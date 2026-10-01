//! `test-fat`: the read-only FAT32 volume at `/disk` (M14), through file
//! syscalls from ring 3 (the syscall proxy, holding a root handle).
//!
//! - **Listing and stat:** the disk's root lists the fixture in disk order,
//!   and sizes match.
//! - **Reads:** `big.bin` (196 clusters) and the fragmented file read back
//!   exactly in 1,000-byte syscalls; windows across cluster boundaries are
//!   exact. Block requests per read syscall are counted.
//! - **Names:** lookup ignores case; the over-long name is reachable by its
//!   8.3 alias; a `/disk` directory handle confines paths beneath it.
//! - **Read-only:** every mutation is `Unsupported`; the mount point cannot
//!   be removed or renamed.
//! - **Programs:** `/disk/bin/hello` spawns and exits 42.
//! - **Device errors:** a failed device turns reads into `Io`, and reads
//!   work again after re-initialization.
//! - **Leaks:** every count, including the disk's pins, returns to its
//!   baseline.

use abi::fs::{CREATE, DIRECTORY, NodeKind, SEEK_SET};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, Rights};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;
use mkdatadisk::fat;

use crate::console::println;
use crate::devices::block;
use crate::filesystem;
use crate::objects;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// Bytes per read syscall in the bulk reads.
const CHUNK: usize = 1000;

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("fat: {name} ok");
    }
}

fn names(list: &[(String, NodeKind)]) -> Vec<&str> {
    list.iter().map(|(name, _)| name.as_str()).collect()
}

/// Reads a whole file in `CHUNK`-byte syscalls; returns its bytes and the
/// most block requests any one syscall made.
fn read_file(p: &mut Proxy, dir: Handle, path: &str) -> Result<(Vec<u8>, u64), AxiomError> {
    let file = p.open(dir, path, READ)?;
    let mut bytes = Vec::new();
    let mut most = 0;
    loop {
        let before = filesystem::disk_usage().map_or(0, |usage| usage.requests);
        let piece = p.read_file(file, DATA, CHUNK);
        let after = filesystem::disk_usage().map_or(0, |usage| usage.requests);
        most = most.max(after - before);
        match piece {
            Ok(piece) if piece.is_empty() => break,
            Ok(piece) => bytes.extend_from_slice(&piece),
            Err(error) => {
                p.close(file).expect("close");
                return Err(error);
            }
        }
    }
    p.close(file).expect("close");
    Ok((bytes, most))
}

pub fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let usage = filesystem::disk_usage().expect("the disk is mounted");
    assert_eq!(usage.pins, 0);
    let baseline = counts();
    let (mut p, handles) = Proxy::new(&[
        (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
        (boot.console, Rights::WRITE | Rights::DUPLICATE),
    ]);
    let (root, console) = (handles[0], handles[1]);
    let mut c = Checks { passed: 0 };

    listing(&mut c, &mut p, root);
    reads(&mut c, &mut p, root);
    names_and_bases(&mut c, &mut p, root);
    read_only(&mut c, &mut p, root);

    // A program on the disk runs like one in /bin.
    let hello = p
        .open(root, "disk/bin/hello", READ)
        .expect("open disk/bin/hello");
    let child = p
        .spawn(hello, &[(console, Rights::WRITE)], b"")
        .expect("spawn from disk");
    p.close(hello).expect("close");
    c.expect(
        "a program spawned from the disk exits 42",
        p.wait(child),
        Ok(ExitStatus::Exited(42)),
    );
    p.close(child).expect("close child");

    device_errors(&mut c, &mut p, root);

    drop(p);
    c.expect("every count is back at its baseline", counts(), baseline);
    filesystem::check().expect("consistent RAM tree");
    println!("test fat: {} checks passed", c.passed);
}

fn listing(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let disk = p.open(root, "disk", READ | DIRECTORY).expect("open /disk");
    let listed = p.list(disk).expect("list /disk");
    c.expect(
        "/disk lists the fixture in disk order",
        names(&listed),
        fat::ROOT.to_vec(),
    );
    c.expect(
        "kinds come from the directory entries",
        listed
            .iter()
            .filter(|(_, kind)| *kind == NodeKind::Directory)
            .count(),
        3,
    );
    c.expect(
        "stat of /disk counts its entries",
        p.stat(disk).map(|s| s.size),
        Ok(10),
    );
    let hello = p.open(root, "disk/hello.txt", READ).expect("open hello");
    c.expect(
        "stat of a file gives its size",
        p.stat(hello).map(|s| (s.kind, s.size)),
        Ok((NodeKind::File, fat::HELLO.len() as u64)),
    );
    c.expect(
        "the RAM root lists the mount point",
        p.list(root).map(|l| names(&l).contains(&"disk")),
        Ok(true),
    );
    p.close(hello).expect("close");
    p.close(disk).expect("close");
}

fn reads(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let (hello, _) = read_file(p, root, "disk/hello.txt").expect("read hello");
    c.expect("hello.txt reads exactly", hello, fat::HELLO.to_vec());
    let (big, most) = read_file(p, root, "disk/big.bin").expect("read big");
    let expected: Vec<u8> = (0..fat::BIG_LEN)
        .map(|i| fat::pattern(fat::BIG_SEED, i))
        .collect();
    c.expect(
        "big.bin (196 clusters) reads exactly in 1,000-byte syscalls",
        big == expected,
        true,
    );
    c.expect(
        "no sequential read syscall made more than 4 block requests",
        most <= 4,
        true,
    );
    println!("fat: sequential reads made at most {most} block requests per syscall");
    let (fragmented, _) = read_file(p, root, "disk/fragmented.bin").expect("read fragmented");
    let expected: Vec<u8> = (0..2 * fat::FRAGMENT_HALF).map(fat::fragmented).collect();
    c.expect(
        "a fragmented file reads exactly",
        fragmented == expected,
        true,
    );
    let (empty, _) = read_file(p, root, "disk/empty.txt").expect("read empty");
    c.expect("an empty file reads nothing", empty.len(), 0);

    // Windows across cluster boundaries, from both directions.
    let file = p.open(root, "disk/big.bin", READ).expect("open big");
    for (offset, len) in [
        (510usize, 4usize),
        (4095, 3),
        (60_000, 1024),
        (512, 512),
        (99_997, 10),
    ] {
        p.seek(file, offset as i64, SEEK_SET).expect("seek");
        let got = p.read_file(file, DATA, len).expect("read window");
        let end = (offset + len).min(fat::BIG_LEN);
        let want: Vec<u8> = (offset..end)
            .map(|i| fat::pattern(fat::BIG_SEED, i))
            .collect();
        c.expect(
            &alloc::format!("bytes {offset}..{end} are exact"),
            got,
            want,
        );
    }
    c.expect(
        "a read at the end returns nothing",
        p.read_file(file, DATA, 16).map(|b| b.len()),
        Ok(0),
    );
    p.close(file).expect("close");
}

fn names_and_bases(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let read = |p: &mut Proxy, dir, path: &str| read_file(p, dir, path).map(|(bytes, _)| bytes);
    c.expect(
        "lookup on the disk ignores case",
        read(p, root, "disk/HELLO.TXT"),
        Ok(fat::HELLO.to_vec()),
    );
    c.expect(
        "the RAM mount point does not",
        p.open(root, "DISK/hello.txt", READ),
        Err(AxiomError::NotFound),
    );
    c.expect(
        "`..` inside the disk resolves lexically",
        read(p, root, "disk/notes/../hello.txt"),
        Ok(fat::HELLO.to_vec()),
    );
    c.expect(
        "the over-long name is reachable by its 8.3 alias",
        read(p, root, &alloc::format!("disk/{}", fat::LONG_ALIAS)),
        Ok(fat::LONG.to_vec()),
    );
    c.expect(
        "but not by the name the VFS cannot hold",
        p.open(root, &alloc::format!("disk/{}", fat::LONG_NAME), READ),
        Err(AxiomError::InvalidPath),
    );
    c.expect(
        "nested directories resolve",
        read(p, root, "disk/docs/deep/path.txt"),
        Ok(fat::DEEP.to_vec()),
    );
    let disk = p.open(root, "disk", READ | DIRECTORY).expect("open /disk");
    c.expect(
        "a /disk handle is a base for paths",
        read(p, disk, "notes/todo.txt"),
        Ok(fat::TODO.to_vec()),
    );
    c.expect(
        "paths cannot climb out of it",
        p.open(disk, "../bin/sh", READ),
        Err(AxiomError::InvalidPath),
    );
    c.expect(
        "a missing name is NotFound",
        p.open(disk, "nope.txt", READ),
        Err(AxiomError::NotFound),
    );
    c.expect(
        "a file inside a path is NotDirectory",
        p.open(disk, "hello.txt/x", READ),
        Err(AxiomError::NotDirectory),
    );
    p.close(disk).expect("close");
}

fn read_only(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let unsupported = Err(AxiomError::Unsupported);
    c.expect(
        "creating a file on the disk is Unsupported",
        p.open(root, "disk/new.txt", CREATE | READ | WRITE)
            .map(|_| ()),
        unsupported,
    );
    let file = p
        .open(root, "disk/hello.txt", READ | WRITE)
        .expect("open with WRITE");
    c.expect(
        "writing a disk file is Unsupported",
        p.write_file(file, DATA, b"x").map(|_| ()),
        unsupported,
    );
    c.expect(
        "truncating a disk file is Unsupported",
        p.truncate(file, 0),
        unsupported,
    );
    p.close(file).expect("close");
    c.expect(
        "mkdir on the disk is Unsupported",
        p.mkdir(root, "disk/x"),
        unsupported,
    );
    c.expect(
        "unlink on the disk is Unsupported",
        p.unlink(root, "disk/hello.txt"),
        unsupported,
    );
    c.expect(
        "rmdir on the disk is Unsupported",
        p.rmdir(root, "disk/notes"),
        unsupported,
    );
    c.expect(
        "rename within the disk is Unsupported",
        p.rename(root, "disk/hello.txt", "disk/h.txt"),
        unsupported,
    );
    c.expect(
        "rename across volumes is Unsupported",
        p.rename(root, "disk/hello.txt", "moved.txt"),
        unsupported,
    );
    c.expect(
        "the mount point cannot be removed",
        p.rmdir(root, "disk"),
        Err(AxiomError::Busy),
    );
    c.expect(
        "or renamed",
        p.rename(root, "disk", "elsewhere"),
        Err(AxiomError::Busy),
    );
    c.expect(
        "or replaced",
        p.mkdir(root, "disk"),
        Err(AxiomError::AlreadyExists),
    );
    let (hello, _) = read_file(p, root, "disk/hello.txt").expect("reread");
    c.expect(
        "the refused operations changed nothing",
        hello,
        fat::HELLO.to_vec(),
    );
}

fn device_errors(c: &mut Checks, p: &mut Proxy, root: Handle) {
    // Open before the failure; the read after it must reach the device.
    let pinned = p
        .open(root, "disk/notes", READ | DIRECTORY)
        .expect("open notes");
    let file = p.open(root, "disk/big.bin", READ).expect("open big");
    p.seek(file, 80_000, SEEK_SET).expect("seek");
    c.expect(
        "a lost request times out",
        block::faulty_read(0, virtio_blk::Fault::NoNotify),
        Err(block::BlockError::Driver(virtio_blk::Error::Timeout)),
    );
    c.expect(
        "reading an uncached sector from the failed device is Io",
        p.read_file(file, DATA, 64),
        Err(AxiomError::Io),
    );
    block::reinitialize().expect("reinitialize");
    let got = p.read_file(file, DATA, 8).expect("read after recovery");
    let want: Vec<u8> = (80_000..80_008)
        .map(|i| fat::pattern(fat::BIG_SEED, i))
        .collect();
    c.expect("after re-initialization the same read is exact", got, want);
    p.close(file).expect("close");
    p.close(pinned).expect("close");
    c.expect(
        "no disk node is still pinned",
        filesystem::disk_usage().map(|u| u.pins),
        Some(0),
    );
}
