//! What `udev-negative` checks about interrupts (ADR 0060).
//!
//! - **`interrupt_create`:** each failure row, and pairs of rows.
//! - **Limits:** 8 interrupts of a device, the vectors, the objects, and the handles.
//! - **`interrupt_wait`:** the same, and what a failure leaves of the acknowledgment.
//! - **Other calls** with a handle to an interrupt.
//!
//! The messages come from the CPU itself, because the disk has nothing to do here.

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::{DeviceState, MAX_INTERRUPTS, RIGHTS};
use abi::wait_set::SetEntry;
use abi::{AxiomError, Handle, Rights, syscall};
use alloc::vec::Vec;

use super::negative::{REFUSED_HANDLES, in_each_state, refused_handles, table};
use super::{
    Disks, Hooked, Place, Root, assign, device_rights_without, handle, share, start, stop, wait,
};
use crate::arch::{self, InterruptSource};
use crate::devices::registry;
use crate::devices::reset::hooks::{HOLD, REFUSE_ENTRY};
use crate::objects;
use crate::scheduler::{Block, clock};
use crate::tests::checks::Checks;
use crate::tests::deadlines::deadline_in;
use crate::tests::hooks::{Fillers, settles, waits_in};
use crate::tests::proxy::{DATA, Proxy, raw};

const INVALID: AxiomError = AxiomError::InvalidArgument;
const DENIED: AxiomError = AxiomError::AccessDenied;
const MISSING: AxiomError = AxiomError::NotFound;
const EXISTS: AxiomError = AxiomError::AlreadyExists;
const FULL: AxiomError = AxiomError::OutOfMemory;
const LATE: AxiomError = AxiomError::TimedOut;
const WIDE: u64 = 1 << 32;
/// Entries in the table of the modern disk (`tools/test-serial.sh`).
const ENTRIES: u64 = 12;
/// An index of the second function, whose lower half is an entry of the first one.
const OTHER_FUNCTION: u64 = 1 << 16;

fn create(p: &mut Proxy, device: Handle, index: u64) -> Result<Handle, AxiomError> {
    p.call(syscall::INTERRUPT_CREATE, [raw(device), index, 0, 0, 0])
        .map(handle)
}

/// The same without the handle, which has no fixed value.
fn try_create(p: &mut Proxy, device: Handle, index: u64) -> Result<&'static str, AxiomError> {
    create(p, device, index).map(|_| "a handle")
}

fn wait_for(
    p: &mut Proxy,
    interrupt: Handle,
    (seen, deadline): (u64, u64),
) -> Result<u64, AxiomError> {
    let args = [raw(interrupt), seen, deadline, 0, 0];
    p.call(syscall::INTERRUPT_WAIT, args)
}

/// A program with the modern disk, which is ready, and its handles to the root and to it.
fn with_disk(root: &Root, place: Place) -> (Proxy, Handle, Handle) {
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the reset ends");
    (p, list, device)
}

/// The source of an entry, and whether the disk has it masked.
fn entry(place: Place, index: u16) -> Option<(InterruptSource, bool)> {
    registry::interrupt_entry(place.address, index)
}

/// The source behind the vector that the kernel would take next.
fn next_source() -> InterruptSource {
    let vector = arch::message_interrupt().expect("a free vector");
    let source = vector.source();
    vector.undo();
    source
}

/// Sends messages to the CPU until the source has counted `count`.
fn send_until(source: InterruptSource, count: u64) {
    while source.deliveries() < count {
        let next = source.deliveries() + 1;
        arch::testing::send_message(source);
        assert!(settles(|| source.deliveries() >= next), "a message comes");
    }
}

