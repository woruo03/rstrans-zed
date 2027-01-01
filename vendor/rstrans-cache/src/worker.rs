//! Dedicated SQLite worker thread managing L2 translation cache persistence.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior, params, params_from_iter};
use tokio::sync::{mpsc, oneshot};

use crate::error::CacheError;

const SECS_PER_DAY: u64 = 86_400;
const SCHEMA_VERSION: i64 = 2;
/// Maximum forward timestamp skew tolerated before treating a row as corrupted/expired.
const MAX_FUTURE_CLOCK_SKEW_SECS: i64 = 300;
/// Bounded worker command queue capacity for backpressure under burst writes.
const COMMAND_QUEUE_CAPACITY: usize = 256;
/// Maximum number of bind parameters per chunked `IN (...)` lookup query.
const GET_BATCH_CHUNK_SIZE: usize = 500;
/// Minimum age (seconds) of an L2 hit's `last_accessed` before rewriting it in a
/// `BEGIN IMMEDIATE` transaction, avoiding WAL write amplification on frequent reads.
const LAST_ACCESSED_TOUCH_INTERVAL_SECS: i64 = 60;
/// Total retry budget for SQLite lock-upgrade `SQLITE_BUSY` errors during initial open/WAL setup.
const OPEN_BUSY_RETRY_BUDGET: Duration = Duration::from_secs(5);
/// Cap on per-attempt sleep backoff while retrying initial open/WAL setup.
const OPEN_BUSY_MAX_BACKOFF_MS: u64 = 50;

/// Storage backend selection for the SQLite L2 tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheBackend {
    /// Persist SQLite database at the given file path (parent directories created as needed).
    Persistent(PathBuf),
    /// Ephemeral in-memory SQLite database suitable for tests or stateless runs.
    InMemory,
}

#[derive(Debug)]
pub(crate) struct LookupRequest {
    pub(crate) index: usize,
    pub(crate) hash: crate::CacheHash,
    pub(crate) digest: String,
}

#[derive(Debug)]
pub(crate) struct LookupHit {
    pub(crate) index: usize,
    pub(crate) hash: crate::CacheHash,
    pub(crate) translated: String,
    pub(crate) created_at: i64,
    /// `true` for exactly one hit per unique key so L1 promotion never duplicates work.
    pub(crate) promote: bool,
}

#[derive(Debug)]
pub(crate) struct PutRecord {
    pub(crate) digest: String,
    pub(crate) provider_id: String,
    pub(crate) provider_fingerprint: String,
    pub(crate) source_lang: String,
    pub(crate) target_lang: String,
    pub(crate) mode: String,
    pub(crate) glossary_hash: String,
    pub(crate) translated: Arc<str>,
}

#[derive(Debug)]
pub(crate) struct DiskStats {
    pub(crate) disk_entries: usize,
    pub(crate) db_size_bytes: u64,
}

pub(crate) enum WorkerCommand {
    GetBatch {
        lookups: Vec<LookupRequest>,
        now_secs: i64,
        ttl_days: u64,
        reply: oneshot::Sender<Result<Vec<LookupHit>, CacheError>>,
    },
    PutBatch {
        records: Vec<PutRecord>,
        now_secs: i64,
        reply: oneshot::Sender<Result<u64, CacheError>>,
    },
    Stats {
        reply: oneshot::Sender<Result<DiskStats, CacheError>>,
    },
    ClearTranslations {
        reply: oneshot::Sender<Result<(), CacheError>>,
    },
    EnforceMaxDisk {
        reply: Option<oneshot::Sender<Result<(), CacheError>>>,
    },
    Shutdown {
        reply: Option<oneshot::Sender<Result<(), CacheError>>>,
    },
}

pub(crate) fn spawn_worker(
    backend: CacheBackend,
    max_disk_entries: Arc<AtomicUsize>,
) -> Result<(mpsc::Sender<WorkerCommand>, JoinHandle<()>), CacheError> {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerCommand>(COMMAND_QUEUE_CAPACITY);
    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<(), CacheError>>(1);

    let handle = thread::Builder::new()
        .name("rstrans-cache-sqlite".to_owned())
        .spawn(move || {
            let mut db = match open_database(&backend) {
                Ok(conn) => {
                    let _ = ready_tx.send(Ok(()));
                    DbWorker {
                        conn,
                        backend,
                        max_disk_entries,
                        commit_seq: 0,
                    }
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            db.run_loop(&mut cmd_rx);
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok((cmd_tx, handle)),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            let _ = handle.join();
            Err(CacheError::WorkerPanicked)
        }
    }
}

/// Check whether a cached entry is expired given its creation timestamp and TTL.
///
/// - `ttl_days == 0` disables TTL expiration.
/// - Rows whose `created_at` is more than [`MAX_FUTURE_CLOCK_SKEW_SECS`] ahead of
///   `now_secs` are treated as expired so corrupted/skewed future timestamps self-heal.
pub(crate) fn is_expired(created_at: i64, now_secs: i64, ttl_days: u64) -> bool {
    if ttl_days == 0 {
        return false;
    }
    if i128::from(created_at) - i128::from(now_secs) > i128::from(MAX_FUTURE_CLOCK_SKEW_SECS) {
        return true;
    }
    let ttl_secs = u128::from(ttl_days).saturating_mul(u128::from(SECS_PER_DAY));
    let age_secs = i128::from(now_secs) - i128::from(created_at);
    u128::try_from(age_secs).unwrap_or(0) >= ttl_secs
}

fn is_busy_error(err: &CacheError) -> bool {
    matches!(
        err,
        CacheError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn retry_on_busy<T>(mut op: impl FnMut() -> Result<T, CacheError>) -> Result<T, CacheError> {
    static RETRY_SALT: AtomicU64 = AtomicU64::new(0);

    let deadline = Instant::now() + OPEN_BUSY_RETRY_BUDGET;
    let mut backoff_ms: u64 = 5;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if is_busy_error(&err) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(err);
                }
                let salt_ms = RETRY_SALT.fetch_add(1, Ordering::Relaxed) % 7;
                let sleep_for = Duration::from_millis(backoff_ms.saturating_add(salt_ms))
                    .min(deadline.saturating_duration_since(now));
                thread::sleep(sleep_for);
                backoff_ms = backoff_ms.saturating_mul(2).min(OPEN_BUSY_MAX_BACKOFF_MS);
            }
            Err(err) => return Err(err),
        }
    }
}

