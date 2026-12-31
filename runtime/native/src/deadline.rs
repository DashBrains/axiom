//! The deadlines of the calls that wait (ADR 0061).

use core::time::Duration;

use abi::clock::{MONOTONIC, deadline_after, tick_of_deadline, tick_start};
use abi::syscall as numbers;

use crate::syscall;

/// The point of the monotonic clock at which a call stops waiting. It stays the
/// same for a call that is repeated, and for several calls in a row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Deadline(u64);

impl Deadline {
    /// Has always passed: the call looks once and does not wait for anything to
    /// happen.
    pub const PASSED: Self = Self(0);
    /// Never passes.
    pub const NEVER: Self = Self(u64::MAX);

    /// At least `duration` from now. It is one step of the clock later, because
    /// the clock can be just before its next step. A time that the clock cannot
    /// reach never passes.
    ///
    /// # Panics
    ///
    /// If the kernel has no monotonic clock, which it promises to have.
    pub fn after(duration: Duration) -> Self {
        let Ok(now) = syscall(numbers::CLOCK_READ, [MONOTONIC.into(), 0, 0, 0, 0]) else {
            panic!("the kernel has no monotonic clock");
        };

        Self(deadline_after(now, duration))
    }

    /// When the count of [`ticks`](crate::ticks) becomes `tick`, for a program
    /// that keeps its times in ticks.
    pub const fn at_tick(tick: u64) -> Self {
        Self(tick_start(tick))
    }

    /// Checks the same monotonic deadline used by the kernel's wait calls.
    pub fn has_passed(self) -> bool {
        self != Self::NEVER && crate::ticks() >= tick_of_deadline(self.0)
    }

    pub(crate) const fn to_raw(self) -> u64 {
        self.0
    }
}

/// How long `ticks` are, the unit of service messages, [`sleep`](crate::sleep),
/// and [`ticks`](crate::ticks).
pub const fn duration_of_ticks(ticks: u64) -> Duration {
    Duration::from_nanos(tick_start(ticks))
}
