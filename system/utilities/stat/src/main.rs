//! `stat <path>`: prints whether a node is a file or a directory, and its
//! size (bytes, or entries).

#![no_std]
#![no_main]

use user_runtime::abi::Rights;
use user_runtime::abi::fs::NodeKind;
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
        println!(out, "usage: stat <path>");
        return 2;
    };

    let node = match user_runtime::open(base, path, u64::from(Rights::READ.bits())) {
        Ok(node) => node,
        Err(error) => {
            println!(out, "stat: {}: {:?}", path, error);
            return 1;
        }
    };
    let result = user_runtime::stat(node);
    user_runtime::close_quietly(node);

    match result {
        Ok(stat) => {
            match stat.kind {
                NodeKind::File => println!(out, "{}: file, {} bytes", path, stat.size),
                NodeKind::Directory => {
                    println!(out, "{}: directory, {} entries", path, stat.size);
                }
            }
            0
        }
        Err(error) => {
            println!(out, "stat: {}: {:?}", path, error);
            1
        }
    }
}
