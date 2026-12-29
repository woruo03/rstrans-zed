//! Iterative `tree-sitter` extraction across all bundled language grammars.

use std::cell::RefCell;

use tree_sitter::{Language, Parser, Tree};

use crate::error::ExtractError;
use crate::line_index::LineIndex;
use crate::merge::{
    CommentKind, RawComment, StringSpan, block_comment_delimiters, line_comment_prefix,
};

/// Languages backed by a bundled `tree-sitter` grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TsLanguage {
    /// Rust (`tree-sitter-rust`).
    Rust,
    /// TypeScript (`tree-sitter-typescript::LANGUAGE_TYPESCRIPT`).
    TypeScript,
    /// TSX (`tree-sitter-typescript::LANGUAGE_TSX`).
    Tsx,
    /// JavaScript / JSX (`tree-sitter-javascript`).
    JavaScript,
    /// Python (`tree-sitter-python`).
    Python,
    /// Go (`tree-sitter-go`).
    Go,
    /// C (`tree-sitter-c`).
    C,
    /// C++ (`tree-sitter-cpp`).
    Cpp,
    /// Java (`tree-sitter-java`).
    Java,
    /// Bash / shell scripts (`tree-sitter-bash`).
    Bash,
}

impl TsLanguage {
    /// Map a VS Code or common editor `language_id` to a bundled grammar.
    pub(crate) fn from_language_id(language_id: &str) -> Option<Self> {
        let mut buf = [0_u8; 32];
        match crate::ascii_lower_stack(language_id, &mut buf)? {
            "rust" | "rs" => Some(Self::Rust),
            "typescript" | "ts" => Some(Self::TypeScript),
            "typescriptreact" | "tsx" => Some(Self::Tsx),
            "javascript" | "js" | "javascriptreact" | "jsx" | "mjs" | "cjs" => {
                Some(Self::JavaScript)
            }
            "python" | "py" => Some(Self::Python),
            "go" | "golang" => Some(Self::Go),
            "c" => Some(Self::C),
            "cpp" | "c++" | "cc" | "cxx" | "hpp" | "h" => Some(Self::Cpp),
            "java" => Some(Self::Java),
            "shellscript" | "bash" | "sh" | "zsh" => Some(Self::Bash),
            _ => None,
        }
    }

    /// Return the human-readable identifier for this grammar.
    fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Go => "go",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Java => "java",
            Self::Bash => "bash",
        }
    }

    /// Build the `tree-sitter` [`Language`] handle for this grammar.
    fn to_tree_sitter_language(self) -> Language {
        match self {
            Self::Rust => Language::new(tree_sitter_rust::LANGUAGE),
            Self::TypeScript => Language::new(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
            Self::Tsx => Language::new(tree_sitter_typescript::LANGUAGE_TSX),
            Self::JavaScript => Language::new(tree_sitter_javascript::LANGUAGE),
            Self::Python => Language::new(tree_sitter_python::LANGUAGE),
            Self::Go => Language::new(tree_sitter_go::LANGUAGE),
            Self::C => Language::new(tree_sitter_c::LANGUAGE),
            Self::Cpp => Language::new(tree_sitter_cpp::LANGUAGE),
            Self::Java => Language::new(tree_sitter_java::LANGUAGE),
            Self::Bash => Language::new(tree_sitter_bash::LANGUAGE),
        }
    }
}

/// Raw comments and string literals extracted from a single syntax tree pass.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExtractedSpans {
    /// Raw comments in document order.
    pub(crate) comments: Vec<RawComment>,
    /// Extracted string literals in document order.
    pub(crate) strings: Vec<StringSpan>,
}

struct CachedParser {
    parser: Parser,
    lang: Option<TsLanguage>,
}

impl CachedParser {
    fn new() -> Self {
        Self {
            parser: Parser::new(),
            lang: None,
        }
    }

    fn parse(&mut self, language: TsLanguage, text: &str) -> Result<Tree, ExtractError> {
        if self.lang != Some(language) {
            self.lang = None;
            self.parser
                .set_language(&language.to_tree_sitter_language())
                .map_err(|err| ExtractError::ParseFailed {
                    language: language.name().to_owned(),
                    message: err.to_string(),
                })?;
            self.lang = Some(language);
        }
        self.parser.reset();
        let Some(tree) = self.parser.parse(text, None) else {
            self.parser.reset();
            return Err(ExtractError::ParseFailed {
                language: language.name().to_owned(),
                message: "tree-sitter returned no syntax tree".to_owned(),
            });
        };
        Ok(tree)
    }
}

thread_local! {
    static CACHED_PARSER: RefCell<CachedParser> = RefCell::new(CachedParser::new());
}

