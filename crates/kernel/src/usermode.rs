//! User contexts: the user-window layout, the guarded user stack, syscall
//! dispatch, and teardown (ADR 0009; invariants U1–U9). Programs are loaded
//! into a context by `loader` (ELF from the ramdisk, M8) or, in test kernels,
//! from the embedded M7 test programs.
//!
//! One context runs at a time. It owns its user pages and a private handle
//! table, and it ends when its program exits or faults; teardown then runs in
//! task context (U9).

use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use handle_table::HandleTable;

use crate::arch::paging::UserPage;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::programs::{self, Program};
use crate::arch::ring3::{self, SyscallFrame, UserEntry, UserReturn};
use crate::objects::{self, KernelObject};
use crate::{arch, console, memory};

/// Handle slots in each user context's private table.
pub const HANDLE_CAPACITY: usize = 16;
/// Where the embedded test-program image is mapped (read + execute).
#[cfg(feature = "qemu-test")]
pub const CODE_BASE: u64 = user::WINDOW_START + 0x40_0000;
/// Top of the user stack (read + write, no-execute).
pub const STACK_TOP: u64 = user::WINDOW_START + 0x80_0000;
/// Mapped user stack pages; the page below them stays unmapped as a guard.
pub const STACK_PAGES: u64 = 4;
/// Most pages a context may map: ELF segments (`loader::MAX_PROGRAM_PAGES`)
/// plus the stack.
const MAX_PAGES: usize = 64;
/// First page of the stack's guard page and the stack itself, which no
/// program segment may use.
pub const STACK_REGION: (u64, u64) = (STACK_TOP - (STACK_PAGES + 1) * user::PAGE_SIZE, STACK_TOP);
/// Level-4 entry holding the user window (U1).
const USER_LEVEL_4_INDEX: u16 = 1;
/// Ring-0 entry stack (`RSP0`): kernel-managed region, 1 GiB in, guard page
/// at the base.
const ENTRY_STACK_BASE: u64 = memory::KERNEL_MANAGED_START + 0x4000_0000;
const ENTRY_STACK_PAGES: u64 = 4;
/// Bytes copied from user memory per step of `write`.
const COPY_CHUNK: usize = 256;

/// The running context, published for the syscall dispatcher while
/// `UserContext::run` is suspended in ring 3.
static CURRENT: AtomicPtr<UserContext> = AtomicPtr::new(ptr::null_mut());

/// Prepares ring-3 support: checks that the user window's level-4 entry is
/// unused (U1), maps the guarded ring-0 entry stack, and points `RSP0` at it.
/// Runs once, after memory and objects are initialized.
pub fn init() -> Result<(), AxiomError> {
    if memory::level_4_entry_present(USER_LEVEL_4_INDEX)? {
        return Err(AxiomError::Busy);
    }
    let top = memory::map_kernel_stack(ENTRY_STACK_BASE, ENTRY_STACK_PAGES)?;
    // SAFETY: `top` is the 16-byte-aligned top of freshly mapped kernel pages
    // used for nothing else, and no user code has run yet.
    unsafe { arch::set_kernel_entry_stack(top) };
    Ok(())
}

/// A user program's resources.
pub struct UserContext {
    handles: HandleTable<KernelObject, HANDLE_CAPACITY>,
    pages: [u64; MAX_PAGES],
    page_count: usize,
}

impl UserContext {
    /// A context with nothing mapped and an empty handle table.
    pub(crate) fn empty() -> Self {
        Self {
            handles: HandleTable::new(),
            pages: [0; MAX_PAGES],
            page_count: 0,
        }
    }

    /// Maps the embedded test-program image (code, read + execute) and the
    /// user stack (test kernels only; real programs come from `loader`).
    #[cfg(feature = "qemu-test")]
    pub fn new() -> Result<Self, AxiomError> {
        let image = programs::image();
        if image.len() as u64 > user::PAGE_SIZE {
            return Err(AxiomError::InvalidArgument);
        }
        let mut context = Self::empty();
        context.map_page(CODE_BASE, UserPage::Code, |bytes| {
            if let Some(code) = bytes.get_mut(..image.len()) {
                code.copy_from_slice(image);
            }
        })?;
        context.map_stack()?;
        Ok(context)
    }

    /// Maps the user stack (read + write, no-execute) below `STACK_TOP`,
    /// leaving the page below it unmapped as a guard (U2).
    pub(crate) fn map_stack(&mut self) -> Result<(), AxiomError> {
        for page in 1..=STACK_PAGES {
            self.map_page(STACK_TOP - page * user::PAGE_SIZE, UserPage::Data, |_| {})?;
        }
        Ok(())
    }

    /// Maps one zeroed page at `virt`, initialized by `fill` (U3).
    pub(crate) fn map_page(
        &mut self,
        virt: u64,
        kind: UserPage,
        fill: impl FnOnce(&mut [u8; 4096]),
    ) -> Result<(), AxiomError> {
        let slot = self
            .pages
            .get_mut(self.page_count)
            .ok_or(AxiomError::OutOfMemory)?;
        memory::map_user_page(virt, kind, fill)?;
        *slot = virt;
        self.page_count += 1;
        Ok(())
    }

