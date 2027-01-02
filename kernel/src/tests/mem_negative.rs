//! `test-mem-negative`: what the memory calls refuse, in which order, and
//! that a refused call has no effect (ADR 0045).
//!
//! - **Arguments:** sizes, lengths, addresses, rights, permissions, flags,
//!   records, and handles.
//! - **Order:** a call with several mistakes returns the error of the first
//!   one in the table of the ADR.
//! - **Ranges:** overlaps, free pages, and reservations.
//! - **Permissions:** a protect never goes above the maximum of a mapping, so
//!   program code never becomes writable, and data never executable.
//! - **Limits:** ranges, handles, objects, frames, and addresses. After each,
//!   the program goes on.
//! - **Isolation:** no memory object leaves its process, and a 1.0 program
//!   reaches none of this.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::memory::{
    CACHE_NORMAL, CACHE_UNCACHED, CACHE_WRITE_COMBINING, MAP_IN_RESERVED, MapRequest, Permissions,
    STATE_FREE, STATE_MAPPED,
};
use abi::{AxiomError, Handle, Rights, process as layout, syscall, user};
use alloc::vec::Vec;
use core::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, Ordering::AcqRel, Ordering::Acquire, Ordering::Relaxed,
    Ordering::Release,
};
use handle_table::Access;
use mapping_table::Span;
use object_arena::ObjectId;

use crate::memory::{self, frame};
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::{self, Object, address_space};
use crate::process;
use crate::process::usermode::CODE_BASE;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::mem_client::{ALL, BUFFER, Client, FREE, PAGE, RW, raw, read_write};
use crate::tests::proxy::Proxy;

const INVALID: AxiomError = AxiomError::InvalidArgument;
/// The most ranges in one address space.
const MAX_RANGES: usize = mapping_table::MAX_RANGES;
/// Address of a kernel page, which no call may touch.
const KERNEL: u64 = crate::arch::testing::KERNEL_TEST_ADDRESS;

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let ledger = assert_recount(PrivateBacking::default());
    let mut c = Checks::new("mem-negative");
    let (mut p, handles) = Client::new(&[
        (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
        (boot.console, Rights::READ | Rights::WRITE),
    ]);
    let (root, console) = match handles.as_slice() {
        &[root, console] => (root, console),
        _ => panic!("two handles"),
    };

    creation(&mut c, &mut p);
    assert_recount(PrivateBacking::default());
    handles_refused(&mut c, &mut p, console);
    requests(&mut c, &mut p, console);
    order(&mut c, &mut p, console);
    overlaps(&mut c, &mut p);
    unmaps(&mut c, &mut p);
    protects(&mut c, &mut p);
    cache_modes(&mut c, &mut p);
    reservations_and_queries(&mut c, &mut p);
    wide_space(&mut c, &mut p);
    never_leaves(&mut c, &mut p, root);
    ranges_run_out(&mut c, &mut p);
    handles_run_out(&mut c, &mut p);
    objects_run_out(&mut c, &mut p);
    object_slots_lost(&mut c, &mut p);
    frames_run_out(&mut c, &mut p);

    drop(p);
    c.check("a program that ends gives everything back")
        .equals(&counts(), &baseline);
    old_program(&mut c);
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.check("every count is back at its baseline")
        .equals(&counts(), &baseline);
    c.finish();
}

fn creation(c: &mut Checks, p: &mut Client) {
    let before = counts();
    let rw = u64::from(RW.bits());
    for (name, args, error) in [
        ("a size of zero is refused", [0, rw, 0], INVALID),
        ("so is a part of a page", [PAGE + 1, rw, 0], INVALID),
        (
            "a size near the end of the numbers is OutOfMemory",
            [u64::MAX - (PAGE - 1), rw, 0],
            AxiomError::OutOfMemory,
        ),
        (
            "and so is all of memory",
            [frames_left() * PAGE, rw, 0],
            AxiomError::OutOfMemory,
        ),
        (
            "ADMIN is not a right of memory",
            [PAGE, u64::from((RW | Rights::ADMIN).bits()), 0],
            INVALID,
        ),
        ("an unknown right is refused", [PAGE, 1 << 15, 0], INVALID),
        ("a right above 16 bits too", [PAGE, 1 << 32, 0], INVALID),
        ("and an unknown flag", [PAGE, rw, 1], INVALID),
    ] {
        let [size, rights, flags] = args;
        c.check(name).equals(
            p.proxy
                .call(syscall::MEMORY_CREATE, [size, rights, flags, 0, 0]),
            Err(error),
        );
    }
    c.check("no refused creation left anything")
        .equals(&counts(), &before);
}

/// Frames that a program could ask for.
fn frames_left() -> u64 {
    let stats = memory::stats().expect("memory stats");
    stats.usable_frames - stats.frames_in_use
}

fn handles_refused(c: &mut Checks, p: &mut Client, console: Handle) {
    let unreadable = p.create(PAGE, Rights::WRITE).expect("create");
    let closed = p.create(PAGE, RW).expect("create");
    p.proxy.close(closed).expect("close");
    c.check("memory_info needs READ")
        .equals(p.info(unreadable), Err(AxiomError::AccessDenied));
    c.check("a closed handle is refused")
        .equals(p.info(closed), Err(AxiomError::InvalidHandle));
    c.check("so is another kind")
        .equals(p.info(console), Err(AxiomError::WrongKind));

    let space = p.space;
    c.check("an address space cannot be copied").equals(
        p.proxy.duplicate(space, Rights::READ),
        Err(AxiomError::AccessDenied),
    );
    for (name, number) in [
        (
            "a console is no address space to map in",
            syscall::ADDRESS_SPACE_MAP,
        ),
        ("to reserve in", syscall::ADDRESS_SPACE_RESERVE),
        ("to unmap in", syscall::ADDRESS_SPACE_UNMAP),
        ("to query", syscall::ADDRESS_SPACE_QUERY),
        ("to protect in", syscall::ADDRESS_SPACE_PROTECT),
        ("or to describe", syscall::ADDRESS_SPACE_INFO),
    ] {
        // Every other argument is wrong too, and the handle decides.
        c.check(name).equals(
            p.proxy.call(number, [raw(console), 1, 1, 9, 0]),
            Err(AxiomError::WrongKind),
        );
    }
    let read_only_page = CODE_BASE;
    for (name, pointer) in [
        ("a record goes to no unmapped page", FREE),
        ("to no read-only page", read_only_page),
        ("and to no kernel page", KERNEL),
    ] {
        let args = [raw(space), pointer, 0, 0, 0];
        c.check(name).equals(
            p.proxy.call(syscall::ADDRESS_SPACE_INFO, args),
            Err(INVALID),
        );
    }
    p.proxy.close(unreadable).expect("close");
}

/// Changes one field of a valid request.
type Change = fn(&mut MapRequest);

