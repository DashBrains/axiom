//! `test-udev-negative`: what the calls for devices refuse (ADR 0060).
//!
//! - **Versions:** a 1.0 program finds none of the calls, and nobody finds a
//!   call that has only its number.
//! - **Rows:** each failure of each call, and pairs of failures in which the
//!   first row of the table wins.
//! - **Limits:** the objects of the kernel and the handles of the process.
//!
//! No reset does a step during most of the checks, so that a device is
//! preparing or stopping for as long as they need.

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::{DeviceState, ROOT_RIGHTS};
use abi::wait_set::SetEntry;
use abi::{AxiomError, Handle, Rights, syscall, user, version};
use alloc::vec::Vec;

use super::{
    Disks, Hooked, Place, Root, assign, device_rights_without, info, settled_args, state, wait,
    wait_args,
};
use crate::arch::paging::PageChange;
use crate::devices::block::{self, VIRTIO_VENDOR};
use crate::devices::registry;
use crate::devices::reset::hooks::{HIDE_CONFIRMATION, HOLD};
use crate::objects;
use crate::process::usermode::CODE_BASE;
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::deadlines::deadline_in;
use crate::tests::hooks::{Fillers, is_waiting, registrations, resources, turns_until, warm_up};
use crate::tests::proxy::{DATA, Proxy, raw};

const READ: Rights = Rights::READ;
const INVALID: AxiomError = AxiomError::InvalidArgument;
const STALE: AxiomError = AxiomError::InvalidHandle;
const KIND: AxiomError = AxiomError::WrongKind;
const DENIED: AxiomError = AxiomError::AccessDenied;
const MISSING: AxiomError = AxiomError::NotFound;
const BUSY: AxiomError = AxiomError::Busy;
const UNSUPPORTED: AxiomError = AxiomError::Unsupported;
const FULL: AxiomError = AxiomError::OutOfMemory;
const REFUSED: AxiomError = AxiomError::PageUnavailable;

/// A page that nothing is mapped at.
const HOLE: u64 = user::WINDOW_START;
/// The page of an output, alone.
const RECORD: u64 = DATA + user::PAGE_SIZE;
/// A program can read this page and not write it.
const READ_ONLY: u64 = CODE_BASE;
/// Outputs outside the range, not mapped, or not writable.
const BAD_OUTPUTS: [u64; 5] = [0, HOLE, READ_ONLY, user::WINDOW_END, u64::MAX - 7];
/// A number that does not fit 32 bits, and that looks like 0 if it is cut.
const WIDE: u64 = 1 << 32;
/// Device ID of a VirtIO entropy device that only new drivers can use.
const VIRTIO_RNG_MODERN: u16 = 0x1044;

