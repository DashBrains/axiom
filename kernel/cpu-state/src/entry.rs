//! Confirmation that a particular CPU has entered the kernel.

use core::sync::atomic::{AtomicU64, Ordering};

/// The requests to one CPU. The requester publishes any work for that CPU
/// before asking. The CPU confirms from the kernel, before its final return look.
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct EntryConfirmation {
    wanted: AtomicU64,
    done: AtomicU64,
}

impl EntryConfirmation {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            wanted: AtomicU64::new(0),
            done: AtomicU64::new(0),
        }
    }

    /// Publishes a request and returns its number.
    ///
    /// # Panics
    ///
    /// If every number has been used.
    #[must_use]
    pub fn ask(&self) -> u64 {
        let Ok(previous) = self
            .wanted
            .try_update(Ordering::Release, Ordering::Relaxed, |number| {
                number.checked_add(1)
            })
        else {
            panic!("kernel entry confirmation tickets exhausted");
        };
        previous + 1
    }

    /// Confirms the requests published before this look. A nested interrupt
    /// can confirm a later request before the interrupted answer completes.
    pub fn answer(&self) {
        let wanted = self.wanted.load(Ordering::Acquire);
        if wanted > self.done.load(Ordering::Relaxed) {
            self.done.fetch_max(wanted, Ordering::Release);
        }
    }

    /// Whether the CPU has answered this request.
    #[must_use]
    pub fn confirmed(&self, number: u64) -> bool {
        self.done.load(Ordering::Acquire) >= number
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_entry_confirms_all_requests_up_to_its_look() {
        let first = EntryConfirmation::new();
        let second = EntryConfirmation::new();
        let a = first.ask();
        let b = first.ask();
        let peer = second.ask();

        assert!(!first.confirmed(a));
        second.answer();
        assert!(second.confirmed(peer));
        assert!(!first.confirmed(b));

        first.answer();
        let c = first.ask();
        assert!(first.confirmed(a));
        assert!(first.confirmed(b));
        assert!(!first.confirmed(c));
        first.answer();
        assert!(first.confirmed(c));
    }
}
