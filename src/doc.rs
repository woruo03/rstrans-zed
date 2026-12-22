//! Incremental UTF-16 document buffer backed by `ropey` and synchronized into `rstrans-extract`.

use dashmap::DashMap;
use lsp_types::{Position as LspPosition, Range as LspRange, TextDocumentContentChangeEvent};
use ropey::Rope;
use rstrans_extract::{DocStore, DocumentSnapshot, MergeLineComments};
use rstrans_protocol::types::{DocSyncParams, Position, Range};

#[derive(Debug, Clone)]
struct OpenDoc {
    version: i32,
    language_id: String,
    rope: Rope,
}

/// Thread-safe incremental document manager paired with [`DocStore`].
#[derive(Debug, Default)]
pub struct DocumentManager {
    buffers: DashMap<String, OpenDoc>,
    store: DocStore,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DocumentManager>();
};

impl DocumentManager {
    /// Create a new empty document manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a document and synchronize it into [`DocStore`].
    pub fn open(
        &self,
        uri: String,
        version: i32,
        language_id: String,
        text: String,
        max_file_size_bytes: usize,
        merge_line_comments: MergeLineComments,
    ) {
        let rope = Rope::from_str(&text);
        self.buffers.insert(
            uri.clone(),
            OpenDoc {
                version,
                language_id: language_id.clone(),
                rope,
            },
        );
        self.store.sync_with_options(
            DocSyncParams {
                uri,
                version,
                language_id,
                text,
            },
            max_file_size_bytes,
            merge_line_comments,
        );
    }

    /// Apply LSP full or incremental edits and re-synchronize into [`DocStore`].
    pub fn apply_changes(
        &self,
        uri: &str,
        version: i32,
        changes: &[TextDocumentContentChangeEvent],
        max_file_size_bytes: usize,
        merge_line_comments: MergeLineComments,
    ) {
        if changes.is_empty() {
            return;
        }
        let Some(mut entry) = self.buffers.get_mut(uri) else {
            return;
        };
        if version < entry.version {
            return;
        }
        for change in changes {
            match change.range {
                None => {
                    entry.rope = Rope::from_str(&change.text);
                }
                Some(range) => {
                    apply_incremental_edit(&mut entry.rope, range, &change.text);
                }
            }
        }
        entry.version = version;
        let language_id = entry.language_id.clone();
        let text = entry.rope.to_string();
        drop(entry);

        self.store.sync_with_options(
            DocSyncParams {
                uri: uri.to_owned(),
                version,
                language_id,
                text,
            },
            max_file_size_bytes,
            merge_line_comments,
        );
    }

    /// Evict a closed document from memory.
    pub fn close(&self, uri: &str) {
        self.buffers.remove(uri);
        self.store.close(uri);
    }

    /// Retrieve the latest extracted [`DocumentSnapshot`] for `uri`.
    pub fn snapshot(&self, uri: &str) -> Option<DocumentSnapshot> {
        self.store.get_snapshot(uri).ok()
    }

    /// Return `true` if `line` has any non-whitespace code before `start_utf16` without allocating.
    pub fn has_code_before(&self, uri: &str, line: u32, start_utf16: u32) -> bool {
        let Some(entry) = self.buffers.get(uri) else {
            return false;
        };
        let Ok(idx) = usize::try_from(line) else {
            return false;
        };
        if idx >= entry.rope.len_lines() {
            return false;
        }
        let mut utf16 = 0_u32;
        for ch in entry.rope.line(idx).chars() {
            if utf16 >= start_utf16 || ch == '\n' || ch == '\r' {
                break;
            }
            if !ch.is_whitespace() {
                return true;
            }
            utf16 = utf16.saturating_add(u32::try_from(ch.len_utf16()).unwrap_or(1));
        }
        false
    }

    /// Return the total number of lines in the open document (`0` if not open).
    pub fn line_count(&self, uri: &str) -> u32 {
        self.buffers.get(uri).map_or(0, |entry| {
            u32::try_from(entry.rope.len_lines()).unwrap_or(u32::MAX)
        })
    }

    /// Re-extract all open documents when `merge_adjacent_line_comments` changes on config reload.
    pub fn reextract_all(&self, merge_line_comments: MergeLineComments) {
        self.store.reextract_all(merge_line_comments);
    }

    /// Return the current text of a single 0-based line (without trailing newline).
    #[cfg(test)]
    pub fn line_text(&self, uri: &str, line: u32) -> Option<String> {
        let entry = self.buffers.get(uri)?;
        let idx = usize::try_from(line).ok()?;
        if idx >= entry.rope.len_lines() {
            return None;
        }
        let mut s = entry.rope.line(idx).to_string();
        drop(entry);
        while s.ends_with(['\r', '\n']) {
            s.pop();
        }
        Some(s)
    }
}

/// Convert an `lsp_types::Position` into `rstrans_protocol::types::Position`.
pub const fn to_rstrans_pos(pos: LspPosition) -> Position {
    Position {
        line: pos.line,
        character: pos.character,
    }
}

/// Convert an `lsp_types::Range` into `rstrans_protocol::types::Range`.
pub const fn to_rstrans_range(range: LspRange) -> Range {
    Range {
        start: to_rstrans_pos(range.start),
        end: to_rstrans_pos(range.end),
    }
}

/// Convert `rstrans_protocol::types::Range` into `lsp_types::Range`.
pub const fn to_lsp_range(range: Range) -> LspRange {
    LspRange {
        start: LspPosition {
            line: range.start.line,
            character: range.start.character,
        },
        end: LspPosition {
            line: range.end.line,
            character: range.end.character,
        },
    }
}

