//! The measurement of BARs and ROMs, and what a survey keeps.

use super::*;
use crate::survey::ResetMethod;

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
            is_stuck: false,
        };
        let function = probe(&mut trace, BRIDGE).unwrap();
        let bars = Bars::measure(&mut trace, &function);

        assert_eq!(bars.get(0), expected, "class {class:#x}, header {header}");
        assert_eq!(trace.commands, 0);
        assert!(trace.config.writes.is_empty());
    }
}

/// Counts writes to the command register, and can drop them.
struct CommandTrace {
    config: FakeConfig,
    commands: usize,
    is_stuck: bool,
}

impl ConfigSpace for CommandTrace {
    fn read32(&mut self, register: Register) -> u32 {
        self.config.read32(register)
    }

    fn write32(&mut self, register: Register, value: u32) {
        if register.offset == COMMAND {
            self.commands += 1;
            if self.is_stuck {
                return;
            }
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
        is_stuck: true,
    };

    let function = probe(&mut config, addr(0, 3, 0)).unwrap();
    let bars = Bars::measure(&mut config, &function);

    assert_eq!(bars.get(0), Err(BarError::NotMeasured));
    assert!(config.config.writes.is_empty());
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
