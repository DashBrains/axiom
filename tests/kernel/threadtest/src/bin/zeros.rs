//! `tls-zeros`: thread-local variables without a byte in the file, with an
//! alignment of 64.

#![no_std]
#![no_main]
#![feature(thread_local)]
#![expect(unsafe_code, reason = "the jobs read the thread pointer")]

extern crate alloc;

#[path = "../blocks.rs"]
mod blocks;
#[path = "../jobs.rs"]
mod jobs;

use core::cell::Cell;

use user_runtime::Start;

use blocks::{Variables, fill, is_filled, is_fresh};
use jobs::Outcome;

user_runtime::main!(run);

#[repr(align(64))]
struct Line<const N: usize>([Cell<u8>; N]);

#[thread_local]
static ZEROS: Line<300> = Line([const { Cell::new(0) }; 300]);
#[thread_local]
static ONE: [Cell<u8>; 1] = [const { Cell::new(0) }; 1];

fn run(start: &Start) -> u64 {
    blocks::run(
        start,
        Variables {
            align: 64,
            are_fresh,
            fill: fill_all,
            are_filled,
        },
    )
}

fn are_fresh() -> Outcome {
    is_fresh("zeros", &ZEROS.0, (64, 0))?;
    is_fresh("one zero", &ONE, (1, 0))
}

fn fill_all(number: u64) {
    fill(&ZEROS.0, number);
    fill(&ONE, number + 1);
}

fn are_filled(number: u64) -> Outcome {
    is_filled("zeros", &ZEROS.0, number)?;
    is_filled("one zero", &ONE, number + 1)
}
