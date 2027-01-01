//! Real port instructions from ring 3, with the two transitional test disks.

use core::sync::atomic::{AtomicU8, Ordering};

use abi::device::{DeviceState, RIGHTS};
use abi::{AxiomError, Handle, Rights, syscall};
use pci::Register;

use super::negative::{REFUSED_HANDLES, refused_handles};
use super::{
    Disks, Hooked, Place, Root, VIRTIO_BLK_TRANSITIONAL, assign, drive, share, stop, wait,
};
use crate::arch::testing::{bitmap_layout, read_disk_port, shared_bitmap_byte, with_timer_stopped};
use crate::devices::block::VIRTIO_VENDOR;
use crate::devices::registry;
use crate::devices::reset::hooks::{Event, HOLD, take_events};
use crate::objects::ports::grant_count;
use crate::process::UserReturn;
use crate::tests::checks::Checks;
use crate::tests::hooks::resources;
use crate::tests::proxy::{PortRead, Proxy, raw};

const BAR: u32 = 0;

pub(super) fn run(c: &mut Checks, disks: Disks) {
    let other = Place::find("the second disk with ports", |function| {
        (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_TRANSITIONAL)
            && function.address != disks.transitional.address
    });

    c.check("the TSS includes its closing byte and disables the bitmap without ports")
        .equals(bitmap_layout(), (8296, 8297, 255));
    c.check("revoking one bit in a shared bitmap byte leaves the other open")
        .equals(shared_bitmap_byte(), [0xfc, 0xfd]);
    refusals(c, disks);
    assert!(disks.transitional.settles_as(DeviceState::Free));
    range_limit(c, disks.transitional, other);
    assert!(disks.transitional.settles_as(DeviceState::Free));
    assert!(other.settles_as(DeviceState::Free));
    protection(c, disks.transitional, other);
    assert!(disks.transitional.settles_as(DeviceState::Free));
    withdrawal(c, disks.transitional, other);
    assert!(disks.transitional.settles_as(DeviceState::Free));
    peer_transitions(c, disks.transitional, other);
    assert!(other.settles_as(DeviceState::Free));
}

pub(super) fn scheduled(c: &mut Checks, first: Place) {
    use crate::arch::testing;
    use crate::scheduler::{self, Block, ThreadState};
    use crate::tests::smp_fixture::{cpu, spin_until};

    let second = Place::find("the second disk with ports", |function| {
        (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_TRANSITIONAL)
            && function.address != first.address
    });
    crate::tests::hooks::warm_up();
    testing::enable_test_scheduling();
    let before = snapshot();
    let root = Root::new();
    let ((mut driver, handles), placement) =
        Proxy::on_cpu(cpu(1), &[(root.0, abi::device::ROOT_RIGHTS)]);
    let list = *handles.first().expect("a device root");
    drop(handles);
    let a = drive(&mut driver, list, first);
    let b = drive(&mut driver, list, second);
    let [first_port, second_port] = [first, second].map(base);
    let (mut worker, worker_placement) = driver.sibling_on_cpu(cpu(2));
    spin_until(|| scheduler::claimed_on(worker.slot) == Some(cpu(2)));

    open(&mut driver, a, u64::from(BAR)).expect("grant the first port from CPU 1");
    worker.read_ports(first_port, None);
    assert_eq!(worker.call(syscall::YIELD, [0; 5]), Ok(0));
    c.check("a running sibling on another CPU sees the port grant")
        .equals(worker.port_value(), u64::from(read_disk_port(first_port)));

    open(&mut driver, b, u64::from(BAR)).expect("grant the second port from CPU 1");
    let (input, output) = driver.channel().expect("a channel");
    worker.read_ports(second_port, Some(first_port));
    worker.post(syscall::RECEIVE, Proxy::receive_args(input, 1, 0));
    spin_until(|| {
        matches!(
            scheduler::state(worker.slot),
            ThreadState::Blocked(Block::Message { .. })
        ) && scheduler::claimed_on(worker.slot).is_none()
    });
    super::peer::arm_scheduled_load(cpu(2), driver.space());
    driver.send(output, b"x", &[]).expect("wake the sibling");
    crate::arch::nudge(cpu(2));
    spin_until(super::peer::is_loading);
    stop(&mut driver, a).expect("withdraw the first port while the sibling loads its root");
    super::peer::release_scheduled_load();
    let stopped_on_revoked_port = match driver.end() {
        UserReturn::Fault(fault) => testing::is_follow_port_fault(fault),
        UserReturn::Exited(_) | UserReturn::Ended | UserReturn::FaultPortClosed => false,
    };
    c.check("a sibling keeps the retained port and faults on the revoked port")
        .equals(stopped_on_revoked_port, true);
    drop((driver, worker_placement, placement, root));
    assert!(first.settles_as(DeviceState::Free));
    assert!(second.settles_as(DeviceState::Free));
    c.check("port teardown restores resource counts")
        .equals(snapshot(), before);
}

