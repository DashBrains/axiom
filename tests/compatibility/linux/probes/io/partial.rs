// SPDX-License-Identifier: MPL-2.0

use crate::{
    CLOSE, DIR, FILE, GETDENTS64, Hex, MUNMAP, NULL, OUTSIDE_USER, PAGE, READ, RW, SENDFILE,
    UNMAPPED, WRITE, WRITEV, addr, call, fd, get_byte, map, put_byte, report, result, syscall,
};

pub(crate) fn run() {
    let pair = map(0, 2 * PAGE, RW);
    let edge = pair + PAGE - 4;
    result(
        "unmap partial buffer tail",
        call(MUNMAP, [pair + PAGE, PAGE, 0]),
    );
    read_prefix(edge);
    read_to_eof();
    read_multiple_chunks();
    validate_vectors(edge);
    write_vectors(edge);
    directory_records();
    partial_directory_records(pair + PAGE);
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

fn read_to_eof() {
    let file = fd(FILE, 0);
    let null = fd(NULL, 0);
    let mut buffer = [0; 32];
    let bytes = addr(buffer.as_mut_ptr());
    result(
        "read fixture through end",
        call(READ, [file, bytes, buffer.len() as u64]),
    );
    result("read past fixture end", call(READ, [file, bytes, 1]));
    result(
        "read at EOF checks buffer range",
        call(READ, [file, OUTSIDE_USER, 1]),
    );
    result("read null device EOF", call(READ, [null, bytes, 1]));
    result(
        "read null device checks buffer range",
        call(READ, [null, OUTSIDE_USER, 1]),
    );
    result("close file read through EOF", call(CLOSE, [file, 0, 0]));
    result("close null read through EOF", call(CLOSE, [null, 0, 0]));
}

fn read_multiple_chunks() {
    const PROBE: &[u8] = b"/bin/io-probe\0";
    const CHUNK: usize = 8192;
    let bulk = fd(PROBE, 0);
    let split = fd(PROBE, 0);
    let mut full = [0; CHUNK + 1];
    let mut parts = [0; CHUNK + 1];
    let mut next = [0xaa; 2];
    result(
        "read executable across the copy limit",
        call(READ, [bulk, addr(full.as_mut_ptr()), full.len() as u64]),
    );
    result(
        "read executable first chunk",
        call(READ, [split, addr(parts.as_mut_ptr()), CHUNK as u64]),
    );
    result(
        "read executable next byte",
        call(READ, [split, addr(parts.as_mut_ptr()) + CHUNK as u64, 1]),
    );
    result(
        "bulk and split reads produce identical bytes",
        full == parts && full.starts_with(b"\x7fELF"),
    );
    result(
        "read after bulk transfer",
        call(READ, [bulk, addr(next.as_mut_ptr()), 1]),
    );
    result(
        "read after split transfer",
        call(READ, [split, addr(next.as_mut_ptr()) + 1, 1]),
    );
    result(
        "bulk and split reads advance the same offset",
        next.first() == next.last(),
    );
    result("close bulk input", call(CLOSE, [bulk, 0, 0]));
    result("close split input", call(CLOSE, [split, 0, 0]));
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

fn validate_vectors(edge: u64) {
    let payload = b"vector prefix escaped\n";
    let valid = Vector {
        base: addr(payload.as_ptr()),
        len: payload.len() as u64,
    };
    result(
        "writev later high base rejects the full call",
        vectors(
            1,
            &[
                valid,
                Vector {
                    base: OUTSIDE_USER,
                    len: 1,
                },
            ],
        ),
    );
    result(
        "writev later negative length rejects the full call",
        vectors(
            1,
            &[
                valid,
                Vector {
                    base: edge,
                    len: u64::MAX,
                },
            ],
        ),
    );
    result(
        "writev zero length still checks its raw base",
        vectors(
            1,
            &[Vector {
                base: OUTSIDE_USER,
                len: 0,
            }],
        ),
    );
    result(
        "writev empty vector skips an unmapped page",
        vectors(
            1,
            &[Vector {
                base: edge + 4,
                len: 0,
            }],
        ),
    );

    let null = fd(NULL, 1);
    result(
        "writev aggregate exceeds SSIZE_MAX",
        vectors(
            null,
            &[
                Vector {
                    base: UNMAPPED,
                    len: i64::MAX.cast_unsigned(),
                },
                Vector {
                    base: UNMAPPED,
                    len: 1,
                },
            ],
        ),
    );
    result(
        "writev null device caps the transfer",
        vectors(
            null,
            &[Vector {
                base: UNMAPPED,
                len: 0x4000_0000,
            }; 2],
        ),
    );
    result("close vector null output", call(CLOSE, [null, 0, 0]));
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
    report(format_args!("write across a hole payload follows"));
    result("write across an unmapped page", call(WRITE, [1, edge, 8]));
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

    result("getdents single-record lengths", lengths == [24; 3]);
    report_records("single dirent", records);
    result("getdents EOF", call(GETDENTS64, [dir, buf, 24]));
    result(
        "getdents signed huge length at EOF",
        call(GETDENTS64, [dir, buf, u64::from(u32::MAX)]),
    );
    result("close dirent source", call(CLOSE, [dir, 0, 0]));
}

fn partial_directory_records(page_end: u64) {
    let dir = fd(DIR, 0x10000);
    let edge = page_end - 24;
    for offset in 0..24 {
        put_byte(edge + offset, 0);
    }
    result(
        "getdents returns the record before an unmapped page",
        call(GETDENTS64, [dir, edge, 48]),
    );
    let mut committed = [0; 24];
    for (offset, byte) in committed.iter_mut().enumerate() {
        *byte = get_byte(edge + offset as u64);
    }
    let mut remaining = [[0; 24]; 2];
    result(
        "getdents resumes after the committed record",
        call(GETDENTS64, [dir, addr(remaining.as_mut_ptr()), 48]),
    );
    let [second, third] = remaining;
    report_records("resumed dirent", [committed, second, third]);
    result(
        "getdents EOF after fault and resume",
        call(GETDENTS64, [dir, addr(remaining.as_mut_ptr()), 24]),
    );
    result("close resumed dirent source", call(CLOSE, [dir, 0, 0]));
}

fn report_records(label: &str, mut records: [[u8; 24]; 3]) {
    // Compare the records as a set. Directory hash seeds can change their order.
    records.sort_unstable_by(|a, b| a.get(16..).cmp(&b.get(16..)));
    for record in &records {
        let identity = record.get(..8).unwrap_or_default();
        let kind_and_name = record.get(16..).unwrap_or_default();
        report(format_args!(
            "{label} size, type and name = {}",
            Hex(kind_and_name)
        ));
        report(format_args!(
            "{label} has an inode = {}",
            identity.iter().any(|byte| *byte != 0)
        ));
    }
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
    let null = fd(NULL, 0);
    let dir = fd(DIR, 0x10000);
    result(
        "sendfile null source falls back",
        syscall(SENDFILE, [1, null, 0, 1, 0, 0]),
    );
    result(
        "sendfile directory source falls back",
        syscall(SENDFILE, [1, dir, 0, 1, 0, 0]),
    );
    result("close sendfile null source", call(CLOSE, [null, 0, 0]));
    result("close sendfile directory source", call(CLOSE, [dir, 0, 0]));
}
