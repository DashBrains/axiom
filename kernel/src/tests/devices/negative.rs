//! `test-udev-negative`: what the calls for devices refuse (ADR 0060).
//!
//! - **Versions:** a 1.0 program finds none of the calls, and nobody finds a
//!   call that has only its number.
//! - **States:** what a device that is not ready or not running refuses.
//! - **Rows:** each failure of each call, and pairs of failures in which the
//!   first row of the table wins.
//! - **Limits:** the objects of the kernel and the handles of the process.
//! - **Registers:** what [`registers`] checks.
//! - **Interrupts:** what [`interrupt_rows`] checks.
//! - **Pins:** what [`pin_rows`] checks.
//!
//! No reset does a step during most of the checks, so that a device is
//! preparing or stopping for as long as they need.

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::{DeviceState, RIGHTS, ROOT_RIGHTS};
use abi::wait_set::SetEntry;
use abi::{AxiomError, Handle, Rights, syscall, user, version};
use alloc::vec::Vec;

use super::disk::{activity, takes_messages};
use super::{
    Disks, Hooked, IN_USE, Place, Root, assign, device_rights_without, info, settled_args, share,
    start, state, stop, wait, wait_args,
};
use super::{interrupt_rows, pin_rows, registers};
use crate::arch::paging::PageChange;
use crate::devices::block::{self, VIRTIO_VENDOR};
use crate::devices::registry;
use crate::devices::reset::hooks::{
    HIDE_CONFIRMATION, HOLD, REFUSE_BUS_MASTER, REFUSE_MESSAGES, REFUSE_START, TABLE_IN_RAM,
    TABLE_TOO_LONG,
};
use crate::memory;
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
pub(super) const HOLE: u64 = user::WINDOW_START;
/// The page of an output, alone.
pub(super) const RECORD: u64 = DATA + user::PAGE_SIZE;
/// A program can read this page and not write it.
const READ_ONLY: u64 = CODE_BASE;
/// Outputs outside the range, not mapped, or not writable.
pub(super) const BAD_OUTPUTS: [u64; 5] = [0, HOLE, READ_ONLY, user::WINDOW_END, u64::MAX - 7];
/// A number that does not fit 32 bits, and that looks like 0 if it is cut.
const WIDE: u64 = 1 << 32;
/// Device ID of a VirtIO entropy device that only new drivers can use.
const VIRTIO_RNG_MODERN: u16 = 0x1044;

pub(in crate::tests) fn run() {
    if crate::arch::testing::apic_id(crate::tests::smp_fixture::cpu(3)).is_some() {
        let mut checks = Checks::new("udev-negative");
        super::ports::scheduled(&mut checks, Disks::find().transitional);
        checks.finish();
        return;
    }
    let mut c = Checks::new("udev-negative");
    warm_up();
    drop(crate::tests::hooks::LaterSlab::fill());
    let disks = Disks::find();
    let baseline = resources();

    for (name, group) in [
        (
            "calls without an effect leave nothing",
            versions as fn(&mut Checks, Disks),
        ),
        ("nor does device_info", information),
        ("nor does device_assign", assignment),
        ("nor does the first mapping of a table", mapping),
        ("nor do its limits", limits),
        ("nor does device_wait", waiting),
        ("nor does device_start", starting),
        ("nor does interrupt_create", interrupt_rows::creating),
        ("nor do its limits", interrupt_rows::limits),
        ("nor does interrupt_wait", interrupt_rows::waiting),
        (
            "nor do calls that no interrupt has",
            interrupt_rows::other_calls,
        ),
        ("nor does device_stop", stopping),
        ("nor does device_config_read", reading),
        ("nor does device_memory", registers::refusals),
        ("nor do registers in use", registers::in_use),
        ("nor do direct ports", super::ports::run),
        ("nor do parts of the registers", registers::in_parts),
        ("nor do registers after a stop", registers::after_a_stop),
        ("nor does a stop beside a change", registers::beside_changes),
        (
            "nor does an ended driver after a stop",
            registers::ended_withdrawal,
        ),
        ("nor does a stop without memory", registers::without_memory),
        ("nor does device_pin", pin_rows::refusals),
        ("nor do its waits", pin_rows::waiting),
        ("nor do its limits", pin_rows::limits),
        ("nor do parts of objects", pin_rows::pages),
        ("nor does memory that its program gives up", pin_rows::kept),
        (
            "nor does memory that its program keeps",
            pin_rows::still_used,
        ),
    ] {
        group(&mut c, disks);
        assert!(disks.modern.settles_as(DeviceState::Free), "{name}");
        assert!(disks.transitional.settles_as(DeviceState::Free), "{name}");
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    super::serial::run(&mut c);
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
        (syscall::DEVICE_START, [list, 0, 0, 0, 0]),
        (syscall::DEVICE_STOP, [list, 0, 0, 0, 0]),
        (syscall::DEVICE_CONFIG_READ, [list, 0, 0, 4, 0]),
        (syscall::DEVICE_MEMORY, [list, 4, 0, user::PAGE_SIZE, 1]),
        (syscall::DEVICE_PORTS, [list, 0, 0, 0, 0]),
        (syscall::PORT_READ, [list, 0, 0, 0, 0]),
        (syscall::DEVICE_PIN, [list, DATA, 0, 0, 0]),
        (syscall::INTERRUPT_CREATE, [list, 0, 0, 0, 0]),
        (syscall::INTERRUPT_WAIT, [list, 0, 0, 0, 0]),
    ];
    c.check("a 1.0 program finds none of the twelve calls")
        .equals(
            calls.map(|(number, args)| p.call(number, args)),
            [Err(INVALID); 12],
        );
    c.check("and none has an effect")
        .equals(disks.modern.state(), DeviceState::Free);

    let (mut p, list) = root.program();
    let later = [107];
    c.check("the numbers of later calls are unknown").equals(
        later.map(|number| p.call(number, [raw(list), 0, DATA, 0, 0])),
        [Err(INVALID); 1],
    );
}

