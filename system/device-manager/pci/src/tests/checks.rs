//! Each row of the page, port and group checks, over made-up functions.

use super::*;
use crate::checks::{
    GroupRefusal, Occupied, PageRefusal, PageRequest, Platform, PortRefusal, check_group,
    check_pages, check_ports,
};
use crate::survey::Decoding;

const DRIVEN: Address = Address {
    bus: 1,
    device: 0,
    function: 0,
};
const REGISTERS: u64 = 0xc0_0000_0000;
const TABLE: u32 = 0x8000_0000;
const WHOLE: Scan = Scan {
    found: 1,
    cut: false,
};

/// A disk that passes every check: the MSI-X table in BAR 1, its pending bits
/// one page later, registers in the 64-bit BAR 4, and ports in BAR 0.
fn disk(config: &mut FakeConfig) -> &mut FakeFunction {
    let disk = config.add(DRIVEN, ident(0x1af4, 0x1042, 0x01_00_00));
    disk.regs[1] = u32::from(COMMAND_MEMORY) | STATUS_CAPABILITIES;
    disk.regs[4] = 0x6000 | 1;
    disk.bar_sizes[0] = 0x80;
    disk.regs[5] = TABLE;
    disk.bar_sizes[1] = 0x4000;
    disk.regs[8] = 0xc;
    disk.regs[9] = 0xc0;
    disk.bar_sizes[4] = 0x4000;
    disk.regs[0x34 / 4] = 0x40;
    disk.regs[0x40 / 4] = 0x80_10; // PCI Express, next 0x80
    disk.regs[0x44 / 4] = 1 << 28;
    disk.regs[0x80 / 4] = 0x0001_a011; // MSI-X with 2 entries, next 0xa0
    disk.regs[0x84 / 4] = 0x1000 | 1;
    disk.regs[0x88 / 4] = 0x2000 | 1;
    disk.regs[0xa0 / 4] = 0x01; // Power management, D0
    disk
}

fn surveys(config: &mut FakeConfig) -> Vec<Survey> {
    let mut functions = [Function::default(); 16];
    let scan = enumerate(config, &mut functions);
    functions[..scan.found]
        .iter()
        .map(|&function| Survey::take(config, function))
        .collect()
}

fn driven(all: &[Survey]) -> &Survey {
    all.iter()
        .find(|survey| survey.function.address == DRIVEN)
        .unwrap()
}

/// The disk after `change`, and the group check of it.
fn group_after(change: impl FnOnce(&mut FakeFunction)) -> Result<(), GroupRefusal> {
    let mut config = FakeConfig::default();
    change(disk(&mut config));
    check(&surveys(&mut config), WHOLE).map(|_| ())
}

fn check(all: &[Survey], scan: Scan) -> Result<Decoding, GroupRefusal> {
    check_group(driven(all), scan, all)
}

#[test]
fn an_ordinary_disk_can_be_given_out() {
    assert_eq!(group_after(|_| ()), Ok(()));
}

#[test]
fn a_cut_scan_refuses_everything() {
    let mut config = FakeConfig::default();
    disk(&mut config);
    let all = surveys(&mut config);
    assert_eq!(
        check(&all, Scan { cut: true, ..WHOLE }),
        Err(GroupRefusal::ScanCut)
    );
}

#[test]
fn the_classes_of_the_kernel_are_refused() {
    let class =
        |class: u32, subclass: u32| group_after(|disk| disk.regs[2] = class << 24 | subclass << 16);
    for (base, sub) in [
        (0x05, 0x00),
        (0x05, 0x80),
        (0x06, 0x00),
        (0x06, 0x80),
        (0x08, 0x00),
        (0x08, 0x04),
        (0x08, 0x06),
        (0x08, 0x80),
        (0x0b, 0x00),
        (0x0b, 0x40),
        (0x0c, 0x05),
    ] {
        assert_eq!(
            class(base, sub),
            Err(GroupRefusal::Class),
            "{base:x} {sub:x}"
        );
    }
    for (base, sub) in [(0x04, 0x03), (0x07, 0x00), (0x08, 0x05), (0x0c, 0x03)] {
        assert_eq!(class(base, sub), Ok(()), "{base:x} {sub:x}");
    }
}

