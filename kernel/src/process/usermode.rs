//! Running user code: the user-window layout, the user stack, and the kernel
//! stack pool (invariants U1–U12).
//!
//! Processes are created by `process::create`, and their threads run under
//! the scheduler on their own kernel stacks; syscalls are in `syscall`.

use abi::memory::Permissions;
#[cfg(feature = "qemu-test")]
use abi::version::Version;
use abi::{AxiomError, user};
#[cfg(feature = "qemu-test")]
use abi::{Handle, Rights};
use cpu_state::{CpuIndex, MAX_CPUS};
#[cfg(feature = "qemu-test")]
use handle_table::Access;
use object_arena::ObjectId;

use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "qemu-test")]
use crate::arch::paging::UserAccess;
use crate::arch::paging::{KERNEL_MANAGED_START, LEAF_TABLE_BYTES, confirm_all};
#[cfg(feature = "qemu-test")]
use crate::arch::testing::programs::{self, Program};
#[cfg(feature = "qemu-test")]
use crate::console;
use crate::memory::{self, Pages};
use crate::objects;
use crate::objects::address_space;
#[cfg(feature = "qemu-test")]
use crate::process::UserReturn;
#[cfg(feature = "qemu-test")]
use crate::process::{self, ProgramImage, loader::LoadError};
use crate::synchronization::{Lock, LockName};

/// Where the embedded test-program image is mapped (read + execute).
#[cfg(feature = "qemu-test")]
pub(crate) const CODE_BASE: u64 = user::WINDOW_START + 0x40_0000;
/// Top of the user stack (read + write, no-execute), shared with user code
/// and host tools through the ABI.
#[cfg(any(feature = "test-sched", feature = "test-user-negative"))]
pub(crate) const STACK_TOP: u64 = abi::process::STACK_TOP;
/// Mapped user stack pages; the page below them stays unmapped as a guard.
pub(crate) const STACK_PAGES: u64 = abi::process::STACK_PAGES;
/// The stack's guard page and the stack itself, which no program segment
/// may use.
pub(crate) const STACK_REGION: (u64, u64) = abi::process::STACK_REGION;
/// The kernel stack pool starts 1 GiB into the managed window. Slot `n`
/// starts at `BASE + n * STRIDE` with a guard page, followed by its pages.
/// Permanent secondary idle stacks occupy the first `IDLE_STACK_SLOTS` slots;
/// user thread stacks follow immediately above them.
const KERNEL_STACK_BASE: u64 = KERNEL_MANAGED_START + 0x4000_0000;
const KERNEL_STACK_STRIDE: u64 = 0x1_0000;
pub(crate) const KERNEL_STACK_PAGES: u64 = 4;
pub(crate) const KERNEL_STACK_BYTES: usize = {
    let bytes = KERNEL_STACK_PAGES * user::PAGE_SIZE;
    usize::from_ne_bytes(bytes.to_ne_bytes())
};
pub(crate) const IDLE_STACK_SLOTS: usize = MAX_CPUS - 1;
/// Virtual stack slots addressable for user threads (matching the scheduler directory).
pub(crate) const USER_STACK_SLOTS: usize = crate::scheduler::USER_THREADS;
const SLOT_WORDS: usize = USER_STACK_SLOTS / u64::BITS as usize;
const _: () = assert!(USER_STACK_SLOTS.is_multiple_of(u64::BITS as usize));
/// Program-visible user thread stack cap until piece 4 widens IPC counters.
pub(crate) const KERNEL_STACK_SLOTS: usize = 32;
/// Spare stacks that stay mapped for the next threads after a reclaim.
pub(crate) const SPARE_STACKS: usize = 8;
/// Stacks unmapped together for one confirmation of all CPUs. The reaper starts
/// when this many lie above `SPARE_STACKS`, so single exits never interrupt a CPU.
pub(crate) const RECLAIM_BATCH: usize = 8;

/// Policy for low-memory cache drain during stack allocation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AllocateMode {
    Direct,
    DrainOnOom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReclaimMode {
    Batch,
    Drain,
}

