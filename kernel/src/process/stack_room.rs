//! High-water stack room checks for QEMU test kernels.

use core::hint::black_box;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::user;
use cpu_state::{CpuIndex, MAX_CPUS};

use super::usermode::{
    self, KERNEL_STACK_BYTES, USER_STACK_SLOTS, idle_stack_base, kernel_stack_base,
};
use crate::memory;

const PATTERN: u64 = 0x55AA_55AA_55AA_55AA;
const MIN_FREE_BYTES: usize = 512;
const BOOT_STACK_BYTES: u64 = 80 * 1024;
const USER_WORDS: usize = USER_STACK_SLOTS / u64::BITS as usize;

static ARMED_USER: [AtomicU64; USER_WORDS] = [const { AtomicU64::new(0) }; USER_WORDS];
static ARMED_IDLE: AtomicU64 = AtomicU64::new(0);
static BOOT_BASE: AtomicU64 = AtomicU64::new(0);
static BOOT_BYTES: AtomicUsize = AtomicUsize::new(0);
/// Tightest stack seen so far, packed as `(size << 32) | used`.
static DEEPEST: AtomicU64 = AtomicU64::new(0);
static REPORTED: AtomicBool = AtomicBool::new(false);

/// Finds the boot stack above its guard page and fills its untouched prefix.
#[inline(never)]
pub(crate) fn init_boot_stack() {
    let anchor = 0u64;
    let sp = black_box(&raw const anchor).addr() as u64;
    let page = sp & !(user::PAGE_SIZE - 1);
    let mut base = page;
    while let Some(below) = base.checked_sub(user::PAGE_SIZE) {
        if page - below >= BOOT_STACK_BYTES || memory::translate(below).is_none() {
            break;
        }
        base = below;
    }
    let mut top = page + user::PAGE_SIZE;
    while top - base < BOOT_STACK_BYTES && memory::translate(top).is_some() {
        top += user::PAGE_SIZE;
    }
    let size = usize::try_from(top - base).unwrap_or(0);
    let paint_end = sp.saturating_sub(256) & !7;
    if size != 0 && paint_end > base {
        // SAFETY: `base..paint_end` is mapped boot-stack memory below this
        // frame while interrupts are off on the boot CPU.
        unsafe { fill_range(base, paint_end) };
        BOOT_BASE.store(base, Ordering::Relaxed);
        BOOT_BYTES.store(size, Ordering::Relaxed);
    }
}

/// Fills user stack `slot` before the thread's initial switch frame is written.
pub(crate) fn arm_user_stack(slot: usize) {
    assert!(slot < USER_STACK_SLOTS, "user stack slot out of range");
    // SAFETY: `slot` belongs to an unstarted thread; nothing runs on it.
    unsafe { fill_range(kernel_stack_base(slot), usermode::kernel_stack_top(slot)) };
    if let Some(word) = ARMED_USER.get(slot >> 6) {
        word.fetch_or(1u64 << (slot & 63), Ordering::Release);
    }
}

/// Clears the armed bit when starting a thread fails before it can run.
pub(crate) fn disarm_user_stack(slot: usize) {
    assert!(slot < USER_STACK_SLOTS, "user stack slot out of range");
    if let Some(word) = ARMED_USER.get(slot >> 6) {
        word.fetch_and(!(1u64 << (slot & 63)), Ordering::AcqRel);
    }
}

/// Scans a reclaimed user stack if a thread actually ran on it, before the slot
/// returns to the stack cache or enters reclaim while still mapped.
pub(crate) fn scan_user_stack(slot: usize) {
    assert!(slot < USER_STACK_SLOTS, "user stack slot out of range");
    let mask = 1u64 << (slot & 63);
    if let Some(word) = ARMED_USER.get(slot >> 6)
        && word.fetch_and(!mask, Ordering::Acquire) & mask != 0
    {
        // SAFETY: the thread is stopped and unclaimed; `slot` is still mapped.
        unsafe { scan_and_record(kernel_stack_base(slot), KERNEL_STACK_BYTES) };
    }
}

/// Fills a secondary CPU's idle stack before bringing that CPU up.
pub(crate) fn fill_idle_stack(cpu: CpuIndex) {
    // SAFETY: the secondary CPU has not been started yet.
    unsafe { fill_range(idle_stack_base(cpu), usermode::idle_stack_top(cpu)) };
}