#[test]
fn functions_that_cannot_be_reset_or_told_apart_are_refused() {
    use GroupRefusal::{Header, NoMsix, NoReset, Power, SeveralFunctions};
    let after = |index: usize, value: u32| group_after(|disk| disk.regs[index] = value);

    assert_eq!(after(3, 1 << 16), Err(Header));
    assert_eq!(after(3, 0x80 << 16), Err(SeveralFunctions));
    for state in [1, 2, 3] {
        assert_eq!(after(0xa4 / 4, state), Err(Power), "D{state}");
    }
    assert_eq!(after(0x44 / 4, 0), Err(NoReset));
    assert_eq!(after(0x80 / 4, 0xa0_09), Err(NoMsix));
    // The table's BAR without an address, and a table outside of its BAR.
    assert_eq!(after(5, 0), Err(NoMsix));
    assert_eq!(after(0x84 / 4, 0x4000 | 1), Err(NoMsix));
    // Without the capability, a function is always at full power. One that is
    // there twice, or cut at the end of configuration space, says nothing.
    assert_eq!(after(0xa0 / 4, 0x09), Ok(()));
    assert_eq!(
        group_after(|disk| {
            disk.regs[0xa0 / 4] = 0xb0_01;
            disk.regs[0xb0 / 4] = 0x01;
        }),
        Err(Power)
    );
    for (offset, expected) in [(0xf8_u8, Ok(())), (0xfc, Err(Power))] {
        let result = group_after(|disk| {
            disk.regs[0x80 / 4] = 0x0001_0011 | u32::from(offset) << 8;
            disk.regs[usize::from(offset / 4)] = 0x01;
        });
        assert_eq!(result, expected, "capability at {offset:#x}");
    }
    // A loop in the list: nothing that it names counts.
    assert_eq!(after(0xa0 / 4, 0x40_01), Err(Power));
}

#[test]
fn a_function_beside_another_one_is_refused_in_both_places() {
    let mut config = FakeConfig::default();
    disk(&mut config).regs[3] = 0x80 << 16;
    let mut second = config.functions[&(1, 0, 0)].clone();
    second.regs[3] = 0;
    config.functions.insert((1, 0, 1), second);

    let all = surveys(&mut config);
    assert_eq!(all.len(), 2);
    for survey in &all {
        assert_eq!(
            check_group(survey, WHOLE, &all),
            Err(GroupRefusal::SeveralFunctions)
        );
    }
}

/// The machine around the disk in the page checks.
struct Machine {
    config: FakeConfig,
    memory: Vec<Occupied>,
    controllers: Option<Vec<Range<u64>>>,
    physical_end: u64,
}

impl Machine {
    fn new() -> Self {
        let mut config = FakeConfig::default();
        disk(&mut config);
        Self {
            config,
            memory: vec![
                Occupied::Memory(0..0xa_0000),
                Occupied::Memory(0x10_0000..0x1000_0000),
            ],
            controllers: Some(vec![0xe000_0000..0xf000_0000, 0xfee0_0000..0xfee0_1000]),
            physical_end: 1 << 40,
        }
    }

    fn pages(&mut self, bar: u8, (offset, length): (u64, u64)) -> Result<Range<u64>, PageRefusal> {
        let all = surveys(&mut self.config);
        let request = PageRequest {
            bar,
            offset,
            length,
        };
        let platform = Platform {
            functions: &all,
            memory: self.memory.iter().cloned(),
            controllers: self.controllers.as_deref(),
            ports: Some(&[]),
            physical_end: self.physical_end,
        };
        check_pages(driven(&all), request, platform)
    }

    fn registers(&mut self) -> Result<Range<u64>, PageRefusal> {
        self.pages(4, (0x1000, 0x1000))
    }
}

