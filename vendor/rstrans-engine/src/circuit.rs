//! Three-state circuit breaker with exponential backoff, jitter, `Retry-After`,
//! single-probe `HalfOpen` gating, and RAII `ProbeGuard`.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rstrans_protocol::config::CircuitBreakerConfig;
use rstrans_protocol::types::CircuitBreakerStateKind;

pub use crate::error::TripReason;
use crate::error::ceil_secs;

/// Injectable monotonic clock abstraction enabling deterministic unit tests.
pub trait Clock: Send + Sync + fmt::Debug {
    /// Return the current monotonic instant.
    fn now(&self) -> Instant;
}

/// Default wall-monotonic clock backed by [`Instant::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Whether a provider slot is enabled in configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderEnabled {
    /// Provider participates in routing.
    Enabled,
    /// Provider is disabled in configuration.
    Disabled,
}

impl ProviderEnabled {
    /// Convert to protocol boolean field.
    pub fn as_flag(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl From<bool> for ProviderEnabled {
    fn from(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// Outcome of a circuit breaker state-mutating method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// The breaker transitioned to a new state kind.
    Changed(CircuitBreakerStateKind),
    /// The breaker stayed in the same state kind.
    Unchanged,
}

/// Typed 3-state circuit breaker machine.
#[derive(Debug, Clone)]
enum CircuitState {
    /// Normal operation; requests pass through.
    Closed {
        /// Consecutive transient failures observed so far.
        consecutive_failures: u32,
    },
    /// Cooling down after a trip; requests fail fast until `cooldown` elapses.
    Open {
        /// Instant when the circuit entered `Open`.
        opened_at: Instant,
        /// Duration of the current cooldown period.
        cooldown: Duration,
        /// Total consecutive trips without a successful probe.
        consecutive_trips: u32,
        /// Reason that triggered this open state.
        reason: TripReason,
    },
    /// Cooldown elapsed; allows strictly one probe request at a time.
    HalfOpen {
        /// Whether a probe request is currently in flight.
        probe_in_flight: bool,
        /// Total consecutive trips inherited from `Open`.
        consecutive_trips: u32,
        /// Reason that triggered the preceding `Open` state.
        reason: TripReason,
    },
}

impl CircuitState {
    /// Return the protocol-facing state kind enum.
    fn kind(&self) -> CircuitBreakerStateKind {
        match self {
            Self::Closed { .. } => CircuitBreakerStateKind::Closed,
            Self::Open { .. } => CircuitBreakerStateKind::Open,
            Self::HalfOpen { .. } => CircuitBreakerStateKind::HalfOpen,
        }
    }
}

#[derive(Debug)]
struct CircuitInner {
    state: CircuitState,
    config: CircuitBreakerConfig,
    clock: Arc<dyn Clock>,
    epoch: u64,
    probe_token: u64,
    last_error: Option<String>,
}

impl CircuitInner {
    fn compute_cooldown(
        &self,
        reason: TripReason,
        prior_trips: u32,
        retry_after: Option<Duration>,
    ) -> Duration {
        let base_secs = match reason {
            TripReason::CaptchaDetected => self.config.captcha_base_cooldown_secs,
            TripReason::RateLimited429
            | TripReason::QuotaForbidden403
            | TripReason::ConsecutiveFailures => self.config.base_cooldown_secs,
        };
        let max_secs = self.config.max_cooldown_secs.max(1);
        let shift = prior_trips.min(30);
        let multiplier = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        let exp_secs = base_secs.saturating_mul(multiplier).min(max_secs);

        // Apply symmetric jitter ±jitter_ratio around the computed backoff.
        let jitter_ratio = self.config.jitter_ratio.clamp(0.0, 0.5);
        let computed = if jitter_ratio > 0.0 {
            let unit = random_unit_signed();
            let base_f64 = u64_to_f64_lossy(exp_secs);
            let jittered = (base_f64 * unit.mul_add(jitter_ratio, 1.0)).round();
            let max_f64 = u64_to_f64_lossy(max_secs);
            let clamped = jittered.clamp(1.0, max_f64);
            Duration::try_from_secs_f64(clamped).unwrap_or_else(|_| Duration::from_secs(max_secs))
        } else {
            Duration::from_secs(exp_secs.max(1))
        };

        // Honor server Retry-After: take max(computed, retry_after), capped at max_cooldown_secs.
        let max_duration = Duration::from_secs(max_secs);
        match retry_after {
            Some(ra) => computed.max(ra).min(max_duration),
            None => computed.min(max_duration),
        }
    }

    fn apply_success(&mut self) -> Transition {
        let prev = self.state.kind();
        if prev != CircuitBreakerStateKind::Closed {
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.probe_token = self.probe_token.wrapping_add(1);
        self.state = CircuitState::Closed {
            consecutive_failures: 0,
        };
        self.last_error = None;
        if prev == CircuitBreakerStateKind::Closed {
            Transition::Unchanged
        } else {
            Transition::Changed(CircuitBreakerStateKind::Closed)
        }
    }

    fn apply_failure(
        &mut self,
        reason: TripReason,
        retry_after: Option<Duration>,
        error_msg: Option<String>,
        expected_epoch: Option<u64>,
    ) -> Transition {
        // Ignore failures originating from a request started before the breaker tripped or reset.
        if let Some(ep) = expected_epoch
            && ep != self.epoch
        {
            return Transition::Unchanged;
        }

        if let Some(msg) = error_msg {
            self.last_error = Some(msg);
        }

        let prev = self.state.kind();
        self.probe_token = self.probe_token.wrapping_add(1);

        let now = self.clock.now();
        let next_state = match &self.state {
            CircuitState::Closed {
                consecutive_failures,
            } => {
                if reason.trips_immediately() {
                    self.epoch = self.epoch.wrapping_add(1);
                    let cooldown = self.compute_cooldown(reason, 0, retry_after);
                    CircuitState::Open {
                        opened_at: now,
                        cooldown,
                        consecutive_trips: 1,
                        reason,
                    }
                } else {
                    let next_failures = consecutive_failures.saturating_add(1);
                    let threshold = self.config.failure_threshold.max(1);
                    if next_failures >= threshold {
                        self.epoch = self.epoch.wrapping_add(1);
                        let cooldown = self.compute_cooldown(reason, 0, retry_after);
                        CircuitState::Open {
                            opened_at: now,
                            cooldown,
                            consecutive_trips: 1,
                            reason,
                        }
                    } else {
                        CircuitState::Closed {
                            consecutive_failures: next_failures,
                        }
                    }
                }
            }
            CircuitState::Open {
                consecutive_trips, ..
            } => {
                // Explicit failure while already open extends the cooldown window.
                self.epoch = self.epoch.wrapping_add(1);
                let cooldown = self.compute_cooldown(reason, *consecutive_trips, retry_after);
                CircuitState::Open {
                    opened_at: now,
                    cooldown,
                    consecutive_trips: consecutive_trips.saturating_add(1),
                    reason,
                }
            }
            CircuitState::HalfOpen {
                consecutive_trips, ..
            } => {
                // Any failure during a HalfOpen probe immediately trips back to Open.
                self.epoch = self.epoch.wrapping_add(1);
                let cooldown = self.compute_cooldown(reason, *consecutive_trips, retry_after);
                CircuitState::Open {
                    opened_at: now,
                    cooldown,
                    consecutive_trips: consecutive_trips.saturating_add(1),
                    reason,
                }
            }
        };

        let next_kind = next_state.kind();
        self.state = next_state;
        if prev == next_kind {
            Transition::Unchanged
        } else {
            Transition::Changed(next_kind)
        }
    }

    fn remaining_open_secs(&self) -> Option<u64> {
        match &self.state {
            CircuitState::Open {
                opened_at,
                cooldown,
                ..
            } => {
                let elapsed = self.clock.now().saturating_duration_since(*opened_at);
                if elapsed < *cooldown {
                    let rem = cooldown.saturating_sub(elapsed);
                    let secs = ceil_secs(rem).max(1);
                    Some(secs)
                } else {
                    None
                }
            }
            CircuitState::Closed { .. } | CircuitState::HalfOpen { .. } => None,
        }
    }
}

/// Permit returned by [`CircuitBreaker::acquire`].
#[derive(Debug)]
pub enum AcquirePermit {
    /// Breaker is `Closed`; carries the acquisition `epoch` so stale failures never re-escalate.
    Normal {
        /// Breaker epoch captured when this permit was issued.
        epoch: u64,
    },
    /// Breaker is `HalfOpen`; this caller owns the exclusive probe slot.
    Probe(ProbeGuard),
}

impl AcquirePermit {
    /// Record a successful call, consuming this permit so any `ProbeGuard` is cleanly resolved.
    pub fn record_success(self, breaker: &CircuitBreaker) -> Transition {
        match self {
            Self::Normal { epoch } => breaker.record_success_with_epoch(epoch),
            Self::Probe(guard) => guard.record_success(),
        }
    }

    /// Record a failed call, consuming this permit so any `ProbeGuard` is cleanly resolved.
    pub fn record_failure(
        self,
        breaker: &CircuitBreaker,
        reason: TripReason,
        retry_after: Option<Duration>,
        error_msg: Option<String>,
    ) -> Transition {
        match self {
            Self::Normal { epoch } => {
                breaker.record_failure_inner(reason, retry_after, error_msg, Some(epoch))
            }
            Self::Probe(guard) => guard.record_failure(reason, retry_after, error_msg),
        }
    }
}

/// RAII guard for the single in-flight `HalfOpen` probe.
///
/// If dropped without calling [`ProbeGuard::record_success`] or [`ProbeGuard::record_failure`]
/// (or without the owning breaker advancing its `probe_token`), `Drop` atomically resets
/// `probe_in_flight = false` so the circuit breaker can never deadlock in `HalfOpen`.
#[derive(Debug)]
pub struct ProbeGuard {
    inner: Arc<Mutex<CircuitInner>>,
    token: u64,
    resolved: bool,
}

impl ProbeGuard {
    /// Resolve this probe as successful, transitioning the breaker to `Closed`.
    ///
    /// Returns [`Transition::Unchanged`] if the breaker has already transitioned or been reset.
    pub fn record_success(mut self) -> Transition {
        self.resolved = true;
        let mut inner = lock_circuit(&self.inner);
        if inner.probe_token != self.token {
            return Transition::Unchanged;
        }
        inner.apply_success()
    }

    /// Resolve this probe as failed, immediately tripping the breaker back to `Open`.
    ///
    /// Returns [`Transition::Unchanged`] if the breaker has already transitioned or been reset.
    pub fn record_failure(
        mut self,
        reason: TripReason,
        retry_after: Option<Duration>,
        error_msg: Option<String>,
    ) -> Transition {
        self.resolved = true;
        let mut inner = lock_circuit(&self.inner);
        if inner.probe_token != self.token {
            return Transition::Unchanged;
        }
        inner.apply_failure(reason, retry_after, error_msg, None)
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.resolved {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            if inner.probe_token != self.token {
                return;
            }
            if let CircuitState::HalfOpen {
                probe_in_flight, ..
            } = &mut inner.state
            {
                *probe_in_flight = false;
            }
        }
    }
}

/// Thread-safe 3-state circuit breaker for a single provider instance.
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    inner: Arc<Mutex<CircuitInner>>,
}

impl CircuitBreaker {
    /// Create a new breaker using an injectable [`Clock`].
    pub fn with_clock(config: CircuitBreakerConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CircuitInner {
                state: CircuitState::Closed {
                    consecutive_failures: 0,
                },
                config,
                clock,
                epoch: 0,
                probe_token: 0,
                last_error: None,
            })),
        }
    }

