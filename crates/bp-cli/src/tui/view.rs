//! Drawing: transcript (wrapped lines cached per item), the pending-input
//! preview, the input box and the status line.

use super::app::{side_key_label, App, Entry, Item, ToolStatus};
use super::settings::Prefs;
use super::{highlight, markdown};
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use std::collections::HashMap;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Bytes as the status line says them: `84k`, `4.1M`.
fn human_bytes(n: usize) -> String {
    match n {
        0 => "-".into(),
        n if n >= 1_048_576 => format!("{:.1}M", n as f64 / 1_048_576.0),
        n if n >= 1024 => format!("{}k", n / 1024),
        n => format!("{n}B"),
    }
}

/// Wrap `text` to `width` columns: at spaces when possible, else mid-word.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.replace('\t', "    ");
        if raw.width() <= width {
            out.push(raw);
            continue;
        }
        let mut line = String::new();
        let mut w = 0;
        for word in raw.split_inclusive(' ') {
            let ww = word.width();
            if w + ww > width && !line.is_empty() {
                out.push(line.trim_end().to_string());
                line = String::new();
                w = 0;
            }
            if ww > width {
                for c in word.chars() {
                    let cw = c.width().unwrap_or(0);
                    if w + cw > width {
                        out.push(std::mem::take(&mut line));
                        w = 0;
                    }
                    line.push(c);
                    w += cw;
                }
            } else {
                line.push_str(word);
                w += ww;
            }
        }
        out.push(line.trim_end().to_string());
    }
    out
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn item_lines(item: &Item, width: usize, prefs: Prefs) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(2).max(8);
    let mut out = Vec::new();
    match item {
        // bp telling the agent about an MCP switch: one quiet line.
        Item::User { text, .. } if text.starts_with(super::app::MCP_PREFIX) => {
            let body = text[super::app::MCP_PREFIX.len()..]
                .split(';')
                .next()
                .unwrap_or("");
            out.push(Line::styled(
                format!(
                    "◇ told the agent: {}",
                    clip_width(body, inner.saturating_sub(18))
                ),
                dim(),
            ));
        }
        // The auto supervisor's instruction: marked as not the user's.
        Item::User { text, .. } if text.starts_with(crate::goal::AUTO_PREFIX) => {
            let body = &text[crate::goal::AUTO_PREFIX.len()..];
            for (i, l) in wrap(body, inner.saturating_sub(8)).into_iter().enumerate() {
                let head = if i == 0 { "⟳ auto: " } else { "        " };
                out.push(Line::from(vec![
                    Span::styled(
                        head,
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(l, Style::default().fg(Color::Magenta)),
                ]));
            }
        }
        // A skill run: what the user typed, not the instructions it carries.
        Item::User { text, images } if text.starts_with("<command-name>/") => {
            let name = text
                .trim_start_matches("<command-name>")
                .split("</command-name>")
                .next()
                .unwrap_or("");
            let args = text
                .rsplit_once("\n\nARGUMENTS: ")
                .map(|(_, a)| format!(" {a}"))
                .unwrap_or_default();
            out.extend(user_lines(&format!("{name}{args}"), images, width));
            if text.contains("<skill_content") {
                out.push(Line::styled("  ◇ skill loaded", dim()));
            }
        }
        // Background agents reporting: a line each, not the raw message.
        Item::User { text, .. } if text.starts_with("<task-notification>") => {
            for l in text.lines().filter(|l| l.starts_with("[agent ")) {
                let head = l.trim_start_matches('[').trim_end_matches(']');
                let failed = head.contains("FAILED") || head.contains("STOPPED");
                let mark = Span::styled(
                    "◆ ",
                    Style::default().fg(if failed { Color::Red } else { Color::Green }),
                );
                out.push(Line::from(vec![
                    mark,
                    Span::styled(clip_width(head, inner.saturating_sub(2)), dim()),
                ]));
            }
        }
        // OCR text and feature entries sent along: said, not shown.
        Item::User { text, images } => {
            let cut = [super::app::OCR_MARK, crate::features::FEATURE_MARK]
                .iter()
                .filter_map(|m| text.find(m))
                .min();
            match cut {
                Some(at) => {
                    let (said, rest) = text.split_at(at);
                    out.extend(user_lines(said, images, width));
                    let ids: Vec<&str> = rest
                        .split(crate::features::FEATURE_MARK)
                        .skip(1)
                        .filter_map(|s| s.strip_prefix("id=\"")?.split('"').next())
                        .collect();
                    if !ids.is_empty() {
                        out.push(Line::styled(
                            format!("  ◇ the index entry of {} went along", ids.join(", ")),
                            dim(),
                        ));
                    }
                    let n = rest.matches("</image-text>").count();
                    if n > 0 {
                        out.push(Line::styled(
                            format!(
                                "  ◇ the text of {n} image{} (OCR) went along",
                                if n == 1 { "" } else { "s" }
                            ),
                            dim(),
                        ));
                    }
                }
                None => out.extend(user_lines(text, images, width)),
            }
        }
        Item::Assistant { text, thinking, .. } => {
            let pad = |l: Line<'static>, style: Option<Style>| {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(l.spans.into_iter().map(|sp| match style {
                    Some(st) => Span::styled(sp.content, st),
                    None => sp,
                }));
                Line::from(spans)
            };
            if prefs.thinking && !thinking.trim().is_empty() {
                let style = dim();
                for l in markdown::render(thinking.trim(), inner) {
                    out.push(pad(l, Some(style)));
                }
                if !text.trim().is_empty() {
                    out.push(Line::raw(""));
                }
            }
            for l in markdown::render(text, inner) {
                out.push(pad(l, None));
            }
        }
        Item::Welcome {
            model,
            thinking,
            cwd,
            resumed,
        } => out.extend(welcome(model, thinking, cwd, *resumed, width)),
        Item::Tool {
            name,
            path,
            status,
            output,
            diff,
            ..
        } if matches!(name.as_str(), "edit" | "write") && !path.is_empty() => {
            out.extend(file_tool_lines(
                name,
                path,
                *status,
                output,
                diff,
                inner,
                prefs.diffs,
            ));
        }
        // A patch that applied: each file as its own edit or write.
        Item::Tool {
            name,
            status: ToolStatus::Ok,
            output,
            diff,
            ..
        } if name == "apply_patch"
            && diff
                .as_array()
                .is_some_and(|a| a.iter().any(|f| f.get("path").is_some())) =>
        {
            for f in diff.as_array().into_iter().flatten() {
                let kind = if f["kind"] == "add" { "write" } else { "edit" };
                out.extend(file_tool_lines(
                    kind,
                    f["path"].as_str().unwrap_or(""),
                    ToolStatus::Ok,
                    output,
                    &f["diff"],
                    inner,
                    prefs.diffs,
                ));
            }
        }
        Item::Tool {
            name,
            summary,
            command,
            status,
            output,
            diff,
            ..
        } => {
            // Codex's look: "• Ran cmd", continuation under "│", output
            // under "└", long parts folded to "+N lines".
            let (done, doing) = verbs(name);
            let (verb, bullet) = match status {
                ToolStatus::Running => (doing, Style::default().fg(Color::DarkGray)),
                ToolStatus::Ok => (done, Style::default().fg(Color::Green)),
                ToolStatus::Error => (done, Style::default().fg(Color::Red)),
            };
            let verb = if verb.is_empty() { name.as_str() } else { verb };
            let head_w = verb.width() + 3;
            let body: Vec<(String, Style)> = if name == "bash" && !command.is_empty() {
                highlight_shell(command)
            } else {
                vec![(summary.clone(), Style::default())]
            };
            let mut rows = markdown::wrap_spans(&body, inner.saturating_sub(head_w).max(8));
            let extra = rows.len().saturating_sub(3);
            rows.truncate(3);
            for (i, row) in rows.into_iter().enumerate() {
                let mut spans = if i == 0 {
                    vec![
                        Span::styled("• ", bullet),
                        Span::styled(
                            format!("{verb} "),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                    ]
                } else {
                    vec![Span::styled("  │ ", dim())]
                };
                spans.extend(row);
                out.push(Line::from(spans));
            }
            if extra > 0 {
                out.push(Line::styled(format!("  │ … +{extra} lines"), dim()));
            }
            if *status == ToolStatus::Ok && diff.as_array().is_some_and(|r| !r.is_empty()) {
                out.extend(diff_lines(
                    diff.as_array().unwrap(),
                    inner,
                    highlight::Lang::Plain,
                    false,
                ));
            } else if *status != ToolStatus::Running && !output.trim().is_empty() {
                let (shown, more) = preview(name, output);
                let style = if *status == ToolStatus::Error {
                    Style::default().fg(Color::Red)
                } else {
                    dim()
                };
                let mut n = 0;
                for l in &shown {
                    for w in wrap(l, inner.saturating_sub(4)) {
                        let p = if n == 0 { "  └ " } else { "    " };
                        out.push(Line::styled(format!("{p}{w}"), style));
                        n += 1;
                    }
                }
                if more > 0 {
                    out.push(Line::styled(format!("    +{more} lines"), dim()));
                }
            }
        }
        Item::Done(t) => out.push(Line::styled(format!("✻ {t}"), dim())),
        Item::Side {
            label,
            question,
            answer,
            note,
        } => {
            let head = format!("◆ {label} ");
            for (i, l) in wrap(question, inner.saturating_sub(head.width()))
                .into_iter()
                .enumerate()
            {
                let lead = if i == 0 {
                    Span::styled(
                        head.clone(),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::raw(" ".repeat(head.width()))
                };
                out.push(Line::from(vec![
                    lead,
                    Span::styled(l, Style::default().fg(Color::Cyan)),
                ]));
            }
            match answer {
                None => out.push(Line::styled("  … asking", dim())),
                Some(Ok(a)) => {
                    for l in markdown::render(a, inner.saturating_sub(2)) {
                        let mut spans = vec![Span::raw("  ")];
                        spans.extend(l.spans);
                        out.push(Line::from(spans));
                    }
                }
                Some(Err(e)) => {
                    for l in wrap(&format!("✗ {e}"), inner) {
                        out.push(Line::styled(
                            format!("  {l}"),
                            Style::default().fg(Color::Red),
                        ));
                    }
                }
            }
            let note = if note.is_empty() {
                String::new()
            } else {
                format!(" · {note}")
            };
            out.push(Line::styled(
                format!("  (aside: not part of the conversation{note})"),
                dim(),
            ));
        }
        Item::Compacted { head, summary } => {
            for l in wrap(&format!("◇ {head}"), inner) {
                out.push(Line::styled(
                    format!("  {l}"),
                    Style::default().fg(Color::Magenta),
                ));
            }
            for l in markdown::render(summary, inner.saturating_sub(4)) {
                let mut spans = vec![Span::styled("  │ ", dim())];
                spans.extend(l.spans);
                out.push(Line::from(spans));
            }
        }
        Item::Notice(t) => {
            for l in wrap(t, inner) {
                out.push(Line::styled(format!("  {l}"), dim()));
            }
        }
        Item::Error(t) => {
            for l in wrap(t, inner) {
                out.push(Line::styled(
                    format!("  ✗ {l}"),
                    Style::default().fg(Color::Red),
                ));
            }
        }
    }
    out.push(Line::raw(""));
    out
}