#[test]
fn pages_of_the_own_bar_are_given_out() {
    let mut machine = Machine::new();
    assert_eq!(
        machine.pages(4, (0, 0x4000)),
        Ok(REGISTERS..REGISTERS + 0x4000)
    );
    assert_eq!(
        machine.registers(),
        Ok(REGISTERS + 0x1000..REGISTERS + 0x2000)
    );
}

#[test]
fn only_whole_pages_of_a_memory_bar_are_given_out() {
    use PageRefusal::{NoAddress, NoBar, Range};
    let mut machine = Machine::new();

    for bar in [0, 2, 5, 6, u8::MAX] {
        assert_eq!(machine.pages(bar, (0, 0x1000)), Err(NoBar), "BAR {bar}");
    }
    for (offset, length) in [
        (0, 0),
        (0, 0x800),
        (0x800, 0x1000),
        (0x4000, 0x1000),
        (0x3000, 0x2000),
        (0, 0x5000),
        (u64::MAX - 0xfff, 0x1000),
        (0x1000, u64::MAX - 0xfff),
    ] {
        assert_eq!(
            machine.pages(4, (offset, length)),
            Err(Range),
            "{offset:#x} {length:#x}"
        );
    }

    // No address, and a BAR that nobody could measure.
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[9] = 0;
    assert_eq!(machine.registers(), Err(NoAddress));
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[8] = 0x2;
    assert_eq!(machine.registers(), Err(NoAddress));
}

#[test]
fn a_bar_smaller_than_a_page_needs_its_page_alone() {
    let mut machine = Machine::new();
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[6] = 0x9000_0000;
    disk.bar_sizes[2] = 0x100;
    assert_eq!(
        machine.pages(2, (0, 0x1000)),
        Ok(0x9000_0000..0x9000_1000),
        "behind its end lies nothing"
    );
    assert_eq!(machine.pages(2, (0x1000, 0x1000)), Err(PageRefusal::Range));

    let neighbor = machine
        .config
        .add(addr(2, 0, 0), ident(0x1234, 1, 0x02_00_00));
    neighbor.regs[4] = 0x9000_0f00;
    neighbor.bar_sizes[0] = 0x100;
    assert_eq!(
        machine.pages(2, (0, 0x1000)),
        Err(PageRefusal::OtherFunction)
    );

    machine.config.functions.remove(&(2, 0, 0));
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[6] = 0x9000_0100;
    assert_eq!(machine.pages(2, (0, 0x1000)), Err(PageRefusal::NoAddress));
}

#[test]
fn the_message_table_and_its_pending_bits_stay_with_the_kernel() {
    use PageRefusal::MessageTable;
    let mut machine = Machine::new();
    let page = |index: u64| {
        let start = u64::from(TABLE) + index * 0x1000;
        Ok(start..start + 0x1000)
    };

    assert_eq!(machine.pages(1, (0, 0x1000)), page(0));
    assert_eq!(machine.pages(1, (0x1000, 0x1000)), Err(MessageTable));
    assert_eq!(
        machine.pages(1, (0x2000, 0x1000)),
        Err(MessageTable),
        "the pending bits have a page of their own"
    );
    assert_eq!(machine.pages(1, (0x3000, 0x1000)), page(3));
    assert_eq!(machine.pages(1, (0, 0x4000)), Err(MessageTable));

    // The table begins in the middle of a page, and the pending bits too.
    for (table, pending) in [(0x1800, 0x3000), (0x3000, 0x1ff8)] {
        let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
        disk.regs[0x84 / 4] = table | 1;
        disk.regs[0x88 / 4] = pending | 1;
        assert_eq!(machine.pages(1, (0, 0x1000)), page(0));
        assert_eq!(machine.pages(1, (0x1000, 0x1000)), Err(MessageTable));
        assert_eq!(machine.pages(1, (0x2000, 0x1000)), page(2));
    }

    // A table that ends in the next page: 257 entries are 4,112 bytes.
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[0x80 / 4] = 0x0100_a011;
    disk.regs[0x84 / 4] = 1;
    disk.regs[0x88 / 4] = 0x3000 | 1;
    assert_eq!(machine.pages(1, (0x1000, 0x1000)), Err(MessageTable));
    assert_eq!(machine.pages(1, (0x2000, 0x1000)), page(2));
}

