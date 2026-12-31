//! `test-tickets`: foreign processes, start reports, `int 0x80` forwarding,
//! separate launcher and service, server teardown, closed ports, and legacy
//! `wait` (ADR 0050).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::conditions::Conditions;
use abi::fault::{
    ADDRESS_VALID, END_THREAD, EVENT_FAULT, EVENT_START, EVENT_SYSCALL, FaultAnswer, FaultReport,
    PROCESS_FOREIGN, RESUME, SYSCALL_INSTRUCTION, SYSCALL_INT80,
};
use abi::memory::Permissions;
use abi::process::{ExitInfo, ExitStatus, Name, OUTLIVE_HANDLES, ProcessRequest};
use abi::version::Version;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use object_arena::ObjectId;

use crate::arch::paging::USER_LIMITS;
use crate::arch::testing::{
    FOREIGN_JUMP_TARGET, FOREIGN_SYSCALL_INSTR_LOOP, FOREIGN_SYSCALL_LOOP, ForeignSyscallTurn,
    entry_stack_counts, foreign_registers, thread_syscall_registers,
    verify_thread_syscall_registers, with_jump_target,
};
use crate::arch::user::Registers;
use crate::memory::Pages;
use crate::objects::{self, ProcessState, ThreadLife, address_space, reaper};
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::scheduler::Block;
use crate::tests::checks::Checks;
use crate::tests::delegated::{behind, create, end, exit_info, thread_create};
use crate::tests::hooks::{
    arm, arm_before_fault_report, hold_fault_exit, registrations, resources, turns_until, waits_in,
    warm_up,
};
use crate::tests::msg::{current, handle, holds, wait_args};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

const ADMIN: Rights = Rights::ADMIN;
const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const REPORT: u64 = DATA;
const REGISTERS: u64 = DATA + user::PAGE_SIZE;
const REGISTER_SIZE: u64 = Registers::SIZE as u64;
const FOREIGN_CODE: u64 = 0x1000_0000_0000;
const FOREIGN_STACK: u64 = 0x1000_0000_2000;
const FOREIGN_UNMAPPED: u64 = 0x1000_0000_5000;

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("tickets");

    for (name, test) in [
        (
            "ring-3 service runs 100 int 0x80 and 100 syscall calls, faults, threads, and a second child",
            ring3_service_direct as fn(),
        ),
        (
            "two foreign threads take turns on one CPU via syscall with checked entry stacks",
            two_foreign_threads_alternating_syscall,
        ),
        (
            "separate ring-3 launcher starts child and hands it to the service",
            ring3_launcher_and_service,
        ),
        (
            "server ending at each lifecycle point ends children with reason 5 first",
            server_ends_across_lifecycle,
        ),
        (
            "server teardown records reason 5 when child handle sits below empty ports",
            server_teardown_records_reason_5_over_last_handle,
        ),
        (
            "action 3 on last live thread ends process in same hold while thread is held",
            end_thread_ends_last_live_in_same_hold,
        ),
        (
            "closed port with held reaper ends children and handles post-close start",
            port_close_with_held_reaper,
        ),
        (
            "server waits for a held foreign child with no reaper busy-work",
            server_waits_for_held_child_without_reaper_work,
        ),
        (
            "server or port ending between process_create holds returns PeerClosed",
            server_ends_between_process_create_holds,
        ),
        (
            "server chains, outlive flag, and legacy wait stay consistent",
            server_chains_outlive_and_legacy_wait,
        ),
    ] {
        test();
        checks
            .check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    ring3_service_copies();
    checks
        .check("ring-3 service reads a child's write buffer and writes back a result")
        .equals((resources(), registrations()), (baseline, 0));
    checks.finish();
}

fn ring3_service_copies() {
    let image = loader::boot_program("foreign-service").expect("foreign-service in initramfs");
    let name = Name::new("foreign-service").expect("service name");
    let console = objects::boot_handles().expect("boot handles").console;
    let service = process::spawn_named(
        ProgramImage::Elf(image),
        name,
        (&[(console, WRITE)], b"copy"),
    )
    .expect("spawn foreign-service");
    assert_eq!(process::wait(service), Ok(UserReturn::Exited(0)));
    process::close(service).expect("close service");
}

fn permitted_proxy() -> Proxy {
    Proxy::named_current(Name::new("foreign-service").expect("service name"))
}

fn make_port(proxy: &mut Proxy) -> Handle {
    handle(
        proxy
            .call(syscall::FAULT_PORT_CREATE, [0; 5])
            .expect("create fault port"),
    )
}

fn foreign_request(port: Handle, flags: u32) -> ProcessRequest {
    ProcessRequest {
        job: 0,
        fault_port: raw(port),
        version: Version::new(0, 0),
        flags,
        name: Name::new("foreign").expect("name"),
    }
}

fn thread_start_foreign(proxy: &mut Proxy, thread: Handle) -> Result<u64, AxiomError> {
    proxy.call(syscall::THREAD_START, [raw(thread), 0, 0, 0, 0])
}

fn call_without_reaper(proxy: &mut Proxy, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    proxy.post(number, args);
    assert!(turns_until(|| proxy.is_done()));
    proxy.finish()
}

