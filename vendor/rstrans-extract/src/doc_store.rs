//! Thread-safe document store caching parsed comments and string spans per `(uri, version)`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use dashmap::DashMap;
use rstrans_protocol::types::{DocSyncParams, Position, Range};

use crate::lexer_fallback::extract_with_fallback;
use crate::line_index::LineIndex;
use crate::merge::{CommentBlock, MergeLineComments, StringSpan, merge_comments_with_options};
use crate::ts_parser::{TsLanguage, extract_with_tree_sitter};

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

impl DocumentEntry {
    fn with_merge_state(&self, target_mode: MergeLineComments, target_epoch: u64) -> Arc<Self> {
        let comments = if self.merge_adjacent == target_mode {
            Arc::clone(&self.comments)
        } else {
            let extracted =
                extract_spans(&self.uri, &self.language_id, &self.text, &self.line_index);
            merge_comments_with_options(
                extracted.comments,
                &self.text,
                &self.line_index,
                target_mode,
            )
            .into()
        };
        Arc::new(Self {
            uri: Arc::clone(&self.uri),
            version: self.version,
            language_id: Arc::clone(&self.language_id),
            merge_adjacent: target_mode,
            merge_epoch: target_epoch,
            text: Arc::clone(&self.text),
            line_index: Arc::clone(&self.line_index),
            comments,
            strings: Arc::clone(&self.strings),
        })
    }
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
            .partition_point(|block| block.range.end < pos);
        let block = self.inner.comments.get(idx)?;
        range_contains_inclusive(block.range, pos).then_some(block)
    }

    /// Find the string literal containing `pos` in O(log N) time.
    pub fn string_at(&self, pos: Position) -> Option<&StringSpan> {
        let idx = self
            .inner
            .strings
            .partition_point(|span| span.range.end < pos);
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
        let start_idx = self
            .inner
            .comments
            .partition_point(|b| b.range.end.line < lo);
        let end_idx = self
            .inner
            .comments
            .partition_point(|b| b.range.start.line <= hi);
        self.inner.comments.get(start_idx..end_idx).unwrap_or(&[])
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

    /// Synchronize a document snapshot with explicit adjacent-line-comment merge control,
    /// skipping parsing if it exceeds `max_file_size_bytes`.
    ///
    /// If the exact `(uri, version, language_id, merge_adjacent, text)` is already cached,
    /// the existing extraction is reused without re-parsing. Older versions are ignored.
    pub fn sync_with_options(
        &self,
        params: DocSyncParams,
        max_file_size_bytes: usize,
        merge_adjacent: MergeLineComments,
    ) {
        self.sync_inner(
            params,
            max_file_size_bytes,
            merge_adjacent,
            SyncPolicy::IgnoreStaleVersion,
        );
    }

    /// Replace a document snapshot regardless of version ordering (for `didOpen` re-opens
    /// where the client may reset the document version).
    pub fn replace_with_options(
        &self,
        params: DocSyncParams,
        max_file_size_bytes: usize,
        merge_adjacent: MergeLineComments,
    ) {
        self.sync_inner(
            params,
            max_file_size_bytes,
            merge_adjacent,
            SyncPolicy::ReplaceAnyVersion,
        );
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
    ) {
        if params.text.len() > max_file_size_bytes {
            match policy {
                SyncPolicy::IgnoreStaleVersion => {
                    self.evict_if_not_newer(&params.uri, params.version);
                }
                SyncPolicy::ReplaceAnyVersion => {
                    self.docs.remove(params.uri.as_str());
                }
            }
            return;
        }

        if let Some(existing) = self.docs.get(params.uri.as_str()) {
            if policy == SyncPolicy::IgnoreStaleVersion && params.version < existing.version {
                return;
            }
            if existing.version == params.version
                && existing.language_id.as_ref() == params.language_id
                && existing.merge_adjacent == merge_adjacent
                && existing.text.as_str() == params.text
            {
                return;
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
        mut mode: RemergeMode,
    ) {
        let version = entry.version;
        loop {
            let updated = entry.with_merge_state(target_mode, target_epoch);
            let mut retry_newer = false;
            let mut applied = false;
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
                if can_apply {
                    applied = true;
                    updated
                } else {
                    latest
                }
            });
            if !retry_newer && !applied {
                break;
            }
            let (next_epoch, next_mode) =
                unpack_merge_state(self.merge_state.load(AtomicOrdering::Acquire));
            if next_epoch <= target_epoch {
                break;
            }
            if applied {
                mode = RemergeMode::CatchUpInserted;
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
            let updated = doc.with_merge_state(merge_adjacent, new_epoch);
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

    /// Obtain a cheap `Arc`-cloned snapshot for `uri`.
    pub fn snapshot(&self, uri: &str) -> Option<DocumentSnapshot> {
        let entry = self.docs.get(uri)?;
        Some(DocumentSnapshot {
            inner: Arc::clone(entry.value()),
        })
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

fn range_contains_inclusive(range: Range, pos: Position) -> bool {
    range.start <= pos && pos <= range.end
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

    fn sync_enabled(store: &DocStore, params: DocSyncParams, max_file_size_bytes: usize) {
        store.sync_with_options(params, max_file_size_bytes, MergeLineComments::Enabled);
    }

    #[test]
    fn sync_skips_oversized_documents_and_supports_close() {
        let store = DocStore::new();
        let big = "a".repeat(2_097_153);
        sync_enabled(
            &store,
            sync_params("file:///big.rs", 1, "rust", &big),
            2_097_152,
        );
        assert!(!store.contains("file:///big.rs"), "skipped doc not stored");

        sync_enabled(
            &store,
            sync_params("file:///ok.rs", 1, "rust", "// hello world\nfn main() {}\n"),
            2_097_152,
        );
        assert!(store.contains("file:///ok.rs"), "normal doc synced");

        store.close("file:///ok.rs");
        assert!(!store.contains("file:///ok.rs"), "doc removed after close");
        assert!(
            store.snapshot("file:///ok.rs").is_none(),
            "closed doc returns None"
        );
    }

    #[test]
    fn comment_and_string_lookups_work() {
        let src = "// first comment\nlet msg = \"hello world\";\n";
        let store = DocStore::new();
        sync_enabled(
            &store,
            sync_params("file:///a.rs", 1, "rust", src),
            1024 * 1024,
        );
        let snap = store.snapshot("file:///a.rs").expect("snapshot");

        let comment = snap
            .comment_at(Position {
                line: 0,
                character: 5,
            })
            .expect("expected comment at line 0");
        assert_eq!(comment.clean_text, "first comment", "matched comment text");

        let string = snap
            .string_at(Position {
                line: 1,
                character: 12,
            })
            .expect("expected string at line 1");
        assert_eq!(string.content, "hello world", "matched string content");

        assert!(
            snap.comment_at(Position {
                line: 1,
                character: 2,
            })
            .is_none(),
            "no comment on code token"
        );
    }

    #[test]
    fn comments_in_range_applies_buffer_and_finds_spanning_multiline_blocks() {
        let mut lines = Vec::new();
        for i in 0..40_u32 {
            lines.push(format!("// comment {i}"));
            lines.push(format!("let v{i} = {i};"));
        }
        let src = lines.join("\n");
        let store = DocStore::new();
        sync_enabled(
            &store,
            sync_params("file:///many.rs", 1, "rust", &src),
            1024 * 1024,
        );
        let snap = store.snapshot("file:///many.rs").expect("snapshot");

        let found = snap.comments_in_range(
            Range {
                start: Position {
                    line: 20,
                    character: 0,
                },
                end: Position {
                    line: 26,
                    character: 0,
                },
            },
            4,
        );
        // Expanded range covers lines 16..=30 -> comments on even lines 16..=30
        assert_eq!(found.len(), 8, "buffered comments in range");
        assert_eq!(found[0].range.start.line, 16, "starts at lower buffer edge");
        assert_eq!(found[7].range.start.line, 30, "ends at upper buffer edge");

        let mut block_lines: Vec<String> = (0..5_u32).map(|i| format!("let a{i} = {i};")).collect();
        block_lines.push("/* start of long block".to_owned());
        for i in 6..20_u32 {
            block_lines.push(format!(" * middle line {i}"));
        }
        block_lines.push(" * end of long block */".to_owned());
        for i in 21..30_u32 {
            block_lines.push(format!("let b{i} = {i};"));
        }
        let block_src = block_lines.join("\n");
        sync_enabled(
            &store,
            sync_params("file:///block.rs", 1, "rust", &block_src),
            1024 * 1024,
        );
        let block_snap = store.snapshot("file:///block.rs").expect("snapshot");
        let spanning = block_snap.comments_in_range(
            Range {
                start: Position {
                    line: 15,
                    character: 0,
                },
                end: Position {
                    line: 25,
                    character: 0,
                },
            },
            0,
        );
        assert_eq!(spanning.len(), 1, "spanning block comment must be found");
        assert_eq!(spanning[0].range.start.line, 5, "block starts on line 5");
        assert_eq!(spanning[0].range.end.line, 20, "block ends on line 20");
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
            store.snapshot("file:///m.rs").unwrap().comments().len(),
            1,
            "merged mode combines adjacent comments"
        );
        store.reextract_all(MergeLineComments::Disabled);
        assert_eq!(
            store.snapshot("file:///m.rs").unwrap().comments().len(),
            2,
            "reextract_all splits adjacent comments when disabled"
        );
    }

    #[test]
    fn ignores_stale_sync_versions_including_oversized() {
        let store = DocStore::new();
        sync_enabled(
            &store,
            sync_params("file:///v.rs", 2, "rust", "// version two\nfn f() {}\n"),
            1024,
        );
        // Stale normal version must not overwrite v2.
        sync_enabled(
            &store,
            sync_params("file:///v.rs", 1, "rust", "// version one\nfn f() {}\n"),
            1024,
        );
        assert_eq!(
            store.snapshot("file:///v.rs").unwrap().version(),
            2,
            "stale version 1 must not clobber version 2"
        );
        assert_eq!(
            store.snapshot("file:///v.rs").unwrap().comments()[0].clean_text,
            "version two",
            "version 2 contents preserved"
        );

        // Stale oversized version must not evict v2.
        let big = "x".repeat(2048);
        sync_enabled(&store, sync_params("file:///v.rs", 1, "rust", &big), 1024);
        assert!(
            store.contains("file:///v.rs"),
            "stale oversized version must not evict newer v2"
        );

        // Newer oversized version DOES evict v2.
        sync_enabled(&store, sync_params("file:///v.rs", 3, "rust", &big), 1024);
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
            store.snapshot("file:///m.rs").unwrap().comments().len(),
            1,
            "merged into 1 block initially"
        );

        store.reextract_all(MergeLineComments::Disabled);
        assert_eq!(
            store.snapshot("file:///m.rs").unwrap().comments().len(),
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
        let snap = store.snapshot("file:///m.rs").unwrap();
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
        sync_enabled(
            &store,
            sync_params("file:///same.rs", 1, "rust", "// old text\n"),
            1024 * 1024,
        );
        sync_enabled(
            &store,
            sync_params("file:///same.rs", 1, "rust", "// new text\n"),
            1024 * 1024,
        );
        let snap = store.snapshot("file:///same.rs").expect("snapshot");
        assert_eq!(
            snap.comments()[0].clean_text,
            "new text",
            "same-version edit with changed text must re-parse"
        );
    }

    #[test]
    fn replace_with_options_allows_reset_version_and_evict_if_not_newer() {
        let store = DocStore::new();
        sync_enabled(
            &store,
            sync_params("file:///reopen.rs", 5, "rust", "// v5\n"),
            1024 * 1024,
        );
        store.replace_with_options(
            sync_params("file:///reopen.rs", 1, "rust", "// reopened v1\n"),
            1024 * 1024,
            MergeLineComments::Enabled,
        );
        let snap = store.snapshot("file:///reopen.rs").expect("snapshot");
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
        let snap = store.snapshot("file:///race.rs").expect("snapshot");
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
        let after = store.snapshot(stale_uri).expect("snapshot");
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
        let after_same_ver = store.snapshot(stale_uri).expect("snapshot");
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
        sync_enabled(
            &store,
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
        let after = store.snapshot(uri).expect("snapshot");
        assert_eq!(
            after.text(),
            newer_src,
            "same-version edit must apply after epoch advances from 1 to 2"
        );
        assert_eq!(after.inner.merge_epoch, 2, "snapshot must carry epoch 2");
        assert!(
            Arc::ptr_eq(&stale_entry_ep2.comments, &after.inner.comments),
            "apply_remerged_entry must reuse comments Arc when merge_adjacent already matches target_mode"
        );
        assert!(
            Arc::ptr_eq(&stale_entry_ep2.strings, &after.inner.strings),
            "apply_remerged_entry must reuse strings Arc"
        );
    }

    #[test]
    fn comments_in_range_and_has_code_before_with_bom() {
        let src = "\u{FEFF}  /* a */ /* b */\n// c\nlet x = 1; // d\n";
        let store = DocStore::new();
        sync_enabled(
            &store,
            sync_params("file:///bom.rs", 1, "rust", src),
            1024 * 1024,
        );
        let snap = store.snapshot("file:///bom.rs").expect("snapshot");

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

        sync_enabled(&store, sync_params(uri, 1, "rust", src), 1024 * 1024);
        assert!(store.contains(uri), "synced URI must be contained");

        let snap_before = store.snapshot(uri).expect("snapshot before");
        assert_eq!(snap_before.comments().len(), 1, "adjacent comments merged");
        let strings_before = Arc::clone(&snap_before.inner.strings);

        store.reextract_all(MergeLineComments::Disabled);
        let snap_after = store.snapshot(uri).expect("snapshot after");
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

    #[test]
    fn sync_size_boundaries_fast_path_reuse_replace_and_version_extremes() {
        let store = DocStore::new();
        // Exact max_file_size_bytes == 0 accepts empty doc and rejects 1-byte doc.
        sync_enabled(&store, sync_params("file:///empty.rs", 0, "rust", ""), 0);
        assert!(
            store.contains("file:///empty.rs"),
            "empty doc fits 0-byte limit"
        );
        sync_enabled(&store, sync_params("file:///one.rs", 0, "rust", "x"), 0);
        assert!(
            !store.contains("file:///one.rs"),
            "1-byte doc exceeds 0-byte limit"
        );

        let src = "// exact size\n";
        sync_enabled(
            &store,
            sync_params("file:///fit.rs", 1, "rust", src),
            src.len(),
        );
        let snap1 = store.snapshot("file:///fit.rs").expect("snap1");

        // Fast-path skip reuses exact Arc<DocumentEntry>.
        sync_enabled(
            &store,
            sync_params("file:///fit.rs", 1, "rust", src),
            src.len(),
        );
        let snap2 = store.snapshot("file:///fit.rs").expect("snap2");
        assert!(
            Arc::ptr_eq(&snap1.inner, &snap2.inner),
            "identical sync hits fast-path and reuses DocumentEntry Arc"
        );

        // Same-version merge_adjacent change forces re-parse.
        let two_lines = "// a\n// b\n";
        store.sync_with_options(
            sync_params("file:///fit.rs", 2, "rust", two_lines),
            1024,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            store
                .snapshot("file:///fit.rs")
                .expect("merged")
                .comments()
                .len(),
            1
        );
        store.sync_with_options(
            sync_params("file:///fit.rs", 2, "rust", two_lines),
            1024,
            MergeLineComments::Disabled,
        );
        assert_eq!(
            store
                .snapshot("file:///fit.rs")
                .expect("unmerged")
                .comments()
                .len(),
            2,
            "same-version merge mode change re-parses"
        );

        // Same-version language switch changes grammar (// vs #).
        let poly = "# py comment\n// rs comment\n";
        sync_enabled(&store, sync_params("file:///poly", 1, "rust", poly), 1024);
        assert_eq!(
            store.snapshot("file:///poly").expect("rs").comments()[0].clean_text,
            "rs comment"
        );
        sync_enabled(&store, sync_params("file:///poly", 1, "python", poly), 1024);
        assert_eq!(
            store.snapshot("file:///poly").expect("py").comments()[0].clean_text,
            "py comment",
            "same-version language switch re-parses with Python grammar"
        );

        // replace_with_options with oversized lower-version doc evicts existing higher-version doc.
        sync_enabled(
            &store,
            sync_params("file:///big.rs", 10, "rust", "// v10\n"),
            1024,
        );
        store.replace_with_options(
            sync_params("file:///big.rs", 1, "rust", &"z".repeat(2048)),
            1024,
            MergeLineComments::Enabled,
        );
        assert!(
            !store.contains("file:///big.rs"),
            "replace_with_options evicts higher-version doc unconditionally when oversized"
        );

        // Negative / extreme versions and safe close of non-existent URI.
        sync_enabled(
            &store,
            sync_params("file:///ver.rs", i32::MIN, "rust", "// min\n"),
            1024,
        );
        sync_enabled(
            &store,
            sync_params("file:///ver.rs", i32::MAX, "rust", "// max\n"),
            1024,
        );
        assert_eq!(
            store.snapshot("file:///ver.rs").expect("ver").version(),
            i32::MAX
        );
        store.close("file:///never_opened.rs");
        store.evict_if_not_newer("file:///never_opened.rs", 1);
        assert!(store.contains("file:///ver.rs"), "other docs unaffected");
    }

    #[test]
    fn comment_and_string_at_inclusive_boundaries_and_surrogates() {
        let store = DocStore::new();
        let src = "let a = \"😀hi\", b = \"world\"; // 🚀end\n";
        let uri = "file:///bounds.rs";
        sync_enabled(&store, sync_params(uri, 1, "rust", src), 1024 * 1024);
        let snap = store.snapshot(uri).expect("snapshot");

        // `"😀hi"` spans UTF-16 cols 8..14, `"world"` spans 20..27, `// 🚀end` spans 29..37.
        let s1 = snap
            .string_at(Position {
                line: 0,
                character: 8,
            })
            .expect("inclusive start of string 1");
        assert_eq!(s1.content, "😀hi");
        assert_eq!(
            snap.string_at(s1.range.end).map(|s| s.content.as_str()),
            Some("😀hi"),
            "inclusive end of string 1"
        );
        assert_eq!(
            snap.string_at(Position {
                line: 0,
                character: 7,
            }),
            None,
            "1 col before string 1 is None"
        );
        assert_eq!(
            snap.string_at(Position {
                line: 0,
                character: 15,
            }),
            None,
            "1 col after string 1 is None"
        );
        assert_eq!(
            snap.string_at(Position {
                line: 0,
                character: 22,
            })
            .map(|s| s.content.as_str()),
            Some("world"),
            "second string on same line resolves independently"
        );

        let c0 = &snap.comments()[0];
        assert_eq!(
            snap.comment_at(c0.range.start),
            Some(c0),
            "inclusive start of comment"
        );
        assert_eq!(
            snap.comment_at(c0.range.end),
            Some(c0),
            "inclusive end of comment"
        );
        assert_eq!(
            snap.comment_at(Position {
                line: 0,
                character: c0.range.start.character - 1,
            }),
            None,
            "1 col before comment is None"
        );
        assert_eq!(
            snap.comment_at(Position {
                line: 0,
                character: c0.range.end.character + 1,
            }),
            None,
            "1 col after comment is None"
        );
    }

    #[test]
    fn has_code_before_empty_doc_and_closed_uri_none() {
        let store = DocStore::new();
        let src = "let a = 1; // c0\n\u{FEFF}  // line1\n  😀 // after emoji\n";
        let uri = "file:///code_before.rs";
        sync_enabled(&store, sync_params(uri, 1, "rust", src), 1024 * 1024);
        let snap = store.snapshot(uri).expect("snapshot");

        assert!(!snap.has_code_before(99, 5), "OOB line returns false");
        assert!(!snap.has_code_before(0, 0), "col 0 returns false");
        assert!(
            snap.has_code_before(1, 3),
            "BOM on non-zero line is not stripped"
        );
        assert!(
            !snap.has_code_before(2, 2),
            "only spaces before emoji at col 2"
        );
        assert!(
            snap.has_code_before(2, 4),
            "emoji at col 2..4 counts as code before col 4"
        );
        assert!(
            snap.has_code_before(0, u32::MAX),
            "OOB col clamps safely to line end"
        );

        // Empty doc queries return empty/None cleanly.
        sync_enabled(&store, sync_params("file:///empty.rs", 1, "rust", ""), 1024);
        let empty_snap = store.snapshot("file:///empty.rs").expect("empty snap");
        assert_eq!(empty_snap.line_count(), 1, "empty doc has 1 line");
        assert_eq!(empty_snap.comments(), &[], "empty doc has no comments");
        let pos0 = Position {
            line: 0,
            character: 0,
        };
        assert_eq!(empty_snap.comment_at(pos0), None);
        assert_eq!(empty_snap.string_at(pos0), None);
        assert_eq!(
            empty_snap.comments_in_range(
                Range {
                    start: pos0,
                    end: pos0,
                },
                5
            ),
            &[]
        );

        // Closed URI returns None from snapshot().
        store.close(uri);
        assert!(store.snapshot(uri).is_none(), "closed URI returns None");
    }

    #[test]
    fn comments_in_range_boundaries_and_overflow_saturation() {
        let store = DocStore::new();
        let src = "let a = 1;\n/* line1\n * line2\n * line3\n * line4 */\nlet b = 2;\n// line6\n";
        sync_enabled(
            &store,
            sync_params("file:///rng.rs", 1, "rust", src),
            1024 * 1024,
        );
        let snap = store.snapshot("file:///rng.rs").expect("snapshot");

        let range_lines = |start_line: u32, end_line: u32| Range {
            start: Position {
                line: start_line,
                character: 0,
            },
            end: Position {
                line: end_line,
                character: 0,
            },
        };

        assert_eq!(
            snap.comments_in_range(range_lines(0, 0), 0),
            &[],
            "range before all comments is empty"
        );
        assert_eq!(
            snap.comments_in_range(range_lines(7, 9), 0),
            &[],
            "range after all comments is empty"
        );
        assert_eq!(
            snap.comments_in_range(range_lines(5, 5), 0),
            &[],
            "gap line 5 excludes block ending at 4 and line starting at 6"
        );
        assert_eq!(
            snap.comments_in_range(range_lines(5, 5), 1).len(),
            2,
            "buffer 1 from line 5 hits exact boundaries 4 and 6"
        );

        // Range strictly inside multiline block (lines 2..=3 inside block 1..=4).
        let inside = snap.comments_in_range(range_lines(2, 3), 0);
        assert_eq!(inside.len(), 1, "encompassing multiline block returned");
        assert_eq!(inside[0].range.start.line, 1);
        assert_eq!(inside[0].range.end.line, 4);

        // u32::MAX buffer saturates safely without overflow.
        let all = snap.comments_in_range(range_lines(2, 2), u32::MAX);
        assert_eq!(all.len(), 2, "u32::MAX buffer covers entire file");
    }

    #[test]
    fn fallback_languages_and_large_document_extraction() {
        use std::fmt::Write as _;

        let store = DocStore::new();
        let fallback_cases = [
            (
                "yaml",
                "# yaml one\n# yaml two\nkey: \"hello\"\n",
                "yaml one yaml two",
            ),
            (
                "lua",
                "-- lua one\n-- lua two\nlocal x = [[hello]]\n",
                "lua one lua two",
            ),
            ("haskell", "{- hs block -}\nx = 1\n", "hs block"),
            ("sql", "-- sql note\nSELECT 'hello';\n", "sql note"),
            (
                "cmake",
                "#[[ cmake block ]]\nmessage(\"hi\")\n",
                "cmake block",
            ),
            ("html", "<!-- html note -->\n<p>hi</p>\n", "html note"),
            ("unknown-ext", "// fallback note\n", "fallback note"),
        ];
        for (lang, text, expected) in fallback_cases {
            let uri = format!("file:///fb.{lang}");
            sync_enabled(&store, sync_params(&uri, 1, lang, text), 1024 * 1024);
            let fb_snap = store.snapshot(&uri).expect("fallback snapshot");
            assert_eq!(
                fb_snap.comments().len(),
                1,
                "{lang}: single merged comment block"
            );
            assert_eq!(
                fb_snap.comments()[0].clean_text,
                expected,
                "{lang}: extracted clean_text"
            );
        }

        // Large valid document (400 lines) parses and supports O(log N) lookups.
        let mut large = String::new();
        for i in 0..200_u32 {
            let _ = writeln!(large, "// note {i}\nlet v{i} = \"str {i}\";");
        }
        sync_enabled(
            &store,
            sync_params("file:///large.rs", 1, "rust", &large),
            1024 * 1024,
        );
        let large_snap = store.snapshot("file:///large.rs").expect("large snap");
        assert_eq!(large_snap.comments().len(), 200, "all 200 comments indexed");
        assert_eq!(
            large_snap
                .comment_at(Position {
                    line: 398,
                    character: 3,
                })
                .map(|c| c.clean_text.as_str()),
            Some("note 199"),
            "binary search finds last comment in large doc"
        );
    }

    #[test]
    fn reextract_all_arc_reuse_and_merge_state_packing() {
        for epoch in [0_u64, 1, 42, 1_u64 << 40] {
            for mode in [MergeLineComments::Enabled, MergeLineComments::Disabled] {
                assert_eq!(
                    unpack_merge_state(pack_merge_state(epoch, mode)),
                    (epoch, mode),
                    "pack/unpack round-trip for epoch {epoch}, {mode:?}"
                );
            }
        }

        let store = DocStore::new();
        let uri_rs = "file:///a.rs";
        let uri_yaml = "file:///b.yaml";
        sync_enabled(
            &store,
            sync_params(uri_rs, 1, "rust", "// one\n// two\nlet s = \"hello\";\n"),
            1024 * 1024,
        );
        sync_enabled(
            &store,
            sync_params(uri_yaml, 1, "yaml", "# one\n# two\nk: \"hello\"\n"),
            1024 * 1024,
        );
        let snap_rs_0 = store.snapshot(uri_rs).expect("rs0");

        // Same-mode reextract_all reuses comments, strings, text, and line_index Arcs.
        store.reextract_all(MergeLineComments::Enabled);
        let snap_rs_1 = store.snapshot(uri_rs).expect("rs1");
        assert!(Arc::ptr_eq(
            &snap_rs_0.inner.comments,
            &snap_rs_1.inner.comments
        ));
        assert!(Arc::ptr_eq(
            &snap_rs_0.inner.strings,
            &snap_rs_1.inner.strings
        ));
        assert!(Arc::ptr_eq(&snap_rs_0.inner.text, &snap_rs_1.inner.text));
        assert!(Arc::ptr_eq(
            &snap_rs_0.inner.line_index,
            &snap_rs_1.inner.line_index
        ));

        // Mode flip Enabled -> Disabled -> Enabled updates both TS and fallback docs while reusing strings.
        store.reextract_all(MergeLineComments::Disabled);
        assert_eq!(store.snapshot(uri_rs).expect("rs").comments().len(), 2);
        assert_eq!(store.snapshot(uri_yaml).expect("yaml").comments().len(), 2);
        store.reextract_all(MergeLineComments::Enabled);
        let snap_rs_2 = store.snapshot(uri_rs).expect("rs2");
        assert_eq!(snap_rs_2.comments().len(), 1);
        assert!(Arc::ptr_eq(
            &snap_rs_0.inner.strings,
            &snap_rs_2.inner.strings
        ));
    }

    #[test]
    fn remerge_modes_and_retry_loop_on_epoch_advance() {
        let store = DocStore::new();
        let uri = "file:///remerge.rs";
        sync_enabled(
            &store,
            sync_params(uri, 1, "rust", "// one\n// two\n"),
            1024 * 1024,
        );
        store.reextract_all(MergeLineComments::Disabled); // epoch 1
        store.reextract_all(MergeLineComments::Enabled); // epoch 2

        let build_entry = |src: &str, epoch: u64, mode: MergeLineComments| {
            let text = Arc::new(src.to_owned());
            let idx = Arc::new(LineIndex::new(&text));
            let spans = extract_spans(uri, "rust", &text, &idx);
            let comments = merge_comments_with_options(spans.comments, &text, &idx, mode);
            Arc::new(DocumentEntry {
                uri: Arc::from(uri),
                version: 1,
                language_id: Arc::from("rust"),
                merge_adjacent: mode,
                merge_epoch: epoch,
                text,
                line_index: idx,
                comments: comments.into(),
                strings: spans.strings.into(),
            })
        };

        // CatchUpInserted does not overwrite diverged text.
        let diverged = build_entry("// diverged\n", 0, MergeLineComments::Enabled);
        store.apply_remerged_entry(
            &diverged,
            99,
            MergeLineComments::Enabled,
            RemergeMode::CatchUpInserted,
        );
        assert_eq!(
            store.snapshot(uri).expect("unchanged").text(),
            "// one\n// two\n",
            "CatchUpInserted must not overwrite diverged text"
        );

        // ReplaceStaleSameVersion retries when target_epoch (1) lags behind latest.merge_epoch (2)
        // and merge_state has advanced to epoch 3 (Disabled).
        store.merge_state.store(
            pack_merge_state(3, MergeLineComments::Disabled),
            AtomicOrdering::Release,
        );
        let edited = build_entry("// new1\n// new2\n", 0, MergeLineComments::Enabled);
        store.apply_remerged_entry(
            &edited,
            1,
            MergeLineComments::Enabled,
            RemergeMode::ReplaceStaleSameVersion,
        );
        let after_retry = store.snapshot(uri).expect("after retry");
        assert_eq!(
            after_retry.text(),
            "// new1\n// new2\n",
            "retry landed edit"
        );
        assert_eq!(
            after_retry.inner.merge_epoch, 3,
            "retry caught up to epoch 3"
        );
        assert_eq!(
            after_retry.comments().len(),
            2,
            "retry re-merged under epoch 3 Disabled mode"
        );

        // CatchUpInserted succeeds when text/lang/version match and target_epoch > latest.merge_epoch.
        let matching = build_entry("// new1\n// new2\n", 3, MergeLineComments::Disabled);
        store.apply_remerged_entry(
            &matching,
            4,
            MergeLineComments::Enabled,
            RemergeMode::CatchUpInserted,
        );
        let caught_up = store.snapshot(uri).expect("caught up");
        assert_eq!(
            caught_up.inner.merge_epoch, 4,
            "CatchUpInserted advances epoch"
        );
        assert_eq!(
            caught_up.comments().len(),
            1,
            "CatchUpInserted applies target Enabled mode"
        );

        // Same-version stale-epoch entry with identical text/lang is a no-op (does not regress epoch).
        let stale_identical = build_entry("// new1\n// new2\n", 1, MergeLineComments::Disabled);
        store.insert_and_reconcile(
            Arc::from(uri),
            &stale_identical,
            SyncPolicy::IgnoreStaleVersion,
            1,
        );
        let unchanged = store.snapshot(uri).expect("unchanged");
        assert_eq!(
            unchanged.inner.merge_epoch, 4,
            "stale identical entry must not regress merge_epoch"
        );
    }

    #[test]
    fn concurrent_sync_reextract_and_lookups_stay_consistent() {
        let store = Arc::new(DocStore::new());
        std::thread::scope(|scope| {
            for worker in 0..4_i32 {
                let s = Arc::clone(&store);
                scope.spawn(move || {
                    let w_uri = format!("file:///concurrent_{worker}.rs");
                    for iter in 1..=25_i32 {
                        let body =
                            format!("// line {iter}\n// next {iter}\nlet s = \"msg {iter}\";\n");
                        sync_enabled(&s, sync_params(&w_uri, iter, "rust", &body), 1024 * 1024);
                        if iter % 5 == 0 {
                            let mode = if iter % 10 == 0 {
                                MergeLineComments::Enabled
                            } else {
                                MergeLineComments::Disabled
                            };
                            s.reextract_all(mode);
                        }
                        let snap = s.snapshot(&w_uri).expect("concurrent snapshot");
                        assert!(snap.version() <= iter, "version stays monotonic");
                        let _ = snap.comment_at(Position {
                            line: 0,
                            character: 3,
                        });
                        let _ = snap.string_at(Position {
                            line: 2,
                            character: 10,
                        });
                    }
                });
            }
        });
        store.reextract_all(MergeLineComments::Enabled);
        for worker in 0..4_i32 {
            let w_uri = format!("file:///concurrent_{worker}.rs");
            let snap = store.snapshot(&w_uri).expect("final worker snap");
            assert_eq!(snap.version(), 25, "final worker version");
            assert_eq!(snap.comments().len(), 1, "final merged mode applied");
        }
    }

    #[test]
    fn apply_remerged_entry_converges_when_reextract_races_ahead_before_alter() {
        let store = DocStore::new();
        let uri = "file:///race_converge.rs";
        sync_enabled(
            &store,
            sync_params(uri, 1, "rust", "// old1\n// old2\n"),
            1024 * 1024,
        );
        // Epoch 1: Disabled lands on docs[uri].
        store.reextract_all(MergeLineComments::Disabled);
        let pre_edit = store.snapshot(uri).expect("pre-edit snapshot");
        assert_eq!(pre_edit.inner.merge_epoch, 1, "pre-edit at epoch 1");
        assert_eq!(pre_edit.comments().len(), 2, "pre-edit unmerged");

        // Build a same-version edit that observed epoch 0 (Enabled) before epoch 1 landed.
        let new_src = "// new1\n// new2\n";
        let new_text = Arc::new(new_src.to_owned());
        let new_idx = Arc::new(LineIndex::new(&new_text));
        let new_spans = extract_spans(uri, "rust", &new_text, &new_idx);
        let new_comments = merge_comments_with_options(
            new_spans.comments,
            &new_text,
            &new_idx,
            MergeLineComments::Enabled,
        );
        let stale_edit = Arc::new(DocumentEntry {
            uri: Arc::from(uri),
            version: 1,
            language_id: Arc::from("rust"),
            merge_adjacent: MergeLineComments::Enabled,
            merge_epoch: 0,
            text: new_text,
            line_index: new_idx,
            comments: new_comments.into(),
            strings: new_spans.strings.into(),
        });

        // Simulate concurrent reextract_all(Enabled) advancing merge_state to epoch 2 and
        // snapshotting the pre-edit entry before apply_remerged_entry runs its alter().
        store.merge_state.store(
            pack_merge_state(2, MergeLineComments::Enabled),
            AtomicOrdering::Release,
        );
        let reextract_stale_doc = Arc::clone(&pre_edit.inner);

        // Thread A applies the same-version edit with target_epoch = 1 (Disabled); it must
        // notice merge_state advanced to epoch 2 and catch up to (v1, "new", epoch = 2, Enabled).
        store.apply_remerged_entry(
            &stale_edit,
            1,
            MergeLineComments::Disabled,
            RemergeMode::ReplaceStaleSameVersion,
        );

        let after_apply = store.snapshot(uri).expect("converged snapshot");
        assert_eq!(after_apply.version(), 1, "version stays 1");
        assert_eq!(after_apply.text(), new_src, "new text applied");
        assert_eq!(
            after_apply.inner.merge_epoch, 2,
            "caught up to latest merge_epoch 2"
        );
        assert_eq!(
            after_apply.inner.merge_adjacent,
            MergeLineComments::Enabled,
            "caught up to latest Enabled mode"
        );
        assert_eq!(
            after_apply.comments().len(),
            1,
            "comments merged under epoch 2 Enabled mode"
        );

        // Simulate Thread B finishing its stale reextract_all alter on the pre-edit text;
        // it must see text mismatch / epoch 2 and leave the converged snapshot intact.
        let updated_old = reextract_stale_doc.with_merge_state(MergeLineComments::Enabled, 2);
        store.docs.alter(uri, |_, current| {
            if current.version == reextract_stale_doc.version
                && current.language_id == reextract_stale_doc.language_id
                && current.text.as_str() == reextract_stale_doc.text.as_str()
                && current.merge_epoch < 2
            {
                updated_old
            } else {
                current
            }
        });
        let final_snap = store.snapshot(uri).expect("final snapshot");
        assert_eq!(
            final_snap.text(),
            new_src,
            "stale reextract did not clobber edit"
        );
        assert_eq!(final_snap.inner.merge_epoch, 2, "epoch remains 2");
        assert_eq!(final_snap.comments().len(), 1, "comments remain merged");
    }
}
