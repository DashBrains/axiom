use abi::arch::x86_64::ThreadStart;
use abi::channel::MESSAGE_HANDLES;
use abi::memory::{MapRequest, Permissions};
use abi::process::{Name, OUTLIVE_HANDLES, ProcessRequest, STACK_BOTTOM, STACK_REGION, STACK_TOP};
use abi::start::{self, Role, StartError};
use abi::{AxiomError, Handle, user};
use core::ptr;
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    MessageTransfer, OwnedHandle, process_create, process_end, process_install, thread_create_for,
    thread_start,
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
        let child = process_create(&request)?;
        let builder = Builder {
            process: Some(child.process),
            space: Some(child.address_space),
            entry_library: child.entry_library,
            entry: self.load_plan().entry,
            name: options.name,
        };
        let space = builder.space.as_ref().ok_or(AxiomError::NotFound)?;
        let local = AddressSpace::own()?;
        for segment in self.load_plan().segments() {
            let (first, end) = segment.pages();
            let offset = segment.vaddr - first;
            let bytes = segment
                .file_bytes(self.bytes)
                .ok_or(AxiomError::InvalidImage)?;
            let permissions = segment.permissions.mapping();
            let mut object = FreshMemory::new(end - first, permissions)?;
            if !bytes.is_empty() {
                object.fill(&local, |out| {
                    let offset = usize::try_from(offset).map_err(|_| AxiomError::InvalidImage)?;
                    let destination = out
                        .get_mut(offset..)
                        .and_then(|tail| tail.get_mut(..bytes.len()))
                        .ok_or(AxiomError::InvalidImage)?;
                    destination.copy_from_slice(bytes);
                    Ok(())
                })?;
            }

            space.map(&object.request(first, permissions)?)?;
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
    process: Option<OwnedHandle>,
    space: Option<AddressSpace>,
    entry_library: u64,
    entry: u64,
    name: Name,
}

impl Builder {
    /// Adds a guarded stack and start record, installs the grants, and
    /// starts the first thread. Returns the only process handle the builder
    /// keeps after start. An empty argument slice omits the arguments item.
    ///
    /// Grant owners and record roles are checked before the first install.
    /// The kernel checks rights, object kinds, and table capacity as each
    /// batch commits. Copies leave the source owner intact. If a later
    /// batch fails, the stopped child's teardown closes earlier moves and
    /// their source owners stay empty.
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
        let layout = start_layout(grants.len(), arguments)?;
        start::check_roles(roles(grants))?;
        for grant in grants.iter() {
            source(grant)?;
        }

        let process = self.process.as_ref().ok_or(AxiomError::NotFound)?;
        let space = self.space.take().ok_or(AxiomError::NotFound)?;
        space.reserve(STACK_REGION.0, user::PAGE_SIZE)?;
        let stack = FreshMemory::new(STACK_TOP - STACK_BOTTOM, Permissions::READ_WRITE)?;
        space.map(&stack.request(STACK_BOTTOM, Permissions::READ_WRITE)?)?;

        let (mut record, address, offset) = match layout {
            RecordPlacement::Stack { pointer } => {
                let offset = usize::try_from(pointer - STACK_BOTTOM)
                    .map_err(|_| AxiomError::InvalidArgument)?;
                (stack, pointer, offset)
            }
            RecordPlacement::Separate { size } => {
                drop(stack);
                let record = FreshMemory::new(size, Permissions::READ)?;
                let address = space.map(&record.request(0, Permissions::READ)?)?;
                (record, address, 0)
            }
        };
        drop(space);

        let start = ThreadStart {
            entry: self.entry,
            stack: layout.stack(),
            args: [self.entry_library, address],
            ..ThreadStart::default()
        };
        let local = AddressSpace::own()?;
        let thread = thread_create_for(Some(process), Some(self.name))?;
        record.fill(&local, |out| {
            let out = out.get_mut(offset..).ok_or(StartError::BufferTooSmall)?;
            let slots = start::prepare(roles(grants), arguments, out)?;
            install(process, grants, slots)
        })?;
        drop(record);
        drop(local);

