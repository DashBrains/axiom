//! `test-mem-objects`: memory objects and mappings as a ring-3 program uses
//! them (ADR 0045), and what is left when it ends.
//!
//! - **Objects:** cleared pages of a fixed size. Handles and mappings keep
//!   them alive, and the last of both frees them.
//! - **Mappings:** the kernel chooses the lowest free range, two mappings show
//!   the same bytes, and an unmap can split one.
//! - **Reservations:** the kernel never chooses an address in one.
//! - **Permissions:** a protect of a part, of several mappings, and of many
//!   pages. The bytes stay, and calls obey the new permissions at once.
//! - **Translations:** after an unmap, the next access faults.
//! - **Changes:** a call waits for a range that another thread is changing.
//! - **Ends:** a program that ends in the middle of a call leaves nothing.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::memory::{
    AddressSpaceInfo, KIND_ANONYMOUS, MAP_IN_RESERVED, MapRequest, MemoryInfo, Permissions,
    RegionInfo, STATE_FREE, STATE_MAPPED, STATE_RESERVED, UNMAP_TO_RESERVED,
};
use abi::{AxiomError, Handle, process as layout, syscall, user};

use crate::arch::paging::{PageChange, UserAccess};
use crate::memory;
use crate::objects;
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::process::usermode::CODE_BASE;
use crate::process::{self, UserReturn};
use crate::scheduler;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::hooks::is_waiting;
use crate::tests::mem_client::{ALL, Client, FREE, PAGE, RW, fill, handle, raw, read_write};
use crate::tests::proxy::{MAILBOX, pattern};

/// Turns to give a call before deciding that it does not wait.
const PATIENCE: usize = 200;
/// Pages that need more than one hold of the lock to map or unmap.
const MANY: u64 = 1100;

pub(super) fn run() {
    let baseline = counts();
    // Spare stacks count for the kernel and would differ with the threads before.
    process::usermode::drain_spare_stacks();
    let ledger = assert_recount(PrivateBacking::default());
    let mut c = Checks::new("mem-objects");
    let (mut p, _) = Client::new(&[]);

    objects(&mut c, &mut p);
    program_ranges(&mut c, &mut p);
    sharing(&mut c, &mut p);
    assert_recount(PrivateBacking::default());
    lifetime(&mut c, &mut p);
    cleared(&mut c, &mut p);
    splits(&mut c, &mut p);
    reservations(&mut c, &mut p);
    permissions(&mut c, &mut p);
    protects(&mut c, &mut p);
    protects_many_pages(&mut c, &mut p);
    unfinished_changes(&mut c, &mut p);
    unfinished_protects(&mut c, &mut p);
    last_range_taken(&mut c, &mut p);
    buffers(&mut c, &mut p);
    protected_buffers(&mut c, &mut p);
    many_pages(&mut c, &mut p);

    drop(p);
    c.check("a program that ends gives everything back")
        .equals(&counts(), &baseline);

    stale_translations(&mut c);
    ended_in_a_call(&mut c);
    process::usermode::drain_spare_stacks();
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.check("every count is back at its baseline")
        .equals(&counts(), &baseline);
    c.finish();
}

fn waits(p: &Client) -> bool {
    for _ in 0..PATIENCE {
        if is_waiting(p.proxy.slot()) {
            return true;
        }
        scheduler::kernel_yield();
    }
    false
}

fn mapped(start: u64, length: u64) -> RegionInfo {
    RegionInfo {
        start,
        length,
        state: STATE_MAPPED,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        kind: KIND_ANONYMOUS,
        ..RegionInfo::default()
    }
}

fn region(state: u32, start: u64, length: u64) -> RegionInfo {
    RegionInfo {
        start,
        length,
        state,
        ..RegionInfo::default()
    }
}

