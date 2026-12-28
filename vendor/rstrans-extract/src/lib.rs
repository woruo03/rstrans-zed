//! Tree-sitter extraction of comments and string literals.

mod doc_store;
mod error;
mod filter;
mod lexer_fallback;
mod line_index;
mod merge;
mod ts_parser;

pub use doc_store::{DocStore, DocumentSnapshot, SyncOutcome};
pub use error::ExtractError;
pub use filter::is_meaningful_content;
pub use line_index::LineIndex;
pub use merge::{
    CommentBlock, CommentLineMeta, CommentLineRole, MergeLineComments, StringSpan,
    split_lines_all_eols,
};

pub(crate) fn ascii_lower_stack<'a>(input: &str, buf: &'a mut [u8; 32]) -> Option<&'a str> {
    let trimmed = input.trim();
    if trimmed.len() > buf.len() {
        return None;
    }
    for (dst, src) in buf.iter_mut().zip(trimmed.bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..trimmed.len()]).ok()
}

// Compile-time guarantee that DocStore and DocumentSnapshot can be shared across threads.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DocStore>();
    assert_send_sync::<DocumentSnapshot>();
};
