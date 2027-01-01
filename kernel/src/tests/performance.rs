//! Load the ring-3 probes and check placement and resource settlement.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

#[cfg(feature = "lock-study-counters")]
pub(crate) mod locks;
pub(crate) mod prototype;

use abi::channel::ENDPOINT_RIGHTS;
use abi::process::Name;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use handle_table::Access;
use object_arena::ObjectId;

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
static UID_SERVICE: AtomicU32 = AtomicU32::new(0);
static UID_ANSWERS: AtomicU64 = AtomicU64::new(0);

pub(super) fn arm_uid_answers(service: ObjectId) {
    UID_SERVICE.store(service.to_raw(), Ordering::Release);
}

pub(crate) fn is_uid_service(caller: ObjectId) -> bool {
    UID_SERVICE.load(Ordering::Acquire) == caller.to_raw()
}

pub(crate) fn uid_answer(sequence: u64, uid: u64) {
    assert_eq!(uid, 0, "service answered getuid with a different UID");
    let count = UID_ANSWERS.load(Ordering::Relaxed);
    assert_eq!(
        count, sequence,
        "missing, extra or out-of-order getuid answer"
    );
    UID_ANSWERS.store(count + 1, Ordering::Relaxed);
}

pub(crate) fn note_nudge(cpu: CpuIndex) {
    #[cfg(feature = "lock-study-counters")]
    locks::note_nudge();
    if ACTIVE_CPUS.load(Ordering::Acquire) & (1 << cpu.get()) == 0 {
        INACTIVE_NUDGES.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn fixture(
    caller: ObjectId,
    [operation, first, second, ..]: [u64; 6],
) -> Result<u64, AxiomError> {
    if operation == 0 {
        return Ok(scheduler::switch_ins(scheduler::current_slot()));
    }

    if operation == 7 {
        return objects::with_objects(|arena, _| {
            process::with_handles_taken(arena, caller, |_, table| Ok(table.stats().in_use as u64))
        });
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
        6 => {
            let thread =
                Handle::from_raw(u32::try_from(first).map_err(|_| AxiomError::InvalidHandle)?);
            let slot = process::slot_behind(client, thread)?;
            Ok(u64::from(matches!(
                scheduler::state(slot),
                scheduler::ThreadState::Blocked(scheduler::Block::FaultPort { .. })
            )))
        }
        #[cfg(feature = "lock-study-counters")]
        8 | 9 => {
            let id = usize::try_from(first).map_err(|_| AxiomError::InvalidArgument)?;
            if !(1..=8).contains(&id) {
                return Err(AxiomError::InvalidArgument);
            }
            if operation == 8 {
                locks::begin(id);
            } else {
                locks::end(id);
            }
            Ok(0)
        }
        _ => Err(AxiomError::InvalidArgument),
    }
}

pub(super) fn run() {
    let program = loader::boot_program("performance").expect("performance probe");
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = resources();
    let (left, right) = channel_pair();
    let spawn = |end, role| {
        let console = if role == b"1 client" || role == b"4 client" {
            Rights::READ | Rights::WRITE
        } else {
            Rights::WRITE
        };
        let grants = [(boot.console, console), (end, ENDPOINT_RIGHTS)];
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
    let clock_probe = (program, boot.console);
    let exit = run_clock(clock_probe, b'b', CpuIndex::BOOT);
    let clock_mode = exit == UserReturn::Exited(42);
    assert!(
        clock_mode || exit == UserReturn::Exited(0),
        "clock setup: {exit:?}"
    );
    if clock_mode {
        ACTIVE_CPUS.store((1 << cpus) - 1, Ordering::Release);
        for cpu in 0..cpus {
            let phase = b'0' + u8::try_from(cpu).expect("stamp cost CPU");
            assert_eq!(
                run_clock(clock_probe, phase, super::smp_fixture::cpu(cpu)),
                UserReturn::Exited(0)
            );
        }
        ACTIVE_CPUS.store(1, Ordering::Release);
    }
    prototype::publish(0, [client, server], b'm');
    process::start(server).expect("start echo server");
    process::start(client).expect("start performance client");
    // The host ends the boot after 120 seconds.
    for (process, role, seconds) in [(client, "client", 100), (server, "server", 10)] {
        assert_eq!(wait(process, seconds), UserReturn::Exited(0), "{role}");
    }
    assert_eq!(
        INACTIVE_NUDGES.load(Ordering::Relaxed),
        0,
        "nudges to inactive CPUs"
    );
    prototype::withdraw(0);
    drop(placements);
    for process in [client, server] {
        objects::close_kernel_handle(process).expect("close probe process handle");
    }
    assert_eq!(
        resources(),
        baseline,
        "performance memory, objects and kernel handles"
    );
    if cpus == 1 {
        crate::console::println!("AXIOM_PERF case forwarded-getuid");
        await_case_start();
        super::linux_probe::run_performance();
        let answers = UID_ANSWERS.load(Ordering::Relaxed);
        assert_eq!(answers, 4_609, "service getuid answers");
        assert_eq!(resources(), baseline, "Linux service resource settlement");
        crate::console::println!("AXIOM_PERF count service-answers 0 {answers}");
    }
    if cpus == 4 {
        for mode in *b"mgw" {
            for pairs in [1, 4] {
                run_mixed(program, boot.console, (pairs, mode));
                assert_eq!(resources(), baseline, "mixed workload resource settlement");
                assert_eq!(
                    INACTIVE_NUDGES.load(Ordering::Relaxed),
                    0,
                    "mixed workload placement"
                );
            }
        }
    }
    if clock_mode {
        assert_eq!(
            run_clock(clock_probe, b'a', CpuIndex::BOOT),
            UserReturn::Exited(0)
        );
        assert_eq!(resources(), baseline, "clock probe resource settlement");
    }
    #[cfg(feature = "lock-study-counters")]
    locks::report(cpus);
    crate::console::println!("AXIOM_PERF end\nrebooting");
    arch::reboot();
}

fn await_case_start() {
    let deadline = scheduler::clock::ticks() + 10_000;
    for expected in b"g\n" {
        loop {
            if let Some(byte) = crate::console::try_read_byte() {
                assert_eq!(byte, *expected, "case start command");
                break;
            }
            assert!(scheduler::clock::ticks() < deadline, "case start timeout");
            scheduler::kernel_wait(|| {
                crate::console::input_available() || scheduler::clock::ticks() >= deadline
            });
        }
    }
}

fn run_clock((program, console): (&[u8], Handle), phase: u8, cpu: CpuIndex) -> UserReturn {
    let process = process::spawn_named(
        ProgramImage::Elf(program),
        Name::new("performance-clock").expect("clock probe name"),
        (&[(console, Rights::READ | Rights::WRITE)], &[b't', phase]),
    )
    .expect("start clock probe");
    let placement = Placement::new(
        process::thread_slot(process).expect("clock probe thread"),
        cpu,
    );
    process::start(process).expect("start clock probe");
    let result = wait(process, 20);
    drop(placement);
    objects::close_kernel_handle(process).expect("close clock probe");
    result
}

fn channel_pair() -> (Handle, Handle) {
    objects::with_objects(|arena, kernel| {
        ipc::open_pair(
            arena,
            kernel,
            Some(Limits {
                bytes: 32,
                handles: 0,
            }),
        )
    })
    .expect("performance channel pair")
}

fn run_mixed(program: &[u8], console: Handle, (pairs, mode): (usize, u8)) {
    ACTIVE_CPUS.store((1 << pairs) - 1, Ordering::Release);
    let mut pages = Some(memory::Pages::new(1).expect("mixed control page"));
    let control = objects::with_objects(|arena, kernel| {
        let id = objects::insert_memory(arena, &mut pages).expect("mixed control object");
        let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
        kernel.insert(Access::new(ObjectKind::MemoryRegion, rights), id)
    })
    .expect("mixed control handle");

    let pair_arg = b'0' + u8::try_from(pairs).expect("mixed pair count");
    let jobs: [_; 4] = core::array::from_fn(|cpu| {
        if cpu >= pairs {
            return None;
        }
        let (client, server) = channel_pair();
        let spawn = |end, role| {
            let console_rights = if cpu == 0 && role == b'c' {
                Rights::READ | Rights::WRITE
            } else {
                Rights::WRITE
            };
            let grants = [
                (console, console_rights),
                (end, ENDPOINT_RIGHTS),
                (control, Rights::READ | Rights::WRITE),
            ];
            let cpu_arg = b'0' + u8::try_from(cpu).expect("mixed CPU");
            let args = [mode, pair_arg, cpu_arg, role];
            let grants = grants
                .get(..if role == b'c' { 3 } else { 2 })
                .expect("mixed grants");
            let process = process::spawn_named_moving(
                ProgramImage::Elf(program),
                Name::new("performance").expect("probe name"),
                (end, grants, &args),
            )
            .expect("mixed process");
            if cpu == 0 && role == b'c' {
                CLIENT.store(process.to_raw(), Ordering::Release);
            }
            let placement = Placement::new(
                process::thread_slot(process).expect("mixed thread"),
                super::smp_fixture::cpu(cpu),
            );
            (process, placement)
        };
        let server = spawn(server, b's');
        let client = spawn(client, b'c');
        if mode != b'g' {
            prototype::publish(cpu, [client.0, server.0], mode);
        }
        Some([server, client])
    });
    objects::close_kernel_handle(control).expect("close kernel control grant");
    for (process, _) in jobs.iter().flatten().flatten() {
        process::start(*process).expect("start mixed process");
    }
    wait_by_tick(45, || {
        objects::with_objects(|arena, kernel| {
            let rights = Access::new(ObjectKind::Process, Rights::READ);
            let mut settled = true;
            for (process, _) in jobs.iter().flatten().flatten() {
                let id = kernel.get(*process, rights).expect("mixed process handle");
                match process::ended(arena, id).expect("mixed process status") {
                    Some(result) => assert_eq!(result, UserReturn::Exited(0), "mixed process exit"),
                    None => settled = false,
                }
            }
            settled.then_some(())
        })
    });
    if mode != b'g' {
        for cpu in 0..pairs {
            prototype::withdraw(cpu);
        }
    }
    for (process, placement) in jobs.into_iter().flatten().flatten() {
        drop(placement);
        objects::close_kernel_handle(process).expect("close mixed process handle");
    }
}

/// Waits for one process under the test's tick-based deadline.
pub(super) fn wait(handle: Handle, seconds: u64) -> UserReturn {
    wait_by_tick(seconds, || {
        process::try_wait(handle).expect("wait for performance process")
    })
}

fn wait_by_tick<T>(seconds: u64, mut poll: impl FnMut() -> Option<T>) -> T {
    let ticks = scheduler::clock::ticks;
    let mut seen = ticks();
    let deadline = seen + seconds * (1_000_000_000 / abi::clock::TICK_NANOS);
    loop {
        if !scheduler::kernel_wait(|| ticks() != seen) {
            continue;
        }
        seen = ticks();
        if let Some(result) = poll() {
            return result;
        }
        assert!(seen < deadline, "performance processes did not settle");
    }
}

fn resources() -> (super::Counts, usize) {
    objects::with_objects(|arena, _| {
        assert!(
            !arena.iter().any(|(_, object)| matches!(
                object,
                objects::Object::FaultPort(port) if port.has_delivered()
            )),
            "unsettled fault tickets"
        );
    });
    let memory = memory::stats().expect("performance memory counters");
    (super::counts(), memory.heap_used)
}
