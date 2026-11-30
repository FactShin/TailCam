//! Input coercion with the rules the Python models apply.
//!
//! The wire contracts are pydantic models in "lax" mode, and what that mode
//! accepts is part of the protocol between nodes: `"12"` where an integer is
//! expected, `1` for a boolean, a UUID written without hyphens. A peer still
//! running Python, or a database written by one, may hand this node any of
//! those forms. Every helper here answers one question, "would the Python
//! model take this value, and as what?", and nothing else.

use serde_json::{Map, Value};

/// Why a value was refused. Kept for the log; never sent to a client, because
/// the input may contain private paths and transfer metadata.
pub(crate) type Check<T> = std::result::Result<T, String>;

// -- UUIDs ---------------------------------------------------------------------

/// `str(uuid.UUID(text))`: the canonical lower-case hyphenated form, or `None`
/// where Python raises `ValueError`.
///
/// Python's parser is forgiving in ways a strict one is not: it drops `urn:`
/// and `uuid:` wherever they appear, strips braces from both ends, removes
/// every hyphen, and hands the remaining 32 characters to `int(..., 16)`,
/// which in turn accepts surrounding whitespace, a `+` sign, a `0x` prefix and
/// single underscores between digits. Ids are compared as strings throughout
/// the catalog, so two spellings of one id must normalise to the same text
/// here exactly as they do there.
pub fn py_uuid(text: &str) -> Option<String> {
    let cleaned = text.replace("urn:", "").replace("uuid:", "");
    let cleaned = cleaned.trim_matches(|c| c == '{' || c == '}').replace('-', "");
    if cleaned.chars().count() != 32 {
        return None;
    }
    let value = py_int_base16(&cleaned)?;
    Some(uuid::Uuid::from_u128(value).hyphenated().to_string())
}

fn py_isspace(c: char) -> bool {
    // `str.isspace` also counts the four ASCII separator controls.
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `int(text, 16)` for a non-negative value that fits 128 bits.
fn py_int_base16(text: &str) -> Option<u128> {
    let text = text.trim_matches(py_isspace);
    // A leading minus cannot reach this point: hyphens were removed above.
    let text = text.strip_prefix('+').unwrap_or(text);
    let (digits, prefixed) = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    // One underscore may follow the prefix and separate digits; never two in
    // a row, never at the end, and never first without a prefix.
    let digits = if prefixed { digits.strip_prefix('_').unwrap_or(digits) } else { digits };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') {
        return None;
    }
    let mut value: u128 = 0;
    let mut previous_underscore = false;
    for c in digits.chars() {
        if c == '_' {
            if previous_underscore {
                return None;
            }
            previous_underscore = true;
            continue;
        }
        previous_underscore = false;
        value = value.checked_mul(16)?.checked_add(u128::from(c.to_digit(16)?))?;
    }
    Some(value)
}

/// A UUID as pydantic's own `UUID` type reads one (request bodies and path
/// parameters declared `UUID`): hyphenated, plain hex, braced or `urn:uuid:`.
/// The error text is the parser's, which pydantic quotes in its message.
pub fn strict_uuid(text: &str) -> std::result::Result<String, String> {
    uuid::Uuid::parse_str(text).map(|id| id.hyphenated().to_string()).map_err(|err| err.to_string())
}

// -- scalars ---------------------------------------------------------------------

/// Digits with single underscores between them, as Python and pydantic allow.
fn digits_without_underscores(text: &str) -> Option<String> {
    if text.is_empty() || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    cleaned.bytes().all(|b| b.is_ascii_digit()).then_some(cleaned)
}

fn int_from_str(text: &str) -> Option<i128> {
    let text = text.trim();
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    // "12.0" is an integer to pydantic; "12." and "12.5" are not.
    let whole = match unsigned.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
        Some(_) => return None,
        None => unsigned,
    };
    let value: i128 = digits_without_underscores(whole)?.parse().ok()?;
    Some(if negative { -value } else { value })
}

