//! Request validation with the error shape and leniency clients already rely on.
//!
//! The Python server validates with pydantic in its default "lax" mode, and
//! parts of that behaviour are contract nobody wrote down: `"5"` is accepted
//! where an integer is expected, a field left out differs from a field set to
//! `null`, and a rejected request answers 422 with one entry per bad field:
//!
//! ```json
//! {"detail": [{"type": "less_than_equal", "loc": ["body", "fps"],
//!              "msg": "Input should be less than or equal to 60", "input": 99,
//!              "ctx": {"le": 60}}]}
//! ```
//!
//! Handlers read fields through [`Fields`], which records every problem
//! instead of stopping at the first, then call [`Problems::finish`].

use http::header::CONTENT_TYPE;
use parking_lot::Mutex;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::api::{ApiError, Req};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
pub enum Loc {
    Key(String),
    Index(usize),
}

impl From<&str> for Loc {
    fn from(key: &str) -> Self {
        Loc::Key(key.to_string())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Problem {
    #[serde(rename = "type")]
    pub kind: String,
    pub loc: Vec<Loc>,
    pub msg: String,
    pub input: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx: Option<Value>,
}

/// Collects problems across every field of a request.
#[derive(Default)]
pub struct Problems {
    // A mutex rather than a cell so validation can be held across an await.
    list: Mutex<Vec<Problem>>,
}

impl Problems {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, problem: Problem) {
        self.list.lock().push(problem);
    }

    pub fn is_empty(&self) -> bool {
        self.list.lock().is_empty()
    }

    /// 422 if anything was recorded.
    pub fn finish(&self) -> Result<(), ApiError> {
        let list = std::mem::take(&mut *self.list.lock());
        if list.is_empty() {
            Ok(())
        } else {
            Err(ApiError::Validation(list))
        }
    }
}

// -- scalar coercion ---------------------------------------------------------

struct Fault {
    kind: &'static str,
    msg: String,
    ctx: Option<Value>,
}

fn fault(kind: &'static str, msg: &str) -> Fault {
    Fault { kind, msg: msg.to_string(), ctx: None }
}

fn int_from_str(text: &str) -> Option<i64> {
    let text = text.trim();
    // "5.0" is an integer to pydantic; "5.5" is not.
    let whole = match text.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') => {
            whole
        }
        Some(_) => return None,
        None => text,
    };
    let digits = whole.strip_prefix(['+', '-']).unwrap_or(whole);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    whole.strip_prefix('+').unwrap_or(whole).parse().ok()
}

fn to_int(value: &Value) -> Result<i64, Fault> {
    match value {
        Value::Bool(flag) => Ok(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Ok(int);
            }
            match number.as_f64() {
                Some(float) if float.fract() == 0.0 && float.abs() < 9.0e18 => Ok(float as i64),
                Some(float) if float.is_finite() && float.fract() != 0.0 => Err(fault(
                    "int_from_float",
                    "Input should be a valid integer, got a number with a fractional part",
                )),
                _ => Err(fault(
                    "int_parsing_size",
                    "Unable to parse input string as an integer, exceeded maximum size",
                )),
            }
        }
        Value::String(text) => int_from_str(text).ok_or_else(|| {
            fault(
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        }),
        _ => Err(fault("int_type", "Input should be a valid integer")),
    }
}

fn to_float(value: &Value) -> Result<f64, Fault> {
    match value {
        Value::Bool(flag) => Ok(f64::from(u8::from(*flag))),
        Value::Number(number) => {
            number.as_f64().ok_or_else(|| fault("float_type", "Input should be a valid number"))
        }
        Value::String(text) => text.trim().parse::<f64>().map_err(|_| {
            fault(
                "float_parsing",
                "Input should be a valid number, unable to parse string as a number",
            )
        }),
        _ => Err(fault("float_type", "Input should be a valid number")),
    }
}

fn to_bool(value: &Value) -> Result<bool, Fault> {
    let unclear =
        || fault("bool_parsing", "Input should be a valid boolean, unable to interpret input");
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err(unclear()),
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            _ => Err(unclear()),
        },
        _ => Err(fault("bool_type", "Input should be a valid boolean")),
    }
}

