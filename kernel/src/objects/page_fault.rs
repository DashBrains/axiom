//! What a page fault of a program means (ADR 0059, ADR 0062).
//!
//! Its CPU can have used a translation that is older than the page tables: a change that
//! only gives access asks no other CPU to drop its translations, and a change can end
//! before the handler takes its first hold of `OBJECTS`. So that hold compares three
//! things: a change that covers the page, the record of the mapping, and the entry in
//! the page tables.
//!
//! | Record | Entry | Meaning |
//! | --- | --- | --- |
//! | A change allows the access | Any | The thread waits for its end and tries again |
//! | A change does not allow it | Any | Real |
//! | Does not allow the access | Unused, absent, or no more access than the record | Real |
//! | Allows it | Present and allows it | The CPU drops its translation of the page, and the thread tries again |
//! | Allows it | Present with less access, or absent | Real |
//! | Allows some access | Unused | The page tables are damaged |
//! | Any | Present with more access than the record | The page tables are damaged |
//!
//! Damage is a panic. While a change covers the page, the record and the entries may
//! differ, so nothing compares them then.

use abi::memory::Permissions;
use mapping_table::{Refusal, Region, Usage};
use object_arena::ObjectId;

use super::address_space::AddressSpace;
use super::arena_error;
use super::wait::{self, CallError, Event, Pause};
use crate::arch::paging::{self, UserAddress, UserPage};
use crate::memory;
use crate::scheduler::Block;

/// What a page fault of a program means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The program goes on at the same instruction, unless its thread is marked.
    Retry,
    /// The program may not use the page so.
    Real(FaultCause),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FaultCause {
    NoMapping = 1,
    Protection = 2,
    PageUnavailable = 3,
}

/// Decides about a fault of the running thread, which needed `access` at
/// `address`.
///
/// If an unfinished change covers the address, the permissions after that
/// change decide at once. If they allow the access, the thread waits for the
/// end of that change, and of no later one, and then tries again. Another fault then
/// decides about what the page is by that time.
///
/// # Panics
///
/// If the page tables are damaged (P3).
pub(crate) fn decide(process: ObjectId, (address, access): (u64, Permissions)) -> Fault {
    #[cfg(feature = "test-smp-unmap")]
    crate::tests::smp_unmap::before_first_hold(address);

    #[cfg(feature = "test-tickets-stop")]
    crate::tests::tickets_stop::before_page_fault_hold();

    let mut awaited = None;
    let outcome = wait::until(|arena, wait| {
        if awaited.is_some() && crate::scheduler::report_requested() {
            return Ok(Fault::Retry);
        }
        let id = crate::process::address_space_id(arena, process)?;
        let space = arena.get(id).map_err(arena_error)?.as_address_space()?;
        let change = space.mappings().change_at(address);
        if let Some(awaited) = awaited
            && change.map(|change| change.id) != Some(awaited)
        {
            return Ok(Fault::Retry);
        }
        let Some(change) = change else {
            return Ok(compare(space, (address, access)));
        };
        if !change.permissions.contains(access) {
            return Ok(Fault::Real(FaultCause::Protection));
        }

        if crate::scheduler::report_requested() {
            return Ok(Fault::Retry);
        }
        awaited = Some(change.id);
        wait.register(arena, (id, Event::Page));
        Err(Pause::Park(Block::Page))
    });
    match outcome {
        Ok(fault) => fault,
        // The thread stops on its way back, before it touches the page again.
        Err(CallError::Ended) => Fault::Retry,
        // A live thread keeps its process and address space. The process marks
        // its live threads in the same hold that ends its address space (O6).
        // The wait checks the thread's mark before this round and has no deadline.
        Err(CallError::Failed(error)) => {
            panic!("a running thread has no address space to look at (O1): {error:?}")
        }
    }
}

/// Compares the record of the page at `address`, which no change covers, with its entry.
/// If only the translation of this CPU was old, it is gone afterward. `space` is the
/// address space of the running thread.
fn compare(space: &AddressSpace, (address, access): (u64, Permissions)) -> Fault {
    let permissions = recorded(space, address);
    let recorded = permissions.and_then(UserPage::new);
    let root = space.root();
    let entry = memory::user_leaf(UserAddress {
        root,
        virt: address,
    });
    let present = entry.as_ref().filter(|leaf| leaf.is_present);

    if let Some(recorded) = recorded
        && entry.is_none()
    {
        panic!(
            "the page tables at {root:#x} have no page at {address:#x}, whose record is {recorded:?} (P3)"
        );
    }
    if let Some(leaf) = present
        && !recorded.is_some_and(|recorded| leaf.access.is_within(recorded.access()))
    {
        panic!(
            "the page tables at {root:#x} allow {:?} at {address:#x}, whose record is {recorded:?} (P3)",
            leaf.access
        );
    }

    let Some(permissions) = permissions else {
        return Fault::Real(FaultCause::NoMapping);
    };
    if !permissions.contains(access) {
        return Fault::Real(FaultCause::Protection);
    }
    let Some(leaf) = present else {
        return Fault::Real(FaultCause::PageUnavailable);
    };
    if !leaf.access.allows(access) {
        return Fault::Real(FaultCause::Protection);
    }

    // Only Intel promises that the fault has removed the old translation. After this, the
    // same access can fault again on this CPU only if another change came. A thread that
    // moves to another CPU can meet an old translation there, once for each CPU.
    paging::forget_translation(address);
    Fault::Retry
}

/// What the record of the page at `address`, which no change covers, allows. Nothing
/// outside the user window, for a free or reserved page.
fn recorded(space: &AddressSpace, address: u64) -> Option<Permissions> {
    match space.mappings().region(address) {
        Ok(Region {
            usage: Usage::Mapped(mapping),
            ..
        }) => Some(mapping.permissions),
        Ok(_) | Err(Refusal::OutsideLimits) => None,
        Err(refusal) => panic!("a page without a change has no record (P3): {refusal:?}"),
    }
}
