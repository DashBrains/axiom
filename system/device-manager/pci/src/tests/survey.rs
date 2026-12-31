//! The measurement of BARs and ROMs, and what a survey keeps.

use super::*;
use crate::checks::check_decoding;
use crate::survey::{HEADER_CARDBUS, ResetMethod};

const BRIDGE: Address = Address {
    bus: 0,
    device: 2,
    function: 0,
};

fn function_at(config: &mut FakeConfig, address: Address) -> Function {
    probe(config, address).unwrap()
}

fn registers(config: &FakeConfig, address: Address) -> [u32; 64] {
    config.functions[&(address.bus, address.device, address.function)].regs
}

#[test]
fn a_bridge_has_two_bars_and_its_rom_elsewhere() {
    let mut config = FakeConfig::default();
    let bridge = config.add(BRIDGE, ident(0x1b36, 0x000c, 0x06_04_00));
    bridge.regs[1] = u32::from(COMMAND_IO | COMMAND_MEMORY | COMMAND_BUS_MASTER);
    bridge.regs[3] = 1 << 16;
    bridge.regs[4] = 0x8100_0000;
    bridge.bar_sizes[0] = 0x1000;
    bridge.regs[6] = 0x00_02_01_00; // Bus numbers, which look like a BAR.
    bridge.regs[12] = 0x8200_0001; // Upper I/O limits, not a ROM.
    bridge.regs[14] = 0x8300_0001;
    bridge.rom_size = 0x800;
    let before = registers(&config, BRIDGE);

    let function = function_at(&mut config, BRIDGE);
    let bars = Bars::measure(&mut config, &function);

    let ranges: Vec<_> = bars.all().filter_map(|bar| bar.unwrap().memory()).collect();
    assert_eq!(ranges, [0x8100_0000..0x8100_1000, 0x8300_0000..0x8300_0800]);
    assert_eq!(registers(&config, BRIDGE), before);
    assert!(
        config
            .writes
            .iter()
            .all(|(register, _)| [0x10, 0x14, 0x38].contains(&register.offset)),
        "a register that is no BAR of a bridge was written"
    );
    assert!(
        config
            .command_during_probe
            .iter()
            .all(|&bits| bits == COMMAND_BUS_MASTER),
        "decoding was off, and nothing else"
    );
}

#[test]
fn a_disabled_rom_is_neither_measured_nor_written() {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[12] = 0x8300_0000;
    endpoint.rom_size = 0x1_0000;

    let function = function_at(&mut config, addr(0, 3, 0));
    let bars = Bars::measure(&mut config, &function);

    assert_eq!(bars.rom(), Ok(Bar::None));
    assert!(config.writes.iter().all(|(r, _)| r.offset != 0x30));
}

#[test]
fn bridges_with_nothing_to_measure_and_host_bridges_get_no_write() {
    for (class, header, bar, expected) in [
        (0x06_00_00, 0, 0, Ok(Bar::None)),
        (0x06_01_00, 0, 0, Ok(Bar::None)),
        (0x06_04_00, 1, 0, Ok(Bar::None)),
        // The registers have a type and no address.
        (0x06_00_00, 0, 0x4, Ok(Bar::None)),
        (0x06_04_00, 1, 0xc, Ok(Bar::None)),
        (0x06_01_00, 0, 0x1, Ok(Bar::None)),
        (0x06_00_00, 0, 0xe000_0008, Err(BarError::NotMeasured)),
        // The header type 3 does not exist.
        (0x02_00_00, 3, 0, Err(BarError::UnknownHeader)),
    ] {
        let mut config = FakeConfig::default();
        let function = config.add(BRIDGE, ident(0x8086, 1, class));
        function.regs[1] = u32::from(COMMAND_IO | COMMAND_MEMORY);
        function.regs[3] = header << 16;
        function.regs[4] = bar;
        function.bar_sizes[0] = 0x1000;

        let mut trace = CommandTrace {
            config,
            commands: 0,
            fixed: 0,
        };
        let function = probe(&mut trace, BRIDGE).unwrap();
        let bars = Bars::measure(&mut trace, &function);

        assert_eq!(bars.get(0), expected, "class {class:#x}, header {header}");
        assert_eq!(trace.commands, 0);
        assert!(trace.config.writes.is_empty());
    }
}

/// Counts writes to the command register, some of whose bits can be fixed.
struct CommandTrace {
    config: FakeConfig,
    commands: usize,
    fixed: u16,
}

