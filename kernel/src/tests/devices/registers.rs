//! What `udev-negative` checks about the registers of a device (ADR 0060).
//!
//! - **Rows:** each failure of `device_memory`, and pairs of failures.
//! - **In use:** the driver reads and writes a register of a disk. The kernel looks
//!   at the page-table entries, and refuses the range as a buffer and as a word.
//! - **In parts:** a part of a BAR, of an object, and of a mapping shows its own page.
//! - **After a stop:** the use of a register ends the program that does it, and no
//!   later mapping shows the range.
//! - **Beside a change:** the stop comes in the middle of a map, a protect, and an
//!   unmap of another thread, also in a process that ends meanwhile.
//! - **Without memory:** no frame and no range is left in the middle of a use.
//!
//! The withdrawal has no result that a program sees. So the kernel counts the
//! entries of the range itself when a reset begins ([`left_at_start`]).

use crate::arch::user::Registers as FaultRegisters;
use abi::channel::{FOREVER, HandleTransfer, TransferOperation};
use abi::device::{DeviceState, RIGHTS, ROOT_RIGHTS};
use abi::memory::{
    CACHE_UNCACHED, KIND_ANONYMOUS, KIND_DEVICE, MAP_IN_RESERVED, MapRequest, MemoryInfo,
    Permissions, RegionInfo, STATE_FREE, STATE_MAPPED, STATE_RESERVED,
};
use abi::{AxiomError, Handle, Rights, atomic, syscall};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::disk::physical;
use super::negative::{REFUSED_HANDLES, in_each_state, refused_handles, table};
use super::{Disks, Hooked, Place, Root, device_rights_without, handle, share, start, state, stop};
use super::{assign, wait};
use crate::arch::paging::physical_end;
use crate::arch::testing::programs::Program;
use crate::devices::reset::hooks::{
    Event, HOLD, LOOKS, NO_ADDRESSES, SMALL_GROUPS, WATCHED_PAGES, left_at_start, take_events,
    watch, watched_entries,
};
use crate::memory;
use crate::objects::address_space::{self, NewMapping, Refused, Target};
use crate::objects::{self, ProcessState, reaper, with_objects};
use crate::process::{self, UserReturn};
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::hooks::{Fillers, Space, hold_changes, release_changes, settles, turns_until};
use crate::tests::mem_client::{ANY, Client, FREE, PAGE, RW, raw, read_write};
use crate::tests::proxy::{DATA, Proxy, Sibling, start_of};

const INVALID: AxiomError = AxiomError::InvalidArgument;
const DENIED: AxiomError = AxiomError::AccessDenied;
const MISSING: AxiomError = AxiomError::NotFound;
const FULL: AxiomError = AxiomError::OutOfMemory;
const UNSUPPORTED: AxiomError = AxiomError::Unsupported;

/// The BAR of a VirtIO disk with the MSI-X table, which fills one page.
const TABLE_BAR: u64 = 1;
/// The BAR with the other registers.
const BAR: u64 = 4;
const LENGTH: u64 = WATCHED_PAGES * PAGE;
const PAGES: usize = 4;
/// Where the cases map the registers.
const AT: u64 = FREE;
/// The byte that a proxy stores. The first register of BAR 4 chooses a group of
/// features, keeps any number, and does nothing else. No group has this number, so
/// the word after it is 0.
const STORED: u64 = 42;
/// A number that does not fit 32 bits.
const WIDE: u64 = 1 << 32;

/// `device_memory` of a BAR, a range of it, and rights.
fn device_memory(
    p: &mut Proxy,
    device: Handle,
    [bar, offset, length, rights]: [u64; 4],
) -> Result<Handle, AxiomError> {
    p.call(
        syscall::DEVICE_MEMORY,
        [raw(device), bar, offset, length, rights],
    )
    .map(handle)
}

/// A program that drives the disk, with its handles to the root and the disk.
fn driver(root: &Root, place: Place) -> (Client, Handle, Handle) {
    let (mut p, handles) = Client::new(&[(root.0, ROOT_RIGHTS)]);
    let list = *handles.first().expect("one handle");
    let device = drive(&mut p.proxy, list, place);
    (p, list, device)
}

fn drive(p: &mut Proxy, list: Handle, place: Place) -> Handle {
    let device = assign(p, list, place.number()).expect("device_assign");
    assert_eq!(wait(p, device, FOREVER), Ok(DeviceState::Ready));
    start(p, device).expect("device_start");
    device
}

/// All registers of BAR 4, readable and writable.
fn registers(p: &mut Client, device: Handle) -> Handle {
    let request = [BAR, 0, LENGTH, u64::from(RW.bits())];
    device_memory(&mut p.proxy, device, request).expect("device_memory")
}

/// A request for the registers at [`AT`], readable and writable.
fn all_at(object: Handle) -> MapRequest {
    MapRequest {
        address: AT,
        ..read_write(object, LENGTH)
    }
}

/// Maps all registers at [`AT`] and watches them.
fn map_registers(p: &mut Client, device: Handle) -> Handle {
    let object = registers(p, device);
    assert_eq!(p.map(all_at(object)), Ok(AT), "map the registers");
    let process = process::object_id(p.proxy.process()).expect("its process");
    watch(process, p.hooks().address(AT));
    object
}

