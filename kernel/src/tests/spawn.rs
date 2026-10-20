//! `test-spawn`: user-space `spawn` and `wait`, driven from ring 3 by
//! the syscall proxy acting as a user parent.
//!
//! - **Programs:** `/bin` programs run, report their status, and crash
//!   contained.
//! - **Grants:** a child holds exactly the handles and rights granted;
//!   rights never grow, and a child without `WRITE` cannot write.
//! - **Validation:** every malformed request, and every non-program file,
//!   is refused before anything is built.
//! - **Leaks:** repeated spawn/wait/crash cycles, from the proxy and from a
//!   scripted `sh`, leave every count at its baseline, including file-system
//!   usage.
//! - **Lifetimes:** closing a child's handle, or destroying its parent,
//!   kills it; running out of threads is an error, not a crash.

use abi::fs::{CREATE, EXCLUSIVE, SEEK_SET};
use abi::process::{ExitStatus, MAX_ARGS, MAX_PROGRAM_BYTES};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use alloc::format;
use alloc::vec::Vec;

use crate::console::shell::ShellTask;
use crate::filesystem;
use crate::process::loader;
use crate::scheduler::clock;
use crate::scheduler::task::Executor;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, PATH_A, Proxy};
use crate::{console, objects, scheduler};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// `sh` commands for the scripted cycles.
const SH_CYCLES: usize = 10;

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

/// Opens `path` beneath `dir`, spawns it, waits, and closes both handles.
fn run_program(
    p: &mut Proxy,
    dir: Handle,
    path: &str,
    grants: &[(Handle, Rights)],
    args: &[u8],
) -> Result<ExitStatus, AxiomError> {
    let file = p.open(dir, path, READ)?;
    let child = p.spawn(file, grants, args);
    p.close(file).expect("close program file");
    let child = child?;
    let status = p.wait(child);
    p.close(child).expect("close child");
    status
}

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let rwd = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
    let (mut p, handles) = Proxy::new(&[
        (boot.console, rwd),
        (boot.root, rwd),
        (boot.root, Rights::READ | Rights::DUPLICATE),
    ]);
    let (console, root, read_only_root) = (handles[0], handles[1], handles[2]);
    let mut c = Checks::new("spawn");

    programs(&mut c, &mut p, console, root);
    grants(&mut c, &mut p, console, root, read_only_root);
    cycles(&mut c, &mut p, console, root);
    refusals(&mut c, &mut p, console, root);
    lifetimes(&mut c, &mut p, console, root);

    // Destroying the parent kills every child it still holds.
    let (children, error) = spawn_until_refused(&mut p, console, root);
    c.expect(
        "spawning past the thread limit is OutOfMemory",
        error,
        AxiomError::OutOfMemory,
    );
    c.expect(
        "the proxy and its children use every ring-0 stack",
        children + 1,
        crate::process::usermode::KERNEL_STACK_SLOTS,
    );

    drop(p);
    c.expect(
        "destroying the parent killed its children; counts at baseline",
        counts(),
        baseline.clone(),
    );
    c.expect(
        "no killed child still claims the console",
        scheduler::console_input_claimed(),
        false,
    );

    foreground(&mut c);
    c.expect(
        "after the kernel shell's session, counts at baseline",
        counts(),
        baseline,
    );
    filesystem::check().expect("consistent tree");
    c.finish();
}

/// Spawns `sh` children until the spawn is refused; returns how many were
/// started and the refusal.
fn spawn_until_refused(p: &mut Proxy, console: Handle, root: Handle) -> (usize, AxiomError) {
    let mut children = 0;
    loop {
        let file = p.open(root, "bin/sh", READ).expect("open sh");
        let spawned = p.spawn(
            file,
            &[
                (console, Rights::READ | Rights::WRITE),
                (root, Rights::READ),
            ],
            b"",
        );
        p.close(file).expect("close");

        match spawned {
            Ok(_) => children += 1,
            Err(error) => return (children, error),
        }
    }
}

