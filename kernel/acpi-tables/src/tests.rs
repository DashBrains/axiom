mod captured;

use core::convert::Infallible;
use std::{vec, vec::Vec};

use self::captured::{
    FADT, FADT_ADDRESS, MADT, MADT_ADDRESS, MCFG, MCFG_ADDRESS, RSDP, XSDT, XSDT_ADDRESS,
};
use crate::interrupt::{InterruptOverride, IsaRoute};
use crate::{
    Error, Fadt, IoApic, IoApicRoute, Madt, Mcfg, McfgAllocation, Polarity, RSDP_HEADER_BYTES,
    RSDP_LEGACY_BYTES, RsdpLegacy, SDT_HEADER_BYTES, SdtHeader, TableSearch, Trigger, Xsdt,
};

fn rsdp_address(bytes: &[u8]) -> Result<u64, Error> {
    RsdpLegacy::read(bytes)?
        .read_header(bytes)?
        .xsdt_address(bytes)
}

fn xsdt(bytes: &[u8]) -> Result<Xsdt<'_>, Error> {
    Xsdt::parse(&SdtHeader::read(bytes)?, bytes)
}

fn madt(bytes: &[u8]) -> Result<Madt, Error> {
    Madt::parse(&SdtHeader::read(bytes)?, bytes)
}

fn fadt(bytes: &[u8]) -> Result<Fadt, Error> {
    Fadt::parse(&SdtHeader::read(bytes)?, bytes)
}

fn mcfg(bytes: &[u8]) -> Result<Mcfg, Error> {
    Mcfg::parse(&SdtHeader::read(bytes)?, bytes)
}

fn repair_checksum(bytes: &mut [u8], offset: usize) {
    let sum = bytes.iter().copied().fold(0_u8, u8::wrapping_add);
    bytes[offset] = bytes[offset].wrapping_sub(sum);
}

fn repair_sdt(bytes: &mut [u8]) {
    let length = u32::try_from(bytes.len()).unwrap();
    bytes[4..8].copy_from_slice(&length.to_le_bytes());
    repair_checksum(bytes, 9);
}

fn repair_rsdp(bytes: &mut [u8]) {
    repair_checksum(&mut bytes[..20], 8);
    repair_checksum(bytes, 32);
}

fn sdt(signature: [u8; 4], length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    bytes[..4].copy_from_slice(&signature);
    repair_sdt(&mut bytes);
    bytes
}

fn captured_table(address: u64) -> Option<&'static [u8]> {
    match address {
        FADT_ADDRESS => Some(&FADT),
        MADT_ADDRESS => Some(&MADT),
        MCFG_ADDRESS => Some(&MCFG),
        _ => None,
    }
}

#[test]
fn captured_qemu_tables() {
    let legacy = RsdpLegacy::read(&RSDP[..RSDP_LEGACY_BYTES]).unwrap();
    let root = legacy.read_header(&RSDP[..RSDP_HEADER_BYTES]).unwrap();
    assert_eq!(root.table_length(), RSDP.len());
    assert_eq!(root.xsdt_address(&RSDP), Ok(XSDT_ADDRESS));

    let index = xsdt(&XSDT).unwrap();
    assert_eq!(
        index.addresses().collect::<Vec<_>>(),
        [
            FADT_ADDRESS,
            MADT_ADDRESS,
            0x0f77_7000,
            MCFG_ADDRESS,
            0x0f77_5000,
            0x0f77_4000
        ]
    );

    let find = |signature| {
        index
            .find(signature, |address| {
                captured_table(address).map(SdtHeader::read).transpose()
            })
            .unwrap()
            .unwrap()
    };

    let location = find(Madt::SIGNATURE);
    assert_eq!(location.address, MADT_ADDRESS);
    assert_eq!(location.header.table_length(), Ok(MADT.len()));
    let interrupts = Madt::parse(&location.header, &MADT).unwrap();
    assert_eq!(
        interrupts.io_apics().collect::<Vec<_>>(),
        [IoApic {
            address: 0xfec0_0000,
            gsi_base: 0
        }]
    );
    assert_eq!(interrupts.overrides().count(), 5);
    assert_eq!(
        interrupts.overrides().next(),
        Some(InterruptOverride {
            source: 0,
            gsi: 2,
            flags: 0
        })
    );
    assert_eq!(
        interrupts.isa_route(4),
        Ok(IsaRoute {
            gsi: 4,
            polarity: Polarity::ActiveHigh,
            trigger: Trigger::Edge
        })
    );

    let location = find(Fadt::SIGNATURE);
    assert_eq!(location.address, FADT_ADDRESS);
    assert_eq!(
        Fadt::parse(&location.header, &FADT).unwrap().pm_timer_port,
        Some(0x608)
    );

    let location = find(Mcfg::SIGNATURE);
    assert_eq!(location.address, MCFG_ADDRESS);
    let configuration = Mcfg::parse(&location.header, &MCFG).unwrap();
    assert_eq!(
        configuration.allocations().collect::<Vec<_>>(),
        [McfgAllocation {
            base: 0xe000_0000,
            segment: 0,
            first_bus: 0,
            last_bus: 255
        }]
    );
}

#[test]
fn every_proper_prefix_of_each_capture_is_truncated() {
    for end in 0..RSDP.len() {
        assert_eq!(
            rsdp_address(&RSDP[..end]),
            Err(Error::Truncated),
            "RSDP cut at {end}"
        );
    }
    for end in 0..XSDT.len() {
        assert_eq!(
            xsdt(&XSDT[..end]),
            Err(Error::Truncated),
            "XSDT cut at {end}"
        );
    }
    for end in 0..MADT.len() {
        assert_eq!(
            madt(&MADT[..end]),
            Err(Error::Truncated),
            "MADT cut at {end}"
        );
    }
    for end in 0..FADT.len() {
        assert_eq!(
            fadt(&FADT[..end]),
            Err(Error::Truncated),
            "FADT cut at {end}"
        );
    }
    for end in 0..MCFG.len() {
        assert_eq!(
            mcfg(&MCFG[..end]),
            Err(Error::Truncated),
            "MCFG cut at {end}"
        );
    }
}

