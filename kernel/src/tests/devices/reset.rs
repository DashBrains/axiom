//! `test-udev-reset`: a program gets a device, the kernel resets it, and it
//! ends in every way that a device without a driver can end (ADR 0060).
//!
//! - **List:** the records of the root and of a device.
//! - **Assignment:** the function belongs to the device object all the time, and
//!   the disk works after the reset and has forgotten what it was told before.
//! - **Stuck:** a hidden confirmation takes the device out of use, with or
//!   without a handle, and another assignment gives a working one.
//! - **The last handle** in each state: from `close`, in a dropped message, and
//!   with the end of the process.
//! - **Waits:** deadlines, two waiters, a closed handle, the end of the process,
//!   and a device that is ready before the thread parks.
//! - **Turns:** a slow device holds up no program, and an idle CPU sleeps beside
//!   it.
//!
//! A device stays preparing for as long as a check needs, because no reset does
//! a step meanwhile, or because its transactions never end.

use core::sync::atomic::Ordering;

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::{
    BAR_COUNT, BAR_IO, BAR_MEMORY, BAR_PREFETCHABLE, BarInfo, DeviceInfo, DeviceState,
    FLAG_COHERENT, RIGHTS,
};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};

use super::{Disks, Hooked, Place, Root, assign, info, settled_args, state, wait, wait_args};
use crate::devices::block::{self, SpareDisk};
use crate::devices::registry::{self, OwnerError};
use crate::devices::reset::hooks::{HIDE_CONFIRMATION, HOLD, KEEP_PENDING, STARTS, STEPS};
use crate::objects::{self, reaper};
use crate::process;
use crate::scheduler::{self, Block, clock};
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, TimedCall, deadline_in};
use crate::tests::hooks::{
    arm, exit_beside, registrations, resources, settles, turns_until, waits_in, warm_up,
};
use crate::tests::low_byte;
use crate::tests::proxy::{Proxy, Sibling, raw};

const READ: Rights = Rights::READ;
const SECTOR: u64 = 5;
/// The registers that a reset clears and the kernel puts back, from the first
/// BAR to the last one.
const BARS: [u8; 6] = [0x10, 0x14, 0x18, 0x1c, 0x20, 0x24];
const COMMAND: u8 = 0x04;
/// The silence after the start of a reset, in ticks.
const SILENCE: u64 = 12;
/// Processes that start and end beside a slow device.
const PROCESSES: usize = 20;

