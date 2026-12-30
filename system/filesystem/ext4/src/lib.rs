//! Read-only access to ext4 on a byte-addressed volume.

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
// Only the private writer uses the journal.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "private, and exercised by unit tests")
)]
mod journal;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "private, and exercised by unit tests")
)]
mod mistake;
mod superblock;
mod volume;
// Private until it has every operation, so its tests are unit tests.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "private, and exercised by unit tests")
)]
mod writer;

pub use attribute::{AttributeAt, AttributeName, AttributePosition, AttributeStep};
pub use directory::{DirEntry, DirPosition, DirStep, Lookup, LookupQuery};
pub use error::{Corruption, DeviceError, Error, MountError, SuperblockField, Unsupported};
pub use extent::ReadAt;
pub use features::{FeatureWord, FeatureWords};
pub use inode::{
    AccessList, DeviceNumber, Inode, InodeId, InodeMetadata, InodeNumber, Kind, Timestamp,
};
pub use volume::{BlockRead, Health, Volume, VolumeInfo};
