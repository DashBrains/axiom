//! Retry policy at the point where firmware may have shut down boot services.

#[derive(Debug, PartialEq, Eq)]
pub enum ExitAttempt<E> {
    Exited,
    StaleKey,
    Failed(E),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExitError<E> {
    /// No call to ExitBootServices took place.
    BeforeExit(E),
    /// A call to ExitBootServices took place. Boot services may be shut down.
    AfterExit(E),
    /// The firmware rejected four consecutive map keys.
    AttemptsExhausted,
}

/// Fetches a fresh map key before each exit attempt. Retries stale keys only.
///
/// # Errors
///
/// Returns when fetching the map fails, the firmware reports a fatal exit
/// error, or the four-attempt limit is reached.
pub fn exit_boot_services<E>(
    mut map_key: impl FnMut() -> Result<usize, E>,
    mut exit: impl FnMut(usize) -> ExitAttempt<E>,
) -> Result<(), ExitError<E>> {
    for attempt in 0..4 {
        let key = map_key().map_err(|error| {
            if attempt == 0 {
                ExitError::BeforeExit(error)
            } else {
                ExitError::AfterExit(error)
            }
        })?;
        match exit(key) {
            ExitAttempt::Exited => return Ok(()),
            ExitAttempt::StaleKey => {}
            ExitAttempt::Failed(error) => return Err(ExitError::AfterExit(error)),
        }
    }

    Err(ExitError::AttemptsExhausted)
}

impl<E: core::fmt::Display> core::fmt::Display for ExitError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BeforeExit(error) => {
                write!(f, "memory map failed before firmware exit ({error})")
            }
            Self::AfterExit(error) => write!(f, "firmware exit failed ({error})"),
            Self::AttemptsExhausted => f.write_str("firmware rejected all four memory map keys"),
        }
    }
}

impl<E: core::fmt::Debug + core::fmt::Display> core::error::Error for ExitError<E> {}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn rereads_the_map_on_each_stale_key_and_stops_after_four_attempts() {
        for success in [1, 2, 4, 5] {
            let calls = Cell::new(0);
            let result = exit_boot_services(
                || {
                    calls.set(calls.get() + 1);
                    Ok::<_, ()>(calls.get())
                },
                |key| {
                    assert_eq!(key, calls.get());
                    if key == success {
                        ExitAttempt::Exited
                    } else {
                        ExitAttempt::StaleKey
                    }
                },
            );
            if success <= 4 {
                assert_eq!(result, Ok(()));
                assert_eq!(calls.get(), success);
            } else {
                assert_eq!(result, Err(ExitError::AttemptsExhausted));
                assert_eq!(calls.get(), 4);
            }
        }
    }

    #[test]
    fn distinguishes_map_failure_before_and_after_the_first_exit() {
        assert_eq!(
            exit_boot_services(|| Err("map full"), |_| panic!("called exit without a map")),
            Err(ExitError::BeforeExit("map full")),
        );

        let read = Cell::new(false);
        assert_eq!(
            exit_boot_services(
                || if read.replace(true) {
                    Err("map full")
                } else {
                    Ok(7)
                },
                |key| {
                    assert_eq!(key, 7);
                    ExitAttempt::StaleKey
                },
            ),
            Err(ExitError::AfterExit("map full")),
        );
    }

    #[test]
    fn does_not_retry_fatal_exit_error() {
        let read = Cell::new(false);
        assert_eq!(
            exit_boot_services(
                || {
                    assert!(!read.replace(true));
                    Ok(7)
                },
                |_| ExitAttempt::Failed("device error"),
            ),
            Err(ExitError::AfterExit("device error")),
        );
    }

    #[test]
    fn does_not_retry_a_fatal_exit_error_after_a_stale_key() {
        let reads = Cell::new(0);
        let result = exit_boot_services(
            || {
                let count = reads.get() + 1;
                reads.set(count);
                Ok(count)
            },
            |key| match key {
                1 => ExitAttempt::StaleKey,
                2 => ExitAttempt::Failed("device error"),
                _ => panic!("retried after a fatal exit error"),
            },
        );
        assert_eq!(result, Err(ExitError::AfterExit("device error")));
        assert_eq!(reads.get(), 2);
    }
}