/// Parse `text` with `language` and extract all comments and string literals
/// using an iterative DFS cursor (safe against deeply nested syntax trees).
pub(crate) fn extract_with_tree_sitter(
    language: TsLanguage,
    text: &str,
    line_index: &LineIndex,
) -> Result<ExtractedSpans, ExtractError> {
    let tree = CACHED_PARSER.with(|cell| {
        if let Ok(mut cached) = cell.try_borrow_mut() {
            cached.parse(language, text)
        } else {
            let mut local = CachedParser::new();
            local.parse(language, text)
        }
    })?;

    let mut comments = Vec::new();
    let mut strings = Vec::new();

    let mut cursor = tree.walk();
    let mut reached_root = false;
    let mut depth = 0_usize;
    let mut comment_only_since: Option<usize> = None;

    while !reached_root {
        let node = cursor.node();
        let kind = node.kind();
        let mut descend = true;
        let mut enter_comment_only = false;

        if node.is_named() {
            if is_comment_node(language, kind) {
                if let Some(raw) = build_raw_comment(kind, node.byte_range(), text, line_index) {
                    comments.push(raw);
                }
                descend = false;
            } else if is_string_node(language, kind) {
                if comment_only_since.is_none() {
                    if !node.is_missing()
                        && let Some(span) =
                            build_string_span(language, node.byte_range(), text, line_index)
                    {
                        strings.push(span);
                    }
                    if string_may_have_interpolated_comments(language, kind) {
                        enter_comment_only = true;
                    } else {
                        descend = false;
                    }
                } else {
                    descend = string_may_have_interpolated_comments(language, kind);
                }
            }
        }

        if descend && cursor.goto_first_child() {
            if enter_comment_only {
                comment_only_since = Some(depth);
            }
            depth += 1;
            continue;
        }
        if cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                reached_root = true;
                break;
            }
            depth = depth.saturating_sub(1);
            if comment_only_since == Some(depth) {
                comment_only_since = None;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }

    Ok(ExtractedSpans { comments, strings })
}

fn string_may_have_interpolated_comments(language: TsLanguage, kind: &str) -> bool {
    match language {
        TsLanguage::TypeScript | TsLanguage::Tsx | TsLanguage::JavaScript => {
            kind == "template_string"
        }
        TsLanguage::Python => kind == "string",
        TsLanguage::Bash => matches!(kind, "string" | "translated_string"),
        TsLanguage::Java => kind == "string_literal",
        _ => false,
    }
}

fn is_comment_node(language: TsLanguage, kind: &str) -> bool {
    match language {
        TsLanguage::Rust => matches!(kind, "line_comment" | "block_comment" | "doc_comment"),
        TsLanguage::Java => matches!(kind, "line_comment" | "block_comment"),
        TsLanguage::TypeScript | TsLanguage::Tsx | TsLanguage::JavaScript => {
            matches!(kind, "comment" | "html_comment")
        }
        TsLanguage::Python
        | TsLanguage::Go
        | TsLanguage::C
        | TsLanguage::Cpp
        | TsLanguage::Bash => kind == "comment",
    }
}

fn is_string_node(language: TsLanguage, kind: &str) -> bool {
    match language {
        TsLanguage::Rust => matches!(kind, "string_literal" | "raw_string_literal"),
        TsLanguage::TypeScript | TsLanguage::Tsx | TsLanguage::JavaScript => {
            matches!(kind, "string" | "template_string")
        }
        TsLanguage::Python => kind == "string",
        TsLanguage::Go => matches!(kind, "interpreted_string_literal" | "raw_string_literal"),
        TsLanguage::C | TsLanguage::Cpp => {
            matches!(kind, "string_literal" | "raw_string_literal")
        }
        TsLanguage::Java => kind == "string_literal",
        TsLanguage::Bash => matches!(
            kind,
            "string" | "raw_string" | "ansi_c_string" | "translated_string"
        ),
    }
}

fn build_raw_comment(
    node_kind: &str,
    mut byte_range: std::ops::Range<usize>,
    text: &str,
    line_index: &LineIndex,
) -> Option<RawComment> {
    let raw_slice = text.get(byte_range.start..byte_range.end)?;
    let trimmed = raw_slice.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    byte_range.end = byte_range.start + trimmed.len();

    let kind = if node_kind == "block_comment" || is_block_comment_text(trimmed) {
        let (open, close) = block_comment_delimiters(trimmed);
        CommentKind::Block { open, close }
    } else {
        let prefix = if node_kind == "html_comment" && trimmed.starts_with("-->") {
            "-->".to_owned()
        } else {
            line_comment_prefix(trimmed)
        };
        CommentKind::Line { prefix }
    };

    let start_line = line_index.offset_to_position(byte_range.start).line;
    let end_line = line_index.offset_to_position(byte_range.end).line;

    Some(RawComment {
        byte_range,
        start_line,
        end_line,
        kind,
    })
}

fn is_block_comment_text(trimmed: &str) -> bool {
    trimmed.starts_with("/*") || trimmed.starts_with("<!--")
}