/// The kernel shell's foreground child owns the input from the moment it
/// starts: lines typed ahead of `usermode sh` reach `sh`, even though `sh`
/// has not run (let alone blocked in `read`) when they arrive.
fn foreground(c: &mut Checks) {
    let live = || objects::stats().live(ObjectKind::Process);

    console::inject_input(b"usermode sh\rhello\rexit\r");
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 1> = Executor::new();
    executor.spawn(&mut shell).expect("spawn the kernel shell");
    executor.run_until(|| live() == 1);
    c.expect(
        "the typed-ahead lines wait for the foreground sh",
        console::input_available(),
        true,
    );

    let deadline = clock::ticks() + 500;
    executor.run_until(|| live() == 0 || clock::ticks() > deadline);
    c.expect(
        "sh ran them and exited; the kernel shell reaped it",
        live(),
        0,
    );
}

fn programs(c: &mut Checks, p: &mut Proxy, console: Handle, root: Handle) {
    let write_console = [(console, Rights::WRITE)];

    c.expect(
        "hello exits 42",
        run_program(p, root, "bin/hello", &write_console, b""),
        Ok(ExitStatus::Exited(42)),
    );
    c.expect(
        "crash is terminated by a page fault",
        run_program(p, root, "bin/crash", &write_console, b""),
        Ok(ExitStatus::Faulted(14)),
    );

    let both = [
        (console, Rights::READ | Rights::WRITE),
        (root, Rights::READ | Rights::WRITE),
    ];
    c.expect(
        "mkdir with arguments creates a directory",
        run_program(p, root, "bin/mkdir", &both, b"/made"),
        Ok(ExitStatus::Exited(0)),
    );
    c.expect(
        "write with arguments writes a file",
        run_program(p, root, "bin/write", &both, b"/made/note.txt spawned text"),
        Ok(ExitStatus::Exited(0)),
    );

    let note = p.open(root, "made/note.txt", READ).expect("open the note");
    c.expect(
        "the note holds the arguments' text",
        p.read_file(note, DATA, 64).expect("read"),
        b"spawned text\n".to_vec(),
    );
    p.close(note).expect("close");

    c.expect(
        "cat of a missing file exits 1",
        run_program(p, root, "bin/cat", &both, b"/missing"),
        Ok(ExitStatus::Exited(1)),
    );
    c.expect(
        "cat with no base directory is a usage error",
        run_program(p, root, "bin/cat", &write_console, b"/made/note.txt"),
        Ok(ExitStatus::Exited(2)),
    );
    c.expect(
        "the longest argument string is accepted",
        run_program(p, root, "bin/hello", &write_console, &[b'a'; MAX_ARGS]),
        Ok(ExitStatus::Exited(42)),
    );

    p.unlink(root, "made/note.txt").expect("unlink");
    p.rmdir(root, "made").expect("rmdir");
}

