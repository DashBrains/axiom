use super::*;

/// The mask of a CPU that supports every bit, denormals-are-zero included.
const FULL: MxcsrMask = MxcsrMask::from_saved(0xffff);
/// The mask of a CPU without denormals-are-zero, which writes 0.
const OLD: MxcsrMask = MxcsrMask::from_saved(0);

/// A saved area without a pending error whose other bytes are all set, the
/// reserved ones and those of the pointers included.
fn area() -> [u8; IMAGE_SIZE] {
    let mut area = core::array::from_fn(|index| u8::try_from(index % 251).expect("below 251") | 1);
    put(&mut area, 0, &0x037f_u16.to_le_bytes());
    put(&mut area, 2, &0x3800_u16.to_le_bytes());
    put(&mut area, 24, &0x1f80_u32.to_le_bytes());
    put(&mut area, 28, &0xffff_u32.to_le_bytes());
    area
}

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

/// Where the reserved bytes of the image are.
fn reserved_bytes() -> impl Iterator<Item = usize> {
    let after_registers = (0..8).flat_map(|register| {
        let end = 32 + 16 * (register + 1);
        end - 6..end
    });
    [5].into_iter().chain(after_registers).chain(416..512)
}

/// What both directions make of `area`: the image handed out, and the image
/// loaded from a program that supplies these bytes, with 0 in the reserved
/// ones.
fn both_ways(area: &[u8; IMAGE_SIZE]) -> [[u8; IMAGE_SIZE]; 2] {
    let mut supplied = VectorState::from_saved(area, FULL);
    let handed_out = supplied.image;

    supplied.image = *area;
    for at in reserved_bytes() {
        supplied.image[at] = 0;
    }
    [handed_out, supplied.loadable(FULL).expect("a valid state")]
}

#[test]
fn the_layout_is_fixed() {
    assert_eq!(size_of::<VectorState>(), 576);
    assert_eq!(
        [
            offset_of!(VectorState, size),
            offset_of!(VectorState, format),
            offset_of!(VectorState, components),
            offset_of!(VectorState, reserved),
            offset_of!(VectorState, image),
        ],
        [0, 4, 8, 16, 64]
    );
    assert_eq!((COMPONENT_X87, COMPONENT_SSE, FORMAT_FXSAVE), (1, 2, 1));

    let bytes: [u8; 576] =
        core::array::from_fn(|index| u8::try_from(index % 251).expect("below 251"));
    let record = VectorState::decode(&bytes);
    assert_eq!(record.size, 0x0302_0100);
    assert_eq!(record.format, 0x0706_0504);
    assert_eq!(record.components, 0x0f0e_0d0c_0b0a_0908);
    assert_eq!(record.reserved, bytes[16..64]);
    assert_eq!(record.image, bytes[64..]);
    assert_eq!(record.encode(), bytes);
}

#[test]
fn a_record_names_its_size_format_and_components() {
    let record = VectorState::from_saved(&area(), FULL);

    assert_eq!((record.size, record.format, record.components), (576, 1, 3));
    assert_eq!(record.reserved, [0; 48]);
}

#[test]
fn the_control_word_keeps_its_writable_bits() {
    for (given, wanted) in [
        (0x0000, 0x0040),
        (0x037f, 0x037f),
        (0x1f3f, 0x1f7f),
        (0xffff, 0x1f7f),
        (0xe080, 0x0040),
    ] {
        let mut area = area();
        put(&mut area, 0, &u16::to_le_bytes(given));

        for image in both_ways(&area) {
            assert_eq!(half(&image, 0), wanted, "{given:#x}");
        }
    }
}

