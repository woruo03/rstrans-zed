//! Cleaner that strips code blocks and signature headers from LSP hover Markdown.

use std::sync::LazyLock;

use regex::Regex;

static LSP_ROLE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\((?:method|property|parameter|local var|function|alias|enum member|getter|setter|type parameter)\)\s+",
    )
    .expect("valid")
});

static KEYWORD_SIGNATURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(?:extern\s+\S+\s+)?",
        r"(?:fn|struct|enum|trait|impl|type|mod|let|static|function|class|interface|namespace|var|func|def|package)\s+",
    ))
    .expect("valid")
});

/// Extract only natural-language prose segments from an LSP hover Markdown payload.
///
/// Removes fenced code blocks (```` ```...``` ```` / `~~~...~~~`), indented code
/// blocks (4+ spaces or tab after a blank line), horizontal rules (`---`, `***`,
/// `___`), and standalone code signature lines.
pub fn extract_lsp_prose_segments(markdown: &str) -> Vec<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();

    let mut active_fence: Option<(char, usize)> = None;
    let mut prev_blank = true;
    let mut in_indented_code = false;

    for raw_line in markdown.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();

        if let Some((fence_char, fence_len)) = active_fence {
            if is_closing_fence(trimmed, fence_char, fence_len) {
                active_fence = None;
                prev_blank = true;
            }
            continue;
        }

        if trimmed.is_empty() {
            flush_segment(&mut current, &mut segments);
            prev_blank = true;
            in_indented_code = false;
            continue;
        }

        let is_indented = is_indented_code_line(line);
        if is_indented
            && !crate::merge::is_markdown_list_item(trimmed)
            && (prev_blank || in_indented_code)
        {
            flush_segment(&mut current, &mut segments);
            in_indented_code = true;
            prev_blank = false;
            continue;
        }
        in_indented_code = false;

        if !is_indented
            && let Some((fence_char, fence_len)) = opening_fence(trimmed)
        {
            flush_segment(&mut current, &mut segments);
            active_fence = Some((fence_char, fence_len));
            prev_blank = false;
            continue;
        }

        if is_horizontal_rule(trimmed) || is_standalone_signature(trimmed) {
            flush_segment(&mut current, &mut segments);
            prev_blank = false;
            continue;
        }

        current.push(trimmed);
        prev_blank = false;
    }

    flush_segment(&mut current, &mut segments);
    segments
}

/// Strip code blocks, horizontal rules, and standalone signatures from LSP hover Markdown,
/// returning clean prose joined with blank lines.
pub fn clean_lsp_markdown(markdown: &str) -> String {
    extract_lsp_prose_segments(markdown).join("\n\n")
}

fn flush_segment(current: &mut Vec<&str>, segments: &mut Vec<String>) {
    if !current.is_empty() {
        segments.push(current.join("\n"));
        current.clear();
    }
}

fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark §4.5: backtick fence info strings cannot contain backticks;
    // otherwise lines like ```foo``` are inline code spans.
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && trimmed[count * fence_char.len_utf8()..].trim().is_empty()
}

