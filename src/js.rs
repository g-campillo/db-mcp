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

/// What `Number(s)` gives for a string: ECMAScript's StringToNumber.
/// Whitespace around the literal is ignored and an empty string is 0. A
/// literal is `Infinity` with an optional sign, an unsigned hex (`0x`), octal
/// (`0o`) or binary (`0b`) integer, or a decimal number with an optional
/// sign, fraction and exponent; anything else is NaN. Unlike Rust's
/// `str::parse::<f64>`, `inf`, `infinity` and `nan` are not numbers.
pub fn js_string_to_number(s: &str) -> f64 {
    let s = js_trim(s);
    match s {
        "" => return 0.0,
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let radix = match s.get(..2) {
        Some("0x" | "0X") => Some(16),
        Some("0o" | "0O") => Some(8),
        Some("0b" | "0B") => Some(2),
        _ => None,
    };
    let number = match radix {
        Some(radix) => radix_literal(&s[2..], radix),
        None if is_decimal_literal(s) => s.parse().ok(),
        None => None,
    };
    number.unwrap_or(f64::NAN)
}

/// `[+-]?(digits(.digits?)?|.digits)([eE][+-]?digits)?`, digits being ASCII.
fn is_decimal_literal(s: &str) -> bool {
    let b = s.strip_prefix(['+', '-']).unwrap_or(s).as_bytes();
    let digits_at = |i: usize| b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    let int_digits = digits_at(0);
    let mut i = int_digits;
    let mut fraction_digits = 0;
    if b.get(i) == Some(&b'.') {
        fraction_digits = digits_at(i + 1);
        i += 1 + fraction_digits;
    }
    if int_digits == 0 && fraction_digits == 0 {
        return false;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exponent_digits = digits_at(i);
        if exponent_digits == 0 {
            return false;
        }
        i += exponent_digits;
    }
    i == b.len()
}

/// The digits of a hex, octal or binary literal (radix 16, 8 or 2), rounded
/// to the nearest double as JavaScript rounds them; `None` when there are no
/// digits or one is not a digit of the radix.
fn radix_literal(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    let bits_per_digit = radix.trailing_zeros();
    let mut bits = Vec::with_capacity(digits.len() * bits_per_digit as usize);
    for c in digits.chars() {
        let digit = c.to_digit(radix)?;
        bits.extend(
            (0..bits_per_digit)
                .rev()
                .map(|shift| digit >> shift & 1 == 1),
        );
    }
    let Some(first_one) = bits.iter().position(|&bit| bit) else {
        return Some(0.0);
    };
    let (top, rest) = bits[first_one..].split_at((bits.len() - first_one).min(64));
    let mut mantissa = top.iter().fold(0u64, |m, &bit| m << 1 | u64::from(bit));
    // A u64 holds 11 bits more than a double keeps, so a set bit further down
    // only decides rounding, and folding it into the lowest bit keeps that.
    if rest.iter().any(|&bit| bit) {
        mantissa |= 1;
    }
    // The mantissa is at least 2^63 whenever rest is non-empty, so with more
    // than 960 bits in rest the value is at least 2^1024, past f64::MAX.
    if rest.len() > 960 {
        return Some(f64::INFINITY);
    }
    // 2^rest.len(), built from its exponent bits; multiplying by it is exact.
    let scale = f64::from_bits((1023 + rest.len() as u64) << 52);
    Some(mantissa as f64 * scale)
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
    fn js_string_to_number_reads_what_number_reads() {
        let eighty = [
            "80",
            " 80 ",
            "+80",
            "80.0",
            "80.",
            "8e1",
            "800e-1",
            "0x50",
            "0X50",
            "0o120",
            "0O120",
            "0b1010000",
            "0B1010000",
            "\u{feff}80\n",
        ];
        for s in eighty {
            assert_eq!(js_string_to_number(s), 80.0, "{s:?}");
        }
        assert_eq!(js_string_to_number(""), 0.0);
        assert_eq!(js_string_to_number("  "), 0.0);
        assert_eq!(js_string_to_number(".5"), 0.5);
        assert_eq!(js_string_to_number("-1"), -1.0);
        assert_eq!(js_string_to_number("Infinity"), f64::INFINITY);
        assert_eq!(js_string_to_number("+Infinity"), f64::INFINITY);
        assert_eq!(js_string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(js_string_to_number("1e400"), f64::INFINITY);
        assert!(js_string_to_number("-0").is_sign_negative());
    }

    #[test]
    fn js_string_to_number_is_nan_for_what_number_rejects() {
        let rejected = [
            "inf", "nan", "NaN", "infinity", "INFINITY", "8_0", "0x", "0b", "0o", "0x1g", "0b2",
            "0o8", "-0x10", "+0x10", "1e", "1e+", ".", "+", "-", "e5", "1.2.3", "abc", "8 0",
            "\u{85}80", "１",
        ];
        for s in rejected {
            assert!(js_string_to_number(s).is_nan(), "{s:?}");
        }
    }

    /// A hex, octal or binary literal is rounded to the nearest double, as
    /// Number() rounds it; the expected values come from Node.
    #[test]
    fn js_string_to_number_rounds_long_radix_literals_like_javascript() {
        // 2^53 + 1 and 2^53 + 3 are ties, rounded to the even neighbour.
        assert_eq!(js_string_to_number("0x20000000000001"), 9007199254740992.0);
        assert_eq!(js_string_to_number("0x20000000000003"), 9007199254740996.0);
        // A set bit far below the last one kept is dropped...
        let long = format!("0x1{}1", "0".repeat(20));
        assert_eq!(js_string_to_number(&long), 2f64.powi(84));
        // ...unless the bits above it are a tie, which it then rounds up.
        let sticky = format!("0x100000000000008{}1", "0".repeat(20));
        assert_eq!(
            js_string_to_number(&sticky),
            (1u64 << 52 | 1) as f64 * 2f64.powi(88)
        );
        assert_eq!(
            js_string_to_number(&format!("0x{}", "f".repeat(300))),
            f64::INFINITY
        );
        assert_eq!(js_string_to_number(&format!("0b{}1", "0".repeat(100))), 1.0);
        assert_eq!(js_string_to_number("0o777"), 511.0);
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