/// Handles that a call refuses: a closed one, a directory, and one to `good`
/// with every right but `right`.
pub(super) fn refused_handles(p: &mut Proxy, (good, without): (Handle, Rights)) -> [Handle; 3] {
    let stale = p.duplicate(good, Rights::DUPLICATE).expect("duplicate");
    p.close(stale).expect("close");
    let boot = objects::boot_handles().expect("boot handles");
    let other = crate::process::delegate_into(p.process(), boot.root, READ).expect("delegate");
    let weak = p.duplicate(good, without).expect("duplicate");
    [stale, other, weak]
}

pub(super) const REFUSED_HANDLES: [Result<u64, AxiomError>; 3] =
    [Err(STALE), Err(KIND), Err(DENIED)];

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

    let set = p.call(syscall::WAIT_SET_CREATE, [2, 0, 0, 0, 0]);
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
    c.check("a wait set watches a device, and never the root")
        .equals(
            added.map(|entry| entry.map(|_| ())),
            [Err(KIND), Ok(()), Ok(())],
        );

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
    start(&mut p, device).expect("device_start");
    c.check("one that is running is busy and goes on").equals(
        (
            assign(&mut p, list, number),
            state(&mut p, device),
            read(&mut p, device, [0, 0, 4]),
        ),
        (Err(BUSY), DeviceState::Running, Ok(0x1042_1af4)),
    );
}

