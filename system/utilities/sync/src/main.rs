//! `sync`: makes every completed change on the mounted volumes durable and
//! marks them cleanly unmounted, with the granted base directory as
//! authority.

#![no_std]
#![no_main]

use user_runtime::{Out, Start, println};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    let has_arguments = start.args().is_some_and(|args| !args.trim().is_empty());
    let Some(base) = start.directory().filter(|_| !has_arguments) else {
        println!(out, "usage: sync");
        return 2;
    };

    match user_runtime::sync(base) {
        Ok(()) => 0,
        Err(error) => {
            println!(out, "sync: {:?}", error);
            1
        }
    }
}
