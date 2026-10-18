//! `test-fs-negative`: file-syscall rights, kind misuse, path validation,
//! and capacity exhaustion, all from ring 3 through the syscall proxy.
//! Every failure leaves the tree consistent and unchanged, and every count
//! returns to its baseline.

use abi::fs::{CREATE, DIRECTORY, EXCLUSIVE, TRUNCATE};
use abi::{AxiomError, Handle, Rights, syscall, user};
use alloc::format;
use alloc::vec::Vec;
use core::fmt::Debug;
use object_arena::ObjectId;

use crate::console::println;
use crate::filesystem;
use crate::objects::{self, Object};
use crate::tests::counts;
use crate::tests::proxy::{DATA, PATH_A, Proxy, pattern};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
const ADMIN: u64 = Rights::ADMIN.bits() as u64;
const BLOCK: u64 = vfs::BLOCK_SIZE as u64;

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("fs-negative: {name} ok");
    }
}

pub fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let (mut p, handles) = Proxy::new(&[
        (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
        (boot.root, Rights::READ),
        (boot.console, Rights::WRITE),
    ]);
    let (rw, ro, console) = (handles[0], handles[1], handles[2]);
    let mut c = Checks { passed: 0 };

    rights(&mut c, &mut p, rw, ro);
    misuse(&mut c, &mut p, rw, console);
    paths(&mut c, &mut p, rw);
    capacity(&mut c, &mut p, rw);

    p.unlink(rw, "f").expect("unlink f");
    p.rmdir(rw, "d").expect("rmdir d");
    filesystem::check().expect("consistent tree");
    drop(p);
    assert_eq!(counts(), baseline, "every count back at baseline");
    println!("test fs-negative: {} checks passed", c.passed);
}

fn rights(c: &mut Checks, p: &mut Proxy, rw: Handle, ro: Handle) {
    c.expect(
        "create through a read-only directory is AccessDenied",
        p.open(ro, "x", CREATE | READ),
        Err(AxiomError::AccessDenied),
    );
    let f = p
        .open(rw, "f", CREATE | READ | WRITE | DUP)
        .expect("create f");
    p.write_file(f, DATA, b"contents").expect("write f");
    c.expect(
        "opening with more rights than the directory handle is AccessDenied",
        p.open(ro, "f", READ | WRITE),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "mkdir through a read-only directory is AccessDenied",
        p.mkdir(ro, "d"),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "unlink through a read-only directory is AccessDenied",
        p.unlink(ro, "f"),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "rename through a read-only directory is AccessDenied",
        p.rename(ro, "f", "g"),
        Err(AxiomError::AccessDenied),
    );
    let readable = p.open(ro, "f", READ).expect("read-only open");
    c.expect(
        "writing a read-only file handle is AccessDenied",
        p.write_file(readable, DATA, b"x"),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "truncating a read-only file handle is AccessDenied",
        p.truncate(readable, 0),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "duplicating without DUPLICATE is AccessDenied",
        p.duplicate(readable, Rights::READ),
        Err(AxiomError::AccessDenied),
    );
    let writable = p.open(rw, "f", WRITE).expect("write-only open");
    c.expect(
        "reading a write-only file handle is AccessDenied",
        p.read_file(writable, DATA, 4),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "stat without READ is AccessDenied",
        p.stat(writable).map(|_| ()),
        Err(AxiomError::AccessDenied),
    );
    let reduced = p.duplicate(f, Rights::READ).expect("reduced duplicate");
    c.expect(
        "writing through a reduced duplicate is AccessDenied",
        p.write_file(reduced, DATA, b"x"),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "duplicating with added rights is AccessDenied",
        p.duplicate(f, Rights::READ | Rights::ADMIN),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "requesting ADMIN on a file is InvalidArgument",
        p.open(rw, "f", READ | ADMIN),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "unknown open options are InvalidArgument",
        p.open(rw, "f", READ | (1 << 30)),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "TRUNCATE without WRITE is InvalidArgument",
        p.open(rw, "f", READ | TRUNCATE),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "EXCLUSIVE without CREATE is InvalidArgument",
        p.open(rw, "f", READ | EXCLUSIVE),
        Err(AxiomError::InvalidArgument),
    );
    // The content survived every refused operation.
    p.seek(f, 0, abi::fs::SEEK_SET).expect("seek");
    c.expect(
        "refused writes left the file intact",
        p.read_file(f, DATA, 64).expect("read"),
        b"contents".to_vec(),
    );
    for handle in [f, readable, writable, reduced] {
        p.close(handle).expect("close");
    }
}

