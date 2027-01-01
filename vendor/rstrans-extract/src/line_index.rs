//! Exact O(log N) bidirectional index between UTF-8 byte offsets and UTF-16 LSP positions.

use std::ops::Range as ByteRange;

use rstrans_protocol::types::{Position, Range};

#[derive(Debug, Clone, Copy)]
struct WideChar {
    byte_start: u32,
    byte_end: u32,
    utf16_start: u32,
    utf16_end: u32,
}

#[derive(Debug, Clone, Copy)]
struct LineMeta {
    byte_start: usize,
    byte_content_end: usize,
    utf16_len: u32,
    wide_start: usize,
    wide_end: usize,
}

/// Precomputed line and UTF-16 surrogate index for a UTF-8 document.
///
/// Supports LF (`\n`), CRLF (`\r\n`), and standalone CR (`\r`) line endings,
/// multi-byte BMP characters such as CJK (3 UTF-8 bytes / 1 UTF-16 code unit),
/// and supplementary-plane characters such as emoji (4 UTF-8 bytes / 2 UTF-16
/// surrogate code units).
#[derive(Debug, Clone)]
pub struct LineIndex {
    lines: Vec<LineMeta>,
    wide_chars: Vec<WideChar>,
    total_bytes: usize,
}

/// Iterate over content byte ranges split on `\r\n`, `\n`, or standalone `\r` without allocating.
pub(crate) fn line_byte_ranges_all_eols(text: &str) -> impl Iterator<Item = ByteRange<usize>> {
    let bytes = text.as_bytes();
    let mut pos = 0_usize;
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let start = pos;
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                b'\r' => {
                    pos = if bytes.get(i + 1) == Some(&b'\n') {
                        i + 2
                    } else {
                        i + 1
                    };
                    return Some(start..i);
                }
                b'\n' => {
                    pos = i + 1;
                    return Some(start..i);
                }
                _ => i += 1,
            }
        }
        finished = true;
        Some(start..bytes.len())
    })
}

impl LineIndex {
    /// Build a new `LineIndex` from a UTF-8 document string.
    pub(crate) fn new(text: &str) -> Self {
        let mut lines = Vec::new();
        let mut wide_chars = Vec::new();

        for range in line_byte_ranges_all_eols(text) {
            let line_start = range.start;
            let content_end = range.end;
            let wide_start = wide_chars.len();
            let line_slice = &text[line_start..content_end];
            let utf16_len = if line_slice.is_ascii() {
                u32::try_from(line_slice.len()).unwrap_or(u32::MAX)
            } else {
                let mut byte_rel = 0_usize;
                let mut utf16_rel = 0_u32;
                for ch in line_slice.chars() {
                    let utf8_len = ch.len_utf8();
                    let utf16_unit_len = if ch.len_utf16() == 2 { 2_u32 } else { 1_u32 };
                    if utf8_len > 1
                        && let (Ok(byte_start), Ok(byte_end)) =
                            (u32::try_from(byte_rel), u32::try_from(byte_rel + utf8_len))
                    {
                        wide_chars.push(WideChar {
                            byte_start,
                            byte_end,
                            utf16_start: utf16_rel,
                            utf16_end: utf16_rel.saturating_add(utf16_unit_len),
                        });
                    }
                    byte_rel += utf8_len;
                    utf16_rel = utf16_rel.saturating_add(utf16_unit_len);
                }
                utf16_rel
            };
            let wide_end = wide_chars.len();

            lines.push(LineMeta {
                byte_start: line_start,
                byte_content_end: content_end,
                utf16_len,
                wide_start,
                wide_end,
            });
        }

        Self {
            lines,
            wide_chars,
            total_bytes: text.len(),
        }
    }

    /// Return the total number of lines in the indexed document (always at least 1).
    pub(crate) fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Return the content byte range (excluding trailing `\r`/`\n`) for `line`.
    pub fn line_byte_range(&self, line: u32) -> Option<ByteRange<usize>> {
        let meta = self.lines.get(usize::try_from(line).ok()?)?;
        Some(meta.byte_start..meta.byte_content_end)
    }

