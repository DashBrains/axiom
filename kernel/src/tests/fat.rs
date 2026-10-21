//! `test-fat`: the read-only FAT32 volume at `/disk`, through file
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

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::fs::{CREATE, DIRECTORY, NodeKind, SEEK_SET};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, Rights};
use alloc::string::String;
use alloc::vec::Vec;
use mkdatadisk::fat;

use crate::console::println;
use crate::devices::block;
use crate::filesystem;
use crate::objects;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// Bytes per read syscall in the bulk reads.
const CHUNK: usize = 1000;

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

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let usage = filesystem::disk_usage().expect("the disk is mounted");
    assert_eq!(usage.pins, 0);

    let baseline = counts();
    let (mut p, handles) = Proxy::new(&[
        (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
        (boot.console, Rights::WRITE | Rights::DUPLICATE),
    ]);
    let (root, console) = (handles[0], handles[1]);
    let mut c = Checks::new("fat");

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

    c.check("a program spawned from the disk exits 42")
        .equals(p.wait(child), Ok(ExitStatus::Exited(42)));
    p.close(child).expect("close child");

    device_errors(&mut c, &mut p, root);

    drop(p);

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);

    filesystem::check().expect("consistent RAM tree");
    c.finish();
}

fn listing(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let disk = p.open(root, "disk", READ | DIRECTORY).expect("open /disk");
    let listed = p.list(disk).expect("list /disk");

    c.check("/disk lists the fixture in disk order")
        .equals(names(&listed), fat::ROOT.to_vec());
    c.check("kinds come from the directory entries").equals(
        listed
            .iter()
            .filter(|(_, kind)| *kind == NodeKind::Directory)
            .count(),
        3,
    );
    c.check("stat of /disk counts its entries")
        .equals(p.stat(disk).map(|s| s.size), Ok(10));

    let hello = p.open(root, "disk/hello.txt", READ).expect("open hello");
    c.check("stat of a file gives its size").equals(
        p.stat(hello).map(|s| (s.kind, s.size)),
        Ok((NodeKind::File, fat::HELLO.len() as u64)),
    );
    c.check("the RAM root lists the mount point")
        .equals(p.list(root).map(|l| names(&l).contains(&"disk")), Ok(true));

    p.close(hello).expect("close");
    p.close(disk).expect("close");
}

fn reads(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let (hello, _) = read_file(p, root, "disk/hello.txt").expect("read hello");
    c.check("hello.txt reads exactly")
        .equals(hello, fat::HELLO.to_vec());

    let (big, most) = read_file(p, root, "disk/big.bin").expect("read big");
    let expected: Vec<u8> = (0..fat::BIG_LEN)
        .map(|i| fat::pattern(fat::BIG_SEED, i))
        .collect();
    c.check("big.bin (196 clusters) reads exactly in 1,000-byte syscalls")
        .equals(big == expected, true);
    c.check("no sequential read syscall made more than 4 block requests")
        .equals(most <= 4, true);
    println!("fat: sequential reads made at most {most} block requests per syscall");

    let (fragmented, _) = read_file(p, root, "disk/fragmented.bin").expect("read fragmented");
    let expected: Vec<u8> = (0..2 * fat::FRAGMENT_HALF).map(fat::fragmented).collect();
    c.check("a fragmented file reads exactly")
        .equals(fragmented == expected, true);

    let (empty, _) = read_file(p, root, "disk/empty.txt").expect("read empty");
    c.check("an empty file reads nothing")
        .equals(empty.len(), 0);

    // Windows across cluster boundaries, from both directions.
    let file = p.open(root, "disk/big.bin", READ).expect("open big");
    for (offset, len) in [
        (510usize, 4usize),
        (4095, 3),
        (60_000, 1024),
        (512, 512),
        (99_997, 10),
    ] {
        p.seek(
            file,
            i64::try_from(offset).expect("a small offset"),
            SEEK_SET,
        )
        .expect("seek");
        let got = p.read_file(file, DATA, len).expect("read window");
        let end = (offset + len).min(fat::BIG_LEN);
        let want: Vec<u8> = (offset..end)
            .map(|i| fat::pattern(fat::BIG_SEED, i))
            .collect();
        c.check(&alloc::format!("bytes {offset}..{end} are exact"))
            .equals(got, want);
    }

    c.check("a read at the end returns nothing")
        .equals(p.read_file(file, DATA, 16).map(|b| b.len()), Ok(0));

    p.close(file).expect("close");
}

