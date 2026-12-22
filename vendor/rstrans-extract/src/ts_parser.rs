//! Iterative `tree-sitter` extraction across all bundled language grammars.

use std::cell::RefCell;

use tree_sitter::{Language, Parser, Tree};

use crate::error::ExtractError;
use crate::filter::strip_string_quotes;
use crate::line_index::LineIndex;
use crate::merge::{
    CommentKind, RawComment, StringSpan, block_comment_delimiters, line_comment_prefix,
};

/// Languages backed by a bundled `tree-sitter` grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TsLanguage {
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
    pub fn from_language_id(language_id: &str) -> Option<Self> {
        match language_id.trim().to_ascii_lowercase().as_str() {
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
    pub fn name(self) -> &'static str {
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
    pub(crate) fn to_tree_sitter_language(self) -> Language {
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
pub struct ExtractedSpans {
    /// Raw comments in document order.
    pub comments: Vec<RawComment>,
    /// Extracted string literals in document order.
    pub strings: Vec<StringSpan>,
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
pub fn extract_with_tree_sitter(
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

    while !reached_root {
        let node = cursor.node();
        let kind = node.kind();
        let mut descend = true;

        if is_comment_node(language, kind) {
            if let Some(raw) = build_raw_comment(kind, node.byte_range(), text, line_index) {
                comments.push(raw);
            }
            descend = false;
        } else if is_string_node(language, kind) {
            if !node.is_missing()
                && let Some(span) = build_string_span(node.byte_range(), text, line_index)
            {
                strings.push(span);
            }
            descend = false;
        }

        if descend && cursor.goto_first_child() {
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
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }

    Ok(ExtractedSpans { comments, strings })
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
        CommentKind::Line {
            prefix: line_comment_prefix(trimmed),
        }
    };

    let start_line = line_index.offset_to_position(byte_range.start).line;
    let end_line = line_index.offset_to_position(byte_range.end).line;

    Some(RawComment {
        byte_range,
        start_line,
        end_line,
        kind,
        text: trimmed.to_owned(),
    })
}

fn is_block_comment_text(trimmed: &str) -> bool {
    trimmed.starts_with("/*") || trimmed.starts_with("<!--")
}

fn build_string_span(
    byte_range: std::ops::Range<usize>,
    text: &str,
    line_index: &LineIndex,
) -> Option<StringSpan> {
    let raw = text.get(byte_range.start..byte_range.end)?;
    if raw.is_empty() {
        return None;
    }
    let content = strip_string_quotes(raw).to_owned();
    let range = line_index.byte_range_to_range(byte_range.start..byte_range.end);
    Some(StringSpan {
        byte_range,
        range,
        raw_text: raw.to_owned(),
        content,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
                .all(|c| !c.text.contains("https://foo.com")),
            "{language_id}: URL inside string must NOT be extracted as comment: {:?}",
            extracted.comments
        );
        assert!(
            extracted
                .comments
                .iter()
                .all(|c| !c.text.contains("not comment")),
            "{language_id}: fake block comment inside string must NOT be extracted: {:?}",
            extracted.comments
        );
        assert!(
            extracted
                .strings
                .iter()
                .any(|s| s.raw_text.contains("https://foo.com")),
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
            extracted.strings.iter().all(|s| !s.raw_text.is_empty()),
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
}
