//! Fast local script/language detection.

use crate::protect::{advance_eol, find_fenced_code_block_end, try_skip_inline_code_span};

/// Script bucket counters used by language detection.
#[derive(Default)]
struct ScriptCounts {
    cjk: usize,
    kana: usize,
    hangul: usize,
    latin: usize,
    cyrillic: usize,
    arabic: usize,
    greek: usize,
    thai: usize,
    hebrew: usize,
}

const IDENT_ARG_TAGS: &[&str] = &[
    "param",
    "tparam",
    "retval",
    "throws",
    "throw",
    "exception",
    "arg",
    "var",
    "fn",
    "class",
    "struct",
    "enum",
    "typedef",
    "property",
    "prop",
    "memberof",
    "type",
    "ingroup",
    "def",
    "ref",
    "copydoc",
    "copybrief",
    "copydetails",
];

/// Doxygen / `JSDoc` / Javadoc tags whose immediately following ASCII token (plus optional
/// `[dir]` or `{Type}` modifier) names a code symbol rather than natural-language prose.
fn tag_takes_identifier_arg(tag: &str) -> bool {
    IDENT_ARG_TAGS.iter().any(|t| t.eq_ignore_ascii_case(tag))
}

fn is_url_terminator(b: u8) -> bool {
    !b.is_ascii_graphic() || matches!(b, b')' | b']' | b'>' | b'"' | b'\'')
}

fn skip_horizontal_spaces(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
        idx += 1;
    }
    idx
}

