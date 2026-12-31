// SPDX-License-Identifier: MPL-2.0

use crate::{
    ARCH_PRCTL, CLOSE, DIR, FCNTL, FILE, GETDENTS64, GETUID, Hex, IOCTL, LSTAT, MPROTECT, MUNMAP,
    NULL, OPEN, OUTSIDE_USER, PAGE, READ, RW, SENDFILE, SET_TID_ADDRESS, STAT, UNMAPPED, WRITE,
    WRITEV, addr, call, fd, map, open, report, result, syscall,
};

pub(crate) fn run() {
    descriptor_errors();
    bad_buffers();
    paths();
    records();
}

fn descriptor_errors() {
    let bad = u64::MAX;
    for (name, number) in [
        ("read bad fd before pointer", READ),
        ("write bad fd before pointer", WRITE),
        ("writev bad fd before vector count", WRITEV),
        ("getdents bad fd before buffer", GETDENTS64),
        ("ioctl bad fd before request", IOCTL),
        ("fcntl bad fd before command", FCNTL),
        ("close bad fd", CLOSE),
    ] {
        result(name, call(number, [bad, bad, bad]));
    }

    let input = fd(FILE, 0);
    let mut buffer = [0; 8];
    let bytes = addr(buffer.as_mut_ptr());
    result("write read-only fd", call(WRITE, [input, bytes, 0]));
    result(
        "writev read-only fd with zero vectors",
        call(WRITEV, [input, 0, 0]),
    );
    let write_only = fd(NULL, 1);
    result("read write-only fd", call(READ, [write_only, bytes, 0]));
    result("close write-only fd", call(CLOSE, [write_only, 0, 0]));
    result("getdents regular fd", call(GETDENTS64, [input, bytes, 8]));
    result(
        "sendfile bad input first",
        syscall(SENDFILE, [bad, bad, 0, bad, 0, 0]),
    );
    result(
        "sendfile oversized count before output",
        syscall(SENDFILE, [bad, input, 0, bad, 0, 0]),
    );
    result(
        "sendfile bad output",
        syscall(SENDFILE, [bad, input, 0, 1, 0, 0]),
    );
    result("fcntl unknown command", call(FCNTL, [input, 0x7fff, 0]));
    result("fcntl set cloexec", call(FCNTL, [input, 2, 1]));
    result("fcntl get cloexec", call(FCNTL, [input, 1, 0]));
    result(
        "fcntl accepts extra descriptor flag bits",
        call(FCNTL, [input, 2, bad]),
    );
    result("fcntl keeps only cloexec", call(FCNTL, [input, 1, 0]));
    result("close live fd", call(CLOSE, [input, 0, 0]));
    result("close closed fd", call(CLOSE, [input, 0, 0]));
    result("writev bad fd with zero vectors", call(WRITEV, [bad, 0, 0]));
    descriptor_flags();
    result("ioctl null window size", call(IOCTL, [0, 0x5413, 0]));
    result("arch_prctl unknown code", call(ARCH_PRCTL, [0, 0, 0]));
    result("arch_prctl get FS null", call(ARCH_PRCTL, [0x1003, 0, 0]));
    result(
        "arch_prctl set FS out of range",
        call(ARCH_PRCTL, [0x1002, OUTSIDE_USER, 0]),
    );
    let uid = call(GETUID, [0; 3]);
    result(
        "getuid ignores arguments",
        uid >= 0 && call(GETUID, [bad, bad, bad]) == uid,
    );
    result(
        "getuid ignores high syscall selector bits",
        uid >= 0 && call((1 << 32) | GETUID, [0; 3]) == uid,
    );
    let tid = call(SET_TID_ADDRESS, [0; 3]);
    result(
        "set_tid_address does not dereference and returns the same TID",
        tid > 0 && call(SET_TID_ADDRESS, [OUTSIDE_USER, 0, 0]) == tid,
    );
    result("unknown syscall", call(0x3fff, [0; 3]));
}