fn grants(c: &mut Checks, p: &mut Proxy, console: Handle, root: Handle, read_only: Handle) {
    let file = p.open(root, "bin/hello", READ).expect("open hello");
    let child = p
        .spawn(
            file,
            &[
                (console, Rights::READ | Rights::WRITE),
                (read_only, Rights::READ),
            ],
            b"",
        )
        .expect("spawn hello");
    p.close(file).expect("close");

    c.expect(
        "wait reports the exit",
        p.wait(child),
        Ok(ExitStatus::Exited(42)),
    );
    c.expect(
        "waiting again reports the same exit",
        p.wait(child),
        Ok(ExitStatus::Exited(42)),
    );
    c.expect(
        "the child holds exactly the granted handles and rights, in order",
        p.child_grants(child),
        Ok((
            alloc::vec![
                (ObjectKind::Console, Rights::READ | Rights::WRITE),
                (ObjectKind::Directory, Rights::READ),
            ],
            2,
        )),
    );
    c.expect(
        "the process handle cannot be duplicated (READ only)",
        p.duplicate(child, Rights::READ),
        Err(AxiomError::AccessDenied),
    );

    p.close(child).expect("close child");
    c.expect(
        "a closed process handle is invalid",
        p.wait(child),
        Err(AxiomError::InvalidHandle),
    );

    let hello = p.open(root, "bin/hello", READ).expect("open hello");
    c.expect(
        "granting more rights than held is AccessDenied",
        p.spawn(hello, &[(read_only, Rights::READ | Rights::WRITE)], b""),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "granting a handle without DUPLICATE is AccessDenied",
        p.spawn(hello, &[(hello, Rights::READ)], b""),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "granting an invalid handle is InvalidHandle",
        p.spawn(hello, &[(Handle::from_raw(0x00ff_0003), Rights::READ)], b""),
        Err(AxiomError::InvalidHandle),
    );
    p.close(hello).expect("close");

    c.expect(
        "a child without WRITE on the directory cannot write",
        run_program(
            p,
            root,
            "bin/write",
            &[(console, Rights::WRITE), (read_only, Rights::READ)],
            b"/denied.txt x",
        ),
        Ok(ExitStatus::Exited(1)),
    );
    c.expect(
        "and nothing was created",
        p.open(root, "denied.txt", READ),
        Err(AxiomError::NotFound),
    );
}