pub(in crate::tests) fn run() {
    let mut c = Checks::new("udev-reset");
    warm_up();
    let disks = Disks::find();
    let mut spare = SpareDisk::bind(disks.modern.address).expect("bind the disk");
    spare.write(SECTOR, &pattern()).expect("write a sector");
    registry::release(disks.modern.address).expect("release the disk");
    let baseline = resources();

    list(&mut c, disks);
    settled(&mut c, disks, &baseline, "the list leaves nothing");
    first_use(&mut c, disks, &mut spare);
    settled(&mut c, disks, &baseline, "a used device leaves nothing");
    stuck(&mut c, disks, &mut spare);
    settled(&mut c, disks, &baseline, "nor does one that was stuck");
    last_handle(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do last handles");
    dropped_with(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do messages and processes");
    waits(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do waits");
    ended_waits(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do waits that end early");
    turns(&mut c, disks);
    settled(
        &mut c,
        disks,
        &baseline,
        "nor do 20 processes beside a device",
    );

    let mut sector = [0; virtio_blk::SECTOR_SIZE];
    c.check("the kernel's own disk worked all the time")
        .equals(block::read(0, &mut sector), Ok(()));
    c.finish();
}

#[expect(
    clippy::too_many_arguments,
    reason = "the check, its name, and what it compares"
)]
fn settled(c: &mut Checks, disks: Disks, baseline: &(crate::tests::Counts, usize), name: &str) {
    assert!(
        settles(|| disks.states() == [DeviceState::Free; 2]),
        "{name}: both disks end"
    );
    c.check(name)
        .equals((&resources(), registrations()), (baseline, 0));
}

fn pattern() -> [u8; virtio_blk::SECTOR_SIZE] {
    core::array::from_fn(|index| low_byte(index).wrapping_mul(7) ^ 0x5a)
}

fn contents(disk: &mut SpareDisk) -> Option<[u8; virtio_blk::SECTOR_SIZE]> {
    let mut buffer = [0; virtio_blk::SECTOR_SIZE];
    disk.read(SECTOR, &mut buffer).ok()?;
    Some(buffer)
}

fn bars(place: Place) -> [u32; BARS.len()] {
    BARS.map(|offset| registry::read_config(place.address, offset).expect("a known function"))
}

/// The command bits that let a device answer to addresses and use memory.
fn activity(place: Place) -> u32 {
    let active = pci::COMMAND_IO | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER;
    registry::read_config(place.address, COMMAND).expect("a known function") & u32::from(active)
}

/// How many device objects exist.
fn device_objects() -> usize {
    objects::stats().live(ObjectKind::Device)
}

fn list(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let bar = |length, flags| BarInfo {
        length,
        flags,
        reserved: 0,
    };
    let none = BarInfo::default();

    let modern = DeviceInfo {
        number: disks.modern.number(),
        vendor: 0x1af4,
        device: 0x1042,
        class: 0x0100_0001,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
        functions: 1,
        state: DeviceState::Free as u32,
        flags: FLAG_COHERENT,
        pinned: 0,
        reserved: 0,
        bars: [
            none,
            bar(0x1000, BAR_MEMORY),
            none,
            none,
            bar(0x4000, BAR_MEMORY | BAR_PREFETCHABLE),
            none,
        ],
    };
    c.check("the list has the whole record of the modern disk")
        .equals(info(&mut p, list, disks.modern.index), Ok(modern));
    let other = info(&mut p, list, disks.transitional.index).expect("device_info");
    c.check("the other disk has an I/O BAR")
        .equals((other.device, other.bars[0]), (0x1001, bar(128, BAR_IO)));

    let mut same = 0;
    for (index, function) in (0..).zip(crate::devices::functions()) {
        let record = info(&mut p, list, index).expect("device_info");
        let address = function.address;
        let number = Place { address, index }.number();
        same += usize::from(
            (record.number, record.vendor, record.device)
                == (number, function.vendor_id, function.device_id),
        );
    }
    c.check("the list has every function in the order of the scan")
        .equals(same, crate::devices::functions().count());
    let ahci = Place::find("the AHCI controller", |function| {
        (function.class, function.subclass) == (0x01, 0x06)
    });
    let port = Place::find("a root port", |function| {
        (function.class, function.subclass) == (0x06, 0x04)
    });
    let functions = info(&mut p, list, ahci.index).map(|record| record.functions);
    c.check("the AHCI controller belongs to a group of three")
        .equals(functions, Ok(3));
    let bridge = info(&mut p, list, port.index).expect("device_info");
    c.check("a bridge has no subsystem and at most two BARs")
        .equals(
            (bridge.subsystem_vendor, bridge.subsystem, &bridge.bars[2..]),
            (0, 0, [none; BAR_COUNT - 2].as_slice()),
        );

    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, modern.number).expect("device_assign");
    let preparing = DeviceInfo {
        state: DeviceState::Preparing as u32,
        ..modern
    };
    c.check("the device has the same record, and both have its new state")
        .equals(
            [(device, 0), (list, disks.modern.index)]
                .map(|(source, index)| info(&mut p, source, index)),
            [Ok(preparing); 2],
        );
    let at = crate::tests::proxy::DATA;
    p.call(syscall::HANDLE_INFO, [raw(device), at, 0, 0, 0])
        .expect("handle_info");
    let mut record = [0; 8];
    p.read(at, &mut record);
    let [kind, .., rights_low, rights_high, _, _] = record;
    c.check("its handle is a device with every right").equals(
        (kind, u16::from_le_bytes([rights_low, rights_high])),
        (31, RIGHTS.bits()),
    );
    drop(held);
}

fn first_use(c: &mut Checks, disks: Disks, spare: &mut SpareDisk) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let addresses = bars(place);

    // The driver of the kernel leaves the disk working, as firmware would.
    registry::claim(place.address).expect("claim the disk");
    spare.enable().expect("turn decoding on");
    spare.reinitialize().expect("set the disk up");
    registry::release(place.address).expect("release the disk");
    assert_ne!(activity(place), 0, "the disk works for its last owner");

    let start = clock::ticks();
    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    drop(held);
    let mut owners = [0; 2];
    while place.state() == DeviceState::Preparing {
        owners[0] += 1;
        owners[1] += usize::from(registry::claim(place.address) == Err(OwnerError::Busy));
        assert!(clock::ticks() - start < 2_000, "the reset ends");
        scheduler::kernel_yield();
    }
    c.check("nobody can claim the device in any turn of its reset")
        .equals((owners[1], owners[0] > 0), (owners[0], true));
    c.check("then it is ready, and still nobody can claim it")
        .equals(
            (
                wait(&mut p, device, FOREVER),
                registry::claim(place.address),
            ),
            (Ok(DeviceState::Ready), Err(OwnerError::Busy)),
        );
    c.check("the reset has left it alone for at least 12 ticks")
        .equals(clock::ticks() - start >= SILENCE, true);
    c.check("it has its addresses, and answers to none")
        .equals((bars(place), activity(place)), (addresses, 0));

    let steps = STEPS.load(Ordering::Relaxed);
    let ended = clock::ticks() + 3;
    assert!(settles(|| clock::ticks() >= ended), "3 ticks pass");
    c.check("a device that is ready needs no more steps")
        .equals(STEPS.load(Ordering::Relaxed), steps);

    p.close(device).expect("close");
    c.check("with its last handle it is free at once")
        .equals((place.state(), device_objects()), (DeviceState::Free, 0));
    works(c, place, spare);
}