/// Records that a secondary CPU actually started on its idle stack.
pub(crate) fn mark_idle_stack_used(cpu: CpuIndex) {
    ARMED_IDLE.fetch_or(1u64 << cpu.get(), Ordering::Release);
}

/// Scans the boot stack and live stacks, then prints one summary line.
pub(crate) fn finish() {
    if let Some((used, size)) = collect_final() {
        crate::console::println!("Axiom: stack: deepest {used} of {size} bytes");
    }
}

/// Lock-free variant for direct reboot paths after other CPUs have stopped.
pub(crate) fn finish_direct() {
    if let Some((used, size)) = collect_final() {
        crate::console::force_write_fmt(format_args!(
            "Axiom: stack: deepest {used} of {size} bytes\n"
        ));
    }
}

fn collect_final() -> Option<(usize, usize)> {
    if REPORTED.swap(true, Ordering::AcqRel) {
        return None;
    }
    let boot_size = BOOT_BYTES.load(Ordering::Relaxed);
    if boot_size != 0 {
        // SAFETY: `BOOT_BASE..BOOT_BASE + boot_size` is the mapped boot stack.
        unsafe { scan_and_record(BOOT_BASE.load(Ordering::Relaxed), boot_size) };
    }
    for (word_index, word) in ARMED_USER.iter().enumerate() {
        let mut bits = word.load(Ordering::Acquire);
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let slot = (word_index << 6) | bit;
            // SAFETY: armed slots stay mapped until `scan_user_stack` clears the bit.
            unsafe { scan_and_record(kernel_stack_base(slot), KERNEL_STACK_BYTES) };
        }
    }
    let armed_idle = ARMED_IDLE.load(Ordering::Acquire);
    for cpu in CpuIndex::all().skip(1) {
        if cpu.get() < MAX_CPUS && armed_idle & (1u64 << cpu.get()) != 0 {
            // SAFETY: idle stack for `cpu` is mapped; atomic reads stop below live frames.
            unsafe { scan_and_record(idle_stack_base(cpu), KERNEL_STACK_BYTES) };
        }
    }
    let packed = DEEPEST.load(Ordering::Relaxed);
    (packed != 0).then(|| {
        (
            usize::try_from(packed & 0xffff_ffff).unwrap_or(0),
            usize::try_from(packed >> 32).unwrap_or(0),
        )
    })
}

/// # Safety
///
/// `base..end` must be 8-byte aligned, mapped writable stack memory not in use.
unsafe fn fill_range(base: u64, end: u64) {
    let mut addr = base;
    while addr < end {
        if let Ok(raw) = usize::try_from(addr) {
            // SAFETY: caller guarantees `addr` is aligned, mapped, and exclusive.
            unsafe { &*ptr::with_exposed_provenance::<AtomicU64>(raw) }
                .store(PATTERN, Ordering::Relaxed);
        }
        addr += 8;
    }
}

/// # Safety
///
/// `base..base + size` must be 8-byte aligned, permanently mapped stack memory.
unsafe fn scan_and_record(base: u64, size: usize) {
    let mut unused = 0;
    while unused < size {
        let Ok(raw) = usize::try_from(base + unused as u64) else {
            break;
        };
        // SAFETY: caller guarantees `base + unused` is aligned and mapped.
        if unsafe { &*ptr::with_exposed_provenance::<AtomicU64>(raw) }.load(Ordering::Relaxed)
            != PATTERN
        {
            break;
        }
        unused += 8;
    }
    let used = size - unused;
    assert!(
        unused >= MIN_FREE_BYTES,
        "stack room below {MIN_FREE_BYTES} bytes: used {used} of {size} bytes ({unused} unused)"
    );
    let (Ok(u), Ok(s)) = (u32::try_from(used), u32::try_from(size)) else {
        return;
    };
    let candidate = u64::from(u) | (u64::from(s) << 32);
    let _ = DEEPEST
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            if cur != 0 {
                let cur_used = usize::try_from(cur & 0xffff_ffff).unwrap_or(0);
                let cur_free = usize::try_from(cur >> 32)
                    .unwrap_or(0)
                    .saturating_sub(cur_used);
                if unused > cur_free || (unused == cur_free && used <= cur_used) {
                    return None;
                }
            }
            Some(candidate)
        })
        .ok();
}
