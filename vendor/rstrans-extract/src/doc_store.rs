//! Thread-safe document store caching parsed comments and string spans per `(uri, version)`.

use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use dashmap::DashMap;
use rstrans_protocol::types::{DocSyncParams, Position, Range};

use crate::error::ExtractError;
use crate::lexer_fallback::extract_with_fallback;
use crate::line_index::LineIndex;
use crate::merge::{CommentBlock, MergeLineComments, StringSpan, merge_comments_with_options};
use crate::ts_parser::{TsLanguage, extract_with_tree_sitter};

/// Result of attempting to synchronize a document into [`DocStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Document was indexed and cached (or already up-to-date for this version).
    Synced,
    /// Document exceeded `max_file_size_bytes` and was not parsed.
    SkippedTooLarge,
}

#[derive(Debug)]
struct DocumentEntry {
    uri: Arc<str>,
    version: i32,
    language_id: Arc<str>,
    merge_adjacent: MergeLineComments,
    merge_epoch: u64,
    text: Arc<str>,
    line_index: Arc<LineIndex>,
    comments: Vec<CommentBlock>,
    strings: Vec<StringSpan>,
}

/// Cheap `Arc`-backed immutable snapshot of a synchronized document.
#[derive(Debug, Clone)]
pub struct DocumentSnapshot {
    inner: Arc<DocumentEntry>,
}

impl DocumentSnapshot {
    /// Document URI string.
    pub fn uri(&self) -> &str {
        &self.inner.uri
    }

    /// Synchronized document version number.
    pub fn version(&self) -> i32 {
        self.inner.version
    }

    /// Editor language identifier.
    pub fn language_id(&self) -> &str {
        &self.inner.language_id
    }

    /// Full UTF-8 document text.
    pub fn text(&self) -> &str {
        &self.inner.text
    }

    /// Precomputed UTF-16 line index for this document.
    pub fn line_index(&self) -> &LineIndex {
        &self.inner.line_index
    }

    /// Extracted and merged comment blocks in document order.
    pub fn comments(&self) -> &[CommentBlock] {
        &self.inner.comments
    }

    /// Extracted string literals in document order.
    pub fn strings(&self) -> &[StringSpan] {
        &self.inner.strings
    }

    /// Find the comment block containing `pos` in O(log N) time.
    pub fn comment_at(&self, pos: Position) -> Option<CommentBlock> {
        let idx = self
            .inner
            .comments
            .partition_point(|block| compare_pos(block.range.end, pos).is_lt());
        let block = self.inner.comments.get(idx)?;
        if range_contains_inclusive(block.range, pos) {
            Some(block.clone())
        } else {
            None
        }
    }

    /// Find the string literal containing `pos` in O(log N) time.
    pub fn string_at(&self, pos: Position) -> Option<StringSpan> {
        let idx = self
            .inner
            .strings
            .partition_point(|span| compare_pos(span.range.end, pos).is_lt());
        let span = self.inner.strings.get(idx)?;
        if range_contains_inclusive(span.range, pos) {
            Some(span.clone())
        } else {
            None
        }
    }

    /// Return all comment blocks overlapping any of `ranges`, expanded by `buffer_lines`.
    ///
    /// Overlapping input ranges are merged and deduplicated, and results preserve
    /// document order in O(M log M + log N + K) time.
    pub fn comments_in_ranges(&self, ranges: &[Range], buffer_lines: u32) -> Vec<CommentBlock> {
        if ranges.is_empty() || self.inner.comments.is_empty() {
            return Vec::new();
        }
        let mut expanded: Vec<(u32, u32)> = ranges
            .iter()
            .map(|r| {
                let start = r.start.line.saturating_sub(buffer_lines);
                let end = r.end.line.saturating_add(buffer_lines);
                (start, end)
            })
            .collect();
        expanded.sort_unstable_by_key(|&(start, end)| (start, end));

        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(expanded.len());
        for (start, end) in expanded {
            if let Some(last) = merged.last_mut()
                && start <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }

        let mut out = Vec::new();
        let mut prev_end = 0;
        for (lo, hi) in merged {
            // Extracted comments are non-overlapping and sorted in document order, so
            // `end_line` is non-decreasing.
            let first = self.inner.comments.partition_point(|b| b.end_line < lo);
            let start = first.max(prev_end);
            let mut idx = start;
            while let Some(block) = self.inner.comments.get(idx) {
                if block.start_line > hi {
                    break;
                }
                if block.end_line >= lo {
                    out.push(block.clone());
                }
                idx += 1;
            }
            prev_end = idx;
        }
        out
    }

