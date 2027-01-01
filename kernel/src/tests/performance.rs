//! Load the ring-3 probe and pin its two processes to the boot CPU.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::Rights;
use abi::channel::ENDPOINT_RIGHTS;
use abi::process::Name;
use core::sync::atomic::{AtomicU64, Ordering};

use super::smp_fixture::Placement;
use crate::ipc::{self, Limits};
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::{arch, objects};
use cpu_state::CpuIndex;

static SECONDARY_NUDGES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn note_nudge(cpu: CpuIndex) {
    if cpu != CpuIndex::BOOT {
        SECONDARY_NUDGES.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn run() {
    let program = loader::boot_program("performance").expect("performance probe");
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = resources();
    let (left, right) = objects::with_objects(|arena, kernel| {
        ipc::open_pair(
            arena,
            kernel,
            Some(Limits {
                bytes: 32,
                handles: 0,
            }),
        )
    })
    .expect("performance channel pair");
    let spawn = |end, role| {
        let grants = [(boot.console, Rights::WRITE), (end, ENDPOINT_RIGHTS)];
        process::spawn_named_moving(
            ProgramImage::Elf(program),
            Name::new("performance").expect("probe name"),
            (end, &grants, role),
        )
        .expect("performance process")
    };
    let cpus = arch::testing::performance_cpus();
    let (server_args, client_args): (&[u8], &[u8]) = match cpus {
        1 => (b"1 server", b"1 client"),
        4 => (b"4 server", b"4 client"),
        _ => panic!("unsupported performance topology"),
    };
    let server = spawn(right, server_args);
    let client = spawn(left, client_args);
    let placements = [client, server].map(|process| {
        Placement::new(
            process::thread_slot(process).expect("probe thread"),
            CpuIndex::BOOT,
        )
    });

    crate::console::println!("\nAXIOM_PERF 1 boot axiom {cpus}");
    let before = SECONDARY_NUDGES.load(Ordering::Relaxed);
    process::start(server).expect("start echo server");
    process::start(client).expect("start performance client");
    for (process, role) in [(client, "client"), (server, "server")] {
        assert_eq!(
            process::wait(process).expect("wait for probe"),
            UserReturn::Exited(0),
            "{role}"
        );
    }
    let nudges = SECONDARY_NUDGES.load(Ordering::Relaxed) - before;
    assert_eq!(nudges, 0, "nudges to idle secondary CPUs");
    drop(placements);
    for process in [client, server] {
        objects::close_kernel_handle(process).expect("close probe process handle");
    }
    assert_eq!(
        resources(),
        baseline,
        "performance objects and kernel handles"
    );
    if cpus == 4 {
        crate::console::println!("AXIOM_PERF count secondary-nudges 0 {nudges}");
    }
    crate::console::println!("AXIOM_PERF end\nrebooting");
    arch::reboot();
}

fn resources() -> (usize, usize) {
    let stats = objects::stats();
    (stats.live_objects, stats.handles.in_use)
}
