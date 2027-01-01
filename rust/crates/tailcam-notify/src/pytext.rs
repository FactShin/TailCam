//! Text produced the way the Python reference produces it.
//!
//! Alert titles, the Discord upload's `payload_json` field and every MQTT
//! payload come out of Python string operations (`str.strip`,
//! `str.capitalize`, `round`, `format`, `json.dumps`). Home Assistant keys
//! its entities by what is published and users filter alerts by their text,
//! so these are reproduced exactly rather than approximated.

use std::fmt::Write as _;

use serde_json::Value;

/// `str.strip()`. Python counts U+001C..U+001F as whitespace; Rust's `trim`
/// does not.
pub(crate) fn strip(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `str.capitalize()`: the first character in title case, the rest in lower
/// case.
pub(crate) fn capitalize(value: &str) -> String {
    let Some(first) = value.chars().next() else {
        return String::new();
    };
    // Lower-case the whole string, then drop the first character's share:
    // whether a capital sigma becomes a final sigma depends on the letters
    // before it, including the first one.
    let lower = value.to_lowercase();
    let skip: usize = first.to_lowercase().map(char::len_utf8).sum();
    let mut out = title_case(first);
    out.push_str(lower.get(skip..).unwrap_or(""));
    out
}

/// The full title-case mapping of one character.
///
/// Rust only has upper case. The two agree except for the characters listed
/// here (Unicode `UnicodeData.txt` title-case column and `SpecialCasing.txt`).
fn title_case(c: char) -> String {
    let upper: String = c.to_uppercase().collect();
    let code = u32::from(c);
    let single =
        |code: u32| char::from_u32(code).map(String::from).unwrap_or_else(|| upper.clone());
    match code {
        // Latin digraphs with a title-case form of their own (ǅ, ǈ, ǋ, ǲ).
        0x01C4..=0x01C6 => single(0x01C5),
        0x01C7..=0x01C9 => single(0x01C8),
        0x01CA..=0x01CC => single(0x01CB),
        0x01F1..=0x01F3 => single(0x01F2),
        // Georgian has upper-case letters but title case leaves them alone.
        0x10D0..=0x10FA | 0x10FD..=0x10FF => c.to_string(),
        // Greek with iota subscript: title case keeps the subscript.
        0x1F80..=0x1FAF => single(code | 0x08),
        0x1FB3 | 0x1FBC => single(0x1FBC),
        0x1FC3 | 0x1FCC => single(0x1FCC),
        0x1FF3 | 0x1FFC => single(0x1FFC),
        0x1FB2 | 0x1FB4 | 0x1FB7 | 0x1FC2 | 0x1FC4 | 0x1FC7 | 0x1FF2 | 0x1FF4 | 0x1FF7 => {
            upper.replace('\u{0399}', "\u{0345}")
        }
        // Ligatures and sharp s: only the first letter is capital.
        0x00DF | 0x0587 | 0xFB00..=0xFB06 | 0xFB13..=0xFB17 => {
            let mut letters = upper.chars();
            let mut out: String = letters.next().into_iter().collect();
            out.extend(letters.flat_map(char::to_lowercase));
            out
        }
        _ => upper,
    }
}

/// `round(value, 3)`: correctly rounded, ties to even.
pub(crate) fn round3(value: f64) -> f64 {
    format!("{value:.3}").parse().unwrap_or(value)
}

/// `format(value, ".0%")`.
pub(crate) fn percent0(value: f64) -> String {
    let scaled = value * 100.0;
    if scaled.is_nan() {
        return "nan%".to_string();
    }
    format!("{scaled:.0}%")
}

/// `repr(float)`: the shortest digits that read back as the same number,
/// in exponent form below 1e-4 and from 1e16 up.
pub(crate) fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let (digits, exponent) = shortest_digits(value.abs());
    let count = digits.len() as i64;
    // Number of digits in front of the decimal point.
    let point = exponent + 1;
    let zeros = |n: i64| "0".repeat(usize::try_from(n).unwrap_or(0));
    let mut out = String::new();
    if value.is_sign_negative() {
        out.push('-');
    }
    if point <= -4 || point > 16 {
        let (lead, rest) = digits.split_at(digits.len().min(1));
        out.push_str(lead);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let sign = if point <= 0 { '-' } else { '+' };
        let _ = write!(out, "e{sign}{:02}", (point - 1).abs());
    } else if point <= 0 {
        out.push_str("0.");
        out.push_str(&zeros(-point));
        out.push_str(&digits);
    } else if point >= count {
        out.push_str(&digits);
        out.push_str(&zeros(point - count));
        out.push_str(".0");
    } else {
        let (whole, fraction) = digits.split_at(usize::try_from(point).unwrap_or(0));
        out.push_str(whole);
        out.push('.');
        out.push_str(fraction);
    }
    out
}

