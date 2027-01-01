use super::*;

const BASE: u64 = 0x10_0000;
/// Pages in the address space of the tests.
const PAGES: u64 = 64;

fn span(first: u64, pages: u64) -> Span {
    Span::new(BASE + first * PAGE_SIZE, pages * PAGE_SIZE).expect("a valid span")
}

fn table() -> MappingTable<u32> {
    MappingTable::new(span(0, PAGES))
}

fn show(object: u32, offset_pages: u64) -> Mapping<u32> {
    Mapping {
        object,
        offset: offset_pages * PAGE_SIZE,
        permissions: Permissions::READ,
        maximum: Permissions::READ_WRITE,
    }
}

fn map(table: &mut MappingTable<u32>, at: Span, object: u32) -> Result<(), Refusal> {
    let region = Region {
        span: at,
        usage: Usage::Mapped(show(object, 0)),
    };
    table.begin_map(region, Placement::InFree)?;
    table.finish_map(at);
    Ok(())
}

/// Unmaps `at` and returns the objects given back, in order.
fn unmap(
    table: &mut MappingTable<u32>,
    at: Span,
    afterward: Afterward,
) -> Result<Vec<u32>, Refusal> {
    table.begin_unmap(at)?;
    let objects = core::iter::from_fn(|| table.take_object(at)).collect();
    table.finish_unmap(at, afterward);
    Ok(objects)
}

/// Gives `at` the permissions, and returns the objects of the mappings that
/// it split.
fn protect(
    table: &mut MappingTable<u32>,
    at: Span,
    permissions: Permissions,
) -> Result<[Option<u32>; 2], Refusal> {
    let split = table.check_protect(at, permissions)?;
    table.begin_protect(at, permissions)?;
    table.finish_protect(at, permissions);
    Ok(split)
}

fn region(table: &MappingTable<u32>, page: u64) -> Region<u32> {
    table
        .region(BASE + page * PAGE_SIZE)
        .expect("a settled region")
}

#[test]
fn growth_prices_the_installed_capacity() {
    let mut table = table();
    for page in 0..5 {
        let before = table.backing_bytes();
        let mut charged = 0;
        table
            .reserve_with(span(page, 1), |growth| {
                charged = growth.bytes();
                growth.allocate()
            })
            .expect("reserve");
        assert_eq!(table.backing_bytes() - before, charged);
        match page {
            0 | 4 => assert_eq!(charged, 4 * size_of::<Entry<u32>>()),
            _ => assert_eq!(charged, 0),
        }
    }
}

#[test]
fn growth_owner_can_refuse_and_retry_the_same_reservation() {
    let mut table = table();
    let attempted = table.reserve_with(span(0, 1), |growth| {
        growth.allocate_with(|bytes, _| {
            assert_eq!(bytes, 4 * size_of::<Entry<u32>>());
            false
        })
    });
    assert_eq!(attempted, Err(Refusal::OutOfMemory));
    assert_eq!(table.ranges(), 0);
    assert_eq!(table.backing_bytes(), 0);

    table
        .reserve_with(span(0, 1), |growth| {
            growth.allocate_with(|bytes, allocate| {
                assert_eq!(bytes, 4 * size_of::<Entry<u32>>());
                allocate()
            })
        })
        .expect("retry the same reservation");
    assert_eq!(table.ranges(), 1);
}

