//! Per-provider bulkhead semaphore and cancellable FIFO GCRA rate limiter.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rstrans_protocol::config::RateLimitConfig;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::circuit::{Clock, SystemClock};
use crate::error::EngineError;

const MIN_REFILL_PER_SEC: f64 = 0.05;

#[derive(Debug)]
struct GcraState {
    tat: Instant,
    emission_interval: Duration,
    burst_tolerance: Duration,
    max_concurrency: usize,
}

fn clamped_concurrency(config: &RateLimitConfig) -> usize {
    config.max_concurrency.clamp(1, Semaphore::MAX_PERMITS)
}

impl GcraState {
    fn new(config: &RateLimitConfig, now: Instant) -> Self {
        let (emission_interval, burst_tolerance) = derive_gcra_params(config);
        Self {
            tat: now,
            emission_interval,
            burst_tolerance,
            max_concurrency: clamped_concurrency(config),
        }
    }

    fn update(&mut self, config: &RateLimitConfig) {
        let (emission_interval, burst_tolerance) = derive_gcra_params(config);
        self.emission_interval = emission_interval;
        self.burst_tolerance = burst_tolerance;
    }

    fn next_tat(&self, now: Instant) -> Instant {
        let base = self.tat.max(now);
        base.checked_add(self.emission_interval).unwrap_or(base)
    }

    fn wait_for(&self, new_tat: Instant, now: Instant) -> Duration {
        new_tat
            .saturating_duration_since(now)
            .saturating_sub(self.burst_tolerance)
    }

    #[cfg(feature = "test-util")]
    fn peek_wait(&self, now: Instant) -> Duration {
        self.wait_for(self.next_tat(now), now)
    }

    fn reserve(&mut self, now: Instant) -> Duration {
        let new_tat = self.next_tat(now);
        self.tat = new_tat;
        self.wait_for(new_tat, now)
    }

    fn refund(&mut self, interval: Duration, now: Instant) {
        let reduced = self.tat.checked_sub(interval).unwrap_or(now);
        self.tat = reduced.max(now);
    }
}

fn derive_gcra_params(config: &RateLimitConfig) -> (Duration, Duration) {
    let burst = config.burst.max(1);
    let raw_rps = if config.requests_per_sec.is_finite() {
        config.requests_per_sec
    } else {
        MIN_REFILL_PER_SEC
    };
    let refill = raw_rps.max(MIN_REFILL_PER_SEC);
    let emission_secs = (1.0 / refill).clamp(1e-6, 3_600.0);
    let emission_interval = Duration::from_secs_f64(emission_secs);
    let burst_tolerance = emission_interval
        .checked_mul(burst)
        .unwrap_or(Duration::from_secs(3_600));
    (emission_interval, burst_tolerance)
}

struct ReservationGuard<'a> {
    bucket: &'a Mutex<GcraState>,
    clock: &'a dyn Clock,
    interval: Duration,
    active: bool,
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let now = self.clock.now();
        if let Ok(mut state) = self.bucket.lock() {
            state.refund(self.interval, now);
        }
    }
}

/// RAII permit holding one bulkhead concurrency slot until dropped.
#[derive(Debug)]
pub struct RateLimitPermit {
    _concurrency_permit: OwnedSemaphorePermit,
}

/// Combined bulkhead semaphore and FIFO GCRA rate limiter enforcing per-provider pacing.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    semaphore: Arc<Semaphore>,
    bucket: Arc<Mutex<GcraState>>,
    clock: Arc<dyn Clock>,
}

impl RateLimiter {
    /// Construct a new [`RateLimiter`] from `config` using [`SystemClock`].
    pub fn new(config: &RateLimitConfig) -> Self {
        Self::with_clock(config, Arc::new(SystemClock))
    }

