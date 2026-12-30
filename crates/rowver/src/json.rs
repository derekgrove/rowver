//! Canonical JSON formatting and strict header parsing (docs/FORMAT.md §1, §8).
//! Canonical output sorts object keys, omits whitespace, encodes UTF-8, keeps integers
//! verbatim, and formats floats using their shortest round-trip digits.

use crate::{invalid, Error, Result};
use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::cell::Cell;

/// Maximum nesting depth of JSON arrays and objects, including the top-level header object.
pub(crate) const DEEPEST: usize = 64;

/// A docs/FORMAT.md §1 violation: the description and the top-level key it occurs under.
type Broken = Option<(String, Option<String>)>;

/// Parses `text` under docs/FORMAT.md §1 rules at location `at` and nesting depth `depth`.
/// Returns the serde_json error alongside any specific §1 violation recorded during parsing.
fn parsed(
    text: &[u8],
    depth: usize,
    at: At,
) -> std::result::Result<Value, (serde_json::Error, Broken)> {
    let (broken, keyed) = (Cell::new(None), Cell::new(None));
    let mut parsed = serde_json::Deserializer::from_slice(text);
    let value = Strict {
        depth,
        at,
        broken: &broken,
        text,
        keyed: &keyed,
    }
    .deserialize(&mut parsed)
    .and_then(|value| parsed.end().map(|()| value));
    value.map_err(|e| (e, broken.take()))
}

/// Parses a header's JSON strictly per docs/FORMAT.md §1, rejecting duplicate object keys,
/// the reserved `NUMBER` key, nesting deeper than 64, and negative zero integers (`-0`).
pub(crate) fn strict(text: &[u8]) -> Result<Value> {
    parsed(text, 1, At::Top).map_err(|(e, broken)| match broken {
        Some((fact, under)) => Error::Breaks {
            fact,
            under,
            line: e.line(),
            column: e.column(),
        },
        None => e.into(),
    })
}

/// Parses a tool key's JSON payload strictly per docs/FORMAT.md §1 at nesting depth 2.
pub(crate) fn strict_tool(text: &[u8], key: &str) -> Result<Value> {
    parsed(text, 2, At::Key(&At::Top, key)).map_err(|(e, broken)| match broken {
        Some((fact, _)) => invalid(format!("tool key {key} violates docs/FORMAT.md §1: {fact} (line {}, column {}): format its value per §1", e.line(), e.column())),
        None => invalid(format!("tool key {key} is not valid JSON per docs/FORMAT.md §1 ({e}): write it as a single JSON object")),
    })
}

/// Path to a value within the header, formatted only when reporting an error.
#[derive(Clone, Copy)]
enum At<'a> {
    Top,
    Key(&'a At<'a>, &'a str),
    Index(&'a At<'a>, usize),
}

impl<'a> At<'a> {
    /// Returns the top-level header key containing this path, if any.
    fn top(&self) -> Option<&'a str> {
        match *self {
            At::Top => None,
            At::Key(At::Top, key) => Some(key),
            At::Key(parent, _) | At::Index(parent, _) => parent.top(),
        }
    }

    /// Returns whether this object maps arbitrary names (such as sample or file names).
    fn names(&self) -> bool {
        matches!(
            self,
            At::Key(At::Key(At::Top, "made"), "files")
                | At::Key(
                    At::Key(At::Key(At::Key(At::Top, "made"), "files"), _),
                    "files"
                )
        )
    }
}

impl std::fmt::Display for At<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        // Quote map names and keys containing characters outside ASCII alphanumeric or `_`.
        let field = |key: &str| {
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        match self {
            At::Top => f.write_str("the header"),
            At::Key(At::Top, key) if field(key) => f.write_str(key),
            At::Key(At::Top, key) => write!(f, "[{key:?}]"),
            At::Key(parent, key) if field(key) && !parent.names() => write!(f, "{parent}.{key}"),
            At::Key(parent, key) => write!(f, "{parent}[{key:?}]"),
            At::Index(parent, index) => write!(f, "{parent}[{index}]"),
        }
    }
}