#[test]
fn repaired_cuts_still_require_complete_madt_xsdt_and_mcfg_entries() {
    for end in SDT_HEADER_BYTES..MADT.len() {
        let mut bytes = MADT[..end].to_vec();
        repair_sdt(&mut bytes);
        let complete = [44, 52, 64, 74, 84, 94, 104, 114].contains(&end);
        assert_eq!(madt(&bytes).is_ok(), complete, "MADT cut at {end}");
    }
    for end in SDT_HEADER_BYTES..XSDT.len() {
        let mut bytes = XSDT[..end].to_vec();
        repair_sdt(&mut bytes);
        let complete = [36, 44, 52, 60, 68, 76].contains(&end);
        assert_eq!(xsdt(&bytes).is_ok(), complete, "XSDT cut at {end}");
    }
    for end in SDT_HEADER_BYTES..MCFG.len() {
        let mut bytes = MCFG[..end].to_vec();
        repair_sdt(&mut bytes);
        assert_eq!(mcfg(&bytes).is_ok(), end == 44, "MCFG cut at {end}");
    }
}

#[test]
fn rejects_only_the_broken_rsdp_checksum() {
    let mut bytes = RSDP;
    bytes[8] ^= 1;
    repair_checksum(&mut bytes, 32);
    assert_eq!(rsdp_address(&bytes), Err(Error::RsdpLegacyChecksum));

    let mut bytes = RSDP;
    bytes[32] ^= 1;
    assert_eq!(rsdp_address(&bytes), Err(Error::RsdpExtendedChecksum));
}

#[test]
fn rejects_bad_sdt_checksums() {
    let mut bytes = XSDT;
    bytes[36] ^= 1;
    assert_eq!(xsdt(&bytes), Err(Error::Checksum));

    let mut bytes = MADT;
    bytes[36] ^= 1;
    assert_eq!(madt(&bytes), Err(Error::Checksum));

    let mut bytes = FADT;
    bytes[36] ^= 1;
    assert_eq!(fadt(&bytes), Err(Error::Checksum));

    let mut bytes = MCFG;
    bytes[36] ^= 1;
    assert_eq!(mcfg(&bytes), Err(Error::Checksum));
}

#[test]
fn rsdp_rejects_bad_signature_revision_and_xsdt_address() {
    let mut bytes = RSDP;
    bytes[0] ^= 1;
    repair_rsdp(&mut bytes);
    assert_eq!(rsdp_address(&bytes), Err(Error::Signature));

    let mut bytes = RSDP;
    bytes[15] = 1;
    repair_rsdp(&mut bytes);
    assert_eq!(
        RsdpLegacy::read(&bytes[..RSDP_LEGACY_BYTES]),
        Err(Error::UnsupportedRsdpRevision(1))
    );

    bytes[15] = 3;
    repair_rsdp(&mut bytes);
    assert_eq!(rsdp_address(&bytes), Ok(XSDT_ADDRESS));

    bytes[24..32].fill(0);
    repair_rsdp(&mut bytes);
    assert_eq!(rsdp_address(&bytes), Err(Error::MissingXsdtAddress));
}

#[test]
fn rsdp_bounds_the_length_and_checks_extension_bytes() {
    let mut bytes = RSDP.to_vec();
    bytes[20..24].copy_from_slice(&35_u32.to_le_bytes());
    repair_rsdp(&mut bytes);
    assert_eq!(rsdp_address(&bytes), Err(Error::InvalidLength));

    bytes[20..24].copy_from_slice(&4097_u32.to_le_bytes());
    repair_rsdp(&mut bytes);
    assert_eq!(rsdp_address(&bytes), Err(Error::LengthLimit));

    bytes.resize(4096, 0x5a);
    bytes[20..24].copy_from_slice(&4096_u32.to_le_bytes());
    repair_rsdp(&mut bytes);
    let legacy = RsdpLegacy::read(&bytes[..RSDP_LEGACY_BYTES]).unwrap();
    let header = legacy.read_header(&bytes[..RSDP_HEADER_BYTES]).unwrap();
    assert_eq!(header.table_length(), 4096);
    assert_eq!(rsdp_address(&bytes), Ok(XSDT_ADDRESS));

    bytes[4095] ^= 1;
    assert_eq!(rsdp_address(&bytes), Err(Error::RsdpExtendedChecksum));

    repair_rsdp(&mut bytes);
    bytes.push(0);
    assert_eq!(rsdp_address(&bytes), Err(Error::TrailingBytes));
}

#[test]
fn rejects_changed_headers_even_when_checksums_match() {
    let legacy = RsdpLegacy::read(&RSDP[..RSDP_LEGACY_BYTES]).unwrap();
    let root = legacy.read_header(&RSDP[..RSDP_HEADER_BYTES]).unwrap();
    let mut bytes = RSDP;
    bytes[9] ^= 1;
    repair_rsdp(&mut bytes);
    assert_eq!(root.xsdt_address(&bytes), Err(Error::HeaderChanged));

    let header = SdtHeader::read(&MADT).unwrap();
    let mut bytes = MADT;
    bytes[10] ^= 1;
    repair_sdt(&mut bytes);
    assert_eq!(Madt::parse(&header, &bytes), Err(Error::HeaderChanged));
}

