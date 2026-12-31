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
//!
//! Later modules for syscall dispatch, fixture files, and initial stack
//! planning plug in alongside these modules and share [`Errno`] and the
//! address and ledger types.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

pub mod errno;
pub mod lifecycle;
pub mod memory;

pub use errno::Errno;