fn requests(c: &mut Checks, p: &mut Client, console: Handle) {
    let object = p.create(4 * PAGE, ALL).expect("create");
    let valid = MapRequest {
        address: FREE,
        ..read_write(object, 2 * PAGE)
    };
    let before = (counts(), p.space_info());
    let changes: [(&str, Change, AxiomError); 21] = [
        ("a length of zero", |r| r.length = 0, INVALID),
        ("a part of a page", |r| r.length = PAGE + 1, INVALID),
        ("an address inside a page", |r| r.address += 8, INVALID),
        ("an offset inside a page", |r| r.offset = 8, INVALID),
        (
            "an address below the window",
            |r| r.address = user::WINDOW_START - PAGE,
            INVALID,
        ),
        (
            "an end above the window",
            |r| r.address = user::WINDOW_END - PAGE,
            INVALID,
        ),
        ("an address in the kernel", |r| r.address = KERNEL, INVALID),
        (
            "an address that wraps around",
            |r| r.address = u64::MAX - (PAGE - 1),
            INVALID,
        ),
        (
            "a length that wraps around",
            |r| r.length = u64::MAX - (PAGE - 1),
            INVALID,
        ),
        (
            "an offset that wraps around",
            |r| r.offset = u64::MAX - (PAGE - 1),
            INVALID,
        ),
        ("an unknown permission", |r| r.permissions |= 8, INVALID),
        ("an unknown maximum", |r| r.maximum |= 8, INVALID),
        ("an unknown flag", |r| r.flags = 2, INVALID),
        ("a reserved field that is set", |r| r.reserved = 1, INVALID),
        (
            "the flag without a fixed address",
            |r| (r.flags, r.address) = (MAP_IN_RESERVED, 0),
            INVALID,
        ),
        (
            "write without read",
            |r| (r.permissions, r.maximum) = (0, 2),
            INVALID,
        ),
        (
            "write with execute",
            |r| (r.permissions, r.maximum) = (7, 7),
            INVALID,
        ),
        (
            "more than the maximum",
            |r| r.maximum = Permissions::READ.bits(),
            AxiomError::AccessDenied,
        ),
        (
            "a range past the end of the object",
            |r| r.offset = 3 * PAGE,
            INVALID,
        ),
        (
            "a stale object",
            |r| r.object ^= 1 << 16,
            AxiomError::InvalidHandle,
        ),
        (
            "an object above 32 bits",
            |r| r.object |= 1 << 32,
            AxiomError::InvalidHandle,
        ),
    ];
    for (name, change, error) in changes {
        let mut request = valid;
        change(&mut request);
        c.check(name).equals(p.map(request), Err(error));
    }
    let of_console = MapRequest {
        object: raw(console),
        ..valid
    };
    c.check("a map of another kind of object")
        .equals(p.map(of_console), Err(AxiomError::WrongKind));

    let read_only = p
        .proxy
        .duplicate(object, Rights::READ)
        .expect("a handle with fewer rights");
    for (name, permissions, maximum) in [
        ("a writable map needs WRITE", 3, 3),
        ("so does a writable maximum", 1, 3),
        ("an executable maximum needs EXECUTE", 1, 5),
    ] {
        let request = MapRequest {
            object: raw(read_only),
            permissions,
            maximum,
            ..valid
        };
        c.check(name)
            .equals(p.map(request), Err(AxiomError::AccessDenied));
    }
    p.proxy.close(read_only).expect("close");

    for (name, pointer) in [
        ("a request on an unmapped page", FREE),
        ("a request in the kernel", KERNEL),
        ("a request that runs off its page", CODE_BASE + PAGE - 8),
    ] {
        c.check(name).equals(
            p.proxy
                .call(syscall::ADDRESS_SPACE_MAP, [raw(p.space), pointer, 0, 0, 0]),
            Err(INVALID),
        );
    }
    c.check("no refused map had an effect")
        .equals((counts(), p.space_info()), before);
    p.proxy.close(object).expect("close");
}

/// Requests with two mistakes each: the first one in the order counts.
fn order(c: &mut Checks, p: &mut Client, console: Handle) {
    let object = p.create(PAGE, Rights::READ).expect("create");
    let (guard, _) = layout::STACK_REGION;
    let valid = MapRequest {
        address: FREE,
        permissions: 1,
        maximum: 1,
        ..read_write(object, PAGE)
    };
    for (name, request, error) in [
        (
            "a wrong range counts before permissions above the maximum",
            MapRequest {
                length: 0,
                permissions: 3,
                ..valid
            },
            INVALID,
        ),
        (
            "permissions above the maximum count before the object",
            MapRequest {
                object: raw(console),
                permissions: 3,
                ..valid
            },
            AxiomError::AccessDenied,
        ),
        (
            "the object's rights count before its range",
            MapRequest {
                offset: PAGE,
                maximum: 3,
                ..valid
            },
            AxiomError::AccessDenied,
        ),
        (
            "the object's range counts before an overlap",
            MapRequest {
                offset: PAGE,
                address: guard,
                ..valid
            },
            INVALID,
        ),
    ] {
        c.check(name).equals(p.map(request), Err(error));
    }
    p.proxy.close(object).expect("close");
}

