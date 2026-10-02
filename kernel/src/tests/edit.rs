//! `test-edit`: the editor (M16), run as `/bin/edit` exactly as `sh` would
//! run it (the console and the root directory), with its keystrokes injected
//! into the console input ring. The kernel checks every result through
//! file syscalls (the syscall proxy, holding a root handle).
//!
//! - **Editing:** a new file is created on save; an existing one is edited
//!   with arrows, Home/End, Delete, and Backspace-free insertion; reopening
//!   shows the saved text; save as writes a new name and keeps the old one.
//! - **Quitting:** with unsaved changes, the first Ctrl-Q only warns; a
//!   second quits and discards; any other key keeps editing.
//! - **Temporary names:** an existing `.EDIT-0.TMP` (another case) is never
//!   reused or touched.
//! - **Limits:** a file over 64 KiB, or a directory, is not opened; a full
//!   buffer refuses input; a file of exactly 64 KiB opens.
//! - **Storage failures:** on a nearly-full disk the save fails with
//!   `NoSpace`; with device writes failing, with `Io` (and the disk
//!   degrades); on the remounted, read-only disk, with `Unsupported`. Each
//!   time the file is unchanged and no temporary file is left.
//! - **Leaks:** every count returns to its baseline.
//!
//! Keys are injected only while the ring is empty, so none are dropped, and
//! every session must consume exactly its keys.

use abi::fs::{CREATE, DIRECTORY, TRUNCATE};
use abi::{AxiomError, Handle, Rights};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;
use fat32::Mode;

use crate::arch::ring3::UserReturn;
use crate::console::{self, println};
use crate::devices::block;
use crate::filesystem;
use crate::objects;
use crate::process::{self, loader};
use crate::scheduler::{self, clock};
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// The editor's buffer limit (`edit_core::MAX_BYTES`).
const MAX_BYTES: usize = 64 * 1024;
/// Keys injected at a time (the ring holds 255).
const CHUNK: usize = 128;
/// Ticks a session may take.
const SESSION_TICKS: u64 = 3000;

const SAVE: &[u8] = b"\x13";
const SAVE_AS: &[u8] = b"\x17";
const QUIT: &[u8] = b"\x11";

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("edit: {name} ok");
    }
}

/// Runs `edit <args>`, typing `keys`; returns its exit status.
fn session(args: &str, keys: &[u8]) -> u64 {
    let child = loader::start_program("edit", args.as_bytes()).expect("start edit");
    let mut fed = 0;
    let deadline = clock::ticks() + SESSION_TICKS;
    let status = loop {
        if fed < keys.len() && !console::input_available() {
            let end = (fed + CHUNK).min(keys.len());
            console::inject_input(&keys[fed..end]);
            fed = end;
        }
        match process::try_wait(child).expect("try_wait") {
            Some(UserReturn::Exited(code)) => break code,
            Some(other) => panic!("edit {args}: {other:?}"),
            None => {}
        }
        assert!(clock::ticks() < deadline, "edit {args} did not finish");
        scheduler::kernel_yield();
    };
    process::close(child).expect("close edit");
    // The editor's last frame ends without a newline.
    console::write_str("\n");
    assert_eq!(
        fed,
        keys.len(),
        "edit {args} quit before all its keys were sent"
    );
    assert!(!console::input_available(), "edit {args} left keys unread");
    status
}

