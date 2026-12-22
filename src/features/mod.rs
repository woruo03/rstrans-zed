//! Standalone LSP feature handlers (`hover`, `inlayHint`, `codeLens`).

pub mod code_lens;
pub mod hover;
pub mod inlay_hint;

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::SkipTargetLang;
use rstrans_protocol::config::HoverDisplayMode;
use tokio_util::sync::CancellationToken;

use crate::config::ZedConfig;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;

/// Shared payload serialized into `InlayHint::data` and `CodeLens::data` for lazy resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ResolvePayload {
    pub text: String,
    pub max_line_width: usize,
}

/// Compact `(hash, byte_len)` fingerprint of trimmed text so `inlayHint` can detect unchanged
/// translations without cloning the full `Vec<String>` batch payload.
pub(crate) fn trimmed_fingerprint(text: &str) -> (u64, usize) {
    let trimmed = text.trim();
    let mut hasher = DefaultHasher::new();
    trimmed.hash(&mut hasher);
    (hasher.finish(), trimmed.len())
}

/// Shared lazy-resolve translation helper for `inlayHint/resolve` and `codeLens/resolve`.
pub(crate) async fn resolve_payload_translation(
    data: Option<serde_json::Value>,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Option<(ResolvePayload, String)> {
    let payload: ResolvePayload = serde_json::from_value(data?).ok()?;
    let normalized = unwrap_comment_soft_newlines(&payload.text);
    let skip = SkipTargetLang::from(config.languages.skip_if_target_lang);
    let item = engine
        .translate_single(&normalized, None, None, skip, cancel)
        .await
        .ok()?;
    if item.skipped || item.text.trim().is_empty() || item.text.trim() == normalized.trim() {
        return None;
    }
    Some((payload, item.text))
}

/// Format a translated hover body relative to the original text according to `mode`.
pub fn format_hover_markdown(
    original: &str,
    translated: Cow<'_, str>,
    mode: HoverDisplayMode,
) -> String {
    match mode {
        HoverDisplayMode::Replace => translated.into_owned(),
        HoverDisplayMode::AppendBelow => format!("{original}\n\n---\n\n{translated}"),
        HoverDisplayMode::PrependAbove => format!("{translated}\n\n---\n\n{original}"),
    }
}

/// Collapse multiline text to a single line and truncate cleanly by terminal display columns
/// (CJK characters count as 2 columns), appending `…` when truncated.
///
/// Single-pass streaming avoids intermediate `Vec<&str>` and joined `String` allocations.
pub fn truncate_single_line(text: &str, max_cols: usize) -> String {
    let unlimited = max_cols == 0;
    let limit = if unlimited {
        usize::MAX
    } else {
        max_cols.max(8).saturating_sub(1)
    };
    let cap = if unlimited {
        text.len()
    } else {
        text.len().min(max_cols.max(8).saturating_mul(4))
    };
    let mut out = String::with_capacity(cap);
    let mut width = 0_usize;
    let mut need_space = false;

    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if need_space {
            if !unlimited && width + 1 > limit {
                out.push('…');
                return out;
            }
            out.push(' ');
            width += 1;
        }
        for ch in line.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if !unlimited && width + ch_width > limit {
                out.push('…');
                return out;
            }
            out.push(ch);
            width += ch_width;
        }
        need_space = true;
    }

    out
}

/// Wrap translated text into at most `max_lines` display lines, each fitting within `max_cols`
/// terminal columns (defaulting to `80` when `max_cols == 0`).
///
/// Preserves paragraph breaks across lines when space permits; if the text still overflows the
/// final available line, appends `…` (or keeps the full remainder when `max_cols == 0`).
pub fn wrap_to_lines(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    if max_lines == 1 {
        let single = truncate_single_line(text, max_cols);
        return if single.is_empty() {
            Vec::new()
        } else {
            vec![single]
        };
    }

    let unlimited = max_cols == 0;
    let wrap_width = if unlimited { 80 } else { max_cols.max(12) };
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0_usize;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        for ch in trimmed.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if current_width > 0 && current_width + ch_width > wrap_width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
                if ch.is_whitespace() {
                    continue;
                }
            }
            current.push(ch);
            current_width += ch_width;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.len() <= max_lines {
        return lines;
    }

    // Fold any overflow lines into the final slot cleanly.
    let overflow = lines.split_off(max_lines - 1).join(" ");
    let last = if unlimited {
        overflow
    } else {
        truncate_single_line(&overflow, wrap_width)
    };
    lines.push(last);
    lines
}