/// Outcome of acquiring a user kernel stack slot.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AllocatedStack {
    pub(crate) slot: usize,
    pub(crate) from_cache: bool,
}

struct StackPool {
    in_use: usize,
    taken: usize,
    slot_busy: [u64; SLOT_WORDS],
    spare: [u16; USER_STACK_SLOTS],
    spare_len: usize,
}

impl StackPool {
    const EMPTY: Self = Self {
        in_use: 0,
        taken: 0,
        slot_busy: [0; SLOT_WORDS],
        spare: [0; USER_STACK_SLOTS],
        spare_len: 0,
    };

    fn reserve_virtual_slot(&mut self) -> Option<usize> {
        for (word_index, word) in self.slot_busy.iter_mut().enumerate() {
            let free = !*word;
            if free != 0 {
                let bit = free.trailing_zeros() as usize;
                *word |= 1_u64 << bit;
                return Some((word_index << 6) | bit);
            }
        }
        None
    }

    fn release_virtual_slot(&mut self, slot: usize) {
        if let Some(word) = self.slot_busy.get_mut(slot >> 6) {
            let mask = 1_u64 << (slot & 63);
            debug_assert!(*word & mask != 0, "virtual stack slot freed twice");
            *word &= !mask;
        }
    }

    fn pop_spare(&mut self) -> Option<usize> {
        let len = self.spare_len.checked_sub(1)?;
        self.spare_len = len;
        SPARE_COUNT.store(len, Ordering::Release);
        self.spare.get(len).copied().map(usize::from)
    }

    fn pop_reclaim(&mut self, out: &mut [usize; RECLAIM_BATCH], mode: ReclaimMode) -> usize {
        let keep = match mode {
            ReclaimMode::Batch => SPARE_STACKS,
            ReclaimMode::Drain => 0,
        };
        let count = self.spare_len.saturating_sub(keep).min(RECLAIM_BATCH);
        for (dst, slot) in out
            .iter_mut()
            .zip(core::iter::from_fn(|| self.pop_spare()).take(count))
        {
            *dst = slot;
        }
        count
    }
}

/// Kernel stack slot allocator and the list of spare mapped stacks.
static KERNEL_STACKS: Lock<StackPool> = Lock::new(LockName::KernelStacks, StackPool::EMPTY);
static SPARE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Prepares user execution: checks the user window (U1), maps permanent idle
/// stacks, prepares the initial stack leaf table, and warms one cached stack.
pub(crate) fn init() -> Result<(), AxiomError> {
    if !memory::user_window_unmapped()? {
        return Err(AxiomError::Busy);
    }
    for slot in 0..IDLE_STACK_SLOTS as u64 {
        memory::map_kernel_stack(
            KERNEL_STACK_BASE + slot * KERNEL_STACK_STRIDE,
            KERNEL_STACK_PAGES,
        )?;
    }
    let first_user = kernel_stack_region_base(0) + user::PAGE_SIZE;
    let end_user = kernel_stack_region_base(KERNEL_STACK_SLOTS - 1) + user::PAGE_SIZE;
    if first_user / LEAF_TABLE_BYTES as u64 != end_user / LEAF_TABLE_BYTES as u64 {
        memory::prepare_kernel_stack_table(end_user)?;
    }
    let slot = KERNEL_STACKS
        .lock()
        .reserve_virtual_slot()
        .ok_or(AxiomError::OutOfMemory)?;
    memory::map_kernel_stack(kernel_stack_region_base(slot), KERNEL_STACK_PAGES)?;
    objects::with_objects(|arena, _| arena.install_boot_stack_cache());
    let mut pool = KERNEL_STACKS.lock();
    pool.spare[0] = u16::try_from(slot).unwrap_or_else(|_| panic!("stack slot fits u16"));
    pool.spare_len = 1;
    SPARE_COUNT.store(1, Ordering::Release);
    Ok(())
}

const fn kernel_stack_region_base(slot: usize) -> u64 {
    KERNEL_STACK_BASE + (IDLE_STACK_SLOTS + slot) as u64 * KERNEL_STACK_STRIDE
}