/// The opening card: what is running where, and the keys that matter.
fn welcome(
    model: &str,
    thinking: &str,
    cwd: &str,
    resumed: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = match cwd.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => cwd.to_string(),
    };
    let greeting = if resumed {
        "Welcome back. Picking up where you left off."
    } else {
        "Welcome! What are we building today?"
    };
    let rows: Vec<Vec<Span<'static>>> = vec![
        vec![
            Span::styled(
                "✦ bp",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" v{}", env!("CARGO_PKG_VERSION")), dim()),
        ],
        vec![Span::raw(greeting)],
        vec![],
        vec![
            Span::styled("model      ", dim()),
            Span::raw(model.to_string()),
            Span::styled(format!(" · thinking {thinking}"), dim()),
        ],
        vec![Span::styled("directory  ", dim()), Span::raw(dir)],
    ];
    // Card as wide as its widest row, within the screen.
    let inner = width.saturating_sub(4).max(10);
    let content = rows
        .iter()
        .map(|r| r.iter().map(|s| s.content.width()).sum::<usize>())
        .max()
        .unwrap_or(0)
        .min(inner);
    let border = Style::default().fg(Color::DarkGray);
    let mut out = vec![Line::styled(
        format!("╭{}╮", "─".repeat(content + 2)),
        border,
    )];
    for r in rows {
        let text: String = r.iter().map(|s| s.content.as_ref()).collect();
        let spans = if text.width() > content {
            vec![Span::raw(clip_width(&text, content))]
        } else {
            r
        };
        let w: usize = spans.iter().map(|s| s.content.width()).sum();
        let mut line = vec![Span::styled("│ ", border)];
        line.extend(spans);
        line.push(Span::raw(" ".repeat(content.saturating_sub(w))));
        line.push(Span::styled(" │", border));
        out.push(Line::from(line));
    }
    out.push(Line::styled(
        format!("╰{}╯", "─".repeat(content + 2)),
        border,
    ));
    let tips = [
        ("Enter", "send"),
        ("Tab", "queue"),
        ("Esc", "interrupt"),
        ("Shift+Tab", "plan"),
        ("/", "commands"),
    ];
    let mut tip: Vec<Span<'static>> = vec![Span::raw("  ")];
    for (i, (k, v)) in tips.iter().enumerate() {
        if i > 0 {
            tip.push(Span::styled(" · ", dim()));
        }
        tip.push(Span::styled(
            k.to_string(),
            Style::default().fg(Color::Cyan),
        ));
        tip.push(Span::styled(format!(" {v}"), dim()));
    }
    out.push(Line::from(tip));
    out
}

/// Width of the input's "› " prompt.
const PROMPT_W: usize = 2;

/// A faint band behind the user's own messages, so they stand apart from
/// the answers (Claude Code's look). Like the diff tints, a fixed shade:
/// the palette has nothing this quiet.
const USER_BG: Color = Color::Rgb(38, 42, 48);

/// A user message: "› " and bold text on the band, full width.
fn user_lines(text: &str, images: &[String], width: usize) -> Vec<Line<'static>> {
    let band = Style::default().bg(USER_BG);
    let inner = width.saturating_sub(PROMPT_W + 1).max(8);
    let pad = |used: usize| Span::styled(" ".repeat(width.saturating_sub(used)), band);
    let mut out = Vec::new();
    for (i, l) in wrap(text, inner).into_iter().enumerate() {
        let prefix = if i == 0 { "› " } else { "  " };
        let used = PROMPT_W + l.width();
        out.push(Line::from(vec![
            Span::styled(prefix, band.fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(l, band.add_modifier(Modifier::BOLD)),
            pad(used),
        ]));
    }
    // What came with it, when the text does not mark it already.
    for img in images.iter().filter(|_| !text.contains("[Image #")) {
        let name = std::path::Path::new(img)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| img.clone());
        let label = clip_width(&format!("📎 {name}"), inner);
        let used = PROMPT_W + label.width();
        out.push(Line::from(vec![
            Span::styled("  ", band),
            Span::styled(label, band.fg(Color::Cyan)),
            pad(used),
        ]));
    }
    out
}

/// What a tool did and what it is doing, Codex style.
fn verbs(name: &str) -> (&'static str, &'static str) {
    match name {
        "bash" => ("Ran", "Running"),
        "read" => ("Read", "Reading"),
        "grep" => ("Searched", "Searching"),
        "glob" | "find_file" => ("Listed", "Listing"),
        "edit" => ("Edited", "Editing"),
        "write" => ("Wrote", "Writing"),
        "check" => ("Checked", "Checking"),
        "test" => ("Tested", "Testing"),
        "task" => ("Delegated", "Delegating"),
        "task_result" => ("Collected", "Waiting for"),
        "todowrite" => ("Updated Plan", "Updating Plan"),
        "question" => ("Asked", "Asking"),
        "locate_project" => ("Located", "Locating"),
        "schedule" => ("Scheduled", "Scheduling"),
        _ => ("", ""),
    }
}

/// A shell command coloured by token: command names, flags, strings,
/// keywords and operators, in the theme's palette.
fn highlight_shell(cmd: &str) -> Vec<(String, Style)> {
    const KEYWORDS: &[&str] = &[
        "for", "in", "do", "done", "if", "then", "else", "elif", "fi", "while", "until", "case",
        "esac",
    ];
    const OPS: &[&str] = &[
        "|", "||", "&&", ";", ">", ">>", "<", "2>", "2>&1", "&>", "&",
    ];
    let mut out: Vec<(String, Style)> = Vec::new();
    let mut expect_cmd = true;
    for (li, line) in cmd.lines().enumerate() {
        if li > 0 {
            out.push(("\n".into(), Style::default()));
            expect_cmd = true;
        }
        let mut rest = line;
        while !rest.is_empty() {
            let ws = rest.len() - rest.trim_start().len();
            if ws > 0 {
                out.push((rest[..ws].to_string(), Style::default()));
                rest = &rest[ws..];
                continue;
            }
            // One token: a quoted string, or up to the next space.
            let end = match rest.chars().next() {
                Some(q @ ('\'' | '"')) => rest[1..].find(q).map(|i| i + 2).unwrap_or(rest.len()),
                _ => rest.find(char::is_whitespace).unwrap_or(rest.len()),
            };
            let tok = &rest[..end];
            let style = if tok.starts_with('\'') || tok.starts_with('"') {
                Style::default().fg(Color::Green)
            } else if OPS.contains(&tok) || tok.starts_with("2>") {
                expect_cmd = !tok.starts_with('>') && !tok.starts_with("2>") && tok != "<";
                dim()
            } else if KEYWORDS.contains(&tok) {
                expect_cmd = matches!(tok, "do" | "then" | "else" | "if" | "while" | "until");
                Style::default().fg(Color::Magenta)
            } else if expect_cmd && !tok.contains('=') {
                expect_cmd = false;
                Style::default().fg(Color::Cyan)
            } else if tok.starts_with('-') {
                Style::default().fg(Color::Magenta)
            } else {
                Style::default()
            };
            out.push((tok.to_string(), style));
            rest = &rest[end..];
        }
    }
    out
}