    /// Attempt to acquire permission to call the provider.
    ///
    /// Returns `Err(retry_after_secs)` when `Open` (still cooling down) or when `HalfOpen`
    /// already has a probe request in flight.
    pub fn acquire(&self) -> Result<AcquirePermit, u64> {
        let mut inner = lock_circuit(&self.inner);
        let now = inner.clock.now();

        match inner.state {
            CircuitState::Closed { .. } => Ok(AcquirePermit::Normal { epoch: inner.epoch }),
            CircuitState::Open {
                opened_at,
                cooldown,
                consecutive_trips,
                reason,
            } => {
                let elapsed = now.saturating_duration_since(opened_at);
                if elapsed < cooldown {
                    let rem = cooldown.saturating_sub(elapsed);
                    Err(ceil_secs(rem).max(1))
                } else {
                    inner.probe_token = inner.probe_token.wrapping_add(1);
                    let token = inner.probe_token;
                    inner.state = CircuitState::HalfOpen {
                        probe_in_flight: true,
                        consecutive_trips,
                        reason,
                    };
                    Ok(AcquirePermit::Probe(ProbeGuard {
                        inner: Arc::clone(&self.inner),
                        token,
                        resolved: false,
                    }))
                }
            }
            CircuitState::HalfOpen {
                probe_in_flight,
                consecutive_trips,
                reason,
            } => {
                if probe_in_flight {
                    Err(1)
                } else {
                    inner.probe_token = inner.probe_token.wrapping_add(1);
                    let token = inner.probe_token;
                    inner.state = CircuitState::HalfOpen {
                        probe_in_flight: true,
                        consecutive_trips,
                        reason,
                    };
                    Ok(AcquirePermit::Probe(ProbeGuard {
                        inner: Arc::clone(&self.inner),
                        token,
                        resolved: false,
                    }))
                }
            }
        }
    }

