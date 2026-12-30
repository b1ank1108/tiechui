use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tiechui_providers::{ErrorKind, ProviderError};

/// `retries` counts attempts already consumed by this model request, not the turn.
pub trait RetryPolicy: Send + Sync {
    fn delay(&self, error: &ProviderError, retries: u32) -> Option<Duration>;
    fn max_retries(&self) -> Option<u32> {
        None
    }
}

pub struct BoundedRetry {
    pub max_retries: u32,
    pub initial_delay: Duration,
    pub max_delay: Duration,
}

impl BoundedRetry {
    /// Upper bound for server-directed `Retry-After` / rate-limit reset delays
    /// when `max_delay` is smaller than this cap.
    pub const MAX_SERVER_RETRY_AFTER: Duration = Duration::from_secs(120);

    pub fn max_server_retry_after(&self) -> Duration {
        self.max_delay.max(Self::MAX_SERVER_RETRY_AFTER)
    }
}

impl Default for BoundedRetry {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
        }
    }
}

pub(crate) fn is_retryable_error(error: &ProviderError) -> bool {
    !error.is_terminal_rejection()
        && error.should_retry != Some(false)
        && matches!(
            error.kind,
            ErrorKind::RateLimit
                | ErrorKind::Overloaded
                | ErrorKind::TransientNetwork
                | ErrorKind::AmbiguousRequest
        )
}

fn equal_jitter(base: Duration, sample: u64) -> Duration {
    let total_nanos = base.as_nanos();
    if total_nanos == 0 {
        return Duration::ZERO;
    }
    let half = total_nanos / 2;
    let span = total_nanos - half;
    let max_sample = u128::from(u64::MAX);
    let sample = u128::from(sample);
    let extra = (span / max_sample) * sample + ((span % max_sample) * sample) / max_sample;
    let nanos = half + extra;
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}

fn jitter_sample() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    RandomState::new().hash_one(COUNTER.fetch_add(1, Ordering::Relaxed))
}

impl RetryPolicy for BoundedRetry {
    fn max_retries(&self) -> Option<u32> {
        Some(self.max_retries)
    }
    fn delay(&self, error: &ProviderError, retries: u32) -> Option<Duration> {
        if retries >= self.max_retries
            || !is_retryable_error(error)
            || error
                .retry_after
                .is_some_and(|delay| delay > self.max_server_retry_after())
        {
            return None;
        }
        if error.kind == ErrorKind::AmbiguousRequest {
            return Some(Duration::from_secs(2).max(error.retry_after.unwrap_or_default()));
        }
        let base = self
            .initial_delay
            .saturating_mul(2u32.saturating_pow(retries))
            .min(self.max_delay);
        let jittered = equal_jitter(base, jitter_sample());
        Some(jittered.max(error.retry_after.unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_jitter_maps_boundaries_zero_and_max_without_overflow() {
        assert_eq!(equal_jitter(Duration::ZERO, 0), Duration::ZERO);
        assert_eq!(equal_jitter(Duration::ZERO, u64::MAX), Duration::ZERO);

        let base = Duration::from_secs(4);
        assert_eq!(equal_jitter(base, 0), Duration::from_secs(2));
        assert_eq!(equal_jitter(base, u64::MAX), Duration::from_secs(4));
        let mid = equal_jitter(base, u64::MAX / 2);
        assert!(mid >= Duration::from_millis(2999) && mid <= Duration::from_millis(3001));

        let odd = Duration::from_secs(5);
        assert_eq!(equal_jitter(odd, 0), Duration::from_millis(2500));
        assert_eq!(equal_jitter(odd, u64::MAX), Duration::from_secs(5));

        let max_low = equal_jitter(Duration::MAX, 0);
        let max_high = equal_jitter(Duration::MAX, u64::MAX);
        assert_eq!(max_high, Duration::MAX);
        assert!(max_low <= max_high);
    }

    #[test]
    fn bounded_retry_preserves_zero_delay_and_ambiguous_floor() {
        let zero = BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::from_secs(10),
        };
        let overloaded = ProviderError::new(ErrorKind::Overloaded, "busy");
        assert_eq!(zero.delay(&overloaded, 0), Some(Duration::ZERO));

        let ambiguous = ProviderError::new(ErrorKind::AmbiguousRequest, "ambiguous");
        assert_eq!(zero.delay(&ambiguous, 0), Some(Duration::from_secs(2)));
    }

    #[test]
    fn bounded_retry_decouples_exponential_cap_from_server_retry_after_cap() {
        let default_retry = BoundedRetry {
            max_retries: 12,
            ..BoundedRetry::default()
        };
        let overloaded = ProviderError::new(ErrorKind::Overloaded, "busy");
        assert!(default_retry.delay(&overloaded, 10).unwrap() <= Duration::from_secs(60));

        let mut rate_limit = ProviderError::new(ErrorKind::RateLimit, "slow down");
        rate_limit.retry_after = Some(Duration::from_secs(90));
        assert_eq!(
            default_retry.delay(&rate_limit, 0),
            Some(Duration::from_secs(90))
        );
        rate_limit.retry_after = Some(Duration::from_secs(120));
        assert_eq!(
            default_retry.delay(&rate_limit, 0),
            Some(Duration::from_secs(120))
        );
        rate_limit.retry_after = Some(Duration::from_millis(120_001));
        assert_eq!(default_retry.delay(&rate_limit, 0), None);

        let small_cap = BoundedRetry {
            max_retries: 4,
            initial_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(5),
        };
        assert!(small_cap.delay(&overloaded, 3).unwrap() <= Duration::from_secs(5));
        rate_limit.retry_after = Some(Duration::from_secs(30));
        assert_eq!(
            small_cap.delay(&rate_limit, 0),
            Some(Duration::from_secs(30))
        );
        rate_limit.retry_after = Some(Duration::from_secs(121));
        assert_eq!(small_cap.delay(&rate_limit, 0), None);

        let large_cap = BoundedRetry {
            max_retries: 4,
            initial_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(180),
        };
        rate_limit.retry_after = Some(Duration::from_secs(150));
        assert_eq!(
            large_cap.delay(&rate_limit, 0),
            Some(Duration::from_secs(150))
        );
        rate_limit.retry_after = Some(Duration::from_secs(181));
        assert_eq!(large_cap.delay(&rate_limit, 0), None);
    }

    #[test]
    fn bounded_retry_stops_immediately_when_should_retry_is_false() {
        let retry = BoundedRetry::default();
        for kind in [
            ErrorKind::RateLimit,
            ErrorKind::Overloaded,
            ErrorKind::TransientNetwork,
            ErrorKind::AmbiguousRequest,
        ] {
            let mut denied = ProviderError::new(kind, "do not retry").with_should_retry(false);
            denied.retry_after = Some(Duration::from_secs(1));
            assert_eq!(retry.delay(&denied, 0), None, "{kind:?}");

            let allowed = ProviderError::new(kind, "may retry").with_should_retry(true);
            assert!(retry.delay(&allowed, 0).is_some(), "{kind:?}");
        }
        for kind in [
            ErrorKind::Auth,
            ErrorKind::InvalidRequest,
            ErrorKind::ContextOverflow,
            ErrorKind::Cancelled,
        ] {
            let forced = ProviderError::new(kind, "non retryable").with_should_retry(true);
            assert_eq!(retry.delay(&forced, 0), None, "{kind:?}");
        }
    }
}
