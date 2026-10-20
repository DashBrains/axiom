//! Running user code: the user-window layout, the user stack, and the ring-0
//! stack pool (ADR 0009, ADR 0011, ADR 0012; invariants U1–U12).
//!
//! Processes are created by `process::create`, and their threads run under
//! the scheduler on their own ring-0 stacks; syscalls are in `syscall`.

use core::sync::atomic::{AtomicU8, Ordering};

use abi::{AxiomError, user};
#[cfg(feature = "qemu-test")]
use abi::{Handle, ObjectKind, Rights};

#[cfg(feature = "qemu-test")]
use crate::arch::paging::UserAccess;
use crate::arch::paging::UserPage;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::UserReturn;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::programs::{self, Program};
#[cfg(feature = "qemu-test")]
use crate::console;
use crate::memory;
#[cfg(feature = "qemu-test")]
use crate::objects;
#[cfg(feature = "qemu-test")]
use crate::process::{self, ProgramImage, loader::LoadError};

/// Where the embedded test-program image is mapped (read + execute).
#[cfg(feature = "qemu-test")]
pub(crate) const CODE_BASE: u64 = user::WINDOW_START + 0x40_0000;
/// Top of the user stack (read + write, no-execute), shared with user code
/// and host tools through the ABI (ADR 0015).
pub(crate) const STACK_TOP: u64 = abi::process::STACK_TOP;
/// Mapped user stack pages; the page below them stays unmapped as a guard.
pub(crate) const STACK_PAGES: u64 = abi::process::STACK_PAGES;
/// The stack's guard page and the stack itself, which no program segment
/// may use.
pub(crate) const STACK_REGION: (u64, u64) = abi::process::STACK_REGION;
/// Level-4 entry holding the user window (U1).
const USER_LEVEL_4_INDEX: u16 = 1;
/// Ring-0 stack pool (`RSP0`): kernel-managed region, 1 GiB in. Slot `n`
/// starts at `BASE + n * STRIDE` with a guard page, followed by its pages.
const KERNEL_STACK_BASE: u64 = memory::KERNEL_MANAGED_START + 0x4000_0000;
const KERNEL_STACK_STRIDE: u64 = 0x1_0000;
const KERNEL_STACK_PAGES: u64 = 4;
/// Threads that can exist at once (one ring-0 stack each).
pub(crate) const KERNEL_STACK_SLOTS: usize = 8;

/// Bitmask of ring-0 stack slots in use.
static KERNEL_STACKS_USED: AtomicU8 = AtomicU8::new(0);

/// Prepares ring-3 support: checks that the kernel's own table leaves the
/// user window's level-4 entry unused (U1), and maps the guarded ring-0 stack
/// pool. Runs once, after memory and objects, before any address space is
/// created (the pool must exist before the kernel half freezes, P6).
pub(crate) fn init() -> Result<(), AxiomError> {
    if memory::level_4_entry_present(USER_LEVEL_4_INDEX)? {
        return Err(AxiomError::Busy);
    }
    for slot in 0..KERNEL_STACK_SLOTS as u64 {
        memory::map_kernel_stack(
            KERNEL_STACK_BASE + slot * KERNEL_STACK_STRIDE,
            KERNEL_STACK_PAGES,
        )?;
    }
    Ok(())
}

/// Top of the ring-0 stack in `slot`.
pub(crate) fn kernel_stack_top(slot: usize) -> u64 {
    KERNEL_STACK_BASE
        + slot as u64 * KERNEL_STACK_STRIDE
        + (KERNEL_STACK_PAGES + 1) * user::PAGE_SIZE
}

/// Reserves a ring-0 stack slot for a new thread.
pub(crate) fn allocate_kernel_stack() -> Result<usize, AxiomError> {
    let mut used = KERNEL_STACKS_USED.load(Ordering::Acquire);
    loop {
        let slot = (!used).trailing_zeros() as usize;
        if slot >= KERNEL_STACK_SLOTS {
            return Err(AxiomError::OutOfMemory);
        }
        match KERNEL_STACKS_USED.compare_exchange(
            used,
            used | (1 << slot),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(slot),
            Err(current) => used = current,
        }
    }
}

/// Returns a ring-0 stack slot (its thread is destroyed).
pub(crate) fn free_kernel_stack(slot: usize) {
    if slot < KERNEL_STACK_SLOTS {
        KERNEL_STACKS_USED.fetch_and(!(1 << slot), Ordering::AcqRel);
    }
}

/// Ring-0 stack slots in use.
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_stacks_in_use() -> u32 {
    KERNEL_STACKS_USED.load(Ordering::Acquire).count_ones()
}