#[test]
fn rsdp_requires_a_stable_legacy_prefix_when_reading_the_length() {
    let legacy_bytes = &RSDP[..RSDP_LEGACY_BYTES];
    let legacy = RsdpLegacy::read(legacy_bytes).unwrap();
    assert_eq!(legacy.read_header(legacy_bytes), Err(Error::Truncated));

    let mut bytes = RSDP;
    bytes[9] ^= 1;
    repair_rsdp(&mut bytes);
    let extended = &bytes[..RSDP_HEADER_BYTES];
    assert_eq!(legacy.read_header(extended), Err(Error::HeaderChanged));

    bytes[15] = 0;
    repair_rsdp(&mut bytes);
    assert_eq!(
        RsdpLegacy::read(&bytes[..RSDP_LEGACY_BYTES]),
        Err(Error::UnsupportedRsdpRevision(0))
    );
}

#[test]
fn sdt_bounds_declared_and_copied_lengths() {
    let mut bytes = XSDT;
    bytes[4..8].copy_from_slice(&35_u32.to_le_bytes());
    repair_checksum(&mut bytes, 9);
    let header = SdtHeader::read(&bytes).unwrap();
    assert_eq!(header.table_length(), Err(Error::InvalidLength));
    assert_eq!(Xsdt::parse(&header, &bytes), Err(Error::InvalidLength));

    let mut bytes = MADT.to_vec();
    bytes.push(0);
    assert_eq!(madt(&bytes), Err(Error::TrailingBytes));

    let mut bytes = sdt(Madt::SIGNATURE, 44);
    bytes.extend([99, 2].into_iter().cycle().take(65_536 - 44));
    repair_sdt(&mut bytes);
    assert_eq!(SdtHeader::read(&bytes).unwrap().table_length(), Ok(65_536));
    assert_eq!(madt(&bytes).unwrap().io_apics().count(), 0);

    bytes.push(0);
    repair_sdt(&mut bytes);
    assert_eq!(
        SdtHeader::read(&bytes).unwrap().table_length(),
        Err(Error::LengthLimit)
    );
    assert_eq!(madt(&bytes), Err(Error::LengthLimit));
}

#[test]
fn rejects_unexpected_signatures_and_table_specific_minimums() {
    assert_eq!(xsdt(&MADT), Err(Error::Signature));
    assert_eq!(madt(&XSDT), Err(Error::Signature));
    assert_eq!(fadt(&MCFG), Err(Error::Signature));
    assert_eq!(mcfg(&FADT), Err(Error::Signature));
    assert_eq!(madt(&sdt(Madt::SIGNATURE, 43)), Err(Error::InvalidLength));
    assert_eq!(fadt(&sdt(Fadt::SIGNATURE, 115)), Err(Error::InvalidLength));
    assert_eq!(mcfg(&sdt(Mcfg::SIGNATURE, 43)), Err(Error::InvalidLength));
}

#[test]
fn xsdt_accepts_unaligned_entries_and_enforces_shape_and_count() {
    let mut bytes = vec![0];
    bytes.extend(XSDT);
    assert_eq!(
        xsdt(&bytes[1..]).unwrap().addresses().next(),
        Some(FADT_ADDRESS)
    );

    let bytes = sdt(Xsdt::SIGNATURE, 36);
    assert_eq!(xsdt(&bytes).unwrap().addresses().len(), 0);

    let bytes = sdt(Xsdt::SIGNATURE, 36 + 128 * 8);
    assert_eq!(xsdt(&bytes).unwrap().addresses().len(), 128);

    let bytes = sdt(Xsdt::SIGNATURE, 36 + 129 * 8);
    assert_eq!(xsdt(&bytes), Err(Error::TooManyXsdtEntries));

    let bytes = sdt(Xsdt::SIGNATURE, 36 + 9);
    assert_eq!(xsdt(&bytes), Err(Error::InvalidLength));
}

fn xsdt_with(addresses: &[u64]) -> Vec<u8> {
    let mut bytes = sdt(Xsdt::SIGNATURE, SDT_HEADER_BYTES);
    for address in addresses {
        bytes.extend(address.to_le_bytes());
    }
    repair_sdt(&mut bytes);
    bytes
}

#[test]
fn first_readable_header_wins_even_when_its_body_is_bad() {
    let bytes = xsdt_with(&[0, 100, 200, 300, 400]);
    let index = xsdt(&bytes).unwrap();
    let mut bad_table = FADT;
    bad_table[4..8].copy_from_slice(&35_u32.to_le_bytes());
    repair_checksum(&mut bad_table, 9);
    let mut reads = Vec::new();
    let location = index
        .find(Fadt::SIGNATURE, |address| {
            reads.push(address);
            match address {
                100 => Ok(None),
                200 => SdtHeader::read(&MCFG).map(Some),
                300 => SdtHeader::read(&bad_table).map(Some),
                _ => panic!("must stop at the first readable FADT header"),
            }
        })
        .unwrap()
        .unwrap();
    assert_eq!(reads, [100, 200, 300]);
    assert_eq!(location.address, 300);
    assert_eq!(
        Fadt::parse(&location.header, &bad_table),
        Err(Error::InvalidLength)
    );

    let mut bad_table = FADT;
    bad_table[76] ^= 1;
    let location = index
        .find(Fadt::SIGNATURE, |address| {
            let bytes = if address == 100 { &bad_table } else { &FADT };
            SdtHeader::read(bytes).map(Some)
        })
        .unwrap()
        .unwrap();
    assert_eq!(location.address, 100);
    assert_eq!(
        Fadt::parse(&location.header, &bad_table),
        Err(Error::Checksum)
    );
}

