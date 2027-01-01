//! What several CPUs share beside the locks (ADR 0062).
//!
//! - **CPUs:** [`CpuIndex`] names one, and [`PerCpu`] has one value for each.
//! - **Claims:** [`Claims`] says which CPU stands on the stack of which thread, and
//!   chooses the next thread of a CPU. The kernel keeps it under the scheduler lock.
//! - **Idle CPUs:** [`IdleMask`] has the steps of a CPU that finds nothing to do and
//!   those of whoever makes a thread ready. No wake is lost between them.
//! - **Access:** [`Confirmations`] has the two roots of each CPU and the numbers with
//!   which a CPU confirms that it has dropped its old translations.
//!
//! The last two use atomics and take no lock, so an interrupt handler can use them.
//! The tests run these protocols in every order of their steps, and each wrong form
//! of a protocol that the record names has to fail there.
//!
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod access;
mod claims;
mod cpus;
mod entry;
mod idle;

pub use access::{Confirmations, Request, RootOn};
pub use claims::{Claims, Next, NotClaimed, Old, ThreadPlace, Turn};
pub use cpus::{CpuIndex, MAX_CPUS, PerCpu};
pub use entry::EntryConfirmation;
pub use idle::{IdleMask, Left, Steps};

#[cfg(test)]
mod tests;
