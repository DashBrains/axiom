//! Hooks for the cases that change an address space while a system call is
//! between two of its rounds: they do what another thread of the process, or
//! the memory manager, would do at that time.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::memory::Permissions;
use abi::user;
use alloc::boxed::Box;
use mapping_table::{Afterward, Span};
use object_arena::ObjectId;
use spin::Mutex;

use crate::arch::paging::{PageChange, UserAddress};
use crate::memory::{self, Pages};
use crate::objects::address_space::{self, Change, Refused};
use crate::objects::{self, with_objects};
use crate::scheduler::{self, Block, ThreadState};

/// An action for [`after_round`] to run.
struct Hook {
    /// Rounds still to come, with the one that triggers the action.
    rounds: usize,
    action: Box<dyn FnOnce() + Send>,
}

static HOOK: Mutex<Option<Hook>> = Mutex::new(None);

/// Runs `action` after the next `rounds` rounds of system calls.
pub(super) fn arm(rounds: usize, action: impl FnOnce() + Send + 'static) {
    *HOOK.lock() = Some(Hook {
        rounds,
        action: Box::new(action),
    });
}

/// Called by the copy loop after each round, with no lock held.
pub(crate) fn after_round() {
    let due = {
        let mut hook = HOOK.lock();
        if let Some(hook) = hook.as_mut() {
            hook.rounds -= 1;
        }
        hook.take_if(|hook| hook.rounds == 0)
    };
    if let Some(hook) = due {
        (hook.action)();
    }
}

/// Called when the pages of a memory object go. That can free many frames, so
/// it never happens under the object lock (O3).
pub(crate) fn pages_dropped() {
    assert!(!objects::is_locked(), "pages freed under OBJECTS (O3)");
}

/// The address space of a proxy.
#[derive(Clone, Copy)]
pub(super) struct Space {
    pub(super) id: ObjectId,
    pub(super) root: u64,
}

impl Space {
    pub(super) fn address(self, virt: u64) -> UserAddress {
        UserAddress {
            root: self.root,
            virt,
        }
    }

    /// Changes the page at `page`, and starts the next round of a call that
    /// waits, unless the change is one a waiting call can ignore.
    pub(super) fn change(self, page: u64, change: PageChange) {
        memory::change_user_page(self.address(page), change).expect("a mapped page");
        match change {
            PageChange::Arrive | PageChange::Protect => {
                scheduler::wake_page_waiters(self.root);
            }
            PageChange::Leave | PageChange::Clean => {}
        }
    }

    /// Unmaps the page at `page`.
    pub(super) fn unmap(self, page: u64) {
        self.begin_unmap(page, user::PAGE_SIZE)
            .complete(|| ())
            .expect("unmap");
    }

    /// Begins to unmap a range, which stays marked until the change is
    /// complete.
    pub(super) fn begin_unmap(self, start: u64, length: u64) -> Change {
        let span = Span::new(start, length).expect("whole pages");
        begun(with_objects(|arena, _| {
            address_space::begin_unmap(arena, self.id, (span, Afterward::Free))
        }))
    }

    /// Begins to protect a range, which stays marked until the change is
    /// complete.
    pub(super) fn begin_protect(
        self,
        (start, length): (u64, u64),
        permissions: Permissions,
    ) -> Change {
        let span = Span::new(start, length).expect("whole pages");
        begun(with_objects(|arena, _| {
            address_space::begin_protect(arena, self.id, (span, permissions))
        }))
    }

    /// Maps a new page that starts with `bytes`.
    pub(super) fn map(self, page: u64, bytes: &[u8]) {
        let mut pages = Pages::new(1).expect("a page");
        pages.write(0, bytes).expect("bytes of one page");
        address_space::map_new_object(self.id, page, Permissions::READ_WRITE, pages)
            .expect("map a page");
    }
}

fn begun(result: Result<Change, Refused>) -> Change {
    match result {
        Ok(change) => change,
        Err(Refused::Changing) => panic!("the range is already changing"),
        Err(Refused::Failed(error)) => panic!("change refused: {error:?}"),
    }
}

/// Whether the thread in `slot` waits for a page.
pub(super) fn is_waiting(slot: usize) -> bool {
    matches!(scheduler::state(slot), ThreadState::Blocked(Block::Page))
}