#[test]
fn a_search_looks_at_every_entry() {
    let search = |tables: &[Option<&[u8]>]| {
        let addresses: Vec<_> = (1..).take(tables.len()).collect();
        let bytes = xsdt_with(&[&[0], addresses.as_slice()].concat());
        let read = |address| {
            let table = tables[usize::try_from(address).unwrap() - 1];
            table.map(SdtHeader::read).transpose()
        };
        let search = xsdt(&bytes).unwrap().find_all(Mcfg::SIGNATURE, read);
        let TableSearch {
            first,
            is_repeated,
            has_unreadable,
        } = search.unwrap();
        (
            first.map(|location| location.address),
            is_repeated,
            has_unreadable,
        )
    };
    let [fadt, mcfg] = [Some(FADT.as_slice()), Some(MCFG.as_slice())];

    assert_eq!(search(&[]), (None, false, false));
    assert_eq!(search(&[fadt, fadt]), (None, false, false));
    assert_eq!(search(&[fadt, mcfg]), (Some(2), false, false));
    assert_eq!(search(&[mcfg, fadt, mcfg]), (Some(1), true, false));
    assert_eq!(search(&[None, fadt]), (None, false, true));
    assert_eq!(search(&[None, mcfg]), (Some(2), false, true));
    assert_eq!(search(&[mcfg, None]), (Some(1), false, true));

    let bytes = xsdt_with(&[1]);
    let failed = xsdt(&bytes)
        .unwrap()
        .find_all(Mcfg::SIGNATURE, |_| Err::<Option<_>, _>("no memory"));
    assert_eq!(failed, Err("no memory"));
}

#[test]
fn optional_tables_are_independent_and_absence_is_distinct_from_a_read_error() {
    let bytes = xsdt_with(&[0, MCFG_ADDRESS, MADT_ADDRESS]);
    let index = xsdt(&bytes).unwrap();
    let mut bad_mcfg = MCFG;
    bad_mcfg[54] = 255;
    bad_mcfg[55] = 254;
    repair_sdt(&mut bad_mcfg);
    let read = |address| {
        let bytes = if address == MCFG_ADDRESS {
            &bad_mcfg[..]
        } else {
            &MADT
        };
        SdtHeader::read(bytes).map(Some)
    };

    assert_eq!(index.find(Fadt::SIGNATURE, read), Ok(None));
    let optional = index.find(Mcfg::SIGNATURE, read).unwrap().unwrap();
    assert_eq!(
        Mcfg::parse(&optional.header, &bad_mcfg),
        Err(Error::McfgBusOrder)
    );
    let required = index.find(Madt::SIGNATURE, read).unwrap().unwrap();
    assert_eq!(
        Madt::parse(&required.header, &MADT)
            .unwrap()
            .io_apics()
            .count(),
        1
    );

    let unavailable = index.find(Fadt::SIGNATURE, |_| Err("could not allocate header copy"));
    assert_eq!(unavailable, Err("could not allocate header copy"));

    let bytes = xsdt_with(&[0]);
    let index = xsdt(&bytes).unwrap();
    assert_eq!(
        index.find::<Infallible>(Madt::SIGNATURE, |_| panic!("zero address")),
        Ok(None)
    );
}

fn io_apic(id: u8, address: u32, base: u32) -> [u8; 12] {
    let [a0, a1, a2, a3] = address.to_le_bytes();
    let [b0, b1, b2, b3] = base.to_le_bytes();
    [1, 12, id, 0, a0, a1, a2, a3, b0, b1, b2, b3]
}

fn interrupt_override(source: u8, gsi: u32, flags: u16) -> [u8; 10] {
    let [g0, g1, g2, g3] = gsi.to_le_bytes();
    let [f0, f1] = flags.to_le_bytes();
    [2, 10, 0, source, g0, g1, g2, g3, f0, f1]
}

fn madt_with(entries: &[&[u8]]) -> Vec<u8> {
    let mut bytes = sdt(Madt::SIGNATURE, 44);
    for entry in entries {
        bytes.extend(*entry);
    }
    repair_sdt(&mut bytes);
    bytes
}

#[test]
fn madt_requires_each_entry_to_advance_and_fit() {
    for (entry, error) in [
        (&[99][..], Error::Truncated),
        (&[99, 0], Error::MadtEntryLength(99)),
        (&[99, 1], Error::MadtEntryLength(99)),
        (&[99, 3], Error::MadtEntryLength(99)),
        (&[1, 2], Error::MadtEntryLength(1)),
        (
            &[1, 13, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0, 0],
            Error::MadtEntryLength(1),
        ),
        (&[2, 2], Error::MadtEntryLength(2)),
        (
            &[2, 11, 0, 4, 4, 0, 0, 0, 0, 0, 0],
            Error::MadtEntryLength(2),
        ),
    ] {
        assert_eq!(madt(&madt_with(&[entry])), Err(error), "entry {entry:?}");
    }

    let bytes = madt_with(&[&[99, 3, 0xff], &[5, 2], &io_apic(1, 0xfec0_0000, 0)]);
    let table = madt(&bytes).unwrap();
    assert_eq!(table.io_apics().count(), 1);
    assert_eq!(table.overrides().count(), 0);
}

#[test]
fn madt_validates_io_apic_addresses_bases_and_count() {
    for address in [0, 0xfec0_0001, 0xfec0_0800] {
        let bytes = madt_with(&[&io_apic(1, address, 0)]);
        assert_eq!(madt(&bytes), Err(Error::IoApicAddress(address)));
    }

    let first = io_apic(1, 0xfec0_0000, 0);
    let bytes = madt_with(&[&first, &io_apic(2, 0xfec0_0000, 32)]);
    assert_eq!(
        madt(&bytes),
        Err(Error::DuplicateIoApicAddress(0xfec0_0000))
    );

    let bytes = madt_with(&[&first, &io_apic(2, 0xfec0_1000, 0)]);
    assert_eq!(madt(&bytes), Err(Error::DuplicateIoApicBase(0)));

    let mut bytes = sdt(Madt::SIGNATURE, 44);
    for id in 0..8 {
        let number = u32::from(id);
        bytes.extend(io_apic(id, 0xfec0_0000 + number * 4096, number * 32));
    }
    repair_sdt(&mut bytes);
    let table = madt(&bytes).unwrap();
    assert_eq!(table.io_apics().count(), 8);
    assert_eq!(
        table.io_apics().last(),
        Some(IoApic {
            address: 0xfec0_7000,
            gsi_base: 224
        })
    );

    bytes.extend(io_apic(8, 0xfec0_8000, 256));
    repair_sdt(&mut bytes);
    assert_eq!(madt(&bytes), Err(Error::TooManyIoApics));
}