fn open_database(backend: &CacheBackend) -> Result<Connection, CacheError> {
    let mut conn = match backend {
        CacheBackend::Persistent(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let conn = Connection::open(path)?;
            // `busy_timeout` must precede `journal_mode = WAL` so opening under
            // contention waits instead of failing immediately with SQLITE_BUSY.
            conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
            // Two concurrent openers on a brand-new DB can both take a SHARED lock while
            // running `PRAGMA journal_mode = WAL` and hit SQLite's immediate lock-upgrade
            // deadlock (`SQLITE_BUSY` without invoking `busy_timeout`). Retry with short
            // backoff so the losing connection drops its SHARED lock and WAL setup finishes.
            retry_on_busy(|| {
                conn.execute_batch(
                    "PRAGMA journal_mode = WAL;\
                     PRAGMA synchronous = NORMAL;\
                     PRAGMA foreign_keys = ON;",
                )?;
                Ok(())
            })?;
            conn
        }
        CacheBackend::InMemory => {
            let conn = Connection::open_in_memory()?;
            conn.execute_batch(
                "PRAGMA synchronous = NORMAL;\
                 PRAGMA foreign_keys = ON;",
            )?;
            conn
        }
    };

    retry_on_busy(|| init_schema(&mut conn))?;
    Ok(conn)
}

fn init_schema(conn: &mut Connection) -> Result<(), CacheError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(CacheError::UnsupportedSchemaVersion(version));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Re-read inside IMMEDIATE so concurrent first-openers never re-run migrations
    // or miss an unsupported/negative schema version written before lock acquisition.
    let mut version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(CacheError::UnsupportedSchemaVersion(version));
    }

    if version == 0 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS translations (
                cache_key TEXT PRIMARY KEY,
                provider_id TEXT NOT NULL,
                source_lang TEXT NOT NULL,
                target_lang TEXT NOT NULL,
                mode TEXT NOT NULL,
                translated TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                last_accessed INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_text TEXT NOT NULL,
                translated_text TEXT NOT NULL,
                source_lang TEXT NOT NULL,
                target_lang TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_history_created_at
                ON history(created_at);
            PRAGMA user_version = 1;",
        )?;
        version = 1;
    }

    if version == 1 {
        if !has_column(&tx, "translations", "provider_fingerprint")? {
            tx.execute_batch(
                "ALTER TABLE translations ADD COLUMN provider_fingerprint TEXT NOT NULL DEFAULT '';",
            )?;
        }
        if !has_column(&tx, "translations", "glossary_hash")? {
            tx.execute_batch(
                "ALTER TABLE translations ADD COLUMN glossary_hash TEXT NOT NULL DEFAULT '';",
            )?;
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_translations_last_accessed;
             CREATE INDEX IF NOT EXISTS idx_translations_evict
                 ON translations(last_accessed, created_at, cache_key);
             PRAGMA user_version = 2;",
        )?;
    }

    tx.commit()?;
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, CacheError> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

struct DbWorker {
    conn: Connection,
    backend: CacheBackend,
    max_disk_entries: Arc<AtomicUsize>,
    commit_seq: u64,
}

impl DbWorker {
    fn run_loop(&mut self, cmd_rx: &mut mpsc::Receiver<WorkerCommand>) {
        while let Some(cmd) = cmd_rx.blocking_recv() {
            match cmd {
                WorkerCommand::GetBatch {
                    lookups,
                    now_secs,
                    ttl_days,
                    reply,
                } => {
                    let _ = reply.send(self.get_batch(&lookups, now_secs, ttl_days));
                }
                WorkerCommand::PutBatch {
                    records,
                    now_secs,
                    reply,
                } => {
                    let _ = reply.send(self.put_batch(&records, now_secs));
                }
                WorkerCommand::Stats { reply } => {
                    let _ = reply.send(self.stats());
                }
                WorkerCommand::ClearTranslations { reply } => {
                    let _ = reply.send(self.clear_translations());
                }
                WorkerCommand::EnforceMaxDisk { reply } => {
                    let result = self.enforce_max_disk_entries();
                    if let Some(tx) = reply {
                        let _ = tx.send(result);
                    } else if let Err(err) = result {
                        tracing::warn!(
                            error = %err,
                            max_disk_entries = self.max_disk_entries.load(Ordering::Acquire),
                            "background disk cache limit enforcement failed"
                        );
                    }
                }
                WorkerCommand::Shutdown { reply } => {
                    let result = self.checkpoint_wal();
                    if let Some(tx) = reply {
                        let _ = tx.send(result);
                    } else if let Err(err) = result {
                        tracing::warn!(error = %err, "WAL checkpoint failed during cache worker shutdown");
                    }
                    return;
                }
            }
        }
        // Best-effort WAL checkpoint if all senders dropped without explicit Shutdown.
        if let Err(err) = self.checkpoint_wal() {
            tracing::warn!(error = %err, "WAL checkpoint failed during cache worker exit");
        }
    }

