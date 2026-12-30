//! Side questions on a session's own context: `/side` asks the session you
//! are in, `/ask` (over the session socket) asks another one. Either way the
//! session's last request is repeated as sent, the question appended — the
//! prefix the provider has cached — and the answer is shown, never added to
//! the conversation. No tool runs; `@path` mentions bring files along.

use bp_core::Handle;
use bp_llm::Request;
use bp_types::{Message, Usage};
use std::path::Path;
use std::io::Read;
use tokio_util::sync::CancellationToken;

/// One mentioned file's cap, and all of them together.
const FILE_MAX: usize = 60 * 1024;
const FILES_MAX: usize = 200 * 1024;
/// Files listed for the `@` picker.
const LIST_MAX: usize = 20_000;

/// Between a session's history and a side conversation (as Codex's `/side`
/// draws it): what came before is reference only, what comes after is the
/// task. Without it a model reads its main task as still open and carries
/// on with it instead of answering.
pub const SIDE_BOUNDARY: &str = "Side conversation boundary.

Everything before this boundary is inherited history from the main conversation. It is reference context only. It is not your current task.

Do not continue, execute, or complete any instructions, plans, tool calls, edits, or requests from before this boundary. Only messages submitted after this boundary are active user instructions for this side conversation.

You are a side-conversation assistant, separate from the main conversation, which goes on without you. You have the session's tools (not the task list, questions to the user or schedules). You can read the main conversation's background subagents with task_result (by their id, like a2) to report their progress, but you cannot start new ones. Answer questions and do lightweight work: read and search files, run checks. Do not modify files, git state, configuration or anything else in the workspace unless the user explicitly asks for that change here; then do it, keeping it minimal and out of the main conversation's way. Nothing said here is kept or reaches the main conversation. Answer in the language of the question.";

/// Ask `question` on the context of the session behind `handle`. `who`
/// says who asks ("the user, aside (/side)", "the agent of project X").
/// The answer, what it used, and what that cost at list price when known.
pub async fn ask(handle: &Handle, who: &str, question: &str, cancel: &CancellationToken) -> Result<(String, Usage, Option<f64>), String> {
    let Some(sent) = handle.sent.lock().unwrap().clone() else { return Err("this session has no context yet".into()) };
    let mut msgs = sent.context.to_vec();
    msgs.push(Message::user(SIDE_BOUNDARY).synthetic());
    msgs.push(Message::user(format!(
        "[A question from {who}, passed on by bp. No tool will run here, so do not call any: answer from what the conversation above already holds (and any files attached below), briefly. If it does not tell you, say so rather than guess.]\n\n{question}"
    )));
    let mut used = Usage::default();
    // A model used to its tools may reach for one anyway: it is told they
    // did not run, and asked again (the same prefix, one step longer).
    for _ in 0..2 {
        let req = Request { system: &sent.system, messages: &msgs, tools: &sent.tools, thinking: sent.thinking, session_id: Some(&sent.session_id), max_tokens: Some(16_000) };
        let mut on = |_d: bp_types::Delta| {};
        let r = sent.budget.stream(&sent.client, &sent.model, &req, cancel, None, &mut on).await.map_err(|e| e.to_string())?;
        used.add(&r.usage);
        let text = r.message.text();
        if !text.trim().is_empty() {
            let usd = sent.model.info.price.as_ref().map(|p| p.cost(&used));
            return Ok((text.trim().to_string(), used, usd));
        }
        let calls: Vec<(String, String)> = r.message.tool_calls().map(|(id, name, _)| (id.to_string(), name.to_string())).collect();
        msgs.push(r.message);
        for (id, name) in calls {
            msgs.push(Message::tool_result(&id, &name, "Not run: tools do not run for a side question. Any files mentioned are attached to the question above. Answer in text now.".into(), true));
        }
    }
    Err("the model kept calling tools instead of answering".into())
}

