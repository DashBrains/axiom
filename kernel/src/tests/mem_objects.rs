//! `test-mem-objects`: memory objects and mappings as a ring-3 program uses
//! them (ADR 0045), and what is left when it ends.
//!
//! - **Objects:** cleared pages of a fixed size. Handles and mappings keep
//!   them alive, and the last of both frees them.
//! - **Mappings:** the kernel chooses the lowest free range, two mappings show
//!   the same bytes, and an unmap can split one.
//! - **Reservations:** the kernel never chooses an address in one.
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
use crate::process::UserReturn;
use crate::process::usermode::CODE_BASE;
use crate::scheduler;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::hooks::is_waiting;
use crate::tests::mem_client::{ALL, Client, FREE, PAGE, RW, fill, raw, read_write};
use crate::tests::proxy::{MAILBOX, pattern};

/// Turns to give a call before deciding that it does not wait.
const PATIENCE: usize = 200;
/// Pages that need more than one hold of the lock to map or unmap.
const MANY: u64 = 1100;

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("mem-objects");
    let (mut p, _) = Client::new(&[]);

    objects(&mut c, &mut p);
    program_ranges(&mut c, &mut p);
    sharing(&mut c, &mut p);
    lifetime(&mut c, &mut p);
    cleared(&mut c, &mut p);
    splits(&mut c, &mut p);
    reservations(&mut c, &mut p);
    permissions(&mut c, &mut p);
    unfinished_changes(&mut c, &mut p);
    buffers(&mut c, &mut p);
    many_pages(&mut c, &mut p);

    drop(p);
    c.check("a program that ends gives everything back")
        .equals(&counts(), &baseline);

    stale_translations(&mut c);
    ended_in_a_call(&mut c);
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
    give_turns(&p, 3);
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
    give_turns(&p, 1);
    drop(p);
    c.check("nor does one killed in the middle of a map")
        .equals(&counts(), &baseline);

    let (mut p, _) = Client::new(&[]);
    p.map_new(FREE, size).expect("map");
    let (number, args) = p.unmap_args(FREE, size);
    p.proxy.post(number, args);
    give_turns(&p, 1);
    drop(p);
    c.check("nor in the middle of an unmap")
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

/// Lets the proxy's posted call run `turns` times, and checks that it is not
/// done.
fn give_turns(p: &Client, turns: u64) {
    let slot = p.proxy.slot();
    let start = scheduler::switch_ins(slot);
    while scheduler::switch_ins(slot) < start + turns {
        scheduler::kernel_yield();
    }
    assert!(!p.proxy.is_done(), "the call is still running");
}
