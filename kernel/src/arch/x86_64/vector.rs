//! The x87, SSE, and SSE2 state of user threads, and their thread pointer (I7).
//!
//! Programs may use these registers. The kernel is built without them, so
//! they hold the state of the last user thread until the next one is switched
//! in. The save and the load below are the only code in the kernel that names
//! them. `tools/check-vector-use.sh` checks this in the finished kernel.

mod features;

use core::arch::naked_asm;
use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use abi::AxiomError;
use abi::arch::x86_64::{MxcsrMask, is_thread_pointer};
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{DS, ES, FS, GS, Segment};
use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags, Efer, EferFlags};
use x86_64::registers::model_specific::{FsBase, GsBase};
use x86_64::structures::gdt::SegmentSelector;

/// What `FXSAVE64` writes, in words of 8 bytes.
const AREA_WORDS: usize = 512 / 8;
/// The word that starts with the x87 control word.
const CONTROL_WORD: usize = 0;
/// The word with `MXCSR` in its low half and the mask of `MXCSR` in its high
/// half.
const MXCSR_WORD: usize = 3;
/// All x87 errors masked, extended precision, round to nearest.
const INITIAL_CONTROL: u64 = 0x037f;
/// All SSE errors masked, round to nearest.
const INITIAL_MXCSR: u64 = 0x1f80;

/// The mask of `MXCSR` as this CPU saves it, read once at boot.
static SAVED_MXCSR_MASK: AtomicU32 = AtomicU32::new(0);

/// Lets programs use x87, SSE, and SSE2, and keeps AVX off. Stops the boot on
/// a CPU without them. Runs once, before any user code.
pub(super) fn init() {
    if let Some(feature) = features::missing(__cpuid(1).edx) {
        panic!("this CPU does not support {feature}, which Axiom requires");
    }

    set_control_registers();
    save_whole_registers();
    record_mxcsr_mask();
}

fn set_control_registers() {
    // SAFETY: the kernel is soft-float, so these bits change only what x87
    // and SSE instructions do in ring 3, and in the save and load below.
    unsafe {
        Cr0::update(|flags| {
            flags.remove(Cr0Flags::EMULATE_COPROCESSOR | Cr0Flags::TASK_SWITCHED);
            flags.insert(Cr0Flags::MONITOR_COPROCESSOR | Cr0Flags::NUMERIC_ERROR);
        });
    }

    // SAFETY: `init` found FXSR and SSE, so the CPU has the two bits that are
    // set. The kernel uses neither XSAVE nor the instructions for the bases
    // of `fs` and `gs`, so it does not need the two that are cleared.
    unsafe {
        Cr4::update(|flags| {
            flags.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE);
            flags.remove(Cr4Flags::OSXSAVE | Cr4Flags::FSGSBASE);
        });
    }
}

/// Clears `EFER.FFXSR` if it is set. With it, an AMD CPU leaves the XMM
/// registers out of the save and the load in ring 0. Intel reserves the bit,
/// so nothing is written if it reads as 0.
fn save_whole_registers() {
    if !Efer::read().contains(EferFlags::FAST_FXSAVE_FXRSTOR) {
        return;
    }

    // SAFETY: the bit changes only which registers `FXSAVE64` and `FXRSTOR64`
    // cover in ring 0. Every other bit keeps its value.
    unsafe { Efer::update(|flags| flags.remove(EferFlags::FAST_FXSAVE_FXRSTOR)) };
}

fn record_mxcsr_mask() {
    let area = SaveArea::new();
    // SAFETY: boot runs with interrupts masked, and the area is its own.
    unsafe { area.save() };

    let [_, _, _, _, mask @ ..] = area.word(MXCSR_WORD).to_le_bytes();
    SAVED_MXCSR_MASK.store(u32::from_le_bytes(mask), Ordering::Relaxed);
}

/// The bits of `MXCSR` that a stored state may have on this CPU.
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(dead_code, reason = "no call takes a stored state yet")
)]
pub(super) fn mxcsr_mask() -> MxcsrMask {
    MxcsrMask::from_saved(SAVED_MXCSR_MASK.load(Ordering::Relaxed))
}

/// The registers of a user thread that is not running, and its thread pointer,
/// which is the base of `fs`.
#[repr(C, align(16))]
pub(crate) struct SaveArea {
    /// As the CPU writes them. The content is always one that the CPU can load:
    /// zeros, the initial state, or what a save wrote.
    registers: [AtomicU64; AREA_WORDS],
    /// A program changes it only by a call, so it is right here at any time,
    /// also while the thread runs. A save leaves it alone.
    thread_pointer: AtomicU64,
    gs_base: AtomicU64,
}

impl SaveArea {
    /// An unused area. [`reset`](Self::reset) prepares it for a thread.
    pub(crate) const fn new() -> Self {
        Self {
            registers: [const { AtomicU64::new(0) }; AREA_WORDS],
            thread_pointer: AtomicU64::new(0),
            gs_base: AtomicU64::new(0),
        }
    }

