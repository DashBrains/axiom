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

fn region(table: &MappingTable<u32>, page: u64) -> Region<u32> {
    table
        .region(BASE + page * PAGE_SIZE)
        .expect("a settled region")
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
    assert_eq!(table.region(BASE - 1), Err(Refusal::NotFound));
    assert_eq!(
        table.region(BASE + PAGES * PAGE_SIZE),
        Err(Refusal::NotFound)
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

    for at in [
        span(3, 2),
        span(11, 2),
        span(0, 1),
        span(12, 1),
        span(4, 20),
    ] {
        assert_eq!(
            table.begin_map(inside(at, 2), Placement::InReserved),
            Err(Refusal::NotFound)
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
    assert_eq!(table.changing(), Some(at));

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
    assert_eq!(table.changing(), None);
    table.begin_unmap(span(5, 1)).expect("begin");
    assert_eq!(table.changing(), Some(span(5, 1)));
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
    let limits = Span::new(BASE, 1024 * PAGE_SIZE).expect("a valid span");
    let mut table = MappingTable::new(limits);
    let most = u64::try_from(MAX_RANGES).expect("a small number");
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
fn teardown_gives_back_every_reference() {
    let mut table = table();
    map(&mut table, span(0, 4), 1).expect("map");
    table.reserve(span(5, 1)).expect("reserve");
    map(&mut table, span(8, 1), 2).expect("map");
    unmap(&mut table, span(1, 1), Afterward::Free).expect("unmap");

    let objects: Vec<u32> = table.into_objects().collect();
    assert_eq!(objects, [1, 1, 2]);
}

/// Compares the table with a model that stores each page by itself, over many
/// random operations.
#[test]
fn random_operations_match_a_page_model() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Page {
        Free,
        Reserved,
        /// The object and the page of it that is shown.
        Shows(u32, u64),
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
        match random(4) {
            0 => {
                let is_free = old.iter().all(|page| *page == Page::Free);
                assert_eq!(table.reserve(at).is_ok(), is_free);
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
                assert_eq!(table.begin_map(new, placement).is_ok(), fits);
                if fits {
                    table.finish_map(at);
                    references += 1;
                    for (page, slot) in (offset..).zip(&mut model[model_range]) {
                        *slot = Page::Shows(object, page);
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