fn receive(proxy: &mut Proxy, port: Handle) -> Result<(FaultReport, Registers), AxiomError> {
    proxy.call(
        syscall::FAULT_RECEIVE,
        [raw(port), REPORT, REGISTERS, REGISTER_SIZE, 0],
    )?;
    let mut report_bytes = [0; FaultReport::SIZE];
    proxy.read(REPORT, &mut report_bytes);
    let mut reg_bytes = [0; Registers::SIZE];
    proxy.read(REGISTERS, &mut reg_bytes);
    Ok((
        FaultReport::decode(&report_bytes),
        Registers::decode(&reg_bytes),
    ))
}

fn receive_ready(proxy: &mut Proxy, port: Handle) -> (FaultReport, Registers) {
    assert_eq!(
        proxy.call(
            syscall::OBJECT_WAIT,
            wait_args(port, Conditions::READABLE, u64::MAX),
        ),
        holds(Conditions::READABLE),
    );
    receive(proxy, port).expect("readable report")
}

fn answer(
    proxy: &mut Proxy,
    (port, ticket): (Handle, u64),
    (action, registers): (u32, Option<Registers>),
) -> Result<u64, AxiomError> {
    let mut record = FaultAnswer {
        ticket,
        action,
        ..FaultAnswer::default()
    };
    if let Some(registers) = registers {
        proxy.write(REGISTERS, &registers.encode());
        record.registers = REGISTERS;
        record.size = Registers::WIRE_SIZE;
    }
    proxy.write(PATH_A, &record.encode());
    proxy.call(syscall::FAULT_ANSWER, [raw(port), PATH_A, 0, 0, 0])
}

fn map_foreign_code(space: ObjectId, code: &[u8]) {
    let mut pages = Pages::new(1).expect("code page");
    pages.write(0, code).expect("write code");
    address_space::map_new_object(space, FOREIGN_CODE, Permissions::READ_EXECUTE, pages)
        .expect("map foreign code");

    let stack = Pages::new(1).expect("stack page");
    address_space::map_new_object(space, FOREIGN_STACK, Permissions::READ_WRITE, stack)
        .expect("map foreign stack");
}

fn thread_slot(proxy: &Proxy, thread: Handle) -> usize {
    let id = behind(proxy, thread);
    objects::with_objects(|arena, _| process::thread_ref(arena, id).expect("thread").slot)
}

fn is_settled(id: ObjectId) -> bool {
    objects::with_objects(|arena, _| process::is_settled(arena, id))
}

fn exit_of(id: ObjectId) -> Option<UserReturn> {
    objects::with_objects(|arena, _| process::ended(arena, id).expect("live process object"))
}

fn drain_reaper_recording(first: ObjectId, second: ObjectId) -> (bool, bool) {
    let mut first_before_second = false;
    let mut saw_second_first = false;
    for _ in 0..5_000 {
        let f = is_settled(first);
        let s = is_settled(second);
        if f && !s {
            first_before_second = true;
        }
        if s && !f {
            saw_second_first = true;
        }
        if f && s {
            break;
        }
        if !reaper::try_run_one_step() {
            assert!(turns_until(|| {
                reaper::has_work() || (is_settled(first) && is_settled(second))
            }));
        }
    }
    assert!(is_settled(first) && is_settled(second), "both settled");
    (first_before_second, saw_second_first)
}

fn two_foreign_threads_alternating_syscall() {
    const ROUNDS: u64 = 20;
    const STACK_A: u64 = FOREIGN_STACK + user::PAGE_SIZE - 0x40;
    const STACK_B: u64 = FOREIGN_STACK + user::PAGE_SIZE - 0x240;
    const BASES_A: (u64, u64) = (FOREIGN_STACK + 0x10, FOREIGN_STACK + 0x20);
    const BASES_B: (u64, u64) = (FOREIGN_STACK + 0x30, FOREIGN_STACK + 0x40);

    let mut server = permitted_proxy();
    let port = make_port(&mut server);
    let child = create(&mut server, foreign_request(port, 0)).expect("foreign child");
    let space = behind(&server, child.address_space);
    map_foreign_code(space, FOREIGN_SYSCALL_INSTR_LOOP);

    let thread_a = thread_create(&mut server, child.process, 0).expect("thread A");
    let thread_b = thread_create(&mut server, child.process, 0).expect("thread B");
    thread_start_foreign(&mut server, thread_a).expect("start A");
    thread_start_foreign(&mut server, thread_b).expect("start B");

    let (start_first, _) = receive_ready(&mut server, port);
    let (start_second, _) = receive_ready(&mut server, port);
    assert_eq!(
        (start_first.event, start_second.event),
        (EVENT_START, EVENT_START)
    );
    assert_ne!(start_first.thread, start_second.thread);

    let id_a = start_first.thread;
    let id_b = start_second.thread;
    let mut ticket_a = start_first.ticket;
    let mut ticket_b = start_second.ticket;

    let (all_before, syscall_before) = entry_stack_counts();
    for round in 0..ROUNDS {
        let turn_a = ForeignSyscallTurn {
            entry: FOREIGN_CODE,
            stack: STACK_A,
            tag: 0xa000_0000_0000_0000 | round,
            bases: BASES_A,
        };
        let regs_a = thread_syscall_registers(turn_a);
        answer(&mut server, (port, ticket_a), (RESUME, Some(regs_a))).expect("resume A");
        let (rep_a, got_a) = receive_ready(&mut server, port);
        assert_eq!(
            (
                rep_a.event,
                rep_a.detail,
                rep_a.thread,
                rep_a.instruction,
                rep_a.flags
            ),
            (
                EVENT_SYSCALL,
                SYSCALL_INSTRUCTION,
                id_a,
                FOREIGN_CODE + 2,
                PROCESS_FOREIGN
            )
        );
        verify_thread_syscall_registers(&got_a, FOREIGN_CODE + 2, turn_a);
        ticket_a = rep_a.ticket;

        let turn_b = ForeignSyscallTurn {
            entry: FOREIGN_CODE,
            stack: STACK_B,
            tag: 0xb000_0000_0000_0000 | round,
            bases: BASES_B,
        };
        let regs_b = thread_syscall_registers(turn_b);
        answer(&mut server, (port, ticket_b), (RESUME, Some(regs_b))).expect("resume B");
        let (rep_b, got_b) = receive_ready(&mut server, port);
        assert_eq!(
            (
                rep_b.event,
                rep_b.detail,
                rep_b.thread,
                rep_b.instruction,
                rep_b.flags
            ),
            (
                EVENT_SYSCALL,
                SYSCALL_INSTRUCTION,
                id_b,
                FOREIGN_CODE + 2,
                PROCESS_FOREIGN
            )
        );
        verify_thread_syscall_registers(&got_b, FOREIGN_CODE + 2, turn_b);
        ticket_b = rep_b.ticket;
    }

    let (all_after, syscall_after) = entry_stack_counts();
    assert_eq!(syscall_after - syscall_before, 2 * ROUNDS);
    assert!(all_after - all_before >= 2 * ROUNDS);

    answer(&mut server, (port, ticket_a), (END_THREAD, None)).expect("end A");
    answer(&mut server, (port, ticket_b), (END_THREAD, None)).expect("end B");
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
    assert_eq!(
        exit_info(&mut server, child.process),
        Ok(ExitInfo::Exited(0))
    );
}

