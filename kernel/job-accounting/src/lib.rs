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

    pub const fn pinned(bytes: usize) -> Self {
        Self {
            memory: 0,
            pinned: bytes,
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

/// The byte totals of a job.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Totals {
    pub reserved: Usage,
    pub committed: Usage,
}

impl Totals {
    pub const EMPTY: Self = Self {
        reserved: Usage::ZERO,
        committed: Usage::ZERO,
    };

    fn with_reservation(self, amount: Usage) -> Option<Self> {
        let reserved = self.reserved.checked_add(amount)?;
        self.committed.checked_add(reserved)?;
        Some(Self {
            reserved,
            committed: self.committed,
        })
    }
}

/// The caller owns the jobs. Parent links and identities stay valid until all
/// reservations and committed charges that reach a job have been returned.
pub trait JobStore {
    type Id: Copy + Eq;

    /// Returns the parent of an existing job, or an inner `None` at the root.
    fn parent(&self, job: Self::Id) -> Option<Option<Self::Id>>;

    /// The ledger fields of an existing job.
    fn totals(&mut self, job: Self::Id) -> Option<&mut Totals>;
}

const MAX_LEVELS: usize = 8;

/// One owner's requested charge within a batch.
#[derive(Clone, Copy, Debug)]
pub struct Request<I> {
    payer: I,
    usage: Usage,
}

impl<I> Request<I> {
    pub const fn new(payer: I, usage: Usage) -> Self {
        Self { payer, usage }
    }
}

/// The requests of one operation, in owner order. Settle them in the issuing store.
#[must_use = "commit or cancel the reservation"]
#[derive(Debug)]
pub struct Reserved<I, const N: usize>([Request<I>; N]);

/// An individual owner's charge, independent of the job count and batch size.
#[must_use = "return the charge when its backing can be used again"]
#[derive(Debug)]
pub struct Committed<I>(Request<I>);

#[cfg(debug_assertions)]
impl<I, const N: usize> Drop for Reserved<I, N> {
    fn drop(&mut self) {
        assert!(
            self.0.iter().all(|request| request.usage == Usage::ZERO),
            "dropped a reservation with outstanding usage"
        );
    }
}

#[cfg(debug_assertions)]
impl<I> Drop for Committed<I> {
    fn drop(&mut self) {
        assert!(
            self.0.usage == Usage::ZERO,
            "dropped a committed charge with outstanding usage"
        );
    }
}

/// Reserves every request in one transaction. Scratch space depends only on
/// the number of owners and the maximum path depth. A shared ancestor receives
/// one update with the sum of the requests that reach it.
///
/// Returns `None` on overflow, a missing job or a path longer than eight
/// levels. On failure, the store stays unchanged.
///
/// # Panics
///
/// If the store removes a job between preflight and applying the updates.
pub fn reserve<S: JobStore, const N: usize>(
    store: &mut S,
    requests: [Request<S::Id>; N],
) -> Option<Reserved<S::Id, N>> {
    let mut updates = [[None::<(S::Id, Totals)>; MAX_LEVELS]; N];
    for request in requests {
        let mut current = Some(request.payer);
        let mut depth = 0;
        while let Some(id) = current {
            if depth == MAX_LEVELS {
                return None;
            }
            let parent = store.parent(id)?;
            'slot: {
                for row in &mut updates {
                    for slot in row {
                        match *slot {
                            Some((job, totals)) if job == id => {
                                *slot = Some((id, totals.with_reservation(request.usage)?));
                                break 'slot;
                            }
                            None => {
                                let totals = *store.totals(id)?;
                                *slot = Some((id, totals.with_reservation(request.usage)?));
                                break 'slot;
                            }
                            Some(_) => {}
                        }
                    }
                }
                return None;
            }
            current = parent;
            depth += 1;
        }
    }

    for row in &updates {
        for slot in row {
            if let Some((id, totals)) = *slot {
                *store
                    .totals(id)
                    .unwrap_or_else(|| panic!("a preflighted job disappeared")) = totals;
            }
        }
    }
    Some(Reserved(requests))
}

impl<I: Copy + Eq, const N: usize> Reserved<I, N> {
    /// Moves the requests into committed usage and gives each owner its charge.
    ///
    /// # Panics
    ///
    /// If the issuing store no longer contains the reservation.
    pub fn commit(self, store: &mut impl JobStore<Id = I>) -> [Committed<I>; N] {
        self.into_requests().map(|request| {
            request.update(store, |totals, usage| {
                let reserved = totals.reserved.checked_sub(usage)?;
                let committed = totals.committed.checked_add(usage)?;
                Some(Totals {
                    reserved,
                    committed,
                })
            });
            Committed(request)
        })
    }

    /// Cancels the reservation after the backing was freed or acquisition failed.
    ///
    /// # Panics
    ///
    /// If the issuing store no longer contains the reservation.
    pub fn cancel(self, store: &mut impl JobStore<Id = I>) {
        for request in self.into_requests() {
            request.update(store, |mut totals, usage| {
                totals.reserved = totals.reserved.checked_sub(usage)?;
                Some(totals)
            });
        }
    }

    /// Consumes a fully refunded reservation.
    ///
    /// # Panics
    ///
    /// If the reservation still contains usage.
    pub fn finish(self) {
        assert!(
            self.into_requests()
                .iter()
                .all(|request| request.usage == Usage::ZERO),
            "finishing a reservation requires all its usage to be returned"
        );
    }

