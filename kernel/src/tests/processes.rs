//! Processes that hold and drop each other, and channels between two of them, for
//! the cases about the end of a process.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

#[cfg(any(feature = "test-delegate-end", feature = "test-stop"))]
use abi::Rights;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
use abi::channel::{MESSAGE_BYTES, MESSAGE_HANDLES};
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
use abi::memory::MapRequest;
use abi::process::PROCESS_RIGHTS;
use abi::{Handle, ObjectKind};
use handle_table::Access;
use object_arena::ObjectId;

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
use crate::ipc::{self, Limits};
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
use crate::objects::address_space::CHANGE_GROUP;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
use crate::objects::with_objects;
use crate::process;
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
use crate::tests::hooks::{settles, turns_until};
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
use crate::tests::mem_client::{ALL, Client, FREE, PAGE, read_write};
use crate::tests::proxy::Proxy;

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
pub(super) fn id(p: &Proxy) -> ObjectId {
    process::object_id(p.process()).expect("process id")
}

/// Gives `holder` a handle to `target`, as a `spawn` would.
pub(super) fn hold(holder: &Proxy, target: &Proxy) -> Handle {
    let access = Access::new(ObjectKind::Process, PROCESS_RIGHTS);
    process::grant_in(holder.process(), access, target.process()).expect("grant")
}

/// Lets everything run until the processes are gone. `false` if one stays.
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
pub(super) fn all_go(ids: &[ObjectId]) -> bool {
    settles(|| !ids.iter().any(|&id| process::is_live(id)))
}

/// A program in the middle of a map of `groups` groups. If the process ends,
/// the map gives up in its next hold once the test lets it resume.
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
pub(super) fn slow(groups: u64) -> Client {
    let (mut p, _) = Client::new(&[]);
    let size = groups * CHANGE_GROUP * PAGE;
    let object = p.create(size, ALL).expect("create");
    let (number, args) = p.map_args(MapRequest {
        address: FREE,
        ..read_write(object, size)
    });
    p.proxy.post(number, args);
    let space = p.hooks();
    assert!(turns_until(|| space.is_changing(FREE)), "a map has begun");
    p
}

/// The two ends of a new channel in the tables of two processes.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
pub(super) struct Link {
    /// The handle in the first process.
    pub(super) near: Handle,
    /// The handle in the second process.
    pub(super) far: Handle,
    /// The end behind `near`.
    pub(super) end: ObjectId,
}

/// Gives each of the two processes, by their kernel handles, one end of a new
/// channel. The kernel keeps no handle to it.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
pub(super) fn link(first: Handle, second: Handle) -> Link {
    let limits = Limits {
        bytes: u32::try_from(MESSAGE_BYTES).expect("small"),
        handles: u32::try_from(MESSAGE_HANDLES).expect("small"),
    };
    with_objects(|arena, kernel| {
        let ends = ipc::open_pair(arena, kernel, Some(limits)).expect("a channel");
        let mut give = |process, end| {
            let (kind, rights, object) = kernel.resolve(end).expect("its end");
            kernel.close(arena, end).expect("its handle");
            let (_, _, process) = kernel.resolve(process).expect("a process");
            // The reference and the rights go with the handle.
            let given = process::with_handles(arena, process, |_, handles| {
                handles.insert(Access::new(kind, rights), object)
            });
            (given.expect("a free slot"), object)
        };
        let (near, end) = give(first, ends.0);
        let (far, _) = give(second, ends.1);
        Link { near, far, end }
    })
}

/// Gives a process a second handle to the end behind `near`, which can write and
/// travel. The kernel keeps no handle to it.
#[cfg(any(feature = "test-delegate-end", feature = "test-stop"))]
pub(super) fn copy_writer(link: &Link, holder: Handle) -> Handle {
    let access = Access::new(ObjectKind::Channel, Rights::WRITE | Rights::TRANSFER);
    with_objects(|arena, kernel| {
        let (_, _, process) = kernel.resolve(holder).expect("a process");
        arena.retain(link.end).expect("a reference");
        process::with_handles(arena, process, |arena, handles| {
            let copy = handles.insert(access, link.end)?;
            ipc::add_copy(arena, (link.end, access.rights), ipc::ReferencePlace::Table);
            Ok::<_, abi::AxiomError>(copy)
        })
        .expect("a free slot")
    })
}