fn cycles(c: &mut Checks, p: &mut Proxy, console: Handle, root: Handle) {
    let before = counts();
    let both = [
        (console, Rights::READ | Rights::WRITE),
        (root, Rights::READ | Rights::WRITE),
    ];

    for _ in 0..10 {
        assert_eq!(
            run_program(p, root, "bin/hello", &both, b""),
            Ok(ExitStatus::Exited(42))
        );
        assert_eq!(
            run_program(p, root, "bin/crash", &both, b""),
            Ok(ExitStatus::Faulted(14))
        );
        assert_eq!(
            run_program(p, root, "bin/ls", &both, b"/bin"),
            Ok(ExitStatus::Exited(0))
        );
    }
    c.expect(
        "30 spawn/wait/close cycles left counts at baseline",
        counts(),
        before.clone(),
    );

    // The same through `sh`, fed a script through the input ring.
    let script = format!("{}exit\r", "hello\rcrash\r".repeat(SH_CYCLES));
    assert!(script.len() < 256, "the script fits the input ring");
    let file = p.open(root, "bin/sh", READ).expect("open sh");
    let sh = p
        .spawn(
            file,
            &[
                (console, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
                (root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
            ],
            b"",
        )
        .expect("spawn sh");
    p.close(file).expect("close");

    console::inject_input(script.as_bytes());
    c.expect(
        "sh ran the script and exited 0",
        p.wait(sh),
        Ok(ExitStatus::Exited(0)),
    );

    p.close(sh).expect("close sh");
    c.expect(
        "20 programs run by sh left counts at baseline",
        counts(),
        before,
    );
}

fn refusals(c: &mut Checks, p: &mut Proxy, console: Handle, root: Handle) {
    let before = counts();
    let hello = p.open(root, "bin/hello", READ).expect("open hello");
    let call = |p: &mut Proxy, file: Handle, grants: u64, count: u64, args: u64, len: u64| {
        p.call(syscall::SPAWN, [raw(file), grants, count, args, len])
    };

    c.expect(
        "five grants is InvalidArgument",
        call(p, hello, PATH_A, 5, PATH_A, 0),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "an over-long argument string is InvalidArgument",
        call(p, hello, PATH_A, 0, DATA, MAX_ARGS as u64 + 1),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "an unmapped grants pointer is InvalidArgument",
        call(p, hello, user::WINDOW_START, 1, PATH_A, 0),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "a kernel-half arguments pointer is InvalidArgument",
        call(p, hello, PATH_A, 0, 0xffff_8000_0000_0000, 4),
        Err(AxiomError::InvalidArgument),
    );

    let mut record = abi::process::Grant {
        handle: console,
        rights: Rights::READ,
    }
    .encode();
    record[4] = 0x10;
    p.write(PATH_A, &record);
    c.expect(
        "unknown rights bits in a grant are InvalidArgument",
        call(p, hello, PATH_A, 1, PATH_A, 0),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "spawning from a directory handle is WrongKind",
        call(p, root, PATH_A, 0, PATH_A, 0),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "spawning from the console is WrongKind",
        call(p, console, PATH_A, 0, PATH_A, 0),
        Err(AxiomError::WrongKind),
    );

    let write_only = p.open(root, "bin/hello", WRITE).expect("open write-only");
    c.expect(
        "spawning from a file without READ is AccessDenied",
        call(p, write_only, PATH_A, 0, PATH_A, 0),
        Err(AxiomError::AccessDenied),
    );
    p.close(write_only).expect("close");

    c.expect(
        "wait on a non-process handle is WrongKind",
        p.wait(console),
        Err(AxiomError::WrongKind),
    );
    p.close(hello).expect("close");

    // Files that are not programs.
    let image = loader::boot_program("hello").expect("hello image");
    let mut corrupt = image.to_vec();
    corrupt[1] = b'X';
    let cases: [(&str, Vec<u8>); 3] = [
        ("text", b"not a program\n".to_vec()),
        ("bad-magic", corrupt),
        ("truncated", image[..100].to_vec()),
    ];

    p.mkdir(root, "junk").expect("mkdir junk");
    for (name, bytes) in &cases {
        let path = format!("junk/{name}");
        let file = p
            .open(root, &path, CREATE | EXCLUSIVE | READ | WRITE)
            .expect("create");
        for chunk in bytes.chunks(1024) {
            p.write_file(file, DATA, chunk).expect("write");
        }
        p.seek(file, 0, SEEK_SET).expect("seek");

        c.expect(
            &format!("a {name} file is InvalidImage"),
            p.spawn(file, &[], b""),
            Err(AxiomError::InvalidImage),
        );
        p.close(file).expect("close");
        p.unlink(root, &path).expect("unlink");
    }

    let big = p
        .open(root, "junk/big", CREATE | READ | WRITE)
        .expect("create big");
    p.truncate(big, MAX_PROGRAM_BYTES + 1).expect("extend");

    c.expect(
        "a file larger than any program is InvalidImage",
        p.spawn(big, &[], b""),
        Err(AxiomError::InvalidImage),
    );
    p.close(big).expect("close");
    p.unlink(root, "junk/big").expect("unlink");
    p.rmdir(root, "junk").expect("rmdir");

    let empty = p.open(root, "", READ).expect("open the base");
    c.expect(
        "an empty path names the base directory",
        p.stat(empty).map(|stat| stat.kind),
        Ok(abi::fs::NodeKind::Directory),
    );
    p.close(empty).expect("close");

    c.expect("refused spawns changed nothing", counts(), before);
}

fn lifetimes(c: &mut Checks, p: &mut Proxy, console: Handle, root: Handle) {
    let before = counts();
    let file = p.open(root, "bin/sh", READ).expect("open sh");
    let sh = p
        .spawn(
            file,
            &[
                (console, Rights::READ | Rights::WRITE),
                (root, Rights::READ),
            ],
            b"",
        )
        .expect("spawn sh");
    p.close(file).expect("close");

    while !scheduler::console_input_claimed() {
        scheduler::kernel_yield();
    }
    p.close(sh).expect("kill sh");
    c.expect(
        "closing a blocked child's handle killed it; counts at baseline",
        counts(),
        before,
    );
    c.expect(
        "the killed child no longer claims the console",
        scheduler::console_input_claimed(),
        false,
    );
}
