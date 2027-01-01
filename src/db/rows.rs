//! Shared row limits, cell normalization and byte accounting for the drivers.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::config::ResolvedConfig;
use crate::db::normalize::{Cell, normalize_with_status};
use crate::db::{ExecutionOptions, QueryResult};
use crate::json::encoded_len;

/// Preserve projection order and reserve every original name before assigning
/// suffixes. Each base advances its own counter, so repeated names never
/// rescan earlier suffixes. A generated suffix belongs to exactly one base.
pub fn unique_column_names(names: &[String]) -> Vec<String> {
    let reserved: HashSet<&str> = names.iter().map(String::as_str).collect();
    let mut suffixes = HashMap::<&str, usize>::with_capacity(reserved.len());
    names
        .iter()
        .map(|name| {
            let next = suffixes.entry(name).or_default();
            if *next == 0 {
                *next = 1;
                return name.clone();
            }
            loop {
                let candidate = format!("{name}_{next}");
                *next += 1;
                if !reserved.contains(candidate.as_str()) {
                    return candidate;
                }
            }
        })
        .collect()
}

/// Drivers assign unique names once per projection. The collector uses its
/// column list for ordering and looks up each cell once, even for wide rows.
pub type RawRow = HashMap<String, Cell>;

/// Normalises and keeps rows until the row cap or the byte cap is reached,
/// telling the adapter when to stop pulling.
#[derive(Debug)]
pub struct RowCollector {
    max_rows: usize,
    max_cell_bytes: usize,
    /// 0 disables the byte cap.
    max_result_bytes: usize,
    compact: bool,
    /// Serialized length of the rows array. The final renderer separately
    /// accounts for the envelope, including other result sets.
    size: usize,
    rows: Vec<Value>,
    columns: Vec<String>,
    stop_reason: Option<&'static str>,
    cell_truncated: bool,
}

impl RowCollector {
    /// The connection's caps.
    pub fn new(cfg: &ResolvedConfig) -> Self {
        Self::for_limit(cfg, cfg.max_rows)
    }

    /// Apply the query's requested format to byte accounting from the first row.
    pub fn for_query(cfg: &ResolvedConfig, options: &ExecutionOptions) -> Self {
        Self {
            compact: options.compact,
            ..Self::for_limit(cfg, options.max_rows)
        }
    }

    /// A per-call row limit with the connection's byte caps.
    pub fn for_limit(cfg: &ResolvedConfig, max_rows: usize) -> Self {
        Self {
            compact: cfg.compact,
            ..Self::with_caps(
                max_rows.min(cfg.max_rows),
                cfg.max_cell_bytes,
                cfg.max_result_bytes,
            )
        }
    }

    pub fn with_caps(max_rows: usize, max_cell_bytes: usize, max_result_bytes: usize) -> Self {
        RowCollector {
            max_rows,
            max_cell_bytes,
            max_result_bytes,
            compact: false,
            size: 2, // []
            rows: Vec::new(),
            columns: Vec::new(),
            stop_reason: None,
            cell_truncated: false,
        }
    }

    /// The result's columns, in order: the keys each row is read by.
    pub fn set_columns(&mut self, columns: Vec<String>) {
        self.columns = columns;
    }

    /// The number of rows to request so that hitting the cap is detectable.
    pub fn read_size(&self) -> usize {
        self.max_rows.saturating_add(1)
    }

    /// Only a row or byte limit stops the stream.
    pub fn done(&self) -> bool {
        self.stop_reason.is_some()
    }

    /// Only an extra row proves truncation. Never keep the overflow row,
    /// even if a driver continues draining its stream after hitting a cap.
    pub fn add(&mut self, raw: &RawRow) -> bool {
        if self.done() {
            return false;
        }
        if self.rows.len() >= self.max_rows {
            return self.truncate("row limit");
        }

        let mut row = Map::new();
        let mut shortened = false;
        for c in &self.columns {
            if let Some(cell) = raw.get(c) {
                let (value, truncated) = normalize_with_status(cell, self.max_cell_bytes);
                shortened |= truncated;
                row.insert(c.clone(), value);
            }
        }
        let row = Value::Object(row);
        if self.max_result_bytes > 0 {
            // Keep objects for internal consumers, but account for the
            // configured wire format. Missing positions serialize as null.
            let bytes = if self.compact && !self.columns.is_empty() {
                let cells: Vec<_> = self.columns.iter().map(|name| &row[name]).collect();
                encoded_len(&cells)
            } else {
                encoded_len(&row)
            };
            let next = self
                .size
                .saturating_add(usize::from(!self.rows.is_empty()))
                .saturating_add(bytes);
            if next > self.max_result_bytes {
                return self.truncate("byte limit");
            }
            self.size = next;
        }
        self.cell_truncated |= shortened;
        self.rows.push(row);
        true
    }

