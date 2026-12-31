//! Requests and replies: 16 bytes each, little-endian.
//!
//! | Offset | Request | Reply |
//! | --- | --- | --- |
//! | 0 | identifier, `u16`, which `channel_call` chooses | the same |
//! | 2 | kind, `u16` | status, `u16` |
//! | 4 | sectors, `u32` | flags of the disk, `u32` |
//! | 8 | first sector, `u64` | sectors of the disk, `u64` |
//!
//! A field that a message does not use is 0.

use core::fmt;

pub const MESSAGE_BYTES: usize = 16;
pub const SECTOR_BYTES: usize = 512;
/// Sectors in one request, at most.
pub const MAX_SECTORS: u32 = 64;

/// [`Disk::flags`]: the disk refuses writes.
pub const FLAG_READ_ONLY: u32 = 1;
/// [`Disk::flags`]: the disk can make writes durable.
pub const FLAG_FLUSH: u32 = 2;

const KIND_OPEN: u16 = 1;
const KIND_READ: u16 = 2;
const KIND_WRITE: u16 = 3;
const KIND_FLUSH: u16 = 4;

/// Whole sectors of a disk, 1 to [`MAX_SECTORS`] of them, whose end is a number. Whether the
/// disk has them is up to its driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    first: u64,
    sectors: u32,
}

impl Range {
    /// `None` for no sector, for too many, and for a range past the last number.
    pub const fn new(first: u64, sectors: u32) -> Option<Self> {
        if sectors == 0 || sectors > MAX_SECTORS || first.checked_add(sectors as u64).is_none() {
            return None;
        }
        Some(Self { first, sectors })
    }

    pub const fn first(self) -> u64 {
        self.first
    }

    /// Its length, which fits the shared memory.
    pub const fn bytes(self) -> usize {
        self.sectors as usize * SECTOR_BYTES
    }
}

/// What a client wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// The first request. Its reply has the shared memory and describes the disk.
    Open,
    /// The disk writes these sectors to the start of the shared memory.
    Read(Range),
    /// The start of the shared memory goes to these sectors.
    Write(Range),
    /// Makes completed writes durable. For a write with an unknown outcome, the client
    /// must read back the data or reconcile it with its own records.
    Flush,
}

/// A message that came from a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incoming {
    pub id: u16,
    /// `None` if it is no request.
    pub request: Option<Request>,
}

impl Incoming {
    /// Decodes `bytes`, which came with this many handles. `None` if there is not even an
    /// identifier, so that no reply could name it.
    pub fn decode(bytes: &[u8], handles: usize) -> Option<Self> {
        let (&id, _) = bytes.split_first_chunk()?;
        let request = bytes
            .try_into()
            .ok()
            .filter(|_| handles == 0)
            .and_then(Request::decode);

        Some(Self {
            id: u16::from_le_bytes(id),
            request,
        })
    }
}

impl Request {
    /// `None` for an unknown kind, a range that [`Range::new`] refuses, and an unused field
    /// that is not 0.
    fn decode(message: &[u8; MESSAGE_BYTES]) -> Option<Self> {
        let (_, kind, sectors, first) = fields(message);

        match (kind, sectors, first) {
            (KIND_OPEN, 0, 0) => Some(Self::Open),
            (KIND_READ, _, _) => Range::new(first, sectors).map(Self::Read),
            (KIND_WRITE, _, _) => Range::new(first, sectors).map(Self::Write),
            (KIND_FLUSH, 0, 0) => Some(Self::Flush),
            _ => None,
        }
    }

    /// The message, with the identifier 0.
    pub fn encode(self) -> [u8; MESSAGE_BYTES] {
        let (kind, sectors, first) = match self {
            Self::Open => (KIND_OPEN, 0, 0),
            Self::Read(range) => (KIND_READ, range.sectors, range.first),
            Self::Write(range) => (KIND_WRITE, range.sectors, range.first),
            Self::Flush => (KIND_FLUSH, 0, 0),
        };
        message(0, kind, sectors, first)
    }
}

/// How a request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Status {
    /// The disk did it.
    Done = 0,
    /// The message was no request, or not one for this moment: anything before `Open`, or a
    /// second `Open`. Nothing happened.
    Refused = 1,
    /// The disk does not have these sectors. Nothing happened.
    OutOfRange = 2,
    /// The disk is read-only. Nothing happened.
    ReadOnly = 3,
    /// The disk cannot do this.
    Unsupported = 4,
    /// The disk reported an error. The sectors of a write can have changed.
    Failed = 5,
    /// The driver has lost the disk, and nobody knows whether it did the request. The driver
    /// ends after this reply.
    Lost = 6,
}

impl Status {
    pub(crate) const EACH: [Self; 7] = [
        Self::Done,
        Self::Refused,
        Self::OutOfRange,
        Self::ReadOnly,
        Self::Unsupported,
        Self::Failed,
        Self::Lost,
    ];
}

/// The disk behind a driver. Only the reply to a request that opened it has this. In every
/// other reply it is all 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Disk {
    /// [`FLAG_READ_ONLY`] and [`FLAG_FLUSH`].
    pub flags: u32,
    pub sectors: u64,
}

/// The answer to the request with the same identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub id: u16,
    pub status: Status,
    pub disk: Disk,
}

/// A reply that no driver sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeError;

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the message is no reply")
    }
}

impl core::error::Error for DecodeError {}

impl Reply {
    pub fn encode(self) -> [u8; MESSAGE_BYTES] {
        message(
            self.id,
            self.status as u16,
            self.disk.flags,
            self.disk.sectors,
        )
    }

    /// Decodes the answer of a driver, which a client does not have to trust either.
    ///
    /// # Errors
    ///
    /// [`DecodeError`] for another length, an unknown status, an unknown flag, and for a disk
    /// in a reply that is not [`Status::Done`].
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let message: &[u8; MESSAGE_BYTES] = bytes.try_into().map_err(|_| DecodeError)?;
        let (id, status, flags, sectors) = fields(message);
        let status = Status::EACH
            .into_iter()
            .find(|&known| known as u16 == status)
            .ok_or(DecodeError)?;
        let disk = Disk { flags, sectors };
        let has_disk = disk != Disk::default();
        if flags & !(FLAG_READ_ONLY | FLAG_FLUSH) != 0 || has_disk && status != Status::Done {
            return Err(DecodeError);
        }

        Ok(Self { id, status, disk })
    }
}

/// The four fields of a message, in order.
fn fields(message: &[u8; MESSAGE_BYTES]) -> (u16, u16, u32, u64) {
    let [a, b, c, d, e, f, g, h, last @ ..] = *message;

    (
        u16::from_le_bytes([a, b]),
        u16::from_le_bytes([c, d]),
        u32::from_le_bytes([e, f, g, h]),
        u64::from_le_bytes(last),
    )
}

#[expect(clippy::too_many_arguments, reason = "the four fields, in order")]
fn message(id: u16, kind: u16, middle: u32, last: u64) -> [u8; MESSAGE_BYTES] {
    let [a, b] = id.to_le_bytes();
    let [c, d] = kind.to_le_bytes();
    let [e, f, g, h] = middle.to_le_bytes();
    let [i, j, k, l, m, n, o, p] = last.to_le_bytes();

    [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p]
}
