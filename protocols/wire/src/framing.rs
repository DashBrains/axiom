use core::{fmt, num::NonZeroU16};

use crate::{Error, Field, Reader, Writer, codes, handles, record};

macro_rules! protocols {
    ($($name:ident = $id:literal),+ $(,)?) => {
        $(pub const $name: u16 = $id;)+
        const PROTOCOLS: &[u16] = &[$($name),+];
    };
}

protocols! {
    NETWORK = 1,
    WORD_COUNT = 2,
}

const _: () = {
    let mut ids = PROTOCOLS;
    while let Some((&id, rest)) = ids.split_first() {
        assert!(
            id > 0 && id < 0x8000,
            "protocol id outside the in-tree range"
        );
        let mut others = rest;
        while let Some((&other, remaining)) = others.split_first() {
            assert!(id != other, "duplicate protocol id");
            others = remaining;
        }
        ids = rest;
    }
};

pub const HELLO: u8 = 0;
pub const OK: u8 = 0;
pub const TIMED_OUT: u8 = 1;
pub const BUSY: u8 = 4;
pub const BAD_REQUEST: u8 = 6;
pub const UNSUPPORTED: u8 = 7;
pub const OUTCOME_UNKNOWN: u8 = 128;

const REPLY_BIT: u8 = 0x80;
pub const REQUEST_HEADER: usize = 3;
pub const REPLY_HEADER: usize = 4;

/// The part of a request header that a service copies into its reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestHeader {
    id: NonZeroU16,
    operation: u8,
}

impl RequestHeader {
    /// Constructs a request header for an id chosen by a native client.
    ///
    /// # Errors
    ///
    /// Returns a wire error for a reserved id or an out-of-range operation.
    pub const fn new(id: NonZeroU16, operation: u8) -> Result<Self, Error> {
        if id.get() >= 0x8000 || operation >= REPLY_BIT {
            return Err(Error::InvalidValue);
        }
        Ok(Self { id, operation })
    }

    #[must_use]
    pub const fn operation(self) -> u8 {
        self.operation
    }

    /// Decodes a request header, including ids reserved for future kernel use.
    ///
    /// # Errors
    ///
    /// Returns a wire error for a header that cannot identify a request.
    #[inline]
    pub fn read(bytes: &[u8]) -> Result<(Self, &[u8]), Error> {
        let mut reader = Reader::new(bytes);
        let id = NonZeroU16::new(u16::read(&mut reader)?).ok_or(Error::InvalidValue)?;
        let operation = u8::read(&mut reader)?;
        if operation >= REPLY_BIT {
            return Err(Error::WrongDirection);
        }
        Ok((Self { id, operation }, reader.rest()))
    }

    /// Writes the request header.
    ///
    /// # Errors
    ///
    /// Returns `Short` if the output buffer lacks room.
    #[inline]
    pub fn write(self, writer: &mut Writer<'_>) -> Result<(), Error> {
        writer.bytes(&self.request_bytes())
    }

    /// The complete encoding of a request that has no payload.
    pub const fn request_bytes(self) -> [u8; REQUEST_HEADER] {
        let [lo, hi] = self.id.get().to_le_bytes();
        [lo, hi, self.operation]
    }

    /// The complete encoding of a reply that has no payload.
    pub const fn reply_bytes(self, code: u8) -> [u8; REPLY_HEADER] {
        let [lo, hi] = self.id.get().to_le_bytes();
        [lo, hi, self.operation | REPLY_BIT, code]
    }

    /// Reads the outcome and remaining payload of this request's reply.
    ///
    /// # Errors
    ///
    /// Returns a wire error if the reply is short or fails correlation.
    #[inline]
    pub fn reply(self, bytes: &[u8]) -> Result<(Outcome, &[u8]), Error> {
        let mut reader = Reader::new(bytes);
        let id = u16::read(&mut reader)?;
        let operation = u8::read(&mut reader)?;
        let outcome = u8::read(&mut reader)?;
        if id != self.id.get() || operation != self.operation | REPLY_BIT {
            return Err(Error::WrongReply);
        }
        Ok((Outcome(outcome), reader.rest()))
    }
}

/// An outcome code retains its value even when its assignment is unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outcome(pub u8);

impl Outcome {
    #[must_use]
    pub const fn may_have_changed(self) -> bool {
        self.0 >= OUTCOME_UNKNOWN
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.may_have_changed() {
            write!(f, "request outcome unknown (outcome {})", self.0)
        } else {
            write!(f, "request refused (outcome {})", self.0)
        }
    }
}

