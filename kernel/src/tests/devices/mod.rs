//! The cases for the calls about devices (ADR 0060). The machine has two more
//! disks, each behind its own root port, and no driver of the kernel owns them.
//! The first one is modern, and the second one has an I/O BAR as well.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-negative",
    feature = "test-udev-reset",
    feature = "test-udev-set",
    feature = "test-udev-stop"
))]
mod disk;
#[cfg(feature = "test-udev-driver")]
pub(super) mod driver;
#[cfg(feature = "test-udev-negative")]
mod interrupt_rows;
#[cfg(any(feature = "test-udev-blk", feature = "test-udev-set"))]
pub(super) mod interrupts;
#[cfg(feature = "test-udev-negative")]
pub(super) mod negative;
#[cfg(feature = "test-udev-negative")]
pub(crate) mod peer;
#[cfg(feature = "test-udev-negative")]
mod pin_rows;
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-negative",
    feature = "test-udev-reset",
    feature = "test-udev-set",
    feature = "test-udev-stop"
))]
mod pins;
#[cfg(feature = "test-udev-negative")]
pub(crate) mod ports;
#[cfg(feature = "test-udev-negative")]
mod registers;
#[cfg(feature = "test-udev-reset")]
pub(crate) mod reset;
#[cfg(any(feature = "test-udev-restart", feature = "test-cpu-start"))]
pub(super) mod restart;
#[cfg(feature = "test-udev-negative")]
mod serial;
#[cfg(feature = "test-udev-set")]
mod set_ends;
#[cfg(feature = "test-udev-set")]
mod set_rows;
#[cfg(feature = "test-udev-set")]
pub(super) mod sets;
#[cfg(feature = "test-udev-stop")]
pub(super) mod stop;

use core::sync::atomic::{AtomicBool, Ordering};

use abi::conditions::Conditions;
use abi::device::{DeviceInfo, DeviceState, ROOT_RIGHTS};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, version};
use handle_table::Access;

use crate::devices::block::{VIRTIO_BLK_MODERN, VIRTIO_VENDOR};
use crate::devices::registry;
use crate::objects::{Object, with_objects};
use crate::process;
use crate::tests::hooks::settles;
use crate::tests::proxy::{DATA, Proxy, raw};

/// Device ID of a virtio-blk device that old drivers can use too.
const VIRTIO_BLK_TRANSITIONAL: u16 = 0x1001;
const COMMAND: u8 = 0x04;
/// The command bits of a device that its driver uses.
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-negative",
    feature = "test-udev-restart",
    feature = "test-cpu-start",
    feature = "test-udev-set",
    feature = "test-udev-stop"
))]
const IN_USE: u16 = pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER;

/// One of the functions, as the boot has found it.
#[derive(Clone, Copy)]
struct Place {
    address: pci::Address,
    /// Its place in the list of the root.
    index: u32,
}

impl Place {
    fn find(description: &str, matches: impl Fn(&pci::Function) -> bool) -> Self {
        let (index, function) = (0..)
            .zip(registry::functions())
            .find(|(_, function)| matches(function))
            .expect(description);
        Self {
            address: function.address,
            index,
        }
    }

    fn number(self) -> u64 {
        let pci::Address {
            bus,
            device,
            function,
        } = self.address;
        u64::from(bus) * 256 + u64::from(device) * 8 + u64::from(function)
    }

    /// The state that the list of the root has for it.
    fn state(self) -> DeviceState {
        let info = registry::describe(self.index).expect("a known function");
        DeviceState::from_raw(info.state.into()).expect("a known state")
    }

    /// Lets everything run until the function has this state.
    fn settles_as(self, state: DeviceState) -> bool {
        settles(|| self.state() == state)
    }
}

/// The two disks that no driver owns.
#[derive(Clone, Copy)]
struct Disks {
    modern: Place,
    transitional: Place,
}

impl Disks {
    fn find() -> Self {
        Self {
            modern: Place::find("the modern disk behind a port", |function| {
                function.address.bus != 0
                    && (function.vendor_id, function.device_id)
                        == (VIRTIO_VENDOR, VIRTIO_BLK_MODERN)
            }),
            transitional: Place::find("the disk with an I/O BAR", |function| {
                (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_TRANSITIONAL)
            }),
        }
    }

    fn states(self) -> [DeviceState; 2] {
        [self.modern, self.transitional].map(Place::state)
    }
}