fn skip_bracketed_on_line(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    if bytes.get(start).copied() != Some(open) {
        return None;
    }
    let mut depth: usize = 0;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return None;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn try_skip_doc_tag(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let first = bytes.get(start).copied()?;
    if first != b'@' && first != b'\\' {
        return None;
    }
    let tag_start = start + 1;
    let first_tag_byte = bytes.get(tag_start).copied()?;
    if !first_tag_byte.is_ascii_alphabetic() {
        return None;
    }

    let mut i = tag_start + 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
    {
        i += 1;
    }
    let tag_name = &text[tag_start..i];

    // Skip optional Doxygen direction modifier immediately after tag, e.g. `@param[in,out]`.
    if let Some(after_dir) = skip_bracketed_on_line(bytes, i, b'[', b']')
        && bytes[i + 1..after_dir - 1]
            .iter()
            .all(|b| b.is_ascii_alphabetic() || matches!(b, b',' | b' '))
    {
        i = after_dir;
    }

    let mut cursor = skip_horizontal_spaces(bytes, i);

    // Skip optional JSDoc `{Type}` annotation on the same line for any tag (e.g. `@returns {boolean}`).
    if let Some(after_type) = skip_bracketed_on_line(bytes, cursor, b'{', b'}') {
        i = after_type;
        cursor = skip_horizontal_spaces(bytes, after_type);
    }

    if !tag_takes_identifier_arg(tag_name) {
        return Some(i);
    }

    // Skip a single ASCII identifier token on the same line (e.g. `item`, `[opt=1]`, `std::string`,
    // including when immediately followed by full-width CJK punctuation such as `item：说明`).
    if cursor < bytes.len()
        && !matches!(bytes[cursor], b'\n' | b'\r')
        && (bytes[cursor].is_ascii_alphabetic() || matches!(bytes[cursor], b'_' | b'['))
    {
        let mut tok_end = cursor;
        while tok_end < bytes.len()
            && bytes[tok_end].is_ascii_graphic()
            && !matches!(bytes[tok_end], b',' | b';')
        {
            tok_end += 1;
        }
        if tok_end > cursor {
            return Some(tok_end);
        }
    }

    Some(i)
}

fn try_skip_fenced_code_block(bytes: &[u8], start: usize) -> Option<usize> {
    find_fenced_code_block_end(bytes, start).map(|end| advance_eol(bytes, end))
}

/// Strip non-prose code markup (fenced code blocks, Doxygen/JSDoc tags, inline backtick code
/// spans, and URLs) so ASCII markup tokens do not skew script ratios on CJK/non-Latin comments.
fn strip_non_prose_markup(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut at_line_start = true;
    let mut at_token_boundary = true;
    let mut at_url_boundary = true;

    while i < bytes.len() {
        let rest = &text[i..];

        // 0. Fenced code block (3+ backticks or tildes) at start of line (ignoring indent).
        if at_line_start {
            let indented = skip_horizontal_spaces(bytes, i);
            if let Some(after_fence) = try_skip_fenced_code_block(bytes, indented) {
                i = after_fence;
                out.push(' ');
                at_line_start = true;
                at_token_boundary = true;
                at_url_boundary = true;
                continue;
            }
        }

        // 1. Inline code span on a single line (CommonMark single- or multi-backtick).
        if bytes[i] == b'`' {
            if let Some(after_code) = try_skip_inline_code_span(bytes, i) {
                i = after_code;
                out.push(' ');
                at_line_start = false;
                at_token_boundary = true;
                at_url_boundary = true;
                continue;
            }
            // Skip unmatched backtick run so inner ticks don't falsely open a shorter span.
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            out.push_str(&text[i..i + run]);
            i += run;
            at_line_start = false;
            at_token_boundary = false;
            at_url_boundary = true;
            continue;
        }

        // 2. URL (also allowed immediately after CJK text/punctuation like `参见https://...`)
        if at_url_boundary
            && (rest.starts_with("https://")
                || rest.starts_with("http://")
                || rest.starts_with("ftp://"))
        {
            while i < bytes.len() && !is_url_terminator(bytes[i]) {
                i += 1;
            }
            out.push(' ');
            at_line_start = false;
            at_token_boundary = true;
            at_url_boundary = true;
            continue;
        }

        // 3. Doxygen / JSDoc / Javadoc tag at token boundary: @brief, @param item, \return, ...
        if at_token_boundary && let Some(after_tag) = try_skip_doc_tag(text, i) {
            i = after_tag;
            out.push(' ');
            at_line_start = false;
            at_token_boundary = true;
            at_url_boundary = true;
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
            if matches!(ch, '\n' | '\r') {
                at_line_start = true;
            } else if !matches!(ch, ' ' | '\t') {
                at_line_start = false;
            }
            at_token_boundary = ch.is_whitespace() || matches!(ch, '(' | '[' | '<' | '"' | '\'');
            at_url_boundary = !ch.is_ascii_alphanumeric();
        } else {
            break;
        }
    }

    out
}

impl ScriptCounts {
    fn from_raw(text: &str) -> Self {
        let mut counts = Self::default();
        for ch in text.chars() {
            match ch {
                '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' => {
                    counts.kana += 1;
                }
                '\u{AC00}'..='\u{D7AF}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' => {
                    counts.hangul += 1;
                }
                '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}' => {
                    counts.cjk += 1;
                }
                '\u{0400}'..='\u{052F}' => counts.cyrillic += 1,
                '\u{0600}'..='\u{06FF}' => counts.arabic += 1,
                '\u{0370}'..='\u{03FF}' | '\u{1F00}'..='\u{1FFF}' => counts.greek += 1,
                '\u{0E00}'..='\u{0E7F}' => counts.thai += 1,
                '\u{0590}'..='\u{05FF}' => counts.hebrew += 1,
                c if c.is_ascii_alphabetic()
                    || ('\u{00C0}'..='\u{024F}').contains(&c)
                    || ('\u{1EA0}'..='\u{1EF9}').contains(&c) =>
                {
                    counts.latin += 1;
                }
                _ => {}
            }
        }
        counts
    }

    fn from_text(text: &str) -> Self {
        let has_markup_trigger = text
            .bytes()
            .any(|b| matches!(b, b'`' | b'~' | b'@' | b'\\' | b':'));
        if !has_markup_trigger {
            return Self::from_raw(text);
        }
        let cleaned = strip_non_prose_markup(text);
        let counts = Self::from_raw(&cleaned);
        if counts.total_letters() > 0 {
            counts
        } else {
            Self::from_raw(text)
        }
    }

    fn total_letters(&self) -> usize {
        self.cjk
            + self.kana
            + self.hangul
            + self.latin
            + self.cyrillic
            + self.arabic
            + self.greek
            + self.thai
            + self.hebrew
    }
}

#[cfg(any(test, feature = "test-util"))]
fn detect_language_from_counts(counts: &ScriptCounts) -> &'static str {
    let total = counts.total_letters();
    if total == 0 {
        return "und";
    }

    // Japanese mixes Hiragana/Katakana with Kanji; avoid integer-division false positives
    // such as "a a a あ" (1 kana vs 3 latin).
    if counts.kana > 0
        && counts.kana + counts.cjk >= counts.hangul
        && (counts.kana + counts.cjk) * 3 > total
    {
        return "ja";
    }
    if counts.hangul > 0 && counts.hangul * 3 >= total {
        return "ko";
    }
    if counts.cjk > 0 && counts.cjk * 10 >= total * 3 {
        return "zh";
    }

    let candidates = [
        (counts.cyrillic, "ru"),
        (counts.arabic, "ar"),
        (counts.greek, "el"),
        (counts.thai, "th"),
        (counts.hebrew, "he"),
        (counts.latin, "en"),
        (counts.cjk, "zh"),
        (counts.hangul, "ko"),
        (counts.kana, "ja"),
    ];

    candidates
        .into_iter()
        .max_by_key(|(count, _)| *count)
        .filter(|(count, _)| *count > 0)
        .map_or("und", |(_, code)| code)
}

