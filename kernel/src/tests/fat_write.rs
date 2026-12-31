//! `test-fat-write`: writes to the FAT32 volume at `/disk`, through
//! file syscalls from ring 3 (the syscall proxy, holding a root handle), on
//! a writable, nearly-full copy of the fixture (`mkfatdisk --nearly-full`).
//!
//! - **Incremental writes:** overwrite in place; extend across clusters;
//!   create with exact case (long names, and a plain upper-case 8.3 name);
//!   truncate down and up; mkdir and rmdir; unlink; rename within and
//!   across directories, replacing a file.
//! - **Open files:** an open file cannot be unlinked or renamed (`Busy`).
//! - **Open at once:** 128 files and directories, of all programs together. An
//!   `open` of one more fails before it creates or truncates anything.
//! - **Durability:** the last close of a written file, every namespace
//!   change, and `sync` leave the volume clean; a remount (what a reboot
//!   does to the volume) reads everything back from the device.
//! - **Disk full:** writes stop with `NoSpace`, all-or-nothing, and the
//!   volume stays consistent; deleting gives the space back.
//! - **Device failure:** a write the device fails (injected in the block
//!   layer) is `Io`; the volume then refuses changes and `sync`, and the
//!   next mount is read-only (not cleanly unmounted) but still readable.
//! - **Leaks:** every count, including the disk's pins, returns to its
//!   baseline.
//!
//! The case ends with the volume unclean, without a sync: the harness then
//! checks it on the host and boots it again, read-only.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::fs::{APPEND, CREATE, DIRECTORY, SEEK_SET};
use abi::{AxiomError, Handle, Rights};
use alloc::string::String;
use alloc::vec::Vec;
use fat32::Mode;
use mkdatadisk::fat;

use crate::devices::block;
use crate::filesystem;
use crate::objects;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy, pattern};

use super::low_byte;

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// An open file can be copied and granted.
const COPY: u64 = Rights::DUPLICATE.bits() as u64;
/// Bytes per write or read syscall in bulk transfers.
const CHUNK: usize = 1000;

fn read_all(p: &mut Proxy, root: Handle, path: &str) -> Result<Vec<u8>, AxiomError> {
    let file = p.open(root, path, READ)?;
    let mut bytes = Vec::new();

    let result = loop {
        match p.read_file(file, DATA, CHUNK) {
            Ok(piece) if piece.is_empty() => break Ok(()),
            Ok(piece) => bytes.extend_from_slice(&piece),
            Err(error) => break Err(error),
        }
    };
    p.close(file).expect("close");

    result.map(|()| bytes)
}

/// Writes `data` at the description's offset in `CHUNK`-byte syscalls.
fn write_all(p: &mut Proxy, file: Handle, data: &[u8]) -> Result<(), AxiomError> {
    for piece in data.chunks(CHUNK) {
        p.write_file(file, DATA, piece)?;
    }
    Ok(())
}

/// Creates (or truncates) `path`.
fn create(p: &mut Proxy, root: Handle, path: &str) -> Result<Handle, AxiomError> {
    p.open(root, path, CREATE | abi::fs::TRUNCATE | READ | WRITE)
}

/// Writes `data` to `file` and closes it.
fn write_and_close(p: &mut Proxy, file: Handle, data: &[u8]) -> Result<(), AxiomError> {
    let result = write_all(p, file, data);
    p.close(file).expect("close");

    result
}

fn names(p: &mut Proxy, root: Handle, path: &str) -> Vec<String> {
    let dir = p.open(root, path, READ | DIRECTORY).expect("open dir");
    let listed = p.list(dir).expect("list");
    p.close(dir).expect("close");

    listed.into_iter().map(|(name, _)| name).collect()
}

fn free() -> u32 {
    filesystem::disk_free()
        .expect("mounted")
        .expect("free count")
}

