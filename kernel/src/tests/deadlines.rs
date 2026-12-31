//! Deadlines of the calls that wait (ADR 0061): how a case makes one, and the
//! checks that every such call has to pass.
//!
//! The checks move the clock on by hand, so none depends on the speed of the
//! host.

use abi::clock::tick_start;

use crate::scheduler::clock;

/// Ticks to a deadline that no preparation reaches, however slow the host is. A
/// case moves the clock on to it.
#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-stop",
    feature = "test-threads",
    feature = "test-udev-reset",
    feature = "test-user-copy",
    feature = "test-timers",
    feature = "test-waitset"
))]
pub(super) const FAR: u64 = 1 << 20;

/// The deadline that has passed when the clock has moved on by `ticks`. For
/// `FOREVER` it never passes.
pub(super) fn deadline_in(ticks: u64) -> u64 {
    tick_start(clock::ticks().saturating_add(ticks))
}

#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-threads",
    feature = "test-udev-reset",
    feature = "test-waitset"
))]
pub(super) use calls::TimedCall;

#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-threads",
    feature = "test-udev-reset",
    feature = "test-waitset"
))]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
mod calls {
    use abi::AxiomError;
    use abi::channel::FOREVER;
    use abi::clock::tick_start;

    use super::FAR;
    use crate::scheduler::{self, Block, ThreadSet, ThreadState, clock};
    use crate::tests::checks::Checks;
    use crate::tests::hooks;
    use crate::tests::proxy::Proxy;

    /// Ticks to give a thread before a check fails.
    const PATIENCE: u64 = 2_000;