fn snapshot() -> ((crate::tests::Counts, usize), usize) {
    (resources(), grant_count())
}

fn refusals(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let (mut sibling, _) = root.program();
    let device = assign(&mut p, list, disks.transitional.number()).expect("assign");
    let rejected = refused_handles(&mut p, (device, Rights::READ));

    let before = snapshot();
    c.check("device_ports checks handles before a wide BAR")
        .equals(rejected.map(|h| open(&mut p, h, 1 << 32)), REFUSED_HANDLES);
    c.check("bad handles leave no port or resource")
        .equals(&snapshot(), &before);
    c.check("a wide BAR is invalid even if the device is not running")
        .equals(
            open(&mut p, device, 1 << 32),
            Err(AxiomError::InvalidArgument),
        );
    c.check("a device that is not running has no port").equals(
        open(&mut p, device, u64::from(BAR)),
        Err(AxiomError::NotFound),
    );
    c.check("bad numbers and states leave no port or resource")
        .equals(&snapshot(), &before);

    assert_eq!(
        wait(&mut p, device, abi::channel::FOREVER),
        Ok(DeviceState::Ready)
    );
    super::start(&mut p, device).expect("start");
    let shared = share(&p, (device, RIGHTS), &sibling);
    let before = snapshot();
    c.check("a non-driver cannot open the BAR").equals(
        open(&mut sibling, shared, 255),
        Err(AxiomError::AccessDenied),
    );
    c.check("a nonexistent I/O BAR is missing").equals(
        [4, 6, 0x100].map(|bar| open(&mut p, device, bar)),
        [Err(AxiomError::NotFound); 3],
    );
    let hidden = Hooked::on(&registry::HIDE_FIRMWARE_PORTS);
    c.check("the real I/O BAR is unsupported without the firmware's port blocks")
        .equals(
            open(&mut p, device, u64::from(BAR)),
            Err(AxiomError::Unsupported),
        );
    drop(hidden);
    c.check("device checks leave no port or resource")
        .equals(&snapshot(), &before);

    let port = base(disks.transitional);
    check_real_read(c, &mut p, (device, port));
    let before = snapshot();
    c.check("opening the BAR twice is refused").equals(
        open(&mut p, device, u64::from(BAR)),
        Err(AxiomError::AlreadyExists),
    );
    c.check("the second open leaves one range and no resource")
        .equals(&snapshot(), &before);
}

fn range_limit(c: &mut Checks, place: Place, other: Place) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    let other = drive(&mut p, list, other);
    open(&mut p, device, u64::from(BAR)).expect("open the first I/O BAR");
    let driver = crate::process::object_id(p.process()).expect("the driver");
    let assigned = crate::objects::with_objects(|arena, _| {
        crate::process::with_handles_taken(arena, driver, |_, handles| {
            handles.get(
                device,
                handle_table::Access::new(abi::ObjectKind::Device, Rights::WRITE),
            )
        })
    })
    .expect("the assigned device");
    crate::objects::ports::fill_for_test(driver, assigned);
    let before = snapshot();
    c.check("an open BAR is AlreadyExists even at the range limit")
        .equals(
            open(&mut p, device, u64::from(BAR)),
            Err(AxiomError::AlreadyExists),
        );
    c.check("a full list still refuses a different BAR").equals(
        open(&mut p, other, u64::from(BAR)),
        Err(AxiomError::OutOfMemory),
    );
    c.check("the refusal does not add another range or resource")
        .equals(&snapshot(), &before);
    drop(p);
    c.check("teardown returns all eight slots")
        .equals(grant_count(), 0);
}

