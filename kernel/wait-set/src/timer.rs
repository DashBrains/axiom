//! Timers, and the heap of each set that finds the next one.
//!
//! The heap is an array of places. The timer at position `n` is not later than those
//! at `2n + 1` and `2n + 2`, so the first deadline is at the front. Each timer knows
//! its position, so one can be taken out anywhere. The array has room for as many
//! timers as the set has slots.

use crate::set::{Form, List, Place, Queue, Set};

/// A deadline that never passes.
const NEVER: u64 = u64::MAX;

/// When a timer is due, in nanoseconds of the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timer {
    pub key: u64,
    /// The next time. All ones is never.
    pub due: u64,
    /// From one time to the next. With 0 there is only one.
    pub period: u64,
}

impl Timer {
    /// How many times a timer that is due has been due at the time `now`.
    pub(crate) const fn times(self, now: u64) -> u64 {
        self.passed_periods(now) + 1
    }

    /// The timer after a report at the time `now`. Its next time is on the grid of
    /// the times before, and later than `now`. If there is none that fits, it is
    /// never due again.
    pub(crate) fn after_report(self, now: u64) -> Self {
        let next = if self.period == 0 {
            None
        } else {
            let last = self.due + self.passed_periods(now) * self.period;
            last.checked_add(self.period)
        };

        Self {
            due: next.unwrap_or(NEVER),
            ..self
        }
    }

    /// The whole periods from the time at which it was due until `now`. All ones is no
    /// time of a timer, also not when the clock has reached it.
    const fn passed_periods(self, now: u64) -> u64 {
        let now = if now == NEVER { NEVER - 1 } else { now };
        match now.saturating_sub(self.due).checked_div(self.period) {
            Some(periods) => periods,
            None => 0,
        }
    }
}

impl Set {
    /// The first deadline of the timers that no scan has found due yet. `None` if
    /// there is none that can pass.
    pub fn first_deadline(&self) -> Option<u64> {
        self.order(0).map(|(due, _)| due)
    }

    /// Moves the first timer to the end of the ready list if it is due at the time
    /// `now`. Returns whether it was.
    pub(crate) fn ready_next_timer(&mut self, now: u64) -> bool {
        if self.first_deadline().is_none_or(|due| due > now) {
            return false;
        }
        let Some(&place) = self.timers.first() else {
            return false;
        };

        self.unqueue(place);
        self.enqueue(place, List::Ready);
        true
    }

    /// Puts the timer at `place`, which waits nowhere, into the heap. One that is
    /// never due stays out.
    pub(crate) fn start_timer(&mut self, place: Place) {
        match self.entry(place).map(|entry| &entry.form) {
            Some(Form::Timer(timer)) if timer.due != NEVER => {}
            _ => return,
        }

        // Within the reserved memory: each timer has a slot, and is here once.
        let at = self.timers.len();
        self.timers.push(place);
        self.move_up(at);
    }

    /// Takes the timer at the position `at` out of the heap. The last one takes its
    /// place, and then moves to where it belongs.
    pub(crate) fn take_timer(&mut self, at: usize) {
        self.timers.swap_remove(at);
        if at < self.timers.len() {
            let at = self.move_up(at);
            self.move_down(at);
        }
    }

    /// What orders the heap: the deadline, and then the number, which grows with each
    /// add. `None` behind the end.
    fn order(&self, at: usize) -> Option<(u64, u64)> {
        let entry = self.entry(*self.timers.get(at)?)?;
        match entry.form {
            Form::Timer(timer) => Some((timer.due, entry.number)),
            Form::Object(_) => None,
        }
    }

    /// Moves the timer at `at` to the front until the one before it is not later.
    /// Returns its new position, which it then knows.
    fn move_up(&mut self, mut at: usize) -> usize {
        while at > 0 {
            let parent = (at - 1) / 2;
            if self.order(parent) <= self.order(at) {
                break;
            }
            self.swap_timers(at, parent);
            at = parent;
        }
        self.note_position(at);
        at
    }

    /// Moves the timer at `at` to the back until those behind it are not earlier.
    fn move_down(&mut self, mut at: usize) {
        loop {
            let children = [2 * at + 1, 2 * at + 2];
            let earliest = children
                .into_iter()
                .filter_map(|child| Some((self.order(child)?, child)))
                .min();
            match earliest {
                Some((order, child)) if Some(order) < self.order(at) => {
                    self.swap_timers(at, child);
                    at = child;
                }
                _ => return,
            }
        }
    }

    fn swap_timers(&mut self, one: usize, other: usize) {
        self.timers.swap(one, other);
        self.note_position(one);
        self.note_position(other);
    }

    /// Tells the timer at the position `at` where it is.
    fn note_position(&mut self, at: usize) {
        let (Some(&place), Ok(position)) = (self.timers.get(at), u16::try_from(at)) else {
            return;
        };
        if let Some(entry) = self.entry_mut(place) {
            entry.queue = Queue::Timers(position);
        }
    }
}
