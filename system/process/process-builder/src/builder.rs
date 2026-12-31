use abi::arch::x86_64::ThreadStart;
use abi::channel::MESSAGE_HANDLES;
use abi::memory::{MapRequest, Permissions};
use abi::process::{
    HANDLE_SLOTS, Name, OUTLIVE_HANDLES, ProcessRequest, STACK_BOTTOM, STACK_REGION, STACK_TOP,
};
use abi::start::{self, HandleEntry, Role, StartError};
use abi::{AxiomError, Handle, user};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    CreatedProcess, MessageTransfer, OwnedHandle, process_create, process_end, process_install,
    thread_create_for, thread_start,
};

use crate::layout::{RecordPlacement, start_layout};
use crate::{Error, Image};

impl Image<'_> {
    /// Creates a stopped process and loads the image into it. The source
    /// bytes can be released once this returns.
    ///
    /// # Errors
    ///
    /// [`Error::Kernel`] if the kernel cannot create the process or map
    /// its segments. A failure releases the partial process and mappings.
    pub fn prepare(&self, options: Options) -> Result<Builder, Error> {
        let request = ProcessRequest {
            job: 0,
            fault_port: 0,
            version: self.version(),
            flags: if options.outlive_handles {
                OUTLIVE_HANDLES
            } else {
                0
            },
            name: options.name,
        };
        let builder = Builder {
            child: Some(process_create(&request)?),
            entry: self.load_plan().entry,
        };
        let child = builder.child.as_ref().ok_or(AxiomError::NotFound)?;
        let local = AddressSpace::own()?;
        for segment in self.load_plan().segments() {
            let (first, end) = segment.pages();
            let offset = segment.vaddr - first;
            let bytes = segment
                .file_bytes(self.bytes)
                .ok_or(AxiomError::InvalidImage)?;
            let permissions = segment.permissions.mapping();
            let mut object = FreshMemory::new(end - first, permissions)?;
            object.fill(&local, |out| {
                let offset = usize::try_from(offset).map_err(|_| AxiomError::InvalidImage)?;
                let destination = out
                    .get_mut(offset..)
                    .and_then(|tail| tail.get_mut(..bytes.len()))
                    .ok_or(AxiomError::InvalidImage)?;
                destination.copy_from_slice(bytes);
                Ok(())
            })?;
            child
                .address_space
                .map(&object.request(first, permissions)?)?;
        }

        Ok(builder)
    }
}

/// Settings for a new process. By default its last handle ends it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub name: Name,
    pub outlive_handles: bool,
}

/// A handle to install and the role with which the child finds it.
pub struct Grant<'a> {
    pub transfer: MessageTransfer<'a>,
    pub role: Role,
    pub argument: u32,
}

/// A stopped process with its program segments mapped. Dropping it ends the
/// process, even when `outlive_handles` is set.
pub struct Builder {
    child: Option<CreatedProcess>,
    entry: u64,
}

impl Builder {
    /// Adds a guarded stack and start record, installs the grants, and
    /// starts the first thread. Returns the only process handle the builder
    /// keeps after start. An empty argument slice omits the arguments item.
    ///
    /// Install commits in batches of up to eight distinct source handles. Copies leave the source owner
    /// intact. Moves in successful batches empty their owners, even if a
    /// later operation fails and the stopped child is discarded.
    ///
    /// # Errors
    ///
    /// [`Error::Record`] for invalid roles or a record larger than 64 KiB.
    /// [`Error::Kernel`] for too many grants, lent transfers, or a failed
    /// kernel call. A failure ends the stopped process.
    pub fn start(
        mut self,
        grants: &mut [Grant<'_>],
        arguments: &[&[u8]],
    ) -> Result<OwnedHandle, Error> {
        let layout = start_layout(
            grants.iter().map(|grant| (grant.role, grant.argument)),
            arguments,
        )?;
        if grants.iter().any(|grant| {
            matches!(
                grant.transfer,
                MessageTransfer::MoveLent(..) | MessageTransfer::CopyLent(..)
            )
        }) {
            return Err(AxiomError::Unsupported.into());
        }
        let child = self.child.as_ref().ok_or(AxiomError::NotFound)?;

        let local = AddressSpace::own()?;
        let (guard, _) = STACK_REGION;
        child.address_space.reserve(guard, user::PAGE_SIZE)?;
        let mut stack = FreshMemory::new(STACK_TOP - STACK_BOTTOM, Permissions::READ_WRITE)?;

        let mut entries = [HandleEntry::from_raw(0, Role::GRANT, 0); HANDLE_SLOTS];
        let entries = entries
            .get_mut(..grants.len())
            .ok_or(AxiomError::InvalidArgument)?;
        install(&child.process, grants, entries)?;

        let record_at = match layout {
            RecordPlacement::Stack { pointer } => {
                let offset = usize::try_from(pointer - STACK_BOTTOM)
                    .map_err(|_| AxiomError::InvalidArgument)?;
                stack.fill(&local, |out| {
                    let out = out.get_mut(offset..).ok_or(StartError::BufferTooSmall)?;
                    start::write(entries, arguments, out)?;
                    Ok(())
                })?;
                pointer
            }
            RecordPlacement::Separate { size } => {
                let mut record = FreshMemory::new(size, Permissions::READ)?;
                record.fill(&local, |out| {
                    start::write(entries, arguments, out)?;
                    Ok(())
                })?;
                child
                    .address_space
                    .map(&record.request(0, Permissions::READ)?)?
            }
        };
        child
            .address_space
            .map(&stack.request(STACK_BOTTOM, Permissions::READ_WRITE)?)?;
        drop(stack);
        drop(local);

        let thread = thread_create_for(Some(&child.process), None)?;
        let start = ThreadStart {
            entry: self.entry,
            stack: layout.stack(),
            args: [child.entry_library, record_at],
            ..ThreadStart::default()
        };
        // SAFETY: The kernel owns the stopped child's private space. The validated
        // entry and the initialized stack are in that space, and this builder
        // makes no changes to them after start. No host code uses that stack.
        unsafe { thread_start(&thread, &start) }?;

        let child = self.child.take().ok_or(AxiomError::NotFound)?;
        Ok(child.process)
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        if let Some(child) = &self.child {
            // A stopped child also ends on last close. The handle's drop
            // joins teardown even when an explicit end found it marked.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "last close also ends a stopped child"
            )]
            let _ = process_end(&child.process);
        }
    }
}