/// The structural check passes; returns whether the volume is clean.
fn consistent() -> bool {
    let report = filesystem::disk_check()
        .expect("mounted")
        .expect("the volume is consistent");

    assert_eq!(report.lost_clusters, 0, "{report:?}");
    assert_eq!(report.free_clusters, free(), "the kept free count is exact");
    report.clean
}

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let (mut p, handles) =
        Proxy::new(&[(boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE)]);
    let root = handles[0];
    let mut c = Checks::new("fat-write");

    c.check("the writable data disk mounts read-write")
        .equals(filesystem::disk_mode(), Some((Mode::ReadWrite, false)));
    c.check("the nearly-full volume has its free clusters")
        .equals(free(), fat::NEARLY_FULL_FREE);
    c.check("it starts consistent and clean")
        .equals(consistent(), true);

    overwrite_and_extend(&mut c, &mut p, root);
    create_and_names(&mut c, &mut p, root);
    directories_and_renames(&mut c, &mut p, root);
    rename_into_growing_directory(&mut c, &mut p, root);
    open_files(&mut c, &mut p, root);
    open_at_once(&mut c, &mut p, root);
    disk_full(&mut c, &mut p, root);
    truncation(&mut c, &mut p, root);

    c.check("sync succeeds").equals(p.sync(root), Ok(()));
    c.check("and leaves the volume clean")
        .equals(consistent(), true);
    c.check("with every disk node unpinned")
        .equals(filesystem::disk_usage().map(|u| u.pins), Some(0));
    c.check("a remount reads the volume back read-write")
        .equals(filesystem::remount_disk(), Ok(Mode::ReadWrite));
    persisted(&mut c, &mut p, root);

    device_failure(&mut c, &mut p, root);

    drop(p);

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);

    filesystem::check().expect("consistent RAM tree");
    c.finish();
}

const HELLO_UPPER: &[u8] = b"HELLO from the data disk\n";

fn todo_extended() -> Vec<u8> {
    let mut bytes = fat::TODO.to_vec();
    bytes.extend(pattern(3000, 7));
    bytes
}

fn overwrite_and_extend(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();
    let file = p
        .open(root, "disk/hello.txt", READ | WRITE)
        .expect("open hello");

    c.check("an overwrite in place writes its bytes")
        .equals(p.write_file(file, DATA, b"HELLO"), Ok(5));
    c.check("a written volume is marked unclean until synced")
        .equals(consistent(), false);
    p.close(file).expect("close");
    c.check("the last close syncs it")
        .equals(consistent(), true);
    c.check("the overwrite reads back").equals(
        read_all(p, root, "disk/hello.txt"),
        Ok(HELLO_UPPER.to_vec()),
    );
    c.check("and took no cluster").equals(free(), free_before);

    let file = p
        .open(root, "disk/notes/todo.txt", READ | WRITE | APPEND)
        .expect("open todo");
    write_all(p, file, &pattern(3000, 7)).expect("extend");
    p.close(file).expect("close");
    c.check("an extension across five new clusters reads back")
        .equals(
            read_all(p, root, "disk/notes/todo.txt"),
            Ok(todo_extended()),
        );
    c.check("and took exactly them")
        .equals(free_before - free(), 5);
    c.check("the volume is consistent")
        .equals(consistent(), true);
}

fn create_and_names(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let hello = create(p, root, "disk/notes/hello.txt").expect("create hello");
    write_and_close(p, hello, b"hello\n").expect("write hello");
    let mixed = create(p, root, "disk/notes/MixedCase.md").expect("create mixed");
    write_and_close(p, mixed, b"# Mixed\n").expect("write mixed");
    let upper = create(p, root, "disk/notes/UPPER.TXT").expect("create upper");
    write_and_close(p, upper, b"upper\n").expect("write upper");

    c.check("created names keep their exact case").equals(
        names(p, root, "disk/notes"),
        ["todo.txt", "hello.txt", "MixedCase.md", "UPPER.TXT"]
            .map(String::from)
            .to_vec(),
    );
    c.check("a created file reads back").equals(
        read_all(p, root, "disk/notes/hello.txt"),
        Ok(b"hello\n".to_vec()),
    );
    c.check("a name differing only in case is the same file")
        .equals(
            p.open(
                root,
                "disk/notes/HELLO.TXT",
                CREATE | abi::fs::EXCLUSIVE | WRITE,
            )
            .map(|_| ()),
            Err(AxiomError::AlreadyExists),
        );
    c.check("a name FAT cannot store is refused").equals(
        p.open(root, "disk/notes/a:b", CREATE | WRITE).map(|_| ()),
        Err(AxiomError::InvalidPath),
    );
    c.check("the volume is consistent")
        .equals(consistent(), true);
}

