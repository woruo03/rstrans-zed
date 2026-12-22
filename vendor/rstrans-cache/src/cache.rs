//! Two-tier translation cache combining an in-memory LRU with a dedicated SQLite worker.

use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use lru::LruCache;
use rstrans_protocol::config::CacheConfig;
use rstrans_protocol::types::{CacheStatsResponse, HistoryEntry};
use tokio::sync::{OnceCell, mpsc, oneshot};

use crate::error::CacheError;
use crate::key::CacheKey;
use crate::worker::{
    HistoryInsert, LookupRequest, PutRecord, WorkerCommand, is_expired, spawn_worker,
};

pub use crate::worker::CacheBackend;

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
    translated: String,
    created_at: i64,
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
        }
    }

    fn insert(&mut self, digest: String, translated: String, created_at: i64) {
        if self.cap.is_none() {
            return;
        }
        let _ = self.cache.put(
            digest,
            L1Entry {
                translated,
                created_at,
            },
        );
    }

    fn apply_config(&mut self, new_config: CacheConfig) {
        let new_cap = NonZeroUsize::new(new_config.max_memory_entries);
        let mut changed_shape = !new_config.enabled && self.config.enabled;
        match (self.cap, new_cap) {
            (_, None) => {
                self.cache.clear();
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

struct Inner {
    l1: Mutex<L1State>,
    worker_tx: mpsc::Sender<WorkerCommand>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
    shutdown_done: OnceCell<Option<String>>,
    closed: AtomicBool,
    hits: AtomicU64,
    misses: AtomicU64,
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
        let memory_entries = self.inner.l1.lock().map_or(0, |g| g.cache.len());
        f.debug_struct("TranslationCache")
            .field("memory_entries", &memory_entries)
            .field("hits", &self.inner.hits.load(Ordering::Relaxed))
            .field("misses", &self.inner.misses.load(Ordering::Relaxed))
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
        let (worker_tx, handle) = spawn_worker(backend)?;
        Ok(Self {
            inner: Arc::new(Inner {
                l1: Mutex::new(L1State::new(config)),
                worker_tx,
                worker_handle: Mutex::new(Some(handle)),
                shutdown_done: OnceCell::new(),
                closed: AtomicBool::new(false),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                clock,
            }),
        })
    }

    /// Look up a single key in L1 and then L2, promoting L2 hits into L1 and enforcing TTL.
    pub async fn get(&self, key: &CacheKey) -> Result<Option<String>, CacheError> {
        let mut results = self.get_batch(std::slice::from_ref(key)).await?;
        Ok(results.pop().flatten())
    }

    /// Store a single translation in L2 and then L1, enforcing `max_disk_entries` eviction.
    pub async fn put(&self, key: &CacheKey, translated: &str) -> Result<(), CacheError> {
        self.put_batch(&[(key, translated)]).await
    }

    /// Look up multiple keys in order, checking L1 first and batching L2 misses into one query.
    pub async fn get_batch(&self, keys: &[CacheKey]) -> Result<Vec<Option<String>>, CacheError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_open()?;

        let now_secs = self.inner.clock.now_secs();
        let digests: Vec<String> = keys.iter().map(CacheKey::digest).collect();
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
                pending.reserve(digests.len());
            } else {
                pending.reserve(digests.len().min(64));
            }
            for (index, digest) in digests.into_iter().enumerate() {
                if let Some(entry) = l1.cache.get(&digest) {
                    if is_expired(entry.created_at, now_secs, ttl_days) {
                        let _ = l1.cache.pop(&digest);
                        pending.push(LookupRequest { index, digest });
                    } else {
                        results[index] = Some(entry.translated.clone());
                        l1_hits = l1_hits.saturating_add(1);
                    }
                } else {
                    pending.push(LookupRequest { index, digest });
                }
            }
            (ttl_days, start_gen, start_clear_epoch)
        };

        if pending.is_empty() {
            self.inner.hits.fetch_add(l1_hits, Ordering::Relaxed);
            return Ok(results);
        }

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

        let same_clear_epoch = {
            let mut l1 = self.lock_l1()?;
            let can_promote = l1.config.enabled && l1.cap.is_some() && l1.generation == start_gen;
            let same_epoch = l1.clear_epoch == start_clear_epoch;
            for hit in l2_hits {
                if can_promote {
                    l1.insert(hit.digest, hit.translated.clone(), hit.created_at);
                }
                if let Some(slot) = results.get_mut(hit.index) {
                    *slot = Some(hit.translated);
                }
            }
            same_epoch
        };

        if same_clear_epoch {
            let total_hits = l1_hits.saturating_add(l2_hit_count);
            if total_hits > 0 {
                self.inner.hits.fetch_add(total_hits, Ordering::Relaxed);
            }
            if miss_count > 0 {
                self.inner.misses.fetch_add(miss_count, Ordering::Relaxed);
            }
        }
        Ok(results)
    }

    /// Store multiple translations by committing L2 first, then updating L1.
    pub async fn put_batch(&self, items: &[(&CacheKey, &str)]) -> Result<(), CacheError> {
        if items.is_empty() {
            return Ok(());
        }
        let owned: Vec<(CacheKey, String)> = items
            .iter()
            .map(|(key, translated)| ((*key).clone(), (*translated).to_owned()))
            .collect();
        self.put_batch_owned(owned).await
    }

    /// Store multiple owned translations by committing L2 first, then updating L1.
    ///
    /// Prefer this over [`Self::put_batch`] when callers already own the keys and values
    /// to avoid extra clones.
    pub async fn put_batch_owned(
        &self,
        entries: Vec<(CacheKey, String)>,
    ) -> Result<(), CacheError> {
        if entries.is_empty() {
            return Ok(());
        }
        self.ensure_open()?;

        let (max_disk_entries, stage_l1, start_clear_epoch) = {
            let l1 = self.lock_l1()?;
            if !l1.config.enabled {
                return Ok(());
            }
            (l1.config.max_disk_entries, l1.cap.is_some(), l1.clear_epoch)
        };

        let now_secs = self.inner.clock.now_secs();
        let mut records = Vec::with_capacity(entries.len());
        let mut l1_staged = if stage_l1 {
            Vec::with_capacity(entries.len())
        } else {
            Vec::new()
        };

        for (key, translated) in entries {
            let digest = key.digest();
            if stage_l1 {
                l1_staged.push((digest.clone(), translated.clone()));
            }
            records.push(PutRecord {
                digest,
                provider_id: key.provider_id,
                provider_fingerprint: key.provider_fingerprint,
                source_lang: key.source_lang,
                target_lang: key.target_lang,
                mode: key.mode,
                glossary_hash: key.glossary_hash,
                translated,
            });
        }

        // Commit L2 before updating L1 so SQLite failures or concurrent shutdown
        // never leave uncommitted entries in memory.
        self.send_command(|reply| WorkerCommand::PutBatch {
            records,
            now_secs,
            max_disk_entries,
            reply,
        })
        .await?;

        let mut l1 = self.lock_l1()?;
        if !self.inner.closed.load(Ordering::Acquire)
            && l1.config.enabled
            && l1.clear_epoch == start_clear_epoch
        {
            l1.generation = l1.generation.wrapping_add(1);
            for (digest, translated) in l1_staged {
                l1.insert(digest, translated, now_secs);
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
        let memory_entries = self.lock_l1()?.cache.len();
        Ok(CacheStatsResponse {
            memory_entries,
            disk_entries: disk.disk_entries,
            hits: self.inner.hits.load(Ordering::Relaxed),
            misses: self.inner.misses.load(Ordering::Relaxed),
            history_entries: disk.history_entries,
            db_size_bytes: disk.db_size_bytes,
        })
    }

    /// Clear all cached translations from L1 and L2 and reset hit/miss counters.
    pub async fn clear(&self) -> Result<(), CacheError> {
        self.ensure_open()?;
        {
            let mut l1 = self.lock_l1()?;
            l1.cache.clear();
            l1.generation = l1.generation.wrapping_add(1);
            l1.clear_epoch = l1.clear_epoch.wrapping_add(1);
        }
        self.inner.hits.store(0, Ordering::Relaxed);
        self.inner.misses.store(0, Ordering::Relaxed);
        self.send_command(|reply| WorkerCommand::ClearTranslations { reply })
            .await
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
            reply,
        })
        .await
    }

    /// Flush the WAL checkpoint, stop the SQLite worker thread, and join it cleanly.
    ///
    /// Concurrent and subsequent callers all wait until shutdown finishes and observe
    /// the same failure if checkpointing or worker join fails.
    pub async fn shutdown(&self) -> Result<(), CacheError> {
        let mut first_err: Option<CacheError> = None;
        let stored_err = self
            .inner
            .shutdown_done
            .get_or_init(|| async {
                self.inner.closed.store(true, Ordering::Release);

                let (reply_tx, reply_rx) = oneshot::channel();
                let send_result = self
                    .inner
                    .worker_tx
                    .send(WorkerCommand::Shutdown {
                        reply: Some(reply_tx),
                    })
                    .await;
                let checkpoint_result = if send_result.is_ok() {
                    reply_rx.await.unwrap_or(Err(CacheError::WorkerClosed))
                } else {
                    Ok(())
                };
                if let Err(err) = checkpoint_result {
                    first_err = Some(err);
                }

                let handle = self
                    .inner
                    .worker_handle
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.take());
                if let Some(handle) = handle {
                    let join_res = tokio::task::spawn_blocking(move || handle.join()).await;
                    if !matches!(join_res, Ok(Ok(()))) && first_err.is_none() {
                        first_err = Some(CacheError::WorkerPanicked);
                    }
                }
                first_err.as_ref().map(ToString::to_string)
            })
            .await;

        if let Some(err) = first_err {
            Err(err)
        } else if let Some(msg) = stored_err {
            Err(CacheError::ShutdownFailed(msg.clone()))
        } else {
            Ok(())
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
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).unwrap();
        let _ = cache
            .inner
            .shutdown_done
            .set(Some("checkpoint failed".to_owned()));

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
        let cache = TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).unwrap();
        cache.shutdown().await.unwrap();
        assert!(
            matches!(
                cache.put(&key("ghost"), "幽灵").await,
                Err(CacheError::WorkerClosed)
            ),
            "put after shutdown must fail"
        );
        assert_eq!(
            cache.lock_l1().unwrap().cache.len(),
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
        let cache = TranslationCache::open(CacheBackend::InMemory, cfg).unwrap();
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
            .unwrap();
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
            .unwrap();

        let cjk_hits = cache.list_history(Some("异步"), 10).await.unwrap();
        assert_eq!(cjk_hits.len(), 1, "CJK query should match via fast path");
        assert_eq!(cjk_hits[0].source_text, "Rust 异步编程", "matched CJK row");

        let mixed_hits = cache.list_history(Some("RUST"), 10).await.unwrap();
        assert_eq!(
            mixed_hits.len(),
            1,
            "uppercase query should match mixed-case CJK+ASCII row"
        );

        let lower_hits = cache.list_history(Some("hello"), 10).await.unwrap();
        assert_eq!(lower_hits.len(), 1, "lowercase ASCII query should match");

        cache.shutdown().await.unwrap();
    }
}