/// Detect the dominant script/language of `text` locally with zero network calls.
///
/// Returns one of `"zh"`, `"ja"`, `"ko"`, `"en"`, `"ru"`, `"ar"`, `"el"`, `"th"`, `"he"`,
/// or `"und"` when no alphabetic or ideographic characters are present.
#[cfg(any(test, feature = "test-util"))]
pub fn detect_language(text: &str) -> &'static str {
    detect_language_from_counts(&ScriptCounts::from_text(text))
}

/// Return the base language subtag slice (e.g. `"  ZH_Hant "` -> `"ZH"`).
fn base_lang_subtag(code: &str) -> &str {
    code.trim().split(['-', '_']).next().unwrap_or_default()
}

/// Return `true` when `text` appears to already be written in `target`.
///
/// Handles region subtags such as `"zh-CN"`, `"zh-TW"`, `"zh-Hans"`, `"zh-Hant"`,
/// as well as `"ja"`, `"ko"`, `"ru"`, `"ar"`, `"el"`, `"th"`, `"he"`, and `"en"`.
///
/// # Limitations
/// Detection is strictly script-based with zero network calls:
/// - It cannot distinguish Latin-script languages (e.g. French, German, Spanish) from English.
/// - It cannot distinguish Simplified (`zh-CN`/`zh-Hans`) from Traditional (`zh-TW`/`zh-Hant`) Han text.
pub fn is_target_language(text: &str, target: &str) -> bool {
    let counts = ScriptCounts::from_text(text);
    let total = counts.total_letters();
    if total == 0 {
        return false;
    }

    let [b0, b1] = base_lang_subtag(target).as_bytes() else {
        return false;
    };
    match &[b0.to_ascii_lowercase(), b1.to_ascii_lowercase()] {
        b"zh" => counts.kana == 0 && counts.cjk > 0 && counts.cjk * 2 > total,
        b"ja" => counts.kana > 0 && (counts.kana + counts.cjk) * 10 >= total * 3,
        b"ko" => counts.hangul > 0 && counts.hangul * 10 >= total * 3,
        b"ru" | b"uk" | b"bg" => counts.cyrillic > 0 && counts.cyrillic * 2 >= total,
        b"ar" | b"fa" | b"ur" => counts.arabic > 0 && counts.arabic * 2 >= total,
        b"el" => counts.greek > 0 && counts.greek * 2 >= total,
        b"th" => counts.thai > 0 && counts.thai * 2 >= total,
        b"he" => counts.hebrew > 0 && counts.hebrew * 2 >= total,
        b"en" => {
            counts.cjk == 0
                && counts.kana == 0
                && counts.hangul == 0
                && counts.cyrillic == 0
                && counts.arabic == 0
                && counts.greek == 0
                && counts.thai == 0
                && counts.hebrew == 0
                && counts.latin > 0
        }
        _ => false,
    }
}

