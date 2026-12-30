//! `tls-mixed`: thread-local variables with data and with zeros, of sizes that
//! are no multiple of their alignments. Those with zeros have the largest one, and
//! the data ends at no multiple of it. The program also computes with floats, in
//! threads with rounding modes of their own and beside another program.

#![no_std]
#![no_main]
#![feature(thread_local)]
#![expect(
    unsafe_code,
    reason = "the jobs read the thread pointer and use the vector registers"
)]

extern crate alloc;

#[path = "../blocks.rs"]
mod blocks;
#[path = "../floats.rs"]
mod floats;
#[path = "../jobs.rs"]
mod jobs;
#[path = "../rounding.rs"]
mod rounding;

use alloc::string::String;
use core::cell::Cell;

use user_runtime::Start;

use blocks::{Variables, fill, is_filled, is_fresh};
use jobs::Outcome;

user_runtime::main!(run);

#[repr(align(16))]
struct Quad<const N: usize>([Cell<u8>; N]);
#[repr(align(64))]
struct Line<const N: usize>([Cell<u8>; N]);

#[thread_local]
static DATA: [Cell<u8>; 21] = [const { Cell::new(0xA5) }; 21];
#[thread_local]
static DATA_QUAD: Quad<70> = Quad([const { Cell::new(0x5A) }; 70]);
#[thread_local]
static ZEROS: [Cell<u8>; 33] = [const { Cell::new(0) }; 33];
#[thread_local]
static ZEROS_LINE: Line<65> = Line([const { Cell::new(0) }; 65]);
/// A value that is not one byte again and again.
#[thread_local]
static WORD: Cell<u64> = Cell::new(FIRST_WORD);
const FIRST_WORD: u64 = 0x0123_4567_89AB_CDEF;

fn run(start: &Start) -> u64 {
    if start.arg_bytes() == b"floats" {
        return jobs::serve(start, |job, channel| match job {
            b"rounding" => rounding::four_modes(),
            b"first sums" => floats::until_message(1, channel),
            b"other sums" => floats::until_message(2, channel),
            _ => Err(String::from("an unknown job")),
        });
    }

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
    is_fresh("data", &DATA, (1, 0xA5))?;
    is_fresh("aligned data", &DATA_QUAD.0, (16, 0x5A))?;
    is_fresh("zeros", &ZEROS, (1, 0))?;
    is_fresh("aligned zeros", &ZEROS_LINE.0, (64, 0))?;
    jobs::expect("a word", core::hint::black_box(&WORD).get(), FIRST_WORD)
}

fn fill_all(number: u64) {
    fill(&DATA, number);
    fill(&DATA_QUAD.0, number + 1);
    fill(&ZEROS, number + 2);
    fill(&ZEROS_LINE.0, number + 3);
    core::hint::black_box(&WORD).set(number);
}

fn are_filled(number: u64) -> Outcome {
    is_filled("data", &DATA, number)?;
    is_filled("aligned data", &DATA_QUAD.0, number + 1)?;
    is_filled("zeros", &ZEROS, number + 2)?;
    is_filled("aligned zeros", &ZEROS_LINE.0, number + 3)?;
    jobs::expect("a word", core::hint::black_box(&WORD).get(), number)
}
