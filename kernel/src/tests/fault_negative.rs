//! Fault-port syscalls exercised by real ring-3 callers.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use crate::arch::user::Registers;
use abi::conditions::Conditions;
use abi::fault::{END_THREAD, FaultAnswer, FaultReport, PASS, RESUME};
use abi::memory::Permissions;
use abi::process::ExitInfo;
use abi::wait_set::{SetEntry, SetEvent};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use alloc::vec::Vec;

use crate::arch::paging::PageChange;
use crate::arch::testing::programs::Program;
use crate::arch::testing::{
    fault_exit, fault_exit_with_stack, fault_single_step, has_single_step_flags,
    invalid_fault_registers, resume_at,
};
use crate::objects::{self, ProcessState, reaper};
use crate::process::usermode::{TakenStacks, UserContext};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadState};
use crate::tests::checks::Checks;
use crate::tests::delegated::{REQUEST, behind, create, install_args};
use crate::tests::hooks::{
    drop_handle, exit_beside, has_stopped, registrations, resources, turn, turns_until, waits_in,
    warm_up,
};
use crate::tests::msg::{self, current, handle, holds, poll, wait_args};
use crate::tests::proxy::{DATA, PATH_A, Proxy, raw, start_of};

const ADMIN: Rights = Rights::ADMIN;
const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const FREE: u64 = user::WINDOW_START + 0x90_0000;
const REPORT: u64 = DATA;
const REGISTERS: u64 = DATA + user::PAGE_SIZE;
const REGISTER_SIZE: u64 = Registers::SIZE as u64;

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("fault-negative");

    for (name, test) in [
        (
            "handle authority and register validation leave nothing",
            tickets as fn(),
        ),
        ("closing and rebinding leave nothing", close_and_rebind),
        ("ending the receiver leaves nothing", receiver_end),
        (
            "skipping the receiver of the faulting thread leaves nothing",
            skip_own_receiver,
        ),
        (
            "retrying delivery after a mapping change leaves nothing",
            changed_output,
        ),
        (
            "filling the port and ending its stopped processes leave nothing",
            full_port,
        ),
        (
            "a closed port without an outer handler leaves nothing",
            no_outer_port,
        ),
        ("open bindings can be cleared at either level", unbind),
        (
            "passing or unbinding one's own report ends the caller",
            unbind_or_pass_self,
        ),
        (
            "handle rights and the legacy version are checked",
            authority,
        ),
        (
            "a successful receive sets the skipped port",
            skip_after_delivery,
        ),
        (
            "register answers allow single step, ID and any stack pointer",
            register_answers,
        ),
        (
            "an empty port and a reused slot leave no stale binding",
            empty_and_reused,
        ),
        (
            "answer input rows keep their order after a refusal",
            answer_input_order,
        ),
        (
            "fault causes distinguish an unmap and a protect",
            changing_fault_cause,
        ),
        (
            "closed ports and the other reaper queues take turns",
            reaper_turns,
        ),
    ] {
        test();
        checks
            .check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    checks.finish();
}

fn port(proxy: &mut Proxy) -> Handle {
    handle(
        proxy
            .call(syscall::FAULT_PORT_CREATE, [0; 5])
            .expect("create port"),
    )
}

fn bind(proxy: &mut Proxy, target: u64, port: u64) -> Result<u64, AxiomError> {
    proxy.call(syscall::FAULT_BIND, [target, port, 0, 0, 0])
}

fn bind_without_reaper(proxy: &mut Proxy, target: u64, port: u64) -> Result<u64, AxiomError> {
    call_without_reaper(proxy, syscall::FAULT_BIND, [target, port, 0, 0, 0])
}

fn call_without_reaper(proxy: &mut Proxy, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    proxy.post(number, args);
    assert!(turns_until(|| proxy.is_done()));
    proxy.finish()
}

fn receive_args(port: Handle, output: u64, registers: u64) -> [u64; 5] {
    let size = if registers == 0 { 0 } else { REGISTER_SIZE };
    [raw(port), output, registers, size, 0]
}

fn read_report(proxy: &Proxy, address: u64) -> FaultReport {
    let mut bytes = [0; FaultReport::SIZE];
    proxy.read(address, &mut bytes);
    FaultReport::decode(&bytes)
}

fn receive(proxy: &mut Proxy, port: Handle) -> Result<(FaultReport, Registers), AxiomError> {
    proxy.call(
        syscall::FAULT_RECEIVE,
        receive_args(port, REPORT, REGISTERS),
    )?;
    let mut bytes = [0; Registers::SIZE];
    proxy.read(REGISTERS, &mut bytes);
    Ok((read_report(proxy, REPORT), Registers::decode(&bytes)))
}

fn receive_ready(proxy: &mut Proxy, port: Handle) -> (FaultReport, Registers) {
    assert_eq!(
        proxy.call(
            syscall::OBJECT_WAIT,
            wait_args(port, Conditions::READABLE, u64::MAX)
        ),
        holds(Conditions::READABLE),
    );
    receive(proxy, port).expect("report is readable")
}

#[expect(
    clippy::too_many_arguments,
    reason = "the test supplies the raw answer fields"
)]
fn answer(
    proxy: &mut Proxy,
    port: Handle,
    ticket: u64,
    action: u32,
    registers: Option<Registers>,
) -> Result<u64, AxiomError> {
    let mut answer = FaultAnswer {
        ticket,
        action,
        ..FaultAnswer::default()
    };
    if let Some(registers) = registers {
        proxy.write(REGISTERS, &registers.encode());
        answer.registers = REGISTERS;
        answer.size = Registers::WIRE_SIZE;
    }

    proxy.write(PATH_A, &answer.encode());
    proxy.call(syscall::FAULT_ANSWER, [raw(port), PATH_A, 0, 0, 0])
}

fn stopped(slot: usize) {
    assert!(waits_in(slot, |block| matches!(
        block,
        Block::FaultPort { .. }
    )));
}

fn process_finished(id: object_arena::ObjectId) -> bool {
    objects::with_objects(|arena, _| {
        process::process_ref(arena, id)
            .is_ok_and(|process| matches!(process.state, ProcessState::Finished(_)))
    })
}

