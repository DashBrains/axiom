//! Byte accounting for a batch of allocations and their ancestor jobs.

#![no_std]

/// The two byte counters of a job.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Usage {
    pub memory: usize,
    pub pinned: usize,
}

impl Usage {
    const ZERO: Self = Self {
        memory: 0,
        pinned: 0,
    };

    pub const fn memory(bytes: usize) -> Self {
        Self {
            memory: bytes,
            pinned: 0,
        }
    }

    pub const fn checked_add(self, other: Self) -> Option<Self> {
        let (Some(memory), Some(pinned)) = (
            self.memory.checked_add(other.memory),
            self.pinned.checked_add(other.pinned),
        ) else {
            return None;
        };
        Some(Self { memory, pinned })
    }

    const fn checked_sub(self, other: Self) -> Option<Self> {
        let (Some(memory), Some(pinned)) = (
            self.memory.checked_sub(other.memory),
            self.pinned.checked_sub(other.pinned),
        ) else {
            return None;
        };
        Some(Self { memory, pinned })
    }
}

/// An index in one ledger. Paths start at the root and end at the payer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobId(pub usize);

impl JobId {
    pub const ROOT: Self = Self(0);
}

/// A batch accumulates one delta per job. Each allocation contributes its
/// own bytes once to every job on its path, including any shared ancestors.
pub struct Batch<const N: usize>([Usage; N]);

impl<const N: usize> Batch<N> {
    pub const fn new() -> Self {
        Self([Usage::ZERO; N])
    }

    /// Adds one allocation. The caller supplies the payer's immutable path.
    /// Returns false on an invalid path or overflow and leaves the batch intact.
    pub fn add(&mut self, path: &[JobId], amount: Usage) -> bool {
        if path.first() != Some(&JobId::ROOT) || path.len() > 8 {
            return false;
        }

        let mut next = self.0;
        for (index, &job) in path.iter().enumerate() {
            if path[..index].contains(&job) {
                return false;
            }
            let Some(delta) = next.get_mut(job.0) else {
                return false;
            };
            let Some(sum) = delta.checked_add(amount) else {
                return false;
            };
            *delta = sum;
        }
        self.0 = next;
        true
    }
}

impl<const N: usize> Default for Batch<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl Batch<1> {
    pub const fn root(amount: Usage) -> Self {
        Self([amount])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Totals {
    pub reserved: Usage,
    pub committed: Usage,
}

impl Totals {
    const EMPTY: Self = Self {
        reserved: Usage::ZERO,
        committed: Usage::ZERO,
    };
}

/// Settle the reservation in the ledger that issued it.
#[must_use = "commit or cancel the reservation"]
pub struct Reserved<const N: usize>(Batch<N>);

#[must_use = "return the charge when its backing can be used again"]
pub struct Committed<const N: usize>(Batch<N>);

pub struct Ledger<const N: usize>([Totals; N]);

impl<const N: usize> Ledger<N> {
    pub const fn new() -> Self {
        Self([Totals::EMPTY; N])
    }

    pub fn totals(&self, job: JobId) -> Option<Totals> {
        self.0.get(job.0).copied()
    }

    /// Counts the reservation immediately. Only arithmetic overflow can fail.
    pub fn reserve(&mut self, batch: Batch<N>) -> Option<Reserved<N>> {
        let mut next = self.0;
        for (totals, amount) in next.iter_mut().zip(batch.0) {
            totals.reserved = totals.reserved.checked_add(amount)?;
            totals.committed.checked_add(totals.reserved)?;
        }
        self.0 = next;
        Some(Reserved(batch))
    }

    /// Moves a reservation into committed usage.
    ///
    /// # Panics
    ///
    /// If the ledger does not contain the reservation.
    pub fn commit(&mut self, Reserved(batch): Reserved<N>) -> Committed<N> {
        self.remove_reserved(&batch);
        for (totals, amount) in self.0.iter_mut().zip(batch.0) {
            totals.committed = totals
                .committed
                .checked_add(amount)
                .unwrap_or_else(|| panic!("a reserved charge must fit"));
        }
        Committed(batch)
    }

    /// Cancels a reservation whose backing was never acquired or was freed.
    ///
    /// # Panics
    ///
    /// If the ledger does not contain the reservation.
    pub fn cancel(&mut self, Reserved(batch): Reserved<N>) {
        self.remove_reserved(&batch);
    }

    /// Returns a committed charge after its backing can be used again.
    ///
    /// # Panics
    ///
    /// If the ledger does not contain the charge.
    pub fn give_back(&mut self, Committed(batch): Committed<N>) {
        for (totals, amount) in self.0.iter_mut().zip(batch.0) {
            totals.committed = totals
                .committed
                .checked_sub(amount)
                .unwrap_or_else(|| panic!("a returned charge must be committed"));
        }
    }

    fn remove_reserved(&mut self, batch: &Batch<N>) {
        for (totals, amount) in self.0.iter_mut().zip(batch.0) {
            totals.reserved = totals
                .reserved
                .checked_sub(amount)
                .unwrap_or_else(|| panic!("a settled charge must be reserved"));
        }
    }
}

impl<const N: usize> Default for Ledger<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
