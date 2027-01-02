//! Native fault ports. The library owns the stopped-thread lists and ticket
//! transitions. The kernel applies their results in the same object hold.

use core::num::NonZeroU32;

use crate::arch::user::Registers;
use ::fault_port::{
    At, Delivery, EndReason, Level, PortId, PortRecord, ProcessId, ProcessRecord, Records, Step,
    Stopped, ThreadId, ThreadRecord, Way,
};
use ::wait_set::Watchers;
use abi::conditions::Conditions;
use abi::fault::{
    ADDRESS_VALID, EVENT_FAULT, EVENT_START, EVENT_STOPPED, EVENT_SYSCALL, FaultReport,
    PROCESS_FOREIGN, SATISFIES_REQUEST,
};
use abi::{AxiomError, Rights};
use alloc::boxed::Box;
use object_arena::ObjectId;

use super::reaper::Hint;
use super::wait::{self, CallError, Event, NEVER, Pause};
use super::{
    Object, ObjectArena, ProcessState, Released, Thread, ThreadLife, conditions, release_object,
};
use crate::arch::user::UserFault;
use crate::memory::heap;
use crate::process::{self, FaultDiagnostic, UserReturn};
use crate::scheduler::{self, Block, ThreadEnd, WaitList};
use crate::synchronization::{Lock, LockName};

/// The receiver never travels. Its original process determines whether this
/// port can operate before the reaper has marked it.
pub(crate) struct Port {
    record: PortRecord,
    receiver: ObjectId,
    phase: Phase,
    pub(super) readable: WaitList,
    pub(super) closed: WaitList,
    pub(super) watchers: Watchers,
}

enum Phase {
    Open,
    Closing { next: Option<ObjectId> },
    Drained,
}

impl Port {
    #[cfg(feature = "test-limits")]
    pub(crate) fn receiver_withdrawn(&self) -> bool {
        !matches!(self.phase, Phase::Open)
    }

    pub(crate) const fn new(receiver: ObjectId) -> Self {
        Self {
            record: PortRecord::new(),
            receiver,
            phase: Phase::Open,
            readable: WaitList::EMPTY,
            closed: WaitList::EMPTY,
            watchers: Watchers::EMPTY,
        }
    }

    #[cfg(feature = "thread-hooks")]
    pub(crate) fn waiter_count(&self) -> u32 {
        self.readable.len() + self.closed.len()
    }

    pub(super) const fn is_drained(&self) -> bool {
        matches!(self.phase, Phase::Drained)
    }

    #[cfg(feature = "test-performance")]
    pub(crate) fn has_delivered(&self) -> bool {
        self.record.has_delivered()
    }
}

/// What caused a thread to stop at a fault port. Shares storage with `UserFault`
/// so [`Saved`] stays within its 264-byte budget.
#[derive(Clone, Copy)]
enum StopEvent {
    None,
    Fault(UserFault),
    Syscall { detail: u64, instruction: u64 },
    Start,
    Requested { instruction: u64 },
}

/// Reserved when the thread is created. The report's ticket and labels are
/// assembled at delivery from the owning records.
pub(crate) struct Saved {
    record: Option<ThreadRecord>,
    registers: Registers,
    event: StopEvent,
    satisfies_request: bool,
}

const _: () = assert!(size_of::<Saved>() <= 264);

impl Saved {
    #[inline(never)]
    pub(crate) fn allocate() -> Result<Box<[Self; 1]>, AxiomError> {
        let allocation = heap::allocate_uninit()?;
        Ok(Box::write(
            allocation,
            [Self {
                record: None,
                registers: Registers::default(),
                event: StopEvent::None,
                satisfies_request: false,
            }],
        ))
    }

    fn assign_owner(&mut self, process: ObjectId) {
        assert!(self.record.is_none(), "a thread was published twice");
        self.record = Some(ThreadRecord::new(process_id(process)));
    }

    fn owner(&self) -> ObjectId {
        object(self.record().process().get())
    }

    fn record(&self) -> &ThreadRecord {
        self.record
            .as_ref()
            .unwrap_or_else(|| panic!("a published thread has no fault record"))
    }
}

struct Work {
    first: Option<ObjectId>,
    last: Option<ObjectId>,
}

// The arena still owns every transition. This lock also lets the kernel's
// idle loop check for reaper work without inspecting the arena.
static WORK: Lock<Work> = Lock::new(
    LockName::Reaper,
    Work {
        first: None,
        last: None,
    },
);