    fn get_batch(
        &mut self,
        lookups: &[LookupRequest],
        now_secs: i64,
        ttl_days: u64,
    ) -> Result<Vec<LookupHit>, CacheError> {
        if lookups.is_empty() {
            return Ok(Vec::new());
        }

        // Deduplicate lookup keys while preserving every caller index so duplicate
        // keys in one batch all receive their hit in request order.
        let mut indices_by_key: HashMap<&str, (crate::CacheHash, Vec<usize>)> =
            HashMap::with_capacity(lookups.len());
        let mut unique_keys: Vec<&str> = Vec::with_capacity(lookups.len());
        for lookup in lookups {
            let key = lookup.digest.as_str();
            if let Some((_, indices)) = indices_by_key.get_mut(key) {
                indices.push(lookup.index);
            } else {
                unique_keys.push(key);
                indices_by_key.insert(key, (lookup.hash, vec![lookup.index]));
            }
        }

        let mut hits = Vec::new();
        // Because `unique_keys` is deduplicated and `cache_key` is a PRIMARY KEY,
        // each key is returned at most once across all chunks.
        let mut to_touch: Vec<&str> = Vec::new();
        let mut expired_rows: Vec<(&str, i64)> = Vec::new();

        for chunk in unique_keys.chunks(GET_BATCH_CHUNK_SIZE) {
            let mut cached_stmt;
            let mut ad_hoc_stmt;
            let select_stmt: &mut rusqlite::Statement<'_> = if chunk.len() == 1 {
                cached_stmt = self.conn.prepare_cached(
                    "SELECT cache_key, translated, created_at, last_accessed \
                     FROM translations WHERE cache_key = ?1",
                )?;
                &mut cached_stmt
            } else {
                let sql = format!(
                    "SELECT cache_key, translated, created_at, last_accessed \
                     FROM translations WHERE cache_key IN ({})",
                    build_placeholders(chunk.len())
                );
                ad_hoc_stmt = self.conn.prepare(&sql)?;
                &mut ad_hoc_stmt
            };
            let mut rows = select_stmt.query(params_from_iter(chunk.iter().copied()))?;

            while let Some(row) = rows.next()? {
                let cache_key = row.get_ref(0)?.as_str().map_err(|err| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(err),
                    )
                })?;
                let Some((&borrowed_key, &(hash, ref indices))) =
                    indices_by_key.get_key_value(cache_key)
                else {
                    continue;
                };
                let created_at: i64 = row.get(2)?;
                if is_expired(created_at, now_secs, ttl_days) {
                    expired_rows.push((borrowed_key, created_at));
                } else {
                    let translated: String = row.get(1)?;
                    let last_accessed: i64 = row.get(3)?;
                    if now_secs.saturating_sub(last_accessed) >= LAST_ACCESSED_TOUCH_INTERVAL_SECS {
                        to_touch.push(borrowed_key);
                    }
                    if let Some((&last_idx, rest)) = indices.split_last() {
                        for &idx in rest {
                            hits.push(LookupHit {
                                index: idx,
                                hash,
                                translated: translated.clone(),
                                created_at,
                                promote: false,
                            });
                        }
                        hits.push(LookupHit {
                            index: last_idx,
                            hash,
                            translated,
                            created_at,
                            promote: true,
                        });
                    }
                }
            }
        }

        if !to_touch.is_empty() || !expired_rows.is_empty() {
            // Best-effort maintenance: never discard already-fetched valid L2 hits.
            if let Err(err) = self.apply_read_maintenance(&to_touch, &expired_rows, now_secs) {
                tracing::warn!(
                    error = %err,
                    touch_count = to_touch.len(),
                    expired_count = expired_rows.len(),
                    "best-effort L2 read maintenance failed"
                );
            }
        }

        Ok(hits)
    }

    fn apply_read_maintenance(
        &mut self,
        to_touch: &[&str],
        expired_rows: &[(&str, i64)],
        now_secs: i64,
    ) -> Result<(), CacheError> {
        // Use IMMEDIATE for writes so WAL contention waits on `busy_timeout`
        // instead of failing immediately on a DEFERRED reader->writer upgrade.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !to_touch.is_empty() {
            let mut touch_stmt = tx.prepare_cached(
                "UPDATE translations SET last_accessed = ?1 WHERE cache_key = ?2 AND last_accessed < ?1",
            )?;
            for &key in to_touch {
                touch_stmt.execute(params![now_secs, key])?;
            }
        }
        if !expired_rows.is_empty() {
            let mut del_stmt = tx.prepare_cached(
                "DELETE FROM translations WHERE cache_key = ?1 AND created_at = ?2",
            )?;
            for &(key, created_at) in expired_rows {
                del_stmt.execute(params![key, created_at])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn put_batch(&mut self, records: &[PutRecord], now_secs: i64) -> Result<u64, CacheError> {
        let max_disk_entries = self.max_disk_entries.load(Ordering::Acquire);
        if max_disk_entries == 0 || records.is_empty() {
            self.commit_seq = self.commit_seq.wrapping_add(1);
            return Ok(self.commit_seq);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO translations (
                    cache_key, provider_id, provider_fingerprint, source_lang, target_lang,
                    mode, glossary_hash, translated, created_at, last_accessed
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                 ON CONFLICT(cache_key) DO UPDATE SET
                    provider_id = excluded.provider_id,
                    provider_fingerprint = excluded.provider_fingerprint,
                    source_lang = excluded.source_lang,
                    target_lang = excluded.target_lang,
                    mode = excluded.mode,
                    glossary_hash = excluded.glossary_hash,
                    translated = excluded.translated,
                    created_at = excluded.created_at,
                    last_accessed = excluded.last_accessed",
            )?;

            for record in records {
                upsert.execute(params![
                    record.digest,
                    record.provider_id,
                    record.provider_fingerprint,
                    record.source_lang,
                    record.target_lang,
                    record.mode,
                    record.glossary_hash,
                    record.translated.as_ref(),
                    now_secs,
                ])?;
            }
        }

        evict_excess_translations(&tx, max_disk_entries)?;
        tx.commit()?;
        self.commit_seq = self.commit_seq.wrapping_add(1);
        Ok(self.commit_seq)
    }

    fn enforce_max_disk_entries(&mut self) -> Result<(), CacheError> {
        let max_disk_entries = self.max_disk_entries.load(Ordering::Acquire);
        if max_disk_entries == 0 && matches!(self.backend, CacheBackend::Persistent(_)) {
            return Ok(());
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        evict_excess_translations(&tx, max_disk_entries)?;
        tx.commit()?;
        Ok(())
    }

    fn stats(&self) -> Result<DiskStats, CacheError> {
        let disk_entries = count_translations(&self.conn)?;
        let db_size_bytes = match &self.backend {
            CacheBackend::Persistent(path) => persistent_db_size(path),
            CacheBackend::InMemory => in_memory_db_size(&self.conn),
        };

        Ok(DiskStats {
            disk_entries,
            db_size_bytes,
        })
    }

    fn clear_translations(&mut self) -> Result<(), CacheError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM translations", [])?;
        tx.commit()?;
        Ok(())
    }

    fn checkpoint_wal(&self) -> Result<(), CacheError> {
        if matches!(self.backend, CacheBackend::Persistent(_)) {
            let mut stmt = self.conn.prepare("PRAGMA wal_checkpoint(TRUNCATE)")?;
            let mut rows = stmt.query([])?;
            let _ = rows.next()?;
        }
        Ok(())
    }
}

fn build_placeholders(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(count.saturating_mul(2).saturating_sub(1));
    for i in 0..count {
        if i > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

fn evict_excess_translations(conn: &Connection, max_disk_entries: usize) -> Result<(), CacheError> {
    let count = count_translations(conn)?;
    if max_disk_entries == 0 {
        if count > 0 {
            let mut stmt = conn.prepare_cached("DELETE FROM translations")?;
            stmt.execute([])?;
        }
        return Ok(());
    }

    if count > max_disk_entries {
        let excess = i64::try_from(count - max_disk_entries).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare_cached(
            "DELETE FROM translations
             WHERE cache_key IN (
                 SELECT cache_key FROM translations
                 ORDER BY last_accessed ASC, created_at ASC, cache_key ASC
                 LIMIT ?1
             )",
        )?;
        stmt.execute(params![excess])?;
    }
    Ok(())
}

fn count_translations(conn: &Connection) -> Result<usize, CacheError> {
    let mut stmt = conn.prepare_cached("SELECT COUNT(*) FROM translations")?;
    let count: i64 = stmt.query_row([], |row| row.get(0))?;
    usize::try_from(count)
        .map_err(|_| CacheError::InvalidData(format!("row count out of range: {count}")))
}

fn persistent_db_size(path: &Path) -> u64 {
    let mut total = file_len_or_zero(path);
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    total = total.saturating_add(file_len_or_zero(Path::new(&wal)));

    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    total = total.saturating_add(file_len_or_zero(Path::new(&shm)));
    total
}

fn file_len_or_zero(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

fn in_memory_db_size(conn: &Connection) -> u64 {
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap_or(0);
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap_or(0);
    let count = u64::try_from(page_count).unwrap_or(0);
    let size = u64::try_from(page_size).unwrap_or(0);
    count.saturating_mul(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_SQLITE_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempSqliteFile(PathBuf);

    impl TempSqliteFile {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let pid = std::process::id();
            let seq = TEMP_SQLITE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("rstrans-worker-test-{label}-{pid}-{nanos}-{seq}"));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir.join("cache.sqlite"))
        }
    }

    impl Drop for TempSqliteFile {
        fn drop(&mut self) {
            if let Some(parent) = self.0.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
    }

    fn make_record(digest: &str, translated: &str) -> PutRecord {
        PutRecord {
            digest: digest.to_owned(),
            provider_id: "google2".to_owned(),
            provider_fingerprint: "fp-1".to_owned(),
            source_lang: "en".to_owned(),
            target_lang: "zh-CN".to_owned(),
            mode: "standard".to_owned(),
            glossary_hash: "gh-1".to_owned(),
            translated: Arc::from(translated),
        }
    }

    fn make_worker(backend: CacheBackend, max_disk: usize) -> DbWorker {
        let conn = open_database(&backend).expect("open_database in helper");
        DbWorker {
            conn,
            backend,
            max_disk_entries: Arc::new(AtomicUsize::new(max_disk)),
            commit_seq: 0,
        }
    }

    fn sqlite_object_exists(conn: &Connection, obj_type: &str, name: &str) -> bool {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
                params![obj_type, name],
                |row| row.get(0),
            )
            .expect("query sqlite_master");
        count == 1
    }

    #[test]
    fn init_schema_rejects_unsupported_version_on_read_only_connection() {
        let temp = TempSqliteFile::new("ro-schema-version");

        for unsupported in [SCHEMA_VERSION + 1, 99, -1] {
            {
                let rw = Connection::open(&temp.0).expect("open rw sqlite");
                rw.execute_batch(&format!("PRAGMA user_version = {unsupported};"))
                    .expect("set user_version");
            }
            let mut ro =
                Connection::open_with_flags(&temp.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .expect("open read-only sqlite");
            let err = init_schema(&mut ro).expect_err("unsupported version must fail");
            assert!(
                matches!(err, CacheError::UnsupportedSchemaVersion(v) if v == unsupported),
                "read-only DB with user_version={unsupported} must report UnsupportedSchemaVersion, got {err:?}"
            );
        }

        // Confirm v0 on read-only genuinely fails with Sqlite (cannot acquire write lock)
        // while current SCHEMA_VERSION succeeds without write lock.
        {
            let rw = Connection::open(&temp.0).expect("open rw sqlite");
            rw.execute_batch("PRAGMA user_version = 0;")
                .expect("reset user_version");
        }
        let mut ro_v0 =
            Connection::open_with_flags(&temp.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open read-only v0 sqlite");
        assert!(
            matches!(init_schema(&mut ro_v0), Err(CacheError::Sqlite(_))),
            "migrating v0 on read-only connection must fail with Sqlite error"
        );
        drop(ro_v0);

        {
            let mut rw = Connection::open(&temp.0).expect("open rw sqlite");
            init_schema(&mut rw).expect("migrate to current schema");
        }
        let mut ro_current =
            Connection::open_with_flags(&temp.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open read-only current sqlite");
        assert!(
            init_schema(&mut ro_current).is_ok(),
            "current schema version must succeed on read-only connection"
        );
    }

    #[test]
    fn init_schema_fresh_db_creates_tables_indexes_and_v2() {
        let mut conn = Connection::open_in_memory().expect("open in-memory");
        init_schema(&mut conn).expect("init fresh schema");

        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read user_version");
        assert_eq!(version, SCHEMA_VERSION, "fresh DB upgraded to v2");
        assert!(
            sqlite_object_exists(&conn, "table", "translations"),
            "translations table created"
        );
        assert!(
            sqlite_object_exists(&conn, "table", "history"),
            "history table created for backward compatibility"
        );
        assert!(
            sqlite_object_exists(&conn, "index", "idx_history_created_at"),
            "history index created"
        );
        assert!(
            sqlite_object_exists(&conn, "index", "idx_translations_evict"),
            "eviction composite index created"
        );
        assert!(
            !sqlite_object_exists(&conn, "index", "idx_translations_last_accessed"),
            "legacy last_accessed index must not exist"
        );

        for col in [
            "cache_key",
            "provider_id",
            "provider_fingerprint",
            "source_lang",
            "target_lang",
            "mode",
            "glossary_hash",
            "translated",
            "created_at",
            "last_accessed",
        ] {
            assert!(
                has_column(&conn, "translations", col).expect("check column"),
                "translations must have column {col}"
            );
        }

        // Re-running init_schema on v2 is idempotent.
        init_schema(&mut conn).expect("idempotent init_schema on v2");
    }

    #[test]
    fn init_schema_migrates_v0_preserving_rows_and_creating_history() {
        let mut conn = Connection::open_in_memory().expect("open in-memory");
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
            INSERT INTO translations VALUES
                ('k1', 'google', 'en', 'zh-CN', 'standard', '值1', 100, 120),
                ('k2', 'bing', 'en', 'ja', 'hover', '値2', 200, 220);",
        )
        .expect("seed v0 schema");

        init_schema(&mut conn).expect("migrate v0 -> v2");

        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read version");
        assert_eq!(version, 2, "migrated to v2");
        assert!(
            sqlite_object_exists(&conn, "table", "history"),
            "v0->v1 migration must create backward-compatible history table"
        );
        assert!(
            sqlite_object_exists(&conn, "index", "idx_history_created_at"),
            "v0->v1 migration must create idx_history_created_at"
        );
        assert!(
            !sqlite_object_exists(&conn, "index", "idx_translations_last_accessed"),
            "v1->v2 migration drops legacy idx_translations_last_accessed"
        );
        assert!(
            sqlite_object_exists(&conn, "index", "idx_translations_evict"),
            "v1->v2 migration creates idx_translations_evict"
        );

        let (translated, fp, gh): (String, String, String) = conn
            .query_row(
                "SELECT translated, provider_fingerprint, glossary_hash \
                 FROM translations WHERE cache_key = 'k1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("legacy row preserved");
        assert_eq!(translated, "值1");
        assert_eq!(fp, "", "provider_fingerprint defaults to empty string");
        assert_eq!(gh, "", "glossary_hash defaults to empty string");
        assert_eq!(count_translations(&conn).expect("count"), 2);
    }

    #[test]
    fn init_schema_migrates_v1_and_handles_preexisting_columns() {
        // Case 1: clean v1 DB with both translations and history rows.
        let mut conn = Connection::open_in_memory().expect("open v1 db");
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
            CREATE TABLE history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_text TEXT NOT NULL,
                translated_text TEXT NOT NULL,
                source_lang TEXT NOT NULL,
                target_lang TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            INSERT INTO translations VALUES ('v1-k', 'google', 'en', 'zh-CN', 'standard', '旧', 10, 20);
            INSERT INTO history (source_text, translated_text, source_lang, target_lang, provider_id, created_at)
                VALUES ('hi', '嗨', 'en', 'zh-CN', 'google', 10);
            PRAGMA user_version = 1;",
        )
        .expect("seed v1 db");

        init_schema(&mut conn).expect("migrate v1 -> v2");
        assert_eq!(count_translations(&conn).expect("translations kept"), 1);
        let history_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .expect("history rows kept");
        assert_eq!(history_count, 1, "existing history rows preserved");

        // Case 2: v1 DB that already has provider_fingerprint & glossary_hash columns.
        let mut partial = Connection::open_in_memory().expect("open partial v1");
        partial
            .execute_batch(
                "CREATE TABLE translations (
                    cache_key TEXT PRIMARY KEY,
                    provider_id TEXT NOT NULL,
                    provider_fingerprint TEXT NOT NULL DEFAULT '',
                    source_lang TEXT NOT NULL,
                    target_lang TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    glossary_hash TEXT NOT NULL DEFAULT '',
                    translated TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    last_accessed INTEGER NOT NULL
                );
                PRAGMA user_version = 1;",
            )
            .expect("seed partial v1");
        init_schema(&mut partial).expect("has_column guard prevents duplicate column error");
        let version: i64 = partial
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, 2, "upgraded cleanly to v2");
    }

    #[test]
    fn init_schema_rejects_negative_and_future_user_versions() {
        for bad_version in [
            i64::from(i32::MIN),
            -100,
            -1,
            SCHEMA_VERSION + 1,
            999,
            i64::from(i32::MAX),
        ] {
            let mut conn = Connection::open_in_memory().expect("open mem db");
            conn.execute_batch(&format!("PRAGMA user_version = {bad_version};"))
                .expect("set user_version");
            let err = init_schema(&mut conn).expect_err("unsupported user_version must fail");
            assert!(
                matches!(err, CacheError::UnsupportedSchemaVersion(v) if v == bad_version),
                "expected UnsupportedSchemaVersion({bad_version}), got {err:?}"
            );
        }
    }

    #[test]
    fn open_database_rejects_corrupt_files_and_creates_nested_parents() {
        // Plaintext non-SQLite file.
        let corrupt_txt = TempSqliteFile::new("corrupt-text");
        std::fs::write(&corrupt_txt.0, b"this is definitely not a sqlite database")
            .expect("write garbage file");
        let err = open_database(&CacheBackend::Persistent(corrupt_txt.0.clone()))
            .expect_err("non-sqlite file must fail");
        assert!(
            err.is_corrupt_database(),
            "non-sqlite file error must classify as corrupt, got {err:?}"
        );

        // Corrupt SQLite magic header + invalid page bytes.
        let corrupt_hdr = TempSqliteFile::new("corrupt-header");
        let mut bad_bytes = b"SQLite format 3\0".to_vec();
        bad_bytes.extend_from_slice(&[0xFF; 4096]);
        std::fs::write(&corrupt_hdr.0, bad_bytes).expect("write corrupt header file");
        let err = open_database(&CacheBackend::Persistent(corrupt_hdr.0.clone()))
            .expect_err("corrupt header file must fail");
        assert!(
            err.is_corrupt_database(),
            "corrupt header error must classify as corrupt, got {err:?}"
        );

        // Path pointing to an existing directory must fail.
        let dir_path = corrupt_hdr.0.parent().expect("parent dir").to_path_buf();
        assert!(
            matches!(
                open_database(&CacheBackend::Persistent(dir_path)),
                Err(CacheError::Sqlite(_))
            ),
            "opening directory as sqlite db must return Sqlite error"
        );

        // Deep nested non-existent parent dirs are auto-created and WAL/FK enabled.
        let nested_base = TempSqliteFile::new("nested-create");
        let nested_db = nested_base
            .0
            .parent()
            .expect("base dir")
            .join("a/b/c/cache.sqlite");
        let conn = open_database(&CacheBackend::Persistent(nested_db.clone()))
            .expect("open creates missing parents");
        assert!(nested_db.exists(), "database file created");
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("read journal_mode");
        assert_eq!(mode.to_ascii_lowercase(), "wal", "WAL mode configured");
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("read foreign_keys");
        assert_eq!(fk, 1, "foreign_keys enabled");
    }

    #[test]
    fn evict_excess_translations_follows_deterministic_tiebreak_order() {
        let mut conn = Connection::open_in_memory().expect("open mem");
        init_schema(&mut conn).expect("init schema");

        // Rows designed to test all three tie-break levels:
        // (last_accessed ASC, created_at ASC, cache_key ASC).
        let rows = [
            ("k_oldest_access", 10_i64, 500_i64),
            ("k_tie_created_old", 20, 100),
            ("k_tie_key_a", 20, 200),
            ("k_tie_key_b", 20, 200),
            ("k_newest", 30, 50),
        ];
        for (k, last_acc, created) in rows {
            conn.execute(
                "INSERT INTO translations (
                    cache_key, provider_id, provider_fingerprint, source_lang, target_lang,
                    mode, glossary_hash, translated, created_at, last_accessed
                 ) VALUES (?1, 'g', '', 'en', 'zh-CN', 's', '', 'v', ?2, ?3)",
                params![k, created, last_acc],
            )
            .expect("insert row");
        }

        let remaining = |c: &Connection| -> Vec<String> {
            let mut stmt = c
                .prepare("SELECT cache_key FROM translations ORDER BY cache_key ASC")
                .expect("prepare");
            stmt.query_map([], |row| row.get(0))
                .expect("query")
                .map(|r| r.expect("row"))
                .collect()
        };

        // Limit >= count evicts nothing.
        evict_excess_translations(&conn, 5).expect("evict 5");
        assert_eq!(remaining(&conn).len(), 5, "no rows evicted when at limit");

        // Trim to 4 -> drops k_oldest_access (last_accessed=10).
        evict_excess_translations(&conn, 4).expect("evict to 4");
        assert!(!remaining(&conn).contains(&"k_oldest_access".to_owned()));

        // Trim to 3 -> drops k_tie_created_old (last_accessed=20, created_at=100).
        evict_excess_translations(&conn, 3).expect("evict to 3");
        assert!(!remaining(&conn).contains(&"k_tie_created_old".to_owned()));

        // Trim to 2 -> drops k_tie_key_a before k_tie_key_b (lexicographic key tie-break).
        evict_excess_translations(&conn, 2).expect("evict to 2");
        assert_eq!(
            remaining(&conn),
            vec!["k_newest".to_owned(), "k_tie_key_b".to_owned()],
            "tie-break order must preserve k_tie_key_b and k_newest"
        );
    }

    #[test]
    fn enforce_max_disk_entries_zero_behavior_persistent_vs_in_memory() {
        let temp = TempSqliteFile::new("enforce-zero");
        let mut persistent = make_worker(CacheBackend::Persistent(temp.0.clone()), 10);
        persistent
            .put_batch(&[make_record("p1", "一"), make_record("p2", "二")], 1_000)
            .expect("put persistent");
        persistent.max_disk_entries.store(0, Ordering::Release);
        persistent
            .enforce_max_disk_entries()
            .expect("enforce zero on persistent");
        assert_eq!(
            count_translations(&persistent.conn).expect("count persistent"),
            2,
            "Persistent max_disk_entries==0 must skip DELETE"
        );

        let mut in_mem = make_worker(CacheBackend::InMemory, 10);
        in_mem
            .put_batch(&[make_record("m1", "一"), make_record("m2", "二")], 1_000)
            .expect("put in-mem");
        in_mem.max_disk_entries.store(0, Ordering::Release);
        in_mem
            .enforce_max_disk_entries()
            .expect("enforce zero on in-mem");
        assert_eq!(
            count_translations(&in_mem.conn).expect("count in-mem"),
            0,
            "InMemory max_disk_entries==0 clears translations"
        );
    }

    #[test]
    fn worker_get_batch_cleans_expired_rows_and_deduplicates_promotion() {
        let mut worker = make_worker(CacheBackend::InMemory, 100);
        assert_eq!(
            worker
                .get_batch(&[], 1_000, 1)
                .expect("empty lookups")
                .len(),
            0,
            "empty lookup returns empty hits"
        );

        worker
            .put_batch(&[make_record("expired-k", "旧")], 1_000)
            .expect("put expired");
        worker
            .put_batch(&[make_record("fresh-k", "新")], 86_500)
            .expect("put fresh");

        let fresh_hash = crate::CacheHash::from_test_bytes(b"fresh-k");
        let lookups = vec![
            LookupRequest {
                index: 0,
                hash: fresh_hash,
                digest: "fresh-k".to_owned(),
            },
            LookupRequest {
                index: 1,
                hash: crate::CacheHash::from_test_bytes(b"expired-k"),
                digest: "expired-k".to_owned(),
            },
            LookupRequest {
                index: 2,
                hash: crate::CacheHash::from_test_bytes(b"missing-k"),
                digest: "missing-k".to_owned(),
            },
            LookupRequest {
                index: 3,
                hash: fresh_hash,
                digest: "fresh-k".to_owned(),
            },
        ];
        let hits = worker
            .get_batch(&lookups, 87_400, 1)
            .expect("get_batch mixed");
        assert_eq!(hits.len(), 2, "both duplicate indices for fresh-k returned");
        assert_eq!(hits[0].index, 0);
        assert!(
            !hits[0].promote,
            "first duplicate must not duplicate promote"
        );
        assert_eq!(hits[1].index, 3);
        assert!(hits[1].promote, "last duplicate carries promote=true");
        assert_eq!(hits[1].hash, fresh_hash);

        assert_eq!(
            count_translations(&worker.conn).expect("count after expiry cleanup"),
            1,
            "expired row must be deleted from SQLite during get_batch"
        );
    }

    #[test]
    fn worker_get_batch_touch_threshold_and_monotonicity() {
        let mut worker = make_worker(CacheBackend::InMemory, 100);
        worker
            .put_batch(&[make_record("k", "v")], 1_000)
            .expect("put k");

        let read_last_accessed = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT last_accessed FROM translations WHERE cache_key = 'k'",
                [],
                |row| row.get(0),
            )
            .expect("read last_accessed")
        };

        let lookup = [LookupRequest {
            index: 0,
            hash: crate::CacheHash::from_test_bytes(b"k"),
            digest: "k".to_owned(),
        }];
        // 59s elapsed (< 60s threshold): must not touch.
        let _ = worker.get_batch(&lookup, 1_059, 30).expect("get at +59s");
        assert_eq!(
            read_last_accessed(&worker.conn),
            1_000,
            "touch skipped at 59s"
        );

        // 60s elapsed (== threshold): must update last_accessed to 1060.
        let _ = worker.get_batch(&lookup, 1_060, 30).expect("get at +60s");
        assert_eq!(
            read_last_accessed(&worker.conn),
            1_060,
            "touch applied at exact 60s threshold"
        );

        // Smaller now_secs (clock moved slightly backwards within skew): must not regress last_accessed.
        let _ = worker.get_batch(&lookup, 1_010, 30).expect("get backward");
        assert_eq!(
            read_last_accessed(&worker.conn),
            1_060,
            "last_accessed must remain monotonic"
        );
    }

    #[test]
    fn worker_put_batch_upserts_deduplicates_and_wal_checkpoint_persists() {
        let temp = TempSqliteFile::new("wal-upsert");
        let mut worker = make_worker(CacheBackend::Persistent(temp.0.clone()), 100);

        // Empty records still bump commit_seq.
        let seq1 = worker.put_batch(&[], 1_000).expect("empty put");
        assert_eq!(seq1, 1, "empty put increments commit_seq");

        // Duplicate keys in single batch commit last value cleanly.
        let seq2 = worker
            .put_batch(
                &[make_record("dup", "first"), make_record("dup", "second")],
                1_000,
            )
            .expect("dup put");
        assert_eq!(seq2, 2);
        assert_eq!(count_translations(&worker.conn).expect("count"), 1);

        // Upsert updates metadata + translated without duplicating rows.
        let mut updated = make_record("dup", "third");
        updated.provider_id = "bing".to_owned();
        updated.provider_fingerprint = "fp-2".to_owned();
        updated.glossary_hash = "gh-2".to_owned();
        let _ = worker.put_batch(&[updated], 2_000).expect("upsert");
        assert_eq!(count_translations(&worker.conn).expect("still 1 row"), 1);

        // max_disk_entries == 0 skips write while still advancing commit_seq.
        worker.max_disk_entries.store(0, Ordering::Release);
        let seq4 = worker
            .put_batch(&[make_record("skipped", "x")], 3_000)
            .expect("zero max_disk put");
        assert_eq!(seq4, 4);
        assert_eq!(count_translations(&worker.conn).expect("skipped write"), 1);

        worker.checkpoint_wal().expect("checkpoint WAL");
        assert!(
            persistent_db_size(&temp.0) > 0,
            "persistent DB size must be > 0"
        );
        assert_eq!(
            persistent_db_size(Path::new("/nonexistent/rstrans-no-such-file.sqlite")),
            0,
            "missing path size must be 0"
        );
        drop(worker);

        // Reopen with fresh rusqlite Connection and verify durable persistence.
        let reopened = Connection::open(&temp.0).expect("reopen persisted db");
        let (pid, fp, gh, text, ts): (String, String, String, String, i64) = reopened
            .query_row(
                "SELECT provider_id, provider_fingerprint, glossary_hash, translated, created_at \
                 FROM translations WHERE cache_key = 'dup'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("read persisted upserted row");
        assert_eq!(
            (pid.as_str(), fp.as_str(), gh.as_str(), text.as_str(), ts),
            ("bing", "fp-2", "gh-2", "third", 2_000)
        );

        assert_eq!(build_placeholders(0), "");
        assert_eq!(build_placeholders(1), "?");
        assert_eq!(build_placeholders(3), "?,?,?");
        let mem = make_worker(CacheBackend::InMemory, 10);
        assert!(
            in_memory_db_size(&mem.conn) > 0,
            "initialized in-memory DB has non-zero page size"
        );
    }

    #[test]
    fn is_expired_exhaustive_boundary_matrix() {
        // ttl_days == 0 disables both age expiry and future clock-skew expiry.
        assert!(
            !is_expired(0, i64::MAX, 0),
            "ttl=0 never expires at i64::MAX"
        );
        assert!(
            !is_expired(i64::MIN, i64::MAX, 0),
            "ttl=0 never expires from i64::MIN"
        );
        assert!(
            !is_expired(10_000, 0, 0),
            "ttl=0 disables future skew expiry"
        );

        // Exact 1-day TTL boundaries.
        let created = 10_000_i64;
        let expires_at = created + 86_400;
        assert!(
            !is_expired(created, created, 1),
            "now == created_at is valid"
        );
        assert!(
            !is_expired(created, expires_at - 1, 1),
            "now == expires_at - 1 is valid"
        );
        assert!(
            is_expired(created, expires_at, 1),
            "now == expires_at is expired"
        );
        assert!(
            is_expired(created, expires_at + 1, 1),
            "now == expires_at + 1 is expired"
        );

        // Multi-day TTL boundary.
        let thirty_days = created + 30 * 86_400;
        assert!(!is_expired(created, thirty_days - 1, 30), "30d - 1s valid");
        assert!(is_expired(created, thirty_days, 30), "30d exact expired");

        // Future clock skew boundaries.
        assert!(!is_expired(1_299, 1_000, 1), "+299s skew valid");
        assert!(!is_expired(1_300, 1_000, 1), "+300s skew valid");
        assert!(is_expired(1_301, 1_000, 1), "+301s skew expired");

        // Negative timestamp safety (no overflow).
        assert!(
            !is_expired(-1_000, -1_000 + 86_399, 1),
            "negative ts before expiry"
        );
        assert!(
            is_expired(-1_000, -1_000 + 86_400, 1),
            "negative ts at expiry"
        );
        assert!(
            is_expired(i64::MAX, 0, 1),
            "i64::MAX created_at expires via skew"
        );
    }

    #[test]
    fn worker_get_batch_chunk_boundary_500_and_501_unique_keys() {
        let mut worker = make_worker(CacheBackend::InMemory, 1_000);
        // Seed 501 rows: 0..500 at t=50_000 (valid), row 500 at t=1_000 (will expire at t=90_000).
        let fresh_records: Vec<PutRecord> = (0..GET_BATCH_CHUNK_SIZE)
            .map(|i| make_record(&format!("chunk-k-{i:04}"), &format!("v-{i}")))
            .collect();
        worker
            .put_batch(&fresh_records, 50_000)
            .expect("put 500 fresh");
        worker
            .put_batch(&[make_record("chunk-k-0500", "expired-501st")], 1_000)
            .expect("put 501st expired");

        // Exact 500-key single chunk (no remainder chunk).
        let lookups_500: Vec<LookupRequest> = (0..GET_BATCH_CHUNK_SIZE)
            .map(|i| {
                let digest = format!("chunk-k-{i:04}");
                let hash = crate::CacheHash::from_test_bytes(digest.as_bytes());
                LookupRequest {
                    index: i,
                    hash,
                    digest,
                }
            })
            .collect();
        let hits_500 = worker
            .get_batch(&lookups_500, 90_000, 1)
            .expect("get exact 500");
        assert_eq!(hits_500.len(), GET_BATCH_CHUNK_SIZE, "all 500 valid hit");

        // 501 unique keys: chunk 1 = 500 keys (IN clause), chunk 2 = 1 key (prepare_cached = ?1).
        let mut lookups_501 = lookups_500;
        lookups_501.push(LookupRequest {
            index: GET_BATCH_CHUNK_SIZE,
            hash: crate::CacheHash::from_test_bytes(b"chunk-k-0500"),
            digest: "chunk-k-0500".to_owned(),
        });
        let hits_501 = worker
            .get_batch(&lookups_501, 90_000, 1)
            .expect("get 501 across chunk boundary");
        assert_eq!(
            hits_501.len(),
            GET_BATCH_CHUNK_SIZE,
            "expired 501st key in single-item second chunk must be excluded"
        );
        assert_eq!(
            count_translations(&worker.conn).expect("count after 501st cleanup"),
            GET_BATCH_CHUNK_SIZE,
            "expired 501st key must be deleted from SQLite"
        );
    }
}
