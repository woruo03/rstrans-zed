//! Tree-sitter extraction of comments, string literals, and layout wrapping.

pub mod doc_store;
pub mod error;
pub mod filter;
pub mod lexer_fallback;
pub mod line_index;
pub mod lsp_clean;
pub mod merge;
pub mod reflow;
pub mod ts_parser;

pub use doc_store::{DocStore, DocumentSnapshot, SyncOutcome};
pub use error::ExtractError;
pub use filter::{
    format_string_replacement_for_language, is_meaningful_content, is_meaningful_string,
    strip_string_quotes,
};
pub use lexer_fallback::extract_with_fallback;
pub use line_index::LineIndex;
pub use lsp_clean::{clean_lsp_markdown, extract_lsp_prose_segments};
pub use merge::{
    CommentBlock, CommentKind, CommentLineMeta, CommentLineRole, LineEnding, MergeLineComments,
    RawComment, StringSpan, block_comment_delimiters, format_comment_replacement,
    line_comment_prefix, merge_comments, merge_comments_with_options,
};
pub use reflow::{reflow_translation, reflow_translation_for_viewport};
pub use ts_parser::{ExtractedSpans, TsLanguage, extract_with_tree_sitter};

// Compile-time guarantee that DocStore and DocumentSnapshot can be shared across threads.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DocStore>();
    assert_send_sync::<DocumentSnapshot>();
};
