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
mod stops;
mod worker;

pub use control::{GuestAccess, Handler, RunOptions, serve, serve_controlled};
pub use handoff::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
pub use native::{NativeVm, TicketMemory};
pub use stops::{StopClient, StopControl, StopNotice, StopReply, stop_control};