fn install(
    child: &OwnedHandle,
    mut grants: &mut [Grant<'_>],
    mut entries: &mut [HandleEntry],
) -> Result<(), Error> {
    while !grants.is_empty() {
        let count = batch_len(grants)?;
        let (batch, remaining) = grants.split_at_mut(count);
        grants = remaining;
        let (installed_entries, remaining) = entries.split_at_mut(count);
        entries = remaining;
        // Only the prefix filled below goes to the kernel.
        let mut transfers = core::array::from_fn::<_, MESSAGE_HANDLES, _>(|_| {
            MessageTransfer::Copy(child, abi::Rights::NONE)
        });
        let transfers = transfers
            .get_mut(..count)
            .ok_or(AxiomError::InvalidArgument)?;
        for ((slot, entry), grant) in transfers
            .iter_mut()
            .zip(installed_entries.iter_mut())
            .zip(batch)
        {
            *slot = match &mut grant.transfer {
                MessageTransfer::Move(owner, rights) => MessageTransfer::Move(owner, *rights),
                MessageTransfer::Copy(owner, rights) => MessageTransfer::Copy(owner, *rights),
                MessageTransfer::MoveLent(..) | MessageTransfer::CopyLent(..) => {
                    return Err(AxiomError::Unsupported.into());
                }
            };
            *entry = HandleEntry::from_raw(0, grant.role, grant.argument);
        }

        let mut installed = [0; MESSAGE_HANDLES];
        process_install(child, transfers, &mut installed)?;
        for (entry, value) in installed_entries.iter_mut().zip(installed) {
            *entry = HandleEntry::from_raw(value, entry.role, entry.argument);
        }
    }
    Ok(())
}

/// A repeated source starts a new batch because the kernel rejects duplicate
/// source values within one install. This still permits two copies of a grant.
fn batch_len(grants: &[Grant<'_>]) -> Result<usize, AxiomError> {
    let mut sources = [Handle::from_raw(0); MESSAGE_HANDLES];
    for (index, grant) in grants.iter().take(MESSAGE_HANDLES).enumerate() {
        let source = match &grant.transfer {
            MessageTransfer::Move(owner, _) => owner.as_handle()?,
            MessageTransfer::Copy(owner, _) => owner.as_handle()?,
            MessageTransfer::MoveLent(..) | MessageTransfer::CopyLent(..) => {
                return Err(AxiomError::Unsupported);
            }
        };
        let (earlier, rest) = sources.split_at_mut(index);
        if earlier.contains(&source) {
            return Ok(index);
        }
        *rest.first_mut().ok_or(AxiomError::InvalidArgument)? = source;
    }
    Ok(grants.len().min(MESSAGE_HANDLES))
}

/// An anonymous object known to be private until the builder maps it in the
/// child. Filling never overlaps with any mapping of it in the child.
struct FreshMemory {
    object: OwnedHandle,
    size: u64,
}

impl FreshMemory {
    fn new(size: u64, permissions: Permissions) -> Result<Self, AxiomError> {
        let rights = Permissions::READ_WRITE.rights().union(permissions.rights());
        let object = memory::create(size, rights).map(OwnedHandle::adopt)?;
        Ok(Self { object, size })
    }

    fn request(&self, address: u64, permissions: Permissions) -> Result<MapRequest, AxiomError> {
        Ok(MapRequest {
            object: u64::from(self.object.as_handle()?.to_raw()),
            length: self.size,
            address,
            permissions: permissions.bits(),
            maximum: permissions.bits(),
            ..MapRequest::default()
        })
    }

    fn fill(
        &mut self,
        local: &AddressSpace,
        write: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let length = usize::try_from(self.size).map_err(|_| AxiomError::InvalidArgument)?;
        let address = local.map(&self.request(0, Permissions::READ_WRITE)?)?;
        // SAFETY: The fresh anonymous object's only mapping is this writable
        // range. The kernel chose a free address and initialized every byte.
        // The slice lives only for the internal write below.
        let bytes = unsafe { core::slice::from_raw_parts_mut(address as *mut u8, length) };
        let written = write(bytes);
        // SAFETY: No reference to the private mapping remains. Removing the entire
        // range needs no extra mapping slot, even when the range table is full.
        unsafe { local.unmap(address, self.size, Afterward::Free) }?;
        written
    }
}
