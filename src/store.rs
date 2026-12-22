//! Adapter implementing `rstrans_engine::TranslationStore` on top of `rstrans_cache::TranslationCache`.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rstrans_cache::{CacheKey, TranslationCache};
use rstrans_engine::error::EngineError;
use rstrans_engine::store::{BoxFuture, StoreEntry, StoreKey, TranslationStore};

fn to_cache_key(key: &StoreKey) -> CacheKey {
    CacheKey::new(
        &key.provider_id,
        &key.source_lang,
        &key.target_lang,
        key.mode.as_str(),
        &key.text,
    )
    .with_provider_fingerprint(&key.provider_fingerprint)
    .with_glossary_hash(&key.glossary_hash)
}

/// Remove the SQLite cache database and its WAL/SHM sidecar files (`cache.sqlite3*`).
///
/// Returns the number of files actually removed. Missing files are ignored.
///
/// # Errors
/// Returns an I/O error if removing an existing cache file fails for a reason other than `NotFound`.
pub fn clear_disk_cache_files(db_path: &Path) -> std::io::Result<usize> {
    let mut removed = 0_usize;
    for suffix in ["", "-wal", "-shm"] {
        let mut os = OsString::from(db_path.as_os_str());
        os.push(suffix);
        let candidate = PathBuf::from(os);
        match std::fs::remove_file(&candidate) {
            Ok(()) => removed += 1,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(removed)
}

/// Thread-safe adapter bridging [`TranslationCache`] into [`rstrans_engine::TranslationEngine`].
#[derive(Debug, Clone)]
pub struct CacheStoreAdapter {
    cache: TranslationCache,
}

impl CacheStoreAdapter {
    /// Wrap a [`TranslationCache`] for engine consumption.
    pub const fn new(cache: TranslationCache) -> Self {
        Self { cache }
    }
}

impl TranslationStore for CacheStoreAdapter {
    fn get_batch<'a>(
        &'a self,
        keys: &'a [StoreKey],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
        Box::pin(async move {
            let cache_keys: Vec<CacheKey> = keys.iter().map(to_cache_key).collect();
            self.cache
                .get_batch(&cache_keys)
                .await
                .map_err(|err| EngineError::Store(err.to_string()))
        })
    }

    fn put_batch<'a>(
        &'a self,
        entries: &'a [StoreEntry],
    ) -> BoxFuture<'a, Result<(), EngineError>> {
        Box::pin(async move {
            let pairs: Vec<(CacheKey, String)> = entries
                .iter()
                .map(|entry| (to_cache_key(&entry.key), entry.translation.clone()))
                .collect();
            self.cache
                .put_batch_owned(pairs)
                .await
                .map_err(|err| EngineError::Store(err.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstrans_cache::CacheBackend;
    use rstrans_engine::providers::TranslateMode;
    use rstrans_protocol::config::CacheConfig;

    #[tokio::test]
    async fn put_and_get_batch_round_trips_entries() {
        let cache =
            TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).expect("cache");
        let store = CacheStoreAdapter::new(cache);

        let key = StoreKey {
            provider_id: "google".to_owned(),
            provider_fingerprint: "fp1".to_owned(),
            source_lang: "auto".to_owned(),
            target_lang: "zh-CN".to_owned(),
            mode: TranslateMode::Standard,
            glossary_hash: String::new(),
            text: "Hello world".to_owned(),
        };

        let miss = store
            .get_batch(std::slice::from_ref(&key))
            .await
            .expect("get");
        assert_eq!(miss, vec![None]);

        store
            .put_batch(&[StoreEntry {
                key: key.clone(),
                provider_id: "google".to_owned(),
                translation: "你好世界".to_owned(),
            }])
            .await
            .expect("put");

        let hit = store.get_batch(&[key]).await.expect("get after put");
        assert_eq!(hit, vec![Some("你好世界".to_owned())]);
    }

    #[test]
    fn clear_disk_cache_files_removes_db_and_wal_sidecars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("cache.sqlite3");
        let wal = dir.path().join("cache.sqlite3-wal");
        let shm = dir.path().join("cache.sqlite3-shm");
        std::fs::write(&db, b"db").expect("write db");
        std::fs::write(&wal, b"wal").expect("write wal");
        std::fs::write(&shm, b"shm").expect("write shm");

        assert_eq!(clear_disk_cache_files(&db).expect("clear"), 3);
        assert!(!db.exists() && !wal.exists() && !shm.exists());
        // Second call is idempotent when files do not exist.
        assert_eq!(clear_disk_cache_files(&db).expect("clear empty"), 0);
    }
}