#[test]
fn refused_growth_leaves_all_ranges_and_capacity_unchanged() {
    fn refuse(growth: Growth<'_, u32>) -> Result<Grown<'_>, Refusal> {
        assert!(growth.bytes() > 0);
        Err(Refusal::OutOfMemory)
    }

    let mut table = table();
    map(&mut table, span(0, 3), 1).expect("map");
    for page in [5, 7, 9] {
        table
            .reserve(span(page, 1))
            .expect("fill the initial capacity");
    }
    let snapshot = |table: &MappingTable<u32>| {
        let ranges = (0..PAGES)
            .map(|page| region(table, page))
            .collect::<Vec<_>>();
        (ranges, table.backing_bytes(), table.changes)
    };
    let before = snapshot(&table);

    let free = span(4, 1);
    assert_eq!(table.reserve_with(free, refuse), Err(Refusal::OutOfMemory));
    assert_eq!(snapshot(&table), before);

    let new = Region {
        span: free,
        usage: Usage::Mapped(show(2, 0)),
    };
    assert_eq!(
        table.begin_map_with((new, Placement::InFree), refuse),
        Err(Refusal::OutOfMemory)
    );
    assert_eq!(snapshot(&table), before);

    let interior = span(1, 1);
    assert_eq!(
        table.check_unmap_with(interior, refuse),
        Err(Refusal::OutOfMemory)
    );
    assert_eq!(snapshot(&table), before);

    assert_eq!(
        table.begin_protect_with((interior, Permissions::READ_WRITE), refuse),
        Err(Refusal::OutOfMemory)
    );
    assert_eq!(snapshot(&table), before);
}

#[test]
fn a_span_is_whole_pages_that_do_not_wrap() {
    assert_eq!(Span::new(BASE, 0), None);
    assert_eq!(Span::new(BASE + 1, PAGE_SIZE), None);
    assert_eq!(Span::new(BASE, PAGE_SIZE + 1), None);
    assert_eq!(Span::new(u64::MAX - PAGE_SIZE + 1, PAGE_SIZE), None);
    assert_eq!(Span::new(PAGE_SIZE, u64::MAX - PAGE_SIZE + 1), None);

    let whole = span(2, 3);
    assert_eq!(whole.length(), 3 * PAGE_SIZE);
    assert!(whole.contains(span(4, 1)) && !whole.contains(span(4, 2)));
    assert!(whole.overlaps(span(4, 2)) && !whole.overlaps(span(5, 1)));
}

#[test]
fn an_empty_table_is_one_free_region() {
    let table = table();

    assert_eq!(
        region(&table, 7),
        Region {
            span: span(0, PAGES),
            usage: Usage::Free
        }
    );
    assert_eq!(table.region(BASE - 1), Err(Refusal::OutsideLimits));
    assert_eq!(
        table.region(BASE + PAGES * PAGE_SIZE),
        Err(Refusal::OutsideLimits)
    );
    assert_eq!((table.ranges(), table.mapped_bytes()), (0, 0));
}

#[test]
fn a_region_is_the_whole_range_around_an_address() {
    let mut table = table();
    map(&mut table, span(4, 4), 1).expect("map");
    table.reserve(span(10, 2)).expect("reserve");

    assert_eq!(region(&table, 0).span, span(0, 4));
    assert_eq!(region(&table, 9).span, span(8, 2));
    assert_eq!(region(&table, 12).span, span(12, PAGES - 12));
    assert_eq!(
        region(&table, 11),
        Region {
            span: span(10, 2),
            usage: Usage::Reserved
        }
    );
    assert_eq!(
        table.region(BASE + 8 * PAGE_SIZE - 1),
        Ok(Region {
            span: span(4, 4),
            usage: Usage::Mapped(show(1, 0))
        })
    );
}

#[test]
fn a_mapping_never_overlaps_anything() {
    let mut table = table();
    map(&mut table, span(4, 4), 1).expect("map");
    table.reserve(span(12, 4)).expect("reserve");

    for (first, pages) in [
        (4, 4),
        (3, 2),
        (7, 2),
        (5, 1),
        (0, 32),
        (11, 2),
        (15, 1),
        (13, 1),
    ] {
        let at = span(first, pages);
        assert_eq!(map(&mut table, at, 2), Err(Refusal::AlreadyExists));
        assert_eq!(table.reserve(at), Err(Refusal::AlreadyExists));
    }
    assert_eq!(table.ranges(), 2);

    map(&mut table, span(8, 4), 2).expect("exactly between them");
    assert_eq!(table.ranges(), 3, "neighbours are not merged");
}

#[test]
fn a_mapping_in_reserved_ranges_needs_every_page_reserved() {
    let mut table = table();
    table.reserve(span(4, 4)).expect("reserve");
    table.reserve(span(8, 4)).expect("reserve");
    map(&mut table, span(12, 1), 1).expect("map");
    let inside = |at, object| Region {
        span: at,
        usage: Usage::Mapped(show(object, 0)),
    };

    for (at, refusal) in [
        (span(3, 2), Refusal::NotFound),
        (span(0, 1), Refusal::NotFound),
        (span(12, 1), Refusal::AlreadyExists),
        (span(11, 2), Refusal::AlreadyExists),
        // With a hole after the mapping, and one before the reservations.
        (span(12, 2), Refusal::AlreadyExists),
        (span(4, 20), Refusal::AlreadyExists),
        (span(0, 13), Refusal::AlreadyExists),
    ] {
        assert_eq!(
            table.begin_map(inside(at, 2), Placement::InReserved),
            Err(refusal),
            "{at:?}"
        );
    }

    let across = span(6, 4);
    table
        .begin_map(inside(across, 2), Placement::InReserved)
        .expect("across two reservations");
    table.finish_map(across);
    assert_eq!(region(&table, 5).span, span(4, 2));
    assert_eq!(region(&table, 6).usage, Usage::Mapped(show(2, 0)));
    assert_eq!(region(&table, 11).span, span(10, 2));
    assert_eq!(region(&table, 11).usage, Usage::Reserved);

    let middle = span(10, 1);
    table
        .begin_map(inside(middle, 3), Placement::InReserved)
        .expect("at the front of a reservation");
    table.finish_map(middle);
    assert_eq!(region(&table, 11).span, span(11, 1));
}

#[test]
fn the_kernel_chooses_the_lowest_free_range() {
    let mut table = table();
    assert_eq!(table.find_free(PAGE_SIZE), Some(span(0, 1)));

    table.reserve(span(0, 2)).expect("reserve");
    map(&mut table, span(3, 5), 1).expect("map");
    assert_eq!(table.find_free(PAGE_SIZE), Some(span(2, 1)));
    assert_eq!(table.find_free(2 * PAGE_SIZE), Some(span(8, 2)));
    assert_eq!(
        table.find_free((PAGES - 8) * PAGE_SIZE),
        Some(span(8, PAGES - 8))
    );
    assert_eq!(table.find_free((PAGES - 7) * PAGE_SIZE), None);
    assert_eq!(table.find_free(u64::MAX - PAGE_SIZE + 1), None);
}

#[test]
fn an_unmap_splits_what_it_cuts() {
    let mut table = table();
    map(&mut table, span(4, 8), 1).expect("map");

    assert_eq!(
        table.check_unmap(span(6, 2)),
        Ok([Some(1), Some(1)]),
        "both ends need a reference"
    );
    assert_eq!(table.check_unmap(span(4, 8)), Ok([None, None]));
    assert_eq!(unmap(&mut table, span(6, 2), Afterward::Free), Ok(vec![1]));

    assert_eq!(region(&table, 5).span, span(4, 2));
    assert_eq!(region(&table, 7).usage, Usage::Free);
    let tail = region(&table, 8);
    assert_eq!(tail.span, span(8, 4));
    assert_eq!(tail.usage, Usage::Mapped(show(1, 4)), "the offset moves");
}

#[test]
fn a_protect_in_the_middle_changes_only_the_middle() {
    let mut table = table();
    map(&mut table, span(4, 8), 1).expect("map");

    assert_eq!(
        protect(&mut table, span(6, 2), Permissions::READ_WRITE),
        Ok([Some(1), Some(1)]),
        "both ends need a reference"
    );
    let writable = Mapping {
        permissions: Permissions::READ_WRITE,
        ..show(1, 2)
    };
    for (page, at, mapping) in [
        (5, span(4, 2), show(1, 0)),
        (6, span(6, 2), writable),
        (8, span(8, 4), show(1, 4)),
    ] {
        let usage = Usage::Mapped(mapping);
        assert_eq!(region(&table, page), Region { span: at, usage });
    }

    assert_eq!(
        protect(&mut table, span(4, 8), Permissions::NONE),
        Ok([None, None])
    );
    assert_eq!(table.ranges(), 3, "neighbours are not merged");
    assert_eq!(table.mapped_bytes(), 8 * PAGE_SIZE);
}

#[test]
fn a_protect_needs_every_page_mapped_and_allowed() {
    let mut table = table();
    map(&mut table, span(0, 2), 1).expect("map");
    table.reserve(span(2, 2)).expect("reserve");
    map(&mut table, span(4, 2), 2).expect("map");
    let read_only = Mapping {
        maximum: Permissions::READ,
        ..show(3, 0)
    };
    let last = Region {
        span: span(6, 2),
        usage: Usage::Mapped(read_only),
    };
    table.begin_map(last, Placement::InFree).expect("map");
    table.finish_map(span(6, 2));

    let write = Permissions::READ_WRITE;
    for (at, refusal) in [
        (span(2, 1), Refusal::NotFound),
        (span(1, 2), Refusal::NotFound),
        (span(0, 6), Refusal::NotFound),
        (span(20, 1), Refusal::NotFound),
        // Above the maximum too, but the free page counts first.
        (span(6, 3), Refusal::NotFound),
        (span(6, 2), Refusal::AboveMaximum),
        (span(5, 2), Refusal::AboveMaximum),
    ] {
        assert_eq!(protect(&mut table, at, write), Err(refusal), "{at:?}");
    }
    assert_eq!(table.ranges(), 4);
    assert_eq!(region(&table, 5).usage, Usage::Mapped(show(2, 0)));

    assert_eq!(
        protect(&mut table, span(5, 2), Permissions::READ),
        Ok([Some(2), Some(3)])
    );
}

#[test]
fn a_protect_in_progress_shows_what_each_part_was() {
    let mut table = table();
    map(&mut table, span(4, 4), 1).expect("map");
    map(&mut table, span(8, 4), 2).expect("map");
    let at = span(6, 4);
    table
        .begin_protect(at, Permissions::READ_WRITE)
        .expect("begin");

    let parts = |within| table.changing_mappings(within).collect::<Vec<_>>();
    let all = [(span(6, 2), show(1, 2)), (span(8, 2), show(2, 0))];
    assert_eq!(parts(at), all);
    assert_eq!(parts(span(0, PAGES)), all, "nothing beside the change");
    assert_eq!(parts(span(9, 1)), [(span(9, 1), show(2, 1))]);
    assert_eq!(
        table.check_protect(span(5, 2), Permissions::READ),
        Err(Refusal::Changing)
    );

    table.finish_protect(at, Permissions::READ_WRITE);
    assert!(!table.is_changing(span(0, PAGES)));
    assert_eq!(table.changing_mappings(at).count(), 0);
}

#[test]
fn an_unfinished_protect_keeps_its_room() {
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 8) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);
    map(&mut table, span(0, 3), 0).expect("map");
    for index in 1..most - 2 {
        table.reserve(span(2 + 2 * index, 1)).expect("reserve");
    }

    let write = Permissions::READ_WRITE;
    table.begin_protect(span(1, 1), write).expect("begin");
    assert_eq!(table.ranges(), MAX_RANGES);
    assert_eq!(table.reserve(span(3, 1)), Err(Refusal::OutOfMemory));
    table.finish_protect(span(1, 1), write);
    assert_eq!(
        protect(&mut table, span(4, 1), write),
        Err(Refusal::NotFound)
    );
    assert_eq!(
        protect(&mut table, span(0, 3), Permissions::READ),
        Ok([None, None]),
        "whole ranges need no room"
    );
}

