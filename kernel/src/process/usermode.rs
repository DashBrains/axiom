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

use crate::arch::paging::KERNEL_MANAGED_START;
#[cfg(feature = "qemu-test")]
use crate::arch::paging::UserAccess;
#[cfg(feature = "qemu-test")]
use crate::arch::testing::programs::{self, Program};
#[cfg(feature = "qemu-test")]
use crate::console;
use crate::memory::{self, Pages};
#[cfg(feature = "qemu-test")]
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
const KERNEL_STACK_BASE: u64 = KERNEL_MANAGED_START + 0x4000_0000;
const KERNEL_STACK_STRIDE: u64 = 0x1_0000;
const KERNEL_STACK_PAGES: u64 = 4;
pub(crate) const KERNEL_STACK_BYTES: usize = {
    let bytes = KERNEL_STACK_PAGES * user::PAGE_SIZE;
    usize::from_ne_bytes(bytes.to_ne_bytes())
};
/// User threads that can exist at once, created and live. Each has one kernel
/// stack, and all of them are mapped at boot (P6).
pub(crate) const KERNEL_STACK_SLOTS: usize = 32;

/// Bitmask over the fixed ring-0 kernel stack pool (`KERNEL_STACK_SLOTS`).
#[derive(Clone, Copy)]
struct StackMask(u32);

const _: () = assert!(KERNEL_STACK_SLOTS <= u32::BITS as usize);

impl StackMask {
    const EMPTY: Self = Self(0);

    const fn bit(slot: usize) -> u32 {
        if slot < KERNEL_STACK_SLOTS {
            1 << slot
        } else {
            0
        }
    }

    const fn insert(&mut self, slot: usize) {
        self.0 |= Self::bit(slot);
    }
    const fn remove(&mut self, slot: usize) {
        self.0 &= !Self::bit(slot);
    }

    fn first_missing(self) -> Option<usize> {
        (0..KERNEL_STACK_SLOTS).find(|&slot| self.0 & Self::bit(slot) == 0)
    }

    #[cfg(feature = "qemu-test")]
    const fn len(self) -> u32 {
        self.0.count_ones()
    }
}

/// The kernel stack slots in use. The lock is taken alone or after `OBJECTS`,
/// and nothing is taken after it.
static KERNEL_STACKS_USED: Lock<StackMask> = Lock::new(LockName::KernelStacks, StackMask::EMPTY);

/// Prepares user execution: checks that the kernel's own table leaves the
/// user window unused (U1), and maps the guarded kernel stack
/// pool. Runs once, after memory and objects, before any address space is
/// created (the pool must exist before the kernel half freezes, P6).
pub(crate) fn init() -> Result<(), AxiomError> {
    if !memory::user_window_unmapped()? {
        return Err(AxiomError::Busy);
    }
    // The secondary CPU idle stacks follow the user-thread kernel stacks.
    for slot in 0..(KERNEL_STACK_SLOTS + MAX_CPUS - 1) as u64 {
        memory::map_kernel_stack(
            KERNEL_STACK_BASE + slot * KERNEL_STACK_STRIDE,
            KERNEL_STACK_PAGES,
        )?;
    }
    Ok(())
}

/// Lowest mapped byte of the kernel stack in `slot`, directly above its guard page.
#[cfg(feature = "qemu-test")]
pub(super) fn kernel_stack_base(slot: usize) -> u64 {
    KERNEL_STACK_BASE + slot as u64 * KERNEL_STACK_STRIDE + user::PAGE_SIZE
}

/// Top of the kernel stack in `slot`.
pub(crate) fn kernel_stack_top(slot: usize) -> u64 {
    #[cfg(feature = "test-smp-ipc")]
    if slot >= test_stacks::BASE {
        return test_stacks::top(slot);
    }
    KERNEL_STACK_BASE
        + slot as u64 * KERNEL_STACK_STRIDE
        + (KERNEL_STACK_PAGES + 1) * user::PAGE_SIZE
}

/// Lowest mapped byte of a secondary CPU's permanent idle stack.
#[cfg(feature = "qemu-test")]
pub(super) fn idle_stack_base(cpu: CpuIndex) -> u64 {
    assert_ne!(cpu, CpuIndex::BOOT);
    kernel_stack_base(KERNEL_STACK_SLOTS + cpu.get() - 1)
}

/// The permanent idle stack of a secondary CPU, outside the user-thread pool.
pub(crate) fn idle_stack_top(cpu: CpuIndex) -> u64 {
    assert_ne!(cpu, CpuIndex::BOOT);
    kernel_stack_top(KERNEL_STACK_SLOTS + cpu.get() - 1)
}

/// Reserves a kernel stack slot for a new thread.
pub(crate) fn allocate_kernel_stack() -> Result<usize, AxiomError> {
    let mut used = KERNEL_STACKS_USED.lock();
    if let Some(slot) = used.first_missing() {
        used.insert(slot);
        return Ok(slot);
    }
    drop(used);
    #[cfg(feature = "test-smp-ipc")]
    {
        test_stacks::allocate()
    }
    #[cfg(not(feature = "test-smp-ipc"))]
    Err(AxiomError::OutOfMemory)
}

/// Returns a kernel stack slot. No thread runs on the stack.
pub(crate) fn free_kernel_stack(slot: usize) {
    #[cfg(feature = "test-smp-ipc")]
    if slot >= test_stacks::BASE {
        test_stacks::free(slot);
        return;
    }
    #[cfg(feature = "qemu-test")]
    super::stack_room::scan_user_stack(slot);
    KERNEL_STACKS_USED.lock().remove(slot);
}

/// Kernel stack slots in use.
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_stacks_in_use() -> u32 {
    KERNEL_STACKS_USED.lock().len()
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) use test_stacks::TestStackPool;

#[cfg(feature = "test-smp-ipc")]
mod test_stacks {
    use alloc::{boxed::Box, vec::Vec};
    use core::mem::MaybeUninit;

    use abi::AxiomError;
    use cpu_state::MAX_CPUS;

    use super::{KERNEL_STACK_BYTES, KERNEL_STACK_SLOTS};
    use crate::memory::heap;
    use crate::synchronization::{Lock, LockName};

    pub(super) const BASE: usize = KERNEL_STACK_SLOTS + MAX_CPUS;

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
    feature = "thread-hooks"
))]
pub(crate) struct TakenStacks(StackMask);

#[cfg(any(
    feature = "test-spawn",
    feature = "test-services",
    feature = "thread-hooks"
))]
impl TakenStacks {
    /// Leaves at most `free` slots.
    pub(crate) fn all_but(free: usize) -> Self {
        let mut taken = StackMask::EMPTY;
        while (kernel_stacks_in_use() as usize) < KERNEL_STACK_SLOTS - free {
            if let Ok(slot) = allocate_kernel_stack() {
                taken.insert(slot);
            }
        }
        Self(taken)
    }

    pub(crate) fn count(&self) -> usize {
        self.0.len() as usize
    }
}

#[cfg(any(
    feature = "test-spawn",
    feature = "test-services",
    feature = "thread-hooks"
))]
impl Drop for TakenStacks {
    fn drop(&mut self) {
        for slot in (0..KERNEL_STACK_SLOTS).filter(|&slot| self.0.0 & StackMask::bit(slot) != 0) {
            free_kernel_stack(slot);
        }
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
