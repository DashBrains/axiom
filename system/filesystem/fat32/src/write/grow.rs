//! Staged growth of a pinned file. The directory entry and the old chain keep
//! their published size until the last step. Allocated clusters form a detached
//! chain, which a dirty volume's checker can count after an interruption.

use super::{
    AxiomError, ChainPosition, Contents, Disk, END_OF_CHAIN, FREE, Fat32, MAX_READ_SECTORS, Next,
    NodeKind, SECTOR_SIZE, to_usize,
};
use vfs::NodeId;

/// Most cached FAT entries visited in a validation step or an allocation step.
const FAT_VISITS: u32 = 1024;
static ZERO_CLUSTER: [u8; MAX_READ_SECTORS * SECTOR_SIZE] = [0; MAX_READ_SECTORS * SECTOR_SIZE];

/// A pinned file's growth, owned by the caller across successive disk turns.
#[must_use = "finish or cancel the staged growth under the disk turn"]
pub struct Growth {
    node: u64,
    version: u64,
    new_size: u32,
    active: bool,
    old_size: u64,
    old_first: u32,
    old_last: u32,
    old_left: u64,
    next_free: u32,
    searched: u32,
    first: u32,
    tail: u32,
    added: u64,
}

/// The result of admitting a resize under the disk turn.
#[must_use]
pub enum Resize {
    Unchanged,
    Shrunk,
    Growing(Growth),
}

/// The result of one step under the disk turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GrowthStep {
    More,
    /// Another description changed the file. Cancel this chain and begin again.
    Restart,
    Done,
}

impl<D: Disk> Fat32<D> {
    /// Shortens a file or prepares a growth. The caller keeps the node pinned
    /// until it completes or cancels the growth.
    ///
    /// # Errors
    ///
    /// The same errors as ordinary truncate, plus `NotFound` for an unpinned node.
    pub fn begin_resize(&self, node: NodeId, size: u64) -> Result<Resize, AxiomError> {
        self.mutate(|fs| {
            let node = node.to_raw();
            let entry = fs.entry(node)?;
            if entry.kind != NodeKind::File {
                return Err(AxiomError::IsDirectory);
            }
            let new_size = u32::try_from(size).map_err(|_| AxiomError::NoSpace)?;
            let old_size = u64::from(entry.size);
            if size <= old_size {
                fs.truncate_file(node, size)?;
                return Ok(if size == old_size {
                    Resize::Unchanged
                } else {
                    Resize::Shrunk
                });
            }

            let cluster_bytes = fs.geometry.cluster_bytes();
            let old_left = old_size.div_ceil(cluster_bytes);
            let capacity = u64::from(fs.geometry.clusters);
            if old_left > capacity {
                return Err(AxiomError::Corrupted);
            }
            if size.div_ceil(cluster_bytes) > capacity {
                return Err(AxiomError::NoSpace);
            }

            let version = fs.pin_version(node).ok_or(AxiomError::NotFound)?;
            let mut inner = fs.inner.borrow_mut();
            inner.sync_deferred |= !inner.dirty;
            inner.growths += 1;
            Ok(Resize::Growing(Growth {
                node,
                version,
                new_size,
                active: true,
                old_size,
                old_first: entry.first_cluster,
                old_last: entry.first_cluster,
                old_left,
                next_free: inner.hint,
                searched: 0,
                first: 0,
                tail: 0,
                added: 0,
            }))
        })
    }

    /// Validates, allocates and zeroes, or publishes. Each turn visits at most
    /// 1,024 FAT entries, zeroes at most one cluster, and does bounded metadata
    /// writes. The caller gives up the disk turn after `More`.
    ///
    /// # Errors
    ///
    /// `NoSpace` if the allocator cannot find another cluster. Other errors come
    /// from the device or the on-disk metadata. The caller cancels on error.
    pub fn grow_step(&self, goal: &mut Growth) -> Result<GrowthStep, AxiomError> {
        if !goal.active {
            return Err(AxiomError::InvalidArgument);
        }
        let result = self.mutate_chain(|fs| {
            if fs.pin_version(goal.node) != Some(goal.version) {
                return Ok(GrowthStep::Restart);
            }
            if goal.old_left != 0 {
                fs.walk_old_chain(goal)?;
                return Ok(GrowthStep::More);
            }

            let cluster_bytes = fs.geometry.cluster_bytes();
            let need = u64::from(goal.new_size).div_ceil(cluster_bytes);
            let have = goal.old_size.div_ceil(cluster_bytes);
            if goal.added < need - have {
                fs.stage_cluster(goal)?;
                return Ok(GrowthStep::More);
            }

            fs.publish_growth(goal)?;
            Ok(GrowthStep::Done)
        });
        if result == Ok(GrowthStep::Done) && self.end_growth(goal) {
            self.sync()?;
        }
        result
    }