impl ConfigRead for CommandTrace {
    fn read32(&mut self, register: Register) -> u32 {
        self.config.read32(register)
    }
}

impl ConfigSpace for CommandTrace {
    fn write32(&mut self, register: Register, value: u32) {
        if register.offset == COMMAND {
            self.commands += 1;
            let value = value | u32::from(self.fixed);
            self.config.write32(register, value);
            return;
        }
        self.config.write32(register, value);
    }

    fn write16(&mut self, register: Register, value: u16) {
        self.config.write16(register, value);
    }
}

#[test]
fn no_bar_is_probed_while_the_function_keeps_decoding() {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[1] = u32::from(COMMAND_MEMORY);
    endpoint.regs[4] = 0x8000_0000;
    endpoint.bar_sizes[0] = 0x1000;
    let mut config = CommandTrace {
        config,
        commands: 0,
        fixed: COMMAND_MEMORY,
    };

    let function = probe(&mut config, addr(0, 3, 0)).unwrap();
    let bars = Bars::measure(&mut config, &function);

    assert_eq!(bars.get(0), Err(BarError::NotMeasured));
    assert!(config.config.writes.is_empty());
}

/// A function of `class` with these decoding bits fixed. It has a memory BAR,
/// a 64-bit one above 4 GiB, ports, an unused BAR, and an enabled ROM.
fn with_fixed_bits(class: u32, fixed: u16) -> (Bars, Vec<u8>) {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, class));
    endpoint.regs[1] = u32::from(COMMAND_IO | COMMAND_MEMORY);
    endpoint.regs[4] = 0x8000_0000;
    endpoint.regs[5] = 0xc;
    endpoint.regs[6] = 0xc0;
    endpoint.regs[7] = 0x6001;
    endpoint.regs[8] = 0x4;
    endpoint.regs[12] = 0x8100_0001;
    endpoint.bar_sizes = [0x1000, 0x4000, 0, 0x20, 0x1000, 0];
    endpoint.rom_size = 0x800;
    let before = registers(&config, addr(0, 3, 0));
    let mut config = CommandTrace {
        config,
        commands: 0,
        fixed,
    };

    let function = probe(&mut config, addr(0, 3, 0)).unwrap();
    let bars = Bars::measure(&mut config, &function);
    assert_eq!(registers(&config.config, addr(0, 3, 0)), before);

    let mut written: Vec<_> = config.config.writes.iter().map(|(r, _)| r.offset).collect();
    written.dedup();
    (bars, written)
}

#[test]
fn a_fixed_decoding_bit_hides_only_the_registers_of_its_kind() {
    use BarError::NotMeasured;
    let memory = |base, size| Bar::Memory {
        base,
        size,
        prefetchable: false,
        is_64: false,
    };
    let ports = Bar::Io {
        base: 0x6000,
        size: 0x20,
    };

    let (bars, written) = with_fixed_bits(0x0c_05_00, COMMAND_MEMORY);
    assert_eq!(bars.get(0), Err(NotMeasured));
    assert_eq!(bars.get(1), Err(NotMeasured), "only the upper half is set");
    assert_eq!(bars.get(3), Ok(ports));
    assert_eq!(bars.get(4), Ok(Bar::None));
    assert_eq!(bars.rom(), Err(NotMeasured));
    assert_eq!(written, [0x1c]);

    let (bars, written) = with_fixed_bits(0x0c_05_00, COMMAND_IO);
    assert_eq!(bars.get(0), Ok(memory(0x8000_0000, 0x1000)));
    assert_eq!(
        bars.get(1).unwrap().memory(),
        Some(0xc0_0000_0000..0xc0_0000_4000)
    );
    assert_eq!(bars.get(3), Err(NotMeasured));
    assert_eq!(bars.get(4), Ok(Bar::None), "it has no address");
    assert_eq!(bars.rom(), Ok(memory(0x8100_0000, 0x800)));
    assert!(written.iter().all(|offset| ![0x1c, 0x20].contains(offset)));

    // Behind a bridge there is more than its own registers.
    let (bars, written) = with_fixed_bits(0x06_80_00, COMMAND_IO);
    assert!(bars.all().all(|bar| bar == Err(NotMeasured)));
    assert_eq!(written, []);
}

