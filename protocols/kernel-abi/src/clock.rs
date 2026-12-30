//! The clocks of `clock_read` and `clock_info`, and the unit of deadlines
//! (ADR 0061). Both calls are provisional.
//!
//! A deadline is a value of the monotonic clock in nanoseconds. It has passed
//! when the clock is at or above it. With 0 a call looks once, and all ones
//! ([`crate::channel::FOREVER`]) never passes.

use core::time::Duration;

use crate::record::{Reader, Writer};

/// The monotonic clock: nanoseconds since boot. It never goes back.
pub const MONOTONIC: u32 = 1;
/// The wall clock: nanoseconds of UTC since the Unix epoch, without leap
/// seconds. It can jump in both directions.
pub const UTC: u32 = 2;

/// Nanoseconds in a tick, the unit of `ticks`, `sleep`, `wait_any`, and the
/// times in service messages.
pub const TICK_NANOS: u64 = 10_000_000;

/// The most that the wall clock can be ahead of the time since boot. The sum
/// of both fits 64 bits for 292 years after boot.
pub const MAX_UTC_OFFSET: u64 = u64::MAX >> 1;

/// [`ClockInfo::source`]: the wall clock has no date.
pub const SOURCE_NONE: u32 = 0;
/// [`ClockInfo::source`]: the date is that of the hardware clock at boot.
pub const SOURCE_HARDWARE: u32 = 1;

const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The value of the monotonic clock at the start of `tick`. A tick that has no
/// such value gives the highest one, which as a deadline never passes.
pub const fn tick_start(tick: u64) -> u64 {
    tick.saturating_mul(TICK_NANOS)
}

/// The first tick at which `deadline` has passed. All ones, which never
/// passes, stays all ones.
pub const fn tick_of_deadline(deadline: u64) -> u64 {
    if deadline == u64::MAX {
        return u64::MAX;
    }

    deadline.div_ceil(TICK_NANOS)
}

/// The deadline of a wait that lasts at least `duration`, for a program that has
/// just read `now` from the monotonic clock. The clock can be about to make its
/// next step, so the deadline is one step later than the sum. A time that does
/// not fit is all ones, which never passes.
pub fn deadline_after(now: u64, duration: Duration) -> u64 {
    let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);

    now.saturating_add(nanos).saturating_add(TICK_NANOS)
}

/// What the wall clock is ahead of the monotonic clock if the date is `seconds`
/// after the Unix epoch when the monotonic clock is at `monotonic`. `None` for
/// a date before the boot or an offset above [`MAX_UTC_OFFSET`].
pub const fn utc_offset(seconds: u64, monotonic: u64) -> Option<u64> {
    let Some(nanos) = seconds.checked_mul(NANOS_PER_SECOND) else {
        return None;
    };

    match nanos.checked_sub(monotonic) {
        Some(offset) if offset <= MAX_UTC_OFFSET => Some(offset),
        _ => None,
    }
}

/// The whole seconds of a value of the wall clock, as `time` returns them.
pub const fn whole_seconds(nanos: u64) -> u64 {
    nanos / NANOS_PER_SECOND
}

/// What `clock_info` writes.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ClockInfo {
    /// The step of the clock in nanoseconds. It does not say how far the clock
    /// is wrong.
    pub resolution: u64,
    /// How often the wall clock got a new offset or the machine woke from sleep
    /// since the reading at boot, which does not count. 0 for the monotonic
    /// clock.
    pub changes: u64,
    /// Where the date comes from, one of the `SOURCE_` values. 0 for the
    /// monotonic clock.
    pub source: u32,
    /// 0.
    pub reserved: u32,
}

