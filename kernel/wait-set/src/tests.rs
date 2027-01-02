use std::collections::BTreeMap;

use abi::Handle;

use super::*;
use abi::conditions::Conditions;

mod timers;

const OWNER: ObjectId = ObjectId::from_raw(1);
const OTHER: ObjectId = ObjectId::from_raw(2);
const SET: ObjectId = ObjectId::from_raw(10);

/// Sets and objects in maps. The conditions of an object are what a look finds.
#[derive(Default)]
struct World {
    sets: BTreeMap<u32, Set>,
    watchers: BTreeMap<u32, Watchers>,
    holding: BTreeMap<u32, u32>,
    woken: Vec<ObjectId>,
    /// The time of every scan.
    now: u64,
}

impl Store for World {
    fn set(&mut self, id: ObjectId) -> &mut Set {
        self.sets.get_mut(&id.to_raw()).expect("a set that exists")
    }

    fn watchers(&mut self, id: ObjectId) -> &mut Watchers {
        self.watchers.entry(id.to_raw()).or_default()
    }

    fn wake(&mut self, id: ObjectId) {
        self.woken.push(id);
    }
}

impl World {
    fn with_set(capacity: u16) -> Self {
        let mut world = Self::default();
        world.make((SET, OWNER), capacity);
        world
    }

    fn make(&mut self, (id, owner): (ObjectId, ObjectId), capacity: u16) {
        let set = Set::new(owner, capacity).expect("room");
        self.sets.insert(id.to_raw(), set);
    }

    fn holds(&self, watch: Watch) -> Option<Conditions> {
        let holding = self.holding.get(&watch.object.to_raw()).copied()?;
        Conditions::from_bits(watch.conditions?.bits() & holding)
    }

    /// The same with the value of an event, which is the number of the object here.
    fn look(&mut self, watch: Watch) -> Option<(Conditions, u64)> {
        let conditions = self.holds(watch)?;
        Some((conditions, watch.object.to_raw().into()))
    }

    fn add(&mut self, id: ObjectId, watch: Watch) -> Option<u64> {
        let holds = self.holds(watch).is_some();
        add(self, id, (watch, holds))
    }

    /// Makes `bits` hold at `object`, and signals those that did not before.
    fn raise(&mut self, object: ObjectId, bits: u32) {
        let holding = self.holding.entry(object.to_raw()).or_default();
        let new = Conditions::from_bits(bits & !*holding);
        *holding |= bits;
        if let Some(new) = new {
            signal(self, object, new);
        }
    }

    fn lower(&mut self, object: ObjectId, bits: u32) {
        *self.holding.entry(object.to_raw()).or_default() &= !bits;
    }

    /// One scan of the set `id` for `count` events, and how many looks it took.
    fn scan_all(&mut self, id: ObjectId, count: usize) -> (Vec<Found>, usize) {
        let mut events = Vec::new();
        let now = self.now;
        let mut scan = Scan::start(self, (id, now));
        while events.len() < count {
            let Some(found) = scan.find(self, Self::look) else {
                break;
            };
            events.push(found);
            scan.report(self);
        }
        (events, scan.looks)
    }

    /// The same for a set without timers: the numbers of the entries, and their
    /// conditions.
    fn scan(&mut self, id: ObjectId, count: usize) -> (Vec<(u64, u32)>, usize) {
        let (events, looks) = self.scan_all(id, count);
        let events = events.into_iter().map(|found| match found.news {
            News::Holds { conditions, .. } => (found.entry, conditions.bits()),
            News::Due(_) => panic!("no timer was added"),
        });
        (events.collect(), looks)
    }

    fn entries(&mut self, id: ObjectId, count: usize) -> Vec<u64> {
        let (events, _) = self.scan(id, count);
        events.into_iter().map(|(entry, _)| entry).collect()
    }

    fn watched(&mut self, object: ObjectId) -> usize {
        count(self, OWNER, object).total
    }
}

const fn object(number: u32) -> ObjectId {
    ObjectId::from_raw(100 + number)
}

