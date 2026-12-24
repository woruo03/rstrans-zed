//! Tree-sitter extraction of comments and string literals.

pub mod doc_store;
pub mod error;
pub mod filter;
pub mod lexer_fallback;
pub mod line_index;
pub mod merge;
pub mod ts_parser;

pub use doc_store::{DocStore, DocumentSnapshot, SyncOutcome};
pub use error::ExtractError;
pub use filter::{is_meaningful_content, strip_string_quotes, strip_string_quotes_for_language};
pub use lexer_fallback::extract_with_fallback;
pub use line_index::LineIndex;
pub use merge::{
    CommentBlock, CommentKind, CommentLineMeta, CommentLineRole, MergeLineComments, RawComment,
    StringSpan, block_comment_delimiters, line_comment_prefix, merge_comments,
    merge_comments_with_options,
};
pub use ts_parser::{ExtractedSpans, TsLanguage, extract_with_tree_sitter};

// Compile-time guarantee that DocStore and DocumentSnapshot can be shared across threads.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DocStore>();
    assert_send_sync::<DocumentSnapshot>();
};
