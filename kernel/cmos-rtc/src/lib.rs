//! The CMOS real-time clock (an MC146818-compatible chip; M24, ADR 0028):
//! how to read it consistently, and how to decode what it says.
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

use abi::time::Civil;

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

/// A register's value in the reading's mode.
fn value(raw: u8, binary: bool) -> Result<u8, Error> {
    if binary {
        return Ok(raw);
    }
    let (tens, ones) = (raw >> 4, raw & 0x0F);
    if tens > 9 || ones > 9 {
        return Err(Error::NotBcd);
    }
    Ok(tens * 10 + ones)
}

/// The hour, 0–23.
fn hour(raw: u8, binary: bool, hour_24: bool) -> Result<u8, Error> {
    if hour_24 {
        return value(raw, binary);
    }
    let twelve = value(raw & !PM, binary)?;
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

/// Decodes a reading: the UTC time it names, as a date and as seconds
/// since the Unix epoch.
pub fn decode(reading: &Reading) -> Result<(Civil, u64), Error> {
    let binary = reading.status_b & BINARY != 0;
    let hour_24 = reading.status_b & HOUR_24 != 0;
    let century = value(reading.century, binary)?;
    if century < 19 {
        return Err(Error::NoCentury);
    }
    let year = value(reading.year, binary)?;
    if year > 99 {
        return Err(Error::Invalid);
    }
    let civil = Civil {
        year: u16::from(century) * 100 + u16::from(year),
        month: value(reading.month, binary)?,
        day: value(reading.day, binary)?,
        hour: hour(reading.hours, binary, hour_24)?,
        minute: value(reading.minutes, binary)?,
        second: value(reading.seconds, binary)?,
    };
    let seconds = civil.to_unix().ok_or(Error::Invalid)?;
    Ok((civil, seconds))
}

#[cfg(test)]
mod tests;
