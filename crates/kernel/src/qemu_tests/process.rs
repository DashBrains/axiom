//! `test-process`: process, thread, and address-space objects (M9).
//!
//! - Spawning and destroying programs 50 times (including a faulting program
//!   and a loader-rejected image each cycle) leaves every count at its
//!   baseline: frames in use, user pages, address spaces, live objects, kernel
//!   handles, and ring-0 stacks.
//! - The kernel half is identical in every address space, and user pages are
//!   per-address-space and absent from the kernel's own table.
//! - Stale process and thread handles and ids fail after destruction.
//! - Rights cannot escalate across spawn.
//! - The kernel, as parent, waits for and retrieves exit statuses.

use abi::{AxiomError, ObjectKind, Rights};

use crate::arch::ring3::programs::Program;
use crate::arch::ring3::{FaultKind, UserReturn};
use crate::console::println;
use crate::loader::{self, LoadError};
use crate::process::{self, ProgramImage};
use crate::usermode::{self, UserContext};
use crate::{memory, objects};

const CYCLES: u32 = 50;

#[derive(Debug, PartialEq, Eq)]
struct Counts {
    frames_in_use: u64,
    user_pages: u64,
    address_spaces: usize,
    live_objects: usize,
    processes: usize,
    threads: usize,
    spaces: usize,
    kernel_handles: usize,
    kernel_stacks: u32,
}

fn counts() -> Counts {
    let memory = memory::stats().expect("memory stats");
    let objects = objects::stats();
    Counts {
        frames_in_use: memory.frames_in_use,
        user_pages: memory.user_pages,
        address_spaces: memory.address_spaces,
        live_objects: objects.live_objects,
        processes: objects.live(ObjectKind::Process),
        threads: objects.live(ObjectKind::Thread),
        spaces: objects.live(ObjectKind::AddressSpace),
        kernel_handles: objects.handles.in_use,
        kernel_stacks: usermode::kernel_stacks_in_use(),
    }
}

pub fn run() {
    let image = loader::ramdisk().expect("boot ramdisk");
    let console = objects::boot_handles().expect("boot handles").console;
    let mut corrupt = image.to_vec();
    corrupt[1] = b'X';

    // Warm up once, so page-table frames for the window are counted the same
    // way on every cycle, then take the baseline.
    run_elf(image, console);
    let baseline = counts();
    for cycle in 0..CYCLES {
        assert_eq!(
            run_elf(image, console),
            UserReturn::Exited(42),
            "cycle {cycle}"
        );
        assert_eq!(counts(), baseline, "cycle {cycle}: after a clean exit");

        let faulting = UserContext::new().expect("embedded process");
        let result = faulting.run(Program::InvalidOpcode, [0; 4]);
        assert!(
            matches!(
                result,
                Ok(UserReturn::Faulted {
                    kind: FaultKind::InvalidOpcode,
                    ..
                })
            ),
            "cycle {cycle}: {result:?}"
        );
        assert_eq!(counts(), baseline, "cycle {cycle}: after a fault");

        assert!(matches!(
            process::spawn(ProgramImage::Elf(&corrupt), &[(console, Rights::WRITE)]),
            Err(LoadError::Invalid(_))
        ));
        assert_eq!(counts(), baseline, "cycle {cycle}: after a rejected image");
    }
    println!(
        "process: {CYCLES} cycles (clean exit, fault, rejected image) left counts at baseline: {} frames in use, {} live objects",
        baseline.frames_in_use, baseline.live_objects
    );

    // Separate address spaces, one kernel half.
    let first =
        process::spawn(ProgramImage::Elf(image), &[(console, Rights::WRITE)]).expect("spawn");
    let second =
        process::spawn(ProgramImage::Elf(image), &[(console, Rights::WRITE)]).expect("spawn");
    let root_a = process::address_space_root(first).expect("root");
    let root_b = process::address_space_root(second).expect("root");
    let kernel_root = memory::kernel_root().expect("kernel root");
    let entry_page = elf_check::validate(image, &loader::policy())
        .expect("valid")
        .entry
        & !0xfff;
    assert_ne!(root_a, root_b);
    assert!(memory::kernel_half_matches(root_a) && memory::kernel_half_matches(root_b));
    let frame_a = memory::user_frame(root_a, entry_page).expect("mapped in A");
    let frame_b = memory::user_frame(root_b, entry_page).expect("mapped in B");
    assert_ne!(frame_a, frame_b, "user pages are per address space");
    assert!(
        memory::user_access(kernel_root, entry_page).is_none(),
        "user pages must not appear in the kernel's own table"
    );
    println!(
        "process: kernel half identical in both address spaces; user frames separate; kernel table has no user pages"
    );

    // The kernel waits as parent; the status stays available until close.
    assert_eq!(process::wait(first), Ok(UserReturn::Exited(42)));
    assert_eq!(process::wait(first), Ok(UserReturn::Exited(42)));
    process::close(first).expect("close");
    assert_eq!(process::wait(first), Err(AxiomError::InvalidHandle));

    // Stale handles and ids; liveness follows references.
    let thread = process::thread_handle(second).expect("thread handle");
    let process_id = process::object_id(second).expect("id");
    let thread_id = process::object_id(thread).expect("id");
    process::close(second).expect("close process");
    assert!(
        !process::is_live(process_id),
        "process destroyed with its last handle"
    );
    assert!(
        process::is_live(thread_id),
        "the thread lives while a handle to it remains"
    );
    objects::close_kernel_handle(thread).expect("close thread");
    assert!(!process::is_live(thread_id));
    assert_eq!(
        objects::close_kernel_handle(thread),
        Err(AxiomError::InvalidHandle)
    );
    assert_eq!(process::wait(second), Err(AxiomError::InvalidHandle));
    assert_eq!(counts(), baseline, "after the object checks");
    println!(
        "process: wait returns the exit status; stale process and thread handles and ids fail"
    );

    // Rights cannot escalate across spawn.
    let heap = objects::boot_handles().expect("boot handles").heap;
    for (source, rights) in [
        (console, Rights::WRITE | Rights::ADMIN),
        (console, Rights::ALL),
        (heap, Rights::READ),
    ] {
        assert_eq!(
            process::spawn(ProgramImage::Elf(image), &[(source, rights)]),
            Err(LoadError::Map(AxiomError::AccessDenied))
        );
        assert_eq!(counts(), baseline, "a refused spawn leaks nothing");
    }
    println!("process: spawn refuses rights the parent's handle does not hold");

    println!("test process: ok, {CYCLES} spawn/wait/destroy cycles with no leaks");
}

fn run_elf(image: &[u8], console: abi::Handle) -> UserReturn {
    let process =
        process::spawn(ProgramImage::Elf(image), &[(console, Rights::WRITE)]).expect("spawn");
    let result = process::wait(process).expect("wait");
    process::close(process).expect("close");
    result
}