    /// Convert a UTF-8 byte offset into a UTF-16 `Position` in O(log N) time.
    ///
    /// Out-of-bounds offsets clamp to the end of the document. Offsets that land
    /// inside a line terminator clamp to the end of that line's content, and
    /// offsets inside a multi-byte UTF-8 character clamp to that character's start.
    pub(crate) fn offset_to_position(&self, offset: usize) -> Position {
        let clamped = offset.min(self.total_bytes);
        let line_idx = self
            .lines
            .partition_point(|meta| meta.byte_start <= clamped)
            .saturating_sub(1);
        let meta = self.lines[line_idx];
        let content_offset = clamped.min(meta.byte_content_end);
        let byte_rel = content_offset.saturating_sub(meta.byte_start);
        let character = self.byte_rel_to_utf16(meta, byte_rel);
        Position {
            line: u32::try_from(line_idx).unwrap_or(u32::MAX),
            character,
        }
    }

    /// Convert a UTF-16 `Position` into a valid UTF-8 byte offset in O(log N) time.
    ///
    /// Out-of-bounds lines clamp to the end of the document; out-of-bounds
    /// characters clamp to the end of the line's content. Positions that land
    /// inside a UTF-16 surrogate pair clamp to the character's starting byte.
    pub(crate) fn position_to_offset(&self, position: Position) -> usize {
        let Ok(line_idx) = usize::try_from(position.line) else {
            return self.total_bytes;
        };
        let Some(meta) = self.lines.get(line_idx) else {
            return self.total_bytes;
        };
        let utf16_clamped = position.character.min(meta.utf16_len);
        let byte_rel = self.utf16_to_byte_rel(*meta, utf16_clamped);
        meta.byte_start + byte_rel
    }

    /// Convert a UTF-8 byte range into a UTF-16 `Range`.
    pub(crate) fn byte_range_to_range(&self, byte_range: ByteRange<usize>) -> Range {
        Range {
            start: self.offset_to_position(byte_range.start),
            end: self.offset_to_position(byte_range.end),
        }
    }

    fn byte_rel_to_utf16(&self, meta: LineMeta, byte_rel: usize) -> u32 {
        let wide = &self.wide_chars[meta.wide_start..meta.wide_end];
        let Ok(byte_rel_u32) = u32::try_from(byte_rel) else {
            return meta.utf16_len;
        };
        if wide.is_empty() {
            return byte_rel_u32;
        }
        let idx = wide.partition_point(|w| w.byte_end <= byte_rel_u32);
        if let Some(cur) = wide.get(idx)
            && byte_rel_u32 >= cur.byte_start
        {
            return cur.utf16_start;
        }
        if idx == 0 {
            return byte_rel_u32;
        }
        let prev = wide[idx - 1];
        let ascii_after = byte_rel_u32.saturating_sub(prev.byte_end);
        prev.utf16_end.saturating_add(ascii_after)
    }

