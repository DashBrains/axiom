//! `ls [path]`: lists a directory beneath the granted base directory, in
//! name order; directories get a trailing `/`.

#![no_std]
#![no_main]

use user_runtime::abi::Handle;
use user_runtime::abi::Rights;
use user_runtime::abi::fs::{DIRECTORY, NodeKind};
use user_runtime::{Out, Start, println};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    let (Some(base), Some(path)) = (start.directory(), start.args().map(str::trim)) else {
        println!(out, "usage: ls [path]");
        return 2;
    };
    if path.contains(' ') {
        println!(out, "usage: ls [path]");
        return 2;
    }

    let flags = u64::from(Rights::READ.bits()) | DIRECTORY;
    let directory = match user_runtime::open(base, path, flags) {
        Ok(directory) => directory,
        Err(error) => {
            println!(out, "ls: {}: {:?}", path, error);
            return 1;
        }
    };

    let status = list(directory, path, &mut out);
    user_runtime::close_quietly(directory);

    status
}

/// Prints every entry of `directory`; returns the exit status.
fn list(directory: Handle, path: &str, out: &mut Out) -> u64 {
    for index in 0.. {
        match user_runtime::readdir(directory, index) {
            Ok(Some(entry)) => {
                let suffix = if entry.kind == NodeKind::Directory {
                    "/"
                } else {
                    ""
                };
                println!(out, "{}{}", entry.name(), suffix);
            }
            Ok(None) => break,
            Err(error) => {
                println!(out, "ls: {}: {:?}", path, error);
                return 1;
            }
        }
    }

    0
}