#[test]
fn a_function_with_fixed_decoding_and_no_address_has_no_ranges() {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 20, 0), ident(0x1022, 0x790b, 0x0c_05_00));
    endpoint.regs[1] = 0x0403;
    endpoint.regs[12] = 1;
    endpoint.rom_size = 0x800;
    let mut config = CommandTrace {
        config,
        commands: 0,
        fixed: COMMAND_IO | COMMAND_MEMORY,
    };

    let function = probe(&mut config, addr(0, 20, 0)).unwrap();
    let bars = Bars::measure(&mut config, &function);
    assert!(bars.all().all(|bar| bar == Ok(Bar::None)));
    assert!(config.config.writes.is_empty());
}

#[test]
fn a_cardbus_bridge_has_one_bar_and_no_rom() {
    let mut config = FakeConfig::default();
    let bridge = config.add(BRIDGE, ident(0x1180, 0x0476, 0x06_07_00));
    bridge.regs[1] = u32::from(COMMAND_IO | COMMAND_MEMORY) | STATUS_CAPABILITIES;
    bridge.regs[3] = 2 << 16;
    bridge.regs[4] = 0x8100_0000;
    bridge.bar_sizes[0] = 0x1000;
    // Its windows for the card behind it, and an I/O limit where other
    // headers point to their capabilities.
    bridge.regs[7] = 0x9000_0000;
    bridge.regs[12] = 0x8200_0001;
    bridge.regs[0x34 / 4] = 0x40;
    bridge.regs[0x40 / 4] = 0x14;
    bridge.regs[14] = 0x8300_0001;
    let before = registers(&config, BRIDGE);

    let function = function_at(&mut config, BRIDGE);
    let bars = Bars::measure(&mut config, &function);

    let ranges: Vec<_> = bars.all().filter_map(|bar| bar.unwrap().memory()).collect();
    assert_eq!(ranges, core::slice::from_ref(&(0x8100_0000..0x8100_1000)));
    assert_eq!(registers(&config, BRIDGE), before);
    assert!(config.writes.iter().all(|(r, _)| r.offset == 0x10));
}

#[test]
fn a_function_with_enhanced_allocation_has_unknown_ranges() {
    for (class, header_type) in [(0x02_00_00, 0), (0x06_04_00, 1), (0x06_00_00, 0)] {
        for (id, is_known) in [(0x14, false), (0x09, true)] {
            let mut config = FakeConfig::default();
            let function = config.add(BRIDGE, ident(0x177d, 0xa01e, class));
            function.regs[1] = STATUS_CAPABILITIES;
            function.regs[3] = header_type << 16;
            function.regs[0x34 / 4] = 0x40;
            function.regs[0x40 / 4] = header(0x01, 0x50);
            function.regs[0x50 / 4] = header(id, 0);

            let function = function_at(&mut config, BRIDGE);
            let expected = if is_known {
                Ok(Bar::None)
            } else {
                Err(BarError::EnhancedAllocation)
            };
            let bars = Bars::measure(&mut config, &function);
            assert!(bars.all().all(|bar| bar == expected), "class {class:#x}");
        }
    }
}

/// A function that answers the probe of its first two BARs with these masks.
struct Masked {
    config: FakeConfig,
    masks: [u32; 2],
}

impl ConfigRead for Masked {
    fn read32(&mut self, register: Register) -> u32 {
        self.config.read32(register)
    }
}

impl ConfigSpace for Masked {
    fn write32(&mut self, register: Register, value: u32) {
        let index = usize::from(register.offset / 4);
        if !(4..6).contains(&index) {
            self.config.write32(register, value);
            return;
        }
        let a = register.address;
        let key = (a.bus, a.device, a.function);
        let mask = self.masks[index - 4];
        let slot = &mut self.config.functions.get_mut(&key).unwrap().regs[index];
        *slot = if value == u32::MAX { mask } else { value };
    }

    fn write16(&mut self, register: Register, value: u16) {
        self.config.write16(register, value);
    }
}

/// BAR 0 of a function with these registers and answers.
fn decoded(registers: [u32; 2], masks: [u32; 2]) -> Result<Bar, BarError> {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[4..6].copy_from_slice(&registers);
    let mut config = Masked { config, masks };

    let function = probe(&mut config, addr(0, 3, 0)).unwrap();
    Bars::measure(&mut config, &function).get(0)
}

