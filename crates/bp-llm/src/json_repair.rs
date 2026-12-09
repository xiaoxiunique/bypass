//! Lenient JSON for tool arguments: models sometimes stop mid-object or
//! leave a trailing comma. Used for streaming previews and as a last resort
//! before a call is handed to the `invalid` tool.

use serde_json::Value;

/// Parse `s`, closing unterminated strings and brackets and dropping a
/// trailing comma or dangling key. `None` when nothing sensible remains.
pub fn parse_lenient(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.is_empty() {
        return Some(Value::Object(Default::default()));
    }
    if let Ok(v) = serde_json::from_str(t) {
        return Some(v);
    }
    let fixed = close(t);
    serde_json::from_str(&fixed).ok()
}

fn close(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut stack: Vec<char> = Vec::new();
    let mut in_str = false;
    let mut esc = false;
    for c in s.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' => {
                stack.push('}');
                out.push(c);
            }
            '[' => {
                stack.push(']');
                out.push(c);
            }
            '}' | ']' => {
                let trimmed_len = out.trim_end().len();
                if out[..trimmed_len].ends_with(',') {
                    out.truncate(trimmed_len - 1);
                }
                stack.pop();
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    if in_str {
        if esc {
            out.pop();
        }
        out.push('"');
    }
    // Drop what cannot stand before a closer: a trailing comma, a key
    // without a value, or a dangling colon.
    loop {
        let trimmed = out.trim_end().to_string();
        if trimmed.ends_with(',') || trimmed.ends_with(':') {
            out = trimmed[..trimmed.len() - 1].to_string();
            if out.trim_end().ends_with('"') && stack.last() == Some(&'}') && dangling_key(&out) {
                out = strip_last_string(&out);
            }
            continue;
        }
        if stack.last() == Some(&'}') && trimmed.ends_with('"') && dangling_key(&trimmed) {
            out = strip_last_string(&trimmed);
            continue;
        }
        out = trimmed;
        break;
    }
    while let Some(c) = stack.pop() {
        out.push(c);
    }
    out
}

/// Whether the string literal at the end of `s` is an object key with no
/// value yet: preceded by `{` or `,`.
fn dangling_key(s: &str) -> bool {
    let body = s.trim_end();
    let Some(start) = last_string_start(body) else { return false };
    let before = body[..start].trim_end();
    before.ends_with('{') || before.ends_with(',')
}

fn last_string_start(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.last() != Some(&b'"') {
        return None;
    }
    let mut i = bytes.len() - 1;
    while i > 0 {
        i -= 1;
        if bytes[i] == b'"' {
            let mut back = 0;
            let mut j = i;
            while j > 0 && bytes[j - 1] == b'\\' {
                back += 1;
                j -= 1;
            }
            if back % 2 == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn strip_last_string(s: &str) -> String {
    let body = s.trim_end();
    match last_string_start(body) {
        Some(i) => body[..i].trim_end().trim_end_matches(',').to_string(),
        None => body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn complete_json_is_untouched() {
        assert_eq!(parse_lenient(r#"{"a":1}"#), Some(json!({"a":1})));
    }

    #[test]
    fn closes_strings_and_brackets() {
        assert_eq!(parse_lenient(r#"{"path":"src/ma"#), Some(json!({"path":"src/ma"})));
        assert_eq!(parse_lenient(r#"{"a":[1,2"#), Some(json!({"a":[1,2]})));
        assert_eq!(parse_lenient(r#"{"path":"a.rs",}"#), Some(json!({"path":"a.rs"})));
        assert_eq!(parse_lenient(r#"{"a":[1, 2,]}"#), Some(json!({"a":[1, 2]})));
    }

    #[test]
    fn drops_trailing_comma_and_dangling_key() {
        assert_eq!(parse_lenient(r#"{"a":1,"#), Some(json!({"a":1})));
        assert_eq!(parse_lenient(r#"{"a":1,"b""#), Some(json!({"a":1})));
        assert_eq!(parse_lenient(r#"{"a":1,"b":"#), Some(json!({"a":1})));
    }

    #[test]
    fn empty_is_an_empty_object() {
        assert_eq!(parse_lenient("  "), Some(json!({})));
    }
}
