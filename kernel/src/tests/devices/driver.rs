//! `test-udev-driver`: a driver outside the kernel serves a client with a disk (ADR 0060).
//!
//! A proxy stands for a device manager. It assigns a disk and starts `disk-driver` with it.
//! The driver sends back the end to connect to it, and the proxy starts `disk-client` with
//! that. The client does what the case tells it ([`Manager::ask`]).
//!
//! - **Copies** between `/disk`, which the driver of the kernel serves, and the other disk.
//!   The host compares both images afterward (`tools/test-serial.sh`).
//! - **A bad client** sends nonsense, changes the shared memory during a write, reads no
//!   reply, or goes away.
//! - **A driver that is killed**, and a disk that is taken away, during a request.
//! - **A bad disk:** the case writes wrong numbers into the ring that the disk uses, and the
//!   second disk does not complete a read.
//! - **50 starts and ends** leave nothing.
//! - **The measurement** ([`measure`]), which no check depends on.
//!
//! For in-flight checks, the driver publishes the request and leaves notification to the
//! test. The test checks the ring and both threads before it lets the disk complete it.

mod measure;

use abi::conditions::Conditions;
use abi::device::{DeviceState, ROOT_RIGHTS};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::string::String;
use alloc::vec::Vec;
use disk_protocol::Exit;
use handle_table::Access;
use object_arena::ObjectId;
use pci::{ConfigRead, Register, VirtioStructures};
use virtio_core::{AVAIL, USED, common};

use super::disk::{mapped_pages, physical, settled, spare_disk};
use super::{Disks, Place, Root, assign, stop};
use crate::arch::{self, paging::UserAddress};
use crate::devices::block::SpareDisk;
use crate::devices::registry;
use crate::memory;
use crate::memory::mmio::{self, MmioRegion};
use crate::objects::{self, with_objects};
use crate::process::{self, usermode::KERNEL_STACK_SLOTS};
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::{interrupt_waits, resources, settles, waits_in, warm_up};
use crate::tests::proxy::{DATA, Proxy, raw};

const RW: Rights = Rights::READ.union(Rights::WRITE);
const COPY: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
/// The time limit of a request in seconds, where the case does not wait for its end.
const PATIENT: u64 = 60;
/// Rounds of the last check, with both disks each.
const ROUNDS: usize = 25;
/// Where the copy goes on the first disk. `tools/test-serial.sh` looks there.
const COPY_START: u64 = 1024;
const LOST: &str = "Lost";

pub(in crate::tests) fn run() {
    let mut c = Checks::new("udev-driver");
    warm_up();
    let disks = Disks::find();
    let mut disk = Disk::new(disks);

    // The first use of each disk maps its interrupt table for good, and the file system
    // keeps some room for a new file.
    Manager::new(&Root::new()).pair(disks.transitional, PATIENT);
    copies(&mut c, &mut disk);
    let is_free = |place: Place| place.settles_as(DeviceState::Free);
    assert!(
        is_free(disks.modern) && is_free(disks.transitional),
        "both end"
    );
    let baseline = resources();
    let kept = (arch::bound_vectors(), mapped_pages());

    for (name, group) in [
        (
            "bad requests leave nothing",
            bad_requests as fn(&mut Checks, &mut Disk),
        ),
        ("nor do bad starts", bad_starts),
        ("nor do clients that go away or do not read", bad_clients),
        ("nor does a driver that is killed", killed),
        ("nor does a disk that is taken away", taken_away),
        ("nor does a disk with wrong answers", wrong_answers),
        ("nor does a disk without an answer", no_answer),
        ("nor do 50 starts and ends of a driver", rounds),
        ("nor does the measurement", measure::run),
    ] {
        group(&mut c, &mut disk);
        settled(&mut c, disks, &baseline, name);
        c.check("and every vector is back, and no page of a device was mapped again")
            .equals((arch::bound_vectors(), mapped_pages()), kept);
    }
    c.finish();
}

/// The first disk, as the kernel can use it, and both test queues.
struct Disk {
    place: Place,
    spare: SpareDisk,
    queue: TestQueue,
    other: TestQueue,
}

impl Disk {
    fn new(disks: Disks) -> Self {
        Self {
            place: disks.modern,
            spare: spare_disk(disks.modern),
            queue: TestQueue::new(disks.modern),
            other: TestQueue::new(disks.transitional),
        }
    }
}