fn apply_incremental_edit(rope: &mut Rope, range: LspRange, replacement: &str) {
    let start_char = lsp_pos_to_char_idx(rope, range.start);
    let end_char = lsp_pos_to_char_idx(rope, range.end).max(start_char);
    if start_char <= end_char && end_char <= rope.len_chars() {
        rope.remove(start_char..end_char);
        rope.insert(start_char, replacement);
    }
}

fn lsp_pos_to_char_idx(rope: &Rope, pos: LspPosition) -> usize {
    let total_lines = rope.len_lines();
    let line_idx = usize::try_from(pos.line).unwrap_or(total_lines);
    if line_idx >= total_lines {
        return rope.len_chars();
    }
    let line_start_char = rope.line_to_char(line_idx);
    let line_slice = rope.line(line_idx);
    // Per LSP spec, character offsets past end-of-line clamp to the line content length
    // (before any trailing `\r\n` or `\n`), so single-line edits never eat the newline.
    let mut content_chars = line_slice.len_chars();
    if content_chars > 0 && line_slice.char(content_chars - 1) == '\n' {
        content_chars -= 1;
        if content_chars > 0 && line_slice.char(content_chars - 1) == '\r' {
            content_chars -= 1;
        }
    }
    let content_slice = line_slice.slice(..content_chars);
    let target_utf16 = usize::try_from(pos.character).unwrap_or(usize::MAX);
    let clamped_utf16 = target_utf16.min(content_slice.len_utf16_cu());
    line_start_char + content_slice.utf16_cu_to_char(clamped_utf16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_utf16_edits_update_extracted_comments() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/demo.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// Hello world\nfn main() {}\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );

        let snap1 = mgr.snapshot(&uri).expect("snapshot v1");
        assert_eq!(snap1.comments().len(), 1);
        assert_eq!(snap1.comments()[0].clean_text, "Hello world");

        // Replace "world" with "Zed 🚀"
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange {
                    start: LspPosition::new(0, 9),
                    end: LspPosition::new(0, 14),
                }),
                range_length: None,
                text: "Zed 🚀".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );

        let snap2 = mgr.snapshot(&uri).expect("snapshot v2");
        assert_eq!(snap2.comments()[0].clean_text, "Hello Zed 🚀");
    }

    #[test]
    fn ignores_stale_version_and_supports_full_replace_and_close() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/v.rs".to_owned();
        mgr.open(
            uri.clone(),
            5,
            "rust".to_owned(),
            "// Current comment\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );

        // Stale version 4 must be ignored.
        mgr.apply_changes(
            &uri,
            4,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "// Stale comment\n".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("snap").comments()[0].clean_text,
            "Current comment"
        );

        // Full-document replacement at version 6 succeeds.
        mgr.apply_changes(
            &uri,
            6,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "    // Indented\nlet x = 1; // Inline\n".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert!(!mgr.has_code_before(&uri, 0, 4));
        assert!(mgr.has_code_before(&uri, 1, 11));
        assert_eq!(
            mgr.line_text(&uri, 1).as_deref(),
            Some("let x = 1; // Inline")
        );
        assert_eq!(mgr.line_text(&uri, 99), None);

        mgr.close(&uri);
        assert!(mgr.snapshot(&uri).is_none());
    }

    #[test]
    fn utf16_surrogate_pair_offset_edits_text_after_emoji_accurately() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/emoji.rs".to_owned();
        // "// 🚀 old" -> '/' (0), '/' (1), ' ' (2), '🚀' (3..5 in UTF-16), ' ' (5), "old" (6..9)
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// 🚀 old\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange {
                    start: LspPosition::new(0, 6),
                    end: LspPosition::new(0, 9),
                }),
                range_length: None,
                text: "new".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(mgr.line_text(&uri, 0).as_deref(), Some("// 🚀 new"));

        let r = LspRange::new(LspPosition::new(1, 2), LspPosition::new(3, 4));
        assert_eq!(to_lsp_range(to_rstrans_range(r)), r);
    }

    #[test]
    fn incremental_edit_clamps_past_eol_without_eating_newline() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/eol.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// old line\r\nfn keep_me() {}\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange {
                    start: LspPosition::new(0, 3),
                    end: LspPosition::new(0, 9999),
                }),
                range_length: None,
                text: "new line".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(mgr.line_text(&uri, 0).as_deref(), Some("// new line"));
        assert_eq!(mgr.line_text(&uri, 1).as_deref(), Some("fn keep_me() {}"));
    }

    #[test]
    fn respects_merge_adjacent_line_comments_option() {
        let mgr = DocumentManager::new();
        let uri_merged = "file:///tmp/merged.rs".to_owned();
        let uri_split = "file:///tmp/split.rs".to_owned();
        let src = "// First line\n// Second line\nfn f() {}\n";

        mgr.open(
            uri_merged.clone(),
            1,
            "rust".to_owned(),
            src.to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        mgr.open(
            uri_split.clone(),
            1,
            "rust".to_owned(),
            src.to_owned(),
            1_048_576,
            MergeLineComments::Disabled,
        );

        assert_eq!(
            mgr.snapshot(&uri_merged).expect("merged").comments().len(),
            1
        );
        assert_eq!(mgr.snapshot(&uri_split).expect("split").comments().len(), 2);
    }
}