fn misuse(c: &mut Checks, p: &mut Proxy, rw: Handle, console: Handle) {
    p.mkdir(rw, "d").expect("mkdir d");
    let d = p.open(rw, "d", READ | DIRECTORY).expect("open d");
    let f = p.open(rw, "f", READ | WRITE).expect("open f");
    c.expect(
        "write on a directory handle is WrongKind",
        p.write_file(d, DATA, b"x"),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "read on a directory handle is WrongKind",
        p.read_file(d, DATA, 4),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "seek on a directory handle is WrongKind",
        p.seek(d, 0, 0),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "readdir on a file handle is WrongKind",
        p.call(syscall::READDIR, [u64::from(f.to_raw()), 0, DATA, 256, 0]),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "a file handle as a path base is WrongKind",
        p.open(f, "x", READ),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "a console handle as a path base is WrongKind",
        p.mkdir(console, "x"),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "DIRECTORY on a file is NotDirectory",
        p.open(rw, "f", READ | DIRECTORY),
        Err(AxiomError::NotDirectory),
    );
    c.expect(
        "a file inside a path is NotDirectory",
        p.open(rw, "f/x", READ),
        Err(AxiomError::NotDirectory),
    );
    c.expect(
        "TRUNCATE on a directory is IsDirectory",
        p.open(rw, "d", READ | WRITE | TRUNCATE),
        Err(AxiomError::IsDirectory),
    );
    c.expect(
        "unlink of a directory is IsDirectory",
        p.unlink(rw, "d"),
        Err(AxiomError::IsDirectory),
    );
    c.expect(
        "rmdir of a file is NotDirectory",
        p.rmdir(rw, "f"),
        Err(AxiomError::NotDirectory),
    );
    c.expect(
        "mkdir over a file is AlreadyExists",
        p.mkdir(rw, "f"),
        Err(AxiomError::AlreadyExists),
    );
    c.expect(
        "exclusive create of an existing file is AlreadyExists",
        p.open(rw, "f", CREATE | EXCLUSIVE | READ),
        Err(AxiomError::AlreadyExists),
    );
    c.expect(
        "opening a missing name is NotFound",
        p.open(rw, "missing", READ),
        Err(AxiomError::NotFound),
    );
    let inner = p
        .open(rw, "d/inner", CREATE | READ)
        .expect("create d/inner");
    p.close(inner).expect("close inner");
    c.expect(
        "rmdir of a non-empty directory is NotEmpty",
        p.rmdir(rw, "d"),
        Err(AxiomError::NotEmpty),
    );
    c.expect(
        "moving a directory beneath itself is InvalidArgument",
        p.rename(rw, "d", "d/x"),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "renaming a file over a directory is IsDirectory",
        p.rename(rw, "d/inner", "d"),
        Err(AxiomError::IsDirectory),
    );
    p.unlink(rw, "d/inner").expect("unlink inner");
    p.close(d).expect("close d");
    p.close(f).expect("close f");
    filesystem::check().expect("consistent after misuse");
}

fn paths(c: &mut Checks, p: &mut Proxy, rw: Handle) {
    let before = filesystem::usage();
    let long_name = "n".repeat(abi::fs::MAX_NAME + 1);
    let deep = "d/".repeat(abi::fs::MAX_DEPTH + 1);
    let too_long = "a/".repeat(abi::fs::MAX_PATH / 2) + "b";
    let cases: [(&str, &[u8]); 9] = [
        ("an embedded NUL", b"f\0x"),
        ("invalid UTF-8", b"f\xff"),
        ("a truncated UTF-8 sequence", b"\xc3"),
        ("a control character", b"f\nx"),
        ("a leading ..", b"../f"),
        ("an escaping ..", b"d/../../f"),
        ("an over-long name", long_name.as_bytes()),
        ("an over-deep path", deep.as_bytes()),
        ("an over-long path", too_long.as_bytes()),
    ];
    for (name, path) in cases {
        c.expect(
            &format!("a path with {name} is InvalidPath"),
            p.open_bytes(rw, path, CREATE | READ | WRITE),
            Err(AxiomError::InvalidPath),
        );
    }
    let (pointer, length) = p.path(PATH_A, b"../x");
    c.expect(
        "mkdir with an escaping path is InvalidPath",
        p.call(
            syscall::MKDIR,
            [u64::from(rw.to_raw()), pointer, length, 0, 0],
        ),
        Err(AxiomError::InvalidPath),
    );
    c.expect(
        "renaming onto the base itself is InvalidPath",
        p.rename(rw, "f", "/"),
        Err(AxiomError::InvalidPath),
    );
    for (name, pointer, length) in [
        ("an unmapped path pointer", user::WINDOW_START, 4),
        ("an overflowing path range", u64::MAX - 1, 4),
        ("a kernel-half path pointer", 0xffff_8000_0000_0000, 4),
    ] {
        c.expect(
            &format!("{name} is InvalidArgument"),
            p.call(
                syscall::OPEN,
                [u64::from(rw.to_raw()), pointer, length, READ, 0],
            ),
            Err(AxiomError::InvalidArgument),
        );
    }
    c.expect(
        "rejected paths changed nothing",
        filesystem::usage(),
        before,
    );
    filesystem::check().expect("consistent after path checks");
}

