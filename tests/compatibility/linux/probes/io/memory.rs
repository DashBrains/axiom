// SPDX-License-Identifier: MPL-2.0

use crate::{
    BRK, CLOSE, FILE, MMAP, MPROTECT, MUNMAP, PAGE, PRIVATE_ANON, READ, RW, UNMAPPED, call, exit,
    fd, get_byte, map, put_byte, result, syscall,
};

pub(crate) fn run() {
    heap_contents();
    mapping_errors();
    mapping_contents();
    protect_mixed_ranges();
}

fn heap_contents() {
    let start = call(BRK, [0; 3]).cast_unsigned();
    result(
        "brk query aligned",
        start != 0 && start.is_multiple_of(PAGE),
    );
    let end = start + 2 * PAGE;
    let grown = call(BRK, [end, 0, 0]).cast_unsigned() == end;
    result("brk grow two pages", grown);
    if !grown {
        exit(111);
    }
    result(
        "brk huge request keeps the current break",
        call(BRK, [u64::MAX, 0, 0]).cast_unsigned() == end,
    );
    result("brk fresh page byte", get_byte(start + PAGE));
    put_byte(start, 71);
    put_byte(start + PAGE, 72);
    let short = start + 1;
    result(
        "brk shrink to one retained byte",
        call(BRK, [short, 0, 0]).cast_unsigned() == short,
    );
    result("brk retained page byte", get_byte(start));
    let regrown = call(BRK, [end, 0, 0]).cast_unsigned() == end;
    result("brk regrow released page", regrown);
    if !regrown {
        exit(111);
    }
    result("brk discarded page byte", get_byte(start + PAGE));
    result(
        "brk restore",
        call(BRK, [start, 0, 0]).cast_unsigned() == start,
    );
}

fn mapping_errors() {
    result(
        "mmap zero length",
        syscall(MMAP, [0, 0, RW, PRIVATE_ANON, u64::MAX, 0]),
    );
    result(
        "mmap huge length",
        syscall(MMAP, [0, u64::MAX, RW, PRIVATE_ANON, u64::MAX, 0]),
    );
    result(
        "mmap missing mapping type",
        syscall(MMAP, [0, PAGE, RW, 0x20, u64::MAX, 0]),
    );
    result(
        "mmap invalid file fd",
        syscall(MMAP, [0, PAGE, 1, 2, u64::MAX, 0]),
    );
    result(
        "mmap unaligned offset",
        syscall(MMAP, [0, PAGE, RW, PRIVATE_ANON, u64::MAX, 1]),
    );
    result(
        "munmap unaligned address",
        call(MUNMAP, [UNMAPPED + 1, PAGE, 0]),
    );
    result("munmap zero length", call(MUNMAP, [UNMAPPED, 0, 0]));
    result("munmap huge length", call(MUNMAP, [UNMAPPED, u64::MAX, 0]));
    result("munmap hole", call(MUNMAP, [UNMAPPED, PAGE, 0]));
    result(
        "mprotect unaligned address",
        call(MPROTECT, [UNMAPPED + 1, PAGE, 1]),
    );
    result("mprotect zero length", call(MPROTECT, [UNMAPPED, 0, 1]));
    result(
        "mprotect invalid protection bits",
        call(MPROTECT, [UNMAPPED, PAGE, 0x80]),
    );
    result(
        "mprotect huge length",
        call(MPROTECT, [UNMAPPED, u64::MAX, 1]),
    );
    result("mprotect hole", call(MPROTECT, [UNMAPPED, PAGE, 1]));
}

fn mapping_contents() {
    let address = map(0, 3 * PAGE, RW);
    result(
        "mmap without hint aligned",
        address != 0 && address.is_multiple_of(PAGE),
    );
    result("anonymous first byte", get_byte(address));
    put_byte(address, 65);
    put_byte(address + PAGE, 66);
    put_byte(address + 2 * PAGE, 67);
    result(
        "munmap middle page",
        call(MUNMAP, [address + PAGE, PAGE, 0]),
    );
    result("first retained page byte", get_byte(address));
    result("last retained page byte", get_byte(address + 2 * PAGE));

    let input = fd(FILE, 0);
    result(
        "read into unmapped middle",
        call(READ, [input, address + PAGE, 1]),
    );
    result(
        "mprotect across hole",
        call(MPROTECT, [address, 3 * PAGE, 1]),
    );
    result(
        "write through syscall after protection across hole",
        call(READ, [input, address, 1]),
    );
    result("first byte after protection across hole", get_byte(address));
    result("close protection input", call(CLOSE, [input, 0, 0]));
    result(
        "munmap across mapped pages and hole",
        call(MUNMAP, [address, 3 * PAGE, 0]),
    );

    let reused = map(address, PAGE, RW);
    result(
        "mmap with a free hint aligned",
        reused != 0 && reused.is_multiple_of(PAGE),
    );
    result("mmap after unmap starts zero", get_byte(reused));
    result("unmap hinted mapping", call(MUNMAP, [reused, PAGE, 0]));
}

fn protect_mixed_ranges() {
    let first = map(UNMAPPED, PAGE, RW);
    let second = map(first + PAGE, PAGE, RW);
    let adjacent = second == first + PAGE;
    result("separate mappings adjacent", adjacent);
    if !adjacent {
        exit(111);
    }

    put_byte(first, 86);
    put_byte(second, 87);
    result(
        "mprotect across adjacent mappings",
        call(MPROTECT, [first, 2 * PAGE, 1]),
    );
    result("first protected byte retained", get_byte(first));
    result("second protected byte retained", get_byte(second));
    let input = fd(FILE, 0);
    result(
        "write to protected first page",
        call(READ, [input, first, 1]),
    );
    result(
        "write to protected second page",
        call(READ, [input, second, 1]),
    );
    result(
        "mprotect restore across adjacent mappings",
        call(MPROTECT, [first, 2 * PAGE, RW]),
    );
    result(
        "write to restored second page",
        call(READ, [input, second, 1]),
    );
    result("restored page received byte", get_byte(second));
    result("close adjacent input", call(CLOSE, [input, 0, 0]));
    result(
        "unmap adjacent mappings",
        call(MUNMAP, [first, 2 * PAGE, 0]),
    );

    let guard = map(0, PAGE, 0);
    result(
        "enable anonymous none guard",
        call(MPROTECT, [guard, PAGE, RW]),
    );
    result("enabled guard starts zero", get_byte(guard));
    result("unmap enabled guard", call(MUNMAP, [guard, PAGE, 0]));
}