/// Stores a byte to the register at `address`, from ring 3.
fn store(p: &mut Client, address: u64) {
    p.proxy.write_after(address);
    p.proxy.call(syscall::TICKS, [0; 5]).expect("ticks");
    p.proxy.write_after(0);
}

fn ends_as(p: &mut Client, device: Handle) -> DeviceState {
    wait(&mut p.proxy, device, FOREVER).expect("device_wait")
}

/// A teardown in the order of its steps, as [`take_events`] has it.
const TEARDOWN: u64 = trace([
    Event::Closed,
    Event::Withdrawn,
    Event::Started,
    Event::Restored,
    Event::Fenced,
    Event::Released,
]);

const fn trace<const N: usize>(events: [Event; N]) -> u64 {
    let mut trace = 0;
    let mut rest = events.as_slice();
    while let [event, later @ ..] = rest {
        trace = trace << 4 | *event as u64;
        rest = later;
    }
    trace
}

pub(super) fn refusals(c: &mut Checks, disks: Disks) {
    let rw = u64::from(RW.bits());
    let good = [BAR, 0, LENGTH, rw];
    let bad_numbers = [
        [WIDE | BAR, 0, PAGE, rw],
        [BAR, 0, PAGE, WIDE | rw],
        [BAR, 1, PAGE, rw],
        [BAR, PAGE / 2, PAGE, rw],
        [BAR, 0, 0, rw],
        [BAR, 0, PAGE - 1, rw],
        [BAR, 0, PAGE + 1, rw],
        [BAR, u64::MAX - (PAGE - 1), 2 * PAGE, rw],
        [BAR, 0, PAGE, 0],
        [BAR, 0, PAGE, u64::from((RW | Rights::TRANSFER).bits())],
        [BAR, 0, PAGE, u64::from((RW | Rights::DUPLICATE).bits())],
        [BAR, 0, PAGE, u64::from((RW | Rights::EXECUTE).bits())],
        [BAR, 0, PAGE, 1 << 15],
    ];

    let root = Root::new();
    let (mut p, handles) = Client::new(&[(root.0, ROOT_RIGHTS)]);
    let list = *handles.first().expect("one handle");
    let (mut other, _) = root.program();
    let number = disks.modern.number();
    let device = assign(&mut p.proxy, list, number).expect("device_assign");
    assert_eq!(ends_as(&mut p, device), DeviceState::Ready);
    let copy = share(&p.proxy, (device, RIGHTS), &other);
    let weak = device_rights_without(Rights::WRITE);
    let refused = refused_handles(&mut p.proxy, (device, weak));
    let mut call =
        |device, request| device_memory(&mut p.proxy, device, request).map(|_| "a handle");

    c.check("device_memory with a stale handle, another kind, or no WRITE")
        .equals(
            refused.map(|bad| call(bad, good).map(|_| 0)),
            REFUSED_HANDLES,
        );
    c.check("each of them comes before a bad number").equals(
        refused.map(|bad| call(bad, [WIDE, 1, 0, 0]).map(|_| 0)),
        REFUSED_HANDLES,
    );
    c.check("a bad number comes before a device that is not running")
        .equals(
            bad_numbers.map(|request| call(device, request)),
            [Err(INVALID); 13],
        );
    c.check("which comes before a BAR that is not there")
        .equals(
            [good, [2, 0, PAGE, rw]].map(|request| call(device, request)),
            [Err(MISSING); 2],
        );

    start(&mut p.proxy, device).expect("device_start");
    let mut call =
        |device, request| device_memory(&mut p.proxy, device, request).map(|_| "a handle");
    c.check("numbers, ranges, and rights that no device has")
        .equals(
            bad_numbers.map(|request| call(device, request)),
            [Err(INVALID); 13],
        );
    // Cut to 8 bits, the last three are BAR 4.
    let no_bars = [
        0,
        2,
        3,
        5,
        6,
        7,
        0x100 | BAR,
        0x1_0000 | BAR,
        0xffff_ff00 | BAR,
    ];
    c.check("a BAR that is not there, and one of another function")
        .equals(
            no_bars.map(|bar| call(device, [bar, 0, PAGE, rw])),
            [Err(MISSING); 9],
        );
    c.check("a range that leaves the last page of its BAR")
        .equals(
            [
                [BAR, LENGTH, PAGE, rw],
                [BAR, 0, LENGTH + PAGE, rw],
                [BAR, LENGTH - PAGE, 2 * PAGE, rw],
                [TABLE_BAR, PAGE, PAGE, rw],
                [TABLE_BAR, 0, 2 * PAGE, rw],
            ]
            .map(|request| call(device, request)),
            [Err(INVALID); 5],
        );
    c.check("the page with the MSI-X table, also to read it only")
        .equals(
            [rw, u64::from(Rights::READ.bits())]
                .map(|rights| call(device, [TABLE_BAR, 0, PAGE, rights])),
            [Err(DENIED); 2],
        );
    c.check("the last page of the other BAR can be had")
        .equals(call(device, [BAR, LENGTH - PAGE, PAGE, rw]), Ok("a handle"));
    let mut from_other = |request| device_memory(&mut other, copy, request).map(|_| "a handle");
    c.check("another process with every right gets no registers")
        .equals(
            [
                from_other(good),
                from_other([2, 0, PAGE, rw]),
                from_other([BAR, 0, 0, rw]),
            ],
            [Err(DENIED), Err(DENIED), Err(INVALID)],
        );

    // No BAR of the test machine is above the addresses of the CPU.
    let widest = 1 << 52;
    c.check("the CPU has the addresses of the disk, and none that no page table holds")
        .equals(
            (physical(disks.modern) + LENGTH..=widest).contains(&physical_end()),
            true,
        );
    let out_of_reach = Hooked::on(&NO_ADDRESSES);
    let refused = [
        good,
        [BAR, 0, LENGTH + PAGE, rw],
        [TABLE_BAR, 0, PAGE, rw],
        [2, 0, PAGE, rw],
        [BAR, 0, 0, rw],
    ]
    .map(|request| device_memory(&mut p.proxy, device, request));
    drop(out_of_reach);
    c.check("a BAR above the addresses of the CPU, before a range and the MSI-X table")
        .equals(
            refused,
            [
                Err(UNSUPPORTED),
                Err(UNSUPPORTED),
                Err(UNSUPPORTED),
                Err(MISSING),
                Err(INVALID),
            ],
        );

    let before = objects::stats().live_objects;
    let requests = [good, [2, 0, PAGE, rw], [TABLE_BAR, 0, PAGE, rw]];
    let expected = [Err(FULL), Err(MISSING), Err(DENIED)];
    let fillers = Fillers::new();
    let no_object = requests.map(|request| device_memory(&mut p.proxy, device, request));
    drop(fillers);
    let copies: Vec<_> =
        core::iter::from_fn(|| p.proxy.duplicate(list, Rights::READ).ok()).collect();
    let no_handle = requests.map(|request| device_memory(&mut p.proxy, device, request));
    c.check("without room for the object or its handle, after every other row")
        .equals(
            (no_object, no_handle, objects::stats().live_objects),
            (expected, expected, before),
        );
    for copy in copies {
        p.proxy.close(copy).expect("close");
    }

    stop(&mut p.proxy, device).expect("device_stop");
    c.check("a device that does not run comes before another process")
        .equals(device_memory(&mut other, copy, good), Err(MISSING));
    drop((p, other));
    assert!(disks.modern.settles_as(DeviceState::Free), "it ends");

    let (p, _, device) = driver(&root, disks.transitional);
    let mut p = p.proxy;
    c.check("an I/O BAR is no memory BAR").equals(
        device_memory(&mut p, device, [0, 0, PAGE, rw]),
        Err(MISSING),
    );
    drop(p);
    assert!(disks.transitional.settles_as(DeviceState::Free), "it ends");

    c.check("each state but one refuses device_memory").equals(
        in_each_state(disks, |p, device| {
            device_memory(p, device, good).map(|_| "a handle")
        }),
        table([
            Err(MISSING),
            Err(MISSING),
            Ok("a handle"),
            Err(MISSING),
            Err(MISSING),
            Err(MISSING),
        ]),
    );
}