fn capacity(c: &mut Checks, p: &mut Proxy, rw: Handle) {
    let limits = filesystem::LIMITS;
    let before = filesystem::usage().expect("usage");

    // Entries per directory.
    p.mkdir(rw, "full").expect("mkdir full");
    for index in 0..limits.entries_per_directory {
        let file = p
            .open(rw, &format!("full/f{index}"), CREATE | READ)
            .expect("create");
        p.close(file).expect("close");
    }
    c.expect(
        "a full directory refuses another entry with NoSpace",
        p.open(rw, "full/extra", CREATE | READ),
        Err(AxiomError::NoSpace),
    );
    c.expect(
        "a full directory refuses mkdir with NoSpace",
        p.mkdir(rw, "full/extra"),
        Err(AxiomError::NoSpace),
    );

    // Nodes: fill the table from another directory.
    p.mkdir(rw, "more").expect("mkdir more");
    let mut index = 0;
    let error = loop {
        match p.open(rw, &format!("more/n{index}"), CREATE | READ) {
            Ok(file) => p.close(file).expect("close"),
            Err(error) => break error,
        }
        index += 1;
    };
    c.expect(
        "the node table fills with NoSpace",
        error,
        AxiomError::NoSpace,
    );
    c.expect(
        "the node count stops at the limit",
        filesystem::usage().expect("usage").nodes,
        limits.nodes,
    );
    let full = filesystem::usage();
    c.expect(
        "mkdir with no nodes left is NoSpace",
        p.mkdir(rw, "extra"),
        Err(AxiomError::NoSpace),
    );
    c.expect("failed creates changed nothing", filesystem::usage(), full);
    filesystem::check().expect("consistent at the node limit");
    for name in 0..index {
        p.unlink(rw, &format!("more/n{name}")).expect("unlink");
    }
    for name in 0..limits.entries_per_directory {
        p.unlink(rw, &format!("full/f{name}")).expect("unlink");
    }
    p.rmdir(rw, "more").expect("rmdir more");
    p.rmdir(rw, "full").expect("rmdir full");
    c.expect(
        "removing everything restored the usage",
        filesystem::usage(),
        Some(before),
    );

    // File size and the data budget.
    let big = p
        .open(rw, "big", CREATE | READ | WRITE)
        .expect("create big");
    let head = pattern(512, 9);
    p.write_file(big, DATA, &head).expect("write head");
    p.seek(big, limits.file_size as i64, abi::fs::SEEK_SET)
        .expect("seek");
    c.expect(
        "writing past the file-size limit is NoSpace",
        p.write_file(big, DATA, b"x"),
        Err(AxiomError::NoSpace),
    );
    c.expect(
        "truncating past the file-size limit is NoSpace",
        p.truncate(big, limits.file_size + 1),
        Err(AxiomError::NoSpace),
    );
    // One byte per block (its last), across as many files as it takes,
    // fills whatever budget is left without touching the head.
    let mut fillers = alloc::vec::Vec::new();
    let mut file = big;
    'fill: for index in 0.. {
        if index > 0 {
            let name = alloc::format!("fill{index}");
            file = p
                .open(rw, &name, CREATE | READ | WRITE)
                .expect("create a filler");
            fillers.push((file, name));
        }
        for block in 0..limits.file_size / BLOCK {
            if filesystem::usage().expect("usage").data_bytes == limits.data_bytes {
                break 'fill;
            }
            p.seek(file, (block * BLOCK + BLOCK - 1) as i64, abi::fs::SEEK_SET)
                .expect("seek");
            p.write_file(file, DATA, b"b").expect("fill a block");
        }
    }
    c.expect(
        "the data budget is full",
        filesystem::usage().expect("usage").data_bytes,
        limits.data_bytes,
    );
    let third = p
        .open(rw, "big3", CREATE | READ | WRITE)
        .expect("create big3");
    let at_limit = filesystem::usage();
    c.expect(
        "a write needing a block past the budget is NoSpace",
        p.write_file(third, DATA, b"x"),
        Err(AxiomError::NoSpace),
    );
    c.expect(
        "the failed write changed nothing",
        (filesystem::usage(), p.stat(third).expect("stat").size),
        (at_limit, 0),
    );
    p.seek(big, 0, abi::fs::SEEK_SET).expect("seek");
    c.expect(
        "an existing file is intact",
        p.read_file(big, DATA, 512).expect("read"),
        head,
    );
    p.seek(big, 0, abi::fs::SEEK_SET).expect("seek");
    c.expect(
        "overwriting allocated blocks needs no space",
        p.write_file(big, DATA, b"over"),
        Ok(4),
    );
    filesystem::check().expect("consistent at the data limit");

    // The process's handle table fills; a refused open pins nothing.
    let mut opened = alloc::vec::Vec::new();
    let error = loop {
        match p.open(rw, "big", READ) {
            Ok(handle) => opened.push(handle),
            Err(error) => break error,
        }
    };
    let pins = filesystem::usage().expect("usage").pins;
    c.expect(
        "a full handle table is OutOfMemory",
        error,
        AxiomError::OutOfMemory,
    );
    c.expect(
        "the refused open left no pin behind",
        p.open(rw, "big", READ),
        Err(AxiomError::OutOfMemory),
    );
    c.expect(
        "pins are unchanged",
        filesystem::usage().expect("usage").pins,
        pins,
    );

    // Creating or truncating needs a handle slot and an object slot first.
    refuse_mutating_opens(c, p, rw, big, "a full handle table", "no-handle-slot");
    let freed = opened.pop().expect("an open handle");
    p.close(freed).expect("close");
    c.expect(
        "a full handle table: the refused create left no file",
        p.open(rw, "no-handle-slot", READ),
        Err(AxiomError::NotFound),
    );

    let placeholders = fill_arena();
    refuse_mutating_opens(c, p, rw, big, "a full object arena", "no-object-slot");
    release_placeholders(&placeholders);
    c.expect(
        "a full object arena: the refused create left no file",
        p.open(rw, "no-object-slot", READ),
        Err(AxiomError::NotFound),
    );

    let (filler_handles, filler_names): (alloc::vec::Vec<_>, alloc::vec::Vec<_>) =
        fillers.into_iter().unzip();
    for handle in opened.into_iter().chain([big, third]).chain(filler_handles) {
        p.close(handle).expect("close");
    }
    for name in ["big", "big3"]
        .into_iter()
        .chain(filler_names.iter().map(alloc::string::String::as_str))
    {
        p.unlink(rw, name).expect("unlink");
    }
    c.expect(
        "closing and unlinking restored the usage",
        filesystem::usage(),
        Some(before),
    );
}

