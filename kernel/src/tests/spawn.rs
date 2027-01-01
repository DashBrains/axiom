//! `test-spawn`: user-space `spawn` and `wait`, driven from ring 3 by
//! the syscall proxy acting as a user parent.
//!
//! - **Programs:** `/bin` programs run, report their status, and crash
//!   contained.
//! - **Grants:** a child holds exactly the handles and rights granted;
//!   rights never grow, and a child without `WRITE` cannot write.
//! - **Validation:** every malformed request, and every non-program file,
//!   is refused before anything is built.
//! - **Starts:** what a child finds in its registers and at the top of its stack, see
//!   `spawn_start`.
//! - **Leaks:** repeated spawn/wait/crash cycles, from the proxy and from a
//!   scripted `sh`, leave every count at its baseline, including file-system
//!   usage.
//! - **Lifetimes:** closing a child's handle, or destroying its parent,
//!   kills it; running out of threads is an error, not a crash.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::fs::{CREATE, EXCLUSIVE, SEEK_SET};
use abi::process::{ExitStatus, MAX_ARGS, MAX_PROGRAM_BYTES};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use alloc::format;
use alloc::vec::Vec;

use crate::console::shell::ShellTask;
use crate::filesystem;
use crate::process::loader;
use crate::process::usermode::{KERNEL_STACK_SLOTS, TakenStacks};
use crate::scheduler::clock;
use crate::scheduler::task::Executor;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, PATH_A, Proxy};
use crate::tests::spawn_start::{self, Parent};
use crate::{console, objects, scheduler};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// Kernel stacks that are free for children when the case starts as many as it
/// can.
const FREE_STACKS: usize = 7;
/// `sh` commands for the scripted cycles.
const SH_CYCLES: usize = 10;

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

/// The handles the proxy holds for the case.
#[derive(Clone, Copy)]
struct Handles {
    console: Handle,
    root: Handle,
    /// The root directory, readable and duplicable only.
    read_only_root: Handle,
}

/// A program to run: its path beneath `dir`, and what the child is given.
struct Run<'a> {
    dir: Handle,
    path: &'a str,
    grants: &'a [(Handle, Rights)],
    args: &'a [u8],
}

/// Opens the program, spawns it, waits, and closes both handles.
fn run_program(p: &mut Proxy, run: Run<'_>) -> Result<ExitStatus, AxiomError> {
    let file = p.open(run.dir, run.path, READ)?;
    let child = p.spawn(file, run.grants, run.args);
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
    let handles = Handles {
        console: handles[0],
        root: handles[1],
        read_only_root: handles[2],
    };
    let mut c = Checks::new("spawn");

    programs(&mut c, &mut p, handles);
    grants(&mut c, &mut p, handles);
    cycles(&mut c, &mut p, handles);
    refusals(&mut c, &mut p, handles);
    lifetimes(&mut c, &mut p, handles);
    let mut parent = Parent {
        proxy: &mut p,
        root: handles.root,
        grants: [
            (handles.console, ObjectKind::Console),
            (handles.root, ObjectKind::Directory),
            (handles.read_only_root, ObjectKind::Directory),
        ],
    };
    spawn_start::run(&mut c, &mut parent);

    // Destroying the parent kills every child it still holds.
    let taken = TakenStacks::all_but(FREE_STACKS);
    let (children, error) = spawn_until_refused(&mut p, handles.console, handles.root);
    c.check("spawning past the thread limit is OutOfMemory")
        .equals(error, AxiomError::OutOfMemory);
    c.check("the proxy and its children use every ring-0 stack")
        .equals(
            (children, taken.count() + children + 1),
            (FREE_STACKS, KERNEL_STACK_SLOTS),
        );

    drop(p);
    drop(taken);
    c.check("destroying the parent killed its children; counts at baseline")
        .equals(counts(), baseline.clone());
    c.check("no killed child still claims the console")
        .equals(console::is_input_claimed(), false);

    foreground(&mut c);
    c.check("after the kernel shell's session, counts at baseline")
        .equals(counts(), baseline);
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
    use vfs::FileSystem;

    let live = || objects::stats().live(ObjectKind::Process);

    console::inject_input(b"usermode sh\rmkdir /ahead\rhello\rexit\r");
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 1> = Executor::new();
    executor.spawn(&mut shell).expect("spawn the kernel shell");
    let deadline = clock::ticks() + 500;
    let mut started = false;
    executor.run_until(|| {
        started |= live() > 0;
        (started && live() == 0) || clock::ticks() > deadline
    });
    let removed = filesystem::with_fs(|fs| {
        let root = fs.root();
        fs.rmdir(root, "ahead")
    });
    c.check("the typed-ahead lines wait for the foreground sh")
        .equals(removed, Ok(()));
    c.check("sh ran them and exited; the kernel shell reaped it")
        .equals((started, live()), (true, 0));
}

