//! Which CPUs can use an address space, and how they confirm that they have dropped
//! their old translations of it.
//!
//! Whoever takes access away clears the page-table entries first and then asks. A CPU
//! that loads a root publishes it before, so it is asked, or it loads the root after
//! the entries were cleared and never sees them.

use core::sync::atomic::{AtomicU64, Ordering, fence};

use crate::{CpuIndex, MAX_CPUS, PerCpu};

/// No page table has the address 0.
const NO_ROOT: u64 = 0;

/// Reads one of the two roots. A test acts between two reads.
fn read(root: &AtomicU64) -> u64 {
    let root = root.load(Ordering::Acquire);
    #[cfg(test)]
    crate::tests::access::after_root();
    root
}

/// Stores one of the two roots. A test looks after each store.
fn publish(place: &AtomicU64, root: u64) {
    place.store(root, Ordering::Release);
    #[cfg(test)]
    crate::tests::access::after_root();
}

/// Refuses the mark for no root, which every CPU without one has.
fn assert_root(root: u64) {
    assert!(root != NO_ROOT, "the address 0 is no root");
}

/// What one CPU has published, and what others want from it. It is written at each
/// switch, so two of them never share a cache line, or a pair of lines that the CPU
/// fetches together.
#[derive(Debug)]
#[repr(align(128))]
struct Access {
    /// The root that the CPU uses.
    has: AtomicU64,
    /// The root that it is about to use.
    loading: AtomicU64,
    /// The highest number that somebody wants confirmed.
    wanted: AtomicU64,
    /// The highest number that the CPU has confirmed. It only grows.
    done: AtomicU64,
}

impl Access {
    const fn new() -> Self {
        Self {
            has: AtomicU64::new(NO_ROOT),
            loading: AtomicU64::new(NO_ROOT),
            wanted: AtomicU64::new(0),
            done: AtomicU64::new(0),
        }
    }

    /// Whether the CPU can have translations of `root`. The order of the two loads
    /// matters: read the other way round, `has` could still show the old root, and
    /// `loading` nothing any more.
    fn can_use(&self, root: u64) -> bool {
        read(&self.loading) == root || read(&self.has) == root
    }
}

/// The access of every CPU, and the number of the last request.
#[derive(Debug)]
pub struct Confirmations {
    last: AtomicU64,
    cpus: PerCpu<Access>,
}

/// A root on the CPU of the caller.
#[derive(Clone, Copy, Debug)]
pub struct RootOn {
    pub cpu: CpuIndex,
    pub root: u64,
}

/// CPUs that have to confirm.
#[derive(Clone, Copy, Debug)]
#[must_use = "access ends when no CPU of the request is waited for"]
pub struct Request {
    number: u64,
    /// A bit for each CPU.
    cpus: u64,
}

impl Default for Confirmations {
    fn default() -> Self {
        Self::new()
    }
}