fn keys(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn read_all(p: &mut Proxy, root: Handle, path: &str) -> Result<Vec<u8>, AxiomError> {
    let file = p.open(root, path, READ)?;
    let mut bytes = Vec::new();
    let result = loop {
        match p.read_file(file, DATA, 1000) {
            Ok(piece) if piece.is_empty() => break Ok(()),
            Ok(piece) => bytes.extend_from_slice(&piece),
            Err(error) => break Err(error),
        }
    };
    p.close(file).expect("close");
    result.map(|()| bytes)
}

fn put(p: &mut Proxy, root: Handle, path: &str, data: &[u8]) {
    let file = p
        .open(root, path, CREATE | TRUNCATE | WRITE)
        .expect("create");
    for piece in data.chunks(1000) {
        p.write_file(file, DATA, piece).expect("write");
    }
    p.close(file).expect("close");
}

fn names(p: &mut Proxy, root: Handle, path: &str) -> Vec<String> {
    let dir = p.open(root, path, READ | DIRECTORY).expect("open dir");
    let listed = p.list(dir).expect("list");
    p.close(dir).expect("close");
    listed.into_iter().map(|(name, _)| name).collect()
}

/// Whether a temporary file was left in `path`.
fn temp_left(p: &mut Proxy, root: Handle, path: &str) -> bool {
    names(p, root, path)
        .iter()
        .any(|name| name.to_ascii_lowercase().starts_with(".edit-"))
}

pub fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let (mut p, handles) =
        Proxy::new(&[(boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE)]);
    let root = handles[0];
    let mut c = Checks { passed: 0 };

    editing(&mut c, &mut p, root);
    quitting(&mut c, &mut p, root);
    temporary_names(&mut c, &mut p, root);
    limits(&mut c, &mut p, root);
    storage_failures(&mut c, &mut p, root);

    drop(p);
    c.expect("every count is back at its baseline", counts(), baseline);
    filesystem::check().expect("consistent RAM tree");
    let report = filesystem::disk_check()
        .expect("mounted")
        .expect("the disk is consistent");
    c.expect("the disk is consistent", report.lost_clusters, 0);
    println!("test edit: {} checks passed", c.passed);
}

fn editing(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.expect(
        "a new file's session ends with status 0",
        session("disk/notes/new.txt", &keys(&[b"hello\rworld", SAVE, QUIT])),
        0,
    );
    c.expect(
        "the new file holds what was typed",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(b"hello\nworld".to_vec()),
    );
    session(
        "disk/notes/todo.txt",
        &keys(&[b"\x1b[F twice\x1b[Bdone", SAVE, QUIT]),
    );
    c.expect(
        "an existing file is edited at End and on the next line",
        read_all(p, root, "disk/notes/todo.txt"),
        Ok(b"read the FAT twice\ndone".to_vec()),
    );
    // Down, Home, Delete, a capital, Up (to the goal column), End.
    session(
        "disk/notes/new.txt",
        &keys(&[b"\x1b[B\x1b[H\x1b[3~W\x1b[A\x1b[F!", SAVE, QUIT]),
    );
    c.expect(
        "reopening edits the saved text where the keys say",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(b"hello!\nWorld".to_vec()),
    );
    // Save as: erase "new.txt" from the prompt, type a new name.
    session(
        "disk/notes/new.txt",
        &keys(&[SAVE_AS, &[0x7f; 7], b"copy.md\rC", SAVE, QUIT]),
    );
    c.expect(
        "save as writes the new name, and later saves follow it",
        read_all(p, root, "disk/notes/copy.md"),
        Ok(b"Chello!\nWorld".to_vec()),
    );
    c.expect(
        "the original name is unchanged",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(b"hello!\nWorld".to_vec()),
    );
    session("scratch.txt", &keys(&[b"in RAM", SAVE, QUIT]));
    c.expect(
        "the editor works on the RAM file system too",
        read_all(p, root, "scratch.txt"),
        Ok(b"in RAM".to_vec()),
    );
    p.unlink(root, "scratch.txt").expect("unlink scratch");
    c.expect(
        "no temporary file is left",
        temp_left(p, root, "disk/notes"),
        false,
    );
}

fn quitting(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.expect(
        "quitting twice with unsaved changes ends the session",
        session("disk/notes/new.txt", &keys(&[b"X", QUIT, QUIT])),
        0,
    );
    c.expect(
        "and discards them",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(b"hello!\nWorld".to_vec()),
    );
    session("disk/notes/new.txt", &keys(&[b"X", QUIT, b"Y", SAVE, QUIT]));
    c.expect(
        "a key after the warning keeps editing, and is kept",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(b"XYhello!\nWorld".to_vec()),
    );
}

