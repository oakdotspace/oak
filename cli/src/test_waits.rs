//! Waits that Oak's own tests cut short.

use std::time::Duration;

/// How long to wait when the product waits `wait`.
///
/// That is `wait`, except in Oak's tests, which check that a refused request
/// is retried or a silent one given up on, and shouldn't sit out seconds of
/// it: unit tests wait a tenth as long, and so does a debug build run with
/// `OAK_TEST_FAST_WAITS` set.
pub(crate) fn scaled(wait: Duration) -> Duration {
    let fast =
        cfg!(test) || (cfg!(debug_assertions) && std::env::var_os("OAK_TEST_FAST_WAITS").is_some());
    if fast {
        wait / 10
    } else {
        wait
    }
}

/// [`scaled`], leaving unit tests alone: for deadlines a unit test sets
/// itself.
pub(crate) fn scaled_in_child(wait: Duration) -> Duration {
    if cfg!(test) {
        wait
    } else {
        scaled(wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_tests_wait_a_tenth_as_long() {
        assert_eq!(scaled(Duration::from_secs(2)), Duration::from_millis(200));
        let own = Duration::from_secs(2);
        assert_eq!(scaled_in_child(own), own);
    }
}
