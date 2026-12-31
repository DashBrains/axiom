// SPDX-License-Identifier: MPL-2.0

#![no_std]
#![no_main]
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#![expect(
    unsafe_code,
    reason = "the probe observes Linux process entry and makes raw syscalls"
)]

use core::arch::{asm, naked_asm};
use core::ops::Range;
use core::panic::PanicInfo;

const PATH: &[u8] = b"/bin/startup\0";
const STACK_PAYLOAD_LIMIT: usize = 128 * 1024;
const ARCH_SET_FS: usize = 0x1002;
const ARCH_GET_FS: usize = 0x1003;
const RAW_EXIT: usize = 0x0012_34a5;

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!(
        "mov rdi, rsp",
        "lea rsi, [rip + __ehdr_start]",
        "lea rdx, [rip + _start]",
        // Keep the entry pointer itself unadjusted, even if alignment is wrong.
        "and rsp, -16",
        "call {main}",
        main = sym main,
    );
}

extern "C" fn main(stack: usize, header: usize, entry: usize) -> ! {
    let stack = EntryStack(stack);
    report(b"stack rsp aligned to 16", stack.0.is_multiple_of(16));
    report(b"stack argc=3", stack.word(0) == 3);

    let aux = AuxVector::read(&stack);
    let strings = aux.end()..stack.0 + STACK_PAYLOAD_LIMIT;
    report(b"stack argv=/bin/startup,first,second and NULL", {
        stack_matches(&strings, stack.word(1), PATH)
            && stack_matches(&strings, stack.word(2), b"first\0")
            && stack_matches(&strings, stack.word(3), b"second\0")
            && stack.word(4) == 0
    });
    report(b"stack envp=LC_ALL=C,TZ=UTC,PATH=/bin and NULL", {
        stack_matches(&strings, stack.word(5), b"LC_ALL=C\0")
            && stack_matches(&strings, stack.word(6), b"TZ=UTC\0")
            && stack_matches(&strings, stack.word(7), b"PATH=/bin\0")
            && stack.word(8) == 0
    });
    report(b"auxv AT_PHDR, AT_PHENT and AT_PHNUM describe the image", {
        // SAFETY: the naked entry passes the mapped ELF header's address. The
        // offsets below are aligned fields within that x86-64 ELF header.
        let offset = unsafe { ((header + 32) as *const usize).read() };
        // SAFETY: the two bytes at ELF header offset 54 encode e_phentsize.
        let size = unsafe { ((header + 54) as *const u16).read() };
        // SAFETY: the two bytes at ELF header offset 56 encode e_phnum.
        let count = unsafe { ((header + 56) as *const u16).read() };
        aux.has(3, header + offset)
            && offset != 0
            && aux.has(4, usize::from(size))
            && size == 56
            && aux.has(5, usize::from(count))
            && count != 0
    });
    report(
        b"auxv AT_ENTRY agrees with the page-aligned nonzero PIE bias",
        {
            // SAFETY: the naked entry passes the mapped ELF header's address.
            let elf_entry = unsafe { ((header + 24) as *const usize).read() };
            aux.has(9, entry)
                && entry - elf_entry == header
                && header != 0
                && header.is_multiple_of(4096)
        },
    );
    report(
        b"auxv AT_PAGESZ=4096 and AT_BASE, AT_FLAGS and AT_SECURE=0",
        { aux.has(6, 4096) && aux.has(7, 0) && aux.has(8, 0) && aux.has(23, 0) },
    );
    report(b"auxv AT_UID, AT_EUID, AT_GID and AT_EGID=0", {
        [11, 12, 13, 14].into_iter().all(|tag| aux.has(tag, 0))
    });
    report(b"auxv AT_EXECFN names /bin/startup on the stack", {
        aux.get(31)
            .is_some_and(|address| stack_matches(&strings, address, PATH))
    });
    report(
        b"auxv AT_RANDOM gives 16 bytes on the stack, with a nonzero byte",
        {
            aux.get(25).is_some_and(|address| {
                stack_contains(&strings, address, 16)
                    && (0..16).any(|offset| {
                        // SAFETY: the check above confines the bytes to the entry stack payload.
                        unsafe { ((address + offset) as *const u8).read() != 0 }
                    })
            })
        },
    );
    report(b"auxv ends with AT_NULL=0", aux.has(0, 0));

    let mut base = usize::MAX;
    report(
        b"TLS ARCH_GET_FS returns initial base 0",
        arch_prctl(ARCH_GET_FS, &mut base as *mut usize as usize) == 0 && base == 0,
    );
    let marker = 0x1357_bdf1_usize;
    let address = &raw const marker as usize;
    report(
        b"TLS ARCH_SET_FS returns 0",
        arch_prctl(ARCH_SET_FS, address) == 0,
    );
    report(
        b"TLS ARCH_GET_FS returns the installed base",
        arch_prctl(ARCH_GET_FS, &mut base as *mut usize as usize) == 0 && base == address,
    );
    let loaded: usize;
    // SAFETY: both kernels accepted a base pointing to the live local marker.
    unsafe { asm!("mov {}, fs:[0]", out(reg) loaded, options(nostack, readonly, preserves_flags)) };
    report(b"TLS fs:0 reads the marker", loaded == marker);
    report(
        b"TLS ARCH_SET_FS clears the base",
        arch_prctl(ARCH_SET_FS, 0) == 0,
    );
    write(b"raw exit=0x1234a5\n");
    exit(RAW_EXIT)
}