#[test]
fn a_full_table_refuses_a_protect_that_splits() {
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 8) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);
    map(&mut table, span(0, 3), 0).expect("map");
    for index in 1..most - 1 {
        table.reserve(span(2 + 2 * index, 1)).expect("reserve");
    }

    let write = Permissions::READ_WRITE;
    assert_eq!(
        protect(&mut table, span(1, 1), write),
        Err(Refusal::OutOfMemory)
    );
    assert_eq!(region(&table, 1).span, span(0, 3));
    assert_eq!(table.ranges(), MAX_RANGES - 1);
    protect(&mut table, span(0, 1), write).expect("one more range");
}

#[test]
fn an_unmap_covers_any_mix_but_no_free_page() {
    let mut table = table();
    map(&mut table, span(0, 2), 1).expect("map");
    table.reserve(span(2, 2)).expect("reserve");
    map(&mut table, span(4, 2), 2).expect("map");
    map(&mut table, span(7, 1), 3).expect("map");

    for hole in [span(4, 4), span(6, 1), span(5, 2), span(7, 2)] {
        assert_eq!(
            unmap(&mut table, hole, Afterward::Free),
            Err(Refusal::NotFound)
        );
    }
    assert_eq!(table.ranges(), 4);

    assert_eq!(
        unmap(&mut table, span(1, 4), Afterward::Reserved),
        Ok(vec![1, 2])
    );
    assert_eq!(
        region(&table, 3),
        Region {
            span: span(1, 4),
            usage: Usage::Reserved
        }
    );
    assert_eq!(region(&table, 0).span, span(0, 1));
    assert_eq!(region(&table, 5).usage, Usage::Mapped(show(2, 1)));
}