/// Watches the object `number` through a handle of the same number.
fn reading(number: u32) -> Watch {
    Watch {
        handle: Handle::from_raw(number),
        object: object(number),
        key: u64::from(number),
        conditions: Some(Conditions::READABLE),
        is_once: false,
        is_polled: false,
    }
}

#[test]
fn an_entry_has_64_bytes_and_the_memory_comes_with_the_set() {
    let mut world = World::with_set(MAX_CAPACITY);
    for number in 0..u32::from(MAX_CAPACITY) {
        assert!(!world.set(SET).is_full());
        assert!(world.add(SET, reading(number)).is_some());
    }
    assert!(world.set(SET).is_full());
    assert_eq!(world.add(SET, reading(5000)), None);
    assert!(world.watchers(object(5000)).is_empty());
}

#[test]
fn a_number_never_comes_twice() {
    let mut world = World::with_set(3);
    let mut numbers = Vec::new();
    for _ in 0..200 {
        let first = world.add(SET, reading(1)).expect("room");
        let second = world.add(SET, reading(2)).expect("room");
        assert!(remove(&mut world, (SET, first)));
        assert!(!remove(&mut world, (SET, first)));
        let third = world.add(SET, reading(3)).expect("room");
        assert!(world.set(SET).source(first).is_none());
        assert!(remove(&mut world, (SET, second)));
        assert!(remove(&mut world, (SET, third)));
        numbers.extend([first, second, third]);
    }

    assert!(numbers.iter().all(|&number| number > 0));
    let count = numbers.len();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), count);
    for wrong in [0, 1, 1023, u64::MAX] {
        assert!(!remove(&mut world, (SET, wrong)), "{wrong}");
    }
}

#[test]
fn the_ready_ones_take_turns() {
    let mut world = World::with_set(8);
    let entries = [1, 2, 3].map(|number| world.add(SET, reading(number)).expect("room"));
    for number in [1, 2, 3] {
        world.raise(object(number), 1);
    }

    let [first, second, third] = entries;
    for _ in 0..3 {
        assert_eq!(world.entries(SET, 1), [first]);
        assert_eq!(world.entries(SET, 1), [second]);
        assert_eq!(world.entries(SET, 1), [third]);
    }
    assert_eq!(world.entries(SET, 64), entries);
    assert_eq!(world.entries(SET, 2), [first, second]);
    assert_eq!(world.entries(SET, 2), [third, first]);
}

#[test]
fn a_scan_looks_only_at_what_changed() {
    for others in [7, 63, 899] {
        let mut world = World::with_set(MAX_CAPACITY);
        for number in 0..others {
            world.add(SET, reading(number)).expect("room");
        }
        let last = world.add(SET, reading(5000)).expect("room");
        world.raise(object(5000), 1);
        assert_eq!(world.scan(SET, 64), (vec![(last, 1)], 1));
        world.lower(object(5000), 1);
        assert_eq!(world.scan(SET, 64), (vec![], 1));
        assert_eq!(world.scan(SET, 64), (vec![], 0));
    }
}

#[test]
fn a_scan_stops_after_its_looks_and_the_next_one_goes_on() {
    let mut world = World::with_set(MAX_CAPACITY);
    for number in 0..=300 {
        world.add(SET, reading(number)).expect("room");
        world.raise(object(number), 1);
    }
    for number in 0..300 {
        world.lower(object(number), 1);
    }

    for looks in [SCAN_LOOKS, SCAN_LOOKS] {
        assert_eq!(world.scan(SET, 64), (vec![], looks));
        assert!(world.set(SET).has_ready());
    }
    let (events, looks) = world.scan(SET, 64);
    assert_eq!((events.len(), looks), (1, 301 - 2 * SCAN_LOOKS));
}