#[test]
fn the_pending_bits_follow_the_flags_and_the_masks() {
    for (control, given, wanted) in [
        // No flag, with the pending bits set by mistake.
        (0x037f, 0x8080, 0x0000),
        // A masked error, and the same one unmasked.
        (0x037f, 0x8084, 0x0004),
        (0x037b, 0x0004, 0x8084),
        // Another error is unmasked than the flagged one.
        (0x037e, 0x0004, 0x0004),
        // Condition bits, the stack top, and the stack fault stay.
        (0x037f, 0x7f40, 0x7f40),
        (0x0340, 0x003f, 0x80bf),
    ] {
        let mut area = area();
        put(&mut area, 0, &u16::to_le_bytes(control));
        put(&mut area, 2, &u16::to_le_bytes(given));

        for image in both_ways(&area) {
            assert_eq!(half(&image, 2), wanted, "{control:#x}, {given:#x}");
        }
    }
}

#[test]
fn stale_pointers_are_hidden_unless_an_error_is_pending() {
    let mut area = area();
    assert!(area[6..24].iter().all(|&byte| byte != 0));
    for image in both_ways(&area) {
        assert_eq!(image[6..24], [0; 18]);
    }

    // Pending bits without an unmasked error do not reveal them.
    put(&mut area, 2, &0x8084_u16.to_le_bytes());
    for image in both_ways(&area) {
        assert_eq!(image[6..24], [0; 18]);
    }

    put(&mut area, 0, &0x037b_u16.to_le_bytes());
    for image in both_ways(&area) {
        assert_eq!(half(&image, 6), half(&area, 6) & 0x07ff);
        assert_eq!(image[8..24], area[8..24]);
    }
}

#[test]
fn the_corrected_status_word_decides_about_the_pointers() {
    for (control, given, is_kept) in [
        // Bit 7 is set, but the flagged error is masked.
        (0x037f, 0x8084, false),
        // Bit 7 is clear, but the flagged error is not masked.
        (0x037b, 0x0004, true),
    ] {
        let mut area = area();
        put(&mut area, 0, &u16::to_le_bytes(control));
        put(&mut area, 2, &u16::to_le_bytes(given));

        for image in both_ways(&area) {
            assert_ne!(half(&image, 2) & 1 << 7, given & 1 << 7);
            assert_eq!(half(&image, 2) & 1 << 7 != 0, is_kept);
            for field in [6..8, 8..16, 16..24] {
                let is_zero = image[field].iter().all(|&byte| byte == 0);
                assert_eq!(!is_zero, is_kept, "{control:#x}, {given:#x}");
            }
        }
    }
}

#[test]
fn an_opcode_has_eleven_bits() {
    let mut area = area();
    put(&mut area, 0, &0x037b_u16.to_le_bytes());
    put(&mut area, 2, &0x8084_u16.to_le_bytes());
    put(&mut area, 6, &0xffff_u16.to_le_bytes());

    for image in both_ways(&area) {
        assert_eq!(half(&image, 6), 0x07ff);
    }
}

#[test]
fn registers_and_used_bits_stay_as_they_are() {
    let area = area();

    for image in both_ways(&area) {
        assert_eq!(image[4], area[4]);
        assert_eq!(image[24..28], area[24..28]);
        for register in 0..8 {
            let at = 32 + 16 * register;
            assert_eq!(image[at..at + 10], area[at..at + 10], "x87 {register}");
        }
        for register in 0..16 {
            let at = 160 + 16 * register;
            assert_eq!(image[at..at + 16], area[at..at + 16], "XMM {register}");
        }
    }
}

#[test]
fn reserved_bytes_are_handed_out_as_zero() {
    let area = area();
    assert!(reserved_bytes().all(|at| area[at] != 0));

    let image = VectorState::from_saved(&area, FULL).image;
    assert_eq!(reserved_bytes().count(), 1 + 8 * 6 + 96);
    for at in reserved_bytes() {
        assert_eq!(image[at], 0, "offset {at}");
    }
}

#[test]
fn a_reserved_byte_that_is_not_zero_is_refused() {
    let good = VectorState::from_saved(&area(), FULL);

    for at in reserved_bytes() {
        let mut record = good;
        record.image[at] = 1;
        assert_eq!(
            record.loadable(FULL),
            Err(AxiomError::InvalidArgument),
            "offset {at}"
        );
    }
}