/// Lowest mapped byte of user kernel stack `slot`, directly above its guard page.
#[cfg(feature = "qemu-test")]
pub(super) fn kernel_stack_base(slot: usize) -> u64 {
    kernel_stack_region_base(slot) + user::PAGE_SIZE
}

/// Top of user kernel stack `slot`.
pub(crate) fn kernel_stack_top(slot: usize) -> u64 {
    #[cfg(any(feature = "test-smp-ipc", feature = "test-threads-negative"))]
    if slot >= test_stacks::BASE {
        return test_stacks::top(slot);
    }
    kernel_stack_region_base(slot) + (KERNEL_STACK_PAGES + 1) * user::PAGE_SIZE
}

/// Lowest mapped byte of a secondary CPU's permanent idle stack.
#[cfg(feature = "qemu-test")]
pub(super) fn idle_stack_base(cpu: CpuIndex) -> u64 {
    assert_ne!(cpu, CpuIndex::BOOT);
    KERNEL_STACK_BASE + (cpu.get() - 1) as u64 * KERNEL_STACK_STRIDE + user::PAGE_SIZE
}

/// The permanent idle stack of a secondary CPU, outside the user-thread pool.
pub(crate) fn idle_stack_top(cpu: CpuIndex) -> u64 {
    assert_ne!(cpu, CpuIndex::BOOT);
    KERNEL_STACK_BASE
        + (cpu.get() - 1) as u64 * KERNEL_STACK_STRIDE
        + (KERNEL_STACK_PAGES + 1) * user::PAGE_SIZE
}

/// Acquires a user kernel stack slot, reusing a spare one or mapping four
/// frames on demand. `DrainOnOom` requires no locks held and interrupts on.
pub(crate) fn allocate_kernel_stack(mode: AllocateMode) -> Result<AllocatedStack, AxiomError> {
    let slot = {
        let mut pool = KERNEL_STACKS.lock();
        if pool.in_use + pool.taken >= KERNEL_STACK_SLOTS {
            drop(pool);
            #[cfg(any(feature = "test-smp-ipc", feature = "test-threads-negative"))]
            {
                return test_stacks::allocate().map(|slot| AllocatedStack {
                    slot,
                    from_cache: false,
                });
            }
            #[cfg(not(any(feature = "test-smp-ipc", feature = "test-threads-negative")))]
            return Err(AxiomError::OutOfMemory);
        }
        if let Some(slot) = pool.pop_spare() {
            pool.in_use += 1;
            return Ok(AllocatedStack {
                slot,
                from_cache: true,
            });
        }
        let Some(slot) = pool.reserve_virtual_slot() else {
            return Err(AxiomError::OutOfMemory);
        };
        pool.in_use += 1;
        slot
    };

    let base = kernel_stack_region_base(slot);
    let mapped = match memory::map_kernel_stack(base, KERNEL_STACK_PAGES) {
        Ok(_) => Ok(()),
        Err(memory::MemoryError::OutOfFrames)
            if mode == AllocateMode::DrainOnOom && reclaim_stacks(ReclaimMode::Drain) != 0 =>
        {
            memory::map_kernel_stack(base, KERNEL_STACK_PAGES).map(|_| ())
        }
        Err(error) => Err(error),
    };
    if let Err(error) = mapped {
        let mut pool = KERNEL_STACKS.lock();
        pool.release_virtual_slot(slot);
        pool.in_use -= 1;
        return Err(error.into());
    }
    Ok(AllocatedStack {
        slot,
        from_cache: false,
    })
}

/// Returns a user kernel stack slot to the spare stacks.
/// Caller must already have transferred the stack charge into `stack_cache`.
pub(crate) fn release_kernel_stack(slot: usize) {
    #[cfg(any(feature = "test-smp-ipc", feature = "test-threads-negative"))]
    if slot >= test_stacks::BASE {
        test_stacks::free(slot);
        return;
    }
    #[cfg(feature = "qemu-test")]
    super::stack_room::scan_user_stack(slot);

    let wake_reaper = {
        let mut guard = KERNEL_STACKS.lock();
        let pool = &mut *guard;
        pool.in_use -= 1;
        let encoded = u16::try_from(slot).unwrap_or_else(|_| panic!("stack slot fits u16"));
        let dst = pool
            .spare
            .get_mut(pool.spare_len)
            .unwrap_or_else(|| panic!("spare stack list full"));
        *dst = encoded;
        pool.spare_len += 1;
        SPARE_COUNT.store(pool.spare_len, Ordering::Release);
        reclaim_ready()
    };
    if wake_reaper {
        crate::scheduler::work_for_kernel_thread();
    }
}

