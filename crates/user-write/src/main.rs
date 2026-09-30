//! `write <path> <text>`: replaces a file's contents with `<text>` and a
//! newline, creating the file if needed.

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::abi::Rights;
use user_runtime::abi::fs::{CREATE, TRUNCATE};
use user_runtime::{Out, Start};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let parsed = start
        .args()
        .and_then(|args| args.trim_start().split_once(' '))
        .filter(|(path, _)| !path.is_empty());
    let (Some(base), Some((path, text))) = (start.directory(), parsed) else {
        let _ = writeln!(out, "usage: write <path> <text>");
        return 2;
    };
    let flags = u64::from(Rights::WRITE.bits()) | CREATE | TRUNCATE;
    let file = match user_runtime::open(base, path, flags) {
        Ok(file) => file,
        Err(error) => {
            let _ = writeln!(out, "write: {path}: {error:?}");
            return 1;
        }
    };
    let result = user_runtime::write_all(file, text.as_bytes())
        .and_then(|()| user_runtime::write_all(file, b"\n"));
    let _ = user_runtime::close(file);
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(out, "write: {path}: {error:?}");
            1
        }
    }
}
