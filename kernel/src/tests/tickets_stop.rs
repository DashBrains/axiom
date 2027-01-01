//! Foreign stop requests through the ring-3 syscall proxy (ADR 0050).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::conditions::Conditions;
use abi::fault::{
    END_THREAD, EVENT_FAULT, EVENT_START, EVENT_STOPPED, EVENT_SYSCALL, FaultAnswer, FaultReport,
    PROCESS_FOREIGN, RESUME, SATISFIES_REQUEST,
};
use abi::memory::Permissions;
use abi::process::{Name, ProcessCreated};
use abi::{AxiomError, Handle, Rights, syscall, user};
use cpu_state::CpuIndex;
use mapping_table::{Mapping, Placement as MapPlacement};
use object_arena::ObjectId;

use super::checks::Checks;
use super::delegated::{REQUEST, behind, create, end, thread_create};
use super::hooks::{resources, turns_until, waits_in, warm_up};
use super::msg::{handle, holds, wait_args};
use super::proxy::{DATA, PATH_A, Proxy, raw};
use super::smp_fixture::{Placement, cpu, spin_until};
use crate::arch::paging::UserAddress;
use crate::arch::testing::tickets_stop::{
    BREAKPOINT, CALL, SINGLE_STEP, SPIN, SYSCALL, instruction, registers_at, single_step,
};
use crate::arch::user::Registers;
use crate::memory::{self, Pages};
use crate::objects::address_space::{self, Change, NewMapping, Target};
use crate::objects::{self, insert_memory, reaper};
use crate::process;
use crate::scheduler::{self, Block};

const CODE: u64 = 0x1000_0000_0000;
const PAGE: u64 = user::PAGE_SIZE;
const CONTROL: u64 = CODE + PAGE;
const STACK: u64 = CONTROL + PAGE;
const REGISTERS: u64 = DATA + PAGE;

const BEFORE_REPORT: usize = 1;
const AFTER_REPORT: usize = 2;
const PORTS_LOCK: usize = 3;
const BEFORE_PAGE_HOLD: usize = 4;
const BEFORE_PAGE_PARK: usize = 5;
const BEFORE_PREEMPT: usize = 6;
static WATCHED_SLOT: AtomicUsize = AtomicUsize::new(0);
static RETURNS: AtomicUsize = AtomicUsize::new(0);
static REPORT_CPU: AtomicUsize = AtomicUsize::new(0);
static GATE: AtomicUsize = AtomicUsize::new(0);
static AT_GATE: AtomicBool = AtomicBool::new(false);
static HOLD_CONFIRMATION: AtomicBool = AtomicBool::new(false);
static POLLERS: AtomicUsize = AtomicUsize::new(0);
static REPEATED_POLLERS: AtomicUsize = AtomicUsize::new(0);
static RECHECK: AtomicBool = AtomicBool::new(false);
static CONFIRMED: AtomicBool = AtomicBool::new(false);

fn watched() -> bool {
    WATCHED_SLOT.load(Ordering::Acquire) == scheduler::current_slot() + 1
}

fn pause(point: usize) {
    if GATE.load(Ordering::Acquire) == point && watched() {
        AT_GATE.store(true, Ordering::Release);
        spin_until(|| GATE.load(Ordering::Acquire) != point);
    }
}

pub(crate) fn before_report() {
    if watched() {
        REPORT_CPU.store(crate::arch::cpu_index().get() + 1, Ordering::Release);
    }
    pause(BEFORE_REPORT);
}

pub(crate) fn after_report() {
    pause(AFTER_REPORT);
}

pub(crate) fn before_ports_lock() {
    pause(PORTS_LOCK);
}

pub(crate) fn before_page_fault_hold() {
    pause(BEFORE_PAGE_HOLD);
}

pub(crate) fn before_page_park() {
    pause(BEFORE_PAGE_PARK);
}

pub(crate) fn before_preempt() {
    pause(BEFORE_PREEMPT);
}

