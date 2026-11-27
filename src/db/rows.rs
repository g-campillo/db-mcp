//! Accumulates rows under the connection's caps, the port of the TypeScript
//! build's src/db/rows.ts. Adapters differ in how they stop pulling rows, but
//! all share this accounting, so the row limit, the byte limit and the
//! truncation markers behave identically across the three drivers.

use serde_json::Value;

use crate::config::ResolvedConfig;
use crate::db::QueryResult;
use crate::db::normalize::{Cell, normalize};
use crate::js::utf16_len;
use crate::json::JsObject;

/// A driver's row object, with JavaScript object semantics: each name once,
/// in the position it first appeared.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawRow {
    entries: Vec<(String, Cell)>,
}

impl RawRow {
    /// pg: a repeated name keeps its first position and takes the last value.
    pub fn last_wins(pairs: impl IntoIterator<Item = (String, Cell)>) -> Self {
        let mut row = RawRow::default();
        for (name, cell) in pairs {
            match row.get_mut(&name) {
                Some(existing) => *existing = cell,
                None => row.entries.push((name, cell)),
            }
        }
        row
    }

    /// mssql: a repeated name becomes List([first, second, ...]), keeping its
    /// first position.
    pub fn merge_duplicates(pairs: impl IntoIterator<Item = (String, Cell)>) -> Self {
        let mut row = RawRow::default();
        for (name, cell) in pairs {
            match row.get_mut(&name) {
                Some(Cell::List(values)) => values.push(cell),
                Some(existing) => {
                    let first = std::mem::replace(existing, Cell::Null);
                    *existing = Cell::List(vec![first, cell]);
                }
                None => row.entries.push((name, cell)),
            }
        }
        row
    }

    pub fn get(&self, name: &str) -> Option<&Cell> {
        self.entries
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, cell)| cell)
    }

    fn get_mut(&mut self, name: &str) -> Option<&mut Cell> {
        self.entries
            .iter_mut()
            .find(|(n, _)| n == name)
            .map(|(_, cell)| cell)
    }
}

/// Normalises and keeps rows until the row cap or the byte cap is reached,
/// telling the adapter when to stop pulling.
#[derive(Debug)]
pub struct RowCollector {
    max_rows: usize,
    max_cell_bytes: usize,
    /// 0 disables the byte cap.
    max_result_bytes: usize,
    size: usize,
    rows: Vec<Value>,
    columns: Vec<String>,
    truncated: bool,
    reason: &'static str,
}

impl RowCollector {
    /// The connection's caps.
    pub fn new(cfg: &ResolvedConfig) -> Self {
        Self::with_caps(cfg.max_rows, cfg.max_cell_bytes, cfg.max_result_bytes)
    }

