//! Rate measurement and selection using injected counter samples.

pub(crate) const TICK_HZ: u32 = 100;
const ATTEMPTS: usize = 12;
const POINT_SAMPLES: usize = 8;
const MAX_WAIT_READS: usize = 2_000_000;
const MIN_RATE: u64 = 500_000;

#[derive(Clone, Copy)]
pub(crate) enum Reference {
    PowerManagement,
    Pit,
}

impl Reference {
    pub(crate) const fn frequency(self) -> u32 {
        match self {
            Self::PowerManagement => 3_579_545,
            Self::Pit => 1_193_182,
        }
    }

    pub(crate) const fn mask(self) -> u32 {
        match self {
            Self::PowerManagement => 0x00ff_ffff,
            Self::Pit => 0x0000_ffff,
        }
    }

    pub(crate) const fn elapsed(self, start: u32, end: u32) -> u32 {
        let change = match self {
            Self::PowerManagement => end.wrapping_sub(start),
            Self::Pit => start.wrapping_sub(end),
        };
        change & self.mask()
    }

    fn midpoint(self, start: u32, gap: u32) -> u32 {
        let middle = match self {
            Self::PowerManagement => start.wrapping_add(gap / 2),
            Self::Pit => start.wrapping_sub(gap / 2),
        };
        middle & self.mask()
    }

    const fn max_gap(self) -> u32 {
        match self {
            Self::PowerManagement => 72,
            Self::Pit => 24,
        }
    }

    const fn max_distance(self) -> u32 {
        match self {
            // 0.5 s (1,789,772 counts): below MAX_WAIT_READS (2,000,000) even
            // at 1 count per read, well inside the 4.69 s 24-bit PM wrap, and
            // below half the divided-by-16 local timer range for any u32 rate.
            Self::PowerManagement => self.frequency() / 2,
            // 45 ms (53,693 counts): leaves ~10 ms before the 16-bit PIT
            // expires at ~54.9 ms so both point samples finish before rollover.
            Self::Pit => self.frequency() * 9 / 200,
        }
    }

    const fn window_distance(self, gap: u32) -> u32 {
        let base = self.frequency().div_ceil(50);
        let scaled = gap.saturating_mul(2000);
        let target = if scaled > base { scaled } else { base };
        let cap = self.max_distance();
        if target < cap { target } else { cap }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    TimedOut,
    NoAgreement,
    ReadsTooSlow { smallest_gap: u32 },
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("timed out"),
            Self::NoAgreement => f.write_str("no agreement"),
            Self::ReadsTooSlow { smallest_gap } => {
                write!(f, "reads too slow (min gap {smallest_gap} counts)")
            }
        }
    }
}

