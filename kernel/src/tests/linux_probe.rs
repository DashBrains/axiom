//! Runs Linux fixtures through the native launcher and service.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::Rights;
use abi::process::Name;
#[cfg(feature = "test-linux-stop")]
use core::sync::atomic::{AtomicBool, Ordering};

use crate::ipc::{self, Limits};
use crate::objects;
use crate::process::{self, ProgramImage, UserReturn, loader};
#[cfg(any(
    feature = "test-linux-probe",
    feature = "test-linux-applets",
    feature = "test-linux-startup",
    feature = "test-linux-io",
    feature = "test-linux-stop",
    feature = "test-linux-batch"
))]
use crate::tests::{
    checks::Checks,
    hooks::{registrations, resources, warm_up},
};

const SYNC: Rights = Rights::READ.union(Rights::WRITE);

#[cfg(any(
    feature = "test-linux-applets",
    feature = "test-linux-startup",
    feature = "test-linux-io"
))]
pub(super) fn run_fixtures(suite: &'static str, cases: &[&str]) {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new(suite);
    for case in cases {
        checks.check(case).equals(
            join_pair(start_pair("linux-fixture-server", case.as_bytes(), None)),
            (UserReturn::Exited(0), UserReturn::Exited(0)),
        );
        assert_eq!(
            (resources(), registrations()),
            (baseline.clone(), 0),
            "{case} resource counts"
        );
    }
    checks.finish();
}

struct Pair {
    service: abi::Handle,
    launcher: abi::Handle,
}

fn start_pair(server: &str, mode: &[u8], observer: Option<abi::Handle>) -> Pair {
    let service = loader::boot_program(server).expect("Linux service in initramfs");
    let launcher = loader::boot_program("linux-launcher").expect("Linux launcher in initramfs");
    let boot = objects::boot_handles().expect("boot handles");
    let (service_channel, launcher_channel) = objects::with_objects(|arena, kernel| {
        ipc::open_pair(
            arena,
            kernel,
            Some(Limits {
                bytes: 64,
                handles: 8,
            }),
        )
    })
    .expect("handoff channel");
    let (service_sync, launcher_sync) = ipc::kernel_pair().expect("test sync channel");
    let rights = abi::channel::ENDPOINT_RIGHTS;
    let service_sync_grant = if matches!(
        mode,
        b"repeat"
            | b"join-worker"
            | b"stop-running"
            | b"stop-outside"
            | b"stop-marked"
            | b"stop-batch"
    ) {
        observer.expect("service observer")
    } else {
        service_sync
    };
    let service_grants = [
        (service_channel, rights),
        (boot.console, Rights::WRITE),
        (boot.root, Rights::READ),
        (service_sync_grant, SYNC),
    ];
    let mut launcher_grants = alloc::vec![
        (launcher_channel, rights),
        (boot.root, Rights::READ),
        (launcher_sync, SYNC)
    ];
    if mode == b"vm-ended" {
        launcher_grants.push((observer.expect("VM observer"), SYNC));
    }
    let service = process::spawn_named_moving(
        ProgramImage::Elf(service),
        Name::new(server).expect("service name"),
        (service_channel, &service_grants, mode),
    )
    .expect("spawn Linux service");
    let launcher = process::spawn_named_moving(
        ProgramImage::Elf(launcher),
        Name::new("linux-launcher").expect("launcher name"),
        (launcher_channel, &launcher_grants, mode),
    )
    .expect("spawn Linux launcher");
    drop(launcher_grants);
    objects::close_kernel_handle(service_sync).expect("close service sync");
    objects::close_kernel_handle(launcher_sync).expect("close launcher sync");

    #[cfg(feature = "test-performance")]
    if mode == b"performance-uid" {
        super::performance::arm_uid_answers(process::object_id(service).expect("service identity"));
    }
    #[cfg(feature = "test-linux-stop")]
    match mode {
        b"stop-cost" => crate::tests::linux_cost::arm(service_id(service)),
        b"stop-setup-error" => process::refuse_handle_growth(service, true),
        _ => {}
    }
    process::start(service).expect("start Linux service");
    process::start(launcher).expect("start Linux launcher");
    Pair { service, launcher }
}

#[cfg(feature = "linux-cost-hooks")]
fn service_id(handle: abi::Handle) -> object_arena::ObjectId {
    objects::with_objects(|_, kernel| kernel.resolve(handle).expect("service handle").2)
}

