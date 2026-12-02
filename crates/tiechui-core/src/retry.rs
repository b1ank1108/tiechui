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

impl Default for BoundedRetry {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
        }
    }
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
            || error
                .retry_after
                .is_some_and(|delay| delay > self.max_delay)
            || !matches!(
                error.kind,
                ErrorKind::RateLimit
                    | ErrorKind::Overloaded
                    | ErrorKind::TransientNetwork
                    | ErrorKind::AmbiguousRequest
            )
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
        let overloaded = ProviderError {
            kind: ErrorKind::Overloaded,
            message: "busy".into(),
            retry_after: None,
        };
        assert_eq!(zero.delay(&overloaded, 0), Some(Duration::ZERO));

        let ambiguous = ProviderError {
            kind: ErrorKind::AmbiguousRequest,
            message: "ambiguous".into(),
            retry_after: None,
        };
        assert_eq!(zero.delay(&ambiguous, 0), Some(Duration::from_secs(2)));
    }
}
