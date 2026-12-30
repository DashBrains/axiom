//! `family-1.0`: a program that starts itself as its child. It was built once from
//! the sources of the tag `v0.7.0`, as `README.md` says. This file is its source and
//! is not built any more.
//!
//! The grants are the program file and one end of a channel. The argument says what
//! to do.
//!
//! - `close`: starts a child and closes it, twice in a row. The second start needs
//!   the thread slot of the first child if there is room for one child only.
//! - `leave`: starts a child and exits while it runs.
//! - `child`: waits at the channel until the kernel ends it.

#![no_std]
#![no_main]

use user_runtime::Start;
use user_runtime::abi::process::Grant;
use user_runtime::abi::{AxiomError, Handle, Rights};

user_runtime::main!(run);

/// Exit status on success.
const EXIT_OK: u64 = 42;
/// Exit status when a call fails: `EXIT_FAILED + error code`.
const EXIT_FAILED: u64 = 100;
/// Exit status without the two grants or with another argument.
const EXIT_USAGE: u64 = 2;

fn run(start: &Start) -> u64 {
    let (Some(file), Some(end)) = (start.handle(0), start.handle(1)) else {
        return EXIT_USAGE;
    };
    let result = match start.arg_bytes() {
        b"close" => close_twice(file, end),
        b"leave" => start_child(file, end).map(|_| ()),
        b"child" => user_runtime::receive(end, &mut [], &mut []).map(|_| ()),
        _ => return EXIT_USAGE,
    };

    match result {
        Ok(()) => EXIT_OK,
        Err(error) => EXIT_FAILED + u64::from(error.code()),
    }
}

fn close_twice(file: Handle, end: Handle) -> Result<(), AxiomError> {
    for _ in 0..2 {
        let child = start_child(file, end)?;
        user_runtime::close(child)?;
    }
    Ok(())
}

fn start_child(file: Handle, end: Handle) -> Result<Handle, AxiomError> {
    let grants = [
        Grant {
            handle: file,
            rights: Rights::READ,
        },
        Grant {
            handle: end,
            rights: Rights::READ,
        },
    ];
    user_runtime::spawn(file, &grants, b"child")
}