#[test]
fn once_pauses_until_a_change() {
    let mut world = World::with_set(4);
    let watch = Watch {
        is_once: true,
        ..reading(1)
    };
    let entry = world.add(SET, watch).expect("room");
    world.raise(object(1), 1);
    assert_eq!(world.entries(SET, 64), [entry]);
    world.lower(object(1), 1);
    world.raise(object(1), 1);
    assert_eq!(world.scan(SET, 64), (vec![], 0));

    // The condition became true before the change.
    world.woken.clear();
    assert!(change(&mut world, (SET, entry), (watch, true)));
    assert_eq!(world.woken, [SET]);
    assert_eq!(world.entries(SET, 64), [entry]);
}

#[test]
fn a_paused_entry_hears_nothing_and_a_change_replaces_its_conditions() {
    let mut world = World::with_set(4);
    let paused = Watch {
        conditions: None,
        ..reading(1)
    };
    let entry = world.add(SET, paused).expect("room");
    world.raise(object(1), 1);
    assert!(world.woken.is_empty());
    assert!(!world.set(SET).has_ready());

    let writing = Watch {
        conditions: Some(Conditions::WRITABLE),
        key: 7,
        ..reading(1)
    };
    assert!(change(&mut world, (SET, entry), (writing, false)));
    world.lower(object(1), 1);
    world.raise(object(1), 1);
    assert!(!world.set(SET).has_ready());
    world.raise(object(1), 2);
    let mut scan = Scan::start(&mut world, (SET, 0));
    let found = scan.find(&mut world, World::look);
    assert_eq!(
        found,
        Some(Found {
            key: 7,
            entry,
            news: News::Holds {
                conditions: Conditions::WRITABLE,
                value: object(1).to_raw().into(),
            }
        })
    );

    // It was not reported, so it is still there, until a change pauses it.
    assert!(world.set(SET).has_ready());
    assert!(change(&mut world, (SET, entry), (paused, true)));
    assert!(!world.set(SET).has_ready());
}

#[test]
fn a_polled_entry_is_looked_at_once_in_each_scan() {
    let mut world = World::with_set(4);
    let device = Watch {
        is_polled: true,
        ..reading(1)
    };
    let entry = world.add(SET, device).expect("room");
    assert_eq!(world.woken, [SET], "a parked thread has to start looking");
    for _ in 0..3 {
        assert_eq!(world.scan(SET, 64), (vec![], 1));
        assert!(!world.set(SET).has_ready());
        assert!(world.set(SET).has_polled());
    }

    world.holding.insert(object(1).to_raw(), 1);
    assert_eq!(world.scan(SET, 64), (vec![(entry, 1)], 1));
    world.lower(object(1), 1);
    assert_eq!(world.scan(SET, 64), (vec![], 1));
    assert!(world.set(SET).has_polled());

    let paused = Watch {
        conditions: None,
        ..device
    };
    assert!(change(&mut world, (SET, entry), (paused, false)));
    assert!(!world.set(SET).has_polled());
    assert_eq!(world.scan(SET, 64), (vec![], 0));
}

#[test]
fn an_entry_goes_with_its_handle_and_its_owner() {
    let other_set = ObjectId::from_raw(11);
    let mut world = World::with_set(8);
    world.make((other_set, OTHER), 8);
    let second_handle = Watch {
        handle: Handle::from_raw(99),
        ..reading(1)
    };
    let gone = [reading(1), reading(1)].map(|watch| world.add(SET, watch).expect("room"));
    let stays = world.add(SET, second_handle).expect("room");
    let others = world.add(other_set, reading(1)).expect("room");
    assert_eq!(
        count(&mut world, OWNER, object(1)),
        WatcherCount { owner: 3, total: 4 }
    );
    assert_eq!(
        count(&mut world, OTHER, object(1)),
        WatcherCount { owner: 1, total: 4 }
    );

    forget(&mut world, OWNER, (Handle::from_raw(1), object(1)));
    assert!(gone.iter().all(|&n| world.set(SET).source(n).is_none()));
    world.raise(object(1), 1);
    assert_eq!(world.entries(SET, 64), [stays]);
    assert_eq!(world.entries(other_set, 64), [others]);
}

