// SPDX-License-Identifier: MPL-2.0

#![no_std]
#![no_main]
#![deny(
    unsafe_code,
    unsafe_op_in_unsafe_fn,
    clippy::indexing_slicing,
    clippy::string_slice
)]
#![expect(
    unsafe_code,
    reason = "observes raw Linux syscall, memory and fault behavior"
)]

use core::arch::{asm, naked_asm};
use core::fmt::{self, Write};
use core::panic::PanicInfo;

mod io {
    pub(super) mod files;
    pub(super) mod memory;
    pub(super) mod partial;
}

const PAGE: u64 = 4096;
const UNMAPPED: u64 = 0x1800_0000;
const OUTSIDE_USER: u64 = 0x8000_0000_0000_0000;

const READ: u64 = 0;
const WRITE: u64 = 1;
const OPEN: u64 = 2;
const CLOSE: u64 = 3;
const STAT: u64 = 4;
const LSTAT: u64 = 6;
const MMAP: u64 = 9;
const MPROTECT: u64 = 10;
const MUNMAP: u64 = 11;
const BRK: u64 = 12;
const IOCTL: u64 = 16;
const WRITEV: u64 = 20;
const SENDFILE: u64 = 40;
const FCNTL: u64 = 72;
const GETUID: u64 = 102;
const ARCH_PRCTL: u64 = 158;
const GETDENTS64: u64 = 217;
const SET_TID_ADDRESS: u64 = 218;

const RW: u64 = 3;
const PRIVATE_ANON: u64 = 0x22;
const FILE: &[u8] = b"/fixture/data\0";
const DIR: &[u8] = b"/fixture\0";
const NULL: &[u8] = b"/dev/null\0";

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!("mov rdi, [rsp + 16]", "call {main}", main = sym main);
}

extern "C" fn main(group: *const u8) -> ! {
    // SAFETY: the recipe supplies argv[1] as a nonempty NUL-terminated string.
    let group = unsafe { group.read() };
    match group {
        b'f' => io::files::run(),
        b'p' => io::partial::run(),
        b'm' => io::memory::run(),
        b't' => {
            result("terminal unmap", call(MUNMAP, [UNMAPPED, PAGE, 0]));
            // SAFETY: the last probe intentionally makes one store to an
            // unmapped address. The kernel is expected to terminate it.
            unsafe {
                asm!("mov byte ptr [{address}], 1", address = in(reg) UNMAPPED, options(nostack))
            };
            exit(111);
        }
        _ => exit(111),
    }
    exit(37)
}

fn call(number: u64, [first, second, third]: [u64; 3]) -> i64 {
    syscall(number, [first, second, third, 0, 0, 0])
}

fn syscall(number: u64, [first, second, third, fourth, fifth, sixth]: [u64; 6]) -> i64 {
    let result: u64;
    // SAFETY: the Linux syscall validates all raw arguments. Any live local
    // buffer passed by a caller stays allocated for the duration of the call.
    unsafe {
        asm!("syscall", inlateout("rax") number => result, in("rdi") first, in("rsi") second,
            in("rdx") third, in("r10") fourth, in("r8") fifth, in("r9") sixth,
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result.cast_signed()
}

fn addr<T>(data: *const T) -> u64 {
    data as u64
}

fn open(path: &[u8], flags: u64) -> i64 {
    call(OPEN, [addr(path.as_ptr()), flags, 0])
}

fn fd(path: &[u8], flags: u64) -> u64 {
    let raw = open(path, flags);
    u64::try_from(raw).unwrap_or_else(|_| {
        result("fixture open", raw);
        exit(111);
    })
}

fn map(hint: u64, len: u64, prot: u64) -> u64 {
    let raw = syscall(MMAP, [hint, len, prot, PRIVATE_ANON, u64::MAX, 0]);
    u64::try_from(raw).unwrap_or_else(|_| {
        result("fixture mmap", raw);
        exit(111);
    })
}

fn result(name: &str, value: impl fmt::Display) {
    report(format_args!("{name} = {value}"));
}

fn report(args: fmt::Arguments<'_>) {
    let mut line = Line {
        text: [0; 256],
        end: 0,
    };
    if writeln!(line, "{args}").is_err() {
        exit(111);
    }
    let Some(bytes) = line.text.get(..line.end) else {
        exit(111)
    };
    if call(WRITE, [1, addr(bytes.as_ptr()), bytes.len() as u64]) != bytes.len() as i64 {
        exit(111);
    }
}

struct Line {
    text: [u8; 256],
    end: usize,
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.end + text.len();
        let dst = self.text.get_mut(self.end..end).ok_or(fmt::Error)?;
        dst.copy_from_slice(text.as_bytes());
        self.end = end;
        Ok(())
    }
}

struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(out, "{byte:02x}")?;
        }
        Ok(())
    }
}

fn get_byte(address: u64) -> u8 {
    // SAFETY: callers use addresses of live readable pages that the probe owns.
    unsafe { (address as *const u8).read_volatile() }
}

fn put_byte(address: u64, byte: u8) {
    // SAFETY: callers use addresses of live writable pages that the probe owns.
    unsafe { (address as *mut u8).write_volatile(byte) };
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    exit(111)
}

fn exit(status: u64) -> ! {
    // SAFETY: x86-64 Linux syscall 231 terminates this probe.
    unsafe { asm!("syscall", in("rax") 231_u64, in("rdi") status, options(noreturn, nostack)) }
}
