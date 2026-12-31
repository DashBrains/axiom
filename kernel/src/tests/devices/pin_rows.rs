//! What `udev-negative` checks about `device_pin` (ADR 0060).
//!
//! - **Rows:** each failure row, and pairs of rows in which the first one wins. None of them
//!   pins anything or writes an address.
//! - **Waits** for the page of an address, beside which a handle closes, the page is unmapped,
//!   or the device stops.
//! - **Limits:** 32 pins and 4,096 pages of a device.
//! - **Pages:** parts of objects, one object twice, pages that nobody has touched, and
//!   addresses that cross a page. The test kernel reads the frames from the page tables.
//! - **Kept:** what the program does to the memory afterward changes no pin, and the end of
//!   the pins takes no memory from the program.

use abi::channel::FOREVER;
use abi::device::{DeviceState, PIN_DEVICE_READS, PIN_DEVICE_WRITES, PinRequest, RIGHTS};
use abi::memory::Permissions;
use abi::{AxiomError, Handle, Rights, syscall, user};
use alloc::vec::Vec;

use super::negative::{
    BAD_OUTPUTS, HOLE, RECORD, REFUSED_HANDLES, in_each_state, refused_handles, table,
};
use super::pins::{
    ADDRESSES, NewOwner, PAGE, REQUEST, addresses, create, pin, pin_args, pinned_pages, request,
};
use super::{Disks, Root, assign, device_rights_without, drive, handle, share, state, stop, wait};
use crate::arch::paging::PageChange;
use crate::memory;
use crate::tests::checks::Checks;
use crate::tests::hooks::{is_waiting, turns_until};
use crate::tests::mem_client::{ALL, Client, read_write};
use crate::tests::proxy::{DATA, Proxy, raw};
use crate::tests::to_usize;

const INVALID: AxiomError = AxiomError::InvalidArgument;
const DENIED: AxiomError = AxiomError::AccessDenied;
const MISSING: AxiomError = AxiomError::NotFound;
const UNSUPPORTED: AxiomError = AxiomError::Unsupported;
const FULL: AxiomError = AxiomError::OutOfMemory;
const REFUSED: AxiomError = AxiomError::PageUnavailable;
/// The limits of a device, and of one pin.
const PINS: usize = 32;
const DEVICE_PAGES: u64 = 4096;
const PIN_PAGES: u64 = 512;
/// Pages of the object in most checks.
const PAGES: u64 = 4;
/// Records outside the range or not mapped.
const BAD_RECORDS: [u64; 4] = [0, HOLE, user::WINDOW_END, u64::MAX - 7];

/// A new object whose handle has every right, so that it can be copied.
fn create_shared(p: &mut Proxy, pages: u64) -> Handle {
    let args = [pages * PAGE, ALL.bits().into(), 0, 0, 0];
    let memory = p.call(syscall::MEMORY_CREATE, args).map(handle);
    memory.expect("memory_create")
}

/// One call with a request.
fn call(p: &mut Proxy, device: Handle, request: &PinRequest) -> Result<u64, AxiomError> {
    let args = pin_args(p, device, request);
    p.call(syscall::DEVICE_PIN, args)
}

/// `request` with every value that the record does not accept, one after another.
fn bad_values(request: PinRequest) -> Vec<PinRequest> {
    let offsets = [1, PAGE - 1, PAGE + 8].map(|offset| PinRequest { offset, ..request });
    let long = (PIN_PAGES + 1) * PAGE;
    let lengths =
        [0, 1, PAGE - 1, PAGE + 1, long, 1 << 63].map(|length| PinRequest { length, ..request });
    let past_the_end =
        [u64::MAX - (PAGE - 1), u64::MAX - (2 * PAGE - 1)].map(|offset| PinRequest {
            offset,
            length: 2 * PAGE,
            ..request
        });
    let accesses = [0, 4, 7, 1 << 31, u32::MAX].map(|access| PinRequest { access, ..request });
    let flags = [1, 1 << 31].map(|flags| PinRequest { flags, ..request });

    offsets
        .into_iter()
        .chain(lengths)
        .chain(past_the_end)
        .chain(accesses)
        .chain(flags)
        .collect()
}

