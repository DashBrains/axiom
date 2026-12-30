//! Checks the rules of the log for every single write of a trace.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;

use super::bytes::be32;
use super::disk::{Event, Image};
use super::journal::{self, Header, MAGIC, WORD, mark_header, read_log};
use super::life::{Trace, is_scribble};
use super::walk::Layout;

struct Audit<'a> {
    trace: &'a Trace,
    layout: &'a Layout,
    /// What is durable, and what every write so far would give.
    durable: Image,
    image: Image,
    waiting: usize,
    /// The log blocks that were written under the current UUID.
    written: BTreeSet<usize>,
    seen: BTreeSet<[u8; 16]>,
}

pub(super) fn audit(trace: &Trace) -> Result<(), String> {
    let layout = Layout::read(&trace.base);
    let mut audit = Audit {
        trace,
        layout: &layout,
        durable: trace.base.clone(),
        image: trace.base.clone(),
        waiting: 0,
        written: BTreeSet::new(),
        seen: BTreeSet::new(),
    };
    for (index, event) in trace.events.iter().enumerate() {
        match event {
            Event::Write { offset, data } => audit
                .write(*offset, data)
                .map_err(|error| format!("event {index}: {error}"))?,
            Event::Flush => {
                audit.durable = audit.image.clone();
                audit.waiting = 0;
            }
            Event::Note(_) => {}
            Event::Reset(image) => {
                audit.image = image.clone();
                audit.durable = image.clone();
                audit.waiting = 0;
            }
        }
    }

    Ok(())
}

impl Audit<'_> {
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
        let old = self.image.bytes(offset, data.len());
        if is_scribble(&old) && old != data {
            return Err(format!("a write to the freed bytes at {offset}"));
        }
        match self.layout.log_place(offset) {
            Some(0) => self.header(data)?,
            Some(place) => self.record(place, data)?,
            None if is_scribble(data) => {}
            None => self.home(offset, data)?,
        }
        self.image.write(offset, data);
        self.waiting += 1;

        Ok(())
    }

    fn header(&mut self, data: &[u8]) -> Result<(), String> {
        let old_block = self.layout.log_block(&self.image, 0);
        let old = journal::parse_header(&old_block);
        let new = journal::parse_header(data);
        if self.waiting != 0 {
            return Err("a header before the flush of what it needs".into());
        }
        let mut marked = data.to_vec();
        mark_header(&mut marked, &self.image.bytes(1024, 1024));
        if marked != data {
            return Err("the mark or the checksum of a header is wrong".into());
        }
        let mut marked = old_block.clone();
        mark_header(&mut marked, &self.image.bytes(1024, 1024));
        let owned = marked == old_block;
        let go = Header { start: 1, ..old };
        if old.start == 0 && new == go && owned {
            // Step 4 of a mount. Transactions replace the flag transaction.
            self.written.clear();
            return Ok(());
        }

        self.seen.insert(old.uuid);
        if !self.seen.insert(new.uuid) {
            return Err("a new log has a used UUID".into());
        }
        let follows =
            old.uuid[..12] == new.uuid[..12] && old.counter().checked_add(1) == Some(new.counter());
        let renews = old.uuid[..12] != new.uuid[..12]
            && new.counter() == 0
            && (!owned || old.counter() >= 1 << 31);
        if !(renews || (owned && follows)) {
            return Err(format!("{old:?} became {new:?}"));
        }
        if (new.sequence.wrapping_sub(old.sequence)).cast_signed() < 0 {
            return Err("the number went back".into());
        }
        self.written.clear();

        Ok(())
    }

    fn record(&mut self, place: usize, data: &[u8]) -> Result<(), String> {
        if !self.written.insert(place) {
            return Err(format!("log block {place} is written twice"));
        }
        if be32(data, 0) != MAGIC {
            return Ok(());
        }
        if !unused_bytes_are_zero(data) {
            return Err(format!("old bytes in the record at {place}"));
        }
        if be32(data, 4) != 2 {
            return Ok(());
        }
        if self.waiting != 0 {
            return Err("a commit block before the flush of its images".into());
        }
        let header = journal::header(&self.image, self.layout);
        // The clock of every life starts here, just before a full second.
        let time = [0x30, 0x34, 0x38].map(|field| be32(data, field));
        let right = time[0] == 0 && time[1] > 1_800_000_000 && time[2] > 999_998_000;
        if be32(data, 0x2c) != WORD || !right {
            return Err("a commit block without the word or the time".into());
        }
        let first = first_transaction(header);
        let mut image = self.image.clone();
        image.write(self.layout.journal[place] * self.layout.block, data);
        let log = read_log(&image, self.layout, first);
        if log.end != place + 1 {
            return Err(format!("no replay reaches the commit block at {place}"));
        }
        if header.start == 0 && log.done.len() != 1 {
            return Err("more than one transaction before the start".into());
        }

        Ok(())
    }

    /// A block goes home only while a mount would find the same bytes in the
    /// durable log. Only bytes of a file need no copy. Then no replay may write
    /// that block.
    fn home(&self, offset: usize, data: &[u8]) -> Result<(), String> {
        let block = offset / self.layout.block;
        let header = journal::header(&self.durable, self.layout);
        let log = read_log(&self.durable, self.layout, first_transaction(header));
        let logged = log
            .done
            .iter()
            .flatten()
            .rfind(|tag| tag.target == block)
            .map(|tag| tag.image(&self.durable, self.layout));
        if logged.as_deref() == Some(data) {
            return Ok(());
        }
        let blocks = block..block + data.len() / self.layout.block;
        let area = &self.trace.area;
        if !area.writes || !blocks.clone().all(|block| area.files.contains(&block)) {
            return Err(format!("block {block} goes home without a copy"));
        }
        let header = journal::header(&self.image, self.layout);
        let log = read_log(&self.image, self.layout, first_transaction(header));
        if log
            .done
            .iter()
            .flatten()
            .any(|tag| blocks.contains(&tag.target))
        {
            return Err(format!("data goes to block {block}, which has a copy"));
        }

        Ok(())
    }
}

/// True if a descriptor or a commit block has nothing beside its fields.
fn unused_bytes_are_zero(data: &[u8]) -> bool {
    let zero = |bytes: &[u8]| bytes.iter().all(|&byte| byte == 0);
    if be32(data, 4) == 2 {
        return zero(&data[0x14..0x2c]) && zero(&data[0x3c..]);
    }

    let mut at = 12;
    loop {
        let flags = be32(data, at + 4);
        at += if flags & 2 == 0 { 32 } else { 16 };
        if flags & 8 != 0 {
            return zero(&data[at..data.len() - 4]);
        }
    }
}

/// With start 0, only the flag transaction can lie in the log.
fn first_transaction(header: Header) -> Header {
    Header {
        sequence: header.sequence.wrapping_sub(1 - header.start),
        ..header
    }
}
