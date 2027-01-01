//! Load the ring-3 probe and pin its two processes to the boot CPU.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::Rights;
use abi::channel::ENDPOINT_RIGHTS;
use abi::process::Name;

use super::smp_fixture::Placement;
use crate::ipc::{self, Limits};
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::{arch, objects};
use cpu_state::CpuIndex;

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
    let server = spawn(right, b"server");
    let client = spawn(left, b"client");
    let placements = [client, server].map(|process| {
        Placement::new(
            process::thread_slot(process).expect("probe thread"),
            CpuIndex::BOOT,
        )
    });

    let cpus = arch::testing::performance_cpus();
    assert!(matches!(cpus, 1 | 4));
    crate::console::println!("\nAXIOM_PERF 1 boot axiom {cpus}");
    process::start(server).expect("start echo server");
    process::start(client).expect("start performance client");
    for (process, role) in [(client, "client"), (server, "server")] {
        assert_eq!(
            process::wait(process).expect("wait for probe"),
            UserReturn::Exited(0),
            "{role}"
        );
    }
    drop(placements);
    for process in [client, server] {
        objects::close_kernel_handle(process).expect("close probe process handle");
    }
    assert_eq!(
        resources(),
        baseline,
        "performance objects and kernel handles"
    );
    crate::console::println!("AXIOM_PERF end\nrebooting");
    arch::reboot();
}

fn resources() -> (usize, usize) {
    let stats = objects::stats();
    (stats.live_objects, stats.handles.in_use)
}
