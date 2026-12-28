//! Multi-tier translation cache backed by LRU memory and SQLite.

mod cache;
mod error;
mod key;
mod worker;

pub use blake3::Hash as CacheHash;
pub use cache::{CacheBackend, CachePutOwned, TranslationCache};
pub use error::CacheError;
#[cfg(test)]
pub(crate) use key::CacheKey;
pub use key::CacheKeyRef;
pub use rstrans_protocol::config::CacheConfig;
pub use rstrans_protocol::types::CacheStatsResponse;

const fn assert_send_sync<T: Send + Sync>() {}

const _: () = {
    assert_send_sync::<TranslationCache>();
    assert_send_sync::<CacheError>();
    #[cfg(test)]
    assert_send_sync::<CacheKey>();
    assert_send_sync::<CacheKeyRef<'_>>();
    assert_send_sync::<CachePutOwned>();
    assert_send_sync::<CacheBackend>();
};
