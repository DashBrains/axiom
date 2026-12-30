//! The jobs on thread-local variables that each of the three programs does with
//! variables of its own.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::hint::black_box;
use core::sync::atomic::{AtomicU64, Ordering};

use user_runtime::abi::Handle;
use user_runtime::{Start, thread, yield_now};

use crate::jobs::{self, Outcome, check_pointer, expect, step, wait_until};

/// Threads that have their variables at the same time, beside the first one.
const THREADS: u64 = 4;
/// How often each of them gives up the CPU between two looks.
const ROUNDS: u64 = 20;

/// The variables of one program.
#[derive(Clone, Copy)]
pub(crate) struct Variables {
    /// The largest alignment among them, and at least 16.
    pub(crate) align: u64,
    /// Whether each has its initial value.
    pub(crate) are_fresh: fn() -> Outcome,
    /// Writes values that follow from a number to all bytes.
    pub(crate) fill: fn(u64),
    /// Whether [`fill`](Self::fill) with this number was the last write.
    pub(crate) are_filled: fn(u64) -> Outcome,
}

pub(crate) fn run(start: &Start, variables: Variables) -> u64 {
    jobs::serve(start, |job, _: Handle| match job {
        b"first" => first(variables),
        b"later" => later(variables),
        _ => Err(String::from("an unknown job")),
    })
}

/// The block that the linker script reserves. This is the first job, because it
/// changes the variables.
fn first(variables: Variables) -> Outcome {
    check_pointer(variables.align)?;
    (variables.are_fresh)()?;
    (variables.fill)(100);
    (variables.are_filled)(100)?;
    check_pointer(variables.align)
}

/// Threads whose blocks the runtime makes. Each has the initial values, although
/// the first thread has changed its own, and none sees the values of another.
fn later(variables: Variables) -> Outcome {
    static FILLED: AtomicU64 = AtomicU64::new(0);
    FILLED.store(0, Ordering::SeqCst);

    (variables.fill)(200);
    let mut threads = Vec::new();
    for number in 1..=THREADS {
        let started = thread::spawn(move || {
            let before = check_pointer(variables.align).and_then(|()| (variables.are_fresh)());
            (variables.fill)(number);
            FILLED.fetch_add(1, Ordering::SeqCst);
            wait_until(|| FILLED.load(Ordering::SeqCst) == THREADS);

            let mut after = Ok(());
            for _ in 0..ROUNDS {
                yield_now();
                after = after.and_then(|()| (variables.are_filled)(number));
            }
            before
                .and(after)
                .and_then(|()| check_pointer(variables.align))
        });
        threads.push(step("spawn", started)?);
    }

    for thread in threads {
        step("join", thread.join())??;
    }
    (variables.are_filled)(200)
}

/// The byte that [`fill`] writes at `index` for `number`.
fn byte(number: u64, index: usize) -> u8 {
    let [low, ..] = number.wrapping_mul(37).to_le_bytes();
    let [index, ..] = index.to_le_bytes();
    low ^ index
}

/// Writes to every byte of `variable`.
pub(crate) fn fill(variable: &[Cell<u8>], number: u64) {
    for (index, cell) in black_box(variable).iter().enumerate() {
        cell.set(byte(number, index));
    }
}

/// Whether [`fill`] with `number` was the last write to `variable`.
pub(crate) fn is_filled(name: &str, variable: &[Cell<u8>], number: u64) -> Outcome {
    let count = black_box(variable)
        .iter()
        .enumerate()
        .filter(|(index, cell)| cell.get() == byte(number, *index))
        .count();
    expect(name, count, variable.len())
}

/// Whether `variable` lies at a multiple of `align` and has only `initial`.
pub(crate) fn is_fresh(
    name: &str,
    variable: &[Cell<u8>],
    (align, initial): (usize, u8),
) -> Outcome {
    let address = black_box(variable.as_ptr().addr());
    expect(name, address % align, 0)?;
    let count = black_box(variable)
        .iter()
        .filter(|cell| cell.get() == initial)
        .count();
    expect(name, count, variable.len())
}