pub(super) fn refusals(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let (mut other, _) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let copy = share(&p, (device, RIGHTS), &other);
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the reset ends");
    let memory = create_shared(&mut p, PAGES);
    let good = request(memory, (0, 1));
    let bad_devices = refused_handles(&mut p, (device, device_rights_without(Rights::WRITE)));

    c.check("device_pin with a stale handle, another kind, or no WRITE")
        .equals(
            bad_devices.map(|bad| call(&mut p, bad, &good)),
            REFUSED_HANDLES,
        );
    c.check("each of them comes before a bad record").equals(
        bad_devices.map(|bad| p.call(syscall::DEVICE_PIN, [raw(bad), HOLE, 0, 0, 0])),
        REFUSED_HANDLES,
    );
    c.check("a record outside the range or not mapped").equals(
        BAD_RECORDS.map(|at| p.call(syscall::DEVICE_PIN, [raw(device), at, 0, 0, 0])),
        [Err(INVALID); BAD_RECORDS.len()],
    );

    // A value that is accepted gets as far as the handle.
    let bad = bad_values(PinRequest {
        memory: u64::MAX,
        ..good
    });
    let refused: Vec<_> = bad.iter().map(|bad| call(&mut p, device, bad)).collect();
    c.check("offsets, lengths, accesses, and flags that no pin has, before a bad handle")
        .equals(refused, alloc::vec![Err(INVALID); bad.len()]);
    c.check("addresses outside the range, not mapped, or not writable, before a bad handle")
        .equals(
            BAD_OUTPUTS.map(|addresses| {
                let bad = PinRequest {
                    memory: u64::MAX,
                    addresses,
                    ..good
                };
                call(&mut p, device, &bad)
            }),
            [Err(INVALID); BAD_OUTPUTS.len()],
        );

    let mut with_rights = |access, without: Rights| {
        let rights = Rights::from_bits(ALL.bits() & !without.bits()).expect("known rights");
        let weak = p.duplicate(memory, rights).expect("duplicate");
        let result = call(
            &mut p,
            device,
            &PinRequest {
                memory: raw(weak),
                access,
                ..good
            },
        );
        p.close(weak).expect("close");
        result
    };
    let both = PIN_DEVICE_READS | PIN_DEVICE_WRITES;
    // A call with enough rights gets as far as the device, which is not running.
    c.check("the memory needs READ for a device that reads, and WRITE for one that writes")
        .equals(
            [
                with_rights(PIN_DEVICE_READS, Rights::READ),
                with_rights(PIN_DEVICE_WRITES, Rights::WRITE),
                with_rights(both, Rights::READ),
                with_rights(both, Rights::WRITE),
                with_rights(PIN_DEVICE_READS, Rights::WRITE),
                with_rights(PIN_DEVICE_WRITES, Rights::READ),
            ],
            [
                Err(DENIED),
                Err(DENIED),
                Err(DENIED),
                Err(DENIED),
                Err(MISSING),
                Err(MISSING),
            ],
        );
    let [stale, kind, _] = refused_handles(&mut p, (memory, Rights::DUPLICATE));
    c.check("a memory handle that is stale, too wide, or of another kind")
        .equals(
            [raw(stale), 1 << 32 | raw(memory), raw(kind), raw(device)]
                .map(|memory| call(&mut p, device, &PinRequest { memory, ..good })),
            [
                Err(AxiomError::InvalidHandle),
                Err(AxiomError::InvalidHandle),
                Err(AxiomError::WrongKind),
                Err(AxiomError::WrongKind),
            ],
        );

    let theirs = create(&mut other, 1);
    let outside = |memory| PinRequest {
        offset: PAGES * PAGE,
        ..request(memory, (0, 1))
    };
    c.check("a device that is not running comes before its driver and the range")
        .equals(
            [
                call(&mut p, device, &outside(memory)),
                call(&mut other, copy, &outside(theirs)),
            ],
            [Err(MISSING); 2],
        );
    super::start(&mut p, device).expect("device_start");
    c.check("another process with every right is not the driver, whatever the range")
        .equals(
            [request(theirs, (0, 1)), outside(theirs)]
                .map(|request| call(&mut other, copy, &request)),
            [Err(DENIED); 2],
        );
    let args = [raw(device), 4, 0, PAGE, Rights::READ.bits().into()];
    let registers = p.call(syscall::DEVICE_MEMORY, args).map(handle);
    let registers = registers.expect("device_memory");
    c.check("registers cannot be pinned, in or outside of their range")
        .equals(
            [request(registers, (0, 1)), outside(registers)].map(|request| {
                let access = PIN_DEVICE_READS;
                call(&mut p, device, &PinRequest { access, ..request })
            }),
            [Err(UNSUPPORTED); 2],
        );
    c.check("a range that leaves the object").equals(
        [(PAGES, 1), (0, PAGES + 1), (PAGES - 1, 2), (1 << 40, 1)]
            .map(|pages| call(&mut p, device, &request(memory, pages))),
        [Err(INVALID); 4],
    );
    c.check("none of them has pinned a page")
        .equals(pinned_pages(place), 0);

    stop(&mut p, device).expect("device_stop");
    c.check("a device that has stopped comes before registers")
        .equals(
            call(
                &mut p,
                device,
                &PinRequest {
                    access: PIN_DEVICE_READS,
                    ..request(registers, (0, 1))
                },
            ),
            Err(MISSING),
        );
    drop((p, other));
    assert!(place.settles_as(DeviceState::Free), "it ends");

    c.check("each state but one refuses device_pin").equals(
        in_each_state(disks, |p, device| {
            let memory = create(p, 1);
            let result = call(p, device, &request(memory, (0, 1)));
            p.close(memory).expect("close");
            result
        }),
        table([
            Err(MISSING),
            Err(MISSING),
            Ok(0),
            Err(MISSING),
            Err(MISSING),
            Err(MISSING),
        ]),
    );
}

