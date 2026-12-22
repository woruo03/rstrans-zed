//! Exact O(log N) bidirectional index between UTF-8 byte offsets and UTF-16 LSP positions.

use std::ops::Range as ByteRange;

use rstrans_protocol::types::{Position, Range};

use crate::error::ExtractError;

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
    byte_full_end: usize,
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

impl LineIndex {
    /// Build a new `LineIndex` from a UTF-8 document string.
    pub fn new(text: &str) -> Self {
        let mut lines = Vec::new();
        let mut wide_chars = Vec::new();

        let bytes = text.as_bytes();
        let mut pos = 0_usize;

        loop {
            let line_start = pos;
            let (content_end, full_end, has_newline) = {
                let mut found = None;
                while pos < bytes.len() {
                    let b = bytes[pos];
                    if b == b'\r' {
                        let c_end = pos;
                        let f_end = if bytes.get(pos + 1) == Some(&b'\n') {
                            pos + 2
                        } else {
                            pos + 1
                        };
                        pos = f_end;
                        found = Some((c_end, f_end, true));
                        break;
                    }
                    if b == b'\n' {
                        let c_end = pos;
                        let f_end = pos + 1;
                        pos = f_end;
                        found = Some((c_end, f_end, true));
                        break;
                    }
                    pos += 1;
                }
                found.unwrap_or((bytes.len(), bytes.len(), false))
            };

            let wide_start = wide_chars.len();
            let line_slice = &text[line_start..content_end];
            let utf16_len = if line_slice.is_ascii() {
                u32::try_from(line_slice.len()).unwrap_or(u32::MAX)
            } else {
                let mut byte_rel = 0_usize;
                let mut utf16_rel = 0_u32;
                for ch in line_slice.chars() {
                    let utf8_len = ch.len_utf8();
                    let utf16_unit_len = u32::try_from(ch.len_utf16()).unwrap_or(1);
                    if utf8_len > 1
                        && let (Ok(byte_start), Ok(byte_end)) = (
                            u32::try_from(byte_rel),
                            u32::try_from(byte_rel + utf8_len),
                        )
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
                byte_full_end: full_end,
                utf16_len,
                wide_start,
                wide_end,
            });

            if !has_newline {
                break;
            }
        }

        Self {
            lines,
            wide_chars,
            total_bytes: text.len(),
        }
    }

    /// Return the total number of lines in the indexed document (always at least 1).
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Return the content byte range (excluding trailing `\r`/`\n`) for `line`.
    pub fn line_byte_range(&self, line: u32) -> Option<ByteRange<usize>> {
        let meta = self.lines.get(usize::try_from(line).ok()?)?;
        Some(meta.byte_start..meta.byte_content_end)
    }

    /// Return the full byte range (including trailing newline if present) for `line`.
    pub fn line_full_byte_range(&self, line: u32) -> Option<ByteRange<usize>> {
        let meta = self.lines.get(usize::try_from(line).ok()?)?;
        Some(meta.byte_start..meta.byte_full_end)
    }

    /// Return the length of `line` in UTF-16 code units (excluding trailing `\r`/`\n`).
    pub fn line_utf16_len(&self, line: u32) -> Option<u32> {
        let meta = self.lines.get(usize::try_from(line).ok()?)?;
        Some(meta.utf16_len)
    }

