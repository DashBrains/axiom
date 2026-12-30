//! Read-only inspection of an ext4 filesystem on a byte-addressed device.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

pub mod checksum;
mod error;
mod features;
mod geometry;
mod superblock;
mod volume;

pub use error::{Corruption, DeviceError, MountError, SuperblockField, Unsupported};
pub use features::{FeatureWord, FeatureWords};
pub use volume::{BlockRead, Health, Volume, VolumeInfo};