struct TestConfig;

impl ConfigRead for TestConfig {
    fn read32(&mut self, register: Register) -> u32 {
        registry::read_config(register.address, register.offset).expect("a test disk")
    }
}

/// The registers used to release a request after the driver has parked.
struct TestQueue {
    place: Place,
    common: MmioRegion,
    notify: MmioRegion,
    multiplier: usize,
}

impl TestQueue {
    fn new(place: Place) -> Self {
        let found = VirtioStructures::find(&mut TestConfig, place.address).expect("a test disk");
        let region = |structure: pci::VirtioStructure| {
            assert_eq!(structure.bar, 4, "the test BAR");
            let length = usize::try_from(structure.length).expect("region length");
            let end = u64::from(structure.offset) + u64::from(structure.length);
            mmio::map(physical(place), end)
                .expect("the test BAR")
                .region(u64::from(structure.offset), length)
                .expect("a region of the test BAR")
        };
        Self {
            place,
            common: region(found.common),
            notify: region(found.notify),
            multiplier: usize::try_from(found.notify_multiplier).expect("the notify multiplier"),
        }
    }

    /// Releases the published request, with the disk's interrupt muted.
    fn complete(&self, ring: Ring) {
        let before = ring.used();
        self.common.write16(common::QUEUE_VECTOR, common::NO_VECTOR);
        assert_eq!(
            self.common.read16(common::QUEUE_VECTOR),
            common::NO_VECTOR,
            "the queue has no entry"
        );

        let offset = usize::from(self.common.read16(common::QUEUE_NOTIFY_OFF)) * self.multiplier;
        self.notify.write16(offset, 0);
        assert!(
            settles(|| ring.used() != before),
            "the disk completes the request"
        );
    }

    /// The queue page in the memory of the driver.
    fn ring(&self, driver: ObjectId) -> Ring {
        self.common.write16(common::QUEUE_SELECT, 0);
        let [low, high] = [0, 4].map(|at| self.common.read32(common::QUEUE_DEVICE + at));
        let place = u64::from(high) << 32 | u64::from(low);
        let size = self.common.read16(common::QUEUE_SIZE);
        let page = place - USED as u64;

        let (root, spans) = with_objects(|arena, _| {
            let space = process::address_space(arena, driver).expect("its address space");
            let spans: Vec<_> = space.mappings().mappings().map(|(span, ..)| span).collect();
            (space.root(), spans)
        });
        let virt = spans
            .iter()
            .flat_map(|span| (span.start()..span.end()).step_by(4096))
            .find(|&virt| memory::user_frame(root, virt) == Some(page))
            .expect("the driver has the queue mapped");
        Ring {
            page: UserAddress { root, virt },
            size,
        }
    }
}

/// The used ring of the queue: flags, the index, and entries of an identifier and a length.
#[derive(Clone, Copy)]
struct Ring {
    page: UserAddress,
    size: u16,
}

impl Ring {
    fn at(self, offset: u64) -> UserAddress {
        UserAddress {
            virt: self.page.virt + offset,
            ..self.page
        }
    }

    fn index(self, ring: usize) -> u16 {
        let mut index = [0; 2];
        memory::peek_user(self.at(ring as u64 + 2), &mut index).expect("a page of the driver");
        u16::from_le_bytes(index)
    }

    fn used(self) -> u16 {
        self.index(USED)
    }

    fn set_used(self, index: u16) {
        let at = self.at(USED as u64 + 2);
        memory::poke_user(at, &index.to_le_bytes()).expect("a page of the driver");
    }

    /// Changes the identifier of the last entry, or the length behind it.
    fn set_last(self, field: Field, value: u32) {
        let entry = self.used().wrapping_sub(1) % self.size;
        let within = match field {
            Field::Id => 0,
            Field::Length => 4,
        };
        let at = self.at(USED as u64 + 4 + 8 * u64::from(entry) + within);
        memory::poke_user(at, &value.to_le_bytes()).expect("a page of the driver");
    }
}

#[derive(Clone, Copy)]
enum Field {
    Id,
    Length,
}

/// The program that starts drivers and clients.
struct Manager {
    p: Proxy,
    list: Handle,
    console: Handle,
    directory: Handle,
    driver: Handle,
    client: Handle,
}