record! {
    /// Protocol and offered version in both directions of the handshake.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct Version {
        pub protocol: u16,
        pub major: u8,
        pub minor: u8,
    }
}

impl Version {
    #[must_use]
    pub const fn supports(self, offered: Self) -> bool {
        self.protocol == offered.protocol
            && self.major == offered.major
            && self.minor >= offered.minor
    }

    const fn bytes(self) -> [u8; 4] {
        let [lo, hi] = self.protocol.to_le_bytes();
        [lo, hi, self.major, self.minor]
    }
}

/// Establishes one new channel using its only handle, an endpoint with
/// read and write rights. It may be tried again using a new channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hello {
    pub header: RequestHeader,
    pub version: Version,
}

impl Hello {
    const ID: NonZeroU16 = NonZeroU16::MIN;
    pub const SIZE: usize = REQUEST_HEADER + Version::MAX;

    pub const fn new(version: Version) -> Self {
        Self {
            header: RequestHeader {
                id: Self::ID,
                operation: HELLO,
            },
            version,
        }
    }

    pub const fn encode(self) -> [u8; Self::SIZE] {
        let [lo, hi, tag] = self.header.request_bytes();
        let [protocol_lo, protocol_hi, major, minor] = self.version.bytes();
        [lo, hi, tag, protocol_lo, protocol_hi, major, minor]
    }

    /// # Errors
    ///
    /// Returns a wire error when the request is malformed.
    pub fn decode(bytes: &[u8], count: usize) -> Result<Self, Error> {
        let (header, body) = RequestHeader::read(bytes)?;
        if header.operation != HELLO {
            return Err(Error::UnknownTag);
        }
        handles(count, 1)?;
        let mut reader = Reader::new(body);
        let version = Version::read(&mut reader)?;
        reader.finish()?;
        Ok(Self { header, version })
    }
}

codes! {
    /// Results of negotiation. The service closes the new channel after a
    /// refusal. Neither refusal establishes a connection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum HelloStatus {
        Accepted = 0,
        Busy = 4,
        Unsupported = 7,
    }
}

const _: () = {
    assert!(HelloStatus::Accepted as u8 == OK);
    assert!(HelloStatus::Busy as u8 == BUSY);
    assert!(HelloStatus::Unsupported as u8 == UNSUPPORTED);
};

/// Whether the service can keep a new connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientRoom {
    Available,
    Full,
}

impl From<HelloStatus> for Outcome {
    fn from(status: HelloStatus) -> Self {
        Self(status as u8)
    }
}

/// A reply on the new channel. Every outcome includes the service's
/// version and carries zero handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HelloReply {
    pub status: Outcome,
    pub version: Version,
}

impl HelloReply {
    pub const SIZE: usize = REPLY_HEADER + Version::MAX;

    /// Chooses an outcome before the service takes ownership of the channel.
    pub fn negotiate(hello: Hello, version: Version, room: ClientRoom) -> Self {
        let status = if !version.supports(hello.version) {
            HelloStatus::Unsupported
        } else if room == ClientRoom::Full {
            HelloStatus::Busy
        } else {
            HelloStatus::Accepted
        };

        Self {
            status: status.into(),
            version,
        }
    }

    /// Whether the connection was accepted.
    pub const fn accepted(self) -> bool {
        self.status.0 == OK
    }

    pub const fn encode(self, hello: Hello) -> [u8; Self::SIZE] {
        let [lo, hi, tag, outcome] = hello.header.reply_bytes(self.status.0);
        let [protocol_lo, protocol_hi, major, minor] = self.version.bytes();
        [lo, hi, tag, outcome, protocol_lo, protocol_hi, major, minor]
    }

    /// # Errors
    ///
    /// Returns a wire error when the reply is malformed or fails correlation.
    pub fn decode(hello: Hello, bytes: &[u8], count: usize) -> Result<Self, Error> {
        handles(count, 0)?;
        let (status, body) = hello.header.reply(bytes)?;
        let mut reader = Reader::new(body);
        let version = Version::read(&mut reader)?;
        reader.finish()?;
        if status.0 == OK && !version.supports(hello.version) {
            return Err(Error::InvalidValue);
        }
        Ok(Self { status, version })
    }
}
