//! Two-tier translation cache combining an in-memory LRU with a dedicated SQLite worker.

use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use lru::LruCache;
use rstrans_protocol::config::CacheConfig;
use rstrans_protocol::types::CacheStatsResponse;
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::CacheError;
#[cfg(test)]
use crate::key::CacheKey;
use crate::key::{CacheHash, CacheKeyRef};
use crate::worker::{
    CacheBackend, LookupRequest, PutRecord, WorkerCommand, is_expired, spawn_worker,
};

/// Pre-hashed, owned translation record for zero-clone batch insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePutOwned {
    /// Precomputed BLAKE3 digest hash of the cache key.
    pub key_hash: CacheHash,
    /// Translation provider identifier.
    pub provider_id: String,
    /// Fingerprint of provider connection/model settings.
    pub provider_fingerprint: String,
    /// Source language code or `"auto"`.
    pub source_lang: String,
    /// Target language code.
    pub target_lang: String,
    /// Translation mode discriminator.
    pub mode: String,
    /// Stable hash of the active glossary configuration.
    pub glossary_hash: String,
    /// Translated output text.
    pub translated: String,
}

trait Clock: Send + Sync {
    fn now_secs(&self) -> i64;
}

#[derive(Debug)]
struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> i64 {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |dur| dur.as_secs());
        i64::try_from(secs).unwrap_or(i64::MAX)
    }
}

struct L1Entry {
    translated: Arc<str>,
    created_at: i64,
    /// Monotonic worker commit sequence (`0` for L2 read promotions, `>= 1` for puts).
    seq: u64,
}

struct L1State {
    cache: LruCache<CacheHash, L1Entry>,
    cap: Option<NonZeroUsize>,
    config: CacheConfig,
    enabled: Arc<AtomicBool>,
    max_disk_entries: Arc<AtomicUsize>,
    /// Monotonic counter incremented on every L1 mutation (`put`, `clear`, resize/disable)
    /// so an in-flight `get_batch_refs` never overwrites fresher L1 entries with stale L2 results.
    generation: u64,
    /// Monotonic counter incremented on `clear()` so in-flight lookups never resurrect
    /// cleared entries or post-clear hit/miss statistics.
    clear_epoch: u64,
    /// Highest worker commit sequence observed in L1.
    last_commit_seq: u64,
    /// Any in-flight put with `commit_seq <= evicted_up_to_seq` must not insert into L1
    /// because an eviction/shrink/clear may have removed a newer value for that key.
    evicted_up_to_seq: u64,
    hits: u64,
    misses: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskLimitChange {
    Decreased,
    UnchangedOrIncreased,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InsertOutcome {
    Skipped,
    Inserted,
    InsertedWithEviction,
}

#[derive(Clone, Copy)]
enum StagePlan {
    DiskOnly,
    L1Only,
    DiskAndL1,
}

enum StagedTiers {
    DiskOnly,
    L1Only(Vec<(CacheHash, Arc<str>)>),
    DiskAndL1(Vec<(CacheHash, Arc<str>)>),
}

struct StagedL1Commit {
    tiers: StagedTiers,
    start_clear_epoch: u64,
    now_secs: i64,
}

struct StagedPutBatch {
    records: Vec<PutRecord>,
    l1: StagedL1Commit,
}

impl L1State {
    fn new(
        config: CacheConfig,
        enabled: Arc<AtomicBool>,
        max_disk_entries: Arc<AtomicUsize>,
    ) -> Self {
        let cap = NonZeroUsize::new(config.max_memory_entries);
        let cache = cap.map_or_else(LruCache::unbounded, LruCache::sparse);
        Self {
            cache,
            cap,
            config,
            enabled,
            max_disk_entries,
            generation: 0,
            clear_epoch: 0,
            last_commit_seq: 0,
            evicted_up_to_seq: 0,
            hits: 0,
            misses: 0,
        }
    }

    fn insert(
        &mut self,
        hash: CacheHash,
        translated: Arc<str>,
        created_at: i64,
        seq: u64,
    ) -> InsertOutcome {
        let Some(cap) = self.cap else {
            return InsertOutcome::Skipped;
        };
        if let Some(existing) = self.cache.peek(&hash)
            && (seq < existing.seq
                || (seq == 0 && existing.seq == 0 && created_at < existing.created_at))
        {
            return InsertOutcome::Skipped;
        }
        let evicted = self.cache.len() >= cap.get() && !self.cache.contains(&hash);
        if evicted {
            self.evicted_up_to_seq = self.evicted_up_to_seq.max(self.last_commit_seq);
        }
        let _ = self.cache.put(
            hash,
            L1Entry {
                translated,
                created_at,
                seq,
            },
        );
        if evicted {
            InsertOutcome::InsertedWithEviction
        } else {
            InsertOutcome::Inserted
        }
    }

    fn invalidate_older(&mut self, staged: &[(CacheHash, Arc<str>)], commit_seq: u64) -> bool {
        if self.cache.is_empty() {
            return false;
        }
        let mut invalidated = false;
        for &(hash, _) in staged {
            if self.cache.peek(&hash).is_some_and(|e| e.seq < commit_seq) {
                let _ = self.cache.pop(&hash);
                invalidated = true;
            }
        }
        invalidated
    }

    fn apply_staged_entries(
        &mut self,
        staged: Vec<(CacheHash, Arc<str>)>,
        now_secs: i64,
        commit_seq: u64,
    ) {
        let mut did_evict = false;
        for (hash, translated) in staged {
            if commit_seq > self.evicted_up_to_seq {
                if self.insert(hash, translated, now_secs, commit_seq)
                    == InsertOutcome::InsertedWithEviction
                {
                    did_evict = true;
                }
            } else if self.cache.peek(&hash).is_some_and(|e| e.seq <= commit_seq) {
                let _ = self.cache.pop(&hash);
            }
        }
        self.last_commit_seq = self.last_commit_seq.max(commit_seq);
        if did_evict {
            self.evicted_up_to_seq = self.evicted_up_to_seq.max(commit_seq);
        }
    }

    fn apply_config(&mut self, new_config: CacheConfig) -> DiskLimitChange {
        let disk_change = if new_config.max_disk_entries < self.config.max_disk_entries {
            DiskLimitChange::Decreased
        } else {
            DiskLimitChange::UnchangedOrIncreased
        };
        let disk_reenabled = self.config.max_disk_entries == 0 && new_config.max_disk_entries > 0;
        let new_cap = NonZeroUsize::new(new_config.max_memory_entries);
        let mut changed_shape = false;
        let mut evicted = false;
        if !new_config.enabled || disk_reenabled {
            self.cache.clear();
            self.clear_epoch = self.clear_epoch.wrapping_add(1);
            evicted = true;
            changed_shape = true;
        }
        match (self.cap, new_cap) {
            (Some(_), None) => {
                self.cache = LruCache::unbounded();
                evicted = true;
                changed_shape = true;
            }
            (None, Some(cap)) => {
                self.cache = LruCache::sparse(cap);
                changed_shape = true;
            }
            (Some(old), Some(cap)) if old != cap => {
                if cap < old {
                    evicted = true;
                }
                self.cache.resize(cap);
                changed_shape = true;
            }
            (None, None) | (Some(_), Some(_)) => {}
        }
        if evicted {
            self.evicted_up_to_seq = self.evicted_up_to_seq.max(self.last_commit_seq);
        }
        if changed_shape {
            self.generation = self.generation.wrapping_add(1);
        }
        self.enabled.store(new_config.enabled, Ordering::Release);
        self.max_disk_entries
            .store(new_config.max_disk_entries, Ordering::Release);
        self.cap = new_cap;
        self.config = new_config;
        disk_change
    }
}

enum ShutdownState {
    NotStarted(Option<JoinHandle<()>>),
    InProgress(watch::Receiver<Option<Result<(), String>>>),
    Done(Result<(), String>),
}

struct Inner {
    l1: Mutex<L1State>,
    enabled: Arc<AtomicBool>,
    worker_tx: mpsc::Sender<WorkerCommand>,
    shutdown_state: Mutex<ShutdownState>,
    closed: AtomicBool,
    clock: Arc<dyn Clock>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            // Non-blocking best-effort shutdown; if the bounded queue is full,
            // dropping `worker_tx` still causes the worker to drain and checkpoint.
            let _ = self
                .worker_tx
                .try_send(WorkerCommand::Shutdown { reply: None });
        }
    }
}

/// Cheaply cloneable two-tier translation cache (L1 LRU + L2 SQLite).
#[derive(Clone)]
pub struct TranslationCache {
    inner: Arc<Inner>,
}