fn overlaps(c: &mut Checks, p: &mut Client) {
    let object = p.create(4 * PAGE, RW).expect("create");
    p.map_new(FREE + 2 * PAGE, 2 * PAGE).expect("map");
    p.proxy.write(FREE + 2 * PAGE, b"mine");
    p.reserve(FREE + 8 * PAGE, 2 * PAGE).expect("reserve");
    let (guard, end) = layout::STACK_REGION;
    let before = (counts(), p.space_info());

    let at = |address, length, flags| MapRequest {
        address,
        flags,
        ..read_write(object, length)
    };
    for (name, request, error) in [
        (
            "a map over the front of a mapping",
            at(FREE + PAGE, 2 * PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "over its back",
            at(FREE + 3 * PAGE, 2 * PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "over all of it",
            at(FREE + PAGE, 4 * PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "over a reservation",
            at(FREE + 9 * PAGE, PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "over the stack",
            at(end - PAGE, PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "over the guard page of the stack",
            at(guard, PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "over the program",
            at(CODE_BASE, PAGE, 0),
            AxiomError::AlreadyExists,
        ),
        (
            "the flag in a free range",
            at(FREE, PAGE, MAP_IN_RESERVED),
            AxiomError::NotFound,
        ),
        (
            "the flag over a mapping",
            at(FREE + 2 * PAGE, PAGE, MAP_IN_RESERVED),
            AxiomError::AlreadyExists,
        ),
        (
            "the flag over a mapping and a free page",
            at(FREE + 3 * PAGE, 2 * PAGE, MAP_IN_RESERVED),
            AxiomError::AlreadyExists,
        ),
        (
            "the flag half in a reservation",
            at(FREE + 9 * PAGE, 2 * PAGE, MAP_IN_RESERVED),
            AxiomError::NotFound,
        ),
    ] {
        c.check(name).equals(p.map(request), Err(error));
    }
    c.check("a reservation over a mapping").equals(
        p.reserve(FREE + 3 * PAGE, 2 * PAGE),
        Err(AxiomError::AlreadyExists),
    );
    c.check("no refused overlap had an effect")
        .equals((counts(), p.space_info()), before);
    c.check("and the mapping kept its bytes")
        .equals(p.bytes(FREE + 2 * PAGE, 4), b"mine".to_vec());

    p.unmap(FREE + 2 * PAGE, 2 * PAGE).expect("unmap");
    p.unmap(FREE + 8 * PAGE, 2 * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
}

fn unmaps(c: &mut Checks, p: &mut Client) {
    p.map_new(FREE, 2 * PAGE).expect("map");
    let before = (counts(), p.space_info());
    for (name, address, length, error) in [
        ("an unmap of nothing", FREE, 0, INVALID),
        ("of a part of a page", FREE, 8, INVALID),
        ("from inside a page", FREE + 8, PAGE, INVALID),
        ("outside the window", user::WINDOW_END, PAGE, INVALID),
        ("at address zero", 0, PAGE, INVALID),
        ("that wraps around", FREE, u64::MAX - (PAGE - 1), INVALID),
        (
            "with a free page at the end",
            FREE,
            3 * PAGE,
            AxiomError::NotFound,
        ),
        (
            "with a free page at the front",
            FREE - PAGE,
            3 * PAGE,
            AxiomError::NotFound,
        ),
        (
            "of a free range",
            FREE + 8 * PAGE,
            PAGE,
            AxiomError::NotFound,
        ),
    ] {
        c.check(name).equals(p.unmap(address, length), Err(error));
    }
    c.check("with an unknown flag").equals(
        p.proxy.call(
            syscall::ADDRESS_SPACE_UNMAP,
            [raw(p.space), FREE, PAGE, 2, 0],
        ),
        Err(INVALID),
    );
    c.check("no refused unmap had an effect")
        .equals((counts(), p.space_info()), before);
    p.unmap(FREE, 2 * PAGE).expect("unmap");
}

fn protects(c: &mut Checks, p: &mut Client) {
    // Two mappings, the second one never writable, and then a reservation.
    let object = p.create(4 * PAGE, ALL).expect("create");
    p.map(MapRequest {
        address: FREE,
        ..read_write(object, 2 * PAGE)
    })
    .expect("map");
    p.map(MapRequest {
        address: FREE + 2 * PAGE,
        permissions: 1,
        maximum: 5,
        ..read_write(object, 2 * PAGE)
    })
    .expect("map");
    p.reserve(FREE + 4 * PAGE, PAGE).expect("reserve");
    let state = |p: &mut Client| {
        let ranges = [0, 2, 4].map(|page| p.query(FREE + page * PAGE));
        (counts(), p.space_info(), ranges)
    };
    let before = state(p);

    let missing = AxiomError::NotFound;
    let denied = AxiomError::AccessDenied;
    let (guard, end) = layout::STACK_REGION;
    for (name, (address, length), permissions, error) in [
        ("a protect of nothing", (FREE, 0), 1, INVALID),
        ("of a part of a page", (FREE, 8), 1, INVALID),
        ("from inside a page", (FREE + 8, PAGE), 1, INVALID),
        ("at address zero", (0, PAGE), 1, INVALID),
        ("beyond the window", (user::WINDOW_END, PAGE), 1, INVALID),
        ("of a kernel page", (KERNEL, PAGE), 1, INVALID),
        (
            "that wraps around",
            (FREE, u64::MAX - (PAGE - 1)),
            1,
            INVALID,
        ),
        ("with an unknown permission", (FREE, PAGE), 8, INVALID),
        ("with one above 32 bits", (FREE, PAGE), 1 << 32 | 1, INVALID),
        ("to write without read", (FREE, PAGE), 2, INVALID),
        ("to execute without read", (FREE, PAGE), 4, INVALID),
        ("to write and execute", (FREE, PAGE), 7, INVALID),
        ("of a free page", (FREE + 5 * PAGE, PAGE), 1, missing),
        ("of a reserved page", (FREE + 4 * PAGE, PAGE), 1, missing),
        ("with a reserved page last", (FREE, 5 * PAGE), 1, missing),
        (
            "with a free page first",
            (FREE - PAGE, 2 * PAGE),
            1,
            missing,
        ),
        ("of the guard page", (guard, PAGE), 1, missing),
        ("above the maximum", (FREE, PAGE), 5, denied),
        (
            "above it in the last page alone",
            (FREE, 3 * PAGE),
            3,
            denied,
        ),
        ("of program code, to write it", (CODE_BASE, PAGE), 3, denied),
        ("of the stack, to run it", (end - PAGE, PAGE), 5, denied),
        // With two mistakes, the first in the table counts.
        ("in a wrong range with a wrong set", (FREE, 0), 7, INVALID),
        (
            "of a free page, to write and execute",
            (0x1000, PAGE),
            7,
            INVALID,
        ),
        (
            "of a reserved page above a maximum",
            (FREE + 3 * PAGE, 2 * PAGE),
            3,
            missing,
        ),
    ] {
        let args = [raw(p.space), address, length, permissions, 0];
        c.check(name).equals(
            p.proxy.call(syscall::ADDRESS_SPACE_PROTECT, args),
            Err(error),
        );
    }
    c.check("no refused protect had an effect")
        .equals(state(p), before);

    p.unmap(FREE, 5 * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
}

/// Every object is ordinary memory. The other modes are for device memory,
/// and nothing accepts them.
fn cache_modes(c: &mut Checks, p: &mut Client) {
    let object = p.create(PAGE, RW).expect("create");
    p.map(MapRequest {
        address: FREE,
        ..read_write(object, PAGE)
    })
    .expect("map");
    c.check("an object and its mapping have the normal cache mode")
        .equals(
            (
                p.info(object).map(|info| info.cache_mode),
                p.query(FREE).map(|region| region.cache_mode),
            ),
            (Ok(CACHE_NORMAL), Ok(CACHE_NORMAL)),
        );
    for (name, mode) in [
        ("no creation takes the uncached mode", CACHE_UNCACHED),
        ("nor the write-combining one", CACHE_WRITE_COMBINING),
    ] {
        let args = [PAGE, u64::from(RW.bits()), u64::from(mode), 0, 0];
        c.check(name)
            .equals(p.proxy.call(syscall::MEMORY_CREATE, args), Err(INVALID));
    }
    p.unmap(FREE, PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
}

fn reservations_and_queries(c: &mut Checks, p: &mut Client) {
    let before = p.space_info();
    let window = user::WINDOW_END - user::WINDOW_START;
    for (name, address, length, error) in [
        ("a reservation of nothing", FREE, 0, INVALID),
        ("of nothing anywhere", 0, 0, INVALID),
        ("from inside a page", FREE + 1, PAGE, INVALID),
        ("below the window", user::WINDOW_START - PAGE, PAGE, INVALID),
        ("beyond it", user::WINDOW_END - PAGE, 2 * PAGE, INVALID),
        (
            "of more than any free range",
            0,
            window,
            AxiomError::OutOfMemory,
        ),
        (
            "of more than there are addresses",
            0,
            u64::MAX - (PAGE - 1),
            AxiomError::OutOfMemory,
        ),
    ] {
        c.check(name).equals(p.reserve(address, length), Err(error));
    }
    for (name, address) in [
        ("a query below the window", user::WINDOW_START - 1),
        ("at its end", user::WINDOW_END),
        ("and in the kernel", KERNEL),
    ] {
        c.check(name).equals(p.query(address), Err(INVALID));
    }
    c.check("the last address of the window can be queried")
        .equals(p.query(user::WINDOW_END - 1).is_ok(), true);
    c.check("no refused reservation had an effect")
        .equals(p.space_info(), before);
}

/// A local memory object and an address space stay in their process.
fn never_leaves(c: &mut Checks, p: &mut Client, root: Handle) {
    let object = p.create(PAGE, RW | Rights::DUPLICATE).expect("create");
    let kept = p.create(PAGE, RW).expect("create");
    let space = p.space;
    let (from, to) = p.proxy.channel().expect("channel");
    let hello = p
        .proxy
        .open(root, "bin/hello", u64::from(Rights::READ.bits()))
        .expect("open");
    let before = counts();

    c.check("a memory object without TRANSFER cannot be sent")
        .equals(
            p.proxy.send(from, b"x", &[(object, Rights::READ)]),
            Err(AxiomError::AccessDenied),
        );
    c.check("a handle without DUPLICATE is refused first")
        .equals(
            p.proxy.send(from, b"x", &[(kept, Rights::READ)]),
            Err(AxiomError::AccessDenied),
        );
    c.check("an address space cannot be sent").equals(
        p.proxy.send(from, b"x", &[(space, Rights::READ)]),
        Err(AxiomError::AccessDenied),
    );
    c.check("nor can a child get that memory object").equals(
        p.proxy.spawn(hello, &[(object, Rights::READ)], b""),
        Err(AxiomError::AccessDenied),
    );
    c.check("or an address space").equals(
        p.proxy.spawn(hello, &[(space, Rights::READ)], b""),
        Err(AxiomError::AccessDenied),
    );
    p.proxy.write(BUFFER, &object.to_raw().to_le_bytes());
    c.check("a memory object is nothing to wait for").equals(
        p.proxy.call(syscall::WAIT_ANY, [BUFFER, 1, 0, 0, 0]),
        Err(AxiomError::WrongKind),
    );
    c.check("no refused grant left anything")
        .equals(&counts(), &before);

    for handle in [object, kept, from, to, hello] {
        p.proxy.close(handle).expect("close");
    }
}

/// Reservations of one page each, with a free page between them.
fn ranges_run_out(c: &mut Checks, p: &mut Client) {
    let at = |index: usize| FREE + 2 * index as u64 * PAGE;
    // Three pages that later need a split.
    p.map_new(FREE - 4 * PAGE, 3 * PAGE).expect("map");
    let mut reserved = 0;
    let error = loop {
        match p.reserve(at(reserved), PAGE) {
            Ok(_) => reserved += 1,
            Err(error) => break error,
        }
    };
    c.check("an address space has a last range")
        .equals(error, AxiomError::OutOfMemory);
    // The program, its data, the stack, its guard, and the three pages.
    c.check("which is the range limit")
        .equals(reserved + 5, MAX_RANGES);

    let object = p.create(PAGE, RW).expect("create");
    let before = (counts(), p.space_info());
    c.check("a map then finds no room for its record").equals(
        p.map(MapRequest {
            address: at(reserved),
            ..read_write(object, PAGE)
        }),
        Err(AxiomError::OutOfMemory),
    );
    c.check("nor does an unmap that splits a range")
        .equals(p.unmap(FREE - 3 * PAGE, PAGE), Err(AxiomError::OutOfMemory));
    c.check("nor one at the edge of a range, which is a range until it is done")
        .equals(p.unmap(FREE - 4 * PAGE, PAGE), Err(AxiomError::OutOfMemory));
    c.check("nor a protect in its middle").equals(
        p.protect((FREE - 3 * PAGE, PAGE), Permissions::READ),
        Err(AxiomError::OutOfMemory),
    );
    c.check("and none has an effect")
        .equals((counts(), p.space_info()), before);
    c.check("a map inside a reservation of its size needs no room")
        .equals(
            p.map(MapRequest {
                address: at(0),
                flags: MAP_IN_RESERVED,
                ..read_write(object, PAGE)
            }),
            Ok(at(0)),
        );
    c.check("an unmap of a whole range needs none either")
        .equals(p.unmap(FREE - 4 * PAGE, 3 * PAGE), Ok(0));

    for index in 0..reserved {
        p.unmap(at(index), PAGE).expect("unmap");
    }
    p.proxy.close(object).expect("close");
    c.check("the ranges can be used again")
        .equals(p.map_new(FREE, PAGE), Ok(FREE));
    p.unmap(FREE, PAGE).expect("unmap");
}

fn handles_run_out(c: &mut Checks, p: &mut Client) {
    process::refuse_handle_growth(p.proxy.process(), true);
    let before = counts();
    let mut held = Vec::new();
    let error = loop {
        match p.create(PAGE, RW) {
            Ok(object) => held.push(object),
            Err(error) => break error,
        }
    };
    let full = counts();
    c.check("a creation without a free handle slot is OutOfMemory")
        .equals(error, AxiomError::OutOfMemory);
    c.check("so is another handle to the address space").equals(
        p.proxy.call(syscall::ADDRESS_SPACE_SELF, [0; 5]),
        Err(AxiomError::OutOfMemory),
    );
    c.check("and neither keeps anything")
        .equals(&counts(), &full);

    for object in held {
        p.proxy.close(object).expect("close");
    }
    process::refuse_handle_growth(p.proxy.process(), false);
    c.check("the closed objects are gone")
        .equals(&counts(), &before);
}

/// Mappings keep objects alive without a handle, so programs can use every object
/// of the kernel. One of them has too few ranges for that.
fn objects_run_out(c: &mut Checks, p: &mut Client) {
    objects::with_objects(|arena, _| {
        arena.refuse_growth(true);
    });
    let free = || objects::BOOT_OBJECT_SLOTS - objects::stats().live_objects;
    let before = counts();
    let mut others = Vec::new();
    while free() > MAPPED {
        let (mut other, _) = Client::new(&[]);
        map_objects(&mut other, MAPPED.min(free()));
        others.push(other);
    }
    c.check("one address space cannot hold every object")
        .equals(others.len() > 1, true);
    let left = free();
    map_objects(p, left);

    let full = counts();
    c.check("the kernel has a last object")
        .equals(objects::stats().live_objects, objects::BOOT_OBJECT_SLOTS);
    c.check("another one is refused").equals(
        p.map_new(FREE + bytes_of(left), PAGE),
        Err(AxiomError::OutOfMemory),
    );
    let refused: Vec<_> = others
        .iter_mut()
        .map(|other| other.create(PAGE, RW))
        .collect();
    c.check("to every program").equals(
        refused
            .iter()
            .all(|result| *result == Err(AxiomError::OutOfMemory)),
        true,
    );
    c.check("and no refusal leaves an object")
        .equals(&counts(), &full);

    p.unmap(FREE, PAGE).expect("unmap");
    c.check("an object that goes leaves its place to one")
        .equals(p.map_new(FREE, PAGE), Ok(FREE));
    c.check("and no more")
        .equals(p.create(PAGE, RW), Err(AxiomError::OutOfMemory));

    drop(others);
    p.unmap(FREE, bytes_of(left)).expect("unmap");
    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    c.check("the ends and one unmap free all of them")
        .equals(&counts(), &before);
}

/// Objects that one program maps in [`objects_run_out`]. Keeping each program
/// below the boot object count exercises exhaustion across several address spaces.
const MAPPED: usize = 240;

fn bytes_of(pages: usize) -> u64 {
    pages as u64 * PAGE
}

/// Maps `count` objects of a page each, one after the other from `FREE`.
fn map_objects(p: &mut Client, count: usize) {
    for index in 0..count {
        p.map_new(FREE + bytes_of(index), PAGE)
            .expect("map an object");
    }
}

/// Others take the last object slots while a call clears its pages. The hook
/// for dropped pages checks that they go outside the lock.
fn object_slots_lost(c: &mut Checks, p: &mut Client) {
    let before = counts();
    p.proxy.post(
        syscall::MEMORY_CREATE,
        [1000 * PAGE, u64::from(RW.bits()), 0, 0, 0],
    );
    p.give_turns(3);
    let mut others = Vec::new();
    objects::with_objects(|arena, _| {
        arena.refuse_growth(true);
        while let Ok(id) = arena.insert(Object::Heap) {
            others.push(id);
        }
    });

    c.check("a creation that has no object slot at its end")
        .equals(p.proxy.finish(), Err(AxiomError::OutOfMemory));
    for id in others {
        objects::release(&[id]);
    }
    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    c.check("gives its pages back").equals(&counts(), &before);
}

/// Every frame but the reserve is in one object.
fn frames_run_out(c: &mut Checks, p: &mut Client) {
    // A creation that runs short takes back the spare stacks first.
    process::usermode::drain_spare_stacks();
    let before = counts();
    let most = frames_left() - frame::FRAME_RESERVE;
    c.check("one page more than the free frames is refused")
        .equals(
            p.create((most + 1) * PAGE, RW),
            Err(AxiomError::OutOfMemory),
        );
    let object = p.create(most * PAGE, RW).expect("create");
    c.check("an object can hold every frame but the reserve")
        .equals(frames_left(), frame::FRAME_RESERVE);
    c.check("then no page is left for another object")
        .equals(p.create(PAGE, RW), Err(AxiomError::OutOfMemory));

    // The first range has no page tables yet.
    let far = |address| MapRequest {
        address,
        ..read_write(object, 4 * PAGE)
    };
    let new_tables = FREE + 0x1000_0000;
    c.check("a map still finds frames for its page tables")
        .equals(p.map(far(new_tables)), Ok(new_tables));
    p.unmap(new_tables, 4 * PAGE).expect("unmap");

    let taken = memory::take_every_frame();
    // The range crosses from one new page table into the next.
    let across = new_tables + 0x40_0000 - 2 * PAGE;
    let full = (counts(), p.space_info());
    c.check("without a frame for them, it is refused")
        .equals(p.map(far(across)), Err(AxiomError::OutOfMemory));
    c.check("and has no effect")
        .equals((counts(), p.space_info()), full);
    c.check("its range is free")
        .equals(p.query(across).map(|range| range.state), Ok(STATE_FREE));
    p.map(MapRequest {
        permissions: 0,
        ..far(across)
    })
    .expect("a map without permissions needs no page table");
    c.check("a protect without a frame for its page tables is refused too")
        .equals(
            p.protect((across, 4 * PAGE), Permissions::READ),
            Err(AxiomError::OutOfMemory),
        );
    c.check("and leaves the permissions as they were").equals(
        p.query(across)
            .map(|range| (range.length, range.permissions)),
        Ok((4 * PAGE, 0)),
    );
    p.unmap(across, 4 * PAGE).expect("unmap");
    memory::give_back(taken);
    c.check("with frames, the same map succeeds")
        .equals(p.map(far(across)), Ok(across));
    c.check("and is there")
        .equals(p.query(across).map(|range| range.state), Ok(STATE_MAPPED));

    p.unmap(across, 4 * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
    // Page tables stay until the program ends.
    c.check("the pages come back").equals(
        counts().user_pages == before.user_pages
            && counts().memory_objects == before.memory_objects,
        true,
    );
}

/// A program built for version 1.0 (ADR 0044).
fn old_program(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, handles) =
        Proxy::new(&[(boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE)]);
    let root = *handles.first().expect("one handle");
    let before = counts();
    for number in syscall::PROVISIONAL..=syscall::ADDRESS_SPACE_PROTECT + 1 {
        assert_eq!(
            p.call(number, [PAGE, u64::from(RW.bits()), 0, 0, 0]),
            Err(INVALID),
            "call {number} from a 1.0 program"
        );
    }
    c.check("a 1.0 program reaches no provisional call")
        .equals(&counts(), &before);

    for (name, right) in [
        ("it cannot name EXECUTE", Rights::EXECUTE),
        ("nor TRANSFER", Rights::TRANSFER),
    ] {
        c.check(name).equals(p.duplicate(root, right), Err(INVALID));
    }
    let (from, to) = p.channel().expect("channel");
    c.check("not in a message either")
        .equals(p.send(from, b"x", &[(root, Rights::EXECUTE)]), Err(INVALID));
    let hello = p
        .open(root, "bin/hello", u64::from(Rights::READ.bits()))
        .expect("open");
    c.check("and not in the grants of a child").equals(
        p.spawn(hello, &[(root, Rights::TRANSFER)], b""),
        Err(INVALID),
    );
    for handle in [from, to, hello] {
        p.close(handle).expect("close");
    }
}

const WIDE_LOW: u64 = 0x1_0000;
const WIDE_END: u64 = (1 << 46) - PAGE;
const TOP_LEVEL_COVERAGE: u64 = 1 << 39;
const LEAF_TABLE_COVERAGE: u64 = 1 << 21;

fn wide_space(c: &mut Checks, p: &mut Client) {
    let baseline = counts();
    let native = p.space;
    let space = address_space::create_wide().expect("wide space");
    let caller = process::object_id(p.proxy.process()).expect("caller");
    p.space = objects::with_objects(|arena, _| {
        process::with_handles(arena, caller, |_, handles| {
            handles.insert(
                Access::new(abi::ObjectKind::AddressSpace, abi::memory::SPACE_RIGHTS),
                space,
            )
        })
    })
    .expect("test handle to the wide space");

    let root = objects::with_objects(|arena, _| {
        arena
            .get(space)
            .expect("space")
            .as_address_space()
            .expect("a live space")
            .root()
    });
    let object = p.create(1 << 23, RW).expect("object for aliases");
    let target = WideTarget {
        root,
        space,
        object,
    };
    let info = p.space_info().expect("wide bounds");
    c.check("the target supplies the bounds, and reserves no physical pages")
        .equals(
            (
                info.lowest,
                info.end,
                info.mapped,
                memory::user_table_count(root),
            ),
            (WIDE_LOW, WIDE_END, 0, Some(1)),
        );

    wide_refusals(c, p, target);
    wide_heap_refusal(c, p, target);
    let request = read_write(object, PAGE);

    let gap = WIDE_END - WIDE_LOW;
    c.check("the kernel can choose the entire wide reservation")
        .equals(p.reserve(0, gap), Ok(WIDE_LOW));
    c.check("the far end of the reservation reports its whole range")
        .equals(
            p.query(WIDE_END - 1).map(|r| (r.start, r.length)),
            Ok((WIDE_LOW, gap)),
        );
    let before = wide_resources(p, target);
    let result = p.map(request);
    c.check("a map with no address skips the wide reservation without taking resources")
        .equals(
            (result, wide_resources(p, target)),
            (Err(AxiomError::OutOfMemory), before),
        );
    c.check("a reservation across the wide space can be unmapped")
        .equals(p.unmap(WIDE_LOW, gap), Ok(0));
    c.check("a query in the resulting gap reports both wide bounds")
        .equals(
            p.query(1 << 45).map(|r| (r.state, r.start, r.length)),
            Ok((STATE_FREE, WIDE_LOW, gap)),
        );
    c.check("the lowest free page can be mapped below the native window")
        .equals(p.map(request), Ok(WIDE_LOW));

    let high = WIDE_END - PAGE;
    c.check("the last usable page can be mapped").equals(
        p.map(MapRequest {
            address: high,
            ..request
        }),
        Ok(high),
    );
    c.check("an address outside the native window belongs only to the wide root")
        .equals(
            (
                memory::user_frame(root, high).is_some(),
                memory::user_frame(p.hooks().root, high),
            ),
            (true, None),
        );

    let other =
        memory::create_address_space(crate::arch::paging::USER_LIMITS).expect("second wide root");
    c.check("two wide roots have separate user tables and share kernel mappings")
        .equals(
            (
                memory::user_frame(other, high),
                memory::kernel_mappings_match(other),
                memory::kernel_mappings_match(root),
            ),
            (None, true, true),
        );
    memory::destroy_address_space(other).expect("drop the second root");

    for address in [WIDE_LOW, high] {
        c.check("protect changes the leaf and keeps its table at either end")
            .equals(
                (
                    p.protect((address, PAGE), Permissions::READ),
                    memory::user_access(root, address).map(|access| access.writable),
                    memory::user_table_count(root),
                ),
                (Ok(0), Some(false), Some(7)),
            );
    }

    let middle = WIDE_LOW + PAGE;
    let hidden = MapRequest {
        address: middle,
        length: 1 << 23,
        permissions: 0,
        ..request
    };
    p.map(hidden).expect("no-access mapping");
    p.map(MapRequest {
        address: middle + hidden.length,
        ..request
    })
    .expect("accessible page after the no-access mapping");
    let span = (WIDE_LOW, hidden.length + 2 * PAGE);

    let (result, holds, bytes) = measure_change(|| p.protect(span, Permissions::NONE));
    c.check("protect skips the no-access mapping and changes only the two present pages")
        .equals(
            (
                result,
                holds,
                bytes,
                memory::user_frame(root, WIDE_LOW),
                memory::user_frame(root, middle + hidden.length),
            ),
            (Ok(0), 2, 2 * PAGE, None, None),
        );

    for address in [WIDE_LOW, middle + hidden.length] {
        p.protect((address, PAGE), Permissions::READ)
            .expect("give read access again");
    }
    let after_hidden = middle + hidden.length + PAGE;
    p.reserve(after_hidden, high - after_hidden)
        .expect("middle reservation");
    let tables = memory::user_table_count(root);
    let (result, holds, bytes) = measure_change(|| p.unmap(WIDE_LOW, gap));
    c.check("unmap skips both the no-access mapping and the reservation")
        .equals((result, holds, bytes), (Ok(0), 3, 3 * PAGE));
    c.check("unmap removes distant translations but keeps their page tables")
        .equals(
            (
                memory::user_frame(root, WIDE_LOW),
                memory::user_frame(root, middle + hidden.length),
                memory::user_frame(root, high),
                memory::user_table_count(root),
            ),
            (None, None, None, tables),
        );

    wide_tables_exact_plan(c, p, object);
    wide_limit_refusal_no_table(c, p, target);
    wide_above_old_cap_and_release(c, p, object);
    wide_preflight_interleaved_end(c, p, object);

    p.proxy.close(object).expect("close memory object");
    p.proxy.close(p.space).expect("close wide space");
    p.space = native;
    c.check("the wide space gives back every table, page and reference")
        .equals(counts(), baseline);
}

fn wide_refusals(c: &mut Checks, p: &mut Client, target: WideTarget) {
    for (address, length) in [
        (WIDE_LOW - PAGE, PAGE),
        (WIDE_END, PAGE),
        (WIDE_END - PAGE, 2 * PAGE),
        (KERNEL, PAGE),
    ] {
        let before = wide_resources(p, target);
        let results = [
            p.map(MapRequest {
                address,
                ..read_write(target.object, length)
            })
            .map(|_| ()),
            p.reserve(address, length).map(|_| ()),
            p.unmap(address, length).map(|_| ()),
            p.protect((address, length), Permissions::READ).map(|_| ()),
        ];
        c.check("each range operation refuses a span outside the wide limits without effects")
            .equals(
                (results, wide_resources(p, target)),
                ([Err(INVALID); 4], before),
            );
    }
    for address in [WIDE_LOW - 1, WIDE_END, KERNEL] {
        let before = wide_resources(p, target);
        c.check("query refuses an address outside the wide limits without effects")
            .equals(
                (p.query(address), wide_resources(p, target)),
                (Err(INVALID), before),
            );
    }
}

/// Leaves the private root and data frames ready, with no heap for the first range.
fn wide_heap_refusal(c: &mut Checks, p: &mut Client, target: WideTarget) {
    let _fixed = memory::FixedHeap::new();
    let mut blocks = Vec::with_capacity(2048);
    for bytes in [4096, 128, 1] {
        loop {
            let mut block = Vec::<u8>::new();
            if block.try_reserve_exact(bytes).is_err() {
                break;
            }
            assert!(
                blocks.len() < blocks.capacity(),
                "room for every test allocation"
            );
            blocks.push(block);
        }
    }
    let before = wide_resources(p, target);
    let ledger = assert_recount(PrivateBacking::default());
    let mapped = p.map(read_write(target.object, PAGE));
    let after = wide_resources(p, target);
    drop(blocks);
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.check("heap exhaustion after table preflight leaves the root and its resources unchanged")
        .equals(
            (mapped, after, p.query(WIDE_LOW).map(|r| r.state)),
            (Err(AxiomError::OutOfMemory), before, Ok(STATE_FREE)),
        );
}

static CHANGE_HOLDS: AtomicU64 = AtomicU64::new(0);
static CHANGE_BYTES: AtomicU64 = AtomicU64::new(0);
static PLAN_PAUSES: AtomicU64 = AtomicU64::new(0);
static TABLE_PAUSES: AtomicU64 = AtomicU64::new(0);
static END_ON_PLAN: AtomicU32 = AtomicU32::new(0);
static PAUSE_ON_TABLE: AtomicBool = AtomicBool::new(false);
static TABLE_PAUSED_REMAINING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn record_change_hold(bytes: u64) {
    CHANGE_HOLDS.fetch_add(1, Relaxed);
    CHANGE_BYTES.fetch_add(bytes, Relaxed);
}

pub(crate) fn between_plan_groups() {
    PLAN_PAUSES.fetch_add(1, Relaxed);
    let raw = END_ON_PLAN.swap(0, AcqRel);
    if raw != 0 {
        end_test_space(ObjectId::from_raw(raw));
    }
}

pub(crate) fn between_table_groups(remaining: u64) {
    TABLE_PAUSES.fetch_add(1, Relaxed);
    if PAUSE_ON_TABLE.swap(false, AcqRel) {
        TABLE_PAUSED_REMAINING.store(remaining, Release);
        while TABLE_PAUSED_REMAINING.load(Acquire) != 0 {
            crate::scheduler::yield_now();
        }
    }
}

fn end_test_space(space: ObjectId) {
    objects::with_objects(|arena, _| {
        if let Ok(object) = arena.get_mut(space)
            && let Ok(mut space) = object.as_address_space()
        {
            space.end();
        }
    });
}

fn measure_change<R>(change: impl FnOnce() -> R) -> (R, u64, u64) {
    CHANGE_HOLDS.store(0, Relaxed);
    CHANGE_BYTES.store(0, Relaxed);
    let result = change();
    (
        result,
        CHANGE_HOLDS.load(Relaxed),
        CHANGE_BYTES.load(Relaxed),
    )
}

#[derive(Clone, Copy)]
struct WideTarget {
    root: u64,
    space: ObjectId,
    object: Handle,
}

fn open_wide_space(p: &mut Client) -> (Handle, ObjectId, u64) {
    let space = address_space::create_wide().expect("wide space");
    let caller = process::object_id(p.proxy.process()).expect("caller");
    let handle = objects::with_objects(|arena, _| {
        process::with_handles(arena, caller, |_, handles| {
            handles.insert(
                Access::new(abi::ObjectKind::AddressSpace, abi::memory::SPACE_RIGHTS),
                space,
            )
        })
    })
    .expect("test handle to wide space");
    let root = objects::with_objects(|arena, _| {
        arena
            .get(space)
            .expect("space")
            .as_address_space()
            .expect("live space")
            .root()
    });
    (handle, space, root)
}

fn open_wide_process(p: &mut Client) -> (abi::process::ProcessCreated, ObjectId, ObjectId, u64) {
    let request = abi::process::ProcessRequest {
        job: 0,
        fault_port: 0,
        version: abi::version::CURRENT,
        flags: 0,
        name: abi::process::Name::EMPTY,
    };
    let mut draft = process::EmptyProcess::with_limits(request, crate::arch::paging::USER_LIMITS)
        .expect("wide process");
    let caller = process::object_id(p.proxy.process()).expect("caller");
    objects::with_objects(|arena, _| {
        let created = process::with_handles(arena, caller, |arena, handles| {
            process::EmptyProcess::ensure_room(arena, handles)?;
            Ok::<_, AxiomError>(draft.publish((arena, handles), None))
        })?;
        let (child, space) = process::with_handles(arena, caller, |_, handles| {
            Ok::<_, AxiomError>((
                handles.resolve(created.process)?.2,
                handles.resolve(created.address_space)?.2,
            ))
        })?;
        let root = arena.get(space).expect("space").as_address_space()?.root();
        Ok::<_, AxiomError>((created, child, space, root))
    })
    .expect("publish wide process")
}

fn close_in_caller(caller: ObjectId, handle: Handle) {
    let released =
        objects::with_objects(|arena, _| objects::close_process_handle(arena, caller, handle))
            .expect("close handle in caller");
    if let Some(objects::Ending::Process(id)) = released.finish() {
        objects::reaper::drive_until_gone(id);
    }
}

fn wide_tables_exact_plan(c: &mut Checks, p: &mut Client, object: Handle) {
    let saved = p.space;
    let baseline = counts();
    let ledger = assert_recount(PrivateBacking::default());
    let (handle, _space, root) = open_wide_space(p);
    p.space = handle;

    let one_page = read_write(object, PAGE);
    let two_pages = read_write(object, 2 * PAGE);
    // Empty space (1 root): 1 page needs L3 + L2 + L1 = 3.
    p.map(MapRequest {
        address: TOP_LEVEL_COVERAGE,
        ..one_page
    })
    .expect("first page");
    // Same L1: 0 new tables.
    p.map(MapRequest {
        address: TOP_LEVEL_COVERAGE + PAGE,
        ..one_page
    })
    .expect("same L1");
    let after_first = memory::user_table_count(root);

    // 2 pages crossing a 2 MiB boundary in a fresh L3/L2: 1 L3 + 1 L2 + 2 L1 = 4.
    let l2_cross = 2 * TOP_LEVEL_COVERAGE + LEAF_TABLE_COVERAGE - PAGE;
    p.map(MapRequest {
        address: l2_cross,
        ..two_pages
    })
    .expect("cross 2 MiB");
    let after_l2 = memory::user_table_count(root);

    // 2 pages crossing a 1 GiB boundary in a fresh L3: 1 L3 + 2 L2 + 2 L1 = 5.
    let l3_cross = 3 * TOP_LEVEL_COVERAGE + (1 << 30) - PAGE;
    p.map(MapRequest {
        address: l3_cross,
        ..two_pages
    })
    .expect("cross 1 GiB");
    let after_l3 = memory::user_table_count(root);

    // 2 pages crossing a 512 GiB L4 boundary: 2 L3 + 2 L2 + 2 L1 = 6.
    let l4_cross = 5 * TOP_LEVEL_COVERAGE - PAGE;
    p.map(MapRequest {
        address: l4_cross,
        ..two_pages
    })
    .expect("cross 512 GiB");
    let after_l4 = memory::user_table_count(root);

    c.check("wide_tables_exact_plan installs the exact tables across L1, L2, L3, and L4")
        .equals(
            (after_first, after_l2, after_l3, after_l4),
            (Some(4), Some(8), Some(13), Some(19)),
        );

    p.proxy.close(handle).expect("close exact-plan space");
    p.space = saved;
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.check("wide_tables_exact_plan releases every table and charge")
        .equals(counts(), baseline);
}

fn wide_limit_refusal_no_table(c: &mut Checks, p: &mut Client, target: WideTarget) {
    let WideTarget { root, object, .. } = target;
    let request = read_write(object, PAGE);
    let base = 127 * TOP_LEVEL_COVERAGE;
    let prepare = |address, length| {
        let span = Span::new(address, length).expect("test span");
        address_space::prepare_test_tables(target.space, span).expect("prepare fixture tables");
    };
    prepare(base, PAGE);
    let address = base + 3 * LEAF_TABLE_COVERAGE - PAGE;
    let without_access = address + PAGE;

    // Pre-create ranges that need heap before draining grantable frames.
    p.map(MapRequest {
        address,
        length: 2 * PAGE,
        permissions: 0,
        ..request
    })
    .expect("back both sides of the leaf-table boundary without access");
    let original_pair = p.query(address).expect("no-access pair");

    let limit = memory::LimitGrantableFrames::leaving(1);
    let before = wide_resources(p, target);
    let result = p.protect((address, 2 * PAGE), Permissions::READ);
    c.check(
        "wide_limit_refusal_no_table: protect needing two tables with one frame installs neither",
    )
    .equals(
        (result, p.query(address), wide_resources(p, target)),
        (Err(AxiomError::OutOfMemory), Ok(original_pair), before),
    );
    drop(limit);

    p.unmap(address, 2 * PAGE)
        .expect("unmap the no-access pair");
    p.reserve(without_access, 3 * PAGE)
        .expect("space to back without access");
    p.map(MapRequest {
        address: without_access,
        length: 3 * PAGE,
        permissions: 0,
        flags: MAP_IN_RESERVED,
        ..request
    })
    .expect("a mapping without access needs no page table");
    let original_single = p.query(without_access).expect("the no-access mapping");

    let tables_before = memory::user_table_count(root).expect("live root");
    let limit = memory::LimitGrantableFrames::leaving(1);
    let before = wide_resources(p, target);
    let result = p.map(MapRequest {
        address: base + 5 * LEAF_TABLE_COVERAGE - PAGE,
        length: 2 * PAGE,
        ..request
    });
    c.check("wide_limit_refusal_no_table: map needing two tables with one frame installs neither")
        .equals(
            (result, wide_resources(p, target)),
            (Err(AxiomError::OutOfMemory), before),
        );
    c.check("the refused map leaves the target free").equals(
        p.query(base + 5 * LEAF_TABLE_COVERAGE - PAGE)
            .map(|r| r.state),
        Ok(STATE_FREE),
    );
    c.check("the last grantable frame can still be used for one table")
        .equals(p.map(MapRequest { address, ..request }), Ok(address));

    let before = wide_resources(p, target);
    let result = p.map(MapRequest {
        address: base + 6 * LEAF_TABLE_COVERAGE,
        ..request
    });
    c.check("a map when no grantable frame remains changes nothing")
        .equals(
            (result, wide_resources(p, target)),
            (Err(AxiomError::OutOfMemory), before),
        );

    let before = wide_resources(p, target);
    let result = p.protect((without_access + PAGE, PAGE), Permissions::READ);
    c.check("a protect when no grantable frame remains changes no range or resource")
        .equals(
            (
                result,
                p.query(without_access + PAGE),
                wide_resources(p, target),
            ),
            (Err(AxiomError::OutOfMemory), Ok(original_single), before),
        );

    p.unmap(address, PAGE)
        .expect("unmap the page that uses the last table");
    c.check("the existing table can be used again with zero grantable frames left")
        .equals(p.map(MapRequest { address, ..request }), Ok(address));
    c.check("map and protect refusals leave only the one installed table")
        .equals(memory::user_table_count(root), Some(tables_before + 1));
    drop(limit);
}

fn map_no_access_chunks(p: &mut Client, object: Handle, (start, count): (u64, u64)) -> u64 {
    const CHUNK: u64 = 1 << 23;
    for i in 0..count {
        p.map(MapRequest {
            address: start + i * CHUNK,
            length: CHUNK,
            permissions: 0,
            ..read_write(object, CHUNK)
        })
        .expect("no-access wide chunk");
    }
    count * CHUNK
}

/// Builds a space with more than the old 515-table cap in one wide protect and
/// sparse 46-bit mappings, then releases the space in postorder groups.
fn wide_above_old_cap_and_release(c: &mut Checks, p: &mut Client, object: Handle) {
    let saved = p.space;
    let baseline = counts();
    let ledger = assert_recount(PrivateBacking::default());
    let (handle, _space, root) = open_wide_space(p);
    p.space = handle;

    // 130 adjacent 8 MiB chunks = 1,040 MiB = 523 new tables in one protect call.
    let start = 10 * TOP_LEVEL_COVERAGE;
    let length = map_no_access_chunks(p, object, (start, 130));
    TABLE_PAUSES.store(0, Relaxed);
    let protected = p.protect((start, length), Permissions::READ);
    let pauses = TABLE_PAUSES.load(Relaxed);
    let tables_after_protect = memory::user_table_count(root);

    for top in 20..50u64 {
        p.map(MapRequest {
            address: top * TOP_LEVEL_COVERAGE,
            ..read_write(object, PAGE)
        })
        .expect("sparse 46-bit page");
    }
    let tables_total = memory::user_table_count(root);
    c.check("a single wide map and sparse 46-bit mappings exceed the old 515-table cap in groups")
        .equals(
            (
                protected,
                pauses >= 16,
                tables_after_protect,
                tables_total.is_some_and(|t| t > 600),
            ),
            (Ok(0), true, Some(524), true),
        );

    p.proxy.close(handle).expect("close >515-table wide space");
    p.space = saved;
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.check("releasing a space with over 600 tables returns every frame and charge")
        .equals(counts(), baseline);
}

/// Ends a wide space between two counting groups and between two table-building
/// groups, confirming no frame, promise, charge, or mapping is left behind.
fn wide_preflight_interleaved_end(c: &mut Checks, p: &mut Client, object: Handle) {
    let saved = p.space;
    let baseline = counts();
    let ledger = assert_recount(PrivateBacking::default());

    // 1. Target ends between two preflight counting groups (> 1,024 present tables).
    let (handle, space, root) = open_wide_space(p);
    p.space = handle;
    let start = 60 * TOP_LEVEL_COVERAGE;
    let length = map_no_access_chunks(p, object, (start, 265));
    let prepped = Span::new(start, length - (1 << 23)).expect("prepped span");
    address_space::prepare_test_tables(space, prepped).expect("prepare >1024 tables");
    let before_end_tables = memory::user_table_count(root);

    PLAN_PAUSES.store(0, Relaxed);
    END_ON_PLAN.store(space.to_raw(), Release);
    let plan_result = p.protect((start, length), Permissions::READ);
    let plan_pauses = PLAN_PAUSES.load(Relaxed);
    p.proxy.close(handle).expect("close ended plan space");
    p.space = saved;
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.check("wide_preflight_interleaved_end: target end between counting groups leaves nothing")
        .equals(
            (
                plan_result,
                plan_pauses >= 1,
                before_end_tables.is_some_and(|t| t > 1024),
                counts() == baseline,
            ),
            (Err(AxiomError::NotFound), true, true, true),
        );

    // 2. Real wide process ends, detaches, and loses its handle between table groups.
    let control_bytes = address_space::ROOT_BYTES - frame::FRAME_BYTES;
    let caller = process::object_id(p.proxy.process()).expect("caller");
    let (created, child, space, root) = open_wide_process(p);
    p.space = created.address_space;
    let start = 70 * TOP_LEVEL_COVERAGE;
    let length = map_no_access_chunks(p, object, (start, 25));
    TABLE_PAUSES.store(0, Relaxed);
    TABLE_PAUSED_REMAINING.store(0, Relaxed);
    PAUSE_ON_TABLE.store(true, Release);
    let (number, args) = p.protect_args((start, length), Permissions::READ);
    p.proxy.post(number, args);
    while TABLE_PAUSED_REMAINING.load(Acquire) == 0 {
        crate::scheduler::kernel_yield();
    }
    let pending = || PrivateBacking {
        pending_tables: TABLE_PAUSED_REMAINING.load(Acquire),
        ..PrivateBacking::default()
    };
    let before_detach = assert_recount(pending());
    assert!(memory::user_table_count(root).is_some());
    close_in_caller(caller, created.process);
    close_in_caller(caller, created.address_space);
    let (gone, refs) =
        objects::with_objects(|arena, _| (arena.get(child).is_err(), arena.references(space).ok()));
    assert_eq!(
        (gone, memory::user_table_count(root), refs),
        (true, None, Some(1))
    );
    let after_detach = assert_recount(pending());
    assert!(after_detach.committed.memory < before_detach.committed.memory);

    TABLE_PAUSED_REMAINING.store(0, Release);
    let build_result = p.proxy.finish();
    p.space = saved;
    let after_return = assert_recount(PrivateBacking::default());
    assert_eq!(after_return, ledger);
    c.check("wide_preflight_interleaved_end: target end between building groups leaves nothing")
        .equals(
            (
                build_result,
                TABLE_PAUSES.load(Relaxed) >= 1,
                after_detach.committed.memory - after_return.committed.memory,
                counts() == baseline,
            ),
            (Err(AxiomError::NotFound), true, control_bytes, true),
        );

    // 3. A retained handle to a detached space keeps only the control charged.
    let (created, child, space, root) = open_wide_process(p);
    close_in_caller(caller, created.process);
    let (gone, refs) =
        objects::with_objects(|arena, _| (arena.get(child).is_err(), arena.references(space).ok()));
    let retained = assert_recount(PrivateBacking::default());
    p.proxy
        .close(created.address_space)
        .expect("close retained detached space handle");
    let after_close = assert_recount(PrivateBacking::default());
    c.check("a retained handle to a detached space keeps exactly the control charged")
        .equals(
            (
                gone,
                memory::user_table_count(root).is_none(),
                refs,
                retained.committed.memory - after_close.committed.memory,
                retained.reserved,
                after_close == ledger,
            ),
            (true, true, Some(1), control_bytes, ledger.reserved, true),
        );
}

#[derive(Debug, PartialEq)]
struct WideResources {
    counts: crate::tests::Counts,
    heap: usize,
    tables: Option<u64>,
    references: (u32, u32),
    handles: usize,
}

fn wide_resources(p: &Client, target: WideTarget) -> WideResources {
    let WideTarget {
        root,
        space,
        object,
    } = target;
    let caller = process::object_id(p.proxy.process()).expect("caller");
    let (references, handles) = objects::with_objects(|arena, _| {
        process::with_handles(arena, caller, |arena, handles| {
            let object = handles.resolve(object).expect("memory handle").2;
            Ok::<_, AxiomError>((
                (
                    arena.references(object).expect("memory object"),
                    arena.references(space).expect("address space"),
                ),
                handles.stats().in_use,
            ))
        })
    })
    .expect("caller handles");
    WideResources {
        counts: counts(),
        heap: memory::stats().expect("memory").heap_used,
        tables: memory::user_table_count(root),
        references,
        handles,
    }
}
