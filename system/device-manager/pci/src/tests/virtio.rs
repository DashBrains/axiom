use super::*;

const AT: Address = Address {
    bus: 1,
    device: 0,
    function: 0,
};

/// Reads only, as a driver outside the kernel can.
struct ReadOnly {
    regs: [u32; 64],
    reads: usize,
    change_header: Option<(u8, u32)>,
}

impl ConfigRead for ReadOnly {
    fn read32(&mut self, register: Register) -> u32 {
        assert_eq!(register.address, AT);
        assert!(register.offset.is_multiple_of(4));
        self.reads += 1;
        let slot = &mut self.regs[usize::from(register.offset / 4)];
        if let Some((_, new)) = self.change_header.take_if(|(at, _)| *at == register.offset) {
            return core::mem::replace(slot, new);
        }
        *slot
    }
}

/// One capability of a list: its offset, its type and length, and the rest of it.
#[derive(Clone, Copy)]
struct Cap {
    at: u8,
    kind: u8,
    length: u8,
    bar: u32,
    place: [u32; 2],
    multiplier: u32,
}

const fn cap(at: u8, kind: u8, place: [u32; 2]) -> Cap {
    Cap {
        at,
        kind,
        length: if kind == 2 { 20 } else { 16 },
        bar: 4,
        place,
        multiplier: 0,
    }
}

/// A function with these vendor capabilities, in this order.
fn function(caps: &[Cap]) -> ReadOnly {
    let mut regs = [0; 64];
    regs[1] = STATUS_CAPABILITIES;
    regs[13] = caps.first().map_or(0, |cap| cap.at.into());
    for (index, cap) in caps.iter().enumerate() {
        let next = caps.get(index + 1).map_or(0, |cap| cap.at);
        let at = usize::from(cap.at / 4);
        let words = [
            u32::from_le_bytes([0x09, next, cap.length, cap.kind]),
            cap.bar,
            cap.place[0],
            cap.place[1],
            cap.multiplier,
        ];
        for (slot, word) in regs[at..].iter_mut().zip(words) {
            *slot = word;
        }
    }
    ReadOnly {
        regs,
        reads: 0,
        change_header: None,
    }
}

fn usual() -> [Cap; 4] {
    [
        cap(0x40, 1, [0, 0x1000]),
        Cap {
            multiplier: 4,
            ..cap(0x50, 2, [0x3000, 0x1000])
        },
        cap(0x64, 3, [0x1000, 0x1000]),
        cap(0x74, 4, [0x2000, 0x1000]),
    ]
}

fn find(caps: &[Cap]) -> Option<VirtioStructures> {
    VirtioStructures::find(&mut function(caps), AT)
}

#[test]
fn the_structures_are_found_with_reads_alone() {
    let found = find(&usual()).unwrap();
    let place = |offset| VirtioStructure {
        bar: 4,
        offset,
        length: 0x1000,
    };
    assert_eq!(found.common, place(0));
    assert_eq!(found.notify, place(0x3000));
    assert_eq!(found.notify_multiplier, 4);
    assert_eq!(found.device, place(0x2000));
}

#[test]
fn the_first_good_structure_of_a_type_counts() {
    let [common, notify, isr, device] = usual();
    let second = cap(0x84, 1, [0x7000, 0x1000]);
    let found = find(&[common, notify, isr, device, second]).unwrap();
    assert_eq!(found.common.offset, 0);

    // A malformed one does not hide the good one after it.
    let [good, notify, isr, device] = usual();
    let short = Cap {
        length: 15,
        ..cap(0xa0, 1, [0x7000, 0x1000])
    };
    let no_bar = Cap {
        bar: 6,
        ..cap(0xb4, 1, [0x7000, 0x1000])
    };
    let found = find(&[short, no_bar, good, notify, isr, device]).unwrap();
    assert_eq!(found.common.offset, 0);
}

#[test]
fn a_missing_or_malformed_structure_is_an_absent_one() {
    for missing in [0, 1, 3] {
        let caps: Vec<_> = usual()
            .into_iter()
            .enumerate()
            .filter_map(|(index, cap)| (index != missing).then_some(cap))
            .collect();
        assert_eq!(find(&caps), None, "without {missing}");
    }

    let change = |index: usize, change: fn(&mut Cap)| {
        let mut caps = usual();
        change(&mut caps[index]);
        find(&caps)
    };
    assert_eq!(change(0, |cap| cap.length = 15), None);
    assert_eq!(change(1, |cap| cap.length = 19), None, "no multiplier");
    assert_eq!(change(3, |cap| cap.bar = 6), None);
    assert_eq!(change(3, |cap| cap.kind = 0xff), None);
}

#[test]
fn a_structure_never_leaves_configuration_space() {
    let [common, notify, isr, device] = usual();
    let device_at_end = Cap { at: 0xf0, ..device };
    assert!(find(&[common, notify, isr, device_at_end]).is_some());
    let long_device = Cap {
        length: 17,
        ..device_at_end
    };
    assert_eq!(find(&[common, notify, isr, long_device]), None);

    assert!(find(&[common, isr, Cap { at: 0xec, ..notify }, device]).is_some());
    assert_eq!(
        find(&[common, isr, Cap { at: 0xf0, ..notify }, device]),
        None
    );
}

#[test]
fn the_header_used_for_the_links_is_also_used_for_the_structure() {
    let mut config = function(&usual());
    config.change_header = Some((0x74, 0xffff_ffff));

    let found = VirtioStructures::find(&mut config, AT).unwrap();
    assert_eq!(found.device.offset, 0x2000);
    assert!(config.change_header.is_none());
}

#[test]
fn a_hostile_list_ends() {
    // Two capabilities that name each other.
    let mut config = function(&[cap(0x40, 1, [0, 0x1000]), cap(0x50, 4, [0, 0x1000])]);
    config.regs[0x14] |= 0x4000;
    assert_eq!(VirtioStructures::find(&mut config, AT), None);
    assert!(config.reads <= 3 + MAX_CAPABILITIES * 6);

    // A function that has left the bus answers with ones.
    let mut gone = ReadOnly {
        regs: [u32::MAX; 64],
        reads: 0,
        change_header: None,
    };
    assert_eq!(VirtioStructures::find(&mut gone, AT), None);
}

#[test]
fn a_region_lies_inside_its_bar() {
    let place = |offset, length| VirtioStructure {
        bar: 4,
        offset,
        length,
    };
    assert_eq!(place(0, 0x1000).region_in(0x4000, 56), Some((0, 0x1000)));
    assert_eq!(
        place(0x3000, 0x1000).region_in(0x4000, 2),
        Some((0x3000, 0x1000))
    );
    assert_eq!(place(0x3000, 0x1000).region_in(0x3fff, 2), None);
    assert_eq!(place(0, 8).region_in(0x4000, 56), None, "too short");

    let huge = place(u32::MAX, u32::MAX);
    assert_eq!(
        huge.region_in(u64::MAX, 1),
        Some((u32::MAX.into(), u32::MAX as usize))
    );
    assert_eq!(huge.region_in(0x4000, 1), None);
}
