//! Recover a native store through a same-process pager on CPU 0.

use core::arch::naked_asm;
use core::fmt;
use core::ptr::{with_exposed_provenance, with_exposed_provenance_mut};
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use user_runtime::abi::fault::{ADDRESS_VALID, EVENT_FAULT};
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    Deadline, FaultAction, OwnedHandle, fault_answer, fault_bind, fault_port_create, fault_receive,
    object_wait, thread_exit, thread_self,
};

use super::probe::{Clock, Serial, fault, memory::PAGE, record};
use super::words::{fixture, join, raw, start};
use super::{Conditions, OK, native, syscall};

const BYTES: u64 = PAGE as u64;
const TARGET: u64 = fault::TARGET as u64;

struct Pager {
    space: AddressSpace,
    port: OwnedHandle,
    map: MapRequest,
    thread: u64,
    issued: AtomicUsize,
    handled: AtomicUsize,
}

pub(super) fn run(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    clock: &Clock,
    samples: &mut [u64],
) -> fmt::Result {
    let space = AddressSpace::own().expect("own address space");
    let before = space.info().expect("baseline address space");
    let backing =
        memory::create(BYTES, Rights::READ | Rights::WRITE).expect("retained fault backing");
    let permissions = Permissions::READ_WRITE.bits();
    let mut map = MapRequest {
        object: u64::from(backing.to_raw()),
        length: BYTES,
        permissions,
        maximum: permissions,
        ..MapRequest::default()
    };
    assert_eq!(
        space.reserve(TARGET, BYTES),
        Ok(TARGET),
        "reserve fault page"
    );
    let alias = space.map(&map).expect("map backing alias");
    let alias_pointer = usize::try_from(alias).expect("alias address");
    map.address = TARGET;
    let caller = thread_self().expect("faulting thread");
    let pager = Pager {
        space,
        port: fault_port_create().expect("fault port"),
        map,
        thread: caller.info().expect("faulting thread info").label,
        issued: AtomicUsize::new(0),
        handled: AtomicUsize::new(0),
    };
    drop(caller);

    let thread = start(
        (
            entry,
            core::ptr::from_ref(&pager).expose_provenance() as u64,
        ),
        0,
        super::probe::words::STACKS.first().expect("pager stack"),
    );
    let mut sample = |index| {
        let deadline = Deadline::after(Duration::from_secs(5));
        while fixture(6, raw(&thread), 0) == 0 {
            assert!(!deadline.has_passed(), "pager did not park");
            assert_eq!(native(syscall::YIELD, [0; 6]), OK);
        }
        assert_eq!(fixture(5, TARGET, 0), 1, "fault page already mapped");
        // SAFETY: the writable alias outlives all samples. Only this thread
        // accesses its bytes, and the fault target is still a reservation.
        unsafe { with_exposed_provenance_mut::<u64>(alias_pointer).write_volatile(0) };
        let value = u64::try_from(index + 1).expect("store value");
        pager.issued.store(index + 1, Ordering::Release);
        // SAFETY: the pager has parked on the port bound to this process.
        let ticks = unsafe { fault::store(clock, value) };
        assert_eq!(pager.handled.load(Ordering::Acquire), index + 1);
        // SAFETY: the resumed store and the alias refer to the same page.
        let stored = unsafe { with_exposed_provenance::<u64>(alias_pointer).read_volatile() };
        assert_eq!(stored, value, "resumed store");
        // SAFETY: this range is only used by the completed store. The handler
        // is done with this mapping and will wait for the next fault.
        unsafe { pager.space.unmap(TARGET, BYTES, Afterward::Reserved) }
            .expect("reset fault reservation");
        ticks
    };

    output.case_start(fault::NAME)?;
    record(fault::WARM_UP, samples, &mut sample);
    sample(fault::ROUNDS - 1);
    join(thread);
    assert_eq!(fixture(5, TARGET, 0), 1, "fault page leaked");
    let faults = pager.handled.load(Ordering::Acquire) as u64;
    assert_eq!(fault_bind(None, None), Ok(()));
    assert_eq!(fault_receive(&pager.port, None), Err(AxiomError::Busy));
    pager.port.close().expect("close fault port");
    for address in [TARGET, alias] {
        // SAFETY: the pager has joined and both ranges are dead.
        unsafe { pager.space.unmap(address, BYTES, Afterward::Free) }.expect("free fault range");
    }
    assert_eq!(pager.space.info().expect("reset address space"), before);
    OwnedHandle::adopt(backing).close().expect("close backing");
    pager
        .space
        .into_owned()
        .close()
        .expect("close address space");
    fault::finish(output, samples, faults)
}

#[unsafe(naked)]
extern "C" fn entry() -> ! {
    naked_asm!("call {handler}", handler = sym handler);
}

extern "C" fn handler(address: usize) -> ! {
    // SAFETY: the client keeps the pager record alive and unmoved until join.
    let pager = unsafe { &*with_exposed_provenance::<Pager>(address) };
    let port = &pager.port;
    let receiver = port.as_handle().expect("fault receiver");
    assert_eq!(fault_receive(port, None), Err(AxiomError::Busy));
    fault_bind(None, Some(port)).expect("bind same-process fault port");
    let deadline = Deadline::after(Duration::from_secs(45));
    for turn in 1..=fault::ROUNDS {
        object_wait(receiver, Conditions::READABLE, deadline).expect("wait for page fault");
        let report = fault_receive(port, None).expect("receive page fault");
        assert_eq!(report.thread, pager.thread);
        assert_eq!(report.event, EVENT_FAULT);
        assert_eq!((report.class, report.cause, report.access), (1, 1, 2));
        assert_eq!(
            report.detail,
            (6 << 32) | 14,
            "x86 user write to absent page"
        );
        assert_eq!((report.flags, report.address), (ADDRESS_VALID, TARGET));
        assert_eq!(
            pager.issued.load(Ordering::Acquire),
            turn,
            "extra page fault"
        );
        // SAFETY: the client reserved this page for the pager and uses no references into it.
        let mapped = unsafe { pager.space.map_in_reserved(&pager.map) };
        assert_eq!(mapped, Ok(TARGET), "map fault page");
        pager.handled.store(turn, Ordering::Release);
        fault_answer(port, report.ticket, FaultAction::Resume(None)).expect("resume store");
    }
    thread_exit(0)
}