/// How the wait for the page at an address ends.
#[derive(Clone, Copy)]
enum Page {
    Refused(u64),
    Arrives(u64),
    /// `beside` has unmapped it.
    Unmapped(u64),
}

/// A `device_pin` that waits for a page. `beside` runs in the meantime.
fn waiting_for(
    p: &mut Proxy,
    (device, request, page): (Handle, &PinRequest, Page),
    beside: impl FnOnce(&mut Proxy),
) -> Result<u64, AxiomError> {
    let args = pin_args(p, device, request);
    let space = p.space();
    let (Page::Refused(absent) | Page::Arrives(absent) | Page::Unmapped(absent)) = page;
    space.change(absent, PageChange::Leave);
    p.post(syscall::DEVICE_PIN, args);
    let slot = p.slot();
    assert!(turns_until(|| is_waiting(slot) || p.is_done()), "it waits");
    beside(p);

    match page {
        Page::Arrives(_) => {
            space.change(absent, PageChange::Arrive);
            space.wake();
            p.finish()
        }
        Page::Unmapped(_) => p.finish(),
        Page::Refused(_) => {
            space.refuse();
            let result = p.finish();
            space.change(absent, PageChange::Arrive);
            result
        }
    }
}

pub(super) fn waiting(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let (mut other, _) = root.program();
    let mut sibling = p.sibling();
    let device = drive(&mut p, list, place);
    let copy = share(&p, (device, RIGHTS), &other);
    let memory = create_shared(&mut p, 1);
    // The addresses go to a page of their own.
    let good = PinRequest {
        addresses: RECORD,
        ..request(memory, (0, 1))
    };
    let mut close = |handle: Handle| {
        let closed = sibling.call(syscall::CLOSE, [raw(handle), 0, 0, 0, 0]);
        closed.expect("close");
    };

    let bad = PinRequest { flags: 1, ..good };
    let refused = waiting_for(&mut p, (device, &bad, Page::Refused(REQUEST)), |_| ());
    c.check("a record that cannot be supplied comes before its values")
        .equals(refused, Err(REFUSED));
    let refused = waiting_for(&mut p, (device, &good, Page::Refused(RECORD)), |_| ());
    c.check("a page for the addresses that cannot be supplied")
        .equals((refused, pinned_pages(place)), (Err(REFUSED), 0));
    let outside = PinRequest {
        offset: PAGE,
        ..good
    };
    let refused = waiting_for(&mut p, (device, &outside, Page::Refused(RECORD)), |_| ());
    c.check("a range that leaves the object does not need it")
        .equals(refused, Err(INVALID));

    let mut before = [0; 8];
    let result = waiting_for(&mut p, (device, &good, Page::Arrives(RECORD)), |_| {
        assert_eq!(pinned_pages(place), 0, "a call that waits has no effect");
    });
    p.read(RECORD, &mut before);
    c.check("a call that has waited pins the page once").equals(
        (
            result,
            pinned_pages(place),
            Some(u64::from_le_bytes(before)),
        ),
        (Ok(0), 1, frame(&mut p, memory)),
    );

    let weak = p.duplicate(memory, Rights::READ | Rights::WRITE);
    let weak = weak.expect("duplicate");
    let request = PinRequest {
        memory: raw(weak),
        ..good
    };
    let result = waiting_for(&mut p, (device, &request, Page::Arrives(RECORD)), |_| {
        close(weak);
    });
    c.check("a memory handle that closes in the wait").equals(
        (result, pinned_pages(place)),
        (Err(AxiomError::InvalidHandle), 1),
    );
    // The device goes on, because other handles to it are left.
    let second = p.duplicate(device, RIGHTS).expect("duplicate");
    let result = waiting_for(&mut p, (second, &good, Page::Arrives(RECORD)), |_| {
        close(second);
    });
    c.check("a device handle that closes in the wait").equals(
        (result, pinned_pages(place), state(&mut p, device)),
        (Err(AxiomError::InvalidHandle), 1, DeviceState::Running),
    );
    let result = waiting_for(&mut p, (device, &good, Page::Unmapped(RECORD)), |p| {
        p.space().unmap(RECORD);
    });
    p.space().map(RECORD, b"");
    c.check("addresses that are unmapped in the wait")
        .equals((result, pinned_pages(place)), (Err(INVALID), 1));
    let result = waiting_for(&mut p, (device, &good, Page::Arrives(RECORD)), |_| {
        stop(&mut other, copy).expect("device_stop");
    });
    c.check("a device that stops in the wait")
        .equals(result, Err(MISSING));
}

