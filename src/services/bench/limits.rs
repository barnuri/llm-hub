use std::time::Duration;

const REQUEST_TIMEOUT_S: u64 = 300;
const HARNESS_TIMEOUT_S: u64 = 900;
const CONCURRENCY: usize = 4;

/// Defines upper bounds for one benchmark run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Limits {
    pub request_timeout: Duration,
    pub harness_timeout: Duration,
    pub concurrency: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(REQUEST_TIMEOUT_S),
            harness_timeout: Duration::from_secs(HARNESS_TIMEOUT_S),
            concurrency: CONCURRENCY,
        }
    }
}

impl Limits {
    /// Lowers limits to the requested values without exceeding built-in caps.
    #[must_use]
    pub const fn clamp(requested: Self) -> Self {
        Self {
            request_timeout: min_duration(
                requested.request_timeout,
                Duration::from_secs(REQUEST_TIMEOUT_S),
            ),
            harness_timeout: min_duration(
                requested.harness_timeout,
                Duration::from_secs(HARNESS_TIMEOUT_S),
            ),
            concurrency: min_usize(requested.concurrency, CONCURRENCY),
        }
    }
}

const fn min_duration(left: Duration, right: Duration) -> Duration {
    if left.as_secs() < right.as_secs() {
        left
    } else {
        right
    }
}

const fn min_usize(left: usize, right: usize) -> usize {
    if left < right { left } else { right }
}

#[cfg(test)]
mod tests {
    use super::Limits;
    use std::time::Duration;

    #[test]
    fn defaults__use_the_built_in_caps() {
        let limits = Limits::default();

        assert_eq!(limits.request_timeout, Duration::from_secs(300));
        assert_eq!(limits.harness_timeout, Duration::from_secs(900));
        assert_eq!(limits.concurrency, 4);
    }

    #[test]
    fn clamp__lowers_each_requested_limit() {
        let limits = Limits::clamp(Limits {
            request_timeout: Duration::from_secs(12),
            harness_timeout: Duration::from_secs(45),
            concurrency: 2,
        });

        assert_eq!(limits.request_timeout, Duration::from_secs(12));
        assert_eq!(limits.harness_timeout, Duration::from_secs(45));
        assert_eq!(limits.concurrency, 2);
    }

    #[test]
    fn clamp__does_not_raise_limits_above_the_caps() {
        let limits = Limits::clamp(Limits {
            request_timeout: Duration::from_secs(301),
            harness_timeout: Duration::from_secs(901),
            concurrency: 5,
        });

        assert_eq!(limits, Limits::default());
    }
}
