//! Multi-tier translation and history cache backed by LRU memory and SQLite.

mod cache;
mod error;
mod key;
mod worker;

pub use cache::{CacheBackend, CachePutOwned, HistoryRecord, TranslationCache};
pub use error::CacheError;
pub use key::{CacheKey, CacheKeyRef};
pub use rstrans_protocol::config::CacheConfig;
pub use rstrans_protocol::types::{CacheStatsResponse, HistoryEntry};

const fn assert_send_sync<T: Send + Sync>() {}

const _: () = {
    assert_send_sync::<TranslationCache>();
    assert_send_sync::<CacheError>();
    assert_send_sync::<CacheKey>();
    assert_send_sync::<CacheKeyRef<'_>>();
    assert_send_sync::<CachePutOwned>();
    assert_send_sync::<CacheBackend>();
    assert_send_sync::<HistoryRecord>();
};