/// The frame of an object of one page, as the page tables say.
fn frame(p: &mut Proxy, memory: Handle) -> Option<u64> {
    frames(p, memory, 1).first().copied()
}

/// The frames of an object. The program maps it for this alone.
fn frames(p: &mut Proxy, memory: Handle, pages: u64) -> Vec<u64> {
    let space = p.call(syscall::ADDRESS_SPACE_SELF, [0; 5]).map(handle);
    let space = space.expect("address space handle");
    p.write(REQUEST, &read_write(memory, pages * PAGE).encode());
    let args = [raw(space), REQUEST, 0, 0, 0];
    let start = p.call(syscall::ADDRESS_SPACE_MAP, args).expect("map");
    let root = p.space().root;
    let found = (0..pages)
        .map(|page| memory::user_frame(root, start + page * PAGE).expect("a page"))
        .collect();
    let args = [raw(space), start, pages * PAGE, 0, 0];
    p.call(syscall::ADDRESS_SPACE_UNMAP, args).expect("unmap");
    p.close(space).expect("close");
    found
}

pub(super) fn limits(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    let small = create(&mut p, 1);
    let pinned = (0..PINS)
        .filter(|_| pin(&mut p, device, (small, 0, 1)).is_ok())
        .count();
    c.check("a device has 32 pins, and a page counts in each of them")
        .equals((pinned, pinned_pages(place)), (PINS, PINS as u64));

    p.write(ADDRESSES, &[0x55; 8]);
    let refused = call(&mut p, device, &request(small, (0, 1)));
    c.check("one more has no room and writes no address")
        .equals(
            (refused, addresses(&p, 1), pinned_pages(place)),
            (Err(FULL), alloc::vec![0x5555_5555_5555_5555], PINS as u64),
        );
    c.check("a range that leaves the object comes before that")
        .equals(call(&mut p, device, &request(small, (1, 1))), Err(INVALID));
    let absent = PinRequest {
        addresses: RECORD,
        ..request(small, (0, 1))
    };
    let refused = waiting_for(&mut p, (device, &absent, Page::Refused(RECORD)), |_| ());
    c.check("and that before a page that cannot be supplied")
        .equals(refused, Err(FULL));
    p.close(device).expect("close");
    assert!(place.settles_as(DeviceState::Free), "it ends");

    let device = drive(&mut p, list, place);
    let large = create(&mut p, PIN_PAGES);
    let all = frames(&mut p, large, PIN_PAGES);
    let mut right = 0;
    for _ in 1..DEVICE_PAGES / PIN_PAGES {
        let found = pin(&mut p, device, (large, 0, PIN_PAGES));
        right += usize::from(found.as_ref() == Ok(&all));
    }
    let rest = [PIN_PAGES - 1, 2, 1, 1]
        .map(|pages| pin(&mut p, device, (large, 0, pages)).map(|found| found.len()));
    c.check("a pin of 512 pages gets the address of each one")
        .equals(right, to_usize(DEVICE_PAGES / PIN_PAGES - 1));
    c.check("a device has 4,096 pages, and a pin that goes over that has no room")
        .equals(
            (rest, pinned_pages(place)),
            (
                [Ok(to_usize(PIN_PAGES - 1)), Err(FULL), Ok(1), Err(FULL)],
                DEVICE_PAGES,
            ),
        );
}