#[test]
fn pages_of_other_functions_bridges_and_roms_are_refused() {
    let inside = 0xc0_0000_1800_u64;
    let low = low32(inside) | 0xc;

    // A 64-bit BAR of another endpoint, and one of a bridge.
    for (class, header) in [(0x02_00_00, 0), (0x06_04_00, 1)] {
        let mut machine = Machine::new();
        let other = machine.config.add(addr(0, 2, 0), ident(0x1234, 1, class));
        other.regs[3] = header << 16;
        other.regs[4] = low;
        other.regs[5] = 0xc0;
        other.bar_sizes[0] = 0x800;
        assert_eq!(
            machine.registers(),
            Err(PageRefusal::OtherFunction),
            "class {class:#x}"
        );
        assert!(machine.pages(4, (0, 0x1000)).is_ok());
        assert!(machine.pages(4, (0x2000, 0x1000)).is_ok());
    }

    // ROMs have 32 address bits, so the registers move below 4 GiB. The last
    // place is the ROM of the disk itself.
    for (class, header, register, address) in [
        (0x02_00_00, 0, 0x30 / 4, addr(0, 2, 0)),
        (0x06_04_00, 1, 0x38 / 4, addr(0, 2, 0)),
        (0x01_00_00, 0, 0x30 / 4, DRIVEN),
    ] {
        for (enabled, is_refused) in [(1, true), (0, false)] {
            let mut machine = Machine::new();
            let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
            disk.regs[6] = 0x9000_0000;
            disk.bar_sizes[2] = 0x1000;
            if address != DRIVEN {
                let other = machine.config.add(address, ident(0x1234, 1, class));
                other.regs[3] = header << 16;
            }
            let key = (address.bus, address.device, address.function);
            let owner = machine.config.functions.get_mut(&key).unwrap();
            owner.regs[register] = 0x9000_0800 | enabled;
            owner.rom_size = 0x800;

            let result = machine.pages(2, (0, 0x1000));
            assert_eq!(
                result == Err(PageRefusal::OtherFunction),
                is_refused,
                "class {class:#x}, ROM enable {enabled}"
            );
        }
    }
}

#[test]
fn a_function_with_unknown_ranges_could_be_anywhere() {
    let mut machine = Machine::new();
    let other = machine
        .config
        .add(addr(0, 2, 0), ident(0x1234, 1, 0x02_00_00));
    other.regs[4] = 0x2; // A reserved type.
    other.bar_sizes[0] = 0x1000;

    assert_eq!(machine.registers(), Err(PageRefusal::OtherFunction));
    let all = surveys(&mut machine.config);
    assert_eq!(
        ports_in(&all, 0, Some(&[])),
        Err(PortRefusal::OtherFunction)
    );
}

#[test]
fn pages_of_the_platform_are_refused() {
    let page = REGISTERS + 0x1000;
    for range in [page..page + 1, page + 0xfff..page + 0x1000, 0..u64::MAX] {
        let mut machine = Machine::new();
        machine.memory.push(Occupied::Memory(range.clone()));
        assert_eq!(machine.registers(), Err(PageRefusal::Reserved));

        let mut machine = Machine::new();
        machine.controllers.as_mut().unwrap().push(range);
        assert_eq!(machine.registers(), Err(PageRefusal::Reserved));
    }
    for range in [page - 0x1000..page, page + 0x1000..page + 0x2000] {
        let mut machine = Machine::new();
        machine.memory.push(Occupied::Memory(range.clone()));
        machine.memory.push(Occupied::Reserved(range.clone()));
        machine.controllers.as_mut().unwrap().push(range);
        assert!(machine.registers().is_ok());
    }

    // An empty range inside of the page.
    let mut machine = Machine::new();
    let empty = page + 0x800..page + 0x800;
    machine.memory.push(Occupied::Memory(empty.clone()));
    machine.memory.push(Occupied::Reserved(empty.clone()));
    machine.controllers.as_mut().unwrap().push(empty);
    assert!(machine.registers().is_ok());
}