fn build_string_span(
    language: TsLanguage,
    byte_range: std::ops::Range<usize>,
    text: &str,
    line_index: &LineIndex,
) -> Option<StringSpan> {
    StringSpan::from_byte_range(byte_range, text, language.name(), line_index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_text<'a>(src: &'a str, comment: &RawComment) -> &'a str {
        &src[comment.byte_range.clone()]
    }

    fn assert_language_extracts_comments_not_strings(language_id: &str, src: &str) {
        let lang = TsLanguage::from_language_id(language_id)
            .unwrap_or_else(|| panic!("expected TsLanguage for {language_id}"));
        let idx = LineIndex::new(src);
        let extracted = extract_with_tree_sitter(lang, src, &idx)
            .unwrap_or_else(|e| panic!("parse failed for {language_id}: {e}"));

        assert!(
            !extracted.comments.is_empty(),
            "{language_id}: expected at least one real comment"
        );
        assert!(
            extracted
                .comments
                .iter()
                .all(|c| !raw_text(src, c).contains("https://foo.com")),
            "{language_id}: URL inside string must NOT be extracted as comment: {:?}",
            extracted.comments
        );
        assert!(
            extracted
                .comments
                .iter()
                .all(|c| !raw_text(src, c).contains("not comment")),
            "{language_id}: fake block comment inside string must NOT be extracted: {:?}",
            extracted.comments
        );
        assert!(
            extracted
                .strings
                .iter()
                .any(|s| s.content.contains("https://foo.com")),
            "{language_id}: expected URL string literal to be extracted: {:?}",
            extracted.strings
        );
    }

    #[test]
    fn extracts_all_bundled_languages() {
        let samples = [
            (
                "rust",
                "// real rust comment\nfn main() {\n    let s = \"https://foo.com /* not comment */\";\n}\n",
            ),
            (
                "typescript",
                "// real ts comment\nconst url: string = \"https://foo.com /* not comment */\";\n",
            ),
            (
                "typescriptreact",
                "// real tsx comment\nconst el = <div title=\"https://foo.com /* not comment */\" />;\n",
            ),
            (
                "javascript",
                "// real js comment\nconst url = \"https://foo.com /* not comment */\";\n",
            ),
            (
                "python",
                "# real python comment\nurl = \"https://foo.com /* not comment */\"\n",
            ),
            (
                "go",
                "package main\n// real go comment\nvar url = \"https://foo.com /* not comment */\"\n",
            ),
            (
                "c",
                "// real c comment\nconst char *url = \"https://foo.com /* not comment */\";\n",
            ),
            (
                "cpp",
                "// real cpp comment\nauto url = \"https://foo.com /* not comment */\";\n",
            ),
            (
                "java",
                "class Demo {\n    // real java comment\n    String url = \"https://foo.com /* not comment */\";\n}\n",
            ),
            (
                "bash",
                "# real bash comment\nURL=\"https://foo.com /* not comment */\"\n",
            ),
        ];

        for (lang_id, src) in samples {
            assert_language_extracts_comments_not_strings(lang_id, src);
        }
    }

    #[test]
    fn extracts_rust_doc_and_block_comments() {
        let src = "/// Outer doc comment\n/* block comment */\nfn f() {}\n";
        let idx = LineIndex::new(src);
        let extracted = extract_with_tree_sitter(TsLanguage::Rust, src, &idx).unwrap();
        assert_eq!(extracted.comments.len(), 2, "expected doc + block comment");
        assert_eq!(
            extracted.comments[0].kind,
            CommentKind::Line {
                prefix: "///".to_owned()
            },
            "doc comment prefix preserved"
        );
        assert_eq!(
            extracted.comments[0].start_line, extracted.comments[0].end_line,
            "trailing newline trimmed from line comment"
        );
        assert_eq!(
            extracted.comments[1].kind,
            CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned()
            },
            "block comment detected"
        );
    }

    #[test]
    fn classifies_unterminated_block_comments_and_skips_missing_strings() {
        for src in ["/* work in progress\nstill going", "<!-- unclosed html"] {
            let idx = LineIndex::new(src);
            let raw = build_raw_comment("comment", 0..src.len(), src, &idx)
                .expect("expected raw block comment");
            assert!(
                matches!(raw.kind, CommentKind::Block { .. }),
                "unterminated block comment {src:?} must be Block, got {:?}",
                raw.kind
            );
        }

        for (lang, src) in [
            (TsLanguage::C, "/* unterminated c block"),
            (TsLanguage::Go, "/* unterminated go block"),
        ] {
            let idx = LineIndex::new(src);
            let extracted = extract_with_tree_sitter(lang, src, &idx).unwrap();
            if let Some(comment) = extracted.comments.first() {
                assert!(
                    matches!(comment.kind, CommentKind::Block { .. }),
                    "{lang:?}: unterminated /* must be Block, got {:?}",
                    comment.kind
                );
            }
        }

        let broken = "let s = \"unclosed";
        let idx = LineIndex::new(broken);
        let extracted = extract_with_tree_sitter(TsLanguage::JavaScript, broken, &idx).unwrap();
        assert!(
            extracted.strings.iter().all(|s| !s.content.is_empty()),
            "missing/empty string nodes must be skipped"
        );

        let bash = "A=$'hello world'\nB=$\"translated\"\n";
        let b_idx = LineIndex::new(bash);
        let b_ext = extract_with_tree_sitter(TsLanguage::Bash, bash, &b_idx).unwrap();
        assert_eq!(
            b_ext.strings.len(),
            2,
            "bash ansi_c_string and translated_string extracted: {:?}",
            b_ext.strings
        );
    }

    #[test]
    fn skips_typescript_and_tsx_predefined_string_type_keyword() {
        for (lang, src) in [
            (
                TsLanguage::TypeScript,
                "function greet(x: string): Array<string> { return [x]; }\n",
            ),
            (
                TsLanguage::Tsx,
                "type Props = { label: string; items: Array<string> };\nconst el = <div />;\n",
            ),
        ] {
            let idx = LineIndex::new(src);
            let extracted = extract_with_tree_sitter(lang, src, &idx).expect("parse TS/TSX");
            assert!(
                extracted.strings.is_empty(),
                "{lang:?}: predefined `string` keyword must not be extracted: {:?}",
                extracted.strings
            );
        }
    }

    #[test]
    fn collects_comments_inside_interpolated_strings_without_nested_strings() {
        // JS/TS template string with comment and nested string inside interpolation.
        let ts = "const s = `hello ${/* inner ts comment */ \"nested\"} world`;\n";
        let ts_idx = LineIndex::new(ts);
        let ts_ext =
            extract_with_tree_sitter(TsLanguage::TypeScript, ts, &ts_idx).expect("parse ts");
        assert_eq!(
            ts_ext.strings.len(),
            1,
            "only outer template_string extracted: {:?}",
            ts_ext.strings
        );
        assert!(
            ts_ext
                .comments
                .iter()
                .any(|c| raw_text(ts, c).contains("inner ts comment")),
            "comment inside TS template_string collected: {:?}",
            ts_ext.comments
        );

        // Python f-string with comment and nested string inside interpolation.
        let py = "s = f\"hello {(\n    # inner py comment\n    'nested'\n)} world\"\n";
        let py_idx = LineIndex::new(py);
        let py_ext = extract_with_tree_sitter(TsLanguage::Python, py, &py_idx).expect("parse py");
        assert_eq!(
            py_ext.strings.len(),
            1,
            "only outer Python f-string extracted: {:?}",
            py_ext.strings
        );
        assert!(
            py_ext
                .comments
                .iter()
                .any(|c| raw_text(py, c).contains("inner py comment")),
            "comment inside Python f-string interpolation collected: {:?}",
            py_ext.comments
        );

        // Bash double-quoted string with command substitution containing comment and nested string.
        let sh = "s=\"hello $(\n  # inner bash comment\n  echo \"nested\"\n) world\"\n";
        let sh_idx = LineIndex::new(sh);
        let sh_ext = extract_with_tree_sitter(TsLanguage::Bash, sh, &sh_idx).expect("parse bash");
        assert_eq!(
            sh_ext.strings.len(),
            1,
            "only outer Bash string extracted: {:?}",
            sh_ext.strings
        );
        assert!(
            sh_ext
                .comments
                .iter()
                .any(|c| raw_text(sh, c).contains("inner bash comment")),
            "comment inside Bash command substitution collected: {:?}",
            sh_ext.comments
        );

        let sh_tr = "s=$\"hello $(\n  # translated inner comment\n  echo hi\n) world\"\n";
        let sh_tr_ext = extract_with_tree_sitter(TsLanguage::Bash, sh_tr, &LineIndex::new(sh_tr))
            .expect("parse bash translated_string");
        assert!(
            sh_tr_ext
                .comments
                .iter()
                .any(|c| raw_text(sh_tr, c).contains("translated inner comment")),
            "comment inside Bash translated_string command substitution collected: {:?}",
            sh_tr_ext.comments
        );
    }

    #[test]
    fn extracts_raw_strings_across_rust_cpp_go_and_python() {
        let cases = [
            (
                TsLanguage::Rust,
                "let s = r#\"Failed to parse config\"#;",
                "Failed to parse config",
            ),
            (
                TsLanguage::Cpp,
                "auto s = R\"delim(Connection reset by peer)delim\";",
                "Connection reset by peer",
            ),
            (
                TsLanguage::Go,
                "package p\nvar s = `Failed to read response`",
                "Failed to read response",
            ),
            (
                TsLanguage::Python,
                "s = R\"(Preserve outer parens)\"",
                "(Preserve outer parens)",
            ),
        ];

        for (lang, src, expected) in cases {
            let idx = LineIndex::new(src);
            let extracted = extract_with_tree_sitter(lang, src, &idx)
                .unwrap_or_else(|e| panic!("parse failed for {lang:?}: {e}"));
            assert!(
                extracted.strings.iter().any(|s| s.content == expected),
                "{lang:?}: expected string content {expected:?}, got {:?}",
                extracted.strings
            );
        }
    }

    #[test]
    fn js_annex_b_html_comments_strip_closing_arrow_and_empty_overlapping_delimiters() {
        let src = "--> JS Annex B comment\n<!-- open html comment\n<!-->\nconst x = 1;\n";
        let idx = LineIndex::new(src);
        let extracted =
            extract_with_tree_sitter(TsLanguage::JavaScript, src, &idx).expect("parse js");
        assert_eq!(
            extracted.comments.len(),
            3,
            "expected all three Annex B html_comment nodes: {:?}",
            extracted.comments
        );
        assert_eq!(
            extracted.comments[0].kind,
            CommentKind::Line {
                prefix: "-->".to_owned(),
            },
            "--> Annex B comment must strip full --> prefix"
        );
        let merged = crate::merge::merge_comments_with_options(
            extracted.comments,
            src,
            &idx,
            crate::merge::MergeLineComments::Enabled,
        );
        let texts: Vec<&str> = merged.iter().map(|b| b.clean_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["JS Annex B comment", "open html comment"],
            "Annex B --> should not leak leading '>' and <!--> should be skipped"
        );
    }

    #[test]
    fn from_language_id_maps_all_aliases_case_insensitively_and_rejects_unknowns() {
        let aliases = [
            ("rust", TsLanguage::Rust, "rust"),
            ("rs", TsLanguage::Rust, "rust"),
            ("  RUST \t", TsLanguage::Rust, "rust"),
            ("typescript", TsLanguage::TypeScript, "typescript"),
            ("ts", TsLanguage::TypeScript, "typescript"),
            ("typescriptreact", TsLanguage::Tsx, "tsx"),
            ("tsx", TsLanguage::Tsx, "tsx"),
            ("javascript", TsLanguage::JavaScript, "javascript"),
            ("js", TsLanguage::JavaScript, "javascript"),
            ("javascriptreact", TsLanguage::JavaScript, "javascript"),
            ("jsx", TsLanguage::JavaScript, "javascript"),
            ("mjs", TsLanguage::JavaScript, "javascript"),
            ("cjs", TsLanguage::JavaScript, "javascript"),
            ("python", TsLanguage::Python, "python"),
            ("py", TsLanguage::Python, "python"),
            ("go", TsLanguage::Go, "go"),
            ("golang", TsLanguage::Go, "go"),
            ("c", TsLanguage::C, "c"),
            ("cpp", TsLanguage::Cpp, "cpp"),
            ("c++", TsLanguage::Cpp, "cpp"),
            ("cc", TsLanguage::Cpp, "cpp"),
            ("cxx", TsLanguage::Cpp, "cpp"),
            ("hpp", TsLanguage::Cpp, "cpp"),
            ("h", TsLanguage::Cpp, "cpp"),
            ("java", TsLanguage::Java, "java"),
            ("shellscript", TsLanguage::Bash, "bash"),
            ("bash", TsLanguage::Bash, "bash"),
            ("sh", TsLanguage::Bash, "bash"),
            ("zsh", TsLanguage::Bash, "bash"),
        ];

        for (id, expected, expected_name) in aliases {
            let parsed = TsLanguage::from_language_id(id);
            assert_eq!(parsed, Some(expected), "alias {id:?} should map cleanly");
            assert_eq!(
                expected.name(),
                expected_name,
                "canonical name for {expected:?}"
            );
        }

        let long_unknown = "a".repeat(33);
        for unknown in [
            "",
            "   ",
            "ruby",
            "lua",
            "csharp",
            "html",
            "css",
            "yaml",
            "toml",
            "sql",
            "haskell",
            "zig",
            "nix",
            long_unknown.as_str(),
        ] {
            assert_eq!(
                TsLanguage::from_language_id(unknown),
                None,
                "non-bundled language {unknown:?} must return None"
            );
        }
    }

    #[test]
    fn extracts_doc_block_nested_and_string_variants_across_grammars() {
        // Rust: inner/outer doc, nested block comment, byte/c/raw strings.
        let rust = concat!(
            "//! inner module doc\n",
            "/// outer doc\n",
            "/*! inner block doc */\n",
            "/* outer /* inner */ end */\n",
            "fn f() {\n",
            "    let a = b\"hello bytes\";\n",
            "    let b = c\"hello cstr\";\n",
            "    let c = br#\"raw bytes\"#;\n",
            "    let d = cr#\"raw cstr\"#;\n",
            "}\n",
        );
        let r_ext = extract_with_tree_sitter(TsLanguage::Rust, rust, &LineIndex::new(rust))
            .expect("parse rust");
        assert_eq!(r_ext.comments.len(), 4, "all 4 rust comment kinds");
        assert_eq!(
            r_ext.comments[0].kind,
            CommentKind::Line {
                prefix: "//!".to_owned(),
            },
            "rust //! inner doc prefix"
        );
        assert_eq!(
            r_ext.comments[2].kind,
            CommentKind::Block {
                open: "/*!".to_owned(),
                close: "*/".to_owned(),
            },
            "rust /*! inner block doc"
        );
        assert_eq!(
            raw_text(rust, &r_ext.comments[3]),
            "/* outer /* inner */ end */",
            "rust nested block comment kept whole"
        );
        let r_strings: Vec<&str> = r_ext.strings.iter().map(|s| s.content.as_str()).collect();
        assert_eq!(
            r_strings,
            vec!["hello bytes", "hello cstr", "raw bytes", "raw cstr"],
            "rust byte/c/raw strings stripped"
        );

        // Java: line, block, javadoc, regular string, and text block.
        let java = concat!(
            "/** Javadoc comment */\n",
            "class A {\n",
            "    /* plain block */\n",
            "    // line note\n",
            "    String a = \"hello java\";\n",
            "    String b = \"\"\"\n",
            "        multiline text block\n",
            "        \"\"\";\n",
            "}\n",
        );
        let j_ext = extract_with_tree_sitter(TsLanguage::Java, java, &LineIndex::new(java))
            .expect("parse java");
        assert_eq!(j_ext.comments.len(), 3, "java doc + block + line");
        assert_eq!(
            j_ext.comments[0].kind,
            CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
            "java javadoc open delimiter"
        );
        assert!(
            j_ext.strings.iter().any(|s| s.content == "hello java"),
            "java regular string extracted: {:?}",
            j_ext.strings
        );
        assert!(
            j_ext
                .strings
                .iter()
                .any(|s| s.content.contains("multiline text block")),
            "java text block extracted: {:?}",
            j_ext.strings
        );
    }

    #[test]
    fn extracts_tsx_jsx_regex_c_cpp_go_python_and_bash_constructs() {
        // TSX: JSX comment, nested template string inside interpolation (only outer string kept).
        let tsx = concat!(
            "/** component doc */\n",
            "const View = () => (\n",
            "  <div>{/* jsx comment */}{`outer ${`inner ${/* deep */ 1}`}`}</div>\n",
            ");\n",
        );
        let tsx_ext = extract_with_tree_sitter(TsLanguage::Tsx, tsx, &LineIndex::new(tsx))
            .expect("parse tsx");
        assert_eq!(tsx_ext.comments.len(), 3, "doc + jsx + deep comment");
        assert_eq!(
            tsx_ext.strings.len(),
            1,
            "nested template_string inside interpolation must not emit duplicate inner string"
        );

        // JavaScript regex containing // and /* must not emit false comments.
        let js = "const re = /https?:\\/\\/foo\\/\\*bar/g; // real js\n";
        let js_ext = extract_with_tree_sitter(TsLanguage::JavaScript, js, &LineIndex::new(js))
            .expect("parse js regex");
        assert_eq!(js_ext.comments.len(), 1, "only real trailing js comment");
        assert_eq!(raw_text(js, &js_ext.comments[0]), "// real js");

        // C wide/utf8 strings + block comment; Go multiline raw backtick with fake //.
        let c_src =
            "/* c block */\nconst char *a = u8\"utf8 text\";\nconst wchar_t *b = L\"wide text\";\n";
        let c_ext = extract_with_tree_sitter(TsLanguage::C, c_src, &LineIndex::new(c_src))
            .expect("parse c");
        assert_eq!(c_ext.comments.len(), 1, "c block comment");
        let c_strs: Vec<&str> = c_ext.strings.iter().map(|s| s.content.as_str()).collect();
        assert_eq!(c_strs, vec!["utf8 text", "wide text"], "c prefixed strings");

        let go_src = "package p\n/* go block */\nvar s = `line1 // fake\nline2 /* fake */`\n";
        let go_ext = extract_with_tree_sitter(TsLanguage::Go, go_src, &LineIndex::new(go_src))
            .expect("parse go");
        assert_eq!(go_ext.comments.len(), 1, "only real go block comment");
        assert_eq!(go_ext.strings.len(), 1, "go multiline raw string");
        assert!(go_ext.strings[0].content.contains("line1 // fake"));

        // Python triple-quoted docstring + Bash raw string and ${#arr} non-comment.
        let py_src = "\"\"\"Module docstring.\"\"\"\n# real py\nx = '''single triple'''\n";
        let py_ext = extract_with_tree_sitter(TsLanguage::Python, py_src, &LineIndex::new(py_src))
            .expect("parse py");
        assert_eq!(py_ext.comments.len(), 1, "python line comment");
        assert_eq!(py_ext.strings.len(), 2, "python triple-quoted strings");
        assert_eq!(py_ext.strings[0].content, "Module docstring.");
        assert_eq!(py_ext.strings[1].content, "single triple");

        let sh_src = "echo ${#arr} 'raw # literal' # real bash\n";
        let sh_ext = extract_with_tree_sitter(TsLanguage::Bash, sh_src, &LineIndex::new(sh_src))
            .expect("parse bash");
        assert_eq!(sh_ext.comments.len(), 1, "only real bash comment");
        assert_eq!(raw_text(sh_src, &sh_ext.comments[0]), "# real bash");
        assert_eq!(sh_ext.strings.len(), 1, "bash raw_string extracted");
        assert_eq!(sh_ext.strings[0].content, "raw # literal");
    }

    #[test]
    fn recovers_valid_comments_and_strings_under_syntax_errors() {
        let broken_cases = [
            (
                TsLanguage::Rust,
                "fn broken( { \n// recovered rust\nlet msg = \"still parsed\";\n",
                "recovered rust",
                "still parsed",
            ),
            (
                TsLanguage::Python,
                "def broken(:\n# recovered py\nmsg = \"still parsed\"\n",
                "recovered py",
                "still parsed",
            ),
            (
                TsLanguage::TypeScript,
                "function ( {\n// recovered ts\nconst msg = \"still parsed\";\n",
                "recovered ts",
                "still parsed",
            ),
            (
                TsLanguage::Go,
                "package main\nfunc broken( {\n// recovered go\nvar msg = \"still parsed\"\n",
                "recovered go",
                "still parsed",
            ),
            (
                TsLanguage::Cpp,
                "int broken( {\n// recovered cpp\nconst char *msg = \"still parsed\";\n",
                "recovered cpp",
                "still parsed",
            ),
            (
                TsLanguage::Java,
                "class Broken { void f( {\n// recovered java\nString msg = \"still parsed\";\n",
                "recovered java",
                "still parsed",
            ),
            (
                TsLanguage::Bash,
                "if then fi\n# recovered bash\nMSG=\"still parsed\"\n",
                "recovered bash",
                "still parsed",
            ),
        ];

        for (lang, src, expected_comment, expected_str) in broken_cases {
            let idx = LineIndex::new(src);
            let ext = extract_with_tree_sitter(lang, src, &idx)
                .unwrap_or_else(|e| panic!("error recovery failed for {lang:?}: {e}"));
            assert!(
                ext.comments
                    .iter()
                    .any(|c| raw_text(src, c).contains(expected_comment)),
                "{lang:?}: expected recovered comment {expected_comment:?}, got {:?}",
                ext.comments
            );
            assert!(
                ext.strings.iter().any(|s| s.content == expected_str),
                "{lang:?}: expected recovered string {expected_str:?}, got {:?}",
                ext.strings
            );
        }
    }

    #[test]
    fn preserves_mixed_eols_and_multibyte_utf16_positions() {
        // Rust: CRLF + LF + block comment containing standalone CR, with emoji surrogate pairs & CJK.
        let rust = "// 注释😀\r\nlet s = \"🚀你好\";\n/* block\r * line */\nlet t = \"ok\";";
        let idx = LineIndex::new(rust);
        let ext = extract_with_tree_sitter(TsLanguage::Rust, rust, &idx).expect("parse rust eols");
        assert_eq!(ext.comments.len(), 2, "line + block comment across CRLF/CR");
        assert_eq!(raw_text(rust, &ext.comments[0]), "// 注释😀");
        assert_eq!(ext.comments[0].start_line, 0, "first comment line 0");
        assert_eq!(ext.comments[0].end_line, 0, "CRLF stripped from end_line");
        assert_eq!(ext.comments[1].start_line, 2, "block starts on line 2");
        assert_eq!(
            ext.comments[1].end_line, 3,
            "standalone CR inside block advances end_line to 3"
        );

        assert_eq!(ext.strings.len(), 2, "two strings extracted");
        assert_eq!(ext.strings[0].content, "🚀你好");
        // Line 1: `let s = "🚀你好";` -> `"` starts at UTF-16 col 8, `"🚀你好"` has 1+2+1+1+1 = 6 UTF-16 units -> end col 14.
        assert_eq!(
            ext.strings[0].range.start,
            rstrans_protocol::types::Position {
                line: 1,
                character: 8,
            },
            "string start UTF-16 position"
        );
        assert_eq!(
            ext.strings[0].range.end,
            rstrans_protocol::types::Position {
                line: 1,
                character: 14,
            },
            "string end UTF-16 position accounts for emoji surrogate pair"
        );
        assert_eq!(
            ext.strings[1].range.start.line, 4,
            "string after CR block is on line 4"
        );

        // JavaScript & TypeScript terminate line comments on standalone CR as well as CRLF/LF.
        let js = "// first\r\nconst a = \"😀\";\n// cr-line\rconst b = \"ok\";";
        let js_idx = LineIndex::new(js);
        let js_ext =
            extract_with_tree_sitter(TsLanguage::JavaScript, js, &js_idx).expect("parse js eols");
        assert_eq!(js_ext.comments.len(), 2, "js comments across CRLF/CR");
        assert_eq!(raw_text(js, &js_ext.comments[1]), "// cr-line");
        assert_eq!(js_ext.comments[1].start_line, 2, "js CR comment line 2");
        assert_eq!(js_ext.comments[1].end_line, 2, "js CR stripped from end");
        assert_eq!(js_ext.strings.len(), 2, "both js strings extracted");
        assert_eq!(js_ext.strings[1].range.start.line, 3, "js string after CR");

        let py = "# first\r\n# second\nx = \"🚀ok\"\r\n";
        let py_idx = LineIndex::new(py);
        let py_ext =
            extract_with_tree_sitter(TsLanguage::Python, py, &py_idx).expect("parse py eols");
        assert_eq!(py_ext.comments.len(), 2, "py comments across CRLF/LF");
        assert_eq!(raw_text(py, &py_ext.comments[0]), "# first");
        assert_eq!(raw_text(py, &py_ext.comments[1]), "# second");
        assert_eq!(py_ext.comments[0].end_line, 0);
        assert_eq!(py_ext.comments[1].start_line, 1);
        assert_eq!(py_ext.strings[0].range.start.character, 4);
        assert_eq!(py_ext.strings[0].range.end.character, 10);
    }

    #[test]
    fn handles_empty_deep_nesting_and_reentrant_parser_fallback() {
        let all_langs = [
            TsLanguage::Rust,
            TsLanguage::TypeScript,
            TsLanguage::Tsx,
            TsLanguage::JavaScript,
            TsLanguage::Python,
            TsLanguage::Go,
            TsLanguage::C,
            TsLanguage::Cpp,
            TsLanguage::Java,
            TsLanguage::Bash,
        ];
        for lang in all_langs {
            for src in ["", "   \t\r\n\n"] {
                let ext = extract_with_tree_sitter(lang, src, &LineIndex::new(src))
                    .unwrap_or_else(|e| panic!("empty parse failed for {lang:?}: {e}"));
                assert_eq!(
                    ext.comments,
                    Vec::<RawComment>::new(),
                    "{lang:?}: empty input has no comments"
                );
                assert_eq!(
                    ext.strings,
                    Vec::<StringSpan>::new(),
                    "{lang:?}: empty input has no strings"
                );
            }
        }

        // Deeply nested Rust blocks verify iterative DFS avoids recursion overflow.
        let depth = 250_usize;
        let mut deep = String::from("fn deep() ");
        for _ in 0..depth {
            deep.push('{');
        }
        deep.push_str("\n// deep inner comment\nlet s = \"deep inner string\";\n");
        for _ in 0..depth {
            deep.push('}');
        }
        let deep_ext = extract_with_tree_sitter(TsLanguage::Rust, &deep, &LineIndex::new(&deep))
            .expect("deeply nested parse");
        assert_eq!(deep_ext.comments.len(), 1, "deep comment extracted");
        assert_eq!(deep_ext.strings.len(), 1, "deep string extracted");
        assert_eq!(deep_ext.strings[0].content, "deep inner string");

        // Holding thread-local CACHED_PARSER mutably forces local CachedParser fallback.
        let src = "// fallback parser\nlet x = \"ok\";\n";
        let idx = LineIndex::new(src);
        let reentrant = CACHED_PARSER.with(|cell| {
            let _guard = cell.borrow_mut();
            extract_with_tree_sitter(TsLanguage::Rust, src, &idx)
        });
        let ext = reentrant.expect("reentrant parse uses local parser");
        assert_eq!(ext.comments.len(), 1, "reentrant comment extracted");
        assert_eq!(ext.strings.len(), 1, "reentrant string extracted");
    }

    #[test]
    fn build_raw_comment_skips_empty_and_cpp_raw_with_comment_markers() {
        let nl = "\r\n";
        let nl_idx = LineIndex::new(nl);
        assert_eq!(
            build_raw_comment("comment", 0..nl.len(), nl, &nl_idx),
            None,
            "newline-only raw comment returns None"
        );
        assert_eq!(
            build_raw_comment("comment", 0..99, nl, &nl_idx),
            None,
            "out-of-bounds byte range returns None"
        );

        let cpp = concat!(
            "/** C++ doc */\n",
            "auto a = u8R\"tag(// not comment /* also not */)tag\";\n",
            "auto b = LR\"(wide raw)\";\n",
        );
        let cpp_ext = extract_with_tree_sitter(TsLanguage::Cpp, cpp, &LineIndex::new(cpp))
            .expect("parse cpp raw");
        assert_eq!(cpp_ext.comments.len(), 1, "only real C++ doc comment");
        assert_eq!(
            cpp_ext.comments[0].kind,
            CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
            "C++ /** opener preserved"
        );
        let cpp_strs: Vec<&str> = cpp_ext.strings.iter().map(|s| s.content.as_str()).collect();
        assert_eq!(
            cpp_strs,
            vec!["// not comment /* also not */", "wide raw"],
            "C++ prefixed raw strings stripped cleanly"
        );
    }

    #[test]
    fn switches_all_ten_grammars_repeatedly_on_cached_thread_local_parser() {
        let samples = [
            (TsLanguage::Rust, "// r\nlet s = \"rs\";\n", "rs"),
            (TsLanguage::TypeScript, "// t\nconst s = 'ts';\n", "ts"),
            (
                TsLanguage::Tsx,
                "// x\nconst e = <span title=\"tsx\" />;\n",
                "tsx",
            ),
            (
                TsLanguage::JavaScript,
                "// j\nconst s = `js // inner`;\n",
                "js // inner",
            ),
            (TsLanguage::Python, "# p\ns = 'py'\n", "py"),
            (TsLanguage::Go, "package p\n// g\nvar s = \"go\"\n", "go"),
            (TsLanguage::C, "// c\nconst char *s = \"c\";\n", "c"),
            (TsLanguage::Cpp, "// p\nauto s = \"cpp\";\n", "cpp"),
            (
                TsLanguage::Java,
                "class C { // j\n String s = \"say \\\"// no\\\"\"; }\n",
                "say \\\"// no\\\"",
            ),
            (TsLanguage::Bash, "# b\nS=\"bash\"\n", "bash"),
        ];

        for pass in 0..2 {
            for (lang, src, expected_str) in samples {
                let ext = extract_with_tree_sitter(lang, src, &LineIndex::new(src))
                    .unwrap_or_else(|e| panic!("pass {pass} {lang:?} failed: {e}"));
                assert_eq!(
                    ext.comments.len(),
                    1,
                    "pass {pass} {lang:?}: 1 comment extracted"
                );
                assert_eq!(
                    ext.strings.len(),
                    1,
                    "pass {pass} {lang:?}: 1 string extracted"
                );
                assert_eq!(
                    ext.strings[0].content, expected_str,
                    "pass {pass} {lang:?}: string content matches"
                );
            }
        }
    }
}
