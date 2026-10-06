//! `date`: prints the UTC date and time, `YYYY-MM-DD HH:MM:SS UTC`, from
//! the kernel's wall clock (`time`; M24, ADR 0028).
//!
//! Exit status: 0, 1 if the machine has no valid clock, 2 for usage.

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::abi::time::Civil;
use user_runtime::{Out, Start};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    if !start.args().unwrap_or("").trim().is_empty() {
        let _ = writeln!(out, "usage: date");
        return 2;
    }
    match user_runtime::time().map(Civil::from_unix) {
        Ok(Some(civil)) => {
            let _ = writeln!(out, "{civil} UTC");
            0
        }
        Ok(None) => {
            let _ = writeln!(out, "date: the clock is past year 9999");
            1
        }
        Err(error) => {
            let _ = writeln!(out, "date: no clock ({error:?})");
            1
        }
    }
}