    fn truncate(&mut self, reason: &'static str) -> bool {
        self.stop_reason = Some(reason);
        false
    }

    pub fn finish(self) -> QueryResult {
        let reason = self
            .stop_reason
            .or(self.cell_truncated.then_some("cell limit"));
        QueryResult {
            columns: (!self.columns.is_empty()).then_some(self.columns),
            row_count: self.rows.len(),
            rows: self.rows,
            truncated: reason.map(|_| true),
            truncated_reason: reason.map(str::to_owned),
            rows_affected: None,
        }
    }
}

/// The result for a statement that reports rows affected instead of rows.
pub fn affected_result(rows_affected: Option<u64>) -> QueryResult {
    QueryResult {
        columns: None,
        rows: Vec::new(),
        row_count: 0,
        truncated: None,
        truncated_reason: None,
        rows_affected,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::load_config;
    use crate::json::stringify_pretty;

    fn text(s: &str) -> Cell {
        Cell::Text(s.to_owned())
    }

    fn row(cells: Vec<(&str, Cell)>) -> RawRow {
        cells
            .into_iter()
            .map(|(name, cell)| (name.to_owned(), cell))
            .collect()
    }

    fn collector(
        max_rows: usize,
        max_cell_bytes: usize,
        max_result_bytes: usize,
        columns: &[&str],
    ) -> RowCollector {
        let mut c = RowCollector::with_caps(max_rows, max_cell_bytes, max_result_bytes);
        c.set_columns(columns.iter().map(|c| c.to_string()).collect());
        c
    }

    fn pretty(result: &QueryResult) -> String {
        stringify_pretty(&serde_json::to_value(result).unwrap())
    }

    fn id(n: f64) -> RawRow {
        row(vec![("id", Cell::Number(n))])
    }

    #[test]
    fn suffixes_respect_later_aliases_and_nested_collisions() {
        let names = ["A", "A", "A_1", "A_1", "A", "A_1_1", "", "", "a"].map(String::from);
        assert_eq!(
            unique_column_names(&names),
            ["A", "A_2", "A_1", "A_1_2", "A_3", "A_1_1", "", "_1", "a"]
        );
        assert!(unique_column_names(&[]).is_empty());
    }

    #[test]
    fn many_repeats_skip_reserved_suffixes_once() {
        let mut names = vec!["x".to_owned(); 4096];
        names.extend((1..=4096).map(|i| format!("x_{i}")));
        let result = unique_column_names(&names);
        assert_eq!(result[1], "x_4097");
        assert_eq!(result[4095], "x_8191");
        assert_eq!(result[4096..], names[4096..]);
    }

    #[test]
    fn the_row_cap_is_checked_before_appending() {
        let mut c = collector(2, 0, 0, &["id"]);
        assert!(c.add(&id(1.0)));
        assert!(c.add(&id(2.0)));
        assert!(!c.done());
        assert!(!c.add(&id(3.0)), "the extra row proves truncation");
        assert!(c.done());
        let result = c.finish();
        assert_eq!(result.rows, [json!({"id": 1}), json!({"id": 2})]);
        assert_eq!(result.row_count, 2);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("row limit"));
    }

    #[test]
    fn read_size_is_one_past_the_row_cap() {
        assert_eq!(RowCollector::with_caps(500, 0, 0).read_size(), 501);
        assert_eq!(
            RowCollector::with_caps(usize::MAX, 0, 0).read_size(),
            usize::MAX
        );
    }

    #[test]
    fn new_takes_its_caps_from_the_config() {
        let env = [
            ("DB_DRIVER", "postgres"),
            ("DB_DSN", "postgres://h/db"),
            ("DB_MAX_ROWS", "3"),
        ];
        let cfg = load_config(|k| {
            env.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap();
        let mut c = RowCollector::new(&cfg);
        c.set_columns(vec!["v".to_owned()]);
        assert_eq!(c.read_size(), 4);
        assert_eq!(RowCollector::for_limit(&cfg, 1).read_size(), 2);
        assert_eq!(RowCollector::for_limit(&cfg, 100).read_size(), 4);
        // max_cell_bytes is 8192.
        assert!(c.add(&row(vec![("v", text(&"x".repeat(8193)))])));
        let result = c.finish();
        let v = result.rows[0]["v"].as_str().unwrap();
        assert!(v.ends_with("... [truncated, 8193 bytes total]"), "{v}");
    }

    #[test]
    fn without_columns_the_columns_field_is_omitted() {
        let result = RowCollector::with_caps(5, 0, 0).finish();
        assert_eq!(result.columns, None);
        assert_eq!(pretty(&result), "{\n  \"rows\": [],\n  \"row_count\": 0\n}");
    }

    #[test]
    fn byte_limit_counts_serialized_utf8_escaping_and_array_delimiters() {
        let item = json!({"🙂": "🙂\"\n", "n": [1, {"é": "\\"}]});
        let one = json!([item]).to_string().len();
        let two = json!([item, item]).to_string().len();
        let two_rows = |max_result_bytes| {
            let mut c = collector(10, 0, max_result_bytes, &["🙂", "n"]);
            let raw = row(vec![
                ("🙂", text("🙂\"\n")),
                ("n", Cell::Json(item["n"].clone())),
            ]);
            let added = [c.add(&raw), c.add(&raw)];
            (added, c.finish())
        };
        let (added, result) = two_rows(one);
        assert_eq!(added, [true, false]);
        assert_eq!(result.row_count, 1);
        assert_eq!(result.truncated_reason.as_deref(), Some("byte limit"));
        let (added, result) = two_rows(one - 1);
        assert_eq!(added, [false, false]);
        assert_eq!(result.row_count, 0);
        assert!(result.rows.is_empty());
        assert_eq!(result.truncated, Some(true));
        assert_eq!(two_rows(two - 1).0, [true, false]);
        let (added, result) = two_rows(two);
        assert_eq!(added, [true, true]);
        assert_eq!(result.truncated, None);
        assert_eq!(result.truncated_reason, None);
    }

    #[test]
    fn missing_columns_cost_nothing_in_the_row() {
        let one_row = |max_result_bytes| {
            let mut c = collector(10, 0, max_result_bytes, &["a", "missing"]);
            let added = c.add(&row(vec![("a", text("xxxxxxx"))]));
            (added, c.finish())
        };
        let limit = r#"[{"a":"xxxxxxx"}]"#.len();
        let (added, result) = one_row(limit);
        assert!(added);
        assert_eq!(result.rows, [json!({"a": "xxxxxxx"})]);
        assert_eq!(
            result.columns,
            Some(vec!["a".to_owned(), "missing".to_owned()])
        );
        assert!(!one_row(limit - 1).0);
    }

    #[test]
    fn compact_accounting_uses_positional_values_including_missing_nulls() {
        let mut cfg = load_config(|key| match key {
            "DB_DRIVER" => Some("postgres".into()),
            "DB_DSN" => Some("postgres://h/db".into()),
            "DB_RESULT_FORMAT" => Some("compact".into()),
            _ => None,
        })
        .unwrap();
        cfg.max_result_bytes = "[[1,null],[1,null]]".len();
        let mut c = RowCollector::for_limit(&cfg, 3);
        c.set_columns(vec!["id".into(), "other".into()]);
        assert!(c.add(&id(1.0)));
        assert!(c.add(&id(1.0)));
        assert!(!c.add(&id(1.0)));
        let result = c.finish();
        assert_eq!(result.rows, [json!({"id":1}), json!({"id":1})]);
        assert_eq!(result.truncated_reason.as_deref(), Some("byte limit"));
    }

    #[test]
    fn per_call_format_overrides_both_connection_defaults() {
        let mut cfg = load_config(|key| match key {
            "DB_DRIVER" => Some("postgres".into()),
            "DB_DSN" => Some("postgres://h/db".into()),
            _ => None,
        })
        .unwrap();
        cfg.max_result_bytes = "[[1]]".len();
        for compact in [true, false] {
            cfg.compact = !compact;
            let options = ExecutionOptions {
                max_rows: 1,
                compact,
                expected_rows_affected: None,
                max_rows_affected: None,
                cancel: tokio_util::sync::CancellationToken::new(),
            };
            let mut c = RowCollector::for_query(&cfg, &options);
            assert_eq!(c.read_size(), 2);
            c.set_columns(vec!["id".into()]);
            assert_eq!(c.add(&id(1.0)), compact);
            assert!(!c.add(&id(2.0)));
            let reason = if compact { "row limit" } else { "byte limit" };
            assert_eq!(c.finish().truncated_reason.as_deref(), Some(reason));
        }
    }

    #[test]
    fn cells_are_normalised_in_column_order() {
        let mut c = collector(5, 4, 0, &["b", "1"]);
        assert!(c.add(&row(vec![
            ("b", text("xxxxx")),
            ("1", Cell::Null),
            ("extra", Cell::Bool(true))
        ])));
        let result = c.finish();
        assert_eq!(
            result.rows[0].to_string(),
            r#"{"b":"xxxx... [truncated, 5 bytes total]","1":null}"#
        );
    }

    #[test]
    fn shortened_cells_report_truncation_without_stopping_the_stream() {
        for cell in [
            text("abcde"),
            Cell::Bytes(vec![0, 1]),
            Cell::Json(json!({"x": 1})),
            Cell::List(vec![Cell::Null]),
        ] {
            let mut c = collector(2, 4, 0, &["id"]);
            assert!(c.add(&row(vec![("id", cell)])));
            assert!(!c.done());
            assert!(c.add(&id(2.0)));
            let result = c.finish();
            assert_eq!(result.row_count, 2);
            assert_eq!(result.truncated, Some(true));
            assert_eq!(result.truncated_reason.as_deref(), Some("cell limit"));
        }

        let literal = "abc... [truncated, 9 bytes total]";
        let mut c = collector(1, literal.len(), 0, &["id"]);
        assert!(c.add(&row(vec![("id", text(literal))])));
        let result = c.finish();
        assert_eq!(result.truncated, None);
        assert_eq!(result.truncated_reason, None);
    }

    #[test]
    fn row_and_byte_limits_take_precedence_over_cell_previews() {
        let raw = row(vec![("id", text("long"))]);
        for (row_cap, byte_cap, reason) in [(1, 0, "row limit"), (2, 64, "byte limit")] {
            let mut c = collector(row_cap, 3, byte_cap, &["id"]);
            assert!(c.add(&raw));
            assert!(!c.add(&raw));
            assert!(c.done());
            let result = c.finish();
            assert_eq!(result.row_count, 1);
            assert_eq!(result.truncated_reason.as_deref(), Some(reason));
        }
    }

    #[test]
    fn repeated_names_keep_nulls_and_projection_order() {
        let names = unique_column_names(&["id".into(), "x".into(), "id".into()]);
        let mut c = RowCollector::with_caps(5, 100, 0);
        c.set_columns(names);
        c.add(&row(vec![
            ("id_1", Cell::Number(2.0)),
            ("id", Cell::Null),
            ("x", text("a")),
        ]));
        assert_eq!(
            c.finish().rows[0].to_string(),
            r#"{"id":null,"x":"a","id_1":2}"#
        );
    }

    #[test]
    fn affected_result_serialises_with_only_rows_affected() {
        assert_eq!(
            pretty(&affected_result(Some(3))),
            "{\n  \"rows\": [],\n  \"row_count\": 0,\n  \"rows_affected\": 3\n}"
        );
        assert_eq!(
            pretty(&affected_result(None)),
            "{\n  \"rows\": [],\n  \"row_count\": 0\n}"
        );
    }

    #[test]
    fn a_truncated_result_serialises_its_fields_in_order() {
        let mut c = collector(1, 0, 0, &["id", "name"]);
        c.add(&row(vec![("id", Cell::Number(1.0)), ("name", text("one"))]));
        c.add(&row(vec![("id", Cell::Number(2.0)), ("name", text("two"))]));
        assert_eq!(
            pretty(&c.finish()),
            "{\n  \"columns\": [\n    \"id\",\n    \"name\"\n  ],\n  \"rows\": [\n    {\n      \"id\": 1,\n      \"name\": \"one\"\n    }\n  ],\n  \"row_count\": 1,\n  \"truncated\": true,\n  \"truncated_reason\": \"row limit\"\n}"
        );
    }
}
