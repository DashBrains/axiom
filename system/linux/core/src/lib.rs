//! Host-tested `no_std` models for the Axiom Linux compatibility service.
//!
//! This crate owns pure policy, validation, and state transitions without
//! holding native handles or issuing syscalls directly:
//!
//! - [`errno`]: Linux x86-64 error numbers returned to guests.
//! - [`lifecycle`]: Single-thread guest lifecycle, stop-hold arbitration,
//!   staged exit confirmation, and terminal settlement.
//! - [`memory`]: Guest virtual-memory ledger, permission policy, retained
//!   backing and page-table accounting, and synchronous native effect execution.
//! - [`guest_memory`]: Narrow guest copy boundary and page-aware transfer
//!   helpers.
//! - [`records`]: Explicit x86-64 Linux wire records (`stat`, `linux_dirent64`,
//!   `iovec`) and syscall ABI constants.
//! - [`files`]: `FileProvider` boundary, read-only in-memory fixture tree,
//!   byte path resolution, open file descriptions, descriptor table, and output
//!   sinks.
//! - [`calls`]: Linux x86-64 syscall decoding and synchronous dispatch.
//! - [`start`]: Initial stack and auxiliary vector planning for a checked ELF image.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

pub mod calls;
pub mod errno;
pub mod files;
pub mod guest_memory;
pub mod lifecycle;
pub mod memory;
pub mod records;
pub mod start;

pub use errno::Errno;