fn ring3_service_direct() {
    let image = loader::boot_program("foreign-service").expect("foreign-service in initramfs");
    let name = Name::new("foreign-service").expect("service name");
    let proc = process::spawn_named(ProgramImage::Elf(image), name, (&[], b"direct"))
        .expect("spawn foreign-service");
    let outcome = process::wait(proc).expect("wait foreign-service");
    assert_eq!(outcome, UserReturn::Exited(0));
    process::close(proc).expect("close foreign-service");
}

fn ring3_launcher_and_service() {
    let service_img =
        loader::boot_program("foreign-service").expect("foreign-service in initramfs");
    let launcher_img =
        loader::boot_program("foreign-launcher").expect("foreign-launcher in initramfs");
    let (end_a, end_b) = objects::with_objects(|arena, kernel| {
        crate::ipc::open_pair(
            arena,
            kernel,
            Some(crate::ipc::Limits {
                bytes: 64,
                handles: 4,
            }),
        )
    })
    .expect("native channel pair");
    let rights = READ | WRITE | Rights::DUPLICATE | Rights::TRANSFER;

    let service = process::spawn_named_moving(
        ProgramImage::Elf(service_img),
        Name::new("foreign-service").expect("service name"),
        (end_a, &[(end_a, rights)], b"launcher"),
    )
    .expect("spawn service");
    let launcher = process::spawn_named_moving(
        ProgramImage::Elf(launcher_img),
        Name::new("foreign-launcher").expect("launcher name"),
        (end_b, &[(end_b, rights)], b""),
    )
    .expect("spawn launcher");

    process::start(service).expect("start service");
    process::start(launcher).expect("start launcher");
    assert_eq!(
        process::wait(launcher).expect("wait launcher"),
        UserReturn::Exited(0)
    );
    assert_eq!(
        process::wait(service).expect("wait service"),
        UserReturn::Exited(0)
    );
    process::close(launcher).expect("close launcher");
    process::close(service).expect("close service");
}

#[derive(Clone, Copy)]
enum StageCase {
    NoThread,
    UnstartedThread,
    WaitingStart,
    DeliveredStart,
    Syscall,
    Fault,
}

