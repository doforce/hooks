// JSON syntax. Turns text into the shared Value tree.
//
// The daemon writes JSON itself (state, events, run records) and reads it back, so
// this parser is the only JSON reader in the program. Comments are tolerated
// because state files are occasionally hand-inspected and edited.

use crate::value::Value;

pub fn parse(text: &str) -> Result<Value, String> {
    let mut p = Parser { bytes: text.as_bytes(), at: 0, depth: 0 };
    let value = p.value()?;
    p.skip_space();
    if p.at != p.bytes.len() {
        return Err(format!("trailing input at byte {}", p.at));
    }
    Ok(value)
}

const MAX_DEPTH: usize = 32;

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_space(&mut self) {
        loop {
            while self.at < self.bytes.len() && self.bytes[self.at].is_ascii_whitespace() {
                self.at += 1;
            }
            let line_comment = self.bytes[self.at..].starts_with(b"//");
            let hash_comment = self.bytes.get(self.at) == Some(&b'#');
            if !line_comment && !hash_comment {
                return;
            }
            while self.at < self.bytes.len() && self.bytes[self.at] != b'\n' {
                self.at += 1;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn expect(&mut self, literal: &str) -> Result<(), String> {
        if self.bytes[self.at..].starts_with(literal.as_bytes()) {
            self.at += literal.len();
            Ok(())
        } else {
            Err(format!("expected {:?} at byte {}", literal, self.at))
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        self.skip_space();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => {
                self.expect("true")?;
                Ok(Value::Bool(true))
            }
            Some(b'f') => {
                self.expect("false")?;
                Ok(Value::Bool(false))
            }
            Some(b'n') => {
                self.expect("null")?;
                Ok(Value::Null)
            }
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(c) => Err(format!("unexpected {:?} at byte {}", c as char, self.at)),
            None => Err("unexpected end of input".to_string()),
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!("nesting deeper than {} at byte {}", MAX_DEPTH, self.at));
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Value, String> {
        self.enter()?;
        self.at += 1;
        let mut fields = Vec::new();
        self.skip_space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            self.depth -= 1;
            return Ok(Value::Map(fields));
        }
        loop {
            self.skip_space();
            let key = self.string()?;
            self.skip_space();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after key {:?} at byte {}", key, self.at));
            }
            self.at += 1;
            let value = self.value()?;
            fields.push((key, value));
            self.skip_space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(Value::Map(fields));
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.at)),
            }
        }
    }

    fn array(&mut self) -> Result<Value, String> {
        self.enter()?;
        self.at += 1;
        let mut items = Vec::new();
        self.skip_space();
        if self.peek() == Some(b']') {
            self.at += 1;
            self.depth -= 1;
            return Ok(Value::Seq(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(Value::Seq(items));
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.at)),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected a string at byte {}", self.at));
        }
        self.at += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or_else(|| "unterminated string".to_string())?;
            match c {
                b'"' => {
                    self.at += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.at += 1;
                    let escape = self.peek().ok_or_else(|| "truncated escape".to_string())?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&hi) {
                                if self.bytes[self.at..].starts_with(b"\\u") {
                                    self.at += 2;
                                    let lo = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&lo) {
                                        return Err(format!("bad low surrogate \\u{:04x}", lo));
                                    }
                                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                } else {
                                    return Err("lone high surrogate".to_string());
                                }
                            } else {
                                hi
                            };
                            let ch = char::from_u32(code)
                                .ok_or_else(|| format!("\\u{:04x} is not a character", code))?;
                            out.push(ch);
                        }
                        other => return Err(format!("unknown escape \\{}", other as char)),
                    }
                }
                c if c < 0x80 => {
                    out.push(c as char);
                    self.at += 1;
                }
                _ => {
                    let start = self.at;
                    let mut end = self.at + 1;
                    while end < self.bytes.len() && (self.bytes[end] & 0xC0) == 0x80 {
                        end += 1;
                    }
                    let chunk = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| format!("invalid UTF-8 at byte {}", start))?;
                    out.push_str(chunk);
                    self.at = end;
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let mut code = 0u32;
        for _ in 0..4 {
            let b = self.peek().ok_or_else(|| "truncated \\u escape".to_string())?;
            let digit = (b as char)
                .to_digit(16)
                .ok_or_else(|| format!("\\u escape needs 4 hex digits at byte {}", self.at))?;
            code = code * 16 + digit;
            self.at += 1;
        }
        Ok(code)
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.at += 1;
            } else {
                break;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).expect("ascii");
        text.parse::<f64>()
            .map(Value::Num)
            .map_err(|_| format!("{:?} is not a number", text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::write_json;

    fn parse_ok(text: &str) -> Value {
        parse(text).expect("should parse")
    }

    #[test]
    fn parses_scalars() {
        assert_eq!(parse_ok("null"), Value::Null);
        assert_eq!(parse_ok(" true "), Value::Bool(true));
        assert_eq!(parse_ok("-12"), Value::Num(-12.0));
        assert_eq!(parse_ok("1.5e3"), Value::Num(1500.0));
        assert_eq!(parse_ok("\"hi\""), Value::Str("hi".to_string()));
    }

    #[test]
    fn parses_nested_structures() {
        let v = parse_ok(r#"{"jobs": [{"id": "a", "run": ["x", "y"]}]}"#);
        let jobs = v.get("jobs").and_then(|j| j.as_seq()).expect("jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].get("id").and_then(|i| i.as_str()), Some("a"));
        let run = jobs[0].get("run").and_then(|r| r.as_seq()).expect("run");
        assert_eq!(run.len(), 2);
        assert_eq!(run[1].as_str(), Some("y"));
    }

    #[test]
    fn skips_line_comments() {
        let text = "{\n  // a job\n  \"id\": \"a\", # trailing\n  \"n\": 1\n}";
        let v = parse_ok(text);
        assert_eq!(v.get("id").and_then(|i| i.as_str()), Some("a"));
        assert_eq!(v.get("n").and_then(|n| n.as_u64()), Some(1));
    }

    #[test]
    fn decodes_escapes_and_surrogates() {
        assert!(parse(r#""a\q""#).is_err());
        assert_eq!(parse_ok(r#""a\nb""#), Value::Str("a\nb".to_string()));
        assert_eq!(parse_ok(r#""\u00e9""#), Value::Str("é".to_string()));
        assert_eq!(parse_ok(r#""\ud83d\ude00""#), Value::Str("😀".to_string()));
        assert!(parse(r#""\ud83d""#).is_err());
    }

    #[test]
    fn keeps_utf8_bytes_intact() {
        assert_eq!(parse_ok("\"中文 ✓\""), Value::Str("中文 ✓".to_string()));
    }

    #[test]
    fn rejects_malformed_input() {
        for bad in [
            "",
            "{",
            "{\"a\"}",
            "{\"a\": }",
            "[1,]",
            "{} extra",
            "\"unterminated",
            "{\"a\": 1} {\"b\": 2}",
        ] {
            assert!(parse(bad).is_err(), "{:?} should fail", bad);
        }
    }

    #[test]
    fn rejects_deep_nesting() {
        let deep = "[".repeat(MAX_DEPTH + 5);
        assert!(parse(&deep).is_err());
    }

    #[test]
    fn round_trips_through_the_writer() {
        let original = r#"{"a":[1,2,{"b":"x\ny"}],"c":true,"d":null}"#;
        let value = parse_ok(original);
        let mut out = String::new();
        write_json(&value, &mut out);
        assert_eq!(parse_ok(&out), value);
    }
}
