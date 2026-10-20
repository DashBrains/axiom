//! The CMOS real-time clock (an MC146818-compatible chip): how to read it
//! consistently, and how to decode what it says.
//!
//! The kernel reads it once at boot, through port I/O that stays under
//! `arch`; everything here is pure, so every rule is tested on the host
//! against a simulated chip.
//!
//! - **Reading:** wait until no update is in progress (status A, bit 7),
//!   read every register, wait again, read again, and keep the reading
//!   only if both agree. Every wait and every retry is bounded.
//! - **Decoding is strict:** BCD or binary (status B, bit 2), 12- or
//!   24-hour (status B, bit 1, with bit 7 of the hour for PM), and the
//!   century from register 0x32, where QEMU and PC firmware keep it. A
//!   digit that is not BCD, an impossible field, or a time before 1970 is
//!   refused, never guessed at.
//!
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use abi::time::Civil;
use core::fmt;

pub const SECONDS: u8 = 0x00;
pub const MINUTES: u8 = 0x02;
pub const HOURS: u8 = 0x04;
pub const DAY: u8 = 0x07;
pub const MONTH: u8 = 0x08;
pub const YEAR: u8 = 0x09;
pub const STATUS_A: u8 = 0x0A;
pub const STATUS_B: u8 = 0x0B;
pub const CENTURY: u8 = 0x32;

/// Status A: the chip is updating its registers.
pub const UPDATE_IN_PROGRESS: u8 = 1 << 7;
/// Status B: the registers are binary, not BCD.
pub const BINARY: u8 = 1 << 2;
/// Status B: the hour counts 0–23, not 1–12 with a PM flag.
pub const HOUR_24: u8 = 1 << 1;
/// The hour register's PM flag in 12-hour mode.
const PM: u8 = 1 << 7;

/// How many times to poll status A for an update to end. An update takes
/// under 2 ms; on QEMU each poll is a port read.
pub const UPDATE_POLLS: usize = 100_000;
/// How many pairs of readings to try before giving up on agreement.
pub const ATTEMPTS: usize = 5;

/// The registers one reading holds, as the chip reported them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reading {
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub day: u8,
    pub month: u8,
    pub year: u8,
    pub century: u8,
    pub status_b: u8,
}

/// Why there is no time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// An update stayed in progress for every poll.
    Stuck,
    /// No two readings in a row agreed.
    Unsettled,
    /// A register in BCD mode held a digit over 9.
    NotBcd,
    /// The century register held nothing usable (under 19).
    NoCentury,
    /// A 12-hour reading's hour was not 1–12.
    BadHour,
    /// The fields name no valid UTC time from 1970 to 9999.
    Invalid,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Stuck => "the clock stayed mid-update",
            Self::Unsettled => "no two clock readings agreed",
            Self::NotBcd => "a clock register held a non-BCD digit",
            Self::NoCentury => "the clock's century register is unusable",
            Self::BadHour => "a 12-hour clock reading has an hour outside 1-12",
            Self::Invalid => "the clock fields name no valid UTC time",
        };

        f.write_str(message)
    }
}

impl core::error::Error for Error {}

/// Reads every register once through `read`.
fn read_all(read: &mut impl FnMut(u8) -> u8) -> Reading {
    Reading {
        seconds: read(SECONDS),
        minutes: read(MINUTES),
        hours: read(HOURS),
        day: read(DAY),
        month: read(MONTH),
        year: read(YEAR),
        century: read(CENTURY),
        status_b: read(STATUS_B),
    }
}

/// Polls status A until no update is in progress.
fn wait_for_update(read: &mut impl FnMut(u8) -> u8) -> Result<(), Error> {
    for _ in 0..UPDATE_POLLS {
        if read(STATUS_A) & UPDATE_IN_PROGRESS == 0 {
            return Ok(());
        }
    }
    Err(Error::Stuck)
}

/// A consistent reading, through `read(register)`: two in a row, each
/// taken outside an update, that agree.
///
/// # Errors
///
/// [`Error::Stuck`] if an update does not end within [`UPDATE_POLLS`]
/// polls, and [`Error::Unsettled`] if no two readings in a row agree within
/// [`ATTEMPTS`] attempts.
pub fn read_settled(mut read: impl FnMut(u8) -> u8) -> Result<Reading, Error> {
    for _ in 0..ATTEMPTS {
        wait_for_update(&mut read)?;
        let first = read_all(&mut read);

        wait_for_update(&mut read)?;
        let second = read_all(&mut read);

        if first == second {
            return Ok(first);
        }
    }

    Err(Error::Unsettled)
}

/// How the registers encode a number (status B, bit 2).
#[derive(Clone, Copy)]
enum Encoding {
    Bcd,
    Binary,
}

/// How the hour register counts (status B, bit 1).
#[derive(Clone, Copy)]
enum HourFormat {
    Twelve,
    TwentyFour,
}

/// The encodings a reading's status B register announces.
#[derive(Clone, Copy)]
struct Format {
    encoding: Encoding,
    hours: HourFormat,
}

impl Format {
    fn from_status_b(status_b: u8) -> Self {
        let encoding = if status_b & BINARY != 0 {
            Encoding::Binary
        } else {
            Encoding::Bcd
        };
        let hours = if status_b & HOUR_24 != 0 {
            HourFormat::TwentyFour
        } else {
            HourFormat::Twelve
        };

        Self { encoding, hours }
    }

    /// A register's value.
    fn value(self, raw: u8) -> Result<u8, Error> {
        match self.encoding {
            Encoding::Binary => Ok(raw),
            Encoding::Bcd => {
                let (tens, ones) = (raw >> 4, raw & 0x0F);
                if tens > 9 || ones > 9 {
                    return Err(Error::NotBcd);
                }

                Ok(tens * 10 + ones)
            }
        }
    }

    /// The hour, 0-23.
    fn hour(self, raw: u8) -> Result<u8, Error> {
        match self.hours {
            HourFormat::TwentyFour => self.value(raw),
            HourFormat::Twelve => {
                let twelve = self.value(raw & !PM)?;
                if !(1..=12).contains(&twelve) {
                    return Err(Error::BadHour);
                }

                Ok(match (twelve, raw & PM != 0) {
                    (12, false) => 0,
                    (12, true) => 12,
                    (hour, false) => hour,
                    (hour, true) => hour + 12,
                })
            }
        }
    }
}

/// Decodes a reading: the UTC time it names, as a date and as seconds
/// since the Unix epoch.
///
/// # Errors
///
/// [`Error::NotBcd`] for a BCD register with a digit over 9,
/// [`Error::NoCentury`] for a century under 19, [`Error::BadHour`] for a
/// 12-hour hour outside 1-12, and [`Error::Invalid`] for fields that name
/// no UTC time from 1970 to 9999.
pub fn decode(reading: &Reading) -> Result<(Civil, u64), Error> {
    let format = Format::from_status_b(reading.status_b);

    let century = format.value(reading.century)?;
    if century < 19 {
        return Err(Error::NoCentury);
    }
    let year = format.value(reading.year)?;
    if year > 99 {
        return Err(Error::Invalid);
    }

    let civil = Civil {
        year: u16::from(century) * 100 + u16::from(year),
        month: format.value(reading.month)?,
        day: format.value(reading.day)?,
        hour: format.hour(reading.hours)?,
        minute: format.value(reading.minutes)?,
        second: format.value(reading.seconds)?,
    };
    let seconds = civil.to_unix().ok_or(Error::Invalid)?;

    Ok((civil, seconds))
}

#[cfg(test)]
mod tests;
