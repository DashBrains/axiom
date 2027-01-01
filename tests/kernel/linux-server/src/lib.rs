//! Shared inputs for the native Linux test programs.

#![no_std]
#![deny(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::vec::Vec;
use core::ops::Range;
use elf_check::{LinuxImage, LinuxPlacement};
use linux_recipe::RecipeError;
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::{OwnedHandle, open, read, stat};

mod fixture;
mod frames;
mod layout;

pub use fixture::Fixture;
pub use frames::{Capture, Terminal};
pub use layout::{ledger, test_span, tree};
pub use linux_recipe::FixtureRecipe;

const IMAGE_WINDOW: Range<u64> = 0x1_0000..(1 << 30);
const MAX_FILE: u64 = 2 * 1024 * 1024;
pub const FAULT_PROBE_ENTRY: u64 = 0x3000_0000;

pub const REPEATS: usize = 21;
pub const STACK: Range<u64> = 0x3fec_0000..0x3ff0_0000;

/// The shared fixture recipe compiled into both test programs.
///
/// # Errors
///
/// Returns the recipe parser's error if the fixture is malformed.
pub fn recipe() -> Result<FixtureRecipe, RecipeError> {
    FixtureRecipe::parse(include_bytes!("../../../compatibility/linux/probe.recipe"))
}

/// Reads the source-built executable from the test disk.
///
/// # Errors
///
/// Returns a native read or allocation error, or `InvalidImage` if the file
/// is empty, exceeds the fixture limit, or changes size while being read.
pub fn read_program(root: &OwnedHandle) -> Result<Vec<u8>, AxiomError> {
    read_from(root, "disk/write-exit", MAX_FILE)
}

/// Reads the source-built FS base fixture.
///
/// # Errors
///
/// The same native read and file-bound errors as [`read_program`].
pub fn read_register_probe(root: &OwnedHandle) -> Result<Vec<u8>, AxiomError> {
    read_from(root, "disk/fs-base", MAX_FILE)
}

/// Reads the stop-order and forwarding-count fixture.
///
/// # Errors
///
/// Returns the native read error or `InvalidImage` for a bad file size.
pub fn read_stop_probe(root: &OwnedHandle) -> Result<Vec<u8>, AxiomError> {
    read_from(root, "disk/stop", MAX_FILE)
}

/// Reads the same performance ELF that boots on the Linux reference guest.
///
/// # Errors
///
/// Returns a native read error or `InvalidImage` for a bad file size.
pub fn read_performance_probe(root: &OwnedHandle) -> Result<Vec<u8>, AxiomError> {
    read_from(root, "disk/performance", MAX_FILE)
}

fn read_from(root: &OwnedHandle, path: &str, limit: u64) -> Result<Vec<u8>, AxiomError> {
    let file = OwnedHandle::adopt(open(
        root.as_handle()?,
        path,
        u64::from(Rights::READ.bits()),
    )?);
    let handle = file.as_handle()?;
    let size = stat(handle)?.size;
    if size == 0 || size > limit {
        return Err(AxiomError::InvalidImage);
    }
    let size = usize::try_from(size).map_err(|_| AxiomError::InvalidImage)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| AxiomError::OutOfMemory)?;
    bytes.resize(size, 0);

    let mut remaining = bytes.as_mut_slice();
    while !remaining.is_empty() {
        let len = read(handle, remaining)?;
        if len == 0 {
            return Err(AxiomError::InvalidImage);
        }
        remaining = remaining.get_mut(len..).ok_or(AxiomError::InvalidImage)?;
    }
    if read(handle, &mut [0])? != 0 {
        return Err(AxiomError::InvalidImage);
    }
    Ok(bytes)
}

/// Checks the executable with the placement shared by both fixture programs.
///
/// # Errors
///
/// Returns `InvalidImage` for an ELF outside the static probe profile.
pub fn check_image(bytes: &[u8]) -> Result<LinuxImage<'_>, AxiomError> {
    check_image_at(bytes, 0)
}

/// Checks the fixture ELF with the requested load bias.
///
/// # Errors
///
/// Returns `InvalidImage` for an unsupported image or placement.
pub fn check_image_at(bytes: &[u8], bias: u64) -> Result<LinuxImage<'_>, AxiomError> {
    LinuxImage::new(
        bytes,
        LinuxPlacement {
            bias,
            window: IMAGE_WINDOW,
            max_pages: 512,
        },
    )
    .map_err(|_| AxiomError::InvalidImage)
}
