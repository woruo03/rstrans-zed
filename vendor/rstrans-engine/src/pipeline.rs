//! Core `TranslationEngine` orchestrating 6-layer anti-429 protection and dynamic
//! ordered provider failover.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rstrans_protocol::config::{
    BatchConfig, ProviderConfig, ProviderType, RateLimitConfig, RuntimeConfig,
};
use rstrans_protocol::types::{
    CircuitBreakerStateKind, ProviderStatus, ProviderTestResponse, ProviderTestResult,
    StatusNotification, VarNameResponse,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::circuit::{CircuitBreaker, Clock, ProviderEnabled, SystemClock, Transition};
use crate::dedup::{FlightKey, SingleFlight};
use crate::error::{EngineError, ceil_secs};
use crate::glossary::Glossary;
use crate::lang::{base_lang, is_noise_text, is_target_language};
use crate::naming::generate_candidates;
use crate::protect::{ProtectedText, protect, restore};
use crate::providers::{
    TranslateMode, TranslationProvider, build_provider, provider_config_fingerprint,
};
use crate::rate_limit::RateLimiter;
use crate::store::{
    StoreEntry, StoreKey, TranslationStore, update_len_prefixed, update_len_prefixed_lang,
};

const STATUS_CHANNEL_CAPACITY: usize = 64;
const DEFAULT_COOLDOWN_FALLBACK_SECS: u64 = 1;
const TEST_PROBE_TEXT: &str = "Hello world";

/// Controls whether items already written in the target language are skipped without network calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SkipTargetLang {
    /// Skip segments already detected as the target language.
    #[default]
    Enabled,
    /// Always translate segments even if they appear to match the target language.
    Disabled,
}

impl From<bool> for SkipTargetLang {
    fn from(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

struct DispatchContext {
    source_lang: String,
    target_lang: String,
    glossary: Glossary,
    mode: TranslateMode,
}

struct CacheLookupContext<'a> {
    enabled_slots: &'a [ProviderSlot],
    source_lang: &'a str,
    target_lang: &'a str,
    glossary_hash: &'a str,
    mode: TranslateMode,
}

struct ChunkExecContext<'a> {
    slot: &'a ProviderSlot,
    provider: &'a dyn TranslationProvider,
    texts: &'a [String],
    protected_all: &'a [ProtectedText],
    dispatch: &'a DispatchContext,
    cancel: &'a CancellationToken,
}

#[derive(Debug)]
struct FlightOutput {
    provider_id: Arc<str>,
    translations: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiBatchPolicy {
    AllowSingleFallback,
    NoFallback,
}

enum ChunkFailure {
    RetrySingleItems(String),
    Fatal(EngineError),
}

/// Request payload for [`TranslationEngine::translate_batch`].
#[derive(Debug, Clone)]
pub struct BatchTranslateRequest {
    /// Source strings to translate (order is preserved in the response).
    pub items: Vec<String>,
    /// Optional source language override (defaults to `config.languages.source`).
    pub source_lang: Option<String>,
    /// Optional target language override (defaults to `config.languages.target`).
    pub target_lang: Option<String>,
    /// Whether to skip items already written in the target language.
    pub skip_target_lang: SkipTargetLang,
    /// Translation prompt mode (standard or variable-name phrasing).
    pub mode: TranslateMode,
}

/// Per-item output inside [`BatchTranslateResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTranslateItem {
    /// Final translated text (or original text when skipped/noise).
    pub text: String,
    /// Provider ID that served the translation (`"cache"`, `"skip"`, or a provider ID).
    pub provider_id: String,
    /// Whether the result came from [`TranslationStore`].
    pub from_cache: bool,
    /// Whether translation was skipped (noise or already in target language).
    pub skipped: bool,
}

/// Aggregated result of [`TranslationEngine::translate_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTranslateResult {
    /// Results positionally aligned with [`BatchTranslateRequest::items`].
    pub items: Vec<BatchTranslateItem>,
    /// Number of items served from cache.
    pub cache_hits: usize,
    /// Number of items translated via upstream provider calls.
    pub network_translated: usize,
    /// Number of items skipped locally (noise or target language).
    pub skipped_count: usize,
}

/// Outcome of [`TranslationEngine::translate_batch_partial`], preserving Layer-2 cache hits
/// when all enabled providers are cooling down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartialBatchOutcome {
    /// Every item resolved (via skip, cache, or upstream translation).
    Complete(BatchTranslateResult),
    /// All enabled providers are rate-limited or cooling down; cached and skipped slots remain populated.
    RateLimited {
        /// Shortest cooldown wait across enabled providers in seconds.
        next_retry_after_secs: u64,
        /// Per-item results aligned with the input request (`None` for uncached misses).
        items: Vec<Option<BatchTranslateItem>>,
        /// Number of items served from cache.
        cache_hits: usize,
        /// Number of items skipped locally (noise or target language).
        skipped_count: usize,
    },
}

#[derive(Debug, Clone)]
struct ProviderSlot {
    id: Arc<str>,
    provider_type: ProviderType,
    enabled: ProviderEnabled,
    fingerprint: Arc<str>,
    provider: Option<Arc<dyn TranslationProvider>>,
    init_error: Option<String>,
    batch: BatchConfig,
    circuit: CircuitBreaker,
    limiter: RateLimiter,
}

impl ProviderSlot {
    fn status(&self) -> ProviderStatus {
        let mut st = self
            .circuit
            .status(&self.id, self.provider_type, self.enabled);
        if st.last_error.is_none()
            && let Some(err) = &self.init_error
        {
            st.last_error = Some(err.clone());
        }
        st
    }
}

#[derive(Debug)]
struct EngineState {
    config: RuntimeConfig,
    glossary: Glossary,
    slots: Vec<ProviderSlot>,
}

#[derive(Debug)]
struct EngineInner {
    state: RwLock<EngineState>,
    store: Arc<dyn TranslationStore>,
    clock: Arc<dyn Clock>,
    dedup: SingleFlight<Arc<FlightOutput>>,
    status_tx: broadcast::Sender<StatusNotification>,
}

/// Cloneable, thread-safe translation engine implementing:
/// 1. Noise/target-language skip
/// 2. Cache-before-circuit lookup
/// 3. Single-flight in-flight deduplication
/// 4. Per-provider bulkhead + cancellable token bucket
/// 5. Per-provider 3-state circuit breaker with single-probe `HalfOpen`
/// 6. Dynamic ordered provider failover
#[derive(Debug, Clone)]
pub struct TranslationEngine {
    inner: Arc<EngineInner>,
}