#[test]
fn a_range_in_change_answers_changing() {
    let mut table = table();
    let at = span(4, 4);
    let new = Region {
        span: at,
        usage: Usage::Mapped(show(1, 0)),
    };
    table.begin_map(new, Placement::InFree).expect("begin");
    assert!(table.is_changing(at));

    assert_eq!(table.region(BASE + 5 * PAGE_SIZE), Err(Refusal::Changing));
    assert_eq!(map(&mut table, span(7, 2), 2), Err(Refusal::Changing));
    assert_eq!(table.reserve(at), Err(Refusal::Changing));
    assert_eq!(table.check_unmap(span(4, 1)), Err(Refusal::Changing));
    assert_eq!(
        table.find_free(8 * PAGE_SIZE),
        Some(span(8, 8)),
        "the range is not free"
    );
    map(&mut table, span(8, 1), 3).expect("beside it");

    table.finish_map(at);
    assert!(!table.is_changing(span(0, PAGES)));
    table.begin_unmap(span(5, 1)).expect("begin");
    assert!(table.is_changing(span(5, 1)));
    assert!(!table.is_changing(span(4, 1)) && !table.is_changing(span(6, 2)));
    assert_eq!(region(&table, 4).span, span(4, 1));
    assert_eq!(table.region(BASE + 5 * PAGE_SIZE), Err(Refusal::Changing));
    assert_eq!(table.take_object(span(5, 1)), Some(1));
    assert_eq!(table.region(BASE + 5 * PAGE_SIZE), Err(Refusal::Changing));
    assert_eq!(table.take_object(span(5, 1)), None);
    table.finish_unmap(span(5, 1), Afterward::Free);
    assert_eq!(region(&table, 5).usage, Usage::Free);
}

#[test]
fn a_full_table_refuses_and_stays_as_it_was() {
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 8) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);
    // One range of 3 pages, then ranges of one page with gaps.
    map(&mut table, span(0, 3), 0).expect("map");
    for index in 1..most {
        map(&mut table, span(2 + 2 * index, 1), 1).expect("map");
    }
    assert_eq!(table.ranges(), MAX_RANGES);

    let free = span(3, 1);
    assert_eq!(map(&mut table, free, 2), Err(Refusal::OutOfMemory));
    assert_eq!(table.reserve(free), Err(Refusal::OutOfMemory));
    assert_eq!(
        unmap(&mut table, span(1, 1), Afterward::Free),
        Err(Refusal::OutOfMemory)
    );
    assert_eq!(region(&table, 1).span, span(0, 3));
    assert_eq!(table.ranges(), MAX_RANGES);

    unmap(&mut table, span(4, 1), Afterward::Free).expect("a whole range");
    map(&mut table, free, 2).expect("room for one again");
}

#[test]
fn every_mapping_is_listed_with_its_mark() {
    let mut table = table();
    map(&mut table, span(1, 4), 1).expect("map");
    table.reserve(span(5, 2)).expect("reserve");
    map(&mut table, span(8, 2), 2).expect("map");
    table.begin_unmap(span(2, 1)).expect("begin");

    let moved = |pages| Mapping {
        offset: pages * PAGE_SIZE,
        ..show(1, 0)
    };
    let listed: Vec<_> = table.mappings().collect();
    assert_eq!(
        listed,
        [
            (span(1, 1), show(1, 0), false),
            (span(2, 1), moved(1), true),
            (span(3, 2), moved(2), false),
            (span(8, 2), show(2, 0), false),
        ]
    );
    let within = |at| -> Vec<_> {
        table
            .mappings_in(at)
            .map(|mapping| mapping.offset)
            .collect()
    };
    assert_eq!(within(span(2, 2)), [PAGE_SIZE, 2 * PAGE_SIZE]);
    assert!(within(span(5, 3)).is_empty());

    assert_eq!(table.take_object(span(2, 1)), Some(1));
    assert_eq!(table.mappings().count(), 3, "without the one that has gone");
}

#[test]
fn teardown_gives_back_every_reference() {
    let mut table = table();
    map(&mut table, span(0, 4), 1).expect("map");
    table.reserve(span(5, 1)).expect("reserve");
    map(&mut table, span(8, 1), 2).expect("map");
    unmap(&mut table, span(1, 1), Afterward::Free).expect("unmap");

    let objects: Vec<u32> = table.into_objects().collect();
    assert_eq!(objects, [1, 1, 2]);
}

