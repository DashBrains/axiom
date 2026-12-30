//! Rate measurement and selection using injected counter samples.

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
    let distance = reference.frequency().div_ceil(50);
    for _ in 0..MAX_WAIT_READS {
        if reference.elapsed(first.reference, counters.reference()) >= distance {
            return Window::Points(first, sample_point(counters, reference));
        }
    }
    Window::TimedOut
}

fn window_rate(reference: Reference, first: Point, last: Point) -> Option<u32> {
    if first.gap > reference.max_gap() || last.gap > reference.max_gap() || last.count == 0 {
        return None;
    }
    let elapsed = reference.elapsed(first.reference, last.reference);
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
    let [low, median, high] = rates
        .array_windows::<3>()
        .min_by_key(|[low, _, high]| high - low)?;
    let spread = u64::from(high - low);
    (spread * 1000 <= u64::from(*median)).then_some(*median)
}

pub(crate) fn calibrate(counters: &mut impl Counters, reference: Reference) -> Option<u32> {
    let mut rates = [0; ATTEMPTS];
    let mut valid = 0;
    for _ in 0..ATTEMPTS {
        counters.start_window();
        let window = sample_window(counters, reference);
        let still_running = counters.finish_window();
        let Window::Points(first, last) = window else {
            return None;
        };
        if !still_running {
            continue;
        }

        if let Some(rate) = window_rate(reference, first, last) {
            *rates.get_mut(valid)? = rate;
            valid += 1;
            if let Some(rate) = agreed_rate(rates.get_mut(..valid)?) {
                return Some(rate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeCounters {
        reference: Reference,
        time: u32,
        started: u32,
        step: u32,
        local_step: u32,
        windows: usize,
        stops_in: usize,
        invalid_window: usize,
    }

    impl FakeCounters {
        fn new(reference: Reference) -> Self {
            Self {
                reference,
                time: reference.mask() - 40,
                started: 0,
                step: 10,
                local_step: 16,
                windows: 0,
                stops_in: usize::MAX,
                invalid_window: usize::MAX,
            }
        }
    }

    impl Counters for FakeCounters {
        fn start_window(&mut self) {
            self.windows += 1;
            self.started = self.time;
        }

        fn reference(&mut self) -> u32 {
            if self.windows < self.stops_in {
                self.time += self.step;
            }
            match self.reference {
                Reference::PowerManagement => self.time & self.reference.mask(),
                Reference::Pit => self.time.wrapping_neg() & self.reference.mask(),
            }
        }

        fn local_timer(&mut self) -> u32 {
            u32::MAX - (self.time - self.started) * self.local_step
        }

        fn finish_window(&mut self) -> bool {
            self.windows != self.invalid_window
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
    fn isolated_disturbed_windows_do_not_supply_a_rate() {
        let reference = Reference::Pit;
        let mut counters = FakeCounters::new(reference);
        counters.invalid_window = 2;
        assert_eq!(
            calibrate(&mut counters, reference),
            Some(reference.frequency() * 16)
        );
        assert_eq!(counters.windows, 4);
    }

    #[test]
    fn a_stopped_reference_ends_the_attempt_immediately() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.stops_in = 2;
        assert_eq!(calibrate(&mut counters, reference), None);
        assert_eq!(counters.windows, 2);
    }

    #[test]
    fn a_jumping_reference_never_produces_a_valid_point() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.step = 1000;
        assert_eq!(calibrate(&mut counters, reference), None);
        assert_eq!(counters.windows, ATTEMPTS);
    }

    #[test]
    fn sample_point_discards_a_pause_between_reference_reads() {
        let reference = Reference::PowerManagement;
        let mut counters = FakeCounters::new(reference);
        counters.start_window();

        struct Paused(FakeCounters, usize);
        impl Counters for Paused {
            fn start_window(&mut self) {}
            fn reference(&mut self) -> u32 {
                self.1 += 1;
                if self.1 == 2 {
                    self.0.time += 500;
                }
                self.0.reference()
            }
            fn local_timer(&mut self) -> u32 {
                self.0.local_timer()
            }
            fn finish_window(&mut self) -> bool {
                true
            }
        }

        let point = sample_point(&mut Paused(counters, 0), reference);
        assert_eq!(point.gap, 10);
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
                count: u32::MAX - 1,
                ..last
            },
        ] {
            assert_eq!(window_rate(reference, first, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn selects_the_median_of_the_closest_agreeing_triplet() {
        let mut rates = [60_050_000, 61_000_000, 60_000_000, 60_060_000, 59_000_000];
        assert_eq!(agreed_rate(&mut rates), Some(60_050_000));

        let mut rates = [500_000, 500_500, 501_000, 501_500];
        assert_eq!(agreed_rate(&mut rates), None);
        assert_eq!(agreed_rate(&mut rates[..2]), None);
    }
}
