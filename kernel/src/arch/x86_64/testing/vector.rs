//! Register patterns and checks for the `fpu-preempt` case.

use abi::arch::x86_64::{IMAGE_SIZE, VectorState};
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{DS, ES, FS, GS, Segment};
use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags, Efer, EferFlags};
use x86_64::registers::model_specific::{FsBase, GsBase};
use x86_64::structures::gdt::SegmentSelector;

use super::super::user::FaultKind;
use super::super::vector::{SaveArea, mxcsr_mask};
use crate::process::UserReturn;

/// Registers that a program must have, in the layout of `fxsave64`.
pub(crate) struct Registers {
    pub wanted: [u8; IMAGE_SIZE],
    /// The bits to compare. Reserved bytes are left out, because CPUs differ
    /// in what they write there.
    pub compared: [u8; IMAGE_SIZE],
}

impl Registers {
    /// The state in which every thread starts. The pointers of the last x87
    /// error are part of it.
    pub(crate) fn initial() -> Self {
        let mut registers = Self::zeros();
        registers.set_control(0x037f, 0x1f80);
        registers.compared[4..24].fill(0xff);
        registers.compared[5] = 0;
        registers
    }

    /// Values in all registers for two programs, which differ in every byte of
    /// the XMM registers. The control words have different rounding modes and
    /// precisions, and one of them flushes small results to zero.
    pub(crate) fn of_two_programs() -> [Self; 2] {
        [
            Self::filled(0, 0x067f, 0x3f80),
            Self::filled(1, 0x087f, 0xdf80),
        ]
    }

    fn filled(program: u8, control: u16, mxcsr: u32) -> Self {
        let mut registers = Self::zeros();
        registers.set_control(control, mxcsr);
        // All eight x87 registers are in use.
        registers.wanted[4] = 0xff;

        let (slots, _) = registers.wanted[32..416].as_chunks_mut::<16>();
        for (number, slot) in (0_u8..).zip(slots) {
            for (at, byte) in (0_u8..).zip(slot.iter_mut()) {
                *byte = (number << 3) | ((at % 4) << 1) | program;
            }
            if number < 8 {
                // A normal number: the top bit of the fraction is set, and the
                // exponent is not all ones.
                slot[7] |= 0x80;
                slot[10..].fill(0);
            }
        }
        registers
    }

    /// The initial state with division by zero unmasked.
    pub(crate) fn reporting_division() -> Self {
        let mut registers = Self::initial();
        registers.set_control(0x037b, 0x1f80);
        registers
    }

    fn zeros() -> Self {
        let mut compared = [0; IMAGE_SIZE];
        compared[..5].fill(0xff);
        compared[24..28].fill(0xff);
        let (x87, _) = compared[32..160].as_chunks_mut::<16>();
        for register in x87 {
            register[..10].fill(0xff);
        }
        compared[160..416].fill(0xff);

        Self {
            wanted: [0; IMAGE_SIZE],
            compared,
        }
    }

    fn set_control(&mut self, control: u16, mxcsr: u32) {
        self.wanted[..2].copy_from_slice(&control.to_le_bytes());
        self.wanted[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    }

    /// Checks the registers that the kernel saved for a thread that is
    /// switched out, and the record that is built from them.
    pub(crate) fn check_saved(&self, area: &SaveArea) {
        let record = VectorState::from_saved(&area.bytes(), mxcsr_mask());

        let expected = self.wanted.iter().zip(&self.compared);
        for (at, (got, (wanted, compared))) in record.image.iter().zip(expected).enumerate() {
            assert_eq!(got & compared, wanted & compared, "saved byte {at}");
        }
        assert_eq!(
            record.loadable(mxcsr_mask()),
            Ok(record.image),
            "a state of this CPU is accepted"
        );
    }
}

/// Compares the control registers with the settings that the vector state of
/// programs needs.
pub(crate) fn check_settings() {
    let cr0 = Cr0Flags::EMULATE_COPROCESSOR
        | Cr0Flags::TASK_SWITCHED
        | Cr0Flags::MONITOR_COPROCESSOR
        | Cr0Flags::NUMERIC_ERROR;
    assert_eq!(
        Cr0::read() & cr0,
        Cr0Flags::MONITOR_COPROCESSOR | Cr0Flags::NUMERIC_ERROR
    );

    let cr4 =
        Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE | Cr4Flags::OSXSAVE | Cr4Flags::FSGSBASE;
    assert_eq!(
        Cr4::read() & cr4,
        Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE
    );

    assert!(!Efer::read().contains(EferFlags::FAST_FXSAVE_FXRSTOR));
}

/// Whether the program ended because of its own x87 error.
pub(crate) fn is_x87_error(result: UserReturn) -> bool {
    match result {
        UserReturn::Fault(fault) => {
            fault.class == crate::arch::FaultClass::Arithmetic
                && fault.machine_kind() == FaultKind::X87FloatingPoint
        }
        UserReturn::Exited(_) | UserReturn::Ended | UserReturn::FaultPortClosed => false,
    }
}

/// Loads the user data selector into `ds`, `es`, `fs`, and `gs`, as if the last
/// program had left it there.
#[expect(
    clippy::expect_used,
    reason = "the test runs after the segments are set up"
)]
pub(crate) fn load_user_selectors() {
    let (_, data) = super::super::gdt::user_selectors().expect("selectors");
    let selector = SegmentSelector(data);

    // SAFETY: 64-bit code does not use the segment in `ds`.
    unsafe { DS::set_reg(selector) };

    // SAFETY: as for `ds`.
    unsafe { ES::set_reg(selector) };

    // SAFETY: the kernel has no address relative to `fs`.
    unsafe { FS::set_reg(selector) };

    // SAFETY: the kernel has no address relative to `gs`.
    unsafe { GS::set_reg(selector) };

    assert_eq!(
        [DS::get_reg(), ES::get_reg(), FS::get_reg(), GS::get_reg()],
        [selector; 4]
    );
}

/// Puts an address into the bases of `fs` and `gs`, as if the last program had
/// left it there.
pub(crate) fn set_segment_bases(address: u64) {
    FsBase::write(VirtAddr::new_truncate(address));
    GsBase::write(VirtAddr::new_truncate(address));
}

pub(crate) fn segment_bases() -> [u64; 2] {
    [FsBase::read().as_u64(), GsBase::read().as_u64()]
}
