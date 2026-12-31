//! `devicetest`: an ordinary program that uses a device through the runtime.
//!
//! Slot 0 is the console, and slot 1 the devices root. The argument is the
//! number of a VirtIO disk that nobody owns. The program has it twice: it stops the
//! first use, and ends in the middle of the second one, with the registers of the
//! disk still mapped. It exits with 0, or prints what went wrong and exits with 1.
//!
//! With memory in slot 2, it reads the disk into that memory ([`disk`]). One page is enough
//! for a sector in both uses. With a page for a report in slot 3 as well, it has the disk
//! once, starts a read that the disk does not finish, and waits for it until it is killed.
//!
//! With one page and "set" behind the number, it has the disk once and waits for
//! everything in one wait set ([`set`]).

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "a register is volatile memory outside Rust")]

mod disk;
mod set;

use core::fmt::{self, Debug, Formatter};
use core::ptr;

use user_runtime::abi::device::{CONFIG_SIZE, DeviceInfo, DeviceState};
use user_runtime::abi::memory::{KIND_DEVICE, MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Rights, user};
use user_runtime::memory::{self, AddressSpace};
use user_runtime::{
    Deadline, Out, OwnedHandle, Start, close_quietly, device_assign, device_config_read,
    device_info, device_memory, device_ports, device_start, device_stop, device_wait, port_read,
    println,
};
use virtio_core::Regions;

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };

    match drive(start) {
        Ok(()) => 0,
        Err(failure) => {
            println!(Out(console), "devicetest: {:?}", failure);
            1
        }
    }
}

/// A step of the program and what it found.
enum Failure {
    NoDevice,
    Call(&'static str, AxiomError),
    Different(&'static str),
}

impl Debug for Failure {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDevice => f.write_str("no root, no number, or no such device"),
            Self::Call(step, error) => write!(f, "{step}: {error:?}"),
            Self::Different(step) => write!(f, "{step} has another result"),
        }
    }
}

fn step<T>(name: &'static str, result: Result<T, AxiomError>) -> Result<T, Failure> {
    result.map_err(|error| Failure::Call(name, error))
}

fn check<T: PartialEq>(name: &'static str, found: T, wanted: T) -> Result<(), Failure> {
    if found == wanted {
        return Ok(());
    }
    Err(Failure::Different(name))
}

fn drive(start: &Start) -> Result<(), Failure> {
    let root = start.handle(1).ok_or(Failure::NoDevice)?;
    let root = OwnedHandle::adopt(root);
    let mut args = start.args().unwrap_or("").split(' ');
    let number = args.next().and_then(|number| number.parse().ok());
    let is_set = args.next() == Some("set");
    let number: u64 = number.ok_or(Failure::NoDevice)?;
    let listed = find(&root, number)?;
    check("the free device", listed.state, DeviceState::Free as u32)?;
    match [2, 3].map(|slot| start.handle(slot).map(OwnedHandle::adopt)) {
        [Some(memory), None] if is_set => return set::drive(&root, number, memory),
        [Some(memory), None] => return disk::drive(&root, number, memory),
        [Some(memory), Some(report)] => {
            return disk::wait_in_read(&root, number, (memory, report));
        }
        [None, _] => {}
    }

    let device = step("device_assign", device_assign(&root, number))?;
    let refused = device_config_read(&device, 0, 0, 4);
    check(
        "a read before the start",
        refused,
        Err(AxiomError::NotFound),
    )?;
    let ready = step("device_wait", device_wait(&device, Deadline::NEVER))?;
    check("the first reset", ready, DeviceState::Ready)?;
    step("device_start", device_start(&device))?;
    let again = device_start(&device);
    check("a second start", again, Err(AxiomError::AlreadyExists))?;
    let info = step("device_info", device_info(&device, 0))?;
    check(
        "the running device",
        info.state,
        DeviceState::Running as u32,
    )?;
    fields(&device, &info)?;
    check(
        "no I/O BAR with that index",
        device_ports(&device, u32::MAX),
        Err(AxiomError::NotFound),
    )?;
    check(
        "port_read requires a mediated set",
        port_read(&device, 0),
        Err(AxiomError::WrongKind),
    )?;

    let registers = Registers::map(&device)?;
    registers.use_them()?;

    step("device_stop", device_stop(&device))?;
    let ended = step("device_wait", device_wait(&device, Deadline::NEVER))?;
    check("the teardown", ended, DeviceState::Ended)?;
    let refused = device_config_read(&device, 0, 0, 4);
    check("a read after the end", refused, Err(AxiomError::NotFound))?;

    let device = step("device_assign", device_assign(&root, number))?;
    step("device_wait", device_wait(&device, Deadline::NEVER))?;
    step("device_start", device_start(&device))?;
    let registers = Registers::map(&device)?;
    registers.use_them()?;
    // The end of the program stops the device, not a close of this handle.
    core::mem::forget(device);
    Ok(())
}

/// The registers of a VirtIO disk, mapped until the device is stopped. The ones that
/// every VirtIO device has come first.
struct Registers(*mut u32);

impl Registers {
    /// The BAR of a VirtIO disk in QEMU that starts with these registers.
    const BAR: u32 = 4;
    const LENGTH: u64 = 4 * user::PAGE_SIZE;
    /// Places of registers of 32 bits.
    const FEATURE_GROUP: usize = 0;
    const FEATURES: usize = 1;
    /// The bit of group 1 that says "a device of version 1 or later".
    const VERSION_1: u32 = 1;