/// An integer field. JSON booleans count as 0 and 1, a float must be whole
/// and within the 64-bit range, a string must spell an integer.
pub(crate) fn int(value: &Value) -> Check<i128> {
    match value {
        Value::Bool(flag) => Ok(i128::from(*flag)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Ok(i128::from(int));
            }
            if let Some(int) = number.as_u64() {
                return Ok(i128::from(int));
            }
            match number.as_f64() {
                Some(float) if float.is_finite() && float.fract() != 0.0 => {
                    Err("a number with a fractional part is not an integer".to_string())
                }
                Some(float) if float > i64::MIN as f64 && float < i64::MAX as f64 => {
                    Ok(float as i128)
                }
                _ => Err("number is too large to be an integer".to_string()),
            }
        }
        Value::String(text) => {
            int_from_str(text).ok_or_else(|| "string is not an integer".to_string())
        }
        _ => Err("expected an integer".to_string()),
    }
}

/// An integer field with inclusive bounds (`Field(ge=..., le=...)`).
pub(crate) fn int_between(value: &Value, min: i128, max: i128) -> Check<i128> {
    let parsed = int(value)?;
    if parsed < min || parsed > max {
        return Err(format!("integer must be between {min} and {max}"));
    }
    Ok(parsed)
}

fn float_from_str(text: &str) -> Option<f64> {
    let text = text.trim();
    if !text.contains('_') {
        return text.parse().ok();
    }
    // An underscore is only valid between two digits.
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'_' {
            let digit_before = index > 0 && bytes[index - 1].is_ascii_digit();
            let digit_after = bytes.get(index + 1).is_some_and(u8::is_ascii_digit);
            if !digit_before || !digit_after {
                return None;
            }
        }
    }
    text.replace('_', "").parse().ok()
}

/// A float field. Every float in these contracts is a timestamp, so
/// non-finite values are refused throughout.
pub(crate) fn float(value: &Value) -> Check<f64> {
    let parsed = match value {
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Number(number) => {
            number.as_f64().ok_or_else(|| "number is not representable".to_string())?
        }
        Value::String(text) => {
            float_from_str(text).ok_or_else(|| "string is not a number".to_string())?
        }
        _ => return Err("expected a number".to_string()),
    };
    if parsed.is_finite() {
        Ok(parsed)
    } else {
        Err("number must be finite".to_string())
    }
}

pub(crate) fn boolean(value: &Value) -> Check<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err("number is not a boolean".to_string()),
        },
        // No trimming: " true" is refused.
        Value::String(text) => match text.to_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            _ => Err("string is not a boolean".to_string()),
        },
        _ => Err("expected a boolean".to_string()),
    }
}

/// A string field. Numbers are never turned into strings.
pub(crate) fn string(value: &Value) -> Check<&str> {
    value.as_str().ok_or_else(|| "expected a string".to_string())
}

/// A string no longer than `max` characters (code points, as Python counts).
pub(crate) fn string_max(value: &Value, max: usize) -> Check<&str> {
    let text = string(value)?;
    if text.chars().count() > max {
        return Err(format!("string is longer than {max} characters"));
    }
    Ok(text)
}

/// A string field holding a UUID, normalised as the Python validator does.
pub(crate) fn uuid_string(value: &Value) -> Check<String> {
    py_uuid(string(value)?).ok_or_else(|| "badly formed hexadecimal UUID string".to_string())
}

// -- objects ---------------------------------------------------------------------

/// The fields of a model: a JSON object with no key outside `known`
/// (`extra="forbid"`).
pub(crate) struct Fields<'a> {
    map: &'a Map<String, Value>,
}

impl<'a> Fields<'a> {
    pub(crate) fn new(value: &'a Value, known: &[&str]) -> Check<Self> {
        let map = value.as_object().ok_or_else(|| "expected an object".to_string())?;
        if map.keys().any(|key| !known.contains(&key.as_str())) {
            // The key is the sender's; do not repeat it.
            return Err("unknown field".to_string());
        }
        Ok(Self { map })
    }

