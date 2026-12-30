//! `tls-pages`: thread-local variables with the largest alignment, a page, of a
//! size that is no multiple of it.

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
use core::hint::black_box;

use user_runtime::Start;

use blocks::{Variables, fill, is_filled, is_fresh};
use jobs::Outcome;

user_runtime::main!(run);

const PAGE: usize = 4096;

#[repr(align(4096))]
struct Page<const N: usize>([Cell<u8>; N]);

#[thread_local]
static DATA_PAGE: Page<100> = Page([const { Cell::new(0xC3) }; 100]);
/// Lies behind the data, and is not aligned. So the block does not end at the
/// thread pointer, and its size alone does not say where it starts.
#[thread_local]
static ZEROS: [Cell<u8>; 5000] = [const { Cell::new(0) }; 5000];
#[thread_local]
static DATA: [Cell<u8>; 3] = [const { Cell::new(0x3C) }; 3];

fn run(start: &Start) -> u64 {
    blocks::run(
        start,
        Variables {
            align: 4096,
            are_fresh,
            fill: fill_all,
            are_filled,
        },
    )
}

fn are_fresh() -> Outcome {
    is_fresh("a page with data", &DATA_PAGE.0, (PAGE, 0xC3))?;
    is_fresh("zeros", &ZEROS, (1, 0))?;
    is_fresh("data", &DATA, (1, 0x3C))?;

    let end = black_box(&ZEROS).as_ptr_range().end.addr() as u64;
    let has_gap = end < jobs::word_at_pointer(0);
    jobs::expect("a gap below the thread pointer", has_gap, true)
}

fn fill_all(number: u64) {
    fill(&DATA_PAGE.0, number);
    fill(&ZEROS, number + 1);
    fill(&DATA, number + 2);
}

fn are_filled(number: u64) -> Outcome {
    is_filled("a page with data", &DATA_PAGE.0, number)?;
    is_filled("zeros", &ZEROS, number + 1)?;
    is_filled("data", &DATA, number + 2)
}
