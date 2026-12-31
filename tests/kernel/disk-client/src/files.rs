//! Copies between `/disk` and the disk of the driver, with both of them at work at once.

use alloc::string::String;
use alloc::vec::Vec;

use disk_protocol::{Range, Request, SECTOR_BYTES};
use user_runtime::abi::{Handle, Rights, fs, syscall};
use user_runtime::{open, read, sync, write_all};

use crate::connection::Connection;
use crate::{Outcome, range, step};

/// The file of the test volume that is copied, and the name of the copy.
pub(crate) const SOURCE: &str = "big.bin";
const COPY: &str = "copy.bin";
/// Sectors of the requests, in turn.
const LENGTHS: [u64; 4] = [64, 1, 7, 33];

/// Part of the file, filled up to whole sectors with zeros.
struct Part {
    range: Range,
    bytes: Vec<u8>,
    /// Bytes of the file in it.
    length: usize,
}

/// Copies the file to the sectors from `first` on, and then those to a new file. While the
/// disk of the driver has a request, the program uses `/disk`.
pub(crate) fn copy(connection: &Connection, directory: Handle, first: u64) -> Outcome {
    let source = step("open", open(directory, SOURCE, Rights::READ.bits().into()))?;
    let mut parts = Vec::new();
    let mut at = first;
    let mut lengths = LENGTHS.into_iter().cycle();
    let mut next = || -> Outcome<Option<Part>> {
        let sectors = lengths.next().unwrap_or(1);
        let mut bytes = alloc::vec![0; range(at, sectors)?.bytes()];
        let length = fill(source, &mut bytes)?;
        let sectors = length.div_ceil(SECTOR_BYTES);
        if sectors == 0 {
            return Ok(None);
        }

        bytes.truncate(sectors * SECTOR_BYTES);
        let range = range(at, sectors as u64)?;
        at += sectors as u64;
        Ok(Some(Part {
            range,
            bytes,
            length,
        }))
    };

    let mut part = next()?;
    while let Some(writing) = part.take() {
        connection.shared()?.write(&writing.bytes);
        step("write", connection.begin(Request::Write(writing.range)))?;
        part = next()?;
        connection.end()?;
        parts.push(writing);
    }
    connection.done(Request::Flush)?;

    let flags = fs::CREATE | fs::EXCLUSIVE | u64::from(Rights::WRITE.bits());
    let copy = step("create", open(directory, COPY, flags))?;
    let mut last: &[u8] = &[];
    let mut buffers = [alloc::vec![], alloc::vec![]];
    for part in &parts {
        step("read", connection.begin(Request::Read(part.range)))?;
        step("write_all", write_all(copy, last))?;
        connection.end()?;

        // The buffer before this one is in the file now.
        buffers.rotate_left(1);
        let [_, buffer] = &mut buffers;
        buffer.clear();
        buffer.resize(part.bytes.len(), 0);
        connection.shared()?.read(buffer);
        if *buffer != part.bytes {
            return Err(String::from("the disk has another content"));
        }
        last = &part.bytes[..part.length];
    }
    step("write_all", write_all(copy, last))?;
    step("sync", sync(copy))
}

/// Reads until the buffer is full or the file ends, and returns the number of bytes.
pub(crate) fn fill(file: Handle, buffer: &mut [u8]) -> Outcome<usize> {
    let limit = usize::try_from(syscall::MAX_WRITE_LEN).unwrap_or(1);
    let mut length = 0;
    for chunk in buffer.chunks_mut(limit) {
        let count = step("read", read(file, chunk))?;
        length += count;
        if count < chunk.len() {
            break;
        }
    }
    Ok(length)
}