pub(crate) fn reclaim_ready() -> bool {
    spare_stack_count() >= SPARE_STACKS + RECLAIM_BATCH
}

pub(crate) fn has_reclaimable_stacks() -> bool {
    let pool = KERNEL_STACKS.lock();
    pool.in_use + pool.taken < KERNEL_STACK_SLOTS && pool.spare_len != 0
}

/// Gives back one batch of the spare stacks above `SPARE_STACKS`.
pub(crate) fn reclaim_stack_batch() -> usize {
    #[cfg(feature = "job-recount")]
    let _guard = recount_guard();
    reclaim_stacks(ReclaimMode::Batch)
}

/// Gives all spare stacks back to the frame allocator.
pub(crate) fn drain_spare_stacks() -> usize {
    #[cfg(feature = "job-recount")]
    let _guard = recount_guard();
    reclaim_stacks(ReclaimMode::Drain)
}

#[cfg(feature = "job-recount")]
const RECOUNT_CLOSED: usize = 1 << (usize::BITS - 1);
#[cfg(feature = "job-recount")]
static RECOUNT_ROUNDS: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "job-recount")]
pub(crate) struct RecountGuard;

#[cfg(feature = "job-recount")]
pub(crate) fn recount_guard() -> RecountGuard {
    while RECOUNT_ROUNDS
        .try_update(Ordering::AcqRel, Ordering::Relaxed, |state| {
            (state & RECOUNT_CLOSED == 0).then(|| state + 1)
        })
        .is_err()
    {
        core::hint::spin_loop();
    }
    RecountGuard
}

#[cfg(feature = "job-recount")]
impl Drop for RecountGuard {
    fn drop(&mut self) {
        RECOUNT_ROUNDS.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(feature = "job-recount")]
pub(crate) struct RecountQuiet;

#[cfg(feature = "job-recount")]
impl RecountQuiet {
    pub(crate) fn close() -> Self {
        while RECOUNT_ROUNDS
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |state| {
                (state & RECOUNT_CLOSED == 0).then_some(state | RECOUNT_CLOSED)
            })
            .is_err()
        {
            core::hint::spin_loop();
        }
        while RECOUNT_ROUNDS.load(Ordering::Acquire) != RECOUNT_CLOSED {
            core::hint::spin_loop();
        }
        Self
    }
}

#[cfg(feature = "job-recount")]
impl Drop for RecountQuiet {
    fn drop(&mut self) {
        RECOUNT_ROUNDS.store(0, Ordering::Release);
    }
}

fn reclaim_stacks(mode: ReclaimMode) -> usize {
    crate::synchronization::assert_no_lock("kernel stack reclaim");
    debug_assert!(
        crate::arch::interrupts_enabled(),
        "kernel stack reclaim with interrupts off (S2)"
    );
    const BATCH_FRAMES: usize = RECLAIM_BATCH * (KERNEL_STACK_BYTES / 4096);
    let mut total = 0;

    loop {
        let mut slots = [0_usize; RECLAIM_BATCH];
        let count = KERNEL_STACKS.lock().pop_reclaim(&mut slots, mode);
        if count == 0 {
            break;
        }
        let mut bases = [0_u64; RECLAIM_BATCH];
        for (dst, &slot) in bases.iter_mut().zip(slots.iter()).take(count) {
            *dst = kernel_stack_region_base(slot);
        }
        let mut frames: [Option<memory::Frame>; BATCH_FRAMES] = [const { None }; BATCH_FRAMES];
        let unmapped = memory::unmap_kernel_stack_batch(
            bases.get(..count).unwrap_or(&[]),
            KERNEL_STACK_PAGES,
            &mut frames,
        );
        confirm_all();
        #[cfg(feature = "test-smp")]
        crate::tests::smp::before_stack_frames_freed();
        memory::free_kernel_stack_frames(frames.get_mut(..unmapped).unwrap_or(&mut []));

        {
            let mut pool = KERNEL_STACKS.lock();
            for &slot in slots.iter().take(count) {
                pool.release_virtual_slot(slot);
            }
        }
        objects::with_objects(|arena, _| {
            arena.give_back_stack_cache(count * KERNEL_STACK_BYTES);
        });
        total += count;
        if mode == ReclaimMode::Batch {
            break;
        }
    }
    total
}