// Compile-time guarantee that TranslationEngine is Send + Sync.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TranslationEngine>();
};

impl TranslationEngine {
    /// Construct a new [`TranslationEngine`] with the default [`SystemClock`].
    pub fn new(
        config: RuntimeConfig,
        store: Arc<dyn TranslationStore>,
    ) -> Result<Self, EngineError> {
        Self::with_clock(config, store, Arc::new(SystemClock))
    }

    /// Construct a new [`TranslationEngine`] with an injectable [`Clock`].
    pub fn with_clock(
        config: RuntimeConfig,
        store: Arc<dyn TranslationStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, EngineError> {
        let glossary = Glossary::from_config(&config.glossary);
        let slots = build_slots(&config, &HashMap::new(), &clock).0;
        let (status_tx, _rx) = broadcast::channel(STATUS_CHANNEL_CAPACITY);

        Ok(Self {
            inner: Arc::new(EngineInner {
                state: RwLock::new(EngineState {
                    config,
                    glossary,
                    slots,
                }),
                store,
                clock,
                dedup: SingleFlight::new(),
                status_tx,
            }),
        })
    }

    /// Subscribe to status notifications emitted whenever any circuit breaker transitions.
    pub fn subscribe_status(&self) -> broadcast::Receiver<StatusNotification> {
        self.inner.status_tx.subscribe()
    }

    /// Return the current health snapshot for all configured providers (enabled and disabled).
    pub fn provider_statuses(&self) -> Vec<ProviderStatus> {
        let state = read_state(&self.inner.state);
        state.slots.iter().map(ProviderSlot::status).collect()
    }

    /// Build a complete [`StatusNotification`] reflecting current breaker states.
    pub fn status_snapshot(&self) -> StatusNotification {
        let state = read_state(&self.inner.state);
        let pairs: Vec<(ProviderStatus, SlotAvailability)> = state
            .slots
            .iter()
            .map(|slot| {
                let avail = if slot.provider.is_some() {
                    SlotAvailability::Runnable
                } else {
                    SlotAvailability::InitFailed
                };
                (slot.status(), avail)
            })
            .collect();
        build_status_notification(pairs)
    }

    /// Reset all circuit breakers to `Closed` and broadcast a status update.
    pub fn reset_all_breakers(&self) {
        let any_changed = {
            let state = read_state(&self.inner.state);
            let mut changed = false;
            for slot in &state.slots {
                if slot.circuit.reset() != Transition::Unchanged {
                    changed = true;
                }
            }
            changed
        };
        if any_changed {
            self.emit_status();
        }
    }

    /// Hot-reload runtime configuration, preserving breaker, HTTP client, and rate-limiter
    /// state for unchanged providers.
    ///
    /// Returns the IDs of providers whose circuit breakers were reset because their
    /// connection/auth/timeout settings changed.
    pub fn update_config(&self, config: RuntimeConfig) -> Result<Vec<String>, EngineError> {
        let reset_ids = {
            let mut state = write_state(&self.inner.state);
            // Borrow existing slots without draining so state stays intact if building unwinds.
            let existing: HashMap<Arc<str>, &ProviderSlot> = state
                .slots
                .iter()
                .map(|slot| (Arc::clone(&slot.id), slot))
                .collect();
            let (new_slots, reset_ids) = build_slots(&config, &existing, &self.inner.clock);
            let new_glossary = Glossary::from_config(&config.glossary);
            state.glossary = new_glossary;
            state.config = config;
            state.slots = new_slots;
            reset_ids
        };
        self.emit_status();
        Ok(reset_ids)
    }

    /// Translate a single string using the configured provider order and cache.
    pub async fn translate_single(
        &self,
        text: &str,
        source_lang: Option<&str>,
        target_lang: Option<&str>,
        skip_target_lang: SkipTargetLang,
        cancel: CancellationToken,
    ) -> Result<BatchTranslateItem, EngineError> {
        let mut res = self
            .translate_batch(
                BatchTranslateRequest {
                    items: vec![text.to_owned()],
                    source_lang: source_lang.map(str::to_owned),
                    target_lang: target_lang.map(str::to_owned),
                    skip_target_lang,
                    mode: TranslateMode::Standard,
                },
                cancel,
            )
            .await?;
        res.items
            .pop()
            .ok_or_else(|| EngineError::InvalidResponse("empty batch result".to_owned()))
    }

    /// Translate a phrase into English and generate deduplicated identifier candidates.
    pub async fn translate_for_var_name(
        &self,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<VarNameResponse, EngineError> {
        let (styles, raw_source) = {
            let state = read_state(&self.inner.state);
            (
                state.config.edit_assist.var_name_styles.clone(),
                state.config.languages.source.clone(),
            )
        };
        let source_lang = if base_lang(&raw_source) == "en" {
            "auto".to_owned()
        } else {
            raw_source
        };

        let mut res = self
            .translate_batch(
                BatchTranslateRequest {
                    items: vec![text.to_owned()],
                    source_lang: Some(source_lang),
                    target_lang: Some("en".to_owned()),
                    skip_target_lang: SkipTargetLang::Disabled,
                    mode: TranslateMode::VarName,
                },
                cancel,
            )
            .await?;

        let item = res
            .items
            .pop()
            .ok_or_else(|| EngineError::InvalidResponse("empty var-name result".to_owned()))?;
        let candidates = generate_candidates(&item.text, &styles);

        Ok(VarNameResponse {
            english_phrase: item.text,
            candidates,
            provider_id: item.provider_id,
            from_cache: item.from_cache,
        })
    }

    /// Translate a batch of items, returning any Layer-2 cache hits if all providers are cooling down.
    pub async fn translate_batch_partial(
        &self,
        mut req: BatchTranslateRequest,
        cancel: CancellationToken,
    ) -> Result<PartialBatchOutcome, EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        if req.items.is_empty() {
            return Ok(empty_batch_outcome());
        }

        let (source_lang, target_lang, glossary, enabled_slots) =
            self.snapshot_batch_params(&mut req);
        let mode = req.mode;
        let skip_target_lang = req.skip_target_lang;
        let total_len = req.items.len();

        let mut raw_items: Vec<Option<String>> = req.items.into_iter().map(Some).collect();
        let mut results: Vec<Option<BatchTranslateItem>> = vec![None; total_len];

        // Layer 1: Noise & target-language skip (moves skipped strings with zero clone).
        let (unresolved, skipped_count) =
            filter_skippable(&mut raw_items, &target_lang, skip_target_lang, &mut results);

        if unresolved.is_empty() {
            return Ok(complete_batch_outcome(results, 0, 0, skipped_count));
        }

        if enabled_slots.is_empty() {
            return Err(EngineError::NoProvidersConfigured);
        }

        // Deduplicate BEFORE Layer-2 cache lookup so duplicate inputs only query store once.
        let (unique_texts, unresolved_slots, mut unique_counts) =
            deduplicate_unresolved(&unresolved, &mut raw_items);

        let cache_ctx = CacheLookupContext {
            enabled_slots: &enabled_slots,
            source_lang: &source_lang,
            target_lang: &target_lang,
            glossary_hash: glossary.hash(),
            mode,
        };
        let mut unique_cached = self.lookup_cached_unique(&cache_ctx, &unique_texts).await;
        let (miss_texts, miss_slots, cache_hits) = scatter_cache_hits(
            unique_texts,
            &mut unique_cached,
            unresolved_slots,
            &mut unique_counts,
            &mut results,
        );

        if miss_texts.is_empty() {
            return Ok(complete_batch_outcome(
                results,
                cache_hits,
                0,
                skipped_count,
            ));
        }

        let ctx = DispatchContext {
            source_lang,
            target_lang,
            glossary,
            mode,
        };

        // Layers 3-6: Single-flight deduplication and chunked ordered failover.
        let flight_out = match self
            .translate_misses(enabled_slots, miss_texts, ctx, &cancel)
            .await
        {
            Ok(out) => out,
            Err(EngineError::AllProvidersRateLimited {
                next_retry_after_secs,
            }) => {
                return Ok(PartialBatchOutcome::RateLimited {
                    next_retry_after_secs,
                    items: results,
                    cache_hits,
                    skipped_count,
                });
            }
            Err(err) => return Err(err),
        };

        let network_translated =
            scatter_flight_output(flight_out, &miss_slots, &mut unique_counts, &mut results);

        Ok(complete_batch_outcome(
            results,
            cache_hits,
            network_translated,
            skipped_count,
        ))
    }

    fn snapshot_batch_params(
        &self,
        req: &mut BatchTranslateRequest,
    ) -> (String, String, Glossary, Vec<ProviderSlot>) {
        let state = read_state(&self.inner.state);
        let src = req
            .source_lang
            .take()
            .unwrap_or_else(|| state.config.languages.source.clone());
        let tgt = req
            .target_lang
            .take()
            .unwrap_or_else(|| state.config.languages.target.clone());
        let enabled: Vec<ProviderSlot> = state
            .slots
            .iter()
            .filter(|slot| slot.enabled == ProviderEnabled::Enabled)
            .cloned()
            .collect();
        (src, tgt, state.glossary.clone(), enabled)
    }

    /// Translate a batch of items with 6-layer protection, failing if all providers are cooling down.
    pub async fn translate_batch(
        &self,
        req: BatchTranslateRequest,
        cancel: CancellationToken,
    ) -> Result<BatchTranslateResult, EngineError> {
        match self.translate_batch_partial(req, cancel).await? {
            PartialBatchOutcome::Complete(res) => Ok(res),
            PartialBatchOutcome::RateLimited {
                next_retry_after_secs,
                ..
            } => Err(EngineError::AllProvidersRateLimited {
                next_retry_after_secs,
            }),
        }
    }

    async fn translate_misses(
        &self,
        enabled_slots: Vec<ProviderSlot>,
        unique_texts: Vec<String>,
        ctx: DispatchContext,
        cancel: &CancellationToken,
    ) -> Result<Arc<FlightOutput>, EngineError> {
        let flight_key = make_flight_key(
            &enabled_slots,
            &unique_texts,
            &ctx.source_lang,
            &ctx.target_lang,
            ctx.glossary.hash(),
            ctx.mode,
        );
        let engine = self.clone();
        self.inner
            .dedup
            .execute(flight_key, cancel, move |upstream_cancel| async move {
                // `try_provider_chunks` persists each succeeded chunk immediately,
                // even if all waiters cancel right after the upstream response arrives.
                let out = engine
                    .translate_via_providers(&enabled_slots, &unique_texts, &ctx, &upstream_cancel)
                    .await?;
                if out.translations.len() != unique_texts.len() {
                    return Err(EngineError::InvalidResponse(format!(
                        "provider returned {} items for {} unique texts",
                        out.translations.len(),
                        unique_texts.len()
                    )));
                }
                Ok(Arc::new(out))
            })
            .await
    }

    /// Probe every enabled provider through its rate limiter without affecting production cache.
    ///
    /// Records rate-limit, CAPTCHA, and quota/auth failures on the provider's circuit breaker
    /// so subsequent translation requests observe the updated health state.
    pub async fn test_providers(
        &self,
        cancel: CancellationToken,
    ) -> Result<ProviderTestResponse, EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }

        let (raw_target, secondary, slots) = {
            let state = read_state(&self.inner.state);
            let enabled: Vec<ProviderSlot> = state
                .slots
                .iter()
                .filter(|slot| slot.enabled == ProviderEnabled::Enabled)
                .cloned()
                .collect();
            (
                state.config.languages.target.clone(),
                state.config.languages.secondary.clone(),
                enabled,
            )
        };
        let target_lang = resolve_probe_target_lang(&raw_target, &secondary);

        let mut results = Vec::with_capacity(slots.len());
        let sample = [TEST_PROBE_TEXT];

        for slot in slots {
            if cancel.is_cancelled() {
                return Err(EngineError::Cancelled);
            }

            let Some(provider) = slot.provider.as_ref() else {
                results.push(ProviderTestResult {
                    id: slot.id.to_string(),
                    ok: false,
                    latency_ms: 0,
                    sample_translation: None,
                    error: slot
                        .init_error
                        .clone()
                        .or_else(|| Some("provider failed to initialize".to_owned())),
                });
                continue;
            };

            let _rl_permit = slot.limiter.acquire(&cancel).await?;

            let started = Instant::now();
            let outcome = provider
                .translate_batch(
                    &sample,
                    "en",
                    &target_lang,
                    None,
                    TranslateMode::Standard,
                    cancel.clone(),
                )
                .await;
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            results.push(self.record_probe_outcome(&slot, outcome, latency_ms)?);
        }

