use super::*;
use elf_check::LinuxPlacement;

const ENTRY: u64 = 0x40_0100;
const STACK: Range<u64> = 0x80_0000..0x80_1000;
const WINDOW: Range<u64> = 0x1_0000..0x3fff_ffff_f000;

fn elf() -> [u8; 512] {
    let mut bytes = [0; 512];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16..24].copy_from_slice(&[2, 0, 62, 0, 1, 0, 0, 0]);
    bytes[24..32].copy_from_slice(&ENTRY.to_le_bytes());
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[52..58].copy_from_slice(&[64, 0, 56, 0, 1, 0]);
    for (offset, value) in [
        (64, (5 << 32) | 1),
        (80, 0x40_0000),
        (96, 512),
        (104, 512),
        (112, 4096),
    ] {
        bytes[offset..offset + 8].copy_from_slice(&u64::to_le_bytes(value));
    }
    bytes
}

fn checked_image(bytes: &[u8]) -> LinuxImage<'_> {
    LinuxImage::new(
        bytes,
        LinuxPlacement {
            bias: 0,
            window: WINDOW,
            max_pages: 1,
        },
    )
    .unwrap()
}

fn sample() -> StackInput<'static> {
    StackInput {
        argv: &[b"bb", b"echo"],
        envp: &[b"A=B"],
        execfn: b"/bin/bb",
        random: *b"abcdefghijklmnop",
    }
}

#[test]
fn complete_stack_matches_the_psabi_word_layout() {
    let elf = elf();
    let image = checked_image(&elf);
    let plan = plan_start(&image, STACK, &sample()).unwrap();

    // Hand-derived from psABI section 3.4.1: six argument/environment words,
    // thirty auxv words, twelve bytes of padding and 36 bytes of string/random
    // data including the NUL terminators, for 336 total bytes.
    let expected_words: [u64; 36] = [
        2, 0x80_0fdc, 0x80_0fdf, 0, 0x80_0fe4, 0, 3, 0x40_0040, 4, 56, 5, 1, 6, 4096, 7, 0, 8, 0,
        9, ENTRY, 11, 0, 12, 0, 13, 0, 14, 0, 23, 0, 25, 0x80_0ff0, 31, 0x80_0fe8, 0, 0,
    ];
    let expected: Vec<u8> = expected_words
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .chain(*b"\0\0\0\0\0\0\0\0\0\0\0\0bb\0echo\0A=B\0/bin/bb\0abcdefghijklmnop")
        .collect();

    assert_eq!(plan.bytes(), expected);
    assert_eq!(plan.rsp(), 0x80_0eb0);
    assert_eq!(plan.image().entry(), ENTRY);
    assert_eq!(plan.stack(), (STACK, Permissions::READ_WRITE));
    assert_eq!(plan.guard(), 0x7f_f000..0x80_0000);
}

#[test]
fn layout_rejects_overlap_bad_bounds_and_outsize_payloads() {
    let elf = elf();
    let image = checked_image(&elf);
    for stack in [
        0x40_1000..0x40_2000,                   // image collides with guard
        0x3f_f000..0x40_1000,                   // image collides with stack
        0x80_0001..0x80_1000,                   // unaligned
        0x80_0000..0x80_0000,                   // empty
        WINDOW.start..WINDOW.start + PAGE_SIZE, // guard outside the window
        WINDOW.end..WINDOW.end + PAGE_SIZE,
        0x5000_0000..0x5000_1000, // exceeds compact span
    ] {
        assert_eq!(
            plan_start(&image, stack, &sample()).unwrap_err(),
            Errno::Einval
        );
    }

    let large_stack = 0x80_0000..0x84_0000;
    // 272 vector bytes + one execfn terminator + 16 random bytes.
    let exact = vec![b'a'; MAX_STACK_PAYLOAD - 290];
    let mut input = StackInput {
        argv: &[&exact],
        envp: &[],
        execfn: b"",
        random: [0; 16],
    };
    assert_eq!(
        plan_start(&image, large_stack.clone(), &input)
            .unwrap()
            .bytes()
            .len(),
        MAX_STACK_PAYLOAD
    );
    assert_eq!(plan_start(&image, STACK, &input).unwrap_err(), Errno::E2big);
    let red_zone_edge = vec![b'a'; 4096 - 128 - 290];
    let red_zone_argv = [&red_zone_edge[..]];
    input.argv = &red_zone_argv;
    assert_eq!(
        plan_start(&image, STACK, &input).unwrap().rsp(),
        STACK.start + 128
    );
    let red_zone_overlap = vec![b'a'; red_zone_edge.len() + 1];
    let red_zone_argv = [&red_zone_overlap[..]];
    input.argv = &red_zone_argv;
    assert_eq!(plan_start(&image, STACK, &input).unwrap_err(), Errno::E2big);

    let over = vec![b'a'; exact.len() + 1];
    let oversized = [&over[..]];
    input.argv = &oversized;
    assert_eq!(
        plan_start(&image, large_stack.clone(), &input).unwrap_err(),
        Errno::E2big
    );
    let pointers = vec![b"".as_slice(); MAX_STACK_PAYLOAD / 8];
    input.argv = &pointers;
    assert_eq!(
        plan_start(&image, large_stack, &input).unwrap_err(),
        Errno::E2big
    );
}

#[test]
fn empty_and_odd_word_vectors_keep_terminators_and_auxv_pointers() {
    let elf = elf();
    let image = checked_image(&elf);
    for (argv, envp, prefix, stack_pointer, payload) in [
        (
            &[][..],
            &[][..],
            &[0, 0, 0][..],
            0x80_0ee0,
            b"/bin/bb\0abcdefghijklmnop".as_slice(),
        ),
        (
            &[b"bb".as_slice()][..],
            &[b"A=B".as_slice()][..],
            &[1, 0x80_0fe1, 0, 0x80_0fe4, 0][..],
            0x80_0ec0,
            b"bb\0A=B\0/bin/bb\0abcdefghijklmnop".as_slice(),
        ),
    ] {
        let input = StackInput {
            argv,
            envp,
            ..sample()
        };
        let plan = plan_start(&image, STACK, &input).unwrap();
        let words = prefix.len() + 30;
        let (vector, tail) = plan.bytes().split_at(words * 8);
        let vector: Vec<u64> = vector
            .as_chunks::<8>()
            .0
            .iter()
            .copied()
            .map(u64::from_le_bytes)
            .collect();

        assert_eq!(plan.rsp(), stack_pointer);
        assert_eq!(plan.rsp() % 16, 0);
        assert_eq!(&vector[..prefix.len()], prefix);
        assert_eq!(&vector[words - 6..], &[25, 0x80_0ff0, 31, 0x80_0fe8, 0, 0]);
        let (padding, data) = tail.split_at(tail.len() - payload.len());
        assert!(padding.iter().all(|&byte| byte == 0));
        assert_eq!(data, payload);
    }
}

#[test]
fn all_stack_string_groups_reject_embedded_nul() {
    let elf = elf();
    let image = checked_image(&elf);
    for input in [
        StackInput {
            argv: &[b"x\0y"],
            ..sample()
        },
        StackInput {
            envp: &[b"X=y\0z"],
            ..sample()
        },
        StackInput {
            execfn: b"/bin/bb\0x",
            ..sample()
        },
    ] {
        assert_eq!(
            plan_start(&image, STACK, &input).unwrap_err(),
            Errno::Einval
        );
    }
}