pub(crate) fn returning_to_user() {
    if watched() {
        RETURNS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn hold_confirmation(target: CpuIndex) -> bool {
    target == cpu(1) && HOLD_CONFIRMATION.load(Ordering::Acquire)
}

pub(crate) fn confirmation_pending(target: CpuIndex) {
    if target == cpu(1) {
        let bit = 1 << crate::arch::cpu_index().get();
        if POLLERS.fetch_or(bit, Ordering::AcqRel) & bit != 0 {
            REPEATED_POLLERS.fetch_or(bit, Ordering::Release);
        }
    }
}

pub(crate) fn before_recheck() {
    if RECHECK.load(Ordering::Acquire) && crate::arch::cpu_index() == cpu(2) {
        CONFIRMED.store(true, Ordering::Release);
    }
}

fn arm_gate(point: usize) {
    AT_GATE.store(false, Ordering::Relaxed);
    GATE.store(point, Ordering::Release);
}

fn disarm_gate() {
    GATE.store(0, Ordering::Release);
}

fn reset_pollers() {
    POLLERS.store(0, Ordering::Relaxed);
    REPEATED_POLLERS.store(0, Ordering::Relaxed);
}

fn hold_next_confirmation() {
    reset_pollers();
    HOLD_CONFIRMATION.store(true, Ordering::Release);
}

struct Child {
    server: Proxy,
    port: Handle,
    child: ProcessCreated,
    thread: Handle,
    slot: usize,
    label: u64,
    space: ObjectId,
    root: u64,
    placement: Placement,
    _service_placement: Placement,
}

impl Child {
    fn new(code: &[u8]) -> Self {
        let mut server = Proxy::named_current(Name::new("foreign-service").expect("service name"));
        let service_placement = Placement::new(server.slot(), CpuIndex::BOOT);
        let port = handle(
            server
                .call(syscall::FAULT_PORT_CREATE, [0; 5])
                .expect("port"),
        );
        let child = create(
            &mut server,
            abi::process::ProcessRequest {
                fault_port: raw(port),
                version: abi::version::Version::new(0, 0),
                ..REQUEST
            },
        )
        .expect("foreign child");
        let space = behind(&server, child.address_space);
        let root = objects::with_objects(|arena, _| {
            arena
                .get(space)
                .expect("space")
                .as_address_space()
                .expect("address space")
                .root()
        });

        let mut pages = Pages::new(1).expect("code page");
        pages.write(0, code).expect("code");
        address_space::map_new_object(space, CODE, Permissions::READ_EXECUTE, pages)
            .expect("map code");

        let thread = thread_create(&mut server, child.process, 0).expect("thread");
        let object = behind(&server, thread);
        let (slot, label) = objects::with_objects(|arena, _| {
            let thread = process::thread_ref(arena, object).expect("thread object");
            (thread.slot, thread.label)
        });

        RETURNS.store(0, Ordering::Relaxed);
        REPORT_CPU.store(0, Ordering::Relaxed);
        WATCHED_SLOT.store(slot + 1, Ordering::Release);
        Self {
            server,
            port,
            child,
            thread,
            slot,
            label,
            space,
            root,
            // The start and the first resume can both be tested while unclaimed.
            placement: Placement::new(slot, cpu(7)),
            _service_placement: service_placement,
        }
    }

    fn place(&self, target: CpuIndex) {
        self.placement.set(target);
        crate::arch::nudge(target);
    }

    fn map_control(&self) {
        address_space::map_new_object(
            self.space,
            CONTROL,
            Permissions::READ_WRITE,
            Pages::new(1).expect("control page"),
        )
        .expect("map control page");
    }

    fn map_pending(&self) -> Change {
        let mut pages = Some(Pages::new(1).expect("control page"));
        let object = objects::with_objects(|arena, _| insert_memory(arena, &mut pages))
            .expect("memory object");
        let new = NewMapping {
            target: Target::At(CONTROL, MapPlacement::InFree),
            length: PAGE,
            mapping: Mapping {
                object,
                offset: 0,
                permissions: Permissions::READ_WRITE,
                maximum: Permissions::READ_WRITE,
            },
        };
        let change =
            objects::with_objects(|arena, _| address_space::begin_map(arena, self.space, new))
                .ok()
                .expect("begin map");
        objects::release(&[object]);
        change
    }

    fn ran(&self) -> bool {
        let mut byte = [0];
        memory::read_user(
            UserAddress {
                root: self.root,
                virt: CONTROL,
            },
            &mut byte,
        )
        .expect("mapped control");
        byte == [1]
    }

    fn start(&mut self) {
        assert_eq!(
            self.server
                .call(syscall::THREAD_START, [raw(self.thread), 0, 0, 0, 0]),
            Ok(0)
        );
    }

    fn start_on(&mut self, target: CpuIndex) -> FaultReport {
        self.place(target);
        self.start();
        let (start, _) = self.receive();
        assert_eq!(start.event, EVENT_START);
        assert_eq!(start.flags, PROCESS_FOREIGN);
        start
    }

    fn receive(&mut self) -> (FaultReport, Registers) {
        assert_eq!(
            self.server.call(
                syscall::OBJECT_WAIT,
                wait_args(self.port, Conditions::READABLE, u64::MAX)
            ),
            holds(Conditions::READABLE)
        );
        let mut report = [0; FaultReport::SIZE];
        let mut registers = [0; Registers::SIZE];
        assert_eq!(
            self.server.call(
                syscall::FAULT_RECEIVE,
                [raw(self.port), DATA, REGISTERS, Registers::SIZE as u64, 0]
            ),
            Ok(0)
        );
        self.server.read(DATA, &mut report);
        self.server.read(REGISTERS, &mut registers);
        let report = FaultReport::decode(&report);
        assert_eq!(report.thread, self.label);
        (report, Registers::decode(&registers))
    }

    fn answer(&mut self, report: FaultReport, action: (u32, Option<Registers>)) {
        assert_eq!(self.try_answer(report, action), Ok(0));
    }

    fn try_answer(
        &mut self,
        report: FaultReport,
        (action, registers): (u32, Option<Registers>),
    ) -> Result<u64, AxiomError> {
        let mut answer = FaultAnswer {
            ticket: report.ticket,
            action,
            ..FaultAnswer::default()
        };
        if let Some(registers) = registers {
            self.server.write(REGISTERS, &registers.encode());
            answer.registers = REGISTERS;
            answer.size = Registers::WIRE_SIZE;
        }

        self.server.write(PATH_A, &answer.encode());
        self.server
            .call(syscall::FAULT_ANSWER, [raw(self.port), PATH_A, 0, 0, 0])
    }

    fn stop_args(&self) -> [u64; 5] {
        [raw(self.port), self.label, 0, 0, 0]
    }

    fn stop(&mut self) -> Result<u64, AxiomError> {
        self.server.call(syscall::FAULT_STOP, self.stop_args())
    }

    fn stop_report(&mut self, expected: Registers) -> FaultReport {
        let (report, registers) = self.receive();
        assert_eq!(report.event, EVENT_STOPPED);
        assert_eq!(report.flags, PROCESS_FOREIGN | SATISFIES_REQUEST);
        assert_eq!(report.instruction, instruction(expected));
        assert_eq!(registers, expected);
        report
    }

    fn end_at(&mut self, report: FaultReport) {
        self.answer(report, (END_THREAD, None));
        assert_eq!(self.stop(), Err(AxiomError::NotFound));
    }

    fn spinning_on_peer() -> Self {
        let mut fixture = Self::new(SPIN);
        fixture.map_control();
        let start = fixture.start_on(cpu(1));
        fixture.answer(start, (RESUME, Some(registers())));
        assert!(
            turns_until(|| fixture.ran()),
            "the child reached the spin loop"
        );
        assert_eq!(scheduler::claimed_on(fixture.slot), Some(cpu(1)));
        fixture
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Let cleanup run even if a check left the thread ineligible for a turn.
        self.place(CpuIndex::BOOT);
        WATCHED_SLOT.store(0, Ordering::Release);
    }
}

fn registers() -> Registers {
    registers_at(CODE, CONTROL, STACK)
}

fn spin_registers() -> Registers {
    registers_at(CODE + 3, CONTROL, STACK)
}

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("tickets-stop");
    let local = [
        (
            "receiver refusals and new or ready unclaimed thread",
            new_and_ready as fn(),
        ),
        (
            "an older queued or delivered report keeps its flags and ticket",
            standing,
        ),
        (
            "a stop wakes a page fault waiting for a mapping change",
            mapping_wait,
        ),
    ];
    let remote = [
        (
            "one peer confirms after the caller polls, with registers intact",
            acknowledge as fn(),
        ),
        (
            "confirmation while restoring ports precedes the return look",
            ports_lock,
        ),
        (
            "stop requests before and after a call or fault report",
            report_order,
        ),
        (
            "two concurrent stops coalesce and a later stop gets a new ticket",
            concurrent,
        ),
        (
            "end and port close win the last hold even after a report",
            recheck,
        ),
        (
            "stop requests before a page registration and before parking",
            page_wait_orders,
        ),
        (
            "port close and process end win an unconsumed request and the slot is reused",
            end_before_report,
        ),
        (
            "a claimed thread migrates between its stop request and report",
            migrate_requested,
        ),
    ];

    for (name, test) in local.into_iter().chain(
        remote
            .into_iter()
            .filter(|_| crate::arch::testing::cpu_is_up(cpu(3))),
    ) {
        test();
        checks.check(name).equals(
            (resources(), super::hooks::registrations()),
            (baseline.clone(), 0),
        );
    }
    checks.finish();
}

fn new_and_ready() {
    let mut fixture = Child::new(SPIN);
    fixture.map_control();
    assert_eq!(
        fixture
            .server
            .call(syscall::FAULT_STOP, [u64::MAX, fixture.label, 0, 0, 0]),
        Err(AxiomError::InvalidHandle)
    );
    let other = handle(
        fixture
            .server
            .call(syscall::FAULT_PORT_CREATE, [0; 5])
            .expect("port"),
    );
    assert_eq!(
        fixture
            .server
            .call(syscall::FAULT_STOP, [raw(other), fixture.label, 0, 0, 0]),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        fixture.server.call(
            syscall::FAULT_STOP,
            [raw(fixture.thread), fixture.label, 0, 0, 0]
        ),
        Err(AxiomError::WrongKind)
    );
    assert_eq!(
        fixture
            .server
            .call(syscall::FAULT_STOP, [raw(fixture.port), 0, 0, 0, 0]),
        Err(AxiomError::NotFound)
    );
    let native = handle(
        fixture
            .server
            .call(syscall::THREAD_SELF, [0; 5])
            .expect("native thread"),
    );
    let native = behind(&fixture.server, native);
    let label = objects::with_objects(|arena, _| {
        process::thread_ref(arena, native)
            .expect("native thread")
            .label
    });
    assert_eq!(
        fixture
            .server
            .call(syscall::FAULT_STOP, [raw(fixture.port), label, 0, 0, 0]),
        Err(AxiomError::NotFound)
    );
    let (mut legacy, _) = Proxy::new(&[]);
    assert_eq!(
        legacy.call(syscall::FAULT_STOP, [0; 5]),
        Err(AxiomError::InvalidArgument)
    );
    drop(legacy);

    assert_eq!(fixture.stop(), Err(AxiomError::NotFound), "created thread");
    fixture.start();
    let writer = fixture
        .server
        .duplicate(fixture.port, Rights::WRITE)
        .expect("writer");
    assert_eq!(
        fixture
            .server
            .call(syscall::FAULT_STOP, [raw(writer), fixture.label, 0, 0, 0]),
        Err(AxiomError::AccessDenied)
    );
    assert_eq!(
        fixture
            .server
            .call(syscall::FAULT_STOP, [raw(other), fixture.label, 0, 0, 0]),
        Err(AxiomError::NotFound)
    );
    assert_eq!(scheduler::claimed_on(fixture.slot), None);
    assert_eq!(fixture.stop(), Ok(0));
    fixture.place(CpuIndex::BOOT);

    let (start, _) = fixture.receive();
    assert_eq!(
        (start.event, start.flags),
        (EVENT_START, PROCESS_FOREIGN | SATISFIES_REQUEST)
    );

    fixture.place(cpu(7));
    fixture.answer(start, (RESUME, Some(registers())));
    assert_eq!(fixture.stop(), Ok(0));
    fixture.place(CpuIndex::BOOT);
    let stopped = fixture.stop_report(registers());
    assert!(!fixture.ran());
    assert_eq!(RETURNS.load(Ordering::Acquire), 0);
    fixture.end_at(stopped);
}

fn standing() {
    for delivered in [false, true] {
        let mut fixture = Child::new(SPIN);
        fixture.place(CpuIndex::BOOT);
        fixture.start();
        let old = if delivered {
            Some(fixture.receive().0)
        } else {
            assert!(waits_in(fixture.slot, |block| matches!(
                block,
                Block::FaultPort { .. }
            )));
            None
        };

        assert_eq!(fixture.stop(), Ok(0));
        let old = old.unwrap_or_else(|| fixture.receive().0);
        assert_eq!((old.event, old.flags), (EVENT_START, PROCESS_FOREIGN));
        fixture.answer(old, (RESUME, Some(registers())));
        let stopped = fixture.stop_report(registers());
        assert_ne!(stopped.ticket, old.ticket);
        assert_eq!(
            fixture.try_answer(old, (END_THREAD, None)),
            Err(AxiomError::NotFound)
        );
        assert_eq!(RETURNS.load(Ordering::Acquire), 0);
        fixture.end_at(stopped);
    }
}

fn mapping_wait() {
    let mut fixture = Child::new(SPIN);
    let pending = fixture.map_pending();
    let start = fixture.start_on(CpuIndex::BOOT);
    fixture.answer(start, (RESUME, Some(registers())));
    assert!(waits_in(fixture.slot, |block| matches!(block, Block::Page)));

    // A tick before the page fault adds a return, so the count can exceed 1.
    let returned = RETURNS.load(Ordering::Acquire);
    assert_eq!(fixture.stop(), Ok(0));
    let stopped = fixture.stop_report(registers());
    assert_eq!(RETURNS.load(Ordering::Acquire), returned);
    pending.complete(|| ()).expect("finish the mapping");
    fixture.answer(stopped, (RESUME, None));
    assert!(turns_until(|| fixture.ran()));
    fixture.place(CpuIndex::BOOT);
    assert_eq!(end(&mut fixture.server, fixture.child.process), Ok(0));
}

fn acknowledge() {
    let mut fixture = Child::spinning_on_peer();
    let (mut caller, _placed) = fixture.server.sibling_on_cpu(cpu(2));
    hold_next_confirmation();
    caller.post(syscall::FAULT_STOP, fixture.stop_args());
    spin_until(|| REPEATED_POLLERS.load(Ordering::Acquire) != 0 || caller.is_done());
    assert!(!caller.is_done(), "the stop must wait for a CPU answer");

    HOLD_CONFIRMATION.store(false, Ordering::Release);
    assert_eq!(caller.finish(), Ok(0));
    let count = RETURNS.load(Ordering::Acquire);
    let stopped = fixture.stop_report(spin_registers());
    assert_eq!(RETURNS.load(Ordering::Acquire), count);
    fixture.end_at(stopped);
}

fn ports_lock() {
    let mut fixture = Child::spinning_on_peer();
    let (mut caller, _placed) = fixture.server.sibling_on_cpu(cpu(2));
    arm_gate(PORTS_LOCK);
    crate::arch::mark_ports_dirty(cpu(1));
    crate::arch::nudge(cpu(1));
    spin_until(|| AT_GATE.load(Ordering::Acquire));
    let returned = RETURNS.load(Ordering::Acquire);
    reset_pollers();
    RECHECK.store(true, Ordering::Release);
    CONFIRMED.store(false, Ordering::Relaxed);
    caller.post(syscall::FAULT_STOP, fixture.stop_args());
    spin_until(|| POLLERS.load(Ordering::Acquire) != 0 || caller.is_done());
    assert!(
        !caller.is_done(),
        "peer still has interrupts off before the lock"
    );

    scheduler::with_ports_lock(|| {
        disarm_gate();
        spin_until(|| CONFIRMED.load(Ordering::Acquire));
        assert_eq!(RETURNS.load(Ordering::Acquire), returned);
    });
    RECHECK.store(false, Ordering::Release);
    assert_eq!(caller.finish(), Ok(0));
    let stopped = fixture.stop_report(spin_registers());
    assert_eq!(RETURNS.load(Ordering::Acquire), returned);
    fixture.end_at(stopped);
}

fn report_order() {
    let cases = [
        (CALL, EVENT_SYSCALL, 1, registers()),
        (SYSCALL, EVENT_SYSCALL, 0, registers()),
        (BREAKPOINT, EVENT_FAULT, 3, registers()),
        (SINGLE_STEP, EVENT_FAULT, 1, single_step(registers())),
    ];
    for (program, event, detail, initial) in cases {
        for gate in [BEFORE_REPORT, AFTER_REPORT] {
            let mut fixture = Child::new(program);
            let start = fixture.start_on(cpu(1));
            assert!(waits_in(fixture.slot, |block| matches!(
                block,
                Block::FaultPort { .. }
            )));

            arm_gate(gate);
            fixture.answer(start, (RESUME, Some(initial)));
            spin_until(|| AT_GATE.load(Ordering::Acquire));
            assert_eq!(fixture.stop(), Ok(0));
            disarm_gate();

            let (report, saved) = fixture.receive();
            assert_eq!((report.event, report.detail), (event, detail));
            assert_eq!(
                instruction(saved),
                CODE + if event == EVENT_SYSCALL { 2 } else { 1 }
            );
            if gate == BEFORE_REPORT {
                assert_ne!(report.flags & SATISFIES_REQUEST, 0);
                // A later trap is unmarked once the requested report was answered.
                fixture.answer(report, (RESUME, Some(initial)));
                let (next, _) = fixture.receive();
                assert_eq!((next.event, next.detail), (event, detail));
                assert_eq!(next.flags & SATISFIES_REQUEST, 0);
                fixture.end_at(next);
            } else {
                assert_eq!(report.flags & SATISFIES_REQUEST, 0);
                fixture.answer(report, (RESUME, None));
                let stop = fixture.stop_report(saved);
                assert_ne!(stop.ticket, report.ticket);
                fixture.end_at(stop);
            }
        }
    }
}

fn concurrent() {
    let mut fixture = Child::spinning_on_peer();
    let (mut first, _first_place) = fixture.server.sibling_on_cpu(cpu(2));
    let (mut second, _second_place) = fixture.server.sibling_on_cpu(cpu(3));
    hold_next_confirmation();

    // Keep the child in the masked return path until both requests are published.
    arm_gate(PORTS_LOCK);
    crate::arch::mark_ports_dirty(cpu(1));
    crate::arch::nudge(cpu(1));
    spin_until(|| AT_GATE.load(Ordering::Acquire));
    let count = RETURNS.load(Ordering::Acquire);

    first.post(syscall::FAULT_STOP, fixture.stop_args());
    second.post(syscall::FAULT_STOP, fixture.stop_args());
    spin_until(|| POLLERS.load(Ordering::Acquire) == 0b1100 || first.is_done() || second.is_done());
    assert!(!first.is_done() && !second.is_done());
    HOLD_CONFIRMATION.store(false, Ordering::Release);
    disarm_gate();

    assert_eq!(first.finish(), Ok(0));
    assert_eq!(second.finish(), Ok(0));
    let old = fixture.stop_report(spin_registers());
    assert_eq!(RETURNS.load(Ordering::Acquire), count);
    assert_eq!(fixture.stop(), Ok(0));
    fixture.answer(old, (RESUME, None));
    let new = fixture.stop_report(spin_registers());
    assert_ne!(old.ticket, new.ticket);
    assert_eq!(RETURNS.load(Ordering::Acquire), count);
    fixture.end_at(new);
}

fn recheck() {
    for close in [false, true] {
        let mut fixture = Child::spinning_on_peer();
        let (mut caller, _placed) = fixture.server.sibling_on_cpu(cpu(2));
        hold_next_confirmation();
        caller.post(syscall::FAULT_STOP, fixture.stop_args());
        spin_until(|| POLLERS.load(Ordering::Acquire) != 0 || caller.is_done());
        assert!(!caller.is_done());

        let report = fixture.stop_report(spin_registers());
        if close {
            fixture.server.close(fixture.port).expect("close receiver");
        } else {
            assert_eq!(end(&mut fixture.server, fixture.child.process), Ok(0));
            assert_eq!(report.flags, PROCESS_FOREIGN | SATISFIES_REQUEST);
        }

        HOLD_CONFIRMATION.store(false, Ordering::Release);
        crate::arch::nudge(cpu(1));
        assert_eq!(caller.finish(), Err(AxiomError::NotFound));
    }
}

fn page_wait_orders() {
    for gate in [BEFORE_PAGE_HOLD, BEFORE_PAGE_PARK] {
        let mut fixture = Child::new(SPIN);
        let pending = fixture.map_pending();
        let start = fixture.start_on(cpu(1));

        arm_gate(gate);
        fixture.answer(start, (RESUME, Some(registers())));
        spin_until(|| AT_GATE.load(Ordering::Acquire));
        assert_eq!(scheduler::claimed_on(fixture.slot), Some(cpu(1)));
        // As in `mapping_wait`, the count can exceed 1.
        let returned = RETURNS.load(Ordering::Acquire);
        assert_eq!(fixture.stop(), Ok(0));
        disarm_gate();

        let stopped = fixture.stop_report(registers());
        assert_eq!(RETURNS.load(Ordering::Acquire), returned);
        pending.complete(|| ()).expect("finish the mapping");
        fixture.answer(stopped, (RESUME, None));
        assert!(turns_until(|| fixture.ran()));
        assert_eq!(end(&mut fixture.server, fixture.child.process), Ok(0));
    }
}

fn end_before_report() {
    for close in [false, true] {
        let slot;
        {
            let mut fixture = Child::spinning_on_peer();
            slot = fixture.slot;
            let (mut caller, _placed) = fixture.server.sibling_on_cpu(cpu(2));

            arm_gate(PORTS_LOCK);
            crate::arch::mark_ports_dirty(cpu(1));
            crate::arch::nudge(cpu(1));
            spin_until(|| AT_GATE.load(Ordering::Acquire));
            let returned = RETURNS.load(Ordering::Acquire);
            REPORT_CPU.store(0, Ordering::Release);
            reset_pollers();
            caller.post(syscall::FAULT_STOP, fixture.stop_args());
            spin_until(|| POLLERS.load(Ordering::Acquire) != 0 || caller.is_done());
            assert!(
                !caller.is_done(),
                "target is still in the masked return path"
            );

            if close {
                fixture
                    .server
                    .close(fixture.port)
                    .expect("close the receiver");
                while !scheduler::is_slot_marked(slot) {
                    assert!(reaper::try_run_one_step(), "port closure has reaper work");
                }
            } else {
                assert_eq!(end(&mut fixture.server, fixture.child.process), Ok(0));
            }
            assert!(scheduler::is_slot_marked(slot));
            disarm_gate();

            assert_eq!(caller.finish(), Err(AxiomError::NotFound));
            assert_eq!(
                fixture.server.call(
                    syscall::OBJECT_WAIT,
                    wait_args(fixture.child.process, Conditions::SETTLED, u64::MAX)
                ),
                holds(Conditions::SETTLED)
            );
            assert_eq!(RETURNS.load(Ordering::Acquire), returned);
            assert_eq!(
                REPORT_CPU.load(Ordering::Acquire),
                0,
                "a marked thread tried to report"
            );
        }

        let mut replacement = Child::new(CALL);
        assert_eq!(replacement.slot, slot);
        let start = replacement.start_on(cpu(1));
        replacement.answer(start, (RESUME, Some(registers())));
        let (report, _) = replacement.receive();
        assert_eq!(
            (report.event, report.flags),
            (EVENT_SYSCALL, PROCESS_FOREIGN)
        );
        replacement.end_at(report);
    }
}

fn migrate_requested() {
    let mut fixture = Child::spinning_on_peer();
    let (_next, _next_place) = fixture.server.sibling_on_cpu(cpu(1));
    let (mut caller, _placed) = fixture.server.sibling_on_cpu(cpu(2));

    arm_gate(BEFORE_PREEMPT);
    spin_until(|| AT_GATE.load(Ordering::Acquire));
    assert_eq!(scheduler::claimed_on(fixture.slot), Some(cpu(1)));
    let returned = RETURNS.load(Ordering::Acquire);

    reset_pollers();
    caller.post(syscall::FAULT_STOP, fixture.stop_args());
    spin_until(|| POLLERS.load(Ordering::Acquire) != 0 || caller.is_done());
    assert!(!caller.is_done());
    fixture.place(cpu(3));
    disarm_gate();

    assert_eq!(caller.finish(), Ok(0));
    let report = fixture.stop_report(spin_registers());
    assert_eq!(REPORT_CPU.load(Ordering::Acquire), cpu(3).get() + 1);
    assert_eq!(RETURNS.load(Ordering::Acquire), returned);
    fixture.end_at(report);
}