/// Edits and writes, Claude Code's way: "• Update(path)", a "└ Updated
/// path with 2 additions and 1 removal" line, then the change with line
/// numbers and syntax colour.
/// `diffs`: the changed lines under the summary (off: the summary alone).
fn file_tool_lines(
    name: &str,
    path: &str,
    status: ToolStatus,
    output: &str,
    diff: &serde_json::Value,
    width: usize,
    diffs: bool,
) -> Vec<Line<'static>> {
    let bullet = match status {
        ToolStatus::Running => Style::default().fg(Color::DarkGray),
        ToolStatus::Ok => Style::default().fg(Color::Green),
        ToolStatus::Error => Style::default().fg(Color::Red),
    };
    let verb = if name == "edit" { "Update" } else { "Write" };
    let mut out = vec![Line::from(vec![
        Span::styled("• ", bullet),
        Span::styled(verb, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!(
            "({})",
            clip_width(path, width.saturating_sub(verb.len() + 4))
        )),
    ])];
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let rows = diff.as_array().map(Vec::as_slice).unwrap_or(&[]);
    match status {
        ToolStatus::Running => {}
        ToolStatus::Error => {
            for (i, l) in output
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(4)
                .enumerate()
            {
                out.push(Line::styled(
                    format!(
                        "{}{}",
                        if i == 0 { "  └ " } else { "    " },
                        clip_width(l, width.saturating_sub(4))
                    ),
                    Style::default().fg(Color::Red),
                ));
            }
        }
        // No diff (a resumed session keeps none): what the tool said.
        ToolStatus::Ok if rows.is_empty() => {
            if let Some(l) = output.lines().find(|l| !l.trim().is_empty()) {
                out.push(Line::styled(
                    format!("  └ {}", clip_width(l, width.saturating_sub(4))),
                    dim(),
                ));
            }
        }
        ToolStatus::Ok => {
            let added = rows.iter().filter(|r| r[0] == "+").count();
            let removed = rows.iter().filter(|r| r[0] == "-").count();
            let new_file = removed == 0 && rows.iter().all(|r| r[0] == "+");
            let plural = |n: usize, w: &str| format!("{w}{}", if n == 1 { "" } else { "s" });
            let summary = if new_file {
                vec![
                    Span::raw("Wrote "),
                    Span::styled(added.to_string(), bold),
                    Span::raw(" lines to "),
                    Span::styled(path.to_string(), bold),
                ]
            } else {
                vec![
                    Span::raw("Updated "),
                    Span::styled(path.to_string(), bold),
                    Span::raw(" with "),
                    Span::styled(added.to_string(), bold),
                    Span::raw(format!(" {} and ", plural(added, "addition"))),
                    Span::styled(removed.to_string(), bold),
                    Span::raw(format!(" {}", plural(removed, "removal"))),
                ]
            };
            let mut l = vec![Span::styled("  └ ", dim())];
            l.extend(summary);
            out.push(Line::from(l));
            if diffs {
                out.extend(diff_lines(rows, width, highlight::Lang::of(path), new_file));
            }
        }
    }
    out
}

/// A write or edit's diff rows (`[kind, line, text]`) with line numbers and
/// syntax colour; changed lines on a faint red or green tint (which tells
/// removals from additions even where the palette is all one hue). A new
/// file shows its first lines plain.
fn diff_lines(
    rows: &[serde_json::Value],
    width: usize,
    lang: highlight::Lang,
    new_file: bool,
) -> Vec<Line<'static>> {
    let max = if new_file { 10 } else { 24 };
    let num_w = rows
        .iter()
        .filter_map(|r| r[1].as_u64())
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let body_w = width.saturating_sub(num_w + 9).max(8);
    let mut out = Vec::new();
    for r in rows {
        let kind = r[0].as_str().unwrap_or(" ");
        let text = r[2].as_str().unwrap_or("").replace('\t', "    ");
        if kind == "…" {
            out.push(Line::styled(format!("      {:>num_w$}  ⋮", ""), dim()));
            continue;
        }
        let tint = match kind {
            "-" if !new_file => Some(Color::Rgb(58, 22, 26)),
            "+" if !new_file => Some(Color::Rgb(20, 48, 30)),
            _ => None,
        };
        let sign = if new_file { " " } else { kind };
        let mut spans = highlight::line(lang, &text);
        if kind == " " && !new_file {
            // Context lines step back.
            for (_, st) in spans.iter_mut() {
                *st = st.patch(Style::default().add_modifier(Modifier::DIM));
            }
        }
        for (j, mut piece) in markdown::wrap_spans(&spans, body_w).into_iter().enumerate() {
            let num = if j == 0 {
                r[1].as_u64().map(|n| n.to_string()).unwrap_or_default()
            } else {
                String::new()
            };
            let mut line = vec![Span::styled(format!("      {num:>num_w$} "), dim())];
            let sign = if j == 0 { sign } else { " " };
            let used: usize = piece.iter().map(|s| s.content.width()).sum();
            piece.insert(0, Span::raw(format!("{sign} ")));
            piece.push(Span::raw(" ".repeat(body_w.saturating_sub(used))));
            if let Some(bg) = tint {
                for sp in piece.iter_mut() {
                    sp.style = sp.style.bg(bg);
                }
            }
            line.extend(piece);
            out.push(Line::from(line));
        }
    }
    if out.len() > max {
        let more = out.len() - max;
        out.truncate(max);
        out.push(Line::styled(format!("      … +{more} lines"), dim()));
    }
    out
}

/// The lines of a tool result worth showing, and how many were left out.
fn preview<'a>(name: &str, output: &'a str) -> (Vec<&'a str>, usize) {
    let is_tag = |l: &str| {
        let t = l.trim();
        t.starts_with('<') && t.ends_with('>') && !t.contains(' ')
            || t.starts_with("<path>")
            || t.starts_with("<diagnostics")
    };
    // The task list has its own panel; the JSON is for the model.
    if name == "todowrite" {
        return (Vec::new(), 0);
    }
    // A background start: its first sentence; the rest is for the model.
    if name == "task" && output.starts_with("Agent ") {
        let first = output.split(". ").next().unwrap_or(output);
        return (vec![first], 0);
    }
    if name == "read" && !output.starts_with("Image") {
        // Just the summary: "(End of file - total N lines)" and the like.
        let summary: Vec<&str> = output
            .lines()
            .filter(|l| l.starts_with('(') && l.ends_with(')'))
            .collect();
        if !summary.is_empty() {
            return (summary, 0);
        }
    }
    let useful: Vec<&str> = output
        .lines()
        .filter(|l| !l.trim().is_empty() && !is_tag(l))
        .collect();
    let shown: Vec<&str> = useful.iter().take(4).copied().collect();
    (shown.clone(), useful.len() - shown.len())
}

/// Wrapped lines per entry id, with the version and width they were made for.
#[derive(Default)]
pub struct Cache {
    lines: HashMap<u64, (u64, usize, Vec<Line<'static>>)>,
    /// The settings the lines were drawn with; a switch redraws them all.
    prefs: Option<Prefs>,
    /// Transcript length at the last frame, to hold a scrolled-up view
    /// still while lines are added below it.
    total: usize,
}

impl Cache {
    fn get(&mut self, e: &Entry, width: usize, prefs: Prefs) -> &Vec<Line<'static>> {
        if self.prefs != Some(prefs) {
            self.lines.clear();
            self.prefs = Some(prefs);
        }
        let fresh =
            matches!(self.lines.get(&e.id), Some((v, w, _)) if *v == e.version && *w == width);
        if !fresh {
            self.lines
                .insert(e.id, (e.version, width, item_lines(&e.item, width, prefs)));
        }
        &self.lines[&e.id].2
    }
}

/// `/mcp`: every server, on or off for this session, with its tool count
/// once connected (or why it would not connect).
fn mcp_lines(
    app: &App,
    list: &[bp_tools::mcp::McpStatus],
    sel: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out = vec![Line::styled(
        format!(
            "MCP servers · ↑↓/jk move · Space on/off · Enter apply for this session{} · Esc cancel",
            pending_count(app)
        ),
        dim().add_modifier(Modifier::BOLD),
    )];
    let name_w = list.iter().map(|s| s.name.width()).max().unwrap_or(0);
    for (i, s) in list.iter().enumerate() {
        let (on, changed) = app.pending_or(&s.name, s.active);
        let mark = if on { "[on] " } else { "[off]" };
        let state = match (&s.error, s.tools, s.active) {
            (Some(e), _, true) => format!("failed: {e}"),
            (_, Some(0), true) if s.via_amux => "0 tools: off in amux's hub (amux: M)".into(),
            (_, Some(n), true) => format!("{n} tools"),
            (_, None, true) if s.begun => "connecting…".into(),
            (_, None, true) => "starts with the first request".into(),
            _ => String::new(),
        };
        let head = format!(
            "{}{} {mark} {:<name_w$}  {state:<14}",
            if i == sel { "›" } else { " " },
            if changed { "*" } else { " " },
            s.name
        );
        let about = clip_width(
            s.description.as_deref().unwrap_or(""),
            width.saturating_sub(head.width() + 2),
        );
        let style = match (i == sel, on) {
            (true, _) => Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            (false, true) => Style::default().fg(Color::Green),
            _ => Style::default(),
        };
        out.push(Line::from(vec![
            Span::styled(head, style),
            Span::styled(format!("  {about}"), dim()),
        ]));
    }
    out
}

