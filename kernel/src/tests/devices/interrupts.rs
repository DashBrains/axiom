//! `test-udev-blk`: the driver of a disk takes its interrupts (ADR 0060).
//!
//! - **Waits:** a delivery ends a wait, also one that comes before the wait, or between
//!   its look at the count and its registration.
//! - **The mask:** a source that nobody acknowledges stops at the second delivery. The
//!   case compares what the handler believes with the table of the disk.
//! - **One entry** used again and again, by one driver and by the next one.
//! - **The end of a use:** everything is off when the call returns, a wait ends, and the
//!   vectors come back only when no message is on its way to the CPU.
//! - **A program** that reads a sector and sleeps until the disk is done.
//!
//! The program that is the driver only waits. The kernel's own code for the disk hands it
//! the reads, because a program cannot name memory to a device yet. The disk sends the
//! interrupts in both cases. A hook sends the other messages from the CPU to itself.

use core::sync::atomic::Ordering;

use abi::channel::FOREVER;
use abi::device::{DeviceState, RIGHTS, ROOT_RIGHTS};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, Rights, syscall};

use super::disk::{
    SECTOR, activity, device_objects, physical, settled, spare_disk, takes_messages,
};
use super::{Disks, Hooked, IN_USE, Place, Root, drive, handle, share, state, stop, wait};
use crate::arch::{self, InterruptSource};
use crate::devices::block::SpareDisk;
use crate::devices::registry;
use crate::devices::reset::hooks::{
    BEFORE_RELEASE, Event, HIDE_CONFIRMATION, HOLD, INTO_UNMASK, take_events,
};
use crate::memory;
use crate::memory::mmio::{self, MmioRegion};
use crate::objects;
use crate::scheduler::{Block, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::{arm, registrations, resources, settles, waits_in, warm_up};
use crate::tests::mem_client::{Client, PAGE, RW, read_write};
use crate::tests::proxy::{Proxy, raw};

const GONE: AxiomError = AxiomError::NotFound;
const LATE: AxiomError = AxiomError::TimedOut;
/// The entry of the table that the disk uses. The first one would hide an index that gets
/// lost.
pub(super) const ENTRY: u16 = 1;
/// Deliveries without an acknowledgment at which a source stops.
pub(super) const LIMIT: u64 = 2;
/// Times that a driver opens one entry. There are fewer vectors.
const REOPENED: usize = 200;
/// Uses in a row that end in different ways.
const ROUNDS: usize = 12;
/// The command bits of a disk in its teardown, before the reset.
const ANSWERS_ONLY: u32 = pci::COMMAND_MEMORY as u32;

pub(in crate::tests) fn run() {
    let mut c = Checks::new("udev-blk");
    warm_up();
    let disks = Disks::find();
    let mut disk = Disk::new(disks.modern);
    // The first assignment maps the table for good.
    drop(Use::begin(&Root::new(), &mut disk));
    assert!(disks.modern.settles_as(DeviceState::Free), "it ends");
    let baseline = resources();
    let kept = (arch::bound_vectors(), mapped_pages());

    for (name, group) in [
        ("a wait leaves nothing", waits as fn(&mut Checks, &mut Disk)),
        ("nor does a source that nobody acknowledges", storm),
        ("nor do messages in an unmask", inside_unmask),
        ("nor does an entry that is opened again", reopened),
        ("nor does the entry of the next driver", next_driver),
        ("nor do ends beside a wait", ended_waits),
        ("nor does a message at the release", late_message),
        ("nor does a device that was stuck", stuck),
        ("nor do many uses in a row", rounds),
        ("nor does the program", program),
    ] {
        group(&mut c, &mut disk);
        settled(&mut c, disks, &baseline, name);
        c.check("and every vector is back, and no page of a device was mapped again")
            .equals((arch::bound_vectors(), mapped_pages()), kept);
    }
    c.finish();
}

/// Pages in the kernel's window for device memory.
pub(super) fn mapped_pages() -> u64 {
    memory::stats().expect("memory stats").mmio_pages
}

/// The disk behind the kernel's driver, and the registers that tie it to an entry.
pub(super) struct Disk {
    pub(super) place: Place,
    spare: SpareDisk,
    registers: MmioRegion,
}

impl Disk {
    pub(super) fn new(place: Place) -> Self {
        let spare = spare_disk(place);
        let registers = mmio::map(physical(place), PAGE)
            .ok()
            .and_then(|page| page.region(0, 64))
            .expect("the registers of the disk");
        Self {
            place,
            spare,
            registers,
        }
    }

    /// Sets the disk up, whose queue sends its messages through [`ENTRY`]. The device is
    /// running.
    pub(super) fn set_up(&mut self) {
        const QUEUE_SELECT: usize = 22;
        const QUEUE_ENTRY: usize = 26;
        self.spare.reinitialize().expect("set the disk up");
        self.registers.write16(QUEUE_SELECT, 0);
        self.registers.write16(QUEUE_ENTRY, ENTRY);
        let entry = self.registers.read16(QUEUE_ENTRY);
        assert_eq!(entry, ENTRY, "the disk takes the entry");
    }

    /// Reads a sector and looks at the queue until that is over.
    pub(super) fn read(&mut self) {
        let mut buffer = [0; virtio_blk::SECTOR_SIZE];
        self.spare.read(SECTOR, &mut buffer).expect("read a sector");
    }

    /// The same, and lets everything run until `source` has counted `count` messages. The
    /// disk sends its message after it has finished the read.
    pub(super) fn read_until(&mut self, source: InterruptSource, count: u64) {
        self.read();
        let has_come = settles(|| source.deliveries() >= count);
        assert!(has_come, "the disk sends message {count}");
    }

    /// Stops the source, which has a new count, with two messages of the disk.
    pub(super) fn stop_source(&mut self, source: InterruptSource) {
        for count in 1..=LIMIT {
            self.read_until(source, count);
        }
    }

    /// The source behind the entry, and what it is masked for: the handler, and the disk.
    pub(super) fn source(&self) -> (InterruptSource, [bool; 2]) {
        let (source, in_table) =
            registry::interrupt_entry(self.place.address, ENTRY).expect("an entry with a vector");
        (source, [source.is_masked(), in_table])
    }
}

/// A program that drives the disk and has the interrupt of its queue.
pub(super) struct Use {
    pub(super) p: Proxy,
    /// Its handle to the devices root.
    pub(super) list: Handle,
    pub(super) device: Handle,
    pub(super) interrupt: Handle,
    pub(super) source: InterruptSource,
}

impl Use {
    pub(super) fn begin(root: &Root, disk: &mut Disk) -> Self {
        let (mut p, list) = root.program();
        let device = drive(&mut p, list, disk.place);
        let interrupt = create(&mut p, device).expect("interrupt_create");
        disk.set_up();
        let (source, _) = disk.source();
        Self {
            p,
            list,
            device,
            interrupt,
            source,
        }
    }

    pub(super) fn wait(&mut self, seen: u64, deadline: u64) -> Result<u64, AxiomError> {
        let args = wait_args(self.interrupt, seen, deadline);
        self.p.call(syscall::INTERRUPT_WAIT, args)
    }

    /// Lets the program wait until its thread is parked.
    pub(super) fn park(&mut self, seen: u64) {
        let args = wait_args(self.interrupt, seen, FOREVER);
        self.p.post(syscall::INTERRUPT_WAIT, args);
        assert!(waits_in(self.p.slot(), is_wait), "the driver waits");
    }

    /// The result of that wait, which something has to end.
    pub(super) fn woken(&mut self) -> Result<u64, AxiomError> {
        assert!(settles(|| self.p.is_done()), "the wait ends");
        self.p.finish()
    }
}

pub(super) fn create(p: &mut Proxy, device: Handle) -> Result<Handle, AxiomError> {
    let args = [raw(device), ENTRY.into(), 0, 0, 0];
    p.call(syscall::INTERRUPT_CREATE, args).map(handle)
}

fn wait_args(interrupt: Handle, seen: u64, deadline: u64) -> [u64; 5] {
    [raw(interrupt), seen, deadline, 0, 0]
}

fn is_wait(block: Block) -> bool {
    matches!(block, Block::Interrupt { .. })
}

fn waits(c: &mut Checks, disk: &mut Disk) {
    let mut user = Use::begin(&Root::new(), disk);
    let source = user.source;
    c.check("a new interrupt has counted nothing and is not masked")
        .equals((source.deliveries(), disk.source().1), (0, [false; 2]));

    user.park(0);
    c.check("the thread of the driver is registered")
        .equals(registrations(), 1);
    disk.read();
    c.check("a read of the disk wakes it")
        .equals((user.woken(), registrations()), (Ok(1), 0));

    disk.read_until(source, 2);
    c.check("a message without an acknowledgment of the first one stops the source")
        .equals(disk.source().1, [true; 2]);
    c.check("a message from before the wait ends it at once, and the mask stays")
        .equals((user.wait(1, FOREVER), disk.source().1), (Ok(2), [true; 2]));
    c.check("the number counts also after the deadline")
        .equals(user.wait(1, 0), Ok(2));
    c.check("a wait with the last number times out, and has acknowledged")
        .equals(
            (user.wait(2, 0), source.deliveries(), disk.source().1),
            (Err(LATE), 2, [false; 2]),
        );

    arm(1, move || arch::testing::send_message(source));
    user.p.post(
        syscall::INTERRUPT_WAIT,
        wait_args(user.interrupt, 2, FOREVER),
    );
    c.check("a message between the look at the count and the park ends the wait")
        .equals((user.woken(), registrations()), (Ok(3), 0));
    user.park(3);
    disk.read();
    c.check("the next one comes from the disk again")
        .equals(user.woken(), Ok(4));
}

fn storm(c: &mut Checks, disk: &mut Disk) {
    const READS: u64 = 100;
    let root = Root::new();
    let (mut other, _) = root.program();
    let mut user = Use::begin(&root, disk);
    let source = user.source;

    disk.stop_source(source);
    for _ in LIMIT..READS {
        disk.read();
    }
    c.check("the driver reads 100 times without a wait, and the count stops at 2")
        .equals((source.deliveries(), disk.source().1), (LIMIT, [true; 2]));
    let before = clock::ticks();
    let later = settles(|| clock::ticks() >= before + 3);
    c.check("another program and the clock go on").equals(
        (other.call(syscall::TICKS, [0; 5]).is_ok(), later),
        (true, true),
    );

    c.check("one wait with the count gets the message that the disk has kept")
        .equals(
            (user.wait(LIMIT, FOREVER), disk.source().1),
            (Ok(LIMIT + 1), [false; 2]),
        );
    user.park(LIMIT + 1);
    disk.read();
    c.check("and the disk wakes the driver again")
        .equals(user.woken(), Ok(LIMIT + 2));
}

fn inside_unmask(c: &mut Checks, disk: &mut Disk) {
    let mut user = Use::begin(&Root::new(), disk);
    let source = user.source;
    disk.stop_source(source);

    let hook = Hooked::on(&INTO_UNMASK);
    let result = user.wait(LIMIT, 0);
    let was_used = !INTO_UNMASK.load(Ordering::Relaxed);
    drop(hook);
    // The CPU keeps one of the two messages, because it takes none of them in the call.
    c.check("two messages between the flag and the mask word come after both")
        .equals(
            (was_used, result, source.deliveries(), disk.source().1),
            (true, Err(LATE), LIMIT + 1, [false; 2]),
        );
    disk.read_until(source, LIMIT + 2);
    for _ in 0..20 {
        disk.read();
    }
    c.check("a source that nobody acknowledges stops again")
        .equals(
            (source.deliveries(), disk.source().1),
            (LIMIT + 2, [true; 2]),
        );
}

fn reopened(c: &mut Checks, disk: &mut Disk) {
    let mut user = Use::begin(&Root::new(), disk);
    let vectors = arch::bound_vectors();
    let mut stopped = 0;
    let mut closed = 0;
    for round in 0..REOPENED {
        disk.stop_source(user.source);
        stopped += usize::from(disk.source() == (user.source, [true; 2]));
        // The next user finds neither an acknowledgment nor a mask of this one.
        if round % 2 == 0 {
            assert_eq!(user.wait(LIMIT, 0), Err(LATE), "it acknowledges");
        }
        user.p.close(user.interrupt).expect("close");
        closed += usize::from(disk.source() == (user.source, [true; 2]));
        user.interrupt = create(&mut user.p, user.device).expect("interrupt_create");
        assert_eq!(user.source.deliveries(), 0, "a new count");
    }
    c.check("an entry opened 200 times delivers and stops each time")
        .equals((stopped, closed), (REOPENED, REOPENED));
    c.check("always with one vector")
        .equals(arch::bound_vectors(), vectors);

    disk.read_until(user.source, 1);
    c.check("the source is not masked")
        .equals(disk.source().1, [false; 2]);
    user.p.close(user.interrupt).expect("close");
    disk.read();
    disk.read();
    c.check("a close masks it, and the reads after that are not counted")
        .equals((user.source.deliveries(), disk.source().1), (1, [true; 2]));
    c.check("the device runs without its interrupt")
        .equals(state(&mut user.p, user.device), DeviceState::Running);
}

fn next_driver(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut old = Use::begin(&root, disk);
    disk.read_until(old.source, 1);
    stop(&mut old.p, old.device).expect("device_stop");
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    arch::testing::send_message(old.source);
    let later = settles(|| old.source.deliveries() == 2);
    c.check("a late message to a vector that is free only counts")
        .equals(later, true);

    let mut next = Use::begin(&root, disk);
    c.check("the next driver of the entry gets another vector and a new count")
        .equals(
            (next.source == old.source, next.source.deliveries()),
            (false, 0),
        );
    arch::testing::send_message(old.source);
    assert!(settles(|| old.source.deliveries() == 3), "it comes");
    c.check("and no message of the use before")
        .equals(next.wait(0, 0), Err(LATE));
    c.check("the old driver cannot wait any more")
        .equals(old.wait(0, FOREVER), Err(GONE));

    old.p.close(old.interrupt).expect("close");
    old.p.close(old.device).expect("close");
    c.check("its last handles leave the entry of the next one alone")
        .equals(disk.source(), (next.source, [false; 2]));
    next.park(0);
    disk.read();
    c.check("which still delivers").equals(next.woken(), Ok(1));
}

fn ended_waits(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut user = Use::begin(&root, disk);
    let mut sibling = user.p.sibling();
    user.park(0);
    let args = wait_args(user.interrupt, 0, FOREVER);
    c.check("a second thread cannot wait for the interrupt")
        .equals(
            sibling.call(syscall::INTERRUPT_WAIT, args),
            Err(AxiomError::Busy),
        );
    sibling
        .call(syscall::CLOSE, [raw(user.interrupt), 0, 0, 0, 0])
        .expect("close");
    c.check("a close beside the wait ends it")
        .equals(user.woken(), Err(AxiomError::InvalidHandle));

    user.interrupt = create(&mut user.p, user.device).expect("interrupt_create");
    let (mut other, _) = root.program();
    let copy = share(&user.p, (user.device, RIGHTS), &other);
    user.park(0);
    let before = (activity(disk.place), takes_messages(disk.place));
    let held = Hooked::on(&HOLD);
    stop(&mut other, copy).expect("device_stop");
    c.check("bus mastering and the messages are on in the use and off after the stop")
        .equals(
            (before, (activity(disk.place), takes_messages(disk.place))),
            ((IN_USE.into(), true), (ANSWERS_ONLY, false)),
        );
    c.check("a stop by another process ends the wait before the reset")
        .equals(
            (user.woken(), registrations(), disk.place.state()),
            (Err(GONE), 0, DeviceState::Stopping),
        );
    for count in 1..=LIMIT {
        arch::testing::send_message(user.source);
        assert!(settles(|| user.source.deliveries() == count), "it comes");
    }
    c.check("messages after the stop are only counted, and their vector is not free")
        .equals(
            (user.wait(0, FOREVER), disk.source()),
            (Err(GONE), (user.source, [false, true])),
        );
    drop(held);
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    // Nobody else wakes the driver then, because the close is one of another process.
    let mut user = Use::begin(&root, disk);
    let last = share(&user.p, (user.device, RIGHTS), &other);
    user.p.close(user.device).expect("close");
    user.park(0);
    other.close(last).expect("close");
    c.check("the last device handle goes in another process, which ends the wait")
        .equals((user.woken(), registrations()), (Err(GONE), 0));
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    // The driver ends in its wait.
    let mut user = Use::begin(&root, disk);
    user.park(0);
    let id = crate::process::object_id(user.p.process()).expect("its process");
    crate::tests::hooks::exit_beside(id, 7);
    c.check("a driver can end while it waits")
        .equals(disk.place.settles_as(DeviceState::Free), true);
}

/// The events of a teardown, with those of its vectors.
fn trace(of_vectors: &[Event]) -> u64 {
    let before = [
        Event::Closed,
        Event::Withdrawn,
        Event::Started,
        Event::Restored,
        Event::Fenced,
    ];
    before
        .iter()
        .chain(of_vectors)
        .chain(&[Event::Released])
        .fold(0, |trace, &event| trace << 4 | event as u64)
}

fn late_message(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut user = Use::begin(&root, disk);
    take_events();
    stop(&mut user.p, user.device).expect("device_stop");
    let end = wait(&mut user.p, user.device, FOREVER);
    c.check("the vectors come back after the fence, and then the device is free")
        .equals(
            (end, take_events()),
            (Ok(DeviceState::Ended), trace(&[Event::Returned])),
        );

    let mut user = Use::begin(&root, disk);
    take_events();
    let hook = Hooked::on(&BEFORE_RELEASE);
    stop(&mut user.p, user.device).expect("device_stop");
    let end = wait(&mut user.p, user.device, FOREVER);
    drop(hook);
    c.check("a message that the CPU has not taken keeps the vector for one more turn")
        .equals(
            (end, take_events(), user.source.deliveries()),
            (
                Ok(DeviceState::Ended),
                trace(&[Event::Kept, Event::Returned]),
                1,
            ),
        );
}

fn stuck(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut user = Use::begin(&root, disk);
    let vectors = arch::bound_vectors();
    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    stop(&mut user.p, user.device).expect("device_stop");
    let end = wait(&mut user.p, user.device, FOREVER);
    c.check("a device that is stuck keeps its vector").equals(
        (end, arch::bound_vectors()),
        (Ok(DeviceState::Stuck), vectors),
    );
    drop(hidden);

    let mut next = Use::begin(&root, disk);
    c.check("the next assignment gives it back after its reset, and takes another one")
        .equals(
            (arch::bound_vectors(), next.source == user.source),
            (vectors, false),
        );
    next.park(0);
    disk.read();
    c.check("which works").equals(next.woken(), Ok(1));
}

fn rounds(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut delivered = 0;
    for round in 0..ROUNDS {
        let mut user = Use::begin(&root, disk);
        disk.stop_source(user.source);
        delivered += user.wait(0, FOREVER).unwrap_or(0);
        match round % 3 {
            0 => {
                stop(&mut user.p, user.device).expect("device_stop");
            }
            1 => user.p.close(user.device).expect("close"),
            _ => drop(user),
        }
        assert!(disk.place.settles_as(DeviceState::Free), "it ends");
    }
    c.check("12 uses in a row have their interrupts")
        .equals((delivered, device_objects()), (LIMIT * ROUNDS as u64, 0));
}

fn program(c: &mut Checks, disk: &mut Disk) {
    c.check("a program reads a sector and sleeps until the interrupt of the disk")
        .equals(run_devicetest(disk, ""), Ok(ExitStatus::Exited(0)));
}

/// Runs an ordinary program that reads a sector, with `mode` as its last argument. The
/// kernel tells it where its page is, which no call does yet.
pub(super) fn run_devicetest(disk: &Disk, mode: &str) -> Result<ExitStatus, AxiomError> {
    const COPY: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
    let place = disk.place;
    let root = Root::new();
    let boot = objects::boot_handles().expect("boot handles");
    let grants = [
        (root.0, ROOT_RIGHTS),
        (boot.root, Rights::READ | COPY),
        (boot.console, Rights::WRITE | COPY),
    ];
    let (mut p, handles) = Client::new(&grants);
    let [list, files, console] = *handles.as_slice() else {
        panic!("three handles");
    };

    let object = p.create(PAGE, RW | COPY).expect("a page");
    let address = p.map(read_write(object, PAGE)).expect("map it");
    p.proxy.write(address, &[1]);
    let entry = memory::user_entry_bits(p.hooks().address(address));
    let frame = entry.expect("a present page") & 0x000f_ffff_ffff_f000;
    let file = p
        .proxy
        .open(files, "bin/devicetest", Rights::READ.bits().into());
    let args = alloc::format!("{} {frame}{mode}", place.number());
    let grants = [(console, Rights::WRITE), (list, ROOT_RIGHTS), (object, RW)];
    let child = p.proxy.spawn(file.expect("open"), &grants, args.as_bytes());

    let child = child.expect("spawn");
    let end = p.proxy.wait(child);
    assert!(place.settles_as(DeviceState::Free), "its device ends");
    end
}