fn names_and_bases(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let read = |p: &mut Proxy, dir, path: &str| read_file(p, dir, path).map(|(bytes, _)| bytes);

    c.check("lookup on the disk ignores case")
        .equals(read(p, root, "disk/HELLO.TXT"), Ok(fat::HELLO.to_vec()));
    c.check("the RAM mount point does not").equals(
        p.open(root, "DISK/hello.txt", READ),
        Err(AxiomError::NotFound),
    );
    c.check("`..` inside the disk resolves lexically").equals(
        read(p, root, "disk/notes/../hello.txt"),
        Ok(fat::HELLO.to_vec()),
    );
    c.check("the over-long name is reachable by its 8.3 alias")
        .equals(
            read(p, root, &alloc::format!("disk/{}", fat::LONG_ALIAS)),
            Ok(fat::LONG.to_vec()),
        );
    c.check("but not by the name the VFS cannot hold").equals(
        p.open(root, &alloc::format!("disk/{}", fat::LONG_NAME), READ),
        Err(AxiomError::InvalidPath),
    );
    c.check("nested directories resolve").equals(
        read(p, root, "disk/docs/deep/path.txt"),
        Ok(fat::DEEP.to_vec()),
    );

    let disk = p.open(root, "disk", READ | DIRECTORY).expect("open /disk");
    c.check("a /disk handle is a base for paths")
        .equals(read(p, disk, "notes/todo.txt"), Ok(fat::TODO.to_vec()));
    c.check("paths cannot climb out of it").equals(
        p.open(disk, "../bin/sh", READ),
        Err(AxiomError::InvalidPath),
    );
    c.check("a missing name is NotFound")
        .equals(p.open(disk, "nope.txt", READ), Err(AxiomError::NotFound));
    c.check("a file inside a path is NotDirectory").equals(
        p.open(disk, "hello.txt/x", READ),
        Err(AxiomError::NotDirectory),
    );

    p.close(disk).expect("close");
}

fn read_only(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let unsupported = Err(AxiomError::Unsupported);

    c.check("creating a file on the disk is Unsupported")
        .equals(
            p.open(root, "disk/new.txt", CREATE | READ | WRITE)
                .map(|_| ()),
            unsupported,
        );

    let file = p
        .open(root, "disk/hello.txt", READ | WRITE)
        .expect("open with WRITE");
    c.check("writing a disk file is Unsupported")
        .equals(p.write_file(file, DATA, b"x").map(|_| ()), unsupported);
    c.check("truncating a disk file is Unsupported")
        .equals(p.truncate(file, 0), unsupported);
    p.close(file).expect("close");

    c.check("mkdir on the disk is Unsupported")
        .equals(p.mkdir(root, "disk/x"), unsupported);
    c.check("unlink on the disk is Unsupported")
        .equals(p.unlink(root, "disk/hello.txt"), unsupported);
    c.check("rmdir on the disk is Unsupported")
        .equals(p.rmdir(root, "disk/notes"), unsupported);
    c.check("rename within the disk is Unsupported")
        .equals(p.rename(root, "disk/hello.txt", "disk/h.txt"), unsupported);
    c.check("rename across volumes is Unsupported")
        .equals(p.rename(root, "disk/hello.txt", "moved.txt"), unsupported);
    c.check("the mount point cannot be removed")
        .equals(p.rmdir(root, "disk"), Err(AxiomError::Busy));
    c.check("or renamed")
        .equals(p.rename(root, "disk", "elsewhere"), Err(AxiomError::Busy));
    c.check("or replaced")
        .equals(p.mkdir(root, "disk"), Err(AxiomError::AlreadyExists));

    let (hello, _) = read_file(p, root, "disk/hello.txt").expect("reread");
    c.check("the refused operations changed nothing")
        .equals(hello, fat::HELLO.to_vec());
}

fn device_errors(c: &mut Checks, p: &mut Proxy, root: Handle) {
    // Open before the failure; the read after it must reach the device.
    let pinned = p
        .open(root, "disk/notes", READ | DIRECTORY)
        .expect("open notes");
    let file = p.open(root, "disk/big.bin", READ).expect("open big");
    p.seek(file, 80_000, SEEK_SET).expect("seek");

    c.check("a lost request times out").equals(
        block::faulty_read(0, virtio_blk::Fault::NoNotify),
        Err(block::BlockError::Driver(virtio_blk::Error::Timeout)),
    );
    c.check("reading an uncached sector from the failed device is Io")
        .equals(p.read_file(file, DATA, 64), Err(AxiomError::Io));

    block::reinitialize().expect("reinitialize");
    let got = p.read_file(file, DATA, 8).expect("read after recovery");
    let want: Vec<u8> = (80_000..80_008)
        .map(|i| fat::pattern(fat::BIG_SEED, i))
        .collect();
    c.check("after re-initialization the same read is exact")
        .equals(got, want);

    p.close(file).expect("close");
    p.close(pinned).expect("close");
    c.check("no disk node is still pinned")
        .equals(filesystem::disk_usage().map(|u| u.pins), Some(0));
}
