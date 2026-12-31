//! The CPUs and one value for each.

/// The most CPUs that run. It bounds the memory for their stacks and every loop over
/// all of them.
pub const MAX_CPUS: usize = 8;

/// One of the CPUs. It is always below [`MAX_CPUS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CpuIndex(u8);

impl CpuIndex {
    /// The CPU that the firmware started.
    pub const BOOT: Self = Self(0);

    /// `None` from [`MAX_CPUS`] on.
    #[must_use]
    pub const fn new(index: usize) -> Option<Self> {
        if index >= MAX_CPUS {
            return None;
        }
        let [index, ..] = index.to_le_bytes();
        Some(Self(index))
    }

    #[must_use]
    pub const fn get(self) -> usize {
        self.0 as usize
    }

    /// All CPUs that can exist.
    pub fn all() -> impl Iterator<Item = Self> {
        (0..MAX_CPUS).filter_map(Self::new)
    }

    /// Its bit in a set of CPUs.
    pub(crate) const fn bit(self) -> u64 {
        1 << self.0
    }
}

/// One value for each CPU.
#[derive(Debug)]
pub struct PerCpu<T>([T; MAX_CPUS]);

impl<T> PerCpu<T> {
    #[must_use]
    pub const fn new(values: [T; MAX_CPUS]) -> Self {
        Self(values)
    }

    #[expect(clippy::indexing_slicing, reason = "an index is below `MAX_CPUS`")]
    pub const fn get(&self, cpu: CpuIndex) -> &T {
        &self.0[cpu.get()]
    }
}
