//! `test-fat-write`: writes to the FAT32 volume at `/disk` (M15), through
//! file syscalls from ring 3 (the syscall proxy, holding a root handle), on
//! a writable, nearly-full copy of the fixture (`mkfatdisk --nearly-full`).
//!
//! - **Incremental writes:** overwrite in place; extend across clusters;
//!   create with exact case (long names, and a plain upper-case 8.3 name);
//!   truncate down and up; mkdir and rmdir; unlink; rename within and
//!   across directories, replacing a file.
//! - **Open files:** an open file cannot be unlinked or renamed (`Busy`).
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

use abi::fs::{APPEND, CREATE, DIRECTORY, SEEK_SET};
use abi::{AxiomError, Handle, Rights};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;
use fat32::Mode;
use mkdatadisk::fat;

use crate::console::println;
use crate::devices::block;
use crate::filesystem;
use crate::objects;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy, pattern};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// Bytes per write or read syscall in bulk transfers.
const CHUNK: usize = 1000;

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("fat-write: {name} ok");
    }
}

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

/// Creates (or truncates) `path` and writes `data`; closes it.
fn put(p: &mut Proxy, root: Handle, path: &str, data: &[u8]) -> Result<(), AxiomError> {
    let file = p.open(root, path, CREATE | abi::fs::TRUNCATE | READ | WRITE)?;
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

pub fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let (mut p, handles) =
        Proxy::new(&[(boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE)]);
    let root = handles[0];
    let mut c = Checks { passed: 0 };

    c.expect(
        "the writable data disk mounts read-write",
        filesystem::disk_mode(),
        Some((Mode::ReadWrite, false)),
    );
    c.expect(
        "the nearly-full volume has its free clusters",
        free(),
        fat::NEARLY_FULL_FREE,
    );
    c.expect("it starts consistent and clean", consistent(), true);

    overwrite_and_extend(&mut c, &mut p, root);
    create_and_names(&mut c, &mut p, root);
    directories_and_renames(&mut c, &mut p, root);
    open_files(&mut c, &mut p, root);
    disk_full(&mut c, &mut p, root);
    truncation(&mut c, &mut p, root);

    c.expect("sync succeeds", p.sync(root), Ok(()));
    c.expect("and leaves the volume clean", consistent(), true);
    c.expect(
        "with every disk node unpinned",
        filesystem::disk_usage().map(|u| u.pins),
        Some(0),
    );
    c.expect(
        "a remount reads the volume back read-write",
        filesystem::remount_disk(),
        Ok(Mode::ReadWrite),
    );
    persisted(&mut c, &mut p, root);

    device_failure(&mut c, &mut p, root);

    drop(p);
    c.expect("every count is back at its baseline", counts(), baseline);
    filesystem::check().expect("consistent RAM tree");
    println!("test fat-write: {} checks passed", c.passed);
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
    c.expect(
        "an overwrite in place writes its bytes",
        p.write_file(file, DATA, b"HELLO"),
        Ok(5),
    );
    c.expect(
        "a written volume is marked unclean until synced",
        consistent(),
        false,
    );
    p.close(file).expect("close");
    c.expect("the last close syncs it", consistent(), true);
    c.expect(
        "the overwrite reads back",
        read_all(p, root, "disk/hello.txt"),
        Ok(HELLO_UPPER.to_vec()),
    );
    c.expect("and took no cluster", free(), free_before);

    let file = p
        .open(root, "disk/notes/todo.txt", READ | WRITE | APPEND)
        .expect("open todo");
    write_all(p, file, &pattern(3000, 7)).expect("extend");
    p.close(file).expect("close");
    c.expect(
        "an extension across five new clusters reads back",
        read_all(p, root, "disk/notes/todo.txt"),
        Ok(todo_extended()),
    );
    c.expect("and took exactly them", free_before - free(), 5);
    c.expect("the volume is consistent", consistent(), true);
}

