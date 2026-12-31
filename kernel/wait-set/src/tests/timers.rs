//! Timers beside objects in a set.

use super::*;

const NEVER: u64 = u64::MAX;

const fn timer(key: u64, due: u64, period: u64) -> Timer {
    Timer { key, due, period }
}

impl World {
    fn add_timer(&mut self, timer: Timer) -> u64 {
        add_timer(self, SET, timer).expect("room")
    }

    /// The timers that one scan at the time `now` reports: their keys and how often
    /// they were due.
    fn fire(&mut self, now: u64) -> Vec<(u64, u64)> {
        self.now = now;
        let (events, _) = self.scan_all(SET, 64);
        let events = events.into_iter().map(|found| match found.news {
            News::Due(times) => (found.key, times),
            News::Holds { .. } => panic!("no object was added"),
        });
        events.collect()
    }

    /// The deadline of the entry `number`.
    fn due(&mut self, number: u64) -> u64 {
        match self.set(SET).source(number) {
            Some(Source::Timer(timer)) => timer.due,
            _ => panic!("a timer that exists"),
        }
    }
}

#[test]
fn a_timer_with_one_time_is_due_once() {
    let mut world = World::with_set(4);
    let entry = world.add_timer(timer(1, 100, 0));
    assert_eq!(world.fire(99), []);
    assert_eq!(world.fire(100), [(1, 1)]);
    assert_eq!(world.fire(u64::MAX), []);
    assert_eq!(world.due(entry), NEVER);
    assert_eq!(world.set(SET).first_deadline(), None);

    assert!(change_timer(&mut world, (SET, entry), timer(2, 150, 0)));
    assert_eq!(world.fire(1000), [(2, 1)]);
}

#[test]
fn missed_times_are_one_report_and_the_grid_stays() {
    let mut world = World::with_set(4);
    let entry = world.add_timer(timer(1, 100, 10));
    assert_eq!(world.fire(100), [(1, 1)]);
    // Five and a half periods later.
    assert_eq!(world.fire(155), [(1, 5)]);
    assert_eq!(world.due(entry), 160);
    assert_eq!(world.fire(159), []);
    assert_eq!(world.fire(160), [(1, 1)]);
    assert_eq!(world.due(entry), 170);
    // No loop over the periods could end.
    assert_eq!(world.fire(1 << 63), [(1, ((1 << 63) - 170) / 10 + 1)]);
}

#[test]
fn a_time_that_does_not_fit_never_comes() {
    for (due, period, times) in [
        (0, NEVER, 1),
        (0, 1, NEVER),
        (100, NEVER, 1),
        (100, NEVER - 100, 1),
        (NEVER - 1, 1, 1),
        (NEVER - 20, 10, 2),
    ] {
        // The start of the last tick is all ones, and no time of a timer.
        for now in [NEVER - 1, NEVER] {
            let mut world = World::with_set(1);
            let entry = world.add_timer(timer(1, due, period));
            assert_eq!(world.fire(now), [(1, times)], "{due} {period} at {now}");
            assert_eq!(world.due(entry), NEVER);
            assert_eq!(world.fire(NEVER), []);
        }
    }

    // One step earlier the next time still fits.
    let mut world = World::with_set(1);
    let entry = world.add_timer(timer(1, 100, NEVER - 101));
    assert_eq!(world.fire(100), [(1, 1)]);
    assert_eq!(world.due(entry), NEVER - 1);
    assert_eq!(world.fire(NEVER), [(1, 1)]);

    // A clock at its last value has one time more than 64 bits can count.
    let mut world = World::with_set(1);
    world.add_timer(timer(1, 0, 1));
    assert_eq!(world.fire(NEVER), [(1, NEVER)]);
}

