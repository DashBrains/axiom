//! Cuts the power at every write and flush of a trace, and says which states
//! are legal then.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use super::bytes::{Rng, be32};
use super::disk::{Event, Image, Note, Part, SECTOR};
use super::journal::MAGIC;
use super::life::Trace;
use super::walk::Layout;

/// Which of the waiting writes reached the disk.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum Kind {
    None,
    All,
    AllButOne,
    OnlyLast,
    /// One half of a superblock, with or without the writes before it.
    HalfSuperblock,
    /// The same for a block of the orphan file.
    HalfOrphanBlock,
    /// The first or the second half of a write with several blocks.
    HalfRun,
    /// A descriptor without its last sector.
    OldTail,
    /// A torn block after a missing one.
    TornAfterMissing,
    Random,
}

impl Kind {
    pub(super) const ALL: [Self; 10] = [
        Self::None,
        Self::All,
        Self::AllButOne,
        Self::OnlyLast,
        Self::HalfSuperblock,
        Self::HalfOrphanBlock,
        Self::HalfRun,
        Self::OldTail,
        Self::TornAfterMissing,
        Self::Random,
    ];
}

pub(super) struct Cut<'a> {
    pub(super) image: &'a Image,
    /// The states of the model between these two are legal.
    pub(super) low: usize,
    pub(super) high: usize,
    /// The bytes of all writes up to this state are durable.
    pub(super) data: usize,
    pub(super) kind: Kind,
    /// The number of events before the cut.
    pub(super) event: usize,
    /// The superblock is torn.
    pub(super) torn: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Plan {
    /// Random subsets over the whole trace.
    pub(super) random: usize,
    pub(super) stream: u64,
    /// Cuts only every write or flush with a number that this divides.
    pub(super) stride: usize,
    /// Ignores the cuts before this event.
    pub(super) from: usize,
}

impl Plan {
    /// All cuts that are required, and some random ones.
    pub(super) fn full(random: usize, stream: u64) -> Self {
        Self {
            random,
            stream,
            stride: 1,
            from: 0,
        }
    }
}

type Write = (usize, Rc<[u8]>);

/// Calls `check` for each cut. The first error stops it.
pub(super) fn each(
    trace: &Trace,
    plan: Plan,
    check: &mut dyn FnMut(&Cut<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let layout = Layout::read(&trace.base);
    let gaps = trace
        .events
        .iter()
        .filter(|event| matches!(event, Event::Flush))
        .count()
        .max(1);
    let mut walk = Walk {
        layout: &layout,
        durable: trace.base.clone(),
        waiting: Vec::new(),
        low: 0,
        high: 0,
        data: 0,
        completed: 0,
        covered: None,
        event: 0,
        plan,
        random: Rng::new(plan.stream),
        check,
    };
    let mut gap = 0;
    walk.cut(Kind::None, &[])?;
    for (index, event) in trace.events.iter().enumerate() {
        walk.event = index + 1;
        match event {
            Event::Write { offset, data } => walk.write(*offset, data)?,
            Event::Flush => {
                let share = plan.random * (gap + 1) / gaps - plan.random * gap / gaps;
                gap += 1;
                walk.random_cuts(share)?;
                walk.flush()?;
            }
            Event::Note(note) => walk.note(*note)?,
            Event::Reset(image) => {
                walk.durable = image.clone();
                walk.waiting.clear();
                walk.covered = None;
                walk.cut(Kind::None, &[])?;
            }
        }
    }

    Ok(())
}

struct Walk<'a> {
    layout: &'a Layout,
    durable: Image,
    waiting: Vec<Write>,
    low: usize,
    high: usize,
    data: usize,
    completed: usize,
    /// The state that a waiting commit block makes durable.
    covered: Option<usize>,
    event: usize,
    plan: Plan,
    random: Rng,
    check: &'a mut dyn FnMut(&Cut<'_>) -> Result<(), String>,
}

const WHOLE: u64 = u64::MAX;

