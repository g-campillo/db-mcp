//! JSON conversion and the byte budget shared by all tool results.
//! serde_json keeps insertion order and the original decimal digits.

use std::collections::HashSet;
use std::io::{self, Write};

use anyhow::{Result, bail};
use serde_json::{Number, Value, json};

use crate::db::normalize::{MAX_NUMBER_DIGITS, significant_digits};

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// For adapters that already have a binary float. Keep integral values such
/// as SQL INTs as integers, without converting exact decimals through f64.
pub fn float_value(x: f64) -> Value {
    match x {
        x if x.is_nan() => Value::from("NaN"),
        f64::INFINITY => Value::from("Infinity"),
        f64::NEG_INFINITY => Value::from("-Infinity"),
        x if x == 0.0 && x.is_sign_negative() => Value::from(x),
        x if x.fract() == 0.0 && x.abs() <= MAX_SAFE_INTEGER as f64 => Value::from(x as i64),
        _ => Value::from(x),
    }
}

pub(crate) fn needs_string(n: &Number) -> bool {
    let token = n.as_str();
    if !token.contains(['.', 'e', 'E']) {
        return n
            .as_i64()
            .is_none_or(|i| i.unsigned_abs() > MAX_SAFE_INTEGER);
    }
    let mantissa = token.split(['e', 'E']).next().unwrap();
    let digits = significant_digits(mantissa);
    // The float only tests range. Never use its rounded value for output.
    digits > MAX_NUMBER_DIGITS
        || n.as_f64().is_none_or(|x| {
            x.abs() > MAX_SAFE_INTEGER as f64 || (digits != 0 && x.abs() < f64::MIN_POSITIVE)
        })
}

/// Preserve exact numbers for consumers that read JSON numbers as doubles.
pub fn from_parsed_json(mut value: Value) -> Value {
    fn visit(v: &mut Value) {
        match v {
            Value::Number(n) if needs_string(n) => *v = Value::String(n.to_string()),
            Value::Array(items) => items.iter_mut().for_each(visit),
            Value::Object(map) => map.values_mut().for_each(visit),
            _ => {}
        }
    }
    visit(&mut value);
    value
}

pub fn stringify_pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).expect("a JSON value always serialises")
}

/// Count the bytes serde actually emits, including escaping, with no second
/// copy of the result. A cell preview can optionally keep the first bytes.
#[derive(Default)]
pub(crate) struct JsonBytes {
    pub len: usize,
    pub prefix: Vec<u8>,
    pub limit: usize,
}

impl Write for JsonBytes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let take = buf.len().min(self.limit.saturating_sub(self.len));
        self.prefix.extend_from_slice(&buf[..take]);
        self.len = self.len.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn encoded_len(value: &impl serde::Serialize) -> usize {
    let mut bytes = JsonBytes::default();
    serde_json::to_writer(&mut bytes, value).expect("a JSON value always serialises");
    bytes.len
}

/// Walk only the result envelope. A JSON cell can itself have keys like
/// `rows` and `columns` and must never be interpreted as a result set.
fn results(value: &mut Value) -> Vec<&mut Value> {
    if value["rows"].is_array() {
        vec![value]
    } else if let Some(sections) = value.as_object_mut() {
        sections
            .values_mut()
            .filter(|v| v["rows"].is_array())
            .collect()
    } else {
        Vec::new()
    }
}

fn positional(result: &mut Value) {
    let Some(columns) = result["columns"].as_array() else {
        return;
    };
    let mut names: Vec<_> = columns
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    // Some drivers combine result sets with differing column names. Include
    // every key so positional conversion never silently drops an earlier set.
    let mut known: HashSet<_> = names.iter().cloned().collect();
    let rows = result["rows"].as_array_mut().unwrap();
    for row in rows.iter().filter_map(Value::as_object) {
        for name in row.keys() {
            if !known.contains(name) {
                known.insert(name.clone());
                names.push(name.clone());
            }
        }
    }
    for row in rows {
        if row.is_object() {
            *row = Value::Array(names.iter().map(|name| row[name].clone()).collect());
        }
    }
    result["columns"] = Value::from(names);
}

fn mark_truncated(result: &mut Value) {
    result["row_count"] = Value::from(0);
    result["truncated"] = Value::Bool(true);
    result["truncated_reason"] = Value::from("byte limit");
}