fn start_faulting(victim: &mut UserContext) {
    victim
        .start(Program::Load, [FREE, 0, 0, 0])
        .expect("faulting program");
    stopped(victim.slot().expect("slot"));
}

fn grant_process(proxy: &Proxy, process: Handle, rights: Rights) -> Handle {
    process::grant_in(
        proxy.process(),
        handle_table::Access::new(ObjectKind::Process, rights),
        process,
    )
    .expect("grant process")
}

fn grant_thread(proxy: &Proxy, victim: &UserContext, rights: Rights) -> Handle {
    let kernel = process::thread_handle(victim.handle()).expect("victim thread");
    let granted = process::grant_in(
        proxy.process(),
        handle_table::Access::new(ObjectKind::Thread, rights),
        kernel,
    )
    .expect("grant thread");
    objects::close_kernel_handle(kernel).expect("close kernel thread handle");
    granted
}

fn target(victim: &UserContext) -> (Proxy, [Handle; 2]) {
    let (monitor, _) = current(&[]);
    let process = grant_process(&monitor, victim.handle(), ADMIN | READ);
    let thread = grant_thread(&monitor, victim, ADMIN | READ);
    (monitor, [process, thread])
}

fn writer(proxy: &mut Proxy, port: Handle) -> Handle {
    handle(
        proxy
            .call(
                syscall::DUPLICATE,
                [raw(port), WRITE.bits().into(), 0, 0, 0],
            )
            .expect("write-only copy"),
    )
}

fn set_watch(proxy: &mut Proxy, port: Handle, condition: Conditions) -> Handle {
    let set = handle(
        proxy
            .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("wait set"),
    );
    let entry = SetEntry {
        handle: raw(port),
        key: 17,
        conditions: condition.bits(),
        ..SetEntry::default()
    };
    proxy.write(PATH_A, &entry.encode());
    proxy
        .call(syscall::WAIT_SET_ADD, [raw(set), PATH_A, 0, 0, 0])
        .expect("add to wait set");
    set
}

fn assert_event(proxy: &Proxy, condition: Conditions) {
    let mut bytes = [0; SetEvent::SIZE];
    proxy.read(PATH_A, &mut bytes);
    let event = SetEvent::decode(&bytes);
    assert_eq!(
        (event.key, event.conditions, event.value),
        (17, condition.bits(), 0)
    );
}

fn tickets() {
    let mut victim = UserContext::new().expect("process");
    let (mut p, [process, thread]) = target(&victim);
    let inner = port(&mut p);
    let outer = port(&mut p);
    let write = writer(&mut p, inner);
    let info = msg::query(&mut p, inner).expect("port info");
    assert_eq!((info.kind, info.label), (ObjectKind::FaultPort as u32, 0));

    assert_eq!(
        bind(&mut p, raw(inner), u64::MAX),
        Err(AxiomError::WrongKind)
    );
    assert_eq!(bind(&mut p, raw(thread), raw(inner)), Ok(0));
    assert_eq!(
        bind(&mut p, raw(thread), raw(outer)),
        Err(AxiomError::AlreadyExists)
    );
    assert_eq!(bind(&mut p, raw(process), raw(outer)), Ok(0));
    receiver_rights(&mut p, inner);
    assert_eq!(receive(&mut p, write), Err(AxiomError::AccessDenied));
    assert_eq!(receive(&mut p, inner), Err(AxiomError::Busy));

    let set = set_watch(&mut p, inner, Conditions::READABLE);
    let mut waiter = p.sibling();
    waiter.post(syscall::WAIT_SET_WAIT, [raw(set), PATH_A, 1, u64::MAX, 0]);
    assert!(waits_in(waiter.slot, |block| matches!(
        block,
        Block::Set { .. }
    )));

    start_faulting(&mut victim);
    assert_eq!(waiter.finish(), Ok(1));
    assert_event(&p, Conditions::READABLE);
    assert_eq!(
        poll(&mut p, inner, Conditions::READABLE),
        holds(Conditions::READABLE)
    );
    assert_eq!(
        poll(&mut p, write, Conditions::READABLE),
        Err(AxiomError::AccessDenied)
    );
    assert_eq!(
        poll(&mut p, inner, Conditions::WRITABLE),
        Err(AxiomError::Unsupported)
    );
    assert_eq!(
        p.call(
            syscall::FAULT_RECEIVE,
            receive_args(inner, REPORT, REPORT + 1)
        ),
        Err(AxiomError::InvalidArgument),
    );
    assert_eq!(
        p.call(
            syscall::FAULT_RECEIVE,
            [raw(inner), REPORT, 0, REGISTER_SIZE, 0]
        ),
        Err(AxiomError::InvalidArgument),
    );
    assert_eq!(
        p.call(syscall::FAULT_RECEIVE, receive_args(inner, FREE, 0)),
        Err(AxiomError::InvalidArgument),
    );

    let (first, registers) = receive(&mut p, inner).expect("inner delivery");
    assert_eq!(
        first.thread,
        msg::query(&mut p, thread).expect("thread info").label
    );
    assert_eq!(
        first.process,
        msg::query(&mut p, process).expect("process info").label
    );
    assert_eq!(
        (first.address, first.class, first.cause, first.access),
        (FREE, 1, 1, 1)
    );
    assert_eq!(
        poll(&mut p, inner, Conditions::READABLE),
        Err(AxiomError::TimedOut)
    );
    assert_eq!(
        answer(&mut p, outer, first.ticket, RESUME, None),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        answer(&mut p, inner, first.ticket, END_THREAD, None),
        Err(AxiomError::Unsupported)
    );
    assert_eq!(
        answer(&mut p, inner, first.ticket, PASS, Some(registers)),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        answer(&mut p, inner, first.ticket, 0, None),
        Err(AxiomError::InvalidArgument),
    );
    answer_retry(&mut p, inner, (first.ticket, registers));
    for registers in invalid_fault_registers(registers, user::WINDOW_END) {
        assert_eq!(
            answer(&mut p, inner, 0, RESUME, Some(registers)),
            Err(AxiomError::NotFound)
        );
        assert_eq!(
            answer(&mut p, inner, first.ticket, RESUME, Some(registers)),
            Err(AxiomError::InvalidArgument)
        );
    }

    assert_eq!(answer(&mut p, inner, first.ticket, PASS, None), Ok(0));
    let (second, same) = receive(&mut p, outer).expect("outward delivery");
    assert_ne!(first.ticket, second.ticket);
    assert_eq!(same, registers);
    assert_eq!(
        second,
        FaultReport {
            ticket: second.ticket,
            ..first
        }
    );
    assert_eq!(
        answer(&mut p, inner, first.ticket, PASS, None),
        Err(AxiomError::NotFound)
    );
    assert_eq!(answer(&mut p, outer, second.ticket, PASS, None), Ok(0));
    let UserReturn::Fault(fault) = victim.wait().expect("unhandled fault ends process") else {
        panic!("unhandled fault did not end process");
    };
    p.call(syscall::PROCESS_EXIT_INFO, [raw(process), PATH_A, 0, 0, 0])
        .expect("exit info");
    let mut bytes = [0; ExitInfo::SIZE];
    p.read(PATH_A, &mut bytes);
    assert_eq!(
        ExitInfo::decode(&bytes),
        Some(ExitInfo::Faulted(fault.exit_fault()))
    );
    assert_eq!(
        answer(&mut p, outer, second.ticket, RESUME, None),
        Err(AxiomError::NotFound)
    );
}

