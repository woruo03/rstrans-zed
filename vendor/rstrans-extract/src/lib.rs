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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_lower_stack_trims_lowercases_and_enforces_32_byte_limit() {
        let mut buf = [0_u8; 32];
        assert_eq!(
            ascii_lower_stack("  TypeScriptReact \t\n", &mut buf),
            Some("typescriptreact"),
            "trims surrounding whitespace and lowercases ASCII"
        );
        assert_eq!(
            ascii_lower_stack("", &mut buf),
            Some(""),
            "empty input succeeds"
        );
        assert_eq!(
            ascii_lower_stack("   \t\r\n  ", &mut buf),
            Some(""),
            "whitespace-only input trims to empty"
        );

        let exact_32 = "A".repeat(32);
        let expected_32 = "a".repeat(32);
        assert_eq!(
            ascii_lower_stack(&exact_32, &mut buf),
            Some(expected_32.as_str()),
            "exact 32-byte input fits stack buffer"
        );

        let padded_32 = format!("  {exact_32}  ");
        assert_eq!(
            ascii_lower_stack(&padded_32, &mut buf),
            Some(expected_32.as_str()),
            "surrounding whitespace does not count against 32-byte limit"
        );

        let over_32 = "A".repeat(33);
        assert_eq!(
            ascii_lower_stack(&over_32, &mut buf),
            None,
            "33-byte input exceeds stack buffer"
        );

        assert_eq!(
            ascii_lower_stack("Café-LANG", &mut buf),
            Some("café-lang"),
            "non-ASCII UTF-8 bytes remain valid while ASCII is lowercased"
        );
    }
}
