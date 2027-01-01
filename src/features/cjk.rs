//! Post-translation CJK Markdown emphasis and fullwidth punctuation repair helpers.

use std::borrow::Cow;

use super::markdown::{
    ordered_list_prefix_len, skip_backtick_run_or_span, skip_code_or_link_dest,
    skip_inline_code_span, skip_markdown_link_dest,
};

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

#[derive(Clone, Copy)]
enum BoldPad {
    None,
    Before,
    After,
}

fn push_bold_edit(
    out: &mut Option<String>,
    text: &str,
    copied_up_to: &mut usize,
    slice_end: usize,
    pad: BoldPad,
    next_copied: usize,
) {
    let buf = out.get_or_insert_with(|| {
        let mut s = String::with_capacity(text.len() + 8);
        s.push_str(&text[..*copied_up_to]);
        s
    });
    buf.push_str(&text[*copied_up_to..slice_end]);
    if matches!(pad, BoldPad::Before) {
        buf.push(' ');
    }
    buf.push_str("**");
    if matches!(pad, BoldPad::After) {
        buf.push(' ');
    }
    *copied_up_to = next_copied;
}

fn process_bold_marker(
    text: &str,
    i: usize,
    after: &str,
    in_bold: &mut bool,
    out: &mut Option<String>,
    copied_up_to: &mut usize,
) -> usize {
    if *in_bold {
        *in_bold = false;
        let end_ws_start = text[..i].trim_end_matches(' ').len();
        let had_trailing_space = end_ws_start < i;
        let need_space_after = matches!(
            (text[..end_ws_start].chars().next_back(), after.chars().next()),
            (Some(prev), Some(next))
                if is_cjk_or_ascii_punct(prev)
                    && !next.is_whitespace()
                    && !is_cjk_or_ascii_punct(next)
        );
        if had_trailing_space || need_space_after {
            let pad = if need_space_after {
                BoldPad::After
            } else {
                BoldPad::None
            };
            push_bold_edit(out, text, copied_up_to, end_ws_start, pad, i + 2);
        }
        return i + 2;
    }

    let prev_ws = text[..i]
        .chars()
        .next_back()
        .is_some_and(char::is_whitespace);
    let next_ws = after.chars().next().is_some_and(char::is_whitespace);
    let can_open = if prev_ws && next_ws {
        isolated_double_star_opens_bold(after)
    } else {
        has_nonempty_closing_double_star(after)
    };
    if !can_open {
        // Unmatched `**`, empty `**  **`, or operator like `2 ** 8`: leave untouched.
        return i + 2;
    }
    let ws_len = after.len() - after.trim_start_matches(' ').len();
    let need_space_before = matches!(
        (text[..i].chars().next_back(), after[ws_len..].chars().next()),
        (Some(prev), Some(next))
            if !prev.is_whitespace()
                && !is_cjk_or_ascii_punct(prev)
                && is_cjk_or_ascii_punct(next)
    );
    *in_bold = true;
    if need_space_before || ws_len > 0 {
        let pad = if need_space_before {
            BoldPad::Before
        } else {
            BoldPad::None
        };
        push_bold_edit(out, text, copied_up_to, i, pad, i + 2 + ws_len);
        i + 2 + ws_len
    } else {
        i + 2
    }
}