fn directories_and_renames(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();

    c.check("mkdir on the disk")
        .equals(p.mkdir(root, "disk/made"), Ok(()));
    c.check("a namespace change is synced at once")
        .equals(consistent(), true);

    let inner = create(p, root, "disk/made/inner.txt").expect("create inner");
    write_and_close(p, inner, b"inner").expect("write inner");

    c.check("a directory with an entry is NotEmpty")
        .equals(p.rmdir(root, "disk/made"), Err(AxiomError::NotEmpty));
    c.check("rename into another directory").equals(
        p.rename(root, "disk/made/inner.txt", "disk/notes/moved.txt"),
        Ok(()),
    );
    c.check("the moved file reads back").equals(
        read_all(p, root, "disk/notes/moved.txt"),
        Ok(b"inner".to_vec()),
    );
    c.check("a rename onto a file replaces it").equals(
        p.rename(root, "disk/notes/moved.txt", "disk/notes/UPPER.TXT"),
        Ok(()),
    );
    c.check("the target name now has the source's contents")
        .equals(
            read_all(p, root, "disk/notes/UPPER.TXT"),
            Ok(b"inner".to_vec()),
        );
    c.check("a directory moves too")
        .equals(p.rename(root, "disk/made", "disk/docs/made"), Ok(()));
    c.check("but never beneath itself").equals(
        p.rename(root, "disk/docs", "disk/docs/made/docs"),
        Err(AxiomError::InvalidArgument),
    );
    c.check("an empty directory is removed")
        .equals(p.rmdir(root, "disk/docs/made"), Ok(()));
    c.check("its cluster and the replaced file's come back")
        .equals(free_before - free(), 0);
    c.check("the volume is consistent")
        .equals(consistent(), true);
}

fn rename_into_growing_directory(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();

    // Plain 8.3 names reuse the root slots left by `made` without growing `/disk`.
    p.mkdir(root, "disk/GROW").expect("mkdir GROW");
    p.mkdir(root, "disk/SRC").expect("mkdir SRC");
    // Fill all 14 free slots of GROW's first 512-byte cluster.
    for index in 0..14u8 {
        let name = alloc::format!("disk/GROW/F{index:02}.TXT");
        let file = create(p, root, &name).expect("create filler entry");
        p.close(file).expect("close");
    }

    let source = create(p, root, "disk/SRC/long-source-name.txt").expect("create source");
    write_and_close(p, source, b"grown").expect("write source");

    let free_before_rename = free();
    c.check("rename into a full directory grows it").equals(
        p.rename(
            root,
            "disk/SRC/long-source-name.txt",
            "disk/GROW/long-destination-name.txt",
        ),
        Ok(()),
    );
    c.check("and allocates one directory cluster")
        .equals(free_before_rename - free(), 1);
    c.check("the moved file reads back").equals(
        read_all(p, root, "disk/GROW/long-destination-name.txt"),
        Ok(b"grown".to_vec()),
    );

    for index in 0..14u8 {
        let name = alloc::format!("disk/GROW/F{index:02}.TXT");
        p.unlink(root, &name).expect("unlink filler entry");
    }
    p.unlink(root, "disk/GROW/long-destination-name.txt")
        .expect("unlink moved file");
    p.rmdir(root, "disk/GROW").expect("rmdir GROW");
    p.rmdir(root, "disk/SRC").expect("rmdir SRC");

    c.check("cleaning up the grown directory returns every cluster")
        .equals((free(), consistent()), (free_before, true));
}

fn open_files(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let file = p
        .open(root, "disk/notes/hello.txt", READ)
        .expect("open hello");

    c.check("an open file cannot be unlinked").equals(
        p.unlink(root, "disk/notes/hello.txt"),
        Err(AxiomError::Busy),
    );
    c.check("or renamed").equals(
        p.rename(root, "disk/notes/hello.txt", "disk/x.txt"),
        Err(AxiomError::Busy),
    );
    c.check("or replaced").equals(
        p.rename(root, "disk/notes/MixedCase.md", "disk/notes/hello.txt"),
        Err(AxiomError::Busy),
    );

    p.close(file).expect("close");
    c.check("the refusals changed nothing").equals(
        read_all(p, root, "disk/notes/hello.txt"),
        Ok(b"hello\n".to_vec()),
    );
}

/// Files and directories that can be open under `/disk`, which the limit counts
/// together.
const OPEN_FILES: usize = 100;
const OPEN_DIRECTORIES: usize = 28;

