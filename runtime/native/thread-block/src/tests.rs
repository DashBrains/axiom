use super::*;

const ALIGNMENTS: [u64; 5] = [0, 1, 16, 64, 4096];
const SIZES: [u64; 9] = [0, 1, 15, 16, 17, 64, 104, 4095, 4097];
/// A page of the program window, and what the linker could add to it.
const PAGE: u64 = 0x80_1000_2000;
const REMAINDERS: [u64; 8] = [0, 1, 8, 16, 32, 48, 2048, 4095];

/// Runs `check` for every mix of the values above.
fn for_every_segment(check: impl Fn(Segment)) {
    for align in ALIGNMENTS {
        for size in SIZES {
            for remainder in REMAINDERS {
                check(Segment {
                    address: PAGE + remainder,
                    size,
                    align,
                });
            }
        }
    }
}

/// Some pointers that a thread with `segment` can have.
fn pointers(segment: &Segment) -> [u64; 3] {
    let align = segment.pointer_align();
    [align * 0x10_0000, align * 0x10_0001, align * 0x7_3215]
}

fn segment(remainder: u64, size: u64, align: u64) -> Segment {
    Segment {
        address: PAGE + remainder,
        size,
        align,
    }
}

#[test]
fn the_pointer_is_a_multiple_of_16_and_of_the_alignment() {
    let wanted = [(0, 16), (1, 16), (16, 16), (64, 64), (4096, 4096)];
    for (align, pointer_align) in wanted {
        assert_eq!(segment(0, 0, align).pointer_align(), pointer_align);
    }
}

#[test]
fn an_x86_64_block_is_the_nearest_one_that_fits_below_the_pointer() {
    for_every_segment(|segment| {
        let offset = x86_64::block_offset(&segment).unwrap();
        let align = segment.align.max(1);
        assert!(offset >= segment.size, "{segment:?}");
        assert!(offset - segment.size < align, "{segment:?}");
        for pointer in pointers(&segment) {
            assert_eq!(
                (pointer - offset) % align,
                segment.address % align,
                "{segment:?}"
            );
        }
    });
}

#[test]
fn an_aarch64_block_is_the_nearest_one_above_the_control_bytes() {
    for_every_segment(|segment| {
        let offset = aarch64::block_offset(&segment).unwrap();
        let align = segment.align.max(1);
        assert!(offset >= aarch64::CONTROL, "{segment:?}");
        assert!(offset - aarch64::CONTROL < align, "{segment:?}");
        for pointer in pointers(&segment) {
            assert_eq!(
                (pointer + offset) % align,
                segment.address % align,
                "{segment:?}"
            );
        }
    });
}

#[test]
fn known_offsets() {
    // Remainder, size, alignment, and the offsets on x86-64 and ARM64, worked
    // out by hand from the formulas of ADR 0059.
    let wanted = [
        (0, 0, 0, 0, 16),
        (0, 0, 4096, 0, 4096),
        (5, 7, 0, 7, 16),
        (5, 7, 1, 7, 16),
        (0, 20, 16, 32, 16),
        (8, 20, 16, 24, 24),
        (0, 192, 64, 192, 64),
        (0, 193, 64, 256, 64),
        (32, 104, 64, 160, 32),
        (0, 1, 4096, 4096, 4096),
        (4095, 1, 4096, 1, 4095),
        (16, 4096, 4096, 8176, 16),
    ];
    for (remainder, size, align, x86_64, aarch64) in wanted {
        let segment = segment(remainder, size, align);
        assert_eq!(
            (
                x86_64::block_offset(&segment),
                aarch64::block_offset(&segment)
            ),
            (Some(x86_64), Some(aarch64)),
            "{segment:?}"
        );
    }
}

#[test]
fn an_aligned_segment_has_its_size_rounded_up_below_the_pointer() {
    // What the linker scripts compute for the first block.
    for align in ALIGNMENTS {
        for size in SIZES {
            assert_eq!(
                x86_64::block_offset(&segment(0, size, align)),
                Some(size.next_multiple_of(align.max(1)))
            );
        }
    }
}

#[test]
fn an_area_has_room_for_the_block_and_the_control_bytes() {
    for_every_segment(|segment| {
        let area = x86_64::area_size(&segment).unwrap();
        let control = x86_64::control_size(&segment);
        let end = 7 * 4096;
        let pointer = end - control;
        assert_eq!(pointer % segment.pointer_align(), 0, "{segment:?}");
        assert!(control >= x86_64::CONTROL, "{segment:?}");
        assert_eq!(
            Some(pointer - (end - area)),
            x86_64::block_offset(&segment),
            "{segment:?}"
        );
    });
}

#[test]
fn an_arm_block_with_a_small_address_starts_above_the_control_bytes() {
    for (address, offset) in [(0, 4096), (8, 4104), (15, 4111), (16, 16)] {
        assert_eq!(
            aarch64::block_offset(&segment(address, 1, 4096)),
            Some(offset)
        );
    }
}

#[test]
fn what_does_not_fit_is_refused() {
    let largest = |address, align| Segment {
        address,
        size: u64::MAX,
        align,
    };
    assert_eq!(x86_64::block_offset(&largest(0, 1)), Some(u64::MAX));
    assert_eq!(x86_64::area_size(&largest(0, 1)), None);
    assert_eq!(x86_64::block_offset(&largest(0, 16)), None);
    assert_eq!(x86_64::block_offset(&largest(1, 16)), Some(u64::MAX));
}