#[test]
fn madt_validates_override_bus_source_and_count() {
    let mut non_isa = interrupt_override(4, 23, 0);
    non_isa[2] = 1;
    let bytes = madt_with(&[&non_isa]);
    assert_eq!(madt(&bytes), Err(Error::OverrideBus(1)));

    let bytes = madt_with(&[&interrupt_override(4, 23, 0), &interrupt_override(4, 24, 0)]);
    assert_eq!(madt(&bytes), Err(Error::DuplicateOverrideSource(4)));

    let mut bytes = sdt(Madt::SIGNATURE, 44);
    for source in 0..16 {
        bytes.extend(interrupt_override(source, u32::from(source) + 24, 0));
    }
    repair_sdt(&mut bytes);
    assert_eq!(madt(&bytes).unwrap().overrides().count(), 16);

    bytes.extend(interrupt_override(16, 40, 0));
    repair_sdt(&mut bytes);
    assert_eq!(madt(&bytes), Err(Error::TooManyOverrides));
}

#[test]
fn com1_overrides_decode_number_polarity_and_trigger_independently() {
    for (flags, polarity, trigger) in [
        (0b0000, Polarity::ActiveHigh, Trigger::Edge),
        (0b0101, Polarity::ActiveHigh, Trigger::Edge),
        (0b0011, Polarity::ActiveLow, Trigger::Edge),
        (0b1100, Polarity::ActiveHigh, Trigger::Level),
        (0xfff0 | 0b1111, Polarity::ActiveLow, Trigger::Level),
    ] {
        let bytes = madt_with(&[&interrupt_override(4, 30, flags)]);
        assert_eq!(
            madt(&bytes).unwrap().isa_route(4),
            Ok(IsaRoute {
                gsi: 30,
                polarity,
                trigger
            })
        );
    }
}

#[test]
fn io_apic_routing_uses_the_override_and_includes_the_last_pin() {
    let bytes = madt_with(&[
        &io_apic(0, 0xfec0_0000, 0),
        &io_apic(1, 0xfec0_1000, 24),
        &interrupt_override(4, 30, 0b1111),
    ]);
    let table = madt(&bytes).unwrap();
    assert_eq!(
        table.io_apic_route(4, &[23, 6]),
        Ok(IoApicRoute {
            controller: IoApic {
                address: 0xfec0_1000,
                gsi_base: 24
            },
            pin: 6,
            polarity: Polarity::ActiveLow,
            trigger: Trigger::Level,
        })
    );
    assert_eq!(
        table.io_apic_route(0, &[23, 6]),
        Ok(IoApicRoute {
            controller: IoApic {
                address: 0xfec0_0000,
                gsi_base: 0
            },
            pin: 0,
            polarity: Polarity::ActiveHigh,
            trigger: Trigger::Edge,
        })
    );
    assert_eq!(
        table.io_apic_route(4, &[23, 5]),
        Err(Error::NoIoApicForGsi(30))
    );
}

#[test]
fn io_apic_routing_rejects_overlaps_even_when_the_source_has_a_pin() {
    let lower = io_apic(0, 0xfec0_0000, 0);
    let upper = io_apic(1, 0xfec0_1000, 24);
    let bytes = madt_with(&[&lower, &upper]);
    assert_eq!(
        madt(&bytes).unwrap().io_apic_route(4, &[24, 6]),
        Err(Error::IoApicRangeOverlap(0, 24))
    );

    let bytes = madt_with(&[&upper, &lower]);
    assert_eq!(
        madt(&bytes).unwrap().io_apic_route(4, &[6, 24]),
        Err(Error::IoApicRangeOverlap(24, 0))
    );
}

#[test]
fn io_apic_routing_requires_one_pin_limit_per_controller() {
    let bytes = madt_with(&[&io_apic(0, 0xfec0_0000, 0)]);
    let table = madt(&bytes).unwrap();
    for last_pins in [&[][..], &[0, 0]] {
        assert_eq!(
            table.io_apic_route(4, last_pins),
            Err(Error::IoApicPinCounts {
                expected: 1,
                actual: last_pins.len()
            })
        );
    }

    let empty = madt_with(&[]);
    assert_eq!(
        madt(&empty).unwrap().io_apic_route(4, &[]),
        Err(Error::NoIoApicForGsi(4))
    );
}

#[test]
fn io_apic_routing_bounds_the_last_pin_and_32_bit_range_end() {
    let base = u32::MAX - 119;
    let bytes = madt_with(&[
        &io_apic(0, 0xfec0_0000, base),
        &interrupt_override(4, u32::MAX, 0),
    ]);
    let table = madt(&bytes).unwrap();
    assert_eq!(table.io_apic_route(4, &[119]).unwrap().pin, 119);
    for last_pin in [120, u8::MAX] {
        assert_eq!(
            table.io_apic_route(4, &[last_pin]),
            Err(Error::IoApicLastPin {
                gsi_base: base,
                last_pin
            })
        );
    }

    let bytes = madt_with(&[&io_apic(0, 0xfec0_0000, base + 1)]);
    assert_eq!(
        madt(&bytes).unwrap().io_apic_route(4, &[119]),
        Err(Error::IoApicRangeOverflow(base + 1))
    );
}