impl Confirmations {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            cpus: PerCpu::new([const { Access::new() }; MAX_CPUS]),
        }
    }

    /// Publishes that the CPU uses the root, around `load`, which loads it.
    ///
    /// # Panics
    ///
    /// If the root is 0, as in the other functions with a root.
    pub fn load_root(&self, new: RootOn, load: impl FnOnce()) {
        let RootOn { cpu, root } = new;
        assert_root(root);
        let access = self.cpus.get(cpu);
        publish(&access.loading, root);
        fence(Ordering::SeqCst);
        load();
        publish(&access.has, root);
        publish(&access.loading, NO_ROOT);
    }

    /// Asks every other CPU that can use the root to drop its translations. The caller
    /// has changed the entries, and drops those of its own CPU itself. `nudge`
    /// interrupts one CPU.
    ///
    /// # Panics
    ///
    /// If the root is 0 or every ticket has been used.
    pub fn ask(&self, changed: RootOn, nudge: impl FnMut(CpuIndex)) -> Request {
        let RootOn { cpu: own, root } = changed;
        assert_root(root);
        self.ask_where((own, |access: &Access| access.can_use(root)), nudge)
    }

    /// Asks every other online CPU (one that has published any root) to drop
    /// its translations after a kernel-half mapping is cleared.
    ///
    /// # Panics
    ///
    /// If every ticket has been used.
    pub fn ask_all(&self, own: CpuIndex, nudge: impl FnMut(CpuIndex)) -> Request {
        self.ask_where(
            (own, |access: &Access| {
                read(&access.loading) != NO_ROOT || read(&access.has) != NO_ROOT
            }),
            nudge,
        )
    }

    fn ask_where(
        &self,
        (own, matches): (CpuIndex, impl Fn(&Access) -> bool),
        mut nudge: impl FnMut(CpuIndex),
    ) -> Request {
        // Pair with the loader's fence. Either this scan sees its root,
        // or the load of that root sees the entries published by the caller.
        fence(Ordering::SeqCst);
        let mut cpus = 0;
        for cpu in CpuIndex::all().filter(|&cpu| cpu != own) {
            if matches(self.cpus.get(cpu)) {
                cpus |= cpu.bit();
            }
        }
        if cpus == 0 {
            return Request { number: 0, cpus };
        }

        // A newer ticket covers older changes. Refuse exhaustion before
        // publishing a ticket that a CPU could mistake for an old request.
        let Ok(previous) = self
            .last
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |number| {
                number.checked_add(1)
            })
        else {
            panic!("access confirmation tickets exhausted");
        };
        let number = previous + 1;
        for cpu in CpuIndex::all().filter(|cpu| cpus & cpu.bit() != 0) {
            self.cpus
                .get(cpu)
                .wanted
                .fetch_max(number, Ordering::Release);
            nudge(cpu);
        }
        Request { number, cpus }
    }

    /// Whether this one CPU has published the root, as the one that it has or loads.
    pub fn can_use(&self, asked: RootOn) -> bool {
        let RootOn { cpu, root } = asked;
        assert_root(root);
        self.cpus.get(cpu).can_use(root)
    }

    /// Whether any CPU can use `root`. Its tables can go only if none does.
    #[must_use]
    pub fn is_used(&self, root: u64) -> bool {
        assert_root(root);
        fence(Ordering::SeqCst);
        CpuIndex::all().any(|cpu| self.cpus.get(cpu).can_use(root))
    }

    /// Confirms every request to `cpu`, the caller, after `drop_translations` has dropped
    /// all that it has. An answer can interrupt another one of the same CPU, because the
    /// number never goes back.
    pub fn answer(&self, cpu: CpuIndex, drop_translations: impl FnOnce()) {
        let access = self.cpus.get(cpu);
        let wanted = access.wanted.load(Ordering::Acquire);
        if access.done.load(Ordering::Acquire) >= wanted {
            return;
        }

        drop_translations();
        access.done.fetch_max(wanted, Ordering::Release);
    }

    /// The CPUs that have not confirmed `request` yet. It is over when there is none.
    pub fn waited_for(&self, request: Request) -> impl Iterator<Item = CpuIndex> {
        CpuIndex::all().filter(move |&cpu| {
            request.cpus & cpu.bit() != 0
                && self.cpus.get(cpu).done.load(Ordering::Acquire) < request.number
        })
    }

    /// Whether `cpu` has confirmed all that anybody asked it for.
    #[cfg(test)]
    pub(crate) fn has_confirmed_all(&self, cpu: CpuIndex) -> bool {
        let access = self.cpus.get(cpu);
        access.wanted.load(Ordering::Acquire) == access.done.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tickets {
    use super::*;

    #[test]
    fn an_empty_scan_leaves_the_ticket_alone() {
        let all = Confirmations::new();
        all.last.store(17, Ordering::Relaxed);
        let own = RootOn {
            cpu: CpuIndex::BOOT,
            root: 0x1000,
        };
        let request = all.ask(own, |_| panic!("no peers use this root"));
        assert!(all.waited_for(request).next().is_none());
        assert_eq!(all.last.load(Ordering::Relaxed), 17);
    }

    #[test]
    #[should_panic(expected = "tickets exhausted")]
    fn a_ticket_cannot_wrap() {
        let all = Confirmations::new();
        let root = 0x1000;
        let own = RootOn {
            cpu: CpuIndex::BOOT,
            root,
        };
        let peer = CpuIndex::new(1).expect("a second CPU");
        all.load_root(RootOn { cpu: peer, root }, || ());
        all.last.store(u64::MAX, Ordering::Relaxed);
        let request = all.ask(own, |_| panic!("a wrapped ticket must not be sent"));
        assert_eq!(all.waited_for(request).count(), 1);
    }
}