fn server_ends_across_lifecycle() {
    for stage in [
        StageCase::NoThread,
        StageCase::UnstartedThread,
        StageCase::WaitingStart,
        StageCase::DeliveredStart,
        StageCase::Syscall,
        StageCase::Fault,
    ] {
        let mut server = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let port = make_port(&mut server);
        let child = create(&mut server, foreign_request(port, 0)).expect("create foreign child");
        let child_id = behind(&server, child.process);
        let child_space = behind(&server, child.address_space);

        // Keep an independent kernel handle to inspect the child after the server ends.
        let child_watch = kernel_process_handle(child_id);
        let server_watch = kernel_process_handle(server_id);

        match stage {
            StageCase::NoThread => {}
            StageCase::UnstartedThread => {
                let _t = thread_create(&mut server, child.process, 0).expect("thread");
            }
            StageCase::WaitingStart => {
                let t = thread_create(&mut server, child.process, 0).expect("thread");
                let slot = thread_slot(&server, t);
                thread_start_foreign(&mut server, t).expect("start");
                assert!(waits_in(slot, |b| matches!(b, Block::FaultPort { .. })));
            }
            StageCase::DeliveredStart => {
                let t = thread_create(&mut server, child.process, 0).expect("thread");
                thread_start_foreign(&mut server, t).expect("start");
                let (report, _) = receive_ready(&mut server, port);
                assert_eq!((report.event, report.flags), (EVENT_START, PROCESS_FOREIGN));
            }
            StageCase::Syscall => {
                map_foreign_code(child_space, FOREIGN_SYSCALL_LOOP);
                let t = thread_create(&mut server, child.process, 0).expect("thread");
                thread_start_foreign(&mut server, t).expect("start");
                let (start, _) = receive_ready(&mut server, port);
                let regs = foreign_registers(FOREIGN_CODE, FOREIGN_STACK + user::PAGE_SIZE);
                answer(&mut server, (port, start.ticket), (RESUME, Some(regs))).expect("resume");
                let (call, _) = receive_ready(&mut server, port);
                assert_eq!(
                    (call.event, call.detail, call.flags),
                    (EVENT_SYSCALL, SYSCALL_INT80, PROCESS_FOREIGN)
                );
            }
            StageCase::Fault => {
                map_foreign_code(child_space, FOREIGN_JUMP_TARGET);
                let t = thread_create(&mut server, child.process, 0).expect("thread");
                thread_start_foreign(&mut server, t).expect("start");
                let (start, _) = receive_ready(&mut server, port);
                let regs = with_jump_target(
                    foreign_registers(FOREIGN_CODE, FOREIGN_STACK + user::PAGE_SIZE),
                    FOREIGN_CODE,
                    FOREIGN_UNMAPPED,
                );
                answer(&mut server, (port, start.ticket), (RESUME, Some(regs))).expect("resume");
                let (fault, _) = receive_ready(&mut server, port);
                assert_eq!(
                    (fault.event, fault.class, fault.flags),
                    (EVENT_FAULT, 1, ADDRESS_VALID | PROCESS_FOREIGN)
                );
            }
        }

        // End the server and step the reaper manually to confirm child settles first.
        objects::with_objects(|arena, _| process::end(arena, server_id, ProcessState::Killed));
        let (child_first, server_first) = drain_reaper_recording(child_id, server_id);
        assert!(child_first, "foreign child settled before server");
        assert!(!server_first, "server never settled before foreign child");

        assert_eq!(exit_of(child_id), Some(UserReturn::FaultPortClosed));
        assert_eq!(
            UserReturn::FaultPortClosed.exit_info(),
            ExitInfo::FaultPortClosed
        );
        assert_eq!(UserReturn::FaultPortClosed.status(), ExitStatus::ENDED);

        drop(server);
        objects::close_kernel_handle(child_watch).expect("close child_watch");
        objects::close_kernel_handle(server_watch).expect("close server_watch");
    }
}