fn answer_retry(p: &mut Proxy, port: Handle, (ticket, registers): (u64, Registers)) {
    let space = p.space();
    p.write(REGISTERS, &registers.encode());
    let valid = FaultAnswer {
        ticket,
        registers: REGISTERS,
        size: Registers::WIRE_SIZE,
        action: RESUME,
        reserved: 0,
    };
    p.write(PATH_A, &valid.encode());
    space.change(REGISTERS, PageChange::Leave);
    p.post(syscall::FAULT_ANSWER, [raw(port), PATH_A, 0, 0, 0]);
    assert!(waits_in(p.slot(), |block| matches!(block, Block::Page)));
    let invalid = FaultAnswer {
        reserved: 1,
        ..valid
    };
    p.write(PATH_A, &invalid.encode());
    space.refuse();
    assert_eq!(p.finish(), Err(AxiomError::InvalidArgument));
    space.change(REGISTERS, PageChange::Arrive);
}

fn receiver_rights(p: &mut Proxy, port: Handle) {
    assert_eq!(
        p.call(syscall::DUPLICATE, [raw(port), READ.bits().into(), 0, 0, 0]),
        Err(AxiomError::AccessDenied),
    );

    let (send, receive) = msg::pair(p, 8, 1);
    for transfer in [msg::moving(port, WRITE), msg::copying(port, READ)] {
        assert_eq!(
            msg::send(p, send, b"", &[transfer]),
            Err(AxiomError::AccessDenied)
        );
    }
    assert_eq!(msg::send(p, send, b"", &[msg::copying(port, WRITE)]), Ok(0));
    let (_, grants, _) = msg::receive(p, receive, 0, 1).expect("writer travels");
    let [grant] = grants.as_slice() else {
        panic!("one granted writer")
    };
    assert_eq!(grant.rights, u32::from(WRITE.bits()));

    let root = objects::boot_handles().expect("boot objects").root;
    let root = process::grant_in(
        p.process(),
        handle_table::Access::new(ObjectKind::Directory, READ),
        root,
    )
    .expect("grant root");
    let program = p
        .open(root, "bin/hello", u64::from(READ.bits()))
        .expect("open program");
    assert_eq!(
        p.spawn(program, &[(port, READ)], b""),
        Err(AxiomError::AccessDenied)
    );
    let child = p
        .spawn(program, &[(port, WRITE)], b"")
        .expect("grant writer at spawn");
    p.wait(child).expect("wait for child");
    p.close(child).expect("close child");
}

fn close_and_rebind() {
    for delivered in [false, true] {
        let mut victim = UserContext::new().expect("process");
        let (mut p, [process, thread]) = target(&victim);
        let inner = port(&mut p);
        let outer = port(&mut p);
        let fresh = port(&mut p);
        let write = writer(&mut p, inner);
        let set = set_watch(&mut p, write, Conditions::CLOSED);
        assert_eq!(bind(&mut p, raw(thread), raw(inner)), Ok(0));
        assert_eq!(bind(&mut p, raw(process), raw(outer)), Ok(0));
        let mut waiter = p.sibling();
        waiter.post(syscall::WAIT_SET_WAIT, [raw(set), PATH_A, 1, u64::MAX, 0]);
        assert!(waits_in(waiter.slot, |block| matches!(
            block,
            Block::Set { .. }
        )));

        let mut direct = p.sibling();
        direct.post(
            syscall::OBJECT_WAIT,
            wait_args(write, Conditions::CLOSED, u64::MAX),
        );
        assert!(waits_in(direct.slot, |block| matches!(
            block,
            Block::FaultPort { .. }
        )));

        start_faulting(&mut victim);
        let ticket = delivered.then(|| receive(&mut p, inner).expect("first delivery").0.ticket);
        assert_eq!(
            call_without_reaper(&mut p, syscall::CLOSE, [raw(inner), 0, 0, 0, 0]),
            Ok(0)
        );
        assert_eq!(bind_without_reaper(&mut p, raw(thread), raw(fresh)), Ok(0));
        assert_eq!(
            bind_without_reaper(&mut p, raw(thread), raw(write)),
            Err(AxiomError::PeerClosed)
        );
        assert_eq!(
            call_without_reaper(
                &mut p,
                syscall::OBJECT_WAIT,
                wait_args(write, Conditions::CLOSED, 0)
            ),
            Err(AxiomError::TimedOut)
        );
        assert!(!waiter.is_done());
        assert!(!direct.is_done());

        if delivered {
            // Clearing the new binding also moves stops at the old closed port.
            assert_eq!(bind_without_reaper(&mut p, raw(thread), 0), Ok(0));
            assert_eq!(bind_without_reaper(&mut p, raw(thread), raw(fresh)), Ok(0));
        } else {
            assert_eq!(
                call_without_reaper(
                    &mut p,
                    syscall::FAULT_RECEIVE,
                    receive_args(outer, REPORT, 0),
                ),
                Err(AxiomError::Busy),
            );
            reaper::run_one_step();
        }
        assert_eq!(
            call_without_reaper(
                &mut p,
                syscall::FAULT_RECEIVE,
                receive_args(outer, REPORT, 0)
            ),
            Ok(0),
        );
        let report = read_report(&p, REPORT);
        assert_ne!(Some(report.ticket), ticket);

        reaper::run_one_step();
        assert_eq!(waiter.finish(), Ok(1));
        assert_eq!(direct.finish(), holds(Conditions::CLOSED));
        assert_event(&p, Conditions::CLOSED);
        assert_eq!(
            poll(&mut p, write, Conditions::CLOSED),
            holds(Conditions::CLOSED)
        );
        assert_eq!(receive(&mut p, fresh), Err(AxiomError::Busy));

        // Resuming without repairing the access creates a new fault at the
        // re-bound inner port. The old report has already passed that level.
        assert_eq!(answer(&mut p, outer, report.ticket, RESUME, None), Ok(0));
        let (new, _) = receive_ready(&mut p, fresh);
        assert_ne!(new.ticket, report.ticket);
        assert_eq!(answer(&mut p, fresh, new.ticket, RESUME, None), Ok(0));
        let (retried, registers) = receive_ready(&mut p, fresh);
        assert_ne!(new.ticket, retried.ticket);
        assert_eq!(
            answer(&mut p, fresh, new.ticket, RESUME, None),
            Err(AxiomError::NotFound)
        );
        let exit = fault_exit(registers, 42);
        assert_eq!(
            answer(&mut p, fresh, retried.ticket, RESUME, Some(exit)),
            Ok(0)
        );
        assert_eq!(victim.wait(), Ok(UserReturn::Exited(42)));
    }
    outward_order();
}