/// Reserve the complete envelope, including truncation flags, before adding
/// back the longest row prefix that fits. The empty array and the first
/// digit of row_count are already included in `size`.
fn fit_rows(result: &mut Value, size: usize, budget: usize) -> usize {
    let rest = size - encoded_len(result);
    let mut rows = std::mem::take(result["rows"].as_array_mut().unwrap());
    mark_truncated(result);
    let mut size = rest + encoded_len(result);
    let mut keep = 0;
    for (i, row) in rows.iter().enumerate() {
        let comma = usize::from(i != 0);
        let digit = usize::from(i != 0 && i.ilog10() != (i + 1).ilog10());
        let next = size + encoded_len(row) + comma + digit;
        if next > budget {
            break;
        }
        size = next;
        keep += 1;
    }
    rows.truncate(keep);
    result["rows"] = Value::Array(rows);
    result["row_count"] = Value::from(keep);
    size
}

/// Return structured JSON whose minified UTF-8 representation fits the
/// budget, including section names, metadata and markers. Zero disables it.
pub fn bounded_result(mut value: Value, compact: bool, max_bytes: usize) -> Result<Value> {
    if compact {
        for result in results(&mut value) {
            positional(result);
        }
    }
    if max_bytes == 0 {
        return Ok(value);
    }
    let mut size = encoded_len(&value);
    if size > max_bytes {
        // Trim the largest sets first to preserve smaller sections. Sorting
        // these references never reorders the returned sections.
        let mut sets = results(&mut value);
        sets.sort_by_cached_key(|r| std::cmp::Reverse(encoded_len(&r["rows"])));
        for result in &mut sets {
            if size <= max_bytes {
                break;
            }
            if result["rows"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
            {
                size = fit_rows(result, size, max_bytes);
            }
        }
        // Even names alone may exceed the budget. At this point no rows
        // remain, so column lists can be omitted without ambiguous positions.
        if size > max_bytes {
            sets.sort_by_cached_key(|r| std::cmp::Reverse(encoded_len(&r["columns"])));
            for result in sets {
                if size <= max_bytes {
                    break;
                }
                if result["columns"].is_array() {
                    size -= encoded_len(result);
                    result.as_object_mut().unwrap().shift_remove("columns");
                    mark_truncated(result);
                    size += encoded_len(result);
                }
            }
        }
    }
    if size <= max_bytes {
        return Ok(value);
    }

    summary(&value, max_bytes)
}

/// Fallback for excessive metadata, including very long section names.
/// Successful writes must remain distinguishable from failed statements.
fn summary(value: &Value, max_bytes: usize) -> Result<Value> {
    let mut summary = json!({"truncated": true, "truncated_reason": "byte limit"});
    if let Some(committed) = value.get("committed") {
        summary["committed"] = committed.clone();
    }
    if let Some(count) = value.get("rows_affected") {
        summary["rows_affected"] = count.clone();
    } else if let Some(sections) = value.as_object() {
        for (name, section) in sections {
            if let Some(count) = section.get("rows_affected") {
                summary[name] = json!({"rows_affected": count});
            }
        }
    }
    if encoded_len(&summary) > max_bytes {
        summary
            .as_object_mut()
            .unwrap()
            .shift_remove("truncated_reason");
    }
    if encoded_len(&summary) > max_bytes {
        bail!("statement completed; result byte limit too small for the truncation summary");
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounded(value: Value, compact: bool, limit: usize) -> Value {
        let result = bounded_result(value, compact, limit).unwrap();
        let size = result.to_string().len();
        assert!(limit == 0 || size <= limit, "{size} > {limit}");
        result
    }

    #[test]
    fn preserves_insertion_order_and_exact_tokens_at_any_depth() {
        let text = r#"{"z":1.2500,"2":[9007199254740991,[-9007199254740992,{"id":9007199254740993,"n":123456789012345678901234567890}]],"1":[0.123456789012345,0.12345678901234567,-1.0000000000000001e-7]}"#;
        let value = from_parsed_json(serde_json::from_str(text).unwrap());
        assert_eq!(
            value.to_string(),
            r#"{"z":1.2500,"2":[9007199254740991,["-9007199254740992",{"id":"9007199254740993","n":"123456789012345678901234567890"}]],"1":[0.123456789012345,"0.12345678901234567","-1.0000000000000001e-7"]}"#
        );
        assert_eq!(stringify_pretty(&json!(u64::MAX)), u64::MAX.to_string());
    }

    #[test]
    fn checks_integer_range_even_for_few_significant_digits_and_exponents() {
        for token in [
            "9007199254740992",
            "-10000000000000000",
            "1e+20",
            "-1e+999",
            "1e-999",
            "1e-320",
        ] {
            assert_eq!(
                from_parsed_json(serde_json::from_str(token).unwrap()),
                token
            );
        }
        for token in [
            "-9007199254740991",
            "1.50000000000000000",
            "1.23e-12",
            "0.0e-400",
        ] {
            assert_eq!(
                from_parsed_json(serde_json::from_str(token).unwrap()).to_string(),
                token
            );
        }
    }

    #[test]
    fn non_finite_floats_are_distinct_from_sql_null() {
        assert_eq!(float_value(f64::NAN), "NaN");
        assert_eq!(float_value(f64::INFINITY), "Infinity");
        assert_eq!(float_value(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(float_value(-0.0).to_string(), "-0.0");
    }

    #[test]
    fn only_compacts_result_rows() {
        let table = json!({"columns":["b","1","missing"],"rows":[{"1":3,"b":{"columns":["x"],"rows":[{"x":5}]}}],"row_count":1});
        assert_eq!(bounded(table.clone(), false, 0), table);
        assert_eq!(
            bounded(table, true, 0).to_string(),
            r#"{"columns":["b","1","missing"],"rows":[[{"columns":["x"],"rows":[{"x":5}]},3,null]],"row_count":1}"#
        );
        let mixed = json!({"columns":["new"],"rows":[{"old":1},{"new":2}],"row_count":2});
        assert_eq!(
            bounded(mixed, true, 0),
            json!({"columns":["new","old"],"rows":[[null,1],[2,null]],"row_count":2})
        );
    }

    #[test]
    fn exact_envelope_boundary_includes_commas_count_digits_and_flags() {
        let row = json!({"🙂": "é\"\n".repeat(20)});
        let all = json!({"columns":["🙂"],"rows":vec![&row; 12],"row_count":12,"truncated":true,"truncated_reason":"row limit"});
        for compact in [false, true] {
            let full = bounded(all.clone(), compact, 0);
            assert_eq!(bounded(all.clone(), compact, full.to_string().len()), full);
            let mut expected = full;
            expected["rows"].as_array_mut().unwrap().truncate(10);
            expected["row_count"] = json!(10);
            expected["truncated_reason"] = json!("byte limit");
            let size = expected.to_string().len();
            assert_eq!(bounded(all.clone(), compact, size), expected);
            let smaller = bounded(all.clone(), compact, size - 1);
            assert_eq!(smaller["row_count"], 9);
            assert_eq!(smaller["rows"].as_array().unwrap().len(), 9);
        }
    }

    #[test]
    fn sections_share_one_budget_and_keep_order_and_mutation_counts() {
        let value = json!({
            "tables":{"columns":["id"],"rows":[{"id":1}],"row_count":1},
            "columns":{"columns":["name"],"rows":vec![json!({"name":"a".repeat(300)}); 3],"row_count":3},
            "other":{"rows":[],"row_count":0,"rows_affected":u64::MAX}
        });
        let got = bounded(value, true, 1024);
        assert_eq!(got["tables"]["rows"], json!([[1]]));
        assert_eq!(got["columns"]["row_count"], 2);
        assert_eq!(got["columns"]["truncated"], true);
        assert_eq!(got["columns"]["truncated_reason"], "byte limit");
        assert_eq!(got["other"]["rows_affected"], u64::MAX);
        assert_eq!(
            got.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["tables", "columns", "other"]
        );
    }

    #[test]
    fn metadata_overflow_reports_truncation_without_suggesting_a_write_failed() {
        let wide = json!({"columns":["é".repeat(600)],"rows":[{}],"row_count":1,"rows_affected":42,"committed":true});
        let got = bounded(wide, false, 1024);
        assert_eq!(
            got,
            json!({"rows":[],"row_count":0,"rows_affected":42,"committed":true,"truncated":true,"truncated_reason":"byte limit"})
        );
        let write = json!({"rows":[],"row_count":0,"rows_affected":3,"committed":true,"extra":"x".repeat(1024)});
        assert_eq!(
            bounded(write, false, 1024),
            json!({"truncated":true,"truncated_reason":"byte limit","rows_affected":3,"committed":true})
        );
        let sections = json!({("s".repeat(1100)):{"rows":[],"row_count":0},"write":{"rows":[],"row_count":0,"rows_affected":0}});
        let got = bounded(sections, true, 1024);
        assert_eq!(
            got,
            json!({"truncated":true,"truncated_reason":"byte limit","write":{"rows_affected":0}})
        );
    }

    #[test]
    fn never_keeps_a_first_row_that_cannot_fit_with_metadata() {
        let value = json!({"columns":["x"],"rows":[{"x":"x".repeat(979)}],"row_count":1});
        assert_eq!(
            bounded(value.clone(), false, 1024),
            json!({"columns":["x"],"rows":[],"row_count":0,"truncated":true,"truncated_reason":"byte limit"})
        );
        assert_eq!(bounded(value, true, 1024)["row_count"], 1);
    }
}