    fn utf16_to_byte_rel(&self, meta: LineMeta, utf16_rel: u32) -> usize {
        let fallback = meta.byte_content_end - meta.byte_start;
        let wide = &self.wide_chars[meta.wide_start..meta.wide_end];
        if wide.is_empty() {
            return usize::try_from(utf16_rel).unwrap_or(fallback);
        }
        let idx = wide.partition_point(|w| w.utf16_end <= utf16_rel);
        if let Some(cur) = wide.get(idx)
            && utf16_rel >= cur.utf16_start
        {
            return usize::try_from(cur.byte_start).unwrap_or(fallback);
        }
        if idx == 0 {
            return usize::try_from(utf16_rel).unwrap_or(fallback);
        }
        let prev = wide[idx - 1];
        match (
            usize::try_from(prev.byte_end),
            usize::try_from(utf16_rel.saturating_sub(prev.utf16_end)),
        ) {
            (Ok(byte_end), Ok(ascii_after)) => byte_end + ascii_after,
            _ => fallback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_utf16_end(idx: &LineIndex, line: u32) -> u32 {
        let range = idx.line_byte_range(line).expect("line exists");
        idx.offset_to_position(range.end).character
    }

    #[test]
    fn ascii_lf_round_trip() {
        let text = "hello\nworld\n!";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 3, "expected 3 lines");
        assert_eq!(line_utf16_end(&idx, 0), 5, "line 0 len");
        assert_eq!(line_utf16_end(&idx, 1), 5, "line 1 len");
        assert_eq!(line_utf16_end(&idx, 2), 1, "line 2 len");

        for offset in 0..=text.len() {
            if offset == 5 || offset == 11 {
                assert_eq!(
                    idx.offset_to_position(offset),
                    Position {
                        line: u32::from(offset == 11),
                        character: 5,
                    },
                    "newline offset should map to end of line"
                );
                continue;
            }
            let pos = idx.offset_to_position(offset);
            assert_eq!(
                idx.position_to_offset(pos),
                offset,
                "round-trip failed at byte {offset}"
            );
        }
    }

    #[test]
    fn crlf_handling() {
        let text = "abc\r\ndef\r\n";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 3, "trailing CRLF creates empty line 2");
        assert_eq!(line_utf16_end(&idx, 0), 3, "CRLF excluded from len");
        assert_eq!(line_utf16_end(&idx, 1), 3, "CRLF excluded from len");
        assert_eq!(line_utf16_end(&idx, 2), 0, "empty final line");

        assert_eq!(
            idx.offset_to_position(3),
            Position {
                line: 0,
                character: 3
            },
            "CR clamps to line end"
        );
        assert_eq!(
            idx.offset_to_position(4),
            Position {
                line: 0,
                character: 3
            },
            "LF clamps to line end"
        );
        assert_eq!(
            idx.offset_to_position(5),
            Position {
                line: 1,
                character: 0
            },
            "start of line 1"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 1,
                character: 2
            }),
            7,
            "byte offset on CRLF line 1"
        );
    }

    #[test]
    fn cjk_three_byte_single_utf16() {
        let text = "a中b文c\n测试";
        let idx = LineIndex::new(text);
        assert_eq!(line_utf16_end(&idx, 0), 5, "a中b文c is 5 UTF-16 units");
        assert_eq!(line_utf16_end(&idx, 1), 2, "测试 is 2 UTF-16 units");

        let cases = [
            (
                0,
                Position {
                    line: 0,
                    character: 0,
                },
            ),
            (
                1,
                Position {
                    line: 0,
                    character: 1,
                },
            ),
            (
                4,
                Position {
                    line: 0,
                    character: 2,
                },
            ),
            (
                5,
                Position {
                    line: 0,
                    character: 3,
                },
            ),
            (
                8,
                Position {
                    line: 0,
                    character: 4,
                },
            ),
            (
                9,
                Position {
                    line: 0,
                    character: 5,
                },
            ),
            (
                10,
                Position {
                    line: 1,
                    character: 0,
                },
            ),
            (
                13,
                Position {
                    line: 1,
                    character: 1,
                },
            ),
            (
                16,
                Position {
                    line: 1,
                    character: 2,
                },
            ),
        ];
        for (byte_off, expected_pos) in cases {
            assert_eq!(
                idx.offset_to_position(byte_off),
                expected_pos,
                "offset_to_position({byte_off})"
            );
            assert_eq!(
                idx.position_to_offset(expected_pos),
                byte_off,
                "position_to_offset({expected_pos:?})"
            );
        }

        // Mid-character byte offsets clamp cleanly to the character boundary.
        assert_eq!(
            idx.offset_to_position(2),
            Position {
                line: 0,
                character: 1
            },
            "mid-CJK byte 2 clamps to start of 中"
        );
        assert_eq!(
            idx.offset_to_position(3),
            Position {
                line: 0,
                character: 1
            },
            "mid-CJK byte 3 clamps to start of 中"
        );
    }

    #[test]
    fn emoji_surrogate_pair_round_trip() {
        let text = "a😀中b\r\n🚀end";
        let idx = LineIndex::new(text);
        assert_eq!(
            line_utf16_end(&idx, 0),
            5,
            "a(1) + 😀(2) + 中(1) + b(1) = 5 UTF-16 units"
        );
        assert_eq!(
            line_utf16_end(&idx, 1),
            5,
            "🚀(2) + end(3) = 5 UTF-16 units"
        );

        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 1
            }),
            1,
            "start of emoji"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 2
            }),
            1,
            "mid-surrogate clamps to start of emoji"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 3
            }),
            5,
            "start of CJK after emoji"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 4
            }),
            8,
            "start of b after CJK"
        );
        assert_eq!(
            idx.offset_to_position(3),
            Position {
                line: 0,
                character: 1
            },
            "mid-emoji byte clamps to emoji start"
        );
        assert_eq!(
            idx.offset_to_position(5),
            Position {
                line: 0,
                character: 3
            },
            "CJK after emoji"
        );
        let emoji_start = idx.position_to_offset(Position {
            line: 1,
            character: 0,
        });
        let emoji_end = idx.position_to_offset(Position {
            line: 1,
            character: 2,
        });
        let line_end = idx.position_to_offset(Position {
            line: 1,
            character: 5,
        });
        assert_eq!(
            &text[emoji_start..emoji_end],
            "🚀",
            "UTF-16 surrogate boundaries isolate emoji"
        );
        assert_eq!(
            &text[emoji_end..line_end],
            "end",
            "UTF-16 boundaries isolate ASCII after emoji"
        );
    }

    #[test]
    fn empty_and_clamping() {
        let idx = LineIndex::new("");
        assert_eq!(idx.line_count(), 1, "empty doc still has line 0");
        assert_eq!(
            idx.offset_to_position(99),
            Position {
                line: 0,
                character: 0
            },
            "clamps empty doc"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 5,
                character: 10
            }),
            0,
            "clamps past last line"
        );
    }

    #[test]
    fn standalone_cr_and_mixed_line_endings() {
        let text = "ab\rcd\r\nef\n\rgh\r";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 6, "mixed CR/CRLF/LF/empty CR lines");
        assert_eq!(idx.line_byte_range(0), Some(0..2), "line 0 content");
        assert_eq!(idx.line_byte_range(1), Some(3..5), "line 1 content");
        assert_eq!(idx.line_byte_range(2), Some(7..9), "line 2 content");
        assert_eq!(idx.line_byte_range(3), Some(10..10), "line 3 empty CR");
        assert_eq!(idx.line_byte_range(4), Some(11..13), "line 4 content");
        assert_eq!(idx.line_byte_range(5), Some(14..14), "line 5 trailing CR");

        assert_eq!(
            idx.offset_to_position(2),
            Position {
                line: 0,
                character: 2
            },
            "CR clamps to end of line 0"
        );
        assert_eq!(
            idx.offset_to_position(3),
            Position {
                line: 1,
                character: 0
            },
            "byte after standalone CR starts line 1"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 4,
                character: 1
            }),
            12,
            "line 4 col 1 maps to h's predecessor g+1"
        );
    }

    #[test]
    fn mixed_two_three_four_byte_utf8_round_trip() {
        // 'é' = 2B/1U16, '中' = 3B/1U16, '😀' = 4B/2U16
        let text = "aé中😀z";
        let idx = LineIndex::new(text);
        assert_eq!(line_utf16_end(&idx, 0), 6, "1+1+1+2+1 = 6 UTF-16 units");
        for (byte_off, expected_ch) in [(0, 0), (1, 1), (3, 2), (6, 3), (10, 5), (11, 6)] {
            let pos = Position {
                line: 0,
                character: expected_ch,
            };
            assert_eq!(
                idx.offset_to_position(byte_off),
                pos,
                "offset_to_position({byte_off})"
            );
            assert_eq!(
                idx.position_to_offset(pos),
                byte_off,
                "position_to_offset({pos:?})"
            );
        }
    }

    #[test]
    fn single_line_without_and_with_each_trailing_eol() {
        let plain = LineIndex::new("single line");
        assert_eq!(plain.line_count(), 1, "no trailing newline gives 1 line");
        assert_eq!(plain.line_byte_range(0), Some(0..11), "line 0 byte range");
        assert_eq!(plain.line_byte_range(1), None, "line 1 out of bounds");
        assert_eq!(plain.line_byte_range(u32::MAX), None, "u32::MAX OOB");

        for (src, expected_end) in [("hi\n", 2), ("hi\r\n", 2), ("hi\r", 2)] {
            let idx = LineIndex::new(src);
            assert_eq!(
                idx.line_count(),
                2,
                "trailing EOL in {src:?} creates empty line 1"
            );
            assert_eq!(
                idx.line_byte_range(0),
                Some(0..expected_end),
                "line 0 excludes EOL in {src:?}"
            );
            assert_eq!(
                idx.line_byte_range(1),
                Some(src.len()..src.len()),
                "trailing empty line byte range in {src:?}"
            );
            assert_eq!(
                idx.offset_to_position(src.len()),
                Position {
                    line: 1,
                    character: 0,
                },
                "EOF after trailing EOL maps to line 1 col 0 in {src:?}"
            );
            assert_eq!(
                idx.position_to_offset(Position {
                    line: 1,
                    character: 0,
                }),
                src.len(),
                "line 1 col 0 maps back to EOF in {src:?}"
            );
        }
    }

    #[test]
    fn consecutive_blank_lines_across_mixed_eols() {
        let text = "\n\r\n\r\n\r";
        let idx = LineIndex::new(text);
        // Byte layout: [0]='\n', [1..3]="\r\n", [3..5]="\r\n", [5]='\r' -> 5 empty lines
        assert_eq!(idx.line_count(), 5, "four EOL sequences produce 5 lines");
        let expected_starts = [0, 1, 3, 5, 6];
        for (line, start) in expected_starts.into_iter().enumerate() {
            let line_u32 = u32::try_from(line).expect("line fits u32");
            assert_eq!(
                idx.line_byte_range(line_u32),
                Some(start..start),
                "empty line {line_u32} range"
            );
            assert_eq!(
                idx.position_to_offset(Position {
                    line: line_u32,
                    character: 0,
                }),
                start,
                "empty line {line_u32} col 0 offset"
            );
            assert_eq!(
                idx.position_to_offset(Position {
                    line: line_u32,
                    character: 99,
                }),
                start,
                "empty line {line_u32} OOB col clamps to line start"
            );
        }
    }

    #[test]
    fn supplementary_plane_cjk_ext_b_zwj_flags_and_bom_round_trip() {
        // \u{FEFF} BOM (3B, 1 U16), \u{20000} CJK Ext B (4B, 2 U16),
        // \u{1F1FA}\u{1F1F8} flag (4B+4B, 2+2 U16), \u{1F468}\u{200D}\u{1F4BB} ZWJ (4+3+4B, 2+1+2 U16)
        let text = "\u{FEFF}𠀀x🇺🇸\n👨‍💻end";
        let idx = LineIndex::new(text);

        assert_eq!(
            line_utf16_end(&idx, 0),
            8,
            "BOM(1) + 𠀀(2) + x(1) + 🇺(2) + 🇸(2) = 8 UTF-16 units"
        );
        assert_eq!(
            line_utf16_end(&idx, 1),
            8,
            "👨(2) + ZWJ(1) + 💻(2) + end(3) = 8 UTF-16 units"
        );

        // Consecutive surrogate pairs on flag 🇺🇸: UTF-16 cols 4..8.
        let flag_start = "\u{FEFF}𠀀x".len();
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 4,
            }),
            flag_start,
            "first regional indicator start"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 5,
            }),
            flag_start,
            "mid first regional indicator clamps to its start"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 6,
            }),
            flag_start + 4,
            "second regional indicator start"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 7,
            }),
            flag_start + 4,
            "mid second regional indicator clamps to its start"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 8,
            }),
            flag_start + 8,
            "line 0 end after flag"
        );

        // Mid-character byte offsets inside 4-byte CJK Ext B (bytes 3..7).
        for mid in 4..=6 {
            assert_eq!(
                idx.offset_to_position(mid),
                Position {
                    line: 0,
                    character: 1,
                },
                "mid-byte {mid} inside CJK Ext B clamps to col 1"
            );
        }
    }

    #[test]
    fn wide_char_only_and_ascii_around_wide_chars_and_clamping() {
        let text = "abc😀def🚀ghi\n😀🚀中é\nplain";
        let idx = LineIndex::new(text);

        // Test ASCII before first wide char (wide partition idx == 0), between wide chars,
        // after last wide char, and a line with zero ASCII characters.
        for (line_no, line_str) in text.split('\n').enumerate() {
            let line_u32 = u32::try_from(line_no).expect("line fits u32");
            let line_range = idx.line_byte_range(line_u32).expect("line range");
            let mut utf16 = 0_u32;
            for (byte_rel, ch) in line_str.char_indices() {
                let abs_byte = line_range.start + byte_rel;
                let expected = Position {
                    line: line_u32,
                    character: utf16,
                };
                assert_eq!(
                    idx.offset_to_position(abs_byte),
                    expected,
                    "offset_to_position line {line_u32} byte {abs_byte}"
                );
                assert_eq!(
                    idx.position_to_offset(expected),
                    abs_byte,
                    "position_to_offset line {line_u32} col {utf16}"
                );
                for inner in 1..ch.len_utf8() {
                    assert_eq!(
                        idx.offset_to_position(abs_byte + inner),
                        expected,
                        "mid-char byte clamps to char start"
                    );
                }
                if ch.len_utf16() == 2 {
                    assert_eq!(
                        idx.position_to_offset(Position {
                            line: line_u32,
                            character: utf16 + 1,
                        }),
                        abs_byte,
                        "mid-surrogate clamps to char start"
                    );
                }
                utf16 += u32::try_from(ch.len_utf16()).expect("utf16 len");
            }
            // Out-of-bounds character on each line clamps to that line's content end.
            assert_eq!(
                idx.position_to_offset(Position {
                    line: line_u32,
                    character: u32::MAX,
                }),
                line_range.end,
                "u32::MAX character clamps to line {line_u32} end"
            );
        }

        // Out-of-bounds offsets and lines clamp to EOF.
        assert_eq!(
            idx.offset_to_position(usize::MAX),
            Position {
                line: 2,
                character: 5,
            },
            "usize::MAX byte offset clamps to EOF"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: u32::MAX,
                character: 0,
            }),
            text.len(),
            "u32::MAX line clamps to total_bytes"
        );
    }

    #[test]
    fn byte_range_to_range_spans_multiline_wide_chars_and_clamps_oob() {
        let text = "a😀\r\n中b\rc";
        let idx = LineIndex::new(text);

        let emoji_start = 1;
        let b_end = text.find('\r').expect("first cr") + 2 + "中b".len();
        let span = idx.byte_range_to_range(emoji_start..b_end);
        assert_eq!(
            span,
            Range {
                start: Position {
                    line: 0,
                    character: 1,
                },
                end: Position {
                    line: 1,
                    character: 2,
                },
            },
            "multiline range across CRLF and wide chars"
        );

        let zero_width = idx.byte_range_to_range(emoji_start..emoji_start);
        assert_eq!(
            zero_width.start, zero_width.end,
            "zero-width byte range yields empty Range"
        );

        let oob = idx.byte_range_to_range(0..text.len() + 500);
        assert_eq!(
            oob.end,
            Position {
                line: 2,
                character: 1,
            },
            "OOB byte_range end clamps to EOF"
        );
    }

    #[test]
    fn exhaustive_byte_and_utf16_round_trip_across_all_scripts_and_eols() {
        let text = "\u{FEFF}aé中😀\r\nПривет𠀀!\r\n\rαβγ\n한글カタカナ\r😀\n";
        let idx = LineIndex::new(text);
        let expected_lines: Vec<&str> = crate::split_lines_all_eols(text).collect();
        assert_eq!(
            idx.line_count(),
            expected_lines.len(),
            "LineIndex line count matches split_lines_all_eols"
        );

        let mut prev_pos = Position {
            line: 0,
            character: 0,
        };
        for offset in 0..=text.len() {
            let pos = idx.offset_to_position(offset);
            assert!(
                pos >= prev_pos,
                "offset_to_position must be monotonic at byte {offset}: {pos:?} < {prev_pos:?}"
            );
            prev_pos = pos;
        }

        for (line_idx, line_str) in expected_lines.iter().enumerate() {
            let line_u32 = u32::try_from(line_idx).expect("line u32");
            let byte_range = idx.line_byte_range(line_u32).expect("line range");
            assert_eq!(
                &text[byte_range.clone()],
                *line_str,
                "line {line_u32} slice matches split_lines_all_eols"
            );

            let mut utf16 = 0_u32;
            for (rel, ch) in line_str.char_indices() {
                let abs = byte_range.start + rel;
                let pos = Position {
                    line: line_u32,
                    character: utf16,
                };
                assert_eq!(idx.offset_to_position(abs), pos, "exact char start");
                assert_eq!(idx.position_to_offset(pos), abs, "exact round-trip");
                utf16 += u32::try_from(ch.len_utf16()).expect("u16 len");
            }
            let end_pos = Position {
                line: line_u32,
                character: utf16,
            };
            assert_eq!(
                idx.offset_to_position(byte_range.end),
                end_pos,
                "line end pos"
            );
            assert_eq!(
                idx.position_to_offset(end_pos),
                byte_range.end,
                "line end round-trip"
            );
        }
    }
}