/// Deserializer state for strict §1 JSON validation at a given path and nesting depth.
#[derive(Clone, Copy)]
struct Strict<'a> {
    depth: usize,
    at: At<'a>,
    broken: &'a Cell<Broken>,
    text: &'a [u8],
    keyed: &'a Cell<Option<bool>>,
}

impl Strict<'_> {
    /// Records a §1 violation at `at` and returns the corresponding serde error.
    fn breaks<E: serde::de::Error>(self, at: At, fact: &str) -> E {
        let fact = format!("{at} {fact}");
        let error = E::custom(&fact);
        self.broken.set(Some((fact, at.top().map(str::to_owned))));
        error
    }

    /// Lazily checks whether the raw input text literally contains the reserved `NUMBER` key.
    fn keyed(self) -> bool {
        let keyed = self
            .keyed
            .get()
            .unwrap_or_else(|| writes_number_key(self.text));
        self.keyed.set(Some(keyed));
        keyed
    }

    /// Returns the child nesting depth, or an error if `self.depth` exceeds `DEEPEST`.
    fn deeper<E: serde::de::Error>(self) -> std::result::Result<usize, E> {
        if self.depth > DEEPEST {
            Err(self.breaks(
                self.at,
                &format!(
                    "is nested {} levels deep, exceeding the maximum depth of {DEEPEST}",
                    self.depth
                ),
            ))
        } else {
            Ok(self.depth + 1)
        }
    }
}

impl<'de> DeserializeSeed<'de> for Strict<'_> {
    type Value = Value;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        value: D,
    ) -> std::result::Result<Value, D::Error> {
        value.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Strict<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, value: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(value))
    }
    fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<Value, E> {
        // Only negative literals enter `visit_i64`; serde_json < 1.0.154 passes `-0` here as `0`.
        match value {
            0 => Err(self.breaks(self.at, "is written -0")),
            _ => Ok(value.into()),
        }
    }
    fn visit_u64<E>(self, value: u64) -> std::result::Result<Value, E> {
        Ok(value.into())
    }
    fn visit_f64<E>(self, value: f64) -> std::result::Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E>(self, value: &str) -> std::result::Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }
    fn visit_string<E>(self, value: String) -> std::result::Result<Value, E> {
        Ok(Value::String(value))
    }
    fn visit_unit<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Value, A::Error> {
        let depth = self.deeper()?;
        let mut out = Vec::new();
        while let Some(value) = seq.next_element_seed(Strict {
            depth,
            at: At::Index(&self.at, out.len()),
            ..self
        })? {
            out.push(value);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            // With `arbitrary_precision`, serde_json represents arbitrary-precision numbers (and
            // `-0` since 1.0.154) as a single-entry map keyed by `NUMBER`. Literal occurrences of
            // that key in the JSON input are forbidden by docs/FORMAT.md §1.
            if key == NUMBER {
                let handed = if out.is_empty() {
                    map.next_value_seed(Digits).ok()
                } else {
                    None
                };
                let digits =
                    match handed {
                        Some(Handed::Owned(digits)) => digits,
                        // serde_json passes synthetic numbers as owned strings; if a future
                        // version borrows them, fall back to scanning the input for literal keys.
                        Some(Handed::Lent(digits)) if !self.keyed() => digits,
                        _ => return Err(self.breaks(
                            At::Key(&self.at, &key),
                            "is reserved for JSON numeric representation and cannot be used as a header key",
                        )),
                    };
                if digits == "-0" {
                    return Err(self.breaks(self.at, "is written -0"));
                }
                return digits.parse().map(Value::Number).map_err(A::Error::custom);
            }
            let depth = self.deeper()?;
            if out.contains_key(&key) {
                return Err(self.breaks(At::Key(&self.at, &key), "is a duplicate key"));
            }
            let value = map.next_value_seed(Strict {
                depth,
                at: At::Key(&self.at, &key),
                ..self
            })?;
            out.insert(key, value);
        }
        if out.is_empty() {
            self.deeper()?;
        }
        Ok(Value::Object(out))
    }
}