fn protection(c: &mut Checks, first: Place, second: Place) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, first);
    let port = base(first);
    check_real_read(c, &mut p, (device, port));

    let (mut empty, _) = root.program();
    let fault = fault_after(&mut empty, (port, PortRead::Byte), (syscall::YIELD, [0; 5]));
    c.check("a process without ports faults on a driver's BAR")
        .equals(fault, true);
    drop(empty);

    let (mut other, list) = root.program();
    let device = drive(&mut other, list, second);
    let fault = fault_after(
        &mut other,
        (port, PortRead::Byte),
        (syscall::DEVICE_PORTS, args(device, u64::from(BAR))),
    );
    c.check("a different driver cannot use the old BAR just after opening its own")
        .equals(fault, true);
    drop(other);
    assert!(second.settles_as(DeviceState::Free));

    direct_switch(c, (&p, port), (&root, second));
    assert!(second.settles_as(DeviceState::Free));

    let port2 = base(second);
    let last = port2 + (info_length(second) - 1);
    for (name, denied, width) in [
        ("a word crossing the last port faults", last, PortRead::Word),
        (
            "a dword crossing the last port faults",
            last - 2,
            PortRead::Dword,
        ),
        (
            "PCI configuration space stays closed",
            0xcf8,
            PortRead::InputString,
        ),
        ("COM1 stays closed", 0x3f8, PortRead::OutputString),
    ] {
        let (mut test, list) = root.program();
        // A distinct process for each fault. Use the second disk, while the
        // first one remains open in its original driver.
        let target = drive(&mut test, list, second);
        check_real_read(c, &mut test, (target, port2));
        let fault = fault_after(
            &mut test,
            (denied, width),
            (syscall::CLOCK_READ, [1, 0, 0, 0, 0]),
        );
        c.check(name).equals(fault, true);
        drop(test);
        assert!(second.settles_as(DeviceState::Free));
        c.check("ending a second driver leaves just the first range")
            .equals(grant_count(), 1);
    }
}

fn direct_switch(c: &mut Checks, (from, forbidden): (&Proxy, u16), (root, disk): (&Root, Place)) {
    let (mut to, list) = root.program();
    let device = drive(&mut to, list, disk);
    check_real_read(c, &mut to, (device, base(disk)));

    let slots = [from.slot(), to.slot()];
    assert!(
        from.slot() < to.slot(),
        "the driver with the forbidden port runs first"
    );
    to.read_port_after_call(forbidden, PortRead::Byte);
    to.post(syscall::CLOCK_READ, [1, 0, 0, 0, 0]);
    let fault = with_timer_stopped(|| {
        let before = slots.map(crate::scheduler::switch_ins);
        crate::scheduler::yield_now();
        let after = slots.map(crate::scheduler::switch_ins);
        assert_eq!(
            after,
            before.map(|count| count + 1),
            "both drivers ran before returning to the kernel"
        );
        wait_for_fault(&to)
    });
    c.check("a direct switch between drivers closes the outgoing driver's BAR")
        .equals(fault.is_some_and(is_gp), true);
    drop(to);
    c.check("ending a second driver leaves just the first range")
        .equals(grant_count(), 1);
}