/// Free stacks that stay mapped for the next thread.
pub(crate) fn spare_stack_count() -> usize {
    SPARE_COUNT.load(Ordering::Acquire)
}

/// User kernel stack slots in use (including test-reserved slots).
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_stacks_in_use() -> u32 {
    let pool = KERNEL_STACKS.lock();
    u32::try_from(pool.in_use + pool.taken).unwrap_or(u32::MAX)
}

#[cfg(any(feature = "test-smp-ipc", feature = "test-threads-negative"))]
pub(crate) use test_stacks::TestStackPool;

#[cfg(any(feature = "test-smp-ipc", feature = "test-threads-negative"))]
mod test_stacks {
    use alloc::{boxed::Box, vec::Vec};
    use core::mem::MaybeUninit;

    use abi::AxiomError;

    use super::{KERNEL_STACK_BYTES, USER_STACK_SLOTS};
    use crate::memory::heap;
    use crate::synchronization::{Lock, LockName};

    pub(super) const BASE: usize = USER_STACK_SLOTS;

    #[repr(align(16))]
    struct StackBuf {
        _bytes: [u8; KERNEL_STACK_BYTES],
    }

    static POOL: Lock<Vec<(u64, bool)>> = Lock::new(LockName::KernelStacks, Vec::new());

    /// Test-owned heap kernel stacks extending the fixed 32-stack boot pool
    /// while a large-thread test runs.
    pub(crate) struct TestStackPool {
        _backing: Vec<Box<MaybeUninit<StackBuf>>>,
    }

    impl TestStackPool {
        pub(crate) fn new(count: usize) -> Self {
            let mut backing = Vec::with_capacity(count);
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let buf: Box<MaybeUninit<StackBuf>> =
                    heap::provision(KERNEL_STACK_BYTES, Box::try_new_uninit)
                        .unwrap_or_else(|_| panic!("provision test kernel stack"));
                entries.push((buf.as_ptr() as u64 + KERNEL_STACK_BYTES as u64, false));
                backing.push(buf);
            }
            // Leave headroom in the heap for infallible test Vec allocations.
            let spare: Box<MaybeUninit<[u8; 64 * 1024]>> =
                heap::provision(64 * 1024, Box::try_new_uninit)
                    .unwrap_or_else(|_| panic!("provision test heap headroom"));
            drop(spare);
            let mut pool = POOL.lock();
            assert!(pool.is_empty(), "nested TestStackPool");
            *pool = entries;
            Self { _backing: backing }
        }
    }

    impl Drop for TestStackPool {
        fn drop(&mut self) {
            let entries = {
                let mut pool = POOL.lock();
                assert!(
                    pool.iter().all(|&(_, in_use)| !in_use),
                    "test kernel stack leaked"
                );
                core::mem::take(&mut *pool)
            };
            drop(entries);
        }
    }

    pub(super) fn allocate() -> Result<usize, AxiomError> {
        let mut pool = POOL.lock();
        let index = pool
            .iter()
            .position(|&(_, in_use)| !in_use)
            .ok_or(AxiomError::OutOfMemory)?;
        if let Some((_, in_use)) = pool.get_mut(index) {
            *in_use = true;
        }
        Ok(BASE + index)
    }

    pub(super) fn free(slot: usize) {
        let mut pool = POOL.lock();
        if let Some((_, in_use)) = pool.get_mut(slot - BASE) {
            assert!(*in_use, "test kernel stack freed twice");
            *in_use = false;
        }
    }

    pub(super) fn top(slot: usize) -> u64 {
        let index = slot - BASE;
        POOL.lock()
            .get(index)
            .unwrap_or_else(|| panic!("test kernel stack {index} out of range"))
            .0
    }
}