#[test]
fn the_only_entry_of_an_object_names_its_set() {
    let other_set = ObjectId::from_raw(11);
    let mut world = World::with_set(4);
    world.make((other_set, OWNER), 4);
    let paused = Watch {
        conditions: None,
        ..reading(1)
    };

    for set in [SET, other_set] {
        assert_eq!(world.watchers(object(1)).first_set(), None);
        let entry = world.add(set, paused).expect("room");
        assert_eq!(world.watchers(object(1)).first_set(), Some(set));
        assert!(remove(&mut world, (set, entry)));
    }
    assert_eq!(world.watchers(object(1)).first_set(), None);
}

#[test]
fn a_closed_set_hears_nothing_and_comes_apart_in_parts() {
    let mut world = World::with_set(200);
    for number in 0..200 {
        world.add(SET, reading(number % 60)).expect("room");
    }
    world.woken.clear();
    world.set(SET).close();
    world.raise(object(3), 1);
    assert!(world.woken.is_empty());
    assert_eq!(world.add(SET, reading(3)), None);

    let mut left = 200;
    for part in [64, 64, 64, 8] {
        // A handle closes in between. Its entries free their slots.
        forget(&mut world, OWNER, (Handle::from_raw(left), object(left)));
        let is_last = left == part;
        assert_eq!(take_apart(&mut world, SET, 64), is_last);
        left -= part;
        let watched: usize = (0..60).map(|number| world.watched(object(number))).sum();
        assert!(watched <= left as usize);
    }
    assert!((0..60).all(|number| world.watchers(object(number)).is_empty()));
    assert!(take_apart(&mut world, SET, 64), "a set without entries");
}

/// The next number of a fixed random sequence, below `limit`.
fn random(state: &mut u64, limit: u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    u32::try_from((*state >> 16) % u64::from(limit)).expect("below a u32")
}

/// What a set should do, with plain lists that are searched from the front.
struct Model {
    id: ObjectId,
    owner: ObjectId,
    capacity: usize,
    entries: Vec<(u64, Watch)>,
    ready: Vec<u64>,
    polled: Vec<u64>,
}

impl Model {
    fn unqueue(&mut self, entry: u64) {
        self.ready.retain(|&other| other != entry);
        self.polled.retain(|&other| other != entry);
    }

    fn arm(&mut self, (entry, watch, holds): (u64, Watch, bool)) {
        self.unqueue(entry);
        if watch.conditions.is_some() && holds {
            self.ready.push(entry);
        } else if watch.conditions.is_some() && watch.is_polled {
            self.polled.push(entry);
        }
    }

    fn drop_entry(&mut self, entry: u64) {
        self.unqueue(entry);
        self.entries.retain(|&(other, _)| other != entry);
    }

    fn scan(&mut self, holding: &BTreeMap<u32, u32>, count: usize) -> Vec<(u64, u32)> {
        let polled = core::mem::take(&mut self.polled);
        self.ready.extend(polled);
        let mut events = Vec::new();
        for entry in self.ready.clone().into_iter().take(SCAN_LOOKS) {
            if events.len() == count {
                break;
            }
            self.unqueue(entry);
            let watch = self.entries.iter_mut().find(|(other, _)| *other == entry);
            let (_, watch) = watch.expect("a ready entry exists");
            let bits = holding.get(&watch.object.to_raw()).copied().unwrap_or(0)
                & watch.conditions.map_or(0, Conditions::bits);
            if bits == 0 {
                if watch.is_polled {
                    self.polled.push(entry);
                }
                continue;
            }
            events.push((entry, bits));
            if watch.is_once {
                watch.conditions = None;
            } else {
                self.ready.push(entry);
            }
        }
        events
    }
}

const OBJECTS: u32 = 6;

fn random_watch(state: &mut u64, handle: u32) -> Watch {
    // Each object has two handles, and the last object gives no signals.
    let number = handle % OBJECTS;
    Watch {
        handle: Handle::from_raw(handle),
        object: object(number),
        key: u64::from(random(state, 1000)),
        conditions: Conditions::from_bits(random(state, 16)),
        is_once: random(state, 3) == 0,
        is_polled: number == OBJECTS - 1,
    }
}

