//! Two-tier translation cache combining an in-memory LRU with a dedicated SQLite worker.

use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use lru::LruCache;
use rstrans_protocol::config::CacheConfig;
use rstrans_protocol::types::{CacheStatsResponse, HistoryEntry};
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::CacheError;
use crate::key::{CacheKey, CacheKeyRef};
use crate::worker::{
    HistoryInsert, LookupRequest, PutRecord, WorkerCommand, is_expired, spawn_worker,
};

pub use crate::worker::CacheBackend;

/// Pre-hashed, owned translation record for zero-clone batch insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePutOwned {
    /// Precomputed BLAKE3 digest hash of the cache key.
    pub key_hash: blake3::Hash,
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

impl CachePutOwned {
    /// Build a pre-hashed record by hashing `key` and moving its owned fields directly.
    #[must_use]
    pub fn from_key(key: CacheKey, translated: String) -> Self {
        let key_hash = key.digest_hash();
        Self {
            key_hash,
            provider_id: key.provider_id,
            provider_fingerprint: key.provider_fingerprint,
            source_lang: key.source_lang,
            target_lang: key.target_lang,
            mode: key.mode,
            glossary_hash: key.glossary_hash,
            translated,
        }
    }
}

/// Parameters for appending a translation entry to persistent history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    /// Original source text.
    pub source_text: String,
    /// Translated output text.
    pub translated_text: String,
    /// Source language code (or detected language).
    pub source_lang: String,
    /// Target language code.
    pub target_lang: String,
    /// Provider identifier that produced the translation.
    pub provider_id: String,
    /// Maximum number of history entries retained after pruning (`0` skips recording).
    pub max_entries: usize,
}

pub(crate) trait Clock: Send + Sync {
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
    cache: LruCache<String, L1Entry>,
    cap: Option<NonZeroUsize>,
    config: CacheConfig,
    /// Monotonic counter incremented on every L1 mutation (`put`, `clear`, resize/disable)
    /// so an in-flight `get_batch` never overwrites fresher L1 entries with stale L2 results.
    generation: u64,
    /// Monotonic counter incremented on `clear()` so in-flight lookups never resurrect
    /// cleared entries or post-clear hit/miss statistics.
    clear_epoch: u64,
    hits: u64,
    misses: u64,
}

impl L1State {
    fn new(config: CacheConfig) -> Self {
        let cap = NonZeroUsize::new(config.max_memory_entries);
        let cache = cap.map_or_else(LruCache::unbounded, LruCache::new);
        Self {
            cache,
            cap,
            config,
            generation: 0,
            clear_epoch: 0,
            hits: 0,
            misses: 0,
        }
    }

    fn insert(&mut self, digest: String, translated: Arc<str>, created_at: i64, seq: u64) {
        if self.cap.is_none() {
            return;
        }
        if let Some(existing) = self.cache.peek(digest.as_str())
            && seq < existing.seq
        {
            return;
        }
        let _ = self.cache.put(
            digest,
            L1Entry {
                translated,
                created_at,
                seq,
            },
        );
    }

    fn apply_config(&mut self, new_config: CacheConfig) {
        let new_cap = NonZeroUsize::new(new_config.max_memory_entries);
        let mut changed_shape = !new_config.enabled && self.config.enabled;
        match (self.cap, new_cap) {
            (_, None) => {
                self.cache = LruCache::unbounded();
                changed_shape = true;
            }
            (None, Some(cap)) => {
                self.cache = LruCache::new(cap);
                changed_shape = true;
            }
            (Some(old), Some(cap)) if old != cap => {
                self.cache.resize(cap);
                changed_shape = true;
            }
            (Some(_), Some(_)) => {}
        }
        if changed_shape {
            self.generation = self.generation.wrapping_add(1);
        }
        self.cap = new_cap;
        self.config = new_config;
    }
}

enum ShutdownState {
    NotStarted,
    InProgress(watch::Receiver<Option<Result<(), String>>>),
    Done(Result<(), String>),
}

struct Inner {
    l1: Mutex<L1State>,
    worker_tx: mpsc::Sender<WorkerCommand>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
    shutdown_state: Mutex<ShutdownState>,
    closed: AtomicBool,
    clock: Arc<dyn Clock>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::Release) {
            // Non-blocking best-effort shutdown; if the bounded queue is full,
            // dropping `worker_tx` still causes the worker to drain and checkpoint.
            let _ = self
                .worker_tx
                .try_send(WorkerCommand::Shutdown { reply: None });
        }
    }
}

