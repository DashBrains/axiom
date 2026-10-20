use super::*;

/// 2024-02-29 12:00:05 UTC (a leap day), in BCD and 24-hour mode.
fn bcd_reading() -> Reading {
    Reading {
        seconds: 0x05,
        minutes: 0x00,
        hours: 0x12,
        day: 0x29,
        month: 0x02,
        year: 0x24,
        century: 0x20,
        status_b: HOUR_24,
    }
}

const LEAP_NOON: u64 = 1_709_208_005;

#[test]
fn bcd_and_binary_readings_decode_to_the_same_time() {
    let (civil, seconds) = decode(&bcd_reading()).unwrap();
    assert_eq!(seconds, LEAP_NOON);
    assert_eq!(civil.to_string(), "2024-02-29 12:00:05");

    let binary = Reading {
        seconds: 5,
        minutes: 0,
        hours: 12,
        day: 29,
        month: 2,
        year: 24,
        century: 20,
        status_b: HOUR_24 | BINARY,
    };
    assert_eq!(decode(&binary).unwrap().1, LEAP_NOON);

    // Other status B bits (interrupt enables, daylight saving) change
    // nothing.
    let other_bits = Reading {
        status_b: HOUR_24 | 0b0111_0001,
        ..bcd_reading()
    };
    assert_eq!(decode(&other_bits).unwrap().1, LEAP_NOON);
}

#[test]
fn twelve_hour_readings_map_to_the_24_hour_day() {
    let binary = Reading {
        seconds: 5,
        minutes: 0,
        hours: 0,
        day: 29,
        month: 2,
        year: 24,
        century: 20,
        status_b: 0,
    };

    let at = |hours: u8, status_b: u8| {
        let base = if status_b & BINARY != 0 {
            binary
        } else {
            bcd_reading()
        };
        decode(&Reading {
            hours,
            status_b,
            ..base
        })
        .map(|(civil, _)| civil.hour)
    };

    // BCD: 12 AM is midnight, 12 PM noon.
    assert_eq!(at(0x12, 0), Ok(0));
    assert_eq!(at(0x01, 0), Ok(1));
    assert_eq!(at(0x11, 0), Ok(11));
    assert_eq!(at(0x12 | PM, 0), Ok(12));
    assert_eq!(at(0x01 | PM, 0), Ok(13));
    assert_eq!(at(0x11 | PM, 0), Ok(23));

    // Binary, the same.
    assert_eq!(at(12, BINARY), Ok(0));
    assert_eq!(at(12 | PM, BINARY), Ok(12));
    assert_eq!(at(7 | PM, BINARY), Ok(19));

    // No hour 0 or 13 in a 12-hour clock.
    assert_eq!(at(0x00, 0), Err(Error::BadHour));
    assert_eq!(at(0x13, 0), Err(Error::BadHour));
    assert_eq!(at(PM, 0), Err(Error::BadHour));
    assert_eq!(at(13, BINARY), Err(Error::BadHour));

    // A PM flag in 24-hour mode is not a flag: 0x81 reads as hour 81.
    assert_eq!(at(0x01 | PM, HOUR_24), Err(Error::Invalid));
}

