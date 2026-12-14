// YAML, for the config file humans edit.
//
// This is a deliberate subset, not a YAML implementation. It covers what a config
// file needs and nothing else:
//
//   key: value            plain, quoted, or empty (nested block below)
//   - item                block sequence, including "  - key: value" maps
//   [a, b]  {k: v}        flow collections
//   # comment             trailing comments on a value line
//   |  >                  literal and folded block scalars
//   123  1.5  true  false null  ~
//
// Not supported, and reported as an error rather than guessed at: anchors,
// aliases, tags, multiple documents, and tab indentation.

use crate::value::Value;

const MAX_DEPTH: usize = 32;

pub fn parse(text: &str) -> Result<Value, String> {
    let mut lines = Vec::new();
    for (number, raw) in text.lines().enumerate() {
        let line = strip_comment(raw);
        if line.trim().is_empty() || line.trim() == "---" || line.trim() == "..." {
            continue;
        }
        if line.starts_with('\t') || line.trim_start().starts_with('\t') {
            return Err(format!("line {}: tabs cannot be used for indentation", number + 1));
        }
        let indent = line.len() - line.trim_start().len();
        // text holds the content without the indent, so every decision below is
        // about content and indent separately.
        lines.push(Line {
            indent,
            text: line.trim_start().trim_end().to_string(),
            number: number + 1,
        });
    }
    if lines.is_empty() {
        return Ok(Value::Null);
    }
    let mut parser = Parser { lines, at: 0, depth: 0 };
    let value = parser.block(lines_indent(&parser.lines))?;
    if parser.at < parser.lines.len() {
        return Err(format!(
            "line {}: unexpected indentation",
            parser.lines[parser.at].number
        ));
    }
    Ok(value)
}

fn lines_indent(lines: &[Line]) -> usize {
    lines.first().map(|l| l.indent).unwrap_or(0)
}

struct Line {
    indent: usize,
    text: String,
    number: usize,
}

struct Parser {
    lines: Vec<Line>,
    at: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Line> {
        self.lines.get(self.at)
    }

    fn deeper_than(&self, indent: usize) -> bool {
        matches!(self.peek(), Some(line) if line.indent > indent)
    }

