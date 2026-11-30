//! Small pieces of Python behaviour that end up in file names, stored rows
//! and messages people read.

use chrono::{Local, TimeZone};

/// `int(text)` for the decimal integers a settings value can hold: spaces
/// around it, a sign, and single underscores between digits are all fine,
/// as they are to Python (`model: 3` and `model:+3` name model 3).
pub fn py_int(text: &str) -> Option<i64> {
    let text = text.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let well_formed = !digits.is_empty()
        && digits
            .split('_')
            .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    if !well_formed {
        return None;
    }
    text.strip_prefix('+').unwrap_or(text).replace('_', "").parse().ok()
}

/// `repr(text)` for a string: single quotes unless only they would need
/// escaping, with backslashes and control characters escaped.
pub fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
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
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// The first `limit` characters of a message, as `str(exc)[:limit]`.
pub fn truncated(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// `datetime.fromtimestamp(ts).strftime("%Y%m%d-%H%M%S-%f")[:-3]`: local
/// time to the millisecond.
///
/// A sample imported from a motion event is named after the event's start
/// time, and "already imported" is "a file of that name exists". The two
/// implementations must therefore agree on the name to the digit, which
/// means rounding to microseconds first, half to even, as Python does, and
/// only then cutting to milliseconds.
pub fn stamp_millis(ts: f64) -> String {
    let mut seconds = ts.trunc() as i64;
    let mut micros = ((ts - ts.trunc()) * 1e6).round_ties_even() as i64;
    if micros >= 1_000_000 {
        seconds += 1;
        micros -= 1_000_000;
    } else if micros < 0 {
        seconds -= 1;
        micros += 1_000_000;
    }
    let when = Local.timestamp_opt(seconds, (micros as u32) * 1000);
    let when = when.single().unwrap_or_else(Local::now);
    format!("{}-{:03}", when.format("%Y%m%d-%H%M%S"), micros / 1000)
}

/// `datetime.now().strftime("%Y-%m-%d %H:%M")`, for the name of a new model.
pub fn minute_now() -> String {
    Local::now().format("%Y-%m-%d %H:%M").to_string()
}

/// Compact JSON with every non-ASCII character escaped, as
/// `json.dumps(value, separators=(",", ":"))` writes it.
pub fn compact_ascii_json(value: &serde_json::Value) -> String {
    let compact = value.to_string();
    if compact.is_ascii() {
        return compact;
    }
    // Outside of strings JSON is ASCII, so anything else is string content.
    let mut out = String::with_capacity(compact.len());
    let mut units = [0u16; 2];
    for c in compact.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_are_read_as_python_reads_them() {
        assert_eq!(py_int("3"), Some(3));
        assert_eq!(py_int(" 3 "), Some(3));
        assert_eq!(py_int("+3"), Some(3));
        assert_eq!(py_int("-3"), Some(-3));
        assert_eq!(py_int("1_000"), Some(1000));
        for bad in ["", "abc", "3.0", "1__0", "_1", "1_", "+", "0x10", "1 0"] {
            assert_eq!(py_int(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn strings_are_quoted_as_python_quotes_them() {
        assert_eq!(py_repr("abc"), "'abc'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("a\\b\n"), "'a\\\\b\\n'");
        assert_eq!(py_repr("\u{1}"), "'\\x01'");
    }

    #[test]
    fn stamps_round_to_microseconds_before_cutting() {
        let plain = stamp_millis(1_790_000_000.25);
        assert_eq!(plain.len(), 19);
        assert!(plain.ends_with("-250"), "{plain}");
        // 0.9999996 s is 1.000000 s to the microsecond: the next second.
        let next = stamp_millis(1_790_000_000.999_999_6);
        assert!(next.ends_with("-000"), "{next}");
        assert_ne!(next[..15], stamp_millis(1_790_000_000.5)[..15]);
        // 0.0019996 s is 1999.6 microseconds: 2000, so millisecond 2.
        assert!(stamp_millis(1_790_000_000.001_999_6).ends_with("-002"));
    }

    #[test]
    fn annotation_payloads_are_ascii() {
        let value = serde_json::json!({"label": "caf\u{e9} \u{1f600}", "n": 1});
        // Python writes the escapes in lower case, an astral character as
        // its two surrogates.
        let escaped = ["caf", "u00e9 ", "ud83d", "ude00"].join("\\");
        assert_eq!(compact_ascii_json(&value), format!("{{\"label\":\"{escaped}\",\"n\":1}}"));
    }
}