fn server_teardown_records_reason_5_over_last_handle() {
    // Pass 1: A separate launcher drops the sole process handle after the
    // server ends, before the server's thread stops and before the port's
    // close bit is set. Reason 5 must still win via receiver death.
    {
        let mut server = permitted_proxy();
        let mut launcher = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let launcher_id = process::object_id(launcher.process()).expect("launcher id");
        let port = make_port(&mut server);
        let port_id = behind(&server, port);
        let port_in_launcher = objects::with_objects(|arena, _| {
            arena.retain(port_id).expect("retain port");
            process::with_handles_taken(arena, launcher_id, |_, handles| {
                handles.insert(
                    handle_table::Access::new(ObjectKind::FaultPort, WRITE),
                    port_id,
                )
            })
            .expect("launcher handles")
        });

        let child = create(&mut launcher, foreign_request(port_in_launcher, 0)).expect("child");
        let child_id = behind(&launcher, child.process);

        reaper::hold_process(Some(child_id));
        objects::with_objects(|arena, _| process::end(arena, server_id, ProcessState::Killed));

        // Do not step the reaper: the port's close bit stays unset while the
        // launcher closes the sole handle to `child`.
        launcher.post(syscall::CLOSE, [raw(child.process), 0, 0, 0, 0]);
        assert!(turns_until(|| matches!(
            process_state(child_id),
            Some(ProcessState::Finished(UserReturn::FaultPortClosed) | ProcessState::Killed)
        )));
        assert_eq!(
            process_state(child_id),
            Some(ProcessState::Finished(UserReturn::FaultPortClosed)),
            "last-handle drop after server end before port close bit must record reason 5"
        );

        reaper::release_held(child_id);
        assert_eq!(launcher.finish(), Ok(0));
        assert!(!process::is_live(child_id));
        drop(launcher);
        drop(server);
    }

    // Pass 2: Server holds four empty ports in slots 1..=4, the child's
    // serving port in slot 5, and the live child's sole process handle in
    // slot 0 (below all five receivers). During server teardown, slot 0 closes
    // before the reaper drains the serving port, yet reason 5 must win.
    {
        let mut server = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let placeholder_live = make_port(&mut server);
        let _empty1 = make_port(&mut server);
        let _empty2 = make_port(&mut server);
        let _empty3 = make_port(&mut server);
        let _empty4 = make_port(&mut server);
        let port = make_port(&mut server);

        server.close(placeholder_live).expect("close slot 0");

        let child = create(&mut server, foreign_request(port, 0)).expect("live foreign child");
        let child_id = behind(&server, child.process);

        reaper::hold_process(Some(child_id));
        objects::with_objects(|arena, _| process::end(arena, server_id, ProcessState::Killed));
        assert!(turns_until(crate::scheduler::has_stopped_thread));

        let mut steps = 0usize;
        while steps < 512 && matches!(process_state(child_id), Some(ProcessState::Ready)) {
            assert!(reaper::try_run_one_step(), "reaper progresses");
            steps += 1;
        }
        assert_eq!(
            process_state(child_id),
            Some(ProcessState::Finished(UserReturn::FaultPortClosed)),
            "last-handle drop after closed port must record reason 5"
        );

        reaper::release_held(child_id);
        let mut drain = 0usize;
        while drain < 512 && reaper::try_run_one_step() {
            drain += 1;
        }
        assert!(drain < 512, "reaper drained cleanly");
        assert!(!process::is_live(child_id));
        drop(server);
    }

    // Pass 3: Pin an already-ended child in the reaper instead of holding an
    // extra process handle so server teardown actually enters the last-handle
    // branch of `drop_handle` and still preserves the earlier reason 3.
    {
        let mut server = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let placeholder_earlier = make_port(&mut server);
        let _empty1 = make_port(&mut server);
        let _empty2 = make_port(&mut server);
        let _empty3 = make_port(&mut server);
        let _empty4 = make_port(&mut server);
        let port = make_port(&mut server);

        server.close(placeholder_earlier).expect("close slot 0");

        let earlier = create(&mut server, foreign_request(port, 0)).expect("pre-ended child");
        let earlier_id = behind(&server, earlier.process);

        reaper::hold_process(Some(earlier_id));
        assert_eq!(end(&mut server, earlier.process), Ok(0));
        assert_eq!(process_state(earlier_id), Some(ProcessState::Killed));

        objects::with_objects(|arena, _| process::end(arena, server_id, ProcessState::Killed));
        assert!(turns_until(crate::scheduler::has_stopped_thread));

        let mut steps = 0usize;
        while steps < 512 && reaper::try_run_one_step() {
            steps += 1;
        }
        assert!(steps < 512, "reaper drained server teardown");
        assert_eq!(
            process_state(earlier_id),
            Some(ProcessState::Killed),
            "earlier reason 3 must survive last-handle drop without an extra handle"
        );

        reaper::release_held(earlier_id);
        let mut drain = 0usize;
        while drain < 512 && reaper::try_run_one_step() {
            drain += 1;
        }
        assert!(drain < 512, "reaper drained cleanly");
        assert!(!process::is_live(earlier_id));
        drop(server);
    }
}

fn end_thread_ends_last_live_in_same_hold() {
    // Hold the last live foreign thread before it reaches stop_if_marked so a
    // timer tick cannot let the reaper finish the process behind our back.
    // Include an unstarted sibling thread and verify the process ends with
    // Exited(0) in the answer hold itself.
    let mut server = permitted_proxy();
    let port = make_port(&mut server);
    let child = create(&mut server, foreign_request(port, 0)).expect("child");
    let child_id = behind(&server, child.process);
    let t1 = thread_create(&mut server, child.process, 0).expect("t1");
    let t2 = thread_create(&mut server, child.process, 0).expect("t2");
    let t1_id = behind(&server, t1);
    let t1_slot = thread_slot(&server, t1);

    thread_start_foreign(&mut server, t1).expect("start t1");
    let (start, _) = receive_ready(&mut server, port);
    assert_eq!(start.event, EVENT_START);

    hold_fault_exit(Some(t1_slot));
    let answer_rec = FaultAnswer {
        ticket: start.ticket,
        action: END_THREAD,
        registers: 0,
        size: 0,
        reserved: 0,
    };
    server.write(PATH_A, &answer_rec.encode());
    assert_eq!(
        call_without_reaper(
            &mut server,
            syscall::FAULT_ANSWER,
            [raw(port), PATH_A, 0, 0, 0],
        ),
        Ok(0)
    );

    // Before t1 stops and before the reaper runs, the process is already ended
    // with Exited(0), the unstarted sibling is stopped, and process_end cannot
    // overwrite the exit reason.
    assert_eq!(thread_life(t1_id), Some(ThreadLife::Live));
    assert_eq!(
        process_state(child_id),
        Some(ProcessState::Finished(UserReturn::Exited(0)))
    );
    assert_eq!(
        call_without_reaper(&mut server, syscall::THREAD_START, [raw(t2), 0, 0, 0, 0]),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        call_without_reaper(
            &mut server,
            syscall::THREAD_CREATE,
            [raw(child.process), 0, 0, 0, 0],
        ),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        call_without_reaper(
            &mut server,
            syscall::PROCESS_END,
            [raw(child.process), 0, 0, 0, 0],
        ),
        Ok(0)
    );
    assert_eq!(
        process_state(child_id),
        Some(ProcessState::Finished(UserReturn::Exited(0)))
    );

    hold_fault_exit(None);
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
    assert_eq!(
        exit_info(&mut server, child.process),
        Ok(ExitInfo::Exited(0))
    );
}