#[test]
fn reserved_flags_affect_only_the_requested_isa_source() {
    let bytes = madt_with(&[
        &io_apic(0, 0xfec0_0000, 0),
        &interrupt_override(3, 26, 0b0010),
        &interrupt_override(4, 30, 0b1000),
    ]);
    let table = madt(&bytes).unwrap();
    assert_eq!(table.isa_route(3), Err(Error::ReservedPolarity(3)));
    assert_eq!(table.isa_route(4), Err(Error::ReservedTrigger(4)));
    assert_eq!(
        table.io_apic_route(4, &[31]),
        Err(Error::ReservedTrigger(4))
    );

    let bytes = madt_with(&[
        &interrupt_override(3, 26, 0b1000),
        &interrupt_override(4, 30, 0b0010),
    ]);
    assert_eq!(
        madt(&bytes).unwrap().isa_route(4),
        Err(Error::ReservedPolarity(4))
    );

    let bytes = madt_with(&[&interrupt_override(3, 26, 0b1010)]);
    assert_eq!(
        madt(&bytes).unwrap().isa_route(4),
        Ok(IsaRoute {
            gsi: 4,
            polarity: Polarity::ActiveHigh,
            trigger: Trigger::Edge
        })
    );
}

fn timer_table(address: u64) -> [u8; 244] {
    let mut bytes = FADT;
    bytes[208..212].copy_from_slice(&[1, 32, 0, 3]);
    bytes[212..220].copy_from_slice(&address.to_le_bytes());
    repair_sdt(&mut bytes);
    bytes
}

#[test]
fn fadt_prefers_complete_usable_extended_timer_even_without_legacy_length() {
    let mut exact_field = timer_table(0x704)[..220].to_vec();
    repair_sdt(&mut exact_field);
    assert_eq!(fadt(&exact_field).unwrap().pm_timer_port, Some(0x704));

    let mut bytes = timer_table(0x704);
    assert_eq!(fadt(&bytes).unwrap().pm_timer_port, Some(0x704));

    bytes[91] = 0;
    bytes[211] = 0;
    repair_sdt(&mut bytes);
    assert_eq!(fadt(&bytes).unwrap().pm_timer_port, Some(0x704));

    bytes[112..116].copy_from_slice(&(1_u32 << 20).to_le_bytes());
    bytes[91] = 4;
    repair_sdt(&mut bytes);
    assert_eq!(fadt(&bytes).unwrap().pm_timer_port, None);
}

#[test]
fn fadt_falls_back_if_the_extended_field_is_incomplete_or_unusable() {
    for length in 116..220 {
        let mut bytes = timer_table(0x704)[..length].to_vec();
        repair_sdt(&mut bytes);
        assert_eq!(
            fadt(&bytes).unwrap().pm_timer_port,
            Some(0x608),
            "length {length}"
        );
    }

    for (offset, value) in [(208, 0), (209, 24), (210, 1), (211, 1), (211, 2), (211, 4)] {
        let mut bytes = timer_table(0x704);
        bytes[offset] = value;
        repair_sdt(&mut bytes);
        assert_eq!(
            fadt(&bytes).unwrap().pm_timer_port,
            Some(0x608),
            "GAS offset {offset} value {value}"
        );
    }

    for address in [0, 0x3fc, 0x605, 0xcf8, 0xcfc, 0x1_0000, 0x1_0000_0704] {
        let bytes = timer_table(address);
        assert_eq!(
            fadt(&bytes).unwrap().pm_timer_port,
            Some(0x608),
            "GAS port {address:#x}"
        );
    }
}

#[test]
fn fadt_uses_only_four_byte_legacy_timer_ports_in_range() {
    for (port, expected) in [
        (0, None),
        (0x3fc, None),
        (0x400, Some(0x400)),
        (0x401, None),
        (0xcf4, Some(0xcf4)),
        (0xcf8, None),
        (0xcfc, None),
        (0xd00, Some(0xd00)),
        (0xfffc, Some(0xfffc)),
        (0xfffd, None),
        (0x1_0000, None),
    ] {
        let mut bytes = timer_table(0);
        bytes[76..80].copy_from_slice(&u32::to_le_bytes(port));
        repair_sdt(&mut bytes);
        assert_eq!(
            fadt(&bytes).unwrap().pm_timer_port,
            expected,
            "legacy port {port:#x}"
        );
    }

    for length in [0, 3, 5] {
        let mut bytes = timer_table(0);
        bytes[91] = length;
        repair_sdt(&mut bytes);
        assert_eq!(
            fadt(&bytes).unwrap().pm_timer_port,
            None,
            "legacy length {length}"
        );
    }
}

fn mcfg_with(allocations: &[McfgAllocation]) -> Vec<u8> {
    let mut bytes = sdt(Mcfg::SIGNATURE, 44);
    for allocation in allocations {
        bytes.extend(allocation.base.to_le_bytes());
        bytes.extend(allocation.segment.to_le_bytes());
        bytes.extend([allocation.first_bus, allocation.last_bus]);
        bytes.extend([0; 4]);
    }
    repair_sdt(&mut bytes);
    bytes
}

#[test]
fn mcfg_requires_whole_records_and_bounds_the_count() {
    let mut bytes = mcfg_with(&[]);
    assert_eq!(mcfg(&bytes).unwrap().allocations().count(), 0);
    bytes.push(0);
    repair_sdt(&mut bytes);
    assert_eq!(mcfg(&bytes), Err(Error::InvalidLength));

    let allocations: Vec<_> = (0..17)
        .map(|segment| McfgAllocation {
            base: 0xe000_0000 + (u64::from(segment) << 20),
            segment,
            first_bus: 0,
            last_bus: 0,
        })
        .collect();
    let bytes = mcfg_with(&allocations[..16]);
    assert_eq!(
        mcfg(&bytes).unwrap().allocations().collect::<Vec<_>>(),
        &allocations[..16]
    );

    let bytes = mcfg_with(&allocations);
    assert_eq!(mcfg(&bytes), Err(Error::TooManyMcfgAllocations));
}

