//! `ls [path]`: lists a directory beneath the granted base directory, in
//! name order; directories get a trailing `/`.

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::abi::Rights;
use user_runtime::abi::fs::{DIRECTORY, NodeKind};
use user_runtime::{Out, Start};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let (Some(base), Some(path)) = (start.directory(), start.args().map(str::trim)) else {
        let _ = writeln!(out, "usage: ls [path]");
        return 2;
    };
    if path.contains(' ') {
        let _ = writeln!(out, "usage: ls [path]");
        return 2;
    }
    let flags = u64::from(Rights::READ.bits()) | DIRECTORY;
    let directory = match user_runtime::open(base, path, flags) {
        Ok(directory) => directory,
        Err(error) => {
            let _ = writeln!(out, "ls: {path}: {error:?}");
            return 1;
        }
    };
    let mut status = 0;
    for index in 0.. {
        match user_runtime::readdir(directory, index) {
            Ok(Some(entry)) => {
                let suffix = if entry.kind == NodeKind::Directory {
                    "/"
                } else {
                    ""
                };
                let _ = writeln!(out, "{}{suffix}", entry.name());
            }
            Ok(None) => break,
            Err(error) => {
                let _ = writeln!(out, "ls: {path}: {error:?}");
                status = 1;
                break;
            }
        }
    }
    let _ = user_runtime::close(directory);
    status
}