fn raw(id: ObjectId) -> NonZeroU32 {
    NonZeroU32::new(id.to_raw()).unwrap_or_else(|| panic!("a live object has no generation"))
}

fn object(id: NonZeroU32) -> ObjectId {
    ObjectId::from_raw(id.get())
}

pub(crate) fn process_id(id: ObjectId) -> ProcessId {
    ProcessId::new(raw(id))
}

pub(crate) fn thread_id(id: ObjectId) -> ThreadId {
    ThreadId::new(raw(id))
}

pub(crate) fn port_id(id: ObjectId) -> PortId {
    PortId::new(raw(id))
}

pub(crate) fn thread_object(id: ThreadId) -> ObjectId {
    object(id.get())
}

fn port(arena: &ObjectArena, id: ObjectId) -> Option<&Port> {
    let Object::FaultPort(port) = arena.get(id).ok()? else {
        return None;
    };
    Some(port)
}

fn port_mut(arena: &mut ObjectArena, id: ObjectId) -> Option<&mut Port> {
    let Object::FaultPort(port) = arena.get_mut(id).ok()? else {
        return None;
    };
    Some(port)
}

fn state(thread: &Thread) -> Option<&Saved> {
    let [saved] = thread.fault.as_deref()?;
    Some(saved)
}

fn state_mut(thread: &mut Thread) -> Option<&mut Saved> {
    let [saved] = thread.fault.as_deref_mut()?;
    Some(saved)
}

pub(crate) fn assign_owner(thread: &mut Thread) {
    let process = thread.process;
    state_mut(thread)
        .unwrap_or_else(|| panic!("a new thread has no fault allocation"))
        .assign_owner(process);
}

fn saved(arena: &ObjectArena, id: ThreadId) -> &Saved {
    let thread = process::thread_ref(arena, thread_object(id))
        .unwrap_or_else(|_| panic!("a stopped thread lost its object"));
    state(thread).unwrap_or_else(|| panic!("a stopped thread lost its fault allocation"))
}

fn saved_mut(arena: &mut ObjectArena, id: ThreadId) -> &mut Saved {
    let thread = process::thread_mut(arena, thread_object(id))
        .unwrap_or_else(|_| panic!("a stopped thread lost its object"));
    state_mut(thread).unwrap_or_else(|| panic!("a stopped thread lost its fault allocation"))
}

impl Records for ObjectArena {
    fn thread(&self, id: ThreadId) -> Option<&ThreadRecord> {
        let thread = process::thread_ref(self, thread_object(id)).ok()?;
        state(thread)?.record.as_ref()
    }

    fn thread_mut(&mut self, id: ThreadId) -> Option<&mut ThreadRecord> {
        let thread = process::thread_mut(self, thread_object(id)).ok()?;
        state_mut(thread)?.record.as_mut()
    }

    fn process(&self, id: ProcessId) -> Option<&ProcessRecord> {
        Some(&process::process_ref(self, object(id.get())).ok()?.faults)
    }

    fn process_mut(&mut self, id: ProcessId) -> Option<&mut ProcessRecord> {
        Some(&mut process::process_mut(self, object(id.get())).ok()?.faults)
    }

    fn port(&self, id: PortId) -> Option<&PortRecord> {
        Some(&port(self, object(id.get()))?.record)
    }

    fn port_mut(&mut self, id: PortId) -> Option<&mut PortRecord> {
        Some(&mut port_mut(self, object(id.get()))?.record)
    }

    fn receiver_has_ended(&self, id: PortId) -> bool {
        port(self, object(id.get())).is_none_or(|port| !process_is_live(self, port.receiver))
    }
}

fn process_is_live(arena: &ObjectArena, id: ObjectId) -> bool {
    process::process_ref(arena, id)
        .is_ok_and(|process| matches!(process.state, ProcessState::Ready | ProcessState::Running))
}

pub(crate) fn is_open(arena: &ObjectArena, id: ObjectId) -> bool {
    arena
        .get(id)
        .is_ok_and(|object| matches!(object, Object::FaultPort(_)))
        && ::fault_port::is_open(arena, port_id(id))
}

pub(crate) fn is_readable(arena: &ObjectArena, id: ObjectId) -> bool {
    ::fault_port::is_readable(arena, port_id(id))
}