#[test]
fn a_reserved_range_around_the_whole_bar_is_the_window_of_the_bus() {
    let end = REGISTERS + 0x4000;
    let page = REGISTERS + 0x1000;
    for (range, is_refused) in [
        (REGISTERS..end, false),
        (0xb0_0000_0000..0xd0_0000_0000, false),
        // It leaves out one byte of the BAR, although not of the page.
        (REGISTERS + 1..end, true),
        (REGISTERS..end - 1, true),
        (page..page + 1, true),
        // A part of the BAR, but of another page.
        (REGISTERS..page, false),
        (page + 0x1000..end, false),
    ] {
        let mut machine = Machine::new();
        machine.memory.push(Occupied::Reserved(range.clone()));
        assert_eq!(
            machine.registers() == Err(PageRefusal::Reserved),
            is_refused,
            "{range:x?}"
        );

        // RAM is refused wherever it overlaps, also around the BAR.
        if range.contains(&page) {
            machine.memory.push(Occupied::Memory(range));
            assert_eq!(machine.registers(), Err(PageRefusal::Reserved));
        }
    }

    // A BAR of 256 bytes counts up to the end of its page.
    for (end, is_refused) in [(0x9000_0100, true), (0x9000_1000, false)] {
        let mut machine = Machine::new();
        let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
        disk.regs[6] = 0x9000_0000;
        disk.bar_sizes[2] = 0x100;
        machine.memory.push(Occupied::Reserved(0x8800_0000..end));
        assert_eq!(
            machine.pages(2, (0, 0x1000)) == Err(PageRefusal::Reserved),
            is_refused,
            "{end:#x}"
        );
    }
}

#[test]
fn a_last_page_that_ends_behind_the_address_space_is_refused() {
    let mut machine = Machine::new();
    machine.physical_end = u64::MAX;
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[8] = 0xffff_f00c;
    disk.regs[9] = u32::MAX;
    disk.bar_sizes[4] = 0x100;
    assert_eq!(machine.pages(4, (0, 0x1000)), Err(PageRefusal::NoAddress));
}

#[test]
fn a_bar_above_the_addresses_of_the_cpu_is_refused_as_a_whole() {
    let mut machine = Machine::new();
    machine.physical_end = REGISTERS + 0x4000;
    assert!(machine.registers().is_ok());

    // The last page is above them, and none of the others is given out either.
    machine.physical_end -= 1;
    for request in [(0, 0x1000), (0x4000, 0x1000), (0, 0)] {
        assert_eq!(machine.pages(4, request), Err(PageRefusal::NoAddress));
    }
    assert_eq!(
        machine.pages(1, (0x1000, 0x1000)),
        Err(PageRefusal::MessageTable),
        "another BAR lies below"
    );
}

/// What the disk may answer to after `change`, with the network card at 02:00.0 beside
/// it. The card has memory in BAR 0 and ports in BAR 1.
fn decoding_after(
    change: impl FnOnce(&mut FakeFunction, &mut FakeFunction),
) -> Result<Decoding, GroupRefusal> {
    let mut config = FakeConfig::default();
    disk(&mut config);
    let mut card = config
        .add(addr(2, 0, 0), ident(0x1234, 1, 0x02_00_00))
        .clone();
    card.regs[4] = 0x9000_0000;
    card.bar_sizes[0] = 0x1000;
    card.regs[5] = 0x7001;
    card.bar_sizes[1] = 0x100;
    change(config.functions.get_mut(&(1, 0, 0)).unwrap(), &mut card);
    config.functions.insert((2, 0, 0), card);
    check(&surveys(&mut config), WHOLE)
}

const BOTH: Decoding = Decoding {
    memory: true,
    ports: true,
};