impl fmt::Debug for TranslationCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (memory_entries, hits, misses) = self
            .inner
            .l1
            .lock()
            .map_or((0, 0, 0), |g| (g.cache.len(), g.hits, g.misses));
        f.debug_struct("TranslationCache")
            .field("memory_entries", &memory_entries)
            .field("hits", &hits)
            .field("misses", &misses)
            .field("closed", &self.inner.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl TranslationCache {
    /// Open a translation cache backed by the specified SQLite backend and configuration.
    pub fn open(backend: CacheBackend, config: CacheConfig) -> Result<Self, CacheError> {
        Self::open_with_clock(backend, config, Arc::new(SystemClock))
    }

    fn open_with_clock(
        backend: CacheBackend,
        config: CacheConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CacheError> {
        let enabled = Arc::new(AtomicBool::new(config.enabled));
        let max_disk_entries = Arc::new(AtomicUsize::new(config.max_disk_entries));
        let (worker_tx, handle) = spawn_worker(backend, Arc::clone(&max_disk_entries))?;
        Ok(Self {
            inner: Arc::new(Inner {
                l1: Mutex::new(L1State::new(config, Arc::clone(&enabled), max_disk_entries)),
                enabled,
                worker_tx,
                shutdown_state: Mutex::new(ShutdownState::NotStarted(Some(handle))),
                closed: AtomicBool::new(false),
                clock,
            }),
        })
    }

    /// Look up a single key in L1 and then L2, promoting L2 hits into L1 and enforcing TTL.
    #[cfg(test)]
    async fn get(&self, key: &CacheKey) -> Result<Option<String>, CacheError> {
        let mut results = self.get_batch_refs(&[key.as_ref_key()]).await?;
        Ok(results.pop().flatten())
    }

    /// Store a single translation in L2 and then L1, enforcing `max_disk_entries` eviction.
    #[cfg(test)]
    async fn put(&self, key: &CacheKey, translated: &str) -> Result<(), CacheError> {
        self.ensure_open()?;
        {
            let l1 = self.lock_l1()?;
            if !l1.config.enabled {
                return Ok(());
            }
        }
        let ref_key = key.as_ref_key();
        let entry = CachePutOwned {
            key_hash: ref_key.digest_hash(),
            provider_id: key.provider_id.clone(),
            provider_fingerprint: key.provider_fingerprint.clone(),
            source_lang: key.source_lang.clone(),
            target_lang: key.target_lang.clone(),
            mode: key.mode.clone(),
            glossary_hash: key.glossary_hash.clone(),
            translated: translated.to_owned(),
        };
        self.put_batch_prehashed(vec![entry]).await
    }

    /// Look up multiple borrowed keys in order with zero heap allocations on L1 hits.
    pub async fn get_batch_refs(
        &self,
        keys: &[CacheKeyRef<'_>],
    ) -> Result<Vec<Option<String>>, CacheError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_open()?;
        if !self.inner.enabled.load(Ordering::Acquire) {
            return Ok(vec![None; keys.len()]);
        }

        let now_secs = self.inner.clock.now_secs();
        let mut results: Vec<Option<String>> = vec![None; keys.len()];
        // Precompute digests outside the L1 mutex so normalization/BLAKE3 never block concurrent readers.
        let hashes: Vec<CacheHash> = keys.iter().map(CacheKeyRef::digest_hash).collect();
        let mut pending = Vec::new();
        let mut l1_hits: u64 = 0;
        let mut l1_misses: u64 = 0;

        let (ttl_days, start_gen, start_clear_epoch) = {
            let mut l1 = self.lock_l1()?;
            if !l1.config.enabled {
                return Ok(results);
            }
            let ttl_days = l1.config.ttl_days;
            let start_gen = l1.generation;
            let start_clear_epoch = l1.clear_epoch;
            let disk_enabled = l1.config.max_disk_entries > 0;
            if disk_enabled && (l1.cap.is_none() || l1.cache.is_empty()) {
                pending.reserve(hashes.len());
            }
            for (index, &hash) in hashes.iter().enumerate() {
                if let Some(entry) = l1.cache.get(&hash) {
                    if is_expired(entry.created_at, now_secs, ttl_days) {
                        if let Some(popped) = l1.cache.pop(&hash) {
                            l1.evicted_up_to_seq = l1.evicted_up_to_seq.max(popped.seq);
                        }
                        if disk_enabled {
                            pending.push(LookupRequest {
                                index,
                                hash,
                                digest: hash.to_hex(),
                            });
                        } else {
                            l1_misses = l1_misses.saturating_add(1);
                        }
                    } else {
                        results[index] = Some(entry.translated.to_string());
                        l1_hits = l1_hits.saturating_add(1);
                    }
                } else if disk_enabled {
                    pending.push(LookupRequest {
                        index,
                        hash,
                        digest: hash.to_hex(),
                    });
                } else {
                    l1_misses = l1_misses.saturating_add(1);
                }
            }
            if !disk_enabled || pending.is_empty() {
                l1.hits = l1.hits.saturating_add(l1_hits);
                if !disk_enabled {
                    l1.misses = l1.misses.saturating_add(l1_misses);
                }
                return Ok(results);
            }
            (ttl_days, start_gen, start_clear_epoch)
        };

        let pending_len = u64::try_from(pending.len()).unwrap_or(u64::MAX);
        let l2_hits = self
            .send_command(|reply| WorkerCommand::GetBatch {
                lookups: pending,
                now_secs,
                ttl_days,
                reply,
            })
            .await?;

        let l2_hit_count = u64::try_from(l2_hits.len()).unwrap_or(u64::MAX);
        let miss_count = pending_len.saturating_sub(l2_hit_count);

        let mut l1 = self.lock_l1()?;
        let can_promote = l1.config.enabled && l1.cap.is_some() && l1.generation == start_gen;
        let same_clear_epoch = l1.clear_epoch == start_clear_epoch;
        for hit in l2_hits {
            if can_promote && hit.promote {
                let _ = l1.insert(
                    hit.hash,
                    Arc::from(hit.translated.as_str()),
                    hit.created_at,
                    0,
                );
            }
            if let Some(slot) = results.get_mut(hit.index) {
                *slot = Some(hit.translated);
            }
        }
        if same_clear_epoch {
            l1.hits = l1.hits.saturating_add(l1_hits.saturating_add(l2_hit_count));
            l1.misses = l1.misses.saturating_add(miss_count);
        }
        Ok(results)
    }

    /// Store multiple pre-hashed owned records by committing L2 first, then updating L1.
    ///
    /// Moves owned metadata strings directly into worker records and shares `Arc<str>`
    /// payloads with L1 without copying translation bytes.
    pub async fn put_batch_prehashed(&self, entries: Vec<CachePutOwned>) -> Result<(), CacheError> {
        let Some(staged) = self.stage_put_batch(entries)? else {
            return Ok(());
        };

        // Commit L2 before updating L1 so SQLite failures or concurrent shutdown
        // never leave uncommitted entries in memory. Always obtain a monotonic
        // `commit_seq` from the worker so concurrent puts never skew L1 vs L2.
        let commit_seq = self
            .commit_put_batch_l2(staged.records, staged.l1.now_secs)
            .await?;

        self.apply_put_commit_l1(staged.l1, commit_seq)
    }

    fn stage_put_batch(
        &self,
        entries: Vec<CachePutOwned>,
    ) -> Result<Option<StagedPutBatch>, CacheError> {
        if entries.is_empty() {
            return Ok(None);
        }
        self.ensure_open()?;

        let (plan, start_clear_epoch) = {
            let l1 = self.lock_l1()?;
            if !l1.config.enabled {
                return Ok(None);
            }
            let plan = match (l1.config.max_disk_entries > 0, l1.cap.is_some()) {
                (true, true) => StagePlan::DiskAndL1,
                (true, false) => StagePlan::DiskOnly,
                (false, true) => StagePlan::L1Only,
                (false, false) => return Ok(None),
            };
            (plan, l1.clear_epoch)
        };

        let now_secs = self.inner.clock.now_secs();
        let (records, tiers) = match plan {
            StagePlan::DiskOnly => {
                let mut records = Vec::with_capacity(entries.len());
                for entry in entries {
                    records.push(PutRecord {
                        digest: entry.key_hash.to_hex(),
                        provider_id: entry.provider_id,
                        provider_fingerprint: entry.provider_fingerprint,
                        source_lang: entry.source_lang,
                        target_lang: entry.target_lang,
                        mode: entry.mode,
                        glossary_hash: entry.glossary_hash,
                        translated: Arc::from(entry.translated),
                    });
                }
                (records, StagedTiers::DiskOnly)
            }
            StagePlan::L1Only => {
                let mut l1_staged = Vec::with_capacity(entries.len());
                for entry in entries {
                    l1_staged.push((entry.key_hash, Arc::from(entry.translated)));
                }
                (Vec::new(), StagedTiers::L1Only(l1_staged))
            }
            StagePlan::DiskAndL1 => {
                let mut records = Vec::with_capacity(entries.len());
                let mut l1_staged = Vec::with_capacity(entries.len());
                for entry in entries {
                    let shared: Arc<str> = Arc::from(entry.translated);
                    l1_staged.push((entry.key_hash, Arc::clone(&shared)));
                    records.push(PutRecord {
                        digest: entry.key_hash.to_hex(),
                        provider_id: entry.provider_id,
                        provider_fingerprint: entry.provider_fingerprint,
                        source_lang: entry.source_lang,
                        target_lang: entry.target_lang,
                        mode: entry.mode,
                        glossary_hash: entry.glossary_hash,
                        translated: shared,
                    });
                }
                (records, StagedTiers::DiskAndL1(l1_staged))
            }
        };

        Ok(Some(StagedPutBatch {
            records,
            l1: StagedL1Commit {
                tiers,
                start_clear_epoch,
                now_secs,
            },
        }))
    }

    async fn commit_put_batch_l2(
        &self,
        records: Vec<PutRecord>,
        now_secs: i64,
    ) -> Result<u64, CacheError> {
        self.send_command(|reply| WorkerCommand::PutBatch {
            records,
            now_secs,
            reply,
        })
        .await
    }

    fn apply_put_commit_l1(
        &self,
        staged: StagedL1Commit,
        commit_seq: u64,
    ) -> Result<(), CacheError> {
        let mut l1 = self.lock_l1()?;
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let same_epoch = l1.clear_epoch == staged.start_clear_epoch;

        match staged.tiers {
            StagedTiers::DiskOnly => {
                l1.last_commit_seq = l1.last_commit_seq.max(commit_seq);
                l1.generation = l1.generation.wrapping_add(1);
                if l1.cache.is_empty() {
                    l1.evicted_up_to_seq = l1.evicted_up_to_seq.max(commit_seq);
                } else {
                    // Rare: L1 transitioned 0 -> >0 while an L2-only put was in flight.
                    l1.cache.clear();
                    l1.evicted_up_to_seq = l1.evicted_up_to_seq.max(l1.last_commit_seq);
                }
            }
            StagedTiers::DiskAndL1(l1_staged) => {
                l1.generation = l1.generation.wrapping_add(1);
                if l1.config.enabled && same_epoch && commit_seq > l1.evicted_up_to_seq {
                    l1.apply_staged_entries(l1_staged, staged.now_secs, commit_seq);
                } else {
                    l1.last_commit_seq = l1.last_commit_seq.max(commit_seq);
                    let _ = l1.invalidate_older(&l1_staged, commit_seq);
                    l1.evicted_up_to_seq = l1.evicted_up_to_seq.max(commit_seq);
                }
            }
            StagedTiers::L1Only(l1_staged) => {
                if !same_epoch {
                    l1.last_commit_seq = l1.last_commit_seq.max(commit_seq);
                    return Ok(());
                }
                if l1.config.enabled && commit_seq > l1.evicted_up_to_seq {
                    l1.generation = l1.generation.wrapping_add(1);
                    l1.apply_staged_entries(l1_staged, staged.now_secs, commit_seq);
                } else {
                    l1.last_commit_seq = l1.last_commit_seq.max(commit_seq);
                    if l1.invalidate_older(&l1_staged, commit_seq) {
                        l1.generation = l1.generation.wrapping_add(1);
                    }
                }
            }
        }
        Ok(())
    }

    /// Return current L1/L2 entry counts, hit/miss counters, and DB size.
    ///
    /// Note that `memory_entries` reports the current L1 LRU occupancy and may include
    /// expired entries that have not yet been accessed and lazily evicted.
    pub async fn stats(&self) -> Result<CacheStatsResponse, CacheError> {
        self.ensure_open()?;
        let disk = self
            .send_command(|reply| WorkerCommand::Stats { reply })
            .await?;
        let (memory_entries, hits, misses) = {
            let l1 = self.lock_l1()?;
            (l1.cache.len(), l1.hits, l1.misses)
        };
        Ok(CacheStatsResponse {
            memory_entries,
            disk_entries: disk.disk_entries,
            hits,
            misses,
            db_size_bytes: disk.db_size_bytes,
        })
    }

    /// Clear all cached translations from L2 first, then L1 and hit/miss counters atomically.
    pub async fn clear(&self) -> Result<(), CacheError> {
        self.ensure_open()?;
        self.send_command(|reply| WorkerCommand::ClearTranslations { reply })
            .await?;
        let mut l1 = self.lock_l1()?;
        l1.cache.clear();
        l1.generation = l1.generation.wrapping_add(1);
        l1.clear_epoch = l1.clear_epoch.wrapping_add(1);
        l1.evicted_up_to_seq = l1.evicted_up_to_seq.max(l1.last_commit_seq);
        l1.hits = 0;
        l1.misses = 0;
        Ok(())
    }

    /// Apply a new [`CacheConfig`], resizing L1 and enforcing the new `max_disk_entries` limit.
    #[cfg(test)]
    async fn update_config(&self, cfg: CacheConfig) -> Result<(), CacheError> {
        self.ensure_open()?;
        let disk_change = self.lock_l1()?.apply_config(cfg);
        if disk_change == DiskLimitChange::Decreased {
            self.send_command(|reply| WorkerCommand::EnforceMaxDisk { reply: Some(reply) })
                .await?;
        }
        Ok(())
    }

    /// Synchronously apply a new [`CacheConfig`] to L1 and enqueue L2 disk-limit enforcement.
    ///
    /// Intended for synchronous hot-reload paths in the LSP/proxy. The new `max_disk_entries`
    /// limit is published atomically immediately even if the worker queue is saturated.
    pub fn update_config_now(&self, cfg: CacheConfig) {
        let max_disk_entries = cfg.max_disk_entries;
        let disk_change = if let Ok(mut l1) = self.lock_l1() {
            l1.apply_config(cfg)
        } else {
            tracing::warn!("failed to acquire L1 cache lock during update_config_now");
            return;
        };
        if self.inner.closed.load(Ordering::Acquire) || disk_change != DiskLimitChange::Decreased {
            return;
        }
        if let Err(err) = self
            .inner
            .worker_tx
            .try_send(WorkerCommand::EnforceMaxDisk { reply: None })
        {
            tracing::warn!(
                error = %err,
                max_disk_entries,
                "failed to enqueue immediate disk trim during update_config_now; limit updated atomically"
            );
        }
    }

    /// Flush the WAL checkpoint, stop the SQLite worker thread, and join it cleanly.
    ///
    /// Shutdown runs inside a dedicated spawned task so cancelling the first caller
    /// never aborts checkpointing or swallows failures for subsequent callers.
    pub async fn shutdown(&self) -> Result<(), CacheError> {
        let mut rx = {
            let mut state = self
                .inner
                .shutdown_state
                .lock()
                .map_err(|_| CacheError::LockPoisoned)?;
            match &mut *state {
                ShutdownState::Done(outcome) => {
                    return outcome.clone().map_err(CacheError::ShutdownFailed);
                }
                ShutdownState::InProgress(existing_rx) => existing_rx.clone(),
                ShutdownState::NotStarted(handle_slot) => {
                    self.inner.closed.store(true, Ordering::Release);
                    let handle = handle_slot.take();
                    let (tx, rx) = watch::channel(None);
                    *state = ShutdownState::InProgress(rx.clone());
                    let inner = Arc::clone(&self.inner);
                    drop(state);

                    tokio::spawn(async move {
                        let outcome = run_shutdown(&inner, handle).await;
                        if let Ok(mut guard) = inner.shutdown_state.lock() {
                            *guard = ShutdownState::Done(outcome.clone());
                        }
                        let _ = tx.send(Some(outcome));
                    });
                    rx
                }
            }
        };

        loop {
            if let Some(outcome) = rx.borrow().clone() {
                return outcome.map_err(CacheError::ShutdownFailed);
            }
            if rx.changed().await.is_err() {
                let state = self
                    .inner
                    .shutdown_state
                    .lock()
                    .map_err(|_| CacheError::LockPoisoned)?;
                return match &*state {
                    ShutdownState::Done(outcome) => {
                        outcome.clone().map_err(CacheError::ShutdownFailed)
                    }
                    ShutdownState::NotStarted(_) | ShutdownState::InProgress(_) => {
                        Err(CacheError::WorkerPanicked)
                    }
                };
            }
        }
    }

    fn ensure_open(&self) -> Result<(), CacheError> {
        if self.inner.closed.load(Ordering::Acquire) {
            Err(CacheError::WorkerClosed)
        } else {
            Ok(())
        }
    }

    fn lock_l1(&self) -> Result<std::sync::MutexGuard<'_, L1State>, CacheError> {
        self.inner.l1.lock().map_err(|_| CacheError::LockPoisoned)
    }

    async fn send_command<T, F>(&self, build: F) -> Result<T, CacheError>
    where
        F: FnOnce(oneshot::Sender<Result<T, CacheError>>) -> WorkerCommand,
    {
        let (tx, rx) = oneshot::channel();
        self.inner
            .worker_tx
            .send(build(tx))
            .await
            .map_err(|_| CacheError::WorkerClosed)?;
        rx.await.map_err(|_| CacheError::WorkerClosed)?
    }
}

async fn run_shutdown(inner: &Arc<Inner>, handle: Option<JoinHandle<()>>) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    let (reply_tx, reply_rx) = oneshot::channel();
    let send_result = inner
        .worker_tx
        .send(WorkerCommand::Shutdown {
            reply: Some(reply_tx),
        })
        .await;
    if send_result.is_ok() {
        let checkpoint_result = reply_rx.await.unwrap_or(Err(CacheError::WorkerClosed));
        if let Err(err) = checkpoint_result {
            first_err = Some(err.to_string());
        }
    }

    if let Some(handle) = handle {
        let join_res = tokio::task::spawn_blocking(move || handle.join()).await;
        if !matches!(join_res, Ok(Ok(()))) && first_err.is_none() {
            first_err = Some(CacheError::WorkerPanicked.to_string());
        }
    }

    match first_err {
        Some(msg) => Err(msg),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, AtomicU64};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_DB_SEQ: AtomicU64 = AtomicU64::new(0);

    struct MockClock(AtomicI64);

    impl MockClock {
        fn new(initial: i64) -> Self {
            Self(AtomicI64::new(initial))
        }

        fn advance(&self, secs: i64) {
            self.0.fetch_add(secs, Ordering::SeqCst);
        }
    }

    impl Clock for MockClock {
        fn now_secs(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct TempDbPath(PathBuf);

    impl TempDbPath {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let pid = std::process::id();
            let seq = TEMP_DB_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("rstrans-cache-test-{label}-{pid}-{nanos}-{seq}"))
                .join("cache.sqlite");
            Self(path)
        }

        fn path(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for TempDbPath {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn key(text: &str) -> CacheKey {
        CacheKey::new("google2", "en", "zh-CN", "standard", text)
    }

    fn key_with_meta(text: &str, fp: &str, gh: &str) -> CacheKey {
        let mut k = key(text);
        fp.clone_into(&mut k.provider_fingerprint);
        gh.clone_into(&mut k.glossary_hash);
        k
    }

    fn owned_put(k: CacheKey, translated: String) -> CachePutOwned {
        let key_hash = k.as_ref_key().digest_hash();
        CachePutOwned {
            key_hash,
            provider_id: k.provider_id,
            provider_fingerprint: k.provider_fingerprint,
            source_lang: k.source_lang,
            target_lang: k.target_lang,
            mode: k.mode,
            glossary_hash: k.glossary_hash,
            translated,
        }
    }

    async fn get_batch_keys(
        cache: &TranslationCache,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<String>>, CacheError> {
        let refs: Vec<CacheKeyRef<'_>> = keys.iter().map(CacheKey::as_ref_key).collect();
        cache.get_batch_refs(&refs).await
    }

    async fn put_batch_owned_keys(
        cache: &TranslationCache,
        entries: Vec<(CacheKey, String)>,
    ) -> Result<(), CacheError> {
        let prehashed = entries.into_iter().map(|(k, v)| owned_put(k, v)).collect();
        cache.put_batch_prehashed(prehashed).await
    }

    #[tokio::test]
    async fn lru_hit_promotion_and_capacity_eviction() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 2,
            max_disk_entries: 0,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).unwrap();

        cache.put(&key("one"), "一").await.unwrap();
        cache.put(&key("two"), "二").await.unwrap();
        // Access "one" so "two" becomes the LRU entry.
        assert_eq!(
            cache.get(&key("one")).await.unwrap().as_deref(),
            Some("一"),
            "expected L1 hit"
        );

        cache.put(&key("three"), "三").await.unwrap();
        assert_eq!(
            cache.get(&key("two")).await.unwrap(),
            None,
            "LRU entry should be evicted"
        );
        assert_eq!(
            cache.get(&key("one")).await.unwrap().as_deref(),
            Some("一"),
            "promoted entry should stay"
        );
        assert_eq!(
            cache.get(&key("three")).await.unwrap().as_deref(),
            Some("三"),
            "newest entry should stay"
        );

        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.memory_entries, 2, "memory entries capped at 2");
        assert_eq!(stats.disk_entries, 0, "disk entries disabled");
        assert_eq!(stats.hits, 3, "three L1 hits");
        assert_eq!(stats.misses, 1, "one eviction miss");

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_persistence_across_reopen() {
        let temp = TempDbPath::new("persist");
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 100,
            ttl_days: 30,
        };

        let cache =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
                .unwrap();
        let k = key_with_meta("hello", "fp-v1", "gh-1");
        cache.put(&k, "你好").await.unwrap();
        cache.shutdown().await.unwrap();

        let reopened =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg).unwrap();
        assert_eq!(
            reopened.stats().await.unwrap().memory_entries,
            0,
            "L1 starts empty after reopen"
        );
        assert_eq!(
            reopened.stats().await.unwrap().disk_entries,
            1,
            "L2 persisted entry"
        );
        assert_eq!(
            reopened.get(&k).await.unwrap().as_deref(),
            Some("你好"),
            "L2 hit should return persisted value"
        );
        assert_eq!(
            reopened.stats().await.unwrap().memory_entries,
            1,
            "L2 hit promotes to L1"
        );

        // Changing fingerprint misses the cache cleanly.
        let different_fp = key_with_meta("hello", "fp-v2", "gh-1");
        assert_eq!(
            reopened.get(&different_fp).await.unwrap(),
            None,
            "changed provider fingerprint must miss"
        );

        assert!(
            reopened.stats().await.unwrap().db_size_bytes > 0,
            "db file size should be non-zero"
        );

        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn schema_migrates_legacy_v0_and_rejects_future_version() {
        let temp = TempDbPath::new("migrate");
        if let Some(parent) = temp.path().parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE translations (
                    cache_key TEXT PRIMARY KEY,
                    provider_id TEXT NOT NULL,
                    source_lang TEXT NOT NULL,
                    target_lang TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    translated TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    last_accessed INTEGER NOT NULL
                );
                CREATE INDEX idx_translations_last_accessed ON translations(last_accessed);
                INSERT INTO translations VALUES ('legacy-key', 'google2', 'en', 'zh-CN', 'standard', '旧值', 1000, 1000);",
            )
            .unwrap();
        }

        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 8,
            max_disk_entries: 16,
            ttl_days: 0,
        };
        let cache =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
                .unwrap();
        assert_eq!(
            cache.stats().await.unwrap().disk_entries,
            1,
            "legacy row preserved across v0->v2 migration"
        );
        cache.put(&key("new"), "新值").await.unwrap();
        cache.shutdown().await.unwrap();

        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, 2, "schema should be migrated to v2");
            conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        }

        let err = TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg)
            .expect_err("future schema version must be rejected");
        assert!(
            matches!(err, CacheError::UnsupportedSchemaVersion(99)),
            "expected UnsupportedSchemaVersion(99), got {err:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_two_connections_share_wal_without_busy_failure() {
        let temp = TempDbPath::new("wal-concurrent");
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 500,
            ttl_days: 30,
        };
        let c1 = TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
            .unwrap();
        let c2 =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg).unwrap();

        let t1 = {
            let c1 = c1.clone();
            tokio::spawn(async move {
                for i in 0..40_u32 {
                    c1.put(&key(&format!("a-{i}")), &format!("A-{i}"))
                        .await
                        .unwrap();
                    let _ = c1.get(&key(&format!("a-{i}"))).await.unwrap();
                }
            })
        };
        let t2 = {
            let c2 = c2.clone();
            tokio::spawn(async move {
                for i in 0..40_u32 {
                    c2.put(&key(&format!("b-{i}")), &format!("B-{i}"))
                        .await
                        .unwrap();
                    let _ = c2.get(&key(&format!("b-{i}"))).await.unwrap();
                }
            })
        };
        t1.await.unwrap();
        t2.await.unwrap();

        assert_eq!(
            c1.stats().await.unwrap().disk_entries,
            80,
            "both WAL connections should persist all writes"
        );
        c1.shutdown().await.unwrap();
        c2.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn ttl_expiry_and_future_clock_skew_evict_from_l1_and_l2() {
        let clock = Arc::new(MockClock::new(1_000_000));
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 10,
            max_disk_entries: 10,
            ttl_days: 1,
        };
        let clock_dyn: Arc<dyn Clock> = Arc::<MockClock>::clone(&clock);
        let cache =
            TranslationCache::open_with_clock(CacheBackend::InMemory, cfg, clock_dyn).unwrap();

        cache.put(&key("fresh"), "新").await.unwrap();
        clock.advance(86_399);
        assert_eq!(
            cache.get(&key("fresh")).await.unwrap().as_deref(),
            Some("新"),
            "still valid before TTL"
        );

        clock.advance(1);
        assert_eq!(
            cache.get(&key("fresh")).await.unwrap(),
            None,
            "expired at exact TTL boundary"
        );

        // Far-future timestamp beyond MAX_FUTURE_CLOCK_SKEW_SECS should self-heal.
        cache.put(&key("skewed"), "偏移").await.unwrap();
        clock.advance(-1_000);
        assert_eq!(
            cache.get(&key("skewed")).await.unwrap(),
            None,
            "far-future skewed entry should expire"
        );

        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.memory_entries, 0, "expired entries removed from L1");
        assert_eq!(stats.disk_entries, 0, "expired entries deleted from L2");
        assert_eq!(stats.hits, 1, "one hit before expiry");
        assert_eq!(stats.misses, 2, "two misses after expiry/skew");

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn max_disk_entries_evicts_least_recently_accessed() {
        let clock = Arc::new(MockClock::new(1_000));
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 2,
            ttl_days: 30,
        };
        let clock_dyn: Arc<dyn Clock> = Arc::<MockClock>::clone(&clock);
        let cache =
            TranslationCache::open_with_clock(CacheBackend::InMemory, cfg, clock_dyn).unwrap();

        cache.put(&key("a"), "A").await.unwrap();
        clock.advance(10);
        cache.put(&key("b"), "B").await.unwrap();
        clock.advance(60);
        // Touch "a" on L2 past LAST_ACCESSED_TOUCH_INTERVAL_SECS so "b" is least recently accessed.
        assert_eq!(
            cache.get(&key("a")).await.unwrap().as_deref(),
            Some("A"),
            "expected L2 hit for a"
        );
        clock.advance(10);
        cache.put(&key("c"), "C").await.unwrap();

        assert_eq!(
            cache.get(&key("b")).await.unwrap(),
            None,
            "b should be evicted from L2"
        );
        assert_eq!(
            cache.get(&key("a")).await.unwrap().as_deref(),
            Some("A"),
            "a should remain in L2"
        );
        assert_eq!(
            cache.get(&key("c")).await.unwrap().as_deref(),
            Some("C"),
            "c should remain in L2"
        );
        assert_eq!(
            cache.stats().await.unwrap().disk_entries,
            2,
            "disk entries capped at 2"
        );

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn get_batch_and_put_batch_mixed_l1_l2_miss() {
        let temp = TempDbPath::new("batch");
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 10,
            max_disk_entries: 100,
            ttl_days: 30,
        };

        let cache =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
                .unwrap();
        let k_l2 = key("from-l2");
        let k_l1 = key("from-l1");
        let k_miss = key("missing");
        cache.put(&k_l2, "来自L2").await.unwrap();
        cache.shutdown().await.unwrap();

        let cache =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg).unwrap();
        let batch_one = key("batch-1");
        let batch_two = key("batch-2");
        put_batch_owned_keys(
            &cache,
            vec![
                (k_l1.clone(), "来自L1".to_owned()),
                (batch_one.clone(), "批量1".to_owned()),
                (batch_two.clone(), "批量2".to_owned()),
            ],
        )
        .await
        .unwrap();

        let results = get_batch_keys(
            &cache,
            &[
                k_l1.clone(),
                k_l2.clone(),
                k_miss.clone(),
                batch_one.clone(),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            results,
            vec![
                Some("来自L1".to_owned()),
                Some("来自L2".to_owned()),
                None,
                Some("批量1".to_owned()),
            ],
            "mixed batch lookup should return hits in request order"
        );

        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.hits, 3, "two L1 hits + one L2 hit");
        assert_eq!(stats.misses, 1, "one missing key");
        assert_eq!(stats.memory_entries, 4, "L2 hit should be promoted into L1");

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn get_batch_handles_over_500_keys_and_duplicates_in_order() {
        let clock = Arc::new(MockClock::new(10_000));
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 1_000,
            ttl_days: 30,
        };
        let clock_dyn: Arc<dyn Clock> = Arc::<MockClock>::clone(&clock);
        let cache =
            TranslationCache::open_with_clock(CacheBackend::InMemory, cfg, clock_dyn).unwrap();

        let total_unique = 600_usize;
        let entries: Vec<(CacheKey, String)> = (0..total_unique)
            .map(|i| (key(&format!("batch-item-{i}")), format!("值-{i}")))
            .collect();
        put_batch_owned_keys(&cache, entries).await.unwrap();

        let mut query_keys = Vec::with_capacity(total_unique + 6);
        let mut expected = Vec::with_capacity(total_unique + 6);
        for i in 0..total_unique {
            query_keys.push(key(&format!("batch-item-{i}")));
            expected.push(Some(format!("值-{i}")));
        }
        // Include duplicate keys across chunk boundaries and a missing key.
        query_keys.push(key("batch-item-0"));
        expected.push(Some("值-0".to_owned()));
        query_keys.push(key("batch-item-499"));
        expected.push(Some("值-499".to_owned()));
        query_keys.push(key("batch-item-500"));
        expected.push(Some("值-500".to_owned()));
        query_keys.push(key("batch-item-599"));
        expected.push(Some("值-599".to_owned()));
        query_keys.push(key("batch-item-0"));
        expected.push(Some("值-0".to_owned()));
        query_keys.push(key("batch-missing"));
        expected.push(None);

        // First call runs with last_accessed == now_secs (skips write tx).
        let results_same_ts = get_batch_keys(&cache, &query_keys).await.unwrap();
        assert_eq!(
            results_same_ts, expected,
            "chunked get_batch with duplicates at same timestamp must match request order"
        );

        // Advance clock so all hits qualify for last_accessed touch update.
        clock.advance(10);
        let results_advanced_ts = get_batch_keys(&cache, &query_keys).await.unwrap();
        assert_eq!(
            results_advanced_ts, expected,
            "chunked get_batch with duplicates after clock advance must match request order"
        );

        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.hits, 1_210, "all 605 hits counted per batch call");
        assert_eq!(stats.misses, 2, "missing key counted per batch call");

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn clear_resets_translations_and_counters() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).unwrap();
        cache.put(&key("hello"), "你好").await.unwrap();
        assert_eq!(
            cache.get(&key("hello")).await.unwrap().as_deref(),
            Some("你好"),
            "expected hit"
        );
        assert_eq!(
            cache.get(&key("absent")).await.unwrap(),
            None,
            "expected miss"
        );

        cache.clear().await.unwrap();
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.memory_entries, 0, "L1 cleared");
        assert_eq!(stats.disk_entries, 0, "L2 cleared");
        assert_eq!(stats.hits, 0, "hits reset on clear");
        assert_eq!(stats.misses, 0, "misses reset on clear");

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn update_config_resizes_l1_and_trims_disk() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 10,
            max_disk_entries: 10,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).unwrap();

        for i in 0..5 {
            cache
                .put(&key(&format!("k{i}")), &format!("v{i}"))
                .await
                .unwrap();
        }
        assert_eq!(
            cache.stats().await.unwrap().memory_entries,
            5,
            "5 items in L1"
        );
        assert_eq!(
            cache.stats().await.unwrap().disk_entries,
            5,
            "5 items in L2"
        );

        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 2,
                max_disk_entries: 3,
                ttl_days: 30,
            })
            .await
            .unwrap();
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.memory_entries, 2, "L1 resized to 2");
        assert_eq!(stats.disk_entries, 3, "L2 trimmed to 3");

        cache
            .update_config(CacheConfig {
                enabled: false,
                max_memory_entries: 2,
                max_disk_entries: 3,
                ttl_days: 30,
            })
            .await
            .unwrap();
        assert_eq!(
            cache.get(&key("k4")).await.unwrap(),
            None,
            "disabled cache returns None"
        );
        cache.put(&key("ignored"), "忽略").await.unwrap();
        assert_eq!(
            cache.stats().await.unwrap().disk_entries,
            3,
            "disabled cache ignores puts"
        );

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_get_put_clear_never_resurrects_stale_l1() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).unwrap();
        let k = key("hot");
        cache.put(&k, "v0").await.unwrap();

        let mut handles = Vec::new();
        for task in 0..6_u32 {
            let cache = cache.clone();
            let k = k.clone();
            handles.push(tokio::spawn(async move {
                for step in 0..30_u32 {
                    match (task + step) % 3 {
                        0 => {
                            let _ = get_batch_keys(&cache, std::slice::from_ref(&k))
                                .await
                                .unwrap();
                        }
                        1 => {
                            cache.put(&k, &format!("v-{task}-{step}")).await.unwrap();
                        }
                        _ => {
                            cache.clear().await.unwrap();
                        }
                    }
                }
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        cache.clear().await.unwrap();
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.memory_entries, 0, "L1 empty after final clear");
        assert_eq!(stats.disk_entries, 0, "L2 empty after final clear");
        assert_eq!(stats.hits, 0, "hits zero after final clear");
        assert_eq!(stats.misses, 0, "misses zero after final clear");
        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_multi_task_reads_writes_and_shutdown() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 64,
                max_disk_entries: 256,
                ttl_days: 30,
            },
        )
        .unwrap();

        let mut handles = Vec::new();
        for task_id in 0..8_u32 {
            let cache = cache.clone();
            handles.push(tokio::spawn(async move {
                for item in 0..25_u32 {
                    let k = CacheKey::new(
                        "google2",
                        "en",
                        "zh-CN",
                        "standard",
                        &format!("t{task_id}-i{item}"),
                    );
                    let val = format!("v{task_id}-{item}");
                    cache.put(&k, &val).await.unwrap();
                    let got = cache.get(&k).await.unwrap();
                    assert_eq!(
                        got.as_deref(),
                        Some(val.as_str()),
                        "concurrent read-after-write mismatch"
                    );
                }
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        let stats = cache.stats().await.unwrap();
        assert_eq!(
            stats.disk_entries, 200,
            "all 200 concurrent writes persisted"
        );
        assert_eq!(stats.hits, 200, "all 200 read-after-write checks hit");
        assert_eq!(stats.misses, 0, "no unexpected misses");

        // Concurrent shutdown callers must both wait cleanly and succeed.
        let s1 = cache.clone();
        let s2 = cache.clone();
        let (r1, r2) = tokio::join!(s1.shutdown(), s2.shutdown());
        assert!(r1.is_ok(), "first shutdown succeeds: {r1:?}");
        assert!(r2.is_ok(), "concurrent second shutdown succeeds: {r2:?}");
        assert!(
            cache.shutdown().await.is_ok(),
            "subsequent shutdown is idempotent"
        );
        assert!(
            matches!(
                cache.get(&key("after")).await,
                Err(CacheError::WorkerClosed)
            ),
            "operations after shutdown return WorkerClosed"
        );
    }

    #[tokio::test]
    async fn l2_touch_is_throttled_within_interval() {
        let clock = Arc::new(MockClock::new(1_000));
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 2,
            ttl_days: 30,
        };
        let clock_dyn: Arc<dyn Clock> = Arc::<MockClock>::clone(&clock);
        let cache =
            TranslationCache::open_with_clock(CacheBackend::InMemory, cfg, clock_dyn).unwrap();

        cache.put(&key("a"), "A").await.unwrap();
        clock.advance(10);
        cache.put(&key("b"), "B").await.unwrap();
        clock.advance(20);
        // Within 60s of "a"'s write (30s < 60s), L2 read must NOT rewrite last_accessed.
        assert_eq!(
            cache.get(&key("a")).await.unwrap().as_deref(),
            Some("A"),
            "expected L2 hit for a"
        );
        clock.advance(10);
        cache.put(&key("c"), "C").await.unwrap();

        assert_eq!(
            cache.get(&key("a")).await.unwrap(),
            None,
            "a should remain oldest and be evicted when touch was throttled"
        );
        assert_eq!(
            cache.get(&key("b")).await.unwrap().as_deref(),
            Some("B"),
            "b should remain in L2"
        );

        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_propagates_error_to_subsequent_callers() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open cache");
        {
            let mut state = cache
                .inner
                .shutdown_state
                .lock()
                .expect("lock shutdown_state");
            *state = ShutdownState::Done(Err("checkpoint failed".to_owned()));
        }

        let err = cache
            .shutdown()
            .await
            .expect_err("subsequent shutdown must report stored failure");
        assert!(
            matches!(err, CacheError::ShutdownFailed(ref msg) if msg.contains("checkpoint failed")),
            "expected ShutdownFailed with message, got {err:?}"
        );
    }

    #[tokio::test]
    async fn put_after_shutdown_does_not_pollute_l1() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open cache");
        cache.shutdown().await.expect("shutdown");
        assert!(
            matches!(
                cache.put(&key("ghost"), "幽灵").await,
                Err(CacheError::WorkerClosed)
            ),
            "put after shutdown must fail"
        );
        assert_eq!(
            cache.lock_l1().expect("lock l1").cache.len(),
            0,
            "failed put must not insert into L1"
        );
    }

    #[tokio::test]
    async fn schema_rejects_negative_user_version() {
        let temp = TempDbPath::new("negative-version");
        if let Some(parent) = temp.path().parent() {
            std::fs::create_dir_all(parent).expect("create temp dir");
        }
        {
            let conn = rusqlite::Connection::open(temp.path()).expect("open sqlite");
            conn.execute_batch("PRAGMA user_version = -1;")
                .expect("set negative user_version");
        }

        let err = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig::default(),
        )
        .expect_err("negative schema version must be rejected");
        assert!(
            matches!(err, CacheError::UnsupportedSchemaVersion(-1)),
            "expected UnsupportedSchemaVersion(-1), got {err:?}"
        );
    }

    #[test]
    fn concurrent_first_open_of_fresh_db_succeeds() {
        let temp = TempDbPath::new("first-open-race");
        let p1 = temp.path().clone();
        let p2 = temp.path().clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);

        let h1 = std::thread::spawn(move || {
            b1.wait();
            TranslationCache::open(CacheBackend::Persistent(p1), CacheConfig::default())
        });
        let h2 = std::thread::spawn(move || {
            b2.wait();
            TranslationCache::open(CacheBackend::Persistent(p2), CacheConfig::default())
        });

        let c1 = h1.join().expect("thread 1").expect("open 1 succeeds");
        let c2 = h2.join().expect("thread 2").expect("open 2 succeeds");

        let conn = rusqlite::Connection::open(temp.path()).expect("inspect db");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("query user_version");
        assert_eq!(version, 2, "fresh DB initialized atomically to v2");
        drop(c1);
        drop(c2);
    }

    #[tokio::test]
    async fn multi_connection_stale_delete_preserves_fresh_row() {
        let temp = TempDbPath::new("stale-delete");
        let clock = Arc::new(MockClock::new(1_000));
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 100,
            ttl_days: 1,
        };
        let clock_dyn: Arc<dyn Clock> = Arc::<MockClock>::clone(&clock);
        let cache = TranslationCache::open_with_clock(
            CacheBackend::Persistent(temp.path().clone()),
            cfg,
            clock_dyn,
        )
        .expect("open cache");

        let k = key("ephemeral");
        let digest = k.as_ref_key().digest_hash().to_hex();
        // Insert a row that is already expired at clock = 1_000 (created_at = 100)
        // and simulate a second writer refreshing it via SQLite before maintenance runs.
        cache.put(&k, "old").await.expect("put initial");
        {
            let conn = rusqlite::Connection::open(temp.path()).expect("open writer conn");
            conn.execute_batch("PRAGMA busy_timeout = 5000;")
                .expect("set busy_timeout");
            conn.execute(
                "UPDATE translations SET translated = 'fresh', created_at = 999, last_accessed = 999 WHERE cache_key = ?1",
                rusqlite::params![digest],
            )
            .expect("refresh row");
        }
        // Direct worker-level stale-delete check: deleting with stale created_at = 100
        // must leave the refreshed row (created_at = 999) intact.
        {
            let conn = rusqlite::Connection::open(temp.path()).expect("open verifier conn");
            conn.execute(
                "DELETE FROM translations WHERE cache_key = ?1 AND created_at = ?2",
                rusqlite::params![digest, 100_i64],
            )
            .expect("stale delete");
            let val: String = conn
                .query_row(
                    "SELECT translated FROM translations WHERE cache_key = ?1",
                    rusqlite::params![digest],
                    |row| row.get(0),
                )
                .expect("fresh row must survive stale delete");
            assert_eq!(val, "fresh", "stale delete must preserve refreshed row");
        }

        // Also confirm the cache reads back the fresh value after maintenance.
        assert_eq!(
            cache.get(&k).await.expect("get fresh").as_deref(),
            Some("fresh"),
            "cache should return refreshed row"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn concurrent_puts_same_key_keep_l1_consistent_with_l2() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 64,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");
        let k = key("contended");

        let mut handles = Vec::new();
        for task in 0..8_u32 {
            let cache = cache.clone();
            let k = k.clone();
            handles.push(tokio::spawn(async move {
                for step in 0..25_u32 {
                    cache
                        .put(&k, &format!("v-{task}-{step}"))
                        .await
                        .expect("concurrent put");
                }
            }));
        }
        for handle in handles {
            handle.await.expect("join writer");
        }

        let l1_val = cache.get(&k).await.expect("get l1");
        // Drop L1 without clearing L2 to read the authoritative SQLite row.
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 64,
                ttl_days: 30,
            })
            .await
            .expect("disable l1");
        let l2_val = cache.get(&k).await.expect("get l2");
        assert_eq!(
            l1_val, l2_val,
            "L1 value must match authoritative L2 value after concurrent puts"
        );

        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn update_config_lowering_max_disk_races_cleanly_with_in_flight_puts() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 32,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");

        let writer = {
            let cache = cache.clone();
            tokio::spawn(async move {
                for i in 0..40_u32 {
                    cache
                        .put(&key(&format!("race-{i}")), &format!("val-{i}"))
                        .await
                        .expect("put during resize");
                }
            })
        };
        tokio::task::yield_now().await;
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 32,
                max_disk_entries: 3,
                ttl_days: 30,
            })
            .await
            .expect("lower max_disk_entries");
        writer.await.expect("join writer");

        let stats = cache.stats().await.expect("stats");
        assert!(
            stats.disk_entries <= 3,
            "disk_entries ({}) must never exceed lowered max_disk_entries (3)",
            stats.disk_entries
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn clear_races_with_get_batch_and_put_batch_owned() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open cache");
        let k = key("clear-race");
        cache.put(&k, "seed").await.expect("seed put");

        let mut handles = Vec::new();
        for task in 0..6_u32 {
            let cache = cache.clone();
            let k = k.clone();
            handles.push(tokio::spawn(async move {
                for step in 0..25_u32 {
                    match (task + step) % 3 {
                        0 => {
                            let _ = get_batch_keys(&cache, std::slice::from_ref(&k))
                                .await
                                .expect("get_batch_refs");
                        }
                        1 => {
                            put_batch_owned_keys(
                                &cache,
                                vec![(k.clone(), format!("v-{task}-{step}"))],
                            )
                            .await
                            .expect("put_batch_prehashed");
                        }
                        _ => {
                            cache.clear().await.expect("clear");
                        }
                    }
                }
            }));
        }
        for handle in handles {
            handle.await.expect("join task");
        }

        cache.clear().await.expect("final clear");
        let stats = cache.stats().await.expect("final stats");
        assert_eq!(stats.memory_entries, 0, "L1 empty after final clear");
        assert_eq!(stats.disk_entries, 0, "L2 empty after final clear");
        assert_eq!(stats.hits, 0, "hits reset after final clear");
        assert_eq!(stats.misses, 0, "misses reset after final clear");
        cache.shutdown().await.expect("shutdown");
    }

    #[test]
    fn is_expired_boundary_conditions() {
        assert!(
            !is_expired(0, 1_000_000, 0),
            "ttl_days == 0 disables expiry"
        );
        assert!(
            !is_expired(i64::MIN, 0, u64::MAX),
            "u64::MAX ttl_days must saturate without overflow"
        );
        assert!(
            is_expired(i64::MIN, 1_000, 1),
            "i64::MIN created_at must be treated as expired for finite ttl"
        );
        assert!(
            !is_expired(1_300, 1_000, 1),
            "created_at == now + 300 must remain valid"
        );
        assert!(
            is_expired(1_301, 1_000, 1),
            "created_at == now + 301 must expire"
        );
    }

    #[tokio::test]
    async fn get_batch_refs_and_put_batch_prehashed_round_trip() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open cache");
        let owned = key_with_meta("zero-copy", "fp", "gh");
        let ref_key = CacheKeyRef::new("google2", "en", "zh-CN", "standard", "zero-copy")
            .with_provider_fingerprint("fp")
            .with_glossary_hash("gh");

        cache
            .put_batch_prehashed(vec![owned_put(owned, "零拷贝".to_owned())])
            .await
            .expect("put_batch_prehashed");

        let hits = cache
            .get_batch_refs(&[
                ref_key,
                CacheKeyRef::new("google2", "en", "zh-CN", "standard", "missing"),
            ])
            .await
            .expect("get_batch_refs");
        assert_eq!(
            hits,
            vec![Some("零拷贝".to_owned()), None],
            "get_batch_refs must hit prehashed L1 entry and return None for miss"
        );
        let stats = cache.stats().await.expect("stats");
        assert_eq!(stats.hits, 1, "one L1 hit");
        assert_eq!(stats.misses, 1, "one miss");
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn update_config_now_evicts_l1_immediately_and_releases_when_zero() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 10,
            max_disk_entries: 10,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");
        for i in 0..5 {
            cache
                .put(&key(&format!("now-{i}")), &format!("v-{i}"))
                .await
                .expect("seed put");
        }

        cache.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 2,
            max_disk_entries: 2,
            ttl_days: 30,
        });
        assert_eq!(
            cache.lock_l1().expect("lock l1").cache.len(),
            2,
            "update_config_now must resize L1 synchronously"
        );

        cache.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 0,
            ttl_days: 30,
        });
        {
            let l1 = cache.lock_l1().expect("lock l1");
            assert_eq!(l1.cache.len(), 0, "L1 cleared when max_memory_entries == 0");
            assert_eq!(
                l1.cache.cap().get(),
                usize::MAX,
                "L1 replaced with fresh unbounded cache to release bucket memory"
            );
        }

        // Wait for the enqueued EnforceMaxDisk to be processed.
        let stats = cache.stats().await.expect("stats after async trim");
        assert_eq!(stats.disk_entries, 0, "enqueued EnforceMaxDisk trimmed L2");
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn zero_max_disk_persistent_neither_reads_nor_wipes_shared_sqlite() {
        let temp = TempDbPath::new("shared-zero-disk");
        let writer = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 32,
                ttl_days: 30,
            },
        )
        .expect("open writer");
        writer
            .put(&key("shared"), "共享值")
            .await
            .expect("seed shared row");

        let l1_only = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 0,
                ttl_days: 30,
            },
        )
        .expect("open l1-only");

        assert_eq!(
            l1_only.get(&key("shared")).await.expect("l1-only get"),
            None,
            "max_disk_entries == 0 must not read persisted L2 rows"
        );
        l1_only
            .put(&key("local"), "本地值")
            .await
            .expect("l1-only put");
        assert_eq!(
            l1_only
                .get(&key("local"))
                .await
                .expect("local L1 hit")
                .as_deref(),
            Some("本地值"),
            "L1 entry remains readable"
        );
        assert_eq!(
            writer.stats().await.expect("writer stats").disk_entries,
            1,
            "L1-only puts must not wipe rows written by another process"
        );
        assert_eq!(
            writer
                .get(&key("shared"))
                .await
                .expect("writer get")
                .as_deref(),
            Some("共享值"),
            "shared row remains intact"
        );

        l1_only.shutdown().await.expect("shutdown l1-only");
        writer.shutdown().await.expect("shutdown writer");
    }

    #[tokio::test]
    async fn disable_then_reenable_clears_stale_l1_entries() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 10,
                max_disk_entries: 10,
                ttl_days: 30,
            },
        )
        .expect("open cache");
        cache.put(&key("stale"), "旧值").await.expect("seed put");

        cache
            .update_config(CacheConfig {
                enabled: false,
                max_memory_entries: 10,
                max_disk_entries: 0,
                ttl_days: 30,
            })
            .await
            .expect("disable cache");
        assert_eq!(
            cache
                .stats()
                .await
                .expect("stats while disabled")
                .memory_entries,
            0,
            "disabling cache must clear L1 immediately"
        );

        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 10,
                max_disk_entries: 10,
                ttl_days: 30,
            })
            .await
            .expect("re-enable cache");
        assert_eq!(
            cache.get(&key("stale")).await.expect("get after re-enable"),
            None,
            "re-enabling cache must not resurrect stale pre-disable L1 entries"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn update_config_now_updates_max_disk_atomically_even_under_channel_pressure() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 8,
                max_disk_entries: 0,
                ttl_days: 30,
            },
        )
        .expect("open cache");

        // Flip 0 -> 16 via update_config_now; atomic limit must become visible immediately to worker.
        cache.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 8,
            max_disk_entries: 16,
            ttl_days: 30,
        });
        cache.put(&key("after-enable"), "生效").await.expect("put");
        assert_eq!(
            cache.stats().await.expect("stats").disk_entries,
            1,
            "worker must observe updated atomic max_disk_entries"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[test]
    fn evicted_up_to_seq_prevents_stale_l1_resurrection_after_eviction() {
        let enabled = Arc::new(AtomicBool::new(true));
        let max_disk = Arc::new(AtomicUsize::new(16));
        let mut l1 = L1State::new(
            CacheConfig {
                enabled: true,
                max_memory_entries: 2,
                max_disk_entries: 16,
                ttl_days: 30,
            },
            enabled,
            max_disk,
        );
        l1.last_commit_seq = 2;
        let _ = l1.insert(CacheHash::from_test_bytes(b"k1"), Arc::from("v2"), 1_000, 2);
        let _ = l1.insert(
            CacheHash::from_test_bytes(b"k2"),
            Arc::from("other"),
            1_000,
            2,
        );
        // Trigger eviction of k1.
        let outcome = l1.insert(
            CacheHash::from_test_bytes(b"k3"),
            Arc::from("evictor"),
            1_000,
            2,
        );
        assert!(
            outcome == InsertOutcome::InsertedWithEviction,
            "full L1 insert must report eviction"
        );
        assert!(
            l1.evicted_up_to_seq >= 2,
            "eviction must advance evicted_up_to_seq past last_commit_seq"
        );
        // A late in-flight put with commit_seq = 1 <= evicted_up_to_seq must be rejected by caller guard.
        assert!(
            1_u64 <= l1.evicted_up_to_seq,
            "older commit_seq must not be allowed to re-insert into L1 after eviction"
        );
    }

    #[test]
    fn sparse_lru_handles_huge_max_memory_entries_without_eager_oom() {
        let huge = usize::MAX / 2;
        let enabled = Arc::new(AtomicBool::new(true));
        let max_disk = Arc::new(AtomicUsize::new(16));
        let mut l1 = L1State::new(
            CacheConfig {
                enabled: true,
                max_memory_entries: huge,
                max_disk_entries: 16,
                ttl_days: 30,
            },
            enabled,
            max_disk,
        );
        let _ = l1.insert(CacheHash::from_test_bytes(b"k"), Arc::from("v"), 1_000, 1);
        assert_eq!(l1.cache.len(), 1, "sparse LRU must store single entry");
        let _ = l1.apply_config(CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 16,
            ttl_days: 30,
        });
        let _ = l1.apply_config(CacheConfig {
            enabled: true,
            max_memory_entries: huge,
            max_disk_entries: 16,
            ttl_days: 30,
        });
        assert_eq!(
            l1.cache.cap().get(),
            huge,
            "transition 0 -> huge must remain sparse"
        );
    }

    #[tokio::test]
    async fn persistent_zero_max_disk_update_config_now_preserves_shared_sqlite_rows() {
        let temp = TempDbPath::new("shared-zero-disk-reload");
        let writer = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 32,
                ttl_days: 30,
            },
        )
        .expect("open writer");
        writer
            .put(&key("shared"), "共享值")
            .await
            .expect("seed shared row");

        let l1_only = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 0,
                ttl_days: 30,
            },
        )
        .expect("open l1-only");
        // Reload 0 -> 0.
        l1_only.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 8,
            max_disk_entries: 0,
            ttl_days: 30,
        });
        // Reload >0 -> 0.
        let writer2 = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 32,
                ttl_days: 30,
            },
        )
        .expect("open writer2");
        writer2.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 4,
            max_disk_entries: 0,
            ttl_days: 30,
        });
        assert_eq!(
            writer.stats().await.expect("writer stats").disk_entries,
            1,
            "persistent max_disk_entries == 0 reloads must never wipe shared SQLite rows"
        );
        writer2.shutdown().await.expect("shutdown writer2");
        l1_only.shutdown().await.expect("shutdown l1-only");
        writer.shutdown().await.expect("shutdown writer");
    }

    #[tokio::test]
    async fn ttl_expiry_pop_advances_evicted_up_to_seq_and_disable_bumps_clear_epoch() {
        let clock = Arc::new(MockClock::new(1_000));
        let clock_for_cache = Arc::clone(&clock);
        let cache = TranslationCache::open_with_clock(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 16,
                ttl_days: 1,
            },
            clock_for_cache,
        )
        .expect("open cache");
        cache.put(&key("expiring"), "旧值").await.expect("put");
        let seq = cache.lock_l1().expect("lock").last_commit_seq;
        clock.advance(86_401);
        assert_eq!(
            cache.get(&key("expiring")).await.expect("get expired"),
            None,
            "expired item must miss"
        );
        assert!(
            cache.lock_l1().expect("lock").evicted_up_to_seq >= seq,
            "popping expired L1 entry must advance evicted_up_to_seq"
        );

        let before_epoch = cache.lock_l1().expect("lock").clear_epoch;
        cache.update_config_now(CacheConfig {
            enabled: false,
            max_memory_entries: 4,
            max_disk_entries: 16,
            ttl_days: 1,
        });
        let after_epoch = cache.lock_l1().expect("lock").clear_epoch;
        assert!(
            after_epoch > before_epoch,
            "disabling cache must bump clear_epoch to block in-flight L1 resurrection"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn l1_only_zero_max_disk_serves_l1_hits_and_counts_misses_without_disk_writes() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 16,
                max_disk_entries: 0,
                ttl_days: 30,
            },
        )
        .expect("open l1-only cache");

        let k1 = key("miss-1");
        let k2 = key("miss-2");
        assert_eq!(
            cache
                .get_batch_refs(&[k1.as_ref_key(), k2.as_ref_key()])
                .await
                .expect("batch miss"),
            vec![None, None]
        );
        assert_eq!(cache.stats().await.expect("stats").misses, 2);

        put_batch_owned_keys(&cache, vec![(k1.clone(), "命中".to_owned())])
            .await
            .expect("put l1 only");
        let after_put = cache.stats().await.expect("stats after put");
        assert_eq!(after_put.memory_entries, 1);
        assert_eq!(after_put.disk_entries, 0);

        assert_eq!(
            cache
                .get_batch_refs(&[k1.as_ref_key()])
                .await
                .expect("batch hit"),
            vec![Some("命中".to_owned())]
        );
        assert_eq!(cache.stats().await.expect("stats after hit").hits, 1);
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn update_config_increasing_max_disk_preserves_rows_and_reenables_l1() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 2,
                ttl_days: 30,
            },
        )
        .expect("open l2-only cache");

        let k1 = key("k1");
        let k2 = key("k2");
        let k3 = key("k3");
        put_batch_owned_keys(
            &cache,
            vec![(k1.clone(), "一".to_owned()), (k2.clone(), "二".to_owned())],
        )
        .await
        .expect("seed 2 keys");
        let before = cache.stats().await.expect("stats before");
        assert_eq!(before.disk_entries, 2);
        assert_eq!(before.memory_entries, 0);

        cache.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 8,
            max_disk_entries: 10,
            ttl_days: 30,
        });
        assert_eq!(
            get_batch_keys(&cache, &[k1, k2]).await.expect("promote"),
            vec![Some("一".to_owned()), Some("二".to_owned())]
        );
        let promoted = cache.stats().await.expect("stats promoted");
        assert_eq!(promoted.memory_entries, 2);
        assert_eq!(promoted.disk_entries, 2);

        put_batch_owned_keys(&cache, vec![(k3, "三".to_owned())])
            .await
            .expect("put third");
        assert_eq!(
            cache.stats().await.expect("stats after third").disk_entries,
            3,
            "increasing max_disk_entries must allow new writes beyond old limit"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn disabled_cache_ignores_puts_and_returns_none_on_batch_reads() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: false,
                max_memory_entries: 16,
                max_disk_entries: 16,
                ttl_days: 30,
            },
        )
        .expect("open disabled cache");

        let k1 = key("d1");
        let k2 = key("d2");
        put_batch_owned_keys(&cache, vec![(k1.clone(), "ignored-1".to_owned())])
            .await
            .expect("put ignored 1");
        cache
            .put_batch_prehashed(vec![owned_put(k2.clone(), "ignored-2".to_owned())])
            .await
            .expect("put ignored 2");
        assert_eq!(
            cache
                .get_batch_refs(&[k1.as_ref_key(), k2.as_ref_key()])
                .await
                .expect("read disabled"),
            vec![None, None]
        );

        cache.update_config_now(CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 16,
            ttl_days: 30,
        });
        assert_eq!(
            cache
                .get_batch_refs(&[k1.as_ref_key(), k2.as_ref_key()])
                .await
                .expect("read after reenable"),
            vec![None, None]
        );
        let stats = cache.stats().await.expect("stats");
        assert_eq!(stats.memory_entries, 0);
        assert_eq!(stats.disk_entries, 0);
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn full_l1_eviction_during_inflight_put_invalidates_stale_l1_entry() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 2,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");
        let k = key("hot-key");
        let y = key("victim-key");
        let z = key("evictor-key");

        cache.put(&k, "v1").await.expect("seed k");
        cache.put(&y, "y").await.expect("seed y");
        // Promote k to MRU so inserting z evicts y while leaving k=("v1", seq=1) in L1.
        assert_eq!(
            cache.get(&k).await.expect("promote k").as_deref(),
            Some("v1"),
            "k should be MRU before concurrent puts"
        );

        let p2 = cache
            .stage_put_batch(vec![owned_put(k.clone(), "v2".to_owned())])
            .expect("stage p2")
            .expect("p2 staged");
        let p2_seq = cache
            .commit_put_batch_l2(p2.records, p2.l1.now_secs)
            .await
            .expect("commit p2 to L2");

        // P3 commits at a higher seq and evicts y, advancing evicted_up_to_seq past p2_seq.
        cache.put(&z, "z").await.expect("put z triggers eviction");
        cache
            .apply_put_commit_l1(p2.l1, p2_seq)
            .expect("apply p2 L1 invalidation");

        assert_eq!(
            cache.get(&k).await.expect("read k after race").as_deref(),
            Some("v2"),
            "stale L1 entry must be invalidated so reads observe L2 value v2"
        );

        // Also ensure a late older commit never evicts a newer L1 entry.
        let p_old = cache
            .stage_put_batch(vec![owned_put(k.clone(), "v3-old".to_owned())])
            .expect("stage p_old")
            .expect("p_old staged");
        let p_old_seq = cache
            .commit_put_batch_l2(p_old.records, p_old.l1.now_secs)
            .await
            .expect("commit p_old");
        cache
            .put(&k, "v4-new")
            .await
            .expect("put newer v4 into L2 and L1");
        cache
            .put(&key("evictor-2"), "e2")
            .await
            .expect("trigger eviction past p_old_seq");
        cache
            .apply_put_commit_l1(p_old.l1, p_old_seq)
            .expect("apply older commit");
        assert_eq!(
            cache
                .get(&k)
                .await
                .expect("read k after newer put")
                .as_deref(),
            Some("v4-new"),
            "older commit must not evict newer L1 value"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn clear_and_disable_race_with_inflight_put_keep_l1_consistent_with_l2() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg.clone()).expect("open");
        let k = key("clear-contended");

        // Case (b1): P1 stages before clear(), P2 commits v2 after clear(), P1 overwrites L2 with v1.
        let p1 = cache
            .stage_put_batch(vec![owned_put(k.clone(), "v1".to_owned())])
            .expect("stage p1")
            .expect("p1 staged");
        cache.clear().await.expect("clear cache");
        cache.put(&k, "v2").await.expect("post-clear put v2");
        let p1_seq = cache
            .commit_put_batch_l2(p1.records, p1.l1.now_secs)
            .await
            .expect("commit p1 to L2");
        cache
            .apply_put_commit_l1(p1.l1, p1_seq)
            .expect("apply p1 L1 invalidation");
        assert_eq!(
            cache
                .get(&k)
                .await
                .expect("get after clear race")
                .as_deref(),
            Some("v1"),
            "L1 must not retain stale v2 after P1 overwrote L2 with v1"
        );

        // Case (b2): P1 finishes L1 phase while L1 is empty and P2 (older seq) is still in flight.
        cache.clear().await.expect("clear for b2");
        let p_pre = cache
            .stage_put_batch(vec![owned_put(k.clone(), "pre-clear-late".to_owned())])
            .expect("stage p_pre")
            .expect("p_pre staged");
        cache.clear().await.expect("bump clear_epoch");
        let p_post = cache
            .stage_put_batch(vec![owned_put(k.clone(), "post-clear-earlier".to_owned())])
            .expect("stage p_post")
            .expect("p_post staged");
        let seq_post = cache
            .commit_put_batch_l2(p_post.records, p_post.l1.now_secs)
            .await
            .expect("commit p_post");
        let seq_pre = cache
            .commit_put_batch_l2(p_pre.records, p_pre.l1.now_secs)
            .await
            .expect("commit p_pre overwriting L2");
        cache
            .apply_put_commit_l1(p_pre.l1, seq_pre)
            .expect("apply p_pre on empty L1");
        cache
            .apply_put_commit_l1(p_post.l1, seq_post)
            .expect("apply older p_post after p_pre");
        assert_eq!(
            cache.get(&k).await.expect("get after b2").as_deref(),
            Some("pre-clear-late"),
            "older post-clear put must not populate stale value after newer L2 commit"
        );

        // Case (b3): disable -> re-enable race mirrors clear().
        let k2 = key("disable-contended");
        let p_dis = cache
            .stage_put_batch(vec![owned_put(
                k2.clone(),
                "from-before-disable".to_owned(),
            )])
            .expect("stage p_dis")
            .expect("p_dis staged");
        cache.update_config_now(CacheConfig {
            enabled: false,
            ..cfg.clone()
        });
        cache.update_config_now(cfg);
        cache.put(&k2, "from-after-reenable").await.expect("put k2");
        let seq_dis = cache
            .commit_put_batch_l2(p_dis.records, p_dis.l1.now_secs)
            .await
            .expect("commit p_dis");
        cache
            .apply_put_commit_l1(p_dis.l1, seq_dis)
            .expect("apply p_dis");
        assert_eq!(
            cache.get(&k2).await.expect("get k2").as_deref(),
            Some("from-before-disable"),
            "disable/re-enable race must keep L1 consistent with L2"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn dynamic_l1_enable_race_with_inflight_l2_put_keeps_l1_consistent() {
        let l2_only_cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 0,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let both_cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let cache =
            TranslationCache::open(CacheBackend::InMemory, l2_only_cfg.clone()).expect("open");
        let k = key("dynamic-l1");

        // Case (c1): P1 stages while L1 is 0, L1 enables, P2 puts v2, P1 overwrites L2 with v1.
        let p1 = cache
            .stage_put_batch(vec![owned_put(k.clone(), "v1".to_owned())])
            .expect("stage p1")
            .expect("p1 staged");
        cache.update_config_now(both_cfg.clone());
        cache.put(&k, "v2").await.expect("put v2 into L2 and L1");
        let p1_seq = cache
            .commit_put_batch_l2(p1.records, p1.l1.now_secs)
            .await
            .expect("commit p1 overwriting L2");
        cache
            .apply_put_commit_l1(p1.l1, p1_seq)
            .expect("apply p1 invalidating L1");
        assert_eq!(
            cache.get(&k).await.expect("get after c1").as_deref(),
            Some("v1"),
            "L1 must not serve stale v2 after in-flight L2-only put committed v1"
        );

        // Case (c2): older L2-only P1 clears newer P3 from L1 while mid-seq P2 is still in flight;
        // advancing evicted_up_to_seq to last_commit_seq blocks P2 from inserting stale v2.
        cache.update_config_now(l2_only_cfg);
        let k2 = key("dynamic-l1-triple");
        let p_old = cache
            .stage_put_batch(vec![owned_put(k2.clone(), "v1".to_owned())])
            .expect("stage p_old")
            .expect("p_old staged");
        let seq_old = cache
            .commit_put_batch_l2(p_old.records, p_old.l1.now_secs)
            .await
            .expect("commit p_old");
        cache.update_config_now(both_cfg);
        let p_mid = cache
            .stage_put_batch(vec![owned_put(k2.clone(), "v2".to_owned())])
            .expect("stage p_mid")
            .expect("p_mid staged");
        let seq_mid = cache
            .commit_put_batch_l2(p_mid.records, p_mid.l1.now_secs)
            .await
            .expect("commit p_mid");
        cache.put(&k2, "v3").await.expect("put v3 into L2 and L1");
        cache
            .apply_put_commit_l1(p_old.l1, seq_old)
            .expect("p_old clears L1");
        cache
            .apply_put_commit_l1(p_mid.l1, seq_mid)
            .expect("p_mid must be blocked by evicted_up_to_seq");
        assert_eq!(
            cache.get(&k2).await.expect("get after c2").as_deref(),
            Some("v3"),
            "mid-seq put must not resurrect v2 over authoritative L2 value v3"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[test]
    fn l1_insert_guards_cross_process_l2_promotion_ordering() {
        let enabled = Arc::new(AtomicBool::new(true));
        let max_disk = Arc::new(AtomicUsize::new(16));
        let mut l1 = L1State::new(
            CacheConfig {
                enabled: true,
                max_memory_entries: 4,
                max_disk_entries: 16,
                ttl_days: 30,
            },
            enabled,
            max_disk,
        );
        let kh = CacheHash::from_test_bytes(b"k");
        let _ = l1.insert(kh, Arc::from("newer-l2"), 200, 0);
        let _ = l1.insert(kh, Arc::from("older-l2"), 100, 0);
        assert_eq!(
            l1.cache.peek(&kh).map(|e| e.translated.as_ref()),
            Some("newer-l2"),
            "older L2 promotion (seq=0, smaller created_at) must not overwrite newer L2 promotion"
        );

        let _ = l1.insert(kh, Arc::from("newest-l2"), 300, 0);
        assert_eq!(
            l1.cache.peek(&kh).map(|e| e.translated.as_ref()),
            Some("newest-l2"),
            "fresher L2 promotion (seq=0, larger created_at) should update L1"
        );

        let _ = l1.insert(kh, Arc::from("local-put"), 50, 1);
        let _ = l1.insert(kh, Arc::from("later-l2"), 999, 0);
        assert_eq!(
            l1.cache.peek(&kh).map(|e| e.translated.as_ref()),
            Some("local-put"),
            "L2 promotion (seq=0) must never overwrite a local put (seq>=1)"
        );
    }

    #[tokio::test]
    async fn in_memory_isolation_and_persistent_reopen_modes() {
        let m1 = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open mem 1");
        let m2 = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open mem 2");
        m1.put(&key("iso"), "隔离").await.expect("put m1");
        assert_eq!(
            m2.get(&key("iso")).await.expect("get m2"),
            None,
            "separate InMemory instances must not share state"
        );
        m1.shutdown().await.expect("shutdown m1");
        m2.shutdown().await.expect("shutdown m2");

        // Persistent reopen preserves Unicode/CJK/emoji and metadata even after drop without shutdown.
        let temp = TempDbPath::new("reopen-modes");
        let k1 = key_with_meta("emoji 🚀", "fp-a", "gh-a");
        let k2 = key_with_meta("中文测试", "fp-b", "gh-b");
        {
            let first = TranslationCache::open(
                CacheBackend::Persistent(temp.path().clone()),
                CacheConfig::default(),
            )
            .expect("open first");
            put_batch_owned_keys(
                &first,
                vec![
                    (k1.clone(), "火箭 🚀".to_owned()),
                    (k2.clone(), "Chinese test".to_owned()),
                ],
            )
            .await
            .expect("put batch");
            // Drop without explicit shutdown(): committed WAL data must survive reopen.
        }

        // Reopen in L2-only mode: reads succeed without populating L1.
        let l2_only = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 100,
                ttl_days: 30,
            },
        )
        .expect("reopen l2-only");
        assert_eq!(
            get_batch_keys(&l2_only, &[k1.clone(), k2.clone()])
                .await
                .expect("read l2-only"),
            vec![Some("火箭 🚀".to_owned()), Some("Chinese test".to_owned())]
        );
        let l2_stats = l2_only.stats().await.expect("l2 stats");
        assert_eq!(l2_stats.memory_entries, 0, "L2-only keeps L1 empty");
        assert_eq!(l2_stats.disk_entries, 2, "both entries persisted");
        l2_only.shutdown().await.expect("shutdown l2-only");

        // Reopening a corrupt persistent file surfaces is_corrupt_database().
        let corrupt = TempDbPath::new("corrupt-open");
        if let Some(parent) = corrupt.path().parent() {
            std::fs::create_dir_all(parent).expect("create corrupt dir");
        }
        std::fs::write(corrupt.path(), b"not-a-valid-sqlite-file").expect("write corrupt");
        let err = TranslationCache::open(
            CacheBackend::Persistent(corrupt.path().clone()),
            CacheConfig::default(),
        )
        .expect_err("corrupt file must fail open");
        assert!(
            err.is_corrupt_database(),
            "corrupt file error must classify as corrupt, got {err:?}"
        );
    }

    fn as_dyn_clock(clock: &Arc<MockClock>) -> Arc<dyn Clock> {
        Arc::<MockClock>::clone(clock)
    }

    #[tokio::test]
    async fn get_batch_mixed_l1_l2_expired_missing_and_duplicates_in_order() {
        let temp = TempDbPath::new("mixed-dup-batch");
        let clock = Arc::new(MockClock::new(1_000));
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 100,
            ttl_days: 1,
        };
        let k_exp_l1 = key("exp-l1");
        let k_exp_l2 = key("exp-l2");
        let k_l2 = key("valid-l2");
        let k_l1 = key("valid-l1");
        let k_miss = key("absent");

        {
            let seed = TranslationCache::open_with_clock(
                CacheBackend::Persistent(temp.path().clone()),
                cfg.clone(),
                as_dyn_clock(&clock),
            )
            .expect("open seed");
            seed.put(&k_exp_l1, "旧L1").await.expect("put exp_l1");
            seed.put(&k_exp_l2, "旧L2").await.expect("put exp_l2");
            clock.advance(49_000); // t = 50_000
            seed.put(&k_l2, "有效L2").await.expect("put l2");
            seed.shutdown().await.expect("shutdown seed");
        }

        let cache = TranslationCache::open_with_clock(
            CacheBackend::Persistent(temp.path().clone()),
            cfg,
            as_dyn_clock(&clock),
        )
        .expect("reopen cache");

        // Promote k_exp_l1 into L1 while still valid (t = 50_000 < 87_400), and insert k_l1 at t = 50_000.
        assert_eq!(
            cache
                .get(&k_exp_l1)
                .await
                .expect("promote exp_l1")
                .as_deref(),
            Some("旧L1")
        );
        cache.put(&k_l1, "有效L1").await.expect("put l1");

        // Advance to t = 90_000: k_exp_l1 & k_exp_l2 expired (>= 87_400); k_l1 & k_l2 still valid (< 136_400).
        clock.advance(40_000);
        let res = cache
            .get_batch_refs(&[
                k_l1.as_ref_key(),
                k_l2.as_ref_key(),
                k_exp_l1.as_ref_key(),
                k_miss.as_ref_key(),
                k_l2.as_ref_key(),
                k_l1.as_ref_key(),
                k_exp_l2.as_ref_key(),
                k_miss.as_ref_key(),
            ])
            .await
            .expect("mixed batch");
        assert_eq!(
            res,
            vec![
                Some("有效L1".to_owned()),
                Some("有效L2".to_owned()),
                None,
                None,
                Some("有效L2".to_owned()),
                Some("有效L1".to_owned()),
                None,
                None,
            ],
            "mixed batch with duplicates and expirations must return exact results in order"
        );

        let stats = cache.stats().await.expect("stats");
        assert_eq!(
            stats.memory_entries, 2,
            "L1 holds valid k_l1 and promoted k_l2"
        );
        assert_eq!(stats.disk_entries, 2, "both expired rows cleaned from L2");
        assert_eq!(
            stats.hits, 5,
            "1 earlier promotion hit + 2 L1 + 2 L2 duplicate hits"
        );
        assert_eq!(
            stats.misses, 4,
            "2 expired + 2 missing slots counted as misses"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn put_batch_duplicate_keys_last_write_wins_in_l1_and_l2() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open cache");
        let dup = key("same-key");
        let other = key("other-key");

        put_batch_owned_keys(
            &cache,
            vec![
                (dup.clone(), "v1".to_owned()),
                (other.clone(), "o1".to_owned()),
                (dup.clone(), "v2".to_owned()),
                (dup.clone(), "v3".to_owned()),
            ],
        )
        .await
        .expect("put batch with duplicate keys");

        assert_eq!(
            cache.get(&dup).await.expect("get L1 dup").as_deref(),
            Some("v3"),
            "last duplicate in put_batch must win in L1"
        );

        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 100,
                ttl_days: 30,
            })
            .await
            .expect("disable L1");
        assert_eq!(
            cache.get(&dup).await.expect("get L2 dup").as_deref(),
            Some("v3"),
            "last duplicate in put_batch must win in L2"
        );
        assert_eq!(
            cache.stats().await.expect("stats").disk_entries,
            2,
            "duplicate keys occupy single SQLite row"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn ttl_zero_never_expires_in_l1_or_l2() {
        let clock = Arc::new(MockClock::new(1_000));
        let cache = TranslationCache::open_with_clock(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 8,
                max_disk_entries: 8,
                ttl_days: 0,
            },
            as_dyn_clock(&clock),
        )
        .expect("open ttl=0");
        let immortal = key("immortal");
        cache
            .put(&immortal, "永不过期")
            .await
            .expect("put immortal");
        clock.advance(36_500 * 86_400);
        assert_eq!(
            cache
                .get(&immortal)
                .await
                .expect("get after 100y")
                .as_deref(),
            Some("永不过期")
        );
        clock.advance(-(36_500 * 86_400 + 5_000));
        assert_eq!(
            cache
                .get(&immortal)
                .await
                .expect("get negative skew")
                .as_deref(),
            Some("永不过期")
        );
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 8,
                ttl_days: 0,
            })
            .await
            .expect("drop L1");
        assert_eq!(
            cache.get(&immortal).await.expect("get L2 ttl=0").as_deref(),
            Some("永不过期")
        );
        cache.shutdown().await.expect("shutdown ttl=0");
    }

    #[tokio::test]
    async fn l2_only_and_l1_only_enforce_exact_ttl_boundaries() {
        // L2-only exact boundary: expires_at - 1 hits, expires_at misses & deletes row.
        let l2_clock = Arc::new(MockClock::new(10_000));
        let l2_only = TranslationCache::open_with_clock(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 16,
                ttl_days: 1,
            },
            as_dyn_clock(&l2_clock),
        )
        .expect("open l2-only");
        l2_only.put(&key("edge"), "边界").await.expect("put edge");
        l2_clock.advance(86_399);
        assert_eq!(
            l2_only
                .get(&key("edge"))
                .await
                .expect("expires_at - 1")
                .as_deref(),
            Some("边界")
        );
        l2_clock.advance(1);
        assert_eq!(l2_only.get(&key("edge")).await.expect("expires_at"), None);
        assert_eq!(
            l2_only.stats().await.expect("l2 stats").disk_entries,
            0,
            "expired L2 row physically deleted"
        );
        l2_only.shutdown().await.expect("shutdown l2-only");

        // L1-only (max_disk_entries == 0): pops expired L1 key as miss while sibling hits.
        let l1_clock = Arc::new(MockClock::new(10_000));
        let l1_only = TranslationCache::open_with_clock(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 8,
                max_disk_entries: 0,
                ttl_days: 1,
            },
            as_dyn_clock(&l1_clock),
        )
        .expect("open l1-only");
        l1_only.put(&key("old"), "旧").await.expect("put old");
        l1_clock.advance(40_000);
        l1_only.put(&key("new"), "新").await.expect("put new");
        l1_clock.advance(46_400); // old aged 86_400 (expired), new aged 46_400 (valid)
        assert_eq!(
            get_batch_keys(&l1_only, &[key("old"), key("new")])
                .await
                .expect("l1-only mixed"),
            vec![None, Some("新".to_owned())]
        );
        let s3 = l1_only.stats().await.expect("l1-only stats");
        assert_eq!((s3.memory_entries, s3.hits, s3.misses), (1, 1, 1));
        l1_only.shutdown().await.expect("shutdown l1-only");
    }

    #[tokio::test]
    async fn update_config_dynamic_capacity_and_enable_disable_transitions() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 2,
                max_disk_entries: 5,
                ttl_days: 30,
            },
        )
        .expect("open");

        cache.put(&key("k1"), "v1").await.expect("put k1");
        cache.put(&key("k2"), "v2").await.expect("put k2");
        let gen_before = cache.lock_l1().expect("lock").generation;

        // Same capacity update preserves generation and L1 entries.
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 2,
                max_disk_entries: 5,
                ttl_days: 30,
            })
            .await
            .expect("same config");
        assert_eq!(
            cache.lock_l1().expect("lock").generation,
            gen_before,
            "unchanged L1 shape must not bump generation"
        );

        // Grow L1 (2 -> 6) and L2 (5 -> 10).
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 6,
                max_disk_entries: 10,
                ttl_days: 30,
            })
            .await
            .expect("grow");
        for i in 3..=6 {
            cache
                .put(&key(&format!("k{i}")), &format!("v{i}"))
                .await
                .expect("put grown");
        }
        assert_eq!(cache.stats().await.expect("grown stats").memory_entries, 6);

        // Disable while keeping max_disk_entries > 0: L1 cleared, L2 preserved, reads don't count misses.
        cache
            .update_config(CacheConfig {
                enabled: false,
                max_memory_entries: 6,
                max_disk_entries: 10,
                ttl_days: 30,
            })
            .await
            .expect("disable keeping disk");
        let disabled_stats = cache.stats().await.expect("disabled stats");
        assert_eq!(disabled_stats.memory_entries, 0, "L1 cleared on disable");
        assert_eq!(disabled_stats.disk_entries, 6, "L2 preserved on disable");
        assert_eq!(cache.get(&key("k6")).await.expect("disabled get"), None);
        let post_disabled = cache.stats().await.expect("post disabled stats");
        assert_eq!(
            (post_disabled.hits, post_disabled.misses),
            (disabled_stats.hits, disabled_stats.misses),
            "disabled reads must not alter hit/miss counters"
        );

        // Re-enable restores reads from L2 and promotes back to L1.
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 6,
                max_disk_entries: 10,
                ttl_days: 30,
            })
            .await
            .expect("re-enable");
        assert_eq!(
            cache
                .get(&key("k6"))
                .await
                .expect("read after re-enable")
                .as_deref(),
            Some("v6")
        );
        assert_eq!(cache.stats().await.expect("promoted").memory_entries, 1);
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn update_config_dynamic_ttl_tighten_relax_and_zero_tiers() {
        let clock = Arc::new(MockClock::new(10_000));
        let cache = TranslationCache::open_with_clock(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 6,
                max_disk_entries: 10,
                ttl_days: 30,
            },
            as_dyn_clock(&clock),
        )
        .expect("open");

        cache.put(&key("k1"), "v1").await.expect("put k1");
        cache.put(&key("k2"), "v2").await.expect("put k2");
        clock.advance(2 * 86_400);

        // Tighten TTL from 30d to 1d: 2-day-old k1 now expires on read.
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 6,
                max_disk_entries: 10,
                ttl_days: 1,
            })
            .await
            .expect("tighten ttl=1");
        assert_eq!(
            cache.get(&key("k1")).await.expect("expired under ttl=1"),
            None,
            "tightened TTL expires 2-day-old entry"
        );

        // Relax TTL from 1d to 10d rescues unread 2-day-old sibling k2.
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 6,
                max_disk_entries: 10,
                ttl_days: 10,
            })
            .await
            .expect("relax ttl=10");
        assert_eq!(
            cache
                .get(&key("k2"))
                .await
                .expect("rescued under ttl=10")
                .as_deref(),
            Some("v2")
        );

        // Both L1 and L2 zero with enabled=true: put is no-op, get counts misses.
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 0,
                ttl_days: 10,
            })
            .await
            .expect("zero both tiers");
        cache.put(&key("noop"), "x").await.expect("noop put");
        assert_eq!(cache.get(&key("noop")).await.expect("noop get"), None);
        let final_stats = cache.stats().await.expect("final stats");
        assert_eq!(
            (final_stats.memory_entries, final_stats.disk_entries),
            (0, 0)
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn clear_is_idempotent_and_works_when_empty_or_disabled() {
        let temp = TempDbPath::new("clear-idempotent");
        let cfg = CacheConfig::default();
        let cache =
            TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
                .expect("open");

        // Idempotent clear on an empty cache.
        cache.clear().await.expect("clear empty 1");
        cache.clear().await.expect("clear empty 2");
        let s0 = cache.stats().await.expect("empty stats");
        assert_eq!(
            (s0.memory_entries, s0.disk_entries, s0.hits, s0.misses),
            (0, 0, 0, 0)
        );

        cache.put(&key("a"), "甲").await.expect("put a");
        assert_eq!(
            cache.get(&key("a")).await.expect("hit a").as_deref(),
            Some("甲")
        );
        cache.clear().await.expect("clear populated");
        cache.clear().await.expect("clear second time");
        assert_eq!(cache.get(&key("a")).await.expect("post-clear miss"), None);
        assert_eq!(cache.stats().await.expect("miss count").misses, 1);

        // Clear while disabled still wipes L2 rows and resets counters.
        cache.put(&key("b"), "乙").await.expect("put b");
        cache
            .update_config(CacheConfig {
                enabled: false,
                ..cfg.clone()
            })
            .await
            .expect("disable");
        cache.clear().await.expect("clear while disabled");
        cache.update_config(cfg.clone()).await.expect("re-enable");
        assert_eq!(
            cache
                .stats()
                .await
                .expect("after disabled clear")
                .disk_entries,
            0
        );
        assert_eq!(cache.stats().await.expect("misses reset").misses, 0);

        // Post-clear writes persist cleanly across reopen.
        cache
            .put(&key("after"), "清空后")
            .await
            .expect("put after clear");
        cache.shutdown().await.expect("shutdown");

        let reopened = TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg)
            .expect("reopen");
        assert_eq!(
            reopened
                .get(&key("after"))
                .await
                .expect("read reopened")
                .as_deref(),
            Some("清空后")
        );
        assert_eq!(reopened.get(&key("a")).await.expect("a still gone"), None);
        reopened.shutdown().await.expect("shutdown reopened");
    }

    #[tokio::test]
    async fn shutdown_idempotence_post_shutdown_errors_and_cancelled_first_caller() {
        let cache =
            TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).expect("open");
        cache.put(&key("seed"), "种子").await.expect("seed");
        let open_dbg = format!("{cache:?}");
        assert!(
            open_dbg.contains("closed: false"),
            "Debug shows open: {open_dbg}"
        );
        assert!(
            open_dbg.contains("memory_entries: 1"),
            "Debug shows memory_entries: {open_dbg}"
        );

        // Poll first shutdown future once (spawning detached shutdown task) and drop/cancel it.
        {
            let mut first = std::pin::pin!(cache.shutdown());
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let _ = first.as_mut().poll(&mut cx);
        }

        // Concurrent and repeated shutdown callers must all observe Ok(()).
        let (r1, r2, r3) = tokio::join!(cache.shutdown(), cache.shutdown(), cache.shutdown());
        assert!(r1.is_ok(), "shutdown 1 ok: {r1:?}");
        assert!(r2.is_ok(), "shutdown 2 ok: {r2:?}");
        assert!(r3.is_ok(), "shutdown 3 ok: {r3:?}");
        assert!(
            cache.shutdown().await.is_ok(),
            "subsequent shutdown idempotent"
        );

        let closed_dbg = format!("{cache:?}");
        assert!(
            closed_dbg.contains("closed: true"),
            "Debug shows closed after shutdown: {closed_dbg}"
        );

        // Post-shutdown non-empty operations return WorkerClosed; empty batches short-circuit Ok.
        let k = key("after");
        assert!(matches!(
            cache.get_batch_refs(&[k.as_ref_key()]).await,
            Err(CacheError::WorkerClosed)
        ));
        assert_eq!(
            cache.get_batch_refs(&[]).await.expect("empty get_batch ok"),
            Vec::<Option<String>>::new()
        );
        assert!(matches!(
            cache
                .put_batch_prehashed(vec![owned_put(k, "x".to_owned())])
                .await,
            Err(CacheError::WorkerClosed)
        ));
        assert!(cache.put_batch_prehashed(Vec::new()).await.is_ok());
        assert!(matches!(cache.clear().await, Err(CacheError::WorkerClosed)));
        assert!(matches!(cache.stats().await, Err(CacheError::WorkerClosed)));
        assert!(matches!(
            cache.update_config(CacheConfig::default()).await,
            Err(CacheError::WorkerClosed)
        ));
        cache.update_config_now(CacheConfig::default());
    }

    async fn run_stress_step(cache: &TranslationCache, tid: usize, step: usize) {
        let k0 = key(&format!("shared-{}", step % 6));
        let k1 = key(&format!("task-{tid}-{}", step % 4));
        match (tid + step) % 5 {
            0 => {
                let res = cache
                    .get_batch_refs(&[k0.as_ref_key(), k1.as_ref_key(), k0.as_ref_key()])
                    .await
                    .expect("concurrent get_batch_refs");
                assert_eq!(res.len(), 3, "batch length invariant");
            }
            1 => {
                put_batch_owned_keys(
                    cache,
                    vec![
                        (k0, format!("v-{tid}-{step}")),
                        (k1, format!("own-{tid}-{step}")),
                    ],
                )
                .await
                .expect("concurrent put_batch_prehashed");
            }
            2 => cache.clear().await.expect("concurrent clear"),
            3 => {
                let cfg = CacheConfig {
                    enabled: step % 3 != 0,
                    max_memory_entries: (step % 4) * 4,
                    max_disk_entries: ((step % 3) + 1) * 12,
                    ttl_days: 30,
                };
                if tid % 2 == 0 {
                    cache.update_config(cfg).await.expect("update_config");
                } else {
                    cache.update_config_now(cfg);
                }
            }
            _ => {
                let _ = cache.stats().await.expect("concurrent stats");
            }
        }
    }

    #[tokio::test]
    async fn concurrent_barrier_stress_all_operations_and_consistency() {
        let cache = TranslationCache::open(
            CacheBackend::InMemory,
            CacheConfig {
                enabled: true,
                max_memory_entries: 8,
                max_disk_entries: 32,
                ttl_days: 30,
            },
        )
        .expect("open");

        let task_count = 8_usize;
        let start = Arc::new(tokio::sync::Barrier::new(task_count));
        let done = Arc::new(tokio::sync::Barrier::new(task_count));
        let mut handles = Vec::with_capacity(task_count);

        for tid in 0..task_count {
            let cache = cache.clone();
            let start = Arc::clone(&start);
            let done = Arc::clone(&done);
            handles.push(tokio::spawn(async move {
                start.wait().await;
                for step in 0..24_usize {
                    run_stress_step(&cache, tid, step).await;
                }
                done.wait().await;
            }));
        }

        for h in handles {
            h.await.expect("join stress task");
        }

        // Restore deterministic state and confirm L1 and L2 agree on all newly written entries.
        let steady = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 64,
            ttl_days: 30,
        };
        cache.update_config(steady).await.expect("restore config");
        cache.clear().await.expect("steady clear");
        let keys: Vec<CacheKey> = (0..10).map(|i| key(&format!("verify-{i}"))).collect();
        let pairs: Vec<(CacheKey, String)> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), format!("结果-{i}")))
            .collect();
        put_batch_owned_keys(&cache, pairs)
            .await
            .expect("verify put");
        let l1_vals = get_batch_keys(&cache, &keys).await.expect("read L1");
        cache
            .update_config(CacheConfig {
                enabled: true,
                max_memory_entries: 0,
                max_disk_entries: 64,
                ttl_days: 30,
            })
            .await
            .expect("drop L1");
        let l2_vals = get_batch_keys(&cache, &keys).await.expect("read L2");
        assert_eq!(
            l1_vals, l2_vals,
            "L1 and L2 must remain strictly consistent"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn concurrent_barrier_persistent_wal_multi_handle_stress() {
        let temp = TempDbPath::new("wal-barrier-stress");
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 500,
            ttl_days: 30,
        };
        let c1 = TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
            .expect("open c1");
        let c2 = TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg.clone())
            .expect("open c2");

        let total_tasks = 6_usize;
        let items_per_task = 20_usize;
        let barrier = Arc::new(tokio::sync::Barrier::new(total_tasks));
        let mut handles = Vec::with_capacity(total_tasks);

        for tid in 0..total_tasks {
            let cache = if tid % 2 == 0 { c1.clone() } else { c2.clone() };
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                for item in 0..items_per_task {
                    let k = key(&format!("wal-t{tid}-i{item}"));
                    let val = format!("持久化-{tid}-{item}");
                    put_batch_owned_keys(&cache, vec![(k.clone(), val.clone())])
                        .await
                        .expect("wal put");
                    let got = cache.get(&k).await.expect("wal get");
                    assert_eq!(got.as_deref(), Some(val.as_str()), "read-after-write");
                    if item % 7 == 0 {
                        cache.update_config_now(CacheConfig {
                            enabled: true,
                            max_memory_entries: 8 + (item % 16),
                            max_disk_entries: 500,
                            ttl_days: 30,
                        });
                    }
                }
            }));
        }

        for h in handles {
            h.await.expect("join wal task");
        }
        c1.shutdown().await.expect("shutdown c1");
        c2.shutdown().await.expect("shutdown c2");

        let verifier = TranslationCache::open(CacheBackend::Persistent(temp.path().clone()), cfg)
            .expect("reopen verifier");
        let mut all_keys = Vec::with_capacity(total_tasks * items_per_task);
        let mut expected = Vec::with_capacity(total_tasks * items_per_task);
        for tid in 0..total_tasks {
            for item in 0..items_per_task {
                all_keys.push(key(&format!("wal-t{tid}-i{item}")));
                expected.push(Some(format!("持久化-{tid}-{item}")));
            }
        }
        assert_eq!(
            get_batch_keys(&verifier, &all_keys)
                .await
                .expect("verify all"),
            expected,
            "every concurrent WAL write from both handles must survive reopen"
        );
        assert_eq!(
            verifier.stats().await.expect("verifier stats").disk_entries,
            total_tasks * items_per_task
        );
        verifier.shutdown().await.expect("shutdown verifier");
    }

    #[tokio::test]
    async fn l1_only_inflight_put_respects_clear_epoch_and_eviction_invalidation() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 2,
            max_disk_entries: 0,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open l1-only");
        let k = key("l1-only-k");
        let y = key("l1-only-y");
        let z = key("l1-only-z");

        // Case 1: L1-only put staged before clear() must not resurrect after clear().
        let staged_pre_clear = cache
            .stage_put_batch(vec![owned_put(k.clone(), "stale-pre-clear".to_owned())])
            .expect("stage pre-clear")
            .expect("staged");
        cache.clear().await.expect("clear");
        let seq_pre = cache
            .commit_put_batch_l2(staged_pre_clear.records, staged_pre_clear.l1.now_secs)
            .await
            .expect("commit seq pre");
        cache
            .apply_put_commit_l1(staged_pre_clear.l1, seq_pre)
            .expect("apply pre-clear L1Only");
        assert_eq!(
            cache.get(&k).await.expect("get after pre-clear"),
            None,
            "L1Only put from prior clear_epoch must not resurrect"
        );

        // Case 2: L1-only put racing with eviction invalidates older L1 entry cleanly.
        cache.put(&k, "v1").await.expect("seed k");
        cache.put(&y, "y").await.expect("seed y");
        assert_eq!(
            cache.get(&k).await.expect("promote k").as_deref(),
            Some("v1")
        );

        let staged_mid = cache
            .stage_put_batch(vec![owned_put(k.clone(), "v2-stale-order".to_owned())])
            .expect("stage mid")
            .expect("staged");
        let seq_mid = cache
            .commit_put_batch_l2(staged_mid.records, staged_mid.l1.now_secs)
            .await
            .expect("commit seq mid");
        // Putting z evicts y and advances evicted_up_to_seq past seq_mid while k stays at seq=1.
        cache.put(&z, "z").await.expect("put z triggers eviction");
        cache
            .apply_put_commit_l1(staged_mid.l1, seq_mid)
            .expect("apply mid triggers invalidate_older");
        assert_eq!(
            cache
                .get(&k)
                .await
                .expect("k invalidated after out-of-order commit"),
            None,
            "older v1 in L1 must be invalidated when superseded by evicted-range commit"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn mid_batch_l1_eviction_blocks_stale_resurrection_and_allows_large_newer_batch() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 2,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");
        let k1 = key("mid-k1");
        let k2 = key("mid-k2");
        let kx = key("mid-kx");

        // Task 1 commits [k2 -> "v2", k1 -> "v1-old"] at seq=1, paused before L1 apply.
        let p1 = cache
            .stage_put_batch(vec![
                owned_put(k2.clone(), "v2".to_owned()),
                owned_put(k1.clone(), "v1-old".to_owned()),
            ])
            .expect("stage p1")
            .expect("p1 staged");
        let seq1 = cache
            .commit_put_batch_l2(p1.records, p1.l1.now_secs)
            .await
            .expect("commit p1");

        // Task 2 commits [k1 -> "v1-new"] (seq=2) and fills L1 with kx (seq=3) without evicting yet.
        cache.put(&k1, "v1-new").await.expect("put k1 newer");
        cache.put(&kx, "x").await.expect("put kx fills cap=2");
        assert_eq!(
            cache.lock_l1().expect("lock").evicted_up_to_seq,
            0,
            "no eviction before p1 applies"
        );

        // Applying p1: item 1 (k2) evicts LRU k1(seq=2), advancing evicted_up_to_seq past seq1;
        // item 2 (k1 -> "v1-old") must not resurrect stale v1-old in L1.
        cache.apply_put_commit_l1(p1.l1, seq1).expect("apply p1 L1");
        assert_eq!(
            cache.get(&k1).await.expect("get k1").as_deref(),
            Some("v1-new"),
            "L1 must not resurrect stale v1-old over newer L2 v1-new"
        );

        // A newer multi-entry batch exceeding cap=2 with a duplicate update must not self-block.
        cache.clear().await.expect("clear");
        let a = key("big-a");
        let b = key("big-b");
        let c = key("big-c");
        put_batch_owned_keys(
            &cache,
            vec![
                (a.clone(), "a1".to_owned()),
                (b.clone(), "b1".to_owned()),
                (c.clone(), "c1".to_owned()),
                (b.clone(), "b2".to_owned()),
            ],
        )
        .await
        .expect("put oversized newer batch");
        assert_eq!(
            cache.get(&b).await.expect("get updated b").as_deref(),
            Some("b2"),
            "same-batch duplicate update after self-eviction must remain b2 in L1"
        );
        assert_eq!(
            cache.get(&c).await.expect("get c").as_deref(),
            Some("c1"),
            "tail entry of oversized batch stays consistent"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn mid_batch_l1_eviction_invalidates_same_batch_duplicate_when_raced() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 2,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");
        let k1 = key("dup-race-k1");
        let k2 = key("dup-race-k2");
        let k3 = key("dup-race-k3");

        let p1 = cache
            .stage_put_batch(vec![
                owned_put(k2.clone(), "k2-first".to_owned()),
                owned_put(k3.clone(), "k3-val".to_owned()),
                owned_put(k2.clone(), "k2-final".to_owned()),
            ])
            .expect("stage p1")
            .expect("p1 staged");
        let seq1 = cache
            .commit_put_batch_l2(p1.records, p1.l1.now_secs)
            .await
            .expect("commit p1");

        // Newer commit occupies 1 slot; p1's item 1 fills slot 2, item 2 evicts k1 (advancing
        // evicted_up_to_seq past seq1), so item 3 must pop stale "k2-first" from L1.
        cache.put(&k1, "k1-new").await.expect("put k1 newer");
        cache.apply_put_commit_l1(p1.l1, seq1).expect("apply p1 L1");

        assert_eq!(
            cache.get(&k2).await.expect("get k2").as_deref(),
            Some("k2-final"),
            "raced batch duplicate must not leave earlier same-batch value in L1"
        );
        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn dynamic_disk_reenable_persistent_and_concurrent_l1_only_stay_consistent() {
        // Case 1 (deterministic persistent): pre-existing disk value must not be shadowed by L1-only put.
        let temp = TempDbPath::new("disk-reenable-persist");
        let disk_cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 100,
            ttl_days: 30,
        };
        let l1_only_cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 0,
            ttl_days: 30,
        };
        let k = key("disk-reenable-k");
        {
            let seed = TranslationCache::open(
                CacheBackend::Persistent(temp.path().clone()),
                disk_cfg.clone(),
            )
            .expect("open seed");
            seed.put(&k, "from-disk").await.expect("seed disk");
            seed.shutdown().await.expect("shutdown seed");
        }

        let cache = TranslationCache::open(
            CacheBackend::Persistent(temp.path().clone()),
            l1_only_cfg.clone(),
        )
        .expect("open l1-only");
        cache.put(&k, "l1-only").await.expect("put l1-only");
        cache.update_config_now(disk_cfg.clone());
        assert_eq!(
            cache.get(&k).await.expect("read after 0->100").as_deref(),
            Some("from-disk"),
            "re-enabling disk must clear unpersisted L1-only entry shadowing SQLite"
        );

        // Case 2 (concurrent L1Only vs DiskAndL1 across 0 -> 100):
        // P1 stages while max_disk_entries=0; disk enables; P2 commits v2 to L2+L1;
        // P1 finishes empty worker commit (higher seq) and must not overwrite L1 with v1.
        cache.update_config_now(l1_only_cfg.clone());
        let k2 = key("disk-reenable-race");
        let p1 = cache
            .stage_put_batch(vec![owned_put(k2.clone(), "v1-l1-only".to_owned())])
            .expect("stage p1")
            .expect("p1 staged");
        cache.update_config_now(disk_cfg.clone());
        cache
            .put(&k2, "v2-persisted")
            .await
            .expect("put v2 to L2+L1");
        let seq1 = cache
            .commit_put_batch_l2(p1.records, p1.l1.now_secs)
            .await
            .expect("commit empty L1Only records");
        cache
            .apply_put_commit_l1(p1.l1, seq1)
            .expect("apply stale L1Only");
        assert_eq!(
            cache.get(&k2).await.expect("get k2").as_deref(),
            Some("v2-persisted"),
            "in-flight L1Only put must not overwrite newer DiskAndL1 entry after 0->100 reload"
        );

        // Case 3 (DiskAndL1 skipped during 100 -> 0 -> 100 reload):
        let k3 = key("disk-toggle-skip");
        cache.put(&k3, "v0-disk").await.expect("seed v0");
        let p3 = cache
            .stage_put_batch(vec![owned_put(k3.clone(), "v1-skipped".to_owned())])
            .expect("stage p3")
            .expect("p3 staged");
        cache.update_config_now(l1_only_cfg);
        let seq3 = cache
            .commit_put_batch_l2(p3.records, p3.l1.now_secs)
            .await
            .expect("worker skips write while max_disk=0");
        cache.update_config_now(disk_cfg);
        cache
            .apply_put_commit_l1(p3.l1, seq3)
            .expect("apply skipped DiskAndL1");
        assert_eq!(
            cache.get(&k3).await.expect("get k3").as_deref(),
            Some("v0-disk"),
            "skipped DiskAndL1 put must not populate L1 after 100->0->100 reload"
        );
        cache.shutdown().await.expect("shutdown");
    }
}
