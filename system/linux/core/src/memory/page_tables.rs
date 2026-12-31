//! Monotone four-level x86-64 private page-table frame accounting.
//!
//! Axiom charges every private page-table frame (root L4 plus allocated L3,
//! L2, and L1 descendants) against an address space's table limit and keeps
//! empty tables until process teardown.

use alloc::vec::Vec;

use super::types::PageSpan;
use crate::Errno;

/// One 2 MiB chunk covered by a single L1 page table (512 four-KiB pages).
const L1_CHUNK_BYTES: u64 = 1 << 21;
const L1_CHUNK_MASK: u64 = L1_CHUNK_BYTES - 1;

/// Encodes an L3, L2, or L1 page-table key for a 48-bit lower-half address.
///
/// The top two bits carry the table level (1..=3) and the lower 26 bits carry
/// `(l4, l3, l2)` indices, which never collide across `[0, 2^47)`.
fn table_keys(chunk_start: u64) -> (u32, u32, u32) {
    let l4 = u32::try_from((chunk_start >> 39) & 0xff).unwrap_or(0);
    let l3 = u32::try_from((chunk_start >> 30) & 0x1ff).unwrap_or(0);
    let l2 = u32::try_from((chunk_start >> 21) & 0x1ff).unwrap_or(0);

    let k3 = (3_u32 << 30) | l4;
    let k2 = (2_u32 << 30) | (l4 << 9) | l3;
    let k1 = (1_u32 << 30) | (l4 << 18) | (l3 << 9) | l2;
    (k3, k2, k1)
}

/// Tracks allocated private page-table frames (monotone until teardown).
#[derive(Clone, Debug)]
pub(crate) struct PageTableBudget {
    max_tables: usize,
    /// Sorted unique keys of allocated L3, L2, and L1 tables. Root L4 is
    /// always present and adds 1 to [`Self::used`].
    allocated: Vec<u32>,
}

impl PageTableBudget {
    pub(crate) fn new(max_tables: usize) -> Self {
        Self {
            max_tables,
            allocated: Vec::new(),
        }
    }

    /// Total private page-table frames allocated, including the root table.
    pub(crate) fn used(&self) -> usize {
        1 + self.allocated.len()
    }

    /// Counts how many new private tables mapping `span` would allocate.
    pub(crate) fn missing_for(&self, span: PageSpan) -> usize {
        let mut needed: usize = 0;
        let mut last_k3: Option<u32> = None;
        let mut last_k2: Option<u32> = None;

        let mut chunk = span.start().raw() & !L1_CHUNK_MASK;
        let end = span.end().raw();

        while chunk < end {
            let (k3, k2, k1) = table_keys(chunk);

            if last_k3 != Some(k3) {
                last_k3 = Some(k3);
                if self.allocated.binary_search(&k3).is_err() {
                    needed = needed.saturating_add(1);
                }
            }

            if last_k2 != Some(k2) {
                last_k2 = Some(k2);
                if self.allocated.binary_search(&k2).is_err() {
                    needed = needed.saturating_add(1);
                }
            }

            if self.allocated.binary_search(&k1).is_err() {
                needed = needed.saturating_add(1);
            }

            let Some(next) = chunk.checked_add(L1_CHUNK_BYTES) else {
                break;
            };
            chunk = next;
        }

        needed
    }

    /// Whether mapping `span` fits within `max_tables`.
    pub(crate) fn fits(&self, span: PageSpan) -> bool {
        let needed = self.missing_for(span);
        self.used()
            .checked_add(needed)
            .is_some_and(|total| total <= self.max_tables)
    }

    /// Reserves heap space for the tables needed by `span` before executing a
    /// native mapping operation.
    ///
    /// # Errors
    ///
    /// Returns [`Errno::Enomem`] if the heap cannot grow the tracking vector.
    pub(crate) fn reserve_for(&mut self, span: PageSpan) -> Result<(), Errno> {
        let needed = self.missing_for(span);
        self.allocated
            .try_reserve(needed)
            .map_err(|_| Errno::Enomem)
    }

    /// Records the private tables needed by a committed mapping of `span`
    /// using capacity previously reserved by [`Self::reserve_for`].
    pub(crate) fn record_reserved(&mut self, span: PageSpan) {
        let mut chunk = span.start().raw() & !L1_CHUNK_MASK;
        let end = span.end().raw();

        while chunk < end {
            let (k3, k2, k1) = table_keys(chunk);
            self.insert_unique(k3);
            self.insert_unique(k2);
            self.insert_unique(k1);

            let Some(next) = chunk.checked_add(L1_CHUNK_BYTES) else {
                break;
            };
            chunk = next;
        }
    }

    fn insert_unique(&mut self, key: u32) {
        if let Err(pos) = self.allocated.binary_search(&key) {
            self.allocated.insert(pos, key);
        }
    }
}
