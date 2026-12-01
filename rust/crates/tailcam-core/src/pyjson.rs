//! JSON text formatted the way Python's `json.dumps` formats it.
//!
//! Anything that parses JSON does not care, but output that scripts may have
//! been written against (`tailcam setup --json`) or that is handed on as text
//! (an MCP resource, a line on an agent's stdin) keeps its exact shape.
//!
//! * [`dumps`]: the default separators, `", "` and `": "`, with non-ASCII
//!   text written as is.
//! * [`dumps_ascii`]: `json.dumps(value)` byte for byte: the same separators,
//!   every non-ASCII character escaped, floats as Python prints them.
//! * [`dumps_indent_ascii`]: `json.dumps(value, indent=n)`.

use std::io;

use serde::Serialize;
use serde_json::ser::Formatter;

struct PythonFormatter;

impl Formatter for PythonFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

/// `json.dumps(value)`, except that non-ASCII text is written as is.
pub fn dumps<T: Serialize>(value: &T) -> String {
    render(value, PythonFormatter)
}

fn render<T: Serialize, F: Formatter>(value: &T, formatter: F) -> String {
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    if value.serialize(&mut serializer).is_err() {
        return "null".to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| "null".to_string())
}

/// `repr(float)`: the shortest digits that read back as the same number,
/// with an exponent only below `1e-4` and from `1e16` up, and always a
/// fractional part (`100.0`, `1e+16`, `1.5e-07`).
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    // `{:e}` gives the shortest round-trip digits as `d.ddde±x`; only the
    // layout differs from Python's.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if !(-4..16).contains(&exponent) {
        let (first, rest) = digits.split_at(1);
        let fraction = if rest.is_empty() { String::new() } else { format!(".{rest}") };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return format!("{sign}{first}{fraction}e{exponent_sign}{:02}", exponent.abs());
    }
    if exponent < 0 {
        let zeros = "0".repeat((-exponent - 1) as usize);
        return format!("{sign}0.{zeros}{digits}");
    }
    let whole_len = exponent as usize + 1;
    if digits.len() <= whole_len {
        let zeros = "0".repeat(whole_len - digits.len());
        format!("{sign}{digits}{zeros}.0")
    } else {
        let (whole, fraction) = digits.split_at(whole_len);
        format!("{sign}{whole}.{fraction}")
    }
}

/// Python's formatter with `ensure_ascii=True`, optionally indented.
struct AsciiFormatter {
    /// Spaces per level; `None` is the single-line form.
    indent: Option<usize>,
    depth: usize,
    /// Whether the container being closed held anything.
    has_value: bool,
}

impl AsciiFormatter {
    fn new(indent: Option<usize>) -> Self {
        Self { indent, depth: 0, has_value: false }
    }

    fn newline<W: ?Sized + io::Write>(&self, writer: &mut W, width: usize) -> io::Result<()> {
        writer.write_all(b"\n")?;
        for _ in 0..self.depth * width {
            writer.write_all(b" ")?;
        }
        Ok(())
    }

    fn begin_item<W: ?Sized + io::Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
        match self.indent {
            // With an indent Python puts nothing after the comma but the
            // line break.
            Some(width) => {
                if !first {
                    writer.write_all(b",")?;
                }
                self.newline(writer, width)
            }
            None if first => Ok(()),
            None => writer.write_all(b", "),
        }
    }

    fn end_container<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        close: &[u8],
    ) -> io::Result<()> {
        self.depth = self.depth.saturating_sub(1);
        if let (Some(width), true) = (self.indent, self.has_value) {
            self.newline(writer, width)?;
        }
        writer.write_all(close)
    }
}

impl Formatter for AsciiFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, f64::from(value))
    }

    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        // Python escapes everything outside space..tilde; the quote, the
        // backslash and the control characters below space never reach here.
        let mut units = [0u16; 2];
        for ch in fragment.chars() {
            if (' '..='~').contains(&ch) {
                writer.write_all(&[ch as u8])?;
            } else {
                for unit in ch.encode_utf16(&mut units) {
                    write!(writer, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }

    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth += 1;
        self.has_value = false;
        writer.write_all(b"[")
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.end_container(writer, b"]")
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_item(writer, first)
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth += 1;
        self.has_value = false;
        writer.write_all(b"{")
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.end_container(writer, b"}")
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_item(writer, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, _writer: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }
}

/// `json.dumps(value)`: default separators, non-ASCII text escaped.
pub fn dumps_ascii<T: Serialize>(value: &T) -> String {
    render(value, AsciiFormatter::new(None))
}

/// `json.dumps(value, indent=indent)`.
pub fn dumps_indent_ascii<T: Serialize>(value: &T, indent: usize) -> String {
    render(value, AsciiFormatter::new(Some(indent)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_python_spacing() {
        let value = serde_json::json!({"a": 1, "b": [1, 2, {"c": null}], "d": "x"});
        assert_eq!(dumps(&value), r#"{"a": 1, "b": [1, 2, {"c": null}], "d": "x"}"#);
        assert_eq!(dumps(&serde_json::json!([])), "[]");
        assert_eq!(dumps(&serde_json::json!({})), "{}");
    }

    // The expected strings in the tests below were printed by CPython 3.

    #[test]
    fn floats_print_as_python_prints_them() {
        for (value, expected) in [
            (1.0, "1.0"),
            (100.0, "100.0"),
            (0.1, "0.1"),
            (-0.0, "-0.0"),
            (123456.789, "123456.789"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (123456789012345680.0, "1.2345678901234568e+17"),
            (1e22, "1e+22"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (-2.5, "-2.5"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
        ] {
            assert_eq!(float_repr(value), expected);
        }
        assert_eq!(float_repr(f64::NAN), "nan");
    }

    #[test]
    fn ascii_output_matches_json_dumps() {
        let value = serde_json::json!({
            "a": 1.0,
            "b": [1e16, 1e-5, 0.1, 100.0],
            "c": "é\u{7f}😀\u{1}\"\\",
            "d": {},
            "e": [],
        });
        assert_eq!(
            dumps_ascii(&value),
            r#"{"a": 1.0, "b": [1e+16, 1e-05, 0.1, 100.0], "c": "\u00e9\u007f\ud83d\ude00\u0001\"\\", "d": {}, "e": []}"#
        );
    }

    #[test]
    fn indented_output_matches_json_dumps() {
        let value = serde_json::json!({"a": [], "b": {}, "c": [1, {"x": null}], "d": "é"});
        let expected = "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": [\n    1,\n    {\n      \"x\": null\n    }\n  ],\n  \"d\": \"\\u00e9\"\n}";
        assert_eq!(dumps_indent_ascii(&value, 2), expected);
        assert_eq!(dumps_indent_ascii(&serde_json::json!([]), 2), "[]");
        assert_eq!(dumps_indent_ascii(&serde_json::json!("x"), 2), "\"x\"");
    }
}
