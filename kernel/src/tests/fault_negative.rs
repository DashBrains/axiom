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
use crate::arch::testing::{fault_exit, invalid_fault_registers, resume_at};
use crate::objects::{self, reaper};
use crate::process::usermode::UserContext;
use crate::process::{self, UserReturn};
use crate::scheduler::Block;
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    exit_beside, registrations, resources, turn, turns_until, waits_in, warm_up,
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
    let (report, _) = receive(&mut outer, outer_port).expect("surviving handler receives fault");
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
    assert_eq!(p.create_thread(), Err(AxiomError::OutOfMemory));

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