fn fix_cjk_bold_delimiters(text: &str) -> Cow<'_, str> {
    if !text.contains("**") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied_up_to = 0_usize;
    let mut i = 0_usize;
    let mut in_bold = false;

    while i < bytes.len() {
        if let Some(end) = skip_code_or_link_dest(bytes, i) {
            i = end;
            continue;
        }
        let rest = &text[i..];
        if rest.starts_with("***") {
            i += bytes[i..].iter().take_while(|&&b| b == b'*').count();
            continue;
        }
        if let Some(after) = rest.strip_prefix("**") {
            i = process_bold_marker(text, i, after, &mut in_bold, &mut out, &mut copied_up_to);
            continue;
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied_up_to..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn is_blank_line_break(bytes: &[u8], i: usize) -> bool {
    let mut j = match bytes.get(i) {
        Some(b'\r') if bytes.get(i + 1) == Some(&b'\n') => i + 2,
        Some(b'\n' | b'\r') => i + 1,
        _ => return false,
    };
    while matches!(bytes.get(j), Some(b' ' | b'\t')) {
        j += 1;
    }
    matches!(bytes.get(j), Some(b'\n' | b'\r'))
}

#[derive(Debug, Clone, Copy)]
struct DoubleStarScan {
    count: usize,
    first_valid_closing: bool,
    first_closing_preceded_by_ws: bool,
}

fn scan_double_stars_before_blank(after: &str) -> DoubleStarScan {
    let bytes = after.as_bytes();
    let mut i = 0_usize;
    let mut saw_non_ws = false;
    let mut count = 0_usize;
    let mut first_valid_closing = false;
    let mut first_closing_preceded_by_ws = false;

    while i < bytes.len() {
        if is_blank_line_break(bytes, i) {
            break;
        }
        if let Some(end) = skip_code_or_link_dest(bytes, i) {
            i = end;
            saw_non_ws = true;
            continue;
        }
        let rest = &after[i..];
        if rest.starts_with("***") {
            i += bytes[i..].iter().take_while(|&&b| b == b'*').count();
            saw_non_ws = true;
            continue;
        }
        if rest.starts_with("**") {
            if count == 0 {
                first_valid_closing = saw_non_ws;
                first_closing_preceded_by_ws = after[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            }
            count += 1;
            i += 2;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        if !ch.is_whitespace() {
            saw_non_ws = true;
        }
        i += ch.len_utf8();
    }
    DoubleStarScan {
        count,
        first_valid_closing,
        first_closing_preceded_by_ws,
    }
}

/// Check whether `after` contains a matching closing `**` with at least one non-whitespace
/// character inside, outside inline code spans, `***+` runs, and before a blank-line break.
fn has_nonempty_closing_double_star(after: &str) -> bool {
    let scan = scan_double_stars_before_blank(after);
    scan.count > 0 && scan.first_valid_closing
}

/// For a `**` surrounded by whitespace on both sides, only treat it as opening bold when the
/// remaining non-code `**` count before the next blank line is odd and its matching `**` is
/// preceded by whitespace (protecting expressions like `计算 2 ** 8，**注意：**不能溢出`).
fn isolated_double_star_opens_bold(after: &str) -> bool {
    let scan = scan_double_stars_before_blank(after);
    scan.first_valid_closing && scan.count % 2 == 1 && scan.first_closing_preceded_by_ws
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
                | '—'
                | '…'
                | '·'
                | '～'
                | '［'
                | '］'
                | '〈'
                | '〉'
                | '〔'
                | '〕'
        )
}

const fn is_cjk_no_space_before(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '：'
            | '；'
            | '、'
            | '！'
            | '？'
            | '）'
            | '】'
            | '》'
            | '”'
            | '’'
            | '」'
            | '』'
    )
}

const fn is_cjk_no_space_after(ch: char) -> bool {
    matches!(
        ch,
        '（' | '【' | '《' | '、' | '：' | '，' | '；' | '“' | '‘' | '「' | '『'
    )
}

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

fn is_nonempty_inline_ws(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b' ' || b == b'\t')
}

/// Check if the current output line ends with a Markdown structural prefix (ATX heading,
/// nested blockquote, list marker, or whitespace-only indent) so we never eat structural spaces
/// before CJK punctuation.
fn ends_with_markdown_line_prefix(out: &str) -> bool {
    let line = out.rsplit(['\n', '\r']).next().unwrap_or(out);
    let mut rest = line.trim_start_matches([' ', '\t']);
    if rest.is_empty() {
        return true;
    }
    while let Some(after) = rest.strip_prefix('>') {
        rest = after.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return true;
        }
    }
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && is_nonempty_inline_ws(&rest[hashes..]) {
        return true;
    }
    if rest
        .strip_prefix(['-', '*', '+'])
        .is_some_and(is_nonempty_inline_ws)
    {
        return true;
    }
    ordered_list_prefix_len(rest)
        .is_some_and(|n| rest[n..].bytes().all(|b| b == b' ' || b == b'\t'))
}