/// What stands out in the input: a command's name, `@file`, `[Image #n]`.
fn special() -> Style {
    Style::default()
        .fg(Color::LightYellow)
        .add_modifier(Modifier::BOLD)
}

/// A line of input with its `@file` mentions and `[Image #n]` marks
/// standing out.
fn marked_spans(line: &str) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut rest = line;
    while !rest.is_empty() {
        let at_word_start =
            plain.is_empty() && out.is_empty() || plain.ends_with(char::is_whitespace);
        let mark = if rest.starts_with("[Image #") {
            rest.find(']').map(|e| e + 1)
        } else if rest.starts_with('@') && at_word_start && rest.len() > 1 {
            Some(rest.find(char::is_whitespace).unwrap_or(rest.len()))
        } else {
            None
        };
        match mark {
            Some(n) => {
                if !plain.is_empty() {
                    out.push(Span::raw(std::mem::take(&mut plain)));
                }
                out.push(Span::styled(rest[..n].to_string(), special()));
                rest = &rest[n..];
            }
            None => {
                let c = rest.chars().next().unwrap();
                plain.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    if !plain.is_empty() {
        out.push(Span::raw(plain));
    }
    out
}

/// Whether Enter runs the input as a command now: a whole command typed
/// without its slash, or with it a command's full name with what it needs.
fn enter_runs(app: &App) -> bool {
    if app.in_side() || app.ask.is_some() {
        return false;
    }
    let text = app.input.text();
    let t = text.trim();
    let Some(rest) = t.strip_prefix('/') else {
        return app.bare_command().is_some();
    };
    let (name, arg) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(n, a)| (n, a.trim()));
    match super::app::find_command(name) {
        Some(c) => !c.arg.is_some_and(|a| a.starts_with('<')) || !arg.is_empty(),
        None => app.skills.iter().any(|s| s.name == name),
    }
}

/// When the input is a command (with its slash or without, as Enter would
/// run it): how many characters its name takes, leading spaces included.
fn command_prefix(app: &App) -> Option<usize> {
    let text = app.input.text();
    let t = text.trim_start();
    let word = &t[..t.find(char::is_whitespace).unwrap_or(t.len())];
    // In a side conversation all is a question; a leading side (or btw) is
    // dropped from it, as there.
    if app.in_side() {
        return (matches!(word, "side" | "/side" | "btw" | "/btw") && t.len() > word.len())
            .then(|| text.chars().count() - t.chars().count() + word.chars().count());
    }
    let command = match word.strip_prefix('/') {
        Some(name) => {
            super::app::find_command(name).is_some() || app.skills.iter().any(|s| s.name == name)
        }
        None => app.bare_command().is_some(),
    };
    if !command {
        return None;
    }
    Some(text.chars().count() - t.chars().count() + word.chars().count())
}

/// " (2 changes)": the switches Enter would apply.
fn pending_count(app: &App) -> String {
    match app.pending.len() {
        0 => String::new(),
        1 => " (1 change)".into(),
        n => format!(" ({n} changes)"),
    }
}

/// `/tui`: each setting, on or off, with what it shows.
fn settings_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let sel = app.settings_sel.unwrap_or(0);
    let mut out = vec![Line::styled(
        format!(
            "TUI · ↑↓/jk move · Space on/off · Enter save to config.toml{} · Esc cancel",
            pending_count(app)
        ),
        dim().add_modifier(Modifier::BOLD),
    )];
    let name_w = super::settings::ROWS
        .iter()
        .map(|(_, n, _)| n.width())
        .max()
        .unwrap_or(0);
    for (i, (key, name, about)) in super::settings::ROWS.iter().enumerate() {
        let (on, changed) = app.pending_or(key, app.setting(key));
        let head = format!(
            "{}{} {} {name:<name_w$}",
            if i == sel { "›" } else { " " },
            if changed { "*" } else { " " },
            if on { "[on] " } else { "[off]" }
        );
        let about = clip_width(about, width.saturating_sub(head.width() + 2));
        let style = match (i == sel, on) {
            (true, _) => Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            (false, true) => Style::default().fg(Color::Green),
            _ => Style::default(),
        };
        out.push(Line::from(vec![
            Span::styled(head, style),
            Span::styled(format!("  {about}"), dim()),
        ]));
    }
    out
}

/// The picker's header, and the column after its filter text, where typing
/// goes (on the placeholder when nothing is typed yet).
fn picker_header(p: &super::app::Picker) -> (String, usize) {
    let what = match p.kind {
        super::app::PickKind::Sessions => "Sessions",
        super::app::PickKind::Models => "Models",
        super::app::PickKind::Agents => "Agents",
    };
    let enter = if p.kind == super::app::PickKind::Agents {
        "Enter steer/stop"
    } else {
        "Enter switch"
    };
    let (filter, col) = if p.filter.is_empty() {
        ("type to filter".to_string(), what.width() + 3)
    } else {
        let f = format!("filter: {}", p.filter);
        let col = what.width() + 3 + f.width();
        (f, col)
    };
    (
        format!("{what} · {filter} · ↑↓ or Ctrl+n/p {enter} · Esc close"),
        col,
    )
}

fn picker_filter_col(p: &super::app::Picker) -> usize {
    picker_header(p).1
}

/// `/sessions`: a header, then a window of rows around the highlighted one.
fn picker_lines(p: &super::app::Picker, width: usize, room: usize) -> Vec<Line<'static>> {
    let rows = p.visible();
    let mut out = vec![Line::styled(
        picker_header(p).0,
        dim().add_modifier(Modifier::BOLD),
    )];
    if rows.is_empty() {
        out.push(Line::styled("  no match", dim()));
        return out;
    }
    let show = room.saturating_sub(1).clamp(1, 12);
    let sel = p.sel.min(rows.len() - 1);
    let first = sel
        .saturating_sub(show - 1)
        .min(rows.len().saturating_sub(show));
    for (i, r) in rows.iter().enumerate().skip(first).take(show) {
        let (mark, style) = if i == sel {
            (
                "› ",
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            )
        } else {
            ("  ", Style::default())
        };
        // The title (the model or session) wins the width; the meta gets what is left.
        let title = clip_width(&r.title, width.saturating_sub(3));
        let meta = clip_width(
            &format!("  {}", r.meta),
            width.saturating_sub(title.width() + 3),
        );
        out.push(Line::from(vec![
            Span::styled(format!("{mark}{title}"), style),
            Span::styled(meta, dim()),
        ]));
    }
    out
}

/// The slash-command menu above the input, the highlighted row marked.
fn menu_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let menu = app.menu();
    if menu.is_empty() {
        return Vec::new();
    }
    const ROWS: usize = 12;
    let sel = app.menu_sel.min(menu.len() - 1);
    // A window of rows that keeps the selection in view.
    let first = sel
        .saturating_sub(ROWS - 1)
        .min(menu.len().saturating_sub(ROWS));
    let name_w = menu
        .iter()
        .skip(first)
        .take(ROWS)
        .map(|c| c.name.width() + c.arg.map(|a| a.len() + 1).unwrap_or(0))
        .max()
        .unwrap_or(0)
        + 1;
    let more = menu.len().saturating_sub(first + ROWS);
    let mut out: Vec<Line<'static>> = menu
        .iter()
        .enumerate()
        .skip(first)
        .take(ROWS)
        .map(|(i, c)| {
            let head = match (c.kind, c.arg) {
                (super::app::MenuKind::Peer, _) => c.name.clone(),
                (super::app::MenuKind::File, _) => format!("@{}", c.name),
                (super::app::MenuKind::Feature, _) => format!("#{}", c.name),
                (_, Some(a)) => format!("/{} {a}", c.name),
                (_, None) => format!("/{}", c.name),
            };
            let (mark, style) = if i == sel {
                (
                    "› ",
                    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
                )
            } else {
                ("  ", Style::default())
            };
            let line = format!("{mark}{head:<name_w$}  ");
            let about = clip_width(&c.about, width.saturating_sub(line.width()));
            Line::from(vec![Span::styled(line, style), Span::styled(about, dim())])
        })
        .collect();
    if more > 0 || first > 0 {
        out.push(Line::styled(
            format!("  {} of {} · type to narrow", sel + 1, menu.len()),
            dim(),
        ));
    }
    out
}

fn pending_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut group =
        |title: &str, items: &[bp_types::PendingItem], italic: bool, hint: Option<&str>| {
            if items.is_empty() {
                return;
            }
            let mut head = vec![Span::styled(format!("↳ {title}"), dim())];
            if let Some(h) = hint {
                head.push(Span::styled(format!("   {h}"), dim()));
            }
            out.push(Line::from(head));
            for it in items {
                let mut lines = wrap(&it.text, width.saturating_sub(6));
                let extra = lines.len() > 3;
                lines.truncate(3);
                for (i, l) in lines.iter().enumerate() {
                    let p = if i == 0 { "    - " } else { "      " };
                    let mut st = Style::default().fg(Color::Gray);
                    if italic {
                        st = st.add_modifier(Modifier::ITALIC);
                    }
                    out.push(Line::styled(
                        format!("{p}{l}{}", if extra && i == 2 { " …" } else { "" }),
                        st,
                    ));
                }
            }
        };
    group(
        "Messages to be submitted after next tool call (Esc to interrupt and send now)",
        &app.steers,
        false,
        None,
    );
    group(
        "Messages to be submitted at end of turn",
        &app.rejected,
        false,
        None,
    );
    group(
        "Queued follow-up inputs",
        &app.queued,
        true,
        Some("⇧← edit last queued"),
    );
    out
}