fn outward_order() {
    let (mut p, _) = current(&[]);
    let first_port = port(&mut p);
    let last_port = port(&mut p);
    let outer = port(&mut p);
    assert_eq!(bind(&mut p, 0, raw(outer)), Ok(0));

    let [first, middle, last] =
        core::array::from_fn(|_| p.create_thread().expect("faulting thread"));
    assert_eq!(bind(&mut p, raw(first), raw(first_port)), Ok(0));
    assert_eq!(bind(&mut p, raw(last), raw(last_port)), Ok(0));
    let labels =
        [middle, last, first].map(|thread| msg::query(&mut p, thread).expect("thread info").label);
    for thread in [first, middle, last] {
        let args = p.start_args(thread, &start_of(Program::Load, [FREE, 0]));
        p.call(syscall::THREAD_START, args)
            .expect("start faulting thread");
        stopped(p.slot_behind(thread));
    }
    for receiver in [last_port, first_port] {
        let (report, _) = receive(&mut p, receiver).expect("inner report");
        assert_eq!(answer(&mut p, receiver, report.ticket, PASS, None), Ok(0));
    }
    for label in labels {
        let (report, _) = receive(&mut p, outer).expect("outward report");
        assert_eq!(report.thread, label);
    }
    assert_eq!(receive(&mut p, outer), Err(AxiomError::Busy));
}

fn receiver_end() {
    let mut victim = UserContext::new().expect("victim");
    let (mut outer, [process, thread]) = target(&victim);
    let (mut inner, grants) = current(&[]);
    assert!(grants.is_empty());
    let inner_port = port(&mut inner);
    let outer_port = port(&mut outer);
    let inner_target = grant_thread(&inner, &victim, ADMIN);
    // The two monitors use their respective own handle tables.
    assert_eq!(bind(&mut inner, raw(inner_target), raw(inner_port)), Ok(0));
    assert_eq!(bind(&mut outer, raw(process), raw(outer_port)), Ok(0));
    start_faulting(&mut victim);
    let (old, _) = receive(&mut inner, inner_port).expect("delivered to dying receiver");
    let id = process::object_id(inner.process()).expect("inner id");
    exit_beside(id, 73);

    assert_eq!(
        bind_without_reaper(&mut outer, raw(thread), raw(outer_port)),
        Ok(0)
    );
    assert_eq!(inner.end(), UserReturn::Exited(73));
    let (report, _) = receive_ready(&mut outer, outer_port);
    assert_ne!(report.ticket, old.ticket);
    assert_eq!(report.thread, old.thread);
    assert_eq!(
        answer(&mut outer, outer_port, report.ticket, PASS, None),
        Ok(0)
    );
    assert!(matches!(victim.wait(), Ok(UserReturn::Fault(_))));
}

fn skip_own_receiver() {
    for refused in [false, true] {
        let (mut p, _) = current(&[]);
        let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread self"));
        let inner = port(&mut p);
        let outer = port(&mut p);
        let outer_write = writer(&mut p, outer);
        let mut sibling = p.sibling();

        assert_eq!(receive(&mut p, inner), Err(AxiomError::Busy));
        assert_eq!(bind(&mut p, raw(own), raw(inner)), Ok(0));
        assert_eq!(bind(&mut p, 0, raw(outer)), Ok(0));
        if refused {
            assert_eq!(receive(&mut p, outer_write), Err(AxiomError::AccessDenied));
        }

        p.read_around(0, FREE);
        p.post(syscall::YIELD, [0; 5]);
        stopped(p.slot());
        assert_eq!(
            sibling.call(syscall::FAULT_RECEIVE, receive_args(inner, REPORT, 0)),
            Err(AxiomError::Busy)
        );
        assert_eq!(
            sibling.call(syscall::FAULT_RECEIVE, receive_args(outer, REPORT, 0)),
            Ok(0)
        );
        assert_eq!(read_report(&p, REPORT).address, FREE);
    }
}