fn is_indented_code_line(line: &str) -> bool {
    let mut col = 0_usize;
    for ch in line.chars() {
        match ch {
            ' ' => col += 1,
            '\t' => col += 4 - (col % 4),
            _ => break,
        }
        if col >= 4 {
            return true;
        }
    }
    false
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(marker) = chars.next() else {
        return false;
    };
    if !matches!(marker, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1_usize;
    for ch in chars {
        if ch != marker {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn is_standalone_signature(trimmed: &str) -> bool {
    if trimmed.starts_with('#') {
        return false;
    }
    if LSP_ROLE_PREFIX_RE.is_match(trimmed) {
        return true;
    }
    KEYWORD_SIGNATURE_RE.is_match(trimmed)
        && has_code_syntax(trimmed)
        && !looks_like_sentence(trimmed)
}

fn has_code_syntax(text: &str) -> bool {
    text.chars()
        .any(|ch| matches!(ch, '(' | '{' | ':' | '=' | '<' | '>' | ';'))
        || text.contains("->")
        || text.contains("=>")
}

fn looks_like_sentence(text: &str) -> bool {
    let ends_like_sentence = matches!(
        text.chars().next_back(),
        Some('.' | '?' | '!' | '。' | '？' | '！')
    );
    if !ends_like_sentence {
        return false;
    }
    let has_cjk = text.chars().any(crate::filter::is_cjk);
    if has_cjk {
        text.chars().count() >= 6
    } else {
        text.split_whitespace().count() >= 5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_rust_analyzer_hover_code_and_keeps_prose() {
        let md = "\
```rust
alloc::vec::Vec
pub fn push(&mut self, value: T)
```

---

Appends an element to the back of a collection.

# Panics

Panics if the new capacity exceeds `isize::MAX` bytes.";

        let cleaned = clean_lsp_markdown(md);
        assert!(
            !cleaned.contains("pub fn push"),
            "code fence stripped: {cleaned}"
        );
        assert!(
            !cleaned.contains("---"),
            "horizontal rule stripped: {cleaned}"
        );
        assert!(
            cleaned.contains("Appends an element to the back of a collection."),
            "prose kept: {cleaned}"
        );
        assert!(cleaned.contains("# Panics"), "doc heading kept: {cleaned}");
        assert!(
            cleaned.contains("Panics if the new capacity exceeds `isize::MAX` bytes."),
            "panics prose kept: {cleaned}"
        );
    }

    #[test]
    fn strips_typescript_hover_signature_and_indented_code() {
        let md = "\
```typescript
(method) Array<number>.push(...items: number[]): number
```
---
Appends new elements to the end of an array.

    const n = [1, 2].push(3);

Returns the new length of the array.";

        let segments = extract_lsp_prose_segments(md);
        assert_eq!(
            segments,
            vec![
                "Appends new elements to the end of an array.",
                "Returns the new length of the array.",
            ],
            "only prose segments returned"
        );
    }

    #[test]
    fn strips_standalone_signature_header() {
        let md = "(method) Logger.info(msg: string): void\n\nLogs an informational message.";
        let cleaned = clean_lsp_markdown(md);
        assert_eq!(
            cleaned, "Logs an informational message.",
            "standalone signature header stripped"
        );
    }

    #[test]
    fn preserves_inline_backtick_lines_prose_keywords_and_nested_lists() {
        let md = "\
```foo``` is an inline syntax example.

type checking failed.

class of errors

static methods cannot access this

- First item

    - Nested item explaining behavior

    1. Numbered nested item";

        let cleaned = clean_lsp_markdown(md);
        assert!(
            cleaned.contains("```foo``` is an inline syntax example."),
            "inline triple-backtick span must not open a fence: {cleaned}"
        );
        assert!(
            cleaned.contains("type checking failed."),
            "short prose starting with 'type ' preserved: {cleaned}"
        );
        assert!(
            cleaned.contains("class of errors"),
            "prose starting with 'class ' preserved: {cleaned}"
        );
        assert!(
            cleaned.contains("static methods cannot access this"),
            "prose starting with 'static ' preserved: {cleaned}"
        );
        assert!(
            cleaned.contains("- Nested item explaining behavior"),
            "indented nested bullet preserved: {cleaned}"
        );
        assert!(
            cleaned.contains("1. Numbered nested item"),
            "indented nested ordered item preserved: {cleaned}"
        );

        let mixed = "  \tlet x = 1;\n\ntype 参数: 用于配置选项。";
        let cleaned_mixed = clean_lsp_markdown(mixed);
        assert!(
            !cleaned_mixed.contains("let x = 1;"),
            "mixed space+tab indented code line stripped: {cleaned_mixed}"
        );
        assert!(
            cleaned_mixed.contains("type 参数: 用于配置选项。"),
            "CJK sentence ending with 。 preserved: {cleaned_mixed}"
        );
    }

    #[test]
    fn indented_code_fence_does_not_swallow_following_prose() {
        let md = "\
Intro paragraph.

    ```rust
    let x = 1;

Following prose must not be swallowed.

More prose here.";
        let segments = extract_lsp_prose_segments(md);
        assert_eq!(
            segments,
            vec![
                "Intro paragraph.",
                "Following prose must not be swallowed.",
                "More prose here.",
            ],
            "4-space indented fence must be treated as indented code, not open a fence"
        );
    }
}