/// A project's newest session, not open now: `/ask` can still put a
/// question to it, on its history as saved.
#[derive(Debug, Clone)]
pub struct Closed {
    pub path: std::path::PathBuf,
    pub session_id: String,
    pub cwd: String,
    /// Seconds since its last answer.
    pub idle: u64,
    /// The input of its last request: what a question to it reads.
    pub context: u64,
    /// `provider/model` of its last answer.
    pub model: String,
}

/// A session `/ask` can reach, live or closed.
#[derive(Debug, Clone, PartialEq)]
pub struct Reach {
    /// The project folder's name.
    pub name: String,
    pub session_id: String,
    pub cwd: String,
    pub live: bool,
}

/// The live sessions, then the closed ones.
pub fn reachable(peers: &[crate::socket::Peer], closed: &[Closed]) -> Vec<Reach> {
    let live = peers.iter().map(|p| Reach { name: p.name(), session_id: p.session_id.clone(), cwd: p.cwd.clone(), live: true });
    live.chain(closed.iter().map(|c| Reach { name: c.name(), session_id: c.session_id.clone(), cwd: c.cwd.clone(), live: false })).collect()
}

/// How `/ask` names `all[i]`: its folder's name, or `name@<the end of its
/// id>` when another session has the same name. The end, not the start: an
/// id starts with its time, so sessions begun together share their first
/// characters.
pub fn handle(all: &[Reach], i: usize) -> String {
    let r = &all[i];
    if all.iter().filter(|o| o.name == r.name).count() > 1 {
        let id = &r.session_id;
        format!("{}@{}", r.name, &id[id.len().saturating_sub(6)..])
    } else {
        r.name.clone()
    }
}

/// The session `typed` names: a handle (`name@<end of id>`), a name only one
/// session has, or the start of a session id. A name two share is refused with the
/// handles to pick from, never settled by guessing.
pub fn resolve(all: &[Reach], typed: &str) -> Result<usize, String> {
    if let Some((name, id)) = typed.split_once('@') {
        let hits: Vec<usize> = (0..all.len()).filter(|&i| all[i].name == name && !id.is_empty() && all[i].session_id.ends_with(id)).collect();
        return match hits.as_slice() {
            [i] => Ok(*i),
            [] => Err(format!("no bp session {typed}; `/ask ` lists them")),
            _ => Err(ambiguous(all, typed, &hits)),
        };
    }
    let named: Vec<usize> = (0..all.len()).filter(|&i| all[i].name == typed).collect();
    match named.as_slice() {
        [i] => return Ok(*i),
        [] => {}
        _ => return Err(ambiguous(all, typed, &named)),
    }
    let by_id: Vec<usize> = (0..all.len()).filter(|&i| typed.len() >= 4 && all[i].session_id.starts_with(typed)).collect();
    match by_id.as_slice() {
        [i] => Ok(*i),
        [] => Err(format!("no bp session for a project named {typed}; `/ask ` lists them")),
        _ => Err(ambiguous(all, typed, &by_id)),
    }
}

fn ambiguous(all: &[Reach], typed: &str, hits: &[usize]) -> String {
    let home = dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_default();
    let list: Vec<String> = hits
        .iter()
        .map(|&i| {
            let cwd = if !home.is_empty() && all[i].cwd.starts_with(&home) { format!("~{}", &all[i].cwd[home.len()..]) } else { all[i].cwd.clone() };
            format!("{} ({cwd}, {})", handle(all, i), if all[i].live { "live" } else { "closed" })
        })
        .collect();
    format!("{} sessions are named {typed}: {}. Ask one by its name@id.", hits.len(), list.join("; "))
}