pub(super) fn pages(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);

    // Nobody has touched the object, and nothing has shown it.
    let memory = create(&mut p, PAGES);
    let whole = pin(&mut p, device, (memory, 0, PAGES)).expect("device_pin");
    let real = frames(&mut p, memory, PAGES);
    c.check("pages that nobody has touched have their addresses")
        .equals(&whole, &real);
    let part = pin(&mut p, device, (memory, 1, 2)).expect("device_pin");
    c.check("a part of the same object gets those of its pages, and counts again")
        .equals(
            (part.as_slice(), pinned_pages(place)),
            (real.get(1..3).expect("two pages"), 6),
        );

    // The four addresses begin 12 bytes before the end of a page.
    let across = DATA + PAGE - 12;
    let request = PinRequest {
        addresses: across,
        ..request(memory, (0, PAGES))
    };
    let result = call(&mut p, device, &request);
    let mut bytes = [0; 32];
    p.read(across, &mut bytes);
    let (words, _) = bytes.as_chunks();
    let found: Vec<_> = words.iter().map(|&word| u64::from_le_bytes(word)).collect();
    c.check("addresses that cross a page and are not aligned")
        .equals((result, found), (Ok(0), real));

    let info = super::info(&mut p, device, 0).map(|info| info.pinned);
    let listed = super::info(&mut p, list, place.index).map(|info| info.pinned);
    c.check("the device and the list of the root show the bytes")
        .equals([info, listed], [Ok(10 * PAGE); 2]);
}

pub(super) fn kept(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, handles) = Client::new(&[(root.0, abi::device::ROOT_RIGHTS)]);
    let list = *handles.first().expect("one handle");
    let device = drive(&mut p.proxy, list, place);
    let memory = p.create(2 * PAGE, ALL).expect("memory_create");
    let at = p.map(read_write(memory, 2 * PAGE)).expect("map it");
    let info = p.info(memory);
    let frames = pin(&mut p.proxy, device, (memory, 0, 2)).expect("device_pin");
    c.check("the record of the object has not changed")
        .equals(p.info(memory), info);

    let is_kept = || (pinned_pages(place), NewOwner::of(&frames).taken()) == (2, 0);
    p.protect((at, 2 * PAGE), Permissions::NONE)
        .expect("protect");
    let protected = is_kept();
    p.unmap(at, PAGE).expect("unmap");
    let in_part = is_kept();
    p.proxy.close(memory).expect("close");
    p.unmap(at + PAGE, PAGE).expect("unmap");
    c.check("a protect, an unmap, and the close of the object change no pin")
        .equals([protected, in_part, is_kept()], [true; 3]);

    stop(&mut p.proxy, device).expect("device_stop");
    let end = wait(&mut p.proxy, device, FOREVER);
    let pinned = super::info(&mut p.proxy, device, 0).map(|info| info.pinned);
    c.check("the end of the device frees the memory").equals(
        (end, pinned, NewOwner::of(&frames).taken()),
        (Ok(DeviceState::Ended), Ok(0), 2),
    );
}

pub(super) fn still_used(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, handles) = Client::new(&[(root.0, abi::device::ROOT_RIGHTS)]);
    let list = *handles.first().expect("one handle");
    let device = drive(&mut p.proxy, list, place);
    let memory = p.create(2 * PAGE, ALL).expect("memory_create");
    let info = p.info(memory);
    let pinned = pin(&mut p.proxy, device, (memory, 0, 2)).expect("device_pin");
    pin(&mut p.proxy, device, (memory, 0, 2)).expect("device_pin");

    stop(&mut p.proxy, device).expect("device_stop");
    let end = wait(&mut p.proxy, device, FOREVER);
    let after = p.info(memory);
    let taken = NewOwner::of(&pinned).taken();
    c.check("memory with two pins stays with its program after the end of the device")
        .equals((end, after, taken), (Ok(DeviceState::Ended), info, 0));
    c.check("in the same pages")
        .equals(&frames(&mut p.proxy, memory, 2), &pinned);
    p.proxy.close(memory).expect("close");
    c.check("which are free after the close of its handle")
        .equals(NewOwner::of(&pinned).taken(), 2);
}