/// With no slot left for the new handle or object, an `open` that would
/// create a file or truncate `big` fails and changes nothing (V4).
fn refuse_mutating_opens(
    c: &mut Checks,
    p: &mut Proxy,
    rw: Handle,
    big: Handle,
    scenario: &str,
    new_name: &str,
) {
    let usage = filesystem::usage();
    let size = p.stat(big).expect("stat").size;
    assert!(size > 0, "the file to truncate has content");

    c.expect(
        &format!("{scenario}: creating a file is OutOfMemory"),
        p.open(rw, new_name, CREATE | READ),
        Err(AxiomError::OutOfMemory),
    );
    c.expect(
        &format!("{scenario}: truncating a file is OutOfMemory"),
        p.open(rw, "big", READ | WRITE | TRUNCATE),
        Err(AxiomError::OutOfMemory),
    );
    c.expect(
        &format!("{scenario}: the refused opens changed nothing"),
        (filesystem::usage(), p.stat(big).expect("stat").size),
        (usage, size),
    );
}

/// Takes every free object slot with placeholders, which hold no resources.
fn fill_arena() -> Vec<ObjectId> {
    objects::with_objects(|arena, _| {
        let mut placeholders = Vec::new();
        while let Ok(id) = arena.insert(Object::Heap) {
            placeholders.push(id);
        }
        placeholders
    })
}

fn release_placeholders(placeholders: &[ObjectId]) {
    objects::with_objects(|arena, _| {
        for &id in placeholders {
            arena.release(id).expect("release a placeholder");
        }
    });
}