        Ok(ProviderTestResponse { results })
    }

    fn record_probe_outcome(
        &self,
        slot: &ProviderSlot,
        outcome: Result<Vec<String>, EngineError>,
        latency_ms: u64,
    ) -> Result<ProviderTestResult, EngineError> {
        let normalized = match outcome {
            Ok(items) if items.is_empty() => Err(EngineError::InvalidResponse(
                "provider returned empty test response".to_owned(),
            )),
            other => other,
        };
        match normalized {
            Ok(mut items) => {
                if slot.circuit.record_success() != Transition::Unchanged {
                    self.emit_status();
                }
                Ok(ProviderTestResult {
                    id: slot.id.to_string(),
                    ok: true,
                    latency_ms,
                    sample_translation: items.pop(),
                    error: None,
                })
            }
            Err(EngineError::Cancelled) => Err(EngineError::Cancelled),
            Err(err) => {
                if let Some(reason) = err.trips_circuit()
                    && reason.trips_immediately()
                {
                    let transition = slot.circuit.record_failure_with_message(
                        reason,
                        err.retry_after(),
                        err.to_string(),
                    );
                    if transition != Transition::Unchanged {
                        self.emit_status();
                    }
                }
                Ok(ProviderTestResult {
                    id: slot.id.to_string(),
                    ok: false,
                    latency_ms,
                    sample_translation: None,
                    error: Some(err.to_string()),
                })
            }
        }
    }

    async fn translate_via_providers(
        &self,
        enabled_slots: &[ProviderSlot],
        texts: &[String],
        ctx: &DispatchContext,
        cancel: &CancellationToken,
    ) -> Result<FlightOutput, EngineError> {
        let mut min_retry_after: Option<u64> = None;
        let mut saw_rate_limit_or_open = false;
        let mut saw_non_rate_limit_err: Option<EngineError> = None;

        // Preserve already-completed chunks across multi-chunk failover so a later provider
        // only translates the remaining unresolved items.
        let mut completed: Vec<Option<String>> = vec![None; texts.len()];
        let mut pending: Vec<usize> = (0..texts.len()).collect();

        for slot in enabled_slots {
            if cancel.is_cancelled() {
                return Err(EngineError::Cancelled);
            }

            let Some(provider) = slot.provider.as_ref() else {
                if saw_non_rate_limit_err.is_none() {
                    saw_non_rate_limit_err =
                        Some(EngineError::Config(slot.init_error.clone().unwrap_or_else(
                            || format!("provider {:?} unavailable", slot.id),
                        )));
                }
                continue;
            };

            let mut state_batch = PendingBatch {
                texts,
                pending: &pending,
                completed: &mut completed,
            };
            match self
                .try_provider_chunks(slot, provider.as_ref(), &mut state_batch, ctx, cancel)
                .await
            {
                Ok(()) => {
                    let translations = completed
                        .into_iter()
                        .enumerate()
                        .map(|(i, opt)| opt.unwrap_or_else(|| texts[i].clone()))
                        .collect();
                    return Ok(FlightOutput {
                        provider_id: Arc::clone(&slot.id),
                        translations,
                    });
                }
                Err(EngineError::Cancelled) => return Err(EngineError::Cancelled),
                Err(err) => {
                    pending.retain(|&idx| completed[idx].is_none());
                    if matches!(
                        err,
                        EngineError::RateLimited429 { .. }
                            | EngineError::CaptchaDetected
                            | EngineError::QuotaForbidden403
                            | EngineError::CircuitOpen { .. }
                    ) {
                        saw_rate_limit_or_open = true;
                        let secs = slot
                            .circuit
                            .retry_after_secs()
                            .or_else(|| err.retry_after().map(|d| ceil_secs(d).max(1)))
                            .unwrap_or(DEFAULT_COOLDOWN_FALLBACK_SECS);
                        min_retry_after = Some(min_retry_after.map_or(secs, |cur| cur.min(secs)));
                    } else if let Some(secs) = err.retry_after().map(|d| ceil_secs(d).max(1)) {
                        saw_rate_limit_or_open = true;
                        min_retry_after = Some(min_retry_after.map_or(secs, |cur| cur.min(secs)));
                    } else if saw_non_rate_limit_err.is_none() {
                        saw_non_rate_limit_err = Some(err);
                    }
                }
            }
        }

        if saw_rate_limit_or_open && saw_non_rate_limit_err.is_none() {
            return Err(EngineError::AllProvidersRateLimited {
                next_retry_after_secs: min_retry_after.unwrap_or(DEFAULT_COOLDOWN_FALLBACK_SECS),
            });
        }
        Err(saw_non_rate_limit_err.unwrap_or(EngineError::NoProvidersConfigured))
    }

    async fn try_provider_chunks(
        &self,
        slot: &ProviderSlot,
        provider: &dyn TranslationProvider,
        batch: &mut PendingBatch<'_>,
        ctx: &DispatchContext,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        // Fast-check circuit state BEFORE spending CPU on protect().
        if let Some(retry_after_secs) = slot.circuit.retry_after_secs() {
            return Err(EngineError::CircuitOpen {
                provider_id: slot.id.to_string(),
                retry_after_secs,
            });
        }

        let style = provider.protection_style();
        let protected_all: Vec<ProtectedText> = batch
            .pending
            .iter()
            .map(|&idx| protect(&batch.texts[idx], style, &ctx.glossary))
            .collect();
        let costs: Vec<usize> = protected_all
            .iter()
            .map(|p| provider.batch_item_cost(&p.masked))
            .collect();
        let chunks = chunk_indices(&costs, &slot.batch);

        let chunk_ctx = ChunkExecContext {
            slot,
            provider,
            texts: batch.texts,
            protected_all: &protected_all,
            dispatch: ctx,
            cancel,
        };

        for chunk in chunks {
            let chunk_pending_pairs: Vec<(usize, usize)> =
                chunk.iter().map(|&pos| (pos, batch.pending[pos])).collect();
            let chunk_restored = self
                .execute_and_cache_chunk(&chunk_ctx, &chunk_pending_pairs)
                .await?;
            for ((_, orig_idx), restored) in chunk_pending_pairs.into_iter().zip(chunk_restored) {
                batch.completed[orig_idx] = Some(restored);
            }
        }

        Ok(())
    }

    async fn lookup_cached_unique(
        &self,
        ctx: &CacheLookupContext<'_>,
        unique_texts: &[String],
    ) -> Vec<Option<(String, Arc<str>)>> {
        let mut resolved: Vec<Option<(String, Arc<str>)>> = vec![None; unique_texts.len()];
        let mut unresolved: Vec<usize> = (0..unique_texts.len()).collect();

        // Probe runnable enabled providers in priority order; hits ALWAYS return even when Open.
        for slot in ctx.enabled_slots {
            if unresolved.is_empty() {
                break;
            }
            if slot.provider.is_none() {
                continue;
            }
            let keys: Vec<StoreKey> = unresolved
                .iter()
                .map(|&u_idx| {
                    make_store_key(
                        &slot.id,
                        &slot.fingerprint,
                        &unique_texts[u_idx],
                        ctx.source_lang,
                        ctx.target_lang,
                        ctx.glossary_hash,
                        ctx.mode,
                    )
                })
                .collect();
            let cached = match self.inner.store.get_batch(&keys).await {
                Ok(hits) => hits,
                Err(err) => {
                    tracing::warn!(
                        provider = %slot.id,
                        error = %err,
                        "cache read failed; degrading gracefully to cache misses"
                    );
                    break;
                }
            };
            let mut cached_iter = cached.into_iter();
            let mut still_missing = Vec::with_capacity(unresolved.len());
            for u_idx in unresolved {
                if let Some(hit) = cached_iter.next().flatten() {
                    resolved[u_idx] = Some((hit, Arc::clone(&slot.id)));
                } else {
                    still_missing.push(u_idx);
                }
            }
            unresolved = still_missing;
        }
        resolved
    }

    async fn execute_and_cache_chunk(
        &self,
        ctx: &ChunkExecContext<'_>,
        chunk_pairs: &[(usize, usize)],
    ) -> Result<Vec<String>, EngineError> {
        match self
            .execute_chunk_once(ctx, chunk_pairs, OpenAiBatchPolicy::AllowSingleFallback)
            .await
        {
            Ok(restored) => Ok(restored),
            Err(ChunkFailure::RetrySingleItems(msg)) => {
                self.fallback_openai_chunk(ctx, chunk_pairs, &msg).await
            }
            Err(ChunkFailure::Fatal(err)) => Err(err),
        }
    }

    async fn execute_chunk_once(
        &self,
        ctx: &ChunkExecContext<'_>,
        chunk_pairs: &[(usize, usize)],
        openai_policy: OpenAiBatchPolicy,
    ) -> Result<Vec<String>, ChunkFailure> {
        let permit = ctx.slot.circuit.acquire().map_err(|retry_after_secs| {
            ChunkFailure::Fatal(EngineError::CircuitOpen {
                provider_id: ctx.slot.id.to_string(),
                retry_after_secs,
            })
        })?;

        // Keep the circuit permit alive across the rate-limit wait and HTTP request.
        // Dropping on cancellation automatically releases HalfOpen probe_in_flight.
        let rl_permit = ctx
            .slot
            .limiter
            .acquire(ctx.cancel)
            .await
            .map_err(ChunkFailure::Fatal)?;

        let chunk_masked: Vec<&str> = chunk_pairs
            .iter()
            .map(|&(pos, _)| ctx.protected_all[pos].masked.as_str())
            .collect();
        let glossary_prompt = if ctx.provider.provider_type() == ProviderType::OpenaiCompatible {
            let chunk_raw_refs: Vec<&str> = chunk_pairs
                .iter()
                .map(|&(_, orig_idx)| ctx.texts[orig_idx].as_str())
                .collect();
            ctx.dispatch
                .glossary
                .format_prompt_fragment(&chunk_raw_refs)
        } else {
            None
        };

        let outcome = ctx
            .provider
            .translate_batch(
                &chunk_masked,
                &ctx.dispatch.source_lang,
                &ctx.dispatch.target_lang,
                glossary_prompt.as_deref(),
                ctx.dispatch.mode,
                ctx.cancel.clone(),
            )
            .await;

        match outcome {
            Ok(translated_chunk) => {
                if translated_chunk.len() != chunk_pairs.len() {
                    let err = EngineError::InvalidResponse(format!(
                        "provider {:?} returned {} items for chunk of {}",
                        ctx.slot.id,
                        translated_chunk.len(),
                        chunk_pairs.len()
                    ));
                    self.record_permit_failure(ctx.slot, permit, &err);
                    return Err(ChunkFailure::Fatal(err));
                }

                self.record_permit_success(ctx.slot, permit);
                Ok(self
                    .restore_and_cache_chunk(ctx, chunk_pairs, translated_chunk)
                    .await)
            }
            Err(EngineError::InvalidResponse(msg))
                if openai_policy == OpenAiBatchPolicy::AllowSingleFallback
                    && ctx.provider.provider_type() == ProviderType::OpenaiCompatible
                    && chunk_pairs.len() > 1 =>
            {
                drop(permit);
                drop(rl_permit);
                Err(ChunkFailure::RetrySingleItems(msg))
            }
            Err(EngineError::Cancelled) => {
                drop(permit);
                Err(ChunkFailure::Fatal(EngineError::Cancelled))
            }
            Err(err) => {
                self.record_permit_failure(ctx.slot, permit, &err);
                Err(ChunkFailure::Fatal(err))
            }
        }
    }

    fn record_permit_success(&self, slot: &ProviderSlot, permit: crate::circuit::AcquirePermit) {
        if permit.record_success(&slot.circuit) != Transition::Unchanged {
            self.emit_status();
        }
    }

    fn record_permit_failure(
        &self,
        slot: &ProviderSlot,
        permit: crate::circuit::AcquirePermit,
        err: &EngineError,
    ) {
        if let Some(reason) = err.trips_circuit()
            && permit.record_failure(
                &slot.circuit,
                reason,
                err.retry_after(),
                Some(err.to_string()),
            ) != Transition::Unchanged
        {
            self.emit_status();
        }
    }

    async fn fallback_openai_chunk(
        &self,
        ctx: &ChunkExecContext<'_>,
        chunk_pairs: &[(usize, usize)],
        msg: &str,
    ) -> Result<Vec<String>, EngineError> {
        tracing::warn!(
            provider = %ctx.slot.id,
            error = %msg,
            batch_len = chunk_pairs.len(),
            "openai batch JSON mismatch; retrying items individually through limiter"
        );
        let mut restored_all = Vec::with_capacity(chunk_pairs.len());
        for &pair in chunk_pairs {
            let single = [pair];
            let one = self
                .execute_chunk_once(ctx, &single, OpenAiBatchPolicy::NoFallback)
                .await
                .map_err(|failure| match failure {
                    ChunkFailure::Fatal(err) => err,
                    ChunkFailure::RetrySingleItems(inner) => EngineError::InvalidResponse(inner),
                })?;
            restored_all.extend(one);
        }
        Ok(restored_all)
    }

    async fn restore_and_cache_chunk(
        &self,
        ctx: &ChunkExecContext<'_>,
        chunk_pairs: &[(usize, usize)],
        translated_chunk: Vec<String>,
    ) -> Vec<String> {
        let mut chunk_restored = Vec::with_capacity(chunk_pairs.len());
        let mut chunk_entries = Vec::with_capacity(chunk_pairs.len());
        for (&(pos, orig_idx), raw_translated) in chunk_pairs.iter().zip(translated_chunk) {
            let restored = restore(&ctx.protected_all[pos], &raw_translated);
            if !restored.missing_tokens.is_empty() {
                tracing::debug!(
                    provider = %ctx.slot.id,
                    missing = ?restored.missing_tokens,
                    "some protected tokens were missing in provider output"
                );
            }
            chunk_entries.push(StoreEntry {
                key: make_store_key(
                    &ctx.slot.id,
                    &ctx.slot.fingerprint,
                    &ctx.texts[orig_idx],
                    &ctx.dispatch.source_lang,
                    &ctx.dispatch.target_lang,
                    ctx.dispatch.glossary.hash(),
                    ctx.dispatch.mode,
                ),
                translation: restored.text.clone(),
            });
            chunk_restored.push(restored.text);
        }
        // Persist each completed chunk immediately (owned Vec, zero clone inside store).
        if let Err(err) = self.inner.store.put_batch(chunk_entries).await {
            tracing::warn!(
                provider = %ctx.slot.id,
                error = %err,
                "failed to persist translated chunk to cache"
            );
        }
        chunk_restored
    }

    fn emit_status(&self) {
        let notification = self.status_snapshot();
        let _ = self.inner.status_tx.send(notification);
    }
}