pub(in crate::tests) fn run() {
    let mut c = Checks::new("udev-negative");
    warm_up();
    let disks = Disks::find();
    let baseline = resources();

    for (name, group) in [
        (
            "calls without an effect leave nothing",
            versions as fn(&mut Checks, Disks),
        ),
        ("nor does device_info", information),
        ("nor does device_assign", assignment),
        ("nor do its limits", limits),
        ("nor does device_wait", waiting),
    ] {
        group(&mut c, disks);
        assert!(disks.modern.settles_as(DeviceState::Free), "{name}");
        assert!(disks.transitional.settles_as(DeviceState::Free), "{name}");
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

fn versions(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, handles) = Proxy::for_version(version::LEGACY, &[(root.0, ROOT_RIGHTS)]);
    let list = raw(*handles.first().expect("one handle"));
    let calls = [
        (syscall::DEVICE_INFO, [list, 0, DATA, 0, 0]),
        (
            syscall::DEVICE_ASSIGN,
            [list, disks.modern.number(), 0, 0, 0],
        ),
        (syscall::DEVICE_WAIT, [list, 0, 0, 0, 0]),
    ];
    c.check("a 1.0 program finds none of the three calls")
        .equals(
            calls.map(|(number, args)| p.call(number, args)),
            [Err(INVALID); 3],
        );
    c.check("and none has an effect")
        .equals(disks.modern.state(), DeviceState::Free);

    let (mut p, list) = root.program();
    let later = [87, 88, 90, 91, 92, 93, 94, 95, 96, 97];
    c.check("the numbers of later calls are unknown").equals(
        later.map(|number| p.call(number, [raw(list), 0, DATA, 0, 0])),
        [Err(INVALID); 10],
    );
}

/// Handles that a call refuses: a closed one, a directory, and one to `good`
/// with every right but `right`.
fn refused_handles(p: &mut Proxy, (good, without): (Handle, Rights)) -> [Handle; 3] {
    let stale = p.duplicate(good, Rights::DUPLICATE).expect("duplicate");
    p.close(stale).expect("close");
    let boot = objects::boot_handles().expect("boot handles");
    let other = crate::process::delegate_into(p.process(), boot.root, READ).expect("delegate");
    let weak = p.duplicate(good, without).expect("duplicate");
    [stale, other, weak]
}

const REFUSED_HANDLES: [Result<u64, AxiomError>; 3] = [Err(STALE), Err(KIND), Err(DENIED)];

/// `device_info` whose output page cannot be supplied. `beside` runs while the
/// call waits.
fn info_without_page(
    p: &mut Proxy,
    (source, index): (Handle, u64),
    beside: impl FnOnce(&Proxy),
) -> Result<u64, AxiomError> {
    let space = p.space();
    space.change(RECORD, PageChange::Leave);
    p.post(syscall::DEVICE_INFO, [raw(source), index, RECORD, 0, 0]);
    let slot = p.slot();
    assert!(turns_until(|| is_waiting(slot) || p.is_done()), "it waits");
    beside(p);
    space.refuse();
    let result = p.finish();
    space.change(RECORD, PageChange::Arrive);
    result
}

fn information(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    let functions = crate::devices::functions().count() as u64;
    let of_root = refused_handles(&mut p, (list, Rights::ADMIN));
    let of_device = refused_handles(&mut p, (device, device_rights_without(READ)));
    let mut call = |source: Handle, index, output| {
        p.call(syscall::DEVICE_INFO, [raw(source), index, output, 0, 0])
    };

    c.check("device_info with a stale handle, another kind, or no READ")
        .equals(of_root.map(|bad| call(bad, 0, RECORD)), REFUSED_HANDLES);
    c.check("the same for a device")
        .equals(of_device.map(|bad| call(bad, 0, RECORD)), REFUSED_HANDLES);
    c.check("each of them comes before a wide index and a bad output")
        .equals(of_root.map(|bad| call(bad, WIDE, HOLE)), REFUSED_HANDLES);
    c.check("an index that does not fit 32 bits").equals(
        [list, device].map(|source| call(source, WIDE, RECORD)),
        [Err(INVALID); 2],
    );
    c.check("an output outside the range, not mapped, or not writable")
        .equals(
            BAD_OUTPUTS.map(|at| call(list, 0, at)),
            [Err(INVALID); BAD_OUTPUTS.len()],
        );
    c.check("that comes before an index without a function")
        .equals(
            BAD_OUTPUTS.map(|at| call(list, functions, at)),
            [Err(INVALID); BAD_OUTPUTS.len()],
        );
    c.check("the last function, and none behind it").equals(
        [functions - 1, functions, u64::from(u32::MAX)].map(|index| call(list, index, RECORD)),
        [Ok(0), Err(MISSING), Err(MISSING)],
    );
    c.check("a device has one function").equals(
        [0, 1, u64::from(u32::MAX)].map(|index| call(device, index, RECORD)),
        [Ok(0), Err(MISSING), Err(MISSING)],
    );

    let set = p.call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0]);
    let set = set.expect("wait_set_create");
    let settled = Conditions::SETTLED.bits();
    let added = [(list, settled), (device, settled), (device, 0)].map(|(object, conditions)| {
        let entry = SetEntry {
            handle: raw(object),
            conditions,
            ..SetEntry::default()
        };
        p.write(DATA, &entry.encode());
        p.call(syscall::WAIT_SET_ADD, [set, DATA, 0, 0, 0])
    });
    let unsupported = Err(AxiomError::Unsupported);
    c.check("no wait set watches a device yet, or ever the root")
        .equals(added, [Err(KIND), unsupported, unsupported]);

    c.check("an output that cannot be supplied").equals(
        [list, device].map(|source| info_without_page(&mut p, (source, 0), |_| ())),
        [Err(REFUSED); 2],
    );
    c.check("an index without a function does not need it")
        .equals(
            info_without_page(&mut p, (list, functions), |_| ()),
            Err(MISSING),
        );
    let mut sibling = p.sibling();
    let copy = p.duplicate(device, READ).expect("duplicate");
    let result = info_without_page(&mut p, (copy, 0), |_| {
        let closed = sibling.call(syscall::CLOSE, [raw(copy), 0, 0, 0, 0]);
        closed.expect("close");
    });
    c.check("a handle that closes during that wait comes first")
        .equals(result, Err(STALE));
}