#[test]
fn only_an_earlier_first_deadline_wakes() {
    let mut world = World::with_set(8);
    let wakes = |world: &mut World, expected: bool| {
        assert_eq!(!core::mem::take(&mut world.woken).is_empty(), expected);
    };
    let never = world.add_timer(timer(0, NEVER, 0));
    wakes(&mut world, false);
    let first = world.add_timer(timer(1, 100, 0));
    wakes(&mut world, true);
    world.add_timer(timer(2, 100, 0));
    world.add_timer(timer(3, 200, 0));
    wakes(&mut world, false);

    assert!(change_timer(&mut world, (SET, first), timer(1, 300, 0)));
    wakes(&mut world, false);
    assert!(change_timer(&mut world, (SET, first), timer(1, 99, 0)));
    wakes(&mut world, true);
    assert!(change_timer(&mut world, (SET, never), timer(0, 0, 0)));
    wakes(&mut world, true);
    assert!(change_timer(&mut world, (SET, never), timer(0, NEVER, 0)));
    wakes(&mut world, false);
    assert!(!change_timer(&mut world, (SET, 5), timer(0, 0, 0)));
}

#[test]
fn a_timer_that_is_due_can_be_cancelled_before_its_report() {
    let mut world = World::with_set(4);
    let [gone, later, never, stays] = [1, 2, 3, 4].map(|key| world.add_timer(timer(key, 10, 5)));
    // The scan moves them all to the ready list and reports none.
    world.now = 50;
    Scan::start(&mut world, (SET, 50));
    assert!(world.set(SET).has_ready());
    assert_eq!(world.set(SET).first_deadline(), None);

    assert!(remove(&mut world, (SET, gone)));
    assert!(change_timer(&mut world, (SET, later), timer(2, 60, 5)));
    assert!(change_timer(&mut world, (SET, never), timer(3, NEVER, 5)));
    assert_eq!(world.fire(50), [(4, 9)]);
    assert_eq!(world.due(stays), 55);
    assert_eq!(world.fire(60), [(4, 2), (2, 1)]);
}

#[test]
fn a_move_to_the_list_is_a_look() {
    const TIMERS: u64 = 200;

    let mut world = World::with_set(MAX_CAPACITY);
    for key in 0..TIMERS {
        world.add_timer(timer(key, TIMERS - key, 1));
    }
    world.now = 1000;
    // The first scan can only move timers, and the second one moves the rest.
    let (events, looks) = world.scan_all(SET, 64);
    assert_eq!((events.len(), looks), (0, SCAN_LOOKS));
    assert_eq!(world.set(SET).first_deadline(), Some(129));

    let (events, looks) = world.scan_all(SET, 64);
    assert_eq!((events.len(), looks), (56, SCAN_LOOKS));
    let mut keys: Vec<u64> = events.iter().map(|found| found.key).collect();
    while keys.len() < 200 {
        let (events, looks) = world.scan_all(SET, 64);
        assert_eq!(looks, events.len());
        keys.extend(events.iter().map(|found| found.key));
    }
    // By deadline, and each one once.
    assert!(keys.into_iter().eq((0..TIMERS).rev()));
    assert_eq!(world.scan_all(SET, 64), (vec![], 0));
}

#[test]
fn neither_timers_nor_channels_hold_up_the_other() {
    let mut world = World::with_set(8);
    let object_entry = world.add(SET, reading(1)).expect("room");
    let timers = [1, 2].map(|key| world.add_timer(timer(key, 0, 1)));
    world.raise(object(1), 1);

    let mut order = Vec::new();
    for now in 1..=9 {
        world.now = now * 100;
        let (events, _) = world.scan_all(SET, 1);
        order.push(events[0].entry);
    }
    let turns = [object_entry, timers[0], timers[1]];
    assert_eq!(order, turns.repeat(3));
}

#[test]
fn a_closed_set_with_timers_comes_apart() {
    let mut world = World::with_set(200);
    for key in 0..100 {
        world.add_timer(timer(key, 1000 - key, 7));
        world.add(SET, reading(1)).expect("room");
    }
    world.now = 950;
    Scan::start(&mut world, (SET, 950));
    world.set(SET).close();
    assert_eq!(add_timer(&mut world, SET, timer(0, 0, 0)), None);
    for part in 0..4 {
        assert_eq!(take_apart(&mut world, SET, 64), part == 3);
    }
    assert!(world.watchers(object(1)).is_empty());
}