/// The agent's question, in a box above the input: its header and place
/// on the top edge, the question, the options (the one under the cursor
/// marked, the chosen ones ticked), a line for an answer of one's own, and
/// the keys on the bottom edge.
/// The question box, and where its typing cursor stands (row in the box,
/// column) while one's own answer is being typed.
fn ask_lines(app: &App, width: usize) -> (Vec<Line<'static>>, Option<(usize, u16)>) {
    let Some(ask) = &app.ask else {
        return (Vec::new(), None);
    };
    let Some(q) = ask.current() else {
        return (Vec::new(), None);
    };
    let frame = Style::default().fg(Color::Magenta);
    let accent = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let width = width.clamp(24, 110);
    let inner = width - 4;
    // `╭─ title ──── place ─╮` / `╰─ keys ──╯`
    let edge =
        |left: &str, right: &str, title: Vec<Span<'static>>, tail: String| -> Line<'static> {
            let used: usize =
                3 + title.iter().map(|s| s.content.width()).sum::<usize>() + tail.width() + 2;
            let mut spans = vec![Span::styled(format!("{left}─ "), frame)];
            spans.extend(title);
            spans.push(Span::styled(
                format!(
                    " {}{tail}{right}",
                    "─".repeat(width.saturating_sub(used + 1))
                ),
                frame,
            ));
            Line::from(spans)
        };
    // `│ … │`, the content padded to the box.
    let row = |spans: Vec<Span<'static>>| -> Line<'static> {
        let used: usize = spans.iter().map(|s| s.content.width()).sum();
        let mut out = vec![Span::styled("│ ", frame)];
        out.extend(spans);
        out.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
        out.push(Span::styled(" │", frame));
        Line::from(out)
    };
    let header = if q.header.is_empty() {
        "Question".to_string()
    } else {
        q.header.clone()
    };
    let place = if ask.questions.len() > 1 {
        format!(" {}/{} ─", ask.at + 1, ask.questions.len())
    } else {
        String::new()
    };
    let mut out = vec![edge(
        "╭",
        "╮",
        vec![Span::styled(
            clip_width(&header, inner.saturating_sub(10)),
            frame.add_modifier(Modifier::BOLD),
        )],
        place,
    )];
    for l in wrap(&q.text, inner) {
        out.push(row(vec![Span::styled(
            l,
            Style::default().add_modifier(Modifier::BOLD),
        )]));
    }
    out.push(row(Vec::new()));
    for (i, (label, desc)) in q.options.iter().enumerate() {
        let here = i == ask.cursor && ask.custom.is_empty();
        let chosen = ask.chosen.get(i).copied().unwrap_or(false);
        let (mark, mark_style) = match (q.multiple, chosen, here) {
            (true, true, _) => (
                "☑",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            (true, false, _) => ("☐", dim()),
            (false, _, true) => ("◉", accent),
            (false, _, false) => ("○", dim()),
        };
        let label_style = if here {
            accent
        } else if chosen {
            Style::default().fg(Color::Green)
        } else {
            Style::default()
        };
        let mut spans = vec![
            Span::styled(if here { "❯ " } else { "  " }, accent),
            Span::styled(format!("{mark} "), mark_style),
            Span::styled(format!("{}. ", i + 1), dim()),
        ];
        let used = 7 + (i + 1).to_string().len();
        let label = clip_width(label, inner.saturating_sub(used));
        let room = inner.saturating_sub(used + label.width());
        spans.push(Span::styled(label, label_style));
        if !desc.is_empty() && room > 6 {
            spans.push(Span::styled(clip_width(&format!(" · {desc}"), room), dim()));
        }
        out.push(row(spans));
    }
    let typing = !ask.custom.is_empty() || ask.cursor >= q.options.len();
    // The terminal's own cursor stands at the end of what is typed (set in
    // `draw`), as in the input box; no drawn bar.
    let custom = if !ask.custom.is_empty() {
        Span::styled(clip_width(&ask.custom, inner.saturating_sub(5)), accent)
    } else {
        Span::styled("Type something else…", if typing { accent } else { dim() })
    };
    let typed_w = if ask.custom.is_empty() {
        0
    } else {
        custom.content.width()
    };
    let at = typing.then(|| (out.len(), (2 + 2 + 2 + typed_w) as u16));
    out.push(row(vec![
        Span::styled(if typing { "❯ " } else { "  " }, accent),
        Span::styled("✎ ", if typing { accent } else { dim() }),
        custom,
    ]));
    let keys = format!(
        "↑↓/jk move · {}Enter confirm · Esc skip",
        if q.multiple { "Space select · " } else { "" }
    );
    out.push(edge(
        "╰",
        "╯",
        vec![Span::styled(
            clip_width(&keys, inner.saturating_sub(4)),
            dim(),
        )],
        String::new(),
    ));
    (out, at)
}

pub fn draw(f: &mut Frame, app: &mut App, cache: &mut Cache) {
    let area = f.area();
    let width = area.width as usize;
    // Two borders and the "› " prompt before the text.
    let (in_lines, cursor) = app.input.layout(width.saturating_sub(4 + PROMPT_W));
    let input_h = (in_lines.len().clamp(1, 8) + 2) as u16;
    let mut pending = pending_lines(app, width);
    let (ask, ask_at) = ask_lines(app, width);
    let ask_at = ask_at.map(|(row, col)| (pending.len() + row, col));
    pending.extend(ask);
    let pend_h = (pending.len() as u16).min(area.height / 2);
    let mut activity = summary_lines(app, width);
    let summary_h = activity.len() as u16;
    if app.prefs.todos {
        activity.extend(todo_lines(app, width));
    }
    activity.extend(fleet_lines(app, width));
    activity.extend(activity_line(app));
    let act_h = (activity.len() as u16).min(area.height / 2);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(act_h),
            Constraint::Length(pend_h),
            Constraint::Length(input_h),
            Constraint::Length(1),
        ])
        .split(area);
    if act_h > 0 {
        f.render_widget(Paragraph::new(activity), rows[1]);
    }
    app.summary_area = (summary_h > 0)
        .then(|| Rect::new(rows[1].x, rows[1].y, rows[1].width, summary_h.min(act_h)));
    let chunks = [rows[0], rows[2], rows[3], rows[4]];

    // Transcript, bottom-anchored, scrolled up by `app.scroll` lines; only
    // the visible window is copied out of the cache.
    let tw = chunks[0].width as usize;
    let items = app.shown_items();
    let mut sizes = Vec::with_capacity(items.len());
    let prefs = app.prefs;
    for e in items {
        sizes.push(cache.get(e, tw, prefs).len());
    }
    if cache.lines.len() > items.len() {
        let alive: std::collections::HashSet<u64> = items.iter().map(|e| e.id).collect();
        cache.lines.retain(|id, _| alive.contains(id));
    }
    let total: usize = sizes.iter().sum();
    let mut scroll = app.scroll;
    if scroll > 0 && total > cache.total {
        scroll += total - cache.total;
    }
    cache.total = total;
    let h = chunks[0].height as usize;
    scroll = scroll.min(total.saturating_sub(h));
    let end = total - scroll;
    let start = end.saturating_sub(h);
    let mut shown: Vec<Line> = (0..h.saturating_sub(end - start))
        .map(|_| Line::raw(""))
        .collect();
    let mut at = 0;
    for (e, n) in items.iter().zip(&sizes) {
        let (a, b) = (at.max(start), (at + n).min(end));
        if a < b {
            let from = shown.len();
            shown.extend(cache.get(e, tw, prefs)[a - at..b - at].iter().cloned());
            // A running tool's bullet blinks.
            if a == at
                && matches!(
                    e.item,
                    Item::Tool {
                        status: ToolStatus::Running,
                        ..
                    }
                )
                && (app.started.elapsed().as_millis() / 500) % 2 == 1
            {
                if let Some(span) = shown[from].spans.first_mut() {
                    span.content = "  ".into();
                }
            }
        }
        at += n;
    }
    app.scroll = scroll;
    // The rows as text, for selecting; the selection marked on them.
    app.transcript_area = chunks[0];
    app.screen_rows = shown
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    if let Some((a, b)) = app.selection {
        let ((r0, c0), (r1, c1)) = super::select::ordered(a, b);
        for r in r0..=r1 {
            if let Some(l) = shown.get_mut(r as usize) {
                let from = if r == r0 { c0 as usize } else { 0 };
                let to = if r == r1 { c1 as usize + 1 } else { usize::MAX };
                *l = super::select::highlight(std::mem::take(l), from, to);
            }
        }
    }
    f.render_widget(Paragraph::new(shown), chunks[0]);
    if app.scroll > 0 {
        let tag = format!(" ↓ {} more lines · Ctrl+End jump to latest ", app.scroll);
        let r = Rect::new(
            chunks[0].right().saturating_sub(tag.width() as u16 + 1),
            chunks[0].bottom().saturating_sub(1),
            tag.width() as u16,
            1,
        );
        f.render_widget(
            Paragraph::new(Line::styled(tag, dim().add_modifier(Modifier::REVERSED))),
            r,
        );
    }

    // The command menu (or the session list) floats over the transcript's
    // last rows.
    let menu = match (&app.picker, app.mcp_sel, &app.mcp) {
        (Some(p), _, _) => picker_lines(p, width, chunks[0].height as usize),
        (None, Some(sel), Some(m)) => mcp_lines(app, &m.status(), sel, width),
        _ if app.settings_sel.is_some() => settings_lines(app, width),
        _ if app.summary_view.is_some() => summary_history_lines(app, width),
        _ => menu_lines(app, width),
    };
    let mut menu_at = None;
    if !menu.is_empty() {
        let mh = (menu.len() as u16).min(chunks[0].height);
        let r = Rect::new(chunks[0].x, chunks[0].bottom() - mh, chunks[0].width, mh);
        f.render_widget(ratatui::widgets::Clear, r);
        f.render_widget(Paragraph::new(menu), r);
        // The picker takes typing as its filter: the cursor stands there.
        if let Some(p) = &app.picker {
            menu_at = Some(Position::new(r.x + picker_filter_col(p) as u16, r.y));
        }
    }

    if pend_h > 0 {
        f.render_widget(Paragraph::new(pending), chunks[1]);
    }

    let border = if app.plan {
        Color::Magenta
    } else if app.running() {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let title = if let Some((said, _)) = app
        .toast
        .as_ref()
        .filter(|(_, at)| at.elapsed().as_secs() < 2)
    {
        format!(" {said} ")
    } else if app.ask.is_some() {
        " Answer the question above ".to_string()
    } else if app.in_side() {
        let main = if app.running() {
            "working"
        } else if app.goal_driving() {
            "auto"
        } else {
            "idle"
        };
        format!(
            " Side conversation · main {main} · Esc or {} main · Ctrl+C close ",
            side_key_label()
        )
    } else {
        let side = match &app.side_chat {
            Some(s) if s.busy => format!(" · {} side (answering)", side_key_label()),
            Some(_) => format!(" · {} side", side_key_label()),
            None => String::new(),
        };
        let base = match app.bare_command() {
            Some(cmd) => format!(" Enter runs {cmd} · Esc sends it as text"),
            None if app.running() => " Enter: steer · Tab: queue · Esc: interrupt".to_string(),
            None => String::new(),
        };
        if base.is_empty() && side.is_empty() {
            String::new()
        } else {
            format!("{base}{side} ")
        }
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .title(Span::styled(title, dim()));
    let skip = cursor.0.saturating_sub(7);
    let prompt = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let command = command_prefix(app);
    let runs = enter_runs(app);
    let last = in_lines.len().saturating_sub(1);
    let text: Vec<Line> = in_lines
        .iter()
        .enumerate()
        .skip(skip)
        .map(|(i, l)| {
            let mut spans = vec![Span::styled(if i == 0 { "› " } else { "  " }, prompt)];
            let (head, rest) = match command.filter(|_| i == 0) {
                Some(n) => l.split_at(l.char_indices().nth(n).map_or(l.len(), |(b, _)| b)),
                None => ("", l.as_str()),
            };
            if !head.is_empty() {
                spans.push(Span::styled(head.to_string(), special()));
            }
            spans.extend(marked_spans(rest));
            // Enter would run it: said where the eye is, after the text.
            if runs && i == last {
                spans.push(Span::styled("  ⏎ Enter", dim()));
            }
            Line::from(spans)
        })
        .collect();
    let input_area = chunks[2];
    f.render_widget(Paragraph::new(text).block(block), input_area);
    // The cursor stands where typing goes: the picker's filter, the
    // question's own answer while it takes the keys, else the input.
    let ask_at = ask_at
        .filter(|(row, _)| *row < pend_h as usize)
        .map(|(row, col)| Position::new(chunks[1].x + col, chunks[1].y + row as u16));
    f.set_cursor_position(menu_at.or(ask_at).unwrap_or(Position::new(
        input_area.x + 1 + PROMPT_W as u16 + cursor.1 as u16,
        input_area.y + 1 + (cursor.0 - skip) as u16,
    )));

    status(f, app, chunks[3]);
}

/// The model's task list above the input: done ones ticked, the one in
/// progress highlighted, at most eight lines (done ones fold into a count
/// when it is longer), with progress on the last.
/// `/summary`: two lines on what the agent is doing, first above the input.
fn summary_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let s = app.summary.lock().unwrap();
    if !s.on {
        return Vec::new();
    }
    let text = match &s.text {
        Some(t) => t.clone(),
        None if s.busy => return vec![Line::styled("≡ summarizing…", dim())],
        None => return Vec::new(),
    };
    // Wrapped, not clipped: a narrow window still shows all of it.
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        let style = if i == 0 { Style::default() } else { dim() };
        for (j, part) in wrap(l, width.saturating_sub(3)).into_iter().enumerate() {
            let head = if i == 0 && j == 0 {
                Span::styled("≡ ", Style::default().fg(Color::Cyan))
            } else {
                Span::raw("  ")
            };
            out.push(Line::from(vec![head, Span::styled(part, style)]));
        }
    }
    out
}