/// Kernel stack slots that a test takes away from the threads, so that few are
/// free.
#[cfg(any(
    feature = "test-spawn",
    feature = "test-services",
    feature = "test-thread-program",
    feature = "thread-hooks"
))]
pub(crate) struct TakenStacks(usize);

#[cfg(any(
    feature = "test-spawn",
    feature = "test-services",
    feature = "test-thread-program",
    feature = "thread-hooks"
))]
impl TakenStacks {
    /// Leaves at most `free` slots.
    pub(crate) fn all_but(free: usize) -> Self {
        let mut pool = KERNEL_STACKS.lock();
        let take = KERNEL_STACK_SLOTS
            .saturating_sub(free)
            .saturating_sub(pool.in_use + pool.taken);
        pool.taken += take;
        Self(take)
    }

    pub(crate) fn count(&self) -> usize {
        self.0
    }
}

#[cfg(any(
    feature = "test-spawn",
    feature = "test-services",
    feature = "test-thread-program",
    feature = "thread-hooks"
))]
impl Drop for TakenStacks {
    fn drop(&mut self) {
        KERNEL_STACKS.lock().taken -= self.0;
    }
}

/// Maps the user stack (read + write, no-execute) below `STACK_TOP` in the
/// address space `space`, and reserves the page below it as a guard (U2).
/// Returns the initial stack pointer, a multiple of 16 with room for `length`
/// bytes above it. All of the stack is 0.
///
/// # Errors
///
/// `InvalidArgument` if `length` bytes do not fit, and as for
/// [`address_space::map_new_object`].
pub(crate) fn map_stack(space: ObjectId, length: usize) -> Result<u64, AxiomError> {
    let (guard, _) = STACK_REGION;
    let bottom = abi::process::STACK_BOTTOM;
    let stack_pointer =
        abi::process::stack_pointer(length as u64).ok_or(AxiomError::InvalidArgument)?;

    let pages = Pages::new(STACK_PAGES)?;
    address_space::reserve_page(space, guard)?;
    address_space::map_new_object(space, bottom, Permissions::READ_WRITE, pages)?;
    Ok(stack_pointer)
}

/// Maps the embedded test-program image at `CODE_BASE` (test kernels only)
/// and returns the default entry point.
#[cfg(feature = "qemu-test")]
pub(crate) fn map_embedded(space: ObjectId) -> Result<u64, AxiomError> {
    let mut pages = Pages::new(1)?;
    pages
        .write(0, programs::image())
        .ok_or(AxiomError::InvalidArgument)?;
    address_space::map_new_object(space, CODE_BASE, Permissions::READ_EXECUTE, pages)?;
    Ok(CODE_BASE + programs::offset(Program::Hello))
}

/// A spawned process driven directly by kernel code (test kernels): a
/// kernel handle that is closed, destroying the process, on drop.
#[cfg(feature = "qemu-test")]
pub(crate) struct UserContext {
    process: Handle,
}

#[cfg(feature = "qemu-test")]
impl UserContext {
    pub(crate) fn from_process(process: Handle) -> Self {
        Self { process }
    }

    /// A process with the embedded test programs mapped at `CODE_BASE`.
    pub(crate) fn new() -> Result<Self, AxiomError> {
        let process = process::spawn(ProgramImage::Embedded, &[]).map_err(|error| match error {
            LoadError::Map(error) => error,
            LoadError::Invalid(_) | LoadError::NotFound => AxiomError::InvalidArgument,
        })?;
        Ok(Self::from_process(process))
    }

    /// Makes the process one whose program was built for `version`. Without
    /// this it is a 1.0 program.
    pub(crate) fn set_version(&mut self, version: Version) -> Result<(), AxiomError> {
        process::set_version(self.process, version)
    }

