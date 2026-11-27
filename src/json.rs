//! JavaScript's JSON semantics, so every value the port prints is what the
//! TypeScript build printed: numbers as JavaScript holds and writes them,
//! object keys in JavaScript's enumeration order, and
//! `JSON.stringify(value, null, 2)` byte for byte.
//!
//! Values are serde_json's [`Value`]. serde_json's `preserve_order` feature
//! makes a [`Map`] keep its insertion order, so an object built in
//! JavaScript's order is written in it.

use std::collections::HashSet;
use std::io;

use serde::Serialize;
use serde_json::ser::{Formatter, PrettyFormatter};
use serde_json::{Map, Number, Value};

/// 2^53: every integer up to it in magnitude is exactly a double.
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// A JS number as JSON: NaN/±Infinity -> Null (JSON.stringify writes null);
/// integral with |x| <= 2^53 -> an i64 Number; otherwise an f64 Number.
pub fn js_number(x: f64) -> Value {
    if !x.is_finite() {
        return Value::Null;
    }
    if x.fract() == 0.0 && x.abs() <= MAX_EXACT_INTEGER {
        // Exact: x is an integer well inside i64. -0 becomes 0, as
        // JSON.stringify writes it.
        return Value::from(x as i64);
    }
    Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// A canonical array index: "0", or no leading zero, all digits, value < 2^32 - 1.
pub fn is_array_index(key: &str) -> bool {
    array_index(key).is_some()
}

/// The index an array-index key names.
fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0"
        || (!key.is_empty() && !key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit()));
    if !canonical {
        return None;
    }
    key.parse::<u32>().ok().filter(|&index| index < u32::MAX)
}

/// Items in JavaScript's own-property order: those whose key is an array
/// index first, ascending, then the rest in the order given.
fn in_js_order<T>(items: impl IntoIterator<Item = T>, key: impl Fn(&T) -> &str) -> Vec<T> {
    let (mut indexed, named): (Vec<_>, Vec<_>) = items
        .into_iter()
        .map(|item| (array_index(key(&item)), item))
        .partition(|(index, _)| index.is_some());
    indexed.sort_by_key(|(index, _)| *index);
    indexed
        .into_iter()
        .chain(named)
        .map(|(_, item)| item)
        .collect()
}

/// A JavaScript object under construction.
#[derive(Debug, Clone, Default)]
pub struct JsObject {
    /// In insertion order.
    entries: Map<String, Value>,
}

/// Equal entries in the same insertion order: objects that enumerate alike.
impl PartialEq for JsObject {
    fn eq(&self, other: &Self) -> bool {
        self.entries.iter().eq(other.entries.iter())
    }
}