#[test]
fn a_range_outside_the_limits_is_refused() {
    let mut table = table();
    let end = BASE + PAGES * PAGE_SIZE;
    for (start, pages) in [
        (0, 1),
        (BASE - PAGE_SIZE, 1),
        (BASE - PAGE_SIZE, 2),
        (end - PAGE_SIZE, 2),
        (end, 1),
        (BASE - PAGE_SIZE, PAGES + 2),
    ] {
        let at = Span::new(start, pages * PAGE_SIZE).expect("a valid span");
        assert_eq!(table.reserve(at), Err(Refusal::OutsideLimits), "{at:?}");
        for placement in [Placement::InFree, Placement::InReserved] {
            assert_eq!(table.check_map(at, placement), Err(Refusal::OutsideLimits));
        }
        assert_eq!(table.check_unmap(at), Err(Refusal::NotFound));
    }
    assert_eq!(table.ranges(), 0);

    map(&mut table, span(0, 1), 1).expect("the first page");
    map(&mut table, span(PAGES - 1, 1), 1).expect("the last page");
    let between = PAGES - 2;
    assert_eq!(
        table.find_free(between * PAGE_SIZE),
        Some(span(1, between)),
        "a chosen range lies inside the limits"
    );
    assert_eq!(table.find_free((between + 1) * PAGE_SIZE), None);
}

#[test]
fn mapped_bytes_counts_mappings_and_no_reservation() {
    let mut table = table();
    map(&mut table, span(0, 3), 1).expect("map");
    table.reserve(span(3, 7)).expect("reserve");
    map(&mut table, span(12, 5), 2).expect("map");
    assert_eq!(table.mapped_bytes(), 8 * PAGE_SIZE);

    unmap(&mut table, span(1, 1), Afterward::Reserved).expect("unmap");
    assert_eq!(table.mapped_bytes(), 7 * PAGE_SIZE);
}

#[test]
fn a_change_marks_exactly_its_range() {
    let mut table = table();
    // Three ranges of 2, 5, and 3 pages.
    map(&mut table, span(4, 2), 1).expect("map");
    table.reserve(span(6, 5)).expect("reserve");
    map(&mut table, span(11, 3), 2).expect("map");

    let at = span(5, 8);
    table.begin_unmap(at).expect("begin");
    for page in 0..PAGES {
        assert_eq!(
            table.is_changing(span(page, 1)),
            (5..13).contains(&page),
            "page {page}"
        );
    }
    assert!(table.is_changing(span(0, 6)) && table.is_changing(span(12, 9)));
    assert!(!table.is_changing(span(0, 5)) && !table.is_changing(span(13, 9)));
}

#[test]
fn two_changes_leave_the_pages_between_them_alone() {
    let mut table = table();
    map(&mut table, span(4, 2), 1).expect("map");
    map(&mut table, span(8, 2), 2).expect("map");
    map(&mut table, span(12, 2), 3).expect("map");

    table.begin_unmap(span(4, 2)).expect("the first change");
    table.begin_unmap(span(12, 2)).expect("the second change");
    assert!(table.is_changing(span(4, 2)) && table.is_changing(span(12, 2)));
    assert!(!table.is_changing(span(6, 6)));
    assert_eq!(region(&table, 8).usage, Usage::Mapped(show(2, 0)));

    assert_eq!(table.take_object(span(4, 2)), Some(1));
    table.finish_unmap(span(4, 2), Afterward::Free);
    assert!(!table.is_changing(span(0, 12)));
    assert!(table.is_changing(span(12, 2)), "the other change goes on");
}

#[test]
fn a_mark_tells_what_the_range_allows_after_the_change() {
    let mut table = table();
    let at = |page| BASE + page * PAGE_SIZE;
    assert_eq!(table.change_at(at(2)), None);

    let new = Region {
        span: span(2, 4),
        usage: Usage::Mapped(Mapping {
            permissions: Permissions::READ_WRITE,
            ..show(7, 0)
        }),
    };
    table.begin_map(new, Placement::InFree).expect("begin");
    let map = table.change_at(at(2)).expect("the map");
    assert_eq!(map.permissions, Permissions::READ_WRITE);
    assert_eq!(table.change_at(at(6) - 1), Some(map), "the last byte");
    assert_eq!(
        (table.change_at(at(1)), table.change_at(at(6))),
        (None, None)
    );
    table.finish_map(span(2, 4));
    assert_eq!(table.change_at(at(2)), None);

    table
        .begin_protect(span(3, 1), Permissions::READ)
        .expect("begin");
    let protect = table.change_at(at(3)).expect("the protect");
    assert_eq!(protect.permissions, Permissions::READ);
    assert_eq!(
        (table.change_at(at(2)), table.change_at(at(4))),
        (None, None)
    );
    table.finish_protect(span(3, 1), Permissions::READ);

    table.begin_unmap(span(3, 1)).expect("begin");
    let unmap = table.change_at(at(3)).expect("the unmap");
    assert_eq!(unmap.permissions, Permissions::NONE);
    assert!(map.id != protect.id && protect.id != unmap.id);
    assert_ne!(map.id, unmap.id, "a change between them hides nothing");
}

#[test]
fn an_object_is_taken_only_from_a_changing_range() {
    let mut table = table();
    map(&mut table, span(4, 2), 1).expect("map");
    map(&mut table, span(6, 2), 2).expect("map");
    table.begin_unmap(span(6, 2)).expect("begin");

    assert_eq!(table.take_object(span(4, 2)), None);
    assert_eq!(
        table.take_object(span(4, 4)),
        Some(2),
        "the mapping beside it keeps its object"
    );
    assert_eq!(table.take_object(span(4, 4)), None);
    assert_eq!(region(&table, 4).usage, Usage::Mapped(show(1, 0)));
}