/// Return `true` when `text` contains no alphabetic letters to translate.
pub(crate) fn is_noise_text(text: &str) -> bool {
    !text.chars().any(char::is_alphabetic)
}

#[cfg(test)]
mod tests {
    use super::{base_lang_subtag, detect_language, is_noise_text, is_target_language};

    #[test]
    fn base_lang_normalizes_case_and_delimiters() {
        assert_eq!(base_lang_subtag("zh-CN"), "zh", "zh-CN -> zh");
        assert_eq!(
            base_lang_subtag("  ZH_Hant "),
            "ZH",
            "trimmed ZH_Hant -> ZH"
        );
        assert_eq!(base_lang_subtag("en-US"), "en", "en-US -> en");
        assert_eq!(base_lang_subtag("ja"), "ja", "ja -> ja");
        assert_eq!(base_lang_subtag(""), "", "empty stays empty");
    }

    #[test]
    fn detects_and_matches_all_supported_script_families() {
        assert_eq!(detect_language("这是中文注释"), "zh", "detect zh");
        assert!(is_target_language("这是中文注释", "zh-CN"), "match zh-CN");
        assert!(is_target_language("這是繁體中文", "zh-TW"), "match zh-TW");

        assert_eq!(
            detect_language("これは日本語のコメントです"),
            "ja",
            "detect ja"
        );
        assert!(
            is_target_language("これは日本語のコメントです", "ja"),
            "match ja"
        );
        assert!(
            !is_target_language("これは日本語のコメントです", "zh-CN"),
            "ja must not match zh-CN"
        );

        assert_eq!(
            detect_language("이것은 한국어 주석입니다"),
            "ko",
            "detect ko"
        );
        assert!(
            is_target_language("이것은 한국어 주석입니다", "ko"),
            "match ko"
        );

        assert_eq!(detect_language("Привет мир"), "ru", "detect ru");
        assert!(is_target_language("Привет мир", "ru"), "match ru");
        assert!(is_target_language("Привіт світ", "uk"), "match uk");
        assert!(is_target_language("Здравей свят", "bg"), "match bg");

        assert_eq!(detect_language("مرحبا بالعالم"), "ar", "detect ar");
        assert!(is_target_language("مرحبا بالعالم", "ar"), "match ar");
        assert!(is_target_language("سلام دنیا", "fa"), "match fa");

        assert_eq!(detect_language("Καλημέρα κόσμε"), "el", "detect el");
        assert!(is_target_language("Καλημέρα κόσμε", "el"), "match el");

        assert_eq!(detect_language("สวัสดีชาวโลก"), "th", "detect th");
        assert!(is_target_language("สวัสดีชาวโลก", "th"), "match th");

        assert_eq!(detect_language("שלום עולם"), "he", "detect he");
        assert!(is_target_language("שלום עולם", "he"), "match he");

        assert_eq!(detect_language("Hello world"), "en", "detect en");
        assert!(is_target_language("Hello world", "en-US"), "match en-US");
        assert!(
            !is_target_language("Hello 中文", "en"),
            "mixed CJK must not match en"
        );
    }

    #[test]
    fn noise_and_empty_inputs_return_und_and_false() {
        assert!(is_noise_text(""), "empty is noise");
        assert!(
            is_noise_text("   12345 --- === ()[]{}   "),
            "digits and punctuation are noise"
        );
        assert!(!is_noise_text("123a"), "contains alphabetic char");
        assert_eq!(detect_language("12345 --- ==="), "und", "noise is und");
        assert!(
            !is_target_language("12345 --- ===", "zh-CN"),
            "noise never matches zh-CN"
        );
        assert!(!is_target_language("", "en"), "empty never matches en");
    }