impl JsObject {
    /// Sets a property. An existing key keeps its position and takes the new
    /// value.
    pub fn set(&mut self, key: &str, value: Value) {
        match self.entries.get_mut(key) {
            Some(existing) => *existing = value,
            None => {
                self.entries.insert(key.to_owned(), value);
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.get(key)
    }

    /// The object as a Value::Object in JavaScript's enumeration order:
    /// array-index keys ascending first, then the rest in insertion order.
    pub fn into_value(self) -> Value {
        if !self.entries.keys().any(|k| is_array_index(k)) {
            return Value::Object(self.entries);
        }
        Value::Object(in_js_order(self.entries, |(k, _)| k).into_iter().collect())
    }
}

/// Object.keys order of an object whose keys were inserted in this order
/// (dedupes, first position wins).
pub fn js_key_order<I: IntoIterator<Item = String>>(keys: I) -> Vec<String> {
    let mut seen = HashSet::new();
    let unique = keys.into_iter().filter(|k| seen.insert(k.clone()));
    in_js_order(unique, |k| k)
}

/// What JSON.parse would have produced: every number through f64 and
/// [`js_number`], object keys in JavaScript's order, recursively. serde_json
/// already keeps a repeated key's first position with its last value, as
/// JSON.parse does, and with its float_roundtrip feature reads a number as
/// the nearest f64, as JSON.parse does.
pub fn from_parsed_json(v: Value) -> Value {
    match v {
        Value::Number(n) => js_number(n.as_f64().unwrap_or(f64::NAN)),
        Value::Array(items) => Value::Array(items.into_iter().map(from_parsed_json).collect()),
        Value::Object(map) => JsObject {
            entries: map
                .into_iter()
                .map(|(k, v)| (k, from_parsed_json(v)))
                .collect(),
        }
        .into_value(),
        other => other,
    }
}

/// JSON.stringify(v, null, 2), byte for byte.
pub fn stringify_pretty(v: &Value) -> String {
    let mut out = Vec::new();
    let formatter = JsFormatter(PrettyFormatter::with_indent(b"  "));
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    v.serialize(&mut serializer)
        .expect("a JSON value always serialises");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// serde_json's pretty layout (which is JSON.stringify's with a two-space
/// indent) with numbers written as JavaScript writes them: by
/// Number::toString, and an integer past 2^53 as the double JavaScript
/// would hold. String escaping is serde_json's, the same as JSON.stringify's.
struct JsFormatter(PrettyFormatter<'static>);

impl Formatter for JsFormatter {
    fn write_i64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i64) -> io::Result<()> {
        if value.unsigned_abs() <= 1 << 53 {
            write!(writer, "{value}")
        } else {
            self.write_f64(writer, value as f64)
        }
    }

    fn write_u64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u64) -> io::Result<()> {
        if value <= 1 << 53 {
            write!(writer, "{value}")
        } else {
            self.write_f64(writer, value as f64)
        }
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, f64::from(value))
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(ryu_js::Buffer::new().format(value).as_bytes())
    }

    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_array(writer)
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_array(writer)
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_array_value(writer, first)
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_array_value(writer)
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_object(writer)
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_object(writer)
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_object_key(writer, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_object_value(writer)
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_object_value(writer)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The keys of an object value, in order.
    fn keys(v: &Value) -> Vec<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }

    // Every golden below is node -e 'console.log(JSON.stringify(<value>, null, 2))'.

    #[test]
    fn numbers_are_written_as_javascript_writes_them() {
        let cases = [
            (1.0, "1"),
            (1.5, "1.5"),
            (1e21, "1e+21"),
            (-1e21, "-1e+21"),
            (1e-7, "1e-7"),
            (0.1 + 0.2, "0.30000000000000004"),
            (-0.0, "0"),
            (2f64.powi(53), "9007199254740992"),
            (2f64.powi(53) + 2.0, "9007199254740994"),
            (1e16, "10000000000000000"),
            (123456789.123, "123456789.123"),
            (123e-20, "1.23e-18"),
            (0.000001, "0.000001"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::NAN, "null"),
            (f64::NEG_INFINITY, "null"),
            (f64::INFINITY, "null"),
        ];
        for (x, golden) in cases {
            assert_eq!(stringify_pretty(&js_number(x)), golden, "{x:?}");
        }
    }

    #[test]
    fn js_number_keeps_safe_integers_as_integers() {
        assert_eq!(js_number(3.0).as_i64(), Some(3));
        assert_eq!(js_number(-0.0).as_i64(), Some(0));
        assert_eq!(js_number(-(2f64.powi(53))).as_i64(), Some(-(1 << 53)));
        assert!(js_number(2f64.powi(53) + 2.0).is_f64());
        assert!(js_number(1.5).is_f64());
        assert_eq!(js_number(f64::NAN), Value::Null);
    }

    #[test]
    fn integers_past_2_pow_53_are_written_as_the_nearest_double() {
        assert_eq!(
            stringify_pretty(&json!(9007199254740993u64)),
            "9007199254740992"
        );
        assert_eq!(
            stringify_pretty(&json!(-9007199254740993i64)),
            "-9007199254740992"
        );
        assert_eq!(stringify_pretty(&json!(u64::MAX)), "18446744073709552000");
        assert_eq!(
            stringify_pretty(&json!(9007199254740992u64)),
            "9007199254740992"
        );
        assert_eq!(stringify_pretty(&json!(-42)), "-42");
    }

    #[test]
    fn nested_values_are_indented_by_two_spaces() {
        let v = json!({"a": [1, {"b": [], "c": {}}, [2, [3]]], "d": null, "e": true, "f": "x"});
        assert_eq!(
            stringify_pretty(&v),
            "{\n  \"a\": [\n    1,\n    {\n      \"b\": [],\n      \"c\": {}\n    },\n    [\n      2,\n      [\n        3\n      ]\n    ]\n  ],\n  \"d\": null,\n  \"e\": true,\n  \"f\": \"x\"\n}"
        );
        assert_eq!(stringify_pretty(&json!([])), "[]");
        assert_eq!(stringify_pretty(&json!({})), "{}");
    }

    #[test]
    fn strings_are_escaped_as_javascript_escapes_them() {
        let cases = [
            (
                "\u{0}\u{1}\u{8}\t\n\u{b}\u{c}\r\u{1f}\u{7f}",
                "\"\\u0000\\u0001\\b\\t\\n\\u000b\\f\\r\\u001f\u{7f}\"",
            ),
            ("\u{2028}\u{2029}", "\"\u{2028}\u{2029}\""),
            (
                "say \"hi\" \\ back/slash",
                "\"say \\\"hi\\\" \\\\ back/slash\"",
            ),
        ];
        for (s, golden) in cases {
            assert_eq!(stringify_pretty(&json!(s)), golden, "{s:?}");
        }
    }

    #[test]
    fn is_array_index_accepts_only_canonical_indices_below_2_pow_32_minus_1() {
        for key in ["0", "1", "10", "4294967294"] {
            assert!(is_array_index(key), "{key:?}");
        }
        for key in [
            "",
            "00",
            "01",
            "-1",
            "+1",
            "1.0",
            "1e3",
            " 1",
            "4294967295",
            "99999999999",
            "\u{ff11}",
        ] {
            assert!(!is_array_index(key), "{key:?}");
        }
    }

    #[test]
    fn objects_enumerate_array_indices_first_then_insertion_order() {
        let mut obj = JsObject::default();
        for (key, n) in [
            ("b", 1),
            ("10", 2),
            ("2", 3),
            ("a", 4),
            ("01", 5),
            ("4294967295", 6),
            ("4294967294", 7),
        ] {
            obj.set(key, json!(n));
        }
        let v = obj.into_value();
        assert_eq!(
            keys(&v),
            ["2", "10", "4294967294", "b", "a", "01", "4294967295"]
        );
        assert_eq!(
            stringify_pretty(&v),
            "{\n  \"2\": 3,\n  \"10\": 2,\n  \"4294967294\": 7,\n  \"b\": 1,\n  \"a\": 4,\n  \"01\": 5,\n  \"4294967295\": 6\n}"
        );
    }

    #[test]
    fn set_on_an_existing_key_replaces_the_value_in_its_first_position() {
        let mut obj = JsObject::default();
        obj.set("a", json!(1));
        obj.set("b", json!(2));
        obj.set("a", json!(3));
        assert_eq!(obj.get("a"), Some(&json!(3)));
        assert_eq!(obj.get("c"), None);
        let v = obj.into_value();
        assert_eq!(keys(&v), ["a", "b"]);
        assert_eq!(v, json!({"a": 3, "b": 2}));
    }

    #[test]
    fn objects_are_equal_only_with_the_same_entries_in_the_same_order() {
        let mut ab = JsObject::default();
        ab.set("a", json!(1));
        ab.set("b", json!(2));
        let mut ba = JsObject::default();
        ba.set("b", json!(2));
        ba.set("a", json!(1));
        assert_ne!(ab, ba);
        let mut again = JsObject::default();
        again.set("a", json!(1));
        again.set("b", json!(2));
        assert_eq!(ab, again);
    }

    #[test]
    fn js_key_order_is_object_keys_order() {
        let order = js_key_order(["b", "10", "2", "a", "b", "01", "2"].map(String::from));
        assert_eq!(order, ["2", "10", "b", "a", "01"]);
    }

    #[test]
    fn from_parsed_json_gives_what_json_parse_gives() {
        let parsed: Value = serde_json::from_str("{\"b\":1.0,\"1\":[2.50,1e2]}").unwrap();
        let v = from_parsed_json(parsed);
        // JSON.stringify(JSON.parse('{"b":1.0,"1":[2.50,1e2]}'), null, 2)
        assert_eq!(
            stringify_pretty(&v),
            "{\n  \"1\": [\n    2.5,\n    100\n  ],\n  \"b\": 1\n}"
        );
        assert_eq!(v["b"].as_i64(), Some(1));

        let parsed: Value =
            serde_json::from_str("[18446744073709551615, {\"z\": {\"3\": 0, \"y\": -0.0}}]")
                .unwrap();
        assert_eq!(
            stringify_pretty(&from_parsed_json(parsed)),
            "[\n  18446744073709552000,\n  {\n    \"z\": {\n      \"3\": 0,\n      \"y\": 0\n    }\n  }\n]"
        );

        // JSON.parse('{"a":1,"b":2,"a":3}'): the first position, the last value.
        let parsed: Value = serde_json::from_str("{\"a\":1,\"b\":2,\"a\":3}").unwrap();
        assert_eq!(
            stringify_pretty(&from_parsed_json(parsed)),
            "{\n  \"a\": 3,\n  \"b\": 2\n}"
        );
    }

    /// serde_json reads numbers correctly rounded only with its
    /// float_roundtrip feature, which JSON.parse's reading needs.
    #[test]
    fn parsed_numbers_are_rounded_as_json_parse_rounds_them() {
        // Each golden is JSON.stringify(JSON.parse(text), null, 2).
        let cases = [
            ("-123456789012345678901", "-123456789012345680000"),
            ("1082657.2217047215", "1082657.2217047215"),
            ("1.2319406347812271743e-284", "1.2319406347812271e-284"),
            (
                "[123456789012345678901234567890, 0.1000000000000000055511151231257827, 2.2250738585072011e-308]",
                "[\n  1.2345678901234568e+29,\n  0.1,\n  2.225073858507201e-308\n]",
            ),
        ];
        for (text, golden) in cases {
            let parsed: Value = serde_json::from_str(text).unwrap();
            assert_eq!(
                stringify_pretty(&from_parsed_json(parsed)),
                golden,
                "{text}"
            );
        }
    }
}