    /// Leaves its remaining usage in the store when backing cannot be reclaimed.
    pub fn abandon(self) {
        #[cfg(debug_assertions)]
        core::mem::forget(self);
    }

    fn into_requests(self) -> [Request<I>; N] {
        let requests = self.0;
        #[cfg(debug_assertions)]
        core::mem::forget(self);
        requests
    }
}

impl<I: Copy + Eq> Reserved<I, 1> {
    /// Owner of this reservation.
    pub fn payer(&self) -> I {
        let [request] = &self.0;
        request.payer
    }

    /// Usage still held by this reservation.
    pub fn usage(&self) -> Usage {
        let [request] = &self.0;
        request.usage
    }

    /// Cancels the part of a reservation whose backing has been released.
    ///
    /// # Panics
    ///
    /// If the amount exceeds the reservation or the store no longer contains it.
    pub fn cancel_part(&mut self, usage: Usage, store: &mut impl JobStore<Id = I>) {
        let [request] = &mut self.0;
        Reserved([request.split(usage)]).cancel(store);
    }

    /// Moves part of a reservation into committed usage.
    ///
    /// # Panics
    ///
    /// If the amount exceeds the reservation or the store no longer contains it.
    pub fn commit_part(&mut self, usage: Usage, store: &mut impl JobStore<Id = I>) -> Committed<I> {
        let [request] = &mut self.0;
        let [committed] = Reserved([request.split(usage)]).commit(store);
        committed
    }
}

impl<I: Copy + Eq> Committed<I> {
    /// Combines charges for the same owner without another ledger update.
    ///
    /// # Panics
    ///
    /// If the charges name different payers or their sum overflows.
    pub fn merge(&mut self, other: Self) {
        let other = other.into_request();
        assert!(self.0.payer == other.payer, "charge owners must match");
        self.0.usage = self
            .0
            .usage
            .checked_add(other.usage)
            .unwrap_or_else(|| panic!("committed charges fit in the ledger"));
    }

    /// Returns only the backing that has become reusable.
    ///
    /// # Panics
    ///
    /// If the amount exceeds the charge or the store no longer contains it.
    pub fn give_back_part(&mut self, usage: Usage, store: &mut impl JobStore<Id = I>) {
        Self(self.0.split(usage)).give_back(store);
    }

    /// Returns this owner's charge after its backing is reusable.
    ///
    /// # Panics
    ///
    /// If the issuing store no longer contains the charge.
    pub fn give_back(self, store: &mut impl JobStore<Id = I>) {
        self.into_request().update(store, |mut totals, usage| {
            totals.committed = totals.committed.checked_sub(usage)?;
            Some(totals)
        });
    }

    /// Owner of this charge.
    pub fn payer(&self) -> I {
        self.0.payer
    }

    /// Usage still held by this charge.
    pub fn usage(&self) -> Usage {
        self.0.usage
    }

    /// Consumes a fully refunded charge.
    ///
    /// # Panics
    ///
    /// If the charge still contains usage.
    pub fn finish(self) {
        assert_eq!(
            self.into_request().usage,
            Usage::ZERO,
            "finishing a charge requires all its usage to be returned"
        );
    }

    /// Leaves its remaining usage in the store when backing cannot be reclaimed.
    pub fn abandon(self) {
        #[cfg(debug_assertions)]
        core::mem::forget(self);
    }

    fn into_request(self) -> Request<I> {
        let request = self.0;
        #[cfg(debug_assertions)]
        core::mem::forget(self);
        request
    }
}

impl<I: Copy + Eq> Request<I> {
    /// Reserves one owner's charge. A root payer needs no ancestor workspace.
    ///
    /// Returns `None` on overflow, a missing job or a path beyond eight levels.
    pub fn reserve<S: JobStore<Id = I>>(self, store: &mut S) -> Option<Reserved<I, 1>> {
        if store.parent(self.payer)?.is_some() {
            return reserve(store, [self]);
        }

        let totals = store.totals(self.payer)?;
        *totals = totals.with_reservation(self.usage)?;
        Some(Reserved([self]))
    }

    fn split(&mut self, usage: Usage) -> Self {
        self.usage = self
            .usage
            .checked_sub(usage)
            .unwrap_or_else(|| panic!("the refund must fit in its charge"));
        Self::new(self.payer, usage)
    }

    fn update<S: JobStore<Id = I>>(
        self,
        store: &mut S,
        update: impl Fn(Totals, Usage) -> Option<Totals>,
    ) {
        let settled = walk(store, self.payer, |store, id| {
            let totals = store.totals(id)?;
            *totals = update(*totals, self.usage)?;
            Some(())
        });
        assert!(
            settled.is_some(),
            "the issuing store must contain the charge"
        );
    }
}

fn walk<S: JobStore>(
    store: &mut S,
    mut id: S::Id,
    mut visit: impl FnMut(&mut S, S::Id) -> Option<()>,
) -> Option<()> {
    for _ in 0..MAX_LEVELS {
        let parent = store.parent(id)?;
        visit(store, id)?;
        let Some(parent) = parent else {
            return Some(());
        };
        id = parent;
    }
    None
}

#[cfg(test)]
mod tests;