    /// Slice document text using a UTF-16 `Range`.
    pub fn slice_range(&self, range: Range) -> Result<String, ExtractError> {
        self.inner
            .line_index
            .slice_range(&self.inner.text, range)
            .map(str::to_owned)
    }
}

/// Concurrent in-memory store holding pre-extracted spans for open documents.
///
/// Pre-extracting `Vec<CommentBlock>` and `Vec<StringSpan>` avoids sharing or
/// locking a `tree-sitter::Tree` across threads while keeping hover and viewport
/// lookups lock-free and O(log N).
#[derive(Debug, Default)]
pub struct DocStore {
    docs: DashMap<String, Arc<DocumentEntry>>,
    merge_epoch: AtomicU64,
}

impl DocStore {
    /// Create an empty document store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Synchronize a document snapshot, skipping parsing if it exceeds `max_file_size_bytes`.
    ///
    /// If the exact `(uri, version, language_id, merge_adjacent)` is already cached,
    /// the existing extraction is reused without re-parsing. Older versions are ignored.
    pub fn sync(&self, params: DocSyncParams, max_file_size_bytes: usize) -> SyncOutcome {
        self.sync_with_options(params, max_file_size_bytes, MergeLineComments::Enabled)
    }

    /// Synchronize a document snapshot with explicit adjacent-line-comment merge control.
    pub fn sync_with_options(
        &self,
        params: DocSyncParams,
        max_file_size_bytes: usize,
        merge_adjacent: MergeLineComments,
    ) -> SyncOutcome {
        if params.text.len() > max_file_size_bytes {
            self.docs.remove_if(&params.uri, |_, existing| {
                params.version >= existing.version
            });
            return SyncOutcome::SkippedTooLarge;
        }

        if let Some(existing) = self.docs.get(&params.uri) {
            if params.version < existing.version {
                return SyncOutcome::Synced;
            }
            if existing.version == params.version
                && existing.language_id.as_ref() == params.language_id
                && existing.merge_adjacent == merge_adjacent
            {
                return SyncOutcome::Synced;
            }
        }

        let merge_epoch = self.merge_epoch.load(AtomicOrdering::Acquire);
        let text: Arc<str> = Arc::from(params.text);
        let line_index = Arc::new(LineIndex::new(&text));
        let extracted = extract_spans(&params.uri, &params.language_id, &text, &line_index);
        let comments =
            merge_comments_with_options(extracted.comments, &text, &line_index, merge_adjacent);
        let version = params.version;
        let entry = Arc::new(DocumentEntry {
            uri: Arc::from(params.uri.as_str()),
            version,
            language_id: Arc::from(params.language_id),
            merge_adjacent,
            merge_epoch,
            text,
            line_index,
            comments,
            strings: extracted.strings,
        });
        let mut stale_epoch_fallback: Option<Arc<DocumentEntry>> = None;
        self.docs
            .entry(params.uri.clone())
            .and_modify(|current| {
                if version > current.version
                    || (version == current.version && entry.merge_epoch >= current.merge_epoch)
                {
                    *current = Arc::clone(&entry);
                } else if version == current.version
                    && (entry.language_id != current.language_id
                        || entry.text.as_ref() != current.text.as_ref())
                {
                    stale_epoch_fallback = Some(Arc::clone(current));
                }
            })
            .or_insert(Arc::clone(&entry));
        if let Some(current) = stale_epoch_fallback {
            let remerged = merge_comments_with_options(
                extract_spans(
                    &params.uri,
                    &entry.language_id,
                    &entry.text,
                    &entry.line_index,
                )
                .comments,
                &entry.text,
                &entry.line_index,
                current.merge_adjacent,
            );
            let updated = Arc::new(DocumentEntry {
                uri: Arc::clone(&entry.uri),
                version: entry.version,
                language_id: Arc::clone(&entry.language_id),
                merge_adjacent: current.merge_adjacent,
                merge_epoch: current.merge_epoch,
                text: Arc::clone(&entry.text),
                line_index: Arc::clone(&entry.line_index),
                comments: remerged,
                strings: entry.strings.clone(),
            });
            self.docs.alter(&params.uri, |_, latest| {
                if latest.version == version && latest.merge_epoch == current.merge_epoch {
                    updated
                } else {
                    latest
                }
            });
        }
        SyncOutcome::Synced
    }