fn withdrawal(c: &mut Checks, first: Place, second: Place) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let a = drive(&mut p, list, first);
    let b = drive(&mut p, list, second);
    let [first_port, second_port] = [first, second].map(base);
    check_real_read(c, &mut p, (a, first_port));
    check_real_read(c, &mut p, (b, second_port));

    let expected = read_disk_port(second_port);
    p.read_port_after_call(second_port, PortRead::Dword);
    c.check("stopping one device leaves the other port open without a switch")
        .equals(
            with_timer_stopped(|| (stop(&mut p, a), p.port_value())),
            (Ok(0), u64::from(expected)),
        );
    c.check("the stop took exactly one range")
        .equals(grant_count(), 1);
    let before = snapshot();
    c.check("a stopped device cannot reopen its port")
        .equals(open(&mut p, a, u64::from(BAR)), Err(AxiomError::NotFound));
    c.check("the refused reopen leaves no port or resource")
        .equals(&snapshot(), &before);
    let fault = fault_after(
        &mut p,
        (first_port, PortRead::Byte),
        (syscall::CLOCK_READ, [1, 0, 0, 0, 0]),
    );
    c.check("the stopped port faults").equals(fault, true);
    drop(p);
    assert!(first.settles_as(DeviceState::Free));
    assert!(second.settles_as(DeviceState::Free));

    immediate_stop(c, &root, [first, second]);
    assert!(first.settles_as(DeviceState::Free));
    assert!(second.settles_as(DeviceState::Free));

    let (mut driver, list) = root.program();
    let (mut manager, _) = root.program();
    let device = drive(&mut driver, list, first);
    let control = share(&driver, (device, RIGHTS), &manager);
    check_real_read(c, &mut driver, (device, first_port));
    driver.read_port_after_call(first_port, PortRead::Loop);
    driver
        .call(syscall::CLOCK_READ, [1, 0, 0, 0, 0])
        .expect("enter the port-read loop");
    stop(&mut manager, control).expect("stop from another process");
    c.check("a driver looping on a stopped port faults")
        .equals(is_gp(driver.end()), true);
    c.check("a stopped loop leaves no port range")
        .equals(grant_count(), 0);
}

const WATCH_CLOSE: u8 = 1;
const CLOSED_IN_HOLD: u8 = 2;
const OPEN_IN_HOLD: u8 = 3;
static CLOSE_BITMAP: AtomicU8 = AtomicU8::new(0);

pub(crate) fn record_last_close_bitmap() {
    if CLOSE_BITMAP.load(Ordering::Relaxed) == WATCH_CLOSE {
        let state = if crate::arch::ports_enabled(crate::arch::cpu_index()) {
            OPEN_IN_HOLD
        } else {
            CLOSED_IN_HOLD
        };
        CLOSE_BITMAP.store(state, Ordering::Relaxed);
    }
}

fn peer_transitions(c: &mut Checks, first: Place, second: Place) {
    crate::console::println!("udev-negative: confirming direct ports on a secondary CPU");
    let root = Root::new();
    last_close(c, &root, second);
    assert!(second.settles_as(DeviceState::Free));

    let _lower = crate::tests::hooks::LaterSlab::fill();
    let (mut p, list) = root.program();
    let first_device = drive(&mut p, list, first);
    let second_device = drive(&mut p, list, second);
    let process = crate::process::object_id(p.process()).expect("driver");
    assert!(usize::from(process.index()) >= crate::objects::BOOT_OBJECT_SLOTS);
    let slot = p.slot();
    let space = p.space();
    let ranges = [base(first), base(second)];

    let peer = super::peer::Peer::new();
    peer.load(space);
    assert_eq!(peer.query(ranges, None), 0);
    peer.watch(space);
    open(&mut p, first_device, u64::from(BAR)).expect("open a port");
    peer.expect_reply();
    c.check("the secondary can load the grant when the call returns")
        .equals(peer.query(ranges, Some((slot, process))), 1);

    peer.watch(space);
    open(&mut p, second_device, u64::from(BAR)).expect("open the second port");
    peer.expect_reply();
    assert_eq!(peer.query(ranges, Some((slot, process))), 3);

    peer.load_paused(space);
    let held = Hooked::on(&HOLD);
    peer.watch(space);
    stop(&mut p, first_device).expect("stop while the peer is loading the root");
    peer.expect_reply();
    drop(held);
    c.check("the loading peer has no enabled bitmap before its return")
        .equals(peer.finish_load(), 0);
    c.check("its return opens only the device that the driver still owns")
        .equals(peer.query(ranges, Some((slot, process))), 2);

    assert!(first.settles_as(DeviceState::Free));
    let held = Hooked::on(&HOLD);
    take_events();
    peer.watch(space);
    p.close(second_device).expect("last device handle");
    peer.expect_reply();
    c.check("the last close confirms the peer bitmap before reset")
        .equals(
            (peer.query(ranges, None), take_events()),
            (0, Event::Closed as u64),
        );
    drop(held);
    drop(peer);
    drop(p);
    assert!(second.settles_as(DeviceState::Free));
    let (replacement, _) = root.program();
    let next = crate::process::object_id(replacement.process()).expect("replacement");
    assert_eq!(
        next.index(),
        process.index(),
        "the process place was reused"
    );
    assert_ne!(next.generation(), process.generation());
    assert_eq!(replacement.slot(), slot, "the scheduler slot was reused");

    let peer = super::peer::Peer::new();
    peer.load(replacement.space());
    c.check("a reused scheduler slot rejects its previous process hint on CPU 1")
        .equals(
            peer.query_with_stale_hint(ranges, (slot, next, process)),
            (false, 0),
        );
}