/// A driver that has its device, and the channel on which it says that it is ready.
struct Started {
    device: Handle,
    driver: Handle,
    ready: Handle,
}

/// A driver with its device, and the client that has the end to connect to it.
struct Pair {
    device: Handle,
    driver: Handle,
    client: Handle,
    jobs: Handle,
}

impl Manager {
    fn new(root: &Root) -> Self {
        let boot = objects::boot_handles().expect("boot handles");
        let grants = [
            (root.0, ROOT_RIGHTS),
            (boot.root, RW | COPY),
            (boot.console, Rights::WRITE | COPY),
        ];
        let (mut p, handles) = Proxy::for_version(abi::version::CURRENT, &grants);
        let [list, files, console] = *handles.as_slice() else {
            panic!("three handles");
        };

        let read = Rights::READ.bits().into();
        let [driver, client] = ["bin/disk-driver", "bin/disk-client"]
            .map(|path| p.open(files, path, read).expect("open a program"));
        let rights = u64::from((RW | COPY).bits());
        let directory = p.open(files, "disk", rights | abi::fs::DIRECTORY);
        Self {
            directory: directory.expect("open /disk"),
            p,
            list,
            console,
            driver,
            client,
        }
    }

    /// Starts a driver for the disk, and a client that has opened it. The driver gives a
    /// request `limit` seconds.
    fn pair(&mut self, place: Place, limit: u64) -> Pair {
        let started = self.start(place, limit);
        let pair = self.connect(started);
        assert_eq!(self.ask(&pair, "open"), "ok", "open the disk");
        pair
    }

    /// Starts only the driver, which sets the disk up meanwhile.
    fn start(&mut self, place: Place, limit: u64) -> Started {
        self.start_with(place, &alloc::format!("{limit}"))
    }

    /// Starts a driver whose queue stops notifying the disk after `count` requests.
    fn held_pair(&mut self, place: Place, count: u16) -> Pair {
        let started = self.start_with(place, &alloc::format!("{PATIENT} {count}"));
        let pair = self.connect(started);
        assert_eq!(self.ask(&pair, "open"), "ok", "open the disk");
        pair
    }

    fn start_with(&mut self, place: Place, args: &str) -> Started {
        let device = assign(&mut self.p, self.list, place.number()).expect("device_assign");
        let (ready, starter) = self.p.channel().expect("channel");
        let driver = self.driver(&[(device, RW), (starter, Rights::WRITE)], args);
        self.p.close(starter).expect("close");
        Started {
            device,
            driver,
            ready,
        }
    }

    /// Waits until the driver is ready, and starts the client.
    fn connect(&mut self, started: Started) -> Pair {
        let Started {
            device,
            driver,
            ready,
        } = started;
        let (_, handles) = self.p.receive(ready, 0, 1).expect("the driver is ready");
        let [entry] = *handles.as_slice() else {
            panic!("the end to connect");
        };

        let (jobs, orders) = self.p.channel().expect("channel");
        let grants = [
            (self.console, Rights::WRITE),
            (orders, RW),
            (entry, Rights::WRITE),
            (self.directory, RW),
        ];
        let client = self.p.spawn(self.client, &grants, b"").expect("spawn");
        for given in [ready, entry, orders] {
            self.p.close(given).expect("close");
        }
        Pair {
            device,
            driver,
            client,
            jobs,
        }
    }

    fn driver(&mut self, grants: &[(Handle, Rights)], args: &str) -> Handle {
        self.p
            .spawn(self.driver, grants, args.as_bytes())
            .expect("spawn")
    }

    /// Gives the client a job.
    fn tell(&mut self, pair: &Pair, job: &str) {
        self.p.send(pair.jobs, job.as_bytes(), &[]).expect("send");
    }

    /// What the client says about it.
    fn reply(&mut self, pair: &Pair) -> String {
        let (bytes, _) = self.p.receive(pair.jobs, 256, 0).expect("a reply");
        String::from_utf8(bytes).expect("a reply in UTF-8")
    }

    fn ask(&mut self, pair: &Pair, job: &str) -> String {
        self.tell(pair, job);
        self.reply(pair)
    }