#[test]
fn a_split_inside_one_reservation_needs_room_for_two_ranges() {
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 8) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);
    table.reserve(span(0, 3)).expect("reserve");
    for index in 1..most - 1 {
        table.reserve(span(2 + 2 * index, 1)).expect("reserve");
    }
    assert_eq!(table.ranges(), MAX_RANGES - 1);

    assert_eq!(
        table.check_map(span(1, 1), Placement::InReserved),
        Err(Refusal::OutOfMemory),
        "it would exceed MAX_RANGES"
    );
    assert_eq!(table.check_unmap(span(1, 1)), Err(Refusal::OutOfMemory));
    assert_eq!(table.ranges(), MAX_RANGES - 1);

    let front = Region {
        span: span(0, 1),
        usage: Usage::Mapped(show(1, 0)),
    };
    table
        .begin_map(front, Placement::InReserved)
        .expect("one more range at its front");
    assert_eq!(table.ranges(), MAX_RANGES);
}

#[test]
fn a_change_that_adds_no_range_needs_no_memory() {
    let mut table = table();
    map(&mut table, span(0, 2), 1).expect("map");
    table.reserve(span(2, 2)).expect("reserve");
    table.reserve(span(4, 2)).expect("reserve");
    table.reserve(span(6, 2)).expect("reserve");
    table.entries.shrink_to_fit();
    let full = table.entries.capacity();
    assert_eq!(full, table.ranges(), "there is no room for another range");

    unmap(&mut table, span(0, 2), Afterward::Reserved).expect("one whole range");
    unmap(&mut table, span(0, 4), Afterward::Reserved).expect("two whole ranges");
    let whole = Region {
        span: span(4, 2),
        usage: Usage::Mapped(show(2, 0)),
    };
    table
        .begin_map(whole, Placement::InReserved)
        .expect("a whole reservation");
    table.finish_map(span(4, 2));
    unmap(&mut table, span(0, 8), Afterward::Free).expect("everything");
    assert_eq!(table.entries.capacity(), full);
}

#[test]
fn table_crosses_old_limit_and_caps_at_new_limit() {
    const OLD_LIMIT: usize = 256;
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 8) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::<u32>::new(limits);
    let mut steps = Vec::new();

    for index in 0..most {
        let before = table.backing_bytes();
        table
            .reserve_with(span(2 * index, 1), |growth| {
                let alloc = growth.allocation_bytes();
                let replaced = growth.replaced_bytes();
                assert_eq!(replaced, before);
                assert_eq!(alloc - replaced, growth.bytes());
                steps.push(alloc / size_of::<Entry<u32>>());
                growth.allocate()
            })
            .expect("reserve within MAX_RANGES");
        assert_eq!(table.ranges(), usize::try_from(index + 1).expect("index"));
    }

    assert_eq!(steps, [4, 8, 16, 32, 64, 128, 256, 512, 1024]);
    assert!(table.ranges() > OLD_LIMIT);
    assert_eq!(table.ranges(), MAX_RANGES);
    assert_eq!(table.backing_bytes(), MAX_RANGES * size_of::<Entry<u32>>());
    assert_eq!(table.reserve(span(2 * most, 1)), Err(Refusal::OutOfMemory));
    assert_eq!(table.ranges(), MAX_RANGES);
}

#[test]
fn whole_window_unmap_at_full_table_needs_no_memory() {
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 16) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);

    // Map 3 pages and split into 3 adjacent ranges, then fill to MAX_RANGES.
    map(&mut table, span(0, 3), 1).expect("map window");
    protect(&mut table, span(1, 1), Permissions::READ).expect("split window into 3");
    assert_eq!(table.ranges(), 3);
    for index in 3..most {
        let at = span(4 + 2 * index, 1);
        table.reserve(at).expect("fill table");
    }
    assert_eq!(table.ranges(), MAX_RANGES);
    let full_bytes = table.backing_bytes();

    // A split unmap at full table is refused without allocating or changing state.
    assert_eq!(
        table.check_unmap_with(span(0, 2), |_| panic!("split at full cap cannot grow")),
        Ok([None, None]),
        "unmapping two whole adjacent ranges inside the window needs no split"
    );
    map(&mut table, span(6, 3), 2).expect_err("table is full");
    fn refuse(_: Growth<'_, u32>) -> Result<Grown<'_>, Refusal> {
        panic!("whole-range unmap must not allocate")
    }
    table
        .check_unmap_with(span(0, 3), refuse)
        .expect("whole 3-range window needs no memory");
    table.begin_unmap(span(0, 3)).expect("begin whole window");
    assert_eq!(table.take_object(span(0, 3)), Some(1));
    assert_eq!(table.take_object(span(0, 3)), Some(1));
    assert_eq!(table.take_object(span(0, 3)), Some(1));
    assert_eq!(table.take_object(span(0, 3)), None);
    table.finish_unmap(span(0, 3), Afterward::Free);
    assert_eq!(table.ranges(), MAX_RANGES - 3);
    assert_eq!(table.backing_bytes(), full_bytes);
}