    /// Convert a UTF-8 byte offset into a UTF-16 `Position` in O(log N) time.
    ///
    /// Out-of-bounds offsets clamp to the end of the document. Offsets that land
    /// inside a line terminator clamp to the end of that line's content, and
    /// offsets inside a multi-byte UTF-8 character clamp to that character's start.
    pub fn offset_to_position(&self, offset: usize) -> Position {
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
    pub fn position_to_offset(&self, position: Position) -> usize {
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

    /// Convert a UTF-16 `Position` into a UTF-8 byte offset, failing if out of bounds
    /// or inside a UTF-16 surrogate pair.
    pub fn position_to_offset_strict(&self, position: Position) -> Result<usize, ExtractError> {
        let line_idx = usize::try_from(position.line).map_err(|_| ExtractError::OutOfBounds)?;
        let meta = self.lines.get(line_idx).ok_or(ExtractError::OutOfBounds)?;
        if position.character > meta.utf16_len {
            return Err(ExtractError::OutOfBounds);
        }
        let byte_rel = self
            .utf16_to_byte_rel_strict(*meta, position.character)
            .ok_or(ExtractError::OutOfBounds)?;
        Ok(meta.byte_start + byte_rel)
    }

    /// Convert a UTF-8 byte range into a UTF-16 `Range`.
    pub fn byte_range_to_range(&self, byte_range: ByteRange<usize>) -> Range {
        Range {
            start: self.offset_to_position(byte_range.start),
            end: self.offset_to_position(byte_range.end),
        }
    }

    /// Slice `text` using a UTF-16 `Range`, returning `OutOfBounds` if invalid.
    pub fn slice_range<'a>(&self, text: &'a str, range: Range) -> Result<&'a str, ExtractError> {
        let start = self.position_to_offset_strict(range.start)?;
        let end = self.position_to_offset_strict(range.end)?;
        if start > end {
            return Err(ExtractError::OutOfBounds);
        }
        text.get(start..end).ok_or(ExtractError::OutOfBounds)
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
        self.utf16_to_byte_rel_inner(meta, utf16_rel, SurrogatePolicy::Clamp)
            .unwrap_or(meta.byte_content_end - meta.byte_start)
    }

    fn utf16_to_byte_rel_strict(&self, meta: LineMeta, utf16_rel: u32) -> Option<usize> {
        self.utf16_to_byte_rel_inner(meta, utf16_rel, SurrogatePolicy::Strict)
    }

