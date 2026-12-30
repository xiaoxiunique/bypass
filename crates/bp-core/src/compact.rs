//! Context management: overflow detection, pruning old tool output,
//! and structured summaries. The prompt and the serialization follow
//! OpenCode (`packages/core/src/session/compaction.ts`, imported by v1).

use bp_types::{Message, Part, Role};

pub const SYSTEM: &str = "You are a context summarization agent. You are given a conversation between a user and an agent. Your goal is to produce a structured summary matching the format specified so another coding agent can continue the work.

Always follow the exact output structure requested by the user prompt. Keep every section, preserve exact file paths and identifiers when known, and prefer terse bullets over paragraphs.

Do not continue the conversation. Do not respond to any questions in the conversation. Only output the structured summary in the exact format requested by the user prompt. Respond in the same language as the conversation.";

const TEMPLATE: &str = r#"Output exactly the Markdown structure shown inside <template> and keep the section order unchanged. Do not include the <template> tags in your response.
<template>
## Objective
- [one or two brief sentences describing what the user is trying to accomplish]

## Important Details
- [constraints/preferences, decisions and why, important facts/assumptions, exact context needed to continue, or "(none)"]

## Work State
### Completed
- [finished work, verified facts, or changes made; otherwise "(none)"]

### Active
- [current work, partial changes, or investigation state; otherwise "(none)"]

### Blocked
- [blockers, failing commands, or unknowns; otherwise "(none)"]

## Next Move
1. [immediate concrete action, or "(none)"]
2. [next action if known, or "(none)"]

## Relevant Files
- [file or directory path: why it matters, or "(none)"]
</template>

Rules:
- Keep every section, even when empty.
- Use terse bullets, not prose paragraphs.
- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers when known.
- Do not mention the summary process or that context was compacted."#;

const UPDATE: &str = "The <prior-summary> summarizes everything that happened before the <conversation>. Construct a new summary that combines both. The <prior-summary> is discarded after this: anything you do not carry into the new summary is lost.

When combining:
- Carry forward objectives, constraints, user directives, decisions, and parallel workstreams from the <prior-summary> even when the <conversation> does not mention them. Drop only what is finished and no longer needed.
- The <conversation> is more recent than the <prior-summary>. Where they conflict, the conversation wins: state the corrected fact and drop the old claim.
- Add new progress, decisions, constraints, and context from the conversation.
- Move completed work from \"Active\" to \"Completed\".
- If a blocker has been resolved, update the summary to reflect that while keeping any details still needed to continue the work.
- Update \"Objective\" and \"Next Move\" to reflect the current work state.";

pub const CLEARED: &str = "[Old tool result content cleared]";
pub const SUMMARY_MAX_TOKENS: u64 = 8192;
/// Room for a summary asked of the session's own model (thinking may take
/// part of it).
pub const IN_PLACE_MAX_TOKENS: u64 = 16_000;
const TOOL_OUTPUT_MAX_CHARS: usize = 2000;
pub const PRUNE_PROTECT: u64 = 40_000;
pub const PRUNE_MINIMUM: u64 = 20_000;

/// The share of the context window at which a session compacts itself.
pub const DEFAULT_THRESHOLD: f64 = 0.8;

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub auto: bool,
    pub prune: bool,
    pub reserved: Option<u64>,
    /// Compact once the context reaches this share of the window.
    pub threshold: f64,
}

impl Default for Policy {
    /// Pruning off: clearing old tool output rewrites the middle of the
    /// history, so the next request reads everything after it at the full
    /// price — more, over a session's remaining requests, than the smaller
    /// context saves. It is done when that request misses the cache anyway
    /// (a model switch); `prune = true` brings OpenCode's every-turn pruning
    /// back.
    fn default() -> Self {
        Policy { auto: true, prune: false, reserved: None, threshold: DEFAULT_THRESHOLD }
    }
}

/// Context tokens a request may use before compacting: the window less
/// the output each request asks room for (`max_tokens`, at most 32k), as
/// OpenCode's overflow check has it; a configured reserve that is larger
/// wins.
pub fn usable(context: u64, max_output: u64, reserved: Option<u64>) -> u64 {
    let max_out = max_output.min(32_000);
    context.saturating_sub(max_out.max(reserved.unwrap_or(0)))
}