impl Walk<'_> {
    /// Checks the disk with these sectors of the waiting writes.
    fn cut(&mut self, kind: Kind, masks: &[u64]) -> Result<(), String> {
        let skipped = !self.event.is_multiple_of(self.plan.stride) && kind != Kind::Random;
        if skipped || self.event < self.plan.from {
            return Ok(());
        }
        let mut image = self.durable.clone();
        for ((offset, data), &mask) in self.waiting.iter().zip(masks) {
            image.write_part(
                *offset,
                Part {
                    data,
                    sectors: mask,
                },
            );
        }
        let sb = image.bytes(1024, 1024);
        let torn = super::bytes::crc(u32::MAX, &sb[..0x3fc]) != super::bytes::le32(&sb, 0x3fc);

        (self.check)(&Cut {
            image: &image,
            low: self.low,
            high: self.high,
            data: self.data,
            kind,
            event: self.event,
            torn,
        })
    }

    fn write(&mut self, offset: usize, data: &Rc<[u8]>) -> Result<(), String> {
        let logical = self.layout.log_place(offset);
        let record = logical.is_some_and(|logical| logical > 0) && be32(data, 0) == MAGIC;
        if record && be32(data, 4) == 2 {
            self.covered = Some(self.completed);
        }
        self.waiting.push((offset, data.clone()));

        let count = self.waiting.len();
        let mut masks = Vec::new();
        masks.resize(count, WHOLE);
        self.cut(Kind::All, &masks)?;
        for missing in 0..count - 1 {
            // The gaps of a large transaction would give too many.
            if missing + 1 == count - 1 || count <= 6 {
                masks[missing] = 0;
                self.cut(Kind::AllButOne, &masks)?;
                masks[missing] = WHOLE;
            }
        }

        let superblock = 1024 / self.layout.block * self.layout.block;
        let halves = if offset == superblock {
            Some((Kind::HalfSuperblock, (1024 - superblock) / SECTOR + 1))
        } else if self
            .layout
            .orphan_blocks
            .contains(&(offset / self.layout.block))
        {
            Some((Kind::HalfOrphanBlock, data.len() / SECTOR / 2))
        } else if data.len() > self.layout.block {
            Some((Kind::HalfRun, data.len() / SECTOR / 2))
        } else {
            None
        };
        if let Some((kind, sectors)) = halves {
            let first = (1_u64 << sectors) - 1;
            for half in [first, !first] {
                masks.fill(WHOLE);
                masks[count - 1] = half;
                self.cut(kind, &masks)?;
                if count > 1 {
                    masks.fill(0);
                    masks[count - 1] = half;
                    self.cut(kind, &masks)?;
                }
            }
            masks.fill(WHOLE);
        }
        if record && be32(data, 4) == 1 {
            masks[count - 1] = !(1 << (data.len() / SECTOR - 1));
            self.cut(Kind::OldTail, &masks)?;
        }
        if count > 1 {
            masks.fill(0);
            masks[count - 1] = WHOLE;
            self.cut(Kind::OnlyLast, &masks)?;
            masks.fill(WHOLE);
            masks[count - 2] = 0;
            masks[count - 1] = 1;
            self.cut(Kind::TornAfterMissing, &masks)?;
        }

        Ok(())
    }

    fn random_cuts(&mut self, count: usize) -> Result<(), String> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        for _ in 0..count {
            let written = 1 + self.random.below(self.waiting.len());
            let masks: Vec<_> = (0..written)
                .map(|_| match self.random.below(3) {
                    0 => 0,
                    1 => WHOLE,
                    _ => self.random.next(),
                })
                .collect();
            self.cut(Kind::Random, &masks)?;
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        for (offset, data) in self.waiting.drain(..) {
            self.durable.write(offset, &data);
        }
        if let Some(covered) = self.covered.take() {
            self.low = self.low.max(covered);
        }

        self.cut(Kind::None, &[])
    }

    fn note(&mut self, note: Note) -> Result<(), String> {
        match note {
            Note::Started(state) => self.high = self.high.max(state),
            Note::Completed(state) => self.completed = state,
            Note::Durable { state, data } if state > self.low || data > self.data => {
                self.low = self.low.max(state);
                self.data = self.data.max(data);
                self.cut(Kind::None, &[])?;
            }
            Note::Durable { .. } => {}
        }

        Ok(())
    }
}