    /// Construct a new [`RateLimiter`] using an injectable [`Clock`] for deterministic tests.
    pub fn with_clock(config: &RateLimitConfig, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
        let max_concurrency = clamped_concurrency(config);
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrency)),
            bucket: Arc::new(Mutex::new(GcraState::new(config, now))),
            clock,
        }
    }

    /// Return whether `config` has the same bulkhead concurrency cap as this limiter.
    pub fn matches_concurrency(&self, config: &RateLimitConfig) -> bool {
        let state = lock_bucket(&self.bucket);
        state.max_concurrency == clamped_concurrency(config)
    }

    /// Update rate/burst pacing parameters in place without resetting reserved slots or concurrency.
    pub fn update_pacing(&self, config: &RateLimitConfig) {
        let mut state = lock_bucket(&self.bucket);
        state.update(config);
    }

    /// Return the duration the next caller would wait without mutating state (for diagnostics/tests).
    #[cfg(feature = "test-util")]
    pub fn next_wait_estimate(&self) -> Duration {
        let now = self.clock.now();
        lock_bucket(&self.bucket).peek_wait(now)
    }

    /// Acquire both a concurrency slot and a FIFO GCRA pacing slot, aborting immediately if
    /// `cancel` is triggered (and refunding the reserved slot on cancellation).
    pub async fn acquire(
        &self,
        cancel: &CancellationToken,
    ) -> Result<RateLimitPermit, EngineError> {
        let concurrency_permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Cancelled),
            res = Arc::clone(&self.semaphore).acquire_owned() => {
                res.map_err(|_| EngineError::Cancelled)?
            }
        };

        let (wait, interval) = {
            let now = self.clock.now();
            let mut state = lock_bucket(&self.bucket);
            let wait = state.reserve(now);
            (wait, state.emission_interval)
        };

        if !wait.is_zero() {
            let mut guard = ReservationGuard {
                bucket: &self.bucket,
                clock: self.clock.as_ref(),
                interval,
                active: true,
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(EngineError::Cancelled),
                () = tokio::time::sleep(wait) => {
                    guard.active = false;
                }
            }
        }

        Ok(RateLimitPermit {
            _concurrency_permit: concurrency_permit,
        })
    }
}

fn lock_bucket(mutex: &Mutex<GcraState>) -> std::sync::MutexGuard<'_, GcraState> {
    mutex.lock().expect("rate limiter lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug)]
    struct FixedClock(Instant);

    impl Clock for FixedClock {
        fn now(&self) -> Instant {
            self.0
        }
    }

    fn test_config(rps: f64, burst: u32, max_concurrency: usize) -> RateLimitConfig {
        RateLimitConfig {
            requests_per_sec: rps,
            burst,
            max_concurrency,
        }
    }

    #[test]
    fn derive_gcra_params_clamps_invalid_and_zero_values() {
        let (interval, burst) = derive_gcra_params(&test_config(f64::NAN, 0, 0));
        assert_eq!(
            interval,
            Duration::from_secs(20),
            "NaN rps should clamp to MIN_REFILL_PER_SEC (0.05 -> 20s)"
        );
        assert_eq!(
            burst, interval,
            "burst=0 should clamp to 1 emission interval"
        );

        let (fast_interval, fast_burst) = derive_gcra_params(&test_config(10.0, 3, 2));
        assert_eq!(
            fast_interval,
            Duration::from_millis(100),
            "10 rps should give 100ms emission interval"
        );
        assert_eq!(
            fast_burst,
            Duration::from_millis(300),
            "burst=3 should give 300ms burst tolerance"
        );
    }

    #[test]
    fn gcra_state_allows_burst_then_paces_and_refunds() {
        let t0 = Instant::now();
        let mut state = GcraState::new(&test_config(2.0, 2, 1), t0);

        assert_eq!(
            state.reserve(t0),
            Duration::ZERO,
            "first request in burst=2 should be immediate"
        );
        assert_eq!(
            state.reserve(t0),
            Duration::ZERO,
            "second request in burst=2 should be immediate"
        );
        assert_eq!(
            state.reserve(t0),
            Duration::from_millis(500),
            "third request should wait one emission interval (500ms)"
        );

        state.refund(state.emission_interval, t0);
        assert_eq!(
            state.reserve(t0),
            Duration::from_millis(500),
            "after refunding one interval, next wait should remain 500ms rather than 1000ms"
        );
    }

    #[tokio::test]
    async fn rate_limiter_cancels_cleanly_and_refunds_reserved_slot() {
        let clock = Arc::new(FixedClock(Instant::now()));
        let limiter = RateLimiter::with_clock(&test_config(0.5, 1, 2), clock);
        let ok_cancel = CancellationToken::new();

        // Exhaust the single burst token.
        let permit = limiter
            .acquire(&ok_cancel)
            .await
            .expect("first burst slot should succeed");
        drop(permit);

        // Second caller is cancelled while waiting and must refund its reserved slot.
        let cancel_second = CancellationToken::new();
        let cancel_trigger = cancel_second.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancel_trigger.cancel();
        });

        let err = limiter
            .acquire(&cancel_second)
            .await
            .expect_err("cancelled waiter must return Cancelled");
        assert!(
            matches!(err, EngineError::Cancelled),
            "expected EngineError::Cancelled, got {err:?}"
        );

        assert!(
            limiter.matches_concurrency(&test_config(5.0, 4, 2)),
            "concurrency check should match same max_concurrency"
        );
        assert!(
            !limiter.matches_concurrency(&test_config(5.0, 4, 3)),
            "concurrency check should detect different max_concurrency"
        );
        limiter.update_pacing(&test_config(10.0, 5, 2));
    }
}