struct EntryStack(usize);

impl EntryStack {
    fn word(&self, index: usize) -> usize {
        // SAFETY: callers read bounded words from the initial Linux stack.
        unsafe { (self.0 as *const usize).add(index).read_unaligned() }
    }
}

fn stack_contains(bounds: &Range<usize>, address: usize, len: usize) -> bool {
    address >= bounds.start
        && address
            .checked_add(len)
            .is_some_and(|end| end <= bounds.end)
}

fn stack_matches(bounds: &Range<usize>, address: usize, expected: &[u8]) -> bool {
    stack_contains(bounds, address, expected.len())
        && expected.iter().enumerate().all(|(offset, expected)| {
            // SAFETY: the bounds check confines these bytes to the entry stack payload.
            unsafe { ((address + offset) as *const u8).read() == *expected }
        })
}

struct AuxVector<'a> {
    stack: &'a EntryStack,
    null_tag: usize,
}

impl<'a> AuxVector<'a> {
    fn read(stack: &'a EntryStack) -> Self {
        // argc, three argv pointers, NULL, three envp pointers and NULL precede the pairs.
        for index in (9..=135).step_by(2) {
            if stack.word(index) == 0 {
                return Self {
                    stack,
                    null_tag: index,
                };
            }
        }
        exit(111)
    }

    fn end(&self) -> usize {
        self.stack.0 + (self.null_tag + 2) * size_of::<usize>()
    }

    fn get(&self, tag: usize) -> Option<usize> {
        let mut found = None;
        for index in (9..=self.null_tag).step_by(2) {
            if self.stack.word(index) == tag && found.replace(self.stack.word(index + 1)).is_some()
            {
                exit(111);
            }
        }
        found
    }

    fn has(&self, tag: usize, value: usize) -> bool {
        self.get(tag) == Some(value)
    }
}

fn report(property: &[u8], holds: bool) {
    write(property);
    if !holds {
        write(b": fail\n");
        exit(111);
    }
    write(b": ok\n");
}

fn write(bytes: &[u8]) {
    if syscall(1, [1, bytes.as_ptr() as usize, bytes.len()]) != bytes.len() {
        exit(111);
    }
}

fn arch_prctl(request: usize, address: usize) -> usize {
    syscall(158, [request, address, 0])
}

fn syscall(number: usize, [first, second, third]: [usize; 3]) -> usize {
    let result;
    // SAFETY: the Linux syscall validates its inputs, and all buffers passed by
    // the probe are live for the duration of the call.
    unsafe {
        asm!("syscall", inlateout("rax") number => result, in("rdi") first, in("rsi") second,
            in("rdx") third, lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    exit(111)
}

fn exit(status: usize) -> ! {
    // SAFETY: x86-64 Linux syscall 60 ends this single-threaded process.
    unsafe {
        asm!("syscall", in("rax") 60_usize, in("rdi") status, options(noreturn, nostack));
    }
}