/// The page-table entries of the range at [`AT`], without the bits that the CPU
/// sets when it uses a page.
fn entries(space: Space) -> [Option<u64>; PAGES] {
    const ACCESSED_AND_DIRTY: u64 = 1 << 5 | 1 << 6;
    core::array::from_fn(|page| {
        let address = space.address(AT + page as u64 * PAGE);
        memory::user_entry_bits(address).map(|bits| bits & !ACCESSED_AND_DIRTY)
    })
}

/// The bit of an entry that lets a program write.
const WRITABLE: u64 = 1 << 1;

/// The entries of all registers of the disk. Bit 0 is a present page, bit 2 one for
/// programs, bits 3 and 4 together an uncached one, and bit 63 one without code.
fn uncached(place: Place, writable: u64) -> [Option<u64>; PAGES] {
    let bits = 1 << 63 | 0b1_1101 | writable;
    let base = physical(place);
    core::array::from_fn(|page| Some((base + page as u64 * PAGE) | bits))
}

pub(super) fn in_use(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, _, device) = driver(&root, place);
    let object = registers(&mut p, device);
    let space = p.hooks();

    let expected = MemoryInfo {
        size: LENGTH,
        committed: 0,
        kind: KIND_DEVICE,
        cache_mode: CACHE_UNCACHED,
        flags: 0,
        reserved: 0,
    };
    c.check("a memory object of registers holds no RAM and is uncached")
        .equals(p.info(object), Ok(expected));
    c.check("nobody else gets it, because it cannot be copied or sent")
        .equals(
            (
                p.proxy.duplicate(object, Rights::READ),
                send(&mut p.proxy, object),
            ),
            (Err(DENIED), Err(DENIED)),
        );
    c.check("it cannot be mapped with code").equals(
        p.map(MapRequest {
            maximum: ANY.bits(),
            ..all_at(object)
        }),
        Err(DENIED),
    );
    c.check("nor beyond its end").equals(
        p.map(MapRequest {
            offset: PAGE,
            ..all_at(object)
        }),
        Err(INVALID),
    );

    c.check("the driver can map it")
        .equals(p.map(all_at(object)), Ok(AT));
    c.check("each page is uncached and without code")
        .equals(entries(space), uncached(place, WRITABLE));
    let region = RegionInfo {
        start: AT,
        length: LENGTH,
        offset: 0,
        state: STATE_MAPPED,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        kind: KIND_DEVICE,
        cache_mode: CACHE_UNCACHED,
        reserved: 0,
    };
    c.check("a query tells that")
        .equals(p.query(AT), Ok(region));

    let before = p.load(AT);
    store(&mut p, AT);
    c.check("the driver writes a register and reads it back")
        .equals((before == STORED, p.load(AT)), (false, STORED));
    let second = AT + LENGTH;
    let again = p.map(MapRequest {
        address: second,
        ..all_at(object)
    });
    c.check("another mapping of it shows the same register")
        .equals((again, p.load(second)), (Ok(second), STORED));
    p.unmap(second, LENGTH).expect("unmap");

    refused_as_memory(c, &mut p);
    c.check("no call has changed the register")
        .equals(p.load(AT), STORED);

    p.protect((AT, LENGTH), Permissions::NONE).expect("protect");
    c.check("a protect to no access leaves no entry")
        .equals(entries(space), [None; PAGES]);
    p.protect((AT, LENGTH), Permissions::READ).expect("protect");
    c.check("a protect from no access gives uncached pages without code")
        .equals(entries(space), uncached(place, 0));
    p.protect((AT, LENGTH), Permissions::READ_WRITE)
        .expect("protect");
    c.check("so does one from read-only pages")
        .equals(entries(space), uncached(place, WRITABLE));
    c.check("a protect never gives code").equals(
        p.protect((AT, LENGTH), Permissions::READ_EXECUTE),
        Err(DENIED),
    );

    let (other, _) = Client::new(&[]);
    c.check("the kernel maps registers into no other address space")
        .equals(begin_map(&p, (object, other.hooks().id)), Err(DENIED));
    let begun = Hooked::on(&HOLD);
    stop(&mut p.proxy, device).expect("device_stop");
    c.check("that comes before a device that is not running")
        .equals(
            [other.hooks().id, space.id].map(|space| begin_map(&p, (object, space))),
            [Err(DENIED), Err(MISSING)],
        );
    drop(begun);
}