fn create_and_names(c: &mut Checks, p: &mut Proxy, root: Handle) {
    put(p, root, "disk/notes/hello.txt", b"hello\n").expect("create hello");
    put(p, root, "disk/notes/MixedCase.md", b"# Mixed\n").expect("create mixed");
    put(p, root, "disk/notes/UPPER.TXT", b"upper\n").expect("create upper");
    c.expect(
        "created names keep their exact case",
        names(p, root, "disk/notes"),
        ["todo.txt", "hello.txt", "MixedCase.md", "UPPER.TXT"]
            .map(String::from)
            .to_vec(),
    );
    c.expect(
        "a created file reads back",
        read_all(p, root, "disk/notes/hello.txt"),
        Ok(b"hello\n".to_vec()),
    );
    c.expect(
        "a name differing only in case is the same file",
        p.open(
            root,
            "disk/notes/HELLO.TXT",
            CREATE | abi::fs::EXCLUSIVE | WRITE,
        )
        .map(|_| ()),
        Err(AxiomError::AlreadyExists),
    );
    c.expect(
        "a name FAT cannot store is refused",
        p.open(root, "disk/notes/a:b", CREATE | WRITE).map(|_| ()),
        Err(AxiomError::InvalidPath),
    );
    c.expect("the volume is consistent", consistent(), true);
}

fn directories_and_renames(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();
    c.expect("mkdir on the disk", p.mkdir(root, "disk/made"), Ok(()));
    c.expect("a namespace change is synced at once", consistent(), true);
    put(p, root, "disk/made/inner.txt", b"inner").expect("create inner");
    c.expect(
        "a directory with an entry is NotEmpty",
        p.rmdir(root, "disk/made"),
        Err(AxiomError::NotEmpty),
    );
    c.expect(
        "rename into another directory",
        p.rename(root, "disk/made/inner.txt", "disk/notes/moved.txt"),
        Ok(()),
    );
    c.expect(
        "the moved file reads back",
        read_all(p, root, "disk/notes/moved.txt"),
        Ok(b"inner".to_vec()),
    );
    c.expect(
        "a rename onto a file replaces it",
        p.rename(root, "disk/notes/moved.txt", "disk/notes/UPPER.TXT"),
        Ok(()),
    );
    c.expect(
        "the target name now has the source's contents",
        read_all(p, root, "disk/notes/UPPER.TXT"),
        Ok(b"inner".to_vec()),
    );
    c.expect(
        "a directory moves too",
        p.rename(root, "disk/made", "disk/docs/made"),
        Ok(()),
    );
    c.expect(
        "but never beneath itself",
        p.rename(root, "disk/docs", "disk/docs/made/docs"),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "an empty directory is removed",
        p.rmdir(root, "disk/docs/made"),
        Ok(()),
    );
    c.expect(
        "its cluster and the replaced file's come back",
        free_before - free(),
        0,
    );
    c.expect("the volume is consistent", consistent(), true);
}

fn open_files(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let file = p
        .open(root, "disk/notes/hello.txt", READ)
        .expect("open hello");
    c.expect(
        "an open file cannot be unlinked",
        p.unlink(root, "disk/notes/hello.txt"),
        Err(AxiomError::Busy),
    );
    c.expect(
        "or renamed",
        p.rename(root, "disk/notes/hello.txt", "disk/x.txt"),
        Err(AxiomError::Busy),
    );
    c.expect(
        "or replaced",
        p.rename(root, "disk/notes/MixedCase.md", "disk/notes/hello.txt"),
        Err(AxiomError::Busy),
    );
    p.close(file).expect("close");
    c.expect(
        "the refusals changed nothing",
        read_all(p, root, "disk/notes/hello.txt"),
        Ok(b"hello\n".to_vec()),
    );
}

/// Writes `length`-byte pieces until one fails; returns its error.
fn fill(p: &mut Proxy, file: Handle, length: usize, written: &mut Vec<u8>) -> AxiomError {
    loop {
        let piece = pattern(length, written.len() as u8);
        match p.write_file(file, DATA, &piece) {
            Ok(_) => written.extend(piece),
            Err(error) => return error,
        }
        assert!(written.len() < 1024 * 1024, "the disk never filled");
    }
}