/// The kernel's mapping of an MSI-X table. The second disk has had no assignment yet, so
/// its table is not mapped.
fn mapping(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let number = disks.transitional.number();
    let mapped_pages = || memory::stats().expect("memory stats").mmio_pages;
    let before = mapped_pages();

    let refused = [&TABLE_IN_RAM, &TABLE_TOO_LONG].map(|hook| {
        let _hooked = Hooked::on(hook);
        assign(&mut p, list, number)
    });
    c.check("a table in RAM is unsupported, and one without room in the window has no room")
        .equals(
            (refused, mapped_pages()),
            ([Err(UNSUPPORTED), Err(FULL)], before),
        );

    // The table shares its page with the pending bits.
    let mapped = before + 1;
    let fillers = Fillers::new();
    let refused = [(); 2].map(|()| (assign(&mut p, list, number), mapped_pages()));
    drop(fillers);
    c.check("without a free object the first assignment leaves its mapping, once")
        .equals(refused, [(Err(FULL), mapped); 2]);
    let device = assign(&mut p, list, number).expect("device_assign");
    c.check("which the next one takes").equals(
        (wait(&mut p, device, FOREVER), mapped_pages()),
        (Ok(DeviceState::Ready), mapped),
    );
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

    crate::process::refuse_handle_growth(p.process(), true);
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

/// A device in each state in which it can stay, and what a call returns then.
/// `call` gets the program and the handle.
pub(super) fn in_each_state<R>(
    disks: Disks,
    mut call: impl FnMut(&mut Proxy, Handle) -> R,
) -> [(DeviceState, R); 6] {
    let number = disks.modern.number();
    let root = Root::new();
    let (mut p, list) = root.program();
    let mut look = |p: &mut Proxy, device| (state(p, device), call(p, device));

    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, number).expect("device_assign");
    let preparing = look(&mut p, device);
    stop(&mut p, device).expect("device_stop");
    let stopping = look(&mut p, device);
    drop(held);
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ended), "the reset ends");
    let ended = look(&mut p, device);

    let device = assign(&mut p, list, number).expect("device_assign");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the reset ends");
    let ready = look(&mut p, device);
    // The call before can have started it.
    if state(&mut p, device) == DeviceState::Ready {
        start(&mut p, device).expect("device_start");
    }
    let running = look(&mut p, device);

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    stop(&mut p, device).expect("device_stop");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Stuck), "the reset fails");
    let stuck = look(&mut p, device);
    drop(hidden);

    let device = assign(&mut p, list, number).expect("device_assign");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the disk works again");
    [preparing, ready, running, stopping, ended, stuck]
}

/// The six states in the order of [`in_each_state`], with the results.
pub(super) fn table<R>(
    [preparing, ready, running, stopping, ended, stuck]: [R; 6],
) -> [(DeviceState, R); 6] {
    [
        (DeviceState::Preparing, preparing),
        (DeviceState::Ready, ready),
        (DeviceState::Running, running),
        (DeviceState::Stopping, stopping),
        (DeviceState::Ended, ended),
        (DeviceState::Stuck, stuck),
    ]
}

fn starting(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the reset ends");
    let refused = refused_handles(&mut p, (device, device_rights_without(Rights::WRITE)));

    c.check("device_start with a stale handle, another kind, or no WRITE")
        .equals(refused.map(|bad| start(&mut p, bad)), REFUSED_HANDLES);
    c.check("the root is no device")
        .equals(start(&mut p, list), Err(KIND));
    c.check("none of them has started the device")
        .equals(state(&mut p, device), DeviceState::Ready);
    let refusals = [&REFUSE_START, &REFUSE_MESSAGES, &REFUSE_BUS_MASTER].map(|hook| {
        let _refusing = Hooked::on(hook);
        let result = start(&mut p, device);
        let is_off = activity(disks.modern) == 0 && !takes_messages(disks.modern);
        (result, state(&mut p, device), is_off)
    });
    c.check("a device that refuses its addresses, its messages, or memory is not started")
        .equals(
            refusals,
            [(Err(AxiomError::Unavailable), DeviceState::Ready, true); 3],
        );
    c.check("a later start of it succeeds").equals(
        (
            start(&mut p, device),
            activity(disks.modern),
            takes_messages(disks.modern),
        ),
        (Ok(0), IN_USE.into(), true),
    );
    stop(&mut p, device).expect("device_stop");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ended), "the reset ends");
    c.check("a missing right comes before the end of the device")
        .equals(start(&mut p, refused[2]), Err(DENIED));
    drop(p);
    assert!(disks.modern.settles_as(DeviceState::Free), "it ends");

    c.check("each state but one refuses device_start").equals(
        in_each_state(disks, start),
        table([
            Err(BUSY),
            Ok(0),
            Err(AxiomError::AlreadyExists),
            Err(MISSING),
            Err(MISSING),
            Err(MISSING),
        ]),
    );
}

fn stopping(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the reset ends");
    start(&mut p, device).expect("device_start");
    let refused = refused_handles(&mut p, (device, device_rights_without(Rights::ADMIN)));

    c.check("device_stop with a stale handle, another kind, or no ADMIN")
        .equals(refused.map(|bad| stop(&mut p, bad)), REFUSED_HANDLES);
    c.check("the root cannot be stopped")
        .equals(stop(&mut p, list), Err(KIND));
    c.check("none of them has stopped the device")
        .equals(state(&mut p, device), DeviceState::Running);
    stop(&mut p, device).expect("device_stop");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ended), "the reset ends");
    c.check("a missing right comes before the end of the device")
        .equals(stop(&mut p, refused[2]), Err(DENIED));
}

