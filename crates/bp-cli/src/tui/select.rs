//! Selecting transcript text with the mouse: a plain drag marks it (the
//! terminal's own selection needs Option, since bp takes the mouse for
//! scrolling), and letting go copies it to the clipboard.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// A cell of the transcript area: (row, column), from its top left.
pub type Pos = (u16, u16);

/// `a` and `b` in reading order.
pub fn ordered(a: Pos, b: Pos) -> (Pos, Pos) {
    if a <= b { (a, b) } else { (b, a) }
}

/// The columns `[from, to)` of `line` as text, by display width (a wide
/// character counts two and is kept whole when it starts inside).
fn cols(line: &str, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut at = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if at >= to {
            break;
        }
        if at >= from {
            out.push(c);
        }
        at += w;
    }
    out
}

/// The text between two cells of `rows` (the transcript as shown), both
/// ends included, each line's trailing spaces dropped.
pub fn text_of(rows: &[String], a: Pos, b: Pos) -> String {
    let ((r0, c0), (r1, c1)) = ordered(a, b);
    let mut lines = Vec::new();
    for r in r0..=r1 {
        let Some(line) = rows.get(r as usize) else { break };
        let from = if r == r0 { c0 as usize } else { 0 };
        let to = if r == r1 { c1 as usize + 1 } else { usize::MAX };
        lines.push(cols(line, from, to).trim_end().to_string());
    }
    lines.join("\n").trim_end().to_string()
}

/// `line` with its columns `[from, to)` reversed.
pub fn highlight(line: Line<'static>, from: usize, to: usize) -> Line<'static> {
    let mut out = Vec::new();
    let mut at = 0;
    for span in line.spans {
        let (mut plain, mut marked) = (String::new(), String::new());
        let mut pieces: Vec<Span<'static>> = Vec::new();
        for c in span.content.chars() {
            let inside = at >= from && at < to;
            if inside {
                if !plain.is_empty() {
                    pieces.push(Span::styled(std::mem::take(&mut plain), span.style));
                }
                marked.push(c);
            } else {
                if !marked.is_empty() {
                    pieces.push(Span::styled(std::mem::take(&mut marked), span.style.add_modifier(Modifier::REVERSED)));
                }
                plain.push(c);
            }
            at += c.width().unwrap_or(0);
        }
        if !plain.is_empty() {
            pieces.push(Span::styled(plain, span.style));
        }
        if !marked.is_empty() {
            pieces.push(Span::styled(marked, span.style.add_modifier(Modifier::REVERSED)));
        }
        out.extend(pieces);
    }
    Line::from(out)
}

/// Puts `text` on the clipboard: `pbcopy` where there is one, else the
/// terminal's own (OSC 52).
pub fn copy(text: &str) -> bool {
    use std::io::Write;
    if let Ok(mut child) = std::process::Command::new("pbcopy").stdin(std::process::Stdio::piped()).spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        return child.wait().is_ok_and(|s| s.success());
    }
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes())).and_then(|_| out.flush()).is_ok()
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            s.push(if i <= chunk.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_between_two_cells_by_display_width() {
        let rows = vec!["  hello world   ".to_string(), "  第二行文字".to_string(), "  third".to_string()];
        assert_eq!(text_of(&rows, (0, 2), (0, 6)), "hello");
        assert_eq!(text_of(&rows, (0, 8), (1, 5)), "world\n  第二", "a wide character counts two columns");
        assert_eq!(text_of(&rows, (2, 6), (0, 8)), "world\n  第二行文字\n  third", "dragged backwards");
    }

    #[test]
    fn highlight_reverses_only_the_columns() {
        let l = highlight(Line::from(vec![Span::raw("ab"), Span::raw("cd")]), 1, 3);
        let marked: String = l.spans.iter().filter(|s| s.style.add_modifier.contains(Modifier::REVERSED)).map(|s| s.content.to_string()).collect();
        assert_eq!(marked, "bc");
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b"hi"), "aGk=");
        assert_eq!(base64("你好".as_bytes()), "5L2g5aW9");
    }
}