/// Strip spurious ASCII spaces injected by MT around `<span class="notranslate">` next to CJK
/// fullwidth punctuation (e.g. ``[`Arc`](url) ：`` -> ``[`Arc`](url)：``) and close unclosed `（`
/// dropped by MT right after a protected code/link span (e.g.
/// ``（如[`AtomicBool::new`](url)进行初始化。`` -> ``（如[`AtomicBool::new`](url)）进行初始化。``).
pub(crate) fn normalize_cjk_translation_punctuation(text: &str) -> Cow<'_, str> {
    let needs_space_pass = has_adjacent_cjk_punct_space(text);
    if !needs_space_pass {
        return repair_unclosed_cjk_open_paren(text).map_or(Cow::Borrowed(text), Cow::Owned);
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0_usize;
    let mut changed = false;

    while i < bytes.len() {
        if let Some(end) = skip_code_or_link_dest(bytes, i) {
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        let ch = text[i..].chars().next().unwrap_or(' ');
        if is_cjk_no_space_before(ch) && !ends_with_markdown_line_prefix(&out) {
            while out.ends_with(' ') {
                out.pop();
                changed = true;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
        if is_cjk_no_space_after(ch) {
            let mut probe = i;
            while bytes.get(probe) == Some(&b' ') {
                probe += 1;
            }
            if probe > i && !matches!(bytes.get(probe), Some(b'\n' | b'\r')) {
                i = probe;
                changed = true;
            }
        }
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

/// Skip a Markdown inline/reference link `[...](...)`, `[foo][bar]`, or inline code span `` `...` ``.
fn skip_code_or_link_span(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(pos) == Some(&b'`') {
        return skip_inline_code_span(bytes, pos);
    }
    if bytes.get(pos) == Some(&b'[') {
        let mut j = pos + 1;
        let mut bracket_depth = 1_usize;
        while j < bytes.len() {
            if bytes[j] == b'\\' && bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
                j += 2;
                continue;
            }
            if bytes[j] == b'`' {
                j = skip_backtick_run_or_span(bytes, j);
                continue;
            }
            if bytes[j] == b'[' {
                bracket_depth += 1;
                j += 1;
                continue;
            }
            if bytes[j] == b']' {
                bracket_depth -= 1;
                if bracket_depth > 0 {
                    j += 1;
                    continue;
                }
                if let Some(end) = skip_markdown_link_dest(bytes, j) {
                    return Some(end);
                }
                // Full reference link `[foo][bar]`.
                if bytes.get(j + 1) == Some(&b'[') {
                    let mut k = j + 2;
                    while k < bytes.len() && !matches!(bytes[k], b']' | b'\n' | b'\r') {
                        if bytes[k] == b'\\'
                            && bytes.get(k + 1).is_some_and(u8::is_ascii_punctuation)
                        {
                            k += 2;
                            continue;
                        }
                        k += 1;
                    }
                    if bytes.get(k) == Some(&b']') {
                        return Some(k + 1);
                    }
                }
                return Some(j + 1);
            }
            if matches!(bytes[j], b'\n' | b'\r') {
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
    let mut depth = 0_usize;
    let mut first_open_pos = 0_usize;
    let mut ascii_open = 0_usize;
    let mut ascii_close = 0_usize;
    let mut i = 0_usize;

    while i < bytes.len() {
        if let Some(end) = skip_code_or_link_dest(bytes, i) {
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        if ch == '（' {
            if depth == 0 {
                first_open_pos = i;
            }
            depth += 1;
        } else if ch == '）' {
            depth = depth.saturating_sub(1);
        } else if ch == '(' {
            ascii_open += 1;
        } else if ch == ')' {
            ascii_close += 1;
        }
        i += ch.len_utf8();
    }

    if depth != 1 {
        return None;
    }
    let after_open = first_open_pos + '（'.len_utf8();
    let rest = &text[after_open..];

    let intro_len = ["例如", "比如", "诸如", "如"]
        .iter()
        .find_map(|prefix| rest.starts_with(prefix).then_some(prefix.len()))?;
    let mut cursor = after_open + intro_len;
    loop {
        let tail = &text[cursor..];
        if let Some(p) = ["，", "：", ",", ":"].iter().find(|p| tail.starts_with(*p)) {
            cursor += p.len();
        } else if let Some(b' ') = bytes.get(cursor) {
            cursor += 1;
        } else {
            break;
        }
    }
    let mut end_of_items = skip_code_or_link_span(text, cursor)?;
    loop {
        let mut sep_start = end_of_items;
        while bytes.get(sep_start) == Some(&b' ') {
            sep_start += 1;
        }
        let tail = &text[sep_start..];
        let sep_len = ["、", "，", "以及", "及", "或", "和", ","]
            .iter()
            .find_map(|sep| tail.starts_with(sep).then_some(sep.len()));
        let Some(sep) = sep_len else {
            break;
        };
        let mut next = sep_start + sep;
        while bytes.get(next) == Some(&b' ') {
            next += 1;
        }
        if let Some(next_end) = skip_code_or_link_span(text, next) {
            end_of_items = next_end;
        } else {
            break;
        }
    }

    let mut probe = end_of_items;
    while bytes.get(probe) == Some(&b' ') {
        probe += 1;
    }
    let after_close = if bytes.get(probe) == Some(&b')') && ascii_close > ascii_open {
        probe + 1
    } else if text[probe..].chars().next().is_some_and(|c| !c.is_ascii()) {
        probe
    } else {
        end_of_items
    };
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
    fn emphasis_fixer_preserves_unmatched_power_operator_and_borrows_when_clean() {
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("2 ** 8 = 256"),
                Cow::Borrowed("2 ** 8 = 256")
            ),
            "unmatched ** must borrow without allocating"
        );
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("**粗体** 文本"),
                Cow::Borrowed("**粗体** 文本")
            ),
            "already clean bold must borrow without allocating"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("2 ** 8 and `**ptr`"),
            "2 ** 8 and `**ptr`"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("a **  ** b"),
            "a **  ** b",
            "whitespace-only **  ** must be left untouched"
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
        assert_eq!(
            fix_cjk_markdown_emphasis("计算 2 ** 8，**注意：**不能溢出"),
            "计算 2 ** 8，**注意：** 不能溢出",
            "power operator ** must not pair with a later bold opener"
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
            normalize_cjk_translation_punctuation("- ”保留”\n## ”标题”\n> - ”条目”"),
            "- ”保留”\n## ”标题”\n> - ”条目”",
            "Markdown structural prefix spaces before CJK closing quotes must be preserved"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("注意：  \n下一行"),
            "注意：  \n下一行",
            "trailing Markdown hard break spaces after CJK colon must be preserved"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("保留 `a ： b` 和 [链接](https://example.com/a)"),
            "保留 `a ： b` 和 [链接](https://example.com/a)"
        );
    }

    #[test]
    fn normalize_cjk_punctuation_borrows_without_allocation_when_already_clean() {
        let clean = "线程安全的引用计数指针，包括 `AtomicBool`、`AtomicIsize` 等（详见 [`Arc`](file:///sync.rs)）。";
        assert!(
            matches!(
                normalize_cjk_translation_punctuation(clean),
                Cow::Borrowed(_)
            ),
            "clean text must borrow without allocation"
        );
    }

    #[test]
    fn repair_unclosed_cjk_paren_handles_comma_intro_and_reference_links() {
        let multi = "支持多种原子类型（如 `AtomicBool`、`AtomicUsize` 和 [`AtomicPtr`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicPtr.html)用于无锁编程。";
        assert_eq!(
            normalize_cjk_translation_punctuation(multi),
            "支持多种原子类型（如 `AtomicBool`、`AtomicUsize` 和 [`AtomicPtr`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicPtr.html)）用于无锁编程。"
        );

        let comma_intro = "支持异步原语（例如，[`Mutex`][m]，`RwLock` 以及 `Notify`用于并发。";
        assert_eq!(
            normalize_cjk_translation_punctuation(comma_intro),
            "支持异步原语（例如，[`Mutex`][m]，`RwLock` 以及 `Notify`）用于并发。",
            "must support （例如，, full reference link [foo][bar], ，, and 以及"
        );

        let balanced = "原子类型（如 `AtomicBool`）可用于静态变量。";
        assert_eq!(normalize_cjk_translation_punctuation(balanced), balanced);
    }

    #[test]
    fn repair_unclosed_cjk_open_paren_avoids_doubling_mixed_ascii_close() {
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool`)。").as_deref(),
            Some("（如 `AtomicBool`）。")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool` ) 进行初始化").as_deref(),
            Some("（如 `AtomicBool`） 进行初始化")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("(说明（如 `foo`)").as_deref(),
            Some("(说明（如 `foo`）)")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool` 进行初始化").as_deref(),
            Some("（如 `AtomicBool`）进行初始化"),
            "space before CJK continuation is trimmed when closing dropped paren"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool` is used").as_deref(),
            Some("（如 `AtomicBool`） is used"),
            "trailing space before ASCII continuation is preserved when no ')' is consumed"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 [[u8; 4]](https://example.com)进行初始化")
                .as_deref(),
            Some("（如 [[u8; 4]](https://example.com)）进行初始化"),
            "nested brackets inside link label must stay intact"
        );
    }

    #[test]
    fn repair_unclosed_cjk_open_paren_tracks_nested_and_preceding_parens_without_stack() {
        assert_eq!(
            repair_unclosed_cjk_open_paren("（已闭合）说明（如 `foo` 继续").as_deref(),
            Some("（已闭合）说明（如 `foo`）继续"),
            "sole unclosed paren after an earlier balanced pair must be repaired"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("多余）说明（如 `foo` 继续").as_deref(),
            Some("多余）说明（如 `foo`）继续"),
            "stray closing paren before sole unclosed opener must not hide the opener"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `foo`（嵌套）继续").as_deref(),
            Some("（如 `foo`）（嵌套）继续"),
            "balanced nested paren inside sole unclosed opener must preserve outer open position"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `foo`（未闭合"),
            None,
            "depth 2 unclosed parens must not be repaired"
        );
    }

    #[test]
    fn bold_fixer_stops_at_whitespace_blank_lines_and_cr_cr_breaks() {
        assert_eq!(
            fix_cjk_markdown_emphasis("foo **bar\n \n**示例：**使用"),
            "foo **bar\n \n**示例：** 使用",
            "whitespace-only blank line must separate unmatched ** from later bold"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("foo **bar\n\t  \r\n**示例：**使用"),
            "foo **bar\n\t  \r\n**示例：** 使用",
            "mixed whitespace + CRLF blank line must separate unmatched **"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("foo **bar\r\r**示例：**使用"),
            "foo **bar\r\r**示例：** 使用",
            "standalone CR-CR blank line must separate unmatched **"
        );
    }

    #[test]
    fn normalize_cjk_punctuation_preserves_multi_space_prefixes_and_tab_blockquotes() {
        let input = "##  ”标题”\n-  ”保留”\n*   ”保留”\n+  ”保留”\n1.  ”条目”\n1.\t ”条目”\n>\t ”引用”\n>\t -  ”嵌套”\n> 普通 ”文本”";
        let expected = "##  ”标题”\n-  ”保留”\n*   ”保留”\n+  ”保留”\n1.  ”条目”\n1.\t ”条目”\n>\t ”引用”\n>\t -  ”嵌套”\n> 普通”文本”";
        assert_eq!(
            normalize_cjk_translation_punctuation(input),
            expected,
            "multi-space headings, lists, and tab blockquotes must keep structural whitespace"
        );
    }

    #[test]
    fn link_dest_and_span_skip_escaped_parens_and_stop_at_cr() {
        let escaped_close = "[fn](https://example.com/a\\)b) ：说明";
        assert_eq!(
            normalize_cjk_translation_punctuation(escaped_close),
            "[fn](https://example.com/a\\)b)：说明",
            "escaped ) inside link destination must stay part of the link"
        );
        let escaped_open = "[fn](https://example.com/a\\(b) ：说明";
        assert_eq!(
            normalize_cjk_translation_punctuation(escaped_open),
            "[fn](https://example.com/a\\(b)：说明",
            "escaped ( inside link destination must not unbalance paren depth"
        );
        let escaped_backslash = "[fn](https://example.com/a\\\\) ：说明";
        assert_eq!(
            normalize_cjk_translation_punctuation(escaped_backslash),
            "[fn](https://example.com/a\\\\)：说明",
            "escaped backslash before ) must still close link destination"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 [fn](https://example.com/a\\)b)进行初始化")
                .as_deref(),
            Some("（如 [fn](https://example.com/a\\)b)）进行初始化"),
            "repair_unclosed_cjk_open_paren must skip link destinations containing escaped parens"
        );
        assert_eq!(
            skip_markdown_link_dest(b"](https://example.com/a\rb)", 0),
            None,
            "standalone CR must terminate link destination scanning"
        );
        assert_eq!(
            skip_code_or_link_span("[foo\rbar](https://example.com)", 0),
            None,
            "standalone CR must terminate link label scanning"
        );
        assert_eq!(
            skip_code_or_link_span("[foo][bar\rbaz]", 0),
            Some(5),
            "standalone CR in reference label must not consume across line break"
        );
    }

    #[test]
    fn fix_cjk_markdown_emphasis_trims_inner_spaces_skips_links_and_triple_stars() {
        assert_eq!(fix_cjk_markdown_emphasis("** 示例 **"), "**示例**");
        assert_eq!(
            fix_cjk_markdown_emphasis("使用** （重要） **功能"),
            "使用 **（重要）** 功能"
        );
        assert_eq!(fix_cjk_markdown_emphasis("**粗体 **。"), "**粗体**。");
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("***重要*** 与 ****"),
                Cow::Borrowed("***重要*** 与 ****")
            ),
            "triple and quadruple asterisk runs must stay untouched and borrowed"
        );
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("[link](https://example.com/**示例：**测试)"),
                Cow::Borrowed(_)
            ),
            "bold markers inside link destination must stay untouched"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("说明 ** 粗体 ** 文本"),
            "说明 **粗体** 文本",
            "isolated ** with odd remaining count and spaced closer opens bold"
        );
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("前文 **未闭合"),
                Cow::Borrowed("前文 **未闭合")
            ),
            "unclosed ** at EOF must borrow unchanged"
        );
    }

    #[test]
    fn normalize_cjk_translation_punctuation_covers_all_punct_crlf_and_paren_repair_edges() {
        assert_eq!(
            normalize_cjk_translation_punctuation(
                "甲 ， 乙 。 （ 丙 ） 【 丁 】 《 戊 》 ； ： 、 ！ ？ “ 引 ” ‘ 单 ’ 「 角 」 『 双 』"
            ),
            "甲，乙。 （丙） 【丁】 《戊》；：、！？ “引” ‘单’ 「角」 『双』"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("注意：  \r\n下一行\r提示： \r末行"),
            "注意：  \r\n下一行\r提示： \r末行",
            "spaces immediately before CRLF or standalone CR must be preserved"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("前文\r- ”项”\r> ## ”题”"),
            "前文\r- ”项”\r> ## ”题”",
            "structural Markdown prefixes after standalone CR must keep space"
        );

        assert_eq!(
            repair_unclosed_cjk_open_paren("（比如：`foo` 或 `bar`继续").as_deref(),
            Some("（比如：`foo` 或 `bar`）继续")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（诸如 `a` 及 `b`, `c`说明").as_deref(),
            Some("（诸如 `a` 及 `b`, `c`）说明")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("`（` （如 `foo`继续").as_deref(),
            Some("`（` （如 `foo`）继续"),
            "fullwidth paren inside code span must not throw off paren balance"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 [a][b\\]c] 和 [`x]`]进行").as_deref(),
            Some("（如 [a][b\\]c] 和 [`x]`]）进行"),
            "escaped bracket in ref link and code span in label must parse cleanly"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `a` （如 `b`"),
            None,
            "multiple unclosed fullwidth parens must not guess"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（普通未闭合说明"),
            None,
            "unclosed paren without example intro must not be altered"
        );
    }

    #[test]
    fn emphasis_and_punct_normalizers_handle_unclosed_backtick_and_clean_code_span_borrowing() {
        assert_eq!(
            fix_cjk_markdown_emphasis("prefix ` **示例：**使用"),
            "prefix ` **示例：** 使用",
            "unclosed literal backtick must not swallow subsequent bold delimiter repair"
        );
        assert!(
            matches!(
                normalize_cjk_translation_punctuation("保留 `a ： b`"),
                Cow::Borrowed("保留 `a ： b`")
            ),
            "CJK punctuation spaces only inside code spans must return Cow::Borrowed"
        );
        assert!(
            matches!(
                normalize_cjk_translation_punctuation("保留 [link](https://example.com/a ： b)"),
                Cow::Borrowed("保留 [link](https://example.com/a ： b)")
            ),
            "CJK punctuation spaces only inside link destination must return Cow::Borrowed"
        );
    }
}