    /// Re-extract comments for every synced document whose `merge_adjacent` mode differs.
    pub fn reextract_all(&self, merge_adjacent: MergeLineComments) {
        let new_epoch = self.merge_epoch.fetch_add(1, AtomicOrdering::AcqRel) + 1;
        let uris_to_update: Vec<Arc<DocumentEntry>> = self
            .docs
            .iter()
            .filter_map(|entry| {
                let doc = entry.value();
                (doc.merge_adjacent != merge_adjacent).then(|| Arc::clone(doc))
            })
            .collect();

        for doc in uris_to_update {
            let extracted = extract_spans(&doc.uri, &doc.language_id, &doc.text, &doc.line_index);
            let comments = merge_comments_with_options(
                extracted.comments,
                &doc.text,
                &doc.line_index,
                merge_adjacent,
            );
            let updated = Arc::new(DocumentEntry {
                uri: Arc::clone(&doc.uri),
                version: doc.version,
                language_id: Arc::clone(&doc.language_id),
                merge_adjacent,
                merge_epoch: new_epoch,
                text: Arc::clone(&doc.text),
                line_index: Arc::clone(&doc.line_index),
                comments,
                strings: extracted.strings,
            });
            // Only replace if no newer document version or merge mode raced ahead during re-extraction.
            self.docs.alter(doc.uri.as_ref(), |_, current| {
                if current.version == doc.version
                    && current.language_id == doc.language_id
                    && current.merge_adjacent != merge_adjacent
                {
                    updated
                } else {
                    current
                }
            });
        }
    }

    /// Remove a document from the store.
    pub fn close(&self, uri: &str) {
        self.docs.remove(uri);
    }

    /// Return `true` if `uri` is currently stored.
    pub fn contains(&self, uri: &str) -> bool {
        self.docs.contains_key(uri)
    }

    /// Return the number of currently synced documents.
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// Return `true` if no documents are currently synced.
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Obtain a cheap `Arc`-cloned snapshot for `uri`.
    pub fn get_snapshot(&self, uri: &str) -> Result<DocumentSnapshot, ExtractError> {
        let entry = self
            .docs
            .get(uri)
            .ok_or_else(|| ExtractError::DocumentNotSynced(uri.to_owned()))?;
        Ok(DocumentSnapshot {
            inner: Arc::clone(entry.value()),
        })
    }

    /// Return the comment block containing `pos` inside `uri`.
    pub fn comment_at(
        &self,
        uri: &str,
        pos: Position,
    ) -> Result<Option<CommentBlock>, ExtractError> {
        Ok(self.get_snapshot(uri)?.comment_at(pos))
    }