    /// Writes the state in which a new thread starts, over all that an earlier
    /// thread left. The thread pointer has been checked.
    pub(crate) fn reset(&self, thread_pointer: u64) {
        self.thread_pointer.store(thread_pointer, Ordering::Relaxed);
        self.gs_base.store(0, Ordering::Relaxed);
        for (index, word) in self.registers.iter().enumerate() {
            let value = match index {
                CONTROL_WORD => INITIAL_CONTROL,
                MXCSR_WORD => INITIAL_MXCSR,
                _ => 0,
            };
            word.store(value, Ordering::Relaxed);
        }
    }

    /// Stores the registers of the user thread that ran last. Does not wait
    /// for a pending x87 error, which stays with its thread.
    ///
    /// # Safety
    ///
    /// Interrupts must be masked, and nothing else may use the area.
    pub(crate) unsafe fn save(&self) {
        // SAFETY: the registers are 512 writable bytes, aligned to 16, that no
        // one else uses.
        unsafe { save_registers(self.registers.as_ptr().cast_mut()) };
    }

    /// Loads the registers and the thread pointer of the user thread that runs
    /// next, and clears its segment selectors.
    ///
    /// # Safety
    ///
    /// Interrupts must be masked until the thread runs, and nothing else may
    /// write the area. The registers of the thread that ran last must be saved
    /// or no longer needed.
    pub(crate) unsafe fn load(&self) {
        // SAFETY: the registers are 512 readable bytes, aligned to 16, with a
        // state that the CPU accepts (see the type). The kernel uses no register
        // that this changes.
        unsafe { load_registers(self.registers.as_ptr()) };
        load_segments(self.bases());
    }

    pub(crate) fn bases(&self) -> (u64, u64) {
        (
            self.thread_pointer.load(Ordering::Relaxed),
            self.gs_base.load(Ordering::Relaxed),
        )
    }

    /// Restores the bases after a fault was answered, even without a switch.
    ///
    /// # Safety
    ///
    /// Interrupts must be masked, this must be the current thread's area,
    /// and both bases must be canonical user addresses or zero.
    pub(crate) unsafe fn restore_bases(&self, (fs_base, gs_base): (u64, u64)) {
        self.thread_pointer.store(fs_base, Ordering::Relaxed);
        self.gs_base.store(gs_base, Ordering::Relaxed);
        load_segments((fs_base, gs_base));
    }

    /// Sets the thread pointer of the running thread, here and in the CPU.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a value that is not 0 and not below the end of the
    /// addresses of a program.
    ///
    /// # Safety
    ///
    /// Interrupts must be masked, and the area must be that of the running
    /// thread.
    pub(crate) unsafe fn set_thread_pointer(&self, value: u64) -> Result<(), AxiomError> {
        if !is_thread_pointer(value) {
            return Err(AxiomError::InvalidArgument);
        }

        self.thread_pointer.store(value, Ordering::Relaxed);
        FsBase::write(VirtAddr::new_truncate(value));
        Ok(())
    }

    /// What the last save or reset wrote.
    #[cfg(feature = "test-fpu-preempt")]
    pub(super) fn bytes(&self) -> [u8; AREA_WORDS * 8] {
        let mut bytes = [0; AREA_WORDS * 8];
        let (words, _) = bytes.as_chunks_mut::<8>();
        for (to, word) in words.iter_mut().zip(&self.registers) {
            *to = word.load(Ordering::Relaxed).to_le_bytes();
        }
        bytes
    }

    fn word(&self, index: usize) -> u64 {
        self.registers
            .get(index)
            .map_or(0, |word| word.load(Ordering::Relaxed))
    }
}

/// Gives the next thread its own thread pointer, and none of the selectors and
/// bases of the last one. The bases are written after the selectors, because
/// loading a selector can clear the base, and AMD can keep the old base when 0
/// is loaded.
fn load_segments((fs_base, gs_base): (u64, u64)) {
    // SAFETY: 64-bit code does not use the segment in `ds`.
    unsafe { DS::set_reg(SegmentSelector::NULL) };

    // SAFETY: as for `ds`.
    unsafe { ES::set_reg(SegmentSelector::NULL) };

    // SAFETY: the kernel has no address relative to `fs`.
    unsafe { FS::set_reg(SegmentSelector::NULL) };

    // SAFETY: the kernel has no address relative to `gs`.
    unsafe { GS::set_reg(SegmentSelector::NULL) };

    // Below the end of the addresses of a program, so nothing is cut off.
    FsBase::write(VirtAddr::new_truncate(fs_base));
    GsBase::write(VirtAddr::new_truncate(gs_base));
}

/// Stores the x87 and SSE registers at `area`.
///
/// # Safety
///
/// `area` must be 512 writable bytes, aligned to 16.
#[unsafe(naked)]
unsafe extern "sysv64" fn save_registers(area: *mut AtomicU64) {
    naked_asm!("fxsave64 [rdi]", "ret")
}

/// Loads the x87 and SSE registers from `area`. `fninit` comes first, because
/// `fxrstor64` on AMD can leave the instruction and data pointers of the last
/// x87 error as they are. It does not wait for a pending error.
///
/// # Safety
///
/// `area` must be 512 readable bytes, aligned to 16, that `fxsave64` wrote or
/// that hold no unsupported bit of `MXCSR`.
#[unsafe(naked)]
unsafe extern "sysv64" fn load_registers(area: *const AtomicU64) {
    naked_asm!("fninit", "fxrstor64 [rdi]", "ret")
}