    /// Delegates the kernel console into the process with `rights`.
    pub(crate) fn delegate_console(&mut self, rights: Rights) -> Result<Handle, AxiomError> {
        let console = objects::boot_handles().ok_or(AxiomError::Busy)?.console;
        process::delegate_into(self.process, console, rights)
    }

    /// The kernel's handle to the process (test kernels).
    pub(crate) fn handle(&self) -> Handle {
        self.process
    }

    /// Delegates the kernel handle `source` into the process with `rights`.
    pub(crate) fn delegate(
        &mut self,
        source: Handle,
        rights: Rights,
    ) -> Result<Handle, AxiomError> {
        process::delegate_into(self.process, source, rights)
    }

    /// Closes a handle in the process's table.
    pub(crate) fn close(&mut self, handle: Handle) -> Result<(), AxiomError> {
        process::close_in(self.process, handle)
    }

    /// Inserts a handle of any kind and rights to the object behind the
    /// kernel handle `source` (tests only).
    pub(crate) fn grant(&mut self, access: Access, source: Handle) -> Result<Handle, AxiomError> {
        process::grant_in(self.process, access, source)
    }

    /// Runs an embedded test program (test kernels only).
    pub(crate) fn run(self, program: Program, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        self.run_at(CODE_BASE + programs::offset(program), args)
    }

    /// Runs the program from `entry` with four entry arguments
    /// until it exits or faults. The process is destroyed when this returns.
    pub(crate) fn run_at(self, entry: u64, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        process::configure(self.process, entry, args)?;
        process::wait(self.process)
    }

    /// Starts an embedded test program without waiting for it; dropping
    /// the context before it finishes kills it.
    pub(crate) fn start(&mut self, program: Program, args: [u64; 4]) -> Result<(), AxiomError> {
        process::configure(self.process, CODE_BASE + programs::offset(program), args)?;
        process::start(self.process)
    }

    /// The exit status, if the program has finished.
    pub(crate) fn try_wait(&self) -> Result<Option<UserReturn>, AxiomError> {
        process::try_wait(self.process)
    }

    /// Lets user threads run until the program finishes.
    pub(crate) fn wait(&self) -> Result<UserReturn, AxiomError> {
        process::wait(self.process)
    }

    /// The thread's scheduler slot.
    pub(crate) fn slot(&self) -> Result<usize, AxiomError> {
        process::thread_slot(self.process)
    }

    /// The thread's generational scheduler place.
    #[cfg(feature = "test-smp")]
    pub(crate) fn place(&self) -> Result<crate::scheduler::ThreadPlace, AxiomError> {
        process::thread_place(self.process)
    }

    /// Effective user access to `virt` in this process's address space.
    pub(crate) fn user_access(&self, virt: u64) -> Option<UserAccess> {
        let root = process::address_space_root(self.process).ok()?;
        memory::user_access(root, virt)
    }

    /// The process's address space object.
    #[cfg(feature = "user-page-hooks")]
    pub(crate) fn space(&self) -> Result<ObjectId, AxiomError> {
        process::address_space_object(self.process)
    }

    /// Maps `pages` at `start` as a new memory object, readable and writable.
    pub(crate) fn map(&self, start: u64, pages: Pages) -> Result<(), AxiomError> {
        let space = process::address_space_object(self.process)?;
        address_space::map_new_object(space, start, Permissions::READ_WRITE, pages)
    }

    /// Root of this process's address space.
    pub(crate) fn root(&self) -> Option<u64> {
        process::address_space_root(self.process).ok()
    }
}

#[cfg(feature = "qemu-test")]
impl Drop for UserContext {
    fn drop(&mut self) {
        if let Err(error) = process::close(self.process) {
            console::log(format_args!(
                "usermode: closing a process failed: {error:?}\n"
            ));
        }
    }
}

/// Runs the embedded hello program with a WRITE-only console handle
/// (test kernels only).
#[cfg(feature = "qemu-test")]
pub(crate) fn run_hello() -> Result<UserReturn, AxiomError> {
    let mut context = UserContext::new()?;
    let console = context.delegate_console(Rights::WRITE)?;
    context.run(Program::Hello, [u64::from(console.to_raw()), 0, 0, 0])
}
