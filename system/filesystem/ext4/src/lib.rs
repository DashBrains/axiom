//! Access to ext4 on a byte-addressed volume.
//!
//! [`Volume`] only reads, and needs a clean volume that nobody changes.
//! [`WritableVolume`] also changes the volume through its journal. A mount for
//! writing starts with [`Opening`], and recovers what an earlier one of Axiom left
//! behind. Both do a bounded amount of work in each call, and a longer task
//! returns to the caller between its steps.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

mod attribute;
mod cache;
pub mod checksum;
mod descriptor;
mod directory;
mod disk_bytes;
mod error;
mod extent;
mod features;
mod geometry;
mod inode;
mod journal;
mod mistake;
mod superblock;
mod volume;
mod writer;

pub use attribute::{AttributeAt, AttributeName, AttributePosition, AttributeStep};
pub use directory::{DirEntry, DirPosition, DirStep, Lookup, LookupQuery};
pub use error::{Corruption, DeviceError, Error, MountError, SuperblockField, Unsupported};
pub use extent::ReadAt;
pub use features::{FeatureWord, FeatureWords};
pub use inode::{
    AccessList, DeviceNumber, Inode, InodeId, InodeMetadata, InodeNumber, Kind, Timestamp,
};
pub use journal::Refusal;
pub use volume::{BlockRead, Health, Volume, VolumeInfo};
pub use writer::{
    Answer, BlockWrite, Cause, Create, Handle, Link, NewNode, OpenError, OpenStep, Opening,
    Persistence, Progress, Question, ReadFrom, Remove, Rename, Reserve, ScanId, SetMetadata,
    SetSize, SyncScope, UnmountError, Unmounted, Usage, VolumeStats, Waiting, WritableVolume,
    WriteAt, WriteError, WriteStep,
};