    /// Waits for a published request with the driver parked and the client's reply pending.
    fn in_flight(&mut self, (queue, pair): (&TestQueue, &Pair), job: &str) -> (Ring, usize) {
        let driver = self.behind(pair.driver);
        let slot = slot_of(driver);
        let ring = queue.ring(driver);
        let before = ring.used();
        let (source, _) = registry::interrupt_entry(queue.place.address, 0).expect("its source");
        self.tell(pair, job);
        assert!(
            waits_in(
                slot,
                |block| matches!(block, Block::Interrupt { source: waiting, .. } if waiting == source)
            ),
            "the driver parks for its disk interrupt"
        );

        let client = slot_of(self.behind(pair.client));
        let readable = [raw(pair.jobs), Conditions::READABLE.bits().into(), 0, 0, 0];
        assert_eq!(
            self.p.call(syscall::OBJECT_WAIT, readable),
            Err(AxiomError::TimedOut),
            "no job reply yet"
        );
        assert!(
            matches!(
                scheduler::state(client),
                ThreadState::Blocked(Block::Message { .. })
            ),
            "the client is waiting"
        );
        assert_eq!(
            ring.index(AVAIL),
            before.wrapping_add(1),
            "the request is submitted"
        );
        assert_eq!(ring.used(), before, "the disk has not completed it");
        (ring, slot)
    }

    /// Waits for the end of a program that ends by itself.
    fn end(&mut self, program: Handle) -> ExitStatus {
        let args = [raw(program), DATA, 0, 0, 0];
        self.p.post(syscall::WAIT, args);
        assert!(settles(|| self.p.is_done()), "the program ends");
        self.p.finish().expect("wait");
        let mut record = [0; ExitStatus::SIZE];
        self.p.read(DATA, &mut record);
        ExitStatus::decode(&record).expect("a valid exit status")
    }

    /// Lets the client end, and returns how both programs did.
    fn finish(&mut self, pair: Pair) -> [ExitStatus; 2] {
        self.p.close(pair.jobs).expect("close");
        let ends = [pair.client, pair.driver].map(|program| self.end(program));
        for left in [pair.client, pair.driver, pair.device] {
            self.p.close(left).expect("close");
        }
        ends
    }

    /// The process behind a handle of the manager.
    fn behind(&self, program: Handle) -> ObjectId {
        let manager = process::object_id(self.p.process()).expect("the manager");
        with_objects(|arena, _| {
            process::with_handles_taken(arena, manager, |_, handles| {
                handles.get(program, Access::new(ObjectKind::Process, Rights::READ))
            })
        })
        .expect("a process of the manager")
    }
}

const fn exited(exit: Exit) -> ExitStatus {
    ExitStatus::Exited(exit.code())
}

/// The client ends well, and the driver for this reason.
const fn ends(exit: Exit) -> [ExitStatus; 2] {
    [ExitStatus::Exited(0), exited(exit)]
}

/// How many handles a process has, and how many of them are a device, its interrupt, and a
/// channel.
fn held(process: ObjectId) -> (usize, [usize; 3]) {
    const EXPECTED: [ObjectKind; 3] = [
        ObjectKind::Device,
        ObjectKind::Interrupt,
        ObjectKind::Channel,
    ];
    let stats = with_objects(|arena, _| {
        process::with_handles_taken(arena, process, |_, handles| {
            Ok::<_, AxiomError>(handles.stats())
        })
    });
    let stats = stats.expect("a live process");
    (stats.in_use, EXPECTED.map(|kind| stats.count(kind)))
}

/// The slot of the only thread of a process.
fn slot_of(process: ObjectId) -> usize {
    let live = with_objects(|arena, _| process::live_threads(arena, process));
    (0..KERNEL_STACK_SLOTS)
        .find(|&slot| live.contains(slot))
        .expect("its thread")
}

fn copies(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let pair = manager.pair(disk.place, PATIENT);
    c.check("a driver at work has a device, its interrupt, and a channel, and no other handle")
        .equals(held(manager.behind(pair.driver)), (3, [1; 3]));

    let job = alloc::format!("copy {COPY_START}");
    c.check("a client copies a file of /disk to the disk of the driver and back")
        .equals(manager.ask(&pair, &job).as_str(), "ok");
    c.check("both programs end when nobody needs them")
        .equals(manager.finish(pair), ends(Exit::Served));
}

