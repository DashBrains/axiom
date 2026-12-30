//! Validation of CPU and controller register values used during takeover.

const APIC_BASE_ADDRESS: u64 = 0x000f_ffff_ffff_f000;
const GLOBAL_ENABLE: u64 = 1 << 11;
const X2APIC_ENABLE: u64 = 1 << 10;
const CPUID_APIC: u32 = 1 << 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseError {
    NoLocalApic,
    Disabled,
    X2Apic,
    ZeroAddress,
}

pub(crate) fn physical_base(
    features: u32,
    read_base: impl FnOnce() -> u64,
) -> Result<u64, BaseError> {
    if features & CPUID_APIC == 0 {
        return Err(BaseError::NoLocalApic);
    }

    let base = read_base();
    if base & GLOBAL_ENABLE == 0 {
        return Err(BaseError::Disabled);
    }
    if base & X2APIC_ENABLE != 0 {
        return Err(BaseError::X2Apic);
    }

    let address = base & APIC_BASE_ADDRESS;
    if address == 0 {
        return Err(BaseError::ZeroAddress);
    }
    Ok(address)
}

pub(crate) fn controller_id(register: u32) -> Option<u8> {
    let [_, _, _, id] = register.to_le_bytes();
    (id != u8::MAX).then_some(id)
}

pub(crate) fn lvt_count(register: u32, maximum: usize) -> Option<usize> {
    let [version, _, max_lvt, _] = register.to_le_bytes();
    let count = usize::from(max_lvt) + 1;
    (version != u8::MAX && (6..=maximum).contains(&count)).then_some(count)
}

pub(crate) const fn exception_pending(first_irr_bank: u32) -> bool {
    first_irr_bank & 0xffff_0000 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_cpuid_before_reading_the_base_register() {
        assert_eq!(
            physical_base(0, || panic!("read without APIC")),
            Err(BaseError::NoLocalApic)
        );
    }

    #[test]
    fn requires_enabled_xapic_and_a_nonzero_page() {
        let address = 0xfee0_0000;
        assert_eq!(
            physical_base(CPUID_APIC, || address),
            Err(BaseError::Disabled)
        );
        assert_eq!(
            physical_base(CPUID_APIC, || address | GLOBAL_ENABLE | X2APIC_ENABLE),
            Err(BaseError::X2Apic)
        );
        assert_eq!(
            physical_base(CPUID_APIC, || GLOBAL_ENABLE),
            Err(BaseError::ZeroAddress)
        );
        assert_eq!(
            physical_base(CPUID_APIC, || address | GLOBAL_ENABLE | (1 << 8)),
            Ok(address)
        );
    }

    #[test]
    fn validates_reported_id_and_local_entries() {
        assert_eq!(controller_id(0xfe00_0000), Some(254));
        assert_eq!(controller_id(0xff00_0000), None);

        assert_eq!(lvt_count(0x0004_0014, 7), None);
        assert_eq!(lvt_count(0x0005_0014, 7), Some(6));
        assert_eq!(lvt_count(0x0006_0014, 7), Some(7));
        assert_eq!(lvt_count(0x0007_0014, 7), None);
        assert_eq!(lvt_count(0x0005_00ff, 7), None);
    }

    #[test]
    fn rejects_pending_vectors_16_through_31_only() {
        assert!(!exception_pending(0));
        for vector in 0..32 {
            assert_eq!(
                exception_pending(1 << vector),
                vector >= 16,
                "vector {vector}"
            );
        }
    }
}