pub(super) fn creating(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list, device) = with_disk(&root, place);
    let (mut other, _) = root.program();
    let copy = share(&p, (device, RIGHTS), &other);
    let without = device_rights_without(Rights::WRITE);
    let refused = refused_handles(&mut p, (device, without));

    c.check("interrupt_create with a stale handle, another kind, or no WRITE")
        .equals(
            refused.map(|bad| create(&mut p, bad, 0).map(raw)),
            REFUSED_HANDLES,
        );
    c.check("each of them comes before a wide index").equals(
        refused.map(|bad| create(&mut p, bad, WIDE).map(raw)),
        REFUSED_HANDLES,
    );
    c.check("the root has no interrupts")
        .equals(try_create(&mut p, list, 0), Err(AxiomError::WrongKind));
    c.check("a wide index comes before a device that is not running")
        .equals(
            [WIDE, u64::MAX, 0, ENTRIES].map(|index| try_create(&mut p, device, index)),
            [Err(INVALID), Err(INVALID), Err(MISSING), Err(MISSING)],
        );

    start(&mut p, device).expect("device_start");
    c.check("an index that does not fit 32 bits").equals(
        [WIDE, u64::MAX].map(|index| try_create(&mut p, device, index)),
        [Err(INVALID); 2],
    );
    let unknown = [
        ENTRIES,
        2047,
        2048,
        0xffff,
        OTHER_FUNCTION,
        WIDE - OTHER_FUNCTION,
        WIDE - 1,
    ];
    c.check("an entry that the table does not have, and one of another function")
        .equals(
            unknown.map(|index| try_create(&mut p, device, index)),
            [Err(MISSING); 7],
        );
    c.check("another process with every right is not the driver, whatever the index")
        .equals(
            [0, ENTRIES, WIDE].map(|index| try_create(&mut other, copy, index)),
            [Err(DENIED), Err(DENIED), Err(INVALID)],
        );

    let vectors = arch::bound_vectors();
    let before = objects::stats().live_objects;
    let next = next_source();
    let refusing = Hooked::on(&REFUSE_ENTRY);
    let result = try_create(&mut p, device, 3);
    drop(refusing);
    c.check("a device that does not keep the message has no interrupt")
        .equals(
            (
                result,
                arch::bound_vectors(),
                objects::stats().live_objects,
                entry(place, 3),
            ),
            (Err(AxiomError::Unavailable), vectors, before, None),
        );
    c.check("and its vector counts as never used, so it is the next one again")
        .equals(next_source(), next);
    let last = create(&mut p, device, ENTRIES - 1).expect("the last entry");
    c.check("the last entry can be had, once").equals(
        (
            try_create(&mut p, device, ENTRIES - 1),
            entry(place, 11).map(|(_, is_masked)| is_masked),
        ),
        (Err(EXISTS), Some(false)),
    );
    c.check("another process comes before an entry with an interrupt")
        .equals(try_create(&mut other, copy, ENTRIES - 1), Err(DENIED));

    let (source, _) = entry(place, 11).expect("its source");
    p.close(last).expect("close");
    let refusing = Hooked::on(&REFUSE_ENTRY);
    let result = try_create(&mut p, device, ENTRIES - 1);
    drop(refusing);
    c.check("an entry that had one keeps its vector and its mask when it is refused")
        .equals(
            (result, entry(place, 11)),
            (Err(AxiomError::Unavailable), Some((source, true))),
        );
    c.check("and can be opened after that").equals(
        (try_create(&mut p, device, ENTRIES - 1), entry(place, 11)),
        (Ok("a handle"), Some((source, false))),
    );

    stop(&mut p, device).expect("device_stop");
    c.check("a device that does not run comes before another process")
        .equals(
            [0, ENTRIES, WIDE].map(|index| try_create(&mut other, copy, index)),
            [Err(MISSING), Err(MISSING), Err(INVALID)],
        );
    drop((p, other));
    assert!(place.settles_as(DeviceState::Free), "it ends");

    c.check("each state but one refuses interrupt_create")
        .equals(
            in_each_state(disks, |p, device| try_create(p, device, 0)),
            table([
                Err(MISSING),
                Err(MISSING),
                Ok("a handle"),
                Err(MISSING),
                Err(MISSING),
                Err(MISSING),
            ]),
        );
}