#[test]
fn a_function_with_a_memory_bar_in_a_wrong_place_is_refused() {
    use GroupRefusal::Addresses;
    assert_eq!(decoding_after(|_, _| ()), Ok(BOTH));
    // BAR 2 is free in the disk, and so is BAR 3.
    let with_bar = |value: u32, size: u64| {
        decoding_after(|disk, _| {
            disk.regs[6] = value;
            disk.bar_sizes[2] = size;
        })
    };
    assert_eq!(with_bar(0, 0x100), Err(Addresses), "no address");
    assert_eq!(with_bar(0x4, 0x100), Err(Addresses), "none in 64 bits");
    assert_eq!(with_bar(0, 0), Ok(BOTH), "no BAR");
    assert_eq!(with_bar(0x2, 0x100), Err(Addresses), "a reserved type");
    assert_eq!(with_bar(0x9100_0080, 0x100), Err(Addresses), "a bad size");
    assert_eq!(with_bar(0x9100_0000, 0x100), Ok(BOTH), "of its own");
    assert_eq!(with_bar(0x9000_0f00, 0x100), Err(Addresses), "the card");
    assert_eq!(with_bar(0x9000_1000, 0x100), Ok(BOTH), "behind the card");
    assert_eq!(with_bar(0x8f00_0000, 0x200_0000), Err(Addresses), "around");
}

#[test]
fn an_enabled_rom_answers_with_the_memory_bars() {
    use GroupRefusal::Addresses;
    for (value, expected) in [
        (0x9000_0000 | 1, Err(Addresses)),
        (0x9100_0000 | 1, Ok(BOTH)),
        (1, Err(Addresses)),
        (0x9000_0000, Ok(BOTH)),
    ] {
        let of_the_disk = decoding_after(|disk, _| {
            disk.regs[0x30 / 4] = value;
            disk.rom_size = 0x800;
        });
        assert_eq!(of_the_disk, expected, "{value:#x}");
    }

    let of_the_card = decoding_after(|_, card| {
        card.regs[0x30 / 4] = TABLE | 1;
        card.rom_size = 0x800;
    });
    assert_eq!(of_the_card, Err(Addresses));
}

#[test]
fn a_function_beside_unknown_ranges_is_refused() {
    let unknown = decoding_after(|_, card| card.regs[4] = 0x2);
    assert_eq!(unknown, Err(GroupRefusal::Addresses));
    // One without an address answers to nothing that anybody has.
    let without = decoding_after(|_, card| card.regs[4] = 0);
    assert_eq!(without, Ok(BOTH));
}

#[test]
fn ports_in_a_wrong_place_stay_off() {
    const NO_PORTS: Decoding = Decoding {
        memory: true,
        ports: false,
    };
    let with_ports = |value: u32, size: u64| {
        decoding_after(|disk, _| {
            disk.regs[6] = value;
            disk.bar_sizes[2] = size;
        })
    };
    assert_eq!(with_ports(0x6101, 0x20), Ok(BOTH), "of their own");
    assert_eq!(with_ports(1, 0x20), Ok(NO_PORTS), "no address");
    assert_eq!(with_ports(0x6111, 0x20), Ok(NO_PORTS), "a bad size");
    assert_eq!(with_ports(0x70e1, 0x20), Ok(NO_PORTS), "the card");
    assert_eq!(with_ports(0x7101, 0x20), Ok(BOTH), "behind the card");

    let none = decoding_after(|disk, _| {
        disk.regs[4] = 0;
        disk.bar_sizes[0] = 0;
    });
    assert_eq!(none, Ok(NO_PORTS), "no ports at all");
}

#[test]
fn two_functions_with_the_same_range_get_nothing() {
    let mut machine = Machine::new();
    let twin = machine.config.functions[&(1, 0, 0)].clone();
    machine.config.functions.insert((2, 0, 0), twin);

    let all = surveys(&mut machine.config);
    assert_eq!(all[0].bars, all[1].bars);
    assert_eq!(machine.registers(), Err(PageRefusal::OtherFunction));
    assert_eq!(
        ports_in(&all, 0, Some(&[])),
        Err(PortRefusal::OtherFunction)
    );
}