#[test]
fn a_64_bit_bar_is_as_large_as_its_lowest_address_bit() {
    let wide = |base, size| {
        Ok(Bar::Memory {
            base,
            size,
            prefetchable: false,
            is_64: true,
        })
    };
    // The function decodes 39, 36, and 32 address bits. The upper ones are 0.
    for upper in [0x7f, 0xf, 0] {
        assert_eq!(
            decoded([0x8100_0004, 0], [0xff00_0000, upper]),
            wide(0x8100_0000, 0x100_0000)
        );
    }
    // All of the lower half is 0 for a BAR of 8 GiB.
    assert_eq!(
        decoded([0x4, 0x40], [0, 0xffff_fffe]),
        wide(0x40_0000_0000, 0x2_0000_0000)
    );
    // A fixed bit above the decoded ones belongs to the address.
    assert_eq!(
        decoded([0x8000_0004, 0x100], [0xffff_c004, 0x100]),
        wide(0x100_8000_0000, 0x4000)
    );
    // With a gap, the mask of a 32-bit BAR says nothing.
    assert_eq!(
        decoded([0x8100_0000, 0], [0x7f00_0000, 0]),
        Err(BarError::BadSize)
    );
}

#[test]
fn an_address_is_a_multiple_of_the_size_and_its_range_ends() {
    use BarError::BadSize;
    for (registers, masks) in [
        // 32-bit memory. The second one would end above 4 GiB.
        ([0x8000_1000, 0], [0xffff_e000, 0]),
        ([0xffff_f000, 0], [0xffff_e000, 0]),
        // 64-bit memory, and one that ends behind the last address.
        ([0x8000_1004, 0], [0xffff_c000, !0]),
        ([0xffff_c004, !0], [0xffff_c000, !0]),
        // Ports, and those that end behind the last one with 32 bits.
        ([0x6011, 0], [0xffff_ffe0, 0]),
        ([0xffff_fffd, 0], [0xffff_fffc, 0]),
    ] {
        assert_eq!(decoded(registers, masks), Err(BadSize), "{registers:x?}");
    }

    let last = decoded([0xffff_e000, 0], [0xffff_e000, 0]).unwrap();
    assert_eq!(last.memory(), Some(0xffff_e000..0x1_0000_0000));
    // Address 0 is no range, whatever the size is.
    let none = decoded([0x4, 0], [0xffff_c000, !0]).unwrap();
    assert!(matches!(none, Bar::Memory { size: 0x4000, .. }));
    assert_eq!(none.memory(), None);

    // A ROM below its own size.
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[12] = 0x8300_0801;
    endpoint.rom_size = 0x1000;
    let function = function_at(&mut config, addr(0, 3, 0));
    assert_eq!(Bars::measure(&mut config, &function).rom(), Err(BadSize));
}

#[test]
fn bars_without_an_address_have_a_length_and_no_range() {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[4] = 0x4;
    endpoint.bar_sizes[0] = 0x4000;
    endpoint.regs[6] = 0x1;
    endpoint.bar_sizes[2] = 0x20;

    let memory = bar(&mut config, addr(0, 3, 0), 0).unwrap();
    assert!(matches!(memory, Bar::Memory { size: 0x4000, .. }));
    assert_eq!(memory.memory(), None);
    let io = bar(&mut config, addr(0, 3, 0), 2).unwrap();
    assert_eq!(
        io,
        Bar::Io {
            base: 0,
            size: 0x20
        }
    );
    assert_eq!(io.ports(), None);
}

/// The capabilities that a survey reads, at fixed places.
const POWER: u8 = 0x40;
const RESET: u8 = 0x50;

fn header(id: u8, next: u8) -> u32 {
    u32::from(id) | u32::from(next) << 8
}

fn with_reset(id: u8, registers: &[u32]) -> Survey {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[1] = STATUS_CAPABILITIES;
    endpoint.regs[0x34 / 4] = u32::from(POWER);
    endpoint.regs[usize::from(POWER / 4)] = header(1, RESET);
    endpoint.regs[usize::from(RESET / 4)] = header(id, 0) | registers[0];
    for (slot, &value) in endpoint.regs[usize::from(RESET / 4) + 1..]
        .iter_mut()
        .zip(&registers[1..])
    {
        *slot = value;
    }
    let function = probe(&mut config, addr(0, 3, 0)).unwrap();
    Survey::take(&mut config, function)
}

