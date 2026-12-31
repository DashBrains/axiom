//! Load an Axiom ELF image into a new process before its first thread runs.
//! The creator supplies the image, the handles, and the arguments.

#![no_std]
#![deny(clippy::indexing_slicing, clippy::string_slice)]
#![cfg_attr(
    all(target_arch = "x86_64", target_os = "none"),
    expect(
        unsafe_code,
        reason = "initialize private mappings and enter a stopped child"
    )
)]

use abi::AxiomError;
use abi::process::MAX_PROGRAM_BYTES;
use abi::start::StartError;
use abi::version::{self, Version};
use elf_check::{ElfError, LoadPlan};

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
mod builder;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub use builder::{Builder, Grant, Options, materialize_linux};

/// Why an image could not be prepared or started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Image(ElfError),
    /// ABI 1.0 needs the archived program start through `spawn`.
    LegacyImage,
    Record(StartError),
    Kernel(AxiomError),
}

impl From<AxiomError> for Error {
    fn from(error: AxiomError) -> Self {
        Self::Kernel(error)
    }
}

impl From<ElfError> for Error {
    fn from(error: ElfError) -> Self {
        Self::Image(error)
    }
}

impl From<StartError> for Error {
    fn from(error: StartError) -> Self {
        Self::Record(error)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Image(error) => error.fmt(f),
            Self::LegacyImage => f.write_str("ABI 1.0 requires spawn"),
            Self::Record(error) => error.fmt(f),
            Self::Kernel(error) => error.fmt(f),
        }
    }
}

impl core::error::Error for Error {}

/// An image accepted under the kernel's loading policy and ready to map.
pub struct Image<'a> {
    #[cfg_attr(
        not(any(test, all(target_arch = "x86_64", target_os = "none"))),
        expect(dead_code, reason = "mapping runs on Axiom")
    )]
    bytes: &'a [u8],
    plan: LoadPlan,
    version: Version,
}

impl<'a> Image<'a> {
    /// Checks the whole image before creating a process or mapping memory.
    ///
    /// # Errors
    ///
    /// [`Error::Image`] for a file larger than `spawn` reads or any ELF
    /// validation error. [`Error::LegacyImage`] for an accepted 1.0 image.
    pub fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() as u64 > MAX_PROGRAM_BYTES {
            return Err(ElfError::TooLarge.into());
        }
        let plan = elf_check::validate(bytes, &elf_check::program_policy())?;
        let version = plan.abi_note.unwrap_or(version::LEGACY);
        if version == version::LEGACY {
            return Err(Error::LegacyImage);
        }

        Ok(Self {
            bytes,
            plan,
            version,
        })
    }

    /// The validated entry point and segments.
    pub const fn load_plan(&self) -> &LoadPlan {
        &self.plan
    }

    /// The ABI version recorded by the image.
    pub const fn version(&self) -> Version {
        self.version
    }
}

#[cfg(any(test, all(target_arch = "x86_64", target_os = "none")))]
mod layout;

#[cfg(any(test, all(target_arch = "x86_64", target_os = "none")))]
mod segments;

#[cfg(test)]
mod tests;