fn port_close_with_held_reaper() {
    // Subcase A: `thread_start` directly after port close (before reaper runs)
    // returns 0, and the child ends with reason 5.
    {
        let mut server = permitted_proxy();
        let port = make_port(&mut server);
        let child = create(&mut server, foreign_request(port, 0)).expect("child");
        let child_id = behind(&server, child.process);
        let thread = thread_create(&mut server, child.process, 0).expect("thread");

        assert_eq!(
            call_without_reaper(&mut server, syscall::CLOSE, [raw(port), 0, 0, 0, 0]),
            Ok(0)
        );
        assert_eq!(
            call_without_reaper(
                &mut server,
                syscall::THREAD_START,
                [raw(thread), 0, 0, 0, 0]
            ),
            Ok(0)
        );
        assert_eq!(
            server.call(
                syscall::OBJECT_WAIT,
                wait_args(child.process, Conditions::SETTLED, u64::MAX),
            ),
            holds(Conditions::SETTLED),
        );
        assert_eq!(
            exit_info(&mut server, child.process),
            Ok(ExitInfo::FaultPortClosed)
        );
        assert_eq!(exit_of(child_id), Some(UserReturn::FaultPortClosed));
    }

    // Subcases B, C, and D: Close the port directly before the child enters the
    // report hold via `int 0x80`, `syscall`, or a page fault, with the reaper
    // held off, and verify the child's own report path ends it with reason 5
    // before the reaper ever steps the closed port.
    for code in [
        FOREIGN_SYSCALL_LOOP,
        FOREIGN_SYSCALL_INSTR_LOOP,
        FOREIGN_JUMP_TARGET,
    ] {
        let is_fault = code == FOREIGN_JUMP_TARGET;
        let mut server = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let port = make_port(&mut server);
        let child = create(&mut server, foreign_request(port, 0)).expect("child");
        let child_id = behind(&server, child.process);
        let child_space = behind(&server, child.address_space);
        map_foreign_code(child_space, code);
        let thread = thread_create(&mut server, child.process, 0).expect("thread");
        thread_start_foreign(&mut server, thread).expect("start");
        let (start, _) = receive_ready(&mut server, port);
        let regs = if is_fault {
            with_jump_target(
                foreign_registers(FOREIGN_CODE, FOREIGN_STACK + user::PAGE_SIZE),
                FOREIGN_CODE,
                FOREIGN_UNMAPPED,
            )
        } else {
            foreign_registers(FOREIGN_CODE, FOREIGN_STACK + user::PAGE_SIZE)
        };
        let answer_rec = FaultAnswer {
            ticket: start.ticket,
            action: RESUME,
            registers: REGISTERS,
            size: Registers::WIRE_SIZE,
            reserved: 0,
        };
        server.write(REGISTERS, &regs.encode());
        server.write(PATH_A, &answer_rec.encode());
        arm_before_fault_report(move || {
            let released = objects::with_objects(|arena, _| {
                process::with_handles_taken(arena, server_id, |arena, handles| {
                    objects::close_handle(arena, handles, port, Some(server_id))
                })
                .expect("close port in report hook")
            });
            let _ = released.finish();
        });
        assert_eq!(
            call_without_reaper(
                &mut server,
                syscall::FAULT_ANSWER,
                [raw(port), PATH_A, 0, 0, 0],
            ),
            Ok(0)
        );
        assert!(
            turns_until(|| matches!(
                process_state(child_id),
                Some(ProcessState::Finished(UserReturn::FaultPortClosed))
            )),
            "child report path ended process with reason 5 before reaper ran"
        );
        assert!(
            reaper::has_work(),
            "closed port stays queued until reaper runs"
        );
        assert_eq!(
            server.call(
                syscall::OBJECT_WAIT,
                wait_args(child.process, Conditions::SETTLED, u64::MAX),
            ),
            holds(Conditions::SETTLED),
        );
        assert_eq!(
            exit_info(&mut server, child.process),
            Ok(ExitInfo::FaultPortClosed)
        );
    }

    // Subcase D: Port closes with unstarted foreign child; CLOSED fires only after reaper drains.
    {
        let mut server = permitted_proxy();
        let port = make_port(&mut server);
        let writer = handle(
            server
                .call(
                    syscall::DUPLICATE,
                    [raw(port), WRITE.bits().into(), 0, 0, 0],
                )
                .expect("write copy"),
        );
        let child = create(&mut server, foreign_request(port, 0)).expect("child");
        let _thread = thread_create(&mut server, child.process, 0).expect("unstarted thread");

        assert_eq!(
            call_without_reaper(&mut server, syscall::CLOSE, [raw(port), 0, 0, 0, 0]),
            Ok(0)
        );
        assert_eq!(
            call_without_reaper(
                &mut server,
                syscall::OBJECT_WAIT,
                wait_args(writer, Conditions::CLOSED, 0),
            ),
            Err(AxiomError::TimedOut),
        );

        assert_eq!(
            server.call(
                syscall::OBJECT_WAIT,
                wait_args(writer, Conditions::CLOSED, u64::MAX),
            ),
            holds(Conditions::CLOSED),
        );
        assert_eq!(
            server.call(
                syscall::OBJECT_WAIT,
                wait_args(child.process, Conditions::SETTLED, u64::MAX),
            ),
            holds(Conditions::SETTLED),
        );
        assert_eq!(
            exit_info(&mut server, child.process),
            Ok(ExitInfo::FaultPortClosed)
        );
    }
}

