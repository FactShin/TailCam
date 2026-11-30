//! The handful of Python value rules the tool layer depends on.
//!
//! Tool arguments and API responses are free-form JSON, and the Python tools
//! lean on the language to read them: `x or default`, `str(x)` inside a
//! summary line, `int(x)` on an argument, `==` between an integer and a float.
//! What an agent sees (summary text, which branch ran) follows from those
//! rules, so they are written down here once instead of being approximated at
//! every call site.

use serde_json::{Map, Number, Value};
use tailcam_core::pyjson::float_repr;

pub(crate) static NULL: Value = Value::Null;

/// `bool(value)`.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `a or b`.
pub(crate) fn or<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if truthy(a) {
        a
    } else {
        b
    }
}

fn number_text(number: &Number) -> String {
    match (number.as_i64(), number.as_u64(), number.as_f64()) {
        (Some(int), _, _) => int.to_string(),
        (_, Some(int), _) => int.to_string(),
        (_, _, Some(float)) => float_repr(float),
        _ => number.to_string(),
    }
}

/// `str(value)`: a string is itself, anything else prints as `repr` does.
pub(crate) fn str_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => repr_of(other),
    }
}

/// `repr(value)` of what `json.loads` would have produced.
pub(crate) fn repr_of(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number_text(number),
        Value::String(text) => repr_str(text),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(repr_of).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{}: {}", repr_str(key), repr_of(value)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Whether `repr` prints a character as itself. Python asks the Unicode
/// database; this covers the categories it excludes (controls, format
/// characters, separators other than the space, private use) without
/// carrying the tables, so a few unassigned code points print unescaped.
fn printable(ch: char) -> bool {
    if ch.is_control() {
        return false;
    }
    !matches!(
        ch as u32,
        0xA0 | 0xAD
            | 0x600..=0x605
            | 0x61C
            | 0x6DD
            | 0x70F
            | 0x1680
            | 0x180E
            | 0x2000..=0x200F
            | 0x2028..=0x202F
            | 0x205F..=0x2064
            | 0x2066..=0x206F
            | 0x3000
            | 0xE000..=0xF8FF
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xF0000..=0x10FFFF
    )
}

/// `repr(text)`: single quotes unless the text has one and no double quote.
pub(crate) fn repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            _ if printable(ch) => out.push(ch),
            _ => {
                let code = ch as u32;
                if code < 0x100 {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code < 0x10000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// `repr` of a list of strings, as `sorted(body)` prints in a summary.
pub(crate) fn repr_strs(items: &[&str]) -> String {
    let inner: Vec<String> = items.iter().map(|item| repr_str(item)).collect();
    format!("[{}]", inner.join(", "))
}

/// A value used as a number in arithmetic or a comparison: an integer, a
/// float, or a boolean (which Python counts as 0 or 1).
pub(crate) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn integer(value: &Value) -> Option<i128> {
    match value {
        Value::Bool(flag) => Some(i128::from(*flag)),
        Value::Number(number) => {
            number.as_i64().map(i128::from).or_else(|| number.as_u64().map(i128::from))
        }
        _ => None,
    }
}

/// `a == b`. Numbers compare by value whatever their type (`1 == 1.0`,
/// `True == 1`); containers compare element by element.
pub(crate) fn eq(a: &Value, b: &Value) -> bool {
    if let (Some(x), Some(y)) = (integer(a), integer(b)) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (number(a), number(b)) {
        return x == y;
    }
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| eq(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(key, value)| y.get(key).is_some_and(|other| eq(value, other)))
        }
        _ => false,
    }
}

/// The digits of a Python integer literal as `int(text)` accepts them:
/// surrounding whitespace, an optional sign, single underscores between
/// digits.
fn int_from_str(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let plain: String = digits.chars().filter(|c| *c != '_').collect();
    let sign = if negative { "-" } else { "" };
    format!("{sign}{plain}").parse().ok()
}

/// `int(value)`, or `None` where Python raises `TypeError` or `ValueError`.
/// Integers that do not fit 64 bits are refused; no id or limit is that large.
pub(crate) fn int_of(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(int), _) => Some(int),
            // A float truncates toward zero.
            (None, Some(float)) if float.is_finite() && float.abs() < 9.2e18 => {
                Some(float.trunc() as i64)
            }
            _ => None,
        },
        Value::String(text) => int_from_str(text),
        _ => None,
    }
}

/// `float(value)`, or `None` where Python raises.
pub(crate) fn float_of(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        other => number(other),
    }
}

/// `f"{value:.{digits}f}"`.
pub(crate) fn fixed(value: f64, digits: usize) -> String {
    if value.is_nan() {
        "nan".to_string()
    } else {
        format!("{value:.digits$}")
    }
}

/// `round(value, 1)`: correctly rounded in decimal, as Python rounds floats.
pub(crate) fn round1(value: f64) -> f64 {
    format!("{value:.1}").parse().unwrap_or(value)
}

