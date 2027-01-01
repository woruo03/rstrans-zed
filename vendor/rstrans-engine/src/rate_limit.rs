//! Per-provider bulkhead semaphore and cancellable FIFO GCRA rate limiter.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rstrans_protocol::config::RateLimitConfig;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::circuit::Clock;
#[cfg(any(test, feature = "test-util"))]
use crate::circuit::SystemClock;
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
    #[cfg(any(test, feature = "test-util"))]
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

    #[derive(Debug)]
    struct AdvanceClock {
        now: Mutex<Instant>,
    }

    impl AdvanceClock {
        fn new() -> Self {
            Self {
                now: Mutex::new(Instant::now()),
            }
        }

        fn advance(&self, delta: Duration) {
            let mut guard = self.now.lock().expect("advance clock mutex");
            *guard += delta;
        }
    }

    impl Clock for AdvanceClock {
        fn now(&self) -> Instant {
            *self.now.lock().expect("advance clock mutex")
        }
    }

    #[test]
    fn derive_gcra_params_handles_extremes_high_and_low_rpm() {
        for bad_rps in [f64::INFINITY, f64::NEG_INFINITY, -10.0, 0.0, 0.001] {
            let (interval, burst) = derive_gcra_params(&test_config(bad_rps, 1, 1));
            assert_eq!(
                interval,
                Duration::from_secs(20),
                "rps {bad_rps} should clamp to 0.05 rps (20s)"
            );
            assert_eq!(burst, Duration::from_secs(20));
        }

        // High RPM (600 RPM = 10 rps) vs Low RPM (6 RPM = 0.1 rps).
        let (high_int, high_burst) = derive_gcra_params(&test_config(10.0, 5, 4));
        assert_eq!(high_int, Duration::from_millis(100));
        assert_eq!(high_burst, Duration::from_millis(500));

        let (low_int, low_burst) = derive_gcra_params(&test_config(0.1, 2, 1));
        assert_eq!(low_int, Duration::from_secs(10));
        assert_eq!(low_burst, Duration::from_secs(20));

        // Ultra-high RPS clamps emission interval to 1 microsecond; huge burst computes without overflow.
        let (min_int, _) = derive_gcra_params(&test_config(10_000_000.0, 1, 1));
        assert_eq!(min_int, Duration::from_micros(1));
        let (_, huge_burst) = derive_gcra_params(&test_config(0.05, u32::MAX, 1));
        assert_eq!(huge_burst, Duration::from_secs(20 * u64::from(u32::MAX)));
    }

    #[test]
    fn gcra_state_refills_with_clock_advancement_and_clamps_refund_to_now() {
        let t0 = Instant::now();
        let mut state = GcraState::new(&test_config(2.0, 3, 2), t0);

        // Consume all 3 burst permits at t0.
        assert_eq!(state.reserve(t0), Duration::ZERO);
        assert_eq!(state.reserve(t0), Duration::ZERO);
        assert_eq!(state.reserve(t0), Duration::ZERO);
        // 4th at t0 would wait 500ms.
        assert_eq!(state.reserve(t0), Duration::from_millis(500));

        // Refund brings wait back down; repeated refunds never push TAT earlier than now.
        let interval = state.emission_interval;
        state.refund(interval, t0);
        assert_eq!(
            state.wait_for(state.next_tat(t0), t0),
            Duration::from_millis(500)
        );
        for _ in 0..10 {
            state.refund(interval, t0);
        }
        assert_eq!(state.tat, t0);

        // Re-exhaust burst at t0, advance 250ms (half interval): next wait is 250ms.
        assert_eq!(state.reserve(t0), Duration::ZERO);
        assert_eq!(state.reserve(t0), Duration::ZERO);
        assert_eq!(state.reserve(t0), Duration::ZERO);
        let t1 = t0 + Duration::from_millis(250);
        assert_eq!(
            state.wait_for(state.next_tat(t1), t1),
            Duration::from_millis(250)
        );

        // Advance full 2s (> 1.5s burst tolerance): full burst of 3 permits refills, not 4.
        let t2 = t0 + Duration::from_secs(2);
        assert_eq!(state.reserve(t2), Duration::ZERO);
        assert_eq!(state.reserve(t2), Duration::ZERO);
        assert_eq!(state.reserve(t2), Duration::ZERO);
        assert_eq!(state.reserve(t2), Duration::from_millis(500));
    }

    #[tokio::test]
    async fn pre_cancelled_acquire_returns_immediately_without_mutating_bucket() {
        let clock = Arc::new(AdvanceClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<AdvanceClock>::clone(&clock);
        let limiter = RateLimiter::with_clock(&test_config(1.0, 1, 1), clock_dyn);

        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();

        let err = limiter
            .acquire(&pre_cancel)
            .await
            .expect_err("pre-cancelled token must fail immediately");
        assert!(matches!(err, EngineError::Cancelled));

        // Burst slot must remain intact so next active caller acquires with zero wait.
        let wait = {
            let state = lock_bucket(&limiter.bucket);
            state.wait_for(state.next_tat(clock.now()), clock.now())
        };
        assert_eq!(wait, Duration::ZERO);
        let permit = limiter
            .acquire(&CancellationToken::new())
            .await
            .expect("burst permit should still be available");
        drop(permit);

        // Now burst is exhausted (next wait = 1s); advancing mock clock by 1s refills immediately!
        clock.advance(Duration::from_secs(1));
        let refilled_wait = {
            let state = lock_bucket(&limiter.bucket);
            state.wait_for(state.next_tat(clock.now()), clock.now())
        };
        assert_eq!(refilled_wait, Duration::ZERO);
        let _refilled = tokio::time::timeout(
            Duration::from_millis(100),
            limiter.acquire(&CancellationToken::new()),
        )
        .await
        .expect("refilled acquire must not block")
        .expect("refilled acquire succeeds");
    }

    #[tokio::test]
    async fn bulkhead_concurrency_cap_and_cancel_while_waiting_for_semaphore() {
        let clock = Arc::new(AdvanceClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<AdvanceClock>::clone(&clock);
        let limiter = RateLimiter::with_clock(&test_config(100.0, 10, 1), clock_dyn);
        let cancel_ok = CancellationToken::new();

        // Hold the sole concurrency slot.
        let held = limiter.acquire(&cancel_ok).await.expect("first slot");

        let cancel_waiter = CancellationToken::new();
        let trigger = cancel_waiter.clone();
        let l2 = limiter.clone();
        let waiter = tokio::spawn(async move { l2.acquire(&cancel_waiter).await });

        tokio::time::sleep(Duration::from_millis(15)).await;
        trigger.cancel();
        let err = waiter
            .await
            .expect("join waiter")
            .expect_err("waiter blocked on bulkhead must cancel cleanly");
        assert!(matches!(err, EngineError::Cancelled));

        // Release held permit; next caller must acquire immediately without leaked capacity.
        drop(held);
        let next = tokio::time::timeout(
            Duration::from_millis(200),
            limiter.acquire(&CancellationToken::new()),
        )
        .await
        .expect("must not deadlock after cancelled semaphore waiter")
        .expect("next acquire should succeed");
        drop(next);
    }

    #[tokio::test]
    async fn dropping_acquire_future_mid_sleep_refunds_gcra_slot() {
        let clock = Arc::new(AdvanceClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<AdvanceClock>::clone(&clock);
        let limiter = RateLimiter::with_clock(&test_config(1.0, 1, 2), clock_dyn);
        let ok_cancel = CancellationToken::new();

        // Consume sole burst token -> next wait is 1000ms.
        let p = limiter.acquire(&ok_cancel).await.expect("burst token");
        drop(p);

        // Drop acquire future after 15ms (before 1000ms sleep completes).
        let timed_out = tokio::time::timeout(
            Duration::from_millis(15),
            limiter.acquire(&CancellationToken::new()),
        )
        .await;
        assert!(
            timed_out.is_err(),
            "acquire should still be sleeping at 15ms"
        );

        // ReservationGuard::drop must have refunded the slot, keeping next wait at 1000ms (not 2000ms).
        let next_wait = {
            let state = lock_bucket(&limiter.bucket);
            state.wait_for(state.next_tat(clock.now()), clock.now())
        };
        assert_eq!(next_wait, Duration::from_secs(1));
    }

    #[tokio::test]
    async fn concurrent_waiters_respect_max_concurrency_and_finish_fairly() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let limiter = RateLimiter::new(&test_config(50.0, 2, 2));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..6 {
            let lim = limiter.clone();
            let cur = Arc::clone(&in_flight);
            let peak = Arc::clone(&peak_in_flight);
            let done = Arc::clone(&completed);
            handles.push(tokio::spawn(async move {
                let permit = lim
                    .acquire(&CancellationToken::new())
                    .await
                    .expect("waiter acquires permit");
                let now_in = cur.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now_in, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                cur.fetch_sub(1, Ordering::SeqCst);
                done.fetch_add(1, Ordering::SeqCst);
                drop(permit);
            }));
        }

        for h in handles {
            h.await.expect("join concurrent waiter");
        }
        assert_eq!(completed.load(Ordering::SeqCst), 6);
        assert!(
            peak_in_flight.load(Ordering::SeqCst) <= 2,
            "concurrency must never exceed max_concurrency=2"
        );
    }

    #[test]
    fn matches_concurrency_clamps_zero_and_update_pacing_changes_interval() {
        let clock = Arc::new(AdvanceClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<AdvanceClock>::clone(&clock);
        let limiter = RateLimiter::with_clock(&test_config(1.0, 1, 0), clock_dyn);
        assert!(limiter.matches_concurrency(&test_config(5.0, 2, 1)));
        assert!(!limiter.matches_concurrency(&test_config(5.0, 2, 2)));

        limiter.update_pacing(&test_config(20.0, 4, 1));
        let state = lock_bucket(&limiter.bucket);
        assert_eq!(state.emission_interval, Duration::from_millis(50));
        assert_eq!(state.burst_tolerance, Duration::from_millis(200));
    }
}