    /// Delegates the kernel console into this context with `rights`.
    pub fn delegate_console(&mut self, rights: Rights) -> Result<Handle, AxiomError> {
        objects::delegate_console(rights, &mut self.handles)
    }

    /// Closes a handle in this context's table.
    #[cfg(feature = "qemu-test")]
    pub fn close(&mut self, handle: Handle) -> Result<(), AxiomError> {
        self.handles.close(handle)
    }

    /// Inserts an arbitrary object reference (tests only).
    #[cfg(feature = "qemu-test")]
    pub fn grant(
        &mut self,
        kind: ObjectKind,
        rights: Rights,
        object: KernelObject,
    ) -> Result<Handle, AxiomError> {
        self.handles.insert(kind, rights, object)
    }

    /// Runs an embedded test program (test kernels only).
    #[cfg(feature = "qemu-test")]
    pub fn run(self, program: Program, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        self.run_at(CODE_BASE + programs::offset(program), args)
    }

    /// Runs the loaded program from `rip` with `args` in `rdi`, `rsi`, `rdx`,
    /// `rcx` until it exits or faults. The context ends either way and is
    /// torn down when this returns (U9). The caller must hold no lock (U5).
    pub fn run_at(mut self, rip: u64, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        let entry = UserEntry {
            rip,
            rsp: STACK_TOP,
            args,
        };
        CURRENT.store(&raw mut self, Ordering::Release);
        let result = ring3::enter(&entry);
        CURRENT.store(ptr::null_mut(), Ordering::Release);
        result
    }
}

impl Drop for UserContext {
    /// Teardown in task context (U9): the handle table is dropped with the
    /// context, closing every handle, and the user pages are unmapped.
    fn drop(&mut self) {
        for &virt in self.pages.iter().take(self.page_count) {
            if let Err(error) = memory::unmap_user_page(virt) {
                console::write_fmt(format_args!(
                    "usermode: failed to unmap {virt:#x}: {error:?}\n"
                ));
            }
        }
    }
}

/// Runs the embedded M7 hello program with a WRITE-only console handle
/// (test kernels only).
#[cfg(feature = "qemu-test")]
pub fn run_hello() -> Result<UserReturn, AxiomError> {
    let mut context = UserContext::new()?;
    let console = context.delegate_console(Rights::WRITE)?;
    context.run(Program::Hello, [u64::from(console.to_raw()), 0, 0, 0])
}

/// `int 0x80` dispatcher, called by the entry stub on the ring-0 entry stack
/// with interrupts enabled. Writes the status to `rax` and the value to `rdx`.
pub(crate) fn syscall(frame: &mut SyscallFrame) {
    let (status, value) = match dispatch(frame) {
        Ok(value) => (syscall::STATUS_OK, value),
        Err(error) => (u64::from(error.code()), 0),
    };
    frame.rax = status;
    frame.rdx = value;
}

fn dispatch(frame: &SyscallFrame) -> Result<u64, AxiomError> {
    if !frame.is_from_user() {
        return Err(AxiomError::InvalidArgument);
    }
    let context = CURRENT.load(Ordering::Acquire);
    if context.is_null() {
        return Err(AxiomError::Busy);
    }
    // SAFETY: `CURRENT` is non-null only while `UserContext::run` is
    // suspended in ring 3 with this context alive on its stack. One CPU runs
    // one context, the kernel is not preempted, and this shared borrow ends
    // before the syscall returns (or is abandoned by `exit`).
    let context = unsafe { &*context };
    match frame.rax {
        syscall::WRITE => write(context, frame.rdi, frame.rsi, frame.rdx),
        syscall::EXIT => ring3::exit_to_kernel(frame.rdi),
        _ => Err(AxiomError::InvalidArgument),
    }
}

/// `write(handle, pointer, length)`: everything is validated before any byte
/// is copied (U6).
fn write(context: &UserContext, handle: u64, pointer: u64, length: u64) -> Result<u64, AxiomError> {
    let handle = u32::try_from(handle)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)?;
    if context
        .handles
        .get(handle, ObjectKind::Console, Rights::WRITE)?
        != KernelObject::Console
    {
        return Err(AxiomError::WrongKind);
    }
    if length > syscall::MAX_WRITE_LEN {
        return Err(AxiomError::InvalidArgument);
    }
    let end = user::range(pointer, length)?;
    let mut page = pointer & !(user::PAGE_SIZE - 1);
    while page < end {
        memory::user_access(page).ok_or(AxiomError::InvalidArgument)?;
        page += user::PAGE_SIZE;
    }

    let mut buffer = [0u8; COPY_CHUNK];
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(COPY_CHUNK as u64) as usize;
        let chunk = buffer.get_mut(..count).ok_or(AxiomError::InvalidArgument)?;
        // SAFETY: the whole range was checked above to lie in the user window
        // and be mapped user-readable, and it stays mapped until this syscall
        // returns (U6, U7).
        unsafe { ring3::copy_from_user(pointer + offset, chunk) };
        console::write_bytes(chunk);
        offset += count as u64;
    }
    Ok(length)
}