    /// A field with a default: absent gives `None`, anything present (null
    /// included) is validated.
    pub(crate) fn get(&self, name: &str) -> Option<&'a Value> {
        self.map.get(name)
    }

    /// A field with no default.
    pub(crate) fn required(&self, name: &'static str) -> Check<&'a Value> {
        self.map.get(name).ok_or_else(|| format!("{name} is required"))
    }

    /// A field declared `T | None = None`: absent and null both give `None`.
    pub(crate) fn nullable(&self, name: &str) -> Option<&'a Value> {
        self.map.get(name).filter(|value| !value.is_null())
    }

    /// Apply `parse` to a field that has a default.
    pub(crate) fn or<T>(
        &self,
        name: &'static str,
        default: T,
        parse: impl FnOnce(&'a Value) -> Check<T>,
    ) -> Check<T> {
        match self.get(name) {
            Some(value) => parse(value).map_err(|why| format!("{name}: {why}")),
            None => Ok(default),
        }
    }

    /// Apply `parse` to a field without a default.
    pub(crate) fn need<T>(
        &self,
        name: &'static str,
        parse: impl FnOnce(&'a Value) -> Check<T>,
    ) -> Check<T> {
        parse(self.required(name)?).map_err(|why| format!("{name}: {why}"))
    }

    /// Apply `parse` to an optional (`T | None = None`) field.
    pub(crate) fn opt<T>(
        &self,
        name: &'static str,
        parse: impl FnOnce(&'a Value) -> Check<T>,
    ) -> Check<Option<T>> {
        match self.nullable(name) {
            Some(value) => parse(value).map(Some).map_err(|why| format!("{name}: {why}")),
            None => Ok(None),
        }
    }
}

// -- Python's view of JSON values ------------------------------------------------

/// `repr(float)`: shortest digits that round-trip, fixed notation between
/// 1e-4 and 1e16, otherwise an exponent of at least two digits.
pub fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    // Rust's exponent format already yields the shortest round-trip digits.
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    // `decimal_point` is where the point sits relative to the digit string.
    let decimal_point = exponent + 1;
    if decimal_point <= -4 || decimal_point > 16 {
        let mut out = format!("{sign}{}", &digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        out.push_str(&format!("e{exponent_sign}{:02}", exponent.abs()));
        return out;
    }
    if decimal_point <= 0 {
        return format!("{sign}0.{}{digits}", "0".repeat(decimal_point.unsigned_abs() as usize));
    }
    let point = decimal_point as usize;
    if digits.len() <= point {
        format!("{sign}{digits}{}.0", "0".repeat(point - digits.len()))
    } else {
        format!("{sign}{}.{}", &digits[..point], &digits[point..])
    }
}

fn py_string_len(text: &str) -> usize {
    // `ensure_ascii`: everything outside space..~ is escaped.
    2 + text
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            ' '..='~' => 1,
            c if (c as u32) > 0xffff => 12,
            _ => 6,
        })
        .sum::<usize>()
}

/// `len(json.dumps(value).encode())` with Python's default separators and
/// ASCII escaping. The metadata size limit is defined by that length, so a
/// document one byte under the limit on a Python node is under it here too.
pub(crate) fn py_json_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(number) => {
            if number.is_f64() {
                py_float_repr(number.as_f64().unwrap_or(0.0)).len()
            } else {
                number.to_string().len()
            }
        }
        Value::String(text) => py_string_len(text),
        Value::Array(items) => {
            2 + items.iter().map(py_json_len).sum::<usize>() + 2 * items.len().saturating_sub(1)
        }
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(key, item)| py_string_len(key) + 2 + py_json_len(item))
                .sum::<usize>()
                + 2 * map.len().saturating_sub(1)
        }
    }
}

fn number_eq(a: &serde_json::Number, b: &serde_json::Number) -> bool {
    let integer =
        |n: &serde_json::Number| n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from));
    match (integer(a), integer(b)) {
        (Some(x), Some(y)) => x == y,
        (Some(int), None) | (None, Some(int)) => {
            // An integer equals a float only when the float is that integer
            // exactly, as in Python.
            let float = if integer(a).is_some() { b.as_f64() } else { a.as_f64() };
            float.is_some_and(|float| {
                float.fract() == 0.0 && float.abs() < 1.7e38 && float as i128 == int
            })
        }
        (None, None) => a.as_f64() == b.as_f64(),
    }
}

