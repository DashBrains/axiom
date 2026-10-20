//! `cat <path>`: copies a file beneath the granted base directory to the
//! console.

#![no_std]
#![no_main]

use user_runtime::abi::{Handle, Rights};
use user_runtime::{Out, Start, println};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    let path = start.args().map(str::trim).unwrap_or("");
    let is_single_path = !path.is_empty() && !path.contains(' ');
    let Some(base) = start.directory().filter(|_| is_single_path) else {
        println!(out, "usage: cat <path>");
        return 2;
    };

    let file = match user_runtime::open(base, path, u64::from(Rights::READ.bits())) {
        Ok(file) => file,
        Err(error) => {
            println!(out, "cat: {}: {:?}", path, error);
            return 1;
        }
    };

    let status = copy_to_console(file, path, &mut out);
    user_runtime::close_quietly(file);

    status
}

/// Copies `file` to the console until its end; returns the exit status.
fn copy_to_console(file: Handle, path: &str, out: &mut Out) -> u64 {
    let mut buffer = [0u8; 512];

    loop {
        let count = match user_runtime::read(file, &mut buffer) {
            Ok(0) => return 0,
            Ok(count) => count,
            Err(error) => {
                println!(out, "cat: {}: {:?}", path, error);
                return 1;
            }
        };

        let chunk = buffer.get(..count).unwrap_or(&[]);
        if let Err(error) = user_runtime::write_all(out.0, chunk) {
            println!(out, "cat: console: {:?}", error);
            return 1;
        }
    }
}