    fn utf16_to_byte_rel_inner(
        &self,
        meta: LineMeta,
        utf16_rel: u32,
        policy: SurrogatePolicy,
    ) -> Option<usize> {
        let wide = &self.wide_chars[meta.wide_start..meta.wide_end];
        if wide.is_empty() {
            return usize::try_from(utf16_rel).ok();
        }
        let idx = wide.partition_point(|w| w.utf16_end <= utf16_rel);
        if let Some(cur) = wide.get(idx)
            && utf16_rel >= cur.utf16_start
        {
            let byte_start = usize::try_from(cur.byte_start).ok()?;
            return match policy {
                SurrogatePolicy::Clamp => Some(byte_start),
                SurrogatePolicy::Strict => (utf16_rel == cur.utf16_start).then_some(byte_start),
            };
        }
        if idx == 0 {
            return usize::try_from(utf16_rel).ok();
        }
        let prev = wide[idx - 1];
        let byte_end = usize::try_from(prev.byte_end).ok()?;
        let ascii_after = match policy {
            SurrogatePolicy::Clamp => {
                usize::try_from(utf16_rel.saturating_sub(prev.utf16_end)).unwrap_or(0)
            }
            SurrogatePolicy::Strict => {
                usize::try_from(utf16_rel.saturating_sub(prev.utf16_end)).ok()?
            }
        };
        Some(byte_end + ascii_after)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurrogatePolicy {
    Clamp,
    Strict,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_lf_round_trip() {
        let text = "hello\nworld\n!";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 3, "expected 3 lines");
        assert_eq!(idx.line_utf16_len(0), Some(5), "line 0 len");
        assert_eq!(idx.line_utf16_len(1), Some(5), "line 1 len");
        assert_eq!(idx.line_utf16_len(2), Some(1), "line 2 len");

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
        assert_eq!(idx.line_utf16_len(0), Some(3), "CRLF excluded from len");
        assert_eq!(idx.line_utf16_len(1), Some(3), "CRLF excluded from len");
        assert_eq!(idx.line_utf16_len(2), Some(0), "empty final line");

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
        assert_eq!(idx.line_utf16_len(0), Some(5), "a中b文c is 5 UTF-16 units");
        assert_eq!(idx.line_utf16_len(1), Some(2), "测试 is 2 UTF-16 units");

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
            idx.line_utf16_len(0),
            Some(5),
            "a(1) + 😀(2) + 中(1) + b(1) = 5 UTF-16 units"
        );
        assert_eq!(
            idx.line_utf16_len(1),
            Some(5),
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
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 1,
                        character: 0
                    },
                    end: Position {
                        line: 1,
                        character: 2
                    },
                }
            ),
            Ok("🚀"),
            "slice single emoji via UTF-16 surrogate range"
        );
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 1,
                        character: 2
                    },
                    end: Position {
                        line: 1,
                        character: 5
                    },
                }
            ),
            Ok("end"),
            "slice ASCII after emoji"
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
        assert_eq!(
            idx.position_to_offset_strict(Position {
                line: 1,
                character: 0
            }),
            Err(ExtractError::OutOfBounds),
            "strict rejects out of bounds line"
        );
    }

    #[test]
    fn strict_rejects_mid_surrogate_positions_and_slices() {
        let text = "a😀";
        let idx = LineIndex::new(text);

        assert_eq!(
            idx.position_to_offset_strict(Position {
                line: 0,
                character: 1
            }),
            Ok(1),
            "start of emoji surrogate pair is valid"
        );
        assert_eq!(
            idx.position_to_offset_strict(Position {
                line: 0,
                character: 2
            }),
            Err(ExtractError::OutOfBounds),
            "mid-surrogate offset must be rejected in strict mode"
        );
        assert_eq!(
            idx.position_to_offset_strict(Position {
                line: 0,
                character: 3
            }),
            Ok(5),
            "end of emoji surrogate pair is valid"
        );
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 0,
                        character: 1
                    },
                    end: Position {
                        line: 0,
                        character: 2
                    },
                }
            ),
            Err(ExtractError::OutOfBounds),
            "slice ending mid-surrogate must fail"
        );
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 0,
                        character: 2
                    },
                    end: Position {
                        line: 0,
                        character: 3
                    },
                }
            ),
            Err(ExtractError::OutOfBounds),
            "slice starting mid-surrogate must fail"
        );
        assert_eq!(
            idx.position_to_offset(Position {
                line: 0,
                character: 2
            }),
            1,
            "non-strict lookup still clamps to emoji start"
        );
    }

    #[test]
    fn standalone_cr_and_mixed_line_endings() {
        let text = "ab\rcd\r\nef\n\rgh\r";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 6, "mixed CR/CRLF/LF/empty CR lines");
        assert_eq!(idx.line_byte_range(0), Some(0..2), "line 0 content");
        assert_eq!(idx.line_full_byte_range(0), Some(0..3), "line 0 full CR");
        assert_eq!(idx.line_byte_range(1), Some(3..5), "line 1 content");
        assert_eq!(idx.line_full_byte_range(1), Some(3..7), "line 1 full CRLF");
        assert_eq!(idx.line_byte_range(2), Some(7..9), "line 2 content");
        assert_eq!(idx.line_full_byte_range(2), Some(7..10), "line 2 full LF");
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
        assert_eq!(idx.line_utf16_len(0), Some(6), "1+1+1+2+1 = 6 UTF-16 units");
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
    fn slice_range_handles_inverted_and_empty_ranges() {
        let text = "hello\nworld";
        let idx = LineIndex::new(text);
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 0,
                        character: 2
                    },
                    end: Position {
                        line: 0,
                        character: 2
                    },
                }
            ),
            Ok(""),
            "empty range returns empty slice"
        );
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 1,
                        character: 0
                    },
                    end: Position {
                        line: 0,
                        character: 3
                    },
                }
            ),
            Err(ExtractError::OutOfBounds),
            "inverted cross-line range returns OutOfBounds"
        );
        assert_eq!(
            idx.slice_range(
                text,
                Range {
                    start: Position {
                        line: 0,
                        character: 4
                    },
                    end: Position {
                        line: 0,
                        character: 1
                    },
                }
            ),
            Err(ExtractError::OutOfBounds),
            "inverted same-line range returns OutOfBounds"
        );
    }
}