/// Where a session compacts itself: `threshold` of the window, and never
/// past what a request may use (`usable`).
pub fn trigger(context: u64, max_output: u64, policy: &Policy) -> u64 {
    let share = (context as f64 * policy.threshold.clamp(0.1, 1.0)) as u64;
    share.min(usable(context, max_output, policy.reserved))
}

/// ASCII at about four characters a token; CJK and other wide scripts at
/// about one a character (chars/4 undercounts Chinese by half or more).
pub fn estimate(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut wide = 0u64;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii.div_ceil(4) + wide
}

/// Images the history may carry before the session compacts. Each rides on
/// every request in full — the prompt cache saves the provider's prefill, not
/// the upload — and taking old ones out of the middle of the history would
/// cost the cache everything after them. Compaction rebuilds the prefix anyway,
/// so it is where they go.
pub const IMAGE_BUDGET_BYTES: u64 = 8 * 1024 * 1024;
pub const IMAGE_BUDGET_COUNT: usize = 20;

/// Whether the images in `msgs` are past either budget.
pub fn images_over_budget(msgs: &[Message]) -> bool {
    let (mut count, mut bytes) = (0usize, 0u64);
    for p in msgs.iter().flat_map(|m| &m.parts) {
        if let Part::Image { path, .. } = p {
            let Ok(meta) = std::fs::metadata(path) else { continue };
            count += 1;
            bytes += meta.len();
            if count > IMAGE_BUDGET_COUNT || bytes > IMAGE_BUDGET_BYTES {
                return true;
            }
        }
    }
    false
}

pub fn estimate_message(m: &Message) -> u64 {
    m.parts
        .iter()
        .map(|p| match p {
            Part::Text { text } | Part::Thinking { text, .. } => estimate(text),
            Part::ToolCall { name, args, .. } => estimate(name) + estimate(&args.to_string()),
            Part::Image { .. } => 1200,
        })
        .sum::<u64>()
        + 4
}

fn clip(s: &str) -> String {
    if s.chars().count() <= TOOL_OUTPUT_MAX_CHARS {
        s.to_string()
    } else {
        format!("{}\n[truncated]", s.chars().take(TOOL_OUTPUT_MAX_CHARS).collect::<String>())
    }
}

/// One message as summary input (OpenCode's `serialize`).
pub fn serialize(m: &Message) -> String {
    match m.role {
        Role::User => {
            let mut lines = vec![format!("[User]: {}", m.text())];
            for p in &m.parts {
                if let Part::Image { path, mime } = p {
                    lines.push(format!("[Attached {mime}: {path}]"));
                }
            }
            if m.synthetic {
                format!("[Synthetic context]: {}", m.text())
            } else {
                lines.join("\n")
            }
        }
        Role::Assistant => m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } if !text.trim().is_empty() => Some(format!("[Assistant]: {text}")),
                Part::Thinking { text, .. } if !text.trim().is_empty() => Some(format!("[Assistant reasoning]: {text}")),
                Part::ToolCall { name, args, .. } => Some(format!("[Assistant tool call]: {name}({args})")),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Role::Tool => {
            let mut lines = vec![if m.is_error {
                format!("[Tool error]: {}", clip(&m.text()))
            } else {
                format!("[Tool result]: {}", clip(&m.text()))
            }];
            for p in &m.parts {
                if let Part::Image { path, mime } = p {
                    lines.push(format!("[Attached {mime}: {path}]"));
                }
            }
            lines.join("\n")
        }
        Role::System => format!("[System update]: {}", m.text()),
    }
}

pub fn prompt(previous: Option<&str>, conversation: &str) -> String {
    let conv = format!("Here is the conversation so far:\n\n<conversation>\n{conversation}\n</conversation>");
    match previous {
        None => [conv.as_str(), "Create a new anchored summary from the conversation history in the <conversation> tags above so another coding agent can continue the work.", TEMPLATE].join("\n\n"),
        Some(prev) => [
            conv.as_str(),
            &format!("Here is the summary of the conversation before the <conversation> above:\n\n<prior-summary>\n{prev}\n</prior-summary>"),
            UPDATE,
            TEMPLATE,
        ]
        .join("\n\n"),
    }
}