#[test]
fn a_full_table_asks_for_the_room_of_a_replacement() {
    let most = u64::try_from(MAX_RANGES).expect("a small number");
    let limits = Span::new(BASE, (2 * most + 16) * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);
    for at in [span(0, 3), span(3, 1), span(4, 3)] {
        table.reserve(at).expect("adjacent reservations");
    }
    for index in 3..most {
        table.reserve(span(2 + 2 * index, 1)).expect("fill table");
    }
    assert_eq!(table.ranges(), MAX_RANGES);

    // The mapping cuts two reservations and takes the place of the middle. The
    // table ends with as many ranges, but holds two more in between.
    let mut granted = 0;
    let region = Region {
        span: span(1, 5),
        usage: Usage::Mapped(show(1, 0)),
    };
    table
        .begin_map_with((region, Placement::InReserved), |growth| {
            granted = growth.allocation_bytes();
            growth.allocate()
        })
        .expect("map over three reservations");
    assert_eq!(table.ranges(), MAX_RANGES);
    assert_eq!(
        table.backing_bytes(),
        granted,
        "the table grew without its owner"
    );
}

#[test]
fn failed_growth_across_old_limit_leaves_table_unchanged() {
    let limits = Span::new(BASE, 2048 * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::<u32>::new(limits);
    for index in 0..256_u64 {
        table.reserve(span(2 * index, 1)).expect("fill old limit");
    }
    let before_bytes = table.backing_bytes();
    assert_eq!(table.ranges(), 256);

    assert_eq!(
        table.reserve_with(span(512, 1), |growth| {
            assert_eq!(growth.replaced_bytes(), before_bytes);
            assert_eq!(growth.allocation_bytes(), 512 * size_of::<Entry<u32>>());
            Err(Refusal::OutOfMemory)
        }),
        Err(Refusal::OutOfMemory)
    );
    assert_eq!(table.ranges(), 256);
    assert_eq!(table.backing_bytes(), before_bytes);
    assert_eq!(region(&table, 512).usage, Usage::Free);
    assert_eq!(region(&table, 510).usage, Usage::Reserved);
}

/// Leaves room for exactly `spare` more ranges.
fn leave_room(table: &mut MappingTable<u32>, spare: usize) {
    table.entries.shrink_to_fit();
    table.entries.reserve_exact(spare);
}

#[test]
fn a_change_has_its_room_before_it_begins() {
    let maps = [
        (span(20, 1), Placement::InFree),
        (span(5, 1), Placement::InReserved),
        (span(4, 1), Placement::InReserved),
        (span(6, 4), Placement::InReserved),
    ];
    for (at, placement) in maps {
        for spare in 0..3 {
            let mut table = table();
            table.reserve(span(4, 4)).expect("reserve");
            table.reserve(span(8, 4)).expect("reserve");
            leave_room(&mut table, spare);
            table.check_map(at, placement).expect("check");
            let checked = table.entries.capacity();

            let new = Region {
                span: at,
                usage: Usage::Mapped(show(1, 0)),
            };
            table.begin_map(new, placement).expect("begin");
            table.finish_map(at);
            assert_eq!(table.entries.capacity(), checked, "map {at:?}, {spare}");
        }
    }

    for afterward in [Afterward::Free, Afterward::Reserved] {
        for spare in 0..3 {
            let mut table = table();
            map(&mut table, span(4, 8), 1).expect("map");
            leave_room(&mut table, spare);
            table.check_unmap(span(6, 2)).expect("check");
            let checked = table.entries.capacity();

            unmap(&mut table, span(6, 2), afterward).expect("unmap");
            assert_eq!(table.entries.capacity(), checked, "{afterward:?}, {spare}");
        }
    }
}

/// Compares the table with a model that stores each page by itself, over many
/// random operations.
#[test]
fn random_operations_match_a_page_model() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Page {
        Free,
        Reserved,
        /// The object, the page of it that is shown, and whether a program
        /// can write it.
        Shows(u32, u64, bool),
    }

    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let index = |value: u64| usize::try_from(value).expect("a small number");

    let mut table = table();
    let mut model = [Page::Free; 64];
    let mut references = 0i64;
    for object in 0..20_000 {
        let first = random(PAGES);
        let pages = 1 + random((PAGES - first).min(12));
        let at = span(first, pages);
        let model_range = index(first)..index(first + pages);
        let old = model[model_range.clone()].to_vec();
        match random(5) {
            0 => {
                let is_free = old.iter().all(|page| *page == Page::Free);
                let wanted = is_free.then_some(()).ok_or(Refusal::AlreadyExists);
                assert_eq!(table.reserve(at), wanted);
                if is_free {
                    model[model_range].fill(Page::Reserved);
                }
            }
            kind @ (1 | 2) => {
                let (placement, wanted) = match kind {
                    1 => (Placement::InFree, Page::Free),
                    _ => (Placement::InReserved, Page::Reserved),
                };
                let fits = old.iter().all(|page| *page == wanted);
                let offset = random(9);
                let new = Region {
                    span: at,
                    usage: Usage::Mapped(show(object, offset)),
                };
                let is_mapped = old.iter().any(|page| matches!(page, Page::Shows(..)));
                let refusal = if is_mapped || placement == Placement::InFree {
                    Refusal::AlreadyExists
                } else {
                    Refusal::NotFound
                };
                assert_eq!(
                    table.begin_map(new, placement),
                    fits.then_some(()).ok_or(refusal)
                );
                if fits {
                    table.finish_map(at);
                    references += 1;
                    for (page, slot) in (offset..).zip(&mut model[model_range]) {
                        *slot = Page::Shows(object, page, false);
                    }
                }
            }
            3 => {
                let is_writable = random(2) == 0;
                let permissions = if is_writable {
                    Permissions::READ_WRITE
                } else {
                    Permissions::READ
                };
                let is_mapped = old.iter().all(|page| matches!(page, Page::Shows(..)));
                let split = protect(&mut table, at, permissions);
                assert_eq!(split.is_ok(), is_mapped);
                if let Ok(split) = split {
                    references += i64::try_from(split.iter().flatten().count()).expect("two");
                    for slot in &mut model[model_range] {
                        if let Page::Shows(.., writable) = slot {
                            *writable = is_writable;
                        }
                    }
                }
            }
            _ => {
                let (afterward, page) = match random(2) {
                    0 => (Afterward::Free, Page::Free),
                    _ => (Afterward::Reserved, Page::Reserved),
                };
                let is_used = old.iter().all(|page| *page != Page::Free);
                let split = table.check_unmap(at);
                assert_eq!(split.is_ok(), is_used);
                if let Ok(split) = split {
                    references += i64::try_from(split.iter().flatten().count()).expect("two");
                    let given_back = unmap(&mut table, at, afterward).expect("checked");
                    references -= i64::try_from(given_back.len()).expect("a small number");
                    model[model_range].fill(page);
                }
            }
        }

        for (page, want) in (0..PAGES).zip(model) {
            let region = region(&table, page);
            let start = BASE + page * PAGE_SIZE;
            assert!(region.span.start() <= start && start < region.span.end());
            let got = match region.usage {
                Usage::Free => Page::Free,
                Usage::Reserved => Page::Reserved,
                Usage::Mapped(mapping) => Page::Shows(
                    mapping.object,
                    (mapping.offset + start - region.span.start()) / PAGE_SIZE,
                    mapping.permissions == Permissions::READ_WRITE,
                ),
            };
            assert_eq!(got, want, "page {page}");
        }
    }

    assert_eq!(
        i64::try_from(table.into_objects().count()).expect("a small number"),
        references,
        "one reference for each mapped range"
    );
}

