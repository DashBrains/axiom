//! Changes to an ext4 volume through its journal.
//!
//! Metadata goes home only while a mount would find its new image in the log.
//! `docs/adr/0058-ext4-writes-journal-and-durability.md` has the rules.

mod changed;
mod device;
mod error;
mod life;
mod log;
mod metadata;
mod opening;
mod superblock;
mod volume;

use error::{Cause, OpenError, UnmountError, WriteError};
use metadata::SetMetadata;
use volume::{Handle, WritableVolume};

#[cfg(test)]
mod tests;