#[cfg(feature = "test-linux-batch")]
pub(super) fn run_batch(step: u8) {
    use crate::tests::hooks::PATIENCE_TICKS;
    use crate::tests::linux_cost;
    use crate::tests::proxy::Proxy;

    let guests = match step {
        b'1' | b'3' => 1,
        b'2' | b'4' => 4,
        _ => panic!("unknown Linux batch step"),
    };
    let counting = matches!(step, b'3' | b'4');
    warm_up();
    let baseline = resources();

    let channels: alloc::vec::Vec<_> = (0..guests)
        .map(|_| ipc::kernel_pair().expect("batch gate"))
        .collect();
    let grants: alloc::vec::Vec<_> = channels.iter().map(|&(test, _)| (test, SYNC)).collect();
    let (mut observer, endpoints) = Proxy::new(&grants);
    let pairs: alloc::vec::Vec<_> = channels
        .into_iter()
        .map(|(test, program)| {
            let pair = start_pair("linux-server", b"stop-batch", Some(program));
            objects::close_kernel_handle(test).expect("close test endpoint");
            objects::close_kernel_handle(program).expect("close program endpoint");
            pair
        })
        .collect();
    drop(grants);

    for endpoint in &endpoints {
        observer
            .wait_any(&[*endpoint], PATIENCE_TICKS)
            .expect("warm guest batch");
        let (bytes, handles) = observer.receive(*endpoint, 2, 0).expect("batch ready");
        assert_eq!(bytes, b"at");
        assert!(handles.is_empty());
    }

    if counting {
        linux_cost::begin(pairs.iter().map(|pair| service_id(pair.service)));
    }
    for endpoint in endpoints {
        observer
            .send(endpoint, b"go", &[])
            .expect("release batch together");
    }

    for pair in pairs {
        assert_eq!(
            join_pair(pair),
            (UserReturn::Exited(0), UserReturn::Exited(0))
        );
    }
    if counting {
        linux_cost::end(guests);
    }
    drop(observer);
    assert_eq!(
        (resources(), registrations()),
        (baseline, 0),
        "batch resource counts"
    );
    let mut checks = Checks::new("linux-batch");
    checks.pass("all guests finished with resources back at baseline");
    checks.finish();
}

#[cfg(feature = "test-performance")]
pub(super) fn run_performance() {
    let pair = start_pair("linux-server", b"performance-uid", None);
    // The service ends its guest after 45 seconds and says so itself.
    for (handle, role, seconds) in [
        (pair.launcher, "launcher", 45),
        (pair.service, "service", 50),
    ] {
        assert_eq!(
            super::performance::wait(handle, seconds),
            UserReturn::Exited(0),
            "performance Linux {role}"
        );
        process::close(handle).expect("close performance Linux process");
    }
}

#[cfg(any(
    feature = "test-linux-probe",
    feature = "test-linux-applets",
    feature = "test-linux-startup",
    feature = "test-linux-io",
    feature = "test-linux-stop",
    feature = "test-linux-batch"
))]
fn join_pair(pair: Pair) -> (UserReturn, UserReturn) {
    let launcher = process::wait(pair.launcher).expect("launcher exit");
    let service = process::wait(pair.service).expect("service exit");
    process::close(pair.launcher).expect("close Linux launcher");
    process::close(pair.service).expect("close Linux service");
    (launcher, service)
}

#[cfg(feature = "test-linux-stop")]
pub(super) fn run_stop() {
    use crate::tests::linux_cost;

    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("linux-stop");
    for mode in [
        "stop-two",
        "stop-release",
        "stop-delivered",
        "stop-marked",
        "stop-running",
        "stop-exit",
        "stop-outside",
        "stop-worker",
        "stop-cost",
        "stop-before-first",
        "stop-queue-close",
        "stop-lost-caller",
        "stop-held-deadline",
        "stop-invalid-control",
        "stop-before-handoff",
        "stop-setup-error",
    ] {
        let result = match mode {
            "stop-running" | "stop-outside" | "stop-marked" => stop_with_observer(mode.as_bytes()),
            "stop-cost" => {
                let result = join_pair(start_pair("linux-server", mode.as_bytes(), None));
                linux_cost::print();
                result
            }
            _ => join_pair(start_pair("linux-server", mode.as_bytes(), None)),
        };
        checks
            .check(mode)
            .equals(result, (UserReturn::Exited(0), UserReturn::Exited(0)));
        assert_eq!(
            (resources(), registrations()),
            (baseline.clone(), 0),
            "{mode} resource counts"
        );
    }
    checks.finish();
}