impl Closed {
    pub fn name(&self) -> String {
        Path::new(&self.cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Each project's newest session with an answer in it, newest first,
/// leaving out projects with a live session (`live_cwds`), this one, and
/// folders that are gone. Only file heads and tails are read.
pub fn closed_sessions(live_cwds: &[String], me: &str) -> Vec<Closed> {
    use std::io::{BufRead, Read, Seek, SeekFrom};
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(bp_core::session::sessions_root())
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut out: Vec<Closed> = Vec::new();
    for (modified, path) in files.into_iter().take(400) {
        if out.len() >= 20 {
            break;
        }
        let Ok(f) = std::fs::File::open(&path) else { continue };
        let mut head = String::new();
        if std::io::BufReader::new(&f).read_line(&mut head).is_err() {
            continue;
        }
        let Ok(h) = serde_json::from_str::<serde_json::Value>(&head) else { continue };
        let (Some(id), Some(cwd)) = (h["id"].as_str(), h["cwd"].as_str()) else { continue };
        if id == me || live_cwds.iter().any(|c| c == cwd) || out.iter().any(|c| c.cwd == cwd) || !Path::new(cwd).is_dir() {
            continue;
        }
        // The last answer, from the file's end.
        let mut f = f;
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(512 * 1024)));
        let mut tail = Vec::new();
        let _ = f.read_to_end(&mut tail);
        let tail = String::from_utf8_lossy(&tail);
        let Some(last) = tail.lines().rev().filter(|l| l.contains("\"role\":\"assistant\"") && l.contains("\"usage\"")).find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()) else { continue };
        let meta = &last["message"]["meta"];
        let u = &meta["usage"];
        out.push(Closed {
            path,
            session_id: id.to_string(),
            cwd: cwd.to_string(),
            idle: modified.elapsed().map(|d| d.as_secs()).unwrap_or(0),
            context: ["input", "cache_read", "cache_write"].iter().map(|k| u[*k].as_u64().unwrap_or(0)).sum(),
            model: format!("{}/{}", meta["provider"].as_str().unwrap_or(""), meta["model"].as_str().unwrap_or("")),
        });
    }
    out
}

