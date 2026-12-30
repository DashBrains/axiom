//! Versions 2.0 and 2.1 of the counting service. A client negotiates with
//! [`Hello`] and uses one outstanding request. Version 2.0 offers [`Count`],
//! and 2.1 adds [`CountMemory`].
//! The service answers in order and drops a client whose reply queue is
//! full. A peer close prevents delivery; it cannot undo a read in progress.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::num::NonZeroU16;

mod tally;

pub use tally::Tally;

use wire::{Field, Reader, Writer, codes, handles, record};

pub use wire::{
    BAD_REQUEST, ClientRoom, Error, Hello, HelloReply, HelloStatus, Outcome, RequestHeader,
    UNSUPPORTED, Version,
};

pub const MAX_MESSAGE: usize = abi::channel::MAX_BYTES;
const MAX_HANDLES: usize = abi::channel::MAX_HANDLES;

/// The protocol version a file-only client proposes.
pub const FILE_VERSION: Version = Version {
    protocol: wire::WORD_COUNT,
    major: 2,
    minor: 0,
};

/// The latest version the service offers.
pub const VERSION: Version = CountMemory::VERSION;

const RETIRED_CONNECT: u8 = 2;
const COUNT: u8 = 1;
const COUNT_MEMORY: u8 = 3;
const OPERATIONS: &[u8] = &[wire::HELLO, COUNT, COUNT_MEMORY];

const _: () = {
    wire::assert_unique(OPERATIONS);
    assert!(COUNT != RETIRED_CONNECT && COUNT < 128);
    assert!(COUNT_MEMORY != RETIRED_CONNECT && COUNT_MEMORY < 128);
    assert!(Count::HANDLES <= MAX_HANDLES);
    assert!(CountMemory::HANDLES <= MAX_HANDLES);
    assert!(CountMemory::SIZE <= MAX_MESSAGE);
    assert!(Counts::SIZE <= MAX_MESSAGE);
    assert!(Hello::SIZE <= MAX_MESSAGE);
    assert!(HelloReply::SIZE <= MAX_MESSAGE);
};

codes! {
    /// Assigned failure outcomes for COUNT. Any unassigned code retains its
    /// effect class through [`Outcome`].
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Failure {
        /// The service could not read the file. It consumed no data.
        ReadFailed = 2,
        /// The service refuses a known operation or an invalid file grant.
        BadRequest = 6,
        /// The service has no such operation.
        Unsupported = 7,
        /// The service read some of the file before failing. Its offset may
        /// have advanced.
        OutcomeUnknown = 128,
    }
}

const _: () = {
    assert!(Failure::BadRequest as u8 == BAD_REQUEST);
    assert!(Failure::Unsupported as u8 == UNSUPPORTED);
    assert!(Failure::OutcomeUnknown as u8 == wire::OUTCOME_UNKNOWN);
};

/// Counts from the current file offset to EOF, and at most as many bytes as
/// the file has when the count starts. A client that moves the offset back or
/// appends meanwhile cannot make the count longer. Carries one file handle
/// with READ and no byte fields. The offset advances, including in an
/// incomplete read. Do not repeat a request with an unknown outcome on that
/// open file.
pub struct Count;

impl Count {
    pub const HANDLES: usize = 1;

    /// # Errors
    ///
    /// Returns a wire error for a request id reserved for kernel use.
    pub const fn header(id: NonZeroU16) -> Result<RequestHeader, Error> {
        RequestHeader::new(id, COUNT)
    }

    /// # Errors
    ///
    /// Returns a wire error for an unknown operation or a malformed request.
    pub fn decode(header: RequestHeader, body: &[u8], count: usize) -> Result<Self, Error> {
        if header.operation() == wire::HELLO {
            return Err(Error::InvalidValue);
        }
        if header.operation() != COUNT {
            return Err(Error::UnknownTag);
        }
        handles(count, Self::HANDLES)?;
        Reader::new(body).finish()?;

        Ok(Self)
    }
}

record! {
    /// Counts the first `length` bytes of one memory object granted with
    /// `READ`. The client keeps the bytes stable until the reply. The
    /// service only reads, unmaps before replying, and closes its grant.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CountMemory {
        pub length: u64,
    }
}

impl CountMemory {
    /// The minimum version for this operation.
    pub const VERSION: Version = Version {
        minor: 1,
        ..FILE_VERSION
    };

    pub const HANDLES: usize = 1;
    pub const MAX_LENGTH: u64 = 1024 * 1024;
    pub const SIZE: usize = wire::REQUEST_HEADER + <Self as Field>::MAX;

    /// # Errors
    ///
    /// Returns a wire error for a reserved request id.
    pub const fn header(id: NonZeroU16) -> Result<RequestHeader, Error> {
        RequestHeader::new(id, COUNT_MEMORY)
    }

    /// # Errors
    ///
    /// Returns a wire error for an out-of-range length or the wrong header.
    pub fn encode(self, header: RequestHeader) -> Result<[u8; Self::SIZE], Error> {
        if header.operation() != COUNT_MEMORY || !(1..=Self::MAX_LENGTH).contains(&self.length) {
            return Err(Error::InvalidValue);
        }

        let mut bytes = [0; Self::SIZE];
        let mut writer = Writer::new(&mut bytes);
        header.write(&mut writer)?;
        self.write(&mut writer)?;
        Ok(bytes)
    }

    /// # Errors
    ///
    /// Returns a wire error for an unknown operation or invalid fields.
    pub fn decode(header: RequestHeader, body: &[u8], count: usize) -> Result<Self, Error> {
        if header.operation() != COUNT_MEMORY {
            return Err(Error::UnknownTag);
        }
        handles(count, Self::HANDLES)?;
        let mut reader = Reader::new(body);
        let request = Self::read(&mut reader)?;
        reader.finish()?;
        if !(1..=Self::MAX_LENGTH).contains(&request.length) {
            return Err(Error::InvalidValue);
        }

        Ok(request)
    }
}

record! {
    /// A successful count reply, with no handles. The three totals are
    /// unsigned 64-bit fields. Every failure has an empty body.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct Counts {
        /// Number of LF bytes.
        pub lines: u64,
        /// Number of runs of bytes separated by ASCII whitespace.
        pub words: u64,
        /// Number of bytes read.
        pub bytes: u64,
    }
}

impl Counts {
    pub const SIZE: usize = wire::REPLY_HEADER + <Self as Field>::MAX;

    /// # Errors
    ///
    /// Returns a wire error if the buffer cannot hold the reply.
    pub fn encode(self, header: RequestHeader, out: &mut [u8]) -> Result<usize, Error> {
        let mut writer = Writer::new(out);
        writer.bytes(&header.reply_bytes(wire::OK))?;
        self.write(&mut writer)?;

        Ok(writer.written())
    }

    /// # Errors
    ///
    /// Returns a wire error for a malformed or uncorrelated reply. A valid
    /// failure includes its outcome even if the client lacks its assignment.
    pub fn decode(
        header: RequestHeader,
        bytes: &[u8],
        count: usize,
    ) -> Result<Result<Self, Outcome>, Error> {
        handles(count, 0)?;
        let (outcome, body) = header.reply(bytes)?;
        let mut reader = Reader::new(body);
        let result = if outcome.0 == wire::OK {
            Ok(Self::read(&mut reader)?)
        } else {
            Err(outcome)
        };
        reader.finish()?;

        Ok(result)
    }
}

#[cfg(test)]
mod tests;