fn objects(c: &mut Checks, p: &mut Client) {
    let object = p.create(3 * PAGE, ALL).expect("create");
    c.check("an object has its size, all committed").equals(
        p.info(object),
        Ok(MemoryInfo {
            size: 3 * PAGE,
            committed: 3 * PAGE,
            kind: KIND_ANONYMOUS,
            ..MemoryInfo::default()
        }),
    );
    let before = p.space_info().expect("space info");
    c.check("the address space names its limits").equals(
        (before.lowest, before.end, before.page_size),
        (user::WINDOW_START, user::WINDOW_END, 4096),
    );

    let start = p.map(read_write(object, 3 * PAGE));
    c.check("the kernel chooses the lowest free range")
        .equals(start, Ok(user::WINDOW_START));
    c.check("a query describes the mapping").equals(
        p.query(user::WINDOW_START + PAGE + 5),
        Ok(mapped(user::WINDOW_START, 3 * PAGE)),
    );
    c.check("the mapped bytes grew by its length").equals(
        p.space_info(),
        Ok(AddressSpaceInfo {
            mapped: before.mapped + 3 * PAGE,
            ..before
        }),
    );
    c.check("its bytes are zero").equals(
        p.bytes(user::WINDOW_START, 3 * 4096),
        alloc::vec![0; 3 * 4096],
    );
    p.proxy
        .write(user::WINDOW_START + PAGE, &0x1122_3344_u64.to_le_bytes());
    c.check("ring 3 reads it")
        .equals(p.load(user::WINDOW_START + PAGE), 0x1122_3344);

    p.unmap(user::WINDOW_START, 3 * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
}

/// The ranges that a program starts with.
fn program_ranges(c: &mut Checks, p: &mut Client) {
    let (guard, end) = layout::STACK_REGION;
    let stack = guard + PAGE;
    c.check("the stack is an object of its own")
        .equals(p.query(stack), Ok(mapped(stack, end - stack)));
    c.check("the page below it is reserved")
        .equals(p.query(guard), Ok(region(STATE_RESERVED, guard, PAGE)));
    let code = Permissions::READ_EXECUTE.bits();
    c.check("program code can never be writable").equals(
        p.query(CODE_BASE),
        Ok(RegionInfo {
            permissions: code,
            maximum: code,
            ..mapped(CODE_BASE, PAGE)
        }),
    );
    let gap = CODE_BASE + PAGE;
    c.check("a query finds the free range between two mappings")
        .equals(p.query(gap), Ok(region(STATE_FREE, gap, MAILBOX - gap)));
}

fn sharing(c: &mut Checks, p: &mut Client) {
    let object = p.create(2 * PAGE, RW).expect("create");
    let whole = MapRequest {
        address: FREE,
        ..read_write(object, 2 * PAGE)
    };
    c.check("a fixed address is used")
        .equals(p.map(whole), Ok(FREE));
    let second = MapRequest {
        offset: PAGE,
        address: FREE + 4 * PAGE,
        permissions: Permissions::READ.bits(),
        ..read_write(object, PAGE)
    };
    p.map(second).expect("second mapping");

    p.proxy.write(FREE + PAGE, b"seen twice");
    c.check("two mappings show the same page")
        .equals(p.bytes(FREE + 4 * PAGE, 10), b"seen twice".to_vec());
    c.check("a query names the offset in the object").equals(
        p.query(FREE + 4 * PAGE),
        Ok(RegionInfo {
            offset: PAGE,
            permissions: Permissions::READ.bits(),
            ..mapped(FREE + 4 * PAGE, PAGE)
        }),
    );

    p.unmap(FREE, 2 * PAGE).expect("unmap");
    c.check("one mapping goes and the other stays")
        .equals(p.bytes(FREE + 4 * PAGE, 10), b"seen twice".to_vec());
    p.unmap(FREE + 4 * PAGE, PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
}

/// Handles and mappings each keep an object alive. The page tables of the
/// range exist from here on, so only objects change the counts.
fn lifetime(c: &mut Checks, p: &mut Client) {
    let before = counts();
    let object = p.create(8 * PAGE, RW).expect("create");
    p.map(MapRequest {
        address: FREE,
        ..read_write(object, 8 * PAGE)
    })
    .expect("map");
    p.proxy.write(FREE, b"kept");
    let held = counts();

    p.proxy.close(object).expect("close");
    c.check("a mapping outlives the last handle")
        .equals(p.bytes(FREE, 4), b"kept".to_vec());
    c.check("and keeps every page").equals(&counts(), &held);
    c.check("the handle is gone")
        .equals(p.info(object), Err(AxiomError::InvalidHandle));

    p.unmap(FREE, PAGE).expect("unmap the first page");
    c.check("a mapping of a part keeps the whole object")
        .equals(memory_objects(), before.memory_objects + 1);
    p.unmap(FREE + PAGE, 7 * PAGE).expect("unmap the rest");
    c.check("the last mapping frees the object")
        .equals(&counts(), &before);

    let object = p.create(8 * PAGE, RW).expect("create");
    p.proxy.close(object).expect("close");
    c.check("so does the last handle without a mapping")
        .equals(&counts(), &before);
}

fn memory_objects() -> usize {
    objects::stats().live(abi::ObjectKind::MemoryRegion)
}

/// A new object never shows what its frames held before.
fn cleared(c: &mut Checks, p: &mut Client) {
    let root = p.hooks().root;
    p.map_new(FREE, 4 * PAGE).expect("map");
    p.proxy.write(FREE, &pattern(4 * 4096, 0xA5));
    let old = memory::user_frame(root, FREE);
    p.unmap(FREE, 4 * PAGE).expect("unmap");

    p.map_new(FREE, 4 * PAGE).expect("map again");
    c.check("a new object reuses the frames of the old one")
        .equals(memory::user_frame(root, FREE), old);
    c.check("and shows none of its bytes")
        .equals(p.bytes(FREE, 4 * 4096), alloc::vec![0; 4 * 4096]);
    p.unmap(FREE, 4 * PAGE).expect("unmap");
}

fn splits(c: &mut Checks, p: &mut Client) {
    let before = counts();
    p.map_new(FREE, 5 * PAGE).expect("map");
    p.proxy.write(FREE + 4 * PAGE, b"last");
    p.unmap(FREE + PAGE, 2 * PAGE).expect("unmap the middle");
    c.check("an unmap in the middle leaves the front")
        .equals(p.query(FREE), Ok(mapped(FREE, PAGE)));
    c.check("a free middle").equals(
        p.query(FREE + PAGE),
        Ok(region(STATE_FREE, FREE + PAGE, 2 * PAGE)),
    );
    c.check("and the back with its own offset").equals(
        p.query(FREE + 3 * PAGE),
        Ok(RegionInfo {
            offset: 3 * PAGE,
            ..mapped(FREE + 3 * PAGE, 2 * PAGE)
        }),
    );
    c.check("whose bytes are untouched")
        .equals(p.bytes(FREE + 4 * PAGE, 4), b"last".to_vec());

    p.map_new(FREE + PAGE, 2 * PAGE).expect("map the middle");
    p.unmap(FREE, 5 * PAGE).expect("unmap all of it");
    c.check("one unmap covers several mappings")
        .equals(p.query(FREE).map(|free| free.state), Ok(STATE_FREE));
    c.check("and frees every object behind them")
        .equals(&counts(), &before);
}

fn reservations(c: &mut Checks, p: &mut Client) {
    let lowest = p.reserve(0, 4 * PAGE);
    c.check("a reservation takes the lowest free range")
        .equals(lowest, Ok(user::WINDOW_START));
    c.check("a query names it").equals(
        p.query(user::WINDOW_START + PAGE),
        Ok(region(STATE_RESERVED, user::WINDOW_START, 4 * PAGE)),
    );
    c.check("the kernel never chooses an address in it")
        .equals(p.map_new(0, PAGE), Ok(user::WINDOW_START + 4 * PAGE));
    p.unmap(user::WINDOW_START + 4 * PAGE, PAGE).expect("unmap");

    let object = p.create(PAGE, RW).expect("create");
    let inside = MapRequest {
        address: user::WINDOW_START + PAGE,
        flags: MAP_IN_RESERVED,
        ..read_write(object, PAGE)
    };
    c.check("a map with the flag goes inside")
        .equals(p.map(inside), Ok(user::WINDOW_START + PAGE));
    c.check("and leaves the reservation around it").equals(
        p.query(user::WINDOW_START + 2 * PAGE),
        Ok(region(
            STATE_RESERVED,
            user::WINDOW_START + 2 * PAGE,
            2 * PAGE,
        )),
    );
    p.proxy
        .call(
            syscall::ADDRESS_SPACE_UNMAP,
            [
                raw(p.space),
                user::WINDOW_START,
                4 * PAGE,
                u64::from(UNMAP_TO_RESERVED),
                0,
            ],
        )
        .expect("unmap to reserved");
    c.check("an unmap can leave one reservation").equals(
        p.query(user::WINDOW_START + PAGE),
        Ok(region(STATE_RESERVED, user::WINDOW_START, 4 * PAGE)),
    );

    p.reserve(user::WINDOW_START + 4 * PAGE, PAGE)
        .expect("a second reservation");
    let across = p.create(5 * PAGE, RW).expect("create");
    let across_both = MapRequest {
        address: user::WINDOW_START,
        flags: MAP_IN_RESERVED,
        ..read_write(across, 5 * PAGE)
    };
    c.check("a map with the flag covers two reservations")
        .equals(p.map(across_both), Ok(user::WINDOW_START));

    p.unmap(user::WINDOW_START, 5 * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
    p.proxy.close(across).expect("close");
}

fn permissions(c: &mut Checks, p: &mut Client) {
    let root = p.hooks().root;
    let object = p.create(PAGE, ALL).expect("create");
    let both = Permissions::from_bits(7).expect("known permissions").bits();
    for (name, wanted, access) in [
        ("no permission gives no access", Permissions::NONE, None),
        (
            "read gives only read",
            Permissions::READ,
            Some((false, false)),
        ),
        (
            "write never gives execute",
            Permissions::READ_WRITE,
            Some((true, false)),
        ),
        (
            "execute never gives write",
            Permissions::READ_EXECUTE,
            Some((false, true)),
        ),
    ] {
        p.map(MapRequest {
            address: FREE,
            permissions: wanted.bits(),
            maximum: both,
            ..read_write(object, PAGE)
        })
        .expect("map");
        let access = access.map(|(writable, executable)| UserAccess {
            writable,
            executable,
        });
        c.check(name)
            .equals(memory::user_access(root, FREE), access);
        let fills = p.proxy.call(syscall::RANDOM, [FREE, 8, 0, 0, 0]);
        let wanted_fill = if wanted == Permissions::READ_WRITE {
            Ok(8)
        } else {
            Err(AxiomError::InvalidArgument)
        };
        c.check("and a call obeys it").equals(fills, wanted_fill);
        p.unmap(FREE, PAGE).expect("unmap");
    }
    p.proxy.close(object).expect("close");
}

/// What ring 3 can do with a page: write it, and run it.
fn access(p: &Client, page: u64) -> Option<(bool, bool)> {
    memory::user_access(p.hooks().root, page).map(|access| (access.writable, access.executable))
}

const NONE: Permissions = Permissions::NONE;
const READ: Permissions = Permissions::READ;
const WRITE: Permissions = Permissions::READ_WRITE;
const RUN: Permissions = Permissions::READ_EXECUTE;
const EVERYTHING: u32 = 7;

fn protects(c: &mut Checks, p: &mut Client) {
    let before = counts();
    let object = p.create(4 * PAGE, ALL).expect("create");
    let whole = MapRequest {
        address: FREE,
        maximum: EVERYTHING,
        ..read_write(object, 4 * PAGE)
    };
    p.map(whole).expect("map");
    p.proxy.write(FREE, &pattern(4 * 4096, 0x3C));

    p.protect((FREE + PAGE, PAGE), READ).expect("protect");
    c.check("a protect of the middle takes write from it alone")
        .equals(
            [0, 1, 2].map(|page| access(p, FREE + page * PAGE)),
            [
                Some((true, false)),
                Some((false, false)),
                Some((true, false)),
            ],
        );
    let part = |start, length, permissions: Permissions| RegionInfo {
        permissions: permissions.bits(),
        maximum: EVERYTHING,
        offset: start - FREE,
        ..mapped(start, length)
    };
    c.check("a query shows three ranges of one object").equals(
        [0, 1, 2].map(|page| p.query(FREE + page * PAGE)),
        [
            Ok(part(FREE, PAGE, WRITE)),
            Ok(part(FREE + PAGE, PAGE, READ)),
            Ok(part(FREE + 2 * PAGE, 2 * PAGE, WRITE)),
        ],
    );
    let (number, args) = fill(FREE + PAGE, 8);
    c.check("a call cannot write there any more")
        .equals(p.proxy.call(number, args), Err(AxiomError::InvalidArgument));

    for (name, permissions, wanted) in [
        ("one protect covers all three", RUN, Some((false, true))),
        ("code becomes data again", WRITE, Some((true, false))),
        ("and loses every permission", NONE, None),
        ("no permission is a permission too", NONE, None),
        ("and comes back read-only", READ, Some((false, false))),
        ("and as code", RUN, Some((false, true))),
    ] {
        p.protect((FREE, 4 * PAGE), permissions).expect("protect");
        c.check(name).equals(
            [0, 1, 3].map(|page| access(p, FREE + page * PAGE)),
            [wanted; 3],
        );
    }
    c.check("the bytes are the same after all of it")
        .equals(p.bytes(FREE, 4 * 4096), pattern(4 * 4096, 0x3C));

    p.unmap(FREE, 4 * PAGE).expect("unmap");
    p.map(MapRequest {
        permissions: NONE.bits(),
        ..whole
    })
    .expect("map without permissions");
    p.protect((FREE + PAGE, 2 * PAGE), WRITE).expect("protect");
    c.check("a mapping that began without permissions gets them")
        .equals(
            [0, 1, 3].map(|page| access(p, FREE + page * PAGE)),
            [None, Some((true, false)), None],
        );
    c.check("and shows its own part of the object")
        .equals(p.bytes(FREE + PAGE, 4096), {
            let all = pattern(4 * 4096, 0x3C);
            all.get(4096..2 * 4096).expect("a page").to_vec()
        });
    p.unmap(FREE, 4 * PAGE).expect("unmap");

    let other = p.create(PAGE, ALL).expect("create");
    p.map(MapRequest {
        offset: 3 * PAGE,
        ..MapRequest {
            length: PAGE,
            ..whole
        }
    })
    .expect("map the last page");
    p.map(MapRequest {
        object: raw(other),
        address: FREE + PAGE,
        length: PAGE,
        permissions: NONE.bits(),
        ..whole
    })
    .expect("map another object");
    p.protect((FREE, 2 * PAGE), READ).expect("protect");
    let firsts = [p.load(FREE), p.load(FREE + PAGE)];
    let all = pattern(4 * 4096, 0x3C);
    let word = all.get(3 * 4096..).and_then(|bytes| bytes.first_chunk());
    c.check("a protect across two objects gives each its own pages")
        .equals(firsts, [u64::from_le_bytes(*word.expect("8 bytes")), 0]);
    p.unmap(FREE, 2 * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
    p.proxy.close(other).expect("close");
    c.check("and every split gives its references back")
        .equals(&counts(), &before);
}

/// Ranges that need several holds of the lock, across several mappings.
fn protects_many_pages(c: &mut Checks, p: &mut Client) {
    let object = p.create(MANY * PAGE, ALL).expect("create");
    let half = MANY / 2 * PAGE;
    for (address, offset) in [(FREE, 0), (FREE + half, half)] {
        p.map(MapRequest {
            address,
            offset,
            maximum: EVERYTHING,
            ..read_write(object, half)
        })
        .expect("map");
    }
    let before = counts();
    let last = FREE + (MANY - 1) * PAGE;
    p.proxy.write(last, &0x77u64.to_le_bytes());
    let pages = [
        FREE,
        FREE + 511 * PAGE,
        FREE + 512 * PAGE,
        FREE + half,
        last,
    ];

    for permissions in [READ, NONE, WRITE] {
        p.protect((FREE, MANY * PAGE), permissions)
            .expect("protect");
        let wanted = match permissions {
            READ => Some((false, false)),
            WRITE => Some((true, false)),
            _ => None,
        };
        assert_eq!(pages.map(|page| access(p, page)), [wanted; 5]);
    }
    c.check("a protect of 1100 pages reaches every part")
        .equals(
            (p.load(last), counts().user_pages),
            (0x77, before.user_pages),
        );
    c.check("and keeps no frame").equals(&counts(), &before);
    p.unmap(FREE, MANY * PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
}

/// Another thread of the process is between two steps of a protect.
fn unfinished_protects(c: &mut Checks, p: &mut Client) {
    let calls: [(&str, MakeCall, &str, Result<u64, AxiomError>); 6] = [
        (
            "a map at a fixed address waits for the protect",
            |p, object| {
                p.map_args(MapRequest {
                    address: FREE + PAGE,
                    ..read_write(object, PAGE)
                })
            },
            "and then finds a mapping there",
            Err(AxiomError::AlreadyExists),
        ),
        (
            "a reserve waits for the protect",
            |p, _| p.reserve_args(FREE + PAGE, PAGE),
            "and then finds one too",
            Err(AxiomError::AlreadyExists),
        ),
        (
            "a protect waits for an unfinished protect",
            |p, _| p.protect_args((FREE, 2 * PAGE), WRITE),
            "and then changes the range again",
            Ok(0),
        ),
        (
            "a call buffer that loses write waits",
            |_, _| fill(FREE + PAGE, 8),
            "and is then refused",
            Err(AxiomError::InvalidArgument),
        ),
        (
            "a query waits for the protect",
            |p, _| p.query_args(FREE + PAGE),
            "and then answers",
            Ok(0),
        ),
        (
            "an unmap waits for the protect",
            |p, _| p.unmap_args(FREE, 2 * PAGE),
            "and then takes the range away",
            Ok(0),
        ),
    ];
    for (waiting, make_call, after, wanted) in calls {
        p.map_new(FREE, 2 * PAGE).expect("map");
        let object = p.create(PAGE, RW).expect("create");
        let (number, args) = make_call(p, object);
        let change = p.hooks().begin_protect((FREE + PAGE, PAGE), READ);
        p.proxy.post(number, args);
        c.check(waiting).equals(waits(p), true);

        change.complete(|| ()).expect("complete");
        c.check(after).equals(p.proxy.finish(), wanted);
        p.proxy.close(object).expect("close");
        if number == syscall::ADDRESS_SPACE_QUERY {
            c.check("with the new permissions")
                .equals(p.region().permissions, READ.bits());
        }
        if number != syscall::ADDRESS_SPACE_UNMAP {
            p.unmap(FREE, 2 * PAGE).expect("unmap");
        }
    }

    p.map_new(FREE, PAGE).expect("map");
    let change = p.hooks().begin_unmap(FREE, PAGE);
    let (number, args) = p.protect_args((FREE, PAGE), READ);
    p.proxy.post(number, args);
    c.check("a protect waits for an unfinished unmap")
        .equals(waits(p), true);
    change.complete(|| ()).expect("complete");
    c.check("and then finds nothing mapped")
        .equals(p.proxy.finish(), Err(AxiomError::NotFound));

    p.map_new(FREE, PAGE).expect("map");
    let other = p
        .proxy
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .map(handle)
        .expect("another address space handle");
    let change = p.hooks().begin_protect((FREE, PAGE), READ);
    let (number, [_, args @ ..]) = p.protect_args((FREE, PAGE), WRITE);
    let [address, length, permissions, rest] = args;
    p.proxy
        .post(number, [raw(other), address, length, permissions, rest]);
    assert!(waits(p), "the protect waits");
    process::close_in(p.proxy.process(), other).expect("close");
    change.complete(|| ()).expect("complete");
    c.check("a protect whose handle is closed while it waits is refused")
        .equals(p.proxy.finish(), Err(AxiomError::InvalidHandle));
    c.check("and changes nothing")
        .equals(access(p, FREE), Some((false, false)));
    p.unmap(FREE, PAGE).expect("unmap");
}

/// A protect in the middle of a mapping needs two more ranges, and has them
/// from the start.
fn last_range_taken(c: &mut Checks, p: &mut Client) {
    p.map_new(FREE, 3 * PAGE).expect("map");
    let first = FREE + 4 * PAGE;
    let mut reserved = 0;
    while p.reserve(first + 2 * reserved * PAGE, PAGE).is_ok() {
        reserved += 1;
    }
    for index in 0..3 {
        p.unmap(first + 2 * index * PAGE, PAGE).expect("unmap");
    }

    let change = p.hooks().begin_protect((FREE + PAGE, PAGE), READ);
    c.check("a call elsewhere takes the last range during a protect")
        .equals(p.reserve(first, PAGE), Ok(first));
    c.check("and there is no other").equals(
        p.reserve(first + 2 * PAGE, PAGE),
        Err(AxiomError::OutOfMemory),
    );
    change.complete(|| ()).expect("complete");
    c.check("the protect still finishes").equals(
        [0, 1, 2].map(|page| access(p, FREE + page * PAGE)),
        [
            Some((true, false)),
            Some((false, false)),
            Some((true, false)),
        ],
    );
    c.check("a whole range needs no other range")
        .equals(p.protect((FREE, 3 * PAGE), READ), Ok(0));

    p.unmap(FREE, 3 * PAGE).expect("unmap");
    p.unmap(first, PAGE).expect("unmap");
    for index in 3..reserved {
        p.unmap(first + 2 * index * PAGE, PAGE).expect("unmap");
    }
}

/// Makes the arguments of a call that needs a page of the range at [`FREE`].
/// The object has one page.
type MakeCall = fn(&mut Client, Handle) -> (u64, [u64; 5]);

/// Another thread of the process is between two steps of an unmap.
fn unfinished_changes(c: &mut Checks, p: &mut Client) {
    let calls: [(&str, MakeCall, &str, Result<u64, AxiomError>); 5] = [
        (
            "a map waits for a changing range",
            |p, object| {
                p.map_args(MapRequest {
                    address: FREE + PAGE,
                    ..read_write(object, PAGE)
                })
            },
            "and then uses it",
            Ok(FREE + PAGE),
        ),
        (
            "a reserve waits for it",
            |p, _| p.reserve_args(FREE, PAGE),
            "and then reserves it",
            Ok(FREE),
        ),
        (
            "an unmap waits for it",
            |p, _| p.unmap_args(FREE, PAGE),
            "and then finds nothing mapped",
            Err(AxiomError::NotFound),
        ),
        (
            "a call buffer in it waits",
            |_, _| fill(FREE + PAGE, 8),
            "and is then refused",
            Err(AxiomError::InvalidArgument),
        ),
        (
            "a query waits for it",
            |p, _| p.query_args(FREE),
            "and then answers",
            Ok(0),
        ),
    ];
    for (waiting, make_call, after, wanted) in calls {
        p.map_new(FREE, 2 * PAGE).expect("map");
        let object = p.create(PAGE, RW).expect("create");
        let (number, args) = make_call(p, object);
        let change = p.hooks().begin_unmap(FREE, 2 * PAGE);
        p.proxy.post(number, args);
        c.check(waiting).equals(waits(p), true);

        change.complete(|| ()).expect("complete");
        c.check(after).equals(p.proxy.finish(), wanted);
        p.proxy.close(object).expect("close");
        if let Ok(address @ FREE..) = wanted {
            p.unmap(address, PAGE).expect("unmap");
        }
    }
    c.check("the query describes the free range")
        .equals(p.region().state, STATE_FREE);

    p.map_new(0, PAGE).expect("map at the lowest address");
    let change = p.hooks().begin_unmap(user::WINDOW_START, PAGE);
    let next = p.map_new(0, PAGE);
    c.check("the kernel never chooses a changing range")
        .equals(next, Ok(user::WINDOW_START + PAGE));
    c.check("a call elsewhere does not wait")
        .equals(p.query(FREE).map(|free| free.state), Ok(STATE_FREE));
    change.complete(|| ()).expect("complete");
    p.unmap(user::WINDOW_START + PAGE, PAGE).expect("unmap");
}

/// The buffer of a waiting call lies in a mapping that goes away.
fn buffers(c: &mut Checks, p: &mut Client) {
    let before = counts();
    let object = p.create(2 * PAGE, RW).expect("create");
    for (address, offset) in [(FREE, 0), (FREE + PAGE, PAGE)] {
        p.map(MapRequest {
            address,
            offset,
            ..read_write(object, PAGE)
        })
        .expect("map");
    }
    let space = p.hooks();
    space.change(FREE + PAGE, PageChange::Leave);

    let (number, args) = fill(FREE + PAGE - 8, 16);
    p.proxy.post(number, args);
    c.check("a call waits for the second page of its buffer")
        .equals(waits(p), true);
    space.unmap(FREE);
    c.check("and is refused when the first one is unmapped")
        .equals(p.proxy.finish(), Err(AxiomError::InvalidArgument));

    p.map(MapRequest {
        address: FREE,
        ..read_write(object, PAGE)
    })
    .expect("map");
    c.check("without a byte in the object")
        .equals(p.bytes(FREE, 4096), alloc::vec![0; 4096]);
    let (number, args) = fill(FREE + PAGE, 16);
    p.proxy.post(number, args);
    assert!(waits(p), "the call waits for the absent page");
    space.unmap(FREE + PAGE);
    c.check("an unmap of the absent page itself refuses it too")
        .equals(p.proxy.finish(), Err(AxiomError::InvalidArgument));

    p.unmap(FREE, PAGE).expect("unmap");
    p.proxy.close(object).expect("close");
    c.check("and the page, absent or not, was freed once")
        .equals(&counts(), &before);
}

/// The buffer of a waiting call loses its write permission.
fn protected_buffers(c: &mut Checks, p: &mut Client) {
    let before = counts();
    p.map_new(FREE, 2 * PAGE).expect("map");
    let space = p.hooks();
    space.change(FREE + PAGE, PageChange::Leave);
    let (number, args) = fill(FREE + PAGE - 8, 16);
    p.proxy.post(number, args);
    assert!(waits(p), "the call waits for the absent page");

    let protect = |permissions| {
        space
            .begin_protect((FREE, PAGE), permissions)
            .complete(|| ())
            .expect("complete");
    };
    protect(WRITE);
    c.check("a protect that keeps write lets a call wait on")
        .equals(waits(p), true);
    protect(READ);
    c.check("one that takes write from the other page ends it")
        .equals(p.proxy.finish(), Err(AxiomError::InvalidArgument));
    c.check("and neither page has a new byte")
        .equals(p.bytes(FREE, 2 * 4096), alloc::vec![0; 2 * 4096]);

    protect(WRITE);
    p.proxy.post(number, args);
    assert!(waits(p), "the call waits again");
    protect(READ);
    protect(WRITE);
    space.change(FREE + PAGE, PageChange::Arrive);
    c.check("write that comes back in time is enough")
        .equals(p.proxy.finish(), Ok(16));

    space.change(FREE + PAGE, PageChange::Leave);
    p.protect((FREE + PAGE, PAGE), READ).expect("protect");
    let info = p.space_info_args(FREE + PAGE);
    p.proxy.post(info.0, info.1);
    c.check("an absent page can lose write, and a call then never waits")
        .equals(p.proxy.finish(), Err(AxiomError::InvalidArgument));
    p.protect((FREE + PAGE, PAGE), WRITE).expect("protect");
    p.proxy.post(info.0, info.1);
    c.check("with write again, it is still absent")
        .equals(waits(p), true);
    space.change(FREE + PAGE, PageChange::Arrive);
    c.check("until it arrives").equals(p.proxy.finish(), Ok(0));

    p.unmap(FREE, 2 * PAGE).expect("unmap");
    c.check("and no frame or reference is lost")
        .equals(&counts(), &before);
}

/// Ranges that need several holds of the lock, and more frames than the
/// allocator once could remember.
fn many_pages(c: &mut Checks, p: &mut Client) {
    let last = FREE + (MANY - 1) * PAGE;
    p.map_new(FREE, MANY * PAGE).expect("map many pages");
    p.unmap(FREE, MANY * PAGE).expect("unmap");
    // The page tables of the range now exist and stay.
    let before = counts();

    for round in 0..4u64 {
        p.map_new(FREE, MANY * PAGE).expect("map many pages");
        assert_eq!(p.load(last), 0, "round {round}: a new object is zero");
        p.proxy.write(last, &(round + 1).to_le_bytes());
        assert_eq!(p.load(last), round + 1, "round {round}: ring 3 reads it");
        p.unmap(FREE, MANY * PAGE).expect("unmap");
    }
    c.check("four objects of 1100 pages, one after another, leave no frame")
        .equals(&counts(), &before);

    for _ in 0..40 {
        p.map_new(FREE, 32 * PAGE).expect("map");
        p.unmap(FREE, 16 * PAGE).expect("unmap the front");
        p.unmap(FREE + 16 * PAGE, 16 * PAGE).expect("and the back");
    }
    c.check("nor do forty objects of 32 pages")
        .equals(&counts(), &before);
}

/// A program reads a page, unmaps it, and reads it again at once.
fn stale_translations(c: &mut Checks) {
    for (name, pages) in [
        ("a page cannot be read after its unmap", 1),
        ("nor can the last of a few pages", 3),
        ("nor can one of a large range", 100),
    ] {
        let (mut p, _) = Client::new(&[]);
        p.map_new(FREE, pages * PAGE).expect("map");
        let last = FREE + (pages - 1) * PAGE;
        p.proxy.read_around(last, last);
        let (number, args) = p.unmap_args(FREE, pages * PAGE);
        p.proxy.post(number, args);
        let UserReturn::Fault(fault) = p.proxy.end() else {
            panic!("the proxy never exits");
        };
        c.check(name).equals(fault.address, Some(last));
    }
}

/// A program is killed while a call has given up the CPU.
fn ended_in_a_call(c: &mut Checks) {
    let baseline = counts();
    let size = MANY * PAGE;

    let (mut p, _) = Client::new(&[]);
    p.proxy.post(
        syscall::MEMORY_CREATE,
        [size, u64::from(RW.bits()), 0, 0, 0],
    );
    p.give_turns(3);
    let frames = memory::stats().expect("memory stats").frames_in_use;
    drop(p);
    c.check("a program killed while its object is cleared")
        .equals(
            memory::stats().expect("memory stats").frames_in_use < frames,
            true,
        );
    c.check("leaves no frame").equals(&counts(), &baseline);

    let (mut p, _) = Client::new(&[]);
    let object = p.create(size, RW).expect("create");
    let (number, args) = p.map_args(MapRequest {
        address: FREE,
        ..read_write(object, size)
    });
    p.proxy.post(number, args);
    p.give_turns(1);
    drop(p);
    c.check("nor does one killed in the middle of a map")
        .equals(&counts(), &baseline);

    let (mut p, _) = Client::new(&[]);
    p.map_new(FREE, size).expect("map");
    let (number, args) = p.unmap_args(FREE, size);
    p.proxy.post(number, args);
    p.give_turns(1);
    drop(p);
    c.check("nor in the middle of an unmap")
        .equals(&counts(), &baseline);

    let (mut p, _) = Client::new(&[]);
    p.map_new(FREE, size).expect("map");
    p.map_new(FREE + size, 3 * PAGE).expect("map");
    let (number, args) = p.protect_args((FREE, size + 2 * PAGE), READ);
    p.proxy.post(number, args);
    p.give_turns(1);
    drop(p);
    c.check("nor in the middle of a protect that split a mapping")
        .equals(&counts(), &baseline);

    let (mut p, _) = Client::new(&[]);
    let object = p.create(4 * PAGE, ALL).expect("create");
    p.map(read_write(object, 4 * PAGE)).expect("map");
    p.map_new(0, PAGE).expect("map without a handle");
    p.reserve(0, PAGE).expect("reserve");
    p.proxy.post(syscall::EXIT, [0; 5]);
    c.check("a program that exits with mappings and handles")
        .equals(p.proxy.end(), UserReturn::Exited(0));
    drop(p);
    c.check("leaves nothing either")
        .equals(&counts(), &baseline);
}