#[cfg(feature = "test-linux-stop")]
fn stop_with_observer(mode: &[u8]) -> (UserReturn, UserReturn) {
    use crate::tests::hooks::{PATIENCE_TICKS, turns_until};
    use crate::tests::proxy::Proxy;

    let (test, program) = ipc::kernel_pair().expect("observer channel");
    let ((mut proxy, handles), _observer_placement) =
        if mode == b"stop-running" && spinner_cpu().is_some() {
            let (proxy, placement) = Proxy::on_cpu(cpu_state::CpuIndex::BOOT, &[(test, SYNC)]);
            (proxy, Some(placement))
        } else {
            (Proxy::new(&[(test, SYNC)]), None)
        };
    let endpoint = *handles.first().expect("observer endpoint");
    let marked = mode == b"stop-marked";
    MARK_NEXT_GETUID.store(marked, Ordering::Release);
    PLACE_SPINNER.store(mode == b"stop-running", Ordering::Release);
    let pair = start_pair("linux-server", mode, Some(program));
    objects::close_kernel_handle(test).expect("close test endpoint");
    objects::close_kernel_handle(program).expect("close service endpoint");
    let mut placements = alloc::vec::Vec::with_capacity(4);
    if mode == b"stop-running" {
        assert_eq!(process::wait(pair.launcher), Ok(UserReturn::Exited(0)));
        place_spinner(&pair, &mut placements);
        proxy
            .send(endpoint, b"go", &[])
            .expect("stop the running guest");
    }
    if marked {
        assert!(
            turns_until(|| GETUID_AT_PORT.load(Ordering::Acquire)),
            "getuid did not reach its report hook"
        );
        proxy
            .send(endpoint, b"go", &[])
            .expect("mark the getuid report");
        drop(proxy);
        return join_pair(pair);
    }

    proxy
        .wait_any(&[endpoint], PATIENCE_TICKS)
        .expect("stop observer ready");
    let (message, handles) = proxy
        .receive(endpoint, 3, 0)
        .expect("stop observer message");
    assert_eq!(message, b"end");
    assert!(handles.is_empty());
    if !placements.is_empty() {
        assert!(
            PEER_CONFIRMED.load(Ordering::Acquire),
            "the worker did not stop a guest on a peer CPU"
        );
    }
    objects::with_objects(|arena, _| {
        let guest = arena
            .iter()
            .find_map(|(id, object)| {
                object
                    .as_process()
                    .ok()
                    .filter(|process| process.is_foreign)
                    .map(|_| id)
            })
            .expect("foreign guest");
        process::end(arena, guest, objects::ProcessState::Killed);
    });
    drop(proxy);
    let result = join_pair(pair);
    for slot in placements {
        crate::scheduler::place_test_thread(slot, None);
    }
    result
}

#[cfg(feature = "test-linux-stop")]
fn place_spinner(pair: &Pair, placements: &mut alloc::vec::Vec<usize>) {
    use crate::scheduler;
    use crate::tests::hooks::turns_until;
    use cpu_state::CpuIndex;

    let mut guest = None;
    assert!(
        turns_until(|| {
            guest = objects::with_objects(|arena, _| {
                arena.iter().find_map(|(_, object)| {
                    let thread = object.as_thread().ok()?;
                    (thread.is_foreign && scheduler::ticks_charged(thread.slot) > 0)
                        .then_some(thread.slot)
                })
            });
            guest.is_some()
        }),
        "guest never used a timer tick in user mode"
    );

    let Some(peer) = spinner_cpu() else {
        return;
    };

    let guest = guest.expect("running foreign thread");
    PEER_CONFIRMED.store(false, Ordering::Release);
    objects::with_objects(|arena, handles| {
        let (_, _, service) = handles.resolve(pair.service).expect("service process");
        let service = process::process_ref(arena, service).expect("live service");
        let owner = service.lock_handles();
        for chunk in 0..owner.local.installed_chunks() {
            for id in owner.local.chunk_threads(chunk).into_iter().flatten() {
                let slot = process::thread_ref(arena, id)
                    .expect("native service thread")
                    .slot;
                scheduler::place_test_thread(slot, Some(CpuIndex::BOOT));
                placements.push(slot);
            }
        }
    });
    placements.push(guest);
    assert!(
        turns_until(|| scheduler::claimed_on(guest) == Some(peer)),
        "guest is not claimed on peer CPU"
    );
}