/// `device_config_read` of a function, an offset, and a width.
fn read(
    p: &mut Proxy,
    device: Handle,
    [function, offset, width]: [u64; 3],
) -> Result<u64, AxiomError> {
    p.call(
        syscall::DEVICE_CONFIG_READ,
        [raw(device), function, offset, width, 0],
    )
}

fn reading(c: &mut Checks, disks: Disks) {
    /// Functions, offsets, or widths that no device has.
    const BAD_NUMBERS: [[u64; 3]; 17] = [
        [0, 0, 0],
        [0, 0, 3],
        [0, 0, 5],
        [0, 0, 8],
        [0, 0, WIDE | 4],
        [0, 0, u64::MAX],
        [0, 1, 2],
        [0, 1, 4],
        [0, 2, 4],
        [0, 255, 2],
        [0, 255, 4],
        [0, 256, 1],
        [0, 256, 4],
        [0, 0x1_0000_0000 - 4, 4],
        [0, WIDE, 4],
        [0, u64::MAX, 1],
        [WIDE, 0, 4],
    ];
    const GOOD: [u64; 3] = [0, 0, 4];
    /// Functions that the device does not have.
    const OTHERS: [[u64; 3]; 2] = [[1, 0, 4], [u32::MAX as u64, 0, 4]];

    let root = Root::new();
    let (mut p, list) = root.program();
    let (mut other, _) = root.program();
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    let copy = share(&p, (device, RIGHTS), &other);
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Ready), "the reset ends");
    let refused = refused_handles(&mut p, (device, device_rights_without(READ)));

    c.check("device_config_read with a stale handle, another kind, or no READ")
        .equals(refused.map(|bad| read(&mut p, bad, GOOD)), REFUSED_HANDLES);
    c.check("each of them comes before a bad number").equals(
        refused.map(|bad| read(&mut p, bad, [WIDE, 1, 3])),
        REFUSED_HANDLES,
    );
    c.check("a bad number comes before a device that is not running")
        .equals(
            BAD_NUMBERS.map(|numbers| read(&mut p, device, numbers)),
            [Err(INVALID); BAD_NUMBERS.len()],
        );

    start(&mut p, device).expect("device_start");
    c.check("widths, offsets, and functions that do not exist")
        .equals(
            BAD_NUMBERS.map(|numbers| read(&mut p, device, numbers)),
            [Err(INVALID); BAD_NUMBERS.len()],
        );
    c.check("the last field of each width can be read").equals(
        [[0, 255, 1], [0, 254, 2], [0, 252, 4]]
            .map(|numbers| read(&mut p, device, numbers).is_ok()),
        [true; 3],
    );
    c.check("a function that the device does not have").equals(
        OTHERS.map(|numbers| read(&mut p, device, numbers)),
        [Err(MISSING); 2],
    );
    c.check("another process gets neither a field nor the number of functions")
        .equals(
            [GOOD, OTHERS[0], OTHERS[1]].map(|numbers| read(&mut other, copy, numbers)),
            [Err(DENIED); 3],
        );
    c.check("a bad number comes before a process that is not the driver")
        .equals(read(&mut other, copy, BAD_NUMBERS[0]), Err(INVALID));
    stop(&mut p, device).expect("device_stop");
    c.check("a device that does not run comes before both")
        .equals(
            [
                read(&mut other, copy, GOOD),
                read(&mut other, copy, OTHERS[0]),
            ],
            [Err(MISSING); 2],
        );
    drop((p, other));
    assert!(disks.modern.settles_as(DeviceState::Free), "it ends");

    c.check("each state but one refuses device_config_read")
        .equals(
            in_each_state(disks, |p, device| read(p, device, GOOD)),
            table([
                Err(MISSING),
                Err(MISSING),
                Ok(0x1042_1af4),
                Err(MISSING),
                Err(MISSING),
                Err(MISSING),
            ]),
        );
}