/// `a == b` as Python compares two decoded JSON documents: `1 == 1.0`,
/// `True == 1`, and object key order does not matter. Retried transfers are
/// matched on metadata with this rule, so the same retry is recognised
/// whichever implementation received it.
pub(crate) fn py_eq(a: &Value, b: &Value) -> bool {
    fn as_number(value: &Value) -> Option<serde_json::Number> {
        match value {
            Value::Number(number) => Some(number.clone()),
            Value::Bool(flag) => Some(serde_json::Number::from(u8::from(*flag))),
            _ => None,
        }
    }
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| py_eq(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(key, value)| y.get(key).is_some_and(|other| py_eq(value, other)))
        }
        _ => match (as_number(a), as_number(b)) {
            (Some(x), Some(y)) => number_eq(&x, &y),
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uuids_normalise_as_python_normalises_them() {
        let canonical = "3fd954c3-536f-4088-be66-55e81216f16b";
        for spelling in [
            canonical,
            "3FD954C3-536F-4088-BE66-55E81216F16B",
            "3fd954c3536f4088be6655e81216f16b",
            "{3fd954c3-536f-4088-be66-55e81216f16b}",
            "urn:uuid:3fd954c3-536f-4088-be66-55e81216f16b",
        ] {
            assert_eq!(py_uuid(spelling).as_deref(), Some(canonical), "{spelling}");
        }
        // Forms only Python's `int(..., 16)` would accept, all 32 characters.
        assert_eq!(
            py_uuid(&format!("0x{}", "a".repeat(30))).as_deref(),
            Some("00aaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        );
        assert_eq!(
            py_uuid(&format!("{}_{}", "a".repeat(15), "b".repeat(16))).as_deref(),
            Some("0aaaaaaa-aaaa-aaaa-bbbb-bbbbbbbbbbbb")
        );
        assert_eq!(
            py_uuid(&format!("+{}", "a".repeat(31))).as_deref(),
            Some("0aaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        );
        assert_eq!(
            py_uuid(" 3fd954c3536f4088be6655e81216f16").as_deref(),
            Some("03fd954c-3536-f408-8be6-655e81216f16")
        );
        for bad in ["", "nope", "3fd954c3", &format!("-{}", "0".repeat(31)), &"g".repeat(32)] {
            assert_eq!(py_uuid(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_strict_parser_rejects_what_only_python_accepts() {
        assert!(strict_uuid("3FD954C3-536F-4088-BE66-55E81216F16B").is_ok());
        assert!(strict_uuid("{3fd954c3-536f-4088-be66-55e81216f16b}").is_ok());
        assert!(strict_uuid(&format!("0x{}", "a".repeat(30))).is_err());
        assert!(strict_uuid("not-a-uuid").is_err());
    }

    #[test]
    fn integers_follow_the_lax_rules() {
        // Each row was checked against pydantic 2.14.
        for (input, expected) in [
            (json!("12"), Some(12)),
            (json!(" 12 "), Some(12)),
            (json!("+12"), Some(12)),
            (json!("-5"), Some(-5)),
            (json!("1_000"), Some(1000)),
            (json!("0012"), Some(12)),
            (json!("12.0"), Some(12)),
            (json!("1_0.0"), Some(10)),
            (json!("7\u{a0}"), Some(7)),
            (json!(true), Some(1)),
            (json!(12.0), Some(12)),
            (json!(1e3), Some(1000)),
            (json!(9223372036854775808u64), Some(9223372036854775808)),
            (json!("12."), None),
            (json!(".0"), None),
            (json!("1__0"), None),
            (json!("_1"), None),
            (json!("1_"), None),
            (json!("- 5"), None),
            (json!("12.5"), None),
            (json!("12.0_0"), None),
            (json!("0x10"), None),
            (json!("1e3"), None),
            (json!(""), None),
            (json!("\u{ff11}\u{ff12}"), None),
            (json!(12.5), None),
            (json!(1e30), None),
            (json!(null), None),
            (json!([1]), None),
        ] {
            assert_eq!(int(&input).ok(), expected, "{input}");
        }
        assert!(int_between(&json!(-1), 0, 10).is_err());
        assert!(int_between(&json!(11), 0, 10).is_err());
        assert_eq!(int_between(&json!("10"), 0, 10), Ok(10));
    }

    #[test]
    fn floats_and_booleans_follow_the_lax_rules() {
        for (input, expected) in [
            (json!(1.5), Some(1.5)),
            (json!(5), Some(5.0)),
            (json!(true), Some(1.0)),
            (json!(" 1.5 "), Some(1.5)),
            (json!("1e3"), Some(1000.0)),
            (json!("1_000.5"), Some(1000.5)),
            (json!(".5"), Some(0.5)),
            (json!("5."), Some(5.0)),
            (json!("inf"), None),
            (json!("NaN"), None),
            (json!("1e400"), None),
            (json!("0x10"), None),
            (json!("1__0"), None),
            (json!("_1"), None),
            (json!(""), None),
            (json!(null), None),
        ] {
            assert_eq!(float(&input).ok(), expected, "{input}");
        }
        for (input, expected) in [
            (json!(true), Some(true)),
            (json!(0), Some(false)),
            (json!(1.0), Some(true)),
            (json!("yes"), Some(true)),
            (json!("OFF"), Some(false)),
            (json!("y"), Some(true)),
            (json!(" true"), None),
            (json!("TRUE "), None),
            (json!(2), None),
            (json!(0.5), None),
            (json!(""), None),
            (json!(null), None),
        ] {
            assert_eq!(boolean(&input).ok(), expected, "{input}");
        }
        assert!(string(&json!(5)).is_err());
        assert!(string_max(&json!("\u{1F600}".repeat(256)), 256).is_ok());
        assert!(string_max(&json!("é".repeat(257)), 256).is_err());
    }

    #[test]
    fn float_repr_matches_python() {
        for (value, expected) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (1.5, "1.5"),
            (123456.789, "123456.789"),
            (1e15, "1000000000000000.0"),
            (9999999999999998.0, "9999999999999998.0"),
            (1e16, "1e+16"),
            (1.2e16, "1.2e+16"),
            (1e22, "1e+22"),
            (1.5e300, "1.5e+300"),
            (0.0001, "0.0001"),
            (0.00012, "0.00012"),
            (1e-5, "1e-05"),
            (1.5e-5, "1.5e-05"),
            (1.234e-7, "1.234e-07"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (1790000000.1234567, "1790000000.1234567"),
            (0.30000000000000004, "0.30000000000000004"),
            (-1.5e-7, "-1.5e-07"),
        ] {
            assert_eq!(py_float_repr(value), expected);
        }
    }

    #[test]
    fn json_length_is_pythons_default_dump() {
        // len(json.dumps(value).encode()) for each.
        assert_eq!(py_json_len(&json!({})), 2);
        assert_eq!(py_json_len(&json!({"a": 1, "b": [1, 2, null]})), 27);
        assert_eq!(py_json_len(&json!({"k": "é"})), 15);
        assert_eq!(py_json_len(&json!("\u{1F600}")), 14);
        assert_eq!(py_json_len(&json!("a\"b\\c\n\u{1}\u{7f}")), 23);
        assert_eq!(py_json_len(&json!([1.0, 1e16, true, false])), 25);
    }

    #[test]
    fn python_equality_ignores_number_type_and_key_order() {
        assert!(py_eq(&json!({"a": 1, "b": [true, 2.0]}), &json!({"b": [1, 2], "a": 1.0})));
        assert!(!py_eq(&json!({"a": 1}), &json!({"a": 1.5})));
        assert!(!py_eq(&json!({"a": 1}), &json!({"a": "1"})));
        assert!(!py_eq(&json!({"a": 1}), &json!({"a": 1, "b": null})));
        assert!(!py_eq(&json!(null), &json!(0)));
        assert!(py_eq(&json!(18446744073709551615u64), &json!(18446744073709551615u64)));
    }
}
