//! How long requests take. The unit is one step of the time stamp counter, because the clock
//! of the kernel has steps of 10 ms. The kernel test knows how many of them a second has.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use disk_protocol::{Range, Request, Status};
use user_runtime::abi::{Handle, Rights, fs};
use user_runtime::{open, seek};

use crate::connection::Connection;
use crate::files::{SOURCE, fill};
use crate::{Outcome, step};

/// Times requests for `range` through receipt of each reply. The bytes stay in shared memory.
pub(crate) fn requests(connection: &Connection, range: Range, count: u64) -> Outcome<String> {
    times(count, || connection.done(Request::Read(range)))
}

/// Asks for a sector that the disk does not have. This is a request without the disk.
pub(crate) fn refusals(connection: &Connection, count: u64) -> Outcome<String> {
    let request = Request::Read(crate::range(1 << 40, 1)?).encode();
    times(count, || {
        let reply = connection.call(&request, (&mut [], &mut []))?;
        if reply.status != Status::OutOfRange {
            return Err(format!("{:?}", reply.status));
        }
        Ok(())
    })
}

/// Times a copy into shared memory in a tight client loop.
pub(crate) fn copies(connection: &Connection, count: u64) -> Outcome<String> {
    let mut buffer = alloc::vec![0; disk_protocol::SHARED_BYTES];
    times(count, || {
        connection.shared()?.write(&buffer);
        core::hint::black_box(&mut buffer);
        Ok(())
    })
}

/// Times seeking and reading the start of a file of `/disk` after opening it.
pub(crate) fn file(directory: Handle, bytes: u64, count: u64) -> Outcome<String> {
    let file = step("open", open(directory, SOURCE, Rights::READ.bits().into()))?;
    let length = usize::try_from(bytes).map_err(|_| String::from("the length"))?;
    let mut buffer = alloc::vec![0; length];
    times(count, || {
        step("seek", seek(file, 0, fs::SEEK_SET))?;
        if fill(file, &mut buffer)? != length {
            return Err(String::from("a short read"));
        }
        Ok(())
    })
}

/// The least, the median, and the most of `count` times.
fn times(count: u64, mut work: impl FnMut() -> Outcome) -> Outcome<String> {
    let mut times = Vec::new();
    for _ in 0..count {
        let start = counter();
        work()?;
        times.push(counter() - start);
    }

    times.sort_unstable();
    let (Some(least), Some(median), Some(most)) =
        (times.first(), times.get(times.len() / 2), times.last())
    else {
        return Err(String::from("no measurement"));
    };
    Ok(format!("{least} {median} {most}"))
}

fn counter() -> u64 {
    // SAFETY: every x86-64 CPU has the counter, and the kernel lets programs read it.
    unsafe { core::arch::x86_64::_rdtsc() }
}