fn open_on_disk() -> usize {
    filesystem::disk_usage().expect("mounted").pins
}

/// Opens `path` `count` times.
fn open_often(
    p: &mut Proxy,
    (root, path, flags): (Handle, &str, u64),
    count: usize,
) -> Vec<Handle> {
    (0..count)
        .map(|_| p.open(root, path, flags).expect("an open below the limit"))
        .collect()
}

fn open_at_once(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let full = Err(AxiomError::OutOfMemory);
    let hello = "disk/notes/hello.txt";
    let new = "disk/notes/new.txt";
    let kept = (free(), names(p, root, "disk/notes"));
    let boot = objects::boot_handles().expect("boot handles");
    let (mut other, handles) = Proxy::new(&[(boot.root, Rights::READ | Rights::WRITE)]);
    let other_root = handles[0];

    // Neither program reaches the limit alone, and neither do the files or the
    // directories.
    let files = open_often(p, (root, hello, READ | COPY), OPEN_FILES - 1);
    open_often(&mut other, (other_root, hello, READ | WRITE), 1);
    let notes = open_often(p, (root, "disk/notes", READ | DIRECTORY), 1)[0];
    open_often(
        &mut other,
        (other_root, "disk", READ | DIRECTORY),
        OPEN_DIRECTORIES - 1,
    );
    c.check("100 files and 28 directories are open under /disk")
        .equals(open_on_disk(), 128);

    c.check("an open that would create one more is refused")
        .equals(p.open(root, new, CREATE | READ | WRITE).map(|_| ()), full);
    let listed = p.list(notes).expect("list");
    c.check("and there is no new file").equals(
        (free(), listed.into_iter().map(|(name, _)| name).collect()),
        kept.clone(),
    );
    c.check("a refused open truncates nothing either").equals(
        (
            create(p, root, hello).map(|_| ()),
            p.stat(files[0]).map(|stat| stat.size),
        ),
        (full, Ok(6)),
    );
    c.check("one more file or directory is refused to every program")
        .equals(
            [
                p.open(root, hello, READ).map(|_| ()),
                p.open(root, "disk", READ | DIRECTORY).map(|_| ()),
                other.open(other_root, hello, READ).map(|_| ()),
            ],
            [full; 3],
        );
    c.check("a refusal changes no count and does not mark the volume")
        .equals((open_on_disk(), consistent()), (128, true));

    let hello_program = p.open(root, "bin/hello", READ);
    c.check("a file elsewhere still opens")
        .equals(hello_program.is_ok(), true);
    c.check("and is created")
        .equals(create(p, root, "elsewhere").map(|_| ()), Ok(()));
    c.check("a new directory under /disk is not an open one")
        .equals(
            (p.mkdir(root, "disk/dir"), p.rmdir(root, "disk/dir")),
            (Ok(()), Ok(())),
        );

    copies_count_once(c, p, (root, files[0], hello_program.expect("bin/hello")));

    let before = open_on_disk();
    drop(other);
    c.check("the end of a program gives its places back")
        .equals(before - open_on_disk(), OPEN_DIRECTORIES);
    let created = create(p, root, new);
    c.check("and then a file is created").equals(
        created.map(|_| names(p, root, "disk/notes").len()),
        Ok(kept.1.len() + 1),
    );

    for file in files.into_iter().skip(1).chain([notes]).chain(created) {
        p.close(file).expect("close");
    }
    p.unlink(root, new).expect("unlink");
    p.unlink(root, "elsewhere").expect("unlink");
    c.check("nothing is open and nothing is new").equals(
        (open_on_disk(), free(), names(p, root, "disk/notes")),
        (0, kept.0, kept.1),
    );
}

/// The limit is reached, and `file` is one of the open ones. Its copies share its
/// place, which is free once the last of them is closed.
fn copies_count_once(
    c: &mut Checks,
    p: &mut Proxy,
    (root, file, program): (Handle, Handle, Handle),
) {
    let full = Err(AxiomError::OutOfMemory);
    let hello = "disk/notes/hello.txt";

    let copy = p.duplicate(file, Rights::READ);
    let child = p.spawn(program, &[(file, Rights::READ)], b"");
    c.check("a copy and a grant of an open file need no place")
        .equals(
            (copy.is_ok(), child.is_ok(), open_on_disk()),
            (true, true, 128),
        );
    let child = child.expect("spawn");
    p.wait(child).expect("wait");
    p.close(child).expect("close");
    p.close(program).expect("close");

    p.close(file).expect("close");
    c.check("a copy that stays keeps the place")
        .equals(p.open(root, hello, READ).map(|_| ()), full);
    p.close(copy.expect("duplicate")).expect("close");
    let last = p.open(root, hello, READ);
    c.check("the last close gives one place back").equals(
        (last.is_ok(), p.open(root, hello, READ).map(|_| ())),
        (true, full),
    );
    p.close(last.expect("open")).expect("close");
}

