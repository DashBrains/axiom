//! The private protocol of `disk-driver` and its one client. No other program speaks it.
//!
//! The client connects as to any service, with a hello for this [`VERSION`]. Then it
//! sends a [`Request`] and waits for its [`Reply`], one at a time. The data is
//! in memory that both have mapped ([`SharedMemory`]). The driver makes that memory and
//! hands it over with the reply to the first request, so it never has to trust an object of
//! its client.
//!
//! The requests are messages, which the kernel copies. So a client cannot change one after
//! the driver has checked it. It can change the shared memory at any time. A request queued
//! before the client closes can still run.
//!
//! The kernel reserves identifiers 0x8000 through 0xffff for `channel_call`. A client must
//! leave that range to the kernel. If it sends a raw message using a reserved identifier,
//! the earlier reply can reach a later call on its own connection.

#![cfg_attr(not(test), no_std)]
#![expect(
    unsafe_code,
    reason = "atomic access to memory shared by the driver and client"
)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use wire::Version;
pub use wire::{ClientRoom, Hello, HelloReply};

mod memory;
mod message;

pub use memory::{SHARED_BYTES, SharedMemory};
pub use message::{
    DecodeError, Disk, FLAG_FLUSH, FLAG_READ_ONLY, Incoming, MAX_SECTORS, MESSAGE_BYTES, Range,
    Reply, Request, SECTOR_BYTES, Status,
};

/// What the hello offers. No published protocol has the number.
pub const VERSION: Version = Version {
    protocol: u16::MAX,
    major: 1,
    minor: 0,
};

/// Why the driver ended, as its exit status. Whoever started it can read that, and decides
/// whether to start another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Exit {
    /// The client has closed its end of the channel, or nobody has connected and nobody can.
    Served = 0,
    /// It was started without a device, a channel, or a time limit.
    BadStart = 10,
    /// The kernel refused a call that the setup needs.
    Refused = 11,
    /// The device is no VirtIO disk, or its registers are not where one has them.
    NotADisk = 12,
    /// The disk did not come up.
    Setup = 13,
    /// The disk did not complete a request within the time limit.
    TimedOut = 14,
    /// The disk completed a request in a way that no disk may.
    Malformed = 15,
    /// The device was taken away.
    DeviceGone = 16,
    /// The client does not read its replies.
    ClientStuck = 17,
}

impl Exit {
    pub const fn code(self) -> u64 {
        self as u64
    }
}

#[cfg(test)]
mod tests;
