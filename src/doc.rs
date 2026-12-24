//! Incremental UTF-16 document buffer backed by `ropey` and synchronized into `rstrans-extract`.

use dashmap::DashMap;
use lsp_types::{Position as LspPosition, Range as LspRange, TextDocumentContentChangeEvent};
use ropey::Rope;
use rstrans_extract::{
    CommentLineMeta, CommentLineRole, DocStore, DocumentSnapshot, MergeLineComments,
};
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
    pub fn close(&self, uri: &str) {
        self.buffers.remove(uri);
        self.store.close(uri);
    }

    /// Retrieve the latest extracted [`DocumentSnapshot`] for `uri`.
    pub fn snapshot(&self, uri: &str) -> Option<DocumentSnapshot> {
        self.store.get_snapshot(uri).ok()
    }

    /// Re-extract all open documents when `merge_adjacent_line_comments` changes on config reload.
    pub fn reextract_all(&self, merge_line_comments: MergeLineComments) {
        self.store.reextract_all(merge_line_comments);
    }

    /// Reconcile indexed documents against an updated `max_file_size_bytes` limit without
    /// holding `DashMap` guards across `DocStore` calls.
    pub fn reconcile_max_file_size(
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
            } else if self.store.get_snapshot(&uri).is_err() {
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

    /// Collect 0-based line numbers for `CommentLineRole::Content` lines whose body after the
    /// comment marker prefix is non-empty, scanning the rope in-place under a single read guard.
    pub(crate) fn non_blank_content_lines(&self, uri: &str, lines: &[CommentLineMeta]) -> Vec<u32> {
        let entry = self.buffers.get(uri);
        let mut out = Vec::with_capacity(lines.len());
        for meta in lines {
            if meta.role != CommentLineRole::Content {
                continue;
            }
            let is_blank = entry.as_ref().is_some_and(|buf| {
                let Ok(idx) = usize::try_from(meta.line) else {
                    return false;
                };
                if idx >= buf.rope.len_lines() {
                    return false;
                }
                is_rope_comment_line_blank(buf.rope.line(idx), &meta.prefix, meta.line)
            });
            if !is_blank {
                out.push(meta.line);
            }
        }
        out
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

fn is_rope_comment_line_blank(line: ropey::RopeSlice<'_>, prefix: &str, line_no: u32) -> bool {
    let mut raw_chars = line.chars().peekable();
    if line_no == 0 && raw_chars.peek() == Some(&'\u{FEFF}') {
        let _ = raw_chars.next();
    }
    let mut chars = raw_chars.skip_while(|c| c.is_whitespace());
    if !prefix.is_empty() {
        let mut probe = chars.clone();
        let matched = prefix
            .chars()
            .all(|expected| probe.next() == Some(expected));
        if matched {
            chars = probe;
        }
    }
    chars.all(char::is_whitespace)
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
    fn lower_version_oversized_reopen_evicts_stale_snapshot_and_bom_blank_line_detected() {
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

        let bom_uri = "file:///tmp/bom_blank.rs".to_owned();
        mgr.open(
            bom_uri.clone(),
            1,
            "rust".to_owned(),
            "\u{FEFF}//   \n// actual text\n".to_owned(),
            1024,
            MergeLineComments::Enabled,
        );
        let metas = vec![
            CommentLineMeta {
                line: 0,
                indent: String::new(),
                prefix: "//".to_owned(),
                range: Range {
                    start: Position {
                        line: 0,
                        character: 0,
                    },
                    end: Position {
                        line: 0,
                        character: 6,
                    },
                },
                role: CommentLineRole::Content,
            },
            CommentLineMeta {
                line: 1,
                indent: String::new(),
                prefix: "//".to_owned(),
                range: Range {
                    start: Position {
                        line: 1,
                        character: 0,
                    },
                    end: Position {
                        line: 1,
                        character: 14,
                    },
                },
                role: CommentLineRole::Content,
            },
        ];
        assert_eq!(
            mgr.non_blank_content_lines(&bom_uri, &metas),
            vec![1],
            "line 0 with leading BOM and empty comment body must be treated as blank"
        );
    }
}