    pub fn with_caps(max_rows: usize, max_cell_bytes: usize, max_result_bytes: usize) -> Self {
        RowCollector {
            max_rows,
            max_cell_bytes,
            max_result_bytes,
            size: 0,
            rows: Vec::new(),
            columns: Vec::new(),
            truncated: false,
            reason: "",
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

    /// True once a cap has been hit, so adapters can stop early.
    pub fn done(&self) -> bool {
        self.truncated
    }

    /// Normalises and stores one row. Returns false once the caps are reached
    /// and the caller should stop consuming. The row cap is checked before
    /// appending, so an extra row seen is what proves truncation; the row
    /// that crosses the byte cap is kept.
    pub fn add(&mut self, raw: &RawRow) -> bool {
        if self.rows.len() >= self.max_rows {
            return self.truncate("row limit");
        }

        let mut row = JsObject::default();
        for c in &self.columns {
            if let Some(cell) = raw.get(c) {
                row.set(c, normalize(cell, self.max_cell_bytes));
            }
        }
        if self.max_result_bytes > 0 {
            // Approximate accounting, in UTF-16 units as JavaScript's .length:
            // column names and string values, plus a flat 16 for every other
            // value, a missing one included.
            for c in &self.columns {
                self.size += utf16_len(c);
                self.size += match row.get(c) {
                    Some(Value::String(s)) => utf16_len(s),
                    _ => 16,
                };
            }
        }
        self.rows.push(row.into_value());

        if self.max_result_bytes > 0 && self.size > self.max_result_bytes {
            return self.truncate("byte limit");
        }
        true
    }

    fn truncate(&mut self, reason: &'static str) -> bool {
        self.truncated = true;
        self.reason = reason;
        false
    }

    pub fn finish(self) -> QueryResult {
        QueryResult {
            columns: (!self.columns.is_empty()).then_some(self.columns),
            row_count: self.rows.len(),
            rows: self.rows,
            truncated: self.truncated.then_some(true),
            truncated_reason: self.truncated.then(|| self.reason.to_owned()),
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

    fn pairs(cells: Vec<(&str, Cell)>) -> Vec<(String, Cell)> {
        cells
            .into_iter()
            .map(|(name, cell)| (name.to_owned(), cell))
            .collect()
    }

    fn row(cells: Vec<(&str, Cell)>) -> RawRow {
        RawRow::last_wins(pairs(cells))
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
    fn the_byte_limit_counts_utf16_units_and_16_for_other_values() {
        // "🙂" (2 units) + "🙂🙂" (4) + "n" (1) + a number (16): 23 a row.
        let two_rows = |max_result_bytes| {
            let mut c = collector(10, 0, max_result_bytes, &["🙂", "n"]);
            let raw = row(vec![("🙂", text("🙂🙂")), ("n", Cell::Number(1.0))]);
            let added = [c.add(&raw), c.add(&raw)];
            (added, c.finish())
        };
        let (added, result) = two_rows(23);
        assert_eq!(added, [true, false]);
        assert_eq!(
            result.row_count, 2,
            "the row that crossed the limit is kept"
        );
        assert_eq!(result.truncated_reason.as_deref(), Some("byte limit"));
        let (added, result) = two_rows(22);
        assert_eq!(added, [false, false]);
        assert_eq!(result.row_count, 2);
        assert_eq!(result.truncated, Some(true));
        let (added, result) = two_rows(46);
        assert_eq!(added, [true, true]);
        assert_eq!(result.truncated, None);
        assert_eq!(result.truncated_reason, None);
    }

    #[test]
    fn a_missing_column_is_left_out_but_counted_16() {
        // "a" (1) + "xxxxxxx" (7) + "missing" (7) + nothing (16): 31.
        let one_row = |max_result_bytes| {
            let mut c = collector(10, 0, max_result_bytes, &["a", "missing"]);
            let added = c.add(&row(vec![("a", text("xxxxxxx"))]));
            (added, c.finish())
        };
        let (added, result) = one_row(31);
        assert!(added);
        assert_eq!(result.rows, [json!({"a": "xxxxxxx"})]);
        assert_eq!(
            result.columns,
            Some(vec!["a".to_owned(), "missing".to_owned()])
        );
        assert!(!one_row(30).0);
    }

    #[test]
    fn cells_are_normalised_and_keyed_in_javascript_order() {
        let mut c = collector(5, 4, 0, &["b", "1"]);
        assert!(c.add(&row(vec![
            ("b", text("xxxxx")),
            ("1", Cell::Null),
            ("extra", Cell::Bool(true))
        ])));
        // The TypeScript's RowCollector given the same row, through JSON.stringify(_, null, 2).
        assert_eq!(
            pretty(&c.finish()),
            "{\n  \"columns\": [\n    \"b\",\n    \"1\"\n  ],\n  \"rows\": [\n    {\n      \"1\": null,\n      \"b\": \"xxxx... [truncated, 5 bytes total]\"\n    }\n  ],\n  \"row_count\": 1\n}"
        );
    }

    #[test]
    fn last_wins_keeps_the_first_position_and_the_last_value() {
        let raw = RawRow::last_wins(pairs(vec![
            ("id", Cell::Null),
            ("x", text("a")),
            ("id", Cell::Number(2.0)),
        ]));
        assert_eq!(
            raw.entries,
            pairs(vec![("id", Cell::Number(2.0)), ("x", text("a"))])
        );
        assert_eq!(raw.get("id"), Some(&Cell::Number(2.0)));
        assert_eq!(raw.get("ID"), None);
    }

    #[test]
    fn merge_duplicates_lists_every_value_including_a_first_null() {
        let raw = RawRow::merge_duplicates(pairs(vec![
            ("id", Cell::Null),
            ("x", text("a")),
            ("id", Cell::Number(2.0)),
            ("id", text("three")),
        ]));
        let merged = Cell::List(vec![Cell::Null, Cell::Number(2.0), text("three")]);
        assert_eq!(raw.entries, pairs(vec![("id", merged), ("x", text("a"))]));

        let mut c = collector(5, 1, 0, &["id", "x"]);
        c.add(&raw);
        assert_eq!(
            c.finish().rows,
            [json!({"id": [null, 2, "three"], "x": "a"})]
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
        // The TypeScript's RowCollector given the same rows, through JSON.stringify(_, null, 2).
        assert_eq!(
            pretty(&c.finish()),
            "{\n  \"columns\": [\n    \"id\",\n    \"name\"\n  ],\n  \"rows\": [\n    {\n      \"id\": 1,\n      \"name\": \"one\"\n    }\n  ],\n  \"row_count\": 1,\n  \"truncated\": true,\n  \"truncated_reason\": \"row limit\"\n}"
        );
    }
}