#[test]
fn a_reset_is_found_only_where_the_capability_announces_it() {
    let express = with_reset(0x10, &[0, 1 << 28, 0x2810]);
    assert_eq!(express.reset, Some(ResetMethod::Express(RESET)));
    assert_eq!(
        express.settings.device_control,
        Some((RESET + 8, 0x2810)),
        "the control word without the status beside it"
    );

    let without = with_reset(0x10, &[0, !(1 << 28), 0x2810]);
    assert_eq!(without.reset, None);
    assert!(without.settings.device_control.is_some());

    let advanced = with_reset(0x13, &[0x03_06_00_00, 0]);
    assert_eq!(advanced.reset, Some(ResetMethod::Advanced(RESET)));
    for incomplete in [0, 1, 2] {
        let survey = with_reset(0x13, &[(incomplete << 24) | 0x06_00_00, 0]);
        assert_eq!(survey.reset, None, "capabilities {incomplete}");
    }
    for (length, is_whole) in [(0, false), (5, false), (7, true)] {
        let survey = with_reset(0x13, &[(3 << 24) | (length << 16), 0]);
        assert_eq!(survey.reset.is_some(), is_whole, "length {length}");
    }
}

#[test]
fn cut_or_repeated_reset_capabilities_do_not_count() {
    for (id, last_whole) in [(0x10, 0xf4_u8), (0x13, 0xf8)] {
        for offset in [last_whole, last_whole + 4] {
            let mut config = FakeConfig::default();
            let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
            endpoint.regs[1] = STATUS_CAPABILITIES;
            endpoint.regs[0x34 / 4] = u32::from(offset);
            endpoint.regs[usize::from(offset / 4)] = 0x03_06_00_00 | header(id, 0);
            if offset < 0xfc {
                endpoint.regs[usize::from(offset / 4) + 1] = 1 << 28;
            }
            let function = probe(&mut config, addr(0, 3, 0)).unwrap();
            let survey = Survey::take(&mut config, function);
            assert_eq!(survey.reset.is_some(), offset == last_whole, "{offset:#x}");
        }

        let mut config = FakeConfig::default();
        let endpoint = config.add(addr(0, 3, 0), ident(0x1234, 1, 0x02_00_00));
        endpoint.regs[1] = STATUS_CAPABILITIES;
        endpoint.regs[0x34 / 4] = 0x40;
        for (at, next) in [(0x40, 0x80), (0x80, 0)] {
            endpoint.regs[at / 4] = 0x03_06_00_00 | header(id, next);
            endpoint.regs[at / 4 + 1] = 1 << 28;
        }
        let function = probe(&mut config, addr(0, 3, 0)).unwrap();
        assert_eq!(Survey::take(&mut config, function).reset, None);
    }
}

#[test]
fn a_survey_has_the_revision_and_the_subsystem_of_an_endpoint() {
    for (header_type, subsystem) in [
        (0, (0x1af4, 0x1100)),
        (1, (0, 0)),
        (u32::from(HEADER_CARDBUS), (0, 0)),
    ] {
        let mut config = FakeConfig::default();
        let endpoint = config.add(addr(0, 3, 0), ident(0x1af4, 0x1042, 0x01_00_00));
        endpoint.regs[2] |= 0x5a;
        endpoint.regs[3] = header_type << 16;
        // For a bridge these are the upper bits of an address limit.
        endpoint.regs[0x2c / 4] = 0x1100_1af4;

        let function = probe(&mut config, addr(0, 3, 0)).unwrap();
        let survey = Survey::take(&mut config, function);

        assert_eq!(survey.function.revision, 0x5a);
        assert_eq!(
            (survey.subsystem.vendor, survey.subsystem.device),
            subsystem,
            "header type {header_type}"
        );
    }
}