/// Internal serde_json key for arbitrary-precision numbers; forbidden in headers (docs/FORMAT.md §1).
pub(crate) const NUMBER: &str = "$serde_json::private::Number";

/// Distinguishes owned digits emitted by serde_json from borrowed string values in input JSON.
enum Handed {
    Owned(String),
    Lent(String),
}

/// Seed that captures string values under `NUMBER` while preserving owned vs. borrowed provenance.
struct Digits;

impl<'de> DeserializeSeed<'de> for Digits {
    type Value = Handed;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        value: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        value.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Digits {
    type Value = Handed;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a number's digits")
    }
    fn visit_string<E>(self, digits: String) -> std::result::Result<Self::Value, E> {
        Ok(Handed::Owned(digits))
    }
    fn visit_str<E>(self, text: &str) -> std::result::Result<Self::Value, E> {
        Ok(Handed::Lent(text.to_owned()))
    }
}

/// Byte ranges of a top-level JSON object member: quoted key, value, and trailing comma if any.
pub(crate) struct Member {
    pub name: std::ops::Range<usize>,
    pub value: std::ops::Range<usize>,
    pub comma: Option<usize>,
}

/// Scans top-level members of a JSON object without parsing values, returning `None` if malformed.
pub(crate) fn members(text: &[u8]) -> Option<Vec<Member>> {
    let blank = |mut at: usize| {
        while text
            .get(at)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            at += 1;
        }
        at
    };
    let mut at = blank(0);
    (text.get(at) == Some(&b'{')).then_some(())?;
    at = blank(at + 1);
    let mut out = Vec::new();
    if text.get(at) == Some(&b'}') {
        return (blank(at + 1) == text.len()).then_some(out);
    }
    loop {
        let name = at..string_end(text, at)?;
        at = blank(name.end);
        (text.get(at) == Some(&b':')).then_some(())?;
        let start = blank(at + 1);
        let value = start..value_end(text, start)?;
        at = blank(value.end);
        let more = match text.get(at)? {
            b',' => true,
            b'}' => false,
            _ => return None,
        };
        out.push(Member {
            name,
            value,
            comma: more.then_some(at),
        });
        at = blank(at + 1);
        if !more {
            return (at == text.len()).then_some(out);
        }
    }
}

/// Decodes a quoted JSON member name, falling back to lossy UTF-8 of the raw inner bytes.
pub(crate) fn name(text: &[u8]) -> String {
    serde_json::from_slice(text).unwrap_or_else(|_| {
        String::from_utf8_lossy(
            text.get(1..text.len().saturating_sub(1))
                .unwrap_or_default(),
        )
        .into_owned()
    })
}

/// Returns whether raw JSON `text` literally contains an object key equal to `NUMBER` (even escaped).
fn writes_number_key(text: &[u8]) -> bool {
    let mut at = 0;
    while let Some(open) = text[at..].iter().position(|&b| b == b'"').map(|i| at + i) {
        let Some(end) = string_end(text, open) else {
            return false;
        };
        let colon = text[end..]
            .iter()
            .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            == Some(&b':');
        if colon && name(&text[open..end]) == NUMBER {
            return true;
        }
        at = end;
    }
    false
}

/// Returns the byte offset immediately after the closing quote of the JSON string starting at `at`.
fn string_end(text: &[u8], at: usize) -> Option<usize> {
    (text.get(at) == Some(&b'"')).then_some(())?;
    let mut at = at + 1;
    loop {
        match text.get(at)? {
            b'\\' => at += 2,
            b'"' => return Some(at + 1),
            _ => at += 1,
        }
    }
}