fn bad_requests(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let started = manager.start(disk.place, PATIENT);
    let pair = manager.connect(started);
    c.check("the driver refuses a HELLO without room for a reply handle")
        .equals(manager.ask(&pair, "hello-no-handles").as_str(), "ok");
    c.check("the driver refuses nonsense and goes on")
        .equals(manager.ask(&pair, "nonsense").as_str(), "ok");
    c.check("and keeps none of the handles that came with it")
        .equals(held(manager.behind(pair.driver)), (3, [1; 3]));
    c.check("a client that changes the memory during a write changes no other sector")
        .equals(manager.ask(&pair, "change 256").as_str(), "ok");
    c.check("this driver ends as any other")
        .equals(manager.finish(pair), ends(Exit::Served));
}

fn bad_starts(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let (ready, starter) = manager.p.channel().expect("channel");
    let starter = (starter, Rights::WRITE);
    let mut end = |grants: &[(Handle, Rights)], args| {
        let driver = manager.driver(grants, args);
        manager.end(driver)
    };
    c.check("a driver without a device, a channel, or a time limit says so")
        .equals(
            [
                end(&[], "1"),
                end(&[starter], "1"),
                end(&[starter, starter], "0"),
                end(&[starter, starter], "61"),
                end(&[starter, starter], ""),
            ],
            [exited(Exit::BadStart); 5],
        );
    c.check("and so does one whose device is something else")
        .equals(end(&[starter, starter], "1"), exited(Exit::Refused));
    for left in [ready, starter.0] {
        manager.p.close(left).expect("close");
    }

    // The client goes before it has connected.
    let started = manager.start(disk.place, PATIENT);
    let pair = manager.connect(started);
    c.check("a driver that no client can reach any more ends")
        .equals(manager.finish(pair), ends(Exit::Served));
}

fn bad_clients(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let pair = manager.pair(disk.place, PATIENT);
    c.check("a driver ends when its client queues a write and closes the channel")
        .equals(
            (
                manager.ask(&pair, "leave 256").as_str(),
                manager.finish(pair),
            ),
            ("ok", ends(Exit::Served)),
        );
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    let pair = manager.pair(disk.place, PATIENT);
    c.check("a driver does not wait for a client that reads no reply")
        .equals(
            (manager.ask(&pair, "flood").as_str(), manager.finish(pair)),
            ("ok", ends(Exit::ClientStuck)),
        );
}

fn killed(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let pair = manager.held_pair(disk.place, 3);
    for job in ["write 320 64 1", "write 384 64 2", "flush"] {
        assert_eq!(manager.ask(&pair, job), "ok", "{job}");
    }

    let (ring, _) = manager.in_flight((&disk.queue, &pair), "write 384 64 3");
    disk.queue.complete(ring);
    manager.p.close(pair.driver).expect("close");
    c.check("a client whose driver is killed learns that the outcome is unknown")
        .equals(
            manager.reply(&pair).as_str(),
            "channel_call: OutcomeUnknown",
        );
    c.check("and that nobody serves it any more").equals(
        manager.ask(&pair, "flush").as_str(),
        "channel_call: PeerClosed",
    );
    manager.p.close(pair.jobs).expect("close");
    c.check("it ends as any other")
        .equals(manager.end(pair.client), ExitStatus::Exited(0));
    for left in [pair.client, pair.device] {
        manager.p.close(left).expect("close");
    }
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    let pair = manager.pair(disk.place, PATIENT);
    c.check("the next driver finds what the disk had confirmed")
        .equals(manager.ask(&pair, "read 320 64 1").as_str(), "ok");
    c.check("and here also the write that the disk had done without a word")
        .equals(manager.ask(&pair, "read 384 64 3").as_str(), "ok");
    c.check("and it works").equals(
        (
            manager.ask(&pair, "write 384 64 4").as_str(),
            manager.ask(&pair, "read 384 64 4").as_str(),
            manager.finish(pair),
        ),
        ("ok", "ok", ends(Exit::Served)),
    );
}

fn taken_away(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let pair = manager.pair(disk.place, PATIENT);
    stop(&mut manager.p, pair.device).expect("device_stop");
    c.check("the next request after the stop of an idle disk is lost, and the driver ends")
        .equals(
            (manager.ask(&pair, "flush").as_str(), manager.finish(pair)),
            (LOST, ends(Exit::DeviceGone)),
        );
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    let pair = manager.held_pair(disk.place, 0);
    manager.in_flight((&disk.queue, &pair), "write 384 64 5");
    stop(&mut manager.p, pair.device).expect("device_stop");
    c.check("so is a request during the stop").equals(
        (manager.reply(&pair).as_str(), manager.finish(pair)),
        (LOST, ends(Exit::DeviceGone)),
    );
}