/// The shortest decimal digits that read back as `value` (finite and not
/// negative), with the power of ten of the first digit.
fn shortest_digits(value: f64) -> (String, i64) {
    let split = |text: String| -> (String, i64) {
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        (mantissa.chars().filter(char::is_ascii_digit).collect(), exponent.parse().unwrap_or(0))
    };
    // `{:e}` prints the shortest digits, as `d.ddde<exp>`.
    let (digits, exponent) = split(format!("{value:e}"));
    // Rust and Python agree on them except when the exact value lies exactly
    // halfway between two candidates of that length (large numbers with a
    // short binary fraction). Python then takes the candidate that ends in
    // an even digit. 800 places hold any f64 exactly.
    let (exact, exact_exponent) = split(format!("{value:.800e}"));
    let count = digits.len();
    let halfway = exact_exponent == exponent
        && exact.as_bytes().get(count) == Some(&b'5')
        && exact.bytes().skip(count + 1).all(|digit| digit == b'0');
    let last = digits.bytes().last().unwrap_or(b'0');
    if halfway && (last - b'0') % 2 == 1 {
        let lower = &exact[..count];
        let other = if lower != digits {
            Some(lower.to_string())
        } else if last != b'9' {
            // The upper candidate: one more in the last place.
            Some(format!("{}{}", &digits[..count - 1], char::from(last + 1)))
        } else {
            None
        };
        let reads_back = |candidate: &str| {
            let shift = exponent - (count as i64 - 1);
            format!("{candidate}e{shift}").parse::<f64>().ok() == Some(value)
        };
        if let Some(other) = other.filter(|candidate| reads_back(candidate)) {
            return (other, exponent);
        }
    }
    (digits, exponent)
}

fn number_repr(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        value.to_string()
    } else if let Some(value) = number.as_u64() {
        value.to_string()
    } else {
        number.as_f64().map_or_else(|| number.to_string(), float_repr)
    }
}