#[test]
fn a_function_without_a_message_table_gets_no_pages() {
    let mut machine = Machine::new();
    let disk = machine.config.functions.get_mut(&(1, 0, 0)).unwrap();
    disk.regs[0x80 / 4] = 0xa0_09;
    assert_eq!(machine.registers(), Err(PageRefusal::MessageTable));
}

/// Each step adds a reason that comes earlier than all before it.
#[test]
fn the_first_reason_for_a_page_wins() {
    use PageRefusal::{MessageTable, NoAddress, NoBar, OtherFunction, Range, Reserved};
    let mut machine = Machine::new();
    let table = u64::from(TABLE) + 0x1000;
    let page = (0x1000, 0x1000);
    let set = |machine: &mut Machine, index: usize, value: u32| {
        machine.config.functions.get_mut(&(1, 0, 0)).unwrap().regs[index] = value;
    };

    set(&mut machine, 0x84 / 4, 0x3000 | 1);
    machine.memory.push(Occupied::Memory(table..table + 0x1000));
    assert_eq!(machine.pages(1, page), Err(Reserved));
    let other = machine
        .config
        .add(addr(2, 0, 0), ident(0x1234, 1, 0x02_00_00));
    other.regs[4] = low32(table);
    other.bar_sizes[0] = 0x1000;
    assert_eq!(machine.pages(1, page), Err(OtherFunction));
    set(&mut machine, 0x84 / 4, 0x1000 | 1);
    assert_eq!(machine.pages(1, page), Err(MessageTable));
    assert_eq!(machine.pages(1, (0x1000, 0x800)), Err(Range));
    machine.controllers = None;
    assert_eq!(
        machine.pages(1, (0x1000, 0x800)),
        Err(PageRefusal::UnknownPlatform)
    );
    set(&mut machine, 5, 0);
    assert_eq!(machine.pages(1, (0x1000, 0x800)), Err(NoAddress));
    assert_eq!(machine.pages(0, (0x1000, 0x800)), Err(NoBar));
}

#[test]
fn the_first_reason_for_ports_wins() {
    use PortRefusal::{NoBar, OtherFunction, Range, Reserved, UnknownPlatform};
    let mut config = FakeConfig::default();
    disk(&mut config);
    let firmware = Some(core::slice::from_ref(&(0x6000..0x6001)));
    assert_eq!(ports_in(&surveys(&mut config), 0, firmware), Err(Reserved));
    let other = config.add(addr(2, 0, 0), ident(0x1234, 1, 0x02_00_00));
    other.regs[4] = 0x6001;
    other.bar_sizes[0] = 0x20;
    let all = surveys(&mut config);
    assert_eq!(ports_in(&all, 0, firmware), Err(OtherFunction));
    assert_eq!(ports_in(&all, 0, None), Err(UnknownPlatform));
    config.functions.get_mut(&(1, 0, 0)).unwrap().regs[4] = 0x0f01;
    let all = surveys(&mut config);
    assert_eq!(ports_in(&all, 0, None), Err(Range));
    assert_eq!(ports_in(&all, 1, None), Err(NoBar));
}

#[test]
fn the_first_reason_against_a_function_wins() {
    use GroupRefusal::{
        Addresses, Class, Header, NoMsix, NoReset, Power, ScanCut, SeveralFunctions,
    };
    let mut config = FakeConfig::default();
    // BAR 2 has no address.
    disk(&mut config).bar_sizes[2] = 0x100;
    for (index, value, expected) in [
        (6, 0, Addresses),
        (0x44 / 4, 0, NoReset),
        (0x84 / 4, 0x4001, NoMsix),
        (0xa4 / 4, 3, Power),
        (3, 0x80 << 16, SeveralFunctions),
        (2, 0x05_00_00_00, Class),
        (3, 0x81 << 16, Header),
    ] {
        config.functions.get_mut(&(1, 0, 0)).unwrap().regs[index] = value;
        assert_eq!(check(&surveys(&mut config), WHOLE), Err(expected));
    }
    assert_eq!(
        check(&surveys(&mut config), Scan { cut: true, ..WHOLE }),
        Err(ScanCut)
    );
}

