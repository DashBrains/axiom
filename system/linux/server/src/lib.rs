//! Native transport for the single-thread Linux service.

#![no_std]
#![deny(clippy::indexing_slicing, clippy::string_slice)]
#![expect(
    unsafe_code,
    reason = "the VM adapter changes mappings of a stopped guest"
)]

extern crate alloc;

mod control;
mod handoff;
mod native;
mod worker;

#[cfg(feature = "probe")]
pub mod probe_fixture;

pub use control::{GuestAccess, Handler, RunOptions, serve};
pub use handoff::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
pub use native::{NativeVm, TicketMemory};