/// The disk is usable for a new owner, and does not work for the old one.
fn works(c: &mut Checks, place: Place, spare: &mut SpareDisk) {
    registry::claim(place.address).expect("claim the disk");
    spare.enable().expect("turn decoding on");
    c.check("the disk has forgotten its queue")
        .equals(contents(spare), None);
    spare.reinitialize().expect("set the disk up again");
    c.check("it works again and has its content")
        .equals(contents(spare), Some(pattern()));
    registry::release(place.address).expect("release the disk");
}

fn stuck(c: &mut Checks, disks: Disks, spare: &mut SpareDisk) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let number = place.number();
    let addresses = bars(place);

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let first = assign(&mut p, list, number).expect("device_assign");
    c.check("a device without a confirmation is stuck").equals(
        (
            wait(&mut p, first, FOREVER),
            state(&mut p, first),
            place.state(),
        ),
        (
            Ok(DeviceState::Stuck),
            DeviceState::Stuck,
            DeviceState::Stuck,
        ),
    );
    c.check("it has lost its addresses and answers to none")
        .equals(
            (bars(place).map(|bar| bar & !0xf), activity(place)),
            ([0; BARS.len()], 0),
        );
    c.check("nobody can claim it")
        .equals(registry::claim(place.address), Err(OwnerError::Busy));

    let held = Hooked::on(&HOLD);
    let second = assign(&mut p, list, number).expect("a second try");
    c.check("a second try takes it from the first object")
        .equals(
            [first, second].map(|device| state(&mut p, device)),
            [DeviceState::Ended, DeviceState::Preparing],
        );
    c.check("an ended device ends its wait at once")
        .equals(wait(&mut p, first, 0), Ok(DeviceState::Ended));
    drop(held);
    c.check("the second try is stuck too, and the first object stays ended")
        .equals(
            (wait(&mut p, second, FOREVER), state(&mut p, first)),
            (Ok(DeviceState::Stuck), DeviceState::Ended),
        );
    c.check("its record stays, and its last handle changes nothing")
        .equals(
            (
                info(&mut p, first, 0).map(|record| record.number),
                p.close(first),
                state(&mut p, second),
                device_objects(),
            ),
            (Ok(number), Ok(()), DeviceState::Stuck, 1),
        );
    p.close(second).expect("close");
    c.check("without a handle the device stays stuck, and no object is left")
        .equals((place.state(), device_objects()), (DeviceState::Stuck, 0));

    let third = {
        let _held = Hooked::on(&HOLD);
        let third = assign(&mut p, list, number).expect("a third try");
        p.close(third).expect("close");
        place.state()
    };
    assert!(place.settles_as(DeviceState::Stuck), "it is stuck again");
    c.check("a device that nobody has any more is stuck after its reset too")
        .equals((third, device_objects()), (DeviceState::Stopping, 0));

    drop(hidden);
    let last = assign(&mut p, list, number).expect("another try");
    c.check("a confirmed reset makes the device ready")
        .equals(wait(&mut p, last, FOREVER), Ok(DeviceState::Ready));
    c.check("it has the addresses of the boot again")
        .equals((bars(place), activity(place)), (addresses, 0));
    p.close(last).expect("close");
    works(c, place, spare);
}