/// Moves `object` into a message.
fn send(p: &mut Proxy, object: Handle) -> Result<u64, AxiomError> {
    p.call(syscall::CHANNEL_CREATE, [1, 1, DATA, 0, 0])
        .expect("channel_create");
    let mut end = [0; 8];
    p.read(DATA, &mut end);
    let transfer = HandleTransfer::new(object, TransferOperation::Move, RW);
    let record = DATA + PAGE;
    p.write(record, &transfer.encode());

    let args = [u64::from_le_bytes(end), DATA, 1, record, 1];
    p.call(syscall::CHANNEL_SEND, args)
}

/// Registers that are not all of their BAR, object, or mapping.
pub(super) fn in_parts(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list, device) = driver(&root, place);
    let object = registers(&mut p, device);
    let space = p.hooks();
    let (writable, read_only) = (uncached(place, WRITABLE), uncached(place, 0));
    let first_entry = || entries(space).first().copied().flatten();
    let one_page = |object, offset| MapRequest {
        offset,
        length: PAGE,
        ..all_at(object)
    };

    let mapped = p.map(one_page(object, PAGE));
    c.check("a mapping shows the page of the object at its offset")
        .equals((mapped, first_entry()), (Ok(AT), writable[1]));
    p.unmap(AT, PAGE).expect("unmap");
    let request = [BAR, PAGE, 2 * PAGE, u64::from(RW.bits())];
    let middle = device_memory(&mut p.proxy, device, request).expect("device_memory");
    let mapped = [0, PAGE].map(|offset| {
        let mapped = p.map(one_page(middle, offset));
        let entry = first_entry();
        p.unmap(AT, PAGE).expect("unmap");
        (mapped, entry)
    });
    c.check("an object shows the pages of the BAR at its offset")
        .equals(mapped, [(Ok(AT), writable[1]), (Ok(AT), writable[2])]);
    let request = [BAR, 0, LENGTH, u64::from(Rights::READ.bits())];
    let readable = device_memory(&mut p.proxy, device, request).expect("device_memory");
    c.check("a handle without WRITE gives no page to write to")
        .equals(p.map(all_at(readable)), Err(DENIED));

    let small = Hooked::on(&SMALL_GROUPS);
    let mapped = p.map(all_at(object));
    drop(small);
    c.check("each group of a map shows its own page")
        .equals((mapped, entries(space)), (Ok(AT), writable));
    let inner = (AT + 2 * PAGE, PAGE);
    p.protect(inner, Permissions::NONE).expect("protect");
    let [first, second, third, last] = writable;
    c.check("a protect of an inner page to no access takes this page")
        .equals(entries(space), [first, second, None, last]);
    p.protect(inner, Permissions::READ).expect("protect");
    c.check("and one back to read access gives the same page")
        .equals(entries(space), [first, second, read_only[2], last]);
    p.protect(inner, Permissions::READ_WRITE).expect("protect");
    p.protect(inner, Permissions::READ).expect("protect");
    c.check("a page that loses only write access stays uncached")
        .equals(entries(space), [first, second, read_only[2], last]);
    p.protect(inner, Permissions::READ_WRITE).expect("protect");
    c.check("and gets it back").equals(
        (
            entries(space),
            p.proxy.call(syscall::RANDOM, [inner.0, 8, 0, 0, 0]),
        ),
        ([first, second, third, last], Err(INVALID)),
    );
    p.unmap(AT, LENGTH).expect("unmap");

    let other = drive(&mut p.proxy, list, disks.transitional);
    let second = registers(&mut p, other);
    mixed(c, &mut p, [(device, object), (other, second)]);
}