/// Unwrap soft single newlines inside 80-column wrapped comment paragraphs while preserving
/// blank-line paragraph breaks, headings, list items, blockquotes, and fenced code blocks.
pub(crate) fn unwrap_comment_soft_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains('\n') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    let mut in_para = false;

    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(line);
            in_para = false;
            continue;
        }
        if in_fence {
            out.push('\n');
            out.push_str(line);
            continue;
        }
        if trimmed.is_empty() {
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push_str("\n\n");
            }
            in_para = false;
            continue;
        }
        let starts_block = trimmed.starts_with('#')
            || trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed.starts_with("+ ")
            || trimmed.starts_with("> ")
            || ordered_list_prefix_len(trimmed).is_some();
        if starts_block {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(trimmed);
            in_para = true;
            continue;
        }
        if in_para {
            out.push(' ');
            out.push_str(trimmed);
        } else {
            out.push_str(trimmed);
            in_para = true;
        }
    }

    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        Cow::Owned(out)
    } else {
        Cow::Owned(trimmed.to_owned())
    }
}

/// Return byte length of an ordered list prefix like `1. ` or `2) ` if present.
pub(crate) fn ordered_list_prefix_len(trimmed: &str) -> Option<usize> {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0
        && trimmed
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
        && trimmed.as_bytes().get(digits + 1) == Some(&b' '))
    .then_some(digits + 2)
}

/// Fix `CommonMark` §6.2 right-flanking bold delimiter issues introduced when MT strips spaces
/// after punctuation inside `**...**` (e.g. `**示例：**使用` -> `**示例：** 使用`), and
/// normalize CJK punctuation spacing / unclosed `（` left by MT around protected code/link spans.
pub(crate) fn fix_cjk_markdown_emphasis(text: &str) -> Cow<'_, str> {
    let emphasized = fix_cjk_bold_delimiters(text);
    match normalize_cjk_translation_punctuation(&emphasized) {
        Cow::Borrowed(_) => emphasized,
        Cow::Owned(fixed) => Cow::Owned(fixed),
    }
}

fn fix_cjk_bold_delimiters(text: &str) -> Cow<'_, str> {
    if !text.contains("**") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut i = 0;
    let mut code_ticks = 0_usize;
    let mut in_bold = false;

    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with('`') {
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            if code_ticks == 0 {
                code_ticks = ticks;
            } else if ticks == code_ticks {
                code_ticks = 0;
            }
            out.push_str(&rest[..ticks]);
            i += ticks;
            continue;
        }
        if code_ticks == 0 && rest.starts_with("***") {
            let stars = rest.bytes().take_while(|&b| b == b'*').count();
            out.push_str(&rest[..stars]);
            i += stars;
            continue;
        }
        if code_ticks == 0 && rest.starts_with("**") {
            let after = &rest[2..];
            if in_bold {
                in_bold = false;
                while out.ends_with(' ') {
                    out.pop();
                }
                let prev_char = out.chars().next_back();
                out.push_str("**");
                i += 2;
                let next_char = after.chars().next();
                if let (Some(prev), Some(next)) = (prev_char, next_char)
                    && is_cjk_or_ascii_punct(prev)
                    && !next.is_whitespace()
                    && !is_cjk_or_ascii_punct(next)
                {
                    out.push(' ');
                }
            } else if has_closing_double_star(after) {
                in_bold = true;
                let ws_len = after.len() - after.trim_start_matches(' ').len();
                let first_inner = after[ws_len..].chars().next();
                let prev_char = out.chars().next_back();
                if let (Some(prev), Some(next)) = (prev_char, first_inner)
                    && !prev.is_whitespace()
                    && !is_cjk_or_ascii_punct(prev)
                    && is_cjk_or_ascii_punct(next)
                {
                    out.push(' ');
                }
                out.push_str("**");
                i += 2 + ws_len;
            } else {
                // Unmatched `**` (e.g. `2 ** 8 = 256`): leave untouched.
                out.push_str("**");
                i += 2;
            }
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

/// Check whether `after` contains a matching closing `**` outside backtick code spans,
/// `***+` runs, and before a blank-line paragraph break.
fn has_closing_double_star(after: &str) -> bool {
    let mut i = 0;
    let mut code_ticks = 0_usize;
    while i < after.len() {
        let rest = &after[i..];
        if code_ticks == 0 && (rest.starts_with("\n\n") || rest.starts_with("\r\n\r\n")) {
            return false;
        }
        if rest.starts_with('`') {
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            if code_ticks == 0 {
                code_ticks = ticks;
            } else if ticks == code_ticks {
                code_ticks = 0;
            }
            i += ticks;
            continue;
        }
        if code_ticks == 0 && rest.starts_with("***") {
            let stars = rest.bytes().take_while(|&b| b == b'*').count();
            i += stars;
            continue;
        }
        if code_ticks == 0 && rest.starts_with("**") {
            return true;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    false
}

const fn is_cjk_or_ascii_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '：' | '。'
                | '，'
                | '、'
                | '；'
                | '！'
                | '？'
                | '）'
                | '（'
                | '”'
                | '“'
                | '’'
                | '‘'
                | '》'
                | '《'
                | '】'
                | '【'
                | '」'
                | '「'
                | '』'
                | '『'
        )
}

const fn is_cjk_no_space_before(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '：' | '；' | '、' | '！' | '？' | '）' | '】' | '》'
    )
}

