//! Syntax colour for code previews (diffs, written files), one line at a
//! time: keywords, strings, comments, numbers, called functions and type
//! names for the six languages bp is used with. A syntax-definition engine
//! would cost megabytes of memory; a diff preview needs only this. Strings
//! and block comments spanning lines are not followed.

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lang {
    Rust,
    Go,
    Python,
    Script,
    Swift,
    Dart,
    Plain,
}

impl Lang {
    pub fn of(path: &str) -> Lang {
        match path.rsplit('.').next().unwrap_or("") {
            "rs" => Lang::Rust,
            "go" => Lang::Go,
            "py" | "pyi" => Lang::Python,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Lang::Script,
            "swift" => Lang::Swift,
            "dart" => Lang::Dart,
            _ => Lang::Plain,
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Lang::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
                "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while",
            ],
            Lang::Go => &[
                "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "false", "for", "func", "go", "goto", "if", "import", "interface", "map", "nil", "package", "range",
                "return", "select", "struct", "switch", "true", "type", "var",
            ],
            Lang::Python => &[
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda",
                "None", "nonlocal", "not", "or", "pass", "raise", "return", "self", "True", "try", "while", "with", "yield",
            ],
            Lang::Script => &[
                "as", "async", "await", "break", "case", "catch", "class", "const", "continue", "default", "delete", "do", "else", "enum", "export", "extends", "false", "finally", "for", "from", "function", "if",
                "implements", "import", "in", "instanceof", "interface", "let", "new", "null", "of", "private", "protected", "public", "readonly", "return", "static", "super", "switch", "this", "throw", "true",
                "try", "type", "typeof", "undefined", "var", "void", "while", "yield",
            ],
            Lang::Swift => &[
                "as", "async", "await", "break", "case", "catch", "class", "continue", "default", "defer", "do", "else", "enum", "extension", "false", "for", "func", "guard", "if", "import", "in", "init", "let",
                "nil", "private", "protocol", "public", "return", "self", "Self", "static", "struct", "switch", "throw", "throws", "true", "try", "var", "where", "while",
            ],
            Lang::Dart => &[
                "abstract", "as", "async", "await", "break", "case", "catch", "class", "const", "continue", "default", "else", "enum", "extends", "false", "final", "for", "if", "import", "in", "is", "late", "new",
                "null", "required", "return", "static", "super", "switch", "this", "throw", "true", "try", "var", "void", "while", "with",
            ],
            Lang::Plain => &[],
        }
    }

    fn comment(self) -> &'static str {
        match self {
            Lang::Python => "#",
            Lang::Plain => "\0",
            _ => "//",
        }
    }
}

/// `text` split into coloured pieces that join back to it exactly.
pub fn line(lang: Lang, text: &str) -> Vec<(String, Style)> {
    if lang == Lang::Plain {
        return vec![(text.to_string(), Style::default())];
    }
    let comment = Style::default().fg(Color::DarkGray);
    let t = text.trim_start();
    if t.starts_with("/*") || t.starts_with("* ") || t == "*" || t.starts_with("*/") {
        return vec![(text.to_string(), comment)];
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<(String, Style)> = Vec::new();
    let push = |out: &mut Vec<(String, Style)>, s: String, st: Style| match out.last_mut() {
        Some((prev, ps)) if *ps == st => prev.push_str(&s),
        _ => out.push((s, st)),
    };
    let marker: Vec<char> = lang.comment().chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if chars[i..].starts_with(&marker) {
            push(&mut out, chars[i..].iter().collect(), comment);
            break;
        }
        if c == '"' || c == '\'' || c == '`' {
            // Rust lifetimes ('a) and chars ('x') look alike; a quote with
            // no closing one on the line is left alone.
            // Escaped only after an odd run of backslashes ("a\\" ends).
            let close = chars[i + 1..]
                .iter()
                .enumerate()
                .find(|(k, &q)| q == c && chars[i + 1..i + 1 + k].iter().rev().take_while(|&&b| b == '\\').count() % 2 == 0)
                .map(|(k, _)| i + 1 + k);
            if let Some(end) = close.filter(|_| !(lang == Lang::Rust && c == '\'' && chars.get(i + 2) != Some(&'\'') && chars.get(i + 1) != Some(&'\\'))) {
                push(&mut out, chars[i..=end].iter().collect(), Style::default().fg(Color::Green));
                i = end + 1;
                continue;
            }
        }
        if c.is_ascii_digit() && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_')) {
            let end = (i..chars.len()).find(|&k| !(chars[k].is_ascii_alphanumeric() || chars[k] == '.' || chars[k] == '_')).unwrap_or(chars.len());
            push(&mut out, chars[i..end].iter().collect(), Style::default().fg(Color::Magenta));
            i = end;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let end = (i..chars.len()).find(|&k| !(chars[k].is_alphanumeric() || chars[k] == '_')).unwrap_or(chars.len());
            let word: String = chars[i..end].iter().collect();
            let next = chars[end..].iter().find(|c| !c.is_whitespace());
            let style = if lang.keywords().contains(&word.as_str()) {
                Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)
            } else if next == Some(&'(') || (lang == Lang::Rust && next == Some(&'!')) {
                Style::default().fg(Color::Cyan)
            } else if word.chars().next().is_some_and(char::is_uppercase) {
                Style::default().fg(Color::Blue)
            } else {
                Style::default()
            };
            push(&mut out, word, style);
            i = end;
            continue;
        }
        push(&mut out, c.to_string(), Style::default());
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(lang: Lang, text: &str) -> Vec<(String, Option<Color>)> {
        line(lang, text).into_iter().map(|(t, s)| (t, s.fg)).collect()
    }

    #[test]
    fn rust_line() {
        let k = kinds(Lang::Rust, r#"    let p = config_dir().join("config.toml"); // where"#);
        assert!(k.contains(&("let".into(), Some(Color::Magenta))));
        assert!(k.contains(&("config_dir".into(), Some(Color::Cyan))));
        assert!(k.contains(&("\"config.toml\"".into(), Some(Color::Green))));
        assert!(k.contains(&("// where".into(), Some(Color::DarkGray))));
        assert_eq!(k.iter().map(|(t, _)| t.as_str()).collect::<String>(), r#"    let p = config_dir().join("config.toml"); // where"#);
    }

    #[test]
    fn a_string_ending_in_an_escaped_backslash_closes() {
        let k = kinds(Lang::Rust, r#"let s = "dir\\"; let n = 1;"#);
        assert!(k.contains(&(r#""dir\\""#.into(), Some(Color::Green))));
        assert!(k.contains(&("1".into(), Some(Color::Magenta))));
        let k = kinds(Lang::Rust, r#"let q = "say \"hi\"";"#);
        assert!(k.contains(&(r#""say \"hi\"""#.into(), Some(Color::Green))));
    }

    #[test]
    fn lifetimes_are_not_strings_and_python_comments_hash() {
        let k = kinds(Lang::Rust, "fn f<'a>(x: &'a str) -> Result<u8, Error>");
        assert!(!k.iter().any(|(_, c)| *c == Some(Color::Green)));
        assert!(k.contains(&("Result".into(), Some(Color::Blue))));
        let p = kinds(Lang::Python, "def f(x):  # note");
        assert_eq!(p.last().unwrap(), &("# note".to_string(), Some(Color::DarkGray)));
    }
}
