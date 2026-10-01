//! `stat <path>`: prints whether a node is a file or a directory, and its
//! size (bytes, or entries).

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::abi::Rights;
use user_runtime::abi::fs::NodeKind;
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
        let _ = writeln!(out, "usage: stat <path>");
        return 2;
    };
    let node = match user_runtime::open(base, path, u64::from(Rights::READ.bits())) {
        Ok(node) => node,
        Err(error) => {
            let _ = writeln!(out, "stat: {path}: {error:?}");
            return 1;
        }
    };
    let result = user_runtime::stat(node);
    let _ = user_runtime::close(node);
    match result {
        Ok(stat) => {
            let _ = match stat.kind {
                NodeKind::File => writeln!(out, "{path}: file, {} bytes", stat.size),
                NodeKind::Directory => writeln!(out, "{path}: directory, {} entries", stat.size),
            };
            0
        }
        Err(error) => {
            let _ = writeln!(out, "stat: {path}: {error:?}");
            1
        }
    }
}