#[test]
fn random_orders_do_what_plain_lists_do() {
    for seed in 1_u64..=60 {
        run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    }
}

#[expect(clippy::too_many_lines, reason = "one arm for each operation")]
fn run(mut state: u64) {
    let state = &mut state;
    let mut world = World::default();
    let mut models: Vec<Model> = [(20, OWNER, 5), (21, OWNER, 40), (22, OTHER, 200)]
        .map(|(id, owner, capacity)| {
            let id = ObjectId::from_raw(id);
            world.make((id, owner), capacity);
            Model {
                id,
                owner,
                capacity: capacity.into(),
                entries: Vec::new(),
                ready: Vec::new(),
                polled: Vec::new(),
            }
        })
        .into();

    for _ in 0..1500 {
        let at = random(state, 3) as usize;
        let model = &mut models[at];
        let picked = random(state, 200) as usize;
        let picked = model.entries.get(picked % model.entries.len().max(1));
        let picked = picked.copied();
        match random(state, 12) {
            0..=3 => {
                let handle = random(state, 2 * OBJECTS);
                let watch = random_watch(state, handle);
                let holds = world.holds(watch).is_some();
                let entry = world.add(model.id, watch);
                assert_eq!(entry.is_some(), model.entries.len() < model.capacity);
                if let Some(entry) = entry {
                    assert!(model.entries.iter().all(|&(other, _)| other != entry));
                    model.entries.push((entry, watch));
                    model.arm((entry, watch, holds));
                }
            }
            4 => {
                let Some((entry, old)) = picked else { continue };
                let watch = random_watch(state, old.handle.to_raw());
                let holds = world.holds(watch).is_some();
                assert!(change(&mut world, (model.id, entry), (watch, holds)));
                let slot = model.entries.iter_mut().find(|(other, _)| *other == entry);
                slot.expect("a picked entry").1 = watch;
                model.arm((entry, watch, holds));
            }
            5 => {
                let Some((entry, _)) = picked else { continue };
                assert!(remove(&mut world, (model.id, entry)));
                assert!(!remove(&mut world, (model.id, entry)));
                model.drop_entry(entry);
            }
            6 => {
                let handle = random(state, 2 * OBJECTS);
                let owner = model.owner;
                forget(
                    &mut world,
                    owner,
                    (Handle::from_raw(handle), object(handle % OBJECTS)),
                );
                for model in models.iter_mut().filter(|model| model.owner == owner) {
                    let gone: Vec<u64> = (model.entries.iter())
                        .filter(|(_, watch)| watch.handle.to_raw() == handle)
                        .map(|&(entry, _)| entry)
                        .collect();
                    gone.into_iter().for_each(|entry| model.drop_entry(entry));
                }
            }
            7 | 8 => {
                let number = random(state, OBJECTS);
                let bits = random(state, 16);
                let id = object(number);
                world.woken.clear();
                if number == OBJECTS - 1 {
                    world.holding.insert(id.to_raw(), bits);
                    continue;
                }
                let new = bits & !world.holding.get(&id.to_raw()).copied().unwrap_or(0);
                world.raise(id, bits);

                // The entries of one set join its list in the order of the object.
                for model in &mut models {
                    let mut joined: Vec<u64> = Vec::new();
                    let set = world.set(model.id);
                    let mut place = set.last_ready();
                    while let Some(at) = place {
                        let entry = set.number_at(at);
                        if model.ready.contains(&entry) {
                            break;
                        }
                        joined.insert(0, entry);
                        place = set.entry(at).and_then(|entry| entry.before);
                    }
                    let mut expected: Vec<u64> = (model.entries.iter())
                        .filter(|(entry, watch)| {
                            watch.object == id
                                && watch.conditions.is_some_and(|w| w.bits() & new != 0)
                                && !model.ready.contains(entry)
                        })
                        .map(|&(entry, _)| entry)
                        .collect();
                    let mut sorted = joined.clone();
                    sorted.sort_unstable();
                    expected.sort_unstable();
                    assert_eq!(sorted, expected);
                    assert_eq!(world.woken.contains(&model.id), !joined.is_empty());
                    model.ready.extend(joined);
                }
            }
            9 => world.lower(object(random(state, OBJECTS)), random(state, 16)),
            _ => {
                let count = 1 + random(state, 6) as usize;
                let expected = model.scan(&world.holding, count);
                let (events, _) = world.scan(model.id, count);
                assert_eq!(events, expected);
            }
        }

        for model in &models {
            let set = world.set(model.id);
            assert_eq!(set.has_ready(), !model.ready.is_empty());
            assert_eq!(set.has_polled(), !model.polled.is_empty());
            assert_eq!(set.is_full(), model.entries.len() == model.capacity);
            for &(entry, watch) in &model.entries {
                assert_eq!(set.source(entry), Some(Source::Object(watch)));
            }
        }
        for number in 0..OBJECTS {
            for owner in [OWNER, OTHER] {
                let expected = models
                    .iter()
                    .filter(|model| model.owner == owner)
                    .flat_map(|model| &model.entries)
                    .filter(|(_, watch)| watch.object == object(number))
                    .count();
                assert_eq!(count(&mut world, owner, object(number)).owner, expected);
            }
        }
    }

    for model in &models {
        world.set(model.id).close();
        while !take_apart(&mut world, model.id, 7) {}
    }
    assert!((0..OBJECTS).all(|number| world.watchers(object(number)).is_empty()));
}