#[test]
fn wide_ranges_use_their_own_ends_and_choose_the_lowest_gap() {
    const LOW: u64 = 0x1_0000;
    const END: u64 = (1 << 46) - PAGE_SIZE;
    let pages = |start, length| Span::new(start, length).expect("whole pages");
    let limits = pages(LOW, END - LOW);
    let mut table = MappingTable::<u32>::new(limits);

    assert_eq!(table.region(LOW).expect("free range").span, limits);
    assert_eq!(table.region(LOW - 1), Err(Refusal::OutsideLimits));
    assert_eq!(table.region(END), Err(Refusal::OutsideLimits));
    assert_eq!(table.find_free(limits.length()), Some(limits));

    let first = pages(LOW, PAGE_SIZE);
    let high = pages(END - PAGE_SIZE, PAGE_SIZE);
    table.reserve(first).expect("low reservation");
    map(&mut table, high, 7).expect("high mapping");
    let gap = pages(first.end(), high.start() - first.end());
    assert_eq!(table.find_free(gap.length()), Some(gap));
    assert_eq!(table.find_free(gap.length() + PAGE_SIZE), None);
    assert_eq!(
        table.region(1 << 45),
        Ok(Region {
            span: gap,
            usage: Usage::Free
        })
    );

    table.reserve(gap).expect("wide reservation");
    assert_eq!(table.find_free(PAGE_SIZE), None);
    assert_eq!(unmap(&mut table, limits, Afterward::Free), Ok(vec![7]));
    assert_eq!(
        table.region(END - 1),
        Ok(Region {
            span: limits,
            usage: Usage::Free
        })
    );
}

#[test]
fn begin_unmap_with_returns_split_objects_and_refused_growth_has_no_effect() {
    let mut table = table();
    map(&mut table, span(0, 3), 10).expect("first mapping");
    map(&mut table, span(3, 3), 20).expect("second mapping");
    leave_room(&mut table, 0);
    let before = (table.ranges(), table.backing_bytes());

    let err = table.begin_unmap_with(span(1, 4), |_| Err(Refusal::OutOfMemory));
    assert_eq!(err, Err(Refusal::OutOfMemory));
    assert_eq!((table.ranges(), table.backing_bytes()), before);
    assert!(!table.is_changing(span(0, 6)));
    assert_eq!(
        (region(&table, 0).span, region(&table, 3).span),
        (span(0, 3), span(3, 3))
    );

    let mut grew = false;
    let split = table.begin_unmap_with(span(1, 4), |g| {
        grew = true;
        g.allocate()
    });
    assert_eq!((grew, split), (true, Ok([Some(10), Some(20)])));
    assert!(
        table.is_changing(span(1, 4))
            && !table.is_changing(span(0, 1))
            && !table.is_changing(span(5, 1))
    );
    let take =
        |t: &mut MappingTable<u32>, s| [t.take_object(s), t.take_object(s), t.take_object(s)];
    assert_eq!(take(&mut table, span(1, 4)), [Some(10), Some(20), None]);
    table.finish_unmap(span(1, 4), Afterward::Free);
    assert_eq!((table.ranges(), region(&table, 1).usage), (2, Usage::Free));

    map(&mut table, span(10, 3), 30).expect("single mapping");
    assert_eq!(
        table.begin_unmap_with(span(11, 1), |g| g.allocate()),
        Ok([Some(30), Some(30)])
    );
    assert_eq!(take(&mut table, span(11, 1)), [Some(30), None, None]);
    table.finish_unmap(span(11, 1), Afterward::Free);
}