/// `json.dumps(value)` with Python's defaults: `", "` and `": "` separators,
/// everything outside printable ASCII escaped, floats in `repr` form.
pub(crate) fn json_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number_repr(number)),
        Value::String(text) => write_json_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json_string(key, out);
                out.push_str(": ");
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `str(value)` for a value that came out of JSON: a string as it is,
/// anything else as Python would print it.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => py_repr(other),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(flag) => if *flag { "True" } else { "False" }.to_string(),
        Value::Number(number) => number_repr(number),
        Value::String(text) => py_string_repr(text),
        Value::Array(items) => {
            format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{}: {}", py_string_repr(key), py_repr(item)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

fn py_string_repr(text: &str) -> String {
    // Python prefers single quotes and switches to double quotes only when
    // that avoids escaping.
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if u32::from(c) < 0x20 || c == '\u{7f}' => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strip_matches_python_whitespace() {
        assert_eq!(strip("  https://x \t\r\n"), "https://x");
        assert_eq!(strip("\u{1c}\u{1f}x\u{1d}\u{1e}"), "x");
        assert_eq!(strip("\u{a0}\u{3000}x\u{2028}"), "x");
        assert_eq!(strip(" \u{200b}x "), "\u{200b}x", "zero-width space is not whitespace");
        assert_eq!(strip("   "), "");
    }

    #[test]
    fn capitalize_matches_python() {
        // Every expectation is `str.capitalize()` evaluated by CPython.
        for (input, expected) in [
            ("person", "Person"),
            ("PERSON walking", "Person walking"),
            ("Motion", "Motion"),
            ("", ""),
            ("1st floor", "1st floor"),
            ("ßtraße", "Sstraße"),
            ("ǆungla", "ǅungla"),
            ("მანქანა", "მანქანა"),
            ("ΟΔΟΣ", "Οδος"),
            ("ﬁre", "Fire"),
            ("ᾳδης", "ᾼδης"),
            ("ŉ", "ʼN"),
            ("İstanbul", "İstanbul"),
            ("éCLAIR", "Éclair"),
            ("\u{1FF2}", "\u{1FFA}\u{0345}"),
            ("\u{0587}", "\u{0535}\u{0582}"),
            ("\u{1F80}x", "\u{1F88}x"),
            ("\u{01C4}", "\u{01C5}"),
        ] {
            assert_eq!(capitalize(input), expected, "{input:?}");
        }
    }

    #[test]
    fn rounding_and_percentages_match_python() {
        // (value, round(value, 3), format(value, ".0%")) from CPython; the
        // ties show round-half-even on the exact binary value.
        for (value, rounded, percent) in [
            (0.9, 0.9, "90%"),
            (0.87654, 0.877, "88%"),
            (0.0625, 0.062, "6%"),
            (0.1875, 0.188, "19%"),
            (0.125, 0.125, "12%"),
            (0.875, 0.875, "88%"),
            (0.0005, 0.001, "0%"),
            (0.57, 0.57, "57%"),
            (0.9995, 1.0, "100%"),
            (0.99949, 0.999, "100%"),
            (0.025, 0.025, "2%"),
            (0.0, 0.0, "0%"),
            (2.5, 2.5, "250%"),
        ] {
            assert_eq!(round3(value), rounded, "round({value}, 3)");
            assert_eq!(percent0(value), percent, "format({value}, '.0%')");
        }
        assert_eq!(percent0(f64::NAN), "nan%");
        assert_eq!(percent0(f64::INFINITY), "inf%");
        assert!(round3(f64::NAN).is_nan());
    }

    #[test]
    fn float_repr_matches_python() {
        for (value, expected) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345680.0, "1.2345678901234568e+17"),
            (1e-4, "0.0001"),
            (1e-5, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (0.30000000000000004, "0.30000000000000004"),
            (1e22, "1e+22"),
            (1e100, "1e+100"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (100.0, "100.0"),
            (12345.678, "12345.678"),
            (0.001, "0.001"),
            (0.0001234, "0.0001234"),
            (-12.5, "-12.5"),
        ] {
            assert_eq!(float_repr(value), expected);
        }
        assert_eq!(float_repr(f64::NAN), "nan");
        assert_eq!(float_repr(f64::NEG_INFINITY), "-inf");
        // Exactly halfway between two shortest candidates (…876.25 and
        // …236.8125): Python takes the even digit where Rust's own
        // formatting takes the upper one.
        assert_eq!(float_repr(f64::from_bits(0x4303_0d74_fb55_d062)), "670352580196876.2");
        assert_eq!(float_repr(f64::from_bits(0xc2ba_d1fa_729c_9cd0)), "-29489152302236.812");
        assert_eq!(float_repr(0.5), "0.5");
        assert_eq!(float_repr(2.5), "2.5");
    }

    #[test]
    fn json_dumps_matches_python_defaults() {
        // Each expectation is `json.dumps(...)` output from CPython.
        assert_eq!(
            json_dumps(&json!({"camera_id": "/dev/video0", "label": "person", "confidence": 0.9})),
            r#"{"camera_id": "/dev/video0", "label": "person", "confidence": 0.9}"#
        );
        assert_eq!(
            json_dumps(&json!({"camera_id": "c", "label": null, "confidence": null})),
            r#"{"camera_id": "c", "label": null, "confidence": null}"#
        );
        assert_eq!(
            json_dumps(&json!({"camera_id": "c", "label": "ça", "confidence": 1.0})),
            "{\"camera_id\": \"c\", \"label\": \"\\u00e7a\", \"confidence\": 1.0}"
        );
        assert_eq!(json_dumps(&json!({"confidence": 1e-5})), r#"{"confidence": 1e-05}"#);
        // Nothing outside printable ASCII is written as it is: accents, DEL,
        // a character beyond the BMP (as a surrogate pair), control codes.
        assert_eq!(
            json_dumps(&json!("Café \"Été\" \u{7f} 🎉 \\ \n\t\u{1}")),
            "\"Caf\\u00e9 \\\"\\u00c9t\\u00e9\\\" \\u007f \\ud83c\\udf89 \\\\ \\n\\t\\u0001\""
        );
        assert_eq!(
            json_dumps(&json!([1, -2, true, false, [], {}])),
            "[1, -2, true, false, [], {}]"
        );
        assert_eq!(json_dumps(&json!(18446744073709551615u64)), "18446744073709551615");
    }

    #[test]
    fn py_str_prints_values_the_way_an_f_string_does() {
        assert_eq!(py_str(&json!(0.9)), "0.9");
        assert_eq!(py_str(&json!(1)), "1");
        assert_eq!(py_str(&json!("yolo")), "yolo");
        assert_eq!(py_str(&json!(1e16)), "1e+16");
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(
            py_str(&json!([1, "a", null, true, {"k": 1.5}])),
            "[1, 'a', None, True, {'k': 1.5}]"
        );
        assert_eq!(
            py_str(&json!(["it's", "say \"hi\"", "a\nb"])),
            r#"["it's", 'say "hi"', 'a\nb']"#
        );
    }
}
