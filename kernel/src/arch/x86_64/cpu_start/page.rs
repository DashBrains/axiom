//! The position-independent startup page, copied and patched once before INIT.

use core::arch::global_asm;
use core::ptr;

use crate::memory::frame::FRAME_BYTES;

global_asm!(
    ".pushsection .rodata.cpu_start, \"a\"",
    ".code16",
    "cpu_start_begin:",
    "cli",
    "cld",
    "xor esi, esi",
    "mov si, cs",
    "shl esi, 4",
    // LGDT through CS with a 16-bit displacement in the startup segment.
    ".byte 0x2e, 0x0f, 0x01, 0x16",
    ".word .Lstartup_gdtr - cpu_start_begin",
    "mov eax, cr0",
    "or eax, 1",
    "mov cr0, eax",
    // The far jump reloads CS with a flat 32-bit protected-mode segment.
    ".byte 0x66, 0xea",
    "cpu_start_to_protected:",
    ".long 0",
    ".word 8",
    ".code32",
    "cpu_start_protected:",
    // A CPU that lacks a mode required by the start page cannot reach the
    // final IDT. Stop here instead of taking a fault while changing modes.
    "mov eax, 1",
    "cpuid",
    "and edx, (1 << 5) | (1 << 6)",
    "cmp edx, (1 << 5) | (1 << 6)",
    "jne .Lstartup_stop",
    "mov eax, 0x80000000",
    "cpuid",
    "cmp eax, 0x80000001",
    "jb .Lstartup_stop",
    "mov eax, 0x80000001",
    "cpuid",
    "and edx, (1 << 20) | (1 << 29)",
    "cmp edx, (1 << 20) | (1 << 29)",
    "jne .Lstartup_stop",
    "mov ax, 16",
    "mov ds, ax",
    "mov es, ax",
    "mov ss, ax",
    "mov eax, 1 << 5",
    "mov cr4, eax",
    // MOV EAX, [ESI + disp32], with a link-time offset within this page.
    ".byte 0x8b, 0x86",
    ".long .Lstartup_root - cpu_start_begin",
    "mov cr3, eax",
    "mov ecx, 0xc0000080",
    "rdmsr",
    "or eax, (1 << 8) | (1 << 11)",
    "wrmsr",
    "mov eax, cr0",
    "and eax, ~((1 << 30) | (1 << 29))",
    "or eax, (1 << 31) | (1 << 16)",
    "mov cr0, eax",
    ".byte 0xea",
    "cpu_start_to_long:",
    ".long 0",
    ".word 24",
    ".Lstartup_stop:",
    "hlt",
    "jmp .Lstartup_stop",
    ".code64",
    "cpu_start_long:",
    ".if {late}",
    "mov rax, [rip + .Lstartup_apic_register]",
    "mov eax, [rax]",
    "shr eax, 24",
    "cmp rax, [rip + .Lstartup_late_apic]",
    "jne 2f",
    "mov rax, [rip + .Lstartup_late_waiting]",
    "mov byte ptr [rax], 1",
    "mov rax, [rip + .Lstartup_late_continue]",
    "1:",
    "pause",
    "cmp byte ptr [rax], 0",
    "je 1b",
    "2:",
    ".endif",
    "mov rdi, [rip + .Lstartup_apic_register]",
    "mov rsi, [rip + .Lstartup_kernel_root]",
    "mov rdx, [rip + .Lstartup_apic_base]",
    "jmp qword ptr [rip + .Lstartup_entry]",
    ".balign 8",
    "cpu_start_gdt:",
    ".quad 0",
    // Code (32-bit), data, and code (64-bit). The accessed bits are set.
    ".quad 0x00cf9b000000ffff",
    ".quad 0x00cf93000000ffff",
    ".quad 0x00af9b000000ffff",
    ".Lstartup_gdtr:",
    ".word .Lstartup_gdtr - cpu_start_gdt - 1",
    "cpu_start_gdt_base:",
    ".long 0",
    "cpu_start_values:",
    ".Lstartup_root:",
    ".long 0",
    ".Lstartup_apic_register:",
    ".quad 0",
    ".Lstartup_kernel_root:",
    ".quad 0",
    ".Lstartup_apic_base:",
    ".quad 0",
    ".Lstartup_entry:",
    ".quad 0",
    ".if {late}",
    ".Lstartup_late_apic:",
    ".quad 0",
    ".Lstartup_late_waiting:",
    ".quad 0",
    ".Lstartup_late_continue:",
    ".quad 0",
    ".endif",
    "cpu_start_end:",
    ".popsection",
    late = const cfg!(feature = "test-cpu-start-late") as u8,
);

unsafe extern "C" {
    static cpu_start_begin: u8;
    static cpu_start_end: u8;
    static cpu_start_to_protected: u8;
    static cpu_start_protected: u8;
    static cpu_start_to_long: u8;
    static cpu_start_long: u8;
    static cpu_start_gdt_base: u8;
    static cpu_start_gdt: u8;
    static cpu_start_values: u8;
}

pub(super) struct Entry {
    pub address: u64,
    pub apic_register: u64,
    pub apic_base: u64,
    pub kernel_root: u64,
    #[cfg(feature = "test-cpu-start-late")]
    pub late_apic: u8,
}

impl Entry {
    pub(super) fn write(self, page: &mut [u8; FRAME_BYTES], (base, root): (u32, u32)) {
        let begin = ptr::addr_of!(cpu_start_begin);
        let offset = |label: *const u8| label.addr() - begin.addr();
        let length = offset(ptr::addr_of!(cpu_start_end));
        assert!(length <= page.len());
        // SAFETY: both labels delimit the bytes of one read-only assembly section.
        let bytes = unsafe { core::slice::from_raw_parts(begin, length) };
        page.fill(0);
        let mut put = |start: usize, bytes: &[u8]| {
            let Some(target) = page.get_mut(start..start + bytes.len()) else {
                panic!("startup code does not fit in a page");
            };
            target.copy_from_slice(bytes);
        };
        put(0, bytes);

        let physical = |label| {
            let offset = u32::try_from(offset(label))
                .unwrap_or_else(|_| panic!("startup label out of range"));
            (base + offset).to_le_bytes()
        };
        put(
            offset(ptr::addr_of!(cpu_start_to_protected)),
            &physical(ptr::addr_of!(cpu_start_protected)),
        );
        put(
            offset(ptr::addr_of!(cpu_start_to_long)),
            &physical(ptr::addr_of!(cpu_start_long)),
        );
        put(
            offset(ptr::addr_of!(cpu_start_gdt_base)),
            &physical(ptr::addr_of!(cpu_start_gdt)),
        );

        let mut at = offset(ptr::addr_of!(cpu_start_values));
        put(at, &root.to_le_bytes());
        at += size_of::<u32>();
        for value in [
            self.apic_register,
            self.kernel_root,
            self.apic_base,
            self.address,
        ] {
            put(at, &value.to_le_bytes());
            at += size_of::<u64>();
        }
        #[cfg(feature = "test-cpu-start-late")]
        for value in [
            u64::from(self.late_apic),
            ptr::addr_of!(super::testing::LATE_WAITING) as u64,
            ptr::addr_of!(super::testing::LATE_CONTINUE) as u64,
        ] {
            put(at, &value.to_le_bytes());
            at += size_of::<u64>();
        }
    }
}
