//! Postgres values in the binary result format, which tokio-postgres
//! receives, decoded to the [`Cell`] that `pg` handed the TypeScript build
//! for the same value. pg reads the text format and converts it with
//! pg-types 2.2, whose parsers are registered by type OID: those types
//! become JavaScript values (numbers, Dates, Buffers, parsed JSON, interval
//! and point objects, arrays) and every other type stays a string, the
//! server's text output. So most rules here rebuild Postgres's text output
//! from the binary form. A type with no rule here becomes the placeholder
//! `<unsupported type NAME>`.
//!
//! The text forms assume the server's default output settings (DateStyle
//! ISO, IntervalStyle postgres, extra_float_digits 1 so floats print
//! shortest) and a `money` with two fraction digits printed as the C and
//! en_US monetary locales print it: `$1,234.56`, `-$1,234.56`.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::ops::Range;

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::types::{Kind, Type};

use crate::db::normalize::{Cell, local_to_utc_in};
use crate::json::{from_parsed_json, js_number};

/// Type OIDs (pg_type.dat): pg-types registers its parsers by OID.
mod oid {
    pub const BOOL: u32 = 16;
    pub const BYTEA: u32 = 17;
    pub const CHAR: u32 = 18;
    pub const NAME: u32 = 19;
    pub const INT8: u32 = 20;
    pub const INT2: u32 = 21;
    pub const INT4: u32 = 23;
    pub const TEXT: u32 = 25;
    pub const OID: u32 = 26;
    pub const JSON: u32 = 114;
    pub const XML: u32 = 142;
    pub const POINT: u32 = 600;
    pub const CIDR: u32 = 650;
    pub const FLOAT4: u32 = 700;
    pub const FLOAT8: u32 = 701;
    pub const UNKNOWN: u32 = 705;
    pub const CIRCLE: u32 = 718;
    pub const MACADDR8: u32 = 774;
    pub const MONEY: u32 = 790;
    pub const MACADDR: u32 = 829;
    pub const INET: u32 = 869;
    pub const BPCHAR: u32 = 1042;
    pub const VARCHAR: u32 = 1043;
    pub const DATE: u32 = 1082;
    pub const TIME: u32 = 1083;
    pub const TIMESTAMP: u32 = 1114;
    pub const TIMESTAMPTZ: u32 = 1184;
    pub const INTERVAL: u32 = 1186;
    pub const TIMETZ: u32 = 1266;
    pub const NUMERIC: u32 = 1700;
    pub const UUID: u32 = 2950;
    pub const JSONB: u32 = 3802;
}

/// The array types pg-types parses into JavaScript arrays, in the order
/// textParsers.js registers them. pg hands any other array over as
/// Postgres's text output (array_out).
const PARSED_ARRAYS: [u32; 28] = [
    651,  // cidr[]
    1000, // bool[]
    1001, // bytea[]
    1005, // int2[]
    1007, // int4[]
    1028, // oid[]
    1016, // int8[]
    1017, // point[]
    1021, // float4[]
    1022, // float8[]
    1231, // numeric[]
    1014, // bpchar[]
    1015, // varchar[]
    1008, // regproc[]
    1009, // text[]
    1040, // macaddr[]
    1041, // inet[]
    1115, // timestamp[]
    1182, // date[]
    1185, // timestamptz[]
    1187, // interval[]
    199,  // json[]
    3807, // jsonb[]
    3907, // numrange[]
    2951, // uuid[]
    791,  // money[]
    1183, // time[]
    1270, // timetz[]
];

/// Converts one value in Postgres's binary result format to the [`Cell`] pg
/// produced for it; `None` is SQL NULL. Dates and timestamps without a time
/// zone are read in the process's local time zone, as pg reads them.
///
/// Fails on a malformed binary value, and with "Invalid time value" (the
/// RangeError normalize's toISOString threw) on a date or timestamp no JS
/// Date holds.
pub fn decode(ty: &Type, raw: Option<&[u8]>) -> Result<Cell> {
    decode_in(&chrono::Local, ty, raw)
}

/// [`decode`] with dates and timestamps without a time zone read in `tz`.
pub(crate) fn decode_in<Tz: TimeZone>(tz: &Tz, ty: &Type, raw: Option<&[u8]>) -> Result<Cell> {
    match raw {
        None => Ok(Cell::Null),
        Some(raw) => value(tz, ty, raw, Place::Column),
    }
}

/// Where a value sits. pg-types' array parsers treat two things differently
/// from its column parsers: numeric[] elements are numbers, and an invalid
/// Date in an array is written as null rather than failing the query. And
/// normalize capped a json or jsonb column that JSON.parse turned into a
/// string, but left arrays, and so the strings in a json[], alone.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Column,
    Element,
}

fn value<Tz: TimeZone>(tz: &Tz, ty: &Type, raw: &[u8], place: Place) -> Result<Cell> {
    match ty.kind() {
        Kind::Domain(base) => return value(tz, base, raw, place),
        Kind::Array(elem) => return array(tz, ty, elem, raw),
        _ => {}
    }
    if let Some(text) = text_output(ty, raw)? {
        if ty.oid() == oid::NUMERIC && place == Place::Element {
            // parseFloatArray. parseFloat reads NaN and ±Infinity too.
            return Ok(Cell::Number(text.parse().unwrap_or(f64::NAN)));
        }
        return Ok(Cell::Text(text));
    }
    let cell = match ty.oid() {
        oid::BOOL => Cell::Bool(be::<1>(raw)?[0] != 0),
        oid::INT2 => Cell::Number(i16::from_be_bytes(be(raw)?).into()),
        oid::INT4 => Cell::Number(i32::from_be_bytes(be(raw)?).into()),
        oid::OID => Cell::Number(u32::from_be_bytes(be(raw)?).into()),
        oid::FLOAT4 => Cell::Number(float4(f32::from_be_bytes(be(raw)?))),
        oid::FLOAT8 => Cell::Number(f64::from_be_bytes(be(raw)?)),
        oid::BYTEA => Cell::Bytes(raw.to_vec()),
        oid::JSON => json_cell(parse_json(raw)?, place),
        oid::JSONB => match raw.split_first() {
            Some((1, text)) => json_cell(parse_json(text)?, place),
            Some((version, _)) => bail!("unsupported jsonb version {version}"),
            None => bail!("an empty binary jsonb value"),
        },
        oid::DATE => date(tz, i32::from_be_bytes(be(raw)?), place)?,
        oid::TIMESTAMP => timestamp(tz, i64::from_be_bytes(be(raw)?), place)?,
        oid::TIMESTAMPTZ => timestamptz(i64::from_be_bytes(be(raw)?), place)?,
        oid::INTERVAL => Cell::Json(interval(raw)?),
        oid::POINT => {
            let [x, y] = floats(raw)?;
            Cell::Json(json!({"x": js_number(x), "y": js_number(y)}))
        }
        oid::CIRCLE => {
            let [x, y, radius] = floats(raw)?;
            Cell::Json(json!({"x": js_number(x), "y": js_number(y), "radius": js_number(radius)}))
        }
        _ => unsupported(ty),
    };
    Ok(cell)
}

fn unsupported(ty: &Type) -> Cell {
    Cell::Text(format!("<unsupported type {}>", ty.name()))
}

/// Postgres's text output of the types pg hands over as strings, for those
/// this module reproduces.
fn text_output(ty: &Type, raw: &[u8]) -> Result<Option<String>> {
    if matches!(ty.kind(), Kind::Enum(_)) || ty.name() == "citext" {
        return Ok(Some(String::from_utf8_lossy(raw).into_owned()));
    }
    let text = match ty.oid() {
        oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::UNKNOWN | oid::XML => {
            String::from_utf8_lossy(raw).into_owned()
        }
        oid::CHAR => char_text(be::<1>(raw)?[0]),
        oid::INT8 => i64::from_be_bytes(be(raw)?).to_string(),
        oid::NUMERIC => numeric_text(raw)?,
        oid::UUID => uuid_text(be(raw)?),
        oid::TIME => time_text(i64::from_be_bytes(be(raw)?))?,
        oid::TIMETZ => timetz_text(raw)?,
        oid::INET => inet_text(raw, false)?,
        oid::CIDR => inet_text(raw, true)?,
        oid::MACADDR => hex_pairs(&be::<6>(raw)?),
        oid::MACADDR8 => hex_pairs(&be::<8>(raw)?),
        oid::MONEY => money_text(i64::from_be_bytes(be(raw)?)),
        _ => return Ok(None),
    };
    Ok(Some(text))
}

/// charout (Postgres 15 and later): NUL prints nothing, a byte with the high
/// bit set prints as a backslash and three octal digits.
fn char_text(byte: u8) -> String {
    match byte {
        0 => String::new(),
        0x80.. => format!("\\{byte:03o}"),
        _ => char::from(byte).to_string(),
    }
}