/// Maps the user stack (read + write, no-execute) below `STACK_TOP` in the
/// address space `root`, leaving the page below it unmapped as a guard (U2),
/// with `args` copied to its top (ADR 0015). Returns the arguments' address,
/// which is 16-byte aligned and is also the initial stack pointer.
pub(crate) fn map_stack(root: u64, args: &[u8]) -> Result<u64, AxiomError> {
    if args.len() > abi::process::MAX_ARGS {
        return Err(AxiomError::InvalidArgument);
    }
    let reserved = args.len().next_multiple_of(16);
    let address = STACK_TOP - reserved as u64;
    for page in 1..=STACK_PAGES {
        memory::map_user_page(
            root,
            STACK_TOP - page * user::PAGE_SIZE,
            UserPage::Data,
            |bytes| {
                if page == 1 {
                    let offset = user::PAGE_SIZE as usize - reserved;
                    if let Some(slot) = bytes.get_mut(offset..offset + args.len()) {
                        slot.copy_from_slice(args);
                    }
                }
            },
        )?;
    }
    Ok(address)
}

/// Maps the embedded test-program image at `CODE_BASE` (test kernels only)
/// and returns the default entry point.
#[cfg(feature = "qemu-test")]
pub(crate) fn map_embedded(root: u64) -> Result<u64, AxiomError> {
    let image = programs::image();
    if image.len() as u64 > user::PAGE_SIZE {
        return Err(AxiomError::InvalidArgument);
    }
    memory::map_user_page(root, CODE_BASE, UserPage::Code, |bytes| {
        if let Some(code) = bytes.get_mut(..image.len()) {
            code.copy_from_slice(image);
        }
    })?;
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

    /// A process with the embedded test programs mapped at `CODE_BASE`
    /// (test kernels only).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn new() -> Result<Self, AxiomError> {
        let process = process::spawn(ProgramImage::Embedded, &[]).map_err(|error| match error {
            LoadError::Map(error) => error,
            LoadError::Invalid(_) | LoadError::NotFound => AxiomError::InvalidArgument,
        })?;
        Ok(Self::from_process(process))
    }

    /// Delegates the kernel console into the process with `rights`.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn delegate_console(&mut self, rights: Rights) -> Result<Handle, AxiomError> {
        let console = objects::boot_handles().ok_or(AxiomError::Busy)?.console;
        process::delegate_into(self.process, console, rights)
    }

    /// The kernel's handle to the process (test kernels).
    #[cfg(any(
        feature = "test-spawn",
        feature = "test-ipc",
        feature = "test-services"
    ))]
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
    #[cfg(feature = "qemu-test")]
    pub(crate) fn close(&mut self, handle: Handle) -> Result<(), AxiomError> {
        process::close_in(self.process, handle)
    }

    /// Inserts a handle of any kind and rights to the object behind the
    /// kernel handle `source` (tests only).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn grant(
        &mut self,
        kind: ObjectKind,
        rights: Rights,
        source: Handle,
    ) -> Result<Handle, AxiomError> {
        process::grant_in(self.process, kind, rights, source)
    }

    /// Runs an embedded test program (test kernels only).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn run(self, program: Program, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        self.run_at(CODE_BASE + programs::offset(program), args)
    }

    /// Runs the program from `rip` with `args` in `rdi`, `rsi`, `rdx`, `rcx`
    /// until it exits or faults. The process is destroyed when this returns.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn run_at(self, rip: u64, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        process::configure(self.process, rip, args)?;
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

    /// Effective user access to `virt` in this process's address space.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_access(&self, virt: u64) -> Option<UserAccess> {
        let root = process::address_space_root(self.process).ok()?;
        memory::user_access(root, virt)
    }

    /// Root of this process's address space.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn root(&self) -> Option<u64> {
        process::address_space_root(self.process).ok()
    }
}

#[cfg(feature = "qemu-test")]
impl Drop for UserContext {
    fn drop(&mut self) {
        if let Err(error) = process::close(self.process) {
            console::write_fmt(format_args!(
                "usermode: closing a process failed: {error:?}\n"
            ));
        }
    }
}

/// Runs the embedded M7 hello program with a WRITE-only console handle
/// (test kernels only).
#[cfg(feature = "qemu-test")]
pub(crate) fn run_hello() -> Result<UserReturn, AxiomError> {
    let mut context = UserContext::new()?;
    let console = context.delegate_console(Rights::WRITE)?;
    context.run(Program::Hello, [u64::from(console.to_raw()), 0, 0, 0])
}
