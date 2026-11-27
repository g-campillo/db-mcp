//! JavaScript string semantics the TypeScript build relied on, so the port
//! trims and splits text exactly where the TypeScript did.
//!
//! Rust's `str::trim`, `split_whitespace` and `char::is_whitespace` use
//! Unicode White_Space, which differs from JavaScript's whitespace in two code
//! points: U+0085 NEXT LINE is Unicode whitespace but not JavaScript
//! whitespace, and U+FEFF, the byte order mark, is JavaScript whitespace but
//! not Unicode whitespace.

/// JavaScript's WhiteSpace and LineTerminator code points: exactly what
/// String.prototype.trim strips and what the regex class \s matches.
/// Unicode White_Space (Rust's char::is_whitespace) minus U+0085, plus U+FEFF.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// String.prototype.trim.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// s.split(/\s+/).filter(f => f !== "").
pub fn js_split_whitespace(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_js_whitespace).filter(|f| !f.is_empty())
}

/// A string's JavaScript `.length`: its length in UTF-16 code units, so a
/// character outside the Basic Multilingual Plane counts as two.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code points Node's trim() strips, found by running every code point
    /// through it. The regex class \s matches exactly the same set.
    fn trimmed_by_javascript(c: char) -> bool {
        matches!(
            u32::from(c),
            0x9..=0xd
                | 0x20
                | 0xa0
                | 0x1680
                | 0x2000..=0x200a
                | 0x2028
                | 0x2029
                | 0x202f
                | 0x205f
                | 0x3000
                | 0xfeff
        )
    }

    #[test]
    fn js_trim_strips_exactly_what_javascript_strips() {
        let mut buf = [0u8; 4];
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            assert_eq!(
                js_trim(c.encode_utf8(&mut buf)).is_empty(),
                trimmed_by_javascript(c),
                "U+{:04X}",
                u32::from(c)
            );
        }
        assert_eq!(js_trim(" \u{85}x\u{feff} "), "\u{85}x");
    }

    #[test]
    fn is_js_whitespace_differs_from_unicode_in_two_code_points() {
        assert!(!is_js_whitespace('\u{85}'));
        assert!(is_js_whitespace('\u{feff}'));
    }

    #[test]
    fn js_split_whitespace_splits_where_javascript_splits() {
        let fields: Vec<&str> = js_split_whitespace("a\u{85}b c").collect();
        assert_eq!(fields, ["a\u{85}b", "c"]);
        let fields: Vec<&str> = js_split_whitespace("\u{feff}SELECT 1").collect();
        assert_eq!(fields, ["SELECT", "1"]);
    }

    #[test]
    fn utf16_len_counts_what_javascript_length_counts() {
        assert_eq!(utf16_len(""), 0);
        assert_eq!(utf16_len("help [command]"), 14);
        assert_eq!(utf16_len("é—"), 2);
        assert_eq!(utf16_len("😀"), 2);
        assert_eq!(utf16_len("a😀b"), 4);
    }
}