/// Cheaply cloneable two-tier translation cache (L1 LRU + L2 SQLite) and history store.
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

    pub(crate) fn open_with_clock(
        backend: CacheBackend,
        config: CacheConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CacheError> {
        let (worker_tx, handle) = spawn_worker(backend, config.max_disk_entries)?;
        Ok(Self {
            inner: Arc::new(Inner {
                l1: Mutex::new(L1State::new(config)),
                worker_tx,
                worker_handle: Mutex::new(Some(handle)),
                shutdown_state: Mutex::new(ShutdownState::NotStarted),
                closed: AtomicBool::new(false),
                clock,
            }),
        })
    }

    /// Look up a single key in L1 and then L2, promoting L2 hits into L1 and enforcing TTL.
    pub async fn get(&self, key: &CacheKey) -> Result<Option<String>, CacheError> {
        let mut results = self.get_batch_refs(&[key.as_ref_key()]).await?;
        Ok(results.pop().flatten())
    }

    /// Store a single translation in L2 and then L1, enforcing `max_disk_entries` eviction.
    pub async fn put(&self, key: &CacheKey, translated: &str) -> Result<(), CacheError> {
        self.put_batch_refs(&[(key.as_ref_key(), translated)]).await
    }

    /// Look up multiple keys in order, checking L1 first and batching L2 misses into one query.
    pub async fn get_batch(&self, keys: &[CacheKey]) -> Result<Vec<Option<String>>, CacheError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let refs: Vec<CacheKeyRef<'_>> = keys.iter().map(CacheKey::as_ref_key).collect();
        self.get_batch_refs(&refs).await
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

        let now_secs = self.inner.clock.now_secs();
        let mut results: Vec<Option<String>> = vec![None; keys.len()];
        let mut pending = Vec::new();
        let mut l1_hits: u64 = 0;

        let (ttl_days, start_gen, start_clear_epoch) = {
            let mut l1 = self.lock_l1()?;
            if !l1.config.enabled {
                return Ok(results);
            }
            let ttl_days = l1.config.ttl_days;
            let start_gen = l1.generation;
            let start_clear_epoch = l1.clear_epoch;
            if l1.cap.is_none() || l1.cache.is_empty() {
                pending.reserve(keys.len());
            }
            for (index, key) in keys.iter().enumerate() {
                let hex = key.digest_hash().to_hex();
                let hex_str = hex.as_str();
                if let Some(entry) = l1.cache.get(hex_str) {
                    if is_expired(entry.created_at, now_secs, ttl_days) {
                        let _ = l1.cache.pop(hex_str);
                        pending.push(LookupRequest {
                            index,
                            digest: hex_str.to_owned(),
                        });
                    } else {
                        results[index] = Some(entry.translated.to_string());
                        l1_hits = l1_hits.saturating_add(1);
                    }
                } else {
                    pending.push(LookupRequest {
                        index,
                        digest: hex_str.to_owned(),
                    });
                }
            }
            if pending.is_empty() {
                l1.hits = l1.hits.saturating_add(l1_hits);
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
                l1.insert(
                    hit.digest,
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

    /// Store multiple translations by committing L2 first, then updating L1.
    pub async fn put_batch(&self, items: &[(&CacheKey, &str)]) -> Result<(), CacheError> {
        if items.is_empty() {
            return Ok(());
        }
        let entries: Vec<CachePutOwned> = items
            .iter()
            .map(|(key, translated)| {
                let ref_key = key.as_ref_key();
                CachePutOwned {
                    key_hash: ref_key.digest_hash(),
                    provider_id: key.provider_id.clone(),
                    provider_fingerprint: key.provider_fingerprint.clone(),
                    source_lang: key.source_lang.clone(),
                    target_lang: key.target_lang.clone(),
                    mode: key.mode.clone(),
                    glossary_hash: key.glossary_hash.clone(),
                    translated: (*translated).to_owned(),
                }
            })
            .collect();
        self.put_batch_prehashed(entries).await
    }

    /// Store multiple borrowed key/value pairs without constructing intermediate [`CacheKey`]s.
    pub async fn put_batch_refs(
        &self,
        items: &[(CacheKeyRef<'_>, &str)],
    ) -> Result<(), CacheError> {
        if items.is_empty() {
            return Ok(());
        }
        let entries: Vec<CachePutOwned> = items
            .iter()
            .map(|(key, translated)| CachePutOwned {
                key_hash: key.digest_hash(),
                provider_id: key.provider_id.to_owned(),
                provider_fingerprint: key.provider_fingerprint.to_owned(),
                source_lang: key.source_lang.to_owned(),
                target_lang: key.target_lang.to_owned(),
                mode: key.mode.to_owned(),
                glossary_hash: key.glossary_hash.to_owned(),
                translated: (*translated).to_owned(),
            })
            .collect();
        self.put_batch_prehashed(entries).await
    }

    /// Store multiple owned translations by committing L2 first, then updating L1.
    ///
    /// Prefer this or [`Self::put_batch_prehashed`] over [`Self::put_batch`] when callers
    /// already own the keys and values to avoid extra clones.
    pub async fn put_batch_owned(
        &self,
        entries: Vec<(CacheKey, String)>,
    ) -> Result<(), CacheError> {
        if entries.is_empty() {
            return Ok(());
        }
        let prehashed: Vec<CachePutOwned> = entries
            .into_iter()
            .map(|(key, translated)| CachePutOwned::from_key(key, translated))
            .collect();
        self.put_batch_prehashed(prehashed).await
    }

    /// Store multiple pre-hashed owned records by committing L2 first, then updating L1.
    ///
    /// Moves owned metadata strings directly into worker records and shares `Arc<str>`
    /// payloads with L1 without copying translation bytes.
    pub async fn put_batch_prehashed(&self, entries: Vec<CachePutOwned>) -> Result<(), CacheError> {
        if entries.is_empty() {
            return Ok(());
        }
        self.ensure_open()?;

        let (stage_disk, stage_l1, start_clear_epoch) = {
            let l1 = self.lock_l1()?;
            if !l1.config.enabled {
                return Ok(());
            }
            (
                l1.config.max_disk_entries > 0,
                l1.cap.is_some(),
                l1.clear_epoch,
            )
        };
        if !stage_disk && !stage_l1 {
            return Ok(());
        }

        let now_secs = self.inner.clock.now_secs();
        let mut records = if stage_disk {
            Vec::with_capacity(entries.len())
        } else {
            Vec::new()
        };
        let mut l1_staged = if stage_l1 {
            Vec::with_capacity(entries.len())
        } else {
            Vec::new()
        };

        for entry in entries {
            let digest = entry.key_hash.to_hex().to_string();
            let shared: Arc<str> = Arc::from(entry.translated);
            match (stage_l1, stage_disk) {
                (true, true) => {
                    l1_staged.push((digest.clone(), Arc::clone(&shared)));
                    records.push(PutRecord {
                        digest,
                        provider_id: entry.provider_id,
                        provider_fingerprint: entry.provider_fingerprint,
                        source_lang: entry.source_lang,
                        target_lang: entry.target_lang,
                        mode: entry.mode,
                        glossary_hash: entry.glossary_hash,
                        translated: shared,
                    });
                }
                (true, false) => {
                    l1_staged.push((digest, shared));
                }
                (false, true) => {
                    records.push(PutRecord {
                        digest,
                        provider_id: entry.provider_id,
                        provider_fingerprint: entry.provider_fingerprint,
                        source_lang: entry.source_lang,
                        target_lang: entry.target_lang,
                        mode: entry.mode,
                        glossary_hash: entry.glossary_hash,
                        translated: shared,
                    });
                }
                (false, false) => {}
            }
        }

        // Commit L2 before updating L1 so SQLite failures or concurrent shutdown
        // never leave uncommitted entries in memory. Always obtain a monotonic
        // `commit_seq` from the worker so concurrent puts never skew L1 vs L2.
        let commit_seq = self
            .send_command(|reply| WorkerCommand::PutBatch {
                records,
                now_secs,
                reply,
            })
            .await?;

        if stage_l1 {
            let mut l1 = self.lock_l1()?;
            if !self.inner.closed.load(Ordering::Acquire)
                && l1.config.enabled
                && l1.clear_epoch == start_clear_epoch
            {
                l1.generation = l1.generation.wrapping_add(1);
                for (digest, translated) in l1_staged {
                    l1.insert(digest, translated, now_secs, commit_seq);
                }
            }
        }
        Ok(())
    }

    /// Return current L1/L2 entry counts, hit/miss counters, history count, and DB size.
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
            history_entries: disk.history_entries,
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
        l1.hits = 0;
        l1.misses = 0;
        Ok(())
    }

    /// Append a translation entry to persistent history and prune entries beyond `max_entries`.
    pub async fn record_history(&self, record: HistoryRecord) -> Result<(), CacheError> {
        self.ensure_open()?;
        let entry = HistoryInsert {
            source_text: record.source_text,
            translated_text: record.translated_text,
            source_lang: record.source_lang,
            target_lang: record.target_lang,
            provider_id: record.provider_id,
            max_entries: record.max_entries,
            now_secs: self.inner.clock.now_secs(),
        };
        self.send_command(|reply| WorkerCommand::RecordHistory { entry, reply })
            .await
    }

    /// List recorded history entries newest first, optionally filtered by substring match.
    pub async fn list_history(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HistoryEntry>, CacheError> {
        self.ensure_open()?;
        let query = query.map(ToOwned::to_owned);
        self.send_command(|reply| WorkerCommand::ListHistory {
            query,
            limit,
            reply,
        })
        .await
    }

    /// Delete all entries from the persistent history table.
    pub async fn clear_history(&self) -> Result<(), CacheError> {
        self.ensure_open()?;
        self.send_command(|reply| WorkerCommand::ClearHistory { reply })
            .await
    }

    /// Apply a new [`CacheConfig`], resizing L1 and enforcing the new `max_disk_entries` limit.
    pub async fn update_config(&self, cfg: CacheConfig) -> Result<(), CacheError> {
        self.ensure_open()?;
        let max_disk_entries = cfg.max_disk_entries;
        self.lock_l1()?.apply_config(cfg);
        self.send_command(|reply| WorkerCommand::EnforceMaxDisk {
            max_disk_entries,
            reply: Some(reply),
        })
        .await
    }

    /// Synchronously apply a new [`CacheConfig`] to L1 and enqueue L2 disk-limit enforcement.
    ///
    /// Intended for synchronous hot-reload paths in the LSP/proxy. If the worker command
    /// queue is full or the cache is already closed, a warning is logged while L1 remains
    /// updated.
    pub fn update_config_now(&self, cfg: CacheConfig) {
        let max_disk_entries = cfg.max_disk_entries;
        if let Ok(mut l1) = self.lock_l1() {
            l1.apply_config(cfg);
        } else {
            tracing::warn!("failed to acquire L1 cache lock during update_config_now");
        }
        if self.inner.closed.load(Ordering::Acquire) {
            return;
        }
        if let Err(err) = self
            .inner
            .worker_tx
            .try_send(WorkerCommand::EnforceMaxDisk {
                max_disk_entries,
                reply: None,
            })
        {
            tracing::warn!(
                error = %err,
                max_disk_entries,
                "failed to enqueue disk limit enforcement during update_config_now"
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
            match &*state {
                ShutdownState::Done(outcome) => {
                    return outcome.clone().map_err(CacheError::ShutdownFailed);
                }
                ShutdownState::InProgress(existing_rx) => existing_rx.clone(),
                ShutdownState::NotStarted => {
                    self.inner.closed.store(true, Ordering::Release);
                    let (tx, rx) = watch::channel(None);
                    *state = ShutdownState::InProgress(rx.clone());
                    let inner = Arc::clone(&self.inner);
                    drop(state);

                    tokio::spawn(async move {
                        let outcome = run_shutdown(&inner).await;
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
                    ShutdownState::NotStarted | ShutdownState::InProgress(_) => {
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

async fn run_shutdown(inner: &Arc<Inner>) -> Result<(), String> {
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

    let handle = inner
        .worker_handle
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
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
    use std::sync::atomic::AtomicI64;
    use std::time::{SystemTime, UNIX_EPOCH};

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
            let path = std::env::temp_dir()
                .join(format!("rstrans-cache-test-{label}-{pid}-{nanos}"))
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

    fn history_record(
        source: &str,
        translated: &str,
        provider: &str,
        max_entries: usize,
    ) -> HistoryRecord {
        HistoryRecord {
            source_text: source.to_owned(),
            translated_text: translated.to_owned(),
            source_lang: "en".to_owned(),
            target_lang: "zh-CN".to_owned(),
            provider_id: provider.to_owned(),
            max_entries,
        }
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
        let k = key("hello")
            .with_provider_fingerprint("fp-v1")
            .with_glossary_hash("gh-1");
        cache.put(&k, "你好").await.unwrap();
        cache
            .record_history(history_record("hello", "你好", "google2", 10))
            .await
            .unwrap();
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
        let different_fp = key("hello")
            .with_provider_fingerprint("fp-v2")
            .with_glossary_hash("gh-1");
        assert_eq!(
            reopened.get(&different_fp).await.unwrap(),
            None,
            "changed provider fingerprint must miss"
        );

        let history = reopened.list_history(None, 10).await.unwrap();
        assert_eq!(history.len(), 1, "history should persist across reopen");
        assert_eq!(history[0].translated_text, "你好", "history value mismatch");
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
        cache
            .put_batch_owned(vec![
                (k_l1.clone(), "来自L1".to_owned()),
                (batch_one.clone(), "批量1".to_owned()),
                (batch_two.clone(), "批量2".to_owned()),
            ])
            .await
            .unwrap();

        let results = cache
            .get_batch(&[
                k_l1.clone(),
                k_l2.clone(),
                k_miss.clone(),
                batch_one.clone(),
            ])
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
        cache.put_batch_owned(entries).await.unwrap();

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
        let results_same_ts = cache.get_batch(&query_keys).await.unwrap();
        assert_eq!(
            results_same_ts, expected,
            "chunked get_batch with duplicates at same timestamp must match request order"
        );

        // Advance clock so all hits qualify for last_accessed touch update.
        clock.advance(10);
        let results_advanced_ts = cache.get_batch(&query_keys).await.unwrap();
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
    async fn history_record_prune_literal_wildcard_search_and_clear() {
        let clock = Arc::new(MockClock::new(500));
        let clock_dyn: Arc<dyn Clock> = Arc::<MockClock>::clone(&clock);
        let cache = TranslationCache::open_with_clock(
            CacheBackend::InMemory,
            CacheConfig::default(),
            clock_dyn,
        )
        .unwrap();

        cache
            .record_history(history_record("First alpha", "第一个阿尔法", "google2", 4))
            .await
            .unwrap();
        clock.advance(1);
        cache
            .record_history(history_record("Second Beta", "第二个贝塔", "bing", 4))
            .await
            .unwrap();
        clock.advance(1);
        cache
            .record_history(history_record("Third GAMMA", "第三个伽马", "google2", 4))
            .await
            .unwrap();
        clock.advance(1);
        cache
            .record_history(history_record("100% done_ok \\path", "完成", "google2", 4))
            .await
            .unwrap();
        clock.advance(1);
        cache
            .record_history(history_record("Fourth beta extra", "第四个", "google2", 4))
            .await
            .unwrap();

        let all = cache.list_history(None, 10).await.unwrap();
        assert_eq!(all.len(), 4, "history should prune to max_entries=4");
        assert_eq!(
            all[0].source_text, "Fourth beta extra",
            "newest entry first"
        );
        assert_eq!(all[3].source_text, "Second Beta", "oldest entry was pruned");

        let by_source = cache.list_history(Some("BETA"), 10).await.unwrap();
        assert_eq!(
            by_source.len(),
            2,
            "case-insensitive source substring match"
        );
        assert_eq!(
            by_source[0].source_text, "Fourth beta extra",
            "newest match first"
        );

        let by_target = cache.list_history(Some("伽马"), 10).await.unwrap();
        assert_eq!(by_target.len(), 1, "translated text substring match");
        assert_eq!(
            by_target[0].source_text, "Third GAMMA",
            "matched expected row"
        );

        let by_percent = cache.list_history(Some("%"), 10).await.unwrap();
        assert_eq!(by_percent.len(), 1, "`%` must match literally");
        let by_underscore = cache.list_history(Some("_"), 10).await.unwrap();
        assert_eq!(by_underscore.len(), 1, "`_` must match literally");
        let by_backslash = cache.list_history(Some("\\"), 10).await.unwrap();
        assert_eq!(by_backslash.len(), 1, "`\\` must match literally");

        let limited = cache.list_history(None, 1).await.unwrap();
        assert_eq!(limited.len(), 1, "limit should cap returned entries");

        cache.clear_history().await.unwrap();
        assert!(
            cache.list_history(None, 10).await.unwrap().is_empty(),
            "history should be empty after clear"
        );
        assert_eq!(
            cache.stats().await.unwrap().history_entries,
            0,
            "stats history count should be 0"
        );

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
        cache
            .record_history(history_record("hello", "你好", "google2", 10))
            .await
            .unwrap();

        cache.clear().await.unwrap();
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.memory_entries, 0, "L1 cleared");
        assert_eq!(stats.disk_entries, 0, "L2 cleared");
        assert_eq!(stats.hits, 0, "hits reset on clear");
        assert_eq!(stats.misses, 0, "misses reset on clear");
        assert_eq!(stats.history_entries, 1, "history preserved on cache clear");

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
                            let _ = cache.get_batch(std::slice::from_ref(&k)).await.unwrap();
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
    async fn history_search_cjk_and_mixed_case_fast_path() {
        let cfg = CacheConfig {
            enabled: true,
            max_memory_entries: 16,
            max_disk_entries: 32,
            ttl_days: 0,
        };
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).expect("open cache");
        cache
            .record_history(HistoryRecord {
                source_text: "Rust 异步编程".to_owned(),
                translated_text: "Rust async programming".to_owned(),
                source_lang: "zh-CN".to_owned(),
                target_lang: "en".to_owned(),
                provider_id: "google".to_owned(),
                max_entries: 10,
            })
            .await
            .expect("record history 1");
        cache
            .record_history(HistoryRecord {
                source_text: "你好世界".to_owned(),
                translated_text: "hello world".to_owned(),
                source_lang: "zh-CN".to_owned(),
                target_lang: "en".to_owned(),
                provider_id: "google".to_owned(),
                max_entries: 10,
            })
            .await
            .expect("record history 2");

        let cjk_hits = cache
            .list_history(Some("异步"), 10)
            .await
            .expect("list cjk");
        assert_eq!(cjk_hits.len(), 1, "CJK query should match via fast path");
        assert_eq!(cjk_hits[0].source_text, "Rust 异步编程", "matched CJK row");

        let mixed_hits = cache
            .list_history(Some("RUST"), 10)
            .await
            .expect("list mixed");
        assert_eq!(
            mixed_hits.len(),
            1,
            "uppercase query should match mixed-case CJK+ASCII row"
        );

        let lower_hits = cache
            .list_history(Some("hello"), 10)
            .await
            .expect("list lower");
        assert_eq!(lower_hits.len(), 1, "lowercase ASCII query should match");

        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn history_search_matches_unicode_titlecase_and_non_lu_casing() {
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default())
            .expect("open cache");
        cache
            .record_history(history_record("ǅungla", "jungle", "google2", 10))
            .await
            .expect("record titlecase");
        cache
            .record_history(history_record("Chapter Ⅰ", "第一章", "google2", 10))
            .await
            .expect("record roman numeral");
        cache
            .record_history(history_record("Option Ⓐ", "选项A", "google2", 10))
            .await
            .expect("record circled letter");

        let dz_hits = cache
            .list_history(Some("ǆ"), 10)
            .await
            .expect("search lowercase dz");
        assert_eq!(dz_hits.len(), 1, "titlecase ǅ must match lowercase ǆ");
        assert_eq!(dz_hits[0].source_text, "ǅungla", "matched ǅ row");

        let roman_hits = cache
            .list_history(Some("ⅰ"), 10)
            .await
            .expect("search lowercase roman numeral");
        assert_eq!(roman_hits.len(), 1, "roman numeral Ⅰ must match ⅰ");
        assert_eq!(roman_hits[0].source_text, "Chapter Ⅰ", "matched Ⅰ row");

        let circled_hits = cache
            .list_history(Some("ⓐ"), 10)
            .await
            .expect("search lowercase circled a");
        assert_eq!(circled_hits.len(), 1, "circled Ⓐ must match ⓐ");
        assert_eq!(circled_hits[0].source_text, "Option Ⓐ", "matched Ⓐ row");

        cache.shutdown().await.expect("shutdown");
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
        let digest = k.digest();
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
                            let _ = cache
                                .get_batch(std::slice::from_ref(&k))
                                .await
                                .expect("get_batch");
                        }
                        1 => {
                            cache
                                .put_batch_owned(vec![(k.clone(), format!("v-{task}-{step}"))])
                                .await
                                .expect("put_batch_owned");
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
        let owned = CacheKey::new("google2", "en", "zh-CN", "standard", "zero-copy")
            .with_provider_fingerprint("fp")
            .with_glossary_hash("gh");
        let ref_key = CacheKeyRef::new("google2", "en", "zh-CN", "standard", "zero-copy")
            .with_provider_fingerprint("fp")
            .with_glossary_hash("gh");

        cache
            .put_batch_prehashed(vec![CachePutOwned::from_key(owned, "零拷贝".to_owned())])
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

        // Wait for the enqueued EnforceMaxDisk(0) to be processed.
        let stats = cache.stats().await.expect("stats after async trim");
        assert_eq!(
            stats.disk_entries, 0,
            "enqueued EnforceMaxDisk(0) trimmed L2"
        );
        cache.shutdown().await.expect("shutdown");
    }
}