fn disk_full(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();
    let file = p
        .open(root, "disk/full.bin", CREATE | READ | WRITE)
        .expect("create full.bin");
    let mut expected = Vec::new();
    // Fill in 1,000-byte writes, then in 512-byte ones (at most one new
    // cluster each) until not one cluster is left.
    let error = fill(p, file, CHUNK, &mut expected);
    c.expect("writes stop with NoSpace", error, AxiomError::NoSpace);
    let size = p.stat(file).map(|s| s.size);
    c.expect(
        "the refused write left the size alone",
        size,
        Ok(expected.len() as u64),
    );
    let error = fill(p, file, 512, &mut expected);
    c.expect("smaller writes stop too", error, AxiomError::NoSpace);
    c.expect("when no cluster is left", free(), 0);
    c.expect(
        "mkdir with no cluster left is NoSpace",
        p.mkdir(root, "disk/nospace"),
        Err(AxiomError::NoSpace),
    );
    p.close(file).expect("close");
    c.expect("a full volume is consistent", consistent(), true);
    c.expect(
        "everything before NoSpace reads back",
        read_all(p, root, "disk/full.bin").map(|bytes| bytes == expected),
        Ok(true),
    );
    c.expect(
        "unlinking gives every cluster back",
        p.unlink(root, "disk/full.bin").map(|()| free()),
        Ok(free_before),
    );
}

fn truncation(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let free_before = free();
    let file = p
        .open(root, "disk/big.bin", READ | WRITE)
        .expect("open big");
    c.expect(
        "truncating big.bin to 1,000 bytes",
        p.truncate(file, 1000),
        Ok(()),
    );
    c.expect(
        "frees all but two of its 196 clusters",
        free() - free_before,
        194,
    );
    c.expect(
        "growing it again zero-fills",
        p.truncate(file, 3000),
        Ok(()),
    );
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
    c.expect(
        "the kept bytes and zeros read back",
        bytes == expected,
        true,
    );
    p.close(file).expect("close");
    c.expect("the volume is consistent", consistent(), true);
}

fn persisted(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.expect(
        "after the remount, overwritten data is on the device",
        read_all(p, root, "disk/hello.txt"),
        Ok(HELLO_UPPER.to_vec()),
    );
    c.expect(
        "and extended data",
        read_all(p, root, "disk/notes/todo.txt"),
        Ok(todo_extended()),
    );
    c.expect(
        "and created names",
        names(p, root, "disk/notes"),
        ["todo.txt", "hello.txt", "MixedCase.md", "UPPER.TXT"]
            .map(String::from)
            .to_vec(),
    );
    let file = p.open(root, "disk/big.bin", READ).expect("open big");
    let size = p.stat(file).map(|s| s.size);
    p.close(file).expect("close");
    c.expect("and truncation", size, Ok(3000));
}

fn device_failure(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let file = p
        .open(root, "disk/notes/hello.txt", READ | WRITE)
        .expect("open hello");
    c.expect(
        "a first write marks the volume unclean",
        p.write_file(file, DATA, b"J").map(|_| consistent()),
        Ok(false),
    );
    // The device reports an error for every write from now on.
    block::fail_writes(true);
    p.seek(file, 0, SEEK_SET).expect("seek");
    c.expect(
        "a write the device fails is Io",
        p.write_file(file, DATA, &pattern(512, 9)).map(|_| ()),
        Err(AxiomError::Io),
    );
    block::fail_writes(false);
    c.expect(
        "the volume is degraded",
        filesystem::disk_mode(),
        Some((Mode::ReadWrite, true)),
    );
    c.expect(
        "and refuses changes even with the device working",
        p.mkdir(root, "disk/after"),
        Err(AxiomError::Io),
    );
    c.expect(
        "and refuses to be marked clean",
        p.sync(root),
        Err(AxiomError::Io),
    );
    // The last close's sync fails too, and says so on the console.
    p.close(file).expect("close");
    c.expect(
        "the next mount is read-only, not cleanly unmounted",
        filesystem::remount_disk(),
        Ok(Mode::ReadOnlyUnclean),
    );
    c.expect(
        "it still reads, the failed write absent",
        read_all(p, root, "disk/notes/hello.txt"),
        Ok(b"Jello\n".to_vec()),
    );
    c.expect(
        "but refuses writes",
        p.mkdir(root, "disk/after"),
        Err(AxiomError::Unsupported),
    );
    c.expect("and is structurally sound", consistent(), false);
}