fn server_waits_for_held_child_without_reaper_work() {
    let mut server = permitted_proxy();
    let server_id = process::object_id(server.process()).expect("server id");
    let port1 = make_port(&mut server);
    let child = create(&mut server, foreign_request(port1, 0)).expect("child");
    let child_id = behind(&server, child.process);
    let child_watch = kernel_process_handle(child_id);
    let server_watch = kernel_process_handle(server_id);

    // Hold child out of reaper::WORK once it enters teardown.
    reaper::hold_process(Some(child_id));

    // Service closes port1 (so port1 drains and is gone), takes port2, then ends.
    server.close(port1).expect("close port1");
    let _port2 = make_port(&mut server);
    objects::with_objects(|arena, _| process::end(arena, server_id, ProcessState::Killed));

    // Let server's thread stop, then drain all reaper work in bounded steps.
    assert!(turns_until(crate::scheduler::has_stopped_thread));
    let mut drain_steps = 0usize;
    while drain_steps < 256 && reaper::try_run_one_step() {
        drain_steps += 1;
    }
    assert!(
        drain_steps < 256,
        "reaper drained in bounded steps while child is held"
    );

    // While child is held, neither child nor server is settled, and the reaper
    // has ZERO work on its queues (no spinning step that only looks again).
    assert!(!is_settled(child_id), "child is held unsettled");
    assert!(
        !is_settled(server_id),
        "server must not settle before child"
    );
    assert!(!reaper::has_work(), "reaper has no work while server waits");
    assert!(!reaper::try_run_one_step(), "reaper takes zero steps");

    // Release child and verify child settles strictly before server.
    reaper::release_held(child_id);
    let (child_first, server_first) = drain_reaper_recording(child_id, server_id);
    assert!(child_first, "held child settled before server");
    assert!(!server_first, "server never settled before held child");
    assert_eq!(exit_of(child_id), Some(UserReturn::FaultPortClosed));

    drop(server);
    objects::close_kernel_handle(child_watch).expect("close child_watch");
    objects::close_kernel_handle(server_watch).expect("close server_watch");
}

fn server_ends_between_process_create_holds() {
    for close_only in [false, true] {
        let mut server = permitted_proxy();
        let mut launcher = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let port = make_port(&mut server);
        let port_id = behind(&server, port);

        // Give launcher a WRITE-only handle to server's port.
        let launcher_id = process::object_id(launcher.process()).expect("launcher id");
        let port_in_launcher = objects::with_objects(|arena, _| {
            arena.retain(port_id).expect("retain port");
            process::with_handles_taken(arena, launcher_id, |_, handles| {
                handles.insert(
                    handle_table::Access::new(ObjectKind::FaultPort, WRITE),
                    port_id,
                )
            })
            .expect("launcher handles")
        });

        let req = foreign_request(port_in_launcher, 0);
        launcher.write(PATH_A, &req.encode());
        arm(1, move || {
            if close_only {
                let released = objects::with_objects(|arena, _| {
                    process::with_handles_taken(arena, server_id, |arena, handles| {
                        objects::close_handle(arena, handles, port, Some(server_id))
                    })
                    .expect("close port")
                });
                let _ = released.finish();
            } else {
                objects::with_objects(|arena, _| {
                    process::end(arena, server_id, ProcessState::Killed);
                });
            }
        });

        assert_eq!(
            launcher.call(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0]),
            Err(AxiomError::PeerClosed),
        );
        drop(launcher);
        drop(server);
    }
}