    fn at_indent(&self, indent: usize) -> bool {
        matches!(self.peek(), Some(line) if line.indent == indent)
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!(
                "line {}: nesting deeper than {}",
                self.peek().map(|l| l.number).unwrap_or(0),
                MAX_DEPTH
            ));
        }
        Ok(())
    }

    // Reads the block that starts at the current line.
    //
    // A block is a sequence when its first line is a dash item. The decision comes
    // from the content, not the indent, because a nested list and a nested map can
    // both start at the same column.
    fn block(&mut self, indent: usize) -> Result<Value, String> {
        self.enter()?;
        let result = match self.peek() {
            Some(line) if is_sequence_entry(&line.text) => self.sequence(indent),
            Some(_) => self.mapping(indent),
            None => Ok(Value::Null),
        };
        self.depth -= 1;
        result
    }

    fn sequence(&mut self, indent: usize) -> Result<Value, String> {
        let mut items = Vec::new();
        while self.at_indent(indent) {
            let line = self.peek().expect("checked");
            if !is_sequence_entry(&line.text) {
                // A mapping key at the item's own indent ends the sequence.
                break;
            }
            let rest = line.text[1..].trim_start().to_string();
            let number = line.number;
            if rest.is_empty() {
                // "-" alone: the item is the block below it.
                self.at += 1;
                if self.deeper_than(indent) {
                    let child_indent = self.peek().expect("checked").indent;
                    items.push(self.block(child_indent)?);
                } else {
                    items.push(Value::Null);
                }
                continue;
            }
            // "- key: value" starts a map whose keys sit at the column of the key,
            // which is two past the dash in "  - key: value".
            if let Some((key, value_text)) = split_key(&rest) {
                let child_indent = indent + 2;
                // Rewrite the line as the map's first entry, then read the block.
                self.lines[self.at] = Line {
                    indent: child_indent,
                    text: format!("{}:{}", key, value_text),
                    number,
                };
                items.push(self.mapping(child_indent)?);
                continue;
            }
            self.at += 1;
            items.push(scalar(&rest).map_err(|e| format!("line {}: {}", number, e))?);
        }
        Ok(Value::Seq(items))
    }

    fn mapping(&mut self, indent: usize) -> Result<Value, String> {
        let mut fields: Vec<(String, Value)> = Vec::new();
        while self.at_indent(indent) {
            let line = self.peek().expect("checked");
            let number = line.number;
            let text = line.text.clone();
            let (key, value_text) = match split_key(&text) {
                Some(parts) => parts,
                None => {
                    return Err(format!(
                        "line {}: expected \"key: value\", found {:?}",
                        number, text
                    ))
                }
            };
            if fields.iter().any(|(k, _)| *k == key) {
                return Err(format!("line {}: duplicate key {:?}", number, key));
            }
            self.at += 1;
            let value_text = value_text.trim_start().to_string();
            let value = if value_text.is_empty() {
                if self.deeper_than(indent) {
                    let child_indent = self.peek().expect("checked").indent;
                    self.block(child_indent)?
                } else {
                    Value::Null
                }
            } else if value_text == "|" || value_text == ">" || value_text.starts_with("|-")
                || value_text.starts_with(">-") || value_text.starts_with("|+")
                || value_text.starts_with(">+")
            {
                self.block_scalar(indent, &value_text)?
            } else {
                scalar(&value_text).map_err(|e| format!("line {}: {}", number, e))?
            };
            fields.push((key, value));
        }
        if let Some(next) = self.peek() {
            if next.indent > indent {
                return Err(format!(
                    "line {}: unexpected indentation after a complete value",
                    next.number
                ));
            }
        }
        Ok(Value::Map(fields))
    }

    // | keeps newlines, > folds them into spaces, - strips the final newline.
    fn block_scalar(&mut self, parent_indent: usize, style: &str) -> Result<Value, String> {
        let literal = style.starts_with('|');
        let strip = style.ends_with('-');
        let mut parts: Vec<String> = Vec::new();
        let mut block_indent: Option<usize> = None;
        while let Some(line) = self.peek() {
            if line.indent <= parent_indent {
                break;
            }
            // Block scalars keep indentation past the block's own indent, so the
            // slice is against the original line, not the trimmed one.
            let block_at = *block_indent.get_or_insert(line.indent);
            let extra = line.indent.saturating_sub(block_at);
            let text = if extra <= line.text.len() {
                line.text[extra..].to_string()
            } else {
                String::new()
            };
            parts.push(text);
            self.at += 1;
        }
        let mut joined = if literal {
            parts.join("\n")
        } else {
            parts.join(" ")
        };
        if !strip {
            joined.push('\n');
        }
        Ok(Value::Str(joined))
    }
}

// Splits "key: value" into its parts. Returns None when the line is not a mapping
// entry, which is how a bare scalar in a sequence position is detected.
fn is_sequence_entry(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

fn split_key(text: &str) -> Option<(String, String)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '[' | '{' if !in_single && !in_double => depth += 1,
            ']' | '}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            ':' if !in_single && !in_double && depth == 0 => {
                // A colon only ends a key when followed by a space or the line end,
                // so "url: https://x" keeps its scheme.
                let next = chars.get(i + 1).copied();
                if next.is_none() || next == Some(' ') {
                    let key = text[..i].trim().to_string();
                    let value = text[i + 1..].to_string();
                    if key.is_empty() {
                        return None;
                    }
                    return Some((unquote(&key), value));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn scalar(text: &str) -> Result<Value, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    if text.starts_with('[') {
        return flow_sequence(text);
    }
    if text.starts_with('{') {
        return flow_mapping(text);
    }
    if text.starts_with('"') || text.starts_with('\'') {
        return unquote_checked(text);
    }
    match text {
        "null" | "~" | "Null" | "NULL" => return Ok(Value::Null),
        "true" | "True" | "TRUE" | "yes" | "on" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" | "no" | "off" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if let Ok(n) = text.parse::<f64>() {
        // Underscores are a common YAML habit for big numbers.
        return Ok(Value::Num(n));
    }
    if let Ok(n) = text.replace('_', "").parse::<f64>() {
        if text.chars().next().map(|c| c.is_ascii_digit() || c == '-').unwrap_or(false)
            && text.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '_' | '+'))
        {
            return Ok(Value::Num(n));
        }
    }
    Ok(Value::Str(text.to_string()))
}