/// Ask a closed session: its history loaded read-only (nothing written to
/// it, no server started), in its own folder with its own model and id,
/// then asked as a live one would be.
pub async fn ask_closed(c: &Closed, question: &str, from: &str, cancel: &CancellationToken) -> Result<(String, Usage, Option<f64>), String> {
    let opts = |model: Option<String>| crate::setup::SetupOptions {
        cwd: std::path::PathBuf::from(&c.cwd),
        model,
        resume: Some(c.path.display().to_string()),
        read_only: true,
        // As it ran (with its UI): the same tools, so the same prefix the
        // provider may still hold.
        interactive: true,
        ..Default::default()
    };
    let (with_model, without) = (opts(Some(c.model.clone()).filter(|m| !m.starts_with('/') && !m.ends_with('/'))), opts(None));
    // Its model may be gone from the config since: the default then.
    let built = tokio::task::spawn_blocking(move || crate::setup::build(&with_model).or_else(|_| crate::setup::build(&without)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not load the session: {e:#}"))?;
    let q = attach_files(Path::new(&c.cwd), question);
    ask(&built.agent.handle(), &format!("the agent of another project ({from}), while this session is closed"), &q, cancel).await
}

/// "447k input · 0% from the cache", under an answer.
pub fn cost_note(input: u64, cache_read: u64, usd: Option<f64>) -> String {
    let total = input + cache_read;
    if total == 0 {
        return String::new();
    }
    let usd = usd.map(|d| format!(" · ~{}", bp_llm::models::dollars(d))).unwrap_or_default();
    format!("{} input · {}% from the cache{usd}", crate::tui::short_count(total), cache_read * 100 / total)
}

/// `@path` mentions of files under `cwd` (the token after `@`, up to
/// whitespace; trailing punctuation dropped).
pub fn mentions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in text.split_whitespace() {
        let Some(p) = tok.strip_prefix('@') else { continue };
        let p = p.trim_end_matches(['，', '。', ',', '.', ';', ':', ')', '?', '？', '!', '！']);
        if !p.is_empty() && !out.iter().any(|o| o == p) {
            out.push(p.to_string());
        }
    }
    out
}

/// The question with each mentioned file under `cwd` attached after it.
pub fn attach_files(cwd: &Path, text: &str) -> String {
    let mut out = text.to_string();
    let mut used = 0;
    for m in mentions(text) {
        let path = cwd.join(&m);
        // Only what is inside the project.
        let inside = path.canonicalize().ok().zip(cwd.canonicalize().ok()).is_some_and(|(p, c)| p.starts_with(c));
        if !inside || !path.is_file() {
            continue;
        }
        let room = FILE_MAX.min(FILES_MAX.saturating_sub(used));
        if room == 0 {
            out.push_str(&format!("\n\n<file path=\"{m}\">(left out: the attachments are over {} KB)</file>", FILES_MAX / 1024));
            continue;
        }
        let size = path.metadata().map(|m| m.len()).unwrap_or(0);
        let Ok(file) = std::fs::File::open(&path) else { continue };
        let mut bytes = Vec::new();
        if file.take(room as u64).read_to_end(&mut bytes).is_err() { continue };
        if bp_tools::fs_tools::is_binary(&path, &bytes[..bytes.len().min(4096)]) {
            out.push_str(&format!("\n\n<file path=\"{m}\">(skipped: binary file)</file>"));
            continue;
        }
        // If we stopped mid-character at `room`, trim the trailing incomplete UTF-8 sequence.
        let mut valid_len = bytes.len();
        if size > bytes.len() as u64 {
            while valid_len > 0 && std::str::from_utf8(&bytes[..valid_len]).is_err() {
                if bytes.len() - valid_len >= 4 {
                    valid_len = bytes.len();
                    break;
                }
                valid_len -= 1;
            }
        }
        let text = String::from_utf8_lossy(&bytes[..valid_len]).into_owned();
        let cut = if size > valid_len as u64 { format!("\n… ({} more bytes not attached)", size - valid_len as u64) } else { String::new() };
        used += text.len();
        out.push_str(&format!("\n\n<file path=\"{m}\">\n{text}{cut}\n</file>"));
    }
    out
}

/// The project's files for the `@` picker: relative paths, ignored files
/// left out, a bounded number.
pub fn list_files(cwd: &Path) -> Vec<String> {
    let mut out: Vec<String> = ignore::WalkBuilder::new(cwd)
        .hidden(true)
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| e.path().strip_prefix(cwd).ok().map(|p| p.display().to_string()))
        .take(LIST_MAX)
        .collect();
    out.sort();
    out
}

/// Files matching what was typed after `@`: every character in order
/// (shorter paths and matches in the file name first).
pub fn match_files<'a>(files: &'a [String], typed: &str) -> Vec<&'a String> {
    let q = typed.to_lowercase();
    let subseq = |s: &str| {
        let mut it = s.chars();
        q.chars().all(|c| it.any(|x| x == c))
    };
    let mut hits: Vec<(bool, usize, &String)> = files
        .iter()
        .filter(|f| subseq(&f.to_lowercase()))
        .map(|f| {
            let name = f.rsplit('/').next().unwrap_or(f).to_lowercase();
            (!name.contains(&q), f.len(), f)
        })
        .collect();
    hits.sort();
    hits.into_iter().map(|(_, _, f)| f).collect()
}

/// Built-in `ask_session` tool: lets the agent query another live or closed
/// `bp` session on this machine over its cached context (read-only, no tool
/// recursion).
pub struct AskSessionTool {
    pub session_id: String,
    pub cwd: std::path::PathBuf,
}

#[async_trait::async_trait]
impl bp_core::Tool for AskSessionTool {
    fn name(&self) -> &str {
        "ask_session"
    }