fn descriptor_flags() {
    let low = fd(FILE, 0x8_0000);
    let high = fd(FILE, 0);
    result(
        "open with cloexec sets the descriptor flag",
        call(FCNTL, [low, 1, 0]),
    );
    result(
        "open without cloexec clears the descriptor flag",
        call(FCNTL, [high, 1, 0]),
    );
    result("close lower descriptor", call(CLOSE, [low, 0, 0]));
    let reopened = fd(FILE, 0);
    result(
        "open reuses the lowest free descriptor",
        low < high && reopened == low,
    );
    result(
        "reused slot has fresh descriptor flags",
        call(FCNTL, [reopened, 1, 0]),
    );
    result("close reused descriptor", call(CLOSE, [reopened, 0, 0]));
    result("close higher descriptor", call(CLOSE, [high, 0, 0]));

    let readonly = fd(FILE, 0x2_8900);
    result(
        "read-only open honors inert fixture flags",
        call(READ, [readonly, 0, 0]),
    );
    result(
        "close file opened with inert flags",
        call(CLOSE, [readonly, 0, 0]),
    );
}

fn bad_buffers() {
    result("munmap fixture hole", call(MUNMAP, [UNMAPPED, PAGE, 0]));
    let input = fd(FILE, 0);
    let null = fd(NULL, 1);
    let one = map(0, PAGE, RW);
    let pair = map(0, 2 * PAGE, RW);
    result(
        "unmap trailing buffer page",
        call(MUNMAP, [pair + PAGE, PAGE, 0]),
    );
    result("protect buffer read-only", call(MPROTECT, [one, PAGE, 1]));
    result(
        "arch_prctl get FS read-only buffer",
        call(ARCH_PRCTL, [0x1003, one, 0]),
    );
    for (name, pointer) in [
        ("read null buffer", 0),
        ("read unmapped buffer", UNMAPPED),
        ("read read-only buffer", one),
        ("read outside user range", OUTSIDE_USER),
    ] {
        result(name, call(READ, [input, pointer, 1]));
    }
    result("read null zero length", call(READ, [input, 0, 0]));
    result(
        "read outside user range zero length",
        call(READ, [input, OUTSIDE_USER, 0]),
    );
    result("read huge length", call(READ, [input, pair, u64::MAX]));
    result("write null buffer", call(WRITE, [1, 0, 1]));
    result("write unmapped buffer", call(WRITE, [1, UNMAPPED, 1]));
    result("write null zero length", call(WRITE, [1, 0, 0]));
    result(
        "write outside user range zero length",
        call(WRITE, [null, OUTSIDE_USER, 0]),
    );
    result("write huge length", call(WRITE, [null, pair, u64::MAX]));
    result(
        "write null device discards an inaccessible page",
        call(WRITE, [null, UNMAPPED, 1]),
    );
    result(
        "write null device transfer cap",
        call(WRITE, [null, pair, 0x8000_0000]),
    );
    result("stat null buffer", call(STAT, [addr(FILE.as_ptr()), 0, 0]));
    result(
        "stat read-only buffer",
        call(STAT, [addr(FILE.as_ptr()), one, 0]),
    );
    result(
        "stat across unmapped page",
        call(STAT, [addr(FILE.as_ptr()), pair + PAGE - 16, 0]),
    );
    result("stat null path", call(STAT, [0, pair, 0]));
    result(
        "lstat outside user range buffer",
        call(LSTAT, [addr(FILE.as_ptr()), OUTSIDE_USER, 0]),
    );
    let dir = fd(DIR, 0x10000);
    result("read directory", call(READ, [dir, pair, 1]));
    result(
        "read directory checks the range first",
        call(READ, [dir, OUTSIDE_USER, 1]),
    );
    result("getdents null buffer", call(GETDENTS64, [dir, 0, 24]));
    result("getdents zero length", call(GETDENTS64, [dir, pair, 0]));
    result(
        "getdents signed huge length",
        call(GETDENTS64, [dir, pair, u64::from(u32::MAX)]),
    );
    result("close directory", call(CLOSE, [dir, 0, 0]));
    result("close input", call(CLOSE, [input, 0, 0]));
    result("close null", call(CLOSE, [null, 0, 0]));
}

