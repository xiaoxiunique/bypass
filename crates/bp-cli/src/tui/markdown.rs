//! Markdown to styled, wrapped lines for the transcript: headings,
//! emphasis, inline and fenced code, lists (nested, ordered, tasks),
//! quotes, links, rules and tables. Unclosed markup while streaming just
//! shows as text until it closes.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// Code in the theme's cyan: every colour bp uses comes from the
/// terminal's palette, so a themed terminal keeps its look.
fn code_style() -> Style {
    Style::default().fg(Color::Cyan)
}

struct List {
    next: Option<u64>,
}

struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<String>>,
    cell: String,
    head_rows: usize,
}

struct Renderer {
    width: usize,
    out: Vec<Line<'static>>,
    /// Inline text of the block being built.
    spans: Vec<(String, Style)>,
    styles: Vec<Style>,
    lists: Vec<List>,
    quote: usize,
    /// Marker for the first line of the current list item ("• ", "1. ").
    marker: Option<String>,
    code: Option<String>,
    table: Option<Table>,
    link: Vec<String>,
    /// A blank line goes before the next block.
    gap: bool,
}

/// `text` rendered to lines at most `width` columns wide.
pub fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut r = Renderer {
        width: width.max(8),
        out: Vec::new(),
        spans: Vec::new(),
        styles: Vec::new(),
        lists: Vec::new(),
        quote: 0,
        marker: None,
        code: None,
        table: None,
        link: Vec::new(),
        gap: false,
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(text, opts) {
        r.event(ev);
    }
    r.flush();
    if let Some(code) = r.code.take() {
        r.code_block(&code);
    }
    r.out
}

impl Renderer {
    fn style(&self) -> Style {
        self.styles.iter().fold(Style::default(), |a, s| a.patch(*s))
    }

    fn push_text(&mut self, t: &str, style: Style) {
        if let Some(tb) = &mut self.table {
            tb.cell.push_str(t);
            return;
        }
        if let Some(c) = &mut self.code {
            c.push_str(t);
            return;
        }
        self.spans.push((t.to_string(), style));
    }