/// Registers a newly published foreign process on the open port `port_obj` and
/// returns its serving process.
pub(crate) fn create_foreign(
    arena: &mut ObjectArena,
    process: ObjectId,
    port_obj: ObjectId,
) -> ObjectId {
    let server = port(arena, port_obj)
        .unwrap_or_else(|| panic!("a checked fault port disappeared during publication"))
        .receiver;
    ::fault_port::create_foreign(arena, process_id(process), port_id(port_obj));
    server
}

fn live_binding(arena: &ObjectArena, bound: Option<PortId>) -> bool {
    bound.is_some_and(|id| arena.port(id).is_some() && ::fault_port::is_open(arena, id))
}

/// Whether `process`'s bound fault port is still open.
pub(crate) fn has_live_binding(arena: &ObjectArena, process: ObjectId) -> bool {
    process::process_ref(arena, process)
        .is_ok_and(|record| live_binding(arena, record.fault_binding))
}

#[derive(Clone, Copy)]
pub(crate) enum Target {
    Process(ObjectId),
    Thread(ObjectId),
}

impl Target {
    /// Changes a binding and moves any report it displaces, in this hold.
    pub(crate) fn bind(
        self,
        arena: &mut ObjectArena,
        replacement: Option<PortId>,
    ) -> Result<Option<FaultDiagnostic>, AxiomError> {
        let (owner, old) = match self {
            Self::Process(id) => (id, process::process_ref(arena, id)?.fault_binding),
            Self::Thread(id) => {
                let thread = process::thread_ref(arena, id)?;
                if matches!(thread.state, ThreadLife::Stopped(_))
                    || (thread.is_foreign
                        && thread.state == ThreadLife::Live
                        && scheduler::is_place_marked(thread.place))
                {
                    return Err(AxiomError::NotFound);
                }
                (thread.process, thread.fault_binding)
            }
        };
        if !process_is_live(arena, owner) {
            return Err(AxiomError::NotFound);
        }
        if process::process_ref(arena, owner)?.is_foreign {
            return Err(AxiomError::Unsupported);
        }
        if let Some(new) = replacement {
            if !::fault_port::is_open(arena, new) {
                return Err(AxiomError::PeerClosed);
            }
            if live_binding(arena, old) {
                return Err(AxiomError::AlreadyExists);
            }
        }

        match self {
            Self::Process(id) => {
                process::process_mut(arena, id)?.fault_binding = replacement;
                if replacement.is_none() {
                    return Ok(move_threads(
                        arena,
                        process_id(id),
                        At::Level(Level::PROCESS),
                    ));
                }
            }
            Self::Thread(id) => {
                process::thread_mut(arena, id)?.fault_binding = replacement;
                if replacement.is_none()
                    && saved(arena, thread_id(id))
                        .record()
                        .standing_at()
                        .is_some_and(|(_, level)| level == Level::THREAD)
                {
                    return Ok(move_outward(arena, thread_id(id)));
                }
            }
        }
        Ok(None)
    }
}

fn route(arena: &ObjectArena, id: ThreadId) -> ([Option<PortId>; 2], Option<PortId>) {
    let thread = process::thread_ref(arena, thread_object(id))
        .unwrap_or_else(|_| panic!("a faulting thread lost its object"));
    let process = process::process_ref(arena, thread.process)
        .unwrap_or_else(|_| panic!("a faulting thread lost its process"));
    let ports = [thread.fault_binding, process.fault_binding]
        .map(|id| id.filter(|&port| arena.port(port).is_some()));
    (ports, thread.last_receiver)
}

/// Records the fault and parks on the thread's kernel stack. Only the thread
/// that owns the frame reads the answer to apply it there.
pub(crate) fn report(fault: UserFault, registers: &mut Registers) -> bool {
    report_event(StopEvent::Fault(fault), registers)
}

/// Records a foreign system call and parks until the serving process answers.
pub(crate) fn report_syscall(detail: u64, instruction: u64, registers: &mut Registers) -> bool {
    report_event(
        StopEvent::Syscall {
            detail,
            instruction,
        },
        registers,
    )
}

/// Records a foreign thread's initial start event before its first return to
/// user mode.
pub(crate) fn report_start(registers: &mut Registers) -> bool {
    report_event(StopEvent::Start, registers)
}