const fn is_cjk_no_space_after(ch: char) -> bool {
    matches!(ch, '（' | '【' | '《' | '、' | '：' | '，' | '；')
}

/// Skip a Markdown link destination `](...)` starting at `bytes[pos] == b']'`.
fn skip_markdown_link_dest(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b']') || bytes.get(pos + 1) != Some(&b'(') {
        return None;
    }
    let mut depth = 1_usize;
    let mut j = pos + 2;
    while j < bytes.len() && depth > 0 {
        match bytes[j] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'\n' => return None,
            _ => {}
        }
        j += 1;
    }
    (depth == 0).then_some(j)
}

/// Strip spurious ASCII spaces injected by MT around `<span class="notranslate">` next to CJK
/// fullwidth punctuation (e.g. ``[`Arc`](url) ：`` -> ``[`Arc`](url)：``) and close unclosed `（`
/// dropped by MT right after a protected code/link span (e.g.
/// ``（如[`AtomicBool::new`](url)进行初始化。`` -> ``（如[`AtomicBool::new`](url)）进行初始化。``).
/// Fast O(N) zero-allocation check for whether `text` has any ASCII space directly adjacent
/// to CJK fullwidth punctuation.
fn has_adjacent_cjk_punct_space(text: &str) -> bool {
    let mut prev = '\0';
    for ch in text.chars() {
        if (prev == ' ' && is_cjk_no_space_before(ch)) || (ch == ' ' && is_cjk_no_space_after(prev))
        {
            return true;
        }
        prev = ch;
    }
    false
}

pub(crate) fn normalize_cjk_translation_punctuation(text: &str) -> Cow<'_, str> {
    let needs_space_pass = has_adjacent_cjk_punct_space(text);
    if !needs_space_pass {
        return repair_unclosed_cjk_open_paren(text).map_or(Cow::Borrowed(text), Cow::Owned);
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0_usize;
    let mut code_ticks = 0_usize;
    let mut changed = false;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if code_ticks == 0 {
                code_ticks = ticks;
            } else if ticks == code_ticks {
                code_ticks = 0;
            }
            out.push_str(&text[i..i + ticks]);
            i += ticks;
            continue;
        }
        if code_ticks == 0
            && let Some(end) = skip_markdown_link_dest(bytes, i)
        {
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        let ch = text[i..].chars().next().unwrap_or(' ');
        if code_ticks == 0 && is_cjk_no_space_before(ch) {
            while out.ends_with(' ') {
                out.pop();
                changed = true;
            }
            out.push(ch);
            i += ch.len_utf8();
            if is_cjk_no_space_after(ch) {
                while bytes.get(i) == Some(&b' ') {
                    i += 1;
                    changed = true;
                }
            }
            continue;
        }
        if code_ticks == 0 && is_cjk_no_space_after(ch) {
            out.push(ch);
            i += ch.len_utf8();
            while bytes.get(i) == Some(&b' ') {
                i += 1;
                changed = true;
            }
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    let base: &str = if changed { &out } else { text };
    if let Some(repaired) = repair_unclosed_cjk_open_paren(base) {
        return Cow::Owned(repaired);
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Skip a Markdown link `[...](...)` or inline code span `` `...` `` starting at `pos`.
fn skip_code_or_link_span(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(pos) == Some(&b'`') {
        let ticks = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
        let mut j = pos + ticks;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                j += run;
                if run == ticks {
                    return Some(j);
                }
            } else {
                j += 1;
            }
        }
        return None;
    }
    if bytes.get(pos) == Some(&b'[') {
        let mut j = pos + 1;
        let mut ticks = 0_usize;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                if ticks == 0 {
                    ticks = run;
                } else if run == ticks {
                    ticks = 0;
                }
                j += run;
                continue;
            }
            if ticks == 0 && bytes[j] == b']' {
                if let Some(end) = skip_markdown_link_dest(bytes, j) {
                    return Some(end);
                }
                return Some(j + 1);
            }
            if bytes[j] == b'\n' {
                return None;
            }
            j += 1;
        }
    }
    None
}