    /// Return the string literal containing `pos` inside `uri`.
    pub fn string_at(&self, uri: &str, pos: Position) -> Result<Option<StringSpan>, ExtractError> {
        Ok(self.get_snapshot(uri)?.string_at(pos))
    }

    /// Return comment blocks overlapping `ranges` expanded by `buffer_lines`.
    pub fn comments_in_ranges(
        &self,
        uri: &str,
        ranges: &[Range],
        buffer_lines: u32,
    ) -> Result<Vec<CommentBlock>, ExtractError> {
        Ok(self
            .get_snapshot(uri)?
            .comments_in_ranges(ranges, buffer_lines))
    }

    /// Slice text from `uri` for the given UTF-16 `range`.
    pub fn slice_range(&self, uri: &str, range: Range) -> Result<String, ExtractError> {
        self.get_snapshot(uri)?.slice_range(range)
    }
}

fn extract_spans(
    uri: &str,
    language_id: &str,
    text: &str,
    line_index: &LineIndex,
) -> crate::ts_parser::ExtractedSpans {
    match TsLanguage::from_language_id(language_id) {
        Some(lang) => match extract_with_tree_sitter(lang, text, line_index) {
            Ok(spans) => spans,
            Err(err) => {
                tracing::warn!(
                    uri = %uri,
                    language = %language_id,
                    error = %err,
                    "tree-sitter extraction failed; falling back to lexer"
                );
                extract_with_fallback(language_id, text, line_index)
            }
        },
        None => extract_with_fallback(language_id, text, line_index),
    }
}

fn compare_pos(a: Position, b: Position) -> Ordering {
    (a.line, a.character).cmp(&(b.line, b.character))
}