/// Returns the byte offset immediately after the JSON value starting at `at`.
fn value_end(text: &[u8], at: usize) -> Option<usize> {
    match text.get(at)? {
        b'"' => string_end(text, at),
        b'[' | b'{' => {
            let (mut depth, mut at) = (0_usize, at);
            loop {
                match text.get(at)? {
                    b'"' => at = string_end(text, at)? - 1,
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(at + 1);
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
        }
        _ => {
            let end = at
                + text[at..]
                    .iter()
                    .position(|b| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'))
                    .unwrap_or(text.len() - at);
            (end > at).then_some(end)
        }
    }
}

/// Formats a JSON value in canonical form.
pub(crate) fn canonical(value: &Value) -> Result<String> {
    let mut out = String::new();
    write(value, &mut out)?;
    Ok(out)
}

/// Formats an iterator of object members in canonical form with keys sorted.
pub(crate) fn canonical_object<'a>(
    members: impl Iterator<Item = (&'a String, &'a Value)>,
) -> Result<String> {
    let mut out = String::new();
    write_object(members, &mut out)?;
    Ok(out)
}

/// Appends the canonical JSON representation of `value` to `out`.
fn write(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::String(value) => out.push_str(&serde_json::to_string(value)?),
        Value::Number(number) => out.push_str(&self::number(number)?),
        Value::Array(values) => {
            out.push('[');
            for (index, member) in values.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write(member, out)?;
            }
            out.push(']');
        }
        Value::Object(members) => write_object(members.iter(), out)?,
    }
    Ok(())
}

/// Appends a JSON object with sorted keys to `out`.
fn write_object<'a>(
    members: impl Iterator<Item = (&'a String, &'a Value)>,
    out: &mut String,
) -> Result<()> {
    let mut members: Vec<_> = members.collect();
    members.sort_unstable_by_key(|(key, _)| *key);
    out.push('{');
    for (index, (key, value)) in members.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key)?);
        out.push(':');
        write(value, out)?;
    }
    out.push('}');
    Ok(())
}

/// Returns whether a JSON number is written as an integer (no decimal point or exponent).
pub(crate) fn whole(number: &Number) -> bool {
    whole_text(&number.to_string())
}

/// Returns whether a numeric string has no decimal point or exponent.
fn whole_text(text: &str) -> bool {
    !text.contains(['.', 'e', 'E'])
}

/// Extracts an integer JSON value in the range `0..=u64::MAX`.
pub(crate) fn natural(value: &Value) -> Option<u64> {
    let text = value.as_number()?.to_string();
    u64::try_from(text.parse::<i128>().ok().filter(|_| whole_text(&text))?).ok()
}

/// Formats a JSON number canonically: integers verbatim, floats in shortest round-trip form.
fn number(number: &serde_json::Number) -> Result<String> {
    let text = number.to_string();
    if !whole_text(&text) {
        let value = number.as_f64().filter(|value| value.is_finite()).ok_or_else(|| {
            invalid(format!("the number {text} is past the largest double, and a checksum is taken of JSON whose numbers with a fraction or an exponent are doubles (docs/FORMAT.md §8): write a number a double holds"))
        })?;
        return Ok(float(value));
    }
    Ok(text)
}

/// Formats a finite `f64` using its shortest round-trip decimal representation: fixed-point in
/// `[1e-4, 1e16)` and `d.ddde±XX` otherwise, appending `.0` for integer values (`0.0` for zero).
pub(crate) fn float(value: f64) -> String {
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value == 0.0 {
        return format!("{sign}0.0");
    }
    let mut formatter = zmij::Buffer::new();
    let text = formatter.format_finite(value.abs());
    let (mantissa, exponent) = text
        .split_once('e')
        .map_or((text, 0_i32), |(mantissa, exponent)| {
            (mantissa, exponent.parse().unwrap())
        });
    let point = mantissa.find('.').unwrap_or(mantissa.len()) as i32 + exponent;
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let first = digits.find(|character| character != '0').unwrap();
    let scientific = point - first as i32 - 1;
    let digits = digits[first..].trim_end_matches('0');
    if !(-4..16).contains(&scientific) {
        let tail = if digits.len() == 1 {
            String::new()
        } else {
            format!(".{}", &digits[1..])
        };
        return format!("{sign}{}{tail}e{scientific:+03}", &digits[..1]);
    }
    let position = scientific + 1;
    if position <= 0 {
        return format!("{sign}0.{}{}", "0".repeat((-position) as usize), digits);
    }
    let position = position as usize;
    if position >= digits.len() {
        return format!("{sign}{digits}{}.0", "0".repeat(position - digits.len()));
    }
    format!("{sign}{}.{}", &digits[..position], &digits[position..])
}

