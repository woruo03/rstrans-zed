//! Three-state circuit breaker with exponential backoff, jitter, `Retry-After`,
//! single-probe `HalfOpen` gating, and RAII `ProbeGuard`.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rstrans_protocol::config::{CircuitBreakerConfig, ProviderType};
use rstrans_protocol::types::{CircuitBreakerStateKind, ProviderStatus};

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
pub enum CircuitState {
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
    pub fn kind(&self) -> CircuitBreakerStateKind {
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
    /// Create a new breaker using [`SystemClock`].
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self::with_clock(config, Arc::new(SystemClock))
    }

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

    /// Record a successful call, resetting the breaker to `Closed`.
    pub fn record_success(&self) -> Transition {
        let mut inner = lock_circuit(&self.inner);
        inner.apply_success()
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

    /// Record a failed call and store a human-readable diagnostic message for status output.
    pub fn record_failure_with_message(
        &self,
        reason: TripReason,
        retry_after: Option<Duration>,
        message: String,
    ) -> Transition {
        self.record_failure_inner(reason, retry_after, Some(message), None)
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

    /// Return seconds remaining until the next probe attempt if currently cooling down.
    pub fn retry_after_secs(&self) -> Option<u64> {
        let inner = lock_circuit(&self.inner);
        inner.remaining_open_secs()
    }

    /// Build a protocol [`ProviderStatus`] snapshot for this breaker.
    pub fn status(
        &self,
        provider_id: &str,
        provider_type: ProviderType,
        enabled: ProviderEnabled,
    ) -> ProviderStatus {
        let inner = lock_circuit(&self.inner);
        let (state, retry_after_secs) = match &inner.state {
            CircuitState::Open { .. } => {
                if let Some(secs) = inner.remaining_open_secs() {
                    (CircuitBreakerStateKind::Open, Some(secs))
                } else {
                    (CircuitBreakerStateKind::HalfOpen, None)
                }
            }
            CircuitState::HalfOpen {
                probe_in_flight: true,
                ..
            } => (CircuitBreakerStateKind::HalfOpen, Some(1)),
            CircuitState::Closed { .. }
            | CircuitState::HalfOpen {
                probe_in_flight: false,
                ..
            } => (inner.state.kind(), None),
        };
        let (consecutive_failures, consecutive_trips) = match &inner.state {
            CircuitState::Closed {
                consecutive_failures,
            } => (*consecutive_failures, 0),
            CircuitState::Open {
                consecutive_trips, ..
            }
            | CircuitState::HalfOpen {
                consecutive_trips, ..
            } => (0, *consecutive_trips),
        };

        ProviderStatus {
            id: provider_id.to_owned(),
            r#type: provider_type,
            enabled: enabled.as_flag(),
            state,
            retry_after_secs,
            consecutive_failures,
            consecutive_trips,
            last_error: inner.last_error.clone(),
        }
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
