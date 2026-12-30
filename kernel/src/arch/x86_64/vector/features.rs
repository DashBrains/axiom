//! The CPU features that vector state needs. This file has no dependency, so
//! that its tests run on the host.

/// Bits of `EDX` in `CPUID` leaf 1.
const REQUIRED: [(u32, &str); 4] = [
    (1 << 0, "FPU"),
    (1 << 24, "FXSR"),
    (1 << 25, "SSE"),
    (1 << 26, "SSE2"),
];

/// The first required feature that is not in `features`, the `EDX` of `CPUID`
/// leaf 1.
pub(crate) fn missing(features: u32) -> Option<&'static str> {
    REQUIRED
        .into_iter()
        .find(|&(bit, _)| features & bit == 0)
        .map(|(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_required_feature_is_named_when_it_is_missing() {
        for (bit, name) in [(0, "FPU"), (24, "FXSR"), (25, "SSE"), (26, "SSE2")] {
            assert_eq!(missing(!(1 << bit)), Some(name));
        }
        assert_eq!(missing(0), Some("FPU"));
    }

    #[test]
    fn no_other_feature_is_required() {
        assert_eq!(missing(1 | 1 << 24 | 1 << 25 | 1 << 26), None);
        assert_eq!(missing(u32::MAX), None);
    }
}
