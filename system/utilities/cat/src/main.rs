//! `cat <path>`: copies a file beneath the granted base directory to the
//! console.

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::abi::Rights;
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
        let _ = writeln!(out, "usage: cat <path>");
        return 2;
    };
    let file = match user_runtime::open(base, path, u64::from(Rights::READ.bits())) {
        Ok(file) => file,
        Err(error) => {
            let _ = writeln!(out, "cat: {path}: {error:?}");
            return 1;
        }
    };
    let mut buffer = [0u8; 512];
    let status = loop {
        match user_runtime::read(file, &mut buffer) {
            Ok(0) => break 0,
            Ok(count) => {
                if let Err(error) =
                    user_runtime::write_all(console, buffer.get(..count).unwrap_or(&[]))
                {
                    let _ = writeln!(out, "cat: console: {error:?}");
                    break 1;
                }
            }
            Err(error) => {
                let _ = writeln!(out, "cat: {path}: {error:?}");
                break 1;
            }
        }
    };
    let _ = user_runtime::close(file);
    status
}