fn wrong_answers(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    for (name, forge) in [
        (
            "a disk that completes an unknown request ends its driver",
            (|ring| ring.set_last(Field::Id, 999)) as fn(Ring),
        ),
        ("so does one that has written more than it may", |ring| {
            ring.set_last(Field::Length, 1 << 20);
        }),
        ("and one that completes requests that nobody made", |ring| {
            ring.set_used(ring.used().wrapping_add(7));
        }),
    ] {
        let pair = manager.held_pair(disk.place, 0);
        let (ring, _) = manager.in_flight((&disk.queue, &pair), "write 384 64 6");
        disk.queue.complete(ring);
        forge(ring);
        let (source, _) = registry::interrupt_entry(disk.place.address, 0).expect("its source");
        arch::testing::send_message(source);
        c.check(name).equals(
            (manager.reply(&pair).as_str(), manager.finish(pair)),
            (LOST, ends(Exit::Malformed)),
        );
        assert!(disk.place.settles_as(DeviceState::Free), "it ends");
    }
}

fn no_answer(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let queue = &disk.other;
    let pair = manager.held_pair(queue.place, 2);
    assert_eq!(manager.ask(&pair, "write 0 64 7"), "ok", "write");
    c.check("a read on the second disk succeeds before the timeout check")
        .equals(manager.ask(&pair, "read 0 64 7").as_str(), "ok");

    let (ring, slot) = manager.in_flight((queue, &pair), "read 0 64 7");
    let before = ring.used();
    let waits = interrupt_waits(slot);
    let ThreadState::Blocked(Block::Interrupt {
        source,
        seen,
        deadline,
    }) = scheduler::state(slot)
    else {
        panic!("the driver is waiting for a disk interrupt");
    };

    arch::testing::count_message(source);
    assert!(
        waits_in(
            slot,
            |block| matches!(block, Block::Interrupt { seen: after, .. } if after > seen)
        ),
        "the first hint makes the driver look again"
    );
    assert_eq!(
        ring.used(),
        before,
        "there is no completion after the first hint"
    );

    clock::advance_to(deadline.saturating_add(1));
    arch::testing::count_message(source);
    c.check("another hint after the deadline ends the request without another wait")
        .equals(
            (
                manager.reply(&pair).as_str(),
                interrupt_waits(slot) - waits,
                manager.finish(pair),
            ),
            (LOST, 1, ends(Exit::TimedOut)),
        );
}

fn rounds(c: &mut Checks, _: &mut Disk) {
    let places = Disks::find();
    let places = [places.modern, places.transitional];
    let root = Root::new();
    let mut manager = Manager::new(&root);
    let mut good = 0;
    for round in 0..ROUNDS {
        // Both drivers run at once.
        let started = places.map(|place| manager.start(place, PATIENT));
        for pair in started.map(|started| manager.connect(started)) {
            let is_written = ["open", "write 384 64 8"].map(|job| manager.ask(&pair, job));
            let is_written = is_written == ["ok"; 2];
            let is_ended = match round % 3 {
                0 => manager.finish(pair) == ends(Exit::Served),
                1 => {
                    manager.p.close(pair.driver).expect("close");
                    manager.p.close(pair.jobs).expect("close");
                    let end = manager.end(pair.client);
                    for left in [pair.client, pair.device] {
                        manager.p.close(left).expect("close");
                    }
                    end == ExitStatus::Exited(0)
                }
                _ => {
                    stop(&mut manager.p, pair.device).expect("device_stop");
                    manager.ask(&pair, "flush") == LOST
                        && manager.finish(pair) == ends(Exit::DeviceGone)
                }
            };
            good += usize::from(is_written && is_ended);
        }
        assert!(
            places.map(|place| place.settles_as(DeviceState::Free)) == [true; 2],
            "both end"
        );
    }
    c.check("50 drivers serve a client and end, by themselves, by a kill, and by a stop")
        .equals(good, 2 * ROUNDS);
}
