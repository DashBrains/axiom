//! `test-udev-restart`: a restart with devices whose bus mastering is on
//! (ADR 0060). One disk is running, and the other one is stuck. Then the shell
//! runs, and `tools/test-serial.sh` types `reboot`.
//!
//! [`before_reset`] runs directly before the machine resets. So it finds what the
//! devices could still do then.

use abi::channel::FOREVER;
use abi::device::DeviceState;
use pci::{ConfigRead, Register};
use spin::Once;

use super::{COMMAND, Disks, Hooked, IN_USE, Place, Root, assign, drive, stop, wait};
use crate::arch::ConfigAccess;
use crate::console::{force_write_fmt, println};
use crate::devices::block::{VIRTIO_BLK_MODERN, VIRTIO_VENDOR};
use crate::devices::registry;
use crate::devices::reset::hooks::HIDE_CONFIRMATION;

#[cfg(feature = "test-udev-restart")]
static REBOOT_RANGE: Once<crate::arch::PortRange> = Once::new();

static RESTART_DISKS: Once<[pci::Address; 3]> = Once::new();

#[cfg(feature = "test-udev-restart")]
pub(in crate::tests) fn run() {
    let disks = Disks::find();
    let (_root, _program) = prepare_disks(disks.transitional, disks.modern);
    crate::console::shell::run();
}

fn prepare_disks(running: Place, stuck: Place) -> (Root, crate::tests::proxy::Proxy) {
    let root = Root::new();
    let (mut p, list) = root.program();
    let running_handle = drive(&mut p, list, running);
    let info = super::info(&mut p, running_handle, 0).expect("disk info");
    if let Some(bar) = info
        .bars
        .first()
        .filter(|bar| bar.flags & abi::device::BAR_IO != 0)
    {
        let base = p
            .call(
                abi::syscall::DEVICE_PORTS,
                [super::raw(running_handle), 0, 0, 0, 0],
            )
            .expect("the running disk has a direct port range");
        #[cfg(feature = "test-udev-restart")]
        REBOOT_RANGE.call_once(|| {
            let first = u32::try_from(base).expect("a port");
            let length = u32::try_from(bar.length).expect("a short range");
            crate::arch::PortRange::new(first..first + length).expect("the verified BAR")
        });
        #[cfg(not(feature = "test-udev-restart"))]
        let _ = (base, bar);
        println!("udev-restart: the running driver opened its I/O BAR");
    }

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let device = assign(&mut p, list, stuck.number()).expect("device_assign");
    stop(&mut p, device).expect("device_stop");
    let end = wait(&mut p, device, FOREVER);
    assert_eq!(end, Ok(DeviceState::Stuck), "the reset fails");
    drop(hidden);
    registry::set_activity(stuck.address, IN_USE).expect("a known function");

    let own = Place::find("the disk of the kernel", |function| {
        function.address.bus == 0
            && (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_MODERN)
    });
    let places = [running, stuck, own];
    RESTART_DISKS.call_once(|| places.map(|place| place.address));
    for place in places {
        let command = registry::read_config(place.address, COMMAND).expect("a known function");
        println!(
            "udev-restart: with the shell: {:?} disk, bus mastering {}",
            place.state(),
            mastering(command)
        );
    }
    (root, p)
}

#[cfg(feature = "test-cpu-start")]
pub(crate) fn prepare_reboot_under_pci_lock(hold: impl FnOnce()) -> ! {
    use crate::objects;
    use crate::tests::proxy::Proxy;
    use abi::Rights;
    use abi::fs::{CREATE, TRUNCATE};

    let disks = Disks::find();
    let (_device_root, _driver) = prepare_disks(disks.modern, disks.transitional);
    let root = objects::boot_handles().expect("boot handles").root;
    let rights = Rights::READ | Rights::WRITE;
    let (mut writer, handles) = Proxy::for_version(abi::version::CURRENT, &[(root, rights)]);
    let root = *handles.first().expect("a directory handle");
    let file = writer
        .open(
            root,
            "disk/reboot.txt",
            CREATE | TRUNCATE | u64::from(rights.bits()),
        )
        .expect("open a writable file");
    assert_eq!(writer.write_file(file, super::DATA, b"reboot data"), Ok(11));
    assert!(
        crate::filesystem::with_fs(|fs| Ok(fs.second().is_some_and(fat32::Fat32::dirty)))
            .expect("the disk is mounted")
    );
    hold();
    crate::console::inject_input(b"reboot\n");
    crate::console::shell::run()
}

/// Loads the already-validated BAR just before the normal reboot step disables ports.
#[cfg(feature = "test-udev-restart")]
pub(crate) fn load_reboot_port_probe() {
    let range = *REBOOT_RANGE
        .get()
        .expect("the reboot driver opened its BAR");
    crate::arch::testing::load_reboot_bitmap(range);
    let (limit, base, _) = crate::arch::testing::bitmap_layout();
    assert!(
        u64::from(base) <= limit,
        "the bitmap is enabled before reboot disables it"
    );
}

/// Called after halting the other CPUs, with no locks or allocation.
pub(in crate::tests) fn before_reset() {
    #[cfg(feature = "test-udev-restart")]
    {
        let (limit, base, _) = crate::arch::testing::bitmap_layout();
        assert!(
            u64::from(base) > limit,
            "reboot disables the live port bitmap"
        );
        force_write_fmt(format_args!(
            "udev-restart: before the reset: port bitmap disabled\n"
        ));
    }
    if let Some(addresses) = RESTART_DISKS.get() {
        for &address in addresses {
            let command = ConfigAccess.read32(Register {
                address,
                offset: COMMAND,
            });
            let state = registry::published_state(address).expect("a known function");
            force_write_fmt(format_args!(
                "udev-restart: before the reset: {state:?} disk, bus mastering {}\n",
                mastering(command)
            ));
        }
    }
}

fn mastering(command: u32) -> &'static str {
    if command & u32::from(pci::COMMAND_BUS_MASTER) != 0 {
        "on"
    } else {
        "off"
    }
}