    fn map(device: &OwnedHandle) -> Result<Self, Failure> {
        let rights = Rights::READ | Rights::WRITE;
        let object = step(
            "device_memory",
            device_memory(device, Self::BAR, 0, Self::LENGTH, rights),
        )?;
        let object = step("the handle", object.into_handle())?;
        let info = step("memory_info", memory::info(object))?;
        check("the kind of the memory", info.kind, KIND_DEVICE)?;
        let beyond = device_memory(device, Self::BAR, 1 << 32, Self::LENGTH, rights);
        check(
            "registers past the end",
            beyond.err(),
            Some(AxiomError::InvalidArgument),
        )?;

        let request = MapRequest {
            object: object.to_raw().into(),
            length: Self::LENGTH,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            ..MapRequest::default()
        };
        let space = step("address_space_self", AddressSpace::own())?;
        let address = step("address_space_map", space.map(&request))?;
        // The mapping needs no handle.
        close_quietly(object);
        let address = usize::try_from(address).unwrap_or(0);
        Ok(Self(ptr::with_exposed_provenance_mut(address)))
    }

    /// The parts that a driver uses, where QEMU has them: a page each, for the common
    /// registers, the interrupt status, those of the disk, and the notifications.
    fn regions(&self) -> Regions<Part> {
        let part = |page: usize| Part(self.0.wrapping_byte_add(page * PAGE).cast());
        Regions {
            common: part(0),
            device: part(2),
            notify: part(3),
            notify_multiplier: 4,
        }
    }

    /// Finds the feature that every new device has, and that a register keeps what
    /// the program writes.
    fn use_them(&self) -> Result<(), Failure> {
        for group in [0, 1] {
            self.write(Self::FEATURE_GROUP, group);
            check("a register", self.read(Self::FEATURE_GROUP), group)?;
        }
        let features = self.read(Self::FEATURES) & Self::VERSION_1;
        check("the features", features, Self::VERSION_1)
    }

    fn read(&self, register: usize) -> u32 {
        // SAFETY: the page is mapped until the device is stopped, and `register` is
        // one of the two at its start.
        let register = unsafe { self.0.add(register) };
        // SAFETY: as above. A read of either one changes nothing.
        unsafe { register.read_volatile() }
    }

    fn write(&self, register: usize, value: u32) {
        // SAFETY: as in `read`.
        let register = unsafe { self.0.add(register) };
        // SAFETY: as in `read`. The group of features changes nothing but what the
        // register after it shows.
        unsafe { register.write_volatile(value) }
    }
}

const PAGE: usize = virtio_core::PAGE_SIZE;

/// One page of the registers.
struct Part(*mut u8);

impl Part {
    fn at<T>(&self, offset: usize) -> *mut T {
        assert!(
            offset + size_of::<T>() <= PAGE,
            "a register outside its page"
        );
        self.0.wrapping_byte_add(offset).cast()
    }

    fn read<T>(&self, offset: usize) -> T {
        let register: *mut T = self.at(offset);
        // SAFETY: the page is mapped until the device is stopped, `offset` is in it, and
        // the driver code names registers at multiples of their size.
        unsafe { register.read_volatile() }
    }

    fn write<T>(&self, offset: usize, value: T) {
        let register: *mut T = self.at(offset);
        // SAFETY: as in `read`. What a write does to the memory of the program is up to
        // the queue, whose page belongs to the disk.
        unsafe { register.write_volatile(value) }
    }
}

impl virtio_core::Registers for Part {
    fn read8(&self, offset: usize) -> u8 {
        self.read(offset)
    }

    fn read16(&self, offset: usize) -> u16 {
        self.read(offset)
    }

    fn read32(&self, offset: usize) -> u32 {
        self.read(offset)
    }

    fn write8(&self, offset: usize, value: u8) {
        self.write(offset, value);
    }

    fn write16(&self, offset: usize, value: u16) {
        self.write(offset, value);
    }

    fn write32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }

    fn size(&self) -> usize {
        PAGE
    }
}

/// The record of the device with this number in the list of the root.
fn find(root: &OwnedHandle, number: u64) -> Result<DeviceInfo, Failure> {
    for index in 0.. {
        match device_info(root, index) {
            Ok(info) if info.number == number => return Ok(info),
            Ok(_) => {}
            Err(AxiomError::NotFound) => break,
            Err(error) => return Err(Failure::Call("the list", error)),
        }
    }
    Err(Failure::NoDevice)
}

/// Compares configuration space with the record, in every width.
fn fields(device: &OwnedHandle, info: &DeviceInfo) -> Result<(), Failure> {
    let vendor = step("a read of 2 bytes", device_config_read(device, 0, 0, 2))?;
    let both = step("a read of 4 bytes", device_config_read(device, 0, 0, 4))?;
    let class = step("a read of 1 byte", device_config_read(device, 0, 0xb, 1))?;
    check("the vendor", vendor, u32::from(info.vendor))?;
    let wanted = u32::from(info.device) << 16 | u32::from(info.vendor);
    check("the vendor and the device", both, wanted)?;
    check("the class", class, info.class >> 24)?;

    let outside = device_config_read(device, 0, CONFIG_SIZE, 4);
    check(
        "a read past the end",
        outside,
        Err(AxiomError::InvalidArgument),
    )?;
    let other = device_config_read(device, 1, 0, 4);
    check("another function", other, Err(AxiomError::NotFound))
}