/// A hook of the reset that is on until this is dropped.
struct Hooked(&'static AtomicBool);

impl Hooked {
    fn on(hook: &'static AtomicBool) -> Self {
        hook.store(true, Ordering::Relaxed);
        Self(hook)
    }
}

impl Drop for Hooked {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// The kernel's handle to a devices root, which no other image has.
struct Root(Handle);

impl Root {
    fn new() -> Self {
        Self(with_objects(|arena, kernel| {
            let id = arena.insert(Object::DevicesRoot).expect("an object");
            let access = Access::new(ObjectKind::DevicesRoot, ROOT_RIGHTS);
            kernel.insert(access, id).expect("a handle")
        }))
    }

    /// A program for this ABI version, with its handle to the root.
    fn program(&self) -> (Proxy, Handle) {
        let (p, handles) = Proxy::for_version(version::CURRENT, &[(self.0, ROOT_RIGHTS)]);
        (p, *handles.first().expect("one handle"))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        process::close(self.0).expect("close the root");
    }
}

fn handle(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("a 32-bit handle"))
}

fn assign(p: &mut Proxy, root: Handle, number: u64) -> Result<Handle, AxiomError> {
    p.call(syscall::DEVICE_ASSIGN, [raw(root), number, 0, 0, 0])
        .map(handle)
}

fn wait_args(device: Handle, deadline: u64) -> [u64; 5] {
    [raw(device), deadline, 0, 0, 0]
}

/// The arguments of an `object_wait` until the device has settled.
fn settled_args(device: Handle, deadline: u64) -> [u64; 5] {
    [
        raw(device),
        Conditions::SETTLED.bits().into(),
        deadline,
        0,
        0,
    ]
}

fn wait(p: &mut Proxy, device: Handle, deadline: u64) -> Result<DeviceState, AxiomError> {
    p.call(syscall::DEVICE_WAIT, wait_args(device, deadline))
        .map(|state| DeviceState::from_raw(state).expect("a known state"))
}

fn info(p: &mut Proxy, source: Handle, index: u32) -> Result<DeviceInfo, AxiomError> {
    p.call(
        syscall::DEVICE_INFO,
        [raw(source), u64::from(index), DATA, 0, 0],
    )?;
    let mut record = [0; DeviceInfo::SIZE];
    p.read(DATA, &mut record);
    Ok(DeviceInfo::decode(&record))
}

/// The state that a handle to the device has.
fn state(p: &mut Proxy, device: Handle) -> DeviceState {
    let info = info(p, device, 0).expect("device_info");
    DeviceState::from_raw(info.state.into()).expect("a known state")
}

/// Every right except `without`.
fn device_rights_without(without: Rights) -> Rights {
    let kept = abi::device::RIGHTS.bits() & !without.bits();
    Rights::from_bits(kept).expect("known rights")
}

/// Makes the caller's process the driver.
fn start(p: &mut Proxy, device: Handle) -> Result<u64, AxiomError> {
    p.call(syscall::DEVICE_START, [raw(device), 0, 0, 0, 0])
}

fn stop(p: &mut Proxy, device: Handle) -> Result<u64, AxiomError> {
    p.call(syscall::DEVICE_STOP, [raw(device), 0, 0, 0, 0])
}

/// Assigns the device and starts it once it is ready.
fn drive(p: &mut Proxy, list: Handle, place: Place) -> Handle {
    let device = assign(p, list, place.number()).expect("device_assign");
    let ready = wait(p, device, abi::channel::FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the first reset");
    assert_eq!(start(p, device), Ok(0), "device_start");
    device
}

/// Gives another process a handle to the object behind `device`.
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-negative",
    feature = "test-udev-reset",
    feature = "test-udev-set",
    feature = "test-udev-stop"
))]
fn share(p: &Proxy, (device, rights): (Handle, Rights), other: &Proxy) -> Handle {
    let [from, to] =
        [p, other].map(|proxy| process::object_id(proxy.process()).expect("its process"));
    let shared = with_objects(|arena, _| {
        process::with_handles(arena, from, |arena, source| {
            let found = source.attenuate(device, rights)?;
            if from == to {
                return crate::objects::delegate_resolved(arena, found, source);
            }
            process::with_admitted_handles(arena, to, |arena, target| {
                crate::objects::delegate_resolved(arena, found, target)
            })
        })
    });
    shared.expect("a copy of the handle")
}