#[test]
fn a_survey_changes_no_register() {
    let mut config = FakeConfig::default();
    let endpoint = config.add(addr(0, 3, 0), ident(0x1af4, 0x1042, 0x01_00_00));
    endpoint.regs[1] = 0x0507 | STATUS_CAPABILITIES;
    endpoint.regs[3] = 0x00_00_40_10;
    endpoint.regs[4] = 0x6001;
    endpoint.bar_sizes[0] = 0x80;
    endpoint.regs[5] = 0x8000_0000;
    endpoint.bar_sizes[1] = 0x1000;
    endpoint.regs[8] = 0xc;
    endpoint.regs[9] = 0xc0;
    endpoint.bar_sizes[4] = 0x4000;
    endpoint.regs[12] = 0x8100_0001;
    endpoint.rom_size = 0x1_0000;
    endpoint.regs[0x34 / 4] = 0x40;
    endpoint.regs[0x40 / 4] = 0xc001_0000 | header(0x11, 0);
    endpoint.regs[0x44 / 4] = 1;
    endpoint.regs[0x48 / 4] = 0x801;
    let before = registers(&config, addr(0, 3, 0));

    let function = probe(&mut config, addr(0, 3, 0)).unwrap();
    let survey = Survey::take(&mut config, function);

    assert_eq!(registers(&config, addr(0, 3, 0)), before);
    assert_eq!(survey.settings.command, 0x0507);
    assert_eq!(survey.settings.line_and_latency, 0x4010);
    assert_eq!(survey.settings.bars, [0x6001, 0x8000_0000, 0, 0, 0xc, 0xc0]);
    let (_, layout) = survey.msix().unwrap();
    assert_eq!(
        layout.pending,
        BarRegion {
            physical: 0x8000_0800,
            bytes: 8
        }
    );
    assert!(survey.bars.contain(&(0xc0_0000_1000..0xc0_0000_4000)));
    assert!(!survey.bars.contain(&(0xc0_0000_1000..0xc0_0000_4001)));
}

/// A function that never takes some of the command bits.
struct Refusing {
    config: FakeConfig,
    refused: u16,
}

impl ConfigRead for Refusing {
    fn read32(&mut self, register: Register) -> u32 {
        self.config.read32(register)
    }
}

impl ConfigSpace for Refusing {
    fn write32(&mut self, register: Register, value: u32) {
        let mut value = value;
        if register.offset == COMMAND {
            value &= !u32::from(self.refused);
        }
        self.config.write32(register, value);
    }

    fn write16(&mut self, register: Register, value: u16) {
        self.config.write16(register, value);
    }
}

const MEMORY_BAR: (u32, u64) = (0x8000_0000, 0x100);
const PORT_BAR: (u32, u64) = (0xc001, 0x100);

/// Lets a function with these BARs, each a register and a size, answer, and returns whether it took
/// that, and its command register afterward.
fn started(bars: [(u32, u64); 2], refused: u16) -> (bool, u16) {
    let mut config = FakeConfig::default();
    let at = addr(0, 3, 0);
    let endpoint = config.add(at, ident(0x1234, 1, 0x02_00_00));
    endpoint.regs[1] = u32::from(COMMAND_INTX_DISABLE);
    for (index, (value, size)) in bars.into_iter().enumerate() {
        endpoint.regs[4 + index] = value;
        endpoint.bar_sizes[index] = size;
    }
    let function = function_at(&mut config, at);
    let survey = Survey::take(&mut config, function);

    let mut config = Refusing { config, refused };
    let decoding = check_decoding(&survey, &[survey]).unwrap();
    let is_taken = survey.start_decoding(&mut config, decoding);
    (is_taken, command(&mut config, at))
}

#[test]
fn a_function_answers_to_the_kinds_of_bars_that_it_has() {
    const NONE: (u32, u64) = (0, 0);
    let quiet = COMMAND_INTX_DISABLE;

    for (bars, decoding) in [
        ([MEMORY_BAR, PORT_BAR], COMMAND_MEMORY | COMMAND_IO),
        ([MEMORY_BAR, NONE], COMMAND_MEMORY),
        ([PORT_BAR, NONE], COMMAND_IO),
        // Ports without an address, alone and beside others.
        ([(1, 0x100), NONE], 0),
        ([PORT_BAR, (1, 0x100)], 0),
        ([NONE, NONE], 0),
    ] {
        assert_eq!(started(bars, 0), (true, quiet | decoding), "{bars:x?}");
        // A bit that the function does not need may be fixed.
        let others = !decoding & (COMMAND_MEMORY | COMMAND_IO);
        assert_eq!(started(bars, others), (true, quiet | decoding), "{bars:x?}");
    }
}

#[test]
fn a_function_that_refuses_to_answer_is_left_as_it_was() {
    for refused in [COMMAND_MEMORY, COMMAND_IO, COMMAND_MEMORY | COMMAND_IO] {
        assert_eq!(
            started([MEMORY_BAR, PORT_BAR], refused),
            (false, COMMAND_INTX_DISABLE)
        );
    }
}