#[cfg(feature = "test-linux-stop")]
static MARK_NEXT_GETUID: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-linux-stop")]
static GETUID_AT_PORT: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-linux-stop")]
static PEER_CONFIRMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-linux-stop")]
static PLACE_SPINNER: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-linux-stop")]
fn spinner_cpu() -> Option<cpu_state::CpuIndex> {
    cpu_state::CpuIndex::new(1).filter(|&cpu| crate::arch::testing::cpu_is_up(cpu))
}

#[cfg(feature = "test-linux-stop")]
pub(crate) fn before_foreign_start(slot: usize) {
    if PLACE_SPINNER.swap(false, Ordering::AcqRel)
        && let Some(cpu) = spinner_cpu()
    {
        crate::scheduler::place_test_thread(slot, Some(cpu));
    }
}

#[cfg(feature = "test-linux-stop")]
pub(crate) fn before_guest_report(number: u64) {
    use crate::scheduler::{self, clock};
    use crate::tests::hooks::PATIENCE_TICKS;

    if number != 102 || !MARK_NEXT_GETUID.swap(false, Ordering::AcqRel) {
        return;
    }
    let deadline = clock::ticks() + PATIENCE_TICKS;
    GETUID_AT_PORT.store(true, Ordering::Release);
    while !scheduler::report_requested() {
        assert!(
            clock::ticks() < deadline,
            "getuid never received a stop request"
        );
        scheduler::yield_now();
    }
}

#[cfg(feature = "test-linux-stop")]
pub(crate) fn confirmed_peer_stop() {
    PEER_CONFIRMED.store(true, Ordering::Release);
}

#[cfg(feature = "test-linux-probe")]
mod probe {
    use super::*;
    use crate::objects::reaper;
    use crate::scheduler::Block;
    use crate::tests::hooks::{PATIENCE_TICKS, skip_turns, turns_until, waits_in};
    use crate::tests::proxy::Proxy;
    use abi::channel::FOREVER;
    use object_arena::ObjectId;
    const REPEATS: usize = 21;

    pub(in crate::tests) fn run() {
        warm_up();
        let baseline = resources();
        let mut checks = Checks::new("linux-probe");
        for (mode, launcher, service) in [
            (b"".as_slice(), 0, 0),
            (b"before-handoff", 41, 0),
            (b"during-handoff", 42, 0),
            (b"after-handoff", 43, 0),
            (b"wrong-label", 0, 0),
            (b"reject-handoff", denied(), 0),
            (b"reject-label", denied(), 0),
            (b"reject-version", denied(), 0),
            (b"reject-zero-process", denied(), 0),
            (b"reject-zero-thread", denied(), 0),
            (b"reject-address", denied(), 0),
            (b"reject-stack", denied(), 0),
            (b"reject-short", denied(), 0),
            (b"reject-long", denied(), 0),
            (b"reject-extra", denied(), 0),
            (b"reject-kind", denied(), 0),
            (b"reject-rights", denied(), 0),
            (b"reject-space-rights", denied(), 0),
            (b"reject-ended-space", denied(), 0),
            (b"worker-lost", 0, 0),
            (b"service-death", 0, 44),
            (b"external-end", 0, 0),
            (b"deadline", 0, 0),
            (b"expired-deadline", 0, 0),
            (b"call-deadline", 0, 0),
            (b"ledger-broken", 0, 0),
            (b"guest-fault", 0, 0),
            (b"answer-rejected", 0, 0),
            (b"void-answer", 0, 0),
            (b"fs-base", 0, 0),
            (b"copy-bounds", 0, 0),
            (b"setup-error", 0, 0),
        ] {
            let name = if mode.is_empty() {
                "write and exit release all guest and service resources"
            } else {
                core::str::from_utf8(mode).expect("test name")
            };
            checks.check(name).equals(
                join_pair(start_pair("linux-server", mode, None)),
                (UserReturn::Exited(launcher), UserReturn::Exited(service)),
            );
            assert_eq!(
                (resources(), registrations()),
                (baseline.clone(), 0),
                "{name} resource counts"
            );
        }
        check_ended_vm();
        checks.pass("VM call observes the address-space end before settlement");
        assert_eq!((resources(), registrations()), (baseline.clone(), 0));

        check_worker_join();
        checks.pass("service joins a worker before returning");
        assert_eq!((resources(), registrations()), (baseline.clone(), 0));

        check_repeats();
        checks.pass("twenty guests return resources inside one live service");
        assert_eq!((resources(), registrations()), (baseline, 0));
        checks.finish();
    }