/// Lets everything run until the disk is free. Whether it was never ready, and
/// stopping at the start.
fn ends_unready(place: Place) -> bool {
    let mut was_ready = false;
    let is_stopping = place.state() == DeviceState::Stopping;
    let ends = settles(|| {
        let state = place.state();
        was_ready |= state == DeviceState::Ready;
        state == DeviceState::Free
    });
    is_stopping && ends && !was_ready
}

fn last_handle(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();

    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let copy = p.duplicate(device, READ).expect("duplicate");
    p.close(device).expect("close");
    c.check("a device with another handle goes on")
        .equals(state(&mut p, copy), DeviceState::Preparing);
    let handles = objects::stats().live_objects;
    p.close(copy).expect("close");
    c.check("its last handle closes before the reset ends, and the object stays")
        .equals(
            (place.state(), objects::stats().live_objects),
            (DeviceState::Stopping, handles),
        );
    drop(held);
    c.check("the reset ends, the device is free, and it was never ready")
        .equals((ends_unready(place), device_objects()), (true, 0));
    c.check("it answers to no address")
        .equals(activity(place), 0);

    // No step comes after the one that starts the reset, so the silence cannot
    // end before the handle is closed.
    let starts = STARTS.load(Ordering::Relaxed);
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let started = settles(|| {
        let has_started = STARTS.load(Ordering::Relaxed) > starts;
        HOLD.store(has_started, Ordering::Relaxed);
        has_started
    });
    let was = place.state();
    p.close(device).expect("close");
    HOLD.store(false, Ordering::Relaxed);
    c.check("a last handle in the middle of a reset lets it end")
        .equals(
            (started, was, ends_unready(place), device_objects()),
            (true, DeviceState::Preparing, true, 0),
        );
    c.check("and no second reset starts")
        .equals(STARTS.load(Ordering::Relaxed) - starts, 1);
}

fn dropped_with(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let numbers = [disks.modern, disks.transitional].map(Place::number);

    for (name, is_held, expected) in [
        (
            "two preparing devices",
            true,
            (DeviceState::Preparing, DeviceState::Stopping),
        ),
        (
            "two ready devices",
            false,
            (DeviceState::Ready, DeviceState::Free),
        ),
    ] {
        let (before, after) = expected;
        for (ending, ends) in [
            (
                "a message",
                drop_messages as fn(Proxy, [Handle; 2]) -> Option<Proxy>,
            ),
            ("the end of the process", end_process),
        ] {
            let (mut p, list) = root.program();
            let held = is_held.then(|| Hooked::on(&HOLD));
            let devices =
                numbers.map(|number| assign(&mut p, list, number).expect("device_assign"));
            if !is_held {
                let ready = devices.map(|device| wait(&mut p, device, FOREVER));
                assert_eq!(ready, [Ok(DeviceState::Ready); 2]);
            }
            let (near, far) = p.channel().expect("channel");
            for device in devices {
                p.send(near, b"", &[(device, READ)]).expect("send");
                p.close(device).expect("close");
            }
            assert_eq!(disks.states(), [before; 2], "the messages have them");

            let survivor = ends(p, [near, far]);
            c.check(&alloc::format!("{name} end with {ending}"))
                .equals(disks.states(), [after; 2]);
            drop(survivor);
            drop(held);
            let ended = settles(|| disks.states() == [DeviceState::Free; 2]);
            assert!(ended && device_objects() == 0, "{name}, {ending}");
        }
    }
    c.pass("their resets end, and no object is left");

    let (mut p, list) = root.program();
    let device = assign(&mut p, list, numbers[0]).expect("device_assign");
    let (near, far) = p.channel().expect("channel");
    p.send(near, b"", &[(device, READ)]).expect("send");
    p.close(device).expect("close");
    let (_, received) = p.receive(far, 0, 1).expect("receive");
    let received = *received.first().expect("one handle");
    c.check("a device that is received goes on and becomes ready")
        .equals(wait(&mut p, received, FOREVER), Ok(DeviceState::Ready));
}

