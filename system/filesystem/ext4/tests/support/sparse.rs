use std::ops::Range;
use std::path::PathBuf;

use ext4::{BlockRead, DeviceError};

const MARKER: &[u8; 8] = b"AXSPARSE";
const HEADER: usize = 32;
const MAX_DECODED: u64 = 64 * 1024 * 1024;
const MAX_RECORDS: usize = 1024;

#[derive(Debug)]
struct Record {
    offset: u64,
    end: u64,
    payload: Range<usize>,
}

#[derive(Debug)]
pub(crate) struct Sparse {
    packed: Vec<u8>,
    decoded: u64,
    records: Vec<Record>,
}

pub(crate) fn images_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/images")
}

pub(crate) fn fixture(name: &str) -> Sparse {
    let file = images_dir().join(format!("{name}.sparse"));
    let bytes = std::fs::read(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
    Sparse::parse(bytes).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

impl Sparse {
    pub(crate) fn parse(packed: Vec<u8>) -> Result<Self, &'static str> {
        if packed.get(..8) != Some(MARKER)
            || le32(&packed, 8) != Some(1)
            || le64(&packed, 24) != Some(0)
        {
            return Err("invalid sparse header");
        }

        let count = le32(&packed, 12).ok_or("missing record count")? as usize;
        let decoded = le64(&packed, 16).ok_or("missing decoded size")?;
        if count > MAX_RECORDS || !(4096..=MAX_DECODED).contains(&decoded) {
            return Err("sparse image exceeds the fixture limits");
        }

        let mut offset = HEADER;
        let mut records = Vec::with_capacity(count);
        let mut previous_end = 0_u64;
        for _ in 0..count {
            let start = le64(&packed, offset).ok_or("missing record offset")?;
            let length = le32(&packed, offset + 8).ok_or("missing record length")?;
            let end = start
                .checked_add(u64::from(length))
                .filter(|end| *end <= decoded)
                .ok_or("record extends past the decoded image")?;
            if length == 0
                || start < previous_end
                || (!records.is_empty() && start - previous_end < 16)
            {
                return Err("overlapping or unseparated sparse records");
            }

            let data = offset + 12;
            let next = data
                .checked_add(length as usize)
                .filter(|next| *next <= packed.len())
                .ok_or("record payload is truncated")?;
            records.push(Record {
                offset: start,
                end,
                payload: data..next,
            });
            previous_end = end;
            offset = next;
        }
        if offset != packed.len() {
            return Err("trailing bytes after the last record");
        }

        Ok(Self {
            packed,
            decoded,
            records,
        })
    }

    pub(crate) fn counts(&self) -> (u64, usize, usize) {
        (self.decoded, self.records.len(), self.packed.len())
    }

    pub(crate) fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let end = offset
            .checked_add(buffer.len() as u64)
            .filter(|end| *end <= self.decoded)
            .ok_or(DeviceError)?;
        buffer.fill(0);
        let start_record = self.records.partition_point(|record| record.end <= offset);
        let records = self.records.get(start_record..).ok_or(DeviceError)?;
        for record in records.iter().take_while(|record| record.offset < end) {
            let first = offset.max(record.offset);
            let last = end.min(record.end);
            let from = record.payload.start
                + usize::try_from(first - record.offset).map_err(|_| DeviceError)?;
            let count = usize::try_from(last - first).map_err(|_| DeviceError)?;
            let at = usize::try_from(first - offset).map_err(|_| DeviceError)?;
            let bytes = self.packed.get(from..from + count).ok_or(DeviceError)?;
            buffer
                .get_mut(at..at + count)
                .ok_or(DeviceError)?
                .copy_from_slice(bytes);
        }

        Ok(())
    }
}

impl BlockRead for &Sparse {
    fn size(&self) -> u64 {
        self.decoded
    }

    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.read_at(offset, buffer)
    }
}