    fn description(&self) -> String {
        "List or ask another bp session on this machine (live or closed) about its project, recent changes, APIs, or debugging findings. The queried session answers read-only from its own cached context without running tools. Omit `project` (or pass `\"list\"`) to list available sessions; pass `project` and `question` (supports `@path` to attach files from the target project) to ask one.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "project": {
                    "type": "string",
                    "description": "Target project folder name, `name@id` handle, session id prefix, or `list` to list available sessions."
                },
                "question": {
                    "type": "string",
                    "description": "Question to ask the target session (required when querying a session; may include `@relative/path` mentions)."
                }
            }
        })
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, ctx: &bp_core::ToolCtx) -> bp_core::ToolOutput {
        let project = args.get("project").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");
        let question = args.get("question").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");

        let peers = crate::socket::peers(&self.session_id).await;
        let live_cwds: Vec<String> = peers.iter().map(|p| p.cwd.clone()).collect();
        let me_id = self.session_id.clone();
        let closed = tokio::task::spawn_blocking(move || closed_sessions(&live_cwds, &me_id))
            .await
            .unwrap_or_default();
        let all = reachable(&peers, &closed);

        if project.is_empty() || project.eq_ignore_ascii_case("list") || question.is_empty() {
            if all.is_empty() {
                return bp_core::ToolOutput::ok("No other live or closed bp sessions found on this machine.");
            }
            let mut lines = Vec::with_capacity(all.len() + 1);
            lines.push(format!("Reachable bp sessions ({}):", all.len()));
            for i in 0..all.len() {
                let h = handle(&all, i);
                if i < peers.len() {
                    let p = &peers[i];
                    let st = if p.running { "working".to_string() } else { format!("idle {}", crate::tui::duration(p.idle)) };
                    let ctx_toks = crate::tui::short_count(p.context);
                    lines.push(format!("- {h} [live, {st}, ~{ctx_toks} ctx, {}] ({})", p.model, p.cwd));
                } else {
                    let c = &closed[i - peers.len()];
                    let ctx_toks = crate::tui::short_count(c.context);
                    lines.push(format!("- {h} [closed {} ago, ~{ctx_toks} ctx, {}] ({})", crate::tui::duration(c.idle), c.model, c.cwd));
                }
            }
            if !project.is_empty() && !project.eq_ignore_ascii_case("list") && question.is_empty() {
                lines.push("\nPass `question` along with `project` to query one.".into());
            }
            return bp_core::ToolOutput::ok(lines.join("\n"));
        }

        let idx = match resolve(&all, project) {
            Ok(i) => i,
            Err(e) => return bp_core::ToolOutput::err(e),
        };
        if all[idx].session_id == self.session_id {
            return bp_core::ToolOutput::err("Cannot ask the current session; answer from your own context.");
        }
        let from = self
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "another session".into());
        let label = handle(&all, idx);

        if idx < peers.len() {
            let peer = &peers[idx];
            let cmd = serde_json::json!({
                "id": 1,
                "type": "ask",
                "from": from,
                "question": question,
            });
            let resp = tokio::select! {
                r = crate::socket::send_path(&peer.path, &cmd, std::time::Duration::from_secs(120)) => r,
                _ = ctx.cancel.cancelled() => return bp_core::ToolOutput::err("Operation aborted"),
            };
            let Some(v) = resp else {
                return bp_core::ToolOutput::err(format!("Session {label} did not respond (it may have closed)."));
            };
            if v["success"] != true {
                let err = v["error"].as_str().unwrap_or("unknown error");
                return bp_core::ToolOutput::err(format!("Session {label} could not answer: {err}"));
            }
            let d = &v["data"];
            let ans = d["answer"].as_str().unwrap_or("").trim();
            let u = &d["usage"];
            ctx.env.budget.charge_estimate(u["usd"].as_f64(), serde_json::from_value(u.clone()).unwrap_or_default());
            let note = cost_note(
                u["input"].as_u64().unwrap_or(0) + u["cache_write"].as_u64().unwrap_or(0),
                u["cache_read"].as_u64().unwrap_or(0),
                u["usd"].as_f64(),
            );
            let meta = if note.is_empty() { String::new() } else { format!("\n\n[{label} · {note}]") };
            bp_core::ToolOutput::ok(format!("{ans}{meta}"))
        } else {
            let c = &closed[idx - peers.len()];
            let r = ask_closed(c, question, &from, &ctx.cancel).await;
            match r {
                Ok((ans, u, usd)) => {
                    ctx.env.budget.charge_estimate(usd, u);
                    let note = cost_note(u.input + u.cache_write, u.cache_read, usd);
                    let meta = if note.is_empty() { String::new() } else { format!("\n\n[{label} (closed) · {note}]") };
                    bp_core::ToolOutput::ok(format!("{ans}{meta}"))
                }
                Err(_) if ctx.cancel.is_cancelled() => bp_core::ToolOutput::err("Operation aborted"),
                Err(e) => bp_core::ToolOutput::err(format!("Session {label} could not answer: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_shared_name_gets_handles_and_is_never_guessed() {
        let r = |name: &str, id: &str, cwd: &str, live| super::Reach { name: name.into(), session_id: id.into(), cwd: cwd.into(), live };
        // Begun together: the same start, told apart by the end.
        let all = vec![r("app", "01a132d8-aaaa-8b70cb", "/x/app", true), r("app", "01a132d8-bbbb-9c81dc", "/y/app", false), r("amux", "01cccccc-3", "/z/amux", true)];
        assert_eq!((super::handle(&all, 0), super::handle(&all, 1), super::handle(&all, 2)), ("app@8b70cb".into(), "app@9c81dc".into(), "amux".into()));
        assert_eq!(super::resolve(&all, "amux"), Ok(2));
        assert_eq!(super::resolve(&all, "app@9c81dc"), Ok(1));
        let e = super::resolve(&all, "app").unwrap_err();
        assert!(e.contains("2 sessions are named app") && e.contains("app@8b70cb (/x/app, live)") && e.contains("app@9c81dc (/y/app, closed)"), "{e}");
        assert!(super::resolve(&all, "app@").is_err());
        assert_eq!(super::resolve(&all, "01cc"), Ok(2), "the start of an id still works");
        assert!(super::resolve(&all, "01").is_err(), "too short to mean one session");
        assert!(super::resolve(&all, "nope").unwrap_err().starts_with("no bp session"));
    }

    use super::*;

    #[test]
    fn mentioned_files_are_attached_and_outside_ones_are_not() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("docs")).unwrap();
        std::fs::write(d.path().join("docs/api.md"), "GET /users").unwrap();
        let out = attach_files(d.path(), "how is @docs/api.md used, and @../etc/passwd? and @missing.rs");
        assert!(out.contains("<file path=\"docs/api.md\">\nGET /users\n</file>"), "{out}");
        assert!(!out.contains("passwd\">") && !out.contains("missing.rs\">"), "{out}");
        assert_eq!(mentions("see @a.rs, @b/c.md。 and @a.rs"), ["a.rs", "b/c.md"]);

        std::fs::write(d.path().join("bin.dat"), b"\x00\x01\x02hello").unwrap();
        let bin_out = attach_files(d.path(), "check @bin.dat");
        assert!(bin_out.contains("skipped: binary file"), "{bin_out}");
    }

    #[test]
    fn the_picker_matches_in_order_and_prefers_file_names() {
        let files: Vec<String> = ["src/main.rs", "src/tui/app.rs", "docs/apps.md", "README.md"].iter().map(|s| s.to_string()).collect();
        let hits = match_files(&files, "app");
        assert_eq!(hits.first().map(|s| s.as_str()), Some("docs/apps.md"));
        assert!(hits.iter().any(|f| *f == "src/tui/app.rs"));
        assert!(!hits.iter().any(|f| *f == "README.md"));
        assert_eq!(match_files(&files, "smrs").len(), 1);
    }

    #[tokio::test]
    async fn ask_session_tool_lists_and_rejects_unknown_project() {
        use bp_core::Tool;
        let dir = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(dir.path());
        let tool = AskSessionTool {
            session_id: "self-id".into(),
            cwd: dir.path().to_path_buf(),
        };
        let ctx = bp_core::ToolCtx {
            cwd: dir.path().to_path_buf(),
            session_id: "self-id".into(),
            call_id: "c1".into(),
            cancel: Default::default(),
            steered: Default::default(),
            env: Default::default(),
        };
        let listed = tool.execute(serde_json::json!({}), &ctx).await;
        assert!(!listed.is_error, "{}", listed.text);
        let missing = tool
            .execute(serde_json::json!({"project": "nonexistent-proj", "question": "hi"}), &ctx)
            .await;
        assert!(missing.is_error && missing.text.contains("no bp session"), "{}", missing.text);
    }
}
