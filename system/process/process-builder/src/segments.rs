use abi::AxiomError;
use abi::memory::{MapRequest, Permissions};
use elf_check::Segment;

use crate::Error;

/// Effects used to initialize and map a fresh, zeroed memory object.
pub(crate) trait Space: Sized {
    type Object;

    fn local(&self) -> Result<Self, AxiomError>;
    fn allocate(&self, size: u64, permissions: Permissions) -> Result<Self::Object, AxiomError>;
    fn map_object(&self, object: &Self::Object, request: MapRequest) -> Result<u64, AxiomError>;
    fn write_alias(
        &self,
        alias: (u64, usize),
        write: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error>;
    fn remove_alias(&self, address: u64, size: u64) -> Result<(), AxiomError>;
}

pub(crate) fn materialize<'a, S: Space>(
    space: &S,
    image: &[u8],
    segments: impl Iterator<Item = &'a Segment>,
) -> Result<(), Error> {
    let local = space.local()?;
    for segment in segments {
        let (first, end) = segment.pages();
        let offset =
            usize::try_from(segment.vaddr - first).map_err(|_| AxiomError::InvalidImage)?;
        let bytes = segment.file_bytes(image).ok_or(AxiomError::InvalidImage)?;
        let permissions = segment.permissions.mapping();
        let mut object = FreshMemory::<S>::new(&local, end - first, permissions)?;

        if !bytes.is_empty() {
            object.fill(&local, |out| {
                let destination = out
                    .get_mut(offset..)
                    .and_then(|tail| tail.get_mut(..bytes.len()))
                    .ok_or(AxiomError::InvalidImage)?;
                destination.copy_from_slice(bytes);
                Ok(())
            })?;
        }

        object.map(space, (first, permissions))?;
    }

    Ok(())
}

/// A private anonymous object. A record may be filled while mapped into the
/// stopped child. A segment is filled before its final map.
pub(crate) struct FreshMemory<S: Space> {
    object: S::Object,
    size: u64,
}

impl<S: Space> FreshMemory<S> {
    pub(crate) fn new(local: &S, size: u64, permissions: Permissions) -> Result<Self, AxiomError> {
        let object = local.allocate(size, permissions)?;
        Ok(Self { object, size })
    }

    pub(crate) fn map(
        &self,
        space: &S,
        (address, permissions): (u64, Permissions),
    ) -> Result<u64, AxiomError> {
        space.map_object(
            &self.object,
            MapRequest {
                length: self.size,
                address,
                permissions: permissions.bits(),
                maximum: permissions.bits(),
                ..MapRequest::default()
            },
        )
    }

    pub(crate) fn fill(
        &mut self,
        local: &S,
        write: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let length = usize::try_from(self.size).map_err(|_| AxiomError::InvalidArgument)?;
        let address = self.map(local, (0, Permissions::READ_WRITE))?;
        let written = local.write_alias((address, length), write);
        local.remove_alias(address, self.size)?;
        written
    }
}