/// Reports a request at the final look before return to user mode.
pub(crate) fn report_requested(instruction: u64, registers: &mut Registers) -> bool {
    report_event(StopEvent::Requested { instruction }, registers)
}

fn report_event(event: StopEvent, registers: &mut Registers) -> bool {
    #[cfg(feature = "test-tickets")]
    crate::tests::hooks::before_fault_report();

    let id = thread_id(scheduler::current_thread());
    #[cfg(feature = "test-tickets-stop")]
    crate::tests::tickets_stop::before_report();
    let mut first = true;
    let mut diagnostic = None;
    let result = wait::until(|arena, wait| {
        if first {
            first = false;
            let saved = saved_mut(arena, id);
            saved.event = event;
            saved.registers = *registers;

            let (ports, skip) = route(arena, id);
            let stopped = ::fault_port::stop(
                arena,
                id,
                Way {
                    ports: &ports,
                    skip,
                },
            );
            if let StopOutcome::Ended(found) = apply_stop(arena, id, stopped) {
                diagnostic = found;
                return Ok(false);
            }
        }

        let saved = saved(arena, id);
        if saved.record().standing_at().is_none() {
            *registers = saved.registers;
            return Ok(true);
        }

        wait.register(arena, (thread_object(id), Event::FaultResume));
        Err(Pause::Park(Block::FaultPort { deadline: NEVER }))
    });

    let resumed = match result {
        Ok(resumed) => {
            if let Some(diagnostic) = diagnostic {
                diagnostic.write();
            }
            resumed
        }
        Err(CallError::Ended) => false,
        Err(CallError::Failed(error)) => panic!("a fault wait failed: {error:?}"),
    };
    #[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
    if !resumed {
        crate::tests::hooks::pause_fault_exit();
    }
    resumed
}

enum StopOutcome {
    Waiting,
    Ended(Option<FaultDiagnostic>),
}

fn apply_stop(arena: &mut ObjectArena, id: ThreadId, stopped: Stopped) -> StopOutcome {
    match stopped {
        Stopped::Wait {
            port,
            became_readable,
            satisfies_request,
        } => {
            saved_mut(arena, id).satisfies_request = satisfies_request;
            if satisfies_request {
                let thread = process::thread_ref(arena, thread_object(id))
                    .unwrap_or_else(|_| panic!("a requested report lost its thread"));
                scheduler::report_published(thread.place);
            }
            if became_readable {
                conditions::changed(arena, object(port.get()), Conditions::READABLE);
            }
            StopOutcome::Waiting
        }
        Stopped::End(EndReason::Faulted) => {
            let StopEvent::Fault(fault) = saved(arena, id).event else {
                panic!("a stopped native thread has no fault");
            };
            StopOutcome::Ended(process::end_fault(arena, thread_object(id), fault))
        }
        Stopped::End(EndReason::PortClosed) => {
            let owner = saved(arena, id).owner();
            process::end(
                arena,
                owner,
                ProcessState::Finished(UserReturn::FaultPortClosed),
            );
            StopOutcome::Ended(None)
        }
    }
}

pub(crate) fn move_outward(arena: &mut ObjectArena, id: ThreadId) -> Option<FaultDiagnostic> {
    let (ports, skip) = route(arena, id);
    let stopped = ::fault_port::move_outward(
        arena,
        id,
        Way {
            ports: &ports,
            skip,
        },
    );
    match apply_stop(arena, id, stopped) {
        StopOutcome::Waiting => None,
        StopOutcome::Ended(diagnostic) => diagnostic,
    }
}

fn move_threads(arena: &mut ObjectArena, id: ProcessId, at: At) -> Option<FaultDiagnostic> {
    while let Some(thread) = ::fault_port::next_standing(arena, id, at) {
        if let Some(diagnostic) = move_outward(arena, thread) {
            return Some(diagnostic);
        }
    }
    None
}

#[cfg(feature = "test-performance")]
pub(crate) fn note_performance_answer(
    arena: &ObjectArena,
    id: ThreadId,
    registers: Option<&Registers>,
) {
    let report = saved(arena, id);
    if matches!(
        report.event,
        StopEvent::Syscall {
            detail: abi::fault::SYSCALL_INSTRUCTION,
            ..
        }
    ) && let Some((sequence, uid)) =
        crate::arch::user::performance_getuid(&report.registers, registers)
    {
        crate::tests::performance::uid_answer(sequence, uid);
    }
}

