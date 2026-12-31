use std::collections::HashMap;

use super::*;

mod checks;
mod reset;
mod screen;
mod start;
mod survey;
mod virtio;

/// A fake function: 64 config dwords, plus the size of each BAR (0 = none),
/// so writing all-ones to a BAR reads back its size mask. The size of a
/// 64-bit BAR sits in its lower slot.
#[derive(Clone)]
struct FakeFunction {
    regs: [u32; 64],
    bar_sizes: [u64; 6],
    rom_size: u32,
}

impl FakeFunction {
    /// Whether BAR `bar` is the upper dword of a 64-bit BAR: the hardware
    /// knows its own layout, so walk the BARs from the first.
    fn is_upper_half(&self, bar: usize) -> bool {
        let mut slot = 0;
        while slot < bar {
            let is_64 = self.regs[4 + slot] & 0x7 == 0x4;
            if is_64 && slot + 1 == bar {
                return true;
            }
            slot += if is_64 { 2 } else { 1 };
        }
        false
    }
}

/// The identification registers of a fake function.
struct Identity {
    vendor: u16,
    id: u16,
    class: u32,
}

fn ident(vendor: u16, id: u16, class: u32) -> Identity {
    Identity { vendor, id, class }
}

/// The low 32 bits of `value`.
fn low32(value: u64) -> u32 {
    u32::try_from(value & u64::from(u32::MAX)).unwrap()
}

#[derive(Default)]
struct FakeConfig {
    functions: HashMap<(u8, u8, u8), FakeFunction>,
    reads: usize,
    /// Command register values seen while a BAR was written all-ones.
    command_during_probe: Vec<u16>,
    /// Every 32-bit write except those to a command register.
    writes: Vec<(Register, u32)>,
}

impl FakeConfig {
    fn add(&mut self, address: Address, identity: Identity) -> &mut FakeFunction {
        let mut regs = [0u32; 64];
        regs[0] = (u32::from(identity.id) << 16) | u32::from(identity.vendor);
        regs[2] = identity.class << 8;

        let key = (address.bus, address.device, address.function);
        self.functions.insert(
            key,
            FakeFunction {
                regs,
                bar_sizes: [0; 6],
                rom_size: 0,
            },
        );
        self.functions.get_mut(&key).unwrap()
    }
}

impl ConfigRead for FakeConfig {
    fn read32(&mut self, register: Register) -> u32 {
        let a = register.address;
        self.reads += 1;
        match self.functions.get(&(a.bus, a.device, a.function)) {
            Some(function) => function.regs[usize::from(register.offset / 4)],
            None => u32::MAX,
        }
    }
}

impl ConfigSpace for FakeConfig {
    fn write16(&mut self, Register { address: a, offset }: Register, value: u16) {
        let Some(function) = self.functions.get_mut(&(a.bus, a.device, a.function)) else {
            return;
        };
        let dword = &mut function.regs[usize::from(offset / 4)];
        let shift = (offset & 2) * 8;
        *dword = (*dword & !(0xffff << shift)) | (u32::from(value) << shift);
    }

    fn write32(&mut self, register: Register, value: u32) {
        let a = register.address;
        let Some(function) = self.functions.get_mut(&(a.bus, a.device, a.function)) else {
            return;
        };
        let index = usize::from(register.offset / 4);
        if register.offset == COMMAND {
            function.regs[index] = (function.regs[index] & 0xffff_0000) | (value & 0xffff);
            return;
        }
        self.writes.push((register, value));
        let rom = if function.regs[3] & (0x7f << 16) == 0 {
            0x30
        } else {
            0x38
        };
        if register.offset == rom && value & !0x7ff == !0x7ff {
            self.command_during_probe.push(low_word(function.regs[1]));
            function.regs[index] = !(function.rom_size.wrapping_sub(1)) & !0x7ff;
            return;
        }
        let is_size_probe = (4..10).contains(&index) && value == u32::MAX;
        if !is_size_probe {
            function.regs[index] = value;
            return;
        }

        self.command_during_probe.push(low_word(function.regs[1]));
        let bar = index - 4;
        let low_bits = function.regs[index] & 0xf;
        function.regs[index] = if function.is_upper_half(bar) {
            let size = function.bar_sizes[bar - 1];
            low32(!(size.wrapping_sub(1)) >> 32)
        } else {
            let size = function.bar_sizes[bar];
            if size == 0 {
                0
            } else if low_bits & 1 == 1 {
                (!(low32(size) - 1)) | 1
            } else {
                (low32(!(size.wrapping_sub(1))) & !0xf) | low_bits
            }
        };
    }
}

fn addr(bus: u8, device: u8, function: u8) -> Address {
    Address::new(bus, device, function).unwrap()
}

/// One BAR out of the measurement of the whole function.
fn bar(config: &mut FakeConfig, address: Address, index: u8) -> Result<Bar, BarError> {
    let function = probe(config, address).unwrap();
    Bars::measure(config, &function).get(index)
}

#[test]
fn addresses_are_range_checked() {
    assert!(Address::new(0, 31, 7).is_some());
    assert!(Address::new(0, 32, 0).is_none());
    assert!(Address::new(0, 0, 8).is_none());
}