fn programs(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles { console, root, .. } = handles;
    let write_console = [(console, Rights::WRITE)];

    c.check("hello exits 42").equals(
        run_program(
            p,
            Run {
                dir: root,
                path: "bin/hello",
                grants: &write_console,
                args: b"",
            },
        ),
        Ok(ExitStatus::Exited(42)),
    );
    c.check("crash is terminated by a page fault").equals(
        run_program(
            p,
            Run {
                dir: root,
                path: "bin/crash",
                grants: &write_console,
                args: b"",
            },
        ),
        Ok(ExitStatus::Faulted(14)),
    );

    let both = [
        (console, Rights::READ | Rights::WRITE),
        (root, Rights::READ | Rights::WRITE),
    ];
    c.check("mkdir with arguments creates a directory").equals(
        run_program(
            p,
            Run {
                dir: root,
                path: "bin/mkdir",
                grants: &both,
                args: b"/made",
            },
        ),
        Ok(ExitStatus::Exited(0)),
    );
    c.check("write with arguments writes a file").equals(
        run_program(
            p,
            Run {
                dir: root,
                path: "bin/write",
                grants: &both,
                args: b"/made/note.txt spawned text",
            },
        ),
        Ok(ExitStatus::Exited(0)),
    );

    let note = p.open(root, "made/note.txt", READ).expect("open the note");
    c.check("the note holds the arguments' text").equals(
        p.read_file(note, DATA, 64).expect("read"),
        b"spawned text\n".to_vec(),
    );
    p.close(note).expect("close");

    c.check("cat of a missing file exits 1").equals(
        run_program(
            p,
            Run {
                dir: root,
                path: "bin/cat",
                grants: &both,
                args: b"/missing",
            },
        ),
        Ok(ExitStatus::Exited(1)),
    );
    c.check("cat with no base directory is a usage error")
        .equals(
            run_program(
                p,
                Run {
                    dir: root,
                    path: "bin/cat",
                    grants: &write_console,
                    args: b"/made/note.txt",
                },
            ),
            Ok(ExitStatus::Exited(2)),
        );
    c.check("the longest argument string is accepted").equals(
        run_program(
            p,
            Run {
                dir: root,
                path: "bin/hello",
                grants: &write_console,
                args: &[b'a'; MAX_ARGS],
            },
        ),
        Ok(ExitStatus::Exited(42)),
    );

    p.unlink(root, "made/note.txt").expect("unlink");
    p.rmdir(root, "made").expect("rmdir");
}

fn grants(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles {
        console,
        root,
        read_only_root: read_only,
    } = handles;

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

    c.check("wait reports the exit")
        .equals(p.wait(child), Ok(ExitStatus::Exited(42)));
    c.check("waiting again reports the same exit")
        .equals(p.wait(child), Ok(ExitStatus::Exited(42)));
    c.check("the child holds exactly the granted handles and rights, in order")
        .equals(
            p.child_grants(child),
            Ok((
                alloc::vec![
                    (ObjectKind::Console, Rights::READ | Rights::WRITE),
                    (ObjectKind::Directory, Rights::READ),
                ],
                2,
            )),
        );
    c.check("the process handle cannot be duplicated (READ only)")
        .equals(
            p.duplicate(child, Rights::READ),
            Err(AxiomError::AccessDenied),
        );

    p.close(child).expect("close child");
    c.check("a closed process handle is invalid")
        .equals(p.wait(child), Err(AxiomError::InvalidHandle));

    let hello = p.open(root, "bin/hello", READ).expect("open hello");
    c.check("granting more rights than held is AccessDenied")
        .equals(
            p.spawn(hello, &[(read_only, Rights::READ | Rights::WRITE)], b""),
            Err(AxiomError::AccessDenied),
        );
    c.check("granting a handle without DUPLICATE is AccessDenied")
        .equals(
            p.spawn(hello, &[(hello, Rights::READ)], b""),
            Err(AxiomError::AccessDenied),
        );
    c.check("granting an invalid handle is InvalidHandle")
        .equals(
            p.spawn(hello, &[(Handle::from_raw(0x00ff_0003), Rights::READ)], b""),
            Err(AxiomError::InvalidHandle),
        );
    p.close(hello).expect("close");

    c.check("a child without WRITE on the directory cannot write")
        .equals(
            run_program(
                p,
                Run {
                    dir: root,
                    path: "bin/write",
                    grants: &[(console, Rights::WRITE), (read_only, Rights::READ)],
                    args: b"/denied.txt x",
                },
            ),
            Ok(ExitStatus::Exited(1)),
        );
    c.check("and nothing was created")
        .equals(p.open(root, "denied.txt", READ), Err(AxiomError::NotFound));
}