    fn end_growth(&self, goal: &mut Growth) -> bool {
        goal.active = false;
        let mut inner = self.inner.borrow_mut();
        inner.growths -= 1;
        inner.growths == 0 && inner.sync_deferred
    }

    fn walk_old_chain(&self, goal: &mut Growth) -> Result<(), AxiomError> {
        for _ in 0..FAT_VISITS {
            if !self.geometry.is_cluster(goal.old_last) {
                return Err(AxiomError::Corrupted);
            }

            match self.fat_entry(goal.old_last)? {
                Next::End if goal.old_left == 1 => {
                    goal.old_left = 0;
                    return Ok(());
                }
                Next::Cluster(next) if goal.old_left > 1 => goal.old_last = next,
                Next::Cluster(_) | Next::End => return Err(AxiomError::Corrupted),
            }
            goal.old_left -= 1;
        }
        Ok(())
    }

    fn stage_cluster(&self, goal: &mut Growth) -> Result<(), AxiomError> {
        let count = self.geometry.clusters;
        for _ in 0..FAT_VISITS {
            if goal.searched == count {
                return Err(AxiomError::NoSpace);
            }
            let cluster = 2 + (goal.next_free.saturating_sub(2) % count);
            goal.next_free = cluster + 1;
            goal.searched += 1;
            if !self.is_free(cluster)? {
                continue;
            }

            self.begin()?;
            let size = to_usize(self.geometry.cluster_bytes())?;
            let zeros = ZERO_CLUSTER.get(..size).ok_or(AxiomError::Corrupted)?;
            self.write_sectors(self.geometry.cluster_sector(cluster), zeros)?;
            self.set_fat(cluster, END_OF_CHAIN)?;
            self.record_taken();
            self.inner.borrow_mut().hint = goal.next_free;

            if goal.tail == 0 {
                goal.first = cluster;
            } else {
                self.set_fat(goal.tail, cluster)?;
            }
            goal.tail = cluster;
            goal.added += 1;
            goal.searched = 0;
            return Ok(());
        }
        Ok(())
    }

    fn publish_growth(&self, goal: &Growth) -> Result<(), AxiomError> {
        self.begin()?;
        let cluster_bytes = self.geometry.cluster_bytes();
        let left = goal.old_size % cluster_bytes;
        if left != 0 {
            let stop = (left + u64::from(goal.new_size) - goal.old_size).min(cluster_bytes);
            self.zero_range(
                ChainPosition {
                    first: goal.old_last,
                    offset: left,
                },
                stop,
            )?;
        }

        let first_cluster = if goal.old_size == 0 {
            goal.first
        } else {
            if goal.first != 0 {
                self.set_fat(goal.old_last, goal.first)?;
            }
            goal.old_first
        };

        // If this write fails after linking the two chains, the volume is
        // degraded. The checker can diagnose the longer chain on that disk.
        let changed = self.update_entry(
            goal.node,
            Contents {
                first_cluster,
                size: goal.new_size,
            },
        );
        if changed.is_err() {
            self.degrade();
        }
        changed?;

        self.file_changed(goal.node);
        self.chains_changed();
        Ok(())
    }

    /// Cancels one cluster, or closes an empty cancellation. A disk that
    /// refuses writes remains unclean for the checker.
    ///
    /// # Errors
    ///
    /// The disk refused cleanup or its FAT no longer describes the staged chain.
    pub fn cancel_growth(&self, goal: &mut Growth) -> Result<GrowthStep, AxiomError> {
        if !goal.active {
            return Ok(GrowthStep::Done);
        }
        let result = self.mutate_chain(|fs| {
            if goal.first == 0 {
                return Ok(GrowthStep::Done);
            }
            let next = fs.fat_entry(goal.first)?;
            fs.set_fat(goal.first, FREE)?;
            fs.record_freed();
            goal.first = match next {
                Next::Cluster(next) => next,
                Next::End => 0,
            };
            Ok(GrowthStep::More)
        });
        if result != Ok(GrowthStep::More) {
            let sync = self.end_growth(goal);
            if goal.first != 0 {
                self.degrade();
            }
            if sync && result == Ok(GrowthStep::Done) {
                self.sync()?;
            }
        }
        result
    }
}