#[test]
fn mcfg_checks_inclusive_bus_ranges_per_segment() {
    let first = McfgAllocation {
        base: 0xe000_0000,
        segment: 2,
        first_bus: 3,
        last_bus: 5,
    };
    let reversed = McfgAllocation {
        first_bus: 6,
        ..first
    };
    assert_eq!(mcfg(&mcfg_with(&[reversed])), Err(Error::McfgBusOrder));

    let touching = McfgAllocation {
        first_bus: 5,
        last_bus: 6,
        ..first
    };
    assert_eq!(
        mcfg(&mcfg_with(&[first, touching])),
        Err(Error::McfgBusOverlap(2))
    );
    assert_eq!(
        mcfg(&mcfg_with(&[touching, first])),
        Err(Error::McfgBusOverlap(2))
    );

    let adjacent = McfgAllocation {
        first_bus: 6,
        last_bus: 6,
        ..first
    };
    let other_segment = McfgAllocation {
        segment: 3,
        ..first
    };
    let bytes = mcfg_with(&[first, adjacent, other_segment]);
    assert_eq!(
        mcfg(&bytes).unwrap().allocations().collect::<Vec<_>>(),
        [first, adjacent, other_segment]
    );
}

#[test]
fn mcfg_checks_exclusive_end_using_the_last_bus_number() {
    let last_bus = 255;
    let base = u64::MAX - ((u64::from(last_bus) + 1) << 20);
    let limit = McfgAllocation {
        base,
        segment: 0,
        first_bus: 255,
        last_bus,
    };
    assert_eq!(
        mcfg(&mcfg_with(&[limit])).unwrap().allocations().next(),
        Some(limit)
    );

    let overflow = McfgAllocation {
        base: base + 1,
        ..limit
    };
    assert_eq!(
        mcfg(&mcfg_with(&[overflow])),
        Err(Error::McfgAddressOverflow)
    );
}

#[test]
fn mcfg_gives_the_memory_of_its_buses() {
    let all = mcfg(&MCFG).unwrap().allocations().next().unwrap();
    assert_eq!(all.range(), Ok(0xe000_0000..0xf000_0000));

    let part = McfgAllocation {
        first_bus: 2,
        last_bus: 3,
        ..all
    };
    assert_eq!(part.range(), Ok(0xe020_0000..0xe040_0000));

    for base in [0, 0x1000, 0xe000_0001] {
        let odd = McfgAllocation { base, ..all };
        assert_eq!(odd.range(), Err(Error::McfgBase(base)));
    }
    let overflow = McfgAllocation {
        base: 0xffff_ffff_fff0_0000,
        ..all
    };
    assert_eq!(overflow.range(), Err(Error::McfgAddressOverflow));
}

fn ports(bytes: &[u8]) -> Result<Vec<core::ops::Range<u32>>, Error> {
    let mut bytes = bytes.to_vec();
    repair_sdt(&mut bytes);
    let mut ports: Vec<_> = fadt(&bytes)?.port_blocks?.iter().collect();
    ports.sort_by_key(|range| (range.start, range.end));
    ports.dedup();
    Ok(ports)
}

#[test]
fn fadt_names_the_ports_of_the_captured_machine() {
    assert_eq!(
        ports(&FADT).unwrap(),
        [
            0xb2..0xb3,
            0x600..0x604,
            0x604..0x606,
            0x608..0x60c,
            0x620..0x630,
            0xcf9..0xcfa
        ]
    );
}

#[test]
fn every_port_field_of_the_fadt_counts() {
    // Offset of the port, of its length, and of the extended address.
    for (legacy, length, extended) in [
        (56, 88, 148),
        (60, 88, 160),
        (64, 89, 172),
        (68, 89, 184),
        (72, 90, 196),
        (76, 91, 208),
        (80, 92, 220),
        (84, 93, 232),
    ] {
        let mut bytes = sdt(Fadt::SIGNATURE, 268);
        bytes[length] = 8;
        bytes[legacy..legacy + 4].copy_from_slice(&0x5000_u32.to_le_bytes());
        assert_eq!(
            ports(&bytes).unwrap(),
            core::slice::from_ref(&(0x5000..0x5008)),
            "offset {legacy}"
        );

        // The longer one of the two lengths holds for the extended address.
        for (bits, end) in [(0, 0x6008), (32, 0x6008), (128, 0x6010), (129, 0x6011)] {
            bytes[extended..extended + 2].copy_from_slice(&[1, bits]);
            bytes[extended + 4..extended + 12].copy_from_slice(&0x6000_u64.to_le_bytes());
            assert_eq!(
                ports(&bytes).unwrap(),
                [0x5000..0x5008, 0x6000..end],
                "offset {extended}, {bits} bits"
            );
        }
    }

    let mut bytes = sdt(Fadt::SIGNATURE, 268);
    bytes[48..52].copy_from_slice(&0xb2_u32.to_le_bytes());
    assert_eq!(ports(&bytes).unwrap(), core::slice::from_ref(&(0xb2..0xb3)));
    for offset in [116, 244, 256] {
        let mut bytes = sdt(Fadt::SIGNATURE, 268);
        bytes[offset] = 1;
        bytes[offset + 4..offset + 6].copy_from_slice(&0x5000_u16.to_le_bytes());
        assert_eq!(
            ports(&bytes).unwrap(),
            core::slice::from_ref(&(0x5000..0x5001)),
            "offset {offset}"
        );

        // The same register in memory.
        bytes[offset] = 0;
        assert_eq!(ports(&bytes).unwrap(), []);
    }
}