pub(super) fn limits(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list, device) = with_disk(&root, place);
    start(&mut p, device).expect("device_start");
    let first = create(&mut p, device, 0).expect("interrupt_create");
    let vectors = arch::bound_vectors();
    // No room comes after every other row.
    let requests = [ENTRIES, 0, 5];
    let expected = [Err(MISSING), Err(EXISTS), Err(FULL)];

    let fillers = Fillers::new();
    let no_object = requests.map(|index| try_create(&mut p, device, index));
    drop(fillers);
    let before = objects::stats().live_objects;
    crate::process::refuse_handle_growth(p.process(), true);
    let copies: Vec<_> = core::iter::from_fn(|| p.duplicate(list, Rights::READ).ok()).collect();
    let no_handle = requests.map(|index| try_create(&mut p, device, index));
    c.check("without room for the object or its handle, after every other row")
        .equals((no_object, no_handle), (expected, expected));
    c.check("which leaves no object and no vector").equals(
        (
            objects::stats().live_objects,
            arch::bound_vectors(),
            entry(place, 5),
        ),
        (before, vectors, None),
    );
    for copy in copies {
        p.close(copy).expect("close");
    }

    let taken: Vec<_> = core::iter::from_fn(|| arch::message_interrupt().ok()).collect();
    let no_vector = requests.map(|index| try_create(&mut p, device, index));
    for vector in taken {
        vector.undo();
    }
    c.check("without a free vector").equals(no_vector, expected);

    let more = (1..MAX_INTERRUPTS as u64).map(|index| create(&mut p, device, index));
    let more: Vec<_> = more.collect::<Result<_, _>>().expect("8 interrupts");
    c.check("a device has 8 interrupts").equals(
        [8, 0, ENTRIES].map(|index| try_create(&mut p, device, index)),
        [Err(FULL), Err(EXISTS), Err(MISSING)],
    );
    let all = arch::bound_vectors();
    p.close(first).expect("close");
    c.check("an entry that was closed keeps its place among them")
        .equals(
            (
                try_create(&mut p, device, 8),
                try_create(&mut p, device, 0),
                arch::bound_vectors(),
            ),
            (Err(FULL), Ok("a handle"), all),
        );
    let sources: Vec<_> = (0..8).filter_map(|index| entry(place, index)).collect();
    let is_shared = sources
        .iter()
        .enumerate()
        .any(|(at, source)| sources.iter().skip(at + 1).any(|other| other == source));
    c.check("each of them has its own vector, and none is masked")
        .equals(
            (
                more.len(),
                sources.len(),
                is_shared,
                sources.iter().any(|&(_, is_masked)| is_masked),
            ),
            (7, 8, false, false),
        );
}

/// The interrupt of entry 2 of the running disk.
fn with_interrupt(root: &Root, place: Place) -> (Proxy, Handle, Handle, InterruptSource) {
    let (mut p, _, device) = with_disk(root, place);
    start(&mut p, device).expect("device_start");
    let interrupt = create(&mut p, device, 2).expect("interrupt_create");
    let (source, _) = entry(place, 2).expect("its source");
    (p, device, interrupt, source)
}