#[cfg(test)]
mod tests {
    use super::*;

    // FORMAT 1
    #[test]
    fn a_whole_number_written_minus_zero_is_refused_wherever_it_is() {
        let refused = |text: &str| strict(text.as_bytes()).unwrap_err().to_string();
        assert_eq!(refused("-0"), "header violates docs/FORMAT.md §1: the header is written -0 (line 1, column 2); re-press the study with rvr so the file conforms to the format");
        assert!(
            refused(r#"{"data": {"files": [{"rows": 1}, {"rows": -0}]}}"#)
                .contains(": data.files[1].rows is written -0 (")
        );
        assert!(refused(r#"{"tool": {"x": [1, -0]}}"#).contains(": tool.x[1] is written -0 ("));
        // -0.0 and -0e0 are floats, and allowed; so is a negative whole number.
        for text in ["-0.0", "-0e0", "-1", "0", r#"{"a": [-0.0, -0e0]}"#] {
            assert!(strict(text.as_bytes()).is_ok(), "{text}");
        }
    }

    // FORMAT 1
    #[test]
    fn the_key_serde_json_hands_a_number_over_under_is_refused_and_every_number_read() {
        let refused = |text: &str| strict(text.as_bytes()).unwrap_err().to_string();
        let marker = r#"["$serde_json::private::Number"] is reserved for JSON numeric representation and cannot be used as a header key ("#;
        for text in [
            r#"{"t": {"$serde_json::private::Number": "12"}}"#,
            r#"{"t": {"\u0024serde_json::private::Number": "1\u0032"}}"#,
            r#"{"t": {"a": 1, "$serde_json::private::Number": "12"}}"#,
            r#"{"t": {"$serde_json::private::Number": 12}}"#,
            r#"{"t": {"$serde_json::private::Number": {"a": [1]}}}"#,
        ] {
            assert!(
                refused(text).contains(&format!(": t{marker}")),
                "{text}: {}",
                refused(text)
            );
        }
        assert!(strict_tool(
            br#"{"note": {"$serde_json::private::Number": "12"}}"#,
            "app"
        )
        .unwrap_err()
        .to_string()
        .contains(&format!("app.note{marker}")));
        // A number no u64 or i64 holds is read as written, wherever it is.
        let read =
            strict(br#"{"t": [18446744073709551616, -9223372036854775809, 1e400, 0.1]}"#).unwrap();
        assert_eq!(
            read["t"].to_string(),
            "[18446744073709551616,-9223372036854775809,1e+400,0.1]"
        );
        // Were serde_json to lend its own digits, the text alone would tell them from the key written.
        for (text, keyed) in [
            (r#"{"$serde_json::private::Number": 1}"#, true),
            (r#"{"a": {"\u0024serde_json::private::Number" : 1}}"#, true),
            (r#"{"a": "$serde_json::private::Number"}"#, false),
            (r#"{"a": "\"$serde_json::private::Number\": 1"}"#, false),
            ("[1.5, 1e400]", false),
        ] {
            assert_eq!(writes_number_key(text.as_bytes()), keyed, "{text}");
        }
    }

    // FORMAT 1
    #[test]
    fn a_refusal_names_a_sample_a_file_and_a_key_not_of_plain_letters_quoted() {
        let refused = |text: &str| strict(text.as_bytes()).unwrap_err().to_string();
        let at = |text: &str| {
            refused(text)
                .split_once(": ")
                .unwrap()
                .1
                .split_once(" (line")
                .unwrap()
                .0
                .to_owned()
        };
        assert_eq!(
            at(r#"{"made": {"files": {"A": {"files": {"./f.root": {"stop": -0}}}}}}"#),
            r#"made.files["A"].files["./f.root"].stop is written -0"#
        );
        assert_eq!(
            at(r#"{"made": {"files": {"A": {"metadata": {"big": -0}}}}}"#),
            r#"made.files["A"].metadata.big is written -0"#
        );
        assert_eq!(
            at(r#"{"tool.x": {"a.b": [1, -0]}}"#),
            r#"["tool.x"]["a.b"][1] is written -0"#
        );
        assert_eq!(
            at(r#"{"t": {"a\"b": 1, "a\"b": 2}}"#),
            r#"t["a\"b"] is a duplicate key"#
        );
    }

    // FORMAT 1
    #[test]
    fn a_header_breaking_a_rule_of_section_1_is_a_writer_s_mistake_not_damage() {
        let said = |text: &str| strict(text.as_bytes()).unwrap_err().to_string();
        let deep = format!("{}{}", "[".repeat(DEEPEST + 1), "]".repeat(DEEPEST + 1));
        for text in ["-0", r#"{"a": 1, "a": 2}"#, &deep] {
            let said = said(text);
            assert!(
                said.starts_with("header violates docs/FORMAT.md §1: "),
                "{said}"
            );
        }
        assert!(
            said(r#"{"a": 1, "a": 2}"#)
                .ends_with("; inspect or drop the tool key with `rvr tool <file>`"),
            "{}",
            said(r#"{"a": 1, "a": 2}"#)
        );
        assert!(
            said("-0")
                .ends_with("; re-press the study with rvr so the file conforms to the format"),
            "{}",
            said("-0")
        );
        assert!(
            said(&deep).contains(
                " is nested 65 levels deep, exceeding the maximum depth of 64 (line 1, column 66)"
            ),
            "{}",
            said(&deep)
        );
        // Only Strict's own refusals break §1; text that does not parse is not JSON.
        for text in [
            r#"{"a": "#,
            "{\"a\": 1} x",
            "[1,]",
            "\u{feff}{}",
            r#"{"a": "\ud800"}"#,
        ] {
            assert!(
                said(text).starts_with("header is not valid JSON per docs/FORMAT.md §1 ("),
                "{}",
                said(text)
            );
        }
    }

    // FORMAT 1
    #[test]
    fn each_refusal_of_a_header_names_its_file() {
        let about = |text: &str| {
            crate::about(
                std::path::Path::new("f.rvr"),
                strict(text.as_bytes()).unwrap_err(),
            )
            .to_string()
        };
        assert!(
            about("-0").starts_with("f.rvr: header violates docs/FORMAT.md §1: "),
            "{}",
            about("-0")
        );
        assert!(
            about("[1,]").starts_with("f.rvr: header is not valid JSON per docs/FORMAT.md §1 ("),
            "{}",
            about("[1,]")
        );
    }

    // FORMAT 1
    #[test]
    fn a_header_rowver_was_about_to_write_that_breaks_section_1_says_what_put_it_there() {
        let deep = (0..DEEPEST).fold(serde_json::json!(1), |inner, _| serde_json::json!([inner]));
        // The header is checked before any array is read: any file stands in for the one being written.
        let file =
            || std::sync::Arc::new(std::fs::File::open(std::env::current_exe().unwrap()).unwrap());
        let said = |header: Value| {
            crate::rvr::Reader::laid(std::path::Path::new("x.rvr"), file(), 0, header)
                .err()
                .unwrap()
                .to_string()
        };
        let tool = said(serde_json::json!({"rowver": 15, "deep-tool": {"x": deep}}));
        assert!(
            tool.starts_with("new header violates docs/FORMAT.md §1: [\"deep-tool\"].x"),
            "{tool}"
        );
        assert!(tool.ends_with(" is nested 65 levels deep, exceeding the maximum depth of 64, under tool key \"deep-tool\": update that tool key's data to conform to §1"), "{tool}");
        let made = said(serde_json::json!({"rowver": 15, "made": {"x": deep}}));
        assert!(
            made.ends_with(": update the header data to conform to §1"),
            "{made}"
        );
    }
}
