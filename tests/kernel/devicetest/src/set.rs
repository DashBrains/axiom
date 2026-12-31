//! The driver of [`super::disk`] as a service would have it: one wait set for the device,
//! its interrupt, a channel, and a timer.

use core::time::Duration;

use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::device::DeviceState;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{
    Deadline, Event, Interest, OwnedHandle, Timer, WaitSet, channel_create, channel_receive,
    channel_send, device_assign, device_start, device_stop, device_wait, interrupt_create,
    interrupt_wait,
};
use virtio_core::{Buffer, DmaPage};

use super::disk::{DATA, Disk, ENTRY, PATIENCE, SECTOR, SECTOR_SIZE, map, pin};
use super::{Failure, Registers, check, step};

/// Reads of the sector, and messages in the channel.
const JOBS: u64 = 5;
/// Times that the timer has to be due.
const TIMES: u64 = 3;
const PERIOD: Duration = Duration::from_millis(10);

const DEVICE: u64 = 1;
const INTERRUPT: u64 = 2;
const CHANNEL: u64 = 3;
const TIMER: u64 = 4;

/// Watches the device until it has settled once.
const SETTLED: Interest = Interest {
    key: DEVICE,
    conditions: Some(Conditions::SETTLED),
    is_once: true,
};

const fn readable(key: u64) -> Interest {
    Interest {
        key,
        conditions: Some(Conditions::READABLE),
        is_once: false,
    }
}

pub(super) fn drive(root: &OwnedHandle, number: u64, memory: OwnedHandle) -> Result<(), Failure> {
    let virt = map(&memory, 1)?;
    let set = step("a set", WaitSet::new(4))?;
    let device = step("device_assign", device_assign(root, number))?;
    let of_device = step("add the device", set.add(handle(&device)?, SETTLED))?;
    let mut events = [Event::default(); 4];
    let ready = step("the first reset", set.wait(&mut events, patience()))?;
    let is_device = ready.iter().map(Event::key).eq([DEVICE]);
    check("the event of the device", is_device, true)?;
    let state = device_wait(&device, Deadline::PASSED);
    check("the first reset", state, Ok(DeviceState::Ready))?;
    step("device_start", device_start(&device))?;

    let interrupt = step("interrupt_create", interrupt_create(&device, ENTRY.into()))?;
    let of_interrupt = step(
        "add the interrupt",
        set.add(handle(&interrupt)?, readable(INTERRUPT)),
    )?;
    let blocked = interrupt_wait(&interrupt, 0, Deadline::NEVER);
    check("a wait beside the entry", blocked, Err(AxiomError::Busy))?;
    let mut address = [0];
    pin(&device, &memory, &mut address)?;
    let [phys] = address;
    let registers = Registers::map(&device)?;
    let mut disk = Disk::set_up(&registers, DmaPage { virt, phys })?;
    let sector = Buffer {
        addr: phys + DATA as u64,
        len: SECTOR_SIZE,
        device_writes: true,
    };
    let timer = serve(&set, &interrupt, (&mut disk, sector))?;

    step("remove the timer", set.remove_timer(timer))?;
    step("device_stop", device_stop(&device))?;
    step("watch the device", set.change(of_device, SETTLED))?;
    let mut was_told = false;
    let mut has_settled = false;
    while !has_settled {
        for event in step("the end", set.wait(&mut events, patience()))? {
            match event.key() {
                INTERRUPT => {
                    check("the count after the stop", event.deliveries(), 0)?;
                    check("a second event of the end", was_told, false)?;
                    was_told = true;
                    // Else every wait returns at once until the reset is over.
                    step("remove the interrupt", set.remove(of_interrupt))?;
                }
                DEVICE => has_settled = true,
                _ => return Err(Failure::Different("the events of the end")),
            }
        }
    }
    check("the interrupt at the end", was_told, true)?;
    let state = device_wait(&device, Deadline::PASSED);
    check("the teardown", state, Ok(DeviceState::Ended))
}

/// Reads the sector and takes the messages, and lets the timer run beside that.
fn serve(
    set: &WaitSet,
    interrupt: &OwnedHandle,
    (disk, sector): (&mut Disk, Buffer),
) -> Result<user_runtime::TimerEntry, Failure> {
    let (near, far) = step("channel_create", channel_create(8, 0))?;
    step(
        "add the channel",
        set.add(handle(&near)?, readable(CHANNEL)),
    )?;
    let timer = Timer {
        key: TIMER,
        first: Deadline::after(PERIOD),
        period: PERIOD,
    };
    let timer = step("add the timer", set.add_timer(timer))?;

    let (mut seen, mut heard, mut times) = (0, 0, 0);
    disk.begin_read(SECTOR, &[sector])?;
    step("channel_send", channel_send(&far, &[0], &mut []))?;
    let mut events = [Event::default(); 4];
    while seen < JOBS || heard < JOBS || times < TIMES {
        for event in step("wait", set.wait(&mut events, patience()))? {
            match event.key() {
                INTERRUPT => {
                    seen += 1;
                    check("the count of the event", event.deliveries(), seen)?;
                    disk.end_read()?;
                    disk.check_sector()?;
                    let more = interrupt_wait(interrupt, seen, Deadline::PASSED);
                    check("the acknowledgment", more, Err(AxiomError::TimedOut))?;
                    if seen < JOBS {
                        disk.begin_read(SECTOR, &[sector])?;
                        step("channel_send", channel_send(&far, &[0], &mut []))?;
                    }
                }
                CHANNEL => {
                    step("channel_receive", channel_receive(&near, &mut [0], &mut []))?;
                    heard += 1;
                }
                TIMER => {
                    check("no count of an interrupt", event.deliveries(), 0)?;
                    times += event.times_due().unwrap_or(0);
                }
                _ => return Err(Failure::Different("the key of an event")),
            }
        }
    }
    Ok(timer)
}

/// Far more than anything here takes, so a lost event ends the program.
fn patience() -> Deadline {
    Deadline::after(PATIENCE)
}

fn handle(owner: &OwnedHandle) -> Result<Handle, Failure> {
    step("a handle", owner.as_handle())
}
