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
    #[expect(
        clippy::rc_buffer,
        reason = "moves owned String from params without a full-file memcpy"
    )]
    text: Arc<String>,
    line_index: Arc<LineIndex>,
    comments: Arc<[CommentBlock]>,
    strings: Arc<[StringSpan]>,
}

/// Cheap `Arc`-backed immutable snapshot of a synchronized document.
#[derive(Debug, Clone)]
pub struct DocumentSnapshot {
    inner: Arc<DocumentEntry>,
}

impl DocumentSnapshot {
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
        self.inner.text.as_str()
    }

    /// Total number of lines in the document (always at least 1).
    pub fn line_count(&self) -> u32 {
        u32::try_from(self.inner.line_index.line_count()).unwrap_or(u32::MAX)
    }

    /// Return `true` if there is any non-whitespace code before `start_utf16` on `line`.
    ///
    /// A leading UTF-8 BOM (`\u{FEFF}`) on line 0 is ignored.
    pub fn has_code_before(&self, line: u32, start_utf16: u32) -> bool {
        let Some(line_bytes) = self.inner.line_index.line_byte_range(line) else {
            return false;
        };
        let col_offset = self.inner.line_index.position_to_offset(Position {
            line,
            character: start_utf16,
        });
        let end = col_offset.clamp(line_bytes.start, line_bytes.end);
        let mut before = self.inner.text.get(line_bytes.start..end).unwrap_or("");
        if line == 0 {
            before = before.strip_prefix('\u{FEFF}').unwrap_or(before);
        }
        before.chars().any(|ch| !ch.is_whitespace())
    }

    /// Precomputed UTF-16 line index for this document.
    pub fn line_index(&self) -> &LineIndex {
        &self.inner.line_index
    }

    /// Extracted and merged comment blocks in document order.
    pub fn comments(&self) -> &[CommentBlock] {
        &self.inner.comments
    }

    /// Find the comment block containing `pos` in O(log N) time.
    pub fn comment_at(&self, pos: Position) -> Option<&CommentBlock> {
        let idx = self
            .inner
            .comments
            .partition_point(|block| compare_pos(block.range.end, pos).is_lt());
        let block = self.inner.comments.get(idx)?;
        range_contains_inclusive(block.range, pos).then_some(block)
    }

    /// Find the string literal containing `pos` in O(log N) time.
    pub fn string_at(&self, pos: Position) -> Option<&StringSpan> {
        let idx = self
            .inner
            .strings
            .partition_point(|span| compare_pos(span.range.end, pos).is_lt());
        let span = self.inner.strings.get(idx)?;
        range_contains_inclusive(span.range, pos).then_some(span)
    }

    /// Return all comment blocks overlapping `range`, expanded by `buffer_lines`,
    /// in O(log N) time with zero allocations.
    ///
    /// Returns an empty slice if `range` is inverted (`range.start.line > range.end.line`).
    pub fn comments_in_range(&self, range: Range, buffer_lines: u32) -> &[CommentBlock] {
        if range.start.line > range.end.line || self.inner.comments.is_empty() {
            return &[];
        }
        let lo = range.start.line.saturating_sub(buffer_lines);
        let hi = range.end.line.saturating_add(buffer_lines);
        let start_idx = self.inner.comments.partition_point(|b| b.end_line < lo);
        let end_idx = self.inner.comments.partition_point(|b| b.start_line <= hi);
        self.inner.comments.get(start_idx..end_idx).unwrap_or(&[])
    }

    /// Return all comment blocks overlapping any of `ranges`, expanded by `buffer_lines`.
    ///
    /// Overlapping input ranges are merged and deduplicated, and results preserve
    /// document order in O(M log M + log N + K) time.
    pub fn comments_in_ranges(&self, ranges: &[Range], buffer_lines: u32) -> Vec<&CommentBlock> {
        if ranges.is_empty() || self.inner.comments.is_empty() {
            return Vec::new();
        }
        let mut expanded: Vec<(u32, u32)> = ranges
            .iter()
            .filter(|r| r.start.line <= r.end.line)
            .map(|r| {
                let start = r.start.line.saturating_sub(buffer_lines);
                let end = r.end.line.saturating_add(buffer_lines);
                (start, end)
            })
            .collect();
        if expanded.is_empty() {
            return Vec::new();
        }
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
                    out.push(block);
                }
                idx += 1;
            }
            prev_end = idx;
        }
        out
    }

    /// Slice document text using a UTF-16 `Range`.
    pub fn slice_range(&self, range: Range) -> Result<&str, ExtractError> {
        self.inner.line_index.slice_range(&self.inner.text, range)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncPolicy {
    IgnoreStaleVersion,
    ReplaceAnyVersion,
}

const fn pack_merge_state(epoch: u64, mode: MergeLineComments) -> u64 {
    let mode_bit = match mode {
        MergeLineComments::Enabled => 1,
        MergeLineComments::Disabled => 0,
    };
    (epoch << 1) | mode_bit
}

const fn unpack_merge_state(packed: u64) -> (u64, MergeLineComments) {
    let mode = if packed & 1 == 1 {
        MergeLineComments::Enabled
    } else {
        MergeLineComments::Disabled
    };
    (packed >> 1, mode)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemergeMode {
    CatchUpInserted,
    ReplaceStaleSameVersion,
}

/// Concurrent in-memory store holding pre-extracted snapshots for open documents.
///
/// Pre-extracting `Arc<[CommentBlock]>` and `Arc<[StringSpan]>` avoids sharing or
/// locking a `tree-sitter::Tree` across threads while keeping hover and viewport
/// lookups lock-free and O(log N).
#[derive(Debug)]
pub struct DocStore {
    docs: DashMap<Arc<str>, Arc<DocumentEntry>>,
    merge_state: AtomicU64,
}

impl Default for DocStore {
    fn default() -> Self {
        Self {
            docs: DashMap::new(),
            merge_state: AtomicU64::new(pack_merge_state(0, MergeLineComments::Enabled)),
        }
    }
}

impl DocStore {
    /// Create an empty document store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Synchronize a document snapshot, skipping parsing if it exceeds `max_file_size_bytes`.
    ///
    /// If the exact `(uri, version, language_id, merge_adjacent, text)` is already cached,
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
        self.sync_inner(
            params,
            max_file_size_bytes,
            merge_adjacent,
            SyncPolicy::IgnoreStaleVersion,
        )
    }

    /// Replace a document snapshot regardless of version ordering (for `didOpen` re-opens
    /// where the client may reset the document version).
    pub fn replace_with_options(
        &self,
        params: DocSyncParams,
        max_file_size_bytes: usize,
        merge_adjacent: MergeLineComments,
    ) -> SyncOutcome {
        self.sync_inner(
            params,
            max_file_size_bytes,
            merge_adjacent,
            SyncPolicy::ReplaceAnyVersion,
        )
    }

    /// Evict `uri` if its currently cached version is not newer than `version`.
    pub fn evict_if_not_newer(&self, uri: &str, version: i32) {
        self.docs
            .remove_if(uri, |_, existing| version >= existing.version);
    }

    fn sync_inner(
        &self,
        params: DocSyncParams,
        max_file_size_bytes: usize,
        merge_adjacent: MergeLineComments,
        policy: SyncPolicy,
    ) -> SyncOutcome {
        if params.text.len() > max_file_size_bytes {
            match policy {
                SyncPolicy::IgnoreStaleVersion => {
                    self.evict_if_not_newer(&params.uri, params.version);
                }
                SyncPolicy::ReplaceAnyVersion => {
                    self.docs.remove(params.uri.as_str());
                }
            }
            return SyncOutcome::SkippedTooLarge;
        }

        if let Some(existing) = self.docs.get(params.uri.as_str()) {
            if policy == SyncPolicy::IgnoreStaleVersion && params.version < existing.version {
                return SyncOutcome::Synced;
            }
            if existing.version == params.version
                && existing.language_id.as_ref() == params.language_id
                && existing.merge_adjacent == merge_adjacent
                && existing.text.as_str() == params.text
            {
                return SyncOutcome::Synced;
            }
        }

        let (merge_epoch, _) = unpack_merge_state(self.merge_state.load(AtomicOrdering::Acquire));
        let version = params.version;
        let uri_arc: Arc<str> = Arc::from(params.uri.as_str());
        let language_id: Arc<str> = Arc::from(params.language_id);
        let text = Arc::new(params.text);
        let line_index = Arc::new(LineIndex::new(&text));
        let extracted = extract_spans(&uri_arc, &language_id, &text, &line_index);
        let comments: Arc<[CommentBlock]> =
            merge_comments_with_options(extracted.comments, &text, &line_index, merge_adjacent)
                .into();

        let entry = Arc::new(DocumentEntry {
            uri: Arc::clone(&uri_arc),
            version,
            language_id,
            merge_adjacent,
            merge_epoch,
            text,
            line_index,
            comments,
            strings: extracted.strings.into(),
        });

        self.insert_and_reconcile(uri_arc, &entry, policy, merge_epoch);
        SyncOutcome::Synced
    }

    fn insert_and_reconcile(
        &self,
        uri_key: Arc<str>,
        entry: &Arc<DocumentEntry>,
        policy: SyncPolicy,
        merge_epoch: u64,
    ) {
        let version = entry.version;
        let mut inserted = true;
        let mut stale_epoch_fallback: Option<(u64, MergeLineComments)> = None;
        self.docs
            .entry(uri_key)
            .and_modify(|current| {
                let should_replace = match policy {
                    SyncPolicy::IgnoreStaleVersion => {
                        version > current.version
                            || (version == current.version
                                && entry.merge_epoch >= current.merge_epoch)
                    }
                    SyncPolicy::ReplaceAnyVersion => {
                        version != current.version || entry.merge_epoch >= current.merge_epoch
                    }
                };
                if should_replace {
                    *current = Arc::clone(entry);
                } else if version == current.version
                    && (entry.language_id != current.language_id
                        || entry.text.as_str() != current.text.as_str())
                {
                    inserted = false;
                    stale_epoch_fallback = Some((current.merge_epoch, current.merge_adjacent));
                } else {
                    inserted = false;
                }
            })
            .or_insert_with(|| Arc::clone(entry));

        let (latest_epoch, latest_mode) =
            unpack_merge_state(self.merge_state.load(AtomicOrdering::Acquire));
        let target = if let Some((fallback_epoch, fallback_mode)) = stale_epoch_fallback {
            if latest_epoch > fallback_epoch {
                Some((
                    latest_epoch,
                    latest_mode,
                    RemergeMode::ReplaceStaleSameVersion,
                ))
            } else {
                Some((
                    fallback_epoch,
                    fallback_mode,
                    RemergeMode::ReplaceStaleSameVersion,
                ))
            }
        } else if inserted && latest_epoch > merge_epoch {
            Some((latest_epoch, latest_mode, RemergeMode::CatchUpInserted))
        } else {
            None
        };

        if let Some((target_epoch, target_mode, mode)) = target {
            self.apply_remerged_entry(entry, target_epoch, target_mode, mode);
        }
    }

    fn apply_remerged_entry(
        &self,
        entry: &Arc<DocumentEntry>,
        mut target_epoch: u64,
        mut target_mode: MergeLineComments,
        mode: RemergeMode,
    ) {
        let version = entry.version;
        loop {
            let re_extracted = extract_spans(
                &entry.uri,
                &entry.language_id,
                &entry.text,
                &entry.line_index,
            );
            let remerged: Arc<[CommentBlock]> = merge_comments_with_options(
                re_extracted.comments,
                &entry.text,
                &entry.line_index,
                target_mode,
            )
            .into();
            let updated = Arc::new(DocumentEntry {
                uri: Arc::clone(&entry.uri),
                version,
                language_id: Arc::clone(&entry.language_id),
                merge_adjacent: target_mode,
                merge_epoch: target_epoch,
                text: Arc::clone(&entry.text),
                line_index: Arc::clone(&entry.line_index),
                comments: remerged,
                strings: Arc::clone(&entry.strings),
            });
            let mut retry_newer = false;
            self.docs.alter(entry.uri.as_ref(), |_, latest| {
                let text_differs = latest.language_id != entry.language_id
                    || latest.text.as_str() != entry.text.as_str();
                let can_apply = match mode {
                    RemergeMode::ReplaceStaleSameVersion => {
                        if latest.version == version
                            && latest.merge_epoch > target_epoch
                            && text_differs
                        {
                            retry_newer = true;
                            false
                        } else {
                            latest.version == version
                                && (latest.merge_epoch < target_epoch
                                    || (latest.merge_epoch == target_epoch && text_differs))
                        }
                    }
                    RemergeMode::CatchUpInserted => {
                        latest.version == version
                            && latest.merge_epoch < target_epoch
                            && !text_differs
                    }
                };
                if can_apply { updated } else { latest }
            });
            if !retry_newer {
                break;
            }
            let (next_epoch, next_mode) =
                unpack_merge_state(self.merge_state.load(AtomicOrdering::Acquire));
            if next_epoch <= target_epoch {
                break;
            }
            target_epoch = next_epoch;
            target_mode = next_mode;
        }
    }

    /// Re-extract comments for every synced document whose `merge_adjacent` mode or epoch lags behind.
    pub fn reextract_all(&self, merge_adjacent: MergeLineComments) {
        let mut current = self.merge_state.load(AtomicOrdering::Acquire);
        let new_epoch = loop {
            let (epoch, _) = unpack_merge_state(current);
            let next_epoch = epoch.saturating_add(1);
            let next_packed = pack_merge_state(next_epoch, merge_adjacent);
            match self.merge_state.compare_exchange_weak(
                current,
                next_packed,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => break next_epoch,
                Err(observed) => current = observed,
            }
        };
        self.reextract_all_with_epoch(merge_adjacent, new_epoch);
    }

    fn reextract_all_with_epoch(&self, merge_adjacent: MergeLineComments, new_epoch: u64) {
        let docs_to_update: Vec<Arc<DocumentEntry>> = self
            .docs
            .iter()
            .filter_map(|entry| {
                let doc = entry.value();
                (doc.merge_epoch < new_epoch).then(|| Arc::clone(doc))
            })
            .collect();

        for doc in docs_to_update {
            let updated = if doc.merge_adjacent == merge_adjacent {
                Arc::new(DocumentEntry {
                    uri: Arc::clone(&doc.uri),
                    version: doc.version,
                    language_id: Arc::clone(&doc.language_id),
                    merge_adjacent,
                    merge_epoch: new_epoch,
                    text: Arc::clone(&doc.text),
                    line_index: Arc::clone(&doc.line_index),
                    comments: Arc::clone(&doc.comments),
                    strings: Arc::clone(&doc.strings),
                })
            } else {
                let extracted =
                    extract_spans(&doc.uri, &doc.language_id, &doc.text, &doc.line_index);
                let comments: Arc<[CommentBlock]> = merge_comments_with_options(
                    extracted.comments,
                    &doc.text,
                    &doc.line_index,
                    merge_adjacent,
                )
                .into();
                Arc::new(DocumentEntry {
                    uri: Arc::clone(&doc.uri),
                    version: doc.version,
                    language_id: Arc::clone(&doc.language_id),
                    merge_adjacent,
                    merge_epoch: new_epoch,
                    text: Arc::clone(&doc.text),
                    line_index: Arc::clone(&doc.line_index),
                    comments,
                    strings: Arc::clone(&doc.strings),
                })
            };
            // Only replace if no newer document version or merge epoch raced ahead during re-extraction.
            self.docs.alter(doc.uri.as_ref(), |_, current| {
                if current.version == doc.version
                    && current.language_id == doc.language_id
                    && current.text.as_str() == doc.text.as_str()
                    && current.merge_epoch < new_epoch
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
        Ok(self.get_snapshot(uri)?.comment_at(pos).cloned())
    }

    /// Return the string literal containing `pos` inside `uri`.
    pub fn string_at(&self, uri: &str, pos: Position) -> Result<Option<StringSpan>, ExtractError> {
        Ok(self.get_snapshot(uri)?.string_at(pos).cloned())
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
            .comments_in_ranges(ranges, buffer_lines)
            .into_iter()
            .cloned()
            .collect())
    }

    /// Slice text from `uri` for the given UTF-16 `range`.
    pub fn slice_range(&self, uri: &str, range: Range) -> Result<String, ExtractError> {
        self.get_snapshot(uri)?
            .slice_range(range)
            .map(str::to_owned)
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
    a.cmp(&b)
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

    #[test]
    fn same_version_modified_text_re_parses_instead_of_fast_path_skip() {
        let store = DocStore::new();
        store.sync(
            sync_params("file:///same.rs", 1, "rust", "// old text\n"),
            1024 * 1024,
        );
        store.sync(
            sync_params("file:///same.rs", 1, "rust", "// new text\n"),
            1024 * 1024,
        );
        let snap = store.get_snapshot("file:///same.rs").expect("snapshot");
        assert_eq!(
            snap.comments()[0].clean_text,
            "new text",
            "same-version edit with changed text must re-parse"
        );
    }

    #[test]
    fn replace_with_options_allows_reset_version_and_evict_if_not_newer() {
        let store = DocStore::new();
        store.sync(
            sync_params("file:///reopen.rs", 5, "rust", "// v5\n"),
            1024 * 1024,
        );
        store.replace_with_options(
            sync_params("file:///reopen.rs", 1, "rust", "// reopened v1\n"),
            1024 * 1024,
            MergeLineComments::Enabled,
        );
        let snap = store.get_snapshot("file:///reopen.rs").expect("snapshot");
        assert_eq!(snap.version(), 1, "replace_with_options resets version");
        assert_eq!(
            snap.comments()[0].clean_text,
            "reopened v1",
            "replaced content stored"
        );

        // Older version does not evict v1; wait: v0 < v1 stays, v1 evicts v1.
        store.evict_if_not_newer("file:///reopen.rs", 0);
        assert!(
            store.contains("file:///reopen.rs"),
            "older version must not evict v1"
        );
        store.evict_if_not_newer("file:///reopen.rs", 1);
        assert!(
            !store.contains("file:///reopen.rs"),
            "equal version evicts v1"
        );
    }

    #[test]
    fn deterministic_reextract_epoch_and_sync_race_tests() {
        let store = DocStore::new();
        let src = "// first\n// second\nfn main() {}\n";
        store.sync_with_options(
            sync_params("file:///race.rs", 1, "rust", src),
            1024 * 1024,
            MergeLineComments::Enabled,
        );

        // Overlapping reextract_all: newer epoch 2 (Enabled) lands first; stale epoch 1 (Disabled) must not roll back.
        store.merge_state.store(
            pack_merge_state(2, MergeLineComments::Enabled),
            AtomicOrdering::Release,
        );
        store.reextract_all_with_epoch(MergeLineComments::Enabled, 2);
        store.reextract_all_with_epoch(MergeLineComments::Disabled, 1);
        let snap = store.get_snapshot("file:///race.rs").expect("snapshot");
        assert_eq!(
            snap.comments().len(),
            1,
            "older reextract_all epoch 1 must not roll back newer epoch 2"
        );
        assert_eq!(snap.inner.merge_epoch, 2, "epoch remains at 2");

        // Deterministic sync vs reextract_all race:
        // Simulate a sync that observed stale epoch 0 (Enabled) and inserts after
        // reextract_all(Disabled) already advanced merge_state to epoch 3.
        store.reextract_all(MergeLineComments::Disabled);
        let stale_uri = "file:///race.rs";
        let text = Arc::new(src.to_owned());
        let line_index = Arc::new(LineIndex::new(&text));
        let extracted = extract_spans(stale_uri, "c", &text, &line_index);
        let comments = merge_comments_with_options(
            extracted.comments,
            &text,
            &line_index,
            MergeLineComments::Enabled,
        );
        let stale_entry = Arc::new(DocumentEntry {
            uri: Arc::from(stale_uri),
            version: 2,
            language_id: Arc::from("c"),
            merge_adjacent: MergeLineComments::Enabled,
            merge_epoch: 0,
            text,
            line_index,
            comments: comments.into(),
            strings: extracted.strings.into(),
        });
        store.insert_and_reconcile(
            Arc::from(stale_uri),
            &stale_entry,
            SyncPolicy::IgnoreStaleVersion,
            0,
        );
        let after = store.get_snapshot(stale_uri).expect("snapshot");
        assert_eq!(after.language_id(), "c", "language updated");
        assert_eq!(
            after.comments().len(),
            2,
            "raced sync must re-merge with latest merge_state Disabled mode"
        );
        assert_eq!(
            after.inner.merge_epoch, 3,
            "snapshot stamped with latest merge_epoch 3"
        );

        // Same-version stale-epoch sync with changed text adopts current epoch's merge mode.
        let new_src = "// alpha\n// beta\nfn g() {}\n";
        let new_text = Arc::new(new_src.to_owned());
        let new_idx = Arc::new(LineIndex::new(&new_text));
        let new_spans = extract_spans(stale_uri, "rust", &new_text, &new_idx);
        let new_comments = merge_comments_with_options(
            new_spans.comments,
            &new_text,
            &new_idx,
            MergeLineComments::Enabled,
        );
        let same_ver_stale = Arc::new(DocumentEntry {
            uri: Arc::from(stale_uri),
            version: 2,
            language_id: Arc::from("rust"),
            merge_adjacent: MergeLineComments::Enabled,
            merge_epoch: 0,
            text: new_text,
            line_index: new_idx,
            comments: new_comments.into(),
            strings: new_spans.strings.into(),
        });
        store.insert_and_reconcile(
            Arc::from(stale_uri),
            &same_ver_stale,
            SyncPolicy::IgnoreStaleVersion,
            0,
        );
        let after_same_ver = store.get_snapshot(stale_uri).expect("snapshot");
        assert_eq!(after_same_ver.text(), new_src, "updated text kept");
        assert_eq!(
            after_same_ver.comments().len(),
            2,
            "same-version stale-epoch fallback keeps Disabled mode"
        );
        assert_eq!(
            after_same_ver.inner.merge_epoch, 3,
            "same-version stale-epoch fallback keeps epoch 3"
        );
    }

    #[test]
    fn same_version_stale_edit_applies_after_epoch_advance() {
        let store = DocStore::new();
        let uri = "file:///epoch_advance.rs";
        store.sync(
            sync_params(uri, 2, "rust", "// a\n// b\nfn f() {}\n"),
            1024 * 1024,
        );
        store.reextract_all(MergeLineComments::Disabled);
        store.reextract_all(MergeLineComments::Enabled);

        let newer_src = "// one\n// two\nfn h() {}\n";
        let newer_text = Arc::new(newer_src.to_owned());
        let newer_idx = Arc::new(LineIndex::new(&newer_text));
        let newer_spans = extract_spans(uri, "rust", &newer_text, &newer_idx);
        let newer_comments = merge_comments_with_options(
            newer_spans.comments,
            &newer_text,
            &newer_idx,
            MergeLineComments::Enabled,
        );
        let stale_entry_ep2 = Arc::new(DocumentEntry {
            uri: Arc::from(uri),
            version: 2,
            language_id: Arc::from("rust"),
            merge_adjacent: MergeLineComments::Enabled,
            merge_epoch: 0,
            text: Arc::clone(&newer_text),
            line_index: Arc::clone(&newer_idx),
            comments: newer_comments.into(),
            strings: newer_spans.strings.into(),
        });
        store.apply_remerged_entry(
            &stale_entry_ep2,
            2,
            MergeLineComments::Enabled,
            RemergeMode::ReplaceStaleSameVersion,
        );
        let after = store.get_snapshot(uri).expect("snapshot");
        assert_eq!(
            after.text(),
            newer_src,
            "same-version edit must apply after epoch advances from 1 to 2"
        );
        assert_eq!(after.inner.merge_epoch, 2, "snapshot must carry epoch 2");
    }

    #[test]
    fn comments_in_range_and_has_code_before_with_bom() {
        let src = "\u{FEFF}  /* a */ /* b */\n// c\nlet x = 1; // d\n";
        let store = DocStore::new();
        store.sync(sync_params("file:///bom.rs", 1, "rust", src), 1024 * 1024);
        let snap = store.get_snapshot("file:///bom.rs").expect("snapshot");

        assert_eq!(snap.line_count(), 4, "4 lines including trailing newline");
        assert!(
            !snap.has_code_before(0, 3),
            "leading BOM and spaces on line 0 are not code"
        );
        assert!(
            snap.has_code_before(2, 11),
            "statement before trailing comment counts as code"
        );

        let same_line = snap.comments_in_range(
            Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 10,
                },
            },
            0,
        );
        assert_eq!(
            same_line.len(),
            2,
            "both adjacent same-line block comments returned"
        );

        let inverted = snap.comments_in_range(
            Range {
                start: Position {
                    line: 2,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 0,
                },
            },
            0,
        );
        assert!(inverted.is_empty(), "inverted range returns empty slice");
    }

    #[test]
    fn reextract_all_reuses_strings_arc_and_contains_tracks_lifecycle() {
        let store = DocStore::new();
        let uri = "file:///reuse_strings.rs";
        let src = "// first line\n// second line\nlet msg = \"Connection failed\";\n";
        assert!(!store.contains(uri), "unopened URI must not be contained");

        store.sync(sync_params(uri, 1, "rust", src), 1024 * 1024);
        assert!(store.contains(uri), "synced URI must be contained");

        let snap_before = store.get_snapshot(uri).expect("snapshot before");
        assert_eq!(snap_before.comments().len(), 1, "adjacent comments merged");
        let strings_before = Arc::clone(&snap_before.inner.strings);

        store.reextract_all(MergeLineComments::Disabled);
        let snap_after = store.get_snapshot(uri).expect("snapshot after");
        assert_eq!(
            snap_after.comments().len(),
            2,
            "disabling merge splits comments"
        );
        assert!(
            Arc::ptr_eq(&strings_before, &snap_after.inner.strings),
            "reextract_all must reuse existing strings Arc without reallocation"
        );

        store.close(uri);
        assert!(!store.contains(uri), "closed URI must not be contained");
    }
}