impl ClockInfo {
    pub const SIZE: usize = 24;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.resolution);
        record.long(self.changes);
        record.word(self.source);
        record.word(self.reserved);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            resolution: record.long(),
            changes: record.long(),
            source: record.word(),
            reserved: record.word(),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    /// The seconds of the last date that fits when the clock starts at 0.
    const LAST_SECOND: u64 = MAX_UTC_OFFSET / NANOS_PER_SECOND;

    #[test]
    fn the_info_record_has_a_fixed_layout() {
        assert_eq!(size_of::<ClockInfo>(), ClockInfo::SIZE);
        assert_eq!(align_of::<ClockInfo>(), 8);
        assert_eq!(
            [
                offset_of!(ClockInfo, resolution),
                offset_of!(ClockInfo, changes),
                offset_of!(ClockInfo, source),
                offset_of!(ClockInfo, reserved),
            ],
            [0, 8, 16, 20]
        );

        let info = ClockInfo {
            resolution: 0x0807_0605_0403_0201,
            changes: 0x100F_0E0D_0C0B_0A09,
            source: 0x1413_1211,
            reserved: 0x1817_1615,
        };
        let bytes: [u8; ClockInfo::SIZE] =
            core::array::from_fn(|at| u8::try_from(at + 1).expect("a small offset"));
        assert_eq!(info.encode(), bytes);
        assert_eq!(ClockInfo::decode(&bytes), info);
    }

    #[test]
    fn the_numbers_are_fixed() {
        assert_eq!([MONOTONIC, UTC], [1, 2]);
        assert_eq!([SOURCE_NONE, SOURCE_HARDWARE], [0, 1]);
        assert_eq!(TICK_NANOS, 10_000_000);
        assert_eq!(MAX_UTC_OFFSET, 9_223_372_036_854_775_807);
    }

    #[test]
    fn a_deadline_rounds_up_to_a_tick() {
        for tick in [1, 2, 1 << 20] {
            let start = tick_start(tick);
            assert_eq!(start, tick * 10_000_000);
            assert_eq!(
                [start - 1, start, start + 1].map(tick_of_deadline),
                [tick, tick, tick + 1]
            );
        }
        assert_eq!([0, 1].map(tick_of_deadline), [0, 1]);
    }

    #[test]
    fn only_all_ones_never_passes() {
        let last = 1_844_674_407_371;
        assert_eq!(tick_of_deadline(u64::MAX), u64::MAX);
        assert_eq!(tick_of_deadline(u64::MAX - 1), last);

        assert_eq!(tick_start(last - 1), 18_446_744_073_700_000_000);
        assert_eq!([last, u64::MAX].map(tick_start), [u64::MAX; 2]);
    }

    #[test]
    fn a_wait_is_one_step_longer_than_its_duration() {
        let now = tick_start(7);
        for (nanos, deadline) in [(0, 80_000_000), (1, 80_000_001), (1 << 30, 1_153_741_824)] {
            let duration = Duration::from_nanos(nanos);
            assert_eq!(deadline_after(now, duration), deadline);
        }
    }

    #[test]
    fn a_time_out_of_reach_never_passes() {
        let now = tick_start(7);
        let last = Duration::from_nanos(u64::MAX - now - TICK_NANOS - 1);
        assert_eq!(deadline_after(now, last), u64::MAX - 1);

        for beyond in [
            last + Duration::from_nanos(1),
            last + Duration::from_nanos(TICK_NANOS),
            Duration::from_nanos(u64::MAX),
            Duration::MAX,
        ] {
            assert_eq!(deadline_after(now, beyond), u64::MAX, "{beyond:?}");
        }
    }

    #[test]
    fn the_offset_has_a_range() {
        assert_eq!(LAST_SECOND, 9_223_372_036);
        assert_eq!(utc_offset(0, 0), Some(0));
        assert_eq!(utc_offset(LAST_SECOND, 0), Some(9_223_372_036_000_000_000));
        for beyond in [LAST_SECOND + 1, u64::MAX / NANOS_PER_SECOND + 1, u64::MAX] {
            assert_eq!(utc_offset(beyond, 0), None, "{beyond}");
        }

        // The limit is that of the offset and not of the date.
        assert!(utc_offset(LAST_SECOND + 1, tick_start(14)).is_none());
        assert!(utc_offset(LAST_SECOND + 1, tick_start(15)).is_some());
        assert!(utc_offset(LAST_SECOND + 2, tick_start(15)).is_none());
        let room = (LAST_SECOND + 1) * NANOS_PER_SECOND - MAX_UTC_OFFSET;
        assert_eq!(utc_offset(LAST_SECOND + 1, room), Some(MAX_UTC_OFFSET));
        assert_eq!(utc_offset(LAST_SECOND + 1, room - 1), None);
    }

    #[test]
    fn a_date_before_the_boot_is_no_date() {
        let boot = 5 * NANOS_PER_SECOND;
        assert_eq!(utc_offset(5, boot), Some(0));
        assert_eq!(utc_offset(5, boot + 1), None);
        assert_eq!(utc_offset(0, TICK_NANOS), None);
    }

    #[test]
    fn the_seconds_change_a_whole_second_after_the_reading() {
        let read_at = tick_start(37);
        let offset = utc_offset(1_709_208_000, read_at).expect("a date in range");
        let seconds_at = |tick| whole_seconds(offset + tick_start(tick));
        assert_eq!(
            [37, 136, 137, 236, 237].map(seconds_at),
            [
                1_709_208_000,
                1_709_208_000,
                1_709_208_001,
                1_709_208_001,
                1_709_208_002,
            ]
        );
    }
}