/// A file being filled with a pattern that depends on the position.
struct Filling {
    file: Handle,
    written: Vec<u8>,
}

impl Filling {
    /// Writes `length`-byte pieces until one fails; returns its error.
    fn until_refused(&mut self, p: &mut Proxy, length: usize) -> AxiomError {
        loop {
            let piece = pattern(length, low_byte(self.written.len()));
            match p.write_file(self.file, DATA, &piece) {
                Ok(_) => self.written.extend(piece),
                Err(error) => return error,
            }
            assert!(self.written.len() < 1024 * 1024, "the disk never filled");
        }
    }
}

fn disk_full(c: &mut Checks, p: &mut Proxy, root: Handle) {
    p.mkdir(root, "disk/packed").expect("one directory cluster");
    let names: Vec<_> = (0..14)
        .map(|n| alloc::format!("disk/packed/F{n:02}.TXT"))
        .collect();
    for name in &names {
        let file = p.open(root, name, CREATE | WRITE).expect("one short entry");
        p.close(file).expect("close short entry");
    }

    let file = p
        .open(root, "disk/full.bin", CREATE | READ | WRITE)
        .expect("create full.bin");
    // Creating the name can extend the parent directory. Unlink returns the
    // file's data clusters.
    let free_before = free();
    let mut filling = Filling {
        file,
        written: Vec::new(),
    };

    // Fill in 1,000-byte writes, then in 512-byte ones (at most one new
    // cluster each) until not one cluster is left.
    let error = filling.until_refused(p, CHUNK);
    c.check("writes stop with NoSpace")
        .equals(error, AxiomError::NoSpace);

    let size = p.stat(file).map(|s| s.size);
    c.check("the refused write left the size alone")
        .equals(size, Ok(filling.written.len() as u64));

    let error = filling.until_refused(p, 512);
    c.check("smaller writes stop too")
        .equals(error, AxiomError::NoSpace);
    c.check("when no cluster is left").equals(free(), 0);
    p.sync(root)
        .expect("start the refusals on a clean full volume");
    c.check("a refused mkdir leaves the full volume clean")
        .equals(
            (p.mkdir(root, "disk/nospace"), consistent()),
            (Err(AxiomError::NoSpace), true),
        );
    c.check("an open that cannot grow the directory leaves the volume clean")
        .equals(
            (
                p.open(root, "disk/packed/EXTRA.TXT", CREATE | WRITE),
                consistent(),
            ),
            (Err(AxiomError::NoSpace), true),
        );
    c.check("a refused truncate leaves the full volume clean")
        .equals(
            (
                p.truncate(file, filling.written.len() as u64 + 512),
                consistent(),
            ),
            (Err(AxiomError::NoSpace), true),
        );

    // Leave exactly one cluster available. Another description starts
    // unwritten and stages that cluster before it runs out of space.
    let smaller = filling.written.len() - 512;
    p.truncate(file, smaller as u64).expect("free one cluster");
    assert_eq!(free(), 1);
    let growing = p
        .open(root, "disk/full.bin", WRITE)
        .expect("new description");
    c.check("NoSpace gives back a cluster staged by a truncate syscall")
        .equals(
            (
                p.truncate(growing, filling.written.len() as u64 + 512),
                free(),
                consistent(),
            ),
            (Err(AxiomError::NoSpace), 1, true),
        );
    p.close(growing).expect("close refused growth");
    // Restore the data that the setup trimmed.
    p.seek(file, i64::try_from(smaller).expect("file offset"), SEEK_SET)
        .expect("old end");
    p.write_file(file, DATA, &filling.written[smaller..])
        .expect("restore tail");
    p.sync(root).expect("sync restored file");
    assert_eq!(free(), 0);

    let unwritten = p
        .open(root, "disk/full.bin", WRITE | APPEND)
        .expect("another description of the full file");
    let refused = p.write_file(unwritten, DATA, &pattern(512, 0));
    p.close(unwritten).expect("close");
    c.check("a refused write leaves the full volume clean after the last close")
        .equals((refused, consistent()), (Err(AxiomError::NoSpace), true));

    p.close(file).expect("close");
    c.check("a full volume is consistent")
        .equals(consistent(), true);
    c.check("everything before NoSpace reads back").equals(
        read_all(p, root, "disk/full.bin").map(|bytes| bytes == filling.written),
        Ok(true),
    );
    c.check("unlinking gives every cluster back").equals(
        p.unlink(root, "disk/full.bin").map(|()| free()),
        Ok(free_before),
    );
    for name in &names {
        p.unlink(root, name).expect("remove short entry");
    }
    p.rmdir(root, "disk/packed")
        .expect("remove packed directory");
}