fn temporary_names(c: &mut Checks, p: &mut Proxy, root: Handle) {
    put(p, root, "disk/notes/.EDIT-0.TMP", b"keep");
    session("disk/notes/todo.txt", &keys(&[b"#", SAVE, QUIT]));
    c.expect(
        "a save beside an existing temporary name succeeds",
        read_all(p, root, "disk/notes/todo.txt"),
        Ok(b"#read the FAT twice\ndone".to_vec()),
    );
    c.expect(
        "without touching it (names ignore case on the disk)",
        read_all(p, root, "disk/notes/.edit-0.tmp"),
        Ok(b"keep".to_vec()),
    );
    p.unlink(root, "disk/notes/.EDIT-0.TMP").expect("unlink");
    c.expect(
        "and no other temporary file is left",
        temp_left(p, root, "disk/notes"),
        false,
    );
}

fn limits(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.expect(
        "a file over 64 KiB is not opened",
        session("disk/big.bin", b""),
        1,
    );
    c.expect("a directory is not opened", session("disk/notes", b""), 1);
    let full = alloc::vec![b'a'; MAX_BYTES - 3];
    put(p, root, "full.txt", &full);
    session("full.txt", &keys(&[b"0123456789", SAVE, QUIT]));
    let mut expected = b"012".to_vec();
    expected.extend_from_slice(&full);
    c.expect(
        "a full buffer takes only what fits",
        read_all(p, root, "full.txt").map(|bytes| bytes == expected),
        Ok(true),
    );
    c.expect(
        "a file of exactly 64 KiB opens",
        session("full.txt", QUIT),
        0,
    );
    let file = p
        .open(root, "full.txt", WRITE | abi::fs::APPEND)
        .expect("open");
    p.write_file(file, DATA, b"!").expect("append");
    p.close(file).expect("close");
    c.expect("one more byte and it does not", session("full.txt", b""), 1);
    p.unlink(root, "full.txt").expect("unlink full");
}

fn storage_failures(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let todo = read_all(p, root, "disk/notes/todo.txt").expect("todo");
    // Leave one free cluster: a 613-byte temporary file needs two.
    let free = filesystem::disk_free().expect("mounted").expect("free");
    put(
        p,
        root,
        "disk/fill.bin",
        &alloc::vec![0u8; (free as usize - 1) * 512],
    );
    c.expect(
        "the disk is left with one free cluster",
        filesystem::disk_free(),
        Some(Ok(1)),
    );
    session(
        "disk/notes/todo.txt",
        &keys(&[&[b'z'; 600], SAVE, QUIT, QUIT]),
    );
    c.expect(
        "a save on a full disk leaves the file unchanged",
        read_all(p, root, "disk/notes/todo.txt"),
        Ok(todo.clone()),
    );
    c.expect(
        "and no temporary file",
        temp_left(p, root, "disk/notes"),
        false,
    );
    p.unlink(root, "disk/fill.bin").expect("unlink fill");

    // Device writes fail while the volume is unclean.
    let new = read_all(p, root, "disk/notes/new.txt").expect("new");
    let held = p.open(root, "disk/hello.txt", READ | WRITE).expect("open");
    p.write_file(held, DATA, b"h").expect("write");
    block::fail_writes(true);
    session("disk/notes/new.txt", &keys(&[b"Q", SAVE, QUIT, QUIT]));
    block::fail_writes(false);
    c.expect(
        "a save the device fails leaves the file unchanged",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(new.clone()),
    );
    c.expect(
        "and the disk refuses writes from then on",
        filesystem::disk_mode(),
        Some((Mode::ReadWrite, true)),
    );
    p.close(held).expect("close");
    c.expect(
        "the remounted disk is read-only",
        filesystem::remount_disk(),
        Ok(Mode::ReadOnlyUnclean),
    );
    session("disk/notes/new.txt", &keys(&[b"R", SAVE, QUIT, QUIT]));
    c.expect(
        "a save on a read-only disk leaves the file unchanged",
        read_all(p, root, "disk/notes/new.txt"),
        Ok(new),
    );
    c.expect(
        "no temporary file is left after any failure",
        temp_left(p, root, "disk/notes"),
        false,
    );
}