    fn record_success_with_epoch(&self, epoch: u64) -> Transition {
        let mut inner = lock_circuit(&self.inner);
        if inner.epoch != epoch {
            return Transition::Unchanged;
        }
        inner.apply_success()
    }

    /// Record a failed call with the classified [`TripReason`] and optional `Retry-After`.
    pub fn record_failure(&self, reason: TripReason, retry_after: Option<Duration>) -> Transition {
        self.record_failure_inner(reason, retry_after, None, None)
    }

    fn record_failure_inner(
        &self,
        reason: TripReason,
        retry_after: Option<Duration>,
        error_msg: Option<String>,
        expected_epoch: Option<u64>,
    ) -> Transition {
        let mut inner = lock_circuit(&self.inner);
        inner.apply_failure(reason, retry_after, error_msg, expected_epoch)
    }

    /// Reset the breaker to a clean `Closed` state.
    ///
    /// Returns [`Transition::Changed`] when the breaker state, failure count, or last error
    /// was cleared so callers emit a single fresh status snapshot.
    pub fn reset(&self) -> Transition {
        let mut inner = lock_circuit(&self.inner);
        let had_metadata = inner.last_error.is_some()
            || matches!(
                inner.state,
                CircuitState::Closed {
                    consecutive_failures
                } if consecutive_failures > 0
            );
        let transition = inner.apply_success();
        // Always bump epoch on explicit reset so stale pre-reset permits are ignored.
        if transition == Transition::Unchanged {
            inner.epoch = inner.epoch.wrapping_add(1);
        }
        if transition == Transition::Unchanged && had_metadata {
            Transition::Changed(CircuitBreakerStateKind::Closed)
        } else {
            transition
        }
    }