#[test]
fn impossible_readings_are_refused_by_reason() {
    let cases = [
        (
            Reading {
                seconds: 0x0A,
                ..bcd_reading()
            },
            Error::NotBcd,
        ),
        (
            Reading {
                minutes: 0xA0,
                ..bcd_reading()
            },
            Error::NotBcd,
        ),
        (
            Reading {
                day: 0x3F,
                ..bcd_reading()
            },
            Error::NotBcd,
        ),
        (
            Reading {
                year: 0xFF,
                ..bcd_reading()
            },
            Error::NotBcd,
        ),
        (
            Reading {
                century: 0xFF,
                ..bcd_reading()
            },
            Error::NotBcd,
        ),
        (
            Reading {
                century: 0x00,
                ..bcd_reading()
            },
            Error::NoCentury,
        ),
        (
            Reading {
                century: 0x18,
                ..bcd_reading()
            },
            Error::NoCentury,
        ),
        (
            Reading {
                seconds: 0x60,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                minutes: 0x60,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                hours: 0x24,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                day: 0x00,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                day: 0x30,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                month: 0x00,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                month: 0x13,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        // 2023 has no February 29; 1969 is before the epoch.
        (
            Reading {
                year: 0x23,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                century: 0x19,
                year: 0x69,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        // Binary mode: a year over 99, a century past 9999.
        (
            Reading {
                year: 100,
                century: 20,
                status_b: BINARY | HOUR_24,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
        (
            Reading {
                year: 0,
                century: 100,
                status_b: BINARY | HOUR_24,
                ..bcd_reading()
            },
            Error::Invalid,
        ),
    ];

    for (reading, error) in cases {
        assert_eq!(decode(&reading).map(|(_, s)| s), Err(error), "{reading:?}");
    }

    // The first year of each century this decoder accepts.
    let y1970 = Reading {
        century: 0x19,
        year: 0x70,
        month: 0x01,
        day: 0x01,
        hours: 0,
        minutes: 0,
        seconds: 0,
        ..bcd_reading()
    };

    assert_eq!(decode(&y1970).map(|(_, s)| s), Ok(0));
}

/// Every value of every register, alone in an otherwise valid BCD
/// reading: decoding never panics, and succeeds exactly for a valid digit
/// pair that names a real time.
#[test]
fn every_value_of_every_register_is_decoded_or_refused() {
    type Field = fn(&mut Reading) -> &mut u8;
    type Valid = fn(u8) -> bool;
    let fields: [(Field, Valid); 7] = [
        (|r| &mut r.seconds, |v| v < 60),
        (|r| &mut r.minutes, |v| v < 60),
        (|r| &mut r.hours, |v| v < 24),
        (|r| &mut r.day, |v| (1..=29).contains(&v)),
        (|r| &mut r.month, |v| (1..=12).contains(&v)),
        // 2000–2099 with February 29: leap years only.
        (|r| &mut r.year, |v| v % 4 == 0),
        // Any century's year 24 is a leap year; 1924 is before 1970.
        (|r| &mut r.century, |v| (20..=99).contains(&v)),
    ];
    for (field, valid) in fields {
        for raw in 0..=u8::MAX {
            let mut reading = bcd_reading();
            *field(&mut reading) = raw;
            let digits = raw >> 4 <= 9 && raw & 0x0F <= 9;
            let number = (raw >> 4) * 10 + (raw & 0x0F);
            let expected = digits && valid(number);
            assert_eq!(decode(&reading).is_ok(), expected, "{reading:?}");
        }
    }
}

/// A simulated chip: its registers, how many status A reads still show
/// an update in progress, and a clock that can tick while being read.
struct Chip {
    registers: [u8; 128],
    updating_for: usize,
    /// After this many register reads, the seconds advance (once).
    tick_after: Option<usize>,
    /// Advance the seconds on every read of the seconds register.
    always_ticking: bool,
    reads: usize,
}

impl Chip {
    fn new() -> Self {
        let mut registers = [0u8; 128];

        let reading = bcd_reading();
        registers[usize::from(SECONDS)] = reading.seconds;
        registers[usize::from(MINUTES)] = reading.minutes;
        registers[usize::from(HOURS)] = reading.hours;
        registers[usize::from(DAY)] = reading.day;
        registers[usize::from(MONTH)] = reading.month;
        registers[usize::from(YEAR)] = reading.year;
        registers[usize::from(CENTURY)] = reading.century;
        registers[usize::from(STATUS_B)] = reading.status_b;

        Self {
            registers,
            updating_for: 0,
            tick_after: None,
            always_ticking: false,
            reads: 0,
        }
    }

    fn read(&mut self, register: u8) -> u8 {
        self.reads += 1;
        if self.tick_after == Some(self.reads) {
            self.registers[usize::from(SECONDS)] += 1;
        }

        if register == STATUS_A {
            if self.updating_for > 0 {
                self.updating_for -= 1;
                return UPDATE_IN_PROGRESS;
            }
            return 0;
        }

        if register == SECONDS && self.always_ticking {
            self.registers[usize::from(SECONDS)] ^= 1;
        }
        self.registers[usize::from(register)]
    }
}

#[test]
fn a_steady_clock_is_read_after_any_update() {
    let mut chip = Chip::new();
    chip.updating_for = 37;

    let reading = read_settled(|register| chip.read(register)).unwrap();

    assert_eq!(reading, bcd_reading());
    // 37 busy polls, then one clear poll, 8 registers, one poll, 8 more.
    assert_eq!(chip.reads, 37 + 1 + 8 + 1 + 8);
}

#[test]
fn a_reading_that_changes_midway_is_taken_again() {
    let mut chip = Chip::new();
    // The seconds advance just before the second reading reads them
    // (read 11: one poll, 8 registers, one poll, then the seconds).
    chip.tick_after = Some(11);

    let reading = read_settled(|register| chip.read(register)).unwrap();
    assert_eq!(reading.seconds, 0x06);
    assert_eq!(decode(&reading).unwrap().1, LEAP_NOON + 1);
}

#[test]
fn a_clock_that_never_settles_or_never_finishes_updating_is_refused() {
    let mut chip = Chip::new();
    chip.always_ticking = true;
    assert_eq!(
        read_settled(|register| chip.read(register)),
        Err(Error::Unsettled)
    );
    // Bounded: every attempt is two polls and two readings.
    assert_eq!(chip.reads, ATTEMPTS * (2 + 2 * 8));

    let mut chip = Chip::new();
    chip.updating_for = usize::MAX;
    assert_eq!(
        read_settled(|register| chip.read(register)),
        Err(Error::Stuck)
    );
    assert_eq!(chip.reads, UPDATE_POLLS);
}

#[test]
fn every_error_has_a_distinct_message() {
    let errors = [
        Error::Stuck,
        Error::Unsettled,
        Error::NotBcd,
        Error::NoCentury,
        Error::BadHour,
        Error::Invalid,
    ];
    let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();

    for (index, message) in messages.iter().enumerate() {
        assert!(!message.is_empty());
        assert!(!messages[..index].contains(message), "{message}");
    }
}
