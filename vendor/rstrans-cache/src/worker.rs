//! Dedicated SQLite worker thread managing L2 translation cache persistence.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread::{self, JoinHandle};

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
    pub(crate) digest: String,
}

#[derive(Debug)]
pub(crate) struct LookupHit {
    pub(crate) index: usize,
    pub(crate) digest: String,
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
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;\
                 PRAGMA journal_mode = WAL;\
                 PRAGMA synchronous = NORMAL;\
                 PRAGMA foreign_keys = ON;",
            )?;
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

    init_schema(&mut conn)?;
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
        let mut indices_by_key: HashMap<&str, Vec<usize>> = HashMap::with_capacity(lookups.len());
        let mut unique_keys: Vec<&str> = Vec::with_capacity(lookups.len());
        for lookup in lookups {
            let key = lookup.digest.as_str();
            if let Some(indices) = indices_by_key.get_mut(key) {
                indices.push(lookup.index);
            } else {
                unique_keys.push(key);
                indices_by_key.insert(key, vec![lookup.index]);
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
                let Some((&borrowed_key, indices)) = indices_by_key.get_key_value(cache_key) else {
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
                                digest: String::new(),
                                translated: translated.clone(),
                                created_at,
                                promote: false,
                            });
                        }
                        hits.push(LookupHit {
                            index: last_idx,
                            digest: borrowed_key.to_owned(),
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

    struct TempSqliteFile(PathBuf);

    impl TempSqliteFile {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let pid = std::process::id();
            let dir =
                std::env::temp_dir().join(format!("rstrans-worker-test-{label}-{pid}-{nanos}"));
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
}