fn paths() {
    for (name, value) in [
        ("open null path", call(OPEN, [0, 0, 0])),
        ("open unmapped path", call(OPEN, [UNMAPPED, 0, 0])),
        (
            "open outside user range path",
            call(OPEN, [OUTSIDE_USER, 0, 0]),
        ),
        ("open empty path", open(b"\0", 0)),
        ("open missing path", open(b"/fixture/missing\0", 0)),
        ("open file as parent", open(b"/fixture/data/child\0", 0)),
        (
            "open file with trailing slash",
            open(b"/fixture/data/\0", 0),
        ),
        ("open file with directory flag", open(FILE, 0x10000)),
        (
            "open create directory before path",
            call(OPEN, [0, 0x10040, 0]),
        ),
        ("open directory as writable", open(DIR, 1)),
        ("open exclusive create of existing file", open(FILE, 0xc0)),
        (
            "open exclusive create of directory with slash",
            open(b"/fixture/\0", 0xc0),
        ),
    ] {
        result(name, value);
    }
    for (name, path) in [
        ("open relative path", b"fixture/data\0".as_slice()),
        ("open relative path with dot", b"./fixture/./data\0"),
        (
            "open path with parent and repeated slash",
            b"/fixture/..//fixture/data\0",
        ),
        (
            "open parent of root stays in fixture",
            b"/../../fixture/data\0",
        ),
    ] {
        let opened = open(path, 0);
        result(name, opened >= 0);
        if let Ok(opened) = u64::try_from(opened) {
            result("close resolved path", call(CLOSE, [opened, 0, 0]));
        }
    }
    let mut path = [b'a'; 258];
    if let Some(first) = path.first_mut() {
        *first = b'/';
    }
    if let Some(last) = path.get_mut(256) {
        *last = 0;
    }
    result("open component length 255", open(&path, 0));
    if let Some(last) = path.get_mut(256) {
        *last = b'a';
    }
    if let Some(last) = path.get_mut(257) {
        *last = 0;
    }
    result("open component length 256", open(&path, 0));

    let mut path = [b'/'; 4097];
    if let Some(last) = path.get_mut(4095) {
        *last = 0;
    }
    let root = open(&path, 0);
    result("open path length 4095", root);
    if let Ok(root) = u64::try_from(root) {
        result("close root", call(CLOSE, [root, 0, 0]));
    }
    if let Some(last) = path.get_mut(4095) {
        *last = b'/';
    }
    if let Some(last) = path.get_mut(4096) {
        *last = 0;
    }
    result("open path length 4096", open(&path, 0));
}

fn records() {
    let mut buffer = [0; 144];
    for (name, number, path) in [
        (
            "stat missing relative path",
            STAT,
            b"fixture/missing\0".as_slice(),
        ),
        ("lstat missing path", LSTAT, b"/fixture/missing\0"),
        ("stat file as parent", STAT, b"/fixture/data/child\0"),
        ("lstat file with trailing slash", LSTAT, b"/fixture/data/\0"),
    ] {
        result(
            name,
            call(number, [addr(path.as_ptr()), addr(buffer.as_mut_ptr()), 0]),
        );
    }
    for (name, number, path) in [
        ("stat file", STAT, FILE),
        ("lstat file", LSTAT, FILE),
        ("stat directory", STAT, DIR),
        ("stat null", STAT, NULL),
    ] {
        let mut record = [0xaa; 144];
        let pathname = addr(path.as_ptr());
        result(name, call(number, [pathname, addr(record.as_mut_ptr()), 0]));
        // Start the second call with every byte different from the first
        // result. This detects skipped writes even if a field equals 0xaa.
        let mut repeated = record.map(|byte| !byte);
        let repeated_status = call(number, [pathname, addr(repeated.as_mut_ptr()), 0]);
        report(format_args!(
            "{name} wrote all 144 bytes = {}",
            repeated_status == 0 && record == repeated
        ));

        let link_count = record.get(16..24).unwrap_or_default();
        let mode = record.get(24..28).unwrap_or_default();
        let pad = record.get(36..40).unwrap_or_default();
        let device = record.get(40..48).unwrap_or_default();
        let size = record.get(48..56).unwrap_or_default();
        let reserved = record.get(120..144).unwrap_or_default();
        report(format_args!(
            "{name} mode and padding = {}{}{}",
            Hex(mode),
            Hex(pad),
            Hex(reserved)
        ));
        if path == DIR {
            continue;
        }
        if path == NULL {
            report(format_args!(
                "{name} link count and device = {}{}",
                Hex(link_count),
                Hex(device)
            ));
        } else {
            report(format_args!(
                "{name} link count and size = {}{}",
                Hex(link_count),
                Hex(size)
            ));
        }
    }
}