/// The summaries so far, newest last, `SUMMARY_ROWS` at a time.
fn summary_history_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let s = app.summary.lock().unwrap();
    let n = s.history.len();
    let mut out = vec![Line::styled(
        format!(
            "Summary history · {n} · ↑↓ or Ctrl+n/p scroll · Esc or click the summary to close"
        ),
        dim().add_modifier(Modifier::BOLD),
    )];
    if n == 0 {
        out.push(Line::styled("  no summaries yet", dim()));
        return out;
    }
    let off = app
        .summary_view
        .unwrap_or(0)
        .min(n.saturating_sub(super::app::SUMMARY_ROWS));
    let end = n - off;
    let start = end.saturating_sub(super::app::SUMMARY_ROWS);
    if start > 0 {
        out.push(Line::styled(format!("  ↑ {start} earlier"), dim()));
    }
    // The text on the left, how long ago on the right of its first row.
    const AGO_W: usize = 8;
    let text_w = width.saturating_sub(AGO_W + 4);
    let now = chrono::Local::now();
    for (at, text) in &s.history[start..end] {
        let mut first = true;
        for (i, l) in text.lines().enumerate() {
            let style = if i == 0 { Style::default() } else { dim() };
            for part in wrap(l, text_w) {
                let mut spans = vec![Span::raw("  "), Span::styled(part.clone(), style)];
                if std::mem::take(&mut first) {
                    let pad = text_w.saturating_sub(part.width()) + 2;
                    spans.push(Span::styled(
                        format!(
                            "{}{:>AGO_W$}",
                            " ".repeat(pad),
                            ago((now - *at).num_seconds())
                        ),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                out.push(Line::from(spans));
            }
        }
    }
    if off > 0 {
        out.push(Line::styled(format!("  ↓ {off} newer"), dim()));
    }
    out
}

/// `12s ago`, `5m ago`, `3h ago`, `2d ago`.
fn ago(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

fn todo_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    const MAX: usize = 8;
    let todos = &app.todos;
    if todos.is_empty() {
        return Vec::new();
    }
    let finished = |s: &str| s == "completed" || s == "cancelled";
    let done = todos.iter().filter(|(_, s)| s == "completed").count();
    let mut rows: Vec<(&str, &str)> = todos
        .iter()
        .map(|(c, s)| (c.as_str(), s.as_str()))
        .collect();
    let mut folded = 0;
    if rows.len() > MAX {
        folded = rows.iter().filter(|(_, s)| finished(s)).count();
        rows.retain(|(_, s)| !finished(s));
    }
    let blink = (app.started.elapsed().as_millis() / 500).is_multiple_of(2);
    let mut out = Vec::new();
    if folded > 0 {
        out.push(Line::styled(
            format!("✓ {folded} done"),
            Style::default().fg(Color::Green),
        ));
    }
    let room = MAX - out.len();
    let more = rows.len().saturating_sub(room);
    if more > 0 {
        rows.truncate(room - 1);
    }
    for (content, status) in rows {
        let (mark, mark_style, text_style) = match status {
            "completed" => (
                "☑",
                Style::default().fg(Color::Green),
                dim().add_modifier(Modifier::CROSSED_OUT),
            ),
            "cancelled" => ("☒", dim(), dim().add_modifier(Modifier::CROSSED_OUT)),
            "in_progress" => (
                if blink { "◼" } else { "◻" },
                Style::default().fg(Color::Cyan),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            _ => ("☐", dim(), Style::default()),
        };
        out.push(Line::from(vec![
            Span::styled(format!("{mark} "), mark_style),
            Span::styled(clip_width(content, width.saturating_sub(14)), text_style),
        ]));
    }
    if more > 0 {
        out.push(Line::styled(format!("  … +{more} more"), dim()));
    }
    // Progress at the right of the last line.
    if let Some(last) = out.last_mut() {
        let tail = format!("{done}/{}", todos.len());
        let used: usize = last.spans.iter().map(|s| s.content.width()).sum();
        last.spans.push(Span::raw(
            " ".repeat(width.saturating_sub(used + tail.width() + 1)),
        ));
        last.spans.push(Span::styled(tail, dim()));
    }
    out
}

/// The subagents panel: one line each, running ones first, at most eight.
fn fleet_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    use bp_tools::fleet::Status;
    const MAX: usize = 8;
    let Some(f) = &app.fleet else {
        return Vec::new();
    };
    let mut runs = f.live();
    if runs.is_empty() {
        return Vec::new();
    }
    runs.sort_by_key(|r| (r.status.finished(), r.status == Status::Queued));
    let blink = (app.started.elapsed().as_millis() / 500).is_multiple_of(2);
    let mut out = Vec::new();
    for r in runs.iter().take(MAX) {
        let (mark, color) = match r.status {
            Status::Running => (if blink { "●" } else { "○" }, Color::Cyan),
            Status::Queued => ("◌", Color::DarkGray),
            Status::Done => ("✓", Color::Green),
            Status::Incomplete => ("◐", Color::Magenta),
            Status::Failed => ("✗", Color::Red),
            Status::Stopped => ("■", Color::DarkGray),
        };
        let what = match r.status {
            Status::Running | Status::Queued => r.activity.clone(),
            Status::Incomplete => "hit its step limit".into(),
            s => format!("{s:?}").to_lowercase(),
        };
        let tail = format!(
            "  {}k · {}",
            r.tokens.div_ceil(1000),
            super::app::duration(r.elapsed.as_secs())
        );
        let head = format!("{} {} · {}", r.id, r.kind, r.description);
        let room = width.saturating_sub(tail.width() + 4);
        let body = clip_width(&format!("{head} — {what}"), room);
        out.push(Line::from(vec![
            Span::styled(format!("{mark} "), Style::default().fg(color)),
            Span::raw(body.clone()),
            Span::raw(" ".repeat(room.saturating_sub(body.width()))),
            Span::styled(tail, dim()),
        ]));
    }
    if runs.len() > MAX {
        out.push(Line::styled(
            format!("  … +{} more · /agents", runs.len() - MAX),
            dim(),
        ));
    }
    out
}

/// Above the input while a turn runs, Claude Code style:
/// "✶ Thinking… (50s · ↓ 759 tokens)".
fn activity_line(app: &App) -> Option<Line<'static>> {
    let side = app.in_side();
    let goal = if side {
        None
    } else {
        app.goal.lock().unwrap().clone()
    };
    let checking = goal.as_ref().is_some_and(|g| g.checking);
    let busy = if side {
        app.side_chat.as_ref().is_some_and(|s| s.busy)
    } else {
        app.running()
    };
    if !busy && !checking {
        return None;
    }
    const GLYPHS: &[&str] = &["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
    let glyph = GLYPHS[(app.started.elapsed().as_millis() / 120) as usize % GLYPHS.len()];
    let tool = app.shown_items().iter().rev().find_map(|e| match &e.item {
        Item::Tool {
            name,
            status: ToolStatus::Running,
            ..
        } => Some(name.clone()),
        _ => None,
    });
    let open = app.shown_items().iter().rev().find_map(|e| match &e.item {
        Item::Assistant {
            text,
            thinking,
            done: false,
        } => Some((!text.is_empty(), !thinking.is_empty())),
        _ => None,
    });
    let doing = if checking {
        match goal.as_ref().map(|g| g.mode) {
            Some(crate::goal::Mode::Auto) => "Deciding the next step…".to_string(),
            _ => "Checking the goal…".to_string(),
        }
    } else if let Some(m) = &app.state_msg {
        m.clone()
    } else if let Some(t) = tool {
        let v = verbs(&t).1;
        format!("{}…", if v.is_empty() { "Running" } else { v })
    } else {
        match open {
            Some((true, _)) => "Writing…".into(),
            Some((false, true)) => "Thinking…".into(),
            _ => "Waiting for the model…".into(),
        }
    };
    let secs = app.turn_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
    let tokens = app.turn_tokens + app.stream_chars as u64 / 4;
    let accent = Style::default().fg(Color::Cyan);
    let goal_tag = goal
        .map(|g| match g.mode {
            crate::goal::Mode::Goal => format!(" · ◎ goal turn {}", g.turns + 1),
            crate::goal::Mode::Auto => format!(" · ⟳ auto {}/{}", g.turns + 1, g.max_turns()),
        })
        .unwrap_or_default();
    Some(Line::from(vec![
        Span::styled(format!("{glyph} {doing} "), accent),
        Span::styled(
            format!(
                "({} · ↓ {} tokens{goal_tag} · Esc to interrupt)",
                super::app::duration(secs),
                super::app::short_count(tokens)
            ),
            dim(),
        ),
    ]))
}

/// The model spec as the status line shows it: the provider's `opencode`
/// family abbreviated and a free tier's `-free` dropped, so
/// `opencode/deepseek-v4.1-flash-free` reads `oc/deepseek-v4.1-flash`.
/// The full spec stays in `/status`.
fn short_model(spec: &str) -> String {
    let Some((provider, model)) = spec.split_once('/') else {
        return spec.to_string();
    };
    let mut provider = provider.replace("opencode", "oc");
    if let Some(rest) = provider.strip_prefix("oc-") {
        provider = format!("oc{rest}");
    }
    let model = model.strip_suffix("-free").unwrap_or(model);
    format!("{provider}/{model}")
}

fn status(f: &mut Frame, app: &App, area: Rect) {
    let pct = (app.context_tokens * 100).checked_div(app.context_limit).unwrap_or(0);
    // A goal or auto: what, then how long it has been at it (pauses
    // included), which stays when the line is short of room.
    let (left, elapsed) = match app.goal.lock().unwrap().as_ref() {
        Some(g) => {
            let what = if g.condition.is_empty() {
                "auto"
            } else {
                g.condition.lines().next().unwrap_or("")
            };
            (
                format!(" {} {what}", g.glyph()),
                format!(" · {}", super::app::duration(g.started.elapsed().as_secs())),
            )
        }
        None => (
            app.title
                .as_deref()
                .map(|t| format!(" {t}"))
                .unwrap_or_default(),
            String::new(),
        ),
    };
    let stats = app.prefs.stats;
    let mem = memory_bytes()
        .filter(|_| stats)
        .map(|b| format!(" · mem {:.1}M", b as f64 / 1048576.0))
        .unwrap_or_default();
    let bg = match bp_tools::terminals::global().running() {
        0 => String::new(),
        n => format!(" · ⧉ {n} bg"),
    };
    let rev = app
        .reverse
        .as_ref()
        .and_then(|r| r.badge())
        .map(|b| format!(" · {b}"))
        .unwrap_or_default();
    let bg = format!("{bg}{}{rev}", super::loops::status_badge(&app.loops, chrono::Utc::now()));
    let speed = app
        .speed
        .short()
        .filter(|_| stats)
        .map(|s| format!(" · {s}"))
        .unwrap_or_default();
    let right = format!(
        "req {} · {} · {} · ctx {}k ({pct}%){speed}{bg}{mem} ",
        human_bytes(bp_llm::last_request_bytes()),
        short_model(&app.model),
        app.thinking,
        app.context_tokens / 1000
    );
    // Not enough room: the left side (title, messages) gives way first.
    let room = (area.width as usize).saturating_sub(right.width() + 1);
    let room_left = room.saturating_sub(elapsed.width());
    let left = if left.width() > room_left {
        // Clipped to nothing: the glyph at least says what the time is of.
        let c = clip_width(&left, room_left);
        if c.trim().is_empty() && !elapsed.is_empty() {
            left.chars().take(2).collect()
        } else {
            c
        }
    } else {
        left
    };
    let left = format!("{left}{elapsed}");
    let gap = (area.width as usize)
        .saturating_sub(left.width() + right.width())
        .max(1);
    let line = Line::from(vec![
        Span::styled(left, dim()),
        Span::raw(" ".repeat(gap)),
        Span::styled(right, dim()),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

/// This process's memory as Activity Monitor counts it (phys_footprint).
#[cfg(target_os = "macos")]
fn memory_bytes() -> Option<u64> {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            &mut info as *mut _ as *mut libc::rusage_info_t,
        )
    };
    (rc == 0).then_some(info.ri_phys_footprint)
}

/// Resident set size from /proc.
#[cfg(not(target_os = "macos"))]
fn memory_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

/// `s` cut to `w` display columns, with an ellipsis.
fn clip_width(s: &str, w: usize) -> String {
    if w < 2 {
        return if s.width() <= w {
            s.to_string()
        } else {
            String::new()
        };
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw + 1 > w {
            out.push('…');
            return out;
        }
        out.push(c);
        used += cw;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_todos(list: &[(&str, &str)]) -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        app.todos = list
            .iter()
            .map(|(c, s)| (c.to_string(), s.to_string()))
            .collect();
        app
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn a_command_in_the_input_is_marked() {
        let mut app = app_with_todos(&[]);
        let mut at = |text: &str| {
            app.input.set(text);
            command_prefix(&app)
        };
        assert_eq!(at("side hi"), Some(4));
        assert_eq!(at("btw hi"), Some(3));
        assert_eq!(at(" auto fix it"), Some(5), "a leading space counts");
        assert_eq!(at("/status"), Some(7));
        assert_eq!(at("hello there"), None);
        assert_eq!(at("status of the build"), None, "a message, not a command");
        assert_eq!(at("修一下 auto"), None);
    }

    #[test]
    fn enter_is_shown_when_it_runs_a_command() {
        let mut app = app_with_todos(&[]);
        let mut runs = |text: &str| {
            app.input.set(text);
            enter_runs(&app)
        };
        assert!(
            runs("auto")
                && runs("auto stop")
                && runs("status")
                && runs("side what now")
                && runs("btw what now")
        );
        assert!(runs("/auto stop") && runs("/status") && runs("/oracle is it right"));
        assert!(!runs("au"), "a part of a name runs nothing");
        assert!(!runs("/oracle"), "its question is still missing");
        assert!(!runs("fix the login page") && !runs("修一下 auto"));
    }

    #[test]
    fn file_mentions_and_image_marks_stand_out() {
        let marked = |l: &str| {
            marked_spans(l)
                .into_iter()
                .filter(|s| s.style == special())
                .map(|s| s.content.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            marked("看 @src/main.rs 和 [Image #1] 再说"),
            ["@src/main.rs", "[Image #1]"]
        );
        assert_eq!(
            marked("mail me@x.com"),
            Vec::<String>::new(),
            "an @ inside a word is not a mention"
        );
        assert_eq!(marked_spans("plain").len(), 1);
    }

    #[test]
    fn summary_history_shows_ten_and_scrolls() {
        let mut app = app_with_todos(&[]);
        let now = chrono::Local::now();
        app.summary.lock().unwrap().history = (1..=15)
            .map(|i| {
                (
                    now - chrono::Duration::seconds(16 - i),
                    format!("step {i}\nthen {}", i + 1),
                )
            })
            .collect();
        app.summary_view = Some(0);
        let l = text(&summary_history_lines(&app, 80));
        assert!(
            l[1].contains("↑ 5 earlier")
                && l[2].contains("step 6")
                && l.last().unwrap().contains("then 16"),
            "{l:?}"
        );
        assert_eq!(l.iter().filter(|r| r.contains("step ")).count(), 10);
        let row = l.iter().find(|r| r.contains("step 15")).unwrap();
        assert!(
            row.starts_with("  step 15") && row.ends_with("1s ago") && row.width() == 80,
            "{row:?}"
        );
        assert!(
            !l.iter()
                .find(|r| r.contains("then 16"))
                .unwrap()
                .contains("ago"),
            "only the first row of an entry carries its time"
        );
        assert_eq!(
            (ago(-3), ago(59), ago(60), ago(3599), ago(7200), ago(90000)),
            (
                "0s ago".into(),
                "59s ago".into(),
                "1m ago".into(),
                "59m ago".into(),
                "2h ago".into(),
                "1d ago".into()
            )
        );
        app.summary_view = Some(3);
        let l = text(&summary_history_lines(&app, 80));
        assert!(
            l[1].contains("↑ 2 earlier")
                && l.iter().any(|r| r.contains("step 12"))
                && !l.iter().any(|r| r.contains("step 13"))
                && l.last().unwrap().contains("↓ 3 newer"),
            "{l:?}"
        );
        app.summary_view = Some(99);
        let l = text(&summary_history_lines(&app, 80));
        assert!(
            l[1].contains("step 1") && l.last().unwrap().contains("↓ 5 newer"),
            "{l:?}"
        );
    }

    #[test]
    fn the_task_list_shows_progress_and_folds_done_ones() {
        let app = app_with_todos(&[
            ("read", "completed"),
            ("edit", "in_progress"),
            ("test", "pending"),
        ]);
        let l = text(&todo_lines(&app, 60));
        assert_eq!(l.len(), 3);
        assert!(
            l[0].starts_with("☑ read") && l[2].starts_with("☐ test") && l[2].ends_with("1/3"),
            "{l:?}"
        );
        let many: Vec<(String, String)> = (0..12)
            .map(|i| {
                (
                    format!("t{i}"),
                    if i < 6 { "completed" } else { "pending" }.to_string(),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let l = text(&todo_lines(&app_with_todos(&refs), 60));
        assert!(l.len() <= 8, "{l:?}");
        assert!(
            l[0].starts_with("✓ 6 done")
                && l.iter().any(|x| x.starts_with("☐ t6"))
                && !l.iter().any(|x| x.contains("t0")),
            "{l:?}"
        );
        assert!(todo_lines(&app_with_todos(&[]), 60).is_empty());
    }

    #[test]
    fn shell_tokens_are_coloured() {
        let colour = |cmd: &str, tok: &str| {
            highlight_shell(cmd)
                .into_iter()
                .find(|(t, _)| t == tok)
                .and_then(|(_, s)| s.fg)
        };
        let cmd = "rg -n 'vfc_code' ios | tail -40 && for f in a b; do jq . $f; done";
        assert_eq!(colour(cmd, "rg"), Some(Color::Cyan));
        assert_eq!(colour(cmd, "-n"), Some(Color::Magenta));
        assert_eq!(colour(cmd, "'vfc_code'"), Some(Color::Green));
        assert_eq!(colour(cmd, "tail"), Some(Color::Cyan));
        assert_eq!(colour(cmd, "for"), Some(Color::Magenta));
        assert_eq!(colour(cmd, "jq"), Some(Color::Cyan));
        assert_eq!(colour(cmd, "ios"), None);
        assert_eq!(
            highlight_shell(cmd)
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<String>(),
            cmd
        );
    }

    #[test]
    fn clipping_to_nothing_stays_within_the_width() {
        assert_eq!(clip_width("abc", 0), "");
        assert_eq!(clip_width("abc", 1), "");
        assert_eq!(clip_width("a", 1), "a");
        assert!(clip_width("中文字符", 3).width() <= 3);
    }

    #[test]
    fn clipping_counts_display_width() {
        assert_eq!(clip_width("abcdef", 4), "abc…");
        assert_eq!(clip_width("中文中文", 5), "中文…");
    }

    #[test]
    fn previews_hide_wrappers() {
        let read = "<path>/a</path>\n<type>file</type>\n<content>\n1: x\n\n(End of file - total 1 lines)\n</content>";
        assert_eq!(
            preview("read", read),
            (vec!["(End of file - total 1 lines)"], 0)
        );
        let bash = "partial\n\n<shell_metadata>\nshell tool terminated command after exceeding timeout 5 ms.\n</shell_metadata>";
        assert_eq!(
            preview("bash", bash).0,
            vec![
                "partial",
                "shell tool terminated command after exceeding timeout 5 ms."
            ]
        );
    }

    #[test]
    fn wraps_at_spaces_and_inside_long_words() {
        assert_eq!(wrap("aaa bbb ccc", 8), ["aaa bbb", "ccc"]);
        assert_eq!(wrap(&"x".repeat(20), 8), ["xxxxxxxx", "xxxxxxxx", "xxxx"]);
        assert_eq!(wrap("中文中文中文", 8), ["中文中文", "中文"]);
    }

    #[test]
    fn a_summary_wraps_in_a_narrow_window() {
        let app = app_with_todos(&[]);
        {
            let mut s = app.summary.lock().unwrap();
            s.on = true;
            s.text = Some("editing the picker so long titles keep their width\nthen tests".into());
        }
        let l = text(&summary_lines(&app, 24));
        assert_eq!(
            l,
            [
                "≡ editing the picker",
                "  so long titles keep",
                "  their width",
                "  then tests"
            ]
        );
        assert!(l.iter().all(|x| x.width() <= 24));
    }

    #[test]
    fn a_long_meta_does_not_squeeze_the_picker_title_out() {
        let row = super::super::app::PickRow {
            id: "work/glm-5.3".into(),
            title: "work/glm-5.3".into(),
            meta: "1000k ctx · reasoning · from opencode account someone@example.com (Default)"
                .into(),
        };
        let p = super::super::app::Picker {
            kind: super::super::app::PickKind::Models,
            rows: vec![row],
            sel: 0,
            filter: String::new(),
        };
        let lines = text(&picker_lines(&p, 40, 10));
        assert!(
            lines[1].starts_with("› work/glm-5.3  1000k ctx"),
            "{lines:?}"
        );
        assert!(lines[1].width() <= 40, "{lines:?}");
        // Typing goes after the filter: the cursor stands there.
        assert_eq!(picker_filter_col(&p), "Models · ".width());
        let p = super::super::app::Picker {
            filter: "glm".into(),
            ..p
        };
        assert_eq!(picker_filter_col(&p), "Models · filter: glm".width());
    }

    #[test]
    fn the_status_line_shortens_the_model() {
        assert_eq!(
            short_model("opencode/deepseek-v4.1-flash-free"),
            "oc/deepseek-v4.1-flash"
        );
        assert_eq!(short_model("opencode-go/kimi-k3"), "ocgo/kimi-k3");
        assert_eq!(
            short_model("gateway/deepseek-v4.1-flash"),
            "gateway/deepseek-v4.1-flash"
        );
        assert_eq!(short_model("work/claude-opus-5-5"), "work/claude-opus-5-5");
        assert_eq!(short_model("bare"), "bare");
    }
}