/// Repair an unclosed CJK `（` introduced when MT drops the matching `）` right after a
/// `<span class="notranslate">` code/link token (e.g. ``（如[`AtomicBool::new`](url)进行初始化。``).
fn repair_unclosed_cjk_open_paren(text: &str) -> Option<String> {
    if !text.contains('（') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut i = 0_usize;
    let mut code_ticks = 0_usize;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if code_ticks == 0 {
                code_ticks = ticks;
            } else if ticks == code_ticks {
                code_ticks = 0;
            }
            i += ticks;
            continue;
        }
        if code_ticks == 0
            && let Some(end) = skip_markdown_link_dest(bytes, i)
        {
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        if code_ticks == 0 {
            if ch == '（' {
                stack.push(i);
            } else if ch == '）' {
                stack.pop();
            }
        }
        i += ch.len_utf8();
    }

    if stack.len() != 1 {
        return None;
    }
    let open_pos = stack[0];
    let after_open = open_pos + '（'.len_utf8();
    let rest = &text[after_open..];

    let intro_len = ["例如", "比如", "诸如", "如"]
        .iter()
        .find_map(|prefix| rest.starts_with(prefix).then_some(prefix.len()))?;
    let mut cursor = after_open + intro_len;
    while text.as_bytes().get(cursor) == Some(&b' ') {
        cursor += 1;
    }
    let mut end_of_items = skip_code_or_link_span(text, cursor)?;
    loop {
        let mut sep_start = end_of_items;
        while text.as_bytes().get(sep_start) == Some(&b' ') {
            sep_start += 1;
        }
        let tail = &text[sep_start..];
        let sep_len = ["、", "或", "和", ", ", ","]
            .iter()
            .find_map(|sep| tail.starts_with(sep).then_some(sep.len()));
        let Some(sep) = sep_len else {
            break;
        };
        let mut next = sep_start + sep;
        while text.as_bytes().get(next) == Some(&b' ') {
            next += 1;
        }
        if let Some(next_end) = skip_code_or_link_span(text, next) {
            end_of_items = next_end;
        } else {
            break;
        }
    }

    let mut after_close = end_of_items;
    while text.as_bytes().get(after_close) == Some(&b' ') {
        after_close += 1;
    }
    let mut repaired = String::with_capacity(text.len() + '）'.len_utf8());
    repaired.push_str(&text[..end_of_items]);
    repaired.push('）');
    repaired.push_str(&text[after_close..]);
    Some(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_cjk_by_display_width() {
        let s = truncate_single_line("第一行注释\n第二行非常长非常长的中文描述", 12);
        assert!(s.ends_with('…'));
        assert!(s.starts_with("第一行"));
    }

    #[test]
    fn keeps_short_multiline_text_without_ellipsis() {
        let s = truncate_single_line("  line one  \n\n  line two  ", 40);
        assert_eq!(s, "line one line two");
    }

    #[test]
    fn handles_empty_and_whitespace_only_text() {
        assert_eq!(truncate_single_line("  \n\t\n  ", 20), "");
    }

    #[test]
    fn formats_hover_modes() {
        assert_eq!(
            format_hover_markdown("orig", Cow::Borrowed("译文"), HoverDisplayMode::Replace),
            "译文"
        );
        assert_eq!(
            format_hover_markdown("orig", Cow::Borrowed("译文"), HoverDisplayMode::AppendBelow),
            "orig\n\n---\n\n译文"
        );
        assert_eq!(
            format_hover_markdown(
                "orig",
                Cow::Borrowed("译文"),
                HoverDisplayMode::PrependAbove
            ),
            "译文\n\n---\n\norig"
        );
    }

    #[test]
    fn unwraps_soft_comment_newlines_while_preserving_paragraphs_lists_and_code() {
        let input = "First line of
wrapped sentence.

- item one
- item two

```rust
let x = 1;
let y = 2;
```";
        let unwrapped = unwrap_comment_soft_newlines(input);
        assert_eq!(
            unwrapped,
            "First line of wrapped sentence.

- item one
- item two

```rust
let x = 1;
let y = 2;
```"
        );
        // Single-line input borrows with zero allocation.
        assert!(matches!(
            unwrap_comment_soft_newlines("Single line"),
            Cow::Borrowed("Single line")
        ));
    }

    #[test]
    fn emphasis_fixer_preserves_unmatched_power_operator_and_double_backtick_code() {
        assert_eq!(fix_cjk_markdown_emphasis("2 ** 8 = 256"), "2 ** 8 = 256");
        assert_eq!(
            fix_cjk_markdown_emphasis("2 ** 8 and `**ptr`"),
            "2 ** 8 and `**ptr`"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("2 ** 8\n\n**正常粗体**"),
            "2 ** 8\n\n**正常粗体**"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("Use ``**a：**b`` and **示例：**使用"),
            "Use ``**a：**b`` and **示例：** 使用"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("使用**（重要）**功能"),
            "使用 **（重要）** 功能"
        );
    }

    #[test]
    fn normalizes_cjk_punctuation_spacing_and_closes_dropped_example_paren() {
        assert_eq!(
            normalize_cjk_translation_punctuation(
                "原子类型可以存储在静态变量中，使用常量初始化器（如[`AtomicBool::new`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicBool.html#method.new)进行初始化。"
            ),
            "原子类型可以存储在静态变量中，使用常量初始化器（如[`AtomicBool::new`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicBool.html#method.new)）进行初始化。"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation(
                "- [`Arc`](file:///sync.rs) ：原子引用计数指针，包括 `AtomicBool` 、 `AtomicIsize` 等（ `thumbv6m-*` ） 。"
            ),
            "- [`Arc`](file:///sync.rs)：原子引用计数指针，包括 `AtomicBool`、`AtomicIsize` 等（`thumbv6m-*`）。"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("保留 `a ： b` 和 [链接](https://example.com/a)"),
            "保留 `a ： b` 和 [链接](https://example.com/a)"
        );
    }

    #[test]
    fn zero_max_cols_disables_truncation_and_wrap_to_lines_respects_budget() {
        let long = "第一段较长的中文说明用于测试不截断模式\n第二段内容紧随其后";
        let full = truncate_single_line(long, 0);
        assert!(!full.ends_with('…'));
        assert!(full.contains("第一段") && full.contains("第二段"));

        let wrapped = wrap_to_lines("第一段中文说明\n\n第二段中文说明", 20, 4);
        assert_eq!(wrapped, vec!["第一段中文说明", "第二段中文说明"]);

        let folded = wrap_to_lines("一二三四五六七八九十\n\n第二段\n\n第三段", 16, 2);
        assert_eq!(folded.len(), 2);
        assert_eq!(folded[0], "一二三四五六七八");
    }

    #[test]
    fn normalize_cjk_punctuation_borrows_without_allocation_when_already_clean() {
        let clean = "线程安全的引用计数指针，包括 `AtomicBool`、`AtomicIsize` 等（详见 [`Arc`](file:///sync.rs)）。";
        assert!(matches!(
            normalize_cjk_translation_punctuation(clean),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn repair_unclosed_cjk_paren_handles_multiple_enumeration_spans_and_keeps_balanced() {
        let multi = "支持多种原子类型（如 `AtomicBool`、`AtomicUsize` 和 [`AtomicPtr`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicPtr.html)用于无锁编程。";
        assert_eq!(
            normalize_cjk_translation_punctuation(multi),
            "支持多种原子类型（如 `AtomicBool`、`AtomicUsize` 和 [`AtomicPtr`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicPtr.html)）用于无锁编程。"
        );

        let balanced = "原子类型（如 `AtomicBool`）可用于静态变量。";
        assert_eq!(normalize_cjk_translation_punctuation(balanced), balanced);
    }

    #[test]
    fn wrap_to_lines_boundary_cases_single_line_and_zero_width() {
        let single = wrap_to_lines("第一段很长的中文内容\n\n第二段内容", 12, 1);
        assert_eq!(single.len(), 1);
        assert!(single[0].ends_with('…'));

        assert_eq!(wrap_to_lines("hello", 0, 3), vec!["hello"]);
        assert_eq!(wrap_to_lines("hello", 10, 0), Vec::<String>::new());
    }
}