fn assignment(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let number = disks.modern.number();
    let held = Hooked::on(&HOLD);
    let refused = refused_handles(&mut p, (list, READ | Rights::DUPLICATE));
    let mut try_with =
        |source: Handle, number| p.call(syscall::DEVICE_ASSIGN, [raw(source), number, 0, 0, 0]);

    c.check("device_assign with a stale handle, another kind, or no ADMIN")
        .equals(refused.map(|bad| try_with(bad, number)), REFUSED_HANDLES);
    c.check("each of them comes before an unknown number")
        .equals(refused.map(|bad| try_with(bad, u64::MAX)), REFUSED_HANDLES);
    // Cut to fewer bits, all but the first are numbers of the disk.
    let unknown = [0xffff, 1 << 16 | number, 1 << 32 | number, 1 << 63 | number];
    c.check("a number without a function, or in another segment")
        .equals(
            unknown.map(|number| try_with(list, number)),
            [Err(MISSING); 4],
        );

    let own = block::info().expect("the kernel has a disk").address;
    let own = Place::find("the kernel's disk", |function| function.address == own);
    let screen = Place::find("a display", |function| function.class == 0x03);
    c.check("the kernel's disk is busy, though it could not be given out either")
        .equals(try_with(list, own.number()), Err(BUSY));
    c.check("so is the function behind the screen")
        .equals(try_with(list, screen.number()), Err(BUSY));

    let port = Place::find("a root port", |function| {
        (function.class, function.subclass) == (0x06, 0x04)
    });
    let ahci = Place::find("the AHCI controller", |function| {
        (function.class, function.subclass) == (0x01, 0x06)
    });
    // This one could be reset, so only its group speaks against it.
    let shared = Place::find("the device with several functions", |function| {
        function.multi_function
            && (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_RNG_MODERN)
    });
    // It is alone with its device number, and QEMU gives it no reset there.
    let fixed = Place::find("the entropy device on bus 0", |function| {
        (function.address.bus, function.vendor_id, function.device_id)
            == (0, VIRTIO_VENDOR, VIRTIO_RNG_MODERN)
    });
    c.check("a bridge, and one of several functions, cannot be given out")
        .equals(
            [port, ahci, shared].map(|place| try_with(list, place.number())),
            [Err(UNSUPPORTED); 3],
        );
    let sibling = Place::find("another function of that controller", |function| {
        (function.address.bus, function.address.device) == (ahci.address.bus, ahci.address.device)
            && function.address != ahci.address
    });
    registry::claim(sibling.address).expect("claim the sibling");
    let busy = try_with(list, ahci.number());
    registry::release(sibling.address).expect("release the sibling");
    c.check("a function is busy with one that shares its device number")
        .equals(busy, Err(BUSY));
    c.check("nor can a function without a reset")
        .equals(try_with(list, fixed.number()), Err(UNSUPPORTED));
    c.check("none of them has changed its state").equals(
        [own, screen, port, ahci, shared, fixed, disks.modern].map(Place::state),
        [
            DeviceState::Kernel,
            DeviceState::Kernel,
            DeviceState::Free,
            DeviceState::Free,
            DeviceState::Free,
            DeviceState::Free,
            DeviceState::Free,
        ],
    );

    let device = assign(&mut p, list, number).expect("device_assign");
    c.check("a device is no root").equals(
        assign(&mut p, device, disks.transitional.number()),
        Err(KIND),
    );
    c.check("a device that is preparing is busy").equals(
        (disks.modern.state(), assign(&mut p, list, number)),
        (DeviceState::Preparing, Err(BUSY)),
    );
    p.close(device).expect("close");
    c.check("so is one that is stopping").equals(
        (disks.modern.state(), assign(&mut p, list, number)),
        (DeviceState::Stopping, Err(BUSY)),
    );
    drop(held);
    assert!(disks.modern.settles_as(DeviceState::Free), "it ends");
    let device = assign(&mut p, list, number).expect("device_assign");
    assert_eq!(wait(&mut p, device, FOREVER), Ok(DeviceState::Ready));
    c.check("so is one that is ready").equals(
        (disks.modern.state(), assign(&mut p, list, number)),
        (DeviceState::Ready, Err(BUSY)),
    );
    c.check("the refused calls have not changed it")
        .equals(state(&mut p, device), DeviceState::Ready);
}

