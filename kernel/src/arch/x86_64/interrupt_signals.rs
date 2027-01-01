//! One bit for each interrupt source, for waits that watch several of them (ADR 0061, I3).
//!
//! - **The handler** raises the count of the source and then sets its bit, both with release
//!   order. It takes no lock for the bit, and it does not know who waits.
//! - **A thread** that waits looks at the bits of its sources in every look at its wait
//!   ([`SourceSet::has_signal`]).
//! - **A round** of a wait takes the bits first and reads the counts after that
//!   ([`SourceSet::take_signals`]). So a message that this round does not count sets the bit
//!   again.
//!
//! A bit only says that a source is worth a look. It can stay behind after the count was
//! acknowledged, and then costs one look.

use core::sync::atomic::{AtomicU64, Ordering};

use super::message_interrupts::InterruptSource;

const WORD_BITS: usize = u64::BITS as usize;
const WORDS: usize = InterruptSource::COUNT / WORD_BITS;

static SIGNALS: [AtomicU64; WORDS] = [const { AtomicU64::new(0) }; WORDS];

/// The word of a source, and its bit there.
fn place(source: InterruptSource) -> (usize, u64) {
    let index = source.index();
    (index / WORD_BITS, 1 << (index % WORD_BITS))
}

fn word(source: InterruptSource) -> (&'static AtomicU64, u64) {
    let (at, bit) = place(source);
    let Some(word) = SIGNALS.get(at) else {
        panic!("every source has a bit");
    };
    (word, bit)
}

/// Says that `source` has counted a message. For the handler, after the count.
pub(super) fn raise(source: InterruptSource) {
    let (word, bit) = word(source);
    word.fetch_or(bit, Ordering::Release);
    crate::scheduler::signal_polled_source();
}

/// Forgets the messages of the use before. The caller has the lock of the source, so no
/// handler is between its count and its bit.
pub(super) fn clear(source: InterruptSource) {
    let (word, bit) = word(source);
    word.fetch_and(!bit, Ordering::Relaxed);
}

/// Some of the sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceSet([u64; WORDS]);

impl SourceSet {
    pub(crate) const EMPTY: Self = Self([0; WORDS]);

    /// Adds a source. Returns whether it is new.
    pub(crate) fn insert(&mut self, source: InterruptSource) -> bool {
        let is_new = !self.contains(source);
        let (at, bit) = place(source);
        if let Some(word) = self.0.get_mut(at) {
            *word |= bit;
        }
        is_new
    }

    /// Removes a source. Returns whether it was there.
    pub(crate) fn remove(&mut self, source: InterruptSource) -> bool {
        let was_there = self.contains(source);
        let (at, bit) = place(source);
        if let Some(word) = self.0.get_mut(at) {
            *word &= !bit;
        }
        was_there
    }

    fn contains(&self, source: InterruptSource) -> bool {
        let (at, bit) = place(source);
        self.0.get(at).is_some_and(|word| word & bit != 0)
    }

    /// Whether one of the sources has its bit set. This takes no lock.
    pub(crate) fn has_signal(&self) -> bool {
        let mut words = self.0.iter().zip(&SIGNALS);
        words.any(|(&sources, signals)| {
            sources != 0 && signals.load(Ordering::Acquire) & sources != 0
        })
    }

    /// Clears the bits of the sources, and returns those whose bit was set. The caller
    /// looks at the counts of these after this.
    pub(crate) fn take_signals(&self) -> Self {
        let mut taken = Self::EMPTY;
        for ((&sources, signals), taken) in self.0.iter().zip(&SIGNALS).zip(&mut taken.0) {
            if sources != 0 && signals.load(Ordering::Relaxed) & sources != 0 {
                *taken = signals.fetch_and(!sources, Ordering::Acquire) & sources;
            }
        }
        taken
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = InterruptSource> {
        let mut left = self.0;
        core::iter::from_fn(move || {
            let mut words = left.iter_mut().enumerate();
            let (at, word) = words.find(|(_, word)| **word != 0)?;
            let bit = word.trailing_zeros() as usize;
            *word &= *word - 1;
            InterruptSource::at(at * WORD_BITS + bit)
        })
    }
}
