use std::collections::HashMap;

use super::*;

/// A fake function: 64 config dwords, plus the size of each BAR (0 = none),
/// so writing all-ones to a BAR reads back its size mask. The size of a
/// 64-bit BAR sits in its lower slot.
#[derive(Clone)]
struct FakeFunction {
    regs: [u32; 64],
    bar_sizes: [u64; 6],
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
            },
        );
        self.functions.get_mut(&key).unwrap()
    }
}

impl ConfigSpace for FakeConfig {
    fn read32(&mut self, register: Register) -> u32 {
        let a = register.address;
        self.reads += 1;
        match self.functions.get(&(a.bus, a.device, a.function)) {
            Some(function) => function.regs[usize::from(register.offset / 4)],
            None => u32::MAX,
        }
    }

    fn write32(&mut self, register: Register, value: u32) {
        let a = register.address;
        let Some(function) = self.functions.get_mut(&(a.bus, a.device, a.function)) else {
            return;
        };
        let index = usize::from(register.offset / 4);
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

    let mut out = [Function {
        address: addr(0, 0, 0),
        vendor_id: 0,
        device_id: 0,
        class: 0,
        subclass: 0,
        prog_if: 0,
        header_type: 0,
    }; 16];
    let count = enumerate(&mut config, &mut out);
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
    let mut out = [Function {
        address: addr(0, 0, 0),
        vendor_id: 0,
        device_id: 0,
        class: 0,
        subclass: 0,
        prog_if: 0,
        header_type: 0,
    }; 4];
    assert_eq!(enumerate(&mut config, &mut out), 4);
    assert_eq!(out[3].device_id, 0x1003);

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
    assert_eq!(bar(&mut config, a, 5), Err(BarError::BadIndex));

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
fn errors_describe_themselves() {
    let error: &dyn core::error::Error = &BarError::BadIndex;
    assert_eq!(error.to_string(), "no such BAR");
}