/// What a set should do, with one plain list of entries that is searched and sorted.
#[derive(Default)]
struct Model {
    entries: Vec<(u64, Source)>,
    ready: Vec<u64>,
}

impl Model {
    /// The deadline and the number of each timer.
    fn timers(&self) -> impl Iterator<Item = (u64, u64)> {
        self.entries
            .iter()
            .filter_map(|&(entry, source)| match source {
                Source::Timer(timer) => Some((timer.due, entry)),
                Source::Object(_) => None,
            })
    }

    /// The timers that can still pass and are not on the ready list, by deadline.
    fn waiting(&self) -> Vec<(u64, u64)> {
        let mut waiting: Vec<_> = self
            .timers()
            .filter(|&(due, entry)| due != NEVER && !self.ready.contains(&entry))
            .collect();
        waiting.sort_unstable();
        waiting
    }

    fn drop_entry(&mut self, entry: u64) {
        self.ready.retain(|&other| other != entry);
        self.entries.retain(|&(other, _)| other != entry);
    }

    fn scan(&mut self, (now, holds): (u64, &BTreeMap<u32, u32>), count: usize) -> Vec<Found> {
        let due: Vec<u64> = (self.waiting().into_iter())
            .filter(|&(due, _)| due <= now)
            .map(|(_, entry)| entry)
            .take(SCAN_LOOKS)
            .collect();
        let looks = SCAN_LOOKS - due.len();
        self.ready.extend(due);

        let mut events = Vec::new();
        for entry in self.ready.clone().into_iter().take(looks) {
            if events.len() == count {
                break;
            }
            self.ready.retain(|&other| other != entry);
            let slot = self.entries.iter_mut().find(|(other, _)| *other == entry);
            let (key, news) = match &mut slot.expect("a ready entry exists").1 {
                Source::Object(watch) => {
                    if holds.get(&watch.object.to_raw()) != Some(&1) {
                        continue;
                    }
                    self.ready.push(entry);
                    let news = News::Holds {
                        conditions: Conditions::READABLE,
                        value: watch.object.to_raw().into(),
                    };
                    (watch.key, news)
                }
                Source::Timer(timer) => (timer.key, News::Due(count_times(timer, now))),
            };
            events.push(Found { key, entry, news });
        }
        events
    }
}

/// Counts the times one by one, and leaves the next one.
fn count_times(timer: &mut Timer, now: u64) -> u64 {
    let mut times = 0;
    while timer.due <= now && timer.due != NEVER {
        times += 1;
        let next = timer.due.checked_add(timer.period);
        timer.due = next.filter(|_| timer.period > 0).unwrap_or(NEVER);
    }
    times
}

fn random_timer(state: &mut u64, now: u64) -> Timer {
    let due = match random(state, 8) {
        0 => NEVER,
        1 => 0,
        // Some of them have the same deadline.
        2 => now + 10,
        _ => now + u64::from(random(state, 400)),
    };
    let period = match random(state, 4) {
        0 => 0,
        1 => NEVER - u64::from(random(state, 2000)),
        _ => 1 + u64::from(random(state, 90)),
    };
    timer(random(state, 1000).into(), due, period)
}

#[test]
fn random_orders_with_timers_do_what_a_plain_list_does() {
    for (seed, capacity) in (1_u64..=40).zip([3, 20].into_iter().cycle()) {
        run_timers(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), capacity);
    }
}

/// These sets have more timers that are due than one scan can move.
#[test]
fn random_orders_in_a_large_set_do_too() {
    for seed in 41_u64..=60 {
        run_timers(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 400);
    }
}

