//! Adapter implementing `rstrans_engine::TranslationStore` on top of `rstrans_cache::TranslationCache`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rstrans_cache::{CacheBackend, CacheKeyRef, CachePutOwned, TranslationCache};
use rstrans_engine::error::EngineError;
use rstrans_engine::store::{BoxFuture, StoreEntry, StoreKeyRef, TranslationStore};
use rstrans_protocol::config::CacheConfig;

fn as_cache_key_ref<'a>(key: &'a StoreKeyRef<'a>) -> CacheKeyRef<'a> {
    CacheKeyRef::new(
        key.provider_id,
        key.source_lang,
        key.target_lang,
        key.mode.as_str(),
        key.text,
    )
    .with_provider_fingerprint(key.provider_fingerprint)
    .with_glossary_hash(key.glossary_hash)
}

/// Result of [`open_shared_cache`], preserving whether persistent SQLite opened successfully.
#[derive(Debug)]
pub(crate) struct OpenedCache {
    pub(crate) cache: TranslationCache,
    /// `Some(path)` when persistent SQLite opened (or recovered); `None` on in-memory fallback.
    pub(crate) db_path: Option<PathBuf>,
}

/// Open the shared persistent SQLite translation cache with automatic recovery.
///
/// If the on-disk database appears corrupt (`SQLITE_CORRUPT` / `SQLITE_NOTADB`), the cache and
/// its sidecar files are removed and creation is retried once. If opening still fails (or fails
/// for another reason such as permissions), falls back to an in-memory cache so neither
/// `rstrans-lsp` nor `rstrans-lsp proxy` prevents Zed from starting.
///
/// # Panics
/// Panics only if opening the in-memory SQLite fallback cache fails.
pub(crate) fn open_shared_cache(db_path: &Path, cfg: CacheConfig) -> OpenedCache {
    match TranslationCache::open(CacheBackend::Persistent(db_path.to_path_buf()), cfg.clone()) {
        Ok(cache) => OpenedCache {
            cache,
            db_path: Some(db_path.to_path_buf()),
        },
        Err(err) => {
            if err.is_corrupt_database() {
                tracing::warn!(
                    path = %db_path.display(),
                    error = %err,
                    "corrupt translation cache detected; clearing disk cache and retrying"
                );
                if let Err(clear_err) = clear_disk_cache_files(db_path) {
                    tracing::warn!(
                        path = %db_path.display(),
                        error = %clear_err,
                        "failed to remove corrupt cache files before retry"
                    );
                }
                match TranslationCache::open(
                    CacheBackend::Persistent(db_path.to_path_buf()),
                    cfg.clone(),
                ) {
                    Ok(cache) => {
                        return OpenedCache {
                            cache,
                            db_path: Some(db_path.to_path_buf()),
                        };
                    }
                    Err(retry_err) => {
                        tracing::warn!(
                            path = %db_path.display(),
                            error = %retry_err,
                            "retrying persistent cache failed; falling back to in-memory cache"
                        );
                    }
                }
            } else {
                tracing::warn!(
                    path = %db_path.display(),
                    error = %err,
                    "failed to open persistent translation cache; falling back to in-memory cache"
                );
            }
            let cache = TranslationCache::open(CacheBackend::InMemory, cfg)
                .expect("in-memory SQLite translation cache must open");
            OpenedCache {
                cache,
                db_path: None,
            }
        }
    }
}

