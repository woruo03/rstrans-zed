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

/// Incremental document manager paired with [`DocStore`].
///
/// Mutating operations (`open`, `apply_changes`, `close`, `reconcile_max_file_size`,
/// `reextract_all`) are serialized by the LSP event loop, while [`Self::snapshot`] is safe
/// for concurrent background readers.
#[derive(Debug, Default)]
pub(crate) struct DocumentManager {
    buffers: DashMap<String, OpenDoc>,
    store: DocStore,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DocumentManager>();
};

impl DocumentManager {
    /// Create a new empty document manager.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Open a document and synchronize it into [`DocStore`].
    pub(crate) fn open(
        &self,
        uri: String,
        version: i32,
        language_id: String,
        text: String,
        max_file_size_bytes: usize,
        merge_line_comments: MergeLineComments,
    ) {
        let oversized = text.len() > max_file_size_bytes;
        let rope = Rope::from_str(&text);
        self.buffers.insert(
            uri.clone(),
            OpenDoc {
                version,
                language_id: language_id.clone(),
                rope,
            },
        );
        if oversized {
            self.store.close(&uri);
            return;
        }
        self.store.replace_with_options(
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
    pub(crate) fn apply_changes(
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
        if entry.rope.len_bytes() > max_file_size_bytes {
            drop(entry);
            self.store.evict_if_not_newer(uri, version);
            return;
        }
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
    pub(crate) fn close(&self, uri: &str) {
        self.buffers.remove(uri);
        self.store.close(uri);
    }

    /// Retrieve the latest extracted [`DocumentSnapshot`] for `uri`.
    pub(crate) fn snapshot(&self, uri: &str) -> Option<DocumentSnapshot> {
        self.store.get_snapshot(uri).ok()
    }

    /// Re-extract all open documents when `merge_adjacent_line_comments` changes on config reload.
    pub(crate) fn reextract_all(&self, merge_line_comments: MergeLineComments) {
        self.store.reextract_all(merge_line_comments);
    }

    /// Reconcile indexed documents against an updated `max_file_size_bytes` limit without
    /// holding `DashMap` guards across `DocStore` calls.
    pub(crate) fn reconcile_max_file_size(
        &self,
        max_file_size_bytes: usize,
        merge_line_comments: MergeLineComments,
    ) {
        let entries: Vec<(String, i32, usize)> = self
            .buffers
            .iter()
            .map(|entry| (entry.key().clone(), entry.version, entry.rope.len_bytes()))
            .collect();

        for (uri, version, len_bytes) in entries {
            if len_bytes > max_file_size_bytes {
                self.store.evict_if_not_newer(&uri, version);
            } else if !self.store.contains(&uri) {
                let Some(buf) = self.buffers.get(&uri) else {
                    continue;
                };
                if buf.rope.len_bytes() > max_file_size_bytes {
                    continue;
                }
                let sync_version = buf.version;
                let language_id = buf.language_id.clone();
                let text = buf.rope.to_string();
                drop(buf);
                self.store.sync_with_options(
                    DocSyncParams {
                        uri,
                        version: sync_version,
                        language_id,
                        text,
                    },
                    max_file_size_bytes,
                    merge_line_comments,
                );
            }
        }
    }

    /// Return the current text of a single 0-based line (without trailing newline).
    #[cfg(test)]
    fn line_text(&self, uri: &str, line: u32) -> Option<String> {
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

/// Convert `rstrans_protocol::types::Position` into `lsp_types::Position`.
pub(crate) const fn to_lsp_pos(pos: Position) -> LspPosition {
    LspPosition {
        line: pos.line,
        character: pos.character,
    }
}

/// Convert an `lsp_types::Position` into `rstrans_protocol::types::Position`.
pub(crate) const fn to_rstrans_pos(pos: LspPosition) -> Position {
    Position {
        line: pos.line,
        character: pos.character,
    }
}

/// Convert an `lsp_types::Range` into `rstrans_protocol::types::Range`.
pub(crate) const fn to_rstrans_range(range: LspRange) -> Range {
    Range {
        start: to_rstrans_pos(range.start),
        end: to_rstrans_pos(range.end),
    }
}

/// Convert `rstrans_protocol::types::Range` into `lsp_types::Range`.
pub(crate) const fn to_lsp_range(range: Range) -> LspRange {
    LspRange {
        start: to_lsp_pos(range.start),
        end: to_lsp_pos(range.end),
    }
}

fn apply_incremental_edit(rope: &mut Rope, range: LspRange, replacement: &str) {
    let start_char = lsp_pos_to_char_idx(rope, range.start);
    let end_char = lsp_pos_to_char_idx(rope, range.end).max(start_char);
    rope.remove(start_char..end_char);
    rope.insert(start_char, replacement);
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
    // (before any trailing `\r\n`, `\n`, or standalone `\r`), so edits never eat line breaks.
    let mut content_chars = line_slice.len_chars();
    if content_chars > 0 && line_slice.char(content_chars - 1) == '\n' {
        content_chars -= 1;
    }
    if content_chars > 0 && line_slice.char(content_chars - 1) == '\r' {
        content_chars -= 1;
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
        let snap6 = mgr.snapshot(&uri).expect("snap v6");
        assert!(
            !snap6.has_code_before(0, 4),
            "line 0 has only indent before //"
        );
        assert!(snap6.has_code_before(1, 11), "line 1 has code before //");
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
            1,
            "merged mode must combine adjacent line comments"
        );
        assert_eq!(
            mgr.snapshot(&uri_split).expect("split").comments().len(),
            2,
            "split mode must keep adjacent line comments separate"
        );
    }

    #[test]
    fn form_feed_and_unicode_line_separators_do_not_split_lsp_lines() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/unicode_sep.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// a\u{000C}b\u{2028}c\u{2029}d\n// second line\n".to_owned(),
            1_048_576,
            MergeLineComments::Disabled,
        );
        let snap = mgr.snapshot(&uri).expect("snap");
        assert_eq!(snap.line_count(), 3, "only LF should start a new line");
        assert_eq!(
            mgr.line_text(&uri, 1).as_deref(),
            Some("// second line"),
            "line 1 must remain aligned with LSP line numbering"
        );
    }

    #[test]
    fn standalone_cr_line_ending_is_preserved_when_clamping_past_eol() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/cr_only.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// old\rfn keep() {}\r".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange {
                    start: LspPosition::new(0, 3),
                    end: LspPosition::new(0, 999),
                }),
                range_length: None,
                text: "new".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(mgr.line_text(&uri, 0).as_deref(), Some("// new"));
        assert_eq!(mgr.line_text(&uri, 1).as_deref(), Some("fn keep() {}"));
    }

    #[test]
    fn reopen_with_lower_version_and_same_version_edit_both_sync_store() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/reopen.rs".to_owned();
        mgr.open(
            uri.clone(),
            10,
            "rust".to_owned(),
            "// Old high version\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        // Re-open with lower version 1 must replace stale snapshot.
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// Reopened version\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("reopened").comments()[0].clean_text,
            "Reopened version",
            "re-open with lower version must replace store entry"
        );
        // Same-version edit with different text must also sync.
        mgr.apply_changes(
            &uri,
            1,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "// Same version updated\n".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("same ver").comments()[0].clean_text,
            "Same version updated",
            "same-version edit must update snapshot"
        );
    }

    #[test]
    fn oversized_documents_evict_store_without_syncing_until_shrunk() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/big.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// Small\n".to_owned(),
            64,
            MergeLineComments::Enabled,
        );
        assert!(mgr.snapshot(&uri).is_some(), "small doc should be indexed");

        // Grow past max_file_size_bytes -> evicted from DocStore.
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: format!("// {}\n", "x".repeat(128)),
            }],
            64,
            MergeLineComments::Enabled,
        );
        assert!(
            mgr.snapshot(&uri).is_none(),
            "oversized doc must be evicted from DocStore"
        );

        // Shrink back below limit -> re-indexed cleanly.
        mgr.apply_changes(
            &uri,
            3,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "// Back to small\n".to_owned(),
            }],
            64,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("shrunk").comments()[0].clean_text,
            "Back to small",
            "shrunk doc must be indexed again"
        );

        // Opening already-oversized doc skips DocStore immediately.
        let uri2 = "file:///tmp/already_big.rs".to_owned();
        mgr.open(
            uri2.clone(),
            1,
            "rust".to_owned(),
            format!("// {}\n", "y".repeat(128)),
            64,
            MergeLineComments::Enabled,
        );
        assert!(
            mgr.snapshot(&uri2).is_none(),
            "opening oversized doc must not index into DocStore"
        );
    }

    #[test]
    fn lower_version_oversized_reopen_evicts_stale_snapshot() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/reopen_evict.rs".to_owned();
        mgr.open(
            uri.clone(),
            10,
            "rust".to_owned(),
            "// Initial comment\n".to_owned(),
            64,
            MergeLineComments::Enabled,
        );
        assert!(mgr.snapshot(&uri).is_some(), "v10 must be indexed");

        // Reopening at a lower version with oversized text must still evict the stale v10 entry.
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            format!("// {}\n", "z".repeat(128)),
            64,
            MergeLineComments::Enabled,
        );
        assert!(
            mgr.snapshot(&uri).is_none(),
            "lower-version oversized reopen must evict stale higher-version snapshot"
        );
    }

    #[test]
    fn apply_changes_noops_for_empty_changes_and_unopened_uri() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/noop.rs".to_owned();

        // Changes and close on an unopened URI are safe no-ops.
        mgr.apply_changes(
            &uri,
            1,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "// ghost\n".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert!(mgr.snapshot(&uri).is_none());
        mgr.close(&uri);

        mgr.open(
            uri.clone(),
            2,
            "rust".to_owned(),
            "// Original\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        // Empty change list does not mutate version or text.
        mgr.apply_changes(&uri, 99, &[], 1_048_576, MergeLineComments::Enabled);
        let snap = mgr.snapshot(&uri).expect("snapshot intact");
        assert_eq!(snap.version(), 2);
        assert_eq!(snap.comments()[0].clean_text, "Original");
    }

    #[test]
    fn apply_changes_processes_multiple_sequential_incremental_edits() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/multi_edit.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// Alpha\nfn f() {}\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );

        mgr.apply_changes(
            &uri,
            2,
            &[
                // Insert a second comment line after line 0.
                TextDocumentContentChangeEvent {
                    range: Some(LspRange::new(
                        LspPosition::new(1, 0),
                        LspPosition::new(1, 0),
                    )),
                    range_length: None,
                    text: "// Beta\n".to_owned(),
                },
                // Edit the newly inserted line 1 ("Beta" -> "Gamma").
                TextDocumentContentChangeEvent {
                    range: Some(LspRange::new(
                        LspPosition::new(1, 3),
                        LspPosition::new(1, 7),
                    )),
                    range_length: None,
                    text: "Gamma".to_owned(),
                },
            ],
            1_048_576,
            MergeLineComments::Disabled,
        );

        let snap = mgr.snapshot(&uri).expect("multi edit snap");
        assert_eq!(snap.version(), 2);
        assert_eq!(snap.comments().len(), 2);
        assert_eq!(snap.comments()[0].clean_text, "Alpha");
        assert_eq!(snap.comments()[1].clean_text, "Gamma");
    }

    #[test]
    fn incremental_edit_handles_eof_reversed_range_pure_insert_and_delete() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/edge_edits.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            String::new(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("empty doc").comments().len(),
            0,
            "empty doc has no comments"
        );

        // Insert past total_lines appends cleanly at EOF.
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(99, 0),
                    LspPosition::new(99, 0),
                )),
                range_length: None,
                text: "// Appended at EOF".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("appended").comments()[0].clean_text,
            "Appended at EOF"
        );

        // Reversed range (end < start) inserts at start without panicking.
        mgr.apply_changes(
            &uri,
            3,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(0, 3),
                    LspPosition::new(0, 0),
                )),
                range_length: None,
                text: "Prefix ".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.line_text(&uri, 0).as_deref(),
            Some("// Prefix Appended at EOF")
        );

        // Pure deletion removes entire comment.
        mgr.apply_changes(
            &uri,
            4,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(0, 0),
                    LspPosition::new(0, 999),
                )),
                range_length: None,
                text: String::new(),
            }],
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("deleted").comments().len(),
            0,
            "deleted comment must disappear from snapshot"
        );
    }

    #[test]
    fn reconcile_max_file_size_shrinks_grows_and_respects_exact_boundary() {
        let mgr = DocumentManager::new();
        let exact_src = format!("// {}\n", "a".repeat(50)); // 54 bytes
        let exact_len = exact_src.len();
        let small_uri = "file:///tmp/small.rs".to_owned();
        let exact_uri = "file:///tmp/exact.rs".to_owned();
        let over_uri = "file:///tmp/over.rs".to_owned();

        mgr.open(
            small_uri.clone(),
            1,
            "rust".to_owned(),
            "// tiny\n".to_owned(),
            exact_len,
            MergeLineComments::Enabled,
        );
        mgr.open(
            exact_uri.clone(),
            1,
            "rust".to_owned(),
            exact_src,
            exact_len,
            MergeLineComments::Enabled,
        );
        mgr.open(
            over_uri.clone(),
            1,
            "rust".to_owned(),
            format!("// {}\n", "b".repeat(51)), // exact_len + 1
            exact_len,
            MergeLineComments::Enabled,
        );

        assert!(mgr.snapshot(&small_uri).is_some(), "small indexed");
        assert!(
            mgr.snapshot(&exact_uri).is_some(),
            "doc with len == max_file_size_bytes must be indexed"
        );
        assert!(
            mgr.snapshot(&over_uri).is_none(),
            "doc with len == max_file_size_bytes + 1 must be skipped"
        );

        // Shrink to 20 bytes -> exact_uri evicted, small_uri stays.
        mgr.reconcile_max_file_size(20, MergeLineComments::Enabled);
        assert!(mgr.snapshot(&small_uri).is_some(), "small remains indexed");
        assert!(mgr.snapshot(&exact_uri).is_none(), "exact now evicted");
        assert!(mgr.snapshot(&over_uri).is_none(), "over stays evicted");

        // Grow to 200 bytes -> all three docs indexed.
        mgr.reconcile_max_file_size(200, MergeLineComments::Enabled);
        assert!(mgr.snapshot(&small_uri).is_some());
        assert!(mgr.snapshot(&exact_uri).is_some());
        assert!(
            mgr.snapshot(&over_uri).is_some(),
            "previously oversized doc must be indexed after limit grows"
        );
    }

    #[test]
    fn reextract_all_toggles_merge_mode_across_multiple_open_docs() {
        let mgr = DocumentManager::new();
        let rs_uri = "file:///tmp/reex.rs".to_owned();
        let py_uri = "file:///tmp/reex.py".to_owned();

        mgr.open(
            rs_uri.clone(),
            1,
            "rust".to_owned(),
            "// line one\n// line two\nfn main() {}\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        mgr.open(
            py_uri.clone(),
            1,
            "python".to_owned(),
            "# first line\n# second line\ndef run():\n    pass\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(mgr.snapshot(&rs_uri).expect("rs").comments().len(), 1);
        assert_eq!(mgr.snapshot(&py_uri).expect("py").comments().len(), 1);

        mgr.reextract_all(MergeLineComments::Disabled);
        assert_eq!(mgr.snapshot(&rs_uri).expect("rs split").comments().len(), 2);
        assert_eq!(mgr.snapshot(&py_uri).expect("py split").comments().len(), 2);

        mgr.reextract_all(MergeLineComments::Enabled);
        assert_eq!(
            mgr.snapshot(&rs_uri).expect("rs merged").comments().len(),
            1
        );
        assert_eq!(
            mgr.snapshot(&py_uri).expect("py merged").comments().len(),
            1
        );
    }

    #[test]
    fn incremental_growth_past_limit_evicts_and_incremental_shrink_recovers() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/inc_limit.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "// Short\n".to_owned(),
            32,
            MergeLineComments::Enabled,
        );
        assert!(mgr.snapshot(&uri).is_some());

        // Incremental insertion pushes size past 32 bytes -> evicted.
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(0, 8),
                    LspPosition::new(0, 8),
                )),
                range_length: None,
                text: format!(" {}", "w".repeat(40)),
            }],
            32,
            MergeLineComments::Enabled,
        );
        assert!(
            mgr.snapshot(&uri).is_none(),
            "incremental edit past limit must evict snapshot"
        );

        // Incremental deletion brings size back under 32 bytes -> re-indexed.
        mgr.apply_changes(
            &uri,
            3,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(0, 8),
                    LspPosition::new(0, 999),
                )),
                range_length: None,
                text: " ok".to_owned(),
            }],
            32,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("recovered").comments()[0].clean_text,
            "Short ok"
        );
    }

    #[test]
    fn unknown_language_and_fallback_lexer_extract_safely() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/custom.zig".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "zig".to_owned(),
            "// Zig comment handled by fallback lexer\nconst x = 1;\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        let snap = mgr.snapshot(&uri).expect("fallback snapshot");
        assert_eq!(snap.language_id(), "zig");
        assert_eq!(snap.comments().len(), 1);
        assert_eq!(
            snap.comments()[0].clean_text,
            "Zig comment handled by fallback lexer"
        );

        // Empty / completely unknown language_id never panics and still yields a snapshot.
        let unknown_uri = "file:///tmp/mystery.unknown".to_owned();
        mgr.open(
            unknown_uri.clone(),
            1,
            String::new(),
            "plain text without comments\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        let unknown_snap = mgr.snapshot(&unknown_uri).expect("unknown lang snapshot");
        assert_eq!(unknown_snap.comments().len(), 0);
    }

    #[test]
    fn reopen_after_close_allows_new_language_and_lower_version() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/switch_lang.txt".to_owned();
        mgr.open(
            uri.clone(),
            7,
            "rust".to_owned(),
            "// Rust comment\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&uri).expect("rust snap").comments()[0].clean_text,
            "Rust comment"
        );

        mgr.close(&uri);
        assert!(mgr.snapshot(&uri).is_none());
        assert_eq!(mgr.line_text(&uri, 0), None);

        mgr.open(
            uri.clone(),
            1,
            "python".to_owned(),
            "# Python comment\n".to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
        let py = mgr.snapshot(&uri).expect("python snap");
        assert_eq!(py.version(), 1);
        assert_eq!(py.language_id(), "python");
        assert_eq!(py.comments()[0].clean_text, "Python comment");
    }

    #[test]
    fn position_and_range_converters_round_trip_extremes() {
        let positions = [
            LspPosition::new(0, 0),
            LspPosition::new(42, 17),
            LspPosition::new(u32::MAX, u32::MAX),
        ];
        for pos in positions {
            assert_eq!(to_lsp_pos(to_rstrans_pos(pos)), pos);
        }
        let range = LspRange::new(positions[0], positions[2]);
        assert_eq!(to_lsp_range(to_rstrans_range(range)), range);
    }

    #[test]
    fn multi_line_range_deletion_bom_prefix_and_oversized_open_then_shrink() {
        let mgr = DocumentManager::new();
        let uri = "file:///tmp/multiline_del.rs".to_owned();
        mgr.open(
            uri.clone(),
            1,
            "rust".to_owned(),
            "\u{FEFF}// Line zero\nfn middle() {}\n// Line two\n".to_owned(),
            1_048_576,
            MergeLineComments::Disabled,
        );
        let snap1 = mgr.snapshot(&uri).expect("bom snap");
        assert!(
            !snap1.has_code_before(0, 1),
            "leading UTF-8 BOM before // must not count as code"
        );
        assert_eq!(snap1.comments().len(), 2);

        // Delete across lines 0..2, merging into one comment line.
        mgr.apply_changes(
            &uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(0, 8),
                    LspPosition::new(2, 8),
                )),
                range_length: None,
                text: " merged ".to_owned(),
            }],
            1_048_576,
            MergeLineComments::Disabled,
        );
        let snap2 = mgr.snapshot(&uri).expect("merged snap");
        assert_eq!(snap2.comments().len(), 1);
        assert_eq!(snap2.comments()[0].clean_text, "Line merged two");

        // Opening oversized doc (not in DocStore) then shrinking via didChange indexes it.
        let big_uri = "file:///tmp/open_big_then_shrink.rs".to_owned();
        mgr.open(
            big_uri.clone(),
            1,
            "rust".to_owned(),
            format!("// {}\n", "q".repeat(120)),
            40,
            MergeLineComments::Enabled,
        );
        assert!(mgr.snapshot(&big_uri).is_none());
        mgr.apply_changes(
            &big_uri,
            2,
            &[TextDocumentContentChangeEvent {
                range: Some(LspRange::new(
                    LspPosition::new(0, 3),
                    LspPosition::new(0, 999),
                )),
                range_length: None,
                text: "tiny now".to_owned(),
            }],
            40,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            mgr.snapshot(&big_uri).expect("now small").comments()[0].clean_text,
            "tiny now"
        );
    }
}