/// The registers of two devices in turn, one page each.
fn mixed(c: &mut Checks, p: &mut Client, devices: [(Handle, Handle); 2]) {
    let [(_, first), (stopped, second)] = devices;
    for page in 0..2 * WATCHED_PAGES {
        let object = if page % 2 == 0 { first } else { second };
        let request = MapRequest {
            address: AT + page * PAGE,
            offset: page / 2 * PAGE,
            length: PAGE,
            ..all_at(object)
        };
        p.map(request).expect("map a page");
    }
    let whole = (AT, 2 * LENGTH);

    let before = LOOKS.load(Ordering::Relaxed);
    let result = p.protect(whole, Permissions::READ);
    c.check("a protect of many ranges looks at each published device state")
        .equals(
            (result, LOOKS.load(Ordering::Relaxed) - before),
            (Ok(0), 2 * WATCHED_PAGES),
        );
    let held = Hooked::on(&HOLD);
    stop(&mut p.proxy, stopped).expect("device_stop");
    c.check("it is refused if any of them has stopped").equals(
        [Permissions::READ_WRITE, Permissions::NONE]
            .map(|permissions| p.protect(whole, permissions)),
        [Err(MISSING); 2],
    );
    drop(held);
    assert_eq!(ends_as(p, stopped), DeviceState::Ended);

    let ram = p.create(PAGE, RW).expect("memory_create");
    let into = MapRequest {
        address: AT + PAGE,
        flags: MAP_IN_RESERVED,
        ..read_write(ram, PAGE)
    };
    c.check("a program can name a withdrawn range and map something else there")
        .equals(
            (p.map(into), p.query(AT + PAGE).map(|range| range.kind)),
            (Ok(AT + PAGE), Ok(KIND_ANONYMOUS)),
        );
}

/// Begins a map of `object`, a handle of the program, in any address space.
fn begin_map(
    p: &Client,
    (object, space): (Handle, object_arena::ObjectId),
) -> Result<(), AxiomError> {
    let caller = process::object_id(p.proxy.process()).expect("its process");
    let begun = with_objects(|arena, _| {
        let object = process::with_handles_taken(arena, caller, |_, handles| {
            handles.get(
                object,
                handle_table::Access::new(abi::ObjectKind::MemoryRegion, Rights::READ),
            )
        })?;
        let new = NewMapping {
            target: Target::At(AT + 2 * LENGTH, mapping_table::Placement::InFree),
            length: LENGTH,
            mapping: mapping_table::Mapping {
                object,
                offset: 0,
                permissions: Permissions::READ,
                maximum: Permissions::READ,
            },
        };
        address_space::begin_map(arena, space, new).map(|_| ())
    });
    match begun {
        Ok(()) => Ok(()),
        Err(Refused::Failed(error)) => Err(error),
        Err(Refused::Changing) => panic!("a range that nobody changes"),
    }
}

/// Calls with a pointer into the registers. Pages of RAM lie directly before them.
fn refused_as_memory(c: &mut Checks, p: &mut Client) {
    let ram = AT - PAGE;
    p.map_new(ram, PAGE).expect("map a page");
    let space = raw(p.space);
    let word = STORED;
    let receiver = p
        .proxy
        .call(syscall::FAULT_PORT_CREATE, [0; 5])
        .expect("fault port");
    let calls = [
        ("random", syscall::RANDOM, [AT, 8, 0, 0, 0]),
        ("random across", syscall::RANDOM, [AT - 4, 8, 0, 0, 0]),
        (
            "address_space_info",
            syscall::ADDRESS_SPACE_INFO,
            [space, AT, 0, 0, 0],
        ),
        (
            "address_space_map",
            syscall::ADDRESS_SPACE_MAP,
            [space, AT + PAGE, 0, 0, 0],
        ),
        ("wait_any", syscall::WAIT_ANY, [AT, 1, 0, 0, 0]),
        ("atomic_wait", syscall::ATOMIC_WAIT, [AT, word, 0, 0, 0]),
        (
            "a private atomic_wait",
            syscall::ATOMIC_WAIT,
            [AT, word, u64::from(atomic::PRIVATE), 0, 0],
        ),
        ("atomic_wake", syscall::ATOMIC_WAKE, [AT, 1, 0, 0, 0]),
        (
            "fault_receive report",
            syscall::FAULT_RECEIVE,
            [receiver, AT, 0, 0, 0],
        ),
        (
            "fault_receive registers",
            syscall::FAULT_RECEIVE,
            [receiver, ram, AT, u64::from(FaultRegisters::WIRE_SIZE), 0],
        ),
        (
            "fault_answer",
            syscall::FAULT_ANSWER,
            [receiver, AT, 0, 0, 0],
        ),
    ];
    for (name, number, args) in calls {
        let result = p.proxy.call(number, args);
        c.check(&alloc::format!("{name} refuses a register"))
            .equals(result, Err(INVALID));
    }
    p.proxy.close(handle(receiver)).expect("close fault port");
    let wake = [AT, 1, u64::from(atomic::PRIVATE), 0, 0];
    c.check("a private atomic_wake finds nobody at one")
        .equals(p.proxy.call(syscall::ATOMIC_WAKE, wake), Ok(0));
    c.check("a buffer in the RAM before it can be used")
        .equals(p.proxy.call(syscall::RANDOM, [AT - 8, 8, 0, 0, 0]), Ok(8));
}