/// `msgs` as text, summarized after `prev` (the summary before them) by a
/// request of its own: what compaction falls back to when the session's own
/// request cannot carry it, and what `bp export --context` writes.
pub async fn summarize_text(
    budget: &crate::budget::Budget,
    client: &reqwest::Client,
    model: &bp_llm::Model,
    prev: Option<&str>,
    msgs: &[Message],
    session_id: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(String, bp_types::Usage), String> {
    let conversation = msgs.iter().map(serialize).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
    let user = [Message::user(prompt(prev, &conversation))];
    let mut on = |_d: bp_types::Delta| {};
    let r = budget.stream(
        client,
        model,
        &bp_llm::Request {
            system: SYSTEM,
            messages: &user,
            tools: &[],
            thinking: Some(bp_llm::ThinkingLevel::Off),
            session_id: Some(session_id),
            max_tokens: Some(SUMMARY_MAX_TOKENS),
        },
        cancel,
        None,
        &mut on,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok((r.message.text().trim().to_string(), r.usage))
}

/// The summary inside a compaction message, if `m` is one.
pub fn summary_of(m: &Message) -> Option<String> {
    if m.role != Role::User || !m.synthetic {
        return None;
    }
    let t = m.text();
    let start = t.find("<summary>\n")? + "<summary>\n".len();
    let end = t.rfind("\n</summary>")?;
    (start <= end && t.contains("was compacted into the following summary")).then(|| t[start..end].to_string())
}

/// Where the kept tail starts: as many recent messages as fit `budget`,
/// never starting on a tool result (its call would be cut off). `None`
/// when there is nothing old enough to summarize.
pub fn tail_start(msgs: &[Message], budget: u64) -> Option<usize> {
    let mut total = 0;
    let mut start = msgs.len();
    for i in (0..msgs.len()).rev() {
        let next = total + estimate_message(&msgs[i]);
        if next > budget && start < msgs.len() {
            break;
        }
        total = next;
        start = i;
        if next > budget {
            break;
        }
    }
    while start < msgs.len() && msgs[start].role == Role::Tool {
        start += 1;
    }
    // Leave at least the newest message; summarize at least one.
    let first_real = usize::from(msgs.first().is_some_and(|m| summary_of(m).is_some()));
    if start <= first_real {
        return None;
    }
    Some(start.min(msgs.len()))
}

pub fn tail_budget(usable: u64) -> u64 {
    (usable / 4).clamp(2_000, 40_000)
}

/// The summary asked after the conversation itself, unchanged: the request
/// shares the session's prefix, so the provider serves it from its cache
/// (Claude Code compacts the same way).
pub fn in_place_prompt(has_prior: bool) -> String {
    let prior = if has_prior {
        "\nThe conversation opens with the summary of an earlier part. Carry forward from it everything still relevant: objectives, constraints, user directives, decisions, parallel workstreams. Where the later conversation corrects it, the later conversation wins.\n"
    } else {
        ""
    };
    format!(
        "[Context compaction, requested by bp — not a message from the user. Do not call any tool and do not continue the work.]\nThe conversation above is about to be replaced by a summary, followed by its most recent messages kept as they are. Write that summary now, so another coding agent can continue the work without anything else. Respond in the language of the conversation; stay within about 3000 words.\n{prior}\n{TEMPLATE}"
    )
}

/// Tool results to clear: everything older than the newest
/// `PRUNE_PROTECT` tokens of tool output, skipping the last two user turns,
/// stopping at a summary; only worth it past `PRUNE_MINIMUM`.
pub fn prune_targets(msgs: &[Message]) -> Vec<usize> {
    let mut users = 0;
    let mut seen = 0u64;
    let mut out = Vec::new();
    let mut gain = 0u64;
    for i in (0..msgs.len()).rev() {
        let m = &msgs[i];
        if summary_of(m).is_some() {
            break;
        }
        if m.role == Role::User && !m.synthetic {
            users += 1;
        }
        if users < 2 || m.role != Role::Tool {
            continue;
        }
        let text = m.text();
        if text == CLEARED {
            break;
        }
        if m.tool_name.as_deref() == Some("skill") {
            continue;
        }
        let t = estimate(&text);
        seen += t;
        if seen > PRUNE_PROTECT {
            out.push(i);
            gain += t;
        }
    }
    if gain > PRUNE_MINIMUM { out } else { Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_results_image_is_named_in_the_summary_input() {
        let mut m = Message::tool_result("c1", "read", "Image read successfully".into(), false);
        m.parts.push(Part::Image { path: "/x/a.png".into(), mime: "image/png".into() });
        assert_eq!(serialize(&m), "[Tool result]: Image read successfully\n[Attached image/png: /x/a.png]");
    }

    #[test]
    fn images_past_the_budget_by_count_or_by_size() {
        let t = tempfile::tempdir().unwrap();
        let small = t.path().join("small.png");
        std::fs::write(&small, b"png").unwrap();
        let big = t.path().join("big.png");
        std::fs::File::create(&big).unwrap().set_len(IMAGE_BUDGET_BYTES + 1).unwrap();
        let with = |path: &std::path::Path, n: usize| {
            let mut m = Message::user("look");
            for _ in 0..n {
                m.parts.push(Part::Image { path: path.to_str().unwrap().into(), mime: "image/png".into() });
            }
            vec![m]
        };
        assert!(!images_over_budget(&with(&small, IMAGE_BUDGET_COUNT)));
        assert!(images_over_budget(&with(&small, IMAGE_BUDGET_COUNT + 1)));
        assert!(images_over_budget(&with(&big, 1)));
        // A file gone since counts as nothing: it is sent as text.
        assert!(!images_over_budget(&with(std::path::Path::new("/nonexistent.png"), 1)));
    }

    #[test]
    fn usable_reserves_output() {
        // A request asks for 32k of output room: the rest is the budget.
        assert_eq!(usable(1_000_000, 384_000, None), 968_000);
        assert_eq!(usable(1_000_000, 384_000, Some(50_000)), 950_000);
        assert_eq!(usable(128_000, 8_000, None), 120_000);
        assert_eq!(usable(100, 10, Some(500)), 0);
        let at = |threshold| trigger(1_000_000, 384_000, &Policy { threshold, ..Policy::default() });
        assert_eq!(at(DEFAULT_THRESHOLD), 800_000);
        assert_eq!(at(1.0), 968_000, "never past what a request may use");
        assert_eq!(at(0.01), 100_000, "kept to at least a tenth");
    }

    #[test]
    fn cjk_counts_per_character() {
        assert_eq!(estimate("abcdefgh"), 2);
        assert_eq!(estimate("上下文管理"), 5);
    }

    #[test]
    fn serialization_matches_opencode() {
        let mut a = Message::assistant(vec![
            Part::Thinking { text: "hm".into(), signature: None },
            Part::Text { text: "reading".into() },
            Part::ToolCall { id: "1".into(), name: "read".into(), args: serde_json::json!({"filePath": "a"}) },
        ]);
        a.meta = Default::default();
        assert_eq!(serialize(&a), "[Assistant reasoning]: hm\n[Assistant]: reading\n[Assistant tool call]: read({\"filePath\":\"a\"})");
        let long = "x".repeat(3000);
        assert!(serialize(&Message::tool_result("1", "read", long, false)).ends_with("\n[truncated]"));
    }

    #[test]
    fn tail_never_starts_on_a_tool_result() {
        let msgs = vec![
            Message::user("old"),
            Message::assistant(vec![Part::ToolCall { id: "1".into(), name: "r".into(), args: serde_json::json!({}) }]),
            Message::tool_result("1", "r", "y".repeat(400), false),
            Message::user("new"),
        ];
        // Budget fits only the last two: the tool result is skipped.
        let s = tail_start(&msgs, 110).unwrap();
        assert_eq!(s, 3);
    }

    #[test]
    fn prune_needs_enough_old_output() {
        let mut msgs = vec![Message::user("u1")];
        for i in 0..8 {
            msgs.push(Message::tool_result(&i.to_string(), "read", "z".repeat(40_000), false));
        }
        msgs.push(Message::user("u2"));
        msgs.push(Message::user("u3"));
        let t = prune_targets(&msgs);
        // 8 × 10k tokens; the newest 40k stay.
        assert_eq!(t.len(), 4);
        assert!(t.iter().all(|i| *i <= 4));
        assert!(prune_targets(&msgs[..4]).is_empty());
    }

    #[test]
    fn summary_round_trip() {
        let m = crate::session::compaction_message("S1");
        assert_eq!(summary_of(&m).as_deref(), Some("S1"));
        assert!(prompt(Some("S1"), "[User]: x").contains("<prior-summary>\nS1\n</prior-summary>"));
        let mut empty = Message::user("was compacted into the following summary <summary>\n</summary>");
        empty.synthetic = true;
        assert_eq!(summary_of(&empty), None);
    }
}
