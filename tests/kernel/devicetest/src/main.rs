//! `devicetest`: an ordinary program that uses a device through the runtime.
//!
//! Slot 0 is the console, and slot 1 the devices root. The argument is the
//! number of a device that nobody owns. The program has it twice: it stops the
//! first use, and ends in the middle of the second one. It exits with 0, or
//! prints what went wrong and exits with 1.

#![no_std]
#![no_main]

use core::fmt::{self, Debug, Formatter};

use user_runtime::abi::AxiomError;
use user_runtime::abi::device::{CONFIG_SIZE, DeviceInfo, DeviceState};
use user_runtime::{
    Deadline, Out, OwnedHandle, Start, device_assign, device_config_read, device_info,
    device_start, device_stop, device_wait, println,
};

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
    let number = start.args().and_then(|number| number.parse().ok());
    let number = number.ok_or(Failure::NoDevice)?;
    let listed = find(&root, number)?;
    check("the free device", listed.state, DeviceState::Free as u32)?;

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

    step("device_stop", device_stop(&device))?;
    let ended = step("device_wait", device_wait(&device, Deadline::NEVER))?;
    check("the teardown", ended, DeviceState::Ended)?;
    let refused = device_config_read(&device, 0, 0, 4);
    check("a read after the end", refused, Err(AxiomError::NotFound))?;

    let device = step("device_assign", device_assign(&root, number))?;
    step("device_wait", device_wait(&device, Deadline::NEVER))?;
    step("device_start", device_start(&device))?;
    // The end of the program stops the device, not a close of this handle.
    core::mem::forget(device);
    Ok(())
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
