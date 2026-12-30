//! Waits for a word in memory (ADR 0061). These calls are provisional: a program
//! that uses them runs only on a kernel of the ABI version it was built for.
//!
//! A thread that wakes others first stores the new value and then calls
//! [`atomic_wake`]. A thread that waits looks at the word again after every
//! result, also after [`WordWait::Woken`], because the wake can be one for an
//! earlier use of the memory.

use abi::atomic::{PRIVATE, WOKEN};
use abi::{AxiomError, syscall as numbers};
use core::sync::atomic::AtomicU32;

use crate::{Deadline, syscall};

/// Who meets at a word. Both sides have to state the same.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WordScope {
    /// The threads of this program, by the address of the word.
    Private,
    /// Every program that has mapped the memory object, by the place of the word
    /// in it.
    Shared,
}

impl WordScope {
    const fn flags(self) -> u64 {
        match self {
            Self::Private => PRIVATE as u64,
            Self::Shared => 0,
        }
    }
}

/// How an [`atomic_wait`] ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WordWait {
    /// [`atomic_wake`] chose this thread.
    Woken,
    /// The word did not hold the expected value.
    Changed,
}

/// Blocks while `word` holds `expected`, until [`atomic_wake`] chooses this thread.
/// The kernel compares and registers in one step, so no wake that follows a store
/// is lost.
///
/// # Errors
///
/// `TimedOut` if the word still holds `expected` at the deadline, or if its page
/// has not come by then, `PageUnavailable` if the page cannot be supplied, and
/// `InvalidArgument` if another thread unmaps the page or takes the access away
/// during the wait.
pub fn atomic_wait(
    word: &AtomicU32,
    expected: u32,
    (scope, deadline): (WordScope, Deadline),
) -> Result<WordWait, AxiomError> {
    let end = syscall(
        numbers::ATOMIC_WAIT,
        [
            address(word),
            expected.into(),
            scope.flags(),
            deadline.to_raw(),
            0,
        ],
    )?;

    Ok(if end == WOKEN {
        WordWait::Woken
    } else {
        WordWait::Changed
    })
}

/// Wakes at most `count` threads that wait for `word`, and returns their number.
/// `u32::MAX` wakes all.
///
/// Nothing reads the word, so a pointer is enough. With [`WordScope::Private`] it
/// can also be one to memory that another thread has freed meanwhile.
///
/// # Errors
///
/// `InvalidArgument` for a count of 0, for a pointer that is not aligned or
/// outside the memory of programs, and with [`WordScope::Shared`] for a word that
/// this program cannot write.
pub fn atomic_wake(
    word: *const AtomicU32,
    count: u32,
    scope: WordScope,
) -> Result<u32, AxiomError> {
    let woken = syscall(
        numbers::ATOMIC_WAKE,
        [address(word), count.into(), scope.flags(), 0, 0],
    )?;

    u32::try_from(woken).map_err(|_| AxiomError::InvalidArgument)
}

/// The address of the word. The kernel loads it atomically, as other threads may
/// store to it.
fn address(word: *const AtomicU32) -> u64 {
    crate::word(word.expose_provenance())
}