/// Drops both ends of a channel, with what is queued. The program lives on, so
/// it is the messages that the devices go with.
fn drop_messages(mut p: Proxy, ends: [Handle; 2]) -> Option<Proxy> {
    for end in ends {
        p.close(end).expect("close");
    }
    Some(p)
}

fn end_process(p: Proxy, _: [Handle; 2]) -> Option<Proxy> {
    drop(p);
    None
}

fn is_device_wait(block: Block) -> bool {
    matches!(block, Block::Device { .. })
}

fn waits(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let mut sibling = p.sibling();
    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");

    TimedCall {
        caller: &mut p,
        number: syscall::DEVICE_WAIT,
        args: wait_args(device, 0),
        deadline: 1,
        late: AxiomError::TimedOut,
        undo: &mut || {},
    }
    .check(c);
    drop(held);
    assert!(settles(|| p.is_done()), "it wakes");
    c.check("the device is ready after all of that")
        .equals(p.finish(), Ok(DeviceState::Ready as u64));
    p.close(device).expect("close");

    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    p.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    sibling.post(syscall::DEVICE_WAIT, wait_args(device, deadline_in(FAR)));
    let parked = [p.slot(), sibling.slot].map(|slot| waits_in(slot, is_device_wait));
    c.check("two threads wait for one device")
        .equals((parked, registrations()), ([true; 2], 2));
    drop(held);
    assert!(settles(|| p.is_done() && sibling.is_done()), "both wake");
    let ready = DeviceState::Ready as u64;
    c.check("both learn that it is ready")
        .equals([p.finish(), sibling.finish()], [Ok(ready); 2]);

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let held = Hooked::on(&HOLD);
    p.close(device).expect("close");
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    p.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    assert!(waits_in(p.slot(), is_device_wait), "it waits");
    drop(held);
    assert!(settles(|| p.is_done()), "it wakes");
    c.check("a waiting thread learns that a device is stuck")
        .equals(p.finish(), Ok(DeviceState::Stuck as u64));
    drop(hidden);
    p.close(device).expect("close");

    object_waits(c, (&mut p, &mut sibling), (list, disks.modern.number()));

    // The reset ends after the check of the state and before the park.
    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, disks.modern.number()).expect("device_assign");
    let place = disks.modern;
    arm(1, move || {
        HOLD.store(false, Ordering::Relaxed);
        while place.state() == DeviceState::Preparing {
            reaper::run();
        }
    });
    p.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    let returns = turns_until(|| p.is_done());
    c.check("a device that is ready before the park ends the wait")
        .equals((returns, p.finish()), (true, Ok(DeviceState::Ready as u64)));
    drop(held);
}

/// `object_wait` for the end of a reset. It says only that `device_wait` has a
/// result now, whatever that is.
fn object_waits(
    c: &mut Checks,
    (p, sibling): (&mut Proxy, &mut Sibling),
    (list, number): (Handle, u64),
) {
    let settled = Ok(u64::from(Conditions::SETTLED.bits()));
    let held = Hooked::on(&HOLD);
    let device = assign(p, list, number).expect("device_assign");
    TimedCall {
        caller: p,
        number: syscall::OBJECT_WAIT,
        args: settled_args(device, 0),
        deadline: 2,
        late: AxiomError::TimedOut,
        undo: &mut || {},
    }
    .check(c);
    sibling.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    assert!(waits_in(sibling.slot, is_device_wait), "device_wait waits");
    drop(held);
    assert!(settles(|| p.is_done() && sibling.is_done()), "both wake");
    c.check("the end of a reset ends object_wait and device_wait beside it")
        .equals(
            [p.finish(), sibling.finish()],
            [settled, Ok(DeviceState::Ready as u64)],
        );
    c.check("a device that is ready stays settled").equals(
        p.call(syscall::OBJECT_WAIT, settled_args(device, 0)),
        settled,
    );
    p.close(device).expect("close");

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let held = Hooked::on(&HOLD);
    let device = assign(p, list, number).expect("device_assign");
    sibling.post(syscall::OBJECT_WAIT, settled_args(device, FOREVER));
    assert!(waits_in(sibling.slot, is_device_wait), "object_wait waits");
    drop(held);
    assert!(settles(|| sibling.is_done()), "it wakes");
    c.check("a device that gets stuck ends object_wait")
        .equals(sibling.finish(), settled);
    let stuck = wait(p, device, FOREVER);
    c.check("a device that is stuck has settled too").equals(
        (stuck, p.call(syscall::OBJECT_WAIT, settled_args(device, 0))),
        (Ok(DeviceState::Stuck), settled),
    );
    drop(hidden);
    p.close(device).expect("close");
}