fn changed_output() {
    let mut first = UserContext::new().expect("first process");
    let mut second = UserContext::new().expect("second process");
    let (mut p, _) = current(&[]);
    let a = grant_process(&p, first.handle(), ADMIN);
    let b = grant_process(&p, second.handle(), ADMIN);
    let port = port(&mut p);
    let mut sibling = p.sibling();
    for target in [a, b] {
        assert_eq!(bind(&mut p, raw(target), raw(port)), Ok(0));
    }
    start_faulting(&mut first);
    start_faulting(&mut second);

    let space = p.space();
    let change = space.begin_protect((REGISTERS, user::PAGE_SIZE), Permissions::READ_WRITE);
    p.post(syscall::FAULT_RECEIVE, receive_args(port, REGISTERS, 0));
    assert!(waits_in(p.slot(), |block| matches!(block, Block::Page)));
    assert_eq!(
        sibling.call(syscall::FAULT_RECEIVE, receive_args(port, REPORT, 0)),
        Ok(0)
    );
    let before = read_report(&p, REPORT);
    change.complete(|| ()).expect("finish protect");
    assert_eq!(p.finish(), Ok(0));
    let after = read_report(&p, REGISTERS);
    assert_ne!(before.process, after.process);

    assert_eq!(answer(&mut p, port, after.ticket, RESUME, None), Ok(0));
    assert_eq!(
        p.call(
            syscall::OBJECT_WAIT,
            wait_args(port, Conditions::READABLE, u64::MAX)
        ),
        holds(Conditions::READABLE),
    );
    let change = space.begin_unmap(REGISTERS, user::PAGE_SIZE);
    p.post(syscall::FAULT_RECEIVE, receive_args(port, REGISTERS, 0));
    assert!(waits_in(p.slot(), |block| matches!(block, Block::Page)));
    change.complete(|| ()).expect("finish unmap");
    assert_eq!(p.finish(), Err(AxiomError::InvalidArgument));
    assert_eq!(
        p.call(syscall::FAULT_RECEIVE, receive_args(port, REPORT, 0)),
        Ok(0)
    );
    assert_eq!(read_report(&p, REPORT).thread, after.thread);
}

fn full_port() {
    let (mut a, _) = current(&[]);
    let (mut b, _) = current(&[]);
    let (mut p, _) = current(&[]);
    let first = grant_process(&p, a.process(), ADMIN);
    let second = grant_process(&p, b.process(), ADMIN);
    let port = port(&mut p);
    assert_eq!(bind(&mut p, raw(first), raw(port)), Ok(0));
    assert_eq!(bind(&mut p, raw(second), raw(port)), Ok(0));

    let first_labels = fill(&mut a, 15);
    let second_labels = fill(&mut b, 14);
    let taken = TakenStacks::all_but(0);
    assert_eq!(p.create_thread(), Err(AxiomError::OutOfMemory));
    drop(taken);

    let (old, _) = receive(&mut p, port).expect("head of full port");
    assert_eq!(old.thread, *first_labels.first().expect("first label"));
    assert_eq!(
        call_without_reaper(&mut p, syscall::PROCESS_END, [raw(first), 0, 0, 0, 0]),
        Ok(0)
    );

    for label in second_labels {
        let (report, _) = receive(&mut p, port).expect("second process's report");
        assert_eq!(report.thread, label);
    }
    assert_eq!(receive(&mut p, port), Err(AxiomError::Busy));
    assert_eq!(
        answer(&mut p, port, old.ticket, RESUME, None),
        Err(AxiomError::NotFound)
    );
    assert_eq!(a.end(), UserReturn::Ended);
}

fn fill(proxy: &mut Proxy, children: usize) -> Vec<u64> {
    let mut labels = Vec::new();
    for _ in 0..children {
        let thread = proxy.create_thread().expect("create faulting thread");
        labels.push(msg::query(proxy, thread).expect("label").label);
        let args = proxy.start_args(thread, &start_of(Program::Load, [FREE, 0]));
        proxy
            .call(syscall::THREAD_START, args)
            .expect("start faulting thread");
        stopped(proxy.slot_behind(thread));
    }
    let own = handle(
        proxy
            .call(syscall::THREAD_SELF, [0; 5])
            .expect("thread self"),
    );
    labels.push(msg::query(proxy, own).expect("last label").label);
    proxy.read_around(0, FREE);
    proxy.post(syscall::YIELD, [0; 5]);
    stopped(proxy.slot());
    labels
}