    fn denied() -> u64 {
        u64::from(abi::AxiomError::AccessDenied.code())
    }

    fn observer(mode: &[u8]) -> (Pair, Proxy, abi::Handle) {
        let (test, program) = ipc::kernel_pair().expect("observer channel");
        let (proxy, handles) = Proxy::new(&[(test, SYNC)]);
        let endpoint = *handles.first().expect("observer endpoint");
        let pair = start_pair("linux-server", mode, Some(program));
        objects::close_kernel_handle(test).expect("close kernel test endpoint");
        objects::close_kernel_handle(program).expect("close kernel program endpoint");
        (pair, proxy, endpoint)
    }

    fn check_ended_vm() {
        let (pair, mut proxy, monitor) = observer(b"vm-ended");
        let mut guest = None;
        assert!(turns_until(|| {
            guest = objects::with_objects(|arena, _| {
                arena.iter().find_map(|(id, object)| {
                    object
                        .as_process()
                        .ok()
                        .filter(|p| p.is_foreign)
                        .map(|_| id)
                })
            });
            guest.is_some()
        }));
        skip_turns(guest);
        proxy
            .send(monitor, b"go", &[])
            .expect("let launcher end the guest");
        proxy.wait_any(&[monitor], FOREVER).expect("VM verdict");
        let (verdict, handles) = proxy.receive(monitor, 4, 0).expect("VM verdict");
        skip_turns(None);
        assert_eq!(verdict, b"ok", "native VM ended before settlement");
        assert!(handles.is_empty());
        assert_eq!(
            join_pair(pair),
            (UserReturn::Exited(0), UserReturn::Exited(0))
        );
    }

    fn check_worker_join() {
        let (pair, mut proxy, monitor) = observer(b"join-worker");
        let service_slot = process::thread_slot(pair.service).expect("service thread");
        proxy
            .wait_any(&[monitor], PATIENCE_TICKS)
            .expect("worker returning");
        assert!(
            waits_in(service_slot, |block| matches!(block, Block::Thread { .. })),
            "service did not join its worker"
        );
        let (message, handles) = proxy.receive(monitor, 3, 0).expect("worker returning");
        assert_eq!(message, b"ret");
        assert!(handles.is_empty());
        proxy.send(monitor, b"go", &[]).expect("let worker return");
        assert_eq!(
            join_pair(pair),
            (UserReturn::Exited(0), UserReturn::Exited(0))
        );
    }

    fn check_repeats() {
        let (pair, mut proxy, monitor) = observer(b"repeat");
        let service = behind(pair.service);
        let launcher = behind(pair.launcher);
        let service_slot = process::thread_slot(pair.service).expect("service thread");
        let launcher_slot = process::thread_slot(pair.launcher).expect("launcher thread");
        let mut baseline = None;
        for round in 0..REPEATS {
            proxy
                .wait_any(&[monitor], FOREVER)
                .expect("repeat checkpoint");
            let (message, handles) = proxy.receive(monitor, 2, 0).expect("repeat checkpoint");
            assert_eq!(message, b"ok");
            assert!(handles.is_empty());
            assert!(waits_in(service_slot, is_channel_wait));
            assert!(waits_in(launcher_slot, is_channel_wait));
            for _ in 0..64 {
                if !reaper::has_work() {
                    break;
                }
                reaper::run();
            }
            assert!(!reaper::has_work(), "repeat {round} pending teardown");

            let current = (
                resources(),
                registrations(),
                handle_count(service),
                handle_count(launcher),
            );
            assert_eq!(
                baseline.get_or_insert_with(|| current.clone()),
                &current,
                "repeat {round} resource counts"
            );
            proxy.send(monitor, b"go", &[]).expect("next round");
        }
        assert_eq!(
            join_pair(pair),
            (UserReturn::Exited(0), UserReturn::Exited(0))
        );
    }

    fn is_channel_wait(block: Block) -> bool {
        matches!(block, Block::Message { .. })
    }

    fn behind(handle: abi::Handle) -> ObjectId {
        objects::with_objects(|_, kernel| kernel.resolve(handle).expect("process handle").2)
    }

    fn handle_count(id: ObjectId) -> usize {
        objects::with_objects(|arena, _| {
            process::process_ref(arena, id)
                .expect("native process")
                .lock_handles()
                .handles
                .stats()
                .in_use
        })
    }
}

#[cfg(feature = "test-linux-probe")]
pub(super) use probe::run;