fn ended_waits(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let held = Hooked::on(&HOLD);

    let (mut p, list) = root.program();
    let mut sibling = p.sibling();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    p.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    assert!(waits_in(p.slot(), is_device_wait), "it waits");
    let closed = sibling.call(syscall::CLOSE, [raw(device), 0, 0, 0, 0]);
    c.check("the last handle closes beside a wait, which ends")
        .equals(
            (closed, p.finish(), place.state()),
            (Ok(0), Err(AxiomError::InvalidHandle), DeviceState::Stopping),
        );
    drop(p);
    drop(held);
    assert!(place.settles_as(DeviceState::Free), "it ends");

    let _held = Hooked::on(&HOLD);
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    p.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    assert!(waits_in(p.slot(), is_device_wait), "it waits");
    let id = process::object_id(p.process()).expect("its process");
    exit_beside(id, 7);
    let stops = settles(|| process::try_wait(p.process()) != Ok(None));
    c.check("a thread in a wait stops with its process")
        .equals((stops, registrations()), (true, 0));
    drop(p);
    c.check("the process is gone while its device is still being reset")
        .equals(
            (place.state(), device_objects()),
            (DeviceState::Stopping, 1),
        );
}

fn turns(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, list) = root.program();
    let base = process::delegate_into(p.process(), boot.root, READ).expect("delegate");
    let file = p
        .open(base, "bin/hello", u64::from(READ.bits()))
        .expect("open");
    let pending = Hooked::on(&KEEP_PENDING);
    let device = assign(&mut p, list, place.number()).expect("device_assign");

    let mut ended = 0;
    for _ in 0..PROCESSES {
        let child = p.spawn(file, &[], b"").expect("spawn");
        ended += usize::from(p.wait(child).is_ok());
        p.close(child).expect("close");
    }
    c.check("20 processes start and end while the device waits")
        .equals((ended, place.state()), (PROCESSES, DeviceState::Preparing));
    p.close(device).expect("close");
    drop(p);

    // Nothing runs now but the reset. Each turn is a step or a halt, and only
    // the timer ends a halt.
    let (first_step, start) = (STEPS.load(Ordering::Relaxed), clock::ticks());
    let mut turns = 0;
    // A slow host can skip ticks, but the next one always brings a step.
    while clock::ticks() < start + 20 || STEPS.load(Ordering::Relaxed) == first_step {
        scheduler::kernel_yield();
        turns += 1;
    }
    let ticks = clock::ticks() - start;
    let steps = STEPS.load(Ordering::Relaxed) - first_step;
    c.check("the device gets a step in the ticks, and no more than one in each")
        .equals((steps > 0, steps <= ticks + 1), (true, true));
    c.check("the CPU sleeps for the rest of each tick")
        .equals(turns <= 2 * ticks + 2, true);
    c.check("the device is still waiting then")
        .equals(place.state(), DeviceState::Stopping);
    drop(pending);
    assert!(place.settles_as(DeviceState::Free), "it ends");

    let (mut p, list) = root.program();
    let held = Hooked::on(&HOLD);
    let devices = [disks.modern, disks.transitional]
        .map(|place| assign(&mut p, list, place.number()).expect("device_assign"));
    drop(held);
    c.check("two devices are reset beside each other").equals(
        devices.map(|device| wait(&mut p, device, FOREVER)),
        [Ok(DeviceState::Ready); 2],
    );
}