fn to_text(value: &Value) -> Result<String, Fault> {
    match value {
        Value::String(text) => Ok(text.clone()),
        _ => Err(fault("string_type", "Input should be a valid string")),
    }
}

/// A float bound the way pydantic words it in a message: a whole number
/// without a fraction (`1`, not `1.0`), and never with an exponent.
fn py_float(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

// -- constraints -------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
pub struct Int {
    ge: Option<i64>,
    le: Option<i64>,
    gt: Option<i64>,
    lt: Option<i64>,
}

pub fn int() -> Int {
    Int::default()
}

impl Int {
    pub fn ge(mut self, bound: i64) -> Self {
        self.ge = Some(bound);
        self
    }
    pub fn le(mut self, bound: i64) -> Self {
        self.le = Some(bound);
        self
    }
    pub fn gt(mut self, bound: i64) -> Self {
        self.gt = Some(bound);
        self
    }
    pub fn lt(mut self, bound: i64) -> Self {
        self.lt = Some(bound);
        self
    }

    fn check(&self, value: i64) -> Result<i64, Fault> {
        let bound = |kind, text: &str, key: &str, limit: i64| Fault {
            kind,
            msg: format!("Input should be {text} {limit}"),
            ctx: Some(json!({ key: limit })),
        };
        match *self {
            Int { gt: Some(limit), .. } if value <= limit => {
                Err(bound("greater_than", "greater than", "gt", limit))
            }
            Int { ge: Some(limit), .. } if value < limit => {
                Err(bound("greater_than_equal", "greater than or equal to", "ge", limit))
            }
            Int { lt: Some(limit), .. } if value >= limit => {
                Err(bound("less_than", "less than", "lt", limit))
            }
            Int { le: Some(limit), .. } if value > limit => {
                Err(bound("less_than_equal", "less than or equal to", "le", limit))
            }
            _ => Ok(value),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Float {
    ge: Option<f64>,
    le: Option<f64>,
    gt: Option<f64>,
    lt: Option<f64>,
}

pub fn float() -> Float {
    Float::default()
}

impl Float {
    pub fn ge(mut self, bound: f64) -> Self {
        self.ge = Some(bound);
        self
    }
    pub fn le(mut self, bound: f64) -> Self {
        self.le = Some(bound);
        self
    }
    pub fn gt(mut self, bound: f64) -> Self {
        self.gt = Some(bound);
        self
    }
    pub fn lt(mut self, bound: f64) -> Self {
        self.lt = Some(bound);
        self
    }

    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    fn check(&self, value: f64) -> Result<f64, Fault> {
        let bound = |kind, text: &str, key: &str, limit: f64| Fault {
            kind,
            msg: format!("Input should be {text} {}", py_float(limit)),
            ctx: Some(json!({ key: limit })),
        };
        // A NaN fails every comparison, so it fails every bound, as in Python.
        match *self {
            Float { gt: Some(limit), .. } if !(value > limit) => {
                Err(bound("greater_than", "greater than", "gt", limit))
            }
            Float { ge: Some(limit), .. } if !(value >= limit) => {
                Err(bound("greater_than_equal", "greater than or equal to", "ge", limit))
            }
            Float { lt: Some(limit), .. } if !(value < limit) => {
                Err(bound("less_than", "less than", "lt", limit))
            }
            Float { le: Some(limit), .. } if !(value <= limit) => {
                Err(bound("less_than_equal", "less than or equal to", "le", limit))
            }
            _ => Ok(value),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Text {
    min: Option<usize>,
    max: Option<usize>,
    pattern: Option<&'static str>,
}

pub fn text() -> Text {
    Text::default()
}

impl Text {
    pub fn min(mut self, length: usize) -> Self {
        self.min = Some(length);
        self
    }
    pub fn max(mut self, length: usize) -> Self {
        self.max = Some(length);
        self
    }
    /// A pattern in Python `re` syntax; it is searched, not anchored, exactly
    /// as pydantic applies it.
    pub fn pattern(mut self, pattern: &'static str) -> Self {
        self.pattern = Some(pattern);
        self
    }

    fn check(&self, value: String) -> Result<String, Fault> {
        let length = value.chars().count();
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        if let Some(min) = self.min.filter(|min| length < *min) {
            return Err(Fault {
                kind: "string_too_short",
                msg: format!("String should have at least {min} character{}", plural(min)),
                ctx: Some(json!({ "min_length": min })),
            });
        }
        if let Some(max) = self.max.filter(|max| length > *max) {
            return Err(Fault {
                kind: "string_too_long",
                msg: format!("String should have at most {max} character{}", plural(max)),
                ctx: Some(json!({ "max_length": max })),
            });
        }
        if let Some(pattern) = self.pattern {
            let matches = Regex::new(pattern).map(|re| re.is_match(&value)).unwrap_or(false);
            if !matches {
                return Err(Fault {
                    kind: "string_pattern_mismatch",
                    msg: format!("String should match pattern '{pattern}'"),
                    ctx: Some(json!({ "pattern": pattern })),
                });
            }
        }
        Ok(value)
    }
}

/// `'a', 'b' or 'c'`, the way pydantic lists the members of a `Literal`.
fn expected(allowed: &[&str]) -> String {
    let quoted: Vec<String> = allowed.iter().map(|item| format!("'{item}'")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => quoted.join(""),
    }
}

fn to_literal(value: &Value, allowed: &[&str]) -> Result<String, Fault> {
    match value {
        Value::String(text) if allowed.contains(&text.as_str()) => Ok(text.clone()),
        _ => {
            let expected = expected(allowed);
            Err(Fault {
                kind: "literal_error",
                msg: format!("Input should be {expected}"),
                ctx: Some(json!({ "expected": expected })),
            })
        }
    }
}

// -- request bodies ----------------------------------------------------------

/// What a request body turned out to be.
pub enum Body {
    Missing,
    Json(Value),
    /// A body sent with a non-JSON content type. Kept only to report it.
    Other(String),
}

/// Read the body the way FastAPI does before any field is looked at.
///
/// A body with no `Content-Type` at all is parsed as JSON: older servers
/// accepted that, and clients written against them still send it.
pub fn read_body(req: &Req) -> Result<Body, ApiError> {
    if req.body.is_empty() {
        return Ok(Body::Missing);
    }
    let is_json = match req.headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()) {
        None => true,
        Some(value) => {
            let media = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            match media.split_once('/') {
                Some(("application", subtype)) => subtype == "json" || subtype.ends_with("+json"),
                _ => false,
            }
        }
    };
    if !is_json {
        return Ok(Body::Other(String::from_utf8_lossy(&req.body).into_owned()));
    }
    serde_json::from_slice(&req.body).map(Body::Json).map_err(|err| {
        // Python reports a character offset; rebuild one from line and column.
        let text = String::from_utf8_lossy(&req.body);
        let before: usize = text
            .split('\n')
            .take(err.line().saturating_sub(1))
            .map(|line| line.chars().count() + 1)
            .sum();
        let offset = before + err.column().saturating_sub(1);
        ApiError::Validation(vec![Problem {
            kind: "json_invalid".to_string(),
            loc: vec![Loc::from("body"), Loc::Index(offset)],
            msg: "JSON decode error".to_string(),
            input: json!({}),
            ctx: Some(json!({ "error": err.to_string() })),
        }])
    })
}

// -- field access ------------------------------------------------------------

/// The fields of one JSON object, a query string, or the path parameters.
pub struct Fields<'a> {
    map: Map<String, Value>,
    loc: Vec<Loc>,
    /// What a "Field required" entry reports as its input: the enclosing
    /// object for a body, `null` for a query or path parameter.
    parent: Value,
    problems: &'a Problems,
}

impl<'a> Fields<'a> {
    /// A JSON object body that must be present.
    pub fn body(body: &Body, problems: &'a Problems) -> Result<Self, ApiError> {
        match body {
            Body::Json(Value::Object(map)) => Ok(Self {
                map: map.clone(),
                loc: vec![Loc::from("body")],
                parent: Value::Object(map.clone()),
                problems,
            }),
            Body::Missing => Err(ApiError::Validation(vec![Problem {
                kind: "missing".to_string(),
                loc: vec![Loc::from("body")],
                msg: "Field required".to_string(),
                input: Value::Null,
                ctx: None,
            }])),
            other => Err(ApiError::Validation(vec![Problem {
                kind: "model_attributes_type".to_string(),
                loc: vec![Loc::from("body")],
                msg: "Input should be a valid dictionary or object to extract fields from"
                    .to_string(),
                input: match other {
                    Body::Json(value) => value.clone(),
                    Body::Other(raw) => Value::String(raw.clone()),
                    Body::Missing => Value::Null,
                },
                ctx: None,
            }])),
        }
    }

    /// Read and require a JSON object body in one step.
    pub fn of_request(req: &Req, problems: &'a Problems) -> Result<Self, ApiError> {
        Self::body(&read_body(req)?, problems)
    }

    /// A JSON object body that may be absent (`body: Model | None = None`).
    pub fn optional_body(body: &Body, problems: &'a Problems) -> Result<Option<Self>, ApiError> {
        match body {
            Body::Missing | Body::Json(Value::Null) => Ok(None),
            other => Self::body(other, problems).map(Some),
        }
    }

    /// The query string. A repeated parameter keeps its last value, as the
    /// Python server reads a scalar parameter.
    pub fn query(req: &Req, problems: &'a Problems) -> Self {
        let mut map = Map::new();
        for (key, value) in &req.query {
            map.insert(key.clone(), Value::String(value.clone()));
        }
        Self { map, loc: vec![Loc::from("query")], parent: Value::Null, problems }
    }

    pub fn path(req: &Req, problems: &'a Problems) -> Self {
        let mut map = Map::new();
        for (key, value) in &req.params {
            map.insert(key.clone(), Value::String(value.clone()));
        }
        Self { map, loc: vec![Loc::from("path")], parent: Value::Null, problems }
    }

    fn at(&self, name: &str) -> Vec<Loc> {
        let mut loc = self.loc.clone();
        loc.push(Loc::from(name));
        loc
    }

    fn report(&self, name: &str, input: &Value, fault: Fault) {
        self.problems.push(Problem {
            kind: fault.kind.to_string(),
            loc: self.at(name),
            msg: fault.msg,
            input: input.clone(),
            ctx: fault.ctx,
        });
    }

    fn missing(&self, name: &str) {
        self.problems.push(Problem {
            kind: "missing".to_string(),
            loc: self.at(name),
            msg: "Field required".to_string(),
            input: self.parent.clone(),
            ctx: None,
        });
    }

    /// Whether the field was sent at all, even as `null`. PATCH handlers use
    /// this to tell "leave unchanged" from "clear".
    pub fn has(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    pub fn raw(&self, name: &str) -> Option<&Value> {
        self.map.get(name)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.map.keys()
    }

    /// Reject fields outside `known` (`extra = "forbid"`).
    pub fn forbid_extra(&self, known: &[&str]) {
        for (key, value) in &self.map {
            if !known.contains(&key.as_str()) {
                self.report(key, value, fault("extra_forbidden", "Extra inputs are not permitted"));
            }
        }
    }

    fn read<T>(
        &self,
        name: &str,
        nullable: bool,
        parse: impl Fn(&Value) -> Result<T, Fault>,
    ) -> Option<T> {
        match self.map.get(name) {
            None => None,
            Some(Value::Null) if nullable => None,
            Some(value) => match parse(value) {
                Ok(parsed) => Some(parsed),
                Err(fault) => {
                    self.report(name, value, fault);
                    None
                }
            },
        }
    }

    fn required<T: Default>(&self, name: &str, parse: impl Fn(&Value) -> Result<T, Fault>) -> T {
        if !self.map.contains_key(name) {
            self.missing(name);
            return T::default();
        }
        self.read(name, false, parse).unwrap_or_default()
    }

    // `opt_*`: `T | None = None`. Absent and null both give `None`.
    // `*_or`: `T = default`. Absent gives the default; null is an error.
    // `req_*`: `T`. Absent is an error.

    pub fn opt_int(&self, name: &str, rule: Int) -> Option<i64> {
        self.read(name, true, |v| to_int(v).and_then(|n| rule.check(n)))
    }
    pub fn int_or(&self, name: &str, default: i64, rule: Int) -> i64 {
        self.read(name, false, |v| to_int(v).and_then(|n| rule.check(n))).unwrap_or(default)
    }
    pub fn req_int(&self, name: &str, rule: Int) -> i64 {
        self.required(name, |v| to_int(v).and_then(|n| rule.check(n)))
    }

    pub fn opt_float(&self, name: &str, rule: Float) -> Option<f64> {
        self.read(name, true, |v| to_float(v).and_then(|n| rule.check(n)))
    }
    pub fn float_or(&self, name: &str, default: f64, rule: Float) -> f64 {
        self.read(name, false, |v| to_float(v).and_then(|n| rule.check(n))).unwrap_or(default)
    }
    pub fn req_float(&self, name: &str, rule: Float) -> f64 {
        self.required(name, |v| to_float(v).and_then(|n| rule.check(n)))
    }

    pub fn opt_bool(&self, name: &str) -> Option<bool> {
        self.read(name, true, to_bool)
    }
    pub fn bool_or(&self, name: &str, default: bool) -> bool {
        self.read(name, false, to_bool).unwrap_or(default)
    }
    pub fn req_bool(&self, name: &str) -> bool {
        self.required(name, to_bool)
    }

    pub fn opt_str(&self, name: &str, rule: Text) -> Option<String> {
        self.read(name, true, |v| to_text(v).and_then(|s| rule.check(s)))
    }
    pub fn str_or(&self, name: &str, default: &str, rule: Text) -> String {
        self.read(name, false, |v| to_text(v).and_then(|s| rule.check(s)))
            .unwrap_or_else(|| default.to_string())
    }
    pub fn req_str(&self, name: &str, rule: Text) -> String {
        self.required(name, |v| to_text(v).and_then(|s| rule.check(s)))
    }

    pub fn opt_literal(&self, name: &str, allowed: &[&str]) -> Option<String> {
        self.read(name, true, |v| to_literal(v, allowed))
    }
    pub fn literal_or(&self, name: &str, default: &str, allowed: &[&str]) -> String {
        self.read(name, false, |v| to_literal(v, allowed)).unwrap_or_else(|| default.to_string())
    }
    pub fn req_literal(&self, name: &str, allowed: &[&str]) -> String {
        self.required(name, |v| to_literal(v, allowed))
    }

    /// A list of strings (`list[str]`), or `None` when absent. With
    /// `nullable`, null also gives `None`.
    pub fn str_list(&self, name: &str, nullable: bool) -> Option<Vec<String>> {
        let value = match self.map.get(name) {
            None => return None,
            Some(Value::Null) if nullable => return None,
            Some(value) => value,
        };
        let Value::Array(items) = value else {
            self.report(name, value, fault("list_type", "Input should be a valid list"));
            return None;
        };
        let mut out = Vec::with_capacity(items.len());
        let mut clean = true;
        for (index, item) in items.iter().enumerate() {
            match item {
                Value::String(text) => out.push(text.clone()),
                other => {
                    clean = false;
                    let mut loc = self.at(name);
                    loc.push(Loc::Index(index));
                    self.problems.push(Problem {
                        kind: "string_type".to_string(),
                        loc,
                        msg: "Input should be a valid string".to_string(),
                        input: other.clone(),
                        ctx: None,
                    });
                }
            }
        }
        clean.then_some(out)
    }

    /// A nested object (`Model | None = None`).
    pub fn opt_object(&self, name: &str) -> Option<Fields<'a>> {
        match self.map.get(name) {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) => Some(Fields {
                map: map.clone(),
                loc: self.at(name),
                parent: Value::Object(map.clone()),
                problems: self.problems,
            }),
            Some(other) => {
                self.report(
                    name,
                    other,
                    fault(
                        "model_attributes_type",
                        "Input should be a valid dictionary or object to extract fields from",
                    ),
                );
                None
            }
        }
    }

    /// The items of a list of objects, each as its own [`Fields`].
    pub fn object_list(&self, name: &str) -> Option<Vec<Fields<'a>>> {
        let value = self.map.get(name)?;
        let Value::Array(items) = value else {
            self.report(name, value, fault("list_type", "Input should be a valid list"));
            return None;
        };
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let mut loc = self.at(name);
            loc.push(Loc::Index(index));
            match item {
                Value::Object(map) => out.push(Fields {
                    map: map.clone(),
                    loc,
                    parent: item.clone(),
                    problems: self.problems,
                }),
                other => self.problems.push(Problem {
                    kind: "model_attributes_type".to_string(),
                    loc,
                    msg: "Input should be a valid dictionary or object to extract fields from"
                        .to_string(),
                    input: other.clone(),
                    ctx: None,
                }),
            }
        }
        Some(out)
    }

    /// Record a problem found by a handler's own rule (a pydantic validator).
    pub fn reject(&self, name: &str, message: &str) {
        let input = self.map.get(name).cloned().unwrap_or(Value::Null);
        self.report(
            name,
            &input,
            Fault {
                kind: "value_error",
                msg: format!("Value error, {message}"),
                ctx: Some(json!({ "error": {} })),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields<'a>(value: Value, problems: &'a Problems) -> Fields<'a> {
        Fields::body(&Body::Json(value), problems).unwrap()
    }

    fn only(problems: &Problems) -> Value {
        let ApiError::Validation(list) = problems.finish().unwrap_err() else { panic!() };
        assert_eq!(list.len(), 1, "{list:?}");
        serde_json::to_value(&list[0]).unwrap()
    }

    #[test]
    fn numeric_strings_are_accepted_as_pydantic_accepts_them() {
        let problems = Problems::new();
        let body =
            fields(json!({"a": "9", "b": 7.0, "c": true, "d": " 12 ", "e": "3.0"}), &problems);
        assert_eq!(body.opt_int("a", int()), Some(9));
        assert_eq!(body.opt_int("b", int()), Some(7));
        assert_eq!(body.opt_int("c", int()), Some(1));
        assert_eq!(body.opt_int("d", int()), Some(12));
        assert_eq!(body.opt_int("e", int()), Some(3));
        assert_eq!(body.opt_int("absent", int()), None);
        assert!(problems.finish().is_ok());
    }

    #[test]
    fn an_out_of_range_value_names_the_field_and_the_bound() {
        let problems = Problems::new();
        fields(json!({"fps": 99}), &problems).opt_int("fps", int().ge(1).le(60));
        assert_eq!(
            only(&problems),
            json!({
                "type": "less_than_equal", "loc": ["body", "fps"],
                "msg": "Input should be less than or equal to 60", "input": 99, "ctx": {"le": 60}
            })
        );
    }

    /// The wording pydantic 2.14 gives for the same bounds.
    #[test]
    fn float_bounds_are_worded_as_pydantic_words_them() {
        let problems = Problems::new();
        let body = fields(json!({"a": 1.5, "b": 0, "c": 1, "d": 1}), &problems);
        body.opt_float("a", float().le(1.0));
        let problem = only(&problems);
        assert_eq!(problem["msg"], "Input should be less than or equal to 1");
        assert_eq!(problem["ctx"], json!({"le": 1.0}));
        body.opt_float("b", float().gt(0.0));
        assert_eq!(only(&problems)["msg"], "Input should be greater than 0");
        body.opt_float("c", float().le(0.5));
        assert_eq!(only(&problems)["msg"], "Input should be less than or equal to 0.5");
        body.opt_float("d", float().ge(1e16));
        assert_eq!(
            only(&problems)["msg"],
            "Input should be greater than or equal to 10000000000000000"
        );
        body.opt_float("d", float().le(1e-5));
        assert_eq!(only(&problems)["msg"], "Input should be less than or equal to 0.00001");
    }

    #[test]
    fn unparsable_and_wrongly_typed_integers_differ() {
        let problems = Problems::new();
        fields(json!({"fps": "fast"}), &problems).opt_int("fps", int());
        assert_eq!(only(&problems)["type"], "int_parsing");
        fields(json!({"fps": [1]}), &problems).opt_int("fps", int());
        assert_eq!(only(&problems)["type"], "int_type");
        fields(json!({"fps": 1.5}), &problems).opt_int("fps", int());
        assert_eq!(only(&problems)["type"], "int_from_float");
    }

    #[test]
    fn null_is_only_valid_for_an_optional_field() {
        let problems = Problems::new();
        let body = fields(json!({"fps": null}), &problems);
        assert_eq!(body.opt_int("fps", int()), None);
        assert!(body.has("fps"));
        assert!(problems.finish().is_ok());
        assert_eq!(body.int_or("fps", 15, int()), 15);
        assert_eq!(only(&problems)["type"], "int_type");
    }

    #[test]
    fn required_fields_report_missing_with_the_parent_as_input() {
        let problems = Problems::new();
        fields(json!({"other": 1}), &problems).req_str("name", text());
        assert_eq!(
            only(&problems),
            json!({"type": "missing", "loc": ["body", "name"], "msg": "Field required", "input": {"other": 1}})
        );
    }

    #[test]
    fn strings_are_not_coerced_from_numbers() {
        let problems = Problems::new();
        fields(json!({"name": 5}), &problems).opt_str("name", text());
        assert_eq!(only(&problems)["type"], "string_type");
    }

    #[test]
    fn booleans_accept_the_usual_spellings() {
        let problems = Problems::new();
        let body = fields(json!({"a": "yes", "b": 0, "c": "OFF", "d": "maybe"}), &problems);
        assert_eq!(body.opt_bool("a"), Some(true));
        assert_eq!(body.opt_bool("b"), Some(false));
        assert_eq!(body.opt_bool("c"), Some(false));
        assert_eq!(body.opt_bool("d"), None);
        assert_eq!(only(&problems)["type"], "bool_parsing");
    }

    #[test]
    fn literals_list_their_members() {
        let problems = Problems::new();
        fields(json!({"scope": "everything"}), &problems).literal_or(
            "scope",
            "all",
            &["local", "all"],
        );
        let problem = only(&problems);
        assert_eq!(problem["type"], "literal_error");
        assert_eq!(problem["msg"], "Input should be 'local' or 'all'");
        assert_eq!(expected(&["a", "b", "c"]), "'a', 'b' or 'c'");
    }

    #[test]
    fn extra_fields_can_be_forbidden() {
        let problems = Problems::new();
        fields(json!({"name": "x", "nope": 1}), &problems).forbid_extra(&["name", "roles"]);
        let problem = only(&problems);
        assert_eq!(problem["type"], "extra_forbidden");
        assert_eq!(problem["loc"], json!(["body", "nope"]));
    }

    #[test]
    fn nested_objects_extend_the_location() {
        let problems = Problems::new();
        let body = fields(json!({"stream": {"fps": 0}}), &problems);
        body.opt_object("stream").unwrap().opt_int("fps", int().ge(1));
        assert_eq!(only(&problems)["loc"], json!(["body", "stream", "fps"]));
    }

    #[test]
    fn a_missing_body_and_a_non_object_body_are_reported_at_body() {
        let problems = Problems::new();
        let Err(ApiError::Validation(list)) = Fields::body(&Body::Missing, &problems) else {
            panic!()
        };
        assert_eq!(list[0].kind, "missing");
        assert_eq!(list[0].loc, vec![Loc::from("body")]);
        let Err(ApiError::Validation(list)) = Fields::body(&Body::Json(json!([1])), &problems)
        else {
            panic!()
        };
        assert_eq!(list[0].kind, "model_attributes_type");
    }

    #[test]
    fn string_rules() {
        let problems = Problems::new();
        let body = fields(json!({"a": "", "b": "toolong", "c": "bad prefix!"}), &problems);
        body.opt_str("a", text().min(1));
        assert_eq!(only(&problems)["msg"], "String should have at least 1 character");
        body.opt_str("b", text().max(3));
        assert_eq!(only(&problems)["type"], "string_too_long");
        body.opt_str("c", text().pattern("^[A-Za-z0-9_-]+$"));
        assert_eq!(only(&problems)["type"], "string_pattern_mismatch");
    }
}
