//! Transmitter polling policy for COM1.

use core::sync::atomic::{AtomicBool, Ordering};

pub(crate) const UART_ABSENT: u8 = 0xff;

const LINE_STATUS_TX_EMPTY: u8 = 1 << 5;
const EMERGENCY_POLL_LIMIT: usize = 65_536;

// The fault path can construct a new COM1 handle between diagnostics.
static EMERGENCY_UART_STUCK: AtomicBool = AtomicBool::new(false);

/// Waits until a working port accepts a byte or the port is absent.
pub(crate) fn ordinary_ready(mut line_status: impl FnMut() -> u8) -> bool {
    loop {
        if let Some(ready) = transmitter_ready(line_status()) {
            return ready;
        }
        core::hint::spin_loop();
    }
}

/// A stalled transmitter gets one read per emergency byte until it recovers.
pub(crate) fn emergency_ready(mut line_status: impl FnMut() -> u8) -> bool {
    let polls = if EMERGENCY_UART_STUCK.load(Ordering::Relaxed) {
        1
    } else {
        EMERGENCY_POLL_LIMIT
    };

    for _ in 0..polls {
        if let Some(ready) = transmitter_ready(line_status()) {
            if ready {
                EMERGENCY_UART_STUCK.store(false, Ordering::Relaxed);
            }
            return ready;
        }
        core::hint::spin_loop();
    }

    EMERGENCY_UART_STUCK.store(true, Ordering::Relaxed);
    false
}

// A floating bus reports both the absent value and the transmitter-ready bit.
fn transmitter_ready(status: u8) -> Option<bool> {
    if status == UART_ABSENT {
        return Some(false);
    }

    (status & LINE_STATUS_TX_EMPTY != 0).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_output_survives_a_slow_transmitter() {
        let delay = EMERGENCY_POLL_LIMIT + 1;
        let mut reads = 0;
        let ready = ordinary_ready(|| {
            reads += 1;
            if reads > delay {
                LINE_STATUS_TX_EMPTY
            } else {
                0
            }
        });

        assert!(ready, "ordinary output discarded the pending byte");
        assert_eq!(reads, delay + 1);
        assert!(!ordinary_ready(|| UART_ABSENT));
    }

    #[test]
    fn emergency_output_remembers_a_stall_and_recovers() {
        fn busy_reads() -> usize {
            let mut reads = 0;
            assert!(!emergency_ready(|| {
                reads += 1;
                0
            }));
            reads
        }

        assert!(!emergency_ready(|| UART_ABSENT));
        assert_eq!(busy_reads(), EMERGENCY_POLL_LIMIT);
        assert_eq!(
            busy_reads(),
            1,
            "the next diagnostic repeated the full budget"
        );
        assert!(emergency_ready(|| LINE_STATUS_TX_EMPTY));
        assert_eq!(busy_reads(), EMERGENCY_POLL_LIMIT);
    }
}