#[test]
fn a_firmware_table_that_cannot_be_read_refuses_pages_and_ports() {
    let mut machine = Machine::new();
    machine.controllers = None;
    assert_eq!(machine.registers(), Err(PageRefusal::UnknownPlatform));

    let all = surveys(&mut machine.config);
    assert_eq!(ports_in(&all, 0, None), Err(PortRefusal::UnknownPlatform));
}

fn ports_in(
    all: &[Survey],
    bar: u8,
    firmware: Option<&[Range<u32>]>,
) -> Result<Range<u32>, PortRefusal> {
    let platform = Platform {
        functions: all,
        memory: (),
        controllers: None,
        ports: firmware,
        physical_end: 0,
    };
    check_ports(driven(all), bar, platform)
}

/// The ports of a disk whose I/O BAR has this base and size.
fn ports_of(base: u32, size: u64) -> Result<Range<u32>, PortRefusal> {
    let mut config = FakeConfig::default();
    let disk = disk(&mut config);
    disk.regs[4] = base | 1;
    disk.bar_sizes[0] = size;
    let all = surveys(&mut config);
    ports_in(&all, 0, Some(&[]))
}

#[test]
fn ports_stay_in_their_range() {
    use PortRefusal::{NoBar, Range};
    assert_eq!(ports_of(0x6000, 0x80), Ok(0x6000..0x6080));
    assert_eq!(ports_of(0x1000, 0x100), Ok(0x1000..0x1100));
    assert_eq!(ports_of(0xff00, 0x100), Ok(0xff00..0x1_0000));

    assert_eq!(ports_of(0x6000, 0x200), Err(Range), "512 ports");
    assert_eq!(ports_of(0xff80, 0x100), Err(Range), "over the last port");
    assert_eq!(ports_of(0x1_0000, 0x20), Err(Range), "above the last port");
    assert_eq!(ports_of(0xffff_fff0, 0x20), Err(Range));
    assert_eq!(ports_of(0x0fe0, 0x20), Err(Range), "a fixed port");
    assert_eq!(ports_of(0x0cf8, 0x08), Err(Range), "configuration space");
    assert_eq!(ports_of(0, 0x20), Err(Range), "no address");

    let mut config = FakeConfig::default();
    disk(&mut config);
    let all = surveys(&mut config);
    for bar in [1, 2, 5, 6] {
        assert_eq!(ports_in(&all, bar, Some(&[])), Err(NoBar), "BAR {bar}");
    }
}

#[test]
fn ports_of_others_and_of_the_firmware_are_refused() {
    for (class, header) in [(0x02_00_00, 0), (0x06_04_00, 1)] {
        for (base, is_shared) in [(0x5fe0, false), (0x6060, true), (0x6080, false)] {
            let mut config = FakeConfig::default();
            disk(&mut config);
            let other = config.add(addr(0, 2, 0), ident(0x1234, 1, class));
            other.regs[3] = header << 16;
            other.regs[4] = base | 1;
            other.bar_sizes[0] = 0x20;
            let all = surveys(&mut config);
            assert_eq!(
                ports_in(&all, 0, Some(&[])) == Err(PortRefusal::OtherFunction),
                is_shared,
                "class {class:#x} at {base:#x}"
            );
        }
    }

    let mut config = FakeConfig::default();
    disk(&mut config);
    let all = surveys(&mut config);
    for (block, is_reserved) in [
        (0x5ffc..0x6000, false),
        (0x5ffc..0x6001, true),
        (0x607f..0x6080, true),
        (0x6080..0x6084, false),
    ] {
        let result = ports_in(&all, 0, Some(&[0x600..0x604, block.clone()]));
        assert_eq!(
            result == Err(PortRefusal::Reserved),
            is_reserved,
            "{block:x?}"
        );
    }
}