struct PendingBatch<'a> {
    texts: &'a [String],
    pending: &'a [usize],
    completed: &'a mut [Option<String>],
}

fn resolve_probe_target_lang(raw_target: &str, secondary: &str) -> String {
    if base_lang(raw_target) == "en" {
        let sec_trimmed = secondary.trim();
        if !sec_trimmed.is_empty() && base_lang(sec_trimmed) != "en" {
            sec_trimmed.to_owned()
        } else {
            "zh-CN".to_owned()
        }
    } else {
        raw_target.to_owned()
    }
}

fn scatter_cache_hits(
    unique_texts: Vec<String>,
    unique_cached: &mut [Option<(String, Arc<str>)>],
    unresolved_slots: Vec<(usize, usize)>,
    unique_counts: &mut [usize],
    results: &mut [Option<BatchTranslateItem>],
) -> (Vec<String>, Vec<(usize, usize, usize)>, usize) {
    let mut miss_texts = Vec::new();
    let mut u_to_miss: Vec<Option<usize>> = vec![None; unique_texts.len()];
    for (u_idx, text) in unique_texts.into_iter().enumerate() {
        if unique_cached[u_idx].is_none() {
            u_to_miss[u_idx] = Some(miss_texts.len());
            miss_texts.push(text);
        }
    }

    let mut cache_hits = 0usize;
    let mut miss_slots = Vec::with_capacity(unresolved_slots.len());
    for (orig_idx, u_idx) in unresolved_slots {
        if let Some(m_idx) = u_to_miss[u_idx] {
            miss_slots.push((orig_idx, m_idx, u_idx));
        } else {
            let rem = &mut unique_counts[u_idx];
            *rem = rem.saturating_sub(1);
            let hit = if *rem == 0 {
                unique_cached[u_idx].take()
            } else {
                unique_cached[u_idx].clone()
            };
            if let Some((text, provider_id)) = hit {
                results[orig_idx] = Some(BatchTranslateItem {
                    text,
                    provider_id: provider_id.to_string(),
                    from_cache: true,
                    skipped: false,
                });
                cache_hits += 1;
            }
        }
    }
    (miss_texts, miss_slots, cache_hits)
}