fn server_chains_outlive_and_legacy_wait() {
    // 1. Chain: supervisor A holds last handle to server B; B serves foreign C and holds C.
    {
        let (mut supervisor, _) = current(&[]);
        let mut server = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let port = make_port(&mut server);
        let child = create(&mut server, foreign_request(port, 0)).expect("child");
        let child_id = behind(&server, child.process);
        let child_watch = kernel_process_handle(child_id);

        // Hand supervisor the sole remaining handle to server, then drop kernel's proxy handle.
        let sup_id = process::object_id(supervisor.process()).expect("sup id");
        let server_in_sup = objects::with_objects(|arena, _| {
            arena.retain(server_id).expect("retain server");
            process::with_handles_taken(arena, sup_id, |_, handles| {
                handles.insert(
                    handle_table::Access::new(ObjectKind::Process, READ | ADMIN),
                    server_id,
                )
            })
            .expect("sup handles")
        });
        // Close kernel's handle to server without killing it (supervisor still holds a handle).
        drop(server);

        // Supervisor closes its last handle to server -> blocks until server AND child are gone.
        assert_eq!(supervisor.close(server_in_sup), Ok(()));
        assert!(is_settled(child_id));
        assert_eq!(exit_of(child_id), Some(UserReturn::FaultPortClosed));
        assert!(!process::is_live(server_id));
        objects::close_kernel_handle(child_watch).expect("close child_watch");
        assert!(!process::is_live(child_id));
    }

    // 2. Server S holds last handle to launcher L, and L holds last handle to foreign C served by S.
    {
        let mut server = permitted_proxy();
        let mut launcher = permitted_proxy();
        let server_id = process::object_id(server.process()).expect("server id");
        let launcher_id = process::object_id(launcher.process()).expect("launcher id");
        let port = make_port(&mut server);
        let port_id = behind(&server, port);

        let port_in_launcher = objects::with_objects(|arena, _| {
            arena.retain(port_id).expect("retain port");
            process::with_handles_taken(arena, launcher_id, |_, handles| {
                handles.insert(
                    handle_table::Access::new(ObjectKind::FaultPort, WRITE),
                    port_id,
                )
            })
            .expect("launcher handles")
        });
        let child = create(&mut launcher, foreign_request(port_in_launcher, 0)).expect("child");
        let child_id = behind(&launcher, child.process);
        let child_watch = kernel_process_handle(child_id);
        let launcher_watch = kernel_process_handle(launcher_id);

        // Server holds a handle to launcher; drop kernel's proxy handle to launcher.
        objects::with_objects(|arena, _| {
            arena.retain(launcher_id).expect("retain launcher");
            process::with_handles_taken(arena, server_id, |_, handles| {
                handles.insert(
                    handle_table::Access::new(ObjectKind::Process, READ | ADMIN),
                    launcher_id,
                )
            })
            .expect("server handles")
        });
        drop(launcher);
        objects::close_kernel_handle(launcher_watch).expect("drop extra launcher ref");

        // Ending server tears down launcher AND foreign child cleanly without deadlock.
        drop(server);
        assert!(is_settled(child_id));
        assert_eq!(exit_of(child_id), Some(UserReturn::FaultPortClosed));
        assert!(!process::is_live(server_id));
        assert!(!process::is_live(launcher_id));
        objects::close_kernel_handle(child_watch).expect("close child_watch");
        assert!(!process::is_live(child_id));
    }

    // 3. OUTLIVE_HANDLES: before start closing last handle ends it; after start it keeps running.
    {
        let mut server = permitted_proxy();
        let port = make_port(&mut server);
        let unstarted = create(&mut server, foreign_request(port, OUTLIVE_HANDLES)).expect("c1");
        let unstarted_id = behind(&server, unstarted.process);
        server.close(unstarted.process).expect("close unstarted");
        assert!(!process::is_live(unstarted_id));

        let running = create(&mut server, foreign_request(port, OUTLIVE_HANDLES)).expect("c2");
        let running_id = behind(&server, running.process);
        let t = thread_create(&mut server, running.process, 0).expect("t");
        thread_start_foreign(&mut server, t).expect("start");
        let (start, _) = receive_ready(&mut server, port);
        // Close the last process handle while running: child must stay alive!
        server.close(running.process).expect("close running");
        assert!(process::is_live(running_id));
        assert!(!is_settled(running_id));

        // Ending its last thread via action 3 finishes and frees it.
        answer(&mut server, (port, start.ticket), (END_THREAD, None)).expect("end thread");
        reaper::drive_until_gone(running_id);
        assert!(!process::is_live(running_id));
    }

    // 4. Legacy `wait` reports Exited(0) for reason 1 and ENDED (255) for reasons 3 and 5.
    {
        let mut server = permitted_proxy();
        let port = make_port(&mut server);

        // Reason 1: answer 3 on last thread.
        let c1 = create(&mut server, foreign_request(port, 0)).expect("c1");
        let t1 = thread_create(&mut server, c1.process, 0).expect("t1");
        thread_start_foreign(&mut server, t1).expect("start t1");
        let (s1, _) = receive_ready(&mut server, port);
        answer(&mut server, (port, s1.ticket), (END_THREAD, None)).expect("end t1");
        assert_eq!(server.wait(c1.process), Ok(ExitStatus::Exited(0)));

        // Reason 3: process_end.
        let c3 = create(&mut server, foreign_request(port, 0)).expect("c3");
        assert_eq!(end(&mut server, c3.process), Ok(0));
        assert_eq!(server.wait(c3.process), Ok(ExitStatus::ENDED));
        assert_eq!(exit_info(&mut server, c3.process), Ok(ExitInfo::Ended));

        // Reason 5: port close.
        let c5 = create(&mut server, foreign_request(port, 0)).expect("c5");
        server.close(port).expect("close port");
        assert_eq!(server.wait(c5.process), Ok(ExitStatus::ENDED));
        assert_eq!(
            exit_info(&mut server, c5.process),
            Ok(ExitInfo::FaultPortClosed)
        );
    }

    // 5. Legacy 1.0 program sees no provisional calls.
    {
        let (mut legacy, _) = Proxy::new(&[]);
        assert_eq!(
            legacy.call(syscall::FAULT_PORT_CREATE, [0; 5]),
            Err(AxiomError::InvalidArgument)
        );
        assert_eq!(
            legacy.call(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0]),
            Err(AxiomError::InvalidArgument)
        );
    }

    assert_eq!(USER_LIMITS.start(), 0x1_0000);
}

fn process_state(id: ObjectId) -> Option<ProcessState> {
    objects::with_objects(|arena, _| process::process_ref(arena, id).ok().map(|p| p.state))
}

fn thread_life(id: ObjectId) -> Option<ThreadLife> {
    objects::with_objects(|arena, _| process::thread_ref(arena, id).ok().map(|t| t.state))
}

fn kernel_process_handle(id: ObjectId) -> Handle {
    objects::with_objects(|arena, kernel| {
        arena.retain(id).expect("retain process");
        kernel
            .insert(handle_table::Access::new(ObjectKind::Process, READ), id)
            .expect("insert kernel process handle")
    })
}
