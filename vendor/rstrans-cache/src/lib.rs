//! Multi-tier translation cache backed by LRU memory and SQLite.

mod cache;
mod error;
mod key;
mod worker;

pub use cache::{CachePutOwned, TranslationCache};
pub use error::CacheError;
#[cfg(test)]
use key::CacheKey;
pub use key::{CacheHash, CacheKeyRef};
pub use worker::CacheBackend;

const fn assert_send_sync<T: Send + Sync>() {}

const _: () = {
    assert_send_sync::<TranslationCache>();
    assert_send_sync::<CacheError>();
    assert_send_sync::<CacheHash>();
    #[cfg(test)]
    assert_send_sync::<CacheKey>();
    assert_send_sync::<CacheKeyRef<'_>>();
    assert_send_sync::<CachePutOwned>();
    assert_send_sync::<CacheBackend>();
};