    #[test]
    fn backslash_doxygen_nested_jsdoc_and_emails_handled_safely() {
        let backslash_doc =
            "\\brief 初始化连接池\n\\param[out] pool_ptr 输出连接池指针\n\\return 是否成功";
        assert!(
            is_target_language(backslash_doc, "zh-CN"),
            "backslash doxygen doc should match zh-CN"
        );
        assert_eq!(
            detect_language(backslash_doc),
            "zh",
            "backslash doxygen doc should detect as zh"
        );

        let nested_jsdoc = "@param {Map<string, Array<number>>} indexMap 索引映射\n@returns {Promise<void>} 异步完成";
        assert!(
            is_target_language(nested_jsdoc, "zh-CN"),
            "nested jsdoc should match zh-CN"
        );

        let unclosed_backtick = "don`t skip this English comment";
        assert_eq!(
            detect_language(unclosed_backtick),
            "en",
            "unclosed backtick should still detect en"
        );
        assert!(
            !is_target_language(unclosed_backtick, "zh-CN"),
            "unclosed backtick English must not match zh-CN"
        );

        let email_en = "Contact dev@example.com for support";
        assert_eq!(
            detect_language(email_en),
            "en",
            "email in English comment should detect en"
        );

        let url_in_parens = "详见 (https://example.com/a/b/c) 和 <https://example.org/x/y/z>";
        assert!(
            is_target_language(url_in_parens, "zh-CN"),
            "Chinese comment with URLs should match zh-CN"
        );
    }

    #[test]
    fn commonmark_smaller_indent_closing_fence_does_not_swallow_trailing_cjk() {
        let comment = "  ```rust\n  let x = 1;\n```\n这是代码块之后的中文说明。";
        assert_eq!(
            detect_language(comment),
            "zh",
            "trailing CJK prose after smaller-indent closing fence must be detected as zh"
        );
        assert!(
            is_target_language(comment, "zh-CN"),
            "trailing CJK prose after smaller-indent closing fence must match zh-CN"
        );
        assert!(
            !is_target_language("Bonjour le monde", "fr"),
            "unsupported target language code must return false"
        );
    }

    #[test]
    fn detects_latin_european_languages_and_extended_scripts() {
        // Script-based detector maps Latin-script languages (fr/de/es/vi) to "en".
        assert_eq!(detect_language("Bonjour à tous, ça va très bien"), "en");
        assert_eq!(detect_language("Überprüfung der Größe für Straßen"), "en");
        assert_eq!(detect_language("Configuración rápida del sistema"), "en");
        assert_eq!(detect_language("Xử lý dữ liệu nhanh chóng"), "en");

        // Extended Unicode ranges: Katakana phonetic, Hangul Jamo, Greek Extended, CJK Ext-A.
        assert_eq!(detect_language("カタカナテスト"), "ja");
        assert_eq!(
            detect_language("\u{1100}\u{1161}\u{11A8}\u{3131}\u{314F}"),
            "ko"
        );
        assert_eq!(detect_language("\u{1F00}\u{1F10}\u{1F20}\u{1F30}"), "el");
        assert_eq!(detect_language("\u{3400}\u{3401}\u{3402}\u{3403}"), "zh");
        assert_eq!(detect_language("🚀🔥💯 12345 +-*/"), "und");
    }

    #[test]
    fn detect_language_threshold_boundaries_for_ja_ko_zh() {
        // Japanese: (kana + cjk) * 3 > total -> 1 kana + 2 latin (3 not > 3) => en; 2 kana + 2 latin => ja.
        assert_eq!(detect_language("ab あ"), "en");
        assert_eq!(detect_language("ab あい"), "ja");
        // Hangul dominant over single kana -> ko.
        assert_eq!(detect_language("한국어테스트 あ"), "ko");

        // Korean: hangul * 3 >= total -> 1 hangul + 2 latin => ko; 1 hangul + 3 latin => en.
        assert_eq!(detect_language("ab 한"), "ko");
        assert_eq!(detect_language("abc 한"), "en");

        // Chinese: cjk * 10 >= total * 3 -> 3 cjk + 7 latin (30 >= 30) => zh; 2 cjk + 8 latin => en.
        assert_eq!(detect_language("abcdefg 中文测"), "zh");
        assert_eq!(detect_language("abcdefgh 中文"), "en");
    }