fn scatter_flight_output(
    flight_out: Arc<FlightOutput>,
    miss_slots: &[(usize, usize, usize)],
    unique_counts: &mut [usize],
    results: &mut [Option<BatchTranslateItem>],
) -> usize {
    let (provider_id, mut translated_slots) = match Arc::try_unwrap(flight_out) {
        Ok(owned) => (
            owned.provider_id,
            owned.translations.into_iter().map(Some).collect::<Vec<_>>(),
        ),
        Err(shared) => (
            Arc::clone(&shared.provider_id),
            shared
                .translations
                .iter()
                .cloned()
                .map(Some)
                .collect::<Vec<_>>(),
        ),
    };
    let provider_id_str = provider_id.as_ref();

    for &(orig_idx, m_idx, u_idx) in miss_slots {
        let rem = &mut unique_counts[u_idx];
        *rem = rem.saturating_sub(1);
        let text_opt = if *rem == 0 {
            translated_slots[m_idx].take()
        } else {
            translated_slots[m_idx].clone()
        };
        if let Some(text) = text_opt {
            results[orig_idx] = Some(BatchTranslateItem {
                text,
                provider_id: provider_id_str.to_owned(),
                from_cache: false,
                skipped: false,
            });
        }
    }
    miss_slots.len()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotAvailability {
    Runnable,
    InitFailed,
}

fn build_slots(
    config: &RuntimeConfig,
    existing: &HashMap<Arc<str>, &ProviderSlot>,
    clock: &Arc<dyn Clock>,
) -> (Vec<ProviderSlot>, Vec<String>) {
    let mut slots = Vec::with_capacity(config.providers.len());
    let mut reset_ids = Vec::new();

    for prov_cfg in &config.providers {
        let fingerprint = provider_config_fingerprint(prov_cfg, &config.network);
        let prev = existing.get(prov_cfg.id.as_str()).copied();
        let unchanged = prev.is_some_and(|slot| slot.fingerprint.as_ref() == fingerprint);

        let (provider, init_error, batch, limiter, circuit) = if let Some(prev_slot) = prev
            && unchanged
        {
            // Reuse existing HTTP client pool, circuit breaker, and rate-limiter state across
            // unrelated settings updates so bursts and concurrency limits cannot be bypassed.
            let mut batch = prov_cfg.batch.clone().unwrap_or_else(|| {
                prev_slot
                    .provider
                    .as_ref()
                    .map_or_else(BatchConfig::default, |p| p.default_batch())
            });
            if let Some(cap) = prev_slot.provider.as_ref().and_then(|p| p.max_items_cap()) {
                batch.max_items = cap;
            }
            let rl_cfg = prov_cfg.rate_limit.clone().unwrap_or_else(|| {
                prev_slot
                    .provider
                    .as_ref()
                    .map_or_else(RateLimitConfig::default, |p| p.default_rate_limit())
            });
            let limiter = if prev_slot.limiter.matches_concurrency(&rl_cfg) {
                prev_slot.limiter.update_pacing(&rl_cfg);
                prev_slot.limiter.clone()
            } else {
                RateLimiter::with_clock(&rl_cfg, Arc::clone(clock))
            };
            prev_slot
                .circuit
                .update_config(config.circuit_breaker.clone());
            (
                prev_slot.provider.clone(),
                prev_slot.init_error.clone(),
                batch,
                limiter,
                prev_slot.circuit.clone(),
            )
        } else {
            if prev.is_some() {
                reset_ids.push(prov_cfg.id.clone());
            }
            let (provider, init_error, batch, limiter) =
                build_provider_runtime(prov_cfg, config, clock);
            let circuit =
                CircuitBreaker::with_clock(config.circuit_breaker.clone(), Arc::clone(clock));
            (provider, init_error, batch, limiter, circuit)
        };

        slots.push(ProviderSlot {
            id: Arc::from(prov_cfg.id.as_str()),
            provider_type: prov_cfg.r#type,
            enabled: ProviderEnabled::from(prov_cfg.enabled),
            fingerprint: Arc::from(fingerprint),
            provider,
            init_error,
            batch,
            circuit,
            limiter,
        });
    }

    (slots, reset_ids)
}

fn build_provider_runtime(
    prov_cfg: &ProviderConfig,
    config: &RuntimeConfig,
    clock: &Arc<dyn Clock>,
) -> (
    Option<Arc<dyn TranslationProvider>>,
    Option<String>,
    BatchConfig,
    RateLimiter,
) {
    match build_provider(prov_cfg, &config.network) {
        Ok(provider) => {
            let mut batch = prov_cfg
                .batch
                .clone()
                .unwrap_or_else(|| provider.default_batch());
            if let Some(cap) = provider.max_items_cap() {
                // Enforce hard single-item cap (e.g. Google GET, Bing WebV3) per token & permit.
                batch.max_items = cap;
            }
            let rl_cfg = prov_cfg
                .rate_limit
                .clone()
                .unwrap_or_else(|| provider.default_rate_limit());
            (
                Some(provider),
                None,
                batch,
                RateLimiter::with_clock(&rl_cfg, Arc::clone(clock)),
            )
        }
        Err(err) => {
            let batch = prov_cfg.batch.clone().unwrap_or_default();
            let rl_cfg = prov_cfg.rate_limit.clone().unwrap_or_default();
            (
                None,
                Some(err.to_string()),
                batch,
                RateLimiter::with_clock(&rl_cfg, Arc::clone(clock)),
            )
        }
    }
}

fn make_store_key(
    provider_id: &str,
    provider_fingerprint: &str,
    text: &str,
    source_lang: &str,
    target_lang: &str,
    glossary_hash: &str,
    mode: TranslateMode,
) -> StoreKey {
    StoreKey {
        provider_id: provider_id.to_owned(),
        provider_fingerprint: provider_fingerprint.to_owned(),
        text: text.to_owned(),
        source_lang: source_lang.to_owned(),
        target_lang: target_lang.to_owned(),
        glossary_hash: glossary_hash.to_owned(),
        mode,
    }
}

fn make_flight_key(
    enabled_slots: &[ProviderSlot],
    unique_texts: &[String],
    source_lang: &str,
    target_lang: &str,
    glossary_hash: &str,
    mode: TranslateMode,
) -> FlightKey {
    let mut hasher = blake3::Hasher::new();
    let slot_count = u64::try_from(enabled_slots.len()).unwrap_or(u64::MAX);
    hasher.update(&slot_count.to_le_bytes());
    for slot in enabled_slots {
        update_len_prefixed(&mut hasher, slot.id.as_bytes());
        update_len_prefixed(&mut hasher, slot.fingerprint.as_bytes());
    }
    update_len_prefixed_lang(&mut hasher, source_lang);
    update_len_prefixed_lang(&mut hasher, target_lang);
    update_len_prefixed(&mut hasher, glossary_hash.as_bytes());
    update_len_prefixed(&mut hasher, mode.as_str().as_bytes());
    let text_count = u64::try_from(unique_texts.len()).unwrap_or(u64::MAX);
    hasher.update(&text_count.to_le_bytes());
    for text in unique_texts {
        update_len_prefixed(&mut hasher, text.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

fn chunk_indices(item_costs: &[usize], batch: &BatchConfig) -> Vec<Vec<usize>> {
    let max_items = batch.max_items.max(1);
    let max_chars = batch.max_chars.max(1);
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_cost = 0usize;

    for (idx, &cost) in item_costs.iter().enumerate() {
        if !current.is_empty()
            && (current.len() >= max_items || current_cost.saturating_add(cost) > max_chars)
        {
            chunks.push(std::mem::take(&mut current));
            current_cost = 0;
        }
        current.push(idx);
        current_cost = current_cost.saturating_add(cost);
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn build_status_notification(items: Vec<(ProviderStatus, SlotAvailability)>) -> StatusNotification {
    let enabled: Vec<(&ProviderStatus, SlotAvailability)> = items
        .iter()
        .filter(|(p, _)| p.enabled)
        .map(|(p, avail)| (p, *avail))
        .collect();
    let runnable_enabled: Vec<&ProviderStatus> = enabled
        .iter()
        .filter(|(_, avail)| *avail == SlotAvailability::Runnable)
        .map(|(p, _)| *p)
        .collect();
    let all_cooling = !runnable_enabled.is_empty()
        && runnable_enabled.iter().all(|p| {
            p.state == CircuitBreakerStateKind::Open && p.retry_after_secs.is_some_and(|s| s > 0)
        });
    let next_retry_after_secs = if all_cooling {
        runnable_enabled
            .iter()
            .filter_map(|p| p.retry_after_secs)
            .min()
    } else {
        None
    };
    // Skip providers that failed to initialize (e.g. missing API key) when reporting active provider.
    let active_provider_id = runnable_enabled
        .iter()
        .find(|p| p.state != CircuitBreakerStateKind::Open)
        .map(|p| p.id.clone());

    let summary = if enabled.is_empty() {
        Some("No enabled translation providers".to_owned())
    } else if all_cooling {
        let secs = next_retry_after_secs.unwrap_or(DEFAULT_COOLDOWN_FALLBACK_SECS);
        Some(format!("All providers cooling down ({secs}s)"))
    } else if let Some(id) = &active_provider_id {
        Some(format!("Active provider: {id}"))
    } else {
        Some("No runnable translation providers".to_owned())
    };

    let providers = items.into_iter().map(|(p, _)| p).collect();

    StatusNotification {
        providers,
        all_cooling,
        next_retry_after_secs,
        active_provider_id,
        summary,
    }
}

fn empty_batch_outcome() -> PartialBatchOutcome {
    PartialBatchOutcome::Complete(BatchTranslateResult {
        items: Vec::new(),
        cache_hits: 0,
        network_translated: 0,
        skipped_count: 0,
    })
}

fn complete_batch_outcome(
    results: Vec<Option<BatchTranslateItem>>,
    cache_hits: usize,
    network_translated: usize,
    skipped_count: usize,
) -> PartialBatchOutcome {
    let items = results
        .into_iter()
        .map(|opt| {
            opt.unwrap_or_else(|| BatchTranslateItem {
                text: String::new(),
                provider_id: "skip".to_owned(),
                from_cache: false,
                skipped: true,
            })
        })
        .collect();
    PartialBatchOutcome::Complete(BatchTranslateResult {
        items,
        cache_hits,
        network_translated,
        skipped_count,
    })
}

fn filter_skippable(
    raw_items: &mut [Option<String>],
    target_lang: &str,
    skip_target_lang: SkipTargetLang,
    results: &mut [Option<BatchTranslateItem>],
) -> (Vec<usize>, usize) {
    let mut unresolved = Vec::with_capacity(raw_items.len());
    let mut skipped_count = 0usize;

    for (idx, slot) in raw_items.iter_mut().enumerate() {
        let should_skip = slot.as_deref().is_some_and(|text| {
            is_noise_text(text)
                || (skip_target_lang == SkipTargetLang::Enabled
                    && is_target_language(text, target_lang))
        });
        if should_skip {
            results[idx] = Some(BatchTranslateItem {
                text: slot.take().unwrap_or_default(),
                provider_id: "skip".to_owned(),
                from_cache: false,
                skipped: true,
            });
            skipped_count += 1;
        } else {
            unresolved.push(idx);
        }
    }

    (unresolved, skipped_count)
}

fn deduplicate_unresolved(
    unresolved: &[usize],
    raw_items: &mut [Option<String>],
) -> (Vec<String>, Vec<(usize, usize)>, Vec<usize>) {
    let cap = unresolved.len();
    let mut first_indices: Vec<usize> = Vec::with_capacity(cap);
    let mut slots: Vec<(usize, usize)> = Vec::with_capacity(cap);
    let mut counts: Vec<usize> = Vec::with_capacity(cap);

    {
        let mut text_to_unique: HashMap<&str, usize> = HashMap::with_capacity(cap);
        for &orig_idx in unresolved {
            let text = raw_items[orig_idx].as_deref().unwrap_or_default();
            let u_idx = if let Some(&existing) = text_to_unique.get(text) {
                counts[existing] += 1;
                existing
            } else {
                let next = first_indices.len();
                text_to_unique.insert(text, next);
                first_indices.push(orig_idx);
                counts.push(1);
                next
            };
            slots.push((orig_idx, u_idx));
        }
    }

    let unique_texts: Vec<String> = first_indices
        .into_iter()
        .map(|idx| raw_items[idx].take().unwrap_or_default())
        .collect();
    (unique_texts, slots, counts)
}

fn read_state<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().expect("engine state lock poisoned")
}

fn write_state<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().expect("engine state lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicate_unresolved_tracks_unique_texts_slots_and_reference_counts() {
        let mut raw_items: Vec<Option<String>> = [
            "alpha", "skip1", "beta", "skip2", "alpha", "gamma", "skip3", "alpha",
        ]
        .into_iter()
        .map(|s| Some(s.to_owned()))
        .collect();
        let unresolved = [0, 2, 4, 5, 7];

        let (unique, slots, counts) = deduplicate_unresolved(&unresolved, &mut raw_items);
        assert_eq!(
            unique,
            vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()],
            "unique texts should preserve first-seen order"
        );
        assert_eq!(
            slots,
            vec![(0, 0), (2, 1), (4, 0), (5, 2), (7, 0)],
            "each original index should map to its unique slot"
        );
        assert_eq!(
            counts,
            vec![3, 1, 1],
            "reference counts should allow zero-clone move on last use"
        );
    }

    #[test]
    fn filter_skippable_marks_noise_and_target_language_items() {
        let mut raw_items: Vec<Option<String>> = vec![
            Some("   ".to_owned()),
            Some("/// 12345".to_owned()),
            Some("@brief 获取物品数量".to_owned()),
            Some("Reset state to empty".to_owned()),
        ];
        let mut results = vec![None; raw_items.len()];
        let (unresolved, skipped_count) = filter_skippable(
            &mut raw_items,
            "zh-CN",
            SkipTargetLang::Enabled,
            &mut results,
        );

        assert_eq!(
            unresolved,
            vec![3],
            "only English prose item should remain unresolved"
        );
        assert_eq!(
            skipped_count, 3,
            "blank, numeric noise, and Chinese Doxygen comment should all be skipped"
        );
        assert!(
            results[0].as_ref().is_some_and(|i| i.skipped),
            "blank item should be marked skipped"
        );
        assert!(
            results[2].as_ref().is_some_and(|i| i.skipped),
            "target-language item should be marked skipped"
        );
        assert!(
            results[3].is_none(),
            "unresolved item slot must remain None"
        );
    }

    #[test]
    fn chunk_indices_handles_oversized_single_item_and_zero_limits() {
        let cfg = BatchConfig {
            max_items: 0,
            max_chars: 0,
        };
        assert_eq!(
            chunk_indices(&[10, 20, 30], &cfg),
            vec![vec![0], vec![1], vec![2]],
            "zero batch limits must clamp safely to 1 item per chunk"
        );
        let normal = BatchConfig {
            max_items: 3,
            max_chars: 100,
        };
        assert_eq!(
            chunk_indices(&[40, 250, 30, 30, 30, 30], &normal),
            vec![vec![0], vec![1], vec![2, 3, 4], vec![5]],
            "oversized single item gets its own chunk without stalling subsequent packing"
        );
    }
}
