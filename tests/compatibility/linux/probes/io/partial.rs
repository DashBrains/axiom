// SPDX-License-Identifier: MPL-2.0

use crate::{
    CLOSE, DIR, FILE, GETDENTS64, Hex, MUNMAP, PAGE, READ, RW, SENDFILE, WRITEV, addr, call, fd,
    get_byte, map, put_byte, report, result, syscall,
};

pub(crate) fn run() {
    let pair = map(0, 2 * PAGE, RW);
    let edge = pair + PAGE - 4;
    result(
        "unmap partial buffer tail",
        call(MUNMAP, [pair + PAGE, PAGE, 0]),
    );
    read_prefix(edge);
    write_vectors(edge);
    directory_records();
    sendfile_outputs();
}

fn read_prefix(edge: u64) {
    let input = fd(FILE, 0);
    result("read across unmapped page", call(READ, [input, edge, 8]));
    let prefix = [
        get_byte(edge),
        get_byte(edge + 1),
        get_byte(edge + 2),
        get_byte(edge + 3),
    ];
    result("read committed prefix", Hex(&prefix));
    let mut next = [0; 4];
    result(
        "read after short read",
        call(READ, [input, addr(next.as_mut_ptr()), 4]),
    );
    result("read resumed bytes", Hex(&next));
    result("close short-read input", call(CLOSE, [input, 0, 0]));
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Vector {
    base: u64,
    len: u64,
}

fn vectors(fd: u64, slices: &[Vector]) -> i64 {
    call(WRITEV, [fd, addr(slices.as_ptr()), slices.len() as u64])
}

fn write_vectors(edge: u64) {
    let empty = Vector { base: 0, len: 0 };
    result(
        "writev zero vectors and null table",
        call(WRITEV, [1, 0, 0]),
    );
    result("writev negative count", call(WRITEV, [1, 0, u64::MAX]));
    result("writev null table", call(WRITEV, [1, 0, 1]));
    result("writev table spans a hole", call(WRITEV, [1, edge, 1]));
    result("writev 1025 vectors", call(WRITEV, [1, 0, 1025]));
    result("writev 1024 empty vectors", vectors(1, &[empty; 1024]));
    result(
        "writev negative length",
        vectors(
            1,
            &[Vector {
                base: edge,
                len: u64::MAX,
            }],
        ),
    );

    for (offset, byte) in b"vec\n".iter().enumerate() {
        put_byte(edge + offset as u64, *byte);
    }
    report(format_args!(
        "writev two vectors across a hole payload follows"
    ));
    result(
        "writev two vectors across a hole",
        vectors(
            1,
            &[
                empty,
                Vector { base: edge, len: 4 },
                Vector {
                    base: edge + 4,
                    len: 4,
                },
            ],
        ),
    );
    report(format_args!(
        "writev one vector across a hole payload follows"
    ));
    result(
        "writev one vector across a hole",
        vectors(1, &[Vector { base: edge, len: 8 }]),
    );
}

fn directory_records() {
    let dir = fd(DIR, 0x10000);
    let mut records = [[0_u8; 24]; 3];
    let buf = addr(records.as_mut_ptr());
    result(
        "getdents buffer one byte short",
        call(GETDENTS64, [dir, buf, 23]),
    );
    let mut lengths = [0; 3];
    for (record, length) in records.iter_mut().zip(&mut lengths) {
        // Each buffer is zeroed before reading; Linux can leave tail padding untouched.
        *length = call(GETDENTS64, [dir, addr(record.as_mut_ptr()), 24]);
    }

    // Linux promises no order. ext4 sorts by a hash that differs between file systems.
    records.sort_unstable_by(|a, b| a.get(16..).cmp(&b.get(16..)));
    for ((name, length), record) in ["dot", "dotdot", "data"].iter().zip(lengths).zip(&records) {
        result(name, length);
        result(
            "dirent reclen, type and name",
            Hex(record.get(16..).unwrap_or_default()),
        );
    }

    result("getdents EOF", call(GETDENTS64, [dir, buf, 24]));
    result("close dirent source", call(CLOSE, [dir, 0, 0]));
}

fn sendfile_outputs() {
    let input = fd(b"/payload\0", 0);
    report(format_args!("sendfile stdout payload follows"));
    result(
        "sendfile stdout",
        syscall(SENDFILE, [1, input, 0, 14, 0, 0]),
    );
    report(format_args!("sendfile stderr payload follows"));
    result(
        "sendfile stderr",
        syscall(SENDFILE, [2, input, 0, 14, 0, 0]),
    );
    result("sendfile EOF", syscall(SENDFILE, [2, input, 0, 1, 0, 0]));
    result("close sendfile source", call(CLOSE, [input, 0, 0]));
}