#[test]
fn an_extended_block_has_every_byte_that_an_access_touches() {
    // The bits, the first of them, the access size, and the length.
    for (bits, first_bit, access_size, length) in [
        (8, 0, 0, 1),
        (8, 8, 0, 2),
        (8, 1, 1, 2),
        (255, 255, 0, 64),
        (8, 0, 2, 2),
        (8, 0, 3, 4),
        (8, 0, 4, 8),
        (8, 0, 5, 8),
        (8, 0, 255, 8),
        (0, 0, 3, 4),
    ] {
        let mut bytes = sdt(Fadt::SIGNATURE, 268);
        bytes[116..120].copy_from_slice(&[1, bits, first_bit, access_size]);
        bytes[120..122].copy_from_slice(&0x5000_u16.to_le_bytes());
        assert_eq!(
            ports(&bytes).unwrap(),
            core::slice::from_ref(&(0x5000..0x5000 + length)),
            "{bits} bits from {first_bit}, access size {access_size}"
        );
    }
}

#[test]
fn an_old_address_without_a_length_takes_the_extended_one() {
    let mut bytes = sdt(Fadt::SIGNATURE, 268);
    bytes[76..80].copy_from_slice(&0x608_u32.to_le_bytes());
    let old_only = bytes.clone();
    bytes[208..210].copy_from_slice(&[1, 32]);
    bytes[212..214].copy_from_slice(&0x704_u16.to_le_bytes());
    assert_eq!(ports(&bytes).unwrap(), [0x608..0x60c, 0x704..0x708]);

    // The extended address is empty, or names memory.
    let error = Err(Error::FadtPortBlock(0x608));
    assert_eq!(ports(&old_only), error);
    bytes[208] = 0;
    assert_eq!(ports(&bytes), error);
}

#[test]
fn odd_port_blocks_are_an_error_and_keep_the_timer() {
    let odd = |offset: usize, port: u32, length: u8| {
        let mut bytes = FADT.to_vec();
        bytes[offset..offset + 4].copy_from_slice(&port.to_le_bytes());
        bytes[92] = length;
        repair_sdt(&mut bytes);
        let table = fadt(&bytes).unwrap();
        assert_eq!(table.pm_timer_port, Some(0x608));
        table.port_blocks.map(|_| ())
    };
    const GENERAL_EVENTS: usize = 80;

    assert_eq!(odd(GENERAL_EVENTS, 0xfff0, 16), Ok(()));
    // The captured table has an extended address, which gives the length.
    assert_eq!(odd(GENERAL_EVENTS, 0x620, 0), Ok(()));
    for (port, length) in [(0xfff1, 16), (0x1_0000, 1), (u32::MAX, 16)] {
        assert_eq!(
            odd(GENERAL_EVENTS, port, length),
            Err(Error::FadtPortBlock(u64::from(port))),
            "{port:#x} with {length} ports"
        );
    }

    let mut bytes = FADT.to_vec();
    bytes[224..232].copy_from_slice(&0x1_0000_0620_u64.to_le_bytes());
    assert_eq!(ports(&bytes), Err(Error::FadtPortBlock(0x1_0000_0620)));
}

#[test]
fn a_fadt_may_end_between_its_extended_fields_and_not_inside_one() {
    for length in 116..=FADT.len() {
        let is_inside = [116, 148, 160, 172, 184, 196, 208, 220, 232]
            .iter()
            .any(|start| (start + 1..start + 12).contains(&length));
        let result = ports(&FADT[..length]);
        assert_eq!(
            result.err(),
            is_inside.then_some(Error::Truncated),
            "length {length}"
        );
    }
}

fn local_apic(id: u8, flags: u32) -> [u8; 8] {
    let [a, b, c, d] = flags.to_le_bytes();
    [0, 8, 0, id, a, b, c, d]
}

fn local_x2apic(id: u32, flags: u32) -> [u8; 16] {
    let [a, b, c, d] = id.to_le_bytes();
    let [e, f, g, h] = flags.to_le_bytes();
    [9, 16, 0, 0, a, b, c, d, e, f, g, h, 0, 0, 0, 0]
}

#[test]
fn madt_processor_entries_have_a_complete_fixed_part() {
    for valid in [local_apic(1, 1).as_slice(), local_x2apic(2, 1).as_slice()] {
        let kind = valid[0];
        for end in 2..valid.len() {
            let mut entry = valid[..end].to_vec();
            entry[1] = u8::try_from(end).unwrap();
            assert_eq!(
                madt(&madt_with(&[&entry])),
                Err(Error::MadtEntryLength(kind)),
                "entry type {kind}, length {end}"
            );
        }
        let mut entry = valid.to_vec();
        entry.push(0);
        entry[1] += 1;
        assert_eq!(
            madt(&madt_with(&[&entry])),
            Err(Error::MadtEntryLength(kind))
        );
    }
}

#[test]
fn madt_uses_enabled_xapic_ids_once_in_table_order() {
    let bytes = madt_with(&[
        &local_apic(1, 2),
        &local_x2apic(254, 1),
        &local_apic(254, 1),
        &local_apic(255, 1),
        &local_x2apic(255, 1),
        &local_x2apic(256, 1),
        &local_apic(1, 3),
        &local_x2apic(15, 0),
        &local_apic(4, 1),
        &local_x2apic(1, 1),
    ]);
    let table = madt(&bytes).unwrap();
    assert_eq!(table.processor_entries(), 10);
    assert_eq!(table.processor_ids().collect::<Vec<_>>(), [254, 1, 4]);
}

#[test]
fn madt_processor_capacity_covers_all_destinations() {
    let entries: Vec<_> = (0..=u8::MAX).rev().map(|id| local_apic(id, 1)).collect();
    let mut entries: Vec<_> = entries.iter().map(<[u8; 8]>::as_slice).collect();
    entries.extend(entries.clone());

    let table = madt(&madt_with(&entries)).unwrap();
    assert_eq!(table.processor_entries(), 512);
    assert!(table.processor_ids().eq((0..u8::MAX).rev()));
}
