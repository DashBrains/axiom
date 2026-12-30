//! The states of stopped threads, the order in which they stand at a fault
//! port, their way outward, and the count of tickets (ADR 0050).
//!
//! The library holds the rules. The kernel holds the records and finds them by
//! their number through [`Records`]. It calls an operation under its lock and
//! does what the result says in the same hold.
//!
//! - **States:** a thread is created, runs, stands at a port, or has ended. One
//!   that stands waits for a handler, or a handler has its report and a ticket.
//! - **Order:** a port hands out reports in the order in which the threads came
//!   to it. A thread that moves joins its next port at the end.
//! - **Outward:** a thread that leaves a port goes on from the level at which it
//!   stood, and never starts again. If no open port is left, its process ends.
//! - **Lists** have only live threads, and processes that have not ended. The
//!   operation that ends one takes it off, so no link names a record that has
//!   left.
//!
//! What an operation costs, in records that it looks at:
//!
//! | Operation | Cost |
//! | --- | --- |
//! | [`start`], [`resume`], [`end_thread`], [`request`], [`look`], [`Tickets::receive`], [`reaper_step`] without an end, [`create_foreign`], [`PortRecord::close`] | A constant number |
//! | [`stop`], [`move_outward`] | The levels of the thread, and those of an end if no port is left |
//! | [`next_standing`], [`end_process`], [`reaper_step`] with an end | The threads of one process that stand at a port |
//!
//! No `unsafe`, and no operation allocates.
//!
//! **A call that cannot happen panics.** The record's table of states says which
//! these are: a thread that waits cannot fault, for example. Such a call means
//! that the kernel has broken its own rule. No request of a program can cause one,
//! because a program's ticket goes through [`look`] first. The same holds for a
//! number without a record.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod lists;
mod operations;
mod records;
mod tickets;

#[cfg(test)]
mod tests;

pub use operations::{
    At, EndReason, Look, Request, Start, Step, Stopped, Way, create_foreign, end_process,
    end_thread, look, move_outward, next_standing, reaper_step, request, resume, start, stop,
};
pub use records::{
    Level, Mode, PortId, PortRecord, ProcessId, ProcessRecord, Records, ThreadId, ThreadRecord,
};
pub use tickets::{Delivery, Tickets};