#[test]
fn enumeration_finds_functions_in_order_and_honors_multifunction() {
    let mut config = FakeConfig::default();
    config.add(addr(0, 0, 0), ident(0x8086, 0x29c0, 0x06_00_00));
    config.add(addr(0, 3, 0), ident(0x1af4, 0x1042, 0x01_00_00));
    // Multi-function device 31: functions 0 and 2.
    config
        .add(addr(0, 31, 0), ident(0x8086, 0x2918, 0x06_01_00))
        .regs[3] = 0x80 << 16;
    config.add(addr(0, 31, 2), ident(0x8086, 0x2922, 0x01_06_01));
    // A function 1 without the multi-function bit on function 0 is ignored.
    config.add(addr(1, 0, 0), ident(0x1234, 0x0001, 0));
    config.add(addr(1, 0, 1), ident(0x1234, 0x0002, 0));

    let mut out = [Function::default(); 16];
    let Scan { found: count, cut } = enumerate(&mut config, &mut out);
    assert!(!cut);
    let found: Vec<_> = out[..count]
        .iter()
        .map(|f| {
            (
                f.address.bus,
                f.address.device,
                f.address.function,
                f.device_id,
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (0, 0, 0, 0x29c0),
            (0, 3, 0, 0x1042),
            (0, 31, 0, 0x2918),
            (0, 31, 2, 0x2922),
            (1, 0, 0, 0x0001)
        ]
    );
    // Every function of device 31 has the bit of its function 0.
    assert_eq!(
        out[..count]
            .iter()
            .map(|f| f.multi_function)
            .collect::<Vec<_>>(),
        [false, false, true, true, false]
    );
    let sata = out[3];
    assert_eq!(
        (sata.class, sata.subclass, sata.prog_if, sata.header_type),
        (0x01, 0x06, 0x01, 0)
    );
}

#[test]
fn enumeration_stops_at_the_buffer() {
    let mut config = FakeConfig::default();
    for device in 0..10 {
        config.add(
            addr(0, device, 0),
            ident(0x1af4, 0x1000 + u16::from(device), 0),
        );
    }
    let mut out = [Function::default(); 4];
    assert_eq!(
        enumerate(&mut config, &mut out),
        Scan {
            found: 4,
            cut: true
        }
    );
    assert_eq!(out[3].device_id, 0x1003);

    // A buffer that is exactly full holds everything.
    let mut exact = [Function::default(); 10];
    assert_eq!(
        enumerate(&mut config, &mut exact),
        Scan {
            found: 10,
            cut: false
        }
    );

    // The scan is bounded: one read for each of 256 buses × 32 devices.
    let mut empty = FakeConfig::default();
    enumerate(&mut empty, &mut out);
    assert_eq!(empty.reads, 256 * 32);
}

#[test]
fn bars_decode_and_restore_state() {
    let mut config = FakeConfig::default();
    let function = config.add(addr(0, 3, 0), ident(0x1af4, 0x1042, 0x01_00_00));
    function.regs[1] = u32::from(COMMAND_MEMORY | COMMAND_BUS_MASTER);
    function.regs[4] = 0x6040 | 1; // BAR0: I/O
    function.bar_sizes[0] = 0x20;
    function.regs[5] = 0x8108_5000; // BAR1: 32-bit memory
    function.bar_sizes[1] = 0x1000;
    function.regs[8] = 0x0000_000c; // BAR4: 64-bit prefetchable
    function.regs[9] = 0xc0;
    function.bar_sizes[4] = 0x4000;
    let before = config.functions[&(0, 3, 0)].regs;
    let a = addr(0, 3, 0);

    assert_eq!(
        bar(&mut config, a, 0),
        Ok(Bar::Io {
            base: 0x6040,
            size: 0x20
        })
    );
    assert_eq!(
        bar(&mut config, a, 1),
        Ok(Bar::Memory {
            base: 0x8108_5000,
            size: 0x1000,
            prefetchable: false,
            is_64: false
        })
    );
    assert_eq!(bar(&mut config, a, 2), Ok(Bar::None));
    assert_eq!(
        bar(&mut config, a, 4),
        Ok(Bar::Memory {
            base: 0xc0_0000_0000,
            size: 0x4000,
            prefetchable: true,
            is_64: true
        })
    );
    assert_eq!(bar(&mut config, a, 6), Err(BarError::BadIndex));
    assert_eq!(
        bar(&mut config, a, 5),
        Ok(Bar::None),
        "the upper half of BAR 4 is not a BAR of its own"
    );
    assert_eq!(
        config.functions[&(0, 3, 0)].regs,
        before,
        "every BAR and the command register restored"
    );
    assert!(
        config
            .command_during_probe
            .iter()
            .all(|c| c & (COMMAND_IO | COMMAND_MEMORY) == 0),
        "decoding was off during every size probe"
    );
}

#[test]
fn a_bar_after_an_upper_half_that_looks_like_a_64_bit_bar_is_decoded() {
    let mut config = FakeConfig::default();
    let function = config.add(addr(0, 3, 0), ident(0x1af4, 0x1042, 0x01_00_00));
    function.regs[6] = 0x0000_000c; // BAR2: 64-bit prefetchable
    function.regs[7] = 0x0000_0004; // BAR3: its upper half, with type-like bits
    function.bar_sizes[2] = 0x4000;
    function.regs[8] = 0x8108_5000; // BAR4: 32-bit memory
    function.bar_sizes[4] = 0x1000;
    let before = config.functions[&(0, 3, 0)].regs;
    let a = addr(0, 3, 0);

    assert_eq!(bar(&mut config, a, 3), Ok(Bar::None));
    assert_eq!(
        bar(&mut config, a, 4),
        Ok(Bar::Memory {
            base: 0x8108_5000,
            size: 0x1000,
            prefetchable: false,
            is_64: false
        })
    );
    assert_eq!(config.functions[&(0, 3, 0)].regs, before);
}

#[test]
fn malformed_bars_are_rejected() {
    let mut config = FakeConfig::default();
    let function = config.add(addr(0, 1, 0), ident(0x1234, 1, 0));
    function.regs[4] = 0x2; // reserved memory type 1
    function.bar_sizes[0] = 0x1000;
    function.regs[9] = 0x4; // 64-bit BAR in slot 5: no upper half
    function.bar_sizes[5] = 0x1000;
    let a = addr(0, 1, 0);

    assert_eq!(bar(&mut config, a, 0), Err(BarError::ReservedType));
    assert_eq!(bar(&mut config, a, 5), Err(BarError::NoUpperHalf));

    // A 64-bit BAR whose base + size overflows.
    let function = config.functions.get_mut(&(0, 1, 0)).unwrap();
    function.regs[6] = 0xffff_f00c;
    function.regs[7] = 0xffff_ffff;
    function.bar_sizes[2] = 0x10_0000;
    assert_eq!(bar(&mut config, a, 2), Err(BarError::BadSize));
}

#[test]
fn capability_walks_are_bounded_and_aligned() {
    let mut config = FakeConfig::default();
    let function = config.add(addr(0, 3, 0), ident(0x1af4, 0x1042, 0));
    function.regs[1] = STATUS_CAPABILITIES;
    function.regs[0x34 / 4] = 0x98;
    function.regs[0x98 / 4] = 0x84_09; // vendor (9), next 0x84
    function.regs[0x84 / 4] = 0x70_09;
    function.regs[0x70 / 4] = 0x00_11; // MSI-X, end

    let mut out = [Capability { id: 0, offset: 0 }; 8];
    let count = capabilities(&mut config, addr(0, 3, 0), &mut out);

    assert_eq!(
        out[..count],
        [
            Capability {
                id: 9,
                offset: 0x98
            },
            Capability {
                id: 9,
                offset: 0x84
            },
            Capability {
                id: 0x11,
                offset: 0x70
            }
        ]
    );

    // A cycle is cut off at MAX_CAPABILITIES.
    let function = config.functions.get_mut(&(0, 3, 0)).unwrap();
    function.regs[0x70 / 4] = 0x98_11;
    let mut big = [Capability { id: 0, offset: 0 }; 100];
    assert_eq!(
        capabilities(&mut config, addr(0, 3, 0), &mut big),
        MAX_CAPABILITIES
    );

    // A pointer into the standard header ends the walk; low bits are masked.
    let function = config.functions.get_mut(&(0, 3, 0)).unwrap();
    function.regs[0x70 / 4] = 0x3b_11;
    assert_eq!(capabilities(&mut config, addr(0, 3, 0), &mut out), 3);
}

#[test]
fn a_function_without_the_list_bit_has_no_capabilities() {
    let mut config = FakeConfig::default();
    config.add(addr(0, 4, 0), ident(0x1234, 2, 0)).regs[0x34 / 4] = 0x40;
    let mut out = [Capability { id: 0, offset: 0 }; 4];

    assert_eq!(capabilities(&mut config, addr(0, 4, 0), &mut out), 0);
}

#[test]
fn narrow_reads_select_the_right_bytes() {
    let mut config = FakeConfig::default();
    config.add(addr(0, 0, 0), ident(0xabcd, 0x1234, 0x0c_03_30));
    let a = addr(0, 0, 0);
    assert_eq!(read16(&mut config, a, 0), 0xabcd);
    assert_eq!(read16(&mut config, a, 2), 0x1234);
    assert_eq!(read8(&mut config, a, 0x0b), 0x0c);
    assert_eq!(read8(&mut config, a, 0x09), 0x30);
}

#[test]
fn a_config_field_is_aligned_and_below_256() {
    let mut config = FakeConfig::default();
    let regs = &mut config.add(addr(0, 0, 0), ident(0xabcd, 0x1234, 0)).regs;
    regs[63] = 0x4433_2211;

    for width in 0..=8 {
        for offset in (0..=260).chain([1 << 8 | 4, 1 << 16, 1 << 31, u32::MAX - 3, u32::MAX]) {
            let is_allowed =
                matches!(width, 1 | 2 | 4) && offset.is_multiple_of(width) && offset < 256;
            assert_eq!(
                ConfigField::new(offset, width).is_some(),
                is_allowed,
                "{width} bytes at {offset}"
            );
        }
    }
    assert_eq!(ConfigField::new(0, 1 << 8 | 1), None);

    for (offset, width, value) in [
        (0, 4, 0x1234_abcd),
        (0, 2, 0xabcd),
        (2, 2, 0x1234),
        (1, 1, 0xab),
        (252, 4, 0x4433_2211),
        (252, 2, 0x2211),
        (254, 2, 0x4433),
        (252, 1, 0x11),
        (253, 1, 0x22),
        (254, 1, 0x33),
        (255, 1, 0x44),
    ] {
        let field = ConfigField::new(offset, width).unwrap();
        assert_eq!(field.read(&mut config, addr(0, 0, 0)), value, "{offset}");
    }
}

#[test]
fn stopping_a_bus_master_leaves_the_rest() {
    let mut config = FakeConfig::default();
    let active = COMMAND_IO | COMMAND_MEMORY | COMMAND_INTX_DISABLE | 1 << 8;
    let regs = &mut config.add(addr(0, 0, 0), ident(0xabcd, 0x1234, 0)).regs;
    regs[1] = u32::from(active | COMMAND_BUS_MASTER);

    for _ in 0..2 {
        stop_bus_master(&mut config, addr(0, 0, 0));
        assert_eq!(command(&mut config, addr(0, 0, 0)), active);
    }
}

#[test]
fn stopping_bus_master_for_reboot_reads_back_and_retries() {
    struct CommandRegister {
        bits: u16,
        ignore_first: bool,
        reads: usize,
        writes: usize,
    }

    impl ConfigRead for CommandRegister {
        fn read32(&mut self, register: Register) -> u32 {
            assert_eq!(register, addr(0, 0, 0).register(COMMAND));
            self.reads += 1;
            u32::from(self.bits)
        }
    }

    impl ConfigSpace for CommandRegister {
        fn write32(&mut self, register: Register, value: u32) {
            assert_eq!(register, addr(0, 0, 0).register(COMMAND));
            assert_eq!(value, u32::from(COMMAND_MEMORY));
            self.writes += 1;
            if !self.ignore_first || self.writes > 1 {
                self.bits = COMMAND_MEMORY;
            }
        }

        fn write16(&mut self, _register: Register, _value: u16) {
            panic!("reboot rewrites the command register as a doubleword");
        }
    }

    for attempts in [1, 2] {
        let mut command = CommandRegister {
            bits: COMMAND_MEMORY | COMMAND_BUS_MASTER,
            ignore_first: attempts == 2,
            reads: 0,
            writes: 0,
        };
        stop_bus_master_for_reboot(&mut command, addr(0, 0, 0));
        assert_eq!(command.writes, attempts);
        assert_eq!(command.reads, attempts + 1);
        assert_eq!(command.bits, COMMAND_MEMORY);
    }
}

#[test]
fn errors_describe_themselves() {
    let error: &dyn core::error::Error = &BarError::BadIndex;
    assert_eq!(error.to_string(), "no such BAR");
}

mod messages {
    use std::cell::RefCell;

    use super::*;

    const FUNCTION: Function = Function {
        address: Address {
            bus: 0,
            device: 0,
            function: 0,
        },
        vendor_id: 0x1234,
        device_id: 0x5678,
        class: 0,
        subclass: 0,
        prog_if: 0,
        revision: 0,
        header_type: 0,
        multi_function: false,
    };

    fn layout(msix: &Msix, config: &mut FakeConfig) -> Result<MsixLayout, MessageError> {
        msix.layout(&Bars::measure(config, &FUNCTION))
    }

    fn fixture(pointer: u8) -> FakeConfig {
        let mut config = FakeConfig::default();
        let endpoint = config.add(
            FUNCTION.address,
            ident(FUNCTION.vendor_id, FUNCTION.device_id, 0),
        );
        endpoint.regs[1] = STATUS_CAPABILITIES | u32::from(COMMAND_IO | COMMAND_BUS_MASTER);
        endpoint.regs[0x34 / 4] = u32::from(pointer);
        endpoint.regs[0x10 / 4] = 0x8000_0000;
        endpoint.regs[0x14 / 4] = 0x9000_0000;
        endpoint.bar_sizes = [0x10000, 0x10000, 0, 0, 0, 0];
        config
    }

    fn register(offset: u8) -> Register {
        FUNCTION.address.register(offset)
    }

    fn header(id: u8, next: u8, control: u16) -> u32 {
        u32::from(id) | (u32::from(next) << 8) | (u32::from(control) << 16)
    }

    #[test]
    fn rejects_invalid_pointers_loops_and_duplicates() {
        let mut config = fixture(0x3f);
        assert_eq!(
            MessageCapabilities::quiet(&mut config, FUNCTION),
            Err(MessageError::InvalidPointer)
        );
        for id in [5, 0x11] {
            let mut config = fixture(0x40);
            config.write32(register(0x40), header(id, 0x3f, 0));
            assert_eq!(
                MessageCapabilities::quiet(&mut config, FUNCTION),
                Err(MessageError::InvalidPointer)
            );

            config.write32(register(0x40), header(id, 0x80, 0));
            config.write32(register(0x80), header(1, 0x40, 0));
            assert_eq!(
                MessageCapabilities::quiet(&mut config, FUNCTION),
                Err(MessageError::CapabilityLoop)
            );

            config.write32(register(0x80), header(id, 0, 0));
            assert_eq!(
                MessageCapabilities::quiet(&mut config, FUNCTION),
                Err(MessageError::DuplicateCapability)
            );
        }
    }

    #[test]
    fn rejects_cut_structures_and_headers_inside_them() {
        for (id, control, dwords) in [
            (5, 0, 3),
            (5, 0x80, 4),
            (5, 0x100, 5),
            (5, 0x180, 6),
            (0x11, 0, 3),
        ] {
            let last_legal = 0xfc - 4 * (dwords - 1);
            let mut config = fixture(last_legal);
            config.write32(register(last_legal), header(id, 0, control));
            assert!(MessageCapabilities::quiet(&mut config, FUNCTION).is_ok());

            for cut in ((last_legal + 4)..=0xfc).step_by(4) {
                let mut config = fixture(cut);
                config.write32(register(cut), header(id, 0, control));
                assert_eq!(
                    MessageCapabilities::quiet(&mut config, FUNCTION),
                    Err(MessageError::InvalidCapabilityLength)
                );
            }

            let mut config = fixture(0x40);
            config.write32(register(0x40), header(id, 0x44, control));
            config.write32(register(0x44), header(1, 0, 0));
            assert_eq!(
                MessageCapabilities::quiet(&mut config, FUNCTION),
                Err(MessageError::InvalidCapabilityLength)
            );

            let mut config = fixture(0x44);
            config.write32(register(0x44), header(1, 0x40, 0));
            config.write32(register(0x40), header(id, 0, control));
            assert_eq!(
                MessageCapabilities::quiet(&mut config, FUNCTION),
                Err(MessageError::InvalidCapabilityLength)
            );
        }

        let mut config = fixture(0x40);
        config.write32(register(0x40), header(5, 0, 0x000c));
        assert_eq!(
            MessageCapabilities::quiet(&mut config, FUNCTION),
            Err(MessageError::InvalidMsiControl)
        );
    }

    #[test]
    fn accepts_capability_pointers_with_reserved_low_bits() {
        let mut config = fixture(0x41);
        config.write32(register(0x40), header(5, 0x83, 0));
        config.write32(register(0x80), header(0x11, 0, 0));

        let capabilities = MessageCapabilities::quiet(&mut config, FUNCTION).unwrap();
        assert!(capabilities.msi.is_some());
        assert!(capabilities.msix.is_some());
    }

    #[test]
    fn quiet_leaves_a_bridge_untouched() {
        let mut config = fixture(0x40);
        let bridge = Function {
            header_type: 1,
            ..FUNCTION
        };
        config.write32(register(0x40), header(5, 0, 1));

        assert_eq!(
            MessageCapabilities::quiet(&mut config, bridge),
            Err(MessageError::UnsupportedHeader)
        );
        assert_eq!(config.reads, 0);
        assert_eq!(
            command(&mut config, FUNCTION.address),
            COMMAND_IO | COMMAND_BUS_MASTER
        );
        assert_eq!(read16(&mut config, FUNCTION.address, 0x42), 1);
    }

    #[test]
    fn quiet_stops_an_endpoint_without_the_capabilities_status_bit() {
        let mut config = fixture(0x40);
        config.functions.get_mut(&(0, 0, 0)).unwrap().regs[1] &= !STATUS_CAPABILITIES;
        config.write32(register(0x40), header(5, 0, 1));

        let capabilities = MessageCapabilities::quiet(&mut config, FUNCTION).unwrap();
        assert_eq!(
            capabilities,
            MessageCapabilities {
                msi: None,
                msix: None
            }
        );
        assert_eq!(config.reads, 2);
        assert_eq!(
            command(&mut config, FUNCTION.address),
            COMMAND_IO | COMMAND_INTX_DISABLE
        );
    }

    #[test]
    fn quiet_stops_an_endpoint_with_a_loop_without_programming_the_list() {
        let mut config = fixture(0x40);
        config.write32(register(0x40), header(5, 0x80, 1));
        config.write32(register(0x80), header(1, 0x80, 0));

        assert_eq!(
            MessageCapabilities::quiet(&mut config, FUNCTION),
            Err(MessageError::CapabilityLoop)
        );
        assert_eq!(
            command(&mut config, FUNCTION.address),
            COMMAND_IO | COMMAND_INTX_DISABLE
        );
        assert_eq!(read16(&mut config, FUNCTION.address, 0x42), 1);
    }

    #[test]
    fn msi_resets_the_message_count_and_clears_extended_data_when_advertised() {
        const ENABLE: u16 = 1;
        const COUNT: u16 = 0x70;
        const EXTENDED_CAPABLE: u16 = 1 << 9;
        const EXTENDED_ENABLE: u16 = 1 << 10;

        for (control, expected) in [
            (
                COUNT | EXTENDED_CAPABLE | EXTENDED_ENABLE,
                EXTENDED_CAPABLE | ENABLE,
            ),
            (COUNT | EXTENDED_ENABLE, EXTENDED_ENABLE | ENABLE),
        ] {
            let mut config = fixture(0x40);
            config.write32(register(0x40), header(5, 0, control));
            let msi = MessageCapabilities::quiet(&mut config, FUNCTION)
                .unwrap()
                .msi
                .unwrap();

            assert_eq!(
                msi.enable(
                    &mut config,
                    Message {
                        address: 0xfee0_0000,
                        data: 0x31
                    }
                ),
                Ok(())
            );
            assert_eq!(read16(&mut config, FUNCTION.address, 0x42), expected);
        }
    }

    fn write_msix_cap(config: &mut FakeConfig, [table, pending]: [u32; 2], count: u16) {
        config.write32(register(0x40), header(0x11, 0, (count - 1) | 0x8000));
        config.write32(register(0x44), table);
        config.write32(register(0x48), pending);
    }

    fn msix_cap(config: &mut FakeConfig, offsets: [u32; 2], count: u16) -> Msix {
        write_msix_cap(config, offsets, count);
        MessageCapabilities::quiet(config, FUNCTION)
            .unwrap()
            .msix
            .unwrap()
    }

    #[test]
    fn msix_checks_entire_physical_extents_and_bars() {
        let mut config = fixture(0x40);
        let maximum = msix_cap(&mut config, [0x8000, 0xff01], 2048);
        assert_eq!(
            layout(&maximum, &mut config),
            Ok(MsixLayout {
                table: BarRegion {
                    physical: 0x8000_8000,
                    bytes: 32768
                },
                pending: BarRegion {
                    physical: 0x9000_ff00,
                    bytes: 256
                },
            })
        );

        for (table, pending) in [
            (0x8008, 0xff01),
            (0x8000, 0xff09),
            (0x8006, 0xff01),
            (0x8000, 0xff07),
        ] {
            let capability = msix_cap(&mut config, [table, pending], 2048);
            assert_eq!(
                layout(&capability, &mut config),
                Err(MessageError::InvalidBarRegion)
            );
        }

        let overlap = msix_cap(&mut config, [0x8000, 0xff00], 2048);
        assert_eq!(
            layout(&overlap, &mut config),
            Err(MessageError::OverlappingMsixRegions)
        );
        config.write32(register(0x14), 0x8000_0000);
        assert_eq!(
            layout(&maximum, &mut config),
            Err(MessageError::OverlappingMsixRegions)
        );

        config.write32(register(0x14), 0);
        assert_eq!(
            layout(&maximum, &mut config),
            Err(MessageError::InvalidBarRegion)
        );
        config.functions.get_mut(&(0, 0, 0)).unwrap().bar_sizes[1] = 0x1000;
        config.write32(register(0x14), 0x1001);
        assert_eq!(
            layout(&maximum, &mut config),
            Err(MessageError::InvalidBarRegion)
        );
        config.write32(register(0x14), 0x4);
        assert_eq!(
            layout(&maximum, &mut config),
            Err(MessageError::InvalidBarRegion)
        );
    }

    #[test]
    fn msix_pending_size_rounds_up_and_accepts_adjacent_regions() {
        for (entries, pending_bytes) in [(1, 8), (64, 8), (65, 16)] {
            let table_bytes = u32::from(entries) * 16;
            for (table, pending) in [
                (0x1000, 0x1000 + table_bytes),
                (0x1000 + pending_bytes, 0x1000),
            ] {
                let mut config = fixture(0x40);
                let msix = msix_cap(&mut config, [table, pending], entries);
                assert_eq!(
                    layout(&msix, &mut config),
                    Ok(MsixLayout {
                        table: BarRegion {
                            physical: 0x8000_0000 + u64::from(table),
                            bytes: usize::from(entries) * 16,
                        },
                        pending: BarRegion {
                            physical: 0x8000_0000 + u64::from(pending),
                            bytes: usize::try_from(pending_bytes).unwrap(),
                        },
                    })
                );
            }
        }
    }

    #[test]
    fn msix_rejects_a_table_starting_inside_pending_bits_and_a_misaligned_bar() {
        let mut config = fixture(0x40);
        let msix = msix_cap(&mut config, [0x1008, 0x1000], 65);
        assert_eq!(
            layout(&msix, &mut config),
            Err(MessageError::OverlappingMsixRegions)
        );

        let msix = msix_cap(&mut config, [0x1000, 0x2000], 1);
        config.write32(register(0x10), 0x8000_1000);
        assert_eq!(
            layout(&msix, &mut config),
            Err(MessageError::Bar(BarError::BadSize))
        );
    }

    #[test]
    fn a_table_and_pending_bits_in_one_page_need_one_mapping() {
        let pages = |table: (u64, usize), pending: (u64, usize)| {
            let region = |(physical, bytes)| BarRegion { physical, bytes };
            MsixLayout {
                table: region(table),
                pending: region(pending),
            }
            .pages()
        };

        assert_eq!(
            pages((0x8000_0000, 0x20), (0x8000_0800, 8)),
            Some([0x8000_0000..0x8000_1000, 0x8000_0000..0x8000_1000])
        );
        // The pending bits lie in the last page of the table, and then in the
        // first one, with an end of their own in the page before.
        assert_eq!(
            pages((0x8000_1800, 0x1100), (0x8000_2ff0, 8)),
            Some([0x8000_1000..0x8000_3000, 0x8000_1000..0x8000_3000])
        );
        assert_eq!(
            pages((0x8000_1800, 0x1100), (0x8000_0ff0, 0x20)),
            Some([0x8000_0000..0x8000_3000, 0x8000_0000..0x8000_3000])
        );
        assert_eq!(
            pages((0x8000_1000, 0x1000), (0x8000_2000, 8)),
            Some([0x8000_1000..0x8000_2000, 0x8000_2000..0x8000_3000])
        );
        // The last page of the address space has no end.
        let last = u64::MAX - 0xfff;
        assert_eq!(pages((last, 0x20), (0x8000_0000, 8)), None);
        assert_eq!(pages((0x8000_0000, 0x20), (last, 8)), None);
    }

    #[test]
    fn msix_accepts_a_64_bit_bar_and_refuses_its_upper_half_as_an_index() {
        let mut config = fixture(0x40);
        config.write32(register(0x10), 0x8000_0004);
        config.write32(register(0x14), 0x10);

        let msix = msix_cap(&mut config, [0x1000, 0x2000], 2);
        assert_eq!(
            layout(&msix, &mut config),
            Ok(MsixLayout {
                table: BarRegion {
                    physical: 0x10_8000_1000,
                    bytes: 32
                },
                pending: BarRegion {
                    physical: 0x10_8000_2000,
                    bytes: 8
                },
            })
        );
        let upper_half = msix_cap(&mut config, [1, 0x2000], 1);
        assert_eq!(
            layout(&upper_half, &mut config),
            Err(MessageError::InvalidBarRegion)
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Access {
        Config32(u8, u32),
        Config16(u8, u16),
        TableWrite(usize, u32),
        TableRead(usize),
    }

    struct TraceConfig<'a> {
        config: FakeConfig,
        trace: &'a RefCell<Vec<Access>>,
    }

    impl ConfigRead for TraceConfig<'_> {
        fn read32(&mut self, register: Register) -> u32 {
            self.config.read32(register)
        }
    }

    impl ConfigSpace for TraceConfig<'_> {
        fn write32(&mut self, register: Register, value: u32) {
            self.trace
                .borrow_mut()
                .push(Access::Config32(register.offset, value));
            self.config.write32(register, value);
        }

        fn write16(&mut self, register: Register, value: u16) {
            self.trace
                .borrow_mut()
                .push(Access::Config16(register.offset, value));
            self.config.write16(register, value);
        }
    }

    struct TraceTable<'a> {
        words: [u32; 8],
        trace: &'a RefCell<Vec<Access>>,
        discard_at: Option<usize>,
    }

    impl MsixTable for TraceTable<'_> {
        fn read32(&mut self, offset: usize) -> u32 {
            self.trace.borrow_mut().push(Access::TableRead(offset));
            assert!(offset.is_multiple_of(4));
            self.words[offset / 4]
        }

        fn write32(&mut self, offset: usize, value: u32) {
            self.trace
                .borrow_mut()
                .push(Access::TableWrite(offset, value));
            assert!(offset.is_multiple_of(4));
            if self.discard_at != Some(offset) {
                self.words[offset / 4] = value;
            }
        }
    }

    #[test]
    fn msi_programs_all_four_layouts_with_word_writes_and_ordered_masks() {
        use Access::{Config16, Config32};
        for (wide, masked) in [(false, false), (false, true), (true, false), (true, true)] {
            const SAVED_COMMAND: u32 = 0x401;
            let trace = RefCell::new(Vec::new());
            let mut config = fixture(0x40);
            let support = (u16::from(wide) * 0x80) | (u16::from(masked) * 0x100) | 0x8004;
            let initial = support | 0x21;
            config.write32(register(0x40), header(5, 0x60, initial));
            config.write32(register(0x60), header(0x11, 0, 0x8000));
            let data = if wide { 0x4c } else { 0x48 };
            config.write32(register(data), 0xa5a5_e001);
            config.write32(register(data + 4), 0x20);
            config.write32(register(data + 8), 0x51);
            let mut config = TraceConfig {
                config,
                trace: &trace,
            };
            let caps = MessageCapabilities::quiet(&mut config, FUNCTION).unwrap();
            let msi = caps.msi.unwrap();
            let high = u32::from(wide);
            let address = (u64::from(high) << 32) | 0xfee0_0000;
            assert_eq!(
                msi.enable(
                    &mut config,
                    Message {
                        address,
                        data: 0x31
                    }
                ),
                Ok(())
            );
            assert_eq!(config.read32(register(data)), 0xa5a5_0031);
            assert_eq!(config.read32(register(data + 8)), 0x51);
            assert_eq!(read16(&mut config, FUNCTION.address, 0x40), 0x6005);

            let mut expected = vec![
                Config32(4, SAVED_COMMAND),
                Config16(0x42, initial & !1),
                Config16(0x62, 0),
            ];
            if masked {
                expected.push(Config32(data + 4, 0x21));
            }
            expected.extend([Config16(0x42, support), Config32(0x44, 0xfee0_0000)]);
            if wide {
                expected.push(Config32(0x48, high));
            }
            expected.extend([
                Config16(data, 0x31),
                Config32(4, SAVED_COMMAND | 4),
                Config16(0x42, support | 1),
            ]);
            if masked {
                expected.push(Config32(data + 4, 0x20));
                assert_eq!(msi.set_masked(&mut config, Mask::Masked), Ok(()));
                assert_eq!(msi.set_masked(&mut config, Mask::Unmasked), Ok(()));
                expected.extend([Config32(data + 4, 0x21), Config32(data + 4, 0x20)]);
                expected.push(Config32(data + 4, 0x21));
            } else {
                assert_eq!(
                    msi.set_masked(&mut config, Mask::Masked),
                    Err(MessageError::MaskUnsupported)
                );
            }
            msi.disable(&mut config);
            expected.push(Config16(0x42, support));

            assert_eq!(*trace.borrow(), expected);
            assert_eq!(
                msi.enable(
                    &mut config,
                    Message {
                        address,
                        data: 0x1_0000
                    }
                ),
                Err(MessageError::MessageDoesNotFit)
            );
            if !wide {
                assert_eq!(
                    msi.enable(
                        &mut config,
                        Message {
                            address: 1 << 32,
                            data: 0x31
                        }
                    ),
                    Err(MessageError::MessageDoesNotFit)
                );
            }
            assert_eq!(*trace.borrow(), expected);
        }
    }

    #[test]
    fn msix_programs_masks_reads_back_and_disables_in_order() {
        use Access::{Config16, Config32, TableRead, TableWrite};
        for discard_at in [None, Some(0), Some(4), Some(8)] {
            let trace = RefCell::new(Vec::new());
            let mut config = fixture(0x40);
            write_msix_cap(&mut config, [0, 0x100], 2);
            let mut config = TraceConfig {
                config,
                trace: &trace,
            };
            let msix = MessageCapabilities::quiet(&mut config, FUNCTION)
                .unwrap()
                .msix
                .unwrap();
            if discard_at.is_none() {
                // Exercise the MSI-X Enable clear in the function-mask write.
                config.config.write16(register(0x42), 0x8001);
            }
            let mut table = TraceTable {
                words: [0, 0, 0, 0x40, 0, 0, 0, 0x80],
                trace: &trace,
                discard_at,
            };
            assert_eq!(
                msix.unmask_entry(&mut table, 2),
                Err(MessageError::InvalidEntry)
            );
            assert_eq!(
                msix.pending(&mut table, usize::MAX),
                Err(MessageError::InvalidEntry)
            );

            let result = msix.enable(MsixSetup {
                config: &mut config,
                table: &mut table,
                message: Message {
                    address: 0x1_fee0_0000,
                    data: 0x32,
                },
            });
            let mut expected = vec![
                Config32(4, 0x401),
                Config16(0x42, 1),
                Config32(4, 0x403),
                Config16(0x42, 0x4001),
                TableRead(12),
                TableWrite(12, 0x41),
                TableRead(28),
                TableWrite(28, 0x81),
                TableWrite(0, 0xfee0_0000),
                TableWrite(4, 1),
                TableWrite(8, 0x32),
                TableRead(0),
                TableRead(4),
                TableRead(8),
            ];
            if discard_at.is_some() {
                assert_eq!(result, Err(MessageError::TableReadback));
            } else {
                assert_eq!(result, Ok(()));
                assert_eq!(msix.mask_entry(&mut table, 0), Ok(()));
                assert_eq!(msix.unmask_entry(&mut table, 0), Ok(()));
                msix.disable(&mut config, &mut table);
                expected.extend([
                    Config32(4, 0x407),
                    Config16(0x42, 0xc001),
                    TableRead(12),
                    TableWrite(12, 0x40),
                    Config16(0x42, 0x8001),
                    TableRead(12),
                    TableWrite(12, 0x41),
                    TableRead(12),
                    TableRead(12),
                    TableWrite(12, 0x40),
                    Config16(0x42, 0xc001),
                    TableRead(12),
                    TableWrite(12, 0x41),
                    TableRead(12),
                    Config16(0x42, 0x4001),
                ]);
            }
            assert_eq!(*trace.borrow(), expected);
        }
    }

    #[test]
    fn msix_pending_uses_dwords_and_checks_index_at_the_boundary() {
        let mut config = fixture(0x40);
        let capability = msix_cap(&mut config, [0, 0x1000], 65);
        let trace = RefCell::new(Vec::new());
        let mut pending = TraceTable {
            words: [0, 0x8000_0000, 1, 0, 0, 0, 0, 0],
            trace: &trace,
            discard_at: None,
        };
        assert_eq!(capability.pending(&mut pending, 62), Ok(false));
        assert_eq!(capability.pending(&mut pending, 63), Ok(true));
        assert_eq!(capability.pending(&mut pending, 64), Ok(true));
        assert_eq!(
            capability.pending(&mut pending, 65),
            Err(MessageError::InvalidEntry)
        );
        assert_eq!(
            *trace.borrow(),
            [
                Access::TableRead(4),
                Access::TableRead(4),
                Access::TableRead(8)
            ]
        );
    }
}