#[test]
fn the_mask_field_is_the_mask_of_this_cpu() {
    let mut area = area();
    put(&mut area, 28, &0xdead_beef_u32.to_le_bytes());

    // The value from a program is ignored.
    for image in both_ways(&area) {
        assert_eq!(word(&image, 28), 0xffff);
    }
    assert_eq!(
        word(&VectorState::from_saved(&area, OLD).image, 28),
        0xffbf,
        "a CPU that writes 0 has this mask"
    );
}

#[test]
fn a_mxcsr_bit_outside_the_mask_is_refused() {
    let mut record = VectorState::from_saved(&area(), OLD);
    for bit in 0..32 {
        put(&mut record.image, 24, &(1_u32 << bit).to_le_bytes());

        let result = record.loadable(OLD).map(|image| word(&image, 24));
        if bit == 6 || bit >= 16 {
            assert_eq!(result, Err(AxiomError::InvalidArgument), "bit {bit}");
        } else {
            assert_eq!(result, Ok(1 << bit), "bit {bit}");
        }
    }

    put(&mut record.image, 24, &0xffff_u32.to_le_bytes());
    assert!(record.loadable(FULL).is_ok());
    assert_eq!(record.loadable(OLD), Err(AxiomError::InvalidArgument));
}

#[test]
fn an_mxcsr_bit_outside_the_mask_is_not_handed_out() {
    for (mask, given, wanted) in [
        (FULL, 0x8000_df80, 0xdf80),
        (FULL, u32::MAX, 0xffff),
        (OLD, u32::MAX, 0xffbf),
        (OLD, 0x1fc0, 0x1f80),
    ] {
        let mut area = area();
        put(&mut area, 24, &u32::to_le_bytes(given));

        let record = VectorState::from_saved(&area, mask);
        assert_eq!(word(&record.image, 24), wanted, "{given:#x}");
        assert_eq!(record.loadable(mask), Ok(record.image), "{given:#x}");
    }
}

#[test]
fn a_wrong_header_is_refused() {
    let good = VectorState::from_saved(&area(), FULL);
    assert!(good.loadable(FULL).is_ok());

    let mut refused = Vec::new();
    refused.extend([0, 575, 577, 512].map(|size| VectorState { size, ..good }));
    refused.extend([0, 2, u32::MAX].map(|format| VectorState { format, ..good }));
    refused.extend([0, 1, 2, 7, 3 | 1 << 63].map(|components| VectorState { components, ..good }));
    refused.extend((0..48).map(|at| {
        let mut record = good;
        record.reserved[at] = 1;
        record
    }));

    for record in refused {
        assert_eq!(record.loadable(FULL), Err(AxiomError::InvalidArgument));
    }
}

#[test]
fn a_state_from_the_same_cpu_is_accepted_unchanged() {
    let mut pending = area();
    put(&mut pending, 0, &0x037b_u16.to_le_bytes());
    put(&mut pending, 2, &0x8084_u16.to_le_bytes());

    for (area, mask) in [(area(), FULL), (area(), OLD), (pending, FULL)] {
        let record = VectorState::from_saved(&area, mask);
        assert_eq!(record.loadable(mask), Ok(record.image));
    }
}

#[test]
fn a_record_is_read_from_any_address() {
    let record = VectorState::from_saved(&area(), FULL);
    let mut memory = [0xff; VectorState::SIZE + 16];

    for start in 0..16 {
        put(&mut memory, start, &record.encode());
        let bytes = memory[start..].first_chunk().expect("a whole record");

        let read = VectorState::decode(bytes);
        assert_eq!(read, record, "at {start}");
        assert_eq!(read.loadable(FULL), Ok(record.image), "at {start}");
    }
}

const START: ThreadStart = ThreadStart {
    entry: user::WINDOW_START,
    stack: user::WINDOW_START + 16,
    thread_pointer: 0,
    args: [3, u64::MAX],
    flags: 0,
    reserved: 0,
};