    /// A call that has to wait, because nothing happens until its deadline.
    pub(in crate::tests) struct TimedCall<'a> {
        pub(in crate::tests) caller: &'a mut Proxy,
        pub(in crate::tests) number: u64,
        /// The arguments, with the deadline in place `deadline`.
        pub(in crate::tests) args: [u64; 5],
        pub(in crate::tests) deadline: usize,
        /// The result if the deadline passes while the call waits.
        pub(in crate::tests) late: AxiomError,
        /// Undoes what a call has left that waited in vain.
        pub(in crate::tests) undo: &'a mut dyn FnMut(),
    }

    impl TimedCall<'_> {
        /// Checks the call with deadlines of every kind. In the end the caller is
        /// in a wait that never times out, and the case has to end that.
        pub(in crate::tests) fn check(&mut self, c: &mut Checks) {
            clock::advance_to(clock::ticks() + FAR);
            let long_ago = [0, 1].map(|deadline| self.at_once(deadline));
            let now = self.at_once(tick_start(clock::ticks()));
            let passed = Some(Err(AxiomError::TimedOut));
            c.check("a deadline of 0, one of long ago, and one of now have passed")
                .equals((long_ago, now), ([passed; 2], passed));
            // A wait that is over as soon as it starts gives the same result.
            let [long_ago, now] = [0, tick_start(clock::ticks())].map(|deadline| {
                let before = hooks::rounds();
                self.at_once(deadline);
                hooks::rounds() - before
            });
            c.check("a deadline of now takes no more looks than one of long ago")
                .equals(now, long_ago);

            c.check("a deadline passes at the first tick that is not before it")
                .equals(
                    [-1, 0, 1].map(|offset| self.waits_beyond(offset)),
                    [
                        (0, Err(self.late)),
                        (0, Err(self.late)),
                        (1, Err(self.late)),
                    ],
                );

            let tick = clock::ticks() + FAR;
            let deadline = tick_start(tick);
            clock::advance_to(tick - FAR / 2);
            self.post(deadline);
            let waits = [self.parked(), self.parked_after_wake()];
            clock::advance_to(tick);
            let ended = self.finish();
            c.check("neither a later start nor a wake for nothing moves a deadline")
                .equals((waits, ended), ([tick; 2], Err(self.late)));
            c.check("the call with the same deadline then ends at once")
                .equals(self.at_once(deadline), Some(Err(AxiomError::TimedOut)));

            self.post(FOREVER);
            let before = self.parked();
            clock::advance_to(clock::ticks() + FAR);
            c.check("a deadline of all ones never passes")
                .equals([before, self.parked_after_wake()], [u64::MAX; 2]);
        }

        /// Waits with a deadline `offset` nanoseconds from the start of a tick.
        /// Returns how many ticks after that one the wait ends, and its result.
        fn waits_beyond(&mut self, offset: i64) -> (i64, Result<u64, AxiomError>) {
            let tick = clock::ticks() + FAR;
            let deadline = tick_start(tick).checked_add_signed(offset);
            self.post(deadline.expect("a deadline in range"));
            let end = self.parked();
            let end = end - u64::from(self.ends_before(end));
            clock::advance_to(end);
            (end.cast_signed() - tick.cast_signed(), self.finish())
        }

        /// Whether the call ends one tick before `end`, also after it has looked
        /// again. On a slow host `end` can come first, and then the answer is no.
        fn ends_before(&self, end: u64) -> bool {
            let slot = self.caller.slot();
            clock::advance_to(end - 1);
            let rounds = scheduler::switch_ins(slot);
            scheduler::wake(ThreadSet::only(slot));
            loop {
                let is_done = self.caller.is_done();
                let waits =
                    scheduler::switch_ins(slot) != rounds && self.deadline_of_wait().is_some();
                // The clock is read last, so it shows that the call was done before.
                if is_done || waits || clock::ticks() >= end {
                    return is_done && clock::ticks() < end;
                }
                scheduler::kernel_yield();
            }
        }

        fn post(&mut self, deadline: u64) {
            let mut args = self.args;
            *args.get_mut(self.deadline).expect("an argument") = deadline;
            self.caller.post(self.number, args);
        }

        /// The result of a call that does not wait. `None` if it does.
        fn at_once(&mut self, deadline: u64) -> Option<Result<u64, AxiomError>> {
            self.post(deadline);
            let latest = clock::ticks() + PATIENCE;
            while !self.caller.is_done() {
                if self.deadline_of_wait().is_some() {
                    return None;
                }
                assert!(clock::ticks() < latest, "the call neither ends nor waits");
                scheduler::kernel_yield();
            }

            Some(self.caller.finish())
        }

        fn finish(&mut self) -> Result<u64, AxiomError> {
            let result = self.caller.finish();
            (self.undo)();
            result
        }

        /// The tick at which the wait of the caller ends, if it waits now.
        fn deadline_of_wait(&self) -> Option<u64> {
            let ThreadState::Blocked(
                Block::Message { deadline }
                | Block::Process { deadline }
                | Block::Thread { deadline }
                | Block::FaultPort { deadline }
                | Block::Device { deadline }
                | Block::Interrupt { deadline, .. }
                | Block::Set { deadline, .. }
                | Block::Word { deadline },
            ) = scheduler::state(self.caller.slot())
            else {
                return None;
            };

            Some(deadline)
        }

        /// The tick at which the wait of the caller ends, once it waits.
        fn parked(&self) -> u64 {
            let latest = clock::ticks() + PATIENCE;
            loop {
                if let Some(deadline) = self.deadline_of_wait() {
                    return deadline;
                }
                assert!(!self.caller.is_done(), "the call has to wait");
                assert!(clock::ticks() < latest, "the call never waits");
                scheduler::kernel_yield();
            }
        }

        /// The same after the caller has looked again for no reason.
        fn parked_after_wake(&self) -> u64 {
            let slot = self.caller.slot();
            let rounds = scheduler::switch_ins(slot);
            scheduler::wake(ThreadSet::only(slot));
            let latest = clock::ticks() + PATIENCE;
            while scheduler::switch_ins(slot) == rounds {
                assert!(clock::ticks() < latest, "the wake has an effect");
                scheduler::kernel_yield();
            }
            self.parked()
        }
    }
}