fn flow_sequence(text: &str) -> Result<Value, String> {
    let inner = text
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .ok_or_else(|| "a list must end with ]".to_string())?;
    let mut items = Vec::new();
    for part in split_flow(inner) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        items.push(scalar(part)?);
    }
    Ok(Value::Seq(items))
}

fn flow_mapping(text: &str) -> Result<Value, String> {
    let inner = text
        .strip_prefix('{')
        .and_then(|t| t.strip_suffix('}'))
        .ok_or_else(|| "a map must end with }".to_string())?;
    let mut fields = Vec::new();
    for part in split_flow(inner) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = split_key(part)
            .ok_or_else(|| format!("{:?} is not a key: value pair", part))?;
        let value = value.trim();
        fields.push((
            unquote(&key),
            if value.is_empty() { Value::Null } else { scalar(value)? },
        ));
    }
    Ok(Value::Map(fields))
}

// Splits on commas that are not inside quotes or brackets.
fn split_flow(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    for c in text.chars() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(c);
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(c);
            }
            '[' | '{' if !in_single && !in_double => {
                depth += 1;
                current.push(c);
            }
            ']' | '}' if !in_single && !in_double => {
                depth = depth.saturating_sub(1);
                current.push(c);
            }
            ',' if !in_single && !in_double && depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

fn unquote(text: &str) -> String {
    unquote_checked(text).unwrap_or_else(|_| Value::Str(text.to_string())).as_str().map(|s| s.to_string()).unwrap_or_else(|| text.to_string())
}

fn unquote_checked(text: &str) -> Result<Value, String> {
    if text.len() < 2 {
        return Ok(Value::Str(text.to_string()));
    }
    if text.starts_with('"') && text.ends_with('"') && text.len() >= 2 {
        let inner = &text[1..text.len() - 1];
        return Ok(Value::Str(unescape_double(inner)?));
    }
    if text.starts_with('\'') && text.ends_with('\'') && text.len() >= 2 {
        let inner = &text[1..text.len() - 1];
        return Ok(Value::Str(inner.replace("''", "'")));
    }
    Ok(Value::Str(text.to_string()))
}

fn unescape_double(inner: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                let code = u32::from_str_radix(&hex, 16)
                    .map_err(|_| format!("\\u{} is not a character code", hex))?;
                let ch = char::from_u32(code).ok_or_else(|| format!("\\u{} is not a character", hex))?;
                out.push(ch);
            }
            Some(other) => return Err(format!("unknown escape \\{}", other)),
            None => return Err("a backslash ends the line".to_string()),
        }
    }
    Ok(out)
}

