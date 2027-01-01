//! Load the ring-3 probes and check placement and resource settlement.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::ENDPOINT_RIGHTS;
use abi::process::Name;
use abi::{AxiomError, Handle, Rights};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::smp_fixture::Placement;
use crate::arch::paging::UserAddress;
use crate::ipc::{self, Limits};
use crate::memory;
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::{arch, objects, scheduler};
use cpu_state::CpuIndex;

pub(crate) const FIXTURE_CALL: u64 = u64::MAX;
static CLIENT: AtomicU32 = AtomicU32::new(0);
static ACTIVE_CPUS: AtomicU64 = AtomicU64::new(1);
static INACTIVE_NUDGES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn note_nudge(cpu: CpuIndex) {
    if ACTIVE_CPUS.load(Ordering::Acquire) & (1 << cpu.get()) == 0 {
        INACTIVE_NUDGES.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn fixture([operation, first, second, ..]: [u64; 6]) -> Result<u64, AxiomError> {
    if operation == 0 {
        return Ok(scheduler::switch_ins(scheduler::current_slot()));
    }

    let client = Handle::from_raw(CLIENT.load(Ordering::Acquire));
    if process::thread_slot(client)? != scheduler::current_slot() {
        return Err(AxiomError::AccessDenied);
    }
    let online = arch::testing::performance_cpus() as u64;
    match operation {
        1 | 2 => {
            let thread =
                Handle::from_raw(u32::try_from(first).map_err(|_| AxiomError::InvalidHandle)?);
            let slot = process::slot_behind(client, thread)?;
            let cpu = if operation == 1 {
                Some(
                    CpuIndex::new(
                        usize::try_from(second).map_err(|_| AxiomError::InvalidArgument)?,
                    )
                    .filter(|_| second < online)
                    .ok_or(AxiomError::InvalidArgument)?,
                )
            } else {
                None
            };
            scheduler::place_test_thread(slot, cpu);
            Ok(0)
        }
        3 if (1..=online).contains(&first) => {
            ACTIVE_CPUS.store((1 << first) - 1, Ordering::Release);
            Ok(0)
        }
        4 => Ok(INACTIVE_NUDGES.load(Ordering::Relaxed)),
        5 => {
            let root = process::address_space_root(client)?;
            let leaf = |virt| memory::user_leaf(UserAddress { root, virt });
            let page = leaf(first);
            let matches = if second == 0 {
                page.is_none()
            } else {
                page.is_some_and(|page| page.is_present && page.access.writable)
                    && leaf(second).is_some_and(|alias| alias.is_present)
                    && memory::user_frame(root, first) == memory::user_frame(root, second)
            };
            Ok(u64::from(matches))
        }
        _ => Err(AxiomError::InvalidArgument),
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
    CLIENT.store(client.to_raw(), Ordering::Release);
    let placements = [client, server].map(|process| {
        Placement::new(
            process::thread_slot(process).expect("probe thread"),
            CpuIndex::BOOT,
        )
    });

    crate::console::println!("\nAXIOM_PERF 2 boot axiom {cpus}");
    process::start(server).expect("start echo server");
    process::start(client).expect("start performance client");
    for (process, role) in [(client, "client"), (server, "server")] {
        assert_eq!(
            process::wait(process).expect("wait for probe"),
            UserReturn::Exited(0),
            "{role}"
        );
    }
    assert_eq!(
        INACTIVE_NUDGES.load(Ordering::Relaxed),
        0,
        "nudges to inactive CPUs"
    );
    drop(placements);
    for process in [client, server] {
        objects::close_kernel_handle(process).expect("close probe process handle");
    }
    assert_eq!(
        resources(),
        baseline,
        "performance memory, objects and kernel handles"
    );
    crate::console::println!("AXIOM_PERF end\nrebooting");
    arch::reboot();
}

fn resources() -> (usize, usize, u64, u64, u64, u64, usize, usize) {
    let stats = objects::stats();
    let memory = memory::stats().expect("performance memory counters");
    (
        stats.live_objects,
        stats.handles.in_use,
        memory.frames_in_use,
        memory.promised_frames,
        memory.object_frames,
        memory.user_pages,
        memory.address_spaces,
        memory.heap_used,
    )
}
