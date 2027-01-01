//! Terminal display-width truncation and column-wrapping helpers for feature labels.

use rstrans_extract::split_lines_all_eols;
use unicode_width::UnicodeWidthChar;

#[derive(Default)]
struct DisplayWidthTracker {
    prev_was_zwj: bool,
}

impl DisplayWidthTracker {
    fn reset(&mut self) {
        self.prev_was_zwj = false;
    }

    fn step(&mut self, ch: char) -> (char, usize) {
        let normalized = if ch == '\t' { ' ' } else { ch };
        let width = if self.prev_was_zwj {
            // ZWJ-joined emoji sequences share the base glyph width in terminals.
            0
        } else {
            char_display_width(normalized)
        };
        self.prev_was_zwj = normalized == '\u{200D}';
        (normalized, width)
    }

    const fn in_zwj(&self) -> bool {
        self.prev_was_zwj
    }
}

fn char_display_width(ch: char) -> usize {
    if matches!(ch, '\u{1F3FB}'..='\u{1F3FF}') {
        0
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

fn trim_trailing_whitespace(buf: &mut String) {
    let trimmed = buf.trim_end().len();
    buf.truncate(trimmed);
}

/// Collapse multiline text to a single line and truncate cleanly by terminal display columns
/// (CJK characters count as 2 columns), appending `…` only when the text exceeds `max_cols`.
///
/// Normalizes `\t` to a single space and avoids splitting combining marks or ZWJ sequences.
pub(super) fn truncate_single_line(text: &str, max_cols: usize) -> String {
    let unlimited = max_cols == 0;
    let effective_max = if unlimited {
        usize::MAX
    } else {
        max_cols.max(8)
    };
    let ellipsis_limit = effective_max.saturating_sub(1);
    let cap = if unlimited {
        text.len()
    } else {
        text.len().min(effective_max.saturating_mul(4))
    };
    let mut out = String::with_capacity(cap);
    let mut width = 0_usize;
    let mut need_space = false;
    let mut tracker = DisplayWidthTracker::default();
    let mut last_ellipsis_end = 0_usize;

    for line in split_lines_all_eols(text)
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        if need_space {
            if !unlimited && width.saturating_add(1) > effective_max {
                out.truncate(last_ellipsis_end);
                trim_trailing_whitespace(&mut out);
                out.push('…');
                return out;
            }
            out.push(' ');
            width += 1;
            tracker.reset();
            if width <= ellipsis_limit {
                last_ellipsis_end = out.len();
            }
        }
        for ch in line.chars() {
            let (normalized_ch, ch_width) = tracker.step(ch);
            if !unlimited && width.saturating_add(ch_width) > effective_max {
                out.truncate(last_ellipsis_end);
                trim_trailing_whitespace(&mut out);
                out.push('…');
                return out;
            }
            out.push(normalized_ch);
            width += ch_width;
            if !tracker.in_zwj() && width <= ellipsis_limit {
                last_ellipsis_end = out.len();
            }
        }
        need_space = true;
    }

    out
}

/// Wrap translated text into at most `max_lines` lines using `max_cols` as the wrap width
/// (`0` disables column wrapping and only splits on explicit newlines), keeping the complete
/// remaining text on the final line without appending `…`.
pub(super) fn wrap_to_lines_full(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    if max_lines == 1 {
        let single = truncate_single_line(text, 0);
        return if single.is_empty() {
            Vec::new()
        } else {
            vec![single]
        };
    }

    let wrap_width = if max_cols == 0 {
        usize::MAX
    } else {
        max_cols.max(12)
    };
    let mut lines: Vec<String> = Vec::with_capacity(max_lines.min(64));
    let mut current = String::new();
    let mut current_width = 0_usize;
    let mut overflow_started = false;

    for raw_line in split_lines_all_eols(text) {
        let trimmed = raw_line.trim();
        if !current.is_empty() {
            if lines.len() + 1 < max_lines {
                trim_trailing_whitespace(&mut current);
                lines.push(std::mem::take(&mut current));
                current_width = 0;
                if lines.len() + 1 >= max_lines {
                    overflow_started = true;
                }
            } else {
                overflow_started = true;
            }
        }
        if trimmed.is_empty() {
            continue;
        }
        if overflow_started && !current.is_empty() {
            current.push(' ');
            current_width += 1;
        }

        let mut tracker = DisplayWidthTracker::default();
        for ch in trimmed.chars() {
            let (normalized_ch, ch_width) = tracker.step(ch);
            if current_width == 0 && normalized_ch.is_whitespace() {
                continue;
            }

            if !overflow_started
                && current_width > 0
                && current_width.saturating_add(ch_width) > wrap_width
            {
                trim_trailing_whitespace(&mut current);
                lines.push(std::mem::take(&mut current));
                current_width = 0;
                if lines.len() + 1 >= max_lines {
                    overflow_started = true;
                }
                if normalized_ch.is_whitespace() {
                    continue;
                }
            }
            current.push(normalized_ch);
            current_width += ch_width;
        }
    }
    if !current.is_empty() {
        trim_trailing_whitespace(&mut current);
        lines.push(current);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_cjk_by_display_width() {
        let s = truncate_single_line("第一行注释\n第二行非常长非常长的中文描述", 12);
        assert!(s.ends_with('…'), "long line must end with ellipsis: {s}");
        assert!(s.starts_with("第一行"), "prefix should be kept: {s}");
    }

    #[test]
    fn does_not_truncate_exact_fit_strings() {
        assert_eq!(
            truncate_single_line("1234567890", 10),
            "1234567890",
            "exact-fit ASCII string must not be truncated"
        );
        assert_eq!(
            truncate_single_line("一二三四五", 10),
            "一二三四五",
            "exact-fit CJK string (10 cols) must not be truncated"
        );
    }

    #[test]
    fn truncate_normalizes_tabs_and_preserves_zwj_and_combining_marks() {
        assert_eq!(
            truncate_single_line("a\tb\tc", 20),
            "a b c",
            "tabs must normalize to spaces"
        );
        // Combining acute accent after 'e' must not be split off.
        let combining = "1234567e\u{0301}tail";
        let truncated = truncate_single_line(combining, 9);
        assert!(
            !truncated.ends_with("e…"),
            "must not split combining mark from base char: {truncated:?}"
        );
        // ZWJ family/astronaut emoji must not be cut mid-sequence.
        let zwj = "1234567\u{1F469}\u{200D}\u{1F680}end";
        let trunc_zwj = truncate_single_line(zwj, 9);
        assert!(
            !trunc_zwj.contains("\u{1F469}…") && !trunc_zwj.contains("\u{200D}…"),
            "must not split ZWJ sequence: {trunc_zwj:?}"
        );
    }

    #[test]
    fn keeps_short_multiline_text_without_ellipsis() {
        let s = truncate_single_line("  line one  \n\n  line two  ", 40);
        assert_eq!(s, "line one line two", "short multiline must join cleanly");
    }

    #[test]
    fn handles_empty_and_whitespace_only_text() {
        assert_eq!(
            truncate_single_line("  \n\t\n  ", 20),
            "",
            "whitespace-only input should return empty string"
        );
    }

    #[test]
    fn zero_max_cols_disables_truncation_and_wrap_to_lines_respects_budget() {
        let long = "第一段较长的中文说明用于测试不截断模式\n第二段内容紧随其后";
        let full = truncate_single_line(long, 0);
        assert!(!full.ends_with('…'), "max_cols=0 must not truncate");
        assert!(full.contains("第一段") && full.contains("第二段"));

        let wrapped = wrap_to_lines_full("第一段中文说明\n\n第二段中文说明", 20, 4);
        assert_eq!(wrapped, vec!["第一段中文说明", "第二段中文说明"]);

        let folded = wrap_to_lines_full("一二三四五六七八九十\n\n第二段\n\n第三段", 16, 2);
        assert_eq!(folded.len(), 2, "must cap at max_lines=2");
        assert_eq!(folded[0], "一二三四五六七八");
        assert_eq!(folded[1], "九十 第二段 第三段");
    }

    #[test]
    fn wrap_to_lines_boundary_cases_single_line_and_zero_width() {
        let single = truncate_single_line("第一段很长的中文内容\n\n第二段内容", 12);
        assert!(single.ends_with('…'));

        assert_eq!(wrap_to_lines_full("hello", 0, 3), vec!["hello"]);
        assert_eq!(wrap_to_lines_full("hello", 10, 0), Vec::<String>::new());
    }

    #[test]
    fn truncate_single_line_fills_exact_budget_before_ellipsis() {
        assert_eq!(
            truncate_single_line("1234567890", 8),
            "1234567…",
            "ASCII truncation must use all 7 columns before ellipsis"
        );
        assert_eq!(
            truncate_single_line("一二三四五", 8),
            "一二三…",
            "CJK truncation must keep 3 wide chars (6 cols) before ellipsis (7 cols <= 8)"
        );
        let mixed = format!("{}文不", "a".repeat(77));
        let expected = format!("{}文…", "a".repeat(77));
        assert_eq!(
            truncate_single_line(&mixed, 80),
            expected,
            "mixed line at max_cols=80 must include '文' (col 79) before ellipsis (col 80)"
        );
    }

    #[test]
    fn wrap_to_lines_full_wraps_without_truncating_final_line() {
        let wrapped = wrap_to_lines_full(
            "一二三四五六七八九十\n\n第二段非常非常非常长的中文内容",
            16,
            2,
        );
        assert_eq!(wrapped.len(), 2, "must cap line count at max_lines=2");
        assert_eq!(wrapped[0], "一二三四五六七八");
        assert!(
            !wrapped[1].ends_with('…'),
            "KeepFull must not append ellipsis: {:?}",
            wrapped[1]
        );
        assert_eq!(wrapped[1], "九十 第二段非常非常非常长的中文内容");
        assert_eq!(
            wrap_to_lines_full("第一段非常长的内容\n第二段非常长的内容", 12, 1),
            vec!["第一段非常长的内容 第二段非常长的内容"],
            "single-line KeepFull must return complete collapsed line"
        );
    }

    #[test]
    fn wrap_to_lines_full_never_exceeds_max_lines_when_final_line_is_long() {
        let text = format!(
            "Line one.\nLine two.\n{}",
            "这是一段超过八十列显示宽度的最后一行翻译文本".repeat(3)
        );
        let wrapped = wrap_to_lines_full(&text, 80, 3);
        assert_eq!(wrapped.len(), 3, "must never exceed max_lines=3");
        assert_eq!(wrapped[0], "Line one.");
        assert_eq!(wrapped[1], "Line two.");
        assert!(wrapped[2].starts_with("这是一段超过八十列"));
    }

    #[test]
    fn wrap_to_lines_boundary_limits_zero_and_one() {
        assert_eq!(wrap_to_lines_full("hello", 80, 0), Vec::<String>::new());
        assert_eq!(wrap_to_lines_full("a\nb\nc", 80, 1), vec!["a b c"]);
        assert_eq!(wrap_to_lines_full("   \n  ", 80, 1), Vec::<String>::new());
    }

    #[test]
    fn wrap_to_lines_keeps_zwj_emoji_intact_on_non_overflow_line() {
        let input = format!("{}👩‍🚀 end", "a".repeat(10));
        let wrapped = wrap_to_lines_full(&input, 12, 3);
        assert_eq!(
            wrapped,
            vec![format!("{}👩‍🚀", "a".repeat(10)), "end".to_owned()],
            "ZWJ emoji at wrap_width on a non-overflow line must not split after U+200D"
        );
    }

    #[test]
    fn wrap_zero_width_is_unlimited_and_unassigned_codepoints_respect_width_cap() {
        let wide_line = "a".repeat(120);
        let multi = format!("{wide_line}\nsecond line");
        assert_eq!(
            wrap_to_lines_full(&multi, 0, 4),
            vec![wide_line.clone(), "second line".to_owned()],
            "max_cols == 0 must disable column wrapping and only split on explicit newlines"
        );
        assert_eq!(
            wrap_to_lines_full(&wide_line, 0, 4),
            vec![wide_line],
            "single >80-column line with max_cols == 0 must remain on one line"
        );

        assert_eq!(
            char_display_width('\u{1AFF}'),
            1,
            "U+1AFF is unassigned width-1 in unicode-width"
        );
        assert_eq!(
            char_display_width('\u{20FF}'),
            1,
            "U+20FF is unassigned width-1 in unicode-width"
        );
        let unassigned_trunc = truncate_single_line("12345678\u{1AFF}\u{20FF}\u{1AFF}", 8);
        assert_eq!(
            unassigned_trunc, "1234567…",
            "width-1 unassigned codepoints must not bypass max_cols truncation"
        );
        let unassigned_wrap =
            wrap_to_lines_full(&format!("{}\u{1AFF}\u{20FF}", "a".repeat(12)), 12, 3);
        assert_eq!(
            unassigned_wrap,
            vec!["aaaaaaaaaaaa".to_owned(), "\u{1AFF}\u{20FF}".to_owned()],
            "width-1 unassigned codepoints must wrap cleanly at max_cols"
        );
    }

    #[test]
    fn truncate_single_line_covers_narrow_widths_odd_cjk_skin_tone_and_join_boundary() {
        for narrow in [1_usize, 2, 3, 7] {
            assert_eq!(
                truncate_single_line("12345678", narrow),
                "12345678",
                "narrow width {narrow} clamps to 8 columns"
            );
            assert_eq!(
                truncate_single_line("123456789", narrow),
                "1234567…",
                "narrow width {narrow} truncates at 8-column floor"
            );
        }

        // Odd width 9 with CJK double-width chars.
        assert_eq!(truncate_single_line("一二三四a", 9), "一二三四a");
        assert_eq!(truncate_single_line("一二三四ab", 9), "一二三四…");
        assert_eq!(truncate_single_line("一二三四五", 9), "一二三四…");

        // Fitzpatrick skin-tone modifiers have display width 0.
        for modifier in '\u{1F3FB}'..='\u{1F3FF}' {
            assert_eq!(
                char_display_width(modifier),
                0,
                "skin-tone modifier {modifier:?} must have width 0"
            );
        }
        assert_eq!(
            truncate_single_line("123456👍\u{1F3FD}", 8),
            "123456👍\u{1F3FD}"
        );
        assert_eq!(truncate_single_line("123456👍\u{1F3FD}x", 8), "123456…");

        // Join space between lines exceeding effective_max triggers clean truncation.
        assert_eq!(truncate_single_line("12345678\nmore", 8), "1234567…");
        assert_eq!(truncate_single_line("123456   more", 8), "123456…");
        assert_eq!(
            truncate_single_line("one\r\ntwo\rthree", 0),
            "one two three"
        );
    }

    #[test]
    fn wrap_to_lines_full_covers_narrow_widths_odd_cjk_tabs_eols_and_skin_tone() {
        for narrow in [1_usize, 2, 3, 11] {
            assert_eq!(
                wrap_to_lines_full("123456789012xy", narrow, 3),
                vec!["123456789012", "xy"],
                "narrow wrap width {narrow} clamps to 12 columns"
            );
        }

        // Odd width 13 with CJK double-width chars (6 CJK = 12 cols, 7th CJK wraps).
        assert_eq!(
            wrap_to_lines_full("一二三四五六七八", 13, 3),
            vec!["一二三四五六", "七八"]
        );

        // Tabs normalize to spaces, leading continuation whitespace is trimmed.
        assert_eq!(
            wrap_to_lines_full("123456789012\t   next", 12, 3),
            vec!["123456789012", "next"]
        );

        // Skin-tone modifier stays attached without consuming extra columns.
        assert_eq!(
            wrap_to_lines_full("1234567890👍\u{1F3FD}end", 12, 3),
            vec!["1234567890👍\u{1F3FD}", "end"]
        );

        // Explicit CRLF / CR newlines, blank lines, and overflow triggered by newline count.
        assert_eq!(
            wrap_to_lines_full("first\r\n\r\nsecond\rthird\rfourth", 80, 2),
            vec!["first", "second third fourth"]
        );
        assert_eq!(
            wrap_to_lines_full("first\n\n\nsecond", 80, 2),
            vec!["first", "second"],
            "blank lines after reaching max_lines must not prepend a leading space"
        );
        assert_eq!(wrap_to_lines_full("", 20, 4), Vec::<String>::new());
        assert_eq!(
            wrap_to_lines_full("   \r\n\t  ", 20, 4),
            Vec::<String>::new()
        );

        // Multi-ZWJ family emoji and combining mark right at wrap boundary stay intact.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        assert_eq!(
            wrap_to_lines_full(&format!("1234567890{family}tail"), 12, 3),
            vec![format!("1234567890{family}"), "tail".to_owned()],
            "multi-ZWJ family emoji at wrap boundary must keep width 2 without splitting"
        );
        assert_eq!(
            truncate_single_line(&format!("123456{family}"), 8),
            format!("123456{family}"),
            "multi-ZWJ family emoji fits exact 8-column budget"
        );
        assert_eq!(
            wrap_to_lines_full("12345678901e\u{0301}tail", 12, 3),
            vec!["12345678901e\u{0301}", "tail"],
            "combining accent at exact wrap boundary must stay with its base character"
        );
    }
}