/// Remove the SQLite cache database and its sidecar files (`""`, `"-wal"`, `"-shm"`, `"-journal"`).
///
/// Returns the number of files actually removed. Missing files are ignored. If `db_path` has no
/// file name component (e.g. `""`, `"/"`, or `".."`) or ends with a directory suffix (`"/"`,
/// `"/."`, or `"."`), returns `Ok(0)` without touching the filesystem.
///
/// # Errors
/// Returns the first non-`NotFound` I/O error encountered after attempting all four files.
pub fn clear_disk_cache_files(db_path: &Path) -> std::io::Result<usize> {
    let bytes = db_path.as_os_str().as_encoded_bytes();
    if bytes.ends_with(b"/") || bytes.ends_with(b"/.") || bytes == b"." {
        return Ok(0);
    }
    let Some(file_name) = db_path.file_name() else {
        return Ok(0);
    };

    let mut removed = 0_usize;
    let mut first_err: Option<std::io::Error> = None;

    let mut remove_candidate = |candidate: &Path| match std::fs::remove_file(candidate) {
        Ok(()) => removed += 1,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    };

    remove_candidate(db_path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = file_name.to_os_string();
        sidecar.push(suffix);
        let candidate = db_path.with_file_name(sidecar);
        remove_candidate(&candidate);
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(removed),
    }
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
        keys: &'a [StoreKeyRef<'a>],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
        Box::pin(async move {
            let key_refs: Vec<CacheKeyRef<'_>> = keys.iter().map(as_cache_key_ref).collect();
            self.cache
                .get_batch_refs(&key_refs)
                .await
                .map_err(|err| EngineError::Store(err.to_string()))
        })
    }

    fn put_batch(&self, entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async move {
            let prehashed: Vec<CachePutOwned> = entries
                .into_iter()
                .map(|entry| {
                    let key_hash = as_cache_key_ref(&entry.key.as_ref()).digest_hash();
                    let mode = entry.key.mode.as_str().to_owned();
                    CachePutOwned {
                        key_hash,
                        provider_id: entry.key.provider_id,
                        provider_fingerprint: entry.key.provider_fingerprint,
                        source_lang: entry.key.source_lang,
                        target_lang: entry.key.target_lang,
                        mode,
                        glossary_hash: entry.key.glossary_hash,
                        translated: entry.translation,
                    }
                })
                .collect();
            self.cache
                .put_batch_prehashed(prehashed)
                .await
                .map_err(|err| EngineError::Store(err.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstrans_engine::providers::TranslateMode;
    use rstrans_engine::store::StoreKey;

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
        let key_ref = key.as_ref();

        let miss = store
            .get_batch(std::slice::from_ref(&key_ref))
            .await
            .expect("get");
        assert_eq!(miss, vec![None], "cache should miss before put");

        store
            .put_batch(vec![StoreEntry {
                key: key.clone(),
                translation: "你好世界".to_owned(),
            }])
            .await
            .expect("put");

        let hit = store.get_batch(&[key_ref]).await.expect("get after put");
        assert_eq!(
            hit,
            vec![Some("你好世界".to_owned())],
            "cache should return stored translation"
        );
    }

    #[test]
    fn clear_disk_cache_files_removes_db_and_all_sidecars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("cache.sqlite3");
        let wal = dir.path().join("cache.sqlite3-wal");
        let shm = dir.path().join("cache.sqlite3-shm");
        let journal = dir.path().join("cache.sqlite3-journal");
        std::fs::write(&db, b"db").expect("write db");
        std::fs::write(&wal, b"wal").expect("write wal");
        std::fs::write(&shm, b"shm").expect("write shm");
        std::fs::write(&journal, b"journal").expect("write journal");

        assert_eq!(
            clear_disk_cache_files(&db).expect("clear"),
            4,
            "must remove db, -wal, -shm, and -journal"
        );
        assert!(
            !db.exists() && !wal.exists() && !shm.exists() && !journal.exists(),
            "all cache files should be deleted"
        );
        assert_eq!(
            clear_disk_cache_files(&db).expect("clear empty"),
            0,
            "second call must be idempotent"
        );
    }

    #[test]
    fn clear_disk_cache_files_ignores_paths_without_filename() {
        assert_eq!(
            clear_disk_cache_files(Path::new("")).expect("empty path"),
            0,
            "empty path must return 0"
        );
        assert_eq!(
            clear_disk_cache_files(Path::new("/")).expect("root path"),
            0,
            "root path without filename must return 0"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_str = format!("{}/", dir.path().display());
        let sidecar = dir.path().parent().expect("parent").join(format!(
            "{}-wal",
            dir.path().file_name().expect("dir name").to_string_lossy()
        ));
        std::fs::write(&sidecar, b"keep").expect("write sibling sidecar");
        assert_eq!(
            clear_disk_cache_files(Path::new(&dir_str)).expect("trailing slash path"),
            0,
            "path ending with trailing slash must return 0 without touching sibling sidecars"
        );
        assert!(sidecar.exists(), "sibling -wal file must not be removed");
        let _ = std::fs::remove_file(sidecar);
    }

    #[test]
    fn clear_disk_cache_files_ignores_curdir_directory_paths() {
        assert_eq!(
            clear_disk_cache_files(Path::new(".")).expect("curdir path"),
            0,
            "bare '.' directory path must return 0"
        );
        assert_eq!(
            clear_disk_cache_files(Path::new("/.")).expect("root curdir path"),
            0,
            "'/.' directory path must return 0"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let parent = dir.path().parent().expect("parent");
        let dir_name = dir.path().file_name().expect("dir name").to_string_lossy();
        let sidecars = ["-wal", "-shm", "-journal"].map(|suffix| {
            let path = parent.join(format!("{dir_name}{suffix}"));
            std::fs::write(&path, b"keep").expect("write sibling sidecar");
            path
        });

        let dot_path = format!("{}/.", dir.path().display());
        assert_eq!(
            clear_disk_cache_files(Path::new(&dot_path)).expect("trailing /. path"),
            0,
            "path ending with '/.' must return 0 without touching sibling sidecars"
        );
        let nested_dot_path = format!("{}/./.", dir.path().display());
        assert_eq!(
            clear_disk_cache_files(Path::new(&nested_dot_path)).expect("trailing /./. path"),
            0,
            "path ending with '/./.' must return 0 without touching sibling sidecars"
        );
        for sidecar in sidecars {
            assert!(
                sidecar.exists(),
                "sibling sidecar {} must not be removed",
                sidecar.display()
            );
            let _ = std::fs::remove_file(sidecar);
        }
    }

    #[tokio::test]
    async fn open_shared_cache_recovers_from_corrupt_sqlite_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("cache.sqlite3");
        let journal = dir.path().join("cache.sqlite3-journal");
        std::fs::write(&db, b"definitely not a valid sqlite database header!!!").expect("corrupt");
        std::fs::write(&journal, b"stale journal").expect("journal");

        let opened = open_shared_cache(&db, CacheConfig::default());
        assert_eq!(
            opened.db_path.as_deref(),
            Some(db.as_path()),
            "recovered persistent cache must report db path"
        );
        let key_ref = CacheKeyRef::new("g", "auto", "zh-CN", "standard", "hello");
        opened
            .cache
            .put_batch_prehashed(vec![CachePutOwned {
                key_hash: key_ref.digest_hash(),
                provider_id: "g".to_owned(),
                provider_fingerprint: String::new(),
                source_lang: "auto".to_owned(),
                target_lang: "zh-CN".to_owned(),
                mode: "standard".to_owned(),
                glossary_hash: String::new(),
                translated: "你好".to_owned(),
            }])
            .await
            .expect("put after recovery");
        assert_eq!(
            opened
                .cache
                .get_batch_refs(&[key_ref])
                .await
                .expect("get after recovery"),
            vec![Some("你好".to_owned())],
            "recovered cache must round-trip entries"
        );
        assert!(
            !journal.exists(),
            "stale journal should have been cleared during recovery"
        );
        opened.cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn open_shared_cache_falls_back_to_in_memory_when_db_path_is_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let opened = open_shared_cache(dir.path(), CacheConfig::default());
        assert!(
            opened.db_path.is_none(),
            "in-memory fallback must report db_path as None"
        );
        let key_ref = CacheKeyRef::new("g", "auto", "zh-CN", "standard", "fallback");
        opened
            .cache
            .put_batch_prehashed(vec![CachePutOwned {
                key_hash: key_ref.digest_hash(),
                provider_id: "g".to_owned(),
                provider_fingerprint: String::new(),
                source_lang: "auto".to_owned(),
                target_lang: "zh-CN".to_owned(),
                mode: "standard".to_owned(),
                glossary_hash: String::new(),
                translated: "回退".to_owned(),
            }])
            .await
            .expect("put in-memory");
        assert_eq!(
            opened
                .cache
                .get_batch_refs(&[key_ref])
                .await
                .expect("get in-memory"),
            vec![Some("回退".to_owned())],
            "in-memory fallback cache must remain usable"
        );
        opened.cache.shutdown().await.expect("shutdown");
    }

    fn make_store_key(
        provider_id: &str,
        provider_fingerprint: &str,
        source_lang: &str,
        target_lang: &str,
        glossary_hash: &str,
        text: &str,
    ) -> StoreKey {
        StoreKey {
            provider_id: provider_id.to_owned(),
            provider_fingerprint: provider_fingerprint.to_owned(),
            source_lang: source_lang.to_owned(),
            target_lang: target_lang.to_owned(),
            mode: TranslateMode::Standard,
            glossary_hash: glossary_hash.to_owned(),
            text: text.to_owned(),
        }
    }

    #[tokio::test]
    async fn get_and_put_batch_handle_empty_partial_hits_overwrite_and_key_isolation() {
        let cache =
            TranslationCache::open(CacheBackend::InMemory, CacheConfig::default()).expect("cache");
        let store = CacheStoreAdapter::new(cache.clone());

        assert_eq!(
            store.get_batch(&[]).await.expect("empty get"),
            Vec::<Option<String>>::new()
        );
        store.put_batch(Vec::new()).await.expect("empty put");

        let k_a = make_store_key("google", "fp1", "auto", "zh-CN", "", "alpha");
        let k_b = make_store_key("google", "fp1", "auto", "zh-CN", "", "beta");
        let k_c = make_store_key("google", "fp1", "auto", "zh-CN", "", "gamma");

        store
            .put_batch(vec![
                StoreEntry {
                    key: k_a.clone(),
                    translation: "甲".to_owned(),
                },
                StoreEntry {
                    key: k_c.clone(),
                    translation: "丙".to_owned(),
                },
            ])
            .await
            .expect("put A and C");

        let partial = store
            .get_batch(&[k_a.as_ref(), k_b.as_ref(), k_c.as_ref()])
            .await
            .expect("partial get");
        assert_eq!(
            partial,
            vec![Some("甲".to_owned()), None, Some("丙".to_owned())],
            "partial batch lookup must preserve slot order"
        );

        // Overwriting existing key updates stored translation.
        store
            .put_batch(vec![StoreEntry {
                key: k_a.clone(),
                translation: "甲-新".to_owned(),
            }])
            .await
            .expect("overwrite A");
        assert_eq!(
            store.get_batch(&[k_a.as_ref()]).await.expect("get A"),
            vec![Some("甲-新".to_owned())]
        );

        // Changing any key field isolates cache entries.
        let variants = [
            make_store_key("bing", "fp1", "auto", "zh-CN", "", "alpha"),
            make_store_key("google", "fp2", "auto", "zh-CN", "", "alpha"),
            make_store_key("google", "fp1", "en", "zh-CN", "", "alpha"),
            make_store_key("google", "fp1", "auto", "ja", "", "alpha"),
            make_store_key("google", "fp1", "auto", "zh-CN", "gh1", "alpha"),
        ];
        let refs: Vec<StoreKeyRef<'_>> = variants.iter().map(StoreKey::as_ref).collect();
        assert_eq!(
            store.get_batch(&refs).await.expect("isolated misses"),
            vec![None; variants.len()],
            "differing provider, fingerprint, langs, or glossary_hash must miss"
        );

        cache.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn cache_store_adapter_persists_across_reopen_and_respects_disabled_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("persist.sqlite3");
        let key = make_store_key("google", "fp1", "auto", "zh-CN", "", "persist me");

        {
            let opened = open_shared_cache(&db_path, CacheConfig::default());
            assert_eq!(opened.db_path.as_deref(), Some(db_path.as_path()));
            let store = CacheStoreAdapter::new(opened.cache.clone());
            store
                .put_batch(vec![StoreEntry {
                    key: key.clone(),
                    translation: "持久化".to_owned(),
                }])
                .await
                .expect("put persistent");
            opened.cache.shutdown().await.expect("shutdown writer");
        }

        let reopened = open_shared_cache(&db_path, CacheConfig::default());
        let store2 = CacheStoreAdapter::new(reopened.cache.clone());
        assert_eq!(
            store2.get_batch(&[key.as_ref()]).await.expect("get"),
            vec![Some("持久化".to_owned())],
            "persisted entry must survive reopen"
        );
        reopened.cache.shutdown().await.expect("shutdown reader");

        // Disabled cache skips both reads and writes.
        let disabled_cfg = CacheConfig {
            enabled: false,
            ..CacheConfig::default()
        };
        let disabled_cache =
            TranslationCache::open(CacheBackend::InMemory, disabled_cfg).expect("disabled cache");
        let disabled_store = CacheStoreAdapter::new(disabled_cache.clone());
        disabled_store
            .put_batch(vec![StoreEntry {
                key: key.clone(),
                translation: "不会命中".to_owned(),
            }])
            .await
            .expect("put disabled");
        assert_eq!(
            disabled_store
                .get_batch(&[key.as_ref()])
                .await
                .expect("get disabled"),
            vec![None],
            "disabled cache must return None"
        );
        disabled_cache.shutdown().await.expect("shutdown disabled");
    }

    #[test]
    fn clear_disk_cache_files_preserves_siblings_and_handles_parent_and_nested_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("cache.sqlite3");
        let wal = dir.path().join("cache.sqlite3-wal");
        let keep_bak = dir.path().join("cache.sqlite3.bak");
        let keep_other = dir.path().join("other.sqlite3");
        let keep_note = dir.path().join("notes.txt");

        std::fs::write(&db, b"db").expect("write db");
        std::fs::write(&wal, b"wal").expect("write wal");
        std::fs::write(&keep_bak, b"bak").expect("write bak");
        std::fs::write(&keep_other, b"other").expect("write other");
        std::fs::write(&keep_note, b"note").expect("write note");

        assert_eq!(
            clear_disk_cache_files(&db).expect("clear partial sidecars"),
            2,
            "must remove only existing db and -wal"
        );
        assert!(!db.exists() && !wal.exists());
        assert!(keep_bak.exists(), ".bak sibling must remain");
        assert!(keep_other.exists(), "other.sqlite3 must remain");
        assert!(keep_note.exists(), "notes.txt must remain");

        // Parent-dir paths have no file_name and must return Ok(0).
        for safe_path in [Path::new(".."), Path::new("/tmp/.."), Path::new("a/b/..")] {
            assert_eq!(
                clear_disk_cache_files(safe_path).expect("parent dir safe"),
                0,
                "path {} must return 0",
                safe_path.display()
            );
        }

        // Missing nested directory returns Ok(0).
        let missing = dir.path().join("no_such_dir").join("sub").join("cache.db");
        assert_eq!(clear_disk_cache_files(&missing).expect("missing nested"), 0);

        // Directory without trailing slash returns an error while still clearing sibling sidecar.
        let sub_dir = dir.path().join("dir_as_db");
        std::fs::create_dir(&sub_dir).expect("mkdir sub_dir");
        let sub_wal = dir.path().join("dir_as_db-wal");
        std::fs::write(&sub_wal, b"wal").expect("write sub_wal");
        assert!(
            clear_disk_cache_files(&sub_dir).is_err(),
            "removing a directory via remove_file must report an IO error"
        );
        assert!(
            !sub_wal.exists(),
            "sidecar removal should still run even if main path errored"
        );
    }

    #[tokio::test]
    async fn open_shared_cache_falls_back_when_parent_is_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_blocker = dir.path().join("not_a_dir");
        std::fs::write(&file_blocker, b"blocking file").expect("write blocker");
        let blocked_db = file_blocker.join("cache.sqlite3");

        let opened = open_shared_cache(&blocked_db, CacheConfig::default());
        assert!(
            opened.db_path.is_none(),
            "uncreatable parent directory must trigger in-memory fallback"
        );
        opened.cache.shutdown().await.expect("shutdown");
    }

    #[test]
    fn clear_disk_cache_files_handles_unicode_filename_and_sidecars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("缓存.sqlite3");
        let wal = dir.path().join("缓存.sqlite3-wal");
        let shm = dir.path().join("缓存.sqlite3-shm");
        let journal = dir.path().join("缓存.sqlite3-journal");
        for path in [&db, &wal, &shm, &journal] {
            std::fs::write(path, b"bytes").expect("write unicode cache file");
        }
        assert_eq!(
            clear_disk_cache_files(&db).expect("clear unicode files"),
            4,
            "all four unicode-named cache files must be removed"
        );
        assert!(!db.exists() && !wal.exists() && !shm.exists() && !journal.exists());
    }
}