pub(crate) trait Counters {
    fn start_window(&mut self);
    fn reference(&mut self) -> u32;
    fn local_timer(&mut self) -> u32;
    fn finish_window(&mut self) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Point {
    reference: u32,
    count: u32,
    gap: u32,
}

fn sample_point(counters: &mut impl Counters, reference: Reference) -> Point {
    let mut closest = Point {
        reference: 0,
        count: 0,
        gap: u32::MAX,
    };
    for _ in 0..POINT_SAMPLES {
        let before = counters.reference();
        let count = counters.local_timer();
        let after = counters.reference();
        let gap = reference.elapsed(before, after);
        if gap < closest.gap {
            closest = Point {
                reference: reference.midpoint(before, gap),
                count,
                gap,
            };
        }
    }
    closest
}

enum Window {
    Points(Point, Point),
    TimedOut,
}

fn sample_window(counters: &mut impl Counters, reference: Reference) -> Window {
    let first = sample_point(counters, reference);
    let distance = reference.window_distance(first.gap);
    for _ in 0..MAX_WAIT_READS {
        if reference.elapsed(first.reference, counters.reference()) >= distance {
            return Window::Points(first, sample_point(counters, reference));
        }
    }
    Window::TimedOut
}

const fn window_gap_limit(reference: Reference, elapsed: u32) -> u32 {
    let base = reference.max_gap();
    let relative = elapsed / 1000;
    if relative > base { relative } else { base }
}

fn window_rate(reference: Reference, first: Point, last: Point) -> Option<u32> {
    let elapsed = reference.elapsed(first.reference, last.reference);
    let limit = window_gap_limit(reference, elapsed);
    if first.gap > limit || last.gap > limit || last.count == 0 {
        return None;
    }
    let change = first.count.checked_sub(last.count)?;
    if elapsed == 0 || change == 0 || change > u32::MAX / 2 {
        return None;
    }

    let divisor = u64::from(elapsed);
    let rate = (u64::from(change) * u64::from(reference.frequency()) + divisor / 2) / divisor;
    if rate < MIN_RATE {
        return None;
    }
    u32::try_from(rate).ok()
}

fn agreed_rate(rates: &mut [u32]) -> Option<u32> {
    rates.sort_unstable();
    rates
        .array_windows::<3>()
        .filter(|[low, median, high]| u64::from(high - low) * 1000 <= u64::from(*median))
        .min_by_key(|[low, _, high]| high - low)
        .map(|[_, median, _]| *median)
}

pub(crate) fn periodic_count(rate: u32) -> u32 {
    rate / TICK_HZ + u32::from(rate % TICK_HZ >= TICK_HZ / 2)
}

pub(crate) fn calibrate_with_reason(
    counters: &mut impl Counters,
    reference: Reference,
) -> Result<u32, Failure> {
    let mut rates = [0; ATTEMPTS];
    let mut valid = 0;
    let mut smallest_slow_gap = u32::MAX;
    let cap_limit = window_gap_limit(reference, reference.max_distance());

    for _ in 0..ATTEMPTS {
        counters.start_window();
        let window = sample_window(counters, reference);
        let still_running = counters.finish_window();
        let Window::Points(first, last) = window else {
            return Err(Failure::TimedOut);
        };
        let window_gap = first.gap.max(last.gap);
        if !still_running {
            if window_gap > cap_limit {
                smallest_slow_gap = smallest_slow_gap.min(window_gap);
            }
            continue;
        }

        let elapsed = reference.elapsed(first.reference, last.reference);
        if window_gap > window_gap_limit(reference, elapsed) {
            smallest_slow_gap = smallest_slow_gap.min(window_gap);
            continue;
        }

        if let Some(rate) = window_rate(reference, first, last)
            && let Some(slot) = rates.get_mut(valid)
        {
            *slot = rate;
            valid += 1;
            if let Some(agreed) = rates.get_mut(..valid).and_then(agreed_rate) {
                return Ok(agreed);
            }
        }
    }

    if valid < 3 && smallest_slow_gap < u32::MAX {
        Err(Failure::ReadsTooSlow {
            smallest_gap: smallest_slow_gap,
        })
    } else {
        Err(Failure::NoAgreement)
    }
}

#[cfg(test)]
fn calibrate(counters: &mut impl Counters, reference: Reference) -> Option<u32> {
    calibrate_with_reason(counters, reference).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pause {
        window: usize,
        read: usize,
        counts: u32,
    }

    struct FakeCounters<'a> {
        reference: Reference,
        time: u32,
        started: u32,
        step: u32,
        local_steps: &'a [u32],
        windows: usize,
        finished_windows: usize,
        reference_reads: usize,
        local_reads: usize,
        stops_in: usize,
        rejected_windows: usize,
        pause: Option<Pause>,
    }