#[test]
fn the_start_record_has_a_fixed_layout() {
    let record = ThreadStart {
        entry: 0x0101,
        stack: 0x0202,
        thread_pointer: 0x0303,
        args: [0x0404, 0x0505],
        flags: 0x0606,
        reserved: 0x0707,
    };
    let bytes = record.encode();
    for (at, value) in [
        (0, 0x0101),
        (8, 0x0202),
        (16, 0x0303),
        (24, 0x0404),
        (32, 0x0505),
        (40, 0x0606),
        (44, 0x0707),
    ] {
        assert_eq!(half(&bytes, at), value, "at {at}");
    }
    assert_eq!(bytes.iter().filter(|&&byte| byte != 0).count(), 14);
    assert_eq!(ThreadStart::decode(&bytes), record);
}

#[test]
fn a_start_accepts_exactly_the_documented_values() {
    let end = user::WINDOW_END;
    let accepted = [
        START,
        ThreadStart {
            entry: end - 1,
            ..START
        },
        ThreadStart {
            stack: end,
            ..START
        },
        ThreadStart {
            thread_pointer: end - 1,
            ..START
        },
        ThreadStart {
            thread_pointer: 1,
            ..START
        },
    ];
    for record in accepted {
        assert_eq!(record.check(), Ok(()), "{record:?}");
    }

    let refused = [
        ThreadStart {
            entry: user::WINDOW_START - 1,
            ..START
        },
        ThreadStart {
            entry: end,
            ..START
        },
        ThreadStart {
            stack: user::WINDOW_START,
            ..START
        },
        ThreadStart {
            stack: START.stack + 8,
            ..START
        },
        ThreadStart {
            stack: end + 16,
            ..START
        },
        ThreadStart {
            thread_pointer: end,
            ..START
        },
        ThreadStart {
            thread_pointer: u64::MAX,
            ..START
        },
        ThreadStart { flags: 1, ..START },
        ThreadStart {
            reserved: 1,
            ..START
        },
    ];
    for record in refused {
        assert_eq!(
            record.check(),
            Err(AxiomError::InvalidArgument),
            "{record:?}"
        );
    }
}

#[test]
fn fault_registers_follow_the_wire_order() {
    let mut wire = [0; Registers::SIZE];
    let (slots, _) = wire.as_chunks_mut::<8>();
    let expected = core::array::from_fn(|index| 0x0102_0304_0506_0700 + index as u64);
    for (slot, word) in slots.iter_mut().zip(expected) {
        *slot = word.to_le_bytes();
    }

    let regs = Registers::decode(&wire);
    let fields = [
        regs.rax,
        regs.rbx,
        regs.rcx,
        regs.rdx,
        regs.rsi,
        regs.rdi,
        regs.rbp,
        regs.rsp,
        regs.r8,
        regs.r9,
        regs.r10,
        regs.r11,
        regs.r12,
        regs.r13,
        regs.r14,
        regs.r15,
        regs.rip,
        regs.rflags,
        regs.fs_base,
        regs.gs_base,
    ];
    assert_eq!(fields, expected);
    assert_eq!(regs.encode(), wire);
}

#[test]
fn thread_start_uses_the_targets_limits_for_all_three_addresses() {
    let limits = 0x1_0000..0x4000_0000_0000;
    let start = ThreadStart {
        entry: limits.start,
        stack: limits.end,
        thread_pointer: limits.end - 1,
        ..ThreadStart::default()
    };
    assert_eq!(start.check_in(limits.clone()), Ok(()));
    assert_eq!(
        ThreadStart {
            thread_pointer: 0,
            ..start
        }
        .check_in(limits.clone()),
        Ok(())
    );

    for invalid in [
        ThreadStart {
            entry: limits.start - 1,
            ..start
        },
        ThreadStart {
            entry: limits.end,
            ..start
        },
        ThreadStart {
            stack: limits.start,
            ..start
        },
        ThreadStart {
            stack: limits.end + 16,
            ..start
        },
        ThreadStart {
            thread_pointer: limits.end,
            ..start
        },
    ] {
        assert_eq!(
            invalid.check_in(limits.clone()),
            Err(AxiomError::InvalidArgument)
        );
    }
}