fn range_contains_inclusive(range: Range, pos: Position) -> bool {
    compare_pos(range.start, pos).is_le() && compare_pos(pos, range.end).is_le()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_params(uri: &str, version: i32, lang: &str, text: &str) -> DocSyncParams {
        DocSyncParams {
            uri: uri.to_owned(),
            version,
            language_id: lang.to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn sync_skips_oversized_documents_and_supports_close() {
        let store = DocStore::new();
        let big = "a".repeat(2_097_153);
        let outcome = store.sync(sync_params("file:///big.rs", 1, "rust", &big), 2_097_152);
        assert_eq!(outcome, SyncOutcome::SkippedTooLarge, "files >2MB skipped");
        assert!(!store.contains("file:///big.rs"), "skipped doc not stored");

        let ok = store.sync(
            sync_params("file:///ok.rs", 1, "rust", "// hello world\nfn main() {}\n"),
            2_097_152,
        );
        assert_eq!(ok, SyncOutcome::Synced, "normal doc synced");
        assert_eq!(store.len(), 1, "1 doc stored");

        store.close("file:///ok.rs");
        assert!(store.is_empty(), "store empty after close");
        assert!(
            matches!(
                store.get_snapshot("file:///ok.rs"),
                Err(ExtractError::DocumentNotSynced(_))
            ),
            "closed doc returns DocumentNotSynced"
        );
    }

    #[test]
    fn comment_and_string_lookups_work() {
        let src = "// first comment\nlet msg = \"hello world\";\n";
        let store = DocStore::new();
        store.sync(sync_params("file:///a.rs", 1, "rust", src), 1024 * 1024);

        let comment = store
            .comment_at(
                "file:///a.rs",
                Position {
                    line: 0,
                    character: 5,
                },
            )
            .unwrap()
            .expect("expected comment at line 0");
        assert_eq!(comment.clean_text, "first comment", "matched comment text");

        let string = store
            .string_at(
                "file:///a.rs",
                Position {
                    line: 1,
                    character: 12,
                },
            )
            .unwrap()
            .expect("expected string at line 1");
        assert_eq!(string.content, "hello world", "matched string content");

        assert!(
            store
                .comment_at(
                    "file:///a.rs",
                    Position {
                        line: 1,
                        character: 2,
                    }
                )
                .unwrap()
                .is_none(),
            "no comment on code token"
        );
    }

    #[test]
    fn comments_in_ranges_applies_buffer_and_deduplicates() {
        let mut lines = Vec::new();
        for i in 0..40_u32 {
            lines.push(format!("// comment {i}"));
            lines.push(format!("let v{i} = {i};"));
        }
        let src = lines.join("\n");
        let store = DocStore::new();
        store.sync(sync_params("file:///many.rs", 1, "rust", &src), 1024 * 1024);

        let visible = [
            Range {
                start: Position {
                    line: 20,
                    character: 0,
                },
                end: Position {
                    line: 24,
                    character: 0,
                },
            },
            Range {
                start: Position {
                    line: 22,
                    character: 0,
                },
                end: Position {
                    line: 26,
                    character: 0,
                },
            },
        ];

        let found = store
            .comments_in_ranges("file:///many.rs", &visible, 4)
            .unwrap();
        // Expanded range covers lines 16..=30 -> comments on even lines 16, 18, 20, 22, 24, 26, 28, 30
        assert_eq!(found.len(), 8, "deduplicated buffered comments");
        assert_eq!(found[0].start_line, 16, "starts at lower buffer edge");
        assert_eq!(found[7].start_line, 30, "ends at upper buffer edge");
    }

    #[test]
    fn comments_in_ranges_finds_multiline_block_spanning_into_viewport() {
        let mut lines: Vec<String> = (0..5_u32).map(|i| format!("let a{i} = {i};")).collect();
        lines.push("/* start of long block".to_owned());
        for i in 6..20_u32 {
            lines.push(format!(" * middle line {i}"));
        }
        lines.push(" * end of long block */".to_owned());
        for i in 21..30_u32 {
            lines.push(format!("let b{i} = {i};"));
        }
        let src = lines.join("\n");
        let store = DocStore::new();
        store.sync(
            sync_params("file:///block.rs", 1, "rust", &src),
            1024 * 1024,
        );

        let viewport = [Range {
            start: Position {
                line: 15,
                character: 0,
            },
            end: Position {
                line: 25,
                character: 0,
            },
        }];

        let found = store
            .comments_in_ranges("file:///block.rs", &viewport, 0)
            .unwrap();
        assert_eq!(found.len(), 1, "spanning block comment must be found");
        assert_eq!(found[0].start_line, 5, "block starts on line 5");
        assert_eq!(found[0].end_line, 20, "block ends on line 20");
    }

    #[test]
    fn comments_in_ranges_handles_disjoint_unsorted_ranges_without_duplicates() {
        let mut lines = Vec::new();
        for i in 0..30_u32 {
            lines.push(format!("// c{i}"));
            lines.push(format!("let v{i} = {i};"));
        }
        let src = lines.join("\n");
        let store = DocStore::new();
        store.sync(
            sync_params("file:///multi.rs", 1, "rust", &src),
            1024 * 1024,
        );

        // Unsorted, non-overlapping ranges plus an adjacent range.
        let ranges = [
            Range {
                start: Position {
                    line: 40,
                    character: 0,
                },
                end: Position {
                    line: 42,
                    character: 0,
                },
            },
            Range {
                start: Position {
                    line: 4,
                    character: 0,
                },
                end: Position {
                    line: 6,
                    character: 0,
                },
            },
            Range {
                start: Position {
                    line: 7,
                    character: 0,
                },
                end: Position {
                    line: 8,
                    character: 0,
                },
            },
        ];

        let found = store
            .comments_in_ranges("file:///multi.rs", &ranges, 0)
            .unwrap();
        let start_lines: Vec<u32> = found.iter().map(|b| b.start_line).collect();
        assert_eq!(
            start_lines,
            vec![4, 6, 8, 40, 42],
            "results must be deduplicated and in document order"
        );
    }

    #[test]
    fn slice_range_returns_exact_utf16_text() {
        let src = "let x = \"你好😀world\";\n";
        let store = DocStore::new();
        store.sync(sync_params("file:///u.rs", 1, "rust", src), 1024 * 1024);

        let sliced = store
            .slice_range(
                "file:///u.rs",
                Range {
                    start: Position {
                        line: 0,
                        character: 9,
                    },
                    end: Position {
                        line: 0,
                        character: 13,
                    },
                },
            )
            .unwrap();
        assert_eq!(sliced, "你好😀", "UTF-16 slice handles CJK and emoji");
    }

    #[test]
    fn reextract_all_respects_merge_adjacent_option() {
        let src = "// first\n// second\nfn main() {}\n";
        let store = DocStore::new();
        store.sync_with_options(
            sync_params("file:///m.rs", 1, "rust", src),
            1024 * 1024,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            store.get_snapshot("file:///m.rs").unwrap().comments().len(),
            1,
            "merged mode combines adjacent comments"
        );
        store.reextract_all(MergeLineComments::Disabled);
        assert_eq!(
            store.get_snapshot("file:///m.rs").unwrap().comments().len(),
            2,
            "reextract_all splits adjacent comments when disabled"
        );
    }

    #[test]
    fn ignores_stale_sync_versions_including_oversized() {
        let store = DocStore::new();
        store.sync(
            sync_params("file:///v.rs", 2, "rust", "// version two\nfn f() {}\n"),
            1024,
        );
        // Stale normal version must not overwrite v2.
        store.sync(
            sync_params("file:///v.rs", 1, "rust", "// version one\nfn f() {}\n"),
            1024,
        );
        assert_eq!(
            store.get_snapshot("file:///v.rs").unwrap().version(),
            2,
            "stale version 1 must not clobber version 2"
        );
        assert_eq!(
            store.get_snapshot("file:///v.rs").unwrap().comments()[0].clean_text,
            "version two",
            "version 2 contents preserved"
        );

        // Stale oversized version must not evict v2.
        let big = "x".repeat(2048);
        let outcome = store.sync(sync_params("file:///v.rs", 1, "rust", &big), 1024);
        assert_eq!(
            outcome,
            SyncOutcome::SkippedTooLarge,
            "oversized doc still reports SkippedTooLarge"
        );
        assert!(
            store.contains("file:///v.rs"),
            "stale oversized version must not evict newer v2"
        );

        // Newer oversized version DOES evict v2.
        let outcome_new = store.sync(sync_params("file:///v.rs", 3, "rust", &big), 1024);
        assert_eq!(outcome_new, SyncOutcome::SkippedTooLarge, "v3 skipped");
        assert!(
            !store.contains("file:///v.rs"),
            "newer oversized v3 evicts v2"
        );
    }

    #[test]
    fn reextract_all_epoch_blocks_stale_rollback_while_keeping_language_change() {
        let store = DocStore::new();
        let src = "// first\n// second\nfn main() {}\n";
        store.sync_with_options(
            sync_params("file:///m.rs", 1, "rust", src),
            1024 * 1024,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            store.get_snapshot("file:///m.rs").unwrap().comments().len(),
            1,
            "merged into 1 block initially"
        );

        store.reextract_all(MergeLineComments::Disabled);
        assert_eq!(
            store.get_snapshot("file:///m.rs").unwrap().comments().len(),
            2,
            "reextract_all splits adjacent comments"
        );

        // Same-version language change still updates language_id while preserving Disabled mode
        // when we verify current snapshot via sync_with_options.
        store.sync_with_options(
            sync_params("file:///m.rs", 1, "c", src),
            1024 * 1024,
            MergeLineComments::Disabled,
        );
        let snap = store.get_snapshot("file:///m.rs").unwrap();
        assert_eq!(snap.language_id(), "c", "same-version languageId updated");
        assert_eq!(
            snap.comments().len(),
            2,
            "merge_adjacent stays disabled after languageId update"
        );
    }
}