/// numeric_out from numeric_send's ndigits, weight, sign, dscale and
/// base-10000 digits: the integer part (0 when weight < 0), then, when the
/// display scale is positive, exactly dscale fraction digits.
fn numeric_text(raw: &[u8]) -> Result<String> {
    let mut r = Reader(raw);
    let ndigits = r.u16()?;
    let weight = i32::from(r.i16()?);
    let sign = r.u16()?;
    let dscale = usize::from(r.u16()?);
    let digits = (0..ndigits).map(|_| r.i16()).collect::<Result<Vec<_>>>()?;
    r.finish()?;
    ensure!(
        digits.iter().all(|d| (0..10_000).contains(d)),
        "a binary numeric digit outside 0..10000"
    );
    let negative = match sign {
        0x0000 => false,
        0x4000 => true,
        0xC000 => return Ok("NaN".to_owned()),
        0xD000 => return Ok("Infinity".to_owned()),
        0xF000 => return Ok("-Infinity".to_owned()),
        _ => bail!("a binary numeric with sign {sign:#06x}"),
    };
    // The digit group at position i, weight being the first group's.
    let group = |i: i32| {
        usize::try_from(i)
            .ok()
            .and_then(|i| digits.get(i))
            .copied()
            .unwrap_or(0)
    };
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    if weight < 0 {
        text.push('0');
    } else {
        write!(text, "{}", group(0)).unwrap();
        for i in 1..=weight {
            write!(text, "{:04}", group(i)).unwrap();
        }
    }
    if dscale > 0 {
        let mut fraction = String::new();
        let mut i = weight + 1;
        while fraction.len() < dscale {
            write!(fraction, "{:04}", group(i)).unwrap();
            i += 1;
        }
        fraction.truncate(dscale);
        text.push('.');
        text.push_str(&fraction);
    }
    Ok(text)
}

fn uuid_text(bytes: [u8; 16]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// time_out: HH:MM:SS, then the microseconds without trailing zeros when
/// there are any. 24:00:00 is a valid time.
fn time_text(micros: i64) -> Result<String> {
    ensure!(
        (0..=86_400_000_000).contains(&micros),
        "a binary time of {micros} microseconds"
    );
    let seconds = micros / 1_000_000;
    let fraction = micros % 1_000_000;
    let mut text = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    if fraction != 0 {
        let digits = format!("{fraction:06}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
    Ok(text)
}

/// timetz_out: the time, then EncodeTimezone's zone. The binary zone is in
/// seconds west of UTC, so it prints as + when it is not positive: HH
/// always, :MM when minutes or seconds are non-zero, :SS when seconds are.
fn timetz_text(raw: &[u8]) -> Result<String> {
    let mut r = Reader(raw);
    let micros = r.i64()?;
    let zone = r.i32()?;
    r.finish()?;
    let mut text = time_text(micros)?;
    let west = zone.unsigned_abs();
    let (hours, minutes, seconds) = (west / 3600, west / 60 % 60, west % 60);
    text.push(if zone <= 0 { '+' } else { '-' });
    write!(text, "{hours:02}").unwrap();
    if minutes != 0 || seconds != 0 {
        write!(text, ":{minutes:02}").unwrap();
    }
    if seconds != 0 {
        write!(text, ":{seconds:02}").unwrap();
    }
    Ok(text)
}

/// inet_out/cidr_out from inet_send's family (2 IPv4, 3 IPv6), bits,
/// is_cidr, length and address: an inet prints /bits only when the mask is
/// not the full width, a cidr always does.
fn inet_text(raw: &[u8], cidr: bool) -> Result<String> {
    let mut r = Reader(raw);
    let [family, bits, _is_cidr, len] = r.take_array()?;
    let addr = r.take(usize::from(len))?;
    r.finish()?;
    let (mut text, width) = match (family, addr) {
        (2, &[a, b, c, d]) => (Ipv4Addr::new(a, b, c, d).to_string(), 32),
        (3, addr) if addr.len() == 16 => (ipv6_text(addr.try_into().expect("16 bytes")), 128),
        _ => bail!("a binary inet of family {family} with {len} address bytes"),
    };
    ensure!(bits <= width, "a binary inet with {bits} mask bits");
    if cidr || bits != width {
        write!(text, "/{bits}").unwrap();
    }
    Ok(text)
}

/// Postgres's inet_net_ntop_ipv6, which is not RFC 5952 (nor Rust's
/// Ipv6Addr Display): the first longest run of two or more zero groups
/// becomes "::", and an address whose first six groups are zero, or that
/// is IPv4-mapped, ends in dotted IPv4 (::1.2.3.4, ::ffff:1.2.3.4).
fn ipv6_text(addr: [u8; 16]) -> String {
    let groups: [u16; 8] =
        std::array::from_fn(|i| u16::from_be_bytes([addr[2 * i], addr[2 * i + 1]]));
    // (start, length) of the first longest run of zero groups. A non-zero
    // sentinel after the last group closes a run that reaches the end.
    let mut best: Option<(usize, usize)> = None;
    let mut run: Option<(usize, usize)> = None;
    for (i, &g) in groups.iter().chain([&1]).enumerate() {
        if g == 0 {
            run = Some(run.map_or((i, 1), |(start, len)| (start, len + 1)));
        } else if let Some((start, len)) = run.take()
            && best.is_none_or(|(_, best_len)| len > best_len)
        {
            best = Some((start, len));
        }
    }
    let best = best.filter(|&(_, len)| len >= 2);
    let mut text = String::new();
    for (i, g) in groups.iter().enumerate() {
        if let Some((start, len)) = best
            && (start..start + len).contains(&i)
        {
            if i == start {
                text.push(':');
            }
            continue;
        }
        if i != 0 {
            text.push(':');
        }
        if i == 6 && (best == Some((0, 6)) || (best == Some((0, 5)) && groups[5] == 0xffff)) {
            let ipv4 = Ipv4Addr::new(addr[12], addr[13], addr[14], addr[15]);
            write!(text, "{ipv4}").unwrap();
            break;
        }
        write!(text, "{g:x}").unwrap();
    }
    if best.is_some_and(|(start, len)| start + len == 8) {
        text.push(':');
    }
    text
}

/// macaddr_out/macaddr8_out: lower-case hex pairs joined by colons.
fn hex_pairs(bytes: &[u8]) -> String {
    let pairs: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    pairs.join(":")
}

/// cash_out for a money with two fraction digits (the binary value is in
/// cents) under the C or en_US monetary locale: $, comma thousands
/// separators, a leading - when negative.
fn money_text(cents: i64) -> String {
    let abs = cents.unsigned_abs();
    let whole = (abs / 100).to_string();
    let mut text = String::from(if cents < 0 { "-$" } else { "$" });
    for (i, digit) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    write!(text, ".{:02}", abs % 100).unwrap();
    text
}

/// pg parsed float4out's shortest decimal with parseFloat: the float4's
/// shortest round-trip decimal read as a double, so 1.1 stays 1.1 rather
/// than widening to 1.100000023841858.
fn float4(x: f32) -> f64 {
    if !x.is_finite() {
        return f64::from(x);
    }
    x.to_string().parse().unwrap_or(f64::from(x))
}

/// A parsed json or jsonb value: a column whose value is a JSON string is
/// [`Cell::Text`], so normalize caps it as it capped the JS string
/// JSON.parse returned; anything else, and any value in an array, is
/// [`Cell::Json`].
fn json_cell(parsed: Value, place: Place) -> Cell {
    match parsed {
        Value::String(s) if place == Place::Column => Cell::Text(s),
        other => Cell::Json(other),
    }
}

/// How deeply a json or jsonb value may nest its arrays and objects.
/// JSON.parse has no limit, and the TypeScript's JSON.stringify ran out of
/// stack past about 6,000 levels. Everything that walks a [`Value`]
/// (clone, serialise, compare, drop) recurses once a level on its caller's
/// stack, and the 2 MiB thread stack tokio and the test harness give holds
/// about 900 levels of the deepest of those (cloning nested objects) in a
/// debug build, so 512 leaves room.
const MAX_JSON_DEPTH: usize = 512;

/// The deepest nesting serde_json parses within its own recursion limit,
/// on the caller's stack.
const SERDE_JSON_DEPTH: usize = 127;

/// The stack a deeper value is parsed on: parsing and from_parsed_json take
/// up to about 3 KiB a level in a debug build. Only the pages used are
/// committed.
const DEEP_JSON_STACK: usize = 16 << 20;

/// JSON.parse, through [`from_parsed_json`], for values nested at most
/// [`MAX_JSON_DEPTH`] levels deep.
fn parse_json(text: &[u8]) -> Result<Value> {
    let (readable, depth) = serde_json_readable(text);
    if depth > MAX_JSON_DEPTH {
        bail!("a json value nested deeper than {MAX_JSON_DEPTH} levels");
    }
    if depth <= SERDE_JSON_DEPTH {
        return parse_readable_json(&readable, false);
    }
    // serde_json and from_parsed_json recurse once a level: deeper values
    // are parsed on a thread with a stack of their own, so a tokio worker's
    // stack never holds them.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(DEEP_JSON_STACK)
            .spawn_scoped(scope, || parse_readable_json(&readable, true))?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Parses text [`serde_json_readable`] rewrote, past serde_json's
/// recursion limit when `unbounded`.
fn parse_readable_json(text: &[u8], unbounded: bool) -> Result<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(text);
    if unbounded {
        deserializer.disable_recursion_limit();
    }
    let parsed = Value::deserialize(&mut deserializer)
        .and_then(|parsed| deserializer.end().map(|()| parsed))
        .map_err(|err| anyhow!("an invalid json value: {err}"))?;
    Ok(from_parsed_json(parsed))
}

/// `text` with the two things JSON.parse accepts and serde_json rejects
/// rewritten, and how deeply its arrays and objects nest. A number beyond
/// the double range, which JSON.parse reads as +-Infinity and
/// JSON.stringify writes as null, becomes `null`. A lone UTF-16 surrogate
/// escape, which JSON.parse keeps in its string, becomes `\ufffd`: a Rust
/// string cannot hold one. Only json can carry one: jsonb rejects an
/// unpaired surrogate.
fn serde_json_readable(text: &[u8]) -> (Cow<'_, [u8]>, usize) {
    let mut patches = Vec::new();
    let (mut depth, mut max_depth) = (0usize, 0);
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            b'"' => i = scan_string(text, i + 1, &mut patches),
            b'[' | b'{' => {
                depth += 1;
                max_depth = max_depth.max(depth);
                i += 1;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                i += text[i..]
                    .iter()
                    .take_while(|b| matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
                    .count();
                if is_infinite_json_number(&text[start..i]) {
                    patches.push((start..i, &b"null"[..]));
                }
            }
            _ => i += 1,
        }
    }
    if patches.is_empty() {
        return (Cow::Borrowed(text), max_depth);
    }
    let mut out = Vec::with_capacity(text.len());
    let mut copied = 0;
    for (range, replacement) in patches {
        out.extend_from_slice(&text[copied..range.start]);
        out.extend_from_slice(replacement);
        copied = range.end;
    }
    out.extend_from_slice(&text[copied..]);
    (Cow::Owned(out), max_depth)
}

/// Scans a JSON string from `i`, just past its opening quote, patching each
/// lone surrogate escape to `\ufffd`; returns the index past its closing quote.
fn scan_string(
    text: &[u8],
    mut i: usize,
    patches: &mut Vec<(Range<usize>, &'static [u8])>,
) -> usize {
    while i < text.len() {
        match text[i] {
            b'"' => return i + 1,
            b'\\' => match hex_escape(text, i) {
                Some(0xD800..=0xDBFF)
                    if matches!(hex_escape(text, i + 6), Some(0xDC00..=0xDFFF)) =>
                {
                    i += 12;
                }
                Some(0xD800..=0xDFFF) => {
                    patches.push((i..i + 6, &br"\ufffd"[..]));
                    i += 6;
                }
                Some(_) => i += 6,
                None => i += 2,
            },
            _ => i += 1,
        }
    }
    i
}

/// The UTF-16 code unit of the `\uXXXX` escape at `i`, if there is one.
fn hex_escape(text: &[u8], i: usize) -> Option<u16> {
    let hex = text.get(i..i + 6)?.strip_prefix(br"\u")?;
    if !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
}

/// A JSON number (RFC 8259: `-? (0 | [1-9][0-9]*) (.[0-9]+)? ([eE][+-]?[0-9]+)?`)
/// that rounds to +-Infinity as a double.
fn is_infinite_json_number(token: &[u8]) -> bool {
    fn digits(s: &[u8]) -> usize {
        s.iter().take_while(|b| b.is_ascii_digit()).count()
    }
    let mut rest = token.strip_prefix(b"-").unwrap_or(token);
    let int = digits(rest);
    if int == 0 || (int > 1 && rest[0] == b'0') {
        return false;
    }
    rest = &rest[int..];
    if let Some(fraction) = rest.strip_prefix(b".") {
        let n = digits(fraction);
        if n == 0 {
            return false;
        }
        rest = &fraction[n..];
    }
    if let Some(exponent) = rest.strip_prefix(b"e").or_else(|| rest.strip_prefix(b"E")) {
        let exponent = exponent
            .strip_prefix(b"+")
            .or_else(|| exponent.strip_prefix(b"-"))
            .unwrap_or(exponent);
        let n = digits(exponent);
        if n == 0 {
            return false;
        }
        rest = &exponent[n..];
    }
    rest.is_empty()
        && std::str::from_utf8(token)
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .is_some_and(f64::is_infinite)
}

/// Postgres's epoch for dates and timestamps.
fn pg_epoch() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2000, 1, 1)
        .expect("a valid date")
        .and_hms_opt(0, 0, 0)
        .expect("a valid time")
}

/// date: days since 2000-01-01, i32::MAX/MIN being ±infinity. pg built the
/// date at local midnight.
fn date<Tz: TimeZone>(tz: &Tz, days: i32, place: Place) -> Result<Cell> {
    if days == i32::MAX || days == i32::MIN {
        return Ok(infinite_date());
    }
    let midnight = TimeDelta::try_days(days.into()).and_then(|d| pg_epoch().checked_add_signed(d));
    date_cell(midnight.and_then(|ndt| local_instant(tz, ndt)), place)
}

/// timestamp: microseconds since 2000-01-01 00:00, i64::MAX/MIN being
/// ±infinity. pg read it as local time, below a millisecond floored.
fn timestamp<Tz: TimeZone>(tz: &Tz, micros: i64, place: Place) -> Result<Cell> {
    if micros == i64::MAX || micros == i64::MIN {
        return Ok(infinite_date());
    }
    let local = TimeDelta::try_milliseconds(micros.div_euclid(1000))
        .and_then(|d| pg_epoch().checked_add_signed(d));
    date_cell(local.and_then(|ndt| local_instant(tz, ndt)), place)
}

/// timestamptz: the UTC instant, microseconds since 2000-01-01 00:00Z, below
/// a millisecond floored.
fn timestamptz(micros: i64, place: Place) -> Result<Cell> {
    if micros == i64::MAX || micros == i64::MIN {
        return Ok(infinite_date());
    }
    let millis = micros.div_euclid(1000) + pg_epoch().and_utc().timestamp_millis();
    date_cell(DateTime::from_timestamp_millis(millis), place)
}

/// pg returned ±infinity as the number ±Infinity, which JSON.stringify
/// writes as null.
fn infinite_date() -> Cell {
    Cell::Null
}

/// [`local_to_utc_in`], for a local time a year or more inside chrono's
/// range so the offset arithmetic stays in it.
fn local_instant<Tz: TimeZone>(tz: &Tz, local: NaiveDateTime) -> Option<DateTime<Utc>> {
    let year = local.year();
    (year > NaiveDate::MIN.year() && year < NaiveDate::MAX.year())
        .then(|| local_to_utc_in(tz, local))
}

/// The Date pg built, None when it is an Invalid Date. A JS Date holds
/// ±8.64e15 ms (about ±271,821 years); chrono stops at ±262,142 years, so
/// the few years between are treated as invalid too. In a column,
/// normalize's toISOString throws on an Invalid Date and fails the query;
/// in an array, JSON.stringify's toJSON writes it as null.
fn date_cell(t: Option<DateTime<Utc>>, place: Place) -> Result<Cell> {
    match (t, place) {
        (Some(t), _) => Ok(Cell::Timestamp(t)),
        (None, Place::Element) => Ok(Cell::Null),
        (None, Place::Column) => bail!("Invalid time value"),
    }
}

/// postgres-interval 1.2's object for interval_out's text: keys years,
/// months, days, hours, minutes, seconds, milliseconds, each only when
/// non-zero. The time part takes the sign of the microseconds, and
/// milliseconds keep the microseconds as a fraction. An infinite interval
/// prints as "infinity", which parses to no keys at all.
fn interval(raw: &[u8]) -> Result<Value> {
    let mut r = Reader(raw);
    let micros = r.i64()?;
    let days = r.i32()?;
    let months = r.i32()?;
    r.finish()?;
    let mut object = Map::new();
    let infinite = (micros, days, months) == (i64::MAX, i32::MAX, i32::MAX)
        || (micros, days, months) == (i64::MIN, i32::MIN, i32::MIN);
    if infinite {
        return Ok(Value::Object(object));
    }
    let sign = if micros < 0 { -1.0 } else { 1.0 };
    let abs = micros.unsigned_abs();
    let fields = [
        ("years", f64::from(months / 12)),
        ("months", f64::from(months % 12)),
        ("days", f64::from(days)),
        ("hours", sign * (abs / 3_600_000_000) as f64),
        ("minutes", sign * (abs / 60_000_000 % 60) as f64),
        ("seconds", sign * (abs / 1_000_000 % 60) as f64),
        ("milliseconds", sign * ((abs % 1_000_000) as f64 / 1000.0)),
    ];
    for (key, n) in fields {
        if n != 0.0 {
            object.insert(key.to_owned(), js_number(n));
        }
    }
    Ok(Value::Object(object))
}

/// array_send: ndim, a has-null flag, the element OID, (length, lower bound)
/// per dimension, then (i32 length or -1 for NULL, bytes) per element.
struct BinaryArray<'a> {
    /// (length, lower bound) per dimension; none for an empty array.
    dims: Vec<(usize, i32)>,
    /// In row-major order.
    items: Vec<Option<&'a [u8]>>,
}