    #[test]
    fn is_target_language_variant_normalization_and_ratio_boundaries() {
        for tag in [
            "zh",
            "zh-CN",
            "zh_CN",
            "zh-TW",
            "zh_TW",
            "zh-Hans",
            "zh-Hant",
            " ZH_HANS ",
        ] {
            assert!(
                is_target_language("检查配置文件是否有效", tag),
                "Chinese prose should match {tag:?}"
            );
        }
        for tag in ["en", "en-US", "en_GB", "EN"] {
            assert!(
                is_target_language("Validate configuration file", tag),
                "English prose should match {tag:?}"
            );
        }
        assert!(is_target_language("日本語のテスト", "ja-JP"));
        assert!(is_target_language("한국어 테스트", "ko_KR"));
        assert!(is_target_language("اردو متن", "ur"));
        assert!(!is_target_language("Hello", "de"));
        assert!(!is_target_language("Hello", "es"));
        assert!(!is_target_language("Hello", "   "));

        // zh requires strict majority (cjk * 2 > total) and zero kana.
        assert!(!is_target_language("ab 中文", "zh-CN")); // 2 vs 2 tie -> false
        assert!(is_target_language("ab 中文测", "zh-CN")); // 3 vs 2 -> true
        assert!(!is_target_language("中文测试あ", "zh-CN")); // any kana -> false

        // ja requires kana > 0 and (kana + cjk) >= 30%.
        assert!(!is_target_language("汉字测试", "ja")); // 0 kana -> false
        assert!(is_target_language("abcdefg 漢字あ", "ja")); // 3/10 -> true
        assert!(!is_target_language("abcdefgh 漢あ", "ja")); // 2/10 -> false

        // en rejects any non-Latin script letter.
        assert!(!is_target_language("hello мир", "en"));
        assert!(!is_target_language("hello مرحبا", "en"));
        assert!(!is_target_language("hello สวัสดี", "en"));
        assert!(!is_target_language("hello שלום", "en"));
        assert!(!is_target_language("hello 한", "en"));
    }

    #[test]
    fn strip_non_prose_markup_handles_tilde_fences_ftp_doxygen_args_and_fallback() {
        // Tilde fenced code block excluded so trailing Chinese prose dominates.
        let tilde_fence = "~~~python\ndef very_long_english_function_name(arg_one, arg_two):\n    return arg_one + arg_two\n~~~\n返回两数之和。";
        assert_eq!(detect_language(tilde_fence), "zh");
        assert!(is_target_language(tilde_fence, "zh-CN"));

        // Unclosed fenced code block only -> stripped text empty -> falls back to raw counts!
        let only_fence = "```rust\nlet x = compute_value();\n```";
        assert_eq!(detect_language(only_fence), "en");

        // FTP URL and Doxygen tags with comma/bracketed optional params and non-alpha @.
        let doc = concat!(
            "@tparam KeyType 键类型\n",
            "@throws std::runtime_error 当连接失败时抛出\n",
            "@param [timeout=30] 超时时间\n",
            "@param item, 目标元素\n",
            "下载 ftp://files.example.com/very/long/archive.tar.gz @123"
        );
        assert_eq!(detect_language(doc), "zh");
        assert!(is_target_language(doc, "zh-CN"));

        // Mid-word "nothttps://" must not strip as URL; unclosed "{Type\n" must not swallow next line.
        let edge = "nothttps://abcde\n@param {Unclosed\n中文说明很长一段话";
        assert_eq!(detect_language(edge), "zh");
    }

    #[test]
    fn is_noise_text_edge_cases() {
        for noise in [
            "",
            " \t\r\n ",
            "0123456789",
            "---===***",
            "()[]{}<>",
            "🚀✨🎉",
            "┌──┐",
        ] {
            assert!(
                is_noise_text(noise),
                "{noise:?} should be classified as noise"
            );
        }
        for prose in ["a", "中", "Ж", "é", "123a456", "---你好---"] {
            assert!(
                !is_noise_text(prose),
                "{prose:?} contains letters and is not noise"
            );
        }
    }
}