/// Starts a thread that stores to the first register until that faults, and waits
/// until it has done so.
fn poke(p: &mut Client) {
    let rounds = DATA + PAGE;
    p.proxy.write(rounds, &[0; 8]);
    let thread = p.proxy.create_thread().expect("thread_create");
    let start = start_of(Program::Poke, [AT, rounds]);
    let args = p.proxy.start_args(thread, &start);
    p.proxy
        .call(syscall::THREAD_START, args)
        .expect("thread_start");
    assert!(
        turns_until(|| p.bytes(rounds, 8) != [0; 8]),
        "the thread stores to the register"
    );
}

/// Whether a program has ended because it used the address.
fn has_faulted_at(p: &Proxy, address: u64) -> bool {
    matches!(p.end(), UserReturn::Fault(fault) if fault.address == Some(address))
}

/// Whether a call has ended the process, although threads of it may still be live.
fn is_marked(p: &Proxy) -> bool {
    let id = process::object_id(p.process()).expect("its process");
    with_objects(|arena, _| {
        let process = arena.get(id).expect("a process").as_process();
        process.is_ok_and(|process| matches!(process.state, ProcessState::Finished(_)))
    })
}

pub(super) fn after_a_stop(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut other, _) = root.program();

    // Nobody but this loop runs the kernel thread's steps.
    let (mut p, _, device) = driver(&root, place);
    let object = map_registers(&mut p, device);
    let small = Hooked::on(&SMALL_GROUPS);
    let held = Hooked::on(&HOLD);
    take_events();
    stop(&mut p.proxy, device).expect("device_stop");
    drop(held);
    let peer = super::peer::Peer::new();
    peer.load(p.proxy.space());
    let mut seen = alloc::vec![(watched_entries(), take_events())];
    for group in 0..WATCHED_PAGES {
        if group == WATCHED_PAGES - 1 {
            let span = mapping_table::Span::new(AT, LENGTH).expect("register range");
            peer.hold(p.proxy.space(), (span, 0));
        }
        reaper::run();
        seen.push((watched_entries(), take_events()));
    }
    // Neither the last removal step nor a later poll can wait in place.
    // The peer still holds its answer while both rounds return.
    reaper::run();
    assert_eq!(
        (watched_entries(), take_events(), left_at_start()),
        (0, 0, None)
    );
    peer.release_reply();

    let deadline = clock::ticks() + 200;
    loop {
        reaper::run();
        let events = take_events();
        if events != 0 {
            seen.push((watched_entries(), events));
            break;
        }
        assert!(clock::ticks() < deadline, "withdrawal did not finish");
    }
    drop(peer);
    c.check("the registers go one group in each step, and then none is left")
        .equals(
            seen,
            alloc::vec![
                (4, trace([Event::Closed])),
                (3, 0),
                (2, 0),
                (1, 0),
                (0, 0),
                (0, trace([Event::Withdrawn])),
            ],
        );
    drop(small);
    c.check("the reset begins only after that").equals(
        (ends_as(&mut p, device), take_events(), left_at_start()),
        (DeviceState::Ended, TEARDOWN & 0xffff, Some(0)),
    );

    c.check("a new use of the old object is refused, whatever it asks for")
        .equals(
            [
                p.map(MapRequest {
                    address: 0,
                    ..all_at(object)
                }),
                p.map(MapRequest {
                    offset: LENGTH,
                    ..all_at(object)
                }),
            ],
            [Err(MISSING); 2],
        );
    c.check("the range is reserved, so no other mapping gets it")
        .equals(
            (
                p.query(AT).map(|range| (range.state, range.length)),
                p.map_new(AT, PAGE),
            ),
            (Ok((STATE_RESERVED, LENGTH)), Err(AxiomError::AlreadyExists)),
        );
    p.unmap(AT, LENGTH).expect("unmap");
    c.check("the program can free it")
        .equals(p.query(AT).map(|range| range.state), Ok(STATE_FREE));
    p.map_new(AT, PAGE).expect("map a page");
    c.check("and map RAM there")
        .equals(p.query(AT).map(|range| range.kind), Ok(KIND_ANONYMOUS));
    p.unmap(AT, PAGE).expect("unmap");

    let list = share_root(&root, &p);
    let next = drive(&mut p.proxy, list, place);
    c.check("the old object shows nothing of the next use")
        .equals(p.map(all_at(object)), Err(MISSING));
    map_registers(&mut p, next);
    let copy = share(&p.proxy, (next, Rights::READ), &other);
    poke(&mut p);
    take_events();
    stop(&mut p.proxy, next).expect("device_stop");
    c.check("a thread that stores to a register faults after the stop")
        .equals(
            settles(|| process::try_wait(p.proxy.process()) != Ok(None))
                && has_faulted_at(&p.proxy, AT),
            true,
        );
    c.check("no page showed them when the reset began").equals(
        (
            wait(&mut other, copy, FOREVER),
            take_events(),
            left_at_start(),
        ),
        (Ok(DeviceState::Ended), TEARDOWN, Some(0)),
    );
    drop(p);

    let (mut p, _, device) = driver(&root, place);
    map_registers(&mut p, device);
    p.proxy.close(device).expect("close");
    assert!(place.settles_as(DeviceState::Free), "it ends");
    c.check("the last handle takes the registers too")
        .equals((left_at_start(), watched_entries()), (Some(0), 0));
    p.proxy.read_around(0, AT + PAGE);
    p.proxy.post(syscall::TICKS, [0; 5]);
    c.check("a read of one ends the program")
        .equals(has_faulted_at(&p.proxy, AT + PAGE), true);
    drop(p);

    let (mut p, _, device) = driver(&root, place);
    map_registers(&mut p, device);
    let copy = share(&p.proxy, (device, Rights::READ), &other);
    take_events();
    p.proxy.post(syscall::EXIT, [7, 0, 0, 0, 0]);
    assert!(place.settles_as(DeviceState::Free), "it ends");
    c.check("so does the end of the driver").equals(
        (
            wait(&mut other, copy, FOREVER),
            take_events(),
            left_at_start(),
        ),
        (Ok(DeviceState::Ended), TEARDOWN, Some(0)),
    );
    drop(p);

    two_devices(c, (disks, &root));
}