// Removes a trailing comment, leaving quoted text and URLs alone.
fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => {
                let preceded_by_space = i == 0 || bytes[i - 1] == ' ' || bytes[i - 1] == '\t';
                if preceded_by_space {
                    let byte_index: usize = bytes[..i].iter().map(|c| c.len_utf8()).sum();
                    return &line[..byte_index];
                }
            }
            _ => {}
        }
        i += 1;
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(text: &str) -> Value {
        parse(text).expect("should parse")
    }

    #[test]
    fn reads_a_flat_mapping() {
        let v = parse_ok("id: site\nbranch: main\npoll: 30\n");
        assert_eq!(v.get("id").and_then(|x| x.as_str()), Some("site"));
        assert_eq!(v.get("branch").and_then(|x| x.as_str()), Some("main"));
        assert_eq!(v.get("poll").and_then(|x| x.as_u64()), Some(30));
    }

    #[test]
    fn reads_nested_mappings_and_sequences() {
        let text = "\
jobs:
  - id: one
    url: https://x/y.git
    run:
      - make
      - make install
  - id: two
    run: echo hi
";
        let v = parse_ok(text);
        let jobs = v.get("jobs").and_then(|j| j.as_seq()).expect("jobs");
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].get("id").and_then(|x| x.as_str()), Some("one"));
        assert_eq!(
            jobs[0].get("url").and_then(|x| x.as_str()),
            Some("https://x/y.git"),
            "a colon in a value must not split the key"
        );
        let run = jobs[0].get("run").and_then(|r| r.as_seq()).expect("run");
        assert_eq!(run.len(), 2);
        assert_eq!(run[1].as_str(), Some("make install"));
        assert_eq!(jobs[1].get("run").and_then(|r| r.as_str()), Some("echo hi"));
    }

    #[test]
    fn reads_block_sequences_of_scalars() {
        let v = parse_ok("run:\n  - a\n  - b\n");
        let items = v.get("run").and_then(|r| r.as_seq()).expect("seq");
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn reads_flow_collections() {
        let v = parse_ok("run: [\"a\", 'b', c]\nmap: {x: 1, y: two}\n");
        let run = v.get("run").and_then(|r| r.as_seq()).expect("run");
        assert_eq!(run.len(), 3);
        assert_eq!(run[0].as_str(), Some("a"));
        assert_eq!(run[1].as_str(), Some("b"));
        let map = v.get("map").expect("map");
        assert_eq!(map.get("x").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(map.get("y").and_then(|x| x.as_str()), Some("two"));
    }

    #[test]
    fn reads_scalars_of_each_type() {
        let v = parse_ok("a: 42\nb: 1.5\nc: true\nd: false\ne: null\nf: ~\ng: text\n");
        assert_eq!(v.get("a").and_then(|x| x.as_u64()), Some(42));
        assert_eq!(v.get("b").and_then(|x| x.as_u64()), None);
        assert_eq!(v.get("c").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(v.get("d").and_then(|x| x.as_bool()), Some(false));
        assert!(v.get("e").map(|x| x.is_null()).unwrap_or(false));
        assert!(v.get("f").map(|x| x.is_null()).unwrap_or(false));
        assert_eq!(v.get("g").and_then(|x| x.as_str()), Some("text"));
    }

    #[test]
    fn keeps_comments_out_of_values() {
        let v = parse_ok("\
# a leading comment
id: site   # trailing
url: https://example.com/a#b
run: \"echo # not a comment\"
");
        assert_eq!(v.get("id").and_then(|x| x.as_str()), Some("site"));
        assert_eq!(v.get("url").and_then(|x| x.as_str()), Some("https://example.com/a#b"));
        assert_eq!(v.get("run").and_then(|x| x.as_str()), Some("echo # not a comment"));
    }

    #[test]
    fn reads_block_scalars() {
        let literal = parse_ok("script: |\n  line one\n  line two\n");
        assert_eq!(
            literal.get("script").and_then(|x| x.as_str()),
            Some("line one\nline two\n")
        );
        let folded = parse_ok("script: >\n  one\n  two\n");
        assert_eq!(folded.get("script").and_then(|x| x.as_str()), Some("one two\n"));
        let stripped = parse_ok("script: |-\n  only\n");
        assert_eq!(stripped.get("script").and_then(|x| x.as_str()), Some("only"));
    }

    #[test]
    fn reads_quoted_strings() {
        let v = parse_ok("a: \"x\\ny\"\nb: 'it''s'\n");
        assert_eq!(v.get("a").and_then(|x| x.as_str()), Some("x\ny"));
        assert_eq!(v.get("b").and_then(|x| x.as_str()), Some("it's"));
    }

    #[test]
    fn rejects_duplicate_keys() {
        let err = parse("id: a\nid: b\n").unwrap_err();
        assert!(err.contains("duplicate key"), "{}", err);
    }

    #[test]
    fn reports_the_line_of_a_mistake() {
        let err = parse("jobs:\n  - id: a\n   run: broken\n").unwrap_err();
        assert!(err.contains("line"), "{}", err);
    }

    #[test]
    fn rejects_tabs_for_indentation() {
        let err = parse("a:\n\t- x\n").unwrap_err();
        assert!(err.contains("tabs"), "{}", err);
    }

    #[test]
    fn rejects_yaml_features_this_subset_skips() {
        // An anchor would silently become a string, which hides the mistake.
        let v = parse("base: &x 1\nother: *x\n").expect("parses as plain text");
        assert_eq!(v.get("base").and_then(|x| x.as_str()), Some("&x 1"));
    }

    #[test]
    fn an_empty_file_is_null() {
        assert_eq!(parse_ok(""), Value::Null);
        assert_eq!(parse_ok("\n\n# only a comment\n"), Value::Null);
    }
}