fn truncation(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();
    let file = p
        .open(root, "disk/big.bin", READ | WRITE)
        .expect("open big");

    c.check("truncating big.bin to 1,000 bytes")
        .equals(p.truncate(file, 1000), Ok(()));
    c.check("frees all but two of its 196 clusters")
        .equals(free() - free_before, 194);
    c.check("growing it again zero-fills")
        .equals(p.truncate(file, 3000), Ok(()));

    p.seek(file, 0, SEEK_SET).expect("seek");
    let mut bytes = Vec::new();
    loop {
        let piece = p.read_file(file, DATA, CHUNK).expect("read");
        if piece.is_empty() {
            break;
        }
        bytes.extend(piece);
    }
    let mut expected: Vec<u8> = (0..1000)
        .map(|index| fat::pattern(fat::BIG_SEED, index))
        .collect();
    expected.resize(3000, 0);

    c.check("the kept bytes and zeros read back")
        .equals(bytes == expected, true);

    p.close(file).expect("close");
    c.check("the volume is consistent")
        .equals(consistent(), true);
}

fn persisted(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.check("after the remount, overwritten data is on the device")
        .equals(
            read_all(p, root, "disk/hello.txt"),
            Ok(HELLO_UPPER.to_vec()),
        );
    c.check("and extended data").equals(
        read_all(p, root, "disk/notes/todo.txt"),
        Ok(todo_extended()),
    );
    c.check("and created names").equals(
        names(p, root, "disk/notes"),
        ["todo.txt", "hello.txt", "MixedCase.md", "UPPER.TXT"]
            .map(String::from)
            .to_vec(),
    );

    let file = p.open(root, "disk/big.bin", READ).expect("open big");
    let size = p.stat(file).map(|s| s.size);
    p.close(file).expect("close");
    c.check("and truncation").equals(size, Ok(3000));
}

fn device_failure(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let file = p
        .open(root, "disk/notes/hello.txt", READ | WRITE)
        .expect("open hello");

    c.check("a first write marks the volume unclean").equals(
        p.write_file(file, DATA, b"J").map(|_| consistent()),
        Ok(false),
    );

    // The device reports an error for every write from now on.
    block::fail_writes();
    p.seek(file, 0, SEEK_SET).expect("seek");
    c.check("a write the device fails is Io").equals(
        p.write_file(file, DATA, &pattern(512, 9)).map(|_| ()),
        Err(AxiomError::Io),
    );
    block::restore_writes();

    c.check("the volume is degraded")
        .equals(filesystem::disk_mode(), Some((Mode::ReadWrite, true)));
    c.check("and refuses changes even with the device working")
        .equals(p.mkdir(root, "disk/after"), Err(AxiomError::Io));
    c.check("and refuses to be marked clean")
        .equals(p.sync(root), Err(AxiomError::Io));

    // The last close's sync fails too, and says so on the console.
    p.close(file).expect("close");
    c.check("the next mount is read-only, not cleanly unmounted")
        .equals(filesystem::remount_disk(), Ok(Mode::ReadOnlyUnclean));
    c.check("it still reads, the failed write absent").equals(
        read_all(p, root, "disk/notes/hello.txt"),
        Ok(b"Jello\n".to_vec()),
    );
    c.check("but refuses writes")
        .equals(p.mkdir(root, "disk/after"), Err(AxiomError::Unsupported));
    c.check("and is structurally sound")
        .equals(consistent(), false);
}