impl<'a> BinaryArray<'a> {
    fn read(raw: &'a [u8]) -> Result<Self> {
        let mut r = Reader(raw);
        let ndim = r.i32()?;
        ensure!(
            (0..=6).contains(&ndim),
            "a binary array of {ndim} dimensions"
        );
        let _has_null = r.i32()?;
        let _elem_oid = r.u32()?;
        let mut dims = Vec::new();
        let mut count = usize::from(ndim > 0);
        for _ in 0..ndim {
            let len = usize::try_from(r.i32()?)?;
            let lower = r.i32()?;
            count = count
                .checked_mul(len)
                .ok_or_else(|| anyhow!("a binary array too large"))?;
            dims.push((len, lower));
        }
        let mut items = Vec::new();
        for _ in 0..count {
            let len = r.i32()?;
            items.push(if len == -1 {
                None
            } else {
                Some(r.take(usize::try_from(len)?)?)
            });
        }
        r.finish()?;
        Ok(Self { dims, items })
    }

    fn lens(&self) -> Vec<usize> {
        self.dims.iter().map(|&(len, _)| len).collect()
    }
}

fn array<Tz: TimeZone>(tz: &Tz, ty: &Type, elem: &Type, raw: &[u8]) -> Result<Cell> {
    let array = BinaryArray::read(raw)?;
    if !PARSED_ARRAYS.contains(&ty.oid()) {
        return Ok(match array_text(elem, &array)? {
            Some(text) => Cell::Text(text),
            None => unsupported(ty),
        });
    }
    if array.dims.is_empty() {
        return Ok(Cell::List(Vec::new()));
    }
    let cells = array
        .items
        .iter()
        .map(|item| match item {
            None => Ok(Cell::Null),
            Some(raw) => value(tz, elem, raw, Place::Element),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(nest(&array.lens(), &mut cells.into_iter()))
}

/// The row-major cells as nested lists, one level per dimension, as
/// postgres-array builds them (lower bounds ignored).
fn nest(lens: &[usize], cells: &mut impl Iterator<Item = Cell>) -> Cell {
    match lens.split_first() {
        None => cells.next().unwrap_or(Cell::Null),
        Some((&len, inner)) => Cell::List((0..len).map(|_| nest(inner, cells)).collect()),
    }
}

/// array_out, for an array whose elements all have a text form here; None
/// otherwise. Elements are comma-separated in nested braces, NULL bare,
/// and double-quoted (with " and \ backslash-escaped) when empty, NULL in
/// any case, or holding a quote, backslash, brace, comma or whitespace; a
/// lower bound other than 1 adds the [lower:upper] decoration.
fn array_text(elem: &Type, array: &BinaryArray) -> Result<Option<String>> {
    if array.dims.is_empty() {
        return Ok(Some("{}".to_owned()));
    }
    let mut items = Vec::with_capacity(array.items.len());
    for item in &array.items {
        items.push(match item {
            None => "NULL".to_owned(),
            Some(raw) => match element_text(elem, raw)? {
                Some(text) => quote_array_element(&text),
                None => return Ok(None),
            },
        });
    }
    let mut text = String::new();
    if array.dims.iter().any(|&(_, lower)| lower != 1) {
        for &(len, lower) in &array.dims {
            let upper = i64::from(lower) + i64::try_from(len)? - 1;
            write!(text, "[{lower}:{upper}]").unwrap();
        }
        text.push('=');
    }
    write_nested(&mut text, &array.lens(), &mut items.into_iter());
    Ok(Some(text))
}

/// The text form of an element of an array pg-types does not parse.
fn element_text(ty: &Type, raw: &[u8]) -> Result<Option<String>> {
    if let Kind::Domain(base) = ty.kind() {
        return element_text(base, raw);
    }
    if let Some(text) = text_output(ty, raw)? {
        return Ok(Some(text));
    }
    Ok(match ty.oid() {
        oid::BOOL => Some(if be::<1>(raw)?[0] != 0 { "t" } else { "f" }.to_owned()),
        oid::INT2 => Some(i16::from_be_bytes(be(raw)?).to_string()),
        oid::INT4 => Some(i32::from_be_bytes(be(raw)?).to_string()),
        oid::OID => Some(u32::from_be_bytes(be(raw)?).to_string()),
        _ => None,
    })
}

fn quote_array_element(text: &str) -> String {
    let needs_quotes = text.is_empty()
        || text.eq_ignore_ascii_case("NULL")
        || text.chars().any(|c| {
            matches!(
                c,
                '"' | '\\' | '{' | '}' | ',' | ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}'
            )
        });
    if !needs_quotes {
        return text.to_owned();
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        if c == '"' || c == '\\' {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

fn write_nested(text: &mut String, lens: &[usize], items: &mut impl Iterator<Item = String>) {
    match lens.split_first() {
        None => text.push_str(&items.next().unwrap_or_default()),
        Some((&len, inner)) => {
            text.push('{');
            for i in 0..len {
                if i > 0 {
                    text.push(',');
                }
                write_nested(text, inner, items);
            }
            text.push('}');
        }
    }
}

/// A fixed-size binary value: exactly N bytes.
fn be<const N: usize>(raw: &[u8]) -> Result<[u8; N]> {
    raw.try_into().map_err(|_| {
        anyhow!(
            "a binary value of {} bytes where {N} were expected",
            raw.len()
        )
    })
}

/// N big-endian float8s, exactly.
fn floats<const N: usize>(raw: &[u8]) -> Result<[f64; N]> {
    let mut r = Reader(raw);
    let mut out = [0.0; N];
    for x in &mut out {
        *x = f64::from_be_bytes(r.take_array()?);
    }
    r.finish()?;
    Ok(out)
}

/// Reads big-endian fields off the front of a binary value.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(
            self.0.len() >= n,
            "a binary value shorter than its type needs"
        );
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn take_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("N bytes"))
    }

    fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.take_array()?))
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take_array()?))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take_array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take_array()?))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.take_array()?))
    }

    fn finish(self) -> Result<()> {
        ensure!(
            self.0.is_empty(),
            "a binary value longer than its type needs"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{FixedOffset, Local, NaiveDate, NaiveDateTime, Utc};
    use serde_json::{Value, json};
    use tokio_postgres::types::{Field, Kind};

    use super::*;
    use crate::db::normalize::{normalize, raw_json};
    use crate::json::stringify_pretty;

    /// UTC-05:00, the zone local dates and timestamps are read in here.
    fn minus_five() -> FixedOffset {
        FixedOffset::west_opt(5 * 3600).unwrap()
    }

    /// \`raw\` decoded as \`ty\`, local times read at UTC-05:00.
    fn dec(ty: &Type, raw: &[u8]) -> Cell {
        decode_in(&minus_five(), ty, Some(raw)).unwrap()
    }

    /// The error decoding \`raw\` as \`ty\` gives.
    fn dec_err(ty: &Type, raw: &[u8]) -> String {
        match decode_in(&minus_five(), ty, Some(raw)) {
            Ok(cell) => panic!("decoded {cell:?}"),
            Err(err) => err.to_string(),
        }
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.to_owned())
    }

    /// Asserts the cell writes as \`expected\` does, keys in the same order.
    fn assert_json(cell: &Cell, expected: Value) {
        assert_eq!(
            stringify_pretty(&raw_json(cell)),
            stringify_pretty(&expected),
            "{cell:?}"
        );
    }

    fn user_type(name: &str, kind: Kind) -> Type {
        Type::new(name.to_owned(), 16_400, kind, "public".to_owned())
    }

    /// numeric_send: ndigits, weight, sign, dscale, then base-10000 digits.
    fn numeric(weight: i16, sign: u16, dscale: u16, digits: &[i16]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend((digits.len() as u16).to_be_bytes());
        b.extend(weight.to_be_bytes());
        b.extend(sign.to_be_bytes());
        b.extend(dscale.to_be_bytes());
        for d in digits {
            b.extend(d.to_be_bytes());
        }
        b
    }

    /// array_send: ndim, has-null flag, element OID, (length, lower bound)
    /// per dimension, then (length or -1, bytes) per element.
    fn array(elem_oid: u32, dims: &[(i32, i32)], items: &[Option<Vec<u8>>]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend((dims.len() as i32).to_be_bytes());
        b.extend(i32::from(items.iter().any(Option::is_none)).to_be_bytes());
        b.extend(elem_oid.to_be_bytes());
        for (len, lower) in dims {
            b.extend(len.to_be_bytes());
            b.extend(lower.to_be_bytes());
        }
        for item in items {
            match item {
                None => b.extend((-1i32).to_be_bytes()),
                Some(bytes) => {
                    b.extend((bytes.len() as i32).to_be_bytes());
                    b.extend(bytes);
                }
            }
        }
        b
    }

    fn int4(x: i32) -> Option<Vec<u8>> {
        Some(x.to_be_bytes().to_vec())
    }

    fn bytes(s: &str) -> Option<Vec<u8>> {
        Some(s.as_bytes().to_vec())
    }

    /// JSON text nesting `depth` arrays, or objects with the key "a", around
    /// the number 1e400, as jsonb_out spaces it.
    fn nested_json_text(depth: usize, objects: bool) -> String {
        let (open, close) = if objects {
            (r#"{"a": "#, "}")
        } else {
            ("[", "]")
        };
        format!("{}1e400{}", open.repeat(depth), close.repeat(depth))
    }

    /// What JSON.parse reads from [`nested_json_text`].
    fn nested_json_value(depth: usize, objects: bool) -> Value {
        let mut value = Value::Null;
        for _ in 0..depth {
            value = if objects {
                json!({ "a": value })
            } else {
                json!([value])
            };
        }
        value
    }

    fn interval(micros: i64, days: i32, months: i32) -> Vec<u8> {
        [
            &micros.to_be_bytes()[..],
            &days.to_be_bytes(),
            &months.to_be_bytes(),
        ]
        .concat()
    }

    fn timetz(micros: i64, zone_seconds_west: i32) -> Vec<u8> {
        [&micros.to_be_bytes()[..], &zone_seconds_west.to_be_bytes()].concat()
    }

    /// inet_send: family (2 IPv4, 3 IPv6), bits, is_cidr, length, address.
    fn inet(family: u8, bits: u8, cidr: bool, addr: &[u8]) -> Vec<u8> {
        [&[family, bits, u8::from(cidr), addr.len() as u8][..], addr].concat()
    }

    fn ipv6(groups: [u16; 8]) -> Vec<u8> {
        groups.iter().flat_map(|g| g.to_be_bytes()).collect()
    }

    fn local(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32, micro: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_micro_opt(h, mi, s, micro)
            .unwrap()
    }

    fn pg_epoch() -> NaiveDateTime {
        local(2000, 1, 1, 0, 0, 0, 0)
    }

    fn date_bytes(y: i32, m: u32, d: u32) -> Vec<u8> {
        let days = (local(y, m, d, 0, 0, 0, 0) - pg_epoch()).num_days() as i32;
        days.to_be_bytes().to_vec()
    }

    fn timestamp_bytes(t: NaiveDateTime) -> Vec<u8> {
        (t - pg_epoch())
            .num_microseconds()
            .unwrap()
            .to_be_bytes()
            .to_vec()
    }

    /// The instant an ISO string names.
    fn instant(iso: &str) -> Cell {
        Cell::Timestamp(iso.parse::<chrono::DateTime<Utc>>().unwrap())
    }

    #[test]
    fn the_oid_constants_are_tokio_postgres_types() {
        let cases = [
            (oid::BOOL, Type::BOOL),
            (oid::BYTEA, Type::BYTEA),
            (oid::CHAR, Type::CHAR),
            (oid::NAME, Type::NAME),
            (oid::INT8, Type::INT8),
            (oid::INT2, Type::INT2),
            (oid::INT4, Type::INT4),
            (oid::TEXT, Type::TEXT),
            (oid::OID, Type::OID),
            (oid::JSON, Type::JSON),
            (oid::XML, Type::XML),
            (oid::POINT, Type::POINT),
            (oid::CIDR, Type::CIDR),
            (oid::FLOAT4, Type::FLOAT4),
            (oid::FLOAT8, Type::FLOAT8),
            (oid::UNKNOWN, Type::UNKNOWN),
            (oid::CIRCLE, Type::CIRCLE),
            (oid::MACADDR8, Type::MACADDR8),
            (oid::MONEY, Type::MONEY),
            (oid::MACADDR, Type::MACADDR),
            (oid::INET, Type::INET),
            (oid::BPCHAR, Type::BPCHAR),
            (oid::VARCHAR, Type::VARCHAR),
            (oid::DATE, Type::DATE),
            (oid::TIME, Type::TIME),
            (oid::TIMESTAMP, Type::TIMESTAMP),
            (oid::TIMESTAMPTZ, Type::TIMESTAMPTZ),
            (oid::INTERVAL, Type::INTERVAL),
            (oid::TIMETZ, Type::TIMETZ),
            (oid::NUMERIC, Type::NUMERIC),
            (oid::UUID, Type::UUID),
            (oid::JSONB, Type::JSONB),
        ];
        for (oid, ty) in cases {
            assert_eq!(oid, ty.oid(), "{ty}");
        }
        let parsed = [
            Type::CIDR_ARRAY,
            Type::BOOL_ARRAY,
            Type::BYTEA_ARRAY,
            Type::INT2_ARRAY,
            Type::INT4_ARRAY,
            Type::OID_ARRAY,
            Type::INT8_ARRAY,
            Type::POINT_ARRAY,
            Type::FLOAT4_ARRAY,
            Type::FLOAT8_ARRAY,
            Type::NUMERIC_ARRAY,
            Type::BPCHAR_ARRAY,
            Type::VARCHAR_ARRAY,
            Type::REGPROC_ARRAY,
            Type::TEXT_ARRAY,
            Type::MACADDR_ARRAY,
            Type::INET_ARRAY,
            Type::TIMESTAMP_ARRAY,
            Type::DATE_ARRAY,
            Type::TIMESTAMPTZ_ARRAY,
            Type::INTERVAL_ARRAY,
            Type::JSON_ARRAY,
            Type::JSONB_ARRAY,
            Type::NUM_RANGE_ARRAY,
            Type::UUID_ARRAY,
            Type::MONEY_ARRAY,
            Type::TIME_ARRAY,
            Type::TIMETZ_ARRAY,
        ];
        assert_eq!(PARSED_ARRAYS, parsed.map(|ty| ty.oid()));
    }

    #[test]
    fn null_is_null_whatever_the_type() {
        for ty in [Type::INT4, Type::TEXT, Type::INT4_ARRAY, Type::INT4_RANGE] {
            assert_eq!(decode(&ty, None).unwrap(), Cell::Null, "{ty}");
        }
    }

    #[test]
    fn booleans_and_small_integers_are_booleans_and_numbers() {
        assert_eq!(dec(&Type::BOOL, &[1]), Cell::Bool(true));
        assert_eq!(dec(&Type::BOOL, &[0]), Cell::Bool(false));
        assert_eq!(
            dec(&Type::INT2, &(-32768i16).to_be_bytes()),
            Cell::Number(-32768.0)
        );
        assert_eq!(
            dec(&Type::INT4, &i32::MAX.to_be_bytes()),
            Cell::Number(2147483647.0)
        );
        assert_eq!(
            dec(&Type::OID, &u32::MAX.to_be_bytes()),
            Cell::Number(4294967295.0)
        );
    }

    #[test]
    fn int8_is_its_decimal_text() {
        assert_eq!(
            dec(&Type::INT8, &i64::MIN.to_be_bytes()),
            text("-9223372036854775808")
        );
        assert_eq!(dec(&Type::INT8, &42i64.to_be_bytes()), text("42"));
    }

    #[test]
    fn floats_are_numbers_and_float4_keeps_its_shortest_decimal() {
        assert_eq!(
            dec(&Type::FLOAT8, &2.25f64.to_be_bytes()),
            Cell::Number(2.25)
        );
        assert_eq!(dec(&Type::FLOAT8, &0.1f64.to_be_bytes()), Cell::Number(0.1));
        // parseFloat("1.1"), not the float4 widened to 1.100000023841858.
        assert_eq!(dec(&Type::FLOAT4, &1.1f32.to_be_bytes()), Cell::Number(1.1));
        assert_eq!(
            dec(&Type::FLOAT4, &f32::MAX.to_be_bytes()),
            Cell::Number(3.4028235e38)
        );
        assert_eq!(
            dec(&Type::FLOAT4, &1e-45f32.to_be_bytes()),
            Cell::Number(1e-45)
        );
        assert_eq!(
            dec(&Type::FLOAT4, &f32::NEG_INFINITY.to_be_bytes()),
            Cell::Number(f64::NEG_INFINITY)
        );
        let Cell::Number(nan) = dec(&Type::FLOAT8, &f64::NAN.to_be_bytes()) else {
            panic!("not a number cell");
        };
        assert!(nan.is_nan());
        assert_json(&dec(&Type::FLOAT4, &f32::NAN.to_be_bytes()), Value::Null);
    }

    #[test]
    fn numeric_is_postgres_text() {
        let pos = 0x0000;
        let neg = 0x4000;
        let cases = [
            (numeric(0, pos, 0, &[]), "0"),
            (numeric(0, pos, 2, &[]), "0.00"),
            (numeric(0, pos, 2, &[1, 5000]), "1.50"),
            (numeric(0, neg, 3, &[12, 3450]), "-12.345"),
            (numeric(2, pos, 0, &[1]), "100000000"),
            (numeric(-1, pos, 4, &[1]), "0.0001"),
            (numeric(-2, pos, 8, &[1]), "0.00000001"),
            (
                numeric(2, pos, 9, &[1, 2345, 6789, 0, 0, 1000]),
                "123456789.000000001",
            ),
            (numeric(1, neg, 0, &[12, 34]), "-120034"),
            // A display scale shorter than the digits cuts them.
            (numeric(0, pos, 2, &[1, 2345]), "1.23"),
            (numeric(0, 0xC000, 0, &[]), "NaN"),
            (numeric(0, 0xD000, 0, &[]), "Infinity"),
            (numeric(0, 0xF000, 0, &[]), "-Infinity"),
        ];
        for (raw, golden) in cases {
            assert_eq!(dec(&Type::NUMERIC, &raw), text(golden), "{golden}");
        }
    }

    #[test]
    fn text_types_are_text() {
        for ty in [
            Type::TEXT,
            Type::VARCHAR,
            Type::BPCHAR,
            Type::NAME,
            Type::UNKNOWN,
            Type::XML,
            user_type("citext", Kind::Simple),
        ] {
            assert_eq!(dec(&ty, "héllo ".as_bytes()), text("héllo "), "{ty}");
        }
        assert_eq!(dec(&Type::TEXT, b""), text(""));
        assert_eq!(dec(&Type::TEXT, &[0x61, 0xff, 0x62]), text("a\u{fffd}b"));
    }

    #[test]
    fn char_is_postgres_text() {
        assert_eq!(dec(&Type::CHAR, b"a"), text("a"));
        // charout: NUL prints nothing, a byte with the high bit set as octal.
        assert_eq!(dec(&Type::CHAR, &[0]), text(""));
        assert_eq!(dec(&Type::CHAR, &[0xc3]), text("\\303"));
    }

    #[test]
    fn enums_are_their_label_and_domains_their_base_type() {
        let mood = user_type("mood", Kind::Enum(vec!["happy".to_owned()]));
        assert_eq!(dec(&mood, b"happy"), text("happy"));
        let posint = user_type("posint", Kind::Domain(Type::INT4));
        assert_eq!(dec(&posint, &7i32.to_be_bytes()), Cell::Number(7.0));
        let amount = user_type("amount", Kind::Domain(Type::NUMERIC));
        assert_eq!(dec(&amount, &numeric(0, 0, 2, &[1, 5000])), text("1.50"));
    }

    #[test]
    fn uuid_is_lower_case_hyphenated_and_bytea_bytes() {
        let raw = [
            0x6f, 0x96, 0x19, 0xff, 0x8b, 0x86, 0xd0, 0x11, 0xb4, 0x2d, 0x00, 0xc0, 0x4f, 0xc9,
            0x64, 0xff,
        ];
        assert_eq!(
            dec(&Type::UUID, &raw),
            text("6f9619ff-8b86-d011-b42d-00c04fc964ff")
        );
        assert_eq!(
            dec(&Type::BYTEA, b"\x00hi"),
            Cell::Bytes(b"\x00hi".to_vec())
        );
    }

    #[test]
    fn json_and_jsonb_are_parsed_as_json_parse_parses() {
        let json = dec(&Type::JSON, br#"{"b":1,"1":[1.0,2.5,"s"],"a":{"x":null}}"#);
        assert_json(&json, json!({"1": [1, 2.5, "s"], "b": 1, "a": {"x": null}}));
        let jsonb = dec(
            &Type::JSONB,
            b"\x01{\"k\": 10000000000000001, \"20\": 1.50}",
        );
        assert_json(&jsonb, json!({"20": 1.5, "k": 10000000000000000u64}));
        assert_eq!(
            stringify_pretty(&raw_json(&jsonb)),
            "{\n  \"20\": 1.5,\n  \"k\": 10000000000000000\n}"
        );
        assert!(dec_err(&Type::JSONB, b"\x02{}").contains("jsonb version 2"));
        assert!(dec_err(&Type::JSON, b"{").contains("json"));
    }

    #[test]
    fn a_top_level_json_string_is_text_so_normalize_caps_it() {
        // JSON.parse returned a JS string, which normalize capped like text.
        assert_eq!(dec(&Type::JSON, br#""abc""#), text("abc"));
        assert_eq!(dec(&Type::JSONB, b"\x01\"abc\""), text("abc"));
        assert_eq!(
            normalize(&dec(&Type::JSONB, b"\x01\"abcdef\""), 3),
            json!("abc... [truncated, 6 bytes total]")
        );
        // normalize leaves arrays alone, so their elements stay parsed JSON.
        let docs = array(oid::JSON, &[(1, 1)], &[bytes(r#""abc""#)]);
        assert_eq!(
            dec(&Type::JSON_ARRAY, &docs),
            Cell::List(vec![Cell::Json(json!("abc"))])
        );
        let docs = array(oid::JSONB, &[(1, 1)], &[Some(b"\x01\"abc\"".to_vec())]);
        assert_eq!(
            dec(&Type::JSONB_ARRAY, &docs),
            Cell::List(vec![Cell::Json(json!("abc"))])
        );
    }

    #[test]
    fn a_json_number_beyond_the_double_range_is_null() {
        // JSON.parse reads these as +-Infinity, which JSON.stringify writes
        // as null; serde_json rejects them. Each golden is
        // JSON.stringify(JSON.parse(text)).
        assert_json(&dec(&Type::JSON, b"1e400"), Value::Null);
        assert_json(&dec(&Type::JSON, b"-1e999"), Value::Null);
        assert_json(
            &dec(&Type::JSON, br#"{"a":[1,1e400]}"#),
            json!({"a": [1, null]}),
        );
        assert_json(
            &dec(&Type::JSON, br#"["\"1e400",1e400,"\\",-2E+400]"#),
            json!(["\"1e400", null, "\\", null]),
        );
        assert_json(
            &dec(&Type::JSON, br#"{"1e400":1E400}"#),
            json!({"1e400": null}),
        );
        // jsonb keeps numbers as numeric, so it prints 1e400 in full.
        let huge = format!("\x01[1{}]", "0".repeat(400));
        assert_json(&dec(&Type::JSONB, huge.as_bytes()), json!([null]));
        let docs = array(oid::JSON, &[(1, 1)], &[bytes("1e400")]);
        assert_json(&dec(&Type::JSON_ARRAY, &docs), json!([null]));
        // The edge of the range, and an underflow, which is 0.
        assert_json(
            &dec(
                &Type::JSON,
                b"[1.7976931348623158e308,1.7976931348623159e308,1e-400]",
            ),
            json!([f64::MAX, null, 0]),
        );
        // Not JSON numbers, so still not JSON.
        assert!(dec_err(&Type::JSON, b"[01e400]").contains("json"));
        assert!(dec_err(&Type::JSON, b"[1.e400]").contains("json"));
        assert!(dec_err(&Type::JSON, b"[1e400.5]").contains("json"));
    }

    #[test]
    fn a_lone_surrogate_in_json_is_the_replacement_character() {
        // Deliberate difference: JSON.parse keeps a lone UTF-16 surrogate,
        // which JSON.stringify writes as an escape ("\ud800"). A Rust string
        // cannot hold one, so it reads as U+FFFD: the same 3 UTF-8 bytes and
        // 1 UTF-16 unit, so the caps count it alike. Only json can hold one:
        // jsonb rejects an unpaired surrogate.
        assert_eq!(dec(&Type::JSON, br#""\ud800""#), text("\u{FFFD}"));
        assert_json(
            &dec(&Type::JSON, br#"{"k":"\ud800A\udc00"}"#),
            json!({"k": "\u{FFFD}A\u{FFFD}"}),
        );
        assert_json(
            &dec(&Type::JSON, br#"{"\uDBFF":["\ud800\u0041"]}"#),
            json!({"\u{FFFD}": ["\u{FFFD}A"]}),
        );
        // A pair is one character, as JSON.parse reads it, also after a
        // lone surrogate; an escaped backslash is not an escape.
        assert_eq!(dec(&Type::JSON, br#""\ud83d\ude00""#), text("\u{1F600}"));
        assert_eq!(
            dec(&Type::JSON, br#""\ud800\ud800\udc00""#),
            text("\u{FFFD}\u{10000}")
        );
        assert_eq!(dec(&Type::JSON, br#""\\ud800""#), text(r"\ud800"));
        let docs = array(oid::JSON, &[(1, 1)], &[bytes(r#""\udc00""#)]);
        assert_eq!(
            dec(&Type::JSON_ARRAY, &docs),
            Cell::List(vec![Cell::Json(json!("\u{FFFD}"))])
        );
    }

    #[test]
    fn json_nested_up_to_512_levels_is_parsed() {
        // JSON.parse has no depth limit; serde_json's own stops at 128.
        for depth in [127, 128, 129, 512] {
            for objects in [false, true] {
                let text = nested_json_text(depth, objects);
                let expected = stringify_pretty(&nested_json_value(depth, objects));
                let json = dec(&Type::JSON, text.as_bytes());
                let jsonb = dec(&Type::JSONB, format!("\x01{text}").as_bytes());
                for cell in [json, jsonb] {
                    let written = stringify_pretty(&raw_json(&cell));
                    assert!(written == expected, "depth {depth}, objects {objects}");
                }
            }
        }
        let docs = array(oid::JSON, &[(1, 1)], &[bytes(&nested_json_text(300, true))]);
        let written = stringify_pretty(&raw_json(&dec(&Type::JSON_ARRAY, &docs)));
        assert!(written == stringify_pretty(&json!([nested_json_value(300, true)])));
    }

    #[test]
    fn json_nested_deeper_than_512_levels_is_an_error() {
        // Deliberate difference: the TypeScript read any depth, and its
        // JSON.stringify ran out of stack past about 6,000 levels.
        for depth in [513, 100_000] {
            for objects in [false, true] {
                let text = nested_json_text(depth, objects);
                assert_eq!(
                    dec_err(&Type::JSON, text.as_bytes()),
                    "a json value nested deeper than 512 levels"
                );
                assert_eq!(
                    dec_err(&Type::JSONB, format!("\x01{text}").as_bytes()),
                    "a json value nested deeper than 512 levels"
                );
            }
        }
        // Brackets inside strings do not nest.
        let text = format!(r#"["{}"]"#, "[{".repeat(1000));
        assert_json(
            &dec(&Type::JSON, text.as_bytes()),
            json!(["[{".repeat(1000)]),
        );
    }

    #[test]
    fn a_deep_json_value_is_parsed_off_the_callers_stack() {
        // Parsing 512 levels of objects takes over 1 MiB of stack in a
        // debug build, far more than this thread's 256 KiB, so decode must
        // parse it on a stack of its own, as it must on a tokio worker's.
        let text = format!("\x01{}", nested_json_text(512, true));
        let decoded = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || decode(&Type::JSONB, Some(text.as_bytes())))
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        // Compared, and dropped, on this thread's 2 MiB stack.
        let written = stringify_pretty(&raw_json(&decoded));
        assert!(written == stringify_pretty(&nested_json_value(512, true)));
    }

    #[test]
    fn date_is_local_midnight() {
        assert_eq!(
            dec(&Type::DATE, &date_bytes(2026, 7, 29)),
            instant("2026-07-29T05:00:00Z")
        );
        assert_eq!(
            dec(&Type::DATE, &date_bytes(1969, 12, 31)),
            instant("1969-12-31T05:00:00Z")
        );
        // pg read 0044-03-15 BC as the year -43.
        assert_eq!(
            dec(&Type::DATE, &date_bytes(-43, 3, 15)),
            instant("-0043-03-15T05:00:00Z")
        );
    }

    #[test]
    fn infinite_dates_and_timestamps_are_null() {
        // pg returned the number ±Infinity, which JSON.stringify writes as null.
        for raw in [i32::MAX.to_be_bytes(), i32::MIN.to_be_bytes()] {
            assert_eq!(dec(&Type::DATE, &raw), Cell::Null);
        }
        for raw in [i64::MAX.to_be_bytes(), i64::MIN.to_be_bytes()] {
            assert_eq!(dec(&Type::TIMESTAMP, &raw), Cell::Null);
            assert_eq!(dec(&Type::TIMESTAMPTZ, &raw), Cell::Null);
        }
    }

    #[test]
    fn a_date_no_js_date_holds_fails_as_to_iso_string_does() {
        // 5874897-12-31, Postgres's last date: new Date(...) is an Invalid
        // Date, and normalize's toISOString throws.
        let last = (i32::MAX - 1).to_be_bytes();
        assert_eq!(dec_err(&Type::DATE, &last), "Invalid time value");
        let last = (i64::MAX - 1).to_be_bytes();
        assert_eq!(dec_err(&Type::TIMESTAMP, &last), "Invalid time value");
        assert_eq!(dec_err(&Type::TIMESTAMPTZ, &last), "Invalid time value");
        // In an array JSON.stringify calls toJSON, which writes it as null.
        let dates = array(
            oid::DATE,
            &[(1, 1)],
            &[Some((i32::MAX - 1).to_be_bytes().to_vec())],
        );
        assert_eq!(dec(&Type::DATE_ARRAY, &dates), Cell::List(vec![Cell::Null]));
    }

    #[test]
    fn timestamp_is_local_time_floored_to_milliseconds() {
        let t = local(2026, 7, 29, 12, 34, 56, 789_123);
        assert_eq!(
            dec(&Type::TIMESTAMP, &timestamp_bytes(t)),
            instant("2026-07-29T17:34:56.789Z")
        );
        // Before 2000 the microseconds are negative: still floored.
        let t = local(1999, 12, 31, 23, 59, 59, 999_500);
        assert_eq!(
            dec(&Type::TIMESTAMP, &timestamp_bytes(t)),
            instant("2000-01-01T04:59:59.999Z")
        );
    }

    #[test]
    fn timestamptz_is_its_instant_floored_to_milliseconds() {
        let t = local(2026, 7, 29, 10, 34, 56, 789_123);
        for tz_hours in [-5, 0, 9] {
            let tz = FixedOffset::east_opt(tz_hours * 3600).unwrap();
            let cell = decode_in(&tz, &Type::TIMESTAMPTZ, Some(&timestamp_bytes(t))).unwrap();
            assert_eq!(cell, instant("2026-07-29T10:34:56.789Z"));
        }
        assert_eq!(
            dec(&Type::TIMESTAMPTZ, &(-1i64).to_be_bytes()),
            instant("1999-12-31T23:59:59.999Z")
        );
    }

    #[test]
    fn decode_reads_local_times_in_the_process_time_zone() {
        let raw = timestamp_bytes(local(2026, 7, 29, 12, 34, 56, 0));
        assert_eq!(
            decode(&Type::TIMESTAMP, Some(&raw)).unwrap(),
            decode_in(&Local, &Type::TIMESTAMP, Some(&raw)).unwrap()
        );
    }

    #[test]
    fn time_is_postgres_text() {
        let micros = |h: i64, m: i64, s: i64, us: i64| ((h * 60 + m) * 60 + s) * 1_000_000 + us;
        let cases = [
            (micros(12, 34, 56, 500_000), "12:34:56.5"),
            (0, "00:00:00"),
            (1, "00:00:00.000001"),
            (micros(23, 59, 59, 999_999), "23:59:59.999999"),
            (micros(24, 0, 0, 0), "24:00:00"),
        ];
        for (us, golden) in cases {
            assert_eq!(
                dec(&Type::TIME, &us.to_be_bytes()),
                text(golden),
                "{golden}"
            );
        }
    }

    #[test]
    fn timetz_is_postgres_text_with_the_zone_east_positive() {
        let noon = 12 * 3_600_000_000i64;
        let cases = [
            (
                timetz(noon + 500_000, -(5 * 3600 + 30 * 60)),
                "12:00:00.5+05:30",
            ),
            (timetz(noon, 0), "12:00:00+00"),
            (timetz(noon, 8 * 3600), "12:00:00-08"),
            (
                timetz(noon, -(5 * 3600 + 30 * 60 + 15)),
                "12:00:00+05:30:15",
            ),
            (timetz(noon, 3600 + 15), "12:00:00-01:00:15"),
        ];
        for (raw, golden) in cases {
            assert_eq!(dec(&Type::TIMETZ, &raw), text(golden), "{golden}");
        }
    }

    #[test]
    fn interval_is_a_postgres_interval_object() {
        let time = ((4 * 60 + 5) * 60 + 6) * 1_000_000 + 789_000;
        // pg-types on '1 year 2 mons 3 days 04:05:06.789'.
        assert_json(
            &dec(&Type::INTERVAL, &interval(time, 3, 14)),
            json!({"years": 1, "months": 2, "days": 3, "hours": 4, "minutes": 5, "seconds": 6, "milliseconds": 789}),
        );
        // '-1 years -2 mons +3 days -04:05:06.789'
        assert_json(
            &dec(&Type::INTERVAL, &interval(-time, 3, -14)),
            json!({"years": -1, "months": -2, "days": 3, "hours": -4, "minutes": -5, "seconds": -6, "milliseconds": -789}),
        );
        // '00:00:00', 'infinity' and '-infinity' parse to no fields at all.
        for raw in [
            interval(0, 0, 0),
            interval(i64::MAX, i32::MAX, i32::MAX),
            interval(i64::MIN, i32::MIN, i32::MIN),
        ] {
            assert_json(&dec(&Type::INTERVAL, &raw), json!({}));
        }
        // '-00:00:00.0005', '-1 days +00:00:00.000001', '25 years 100:00:00'
        assert_json(
            &dec(&Type::INTERVAL, &interval(-500, 0, 0)),
            json!({"milliseconds": -0.5}),
        );
        assert_json(
            &dec(&Type::INTERVAL, &interval(1, -1, 0)),
            json!({"days": -1, "milliseconds": 0.001}),
        );
        assert_json(
            &dec(&Type::INTERVAL, &interval(100 * 3_600_000_000, 0, 300)),
            json!({"years": 25, "hours": 100}),
        );
    }

    #[test]
    fn inet_and_cidr_are_postgres_text() {
        let cases = [
            (
                Type::INET,
                inet(2, 32, false, &[192, 168, 0, 1]),
                "192.168.0.1",
            ),
            (
                Type::INET,
                inet(2, 24, false, &[192, 168, 0, 0]),
                "192.168.0.0/24",
            ),
            (Type::CIDR, inet(2, 8, true, &[10, 0, 0, 0]), "10.0.0.0/8"),
            (Type::CIDR, inet(2, 32, true, &[10, 1, 2, 3]), "10.1.2.3/32"),
            (
                Type::INET,
                inet(3, 128, false, &ipv6([0, 0, 0, 0, 0, 0, 0, 1])),
                "::1",
            ),
            (Type::INET, inet(3, 128, false, &ipv6([0; 8])), "::"),
            (
                Type::INET,
                inet(3, 64, false, &ipv6([0xfe80, 0, 0, 0, 0, 0, 0, 0])),
                "fe80::/64",
            ),
            (
                Type::CIDR,
                inet(3, 32, true, &ipv6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0])),
                "2001:db8::/32",
            ),
            (
                Type::CIDR,
                inet(3, 128, true, &ipv6([0, 0, 0, 0, 0, 0, 0, 1])),
                "::1/128",
            ),
            (
                Type::INET,
                inet(3, 128, false, &ipv6([1, 0, 0, 1, 0, 0, 0, 1])),
                "1:0:0:1::1",
            ),
            (
                Type::INET,
                inet(3, 128, false, &ipv6([1, 0, 0, 1, 0, 0, 1, 1])),
                "1::1:0:0:1:1",
            ),
            (
                Type::INET,
                inet(3, 128, false, &ipv6([1, 2, 3, 4, 5, 6, 7, 0])),
                "1:2:3:4:5:6:7:0",
            ),
            (
                Type::INET,
                inet(3, 128, false, &ipv6([1, 2, 3, 4, 5, 6, 0, 0])),
                "1:2:3:4:5:6::",
            ),
            (
                Type::INET,
                inet(
                    3,
                    128,
                    false,
                    &ipv6([0, 0, 0, 0, 0, 0xffff, 0x0102, 0x0304]),
                ),
                "::ffff:1.2.3.4",
            ),
            // Postgres's own formatter, unlike RFC 5952, also writes an
            // IPv4-compatible address in dotted form.
            (
                Type::INET,
                inet(3, 128, false, &ipv6([0, 0, 0, 0, 0, 0, 0x0102, 0x0304])),
                "::1.2.3.4",
            ),
        ];
        for (ty, raw, golden) in cases {
            assert_eq!(dec(&ty, &raw), text(golden), "{golden}");
        }
    }

    #[test]
    fn macaddrs_are_lower_case_hex_pairs() {
        assert_eq!(
            dec(&Type::MACADDR, &[0x08, 0x00, 0x2b, 0x01, 0x02, 0x03]),
            text("08:00:2b:01:02:03")
        );
        assert_eq!(
            dec(
                &Type::MACADDR8,
                &[0x08, 0x00, 0x2b, 0xff, 0xfe, 0x01, 0x02, 0xab]
            ),
            text("08:00:2b:ff:fe:01:02:ab")
        );
    }

    #[test]
    fn money_is_dollars_with_thousands_separators() {
        let cases = [
            (123456, "$1,234.56"),
            (-123456, "-$1,234.56"),
            (5, "$0.05"),
            (0, "$0.00"),
            (-100, "-$1.00"),
            (100_000_000, "$1,000,000.00"),
            (i64::MIN, "-$92,233,720,368,547,758.08"),
        ];
        for (cents, golden) in cases {
            assert_eq!(
                dec(&Type::MONEY, &cents.to_be_bytes()),
                text(golden),
                "{golden}"
            );
        }
    }

    #[test]
    fn point_and_circle_are_objects() {
        let raw = [1.0f64.to_be_bytes(), 2.5f64.to_be_bytes()].concat();
        assert_json(&dec(&Type::POINT, &raw), json!({"x": 1, "y": 2.5}));
        let raw = [1.0f64, 2.0, 3.5].map(f64::to_be_bytes).concat();
        assert_json(
            &dec(&Type::CIRCLE, &raw),
            json!({"x": 1, "y": 2, "radius": 3.5}),
        );
    }

    #[test]
    fn arrays_pg_types_parses_are_nested_lists() {
        let ints = array(oid::INT4, &[(3, 1)], &[int4(1), None, int4(3)]);
        assert_eq!(
            dec(&Type::INT4_ARRAY, &ints),
            Cell::List(vec![Cell::Number(1.0), Cell::Null, Cell::Number(3.0)])
        );
        let words = array(
            oid::TEXT,
            &[(2, 1), (2, 1)],
            &[bytes("a"), bytes("b"), bytes("c"), None],
        );
        assert_eq!(
            dec(&Type::TEXT_ARRAY, &words),
            Cell::List(vec![
                Cell::List(vec![text("a"), text("b")]),
                Cell::List(vec![text("c"), Cell::Null]),
            ])
        );
        // postgres-array skips the dimension decoration of '[0:1]={1,2}'.
        let shifted = array(oid::INT4, &[(2, 0)], &[int4(1), int4(2)]);
        assert_eq!(
            dec(&Type::INT4_ARRAY, &shifted),
            Cell::List(vec![Cell::Number(1.0), Cell::Number(2.0)])
        );
        assert_eq!(
            dec(&Type::INT4_ARRAY, &array(oid::INT4, &[], &[])),
            Cell::List(vec![])
        );
    }

    #[test]
    fn array_elements_follow_pg_types_array_parsers() {
        // parseFloatArray: numeric[] elements are numbers.
        let nums = array(
            oid::NUMERIC,
            &[(4, 1)],
            &[
                Some(numeric(0, 0, 1, &[1, 5000])),
                Some(numeric(2, 0, 9, &[1, 2345, 6789, 0, 0, 1000])),
                Some(numeric(0, 0xD000, 0, &[])),
                Some(numeric(0, 0xC000, 0, &[])),
            ],
        );
        let Cell::List(items) = dec(&Type::NUMERIC_ARRAY, &nums) else {
            panic!("not a list");
        };
        assert_eq!(
            items[..3],
            [
                Cell::Number(1.5),
                Cell::Number(123456789.0),
                Cell::Number(f64::INFINITY),
            ]
        );
        assert!(matches!(items[3], Cell::Number(x) if x.is_nan()));
        // parseStringArray: money[] elements stay text.
        let money = array(
            oid::MONEY,
            &[(2, 1)],
            &[
                Some(123456i64.to_be_bytes().to_vec()),
                Some((-5i64).to_be_bytes().to_vec()),
            ],
        );
        assert_eq!(
            dec(&Type::MONEY_ARRAY, &money),
            Cell::List(vec![text("$1,234.56"), text("-$0.05")])
        );
        // parseBigIntegerArray, parseDateArray, parseIntervalArray, parseJsonArray.
        let big = array(
            oid::INT8,
            &[(1, 1)],
            &[Some(i64::MAX.to_be_bytes().to_vec())],
        );
        assert_eq!(
            dec(&Type::INT8_ARRAY, &big),
            Cell::List(vec![text("9223372036854775807")])
        );
        let dates = array(
            oid::DATE,
            &[(2, 1)],
            &[
                Some(i32::MAX.to_be_bytes().to_vec()),
                Some(date_bytes(2026, 7, 29)),
            ],
        );
        assert_eq!(
            dec(&Type::DATE_ARRAY, &dates),
            Cell::List(vec![Cell::Null, instant("2026-07-29T05:00:00Z")])
        );
        let intervals = array(oid::INTERVAL, &[(1, 1)], &[Some(interval(0, 1, 0))]);
        assert_json(
            &dec(&Type::INTERVAL_ARRAY, &intervals),
            json!([{"days": 1}]),
        );
        let docs = array(
            oid::JSONB,
            &[(1, 1)],
            &[Some(b"\x01{\"b\": 1, \"a\": [2]}".to_vec())],
        );
        assert_json(&dec(&Type::JSONB_ARRAY, &docs), json!([{"b": 1, "a": [2]}]));
    }

    #[test]
    fn other_arrays_are_postgres_array_text() {
        // pg-types has no parser for name[], so pg handed over '{a,b}'.
        let names = array(oid::NAME, &[(2, 1)], &[bytes("a"), bytes("b")]);
        assert_eq!(dec(&Type::NAME_ARRAY, &names), text("{a,b}"));
        let quoted = array(
            oid::NAME,
            &[(9, 1)],
            &[
                bytes(""),
                bytes("null"),
                bytes("a b"),
                bytes("q\"uote"),
                bytes("back\\slash"),
                bytes("{x}"),
                bytes("c,d"),
                bytes("tab\there"),
                None,
            ],
        );
        assert_eq!(
            dec(&Type::NAME_ARRAY, &quoted),
            text(r#"{"","null","a b","q\"uote","back\\slash","{x}","c,d","tab	here",NULL}"#)
        );
        let grid = array(
            oid::NAME,
            &[(2, 0), (2, 1)],
            &[bytes("a"), bytes("b"), bytes("c"), bytes("d")],
        );
        assert_eq!(
            dec(&Type::NAME_ARRAY, &grid),
            text("[0:1][1:2]={{a,b},{c,d}}")
        );
        assert_eq!(
            dec(&Type::NAME_ARRAY, &array(oid::NAME, &[], &[])),
            text("{}")
        );

        let mood = user_type(
            "mood",
            Kind::Enum(vec!["happy".to_owned(), "sad".to_owned()]),
        );
        let moods = user_type("_mood", Kind::Array(mood));
        let raw = array(16_400, &[(2, 1)], &[bytes("happy"), bytes("sad")]);
        assert_eq!(dec(&moods, &raw), text("{happy,sad}"));

        let posint = user_type("posint", Kind::Domain(Type::INT4));
        let posints = user_type("_posint", Kind::Array(posint));
        let raw = array(16_400, &[(2, 1)], &[int4(1), int4(-2)]);
        assert_eq!(dec(&posints, &raw), text("{1,-2}"));

        let mac8 = array(
            oid::MACADDR8,
            &[(1, 1)],
            &[Some(vec![1, 2, 3, 4, 5, 6, 7, 8])],
        );
        assert_eq!(
            dec(&Type::MACADDR8_ARRAY, &mac8),
            text("{01:02:03:04:05:06:07:08}")
        );
    }

    #[test]
    fn unsupported_types_are_a_placeholder() {
        let range = [2u8].to_vec();
        assert_eq!(
            dec(&Type::INT4_RANGE, &range),
            text("<unsupported type int4range>")
        );
        assert_eq!(
            dec(&Type::BIT, &[0, 0, 0, 1, 0x80]),
            text("<unsupported type bit>")
        );
        assert_eq!(
            dec(&Type::TS_VECTOR, &[0, 0, 0, 0]),
            text("<unsupported type tsvector>")
        );
        let pair = user_type(
            "pair",
            Kind::Composite(vec![Field::new("a".to_owned(), Type::INT4)]),
        );
        assert_eq!(dec(&pair, &[0, 0, 0, 0]), text("<unsupported type pair>"));
        // An array pg-types does not parse, of a type with no text form here.
        let ranges = array(Type::INT4_RANGE.oid(), &[(1, 1)], &[Some(range.clone())]);
        assert_eq!(
            dec(&Type::INT4_RANGE_ARRAY, &ranges),
            text("<unsupported type _int4range>")
        );
        // One pg-types parses keeps its shape, each element a placeholder.
        let ranges = array(Type::NUM_RANGE.oid(), &[(1, 1)], &[Some(range)]);
        assert_eq!(
            dec(&Type::NUM_RANGE_ARRAY, &ranges),
            Cell::List(vec![text("<unsupported type numrange>")])
        );
    }

    #[test]
    fn malformed_values_are_errors() {
        assert_eq!(
            dec_err(&Type::INT4, &[0, 0, 1]),
            "a binary value of 3 bytes where 4 were expected"
        );
        assert!(decode_in(&Utc, &Type::NUMERIC, Some(&[0, 1, 0, 0])).is_err());
        assert!(decode_in(&Utc, &Type::NUMERIC, Some(&numeric(0, 0x1234, 0, &[]))).is_err());
        assert!(decode_in(&Utc, &Type::NUMERIC, Some(&numeric(0, 0, 0, &[10000]))).is_err());
        assert!(decode_in(&Utc, &Type::TIME, Some(&(-1i64).to_be_bytes())).is_err());
        assert!(decode_in(&Utc, &Type::INET, Some(&inet(2, 33, false, &[1, 2, 3, 4]))).is_err());
        assert!(decode_in(&Utc, &Type::INET, Some(&inet(3, 8, false, &[1, 2, 3, 4]))).is_err());
        let short = array(oid::INT4, &[(2, 1)], &[int4(1)]);
        assert!(decode_in(&Utc, &Type::INT4_ARRAY, Some(&short)).is_err());
        let long = [array(oid::INT4, &[(1, 1)], &[int4(1)]), vec![0]].concat();
        assert!(decode_in(&Utc, &Type::INT4_ARRAY, Some(&long)).is_err());
    }
}