    /// Prefixes for the first and the following lines of a block.
    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let quote = Span::styled("│ ".repeat(self.quote), dim());
        let indent = "  ".repeat(self.lists.len().saturating_sub(1));
        let marker = self.marker.take();
        let mark_w = if self.lists.is_empty() { 0 } else { marker.as_deref().map(|m| m.width()).unwrap_or(2).max(2) };
        let first = match marker {
            Some(m) => vec![quote.clone(), Span::raw(indent.clone()), Span::styled(m, Style::default().fg(Color::Cyan))],
            None => vec![quote.clone(), Span::raw(format!("{indent}{}", " ".repeat(mark_w)))],
        };
        let rest = vec![quote, Span::raw(format!("{indent}{}", " ".repeat(mark_w)))];
        (first, rest)
    }

    fn blank(&mut self) {
        if self.gap && !self.out.is_empty() {
            if self.quote > 0 {
                self.out.push(Line::from(Span::styled("│ ".repeat(self.quote), dim())));
            } else {
                self.out.push(Line::raw(""));
            }
        }
        self.gap = false;
    }

    /// Emits the pending inline text as one wrapped block.
    fn flush(&mut self) {
        if self.spans.iter().all(|(t, _)| t.trim().is_empty()) {
            self.spans.clear();
            return;
        }
        self.blank();
        let (first, rest) = self.prefixes();
        let pw = first.iter().map(|s| s.content.width()).sum::<usize>();
        let avail = self.width.saturating_sub(pw).max(4);
        let spans = std::mem::take(&mut self.spans);
        for (i, l) in wrap_spans(&spans, avail).into_iter().enumerate() {
            let mut line = if i == 0 { first.clone() } else { rest.clone() };
            line.extend(l);
            self.out.push(Line::from(line));
        }
    }

    fn code_block(&mut self, code: &str) {
        self.blank();
        let (_, rest) = self.prefixes();
        let pw = rest.iter().map(|s| s.content.width()).sum::<usize>() + 2;
        let avail = self.width.saturating_sub(pw).max(4);
        for raw in code.trim_end_matches('\n').split('\n') {
            for l in super::view::wrap(raw, avail) {
                let mut line = rest.clone();
                line.push(Span::raw("  "));
                line.push(Span::styled(l, code_style()));
                self.out.push(Line::from(line));
            }
        }
        self.gap = true;
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => {
                let s = self.style();
                self.push_text(&t, s);
            }
            Event::Code(t) => {
                let s = self.style().patch(code_style());
                self.push_text(&t, s);
            }
            Event::SoftBreak => self.push_text(" ", Style::default()),
            Event::HardBreak => self.push_text("\n", Style::default()),
            Event::Html(t) | Event::InlineHtml(t) => {
                let t = t.trim_end_matches('\n').to_string();
                self.push_text(&t, dim());
            }
            Event::Rule => {
                self.flush();
                self.blank();
                self.out.push(Line::styled("─".repeat(self.width.min(40)), dim()));
                self.gap = true;
            }
            Event::TaskListMarker(done) => {
                let m = if done { "☑ " } else { "☐ " };
                self.marker = Some(m.into());
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.flush(),
            Tag::Heading { level, .. } => {
                self.flush();
                let s = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                    _ => Style::default().add_modifier(Modifier::BOLD),
                };
                self.styles.push(s);
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.blank();
                self.quote += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                if let CodeBlockKind::Fenced(lang) = kind {
                    if !lang.is_empty() {
                        self.blank();
                        let (_, rest) = self.prefixes();
                        let mut line = rest;
                        line.push(Span::styled(format!("  {lang}"), dim()));
                        self.out.push(Line::from(line));
                    }
                }
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.is_empty() {
                    self.blank();
                }
                self.lists.push(List { next: start });
            }
            Tag::Item => {
                self.flush();
                let m = match self.lists.last_mut().and_then(|l| l.next.as_mut()) {
                    Some(n) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    None => "• ".into(),
                };
                self.marker = Some(m);
            }
            Tag::Emphasis => self.styles.push(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(Style::default().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.styles.push(Style::default().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.styles.push(Style::default().fg(Color::Cyan).add_modifier(Modifier::UNDERLINED));
                self.link.push(dest_url.to_string());
            }
            Tag::Table(aligns) => {
                self.flush();
                self.table = Some(Table { aligns, rows: Vec::new(), cell: String::new(), head_rows: 0 });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.gap = self.lists.is_empty();
            }
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.flush();
                self.gap = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.gap = true;
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.code_block(&code);
                }
                if !self.lists.is_empty() {
                    self.gap = false;
                }
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                self.gap = self.lists.is_empty();
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                let url = self.link.pop().unwrap_or_default();
                let shown = self.spans.last().map(|(t, _)| t.clone()).unwrap_or_default();
                if !url.is_empty() && shown != url && !url.starts_with('#') {
                    self.push_text(&format!(" ({url})"), dim());
                }
            }
            TagEnd::TableCell => {
                if let Some(t) = &mut self.table {
                    let cell = std::mem::take(&mut t.cell);
                    if let Some(row) = t.rows.last_mut() {
                        row.push(cell.trim().to_string());
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.head_rows = t.rows.len();
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.table(t);
                }
            }
            _ => {}
        }
    }

    fn table(&mut self, t: Table) {
        self.blank();
        let cols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let mut widths: Vec<usize> = (0..cols).map(|c| t.rows.iter().filter_map(|r| r.get(c)).map(|s| s.width()).max().unwrap_or(0).max(1)).collect();
        // Borders take 3 columns per cell plus one; shrink the widest
        // columns until the table fits.
        let budget = self.width.saturating_sub(3 * cols + 1).max(cols * 3);
        while widths.iter().sum::<usize>() > budget {
            let (i, w) = widths.iter().enumerate().max_by_key(|(_, w)| **w).map(|(i, w)| (i, *w)).unwrap();
            if w <= 3 {
                break;
            }
            widths[i] = w - 1;
        }
        let border = |l: &str, m: &str, r: &str| {
            let segs: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            Line::styled(format!("{l}{}{r}", segs.join(m)), dim())
        };
        self.out.push(border("┌", "┬", "┐"));
        for (ri, row) in t.rows.iter().enumerate() {
            let cells: Vec<Vec<String>> = (0..cols).map(|c| super::view::wrap(row.get(c).map(String::as_str).unwrap_or(""), widths[c])).collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            let head = ri < t.head_rows;
            for li in 0..height {
                let mut spans = vec![Span::styled("│", dim())];
                for (c, lines) in cells.iter().enumerate() {
                    let text = lines.get(li).map(String::as_str).unwrap_or("");
                    let pad = widths[c].saturating_sub(text.width());
                    let (l, r) = match t.aligns.get(c) {
                        Some(Alignment::Right) => (pad, 0),
                        Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                        _ => (0, pad),
                    };
                    let style = if head { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
                    spans.push(Span::raw(format!(" {}", " ".repeat(l))));
                    spans.push(Span::styled(text.to_string(), style));
                    spans.push(Span::raw(format!("{} ", " ".repeat(r))));
                    spans.push(Span::styled("│", dim()));
                }
                self.out.push(Line::from(spans));
            }
            if head && ri + 1 == t.head_rows {
                self.out.push(border("├", "┼", "┤"));
            }
        }
        self.out.push(border("└", "┴", "┘"));
        self.gap = true;
    }
}

