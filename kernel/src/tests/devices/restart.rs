//! `test-udev-restart`: a restart with devices whose bus mastering is on
//! (ADR 0060). One disk is running, and the other one is stuck. Then the shell
//! runs, and `tools/test-serial.sh` types `reboot`.
//!
//! [`before_reset`] runs directly before the machine resets. So it finds what the
//! devices could still do then.

use abi::channel::FOREVER;
use abi::device::DeviceState;

use super::{COMMAND, Disks, Hooked, IN_USE, Place, Root, assign, drive, stop, wait};
use crate::console::println;
use crate::devices::block::{VIRTIO_BLK_MODERN, VIRTIO_VENDOR};
use crate::devices::registry;
use crate::devices::reset::hooks::HIDE_CONFIRMATION;

pub(in crate::tests) fn run() {
    let disks = Disks::find();
    let root = Root::new();
    let (mut p, list) = root.program();
    drive(&mut p, list, disks.modern);

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let device = assign(&mut p, list, disks.transitional.number()).expect("device_assign");
    stop(&mut p, device).expect("device_stop");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Stuck), "the reset fails");
    drop(hidden);
    registry::set_activity(disks.transitional.address, IN_USE).expect("a known function");

    report("with the shell");
    // The program and the root are never dropped, because the shell does not
    // return.
    crate::console::shell::run();
}

/// Called with interrupts masked and no lock held.
pub(in crate::tests) fn before_reset() {
    report("before the reset");
}

fn report(when: &str) {
    let Disks {
        modern,
        transitional,
    } = Disks::find();
    let own = Place::find("the disk of the kernel", |function| {
        function.address.bus == 0
            && (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_MODERN)
    });
    for place in [modern, transitional, own] {
        let command = registry::read_config(place.address, COMMAND).expect("a known function");
        let is_master = command & u32::from(pci::COMMAND_BUS_MASTER) != 0;
        println!(
            "udev-restart: {when}: {:?} disk, bus mastering {}",
            place.state(),
            if is_master { "on" } else { "off" }
        );
    }
}
