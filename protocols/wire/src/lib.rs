//! Native channel message fields and framing. See ADR 0043.
//!
//! A record has one field list. Its encoded size is checked against the
//! transport's limit where the protocol assigns the record a message role.
//!
//! # How to add a message
//!
//! Assign an unused number in the protocol's existing direction. Define
//! the tag, fields, limits, handle count, and outcomes in the protocol
//! crate. Use `record!` for fields, `codes!` for closed codes, and
//! `tagged!` for tagged messages. Place a raw field last.
//!
//! Describe the operation's effects, deadline, and whether it can be
//! repeated. Add its number and a `name|hex` vector to the protocol crate.
//! Test both directions of the codec and the service's disposition of
//! invalid messages. A published operation's layout stays fixed within a major.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;

mod fields;
mod framing;
mod macros;

pub use fields::{Field, Reader, Writer, assert_unique, handles, tail};
pub use framing::{
    BAD_REQUEST, BUSY, ClientRoom, HELLO, Hello, HelloReply, HelloStatus, NETWORK, OK,
    OUTCOME_UNKNOWN, Outcome, REPLY_HEADER, REQUEST_HEADER, RequestHeader, TIMED_OUT, UNSUPPORTED,
    Version, WORD_COUNT,
};

/// A message or value could not be encoded or decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Short,
    Trailing,
    TooLong,
    InvalidValue,
    UnknownTag,
    WrongDirection,
    WrongReply,
    WrongHandles,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Short => "message is truncated",
            Self::Trailing => "message has trailing bytes",
            Self::TooLong => "value exceeds its size limit",
            Self::InvalidValue => "value is outside its range",
            Self::UnknownTag => "message has an unknown tag",
            Self::WrongDirection => "message has the wrong direction",
            Self::WrongReply => "reply does not match the request",
            Self::WrongHandles => "message has the wrong number of handles",
        })
    }
}

impl core::error::Error for Error {}

#[cfg(test)]
mod tests;