pub(crate) fn resume(arena: &mut ObjectArena, id: ThreadId, registers: Option<&Registers>) {
    if let Some(registers) = registers {
        saved_mut(arena, id).registers = *registers;
    }
    ::fault_port::resume(arena, id);
    wait::wake(arena, (thread_object(id), Event::FaultResume));
}

/// Ends one foreign thread with exit code 0. If no other live, unmarked thread
/// remains in the process, ends the process with reason 1 and code 0 in the
/// same hold.
pub(crate) fn end_thread(arena: &mut ObjectArena, id: ThreadId) {
    let thread_obj = thread_object(id);
    let (owner, place) = {
        let thread = process::thread_ref(arena, thread_obj)
            .unwrap_or_else(|_| panic!("an answered foreign thread lost its object"));
        (thread.process, thread.place)
    };
    ::fault_port::end_thread(arena, id);
    scheduler::mark_place(place, ThreadEnd::Exited(0));
    wait::wake(arena, (thread_obj, Event::FaultResume));

    let has_other_live = process::process_ref(arena, owner)
        .ok()
        .is_some_and(|process| {
            let owner = process.lock_handles();
            (0..owner.local.installed_chunks()).any(|chunk| {
                owner
                    .local
                    .chunk_threads(chunk)
                    .into_iter()
                    .flatten()
                    .any(|other| {
                        other != thread_obj
                            && process::thread_ref(arena, other).is_ok_and(|thread| {
                                thread.state == ThreadLife::Live
                                    && !scheduler::is_place_marked(thread.place)
                            })
                    })
            })
        });
    if !has_other_live {
        process::end(arena, owner, ProcessState::Finished(UserReturn::Exited(0)));
    }
}

/// The actual delivery, after the caller checked that its destinations can be
/// written in this hold. An empty port changes what the caller's faults skip.
pub(crate) fn receive(
    arena: &mut ObjectArena,
    port: PortId,
) -> Result<(FaultReport, Registers), AxiomError> {
    let mut tickets = core::mem::take(&mut arena.tickets);
    let delivery = tickets.receive(arena, port);
    arena.tickets = tickets;
    match delivery {
        Delivery::Empty => panic!("a readable port has no report"),
        Delivery::NoTicket => Err(AxiomError::OutOfMemory),
        Delivery::Deliver { thread, ticket } => {
            remember_receiver(arena, port);
            let saved = saved(arena, thread);
            let event = saved.event;
            let registers = saved.registers;
            let owner = saved.owner();
            let process = process::process_ref(arena, owner)
                .unwrap_or_else(|_| panic!("a delivered fault lost its process"));
            let thread = process::thread_ref(arena, thread_object(thread))
                .unwrap_or_else(|_| panic!("a delivered fault lost its thread"));
            let mut report = FaultReport {
                ticket: ticket.get(),
                process: process.label,
                thread: thread.label,
                address: 0,
                instruction: 0,
                detail: 0,
                event: 0,
                class: 0,
                cause: 0,
                access: 0,
                flags: if thread.is_foreign {
                    PROCESS_FOREIGN
                } else {
                    0
                },
                reserved: 0,
            };
            if saved.satisfies_request {
                report.flags |= SATISFIES_REQUEST;
            }
            match event {
                StopEvent::Fault(fault) => {
                    let fault = fault.exit_fault();
                    report.event = EVENT_FAULT;
                    report.address = fault.address.unwrap_or(0);
                    report.instruction = fault.instruction;
                    report.detail = fault.detail;
                    report.class = fault.class;
                    report.cause = fault.cause;
                    report.access = fault.access;
                    if fault.address.is_some() {
                        report.flags |= ADDRESS_VALID;
                    }
                }
                StopEvent::Syscall {
                    detail,
                    instruction,
                } => {
                    report.event = EVENT_SYSCALL;
                    report.instruction = instruction;
                    report.detail = detail;
                }
                StopEvent::Start => {
                    report.event = EVENT_START;
                }
                StopEvent::Requested { instruction } => {
                    report.event = EVENT_STOPPED;
                    report.instruction = instruction;
                }
                StopEvent::None => panic!("a delivery has no event"),
            }
            Ok((report, registers))
        }
    }
}