    /// Update the breaker's threshold/cooldown configuration in place without losing state.
    pub fn update_config(&self, config: CircuitBreakerConfig) {
        let mut inner = lock_circuit(&self.inner);
        inner.config = config;
    }

    /// Return the current state kind.
    #[cfg(feature = "test-util")]
    pub fn state_kind(&self) -> CircuitBreakerStateKind {
        let inner = lock_circuit(&self.inner);
        inner.state.kind()
    }

    /// Return the current consecutive trip count.
    #[cfg(feature = "test-util")]
    pub fn consecutive_trips(&self) -> u32 {
        let inner = lock_circuit(&self.inner);
        match &inner.state {
            CircuitState::Closed { .. } => 0,
            CircuitState::Open {
                consecutive_trips, ..
            }
            | CircuitState::HalfOpen {
                consecutive_trips, ..
            } => *consecutive_trips,
        }
    }

    /// Return seconds remaining until the next probe attempt if currently cooling down
    /// or while a `HalfOpen` probe is in flight.
    pub fn retry_after_secs(&self) -> Option<u64> {
        let inner = lock_circuit(&self.inner);
        if matches!(
            inner.state,
            CircuitState::HalfOpen {
                probe_in_flight: true,
                ..
            }
        ) {
            return Some(1);
        }
        inner.remaining_open_secs()
    }
}

/// Parse an HTTP `Retry-After` header value as either integer delay-seconds or an
/// RFC 9110 HTTP-date (IMF-fixdate, RFC 850, or asctime).
///
/// Negative, zero, past, empty, or unparseable values return `None`.
pub fn parse_retry_after(header_value: &str) -> Option<Duration> {
    parse_retry_after_at(header_value, SystemTime::now())
}

/// Parse `Retry-After` relative to an explicit `now` timestamp (useful for deterministic tests).
pub fn parse_retry_after_at(header_value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return (secs > 0).then(|| Duration::from_secs(secs));
    }
    let target = parse_http_date(trimmed)?;
    let delta = target.duration_since(now).ok()?;
    let secs = ceil_secs(delta);
    (secs > 0).then(|| Duration::from_secs(secs))
}

fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let mut parts = [""; 6];
    let mut count = 0usize;
    for tok in raw.split_whitespace() {
        if count == parts.len() {
            return None;
        }
        parts[count] = tok;
        count += 1;
    }

    let (day_str, month_str, year_str, time_str) = match &parts[..count] {
        // IMF-fixdate: "Wed, 21 Oct 2015 07:28:00 GMT"
        [_wkday, day, month, year, time, tz] if tz.eq_ignore_ascii_case("GMT") => {
            (*day, *month, *year, *time)
        }
        // RFC 850: "Sunday, 06-Nov-94 08:49:37 GMT"
        [_wkday, date, time, tz] if tz.eq_ignore_ascii_case("GMT") => {
            let mut segs = date.split('-');
            let day = segs.next()?;
            let month = segs.next()?;
            let year = segs.next()?;
            if segs.next().is_some() {
                return None;
            }
            (day, month, year, *time)
        }
        // ANSI C asctime: "Sun Nov  6 08:49:37 1994"
        [_wkday, month, day, time, year] => (*day, *month, *year, *time),
        _ => return None,
    };

    let day = parse_ascii_u32(day_str)?;
    let month = parse_month_abbrev(month_str)?;
    let raw_year = parse_ascii_i64(year_str)?;
    let year = if year_str.len() == 2 {
        if raw_year < 70 {
            2000 + raw_year
        } else {
            1900 + raw_year
        }
    } else {
        raw_year
    };
    if !(1970..=9999).contains(&year) {
        return None;
    }

    let mut t = time_str.split(':');
    let hour = parse_ascii_u64(t.next()?)?;
    let minute = parse_ascii_u64(t.next()?)?;
    let second = parse_ascii_u64(t.next()?)?;
    if t.next().is_some() || !(1..=31).contains(&day) || hour >= 24 || minute >= 60 || second >= 60
    {
        return None;
    }

    let max_day = days_in_month(year, month);
    if day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    UNIX_EPOCH.checked_add(Duration::from_secs(total_secs))
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn parse_ascii_u32(s: &str) -> Option<u32> {
    is_ascii_digits(s).then(|| s.parse::<u32>().ok()).flatten()
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    is_ascii_digits(s).then(|| s.parse::<u64>().ok()).flatten()
}

fn parse_ascii_i64(s: &str) -> Option<i64> {
    is_ascii_digits(s).then(|| s.parse::<i64>().ok()).flatten()
}

fn parse_month_abbrev(s: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|m| s.eq_ignore_ascii_case(m))
        .and_then(|idx| u32::try_from(idx + 1).ok())
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days inverse returning days since 1970-01-01 (rejects pre-epoch).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<u64> {
    let m = i64::from(month);
    let d = i64::from(day);
    let y = if m <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).ok()
}

fn lock_circuit<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("circuit breaker lock poisoned")
}

/// Convert `u64` to `f64` using lossless 32-bit halves to satisfy `as_conversions`.
fn u64_to_f64_lossy(value: u64) -> f64 {
    let high = u32::try_from(value >> 32).unwrap_or(u32::MAX);
    let low = u32::try_from(value & 0xFFFF_FFFF).unwrap_or(u32::MAX);
    f64::from(high).mul_add(4_294_967_296.0, f64::from(low))
}