pub(super) fn waiting(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, device, interrupt, source) = with_interrupt(&root, place);
    let mut sibling = p.sibling();
    let stale = create(&mut p, device, 4).expect("interrupt_create");
    p.close(stale).expect("close");
    let refused = [stale, device];

    c.check("interrupt_wait with a stale handle, or another kind")
        .equals(
            refused.map(|bad| wait_for(&mut p, bad, (0, FOREVER))),
            [Err(AxiomError::InvalidHandle), Err(AxiomError::WrongKind)],
        );
    c.check("each of them comes before a count that is too high")
        .equals(
            refused.map(|bad| wait_for(&mut p, bad, (1, 0))),
            [Err(AxiomError::InvalidHandle), Err(AxiomError::WrongKind)],
        );
    c.check("a count that is too high comes before the deadline")
        .equals(
            [1, WIDE, u64::MAX].map(|seen| wait_for(&mut p, interrupt, (seen, 0))),
            [Err(INVALID); 3],
        );
    let before = clock::ticks();
    let result = wait_for(&mut p, interrupt, (0, deadline_in(5)));
    c.check("a deadline of 5 ticks")
        .equals((result, clock::ticks() - before >= 5), (Err(LATE), true));

    let args = [raw(interrupt), 0, FOREVER, 0, 0];
    sibling.post(syscall::INTERRUPT_WAIT, args);
    let is_wait = |block| matches!(block, Block::Interrupt { .. });
    assert!(waits_in(sibling.slot, is_wait), "the sibling waits");
    c.check("a count that is too high comes before a thread that waits")
        .equals(
            [1, 0].map(|seen| wait_for(&mut p, interrupt, (seen, 0))),
            [Err(INVALID), Err(AxiomError::Busy)],
        );
    send_until(source, 1);
    assert!(settles(|| sibling.is_done()), "it wakes");
    c.check("which gets the message")
        .equals(sibling.finish(), Ok(1));

    send_until(source, 2);
    let is_masked = || entry(place, 2).map(|(_, is_masked)| is_masked);
    let was_masked = is_masked();
    let result = wait_for(&mut p, interrupt, (3, 0));
    c.check("a refused wait acknowledges nothing").equals(
        (was_masked, result, is_masked()),
        (Some(true), Err(INVALID), Some(true)),
    );
    c.check("one that times out has acknowledged").equals(
        (wait_for(&mut p, interrupt, (2, 0)), is_masked()),
        (Err(LATE), Some(false)),
    );

    let held = Hooked::on(&HOLD);
    stop(&mut p, device).expect("device_stop");
    c.check("a device that does not run comes before the count and the deadline")
        .equals(
            [(0, FOREVER), (2, 0), (u64::MAX, 0)].map(|times| wait_for(&mut p, interrupt, times)),
            [Err(MISSING); 3],
        );
    drop(held);
    assert!(place.settles_as(DeviceState::Free), "it ends");
    c.check("and so it stays after the end")
        .equals(wait_for(&mut p, interrupt, (0, 0)), Err(MISSING));
}

/// An interrupt stays with its driver, and only a wait set takes it beside its own call.
pub(super) fn other_calls(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, device, interrupt, _) = with_interrupt(&root, disks.modern);
    let (near, _) = p.channel().expect("channel");
    c.check("no copy of an interrupt, and none in a message")
        .equals(
            (
                p.duplicate(interrupt, Rights::READ).map(raw),
                p.send(near, b"", &[(interrupt, Rights::READ)]).map(|_| ()),
            ),
            (Err(DENIED), Err(DENIED)),
        );
    let readable = Conditions::READABLE.bits();
    let args = [raw(interrupt), readable.into(), 0, 0, 0];
    c.check("object_wait has no condition of it").equals(
        p.call(syscall::OBJECT_WAIT, args),
        Err(AxiomError::WrongKind),
    );
    let set = p.call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0]);
    let set = set.expect("wait_set_create");
    let watched = SetEntry {
        handle: raw(interrupt),
        conditions: readable,
        ..SetEntry::default()
    };
    p.write(DATA, &watched.encode());
    c.check("a wait set takes one entry for it").equals(
        [(); 2].map(|()| {
            p.call(syscall::WAIT_SET_ADD, [set, DATA, 0, 0, 0])
                .map(|_| "an entry")
        }),
        [Ok("an entry"), Err(AxiomError::Busy)],
    );
    c.check("the calls for a device do not take it").equals(
        [
            stop(&mut p, interrupt),
            start(&mut p, interrupt),
            create(&mut p, interrupt, 0).map(raw),
        ],
        [Err(AxiomError::WrongKind); 3],
    );
    p.close(device).expect("close");
    c.check("the interrupt does not keep the device")
        .equals(disks.modern.settles_as(DeviceState::Free), true);
    c.check("and has nothing left to wait for")
        .equals(wait_for(&mut p, interrupt, (0, FOREVER)), Err(MISSING));
}