fn no_outer_port() {
    let mut victim = UserContext::new().expect("victim");
    let (mut p, [process, _]) = target(&victim);
    let fresh = port(&mut p);
    let port = port(&mut p);
    assert_eq!(bind(&mut p, raw(process), raw(port)), Ok(0));
    start_faulting(&mut victim);
    let (first, registers) = receive(&mut p, port).expect("first fault");
    let end = resume_at(registers, user::WINDOW_END);
    assert_eq!(answer(&mut p, port, first.ticket, RESUME, Some(end)), Ok(0));
    let (last, _) = receive_ready(&mut p, port);
    assert_eq!(
        (last.address, last.instruction, last.access),
        (user::WINDOW_END, user::WINDOW_END, 4)
    );

    assert_eq!(
        call_without_reaper(&mut p, syscall::CLOSE, [raw(port), 0, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(bind_without_reaper(&mut p, raw(process), raw(fresh)), Ok(0));
    turn();
    assert_eq!(victim.try_wait(), Ok(None));
    assert!(matches!(victim.wait(), Ok(UserReturn::Fault(_))));
    assert_eq!(receive(&mut p, fresh), Err(AxiomError::Busy));
}

fn unbind() {
    for (thread_level, delivered) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut victim = UserContext::new().expect("victim");
        let (mut p, [process, thread]) = target(&victim);
        let inner = port(&mut p);
        let outer = port(&mut p);
        if thread_level {
            assert_eq!(bind(&mut p, raw(process), raw(outer)), Ok(0));
        }
        let target = if thread_level { thread } else { process };
        assert_eq!(bind(&mut p, raw(target), raw(inner)), Ok(0));
        start_faulting(&mut victim);
        let old = delivered.then(|| receive(&mut p, inner).expect("inner report").0.ticket);

        assert_eq!(bind_without_reaper(&mut p, raw(target), 0), Ok(0));
        assert_eq!(
            call_without_reaper(
                &mut p,
                syscall::FAULT_RECEIVE,
                receive_args(inner, REPORT, 0)
            ),
            Err(AxiomError::Busy),
        );
        if thread_level {
            assert_eq!(
                call_without_reaper(
                    &mut p,
                    syscall::FAULT_RECEIVE,
                    receive_args(outer, REPORT, 0)
                ),
                Ok(0),
            );
            assert_ne!(Some(read_report(&p, REPORT).ticket), old);
        } else {
            let id = process::object_id(victim.handle()).expect("victim ID");
            assert!(
                process_finished(id),
                "process unbind must end an unhandled stop"
            );
        }
        if let Some(ticket) = old {
            assert_eq!(
                answer(&mut p, inner, ticket, RESUME, None),
                Err(AxiomError::NotFound)
            );
        }
    }

    let (mut p, _) = current(&[]);
    let first = port(&mut p);
    let second = port(&mut p);
    assert_eq!(bind(&mut p, 0, raw(first)), Ok(0));
    assert_eq!(bind(&mut p, 0, 0), Ok(0));
    assert_eq!(bind(&mut p, 0, raw(second)), Ok(0));
}

fn unbind_or_pass_self() {
    for pass in [false, true] {
        let (mut p, _) = current(&[]);
        let receiver = port(&mut p);
        assert_eq!(bind(&mut p, 0, raw(receiver)), Ok(0));
        let thread = p.create_thread().expect("faulting thread");
        let args = p.start_args(thread, &start_of(Program::Load, [FREE, 0]));
        p.call(syscall::THREAD_START, args)
            .expect("start faulting thread");
        stopped(p.slot_behind(thread));
        if pass {
            let (report, _) = receive(&mut p, receiver).expect("own report");
            p.write(
                PATH_A,
                &FaultAnswer {
                    ticket: report.ticket,
                    action: PASS,
                    ..FaultAnswer::default()
                }
                .encode(),
            );
            p.post(syscall::FAULT_ANSWER, [raw(receiver), PATH_A, 0, 0, 0]);
        } else {
            p.post(syscall::FAULT_BIND, [0; 5]);
        }
        assert!(matches!(p.end(), UserReturn::Fault(_)));
    }
}

fn authority() {
    let mut victim = UserContext::new().expect("victim");
    let (mut p, [target_process, target_thread]) = target(&victim);
    let receiver = port(&mut p);
    let writer = writer(&mut p, receiver);
    let powerless = handle(
        p.call(syscall::DUPLICATE, [raw(receiver), 0, 0, 0, 0])
            .expect("copy no rights"),
    );
    let read_only_process = grant_process(&p, victim.handle(), READ);
    let read_only_thread = grant_thread(&p, &victim, READ);
    let (legacy, _) = p.channel().expect("legacy channel");

    for (target, port, error) in [
        (read_only_process, receiver, AxiomError::AccessDenied),
        (read_only_thread, receiver, AxiomError::AccessDenied),
        (target_thread, powerless, AxiomError::AccessDenied),
        (target_thread, legacy, AxiomError::WrongKind),
    ] {
        assert_eq!(bind(&mut p, raw(target), raw(port)), Err(error));
    }

    for (handle, error) in [
        (legacy, AxiomError::WrongKind),
        (powerless, AxiomError::AccessDenied),
        (writer, AxiomError::AccessDenied),
    ] {
        assert_eq!(
            create(
                &mut p,
                abi::process::ProcessRequest {
                    fault_port: raw(handle),
                    version: abi::version::Version::new(0, 0),
                    ..REQUEST
                }
            ),
            Err(error),
        );
    }

    assert_eq!(
        p.send(legacy, b"", &[(receiver, READ)]),
        Err(AxiomError::AccessDenied)
    );
    let child = create(&mut p, REQUEST).expect("stopped child");
    for transfer in [msg::moving(receiver, WRITE), msg::copying(receiver, READ)] {
        let args = install_args(&mut p, child.process, &[transfer]);
        assert_eq!(
            p.call(syscall::PROCESS_INSTALL, args),
            Err(AxiomError::AccessDenied)
        );
    }
    let args = install_args(&mut p, child.process, &[msg::copying(receiver, WRITE)]);
    assert_eq!(p.call(syscall::PROCESS_INSTALL, args), Ok(0));

    assert_eq!(bind(&mut p, raw(target_thread), raw(receiver)), Ok(0));
    start_faulting(&mut victim);
    let (report, registers) = receive_ready(&mut p, receiver);
    assert_eq!(
        answer(&mut p, writer, report.ticket, RESUME, None),
        Err(AxiomError::AccessDenied),
    );
    assert_eq!(
        answer(
            &mut p,
            receiver,
            report.ticket,
            RESUME,
            Some(fault_exit(registers, 7))
        ),
        Ok(0),
    );
    assert_eq!(victim.wait(), Ok(UserReturn::Exited(7)));
    for target in [target_process, target_thread] {
        assert_eq!(
            bind(&mut p, raw(target), raw(receiver)),
            Err(AxiomError::NotFound)
        );
    }

    let (mut old, _) = Proxy::new(&[]);
    for number in [
        syscall::FAULT_PORT_CREATE,
        syscall::FAULT_BIND,
        syscall::FAULT_RECEIVE,
        syscall::FAULT_ANSWER,
    ] {
        assert_eq!(old.call(number, [0; 5]), Err(AxiomError::InvalidArgument));
    }
}

fn skip_after_delivery() {
    let (mut p, _) = current(&[]);
    let mut victim = UserContext::new().expect("first fault");
    let inner = port(&mut p);
    let outer = port(&mut p);
    let target = grant_thread(&p, &victim, ADMIN);
    assert_eq!(bind(&mut p, raw(target), raw(inner)), Ok(0));
    start_faulting(&mut victim);
    let (report, registers) = receive(&mut p, inner).expect("successful receive");
    assert_eq!(
        answer(
            &mut p,
            inner,
            report.ticket,
            RESUME,
            Some(fault_exit(registers, 0))
        ),
        Ok(0)
    );

    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread self"));
    assert_eq!(bind(&mut p, raw(own), raw(inner)), Ok(0));
    assert_eq!(bind(&mut p, 0, raw(outer)), Ok(0));
    let mut sibling = p.sibling();
    p.read_around(0, FREE);
    p.post(syscall::YIELD, [0; 5]);
    stopped(p.slot());
    assert_eq!(
        sibling.call(syscall::FAULT_RECEIVE, receive_args(inner, REPORT, 0)),
        Err(AxiomError::Busy),
    );
    assert_eq!(
        sibling.call(syscall::FAULT_RECEIVE, receive_args(outer, REPORT, 0)),
        Ok(0)
    );
}

fn register_answers() {
    let mut victim = UserContext::new().expect("victim");
    let (mut p, [_, thread]) = target(&victim);
    let receiver = port(&mut p);
    assert_eq!(bind(&mut p, raw(thread), raw(receiver)), Ok(0));
    start_faulting(&mut victim);

    let id = process::object_id(victim.handle()).expect("victim ID");
    let (fault, initial) = receive_ready(&mut p, receiver);
    let step = fault_single_step(initial, 0);
    assert_eq!(
        answer(&mut p, receiver, fault.ticket, RESUME, Some(step)),
        Ok(0)
    );

    let receiver_id = behind(&p, receiver);
    assert!(turns_until(|| process_finished(id)
        || objects::with_objects(|arena, _| {
            objects::fault_port::is_readable(arena, receiver_id)
        })));
    let (debug, saved) = receive(&mut p, receiver).expect("single step reports a debug trap");
    assert_eq!((debug.class, debug.detail & u64::from(u32::MAX)), (6, 1));
    assert!(has_single_step_flags(&saved));

    let exit = fault_exit_with_stack(saved, 0, 0x8000_0000_0000_0000);
    assert_eq!(
        answer(&mut p, receiver, debug.ticket, RESUME, Some(exit)),
        Ok(0)
    );
    assert_eq!(
        victim.wait(),
        Ok(UserReturn::Exited(0)),
        "the thread must go on without a single step"
    );
}

fn empty_and_reused() {
    let mut victim = UserContext::new().expect("victim");
    let (mut p, [process, thread]) = target(&victim);
    let old = port(&mut p);
    let outer = port(&mut p);
    assert_eq!(bind(&mut p, raw(thread), raw(old)), Ok(0));
    assert_eq!(bind(&mut p, raw(process), raw(outer)), Ok(0));

    let space = p.space();
    space.change(REGISTERS, PageChange::Leave);
    p.post(syscall::FAULT_RECEIVE, receive_args(old, REGISTERS, 0));
    assert!(turns_until(|| p.is_done()
        || matches!(
            scheduler::state(p.slot()),
            ThreadState::Blocked(Block::Page)
        )));
    assert!(p.is_done(), "empty port must not wait for an absent output");
    assert_eq!(p.finish(), Err(AxiomError::Busy));
    space.change(REGISTERS, PageChange::Arrive);

    let old_id = behind(&p, old);
    assert_eq!(
        call_without_reaper(&mut p, syscall::CLOSE, [raw(old), 0, 0, 0, 0]),
        Ok(0)
    );
    reaper::run_one_step();
    let reused = port(&mut p);
    let reused_id = behind(&p, reused);
    assert_eq!(reused_id.index(), old_id.index());
    assert_ne!(reused_id, old_id);
    start_faulting(&mut victim);
    assert_eq!(receive(&mut p, reused), Err(AxiomError::Busy));
    assert!(
        receive(&mut p, outer).is_ok(),
        "the stale binding must be skipped"
    );
}

fn answer_input_order() {
    let mut victim = UserContext::new().expect("victim");
    let (mut p, [_, thread]) = target(&victim);
    let receiver = port(&mut p);
    assert_eq!(bind(&mut p, raw(thread), raw(receiver)), Ok(0));
    start_faulting(&mut victim);
    let (report, registers) = receive_ready(&mut p, receiver);

    let space = p.space();
    p.write(REGISTERS, &registers.encode());
    let valid = FaultAnswer {
        ticket: report.ticket,
        registers: REGISTERS,
        size: Registers::WIRE_SIZE,
        action: RESUME,
        reserved: 0,
    };
    space.change(REGISTERS, PageChange::Leave);
    p.write(
        PATH_A,
        &FaultAnswer {
            action: PASS,
            ..valid
        }
        .encode(),
    );
    let call = [raw(receiver), PATH_A, 0, 0, 0];
    p.post(syscall::FAULT_ANSWER, call);
    assert!(turns_until(|| p.is_done()
        || matches!(
            scheduler::state(p.slot()),
            ThreadState::Blocked(Block::Page)
        )));
    assert!(
        p.is_done(),
        "an invalid pass must not read its register page"
    );
    assert_eq!(p.finish(), Err(AxiomError::InvalidArgument));

    p.write(PATH_A, &valid.encode());
    p.post(syscall::FAULT_ANSWER, call);
    assert!(waits_in(p.slot(), |block| matches!(block, Block::Page)));
    let change = space.begin_unmap(PATH_A, user::PAGE_SIZE);
    space.refuse();
    turn();
    assert!(
        !p.is_done(),
        "the answer mapping must settle before the register refusal"
    );
    change.complete(|| ()).expect("finish answer unmap");
    assert_eq!(p.finish(), Err(AxiomError::InvalidArgument));
}

fn changing_fault_cause() {
    for unmap in [true, false] {
        let mut victim = UserContext::new().expect("victim");
        let (mut p, [_, thread]) = target(&victim);
        let receiver = port(&mut p);
        assert_eq!(bind(&mut p, raw(thread), raw(receiver)), Ok(0));
        let handle = victim.handle();
        let space = crate::tests::hooks::Space {
            id: victim.space().expect("space"),
            root: process::address_space_root(handle).expect("root"),
        };
        space.map(FREE, &[0; 8]);
        let change = if unmap {
            space.begin_unmap(FREE, user::PAGE_SIZE)
        } else {
            space.begin_protect((FREE, user::PAGE_SIZE), Permissions::NONE)
        };
        space.change(FREE, PageChange::Leave);
        start_faulting(&mut victim);
        let (report, _) = receive_ready(&mut p, receiver);
        assert_eq!((report.address, report.cause), (FREE, 2));
        change.complete(|| ()).expect("finish mapping change");
    }
}

fn reaper_turns() {
    let (mut p, _) = current(&[]);
    let mut first = UserContext::new().expect("first stopped process");
    let mut second = UserContext::new().expect("second stopped process");
    let busy = port(&mut p);
    let empty = port(&mut p);
    let observe_busy = writer(&mut p, busy);
    let observe_empty = writer(&mut p, empty);
    let busy_id = behind(&p, busy);
    let outer = port(&mut p);
    let outer_id = behind(&p, outer);
    for victim in [&mut first, &mut second] {
        let thread = grant_thread(&p, victim, ADMIN);
        let process = grant_process(&p, victim.handle(), ADMIN);
        assert_eq!(bind(&mut p, raw(thread), raw(busy)), Ok(0));
        assert_eq!(bind(&mut p, raw(process), raw(outer)), Ok(0));
        start_faulting(victim);
    }
    for port in [busy, empty] {
        assert_eq!(
            call_without_reaper(&mut p, syscall::CLOSE, [raw(port), 0, 0, 0, 0]),
            Ok(0)
        );
    }

    reaper::run_one_step();
    assert!(objects::with_objects(|arena, _| {
        objects::fault_port::is_readable(arena, outer_id)
    }));
    assert_eq!(
        call_without_reaper(
            &mut p,
            syscall::FAULT_RECEIVE,
            receive_args(outer, REPORT, 0)
        ),
        Ok(0)
    );
    reaper::run_one_step();
    assert_eq!(
        call_without_reaper(
            &mut p,
            syscall::OBJECT_WAIT,
            wait_args(observe_empty, Conditions::CLOSED, 0)
        ),
        holds(Conditions::CLOSED)
    );
    assert_eq!(
        call_without_reaper(
            &mut p,
            syscall::OBJECT_WAIT,
            wait_args(observe_busy, Conditions::CLOSED, 0)
        ),
        Err(AxiomError::TimedOut)
    );
    assert!(!objects::with_objects(|arena, _| {
        objects::fault_port::is_readable(arena, outer_id)
    }));
    assert!(objects::with_objects(|arena, _| arena.get(busy_id).is_ok()));

    let (stopped_thread, _) = current(&[]);
    let ended = create(&mut p, REQUEST).expect("unstarted process");
    let ended_id = behind(&p, ended.process);
    let thread_process = process::object_id(stopped_thread.process()).expect("thread process");
    exit_beside(thread_process, 123);
    assert!(turns_until(|| has_stopped(stopped_thread.slot())));
    assert_eq!(
        call_without_reaper(
            &mut p,
            syscall::PROCESS_END,
            [raw(ended.process), 0, 0, 0, 0]
        ),
        Ok(0)
    );

    let set = handle(
        call_without_reaper(&mut p, syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0]).expect("wait set"),
    );
    let set_id = behind(&p, set);
    let owner = process::object_id(p.process()).expect("wait set owner");
    drop_handle(owner, set);

    // Keep at least one port in line across each reaper turn. Each of the
    // other queues must advance independently of that backlog.
    for _ in 0..24 {
        let port = handle(
            call_without_reaper(&mut p, syscall::FAULT_PORT_CREATE, [0; 5])
                .expect("new queued port"),
        );
        assert_eq!(
            call_without_reaper(&mut p, syscall::CLOSE, [raw(port), 0, 0, 0, 0]),
            Ok(0)
        );
        reaper::run_one_step();
    }
    assert!(!objects::with_objects(|arena, _| {
        process::has_live_threads(arena, thread_process)
    }));
    assert!(objects::with_objects(|arena, _| process::is_settled(
        arena, ended_id
    )));
    assert!(objects::with_objects(|arena, _| arena.get(set_id).is_err()));
    for _ in 0..24 {
        reaper::run_one_step();
    }

    // A process whose closed wait set sits behind another set on the wait-set
    // queue must stay in settling until its own set finishes closing.
    let blocker = handle(
        call_without_reaper(&mut p, syscall::WAIT_SET_CREATE, [640, 0, 0, 0, 0])
            .expect("blocking wait set"),
    );
    let timer = SetEntry {
        conditions: abi::wait_set::TIMER,
        deadline: u64::MAX,
        ..SetEntry::default()
    }
    .encode();
    p.write(PATH_A, &timer);
    for _ in 0..640 {
        call_without_reaper(
            &mut p,
            syscall::WAIT_SET_ADD,
            [raw(blocker), PATH_A, 0, 0, 0],
        )
        .expect("blocking timer");
    }
    let blocker_id = behind(&p, blocker);
    drop_handle(owner, blocker);

    let (mut settling, _) = current(&[]);
    let settling_id = process::object_id(settling.process()).expect("settling process");
    let owned_set = handle(
        call_without_reaper(&mut settling, syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("owned wait set"),
    );
    let owned_set_id = behind(&settling, owned_set);
    settling.post(syscall::EXIT, [0; 5]);
    assert!(turns_until(|| has_stopped(settling.slot())));

    let mut saw_waiting = false;
    for _ in 0..64 {
        reaper::run_one_step();
        let (settled, set_alive, no_space, blocker_gone) = objects::with_objects(|arena, _| {
            (
                process::is_settled(arena, settling_id),
                arena.get(owned_set_id).is_ok(),
                process::address_space_id(arena, settling_id).is_err(),
                arena.get(blocker_id).is_err(),
            )
        });
        assert!(
            !(settled && set_alive),
            "process settled while its closed wait set remained queued"
        );
        saw_waiting |= !settled && set_alive && no_space;
        if settled && blocker_gone {
            break;
        }
    }
    assert!(
        saw_waiting,
        "process must wait in settling for its queued wait set"
    );
    assert!(objects::with_objects(|arena, _| {
        process::is_settled(arena, settling_id)
            && arena.get(owned_set_id).is_err()
            && arena.get(blocker_id).is_err()
    }));
}