/// Generate a uniform value in `[-1.0, 1.0]` for jitter calculation.
fn random_unit_signed() -> f64 {
    let raw: u32 = rand::random();
    let normalized = f64::from(raw) / f64::from(u32::MAX);
    normalized.mul_add(2.0, -1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct TestClock {
        now: Mutex<Instant>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: Mutex::new(Instant::now()),
            }
        }

        fn advance(&self, delta: Duration) {
            let mut guard = self.now.lock().expect("test clock mutex");
            *guard += delta;
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Instant {
            *self.now.lock().expect("test clock mutex")
        }
    }

    fn cb_config(
        base_cooldown_secs: u64,
        captcha_base_cooldown_secs: u64,
        max_cooldown_secs: u64,
        failure_threshold: u32,
        jitter_ratio: f64,
    ) -> CircuitBreakerConfig {
        CircuitBreakerConfig {
            base_cooldown_secs,
            captcha_base_cooldown_secs,
            max_cooldown_secs,
            failure_threshold,
            jitter_ratio,
        }
    }

    fn current_kind(cb: &CircuitBreaker) -> CircuitBreakerStateKind {
        lock_circuit(&cb.inner).state.kind()
    }

    fn current_trips(cb: &CircuitBreaker) -> u32 {
        match &lock_circuit(&cb.inner).state {
            CircuitState::Closed { .. } => 0,
            CircuitState::Open {
                consecutive_trips, ..
            }
            | CircuitState::HalfOpen {
                consecutive_trips, ..
            } => *consecutive_trips,
        }
    }

    fn current_last_error(cb: &CircuitBreaker) -> Option<String> {
        lock_circuit(&cb.inner).last_error.clone()
    }

    #[test]
    fn closed_to_open_to_half_open_to_closed_full_lifecycle() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb = CircuitBreaker::with_clock(cb_config(20, 60, 200, 3, 0.0), clock_dyn);

        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Closed);
        assert_eq!(cb.retry_after_secs(), None);

        let permit = cb.acquire().expect("Closed must issue Normal permit");
        assert!(matches!(permit, AcquirePermit::Normal { epoch: 0 }));
        let tr = permit.record_failure(
            &cb,
            TripReason::RateLimited429,
            None,
            Some("429 hit".to_owned()),
        );
        assert_eq!(tr, Transition::Changed(CircuitBreakerStateKind::Open));
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Open);
        assert_eq!(current_trips(&cb), 1);
        assert_eq!(cb.retry_after_secs(), Some(20));
        assert_eq!(current_last_error(&cb).as_deref(), Some("429 hit"));

        assert_eq!(cb.acquire().expect_err("Open rejects calls"), 20);

        clock.advance(Duration::from_millis(19_500));
        assert_eq!(cb.acquire().expect_err("sub-second remaining rounds up"), 1);

        clock.advance(Duration::from_millis(500));
        assert_eq!(cb.retry_after_secs(), None);
        let probe = cb
            .acquire()
            .expect("elapsed cooldown transitions to HalfOpen");
        assert!(matches!(probe, AcquirePermit::Probe(_)));
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::HalfOpen);
        assert_eq!(cb.retry_after_secs(), Some(1));
        assert_eq!(
            cb.acquire().expect_err("second caller blocked in HalfOpen"),
            1
        );

        let closed = probe.record_success(&cb);
        assert_eq!(closed, Transition::Changed(CircuitBreakerStateKind::Closed));
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Closed);
        assert_eq!(current_trips(&cb), 0);
        assert_eq!(cb.retry_after_secs(), None);
        assert_eq!(current_last_error(&cb), None);
    }

    #[test]
    fn half_open_failure_reopens_with_exponential_backoff_and_max_cap() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb = CircuitBreaker::with_clock(cb_config(10, 40, 50, 2, 0.0), clock_dyn);

        assert_eq!(
            cb.record_failure(TripReason::RateLimited429, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(current_trips(&cb), 1);
        assert_eq!(cb.retry_after_secs(), Some(10));

        // 1st HalfOpen probe fails -> 10 * 2^1 = 20s
        clock.advance(Duration::from_secs(10));
        let p1 = cb.acquire().expect("probe 1");
        assert_eq!(
            p1.record_failure(&cb, TripReason::ConsecutiveFailures, None, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(current_trips(&cb), 2);
        assert_eq!(cb.retry_after_secs(), Some(20));

        // 2nd HalfOpen probe fails -> 10 * 2^2 = 40s
        clock.advance(Duration::from_secs(20));
        let p2 = cb.acquire().expect("probe 2");
        assert_eq!(
            p2.record_failure(&cb, TripReason::ConsecutiveFailures, None, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(current_trips(&cb), 3);
        assert_eq!(cb.retry_after_secs(), Some(40));

        // 3rd HalfOpen probe fails -> 10 * 2^3 = 80s capped at 50s
        clock.advance(Duration::from_secs(40));
        let p3 = cb.acquire().expect("probe 3");
        assert_eq!(
            p3.record_failure(&cb, TripReason::RateLimited429, None, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(current_trips(&cb), 4);
        assert_eq!(cb.retry_after_secs(), Some(50));
    }

    #[test]
    fn failure_threshold_boundaries_and_success_resetting_streak() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb = CircuitBreaker::with_clock(cb_config(15, 60, 120, 3, 0.0), clock_dyn);

        assert_eq!(
            cb.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Unchanged
        );
        assert_eq!(
            cb.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Unchanged
        );
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Closed);

        // Success in Closed resets consecutive_failures back to 0 without changing state.
        let p = cb.acquire().expect("closed permit");
        assert_eq!(p.record_success(&cb), Transition::Unchanged);
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Closed);

        // Need a fresh full streak of 3 failures to trip now.
        assert_eq!(
            cb.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Unchanged
        );
        assert_eq!(
            cb.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Unchanged
        );
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Closed);
        assert_eq!(
            cb.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(cb.retry_after_secs(), Some(15));

        // failure_threshold == 0 clamps safely to 1.
        let clock_dyn2: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb_zero = CircuitBreaker::with_clock(cb_config(10, 30, 60, 0, 0.0), clock_dyn2);
        assert_eq!(
            cb_zero.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
    }

    #[test]
    fn captcha_vs_normal_cooldown_and_immediate_trip_reasons() {
        let clock = Arc::new(TestClock::new());
        let mk = |c: &Arc<TestClock>| {
            let dyn_c: Arc<dyn Clock> = Arc::<TestClock>::clone(c);
            CircuitBreaker::with_clock(cb_config(15, 90, 300, 5, 0.0), dyn_c)
        };

        let cb_429 = mk(&clock);
        assert_eq!(
            cb_429.record_failure(TripReason::RateLimited429, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(cb_429.retry_after_secs(), Some(15));

        let cb_403 = mk(&clock);
        assert_eq!(
            cb_403.record_failure(TripReason::QuotaForbidden403, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(cb_403.retry_after_secs(), Some(15));

        let cb_cap = mk(&clock);
        assert_eq!(
            cb_cap.record_failure(TripReason::CaptchaDetected, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(cb_cap.retry_after_secs(), Some(90));

        // Explicit failure while already Open escalates cooldown and returns Unchanged.
        assert_eq!(
            cb_cap.record_failure(TripReason::CaptchaDetected, None),
            Transition::Unchanged
        );
        assert_eq!(current_trips(&cb_cap), 2);
        assert_eq!(cb_cap.retry_after_secs(), Some(180));
    }

    #[test]
    fn jitter_bounds_and_high_shift_saturation() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        // jitter_ratio > 0.5 clamps to 0.5; base=100 -> [50, 150].
        let cb = CircuitBreaker::with_clock(cb_config(100, 100, 500, 1, 0.9), clock_dyn);
        for _ in 0..32 {
            cb.reset();
            cb.record_failure(TripReason::RateLimited429, None);
            let secs = cb.retry_after_secs().expect("open cooldown");
            assert!(
                (50..=150).contains(&secs),
                "jittered cooldown must stay within +/-50% of 100s, got {secs}"
            );
        }

        // Negative jitter_ratio clamps to 0.0 (exact deterministic cooldown) and shift >= 30 caps cleanly.
        let clock_dyn2: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb_neg = CircuitBreaker::with_clock(cb_config(10, 10, 120, 1, -0.5), clock_dyn2);
        for _ in 0..35 {
            cb_neg.record_failure(TripReason::RateLimited429, None);
        }
        assert_eq!(cb_neg.retry_after_secs(), Some(120));
    }

    #[test]
    fn reset_semantics_and_stale_probe_guard_drop_safety() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb = CircuitBreaker::with_clock(cb_config(10, 30, 60, 3, 0.0), clock_dyn);

        // Clean Closed reset returns Unchanged.
        assert_eq!(cb.reset(), Transition::Unchanged);

        // Closed with partial failure streak returns Changed(Closed) on reset.
        cb.record_failure(TripReason::ConsecutiveFailures, None);
        assert_eq!(
            cb.reset(),
            Transition::Changed(CircuitBreakerStateKind::Closed)
        );

        // Open -> HalfOpen -> acquire stale probe -> reset -> re-open -> HalfOpen -> acquire new probe.
        cb.record_failure(TripReason::RateLimited429, None);
        clock.advance(Duration::from_secs(10));
        let stale_probe = cb.acquire().expect("stale probe");
        assert_eq!(
            cb.reset(),
            Transition::Changed(CircuitBreakerStateKind::Closed)
        );

        cb.record_failure(TripReason::RateLimited429, None);
        clock.advance(Duration::from_secs(10));
        let active_probe = cb.acquire().expect("active probe");

        // Dropping stale_probe must NOT clear active_probe's probe_in_flight flag!
        drop(stale_probe);
        assert_eq!(
            cb.acquire().expect_err("active probe must still hold gate"),
            1
        );
        assert_eq!(cb.retry_after_secs(), Some(1));

        // Stale probe record_success after reset returns Unchanged.
        cb.record_failure(TripReason::RateLimited429, None);
        clock.advance(Duration::from_secs(20));
        let probe_for_stale_ok = cb.acquire().expect("probe before reset");
        cb.reset();
        assert_eq!(
            probe_for_stale_ok.record_success(&cb),
            Transition::Unchanged
        );

        drop(active_probe);
    }

    #[test]
    fn update_config_applies_in_place_without_losing_state() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb = CircuitBreaker::with_clock(cb_config(10, 30, 60, 5, 0.0), clock_dyn);

        cb.record_failure(TripReason::ConsecutiveFailures, None);
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::Closed);

        // Lower failure_threshold to 2 while keeping existing 1 failure -> next failure trips!
        cb.update_config(cb_config(25, 60, 100, 2, 0.0));
        assert_eq!(
            cb.record_failure(TripReason::ConsecutiveFailures, None),
            Transition::Changed(CircuitBreakerStateKind::Open)
        );
        assert_eq!(cb.retry_after_secs(), Some(25));
    }

    #[tokio::test]
    async fn concurrent_half_open_probe_gating_and_retry_after_drop() {
        let clock = Arc::new(TestClock::new());
        let clock_dyn: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
        let cb = Arc::new(CircuitBreaker::with_clock(
            cb_config(5, 20, 60, 1, 0.0),
            clock_dyn,
        ));
        cb.record_failure(TripReason::RateLimited429, None);
        clock.advance(Duration::from_secs(5));

        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let winners = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let cb_c = Arc::clone(&cb);
            let bar = Arc::clone(&barrier);
            let w = Arc::clone(&winners);
            tasks.push(tokio::spawn(async move {
                bar.wait().await;
                if let Ok(permit) = cb_c.acquire() {
                    w.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    // Drop without resolving so the probe slot releases cleanly.
                    drop(permit);
                }
            }));
        }
        for t in tasks {
            t.await.expect("join probe waiter");
        }
        assert_eq!(winners.load(Ordering::SeqCst), 1);
        assert_eq!(current_kind(&cb), CircuitBreakerStateKind::HalfOpen);
        let next_probe = cb
            .acquire()
            .expect("released HalfOpen slot must accept next probe");
        assert_eq!(
            next_probe.record_success(&cb),
            Transition::Changed(CircuitBreakerStateKind::Closed)
        );
    }

    #[test]
    fn parse_retry_after_at_handles_integers_http_dates_leap_years_and_invalid() {
        // 2024-02-28 23:59:59.200 UTC
        let now = UNIX_EPOCH + Duration::new(1_709_164_799, 200_000_000);

        assert_eq!(
            parse_retry_after_at("  45  ", now),
            Some(Duration::from_secs(45))
        );
        assert_eq!(parse_retry_after_at("", now), None);
        assert_eq!(parse_retry_after_at("   ", now), None);
        assert_eq!(parse_retry_after_at("0", now), None);
        assert_eq!(parse_retry_after_at("-10", now), None);

        // Sub-second future IMF-fixdate (0.8s ahead -> rounds up to 1s).
        assert_eq!(
            parse_retry_after_at("Thu, 29 Feb 2024 00:00:00 gmt", now),
            Some(Duration::from_secs(1))
        );
        // Past date returns None.
        assert_eq!(
            parse_retry_after_at("Wed, 28 Feb 2024 23:59:59 GMT", now),
            None
        );
        // RFC 850 2-digit year < 70 -> 20xx, >= 70 -> 19xx.
        let y1994 = UNIX_EPOCH + Duration::from_secs(784_111_700); // 1994-11-06 08:48:20 UTC
        assert_eq!(
            parse_retry_after_at("Sunday, 06-Nov-94 08:49:37 GMT", y1994),
            Some(Duration::from_secs(77))
        );
        assert_eq!(
            parse_retry_after_at("Sunday, 06-Nov-94 08:49:37 GMT", now),
            None
        );
        // ANSI C asctime format.
        assert_eq!(
            parse_retry_after_at("Thu Feb 29 00:01:00 2024", now),
            Some(Duration::from_secs(61))
        );

        // Leap year rules: 2000 (leap), 2100 (century non-leap), Apr 31, invalid timezone/tokens.
        assert!(is_leap_year(2000));
        assert!(!is_leap_year(2100));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        assert_eq!(days_in_month(2024, 13), 0);

        for invalid in [
            "Thu, 29 Feb 2100 00:00:00 GMT",
            "Tue, 31 Apr 2030 00:00:00 GMT",
            "Tue, 00 Jan 2030 00:00:00 GMT",
            "Tue, 01 Foo 2030 00:00:00 GMT",
            "Tue, 01 Jan 2030 00:00:00 UTC",
            "Tue, 01 Jan 2030 00:60:00 GMT",
            "Tue, 01 Jan 2030 00:00:60 GMT",
            "Tue, 01 Jan 2030 00:00:00:00 GMT",
            "Sunday, 06-Nov-94-extra 08:49:37 GMT",
            "too many tokens a b c d e f g",
        ] {
            assert_eq!(
                parse_retry_after_at(invalid, now),
                None,
                "invalid Retry-After {invalid:?} must return None"
            );
        }
    }

    #[test]
    fn provider_enabled_and_u64_to_f64_lossy_conversions() {
        assert_eq!(ProviderEnabled::from(true), ProviderEnabled::Enabled);
        assert_eq!(ProviderEnabled::from(false), ProviderEnabled::Disabled);
        assert!(ProviderEnabled::Enabled.as_flag());
        assert!(!ProviderEnabled::Disabled.as_flag());

        assert!((u64_to_f64_lossy(0) - 0.0).abs() < f64::EPSILON);
        assert!((u64_to_f64_lossy(42) - 42.0).abs() < f64::EPSILON);
        assert!((u64_to_f64_lossy(1u64 << 32) - 4_294_967_296.0).abs() < f64::EPSILON);
        assert!(u64_to_f64_lossy(u64::MAX).is_finite());
    }
}