fn cycles(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles { console, root, .. } = handles;
    let before = counts();
    let both = [
        (console, Rights::READ | Rights::WRITE),
        (root, Rights::READ | Rights::WRITE),
    ];

    for _ in 0..10 {
        assert_eq!(
            run_program(
                p,
                Run {
                    dir: root,
                    path: "bin/hello",
                    grants: &both,
                    args: b""
                }
            ),
            Ok(ExitStatus::Exited(42))
        );
        assert_eq!(
            run_program(
                p,
                Run {
                    dir: root,
                    path: "bin/crash",
                    grants: &both,
                    args: b""
                }
            ),
            Ok(ExitStatus::Faulted(14))
        );
        assert_eq!(
            run_program(
                p,
                Run {
                    dir: root,
                    path: "bin/ls",
                    grants: &both,
                    args: b"/bin"
                }
            ),
            Ok(ExitStatus::Exited(0))
        );
    }
    c.check("30 spawn/wait/close cycles left counts at baseline")
        .equals(counts(), before.clone());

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
    c.check("sh ran the script and exited 0")
        .equals(p.wait(sh), Ok(ExitStatus::Exited(0)));

    p.close(sh).expect("close sh");
    c.check("20 programs run by sh left counts at baseline")
        .equals(counts(), before);
}

fn refusals(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles { console, root, .. } = handles;
    let before = counts();
    let hello = p.open(root, "bin/hello", READ).expect("open hello");
    let call = |p: &mut Proxy, file: Handle, grants: u64, count: u64, args: u64, len: u64| {
        p.call(syscall::SPAWN, [raw(file), grants, count, args, len])
    };

    c.check("five grants is InvalidArgument").equals(
        call(p, hello, PATH_A, 5, PATH_A, 0),
        Err(AxiomError::InvalidArgument),
    );
    c.check("an over-long argument string is InvalidArgument")
        .equals(
            call(p, hello, PATH_A, 0, DATA, MAX_ARGS as u64 + 1),
            Err(AxiomError::InvalidArgument),
        );
    c.check("an unmapped grants pointer is InvalidArgument")
        .equals(
            call(p, hello, user::WINDOW_START, 1, PATH_A, 0),
            Err(AxiomError::InvalidArgument),
        );
    c.check("a kernel-half arguments pointer is InvalidArgument")
        .equals(
            call(
                p,
                hello,
                PATH_A,
                0,
                crate::arch::testing::KERNEL_TEST_ADDRESS,
                4,
            ),
            Err(AxiomError::InvalidArgument),
        );

    let mut record = abi::process::Grant {
        handle: console,
        rights: Rights::READ,
    }
    .encode();
    record[4] = 0x10;
    p.write(PATH_A, &record);
    c.check("unknown rights bits in a grant are InvalidArgument")
        .equals(
            call(p, hello, PATH_A, 1, PATH_A, 0),
            Err(AxiomError::InvalidArgument),
        );
    c.check("spawning from a directory handle is WrongKind")
        .equals(
            call(p, root, PATH_A, 0, PATH_A, 0),
            Err(AxiomError::WrongKind),
        );
    c.check("spawning from the console is WrongKind").equals(
        call(p, console, PATH_A, 0, PATH_A, 0),
        Err(AxiomError::WrongKind),
    );

    let write_only = p.open(root, "bin/hello", WRITE).expect("open write-only");
    c.check("spawning from a file without READ is AccessDenied")
        .equals(
            call(p, write_only, PATH_A, 0, PATH_A, 0),
            Err(AxiomError::AccessDenied),
        );
    p.close(write_only).expect("close");

    c.check("wait on a non-process handle is WrongKind")
        .equals(p.wait(console), Err(AxiomError::WrongKind));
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

        c.check(&format!("a {name} file is InvalidImage"))
            .equals(p.spawn(file, &[], b""), Err(AxiomError::InvalidImage));
        p.close(file).expect("close");
        p.unlink(root, &path).expect("unlink");
    }

    let big = p
        .open(root, "junk/big", CREATE | READ | WRITE)
        .expect("create big");
    p.truncate(big, MAX_PROGRAM_BYTES + 1).expect("extend");

    c.check("a file larger than any program is InvalidImage")
        .equals(p.spawn(big, &[], b""), Err(AxiomError::InvalidImage));
    p.close(big).expect("close");
    p.unlink(root, "junk/big").expect("unlink");
    p.rmdir(root, "junk").expect("rmdir");

    let empty = p.open(root, "", READ).expect("open the base");
    c.check("an empty path names the base directory").equals(
        p.stat(empty).map(|stat| stat.kind),
        Ok(abi::fs::NodeKind::Directory),
    );
    p.close(empty).expect("close");

    c.check("refused spawns changed nothing")
        .equals(counts(), before);
}

fn lifetimes(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles { console, root, .. } = handles;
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

    while !console::is_input_claimed() {
        scheduler::kernel_yield();
    }
    p.close(sh).expect("kill sh");
    c.check("closing a blocked child's handle killed it; counts at baseline")
        .equals(counts(), before);
    c.check("the killed child no longer claims the console")
        .equals(console::is_input_claimed(), false);
}