        // SAFETY: The kernel owns the stopped child's private space. The validated
        // entry and the initialized stack are in that space, and this builder
        // makes no changes to them after start. No host code uses that stack.
        unsafe { thread_start(&thread, &start) }?;

        self.process.take().ok_or(AxiomError::NotFound.into())
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        if let Some(process) = &self.process {
            // A stopped child also ends on last close. The handle's drop
            // joins teardown even when an explicit end found it marked.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "last close also ends a stopped child"
            )]
            let _ = process_end(process);
        }
    }
}

fn roles<'a, 'source>(
    grants: &'a [Grant<'source>],
) -> impl ExactSizeIterator<Item = (Role, u32)> + use<'a, 'source> {
    grants.iter().map(|grant| (grant.role, grant.argument))
}

fn source(grant: &Grant<'_>) -> Result<Handle, AxiomError> {
    let handle = match &grant.transfer {
        MessageTransfer::Move(owner, _) => owner.as_handle()?,
        MessageTransfer::Copy(owner, _) => owner.as_handle()?,
        MessageTransfer::MoveLent(..) | MessageTransfer::CopyLent(..) => {
            return Err(AxiomError::Unsupported);
        }
    };
    if handle.to_raw() == 0 {
        return Err(AxiomError::InvalidHandle);
    }
    Ok(handle)
}

fn install<'a>(
    child: &OwnedHandle,
    mut grants: &mut [Grant<'_>],
    mut slots: impl Iterator<Item = &'a mut [u8; 8]>,
) -> Result<(), Error> {
    while !grants.is_empty() {
        let count = batch_len(grants)?;
        let (batch, remaining) = grants.split_at_mut(count);
        grants = remaining;

        // Only the prefix filled below goes to the kernel.
        let mut transfers = core::array::from_fn::<_, MESSAGE_HANDLES, _>(|_| {
            MessageTransfer::Copy(child, abi::Rights::NONE)
        });
        let transfers = transfers
            .get_mut(..count)
            .ok_or(AxiomError::InvalidArgument)?;
        for (slot, grant) in transfers.iter_mut().zip(batch) {
            *slot = match &mut grant.transfer {
                MessageTransfer::Move(owner, rights) => MessageTransfer::Move(owner, *rights),
                MessageTransfer::Copy(owner, rights) => MessageTransfer::Copy(owner, *rights),
                MessageTransfer::MoveLent(..) | MessageTransfer::CopyLent(..) => {
                    return Err(AxiomError::Unsupported.into());
                }
            };
        }

        let mut installed = [0; MESSAGE_HANDLES];
        process_install(child, transfers, &mut installed)?;
        for (slot, value) in slots.by_ref().zip(installed).take(count) {
            *slot = value.to_le_bytes();
        }
    }
    Ok(())
}

/// A repeated source starts a new batch because the kernel rejects duplicate
/// source values within one install. This still permits two copies of a grant.
fn batch_len(grants: &[Grant<'_>]) -> Result<usize, AxiomError> {
    let mut sources = [Handle::from_raw(0); MESSAGE_HANDLES];
    for (index, grant) in grants.iter().take(MESSAGE_HANDLES).enumerate() {
        let source = source(grant)?;
        let (earlier, rest) = sources.split_at_mut(index);
        if earlier.contains(&source) {
            return Ok(index);
        }
        *rest.first_mut().ok_or(AxiomError::InvalidArgument)? = source;
    }
    Ok(grants.len().min(MESSAGE_HANDLES))
}

/// A private anonymous object owned by the builder. Segment bytes are filled
/// before mapping. The record can be filled while mapped into the stopped child.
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
        let written = usize::try_from(address)
            .map_err(|_| AxiomError::InvalidArgument.into())
            .and_then(|exposed| {
                let base = ptr::with_exposed_provenance_mut(exposed);
                // SAFETY: The kernel chose a free writable range for a private,
                // initialized object. Any child mapping is in a stopped process.
                // The slice lives only for the internal write below.
                let bytes = unsafe { core::slice::from_raw_parts_mut(base, length) };
                write(bytes)
            });
        // SAFETY: No reference to the private mapping remains. Removing the entire
        // range needs no extra mapping slot, even when the range table is full.
        unsafe { local.unmap(address, self.size, Afterward::Free) }?;
        written
    }
}
