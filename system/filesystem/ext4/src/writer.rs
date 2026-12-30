//! Changes to an ext4 volume through its journal.
//!
//! Metadata goes home only while a mount would find its new image in the log.
//! `docs/adr/0058-ext4-writes-journal-and-durability.md` has the rules.

mod allocate;
mod changed;
mod device;
mod edit;
mod error;
mod free;
mod insert;
mod life;
mod log;
mod metadata;
mod opening;
mod orphans;
mod shorten;
mod space;
mod superblock;
mod tree;
mod volume;
mod write;

use error::{Cause, OpenError, UnmountError, WriteError};
use metadata::SetMetadata;
use volume::{Handle, Progress, WritableVolume};

#[cfg(test)]
mod tests;
