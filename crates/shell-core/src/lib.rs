//! Hardware-independent shell logic for Axiom: the console contract, a
//! bounded line editor, a static command dispatcher, and the interactive
//! session loop that ties them together.
//!
//! Everything here is `no_std` and allocation-free, so the kernel can run it
//! directly, and it is unit-tested on the host with `cargo test`.

#![cfg_attr(not(test), no_std)]

mod command;
mod editor;
mod session;

pub use command::{
    Command, Dispatch, Fallback, Invocation, clear, dispatch, dispatch_or, echo, help, split,
};
pub use editor::{Input, LineEditor};
pub use session::{Console, Shell};