#[test]
fn backing_sizes_match_prepaid_capacity_through_close() {
    for capacity in [1, 16, MAX_CAPACITY] {
        let mut world = World::with_set(capacity);
        let expected = Set::allocation_sizes(capacity);
        assert_eq!(world.set(SET).backing_sizes(), expected);

        let watch = Watch {
            handle: Handle::from_raw(1),
            object: ObjectId::from_raw(20),
            key: 1,
            conditions: Some(Conditions::READABLE),
            is_once: false,
            is_polled: false,
        };
        let entry = world.add(SET, watch).unwrap();
        assert_eq!(world.set(SET).backing_sizes(), expected);

        if capacity > 1 {
            let timer = add_timer(
                &mut world,
                SET,
                Timer {
                    key: 2,
                    due: 100,
                    period: 0,
                },
            )
            .unwrap();
            assert_eq!(world.set(SET).backing_sizes(), expected);
            assert!(remove(&mut world, (SET, timer)));
        }

        world.set(SET).close();
        assert_eq!(world.set(SET).backing_sizes(), expected);
        while !take_apart(&mut world, SET, 1) {
            assert_eq!(world.set(SET).backing_sizes(), expected);
        }
        assert_eq!(world.set(SET).backing_sizes(), expected);
        assert_eq!(world.set(SET).source(entry), None);
    }
}

#[test]
fn count_tracks_total_across_owners_paused_and_closed() {
    let mut world = World::with_set(4);
    let target = object(1);
    let paused = Watch {
        conditions: None,
        ..reading(1)
    };
    for index in 0..(MAX_OBJECT_WATCHERS / 4) {
        let set_id = ObjectId::from_raw(10 + u32::try_from(index).unwrap());
        let owner = ObjectId::from_raw(500 + u32::try_from(index).unwrap());
        world.make((set_id, owner), 4);
        for slot in 0..4 {
            let watch = if slot == 0 { paused } else { reading(1) };
            assert!(world.add(set_id, watch).is_some());
        }
        if index == 0 {
            world.set(set_id).close();
        }
    }
    let fresh = ObjectId::from_raw(999);
    assert_eq!(
        count(&mut world, fresh, target),
        WatcherCount {
            owner: 0,
            total: MAX_OBJECT_WATCHERS
        }
    );
}
