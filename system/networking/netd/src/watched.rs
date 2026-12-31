//! A handle of the service with its entry in the wait set.

use user_runtime::abi::AxiomError;
use user_runtime::abi::conditions::Conditions;
use user_runtime::{Event, Interest, OwnedHandle, WaitEntry, WaitSet};

/// Whether the wait set reports an entry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Watch {
    Armed,
    Paused,
}

/// A handle that the service reads from when the wait set reports it. A drop closes
/// the handle, and the entry goes with it.
pub(super) struct Watched {
    set: &'static WaitSet,
    handle: OwnedHandle,
    entry: WaitEntry,
    state: Watch,
}

impl Watched {
    /// Adds an entry for the handle.
    ///
    /// # Errors
    ///
    /// The errors of [`WaitSet::add`]. The handle is closed then.
    pub(super) fn add(
        set: &'static WaitSet,
        handle: OwnedHandle,
        state: Watch,
    ) -> Result<Self, AxiomError> {
        let entry = set.add(handle.as_handle()?, interest(state))?;

        Ok(Self {
            set,
            handle,
            entry,
            state,
        })
    }

    pub(super) fn handle(&self) -> &OwnedHandle {
        &self.handle
    }

    /// Arms or pauses the entry. Without a change it makes no call.
    ///
    /// # Errors
    ///
    /// The errors of [`WaitSet::change`].
    pub(super) fn watch(&mut self, state: Watch) -> Result<(), AxiomError> {
        if state == self.state {
            return Ok(());
        }

        self.set.change(self.entry, interest(state))?;
        self.state = state;
        Ok(())
    }

    /// Whether the event is still one for this handle. It is not if an earlier event
    /// of the same wait closed the handle that it was for, or paused this entry. The
    /// set never uses a number twice, so a new handle in the place of an old one is
    /// not mistaken for it.
    pub(super) fn is_source_of(&self, event: &Event) -> bool {
        self.state == Watch::Armed && self.entry.number() == event.entry()
    }
}

fn interest(state: Watch) -> Interest {
    Interest {
        // The entry number says more than a key could.
        key: 0,
        conditions: (state == Watch::Armed).then_some(Conditions::READABLE),
        is_once: false,
    }
}
