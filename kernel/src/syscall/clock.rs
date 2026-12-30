//! The calls that read a clock (ADR 0061). They are provisional, so only a
//! program built for this ABI version reaches them. They need no handle.

use abi::AxiomError;
use abi::clock::{ClockInfo, MONOTONIC, SOURCE_HARDWARE, SOURCE_NONE, TICK_NANOS, UTC};
use object_arena::ObjectId;

use super::user_memory::{UserBuffer, Write, complete};
use crate::devices::wall_clock;
use crate::objects::wait::CallError;
use crate::objects::with_objects;
use crate::scheduler::clock;

/// A clock that a program can read.
#[derive(Clone, Copy)]
enum Clock {
    Monotonic,
    Utc,
}

impl Clock {
    fn from_raw(raw: u64) -> Result<Self, AxiomError> {
        match u32::try_from(raw) {
            Ok(MONOTONIC) => Ok(Self::Monotonic),
            Ok(UTC) => Ok(Self::Utc),
            _ => Err(AxiomError::InvalidArgument),
        }
    }

    fn info(self) -> ClockInfo {
        let source = match self {
            Self::Utc if wall_clock::nanos().is_some() => SOURCE_HARDWARE,
            Self::Utc => SOURCE_NONE,
            Self::Monotonic => 0,
        };

        ClockInfo {
            resolution: TICK_NANOS,
            // Nothing sets the wall clock after boot.
            changes: 0,
            source,
            reserved: 0,
        }
    }
}

/// `clock_read(clock)`.
pub(super) fn read(clock: u64) -> Result<u64, AxiomError> {
    match Clock::from_raw(clock)? {
        Clock::Monotonic => Ok(clock::nanos()),
        Clock::Utc => with_objects(|_, _| wall_clock::nanos()).ok_or(AxiomError::Unavailable),
    }
}

/// `clock_info(clock, pointer)`.
pub(super) fn info(caller: ObjectId, clock: u64, pointer: u64) -> Result<u64, CallError> {
    let clock = Clock::from_raw(clock)?;
    let destination = UserBuffer::<Write>::new(pointer, ClockInfo::SIZE as u64)?;

    complete(caller, |round| {
        let destination = round.memory.check(round.arena, &destination)?;
        let present = round.memory.ready()?;

        destination.write_from(&present, &clock.info().encode())?;
        Ok(0)
    })
}
