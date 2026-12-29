//! Format validation and firmware-independent control flow for the boot loader.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod elf;
mod exit;

pub use elf::{ElfError, Image, MAX_FILE_BYTES, PAGE_SIZE, Permissions};
pub use exit::{ExitAttempt, ExitError, exit_boot_services};
