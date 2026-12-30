//! Changes to an ext4 volume through its journal.
//!
//! Metadata goes home only while a mount would find its new image in the log.
//! `docs/adr/0058-ext4-writes-journal-and-durability.md` has the rules.

mod allocate;
mod changed;
mod device;
mod edit;
mod entries;
mod error;
mod free;
mod insert;
mod life;
mod log;
mod metadata;
mod names;
mod opening;
mod orphans;
mod scan;
mod shorten;
mod space;
mod superblock;
mod tree;
mod volume;
mod write;

pub use device::{BlockWrite, Persistence};
pub use error::{Cause, OpenError, UnmountError, WriteError};
pub use life::Unmounted;
pub use metadata::SetMetadata;
pub use names::{Create, Link, NewNode, Remove, Rename};
pub use opening::{OpenStep, Opening};
pub use orphans::Usage;
pub use scan::{Answer, Question, ScanId};
pub use volume::{Handle, Progress, SyncScope, VolumeStats, Waiting, WritableVolume};
pub use write::{ReadFrom, Reserve, SetSize, WriteAt, WriteStep};

#[cfg(test)]
mod tests;
