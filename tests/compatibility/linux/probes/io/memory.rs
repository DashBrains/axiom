// SPDX-License-Identifier: MPL-2.0

use crate::{
    BRK, CLOSE, DIR, FILE, MMAP, MPROTECT, MUNMAP, NULL, PAGE, PRIVATE_ANON, READ, RW, UNMAPPED,
    WRITE, call, exit, fd, get_byte, map, put_byte, result, syscall,
};

pub(crate) fn run() {
    heap_contents();
    mapping_errors();
    mapping_contents();
    protect_mixed_ranges();
    protect_middle_page();
    enable_nonfixed_none();
    fixed_guards();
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
    let null = fd(NULL, 0);
    let dir = fd(DIR, 0x10000);
    result("mmap null device", syscall(MMAP, [0, PAGE, 1, 2, null, 0]));
    result("mmap directory", syscall(MMAP, [0, PAGE, 1, 2, dir, 0]));
    result("close null mapping source", call(CLOSE, [null, 0, 0]));
    result("close directory mapping source", call(CLOSE, [dir, 0, 0]));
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
}

fn protect_middle_page() {
    let first = map(0, 2 * PAGE + 1, RW);
    let middle = first + PAGE;
    let last = middle + PAGE;
    put_byte(first, b'A');
    put_byte(middle, b'B');
    put_byte(last, b'C');
    let hinted = map(middle, PAGE, RW);
    result(
        "occupied mmap hint selects a separate page",
        hinted < first || hinted > last,
    );
    result(
        "mapping at an occupied hint preserves its byte",
        get_byte(middle),
    );
    result(
        "mapping chosen from an occupied hint is zeroed",
        get_byte(hinted),
    );
    result(
        "unmap mapping from occupied hint",
        call(MUNMAP, [hinted, PAGE, 0]),
    );

    result(
        "protect only the middle page as none",
        call(MPROTECT, [middle, PAGE, 0]),
    );
    let input = fd(FILE, 0);
    result("copy into middle none page", call(READ, [input, middle, 1]));
    result("copy out of middle none page", call(WRITE, [1, middle, 1]));
    result(
        "first page stays writable after split",
        call(READ, [input, first, 1]),
    );
    result(
        "last rounded page stays writable after split",
        call(READ, [input, last, 1]),
    );
    result("first page byte after split", get_byte(first));
    result("last page byte after split", get_byte(last));
    let restored = call(MPROTECT, [middle, PAGE, RW]);
    result("restore the middle page after split", restored);
    if restored != 0 {
        exit(111);
    }
    result(
        "middle page retains its byte after protection",
        get_byte(middle),
    );
    result("close split protection input", call(CLOSE, [input, 0, 0]));
    result(
        "unmap all three split pages",
        call(MUNMAP, [first, 3 * PAGE, 0]),
    );
}

fn enable_nonfixed_none() {
    let page = map(0, PAGE, 0);
    let enabled = call(MPROTECT, [page, PAGE, RW]);
    result("enable non-fixed anonymous none mapping", enabled);
    if enabled != 0 {
        exit(111);
    }
    result("enabled non-fixed mapping starts zero", get_byte(page));
    result(
        "unmap enabled non-fixed mapping",
        call(MUNMAP, [page, PAGE, 0]),
    );
}

fn place_fixed_guard(name: &str, address: u64) {
    const MAP_FIXED: u64 = 0x10;
    let raw = syscall(
        MMAP,
        [address, PAGE, 0, PRIVATE_ANON | MAP_FIXED, u64::MAX, 0],
    );
    result(name, raw.cast_unsigned() == address);
    if raw.cast_unsigned() != address {
        result("fixed guard mmap result", raw);
        exit(111);
    }
}

fn fixed_guards() {
    result(
        "ensure fixed guard address is free",
        call(MUNMAP, [UNMAPPED, PAGE, 0]),
    );
    place_fixed_guard("reserve a fixed none guard on a free page", UNMAPPED);
    place_fixed_guard("reserve the same fixed none guard again", UNMAPPED);
    let input = fd(FILE, 0);
    result(
        "read into fixed none guard",
        call(READ, [input, UNMAPPED, 1]),
    );
    result("write from fixed none guard", call(WRITE, [1, UNMAPPED, 1]));
    let enabled = call(MPROTECT, [UNMAPPED, PAGE, RW]);
    result("enable fixed guard on a free page", enabled);
    if enabled != 0 {
        exit(111);
    }
    result("enabled fixed guard starts zero", get_byte(UNMAPPED));
    result(
        "unmap enabled fixed guard",
        call(MUNMAP, [UNMAPPED, PAGE, 0]),
    );

    let first = map(0, 3 * PAGE, RW);
    let middle = first + PAGE;
    let last = middle + PAGE;
    put_byte(first, b'X');
    put_byte(middle, b'Y');
    put_byte(last, b'Z');
    place_fixed_guard("replace the middle page with a fixed none guard", middle);
    result(
        "read into replacement guard",
        call(READ, [input, middle, 1]),
    );
    result("write from replacement guard", call(WRITE, [1, middle, 1]));
    let enabled = call(MPROTECT, [middle, PAGE, RW]);
    result("enable the fixed replacement guard", enabled);
    if enabled != 0 {
        exit(111);
    }
    result(
        "replacement guard discards the old page contents",
        get_byte(middle),
    );
    result(
        "replacement guard preserves the preceding page",
        get_byte(first),
    );
    result(
        "replacement guard preserves the following page",
        get_byte(last),
    );
    place_fixed_guard("reserve the middle page again before unmapping", middle);
    result(
        "unmap the reserved page and neighboring mappings",
        call(MUNMAP, [first, 3 * PAGE, 0]),
    );
    result(
        "unmapped former guard cannot be enabled",
        call(MPROTECT, [middle, PAGE, RW]),
    );
    result("close fixed guard input", call(CLOSE, [input, 0, 0]));
}
