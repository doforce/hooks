// One in-memory value tree, shared by the two syntaxes we read and write.
//
// Human-edited files (config) are YAML. Machine-written files (state, events, run
// records) stay JSON, because a compact line of JSON is what a log reader wants.
// Keeping one model means neither parser has its own vocabulary.

use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Seq(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Num(n) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    #[cfg(test)]
    pub fn as_seq(&self) -> Option<&[Value]> {
        match self {
            Value::Seq(items) => Some(items),
            _ => None,
        }
    }

    pub fn fields(&self) -> Option<&[(String, Value)]> {
        match self {
            Value::Map(fields) => Some(fields),
            _ => None,
        }
    }

    // Used in error messages, so a type mismatch says what it actually got.
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "nothing",
            Value::Bool(_) => "true/false",
            Value::Num(_) => "a number",
            Value::Str(_) => "text",
            Value::Seq(_) => "a list",
            Value::Map(_) => "a map",
        }
    }
}

// Compact one-line JSON. Used for state files, run records, and event lines.
pub fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Num(n) => {
            if n.fract() == 0.0 && n.abs() < 1e15 {
                let _ = write!(out, "{}", *n as i64);
            } else {
                let _ = write!(out, "{}", n);
            }
        }
        Value::Str(s) => write_json_str(s, out),
        Value::Seq(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Map(fields) => {
            out.push('{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_str(k, out);
                out.push(':');
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

pub fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        Value::Map(vec![
            ("a".into(), Value::Seq(vec![Value::Num(1.0), Value::Num(2.0)])),
            ("b".into(), Value::Str("x\ny".into())),
            ("c".into(), Value::Bool(true)),
            ("d".into(), Value::Null),
        ])
    }

    #[test]
    fn writes_compact_json() {
        let mut out = String::new();
        write_json(&sample(), &mut out);
        assert_eq!(out, r#"{"a":[1,2],"b":"x\ny","c":true,"d":null}"#);
        assert!(!out.contains('\n'));
    }

    #[test]
    fn escapes_control_characters() {
        let mut out = String::new();
        write_json(&Value::Str("a\u{1}b\"c".into()), &mut out);
        assert_eq!(out, r#""a\u0001b\"c""#);
    }

    #[test]
    fn accessors_return_none_for_the_wrong_shape() {
        let v = Value::Str("s".into());
        assert!(v.get("x").is_none());
        assert!(v.as_u64().is_none());
        assert!(v.as_bool().is_none());
        assert!(v.as_seq().is_none());
        assert!(v.fields().is_none());
        assert!(v.as_str().is_some());
    }

    #[test]
    fn whole_numbers_survive_the_round_trip() {
        let mut out = String::new();
        write_json(&Value::Num(42.0), &mut out);
        assert_eq!(out, "42");
    }
}
