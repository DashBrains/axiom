//! Records for delegated process creation and exit (ADR 0063).

use crate::record::{Reader, Writer};
use crate::version::Version;
use crate::{AxiomError, Handle, Rights};

/// Rights on the address space returned by `process_create`.
pub const CREATED_SPACE_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

/// Rights on the process returned by `process_create`.
pub const CREATED_PROCESS_RIGHTS: Rights = CREATED_SPACE_RIGHTS.union(Rights::ADMIN);

/// A running process continues after its last process handle closes.
pub const OUTLIVE_HANDLES: u32 = 1;

/// The validated name of a process or thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Name([u8; Self::SIZE]);

impl Name {
    pub const SIZE: usize = 32;
    pub const EMPTY: Self = Self([0; Self::SIZE]);

    /// Accepts ASCII letters, digits, dots, underscores, and hyphens, padded
    /// with zeros. All 32 bytes may be used.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a disallowed byte or invalid padding.
    pub fn decode(bytes: [u8; Self::SIZE]) -> Result<Self, AxiomError> {
        let (name, padding) = bytes.split_at(
            bytes
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(Self::SIZE),
        );
        if !name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            || padding.iter().any(|&byte| byte != 0)
        {
            return Err(AxiomError::InvalidArgument);
        }
        Ok(Self(bytes))
    }

    /// Checks an unpadded name.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the name is too long or contains a disallowed byte.
    pub fn new(name: &str) -> Result<Self, AxiomError> {
        let mut bytes = [0; Self::SIZE];
        bytes
            .get_mut(..name.len())
            .ok_or(AxiomError::InvalidArgument)?
            .copy_from_slice(name.as_bytes());
        Self::decode(bytes)
    }

    pub const fn encode(self) -> [u8; Self::SIZE] {
        self.0
    }

    pub fn as_str(&self) -> &str {
        let end = self
            .0
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(Self::SIZE);
        core::str::from_utf8(self.0.get(..end).unwrap_or_default()).unwrap_or_default()
    }
}

/// The accepted fields of a `process_create` request. The two handle values
/// stay full-width until the kernel reaches the handle checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessRequest {
    pub job: u64,
    pub fault_port: u64,
    pub version: Version,
    pub flags: u32,
    pub name: Name,
}

impl ProcessRequest {
    pub const SIZE: usize = 64;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.job);
        record.long(self.fault_port);
        record.half(self.version.major);
        record.half(self.version.minor);
        record.word(self.flags);
        record.put(self.name.encode());
        record.long(0);
        record.finish()
    }

    /// Checks fields and reserved bits. The kernel checks versions and handles
    /// in their own stages.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if a field or a reserved bit has an unaccepted value.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Result<Self, AxiomError> {
        let mut record = Reader::new(bytes);
        let job = record.long();
        let fault_port = record.long();
        let version = Version::new(record.half(), record.half());
        let flags = record.word();
        let name = Name::decode(record.take())?;
        if record.long() != 0
            || flags & !OUTLIVE_HANDLES != 0
            || (fault_port != 0 && version != Version::new(0, 0))
        {
            return Err(AxiomError::InvalidArgument);
        }

        Ok(Self {
            job,
            fault_port,
            version,
            flags,
            name,
        })
    }
}

/// The two handles and entry-library address returned by `process_create`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessCreated {
    pub process: Handle,
    pub address_space: Handle,
    pub entry_library: u64,
}

impl ProcessCreated {
    pub const SIZE: usize = 32;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(u64::from(self.process.to_raw()));
        record.long(u64::from(self.address_space.to_raw()));
        record.long(self.entry_library);
        record.long(0);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let mut record = Reader::new(bytes);
        let process = Handle::from_raw(u32::try_from(record.long()).ok()?);
        let address_space = Handle::from_raw(u32::try_from(record.long()).ok()?);
        let entry_library = record.long();
        (record.long() == 0).then_some(Self {
            process,
            address_space,
            entry_library,
        })
    }
}

/// Architecture-independent fault data in an exit record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitFault {
    pub address: Option<u64>,
    pub instruction: u64,
    pub detail: u64,
    pub class: u32,
    pub cause: u32,
    pub access: u32,
}

/// What `process_exit_info` reports once the process has settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitInfo {
    Exited(u64),
    Faulted(ExitFault),
    Ended,
    JobEnded,
    FaultPortClosed,
}

impl ExitInfo {
    pub const SIZE: usize = 56;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let (reason, code) = match self {
            Self::Exited(code) => (1, code),
            Self::Faulted(_) => (2, 0),
            Self::Ended => (3, 0),
            Self::JobEnded => (4, 0),
            Self::FaultPortClosed => (5, 0),
        };
        let mut record = Writer::new();
        record.long(code);
        if let Self::Faulted(fault) = self {
            record.long(fault.address.unwrap_or(0));
            record.long(fault.instruction);
            record.long(fault.detail);
            record.word(reason);
            record.word(fault.class);
            record.word(fault.cause);
            record.word(fault.access);
            record.word(u32::from(fault.address.is_some()));
        } else {
            record.long(0);
            record.long(0);
            record.long(0);
            record.word(reason);
        }
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let mut record = Reader::new(bytes);
        let code = record.long();
        let address = record.long();
        let instruction = record.long();
        let detail = record.long();
        let reason = record.word();
        let class = record.word();
        let cause = record.word();
        let access = record.word();
        let flags = record.word();
        if record.word() != 0 {
            return None;
        }

        if reason == 2 {
            let address = match flags {
                0 if address == 0 => None,
                1 => Some(address),
                _ => return None,
            };
            return (code == 0
                && (1..=8).contains(&class)
                && if class == 1 {
                    (1..=5).contains(&cause) && matches!(access, 0 | 1 | 2 | 4)
                } else {
                    cause == 0 && access == 0
                })
            .then_some(Self::Faulted(ExitFault {
                address,
                instruction,
                detail,
                class,
                cause,
                access,
            }));
        }

        if [address, instruction, detail] != [0; 3] || [class, cause, access, flags] != [0; 4] {
            return None;
        }
        match (reason, code) {
            (1, code) => Some(Self::Exited(code)),
            (3, 0) => Some(Self::Ended),
            (4, 0) => Some(Self::JobEnded),
            (5, 0) => Some(Self::FaultPortClosed),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
