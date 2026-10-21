//! Deliberate faults and fatal paths for QEMU test images; each is
//! compiled only for the `test-*` feature that uses it.

/// Executes `int3`; the breakpoint handler reports it and returns here.
#[cfg(feature = "test-breakpoint")]
pub(crate) fn breakpoint() {
    x86_64::instructions::interrupts::int3();
}

/// Reads from an unmapped virtual address. Never returns: the page-fault
/// handler is fatal.
#[cfg(feature = "test-page-fault")]
pub(crate) fn page_fault(addr: u64) -> ! {
    // SAFETY: the load targets an unmapped page, so it faults before any
    // memory is read; the page-fault handler never returns, so execution does
    // not continue past this point with an undefined destination register.
    unsafe {
        core::arch::asm!(
            "mov {tmp}, qword ptr [{addr}]",
            addr = in(reg) addr,
            tmp = out(reg) _,
            options(nostack, readonly)
        );
    }
    unreachable!("read of unmapped address {addr:#x} did not fault");
}

/// Recurses until the kernel stack runs into its guard page. The CPU cannot
/// push the page-fault frame on the exhausted stack, so this raises a double
/// fault, which runs on its IST stack.
#[cfg(feature = "test-double-fault")]
pub(crate) fn overflow_stack() -> ! {
    #[expect(unconditional_recursion, reason = "the test is the stack overflow")]
    fn recurse(depth: u64) -> u64 {
        let frame = core::hint::black_box([depth; 32]);
        recurse(depth + 1) + frame[0]
    }
    recurse(0);
    unreachable!("stack overflow did not fault");
}

/// Asks the scheduler's switch for a root that is not frame-aligned. Never
/// returns: `switch_root` panics on it (P7).
#[cfg(feature = "test-bad-root")]
pub(crate) fn activate_bad_root() -> ! {
    // SAFETY: the root is not frame-aligned, so `switch_root` refuses it
    // before writing CR3.
    unsafe { super::switch_address_space(0x1001) };
    unreachable!("switch_root returned from a root that is not a frame");
}