fn limits(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let held = Hooked::on(&HOLD);
    let number = disks.modern.number();
    let own = block::info().expect("the kernel has a disk").address;
    let own = Place::find("the kernel's disk", |function| function.address == own);
    let port = Place::find("a root port", |function| {
        (function.class, function.subclass) == (0x06, 0x04)
    });
    // No room comes after every other row.
    let numbers = [0xffff, own.number(), port.number(), number];
    let expected = [Err(MISSING), Err(BUSY), Err(UNSUPPORTED), Err(FULL)];

    let fillers = Fillers::new();
    let refused = numbers.map(|number| assign(&mut p, list, number));
    drop(fillers);
    c.check("device_assign without a free object")
        .equals(refused, expected);

    let copies: Vec<_> = core::iter::from_fn(|| p.duplicate(list, READ).ok()).collect();
    let before = objects::stats().live_objects;
    let refused = numbers.map(|number| assign(&mut p, list, number));
    c.check("without a free handle it keeps no object")
        .equals((refused, objects::stats().live_objects), (expected, before));
    c.check("the disk is still free")
        .equals(disks.modern.state(), DeviceState::Free);
    for copy in copies {
        p.close(copy).expect("close");
    }
    drop(held);
    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let stuck = assign(&mut p, list, number);
    c.check("and can be assigned with room for it")
        .equals(stuck.is_ok(), true);
    assert!(disks.modern.settles_as(DeviceState::Stuck), "it is stuck");
    let fillers = Fillers::new();
    let refused = assign(&mut p, list, number);
    drop(fillers);
    c.check("without a free object a stuck device stays stuck and with its handle")
        .equals(
            (refused, stuck.map(|device| state(&mut p, device))),
            (Err(FULL), Ok(DeviceState::Stuck)),
        );
    drop(hidden);
    let working = assign(&mut p, list, number).expect("device_assign");
    assert_eq!(wait(&mut p, working, FOREVER), Ok(DeviceState::Ready));
}

fn waiting(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    let refused = refused_handles(&mut p, (device, device_rights_without(READ)));

    c.check("device_wait with a stale handle, another kind, or no READ")
        .equals(
            refused.map(|bad| p.call(syscall::DEVICE_WAIT, wait_args(bad, FOREVER))),
            REFUSED_HANDLES,
        );
    c.check("each of them comes before the deadline").equals(
        refused.map(|bad| p.call(syscall::DEVICE_WAIT, wait_args(bad, 0))),
        REFUSED_HANDLES,
    );
    c.check("the root has no state to wait for")
        .equals(wait(&mut p, list, 0), Err(KIND));
    c.check("object_wait refuses the same handles").equals(
        refused.map(|bad| p.call(syscall::OBJECT_WAIT, settled_args(bad, FOREVER))),
        [Err(STALE), Err(KIND), Err(DENIED)],
    );
    c.check("the root does not settle").equals(
        p.call(syscall::OBJECT_WAIT, settled_args(list, 0)),
        Err(KIND),
    );
    let readable = [raw(device), Conditions::READABLE.bits().into(), 0, 0, 0];
    c.check("a device is not readable").equals(
        p.call(syscall::OBJECT_WAIT, readable),
        Err(AxiomError::Unsupported),
    );
    c.check("a device that is preparing has not settled")
        .equals(
            p.call(syscall::OBJECT_WAIT, settled_args(device, 0)),
            Err(AxiomError::TimedOut),
        );
    c.check("a device that is preparing, at the deadline")
        .equals(wait(&mut p, device, 0), Err(AxiomError::TimedOut));
    let start = clock::ticks();
    let result = wait(&mut p, device, deadline_in(5));
    c.check("and after a deadline of 5 ticks").equals(
        (result, clock::ticks() - start >= 5),
        (Err(AxiomError::TimedOut), true),
    );
    c.check("it is still preparing then")
        .equals(state(&mut p, device), DeviceState::Preparing);

    drop(held);
    assert!(disks.modern.settles_as(DeviceState::Ready), "it is ready");
    c.check("a state to report comes before the deadline")
        .equals(wait(&mut p, device, 0), Ok(DeviceState::Ready));
    c.check("the device can be read then, too").equals(
        info(&mut p, device, 0).map(|info| info.number),
        Ok(disks.modern.number()),
    );
}