/// Finds a live, unmarked thread by its object identity. The scheduler's mark
/// covers the interval between ending it and reclaiming its slot.
pub(crate) fn live_thread(arena: &ObjectArena, id: ObjectId) -> Option<&Thread> {
    let thread = process::thread_ref(arena, id).ok()?;
    (thread.state == ThreadLife::Live && !scheduler::is_place_marked(thread.place))
        .then_some(thread)
}

/// Requests a report from a live foreign thread bound to `port`. The running
/// slots bound the lookup even if the arena contains many stopped threads.
pub(crate) fn request(
    arena: &mut ObjectArena,
    port: ObjectId,
    label: u64,
) -> Result<(ObjectId, Option<cpu_state::CpuIndex>), AxiomError> {
    if !is_open(arena, port) {
        return Err(AxiomError::NotFound);
    }

    let (id, place) = scheduler::find_unmarked_thread(|thread_id, _| {
        live_thread(arena, thread_id)
            .is_some_and(|thread| thread.is_foreign && thread.label == label)
    })
    .ok_or(AxiomError::NotFound)?;
    let ::fault_port::Request::Asked { stands_at_port } =
        ::fault_port::request(arena, port_id(port), thread_id(id))
    else {
        return Err(AxiomError::NotFound);
    };

    let target = if stands_at_port {
        scheduler::ReportTarget::AtPort
    } else {
        scheduler::ReportTarget::MayRun
    };
    Ok((id, scheduler::request_report(place, target)))
}

pub(crate) fn remember_receiver(arena: &mut ObjectArena, port: PortId) {
    let thread = process::thread_mut(arena, scheduler::current_thread())
        .unwrap_or_else(|_| panic!("the receiver lost its thread"));
    thread.last_receiver = Some(port);
}

/// Withdrawing `READ` marks the port immediately. The reaper owns a reference
/// until it has moved the last report away.
pub(super) fn withdraw_receiver(arena: &mut ObjectArena, id: ObjectId, rights: Rights) {
    if !rights.contains(Rights::READ) {
        return;
    }
    let Some(port) = port_mut(arena, id) else {
        return;
    };
    if !matches!(port.phase, Phase::Open) {
        return;
    }

    port.record.close();
    port.phase = Phase::Closing { next: None };
    arena
        .retain(id)
        .unwrap_or_else(|_| panic!("a fault port lost its receiver during close"));

    enqueue(arena, id);
    scheduler::work_for_kernel_thread();
}

static PENDING: Hint = Hint::new();

fn enqueue(arena: &mut ObjectArena, id: ObjectId) {
    let last = {
        let mut work = WORK.lock();
        if work.first.is_none() {
            work.first = Some(id);
            PENDING.set();
        }
        work.last.replace(id)
    };
    if let Some(last) = last {
        port_mut(arena, last)
            .unwrap_or_else(|| panic!("the reaper lost its fault port"))
            .phase = Phase::Closing { next: Some(id) };
    }
}

pub(super) fn has_work() -> bool {
    PENDING.pending()
}

/// Gives the first closed port a turn for up to one process.
pub(super) fn step(arena: &mut ObjectArena) -> Option<(Released, Option<FaultDiagnostic>)> {
    let id = WORK.lock().first?;
    let port_id = port_id(id);
    let port = port_mut(arena, id).unwrap_or_else(|| panic!("the reaper lost its fault port"));
    let Phase::Closing { next } =
        core::mem::replace(&mut port.phase, Phase::Closing { next: None })
    else {
        panic!("a port on the reaper list was not closing");
    };
    {
        let mut work = WORK.lock();
        work.first = next;
        if next.is_none() {
            work.last = None;
            PENDING.clear();
        }
    }

    match ::fault_port::reaper_step(arena, port_id) {
        Step::Move(process) => {
            let diagnostic = move_threads(arena, process, At::Port(port_id));
            enqueue(arena, id);
            Some((Released::NOTHING, diagnostic))
        }
        Step::Done => {
            let port =
                port_mut(arena, id).unwrap_or_else(|| panic!("the reaper lost its fault port"));
            port.phase = Phase::Drained;
            conditions::changed(arena, id, Conditions::CLOSED);
            Some((release_object(arena, id, (None, None)), None))
        }
        Step::EndProcess(process) => {
            process::end(
                arena,
                object(process.get()),
                ProcessState::Finished(UserReturn::FaultPortClosed),
            );
            enqueue(arena, id);
            Some((Released::NOTHING, None))
        }
    }
}