/// A new handle to the root for a program.
fn share_root(root: &Root, p: &Client) -> Handle {
    process::delegate_into(p.proxy.process(), root.0, ROOT_RIGHTS).expect("delegate")
}

fn two_devices(c: &mut Checks, (disks, root): (Disks, &Root)) {
    let (mut p, list, first) = driver(root, disks.modern);
    let second = drive(&mut p.proxy, list, disks.transitional);
    map_registers(&mut p, first);
    let object = registers(&mut p, second);
    let kept = AT + LENGTH;
    p.map(MapRequest {
        address: kept,
        ..all_at(object)
    })
    .expect("map the registers");
    store(&mut p, kept);

    stop(&mut p.proxy, first).expect("device_stop");
    c.check("a stop takes no register of another device")
        .equals(
            (ends_as(&mut p, first), watched_entries(), p.load(kept)),
            (DeviceState::Ended, 0, STORED),
        );
}

/// A call of a sibling that changes the mapping of the registers.
type ChangeCall = fn(&mut Client, Handle) -> (u64, [u64; 5]);

const CHANGES: [(&str, ChangeCall); 3] = [
    ("a map", |p, object| {
        p.unmap(AT, LENGTH).expect("unmap");
        p.map_args(all_at(object))
    }),
    ("a protect", |p, _| {
        p.protect_args((AT, LENGTH), Permissions::READ)
    }),
    ("an unmap", |p, _| p.unmap_args(AT, LENGTH)),
];

/// Lets `sibling` begin a change of one page in each group, which stays after the
/// first one until [`release_changes`].
fn begin_beside(p: &mut Client, sibling: &mut Sibling, (change, object): (ChangeCall, Handle)) {
    let (number, args) = change(p, object);
    hold_changes();
    sibling.post(number, args);
    let space = p.hooks();
    assert!(
        turns_until(|| space.is_changing(AT) && watched_entries() != 0),
        "the change has begun"
    );
}

pub(super) fn beside_changes(c: &mut Checks, disks: Disks) {
    /// Rounds of the kernel thread in which nothing may happen.
    const ROUNDS: usize = 50;

    let place = disks.modern;
    let root = Root::new();
    let (mut other, _) = root.program();
    let _small = Hooked::on(&SMALL_GROUPS);
    let stays = || {
        for _ in 0..ROUNDS {
            crate::scheduler::kernel_yield();
        }
        (take_events(), left_at_start())
    };

    for (name, change) in CHANGES {
        let (mut p, _, device) = driver(&root, place);
        let mut sibling = p.proxy.sibling();
        let object = map_registers(&mut p, device);
        begin_beside(&mut p, &mut sibling, (change, object));
        take_events();
        stop(&mut p.proxy, device).expect("device_stop");
        let meanwhile = stays();
        release_changes();
        c.check(&alloc::format!("the reset waits for {name} that had begun"))
            .equals(meanwhile, (trace([Event::Closed]), None));
        let result = sibling.finish();
        c.check("which succeeds, and then no page shows a register")
            .equals(
                (
                    result.is_ok(),
                    ends_as(&mut p, device),
                    take_events(),
                    left_at_start(),
                    watched_entries(),
                ),
                (true, DeviceState::Ended, TEARDOWN & 0xf_ffff, Some(0), 0),
            );
        drop(p);

        let (mut p, _, device) = driver(&root, place);
        let (mut sibling, mut ending) = (p.proxy.sibling(), p.proxy.sibling());
        let copy = share(&p.proxy, (device, Rights::READ), &other);
        let object = map_registers(&mut p, device);
        begin_beside(&mut p, &mut sibling, (change, object));
        take_events();
        stop(&mut p.proxy, device).expect("device_stop");
        ending.post(syscall::EXIT, [7, 0, 0, 0, 0]);
        assert!(turns_until(|| is_marked(&p.proxy)), "the process has ended");
        let meanwhile = stays();
        let has_settled = process::try_wait(p.proxy.process()) != Ok(None);
        release_changes();
        c.check("an exit meanwhile does not end that wait").equals(
            (meanwhile, has_settled),
            ((trace([Event::Closed]), None), false),
        );
        c.check("the reset begins after the last thread has stopped")
            .equals(
                (
                    wait(&mut other, copy, FOREVER),
                    take_events(),
                    left_at_start(),
                    p.proxy.end(),
                ),
                (
                    Ok(DeviceState::Ended),
                    TEARDOWN & 0xf_ffff,
                    Some(0),
                    UserReturn::Exited(7),
                ),
            );
        other.close(copy).expect("close");
    }

    let (mut p, _, device) = driver(&root, place);
    map_registers(&mut p, device);
    let held = Hooked::on(&HOLD);
    stop(&mut p.proxy, device).expect("device_stop");
    c.check("a protect after the stop is refused, also with a bad request")
        .equals(
            [Permissions::READ, Permissions::READ_EXECUTE]
                .map(|permissions| p.protect((AT, LENGTH), permissions)),
            [Err(MISSING); 2],
        );
    c.check("an unmap after the stop succeeds")
        .equals((p.unmap(AT, LENGTH), watched_entries()), (Ok(0), 0));
    drop(held);
    c.check("and leaves nothing to withdraw").equals(
        (
            ends_as(&mut p, device),
            p.query(AT).map(|range| range.state),
        ),
        (DeviceState::Ended, Ok(STATE_FREE)),
    );
}

