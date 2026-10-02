//! `sync`: makes every completed change on the mounted volumes durable and
//! marks them cleanly unmounted (ADR 0018), with the granted base
//! directory as authority.

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::{Out, Start};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let Some(base) = start
        .directory()
        .filter(|_| start.args().is_none_or(|args| args.trim().is_empty()))
    else {
        let _ = writeln!(out, "usage: sync");
        return 2;
    };
    match user_runtime::sync(base) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(out, "sync: {error:?}");
            1
        }
    }
}