    impl FakeCounters<'_> {
        fn new(reference: Reference) -> Self {
            Self {
                reference,
                time: reference.mask() - 40,
                started: 0,
                step: 10,
                local_steps: &[],
                windows: 0,
                finished_windows: 0,
                reference_reads: 0,
                local_reads: 0,
                stops_in: usize::MAX,
                rejected_windows: 0,
                pause: None,
            }
        }
    }

    impl Counters for FakeCounters<'_> {
        fn start_window(&mut self) {
            self.windows += 1;
            self.started = self.time;
            self.reference_reads = 0;
            self.local_reads = 0;
        }

        fn reference(&mut self) -> u32 {
            self.reference_reads += 1;
            if self.windows < self.stops_in {
                self.time += self.step;
            }
            if let Some(pause) = &self.pause
                && self.windows == pause.window
                && self.reference_reads == pause.read
            {
                self.time += pause.counts;
            }
            match self.reference {
                Reference::PowerManagement => self.time & self.reference.mask(),
                Reference::Pit => self.time.wrapping_neg() & self.reference.mask(),
            }
        }

        fn local_timer(&mut self) -> u32 {
            self.local_reads += 1;
            let local_step = self
                .local_steps
                .get(self.windows - 1)
                .copied()
                .unwrap_or(16);
            u32::MAX - (self.time - self.started) * local_step
        }

        fn finish_window(&mut self) -> bool {
            self.finished_windows += 1;
            if self.windows <= self.rejected_windows {
                return false;
            }
            match self.reference {
                Reference::PowerManagement => true,
                Reference::Pit => self.time - self.started < 65_536,
            }
        }
    }

    #[test]
    fn counters_wrap_in_both_directions() {
        assert_eq!(Reference::PowerManagement.elapsed(0xff_fffe, 2), 4);
        assert_eq!(Reference::PowerManagement.midpoint(0xff_fffe, 4), 0);
        assert_eq!(Reference::Pit.elapsed(1, 0xff_fd), 4);
        assert_eq!(Reference::Pit.midpoint(1, 4), 0xffff);

        for reference in [Reference::PowerManagement, Reference::Pit] {
            let mut counters = FakeCounters::new(reference);
            assert_eq!(
                calibrate(&mut counters, reference),
                Some(reference.frequency() * 16)
            );
            assert_eq!(counters.windows, 3);
        }
    }

    #[test]
    fn a_full_pit_round_during_a_window_discards_the_corrupted_rate() {
        let reference = Reference::Pit;
        let mut probe = FakeCounters::new(reference);
        probe.pause = Some(Pause {
            window: 1,
            read: 20,
            counts: 65_536,
        });
        probe.start_window();
        let Window::Points(first, last) = sample_window(&mut probe, reference) else {
            panic!("paused PIT window must still produce two points");
        };
        let corrupted = window_rate(reference, first, last).unwrap();
        assert_ne!(corrupted, reference.frequency() * 16);
        assert!(!probe.finish_window());

        let mut counters = FakeCounters::new(reference);
        counters.pause = Some(Pause {
            window: 2,
            read: 20,
            counts: 65_536,
        });
        assert_eq!(
            calibrate(&mut counters, reference),
            Some(reference.frequency() * 16)
        );
        assert_eq!(counters.windows, 4);
        assert_eq!(counters.finished_windows, 4);
    }

    #[test]
    fn agreeing_windows_do_not_count_when_the_reference_stopped() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.local_steps = &[20, 20, 20];
        counters.rejected_windows = 3;
        assert_eq!(
            calibrate(&mut counters, reference),
            Some(reference.frequency() * 16)
        );
        assert_eq!(counters.windows, 6);
    }

    #[test]
    fn a_running_reference_can_produce_an_isolated_valid_outlier() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.local_steps = &[16, 20, 16, 16];
        assert_eq!(
            calibrate(&mut counters, reference),
            Some(reference.frequency() * 16)
        );
        assert_eq!(counters.windows, 4);
        assert_eq!(counters.finished_windows, 4);
    }

    #[test]
    fn twelve_valid_disagreeing_windows_produce_no_rate() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.local_steps = &[16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27];
        assert_eq!(calibrate(&mut counters, reference), None);
        assert_eq!(counters.windows, 12);
        assert_eq!(counters.finished_windows, 12);
    }

    #[test]
    fn a_slow_reference_can_take_more_than_eight_thousand_reads() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.step = 1;
        assert_eq!(
            calibrate(&mut counters, reference),
            Some(reference.frequency() * 16)
        );
        assert!(counters.reference_reads > 8_000);
    }

    #[test]
    fn a_stopped_pit_ends_the_attempt_after_closing_its_window() {
        let reference = Reference::Pit;
        let mut counters = FakeCounters::new(reference);
        counters.stops_in = 2;
        assert_eq!(calibrate(&mut counters, reference), None);
        assert_eq!(counters.windows, 2);
        assert_eq!(counters.finished_windows, 2);
        assert_eq!(counters.reference_reads, 16 + 2_000_000);
    }

    #[test]
    fn a_jumping_reference_never_produces_a_valid_point() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.step = 2_000;
        assert_eq!(
            calibrate_with_reason(&mut counters, reference),
            Err(Failure::ReadsTooSlow {
                smallest_gap: 2_000
            })
        );
        assert_eq!(counters.windows, ATTEMPTS);
    }

    #[test]
    fn slow_pm_reads_succeed_with_longer_windows() {
        let reference = Reference::PowerManagement;
        let base_distance = reference.frequency().div_ceil(50);

        // 50 us (~179 counts) and 200 us (~716 counts) per read pair.
        for step in [179, 716] {
            let mut counters = FakeCounters::new(reference);
            counters.step = step;
            let expected_distance = 2000 * step;
            assert!(expected_distance > base_distance);

            let mut probe = FakeCounters::new(reference);
            probe.step = step;
            probe.start_window();
            let Window::Points(first, last) = sample_window(&mut probe, reference) else {
                panic!("slow PM window must produce two points");
            };
            let elapsed = reference.elapsed(first.reference, last.reference);
            assert!(elapsed >= expected_distance);

            assert_eq!(
                calibrate_with_reason(&mut counters, reference),
                Ok(reference.frequency() * 16)
            );
            assert_eq!(counters.windows, 3);
        }
    }

    #[test]
    fn slow_first_point_and_slower_last_point_respect_the_relative_limit() {
        let reference = Reference::PowerManagement;
        let first_gap = 180;
        let distance = reference.window_distance(first_gap);
        assert_eq!(distance, 360_000);

        // A slower last point within 2x of the first gap (<= elapsed / 1000) still succeeds.
        let first = Point {
            reference: 100,
            count: u32::MAX,
            gap: first_gap,
        };
        let slower_ok = Point {
            reference: 100 + distance,
            count: u32::MAX - distance * 16,
            gap: 350,
        };
        assert_eq!(
            window_rate(reference, first, slower_ok),
            Some(reference.frequency() * 16)
        );

        // A last point wider than elapsed / 1000 is rejected.
        let slower_bad = Point {
            gap: 361,
            ..slower_ok
        };
        assert_eq!(window_rate(reference, first, slower_bad), None);

        // End-to-end: every attempt sees a 180-count first point and a 400-count last point.
        struct AsymmetricCounters {
            time: u32,
            started: u32,
            reads: usize,
            in_last_point: bool,
        }
        impl Counters for AsymmetricCounters {
            fn start_window(&mut self) {
                self.started = self.time;
                self.reads = 0;
                self.in_last_point = false;
            }
            fn reference(&mut self) -> u32 {
                self.reads += 1;
                let step = if self.in_last_point { 400 } else { 180 };
                self.time = self.time.wrapping_add(step);
                if !self.in_last_point
                    && self.reads > POINT_SAMPLES * 2
                    && self.time.wrapping_sub(self.started) >= 360_000 + 300
                {
                    self.in_last_point = true;
                }
                self.time & Reference::PowerManagement.mask()
            }
            fn local_timer(&mut self) -> u32 {
                u32::MAX - self.time.wrapping_sub(self.started) * 16
            }
            fn finish_window(&mut self) -> bool {
                true
            }
        }
        let mut counters = AsymmetricCounters {
            time: 0,
            started: 0,
            reads: 0,
            in_last_point: false,
        };
        assert_eq!(
            calibrate_with_reason(&mut counters, reference),
            Err(Failure::ReadsTooSlow { smallest_gap: 400 })
        );
    }

    #[test]
    fn pit_window_caps_below_rollover_and_rejects_wider_gaps() {
        let reference = Reference::Pit;
        assert_eq!(reference.max_distance(), 53_693);

        // 50 counts (~42 us): 2000 * 50 would overflow the 16-bit PIT, so the
        // 45 ms cap keeps the window inside 65,536 counts and still succeeds.
        let mut within_cap = FakeCounters::new(reference);
        within_cap.step = 50;
        assert_eq!(
            calibrate_with_reason(&mut within_cap, reference),
            Ok(reference.frequency() * 16)
        );
        assert_eq!(within_cap.windows, 3);

        // 60 counts (~50 us): wider than 53,693 / 1000 = 53 counts at the cap.
        let mut above_cap = FakeCounters::new(reference);
        above_cap.step = 60;
        assert_eq!(
            calibrate_with_reason(&mut above_cap, reference),
            Err(Failure::ReadsTooSlow { smallest_gap: 60 })
        );
        assert_eq!(above_cap.windows, ATTEMPTS);
    }

    #[test]
    fn reports_specific_failure_reasons() {
        let mut stopped = FakeCounters::new(Reference::Pit);
        stopped.stops_in = 1;
        assert_eq!(
            calibrate_with_reason(&mut stopped, Reference::Pit),
            Err(Failure::TimedOut)
        );

        let mut disagreeing = FakeCounters::new(Reference::PowerManagement);
        disagreeing.local_steps = &[16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27];
        assert_eq!(
            calibrate_with_reason(&mut disagreeing, Reference::PowerManagement),
            Err(Failure::NoAgreement)
        );

        // Very slow PIT reads that push a window past the 16-bit rollover still
        // report slow reads rather than generic disagreement.
        let mut slow_pit = FakeCounters::new(Reference::Pit);
        slow_pit.step = 400;
        assert_eq!(
            calibrate_with_reason(&mut slow_pit, Reference::Pit),
            Err(Failure::ReadsTooSlow { smallest_gap: 400 })
        );
    }

    #[test]
    fn sample_point_pairs_the_count_with_the_middle_of_its_reference_reads() {
        for (reference, middle) in [
            (Reference::PowerManagement, 0xff_ffff - 25),
            (Reference::Pit, 26),
        ] {
            let mut counters = FakeCounters::new(reference);
            counters.start_window();
            assert_eq!(
                sample_point(&mut counters, reference),
                Point {
                    reference: middle,
                    count: u32::MAX - 160,
                    gap: 10,
                }
            );
        }
    }

    #[test]
    fn sample_point_discards_a_pause_between_reference_reads() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.start_window();

        counters.pause = Some(Pause {
            window: 1,
            read: 2,
            counts: 500,
        });
        let point = sample_point(&mut counters, reference);
        assert_eq!(point.gap, 10);
        assert_eq!(counters.reference_reads, 16);
        assert_eq!(counters.local_reads, 8);
    }

    #[test]
    fn rate_requires_valid_deltas_and_counts() {
        let reference = Reference::PowerManagement;
        let first = Point {
            reference: 100,
            count: u32::MAX,
            gap: 72,
        };
        let last = Point {
            reference: 200,
            count: u32::MAX - 16,
            gap: 72,
        };
        assert_eq!(window_rate(reference, first, last), Some(572_727));
        for bad in [
            Point { gap: 73, ..last },
            Point {
                reference: first.reference,
                ..last
            },
            Point {
                count: first.count,
                ..last
            },
            Point { count: 0, ..last },
            Point { count: 1, ..last },
            Point {
                count: u32::MAX - 10,
                ..last
            },
        ] {
            assert_eq!(window_rate(reference, first, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn rejects_gaps_at_either_point_for_each_reference() {
        for (reference, limit) in [(Reference::PowerManagement, 72), (Reference::Pit, 24)] {
            let (start, end) = match reference {
                Reference::PowerManagement => (100, 200),
                Reference::Pit => (200, 100),
            };
            let first = Point {
                reference: start,
                count: 500,
                gap: limit,
            };
            let last = Point {
                reference: end,
                count: 400,
                gap: limit,
            };
            assert_eq!(
                window_rate(reference, first, last),
                Some(reference.frequency())
            );
            assert_eq!(
                window_rate(
                    reference,
                    Point {
                        gap: limit + 1,
                        ..first
                    },
                    last
                ),
                None
            );
            assert_eq!(
                window_rate(
                    reference,
                    first,
                    Point {
                        gap: limit + 1,
                        ..last
                    }
                ),
                None
            );
        }
    }

    #[test]
    fn rejects_timer_expiry_and_a_count_that_increased() {
        let reference = Reference::PowerManagement;
        let first = Point {
            reference: 100,
            count: 16,
            gap: 0,
        };
        let last = Point {
            reference: 200,
            count: 0,
            gap: 0,
        };
        assert_eq!(window_rate(reference, first, last), None);
        assert_eq!(
            window_rate(reference, first, Point { count: 17, ..last }),
            None
        );
    }

    #[test]
    fn rejects_more_than_half_a_count_range_and_rates_above_u32() {
        let reference = Reference::PowerManagement;
        let first = Point {
            reference: 0,
            count: u32::MAX,
            gap: 0,
        };
        let last = Point {
            reference: 4_000_000,
            count: u32::MAX - u32::MAX / 2,
            gap: 0,
        };
        assert!(window_rate(reference, first, last).is_some());
        assert_eq!(
            window_rate(
                reference,
                first,
                Point {
                    count: last.count - 1,
                    ..last
                }
            ),
            None
        );
        let overflow = Point {
            reference: 1,
            count: u32::MAX - 2_000,
            gap: 0,
        };
        assert_eq!(window_rate(reference, first, overflow), None);
    }

    #[test]
    fn rounds_the_measured_rate_and_the_periodic_count() {
        let first = Point {
            reference: 100,
            count: 500,
            gap: 0,
        };
        let last = Point {
            reference: 200,
            count: 485,
            gap: 0,
        };
        assert_eq!(
            window_rate(Reference::PowerManagement, first, last),
            Some(536_932)
        );
        assert_eq!(periodic_count(500_049), 5_000);
        assert_eq!(periodic_count(500_050), 5_001);
        assert_eq!(periodic_count(u32::MAX), 42_949_673);
    }

    #[test]
    fn selects_the_median_of_the_closest_agreeing_triplet() {
        let mut rates = [60_050_000, 61_000_000, 60_000_000, 60_060_000, 59_000_000];
        assert_eq!(agreed_rate(&mut rates), Some(60_050_000));

        let mut rates = [500_000, 500_500, 501_000, 501_500];
        assert_eq!(agreed_rate(&mut rates), None);
        assert_eq!(agreed_rate(&mut rates[..2]), None);
    }

    #[test]
    fn applies_the_agreement_bound_before_choosing_the_closest_triplet() {
        let mut at_limit = [999_500, 1_000_000, 1_000_500];
        assert_eq!(agreed_rate(&mut at_limit), Some(1_000_000));

        let mut outside = [500_000, 500_250, 500_501];
        assert_eq!(agreed_rate(&mut outside), None);

        let mut clusters = [
            500_000, 500_250, 500_501, 62_500_000, 62_500_300, 62_500_600,
        ];
        assert_eq!(agreed_rate(&mut clusters), Some(62_500_300));
    }
}