pub(super) fn ended_withdrawal(c: &mut Checks, disks: Disks) {
    crate::console::println!(
        "udev-negative: confirming a register withdrawal after the driver ends"
    );
    let place = disks.modern;
    let root = Root::new();
    let (mut p, _, device) = driver(&root, place);
    let (mut manager, _) = root.program();
    let copy = share(&p.proxy, (device, Rights::READ), &manager);
    map_registers(&mut p, device);
    take_events();
    let small = Hooked::on(&SMALL_GROUPS);
    let held = Hooked::on(&HOLD);
    stop(&mut p.proxy, device).expect("device_stop");
    drop(held);

    let peer = super::peer::Peer::new();
    let space = p.proxy.space();
    peer.load(space);
    reaper::run();
    assert_eq!(watched_entries(), WATCHED_PAGES - 1);
    let id = process::object_id(p.proxy.process()).expect("driver");
    with_objects(|arena, _| process::end(arena, id, ProcessState::Finished(UserReturn::Exited(7))));

    let span = mapping_table::Span::new(AT, LENGTH).expect("register range");
    peer.hold(space, (span, WATCHED_PAGES - 1));
    reaper::run();
    c.check("the ended driver's changed prefix is confirmed before reset")
        .equals(left_at_start(), None);
    peer.release_reply();
    drop(peer);
    drop(small);
    assert_eq!(wait(&mut manager, copy, FOREVER), Ok(DeviceState::Ended));
    assert_eq!(p.proxy.end(), UserReturn::Exited(7));
    assert!(place.settles_as(DeviceState::Free));
}

pub(super) fn without_memory(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let (mut p, _, device) = driver(&root, disks.modern);
    let object = registers(&mut p, device);

    // The range crosses from one page table into the next, and neither exists.
    let across = AT + 0x1000_0000 - 2 * PAGE;
    let request = MapRequest {
        address: across,
        ..all_at(object)
    };
    let before = p.space_info();
    let taken = memory::take_every_frame();
    let refused = p.map(request);
    let after = p.space_info();
    memory::give_back(taken);
    c.check("a map without a frame for its page tables has no effect")
        .equals((refused, after), (Err(FULL), before));
    c.check("it succeeds later")
        .equals(p.map(request), Ok(across));
    p.unmap(across, LENGTH).expect("unmap");

    // Each page is a range of its own, one of them without access, and the table of
    // ranges is full.
    map_registers(&mut p, device);
    for (page, permissions) in [(1, Permissions::READ), (3, Permissions::NONE)] {
        p.protect((AT + page * PAGE, PAGE), permissions)
            .expect("protect");
    }
    let mut next = AT + 0x2000_0000;
    let full = loop {
        match p.reserve(next, PAGE) {
            Ok(_) => next += 2 * PAGE,
            Err(error) => break error,
        }
    };
    assert_eq!(full, FULL, "the table is full");
    let entries = watched_entries();
    let taken = memory::take_every_frame();
    stop(&mut p.proxy, device).expect("device_stop");
    let ended = ends_as(&mut p, device);
    memory::give_back(taken);
    c.check("a withdrawal needs no frame and no range").equals(
        (
            entries,
            ended,
            left_at_start(),
            watched_entries(),
            state(&mut p.proxy, device),
        ),
        (3, DeviceState::Ended, Some(0), 0, DeviceState::Ended),
    );
    c.check("a range without access goes too").equals(
        [0, 1, 2, 3].map(|page| p.query(AT + page * PAGE).map(|range| range.state)),
        [Ok(STATE_RESERVED); 4],
    );
}