/// `len(value)`, or `None` for a value that has no length.
pub(crate) fn len_of(value: &Value) -> Option<usize> {
    match value {
        Value::String(text) => Some(text.chars().count()),
        Value::Array(items) => Some(items.len()),
        Value::Object(map) => Some(map.len()),
        _ => None,
    }
}

/// `mapping.get(key)`: `None` when the key is absent.
pub(crate) fn get<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&NULL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Expected strings were printed by CPython 3.

    #[test]
    fn values_print_as_python_prints_them() {
        let value = json!({"a": [1, 2.0, null, true, "x'y", "q\"z", "both'\"", "\n\t\u{0}\u{7f}é\u{200b}😀\\"]});
        assert_eq!(
            str_of(&value),
            "{'a': [1, 2.0, None, True, \"x'y\", 'q\"z', 'both\\'\"', '\\n\\t\\x00\\x7fé\\u200b😀\\\\']}"
        );
        assert_eq!(str_of(&json!("plain")), "plain");
        assert_eq!(str_of(&json!(null)), "None");
        assert_eq!(str_of(&json!(15.0)), "15.0");
        assert_eq!(str_of(&json!(false)), "False");
        assert_eq!(repr_of(&json!("plain")), "'plain'");
        assert_eq!(
            repr_str("a\u{80}\u{a0}\u{ad}\u{2028}\u{e000}\u{feff} b"),
            "'a\\x80\\xa0\\xad\\u2028\\ue000\\ufeff b'"
        );
        assert_eq!(repr_strs(&["name", "transform"]), "['name', 'transform']");
    }

    #[test]
    fn truthiness_and_or() {
        for falsy in
            [json!(null), json!(false), json!(0), json!(0.0), json!(""), json!([]), json!({})]
        {
            assert!(!truthy(&falsy), "{falsy}");
        }
        for truthy_value in
            [json!(true), json!(1), json!(-0.5), json!("0"), json!([0]), json!({"a": 0})]
        {
            assert!(truthy(&truthy_value), "{truthy_value}");
        }
        let fallback = json!("motion");
        assert_eq!(or(&json!(""), &fallback), &fallback);
        assert_eq!(or(&json!("person"), &fallback), &json!("person"));
    }

    #[test]
    fn equality_is_by_value() {
        assert!(eq(&json!(1), &json!(1.0)));
        assert!(eq(&json!(true), &json!(1)));
        assert!(eq(&json!("a"), &json!("a")));
        assert!(eq(&json!([1, {"a": 2.0}]), &json!([1.0, {"a": 2}])));
        assert!(!eq(&json!("1"), &json!(1)));
        assert!(!eq(&json!(null), &json!(0)));
        assert!(!eq(&json!(9007199254740993_i64), &json!(9007199254740992_i64)));
    }

    #[test]
    fn int_conversion_follows_python() {
        assert_eq!(int_of(&json!(5)), Some(5));
        assert_eq!(int_of(&json!(3.9)), Some(3));
        assert_eq!(int_of(&json!(-3.9)), Some(-3));
        assert_eq!(int_of(&json!(true)), Some(1));
        assert_eq!(int_of(&json!(" 7 ")), Some(7));
        assert_eq!(int_of(&json!("+3")), Some(3));
        assert_eq!(int_of(&json!("-2")), Some(-2));
        assert_eq!(int_of(&json!("1_000")), Some(1000));
        for bad in ["3.5", "", "abc", "1__0", "_1", "0x10"] {
            assert_eq!(int_of(&json!(bad)), None, "{bad}");
        }
        assert_eq!(int_of(&json!(null)), None);
        assert_eq!(int_of(&json!([1])), None);
    }

    #[test]
    fn float_formatting_follows_python() {
        assert_eq!(float_of(&json!("1e3")), Some(1000.0));
        assert_eq!(float_of(&json!(" 2.5 ")), Some(2.5));
        assert_eq!(float_of(&json!(24)), Some(24.0));
        assert_eq!(float_of(&json!("day")), None);
        assert_eq!(float_of(&json!(null)), None);
        // Ties round to even, on the exact binary value.
        for (value, zero, one) in [
            (0.5, "0", "0.5"),
            (1.5, "2", "1.5"),
            (2.5, "2", "2.5"),
            (-0.0, "-0", "-0.0"),
            (0.05, "0", "0.1"),
            (0.15, "0", "0.1"),
            (0.25, "0", "0.2"),
            (0.35, "0", "0.3"),
            (2.675, "3", "2.7"),
            (123456.789, "123457", "123456.8"),
        ] {
            assert_eq!(fixed(value, 0), zero, "{value}");
            assert_eq!(fixed(value, 1), one, "{value}");
        }
        assert_eq!(fixed(f64::INFINITY, 0), "inf");
        assert_eq!(fixed(f64::NAN, 0), "nan");
        assert_eq!(round1(0.25), 0.2);
        assert_eq!(round1(0.35), 0.3);
        assert_eq!(round1(123456.789), 123456.8);
    }
}