fn run_timers(mut state: u64, capacity: u16) {
    const OBJECTS: u32 = 4;

    let state = &mut state;
    let mut world = World::with_set(capacity);
    let mut model = Model::default();
    let mut now = 1000;
    // A thread that waits without a deadline of its own parks until this time.
    let mut parked = None;
    for step in 0..2000 {
        let picked = random(state, 1000) as usize % model.entries.len().max(1);
        let picked = model.entries.get(picked).copied();
        // Large sets fill up first.
        let is_filling = step < usize::from(capacity) * 2;
        world.woken.clear();
        match random(state, 14) {
            0..=5 if is_filling || random(state, 2) == 0 => {
                let timer = random_timer(state, now);
                let first = model.waiting().first().map_or(NEVER, |&(due, _)| due);
                let entry = add_timer(&mut world, SET, timer);
                assert_eq!(entry.is_some(), model.entries.len() < capacity.into());
                let Some(entry) = entry else { continue };
                assert_eq!(!world.woken.is_empty(), timer.due < first);
                model.entries.push((entry, Source::Timer(timer)));
            }
            6 => {
                let watch = reading(random(state, OBJECTS));
                let Some(entry) = world.add(SET, watch) else {
                    continue;
                };
                model.entries.push((entry, Source::Object(watch)));
                if world.holds(watch).is_some() {
                    model.ready.push(entry);
                }
            }
            7 | 8 => {
                let Some((entry, Source::Timer(_))) = picked else {
                    continue;
                };
                let timer = random_timer(state, now);
                let first = model.waiting().first().map_or(NEVER, |&(due, _)| due);
                assert!(change_timer(&mut world, (SET, entry), timer));
                assert_eq!(!world.woken.is_empty(), timer.due < first);
                model.ready.retain(|&other| other != entry);
                let slot = model.entries.iter_mut().find(|(other, _)| *other == entry);
                slot.expect("a picked entry").1 = Source::Timer(timer);
            }
            9 => {
                let Some((entry, _)) = picked else { continue };
                assert!(remove(&mut world, (SET, entry)));
                assert!(!remove(&mut world, (SET, entry)));
                model.drop_entry(entry);
            }
            10 => {
                let number = random(state, OBJECTS);
                if random(state, 2) == 0 {
                    world.lower(object(number), 1);
                    continue;
                }
                // The entries of one object join the list with the latest one first.
                let is_news = !world
                    .holding
                    .get(&object(number).to_raw())
                    .is_some_and(|&b| b == 1);
                world.raise(object(number), 1);
                let joined = (model.entries.iter().rev())
                    .filter(|(entry, source)| {
                        is_news
                            && !model.ready.contains(entry)
                            && matches!(source, Source::Object(w) if w.object == object(number))
                    })
                    .map(|&(entry, _)| entry);
                let joined: Vec<u64> = joined.collect();
                model.ready.extend(joined);
            }
            11 => now += u64::from(random(state, 120)),
            _ => {
                let count = 1 + random(state, 64) as usize;
                let expected = model.scan((now, &world.holding), count);
                world.now = now;
                let (events, looks) = world.scan_all(SET, count);
                assert_eq!(events, expected);
                assert!(looks <= SCAN_LOOKS);
                if events.is_empty() && !world.set(SET).has_ready() {
                    parked = Some(world.set(SET).first_deadline().unwrap_or(NEVER));
                }
            }
        }

        if !world.woken.is_empty() {
            parked = None;
        }
        check(&mut world, &model);
        // A thread that is parked and that nothing wakes does not sleep past a timer,
        // also not past one that another thread has moved to the ready list.
        if let Some(parked) = parked {
            let first = model.timers().map(|(due, _)| due).min().unwrap_or(NEVER);
            assert!(parked <= first || parked <= now, "{parked} {first} {now}");
        }
    }
    world.set(SET).close();
    while !take_apart(&mut world, SET, 7) {}
}

fn check(world: &mut World, model: &Model) {
    let set = world.set(SET);
    let waiting = model.waiting();
    assert_eq!(set.first_deadline(), waiting.first().map(|&(due, _)| due));
    assert_eq!(set.has_ready(), !model.ready.is_empty());
    let mut in_heap: Vec<u64> = (set.timers.iter()).map(|&at| set.number_at(at)).collect();
    in_heap.sort_unstable();
    let mut expected: Vec<u64> = waiting.into_iter().map(|(_, entry)| entry).collect();
    expected.sort_unstable();
    assert_eq!(in_heap, expected);
    for &(entry, source) in &model.entries {
        assert_eq!(set.source(entry), Some(source));
    }
}