/// Styled text wrapped to `width` columns: at spaces for words, anywhere
/// in CJK runs, `\n` forces a break.
pub(super) fn wrap_spans(spans: &[(String, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut w = 0usize;
    let push = |lines: &mut Vec<Vec<Span<'static>>>, s: &str, style: Style| {
        let line = lines.last_mut().unwrap();
        match line.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push_str(s),
            _ => line.push(Span::styled(s.to_string(), style)),
        }
    };
    let newline = |lines: &mut Vec<Vec<Span<'static>>>, w: &mut usize| {
        if let Some(last) = lines.last_mut().unwrap().last_mut() {
            let t = last.content.trim_end().to_string();
            last.content = t.into();
        }
        lines.push(Vec::new());
        *w = 0;
    };
    for (text, style) in spans {
        for (pi, piece) in text.split('\n').enumerate() {
            if pi > 0 {
                newline(&mut lines, &mut w);
            }
            for word in piece.split_inclusive(' ') {
                let ww = word.width();
                let wide = word.chars().any(|c| c.width().unwrap_or(0) > 1);
                if w + ww <= width {
                    // Spaces that would start a wrapped line are dropped;
                    // a line's own indentation (code) is kept.
                    if !(w == 0 && lines.len() > 1 && word.trim().is_empty()) {
                        push(&mut lines, word, *style);
                        w += ww;
                    }
                    continue;
                }
                if !wide && ww <= width && w > 0 {
                    newline(&mut lines, &mut w);
                    push(&mut lines, word.trim_start(), *style);
                    w += word.trim_start().width();
                    continue;
                }
                for c in word.chars() {
                    let cw = c.width().unwrap_or(0);
                    if w + cw > width {
                        newline(&mut lines, &mut w);
                        if c == ' ' {
                            continue;
                        }
                    }
                    push(&mut lines, c.encode_utf8(&mut [0; 4]), *style);
                    w += cw;
                }
            }
        }
    }
    if let Some(last) = lines.last_mut().unwrap().last_mut() {
        let t = last.content.trim_end().to_string();
        last.content = t.into();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect()
    }

    #[test]
    fn inline_styles_drop_markers() {
        let l = render("Some **bold**, *it* and `code`.", 80);
        assert_eq!(plain(&l), ["Some bold, it and code."]);
        let bold = l[0].spans.iter().find(|s| s.content == "bold").unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert!(l[0].spans.iter().any(|s| s.content == "code" && s.style.fg == Some(Color::Cyan)));
    }

    #[test]
    fn headings_lists_and_code() {
        let md = "# Title\n\nText.\n\n- one\n- two\n  1. a\n  2. b\n\n```rust\nfn main() {}\n```\n";
        assert_eq!(plain(&render(md, 80)), ["Title", "", "Text.", "", "• one", "• two", "  1. a", "  2. b", "", "  rust", "  fn main() {}"]);
    }

    #[test]
    fn wraps_words_and_cjk_with_hanging_indent() {
        assert_eq!(plain(&render("- alpha beta gamma delta", 14)), ["• alpha beta", "  gamma delta"]);
        assert_eq!(plain(&render("这是一个很长的中文句子需要换行", 12)), ["这是一个很长", "的中文句子需", "要换行"]);
    }

    #[test]
    fn tables_get_borders_and_fit() {
        let md = "| a | bb |\n|---|---:|\n| 1 | 22 |\n";
        assert_eq!(plain(&render(md, 80)), ["┌───┬────┐", "│ a │ bb │", "├───┼────┤", "│ 1 │ 22 │", "└───┴────┘"]);
        let wide = "| col |\n|---|\n| aaaa bbbb cccc |\n";
        assert!(render(wide, 12).iter().all(|l| l.width() <= 12));
    }

    #[test]
    fn quotes_links_and_tasks() {
        let l = plain(&render("> said\n\n[docs](https://x.dev) and <https://y.dev>\n\n- [x] done\n- [ ] todo", 80));
        assert_eq!(l, ["│ said", "", "docs (https://x.dev) and https://y.dev", "", "☑ done", "☐ todo"]);
    }

    #[test]
    fn unclosed_markup_while_streaming_is_text() {
        assert_eq!(plain(&render("half **bold", 80)), ["half **bold"]);
        assert_eq!(plain(&render("```py\nx = 1", 80)), ["  py", "  x = 1"]);
    }
}
