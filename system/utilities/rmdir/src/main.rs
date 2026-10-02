//! `rmdir <path>`: removes an empty directory beneath the granted base
//! directory.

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
    let path = start.args().map(str::trim).unwrap_or("");
    let Some(base) = start
        .directory()
        .filter(|_| !path.is_empty() && !path.contains(' '))
    else {
        let _ = writeln!(out, "usage: rmdir <path>");
        return 2;
    };
    match user_runtime::rmdir(base, path) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(out, "rmdir: {path}: {error:?}");
            1
        }
    }
}