fn last_close(c: &mut Checks, root: &Root, second: Place) {
    let port = base(second);
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, second);
    check_real_read(c, &mut p, (device, port));
    let _held = Hooked::on(&HOLD);
    CLOSE_BITMAP.store(WATCH_CLOSE, Ordering::Relaxed);
    let fault = fault_after(
        &mut p,
        (port, PortRead::Byte),
        (syscall::CLOSE, args(device, 0)),
    );
    c.check("the last close faults on an immediate port read")
        .equals(fault, true);
    assert_eq!(
        CLOSE_BITMAP.swap(0, Ordering::Relaxed),
        CLOSED_IN_HOLD,
        "the last close left the local bitmap open in the object hold"
    );
}

fn immediate_stop(c: &mut Checks, root: &Root, [first, second]: [Place; 2]) {
    let (mut p, list) = root.program();
    let a = drive(&mut p, list, first);
    let b = drive(&mut p, list, second);
    let [first_port, second_port] = [first, second].map(base);
    open(&mut p, a, u64::from(BAR)).expect("open the first BAR");
    open(&mut p, b, u64::from(BAR)).expect("open the second BAR");
    p.read_port_after_call(second_port, PortRead::Dword);
    p.follow_port_read(first_port);
    p.post(syscall::DEVICE_STOP, args(a, 0));
    let result = with_timer_stopped(|| wait_for_fault(&p));
    let faulted_on_second = match result {
        Some(UserReturn::Fault(fault)) => crate::arch::testing::is_follow_port_fault(fault),
        _ => false,
    };
    c.check("the retained port works and the stopped port faults in the same turn")
        .equals(faulted_on_second, true);
}

fn info_length(place: Place) -> u16 {
    let description = registry::describe(place.index).expect("a known disk");
    let bar = description.bars.first().expect("BAR zero");
    u16::try_from(bar.length).expect("a short I/O BAR")
}

fn base(place: Place) -> u16 {
    let register = Register {
        address: place.address,
        offset: 0x10,
    };
    let value = registry::read_config(register.address, register.offset).expect("an I/O BAR");
    u16::try_from(value & !3).expect("an I/O address")
}

fn args(device: Handle, bar: u64) -> [u64; 5] {
    [raw(device), bar, 0, 0, 0]
}

fn open(p: &mut Proxy, device: Handle, bar: u64) -> Result<u64, AxiomError> {
    p.call(syscall::DEVICE_PORTS, args(device, bar))
}

fn check_real_read(c: &mut Checks, p: &mut Proxy, (device, port): (Handle, u16)) {
    let expected = read_disk_port(port);
    assert_ne!(
        expected,
        u32::MAX,
        "a VirtIO feature register, not an unclaimed port"
    );
    p.read_port_after_call(port, PortRead::Dword);
    c.check("the driver reads a real VirtIO register as soon as device_ports returns")
        .equals(
            with_timer_stopped(|| (open(p, device, u64::from(BAR)), p.port_value())),
            (Ok(port.into()), expected.into()),
        );
}

fn is_gp(result: UserReturn) -> bool {
    let UserReturn::Fault(fault) = result else {
        return false;
    };
    crate::arch::testing::is_port_fault(fault)
}

fn fault_after(
    p: &mut Proxy,
    (port, width): (u16, PortRead),
    (call, args): (u64, [u64; 5]),
) -> bool {
    p.read_port_after_call(port, width);
    p.post(call, args);
    with_timer_stopped(|| wait_for_fault(p)).is_some_and(is_gp)
}

fn wait_for_fault(p: &Proxy) -> Option<UserReturn> {
    loop {
        if let Some(result) = crate::process::try_wait(p.process()).expect("the proxy exists") {
            return Some(result);
        }
        if p.is_done() {
            return None;
        }

        crate::scheduler::kernel_yield();
    }
}
