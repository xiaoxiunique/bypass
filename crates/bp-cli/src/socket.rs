//! Each interactive session listens on `~/.bp/run/<session>.sock` with the
//! RPC protocol, so the scheduler and other local tools can reach a
//! session that is open in a terminal. `prompt` from outside goes to the
//! queue unless the session is idle; it never interrupts a turn.

use crate::rpc::{handle_cmd, pending_from, response};
use bp_core::{Handle, PendingInput};
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// macOS limits a socket path to 104 bytes (`sun_path`).
const MAX_SOCKET_PATH: usize = 100;

pub fn path_for(session_id: &str) -> PathBuf {
    let p = bp_core::config::state_dir().join("run").join(format!("{session_id}.sock"));
    if p.as_os_str().len() <= MAX_SOCKET_PATH {
        return p;
    }
    // Too long to bind: a short, stable stand-in derived from the full path.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in p.as_os_str().as_encoded_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    PathBuf::from(format!("/tmp/bp-{}/{h:016x}.sock", unsafe { libc::getuid() }))
}

/// Removes the socket file when dropped.
pub struct Listening {
    path: PathBuf,
    stop: CancellationToken,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.stop.cancel();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What a session tells others about itself, and how it answers them.
#[derive(Clone)]
pub struct Me {
    pub session_id: String,
    pub cwd: PathBuf,
    pub summary: crate::summary::Shared,
    pub jobs: Option<mpsc::UnboundedSender<crate::tui::Job>>,
}

/// Serve `handle` on the session's socket. `start` receives prompts that
/// arrive while the session is idle.
pub fn serve(me: Me, handle: Handle, start: mpsc::UnboundedSender<PendingInput>) -> Option<Listening> {
    let session_id = me.session_id.clone();
    let path = path_for(&session_id);
    let dir = path.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    // Keep socket directories and socket files private to our UID; refuse
    // directories owned by someone else or replaced by a symlink.
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::symlink_metadata(dir).ok()?;
        if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } {
            tracing::warn!("socket dir {} is not ours; no socket", dir.display());
            return None;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| tracing::warn!("socket {}: {e}", path.display())).ok()?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let my_uid = unsafe { libc::getuid() };
    let stop = CancellationToken::new();
    let accept_stop = stop.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                r = listener.accept() => r,
                _ = accept_stop.cancelled() => return,
            };
            let sock = match accepted {
                Ok((sock, _)) => sock,
                Err(e) => {
                    tracing::warn!("socket accept: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            };
            if !sock.peer_cred().is_ok_and(|c| c.uid() == my_uid) {
                tracing::warn!("rejected session socket connection from foreign uid");
                continue;
            }
            let h = handle.clone();
            let start = start.clone();
            let me = me.clone();
            let connection_stop = accept_stop.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                loop {
                    let line = tokio::select! {
                        r = lines.next_line() => r,
                        _ = connection_stop.cancelled() => return,
                    };
                    let Ok(Some(line)) = line else { return };
                    let Ok(cmd) = serde_json::from_str::<Value>(line.trim()) else { continue };
                    let id = cmd.get("id").cloned().unwrap_or(Value::Null);
                    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                    let r = if kind == "prompt" {
                        pending_from(&cmd).map(|p| {
                            let cid = p.client_id.clone();
                            match h.try_queue(p) {
                                Ok(()) => json!({"client_id": cid, "queued": true}),
                                Err(p) => {
                                    let _ = start.send(p);
                                    json!({"client_id": cid})
                                }
                            }
                        })
                    } else if kind == "scheduled_run" {
                        scheduled(&me, &cmd).await
                    } else if let Some(r) = peer_cmd(&me, &h, &kind, &cmd).await {
                        r
                    } else {
                        handle_cmd(&h, &kind, &cmd).unwrap_or_else(|| Err(format!("unsupported over the session socket: {kind:?}")))
                    };
                    let mut out = serde_json::to_string(&response(&id, &kind, r)).unwrap_or_default();
                    out.push('\n');
                    if w.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    Some(Listening { path, stop })
}

async fn scheduled(me: &Me, cmd: &Value) -> Result<Value, String> {
    let jobs = me.jobs.as_ref().ok_or("scheduled execution unavailable")?;
    let job: bp_core::jobs::Job = serde_json::from_value(cmd["job"].clone()).map_err(|e| e.to_string())?;
    if job.worktree || job.target != format!("session:{}", me.session_id) {
        return Err("job targets a different checkout or session".into());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let work = crate::sched::LiveJob::new(job, Some(tx));
    jobs.send(crate::tui::Job::Scheduled(Box::new(work))).map_err(|_| "session closed")?;
    rx.await.map_err(|_| "session closed before the job settled".into())
}

/// What other sessions ask of this one: `info` (for the `/ask` list),
/// `files` (for its `@` picker) and `ask` (a side question on this
/// session's context; shown here, answered there).
async fn peer_cmd(me: &Me, h: &Handle, kind: &str, cmd: &Value) -> Option<Result<Value, String>> {
    Some(match kind {
        "info" => {
            let sent = h.sent.lock().unwrap().clone();
            let model = sent.as_ref().map(|s| s.model.label());
            let idle = sent.as_ref().and_then(|s| s.at.elapsed().ok()).map(|d| d.as_secs());
            let context = sent.as_ref().map(|s| bp_core::compact::estimate(&s.system) + s.context.iter().map(bp_core::compact::estimate_message).sum::<u64>());
            let summary = me.summary.lock().unwrap().text.clone();
            Ok(json!({"session_id": me.session_id, "cwd": me.cwd, "running": h.is_running(), "model": model, "summary": summary, "idle": idle, "context": context}))
        }
        "files" => {
            let cwd = me.cwd.clone();
            Ok(json!({"files": tokio::task::spawn_blocking(move || crate::side::list_files(&cwd)).await.unwrap_or_default()}))
        }
        "ask" => {
            let question = cmd.get("question").and_then(Value::as_str).unwrap_or("").trim();
            if question.is_empty() {
                return Some(Err("empty question".into()));
            }
            let from = cmd.get("from").and_then(Value::as_str).unwrap_or("another session");
            let say = |m: String| {
                let _ = h.events.send(bp_types::AgentEvent::Notice { message: m });
            };
            let first: String = question.lines().next().unwrap_or("").chars().take(120).collect();
            say(format!("◇ {from} asks: {first}"));
            let q = crate::side::attach_files(&me.cwd, question);
            let r = crate::side::ask(h, &format!("the agent of another project ({from})"), &q, &tokio_util::sync::CancellationToken::new()).await;
            say(match &r {
                Ok(_) => format!("◇ answered {from} (not added to this conversation)"),
                Err(e) => format!("◇ could not answer {from}: {e}"),
            });
            r.map(|(answer, u, usd)| json!({"answer": answer, "usage": {"input": u.input, "cache_read": u.cache_read, "cache_write": u.cache_write, "output": u.output, "usd": usd}}))
        }
        _ => return None,
    })
}

/// A live session found on its socket.
#[derive(Debug, Clone)]
pub struct Peer {
    pub path: PathBuf,
    pub session_id: String,
    pub cwd: String,
    pub running: bool,
    pub model: String,
    pub summary: String,
    /// Seconds since its last request.
    pub idle: u64,
    /// Its context, estimated: what a question to it reads.
    pub context: u64,
}

impl Peer {
    /// The name `/ask` takes: the project folder's.
    pub fn name(&self) -> String {
        std::path::Path::new(&self.cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.session_id[..8.min(self.session_id.len())].to_string())
    }
}

/// Every other session listening now (stale sockets are skipped).
pub async fn peers(except: &str) -> Vec<Peer> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let mut paths = Vec::new();
    for dir in [bp_core::config::state_dir().join("run"), PathBuf::from(format!("/tmp/bp-{uid}"))] {
        let Ok(meta) = std::fs::symlink_metadata(&dir) else { continue };
        if !meta.is_dir() || meta.uid() != uid {
            continue;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "sock") {
                paths.push(e.path());
            }
        }
    }
    let asks = paths.into_iter().map(|p| async move {
        let v = send_path(&p, &json!({"type": "info"}), std::time::Duration::from_secs(1)).await?;
        let d = v.get("data")?;
        Some(Peer {
            path: p,
            session_id: d["session_id"].as_str()?.to_string(),
            cwd: d["cwd"].as_str().unwrap_or("").to_string(),
            running: d["running"].as_bool().unwrap_or(false),
            model: d["model"].as_str().unwrap_or("").to_string(),
            summary: d["summary"].as_str().unwrap_or("").to_string(),
            idle: d["idle"].as_u64().unwrap_or(0),
            context: d["context"].as_u64().unwrap_or(0),
        })
    });
    let mut out: Vec<Peer> = futures::future::join_all(asks).await.into_iter().flatten().filter(|p| p.session_id != except).collect();
    out.sort_by(|a, b| a.name().cmp(&b.name()).then(a.session_id.cmp(&b.session_id)));
    out
}

/// One command to the socket at `path`, waiting up to `wait` for the
/// answer.
pub async fn send_path(path: &std::path::Path, cmd: &Value, wait: std::time::Duration) -> Option<Value> {
    let sock = tokio::time::timeout(std::time::Duration::from_secs(1), tokio::net::UnixStream::connect(path)).await.ok()?.ok()?;
    let (r, mut w) = sock.into_split();
    let mut line = serde_json::to_string(cmd).ok()?;
    line.push('\n');
    w.write_all(line.as_bytes()).await.ok()?;
    let mut lines = BufReader::new(r).lines();
    let resp = tokio::time::timeout(wait, lines.next_line()).await.ok()?.ok()??;
    serde_json::from_str(&resp).ok()
}

/// Send one command to a live session's socket; `None` if nobody listens.
#[cfg(test)]
pub async fn send(session_id: &str, cmd: &Value) -> Option<Value> {
    let path = path_for(session_id);
    let sock = tokio::net::UnixStream::connect(&path).await.ok()?;
    let (r, mut w) = sock.into_split();
    let mut line = serde_json::to_string(cmd).ok()?;
    line.push('\n');
    w.write_all(line.as_bytes()).await.ok()?;
    let mut lines = BufReader::new(r).lines();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line()).await.ok()?.ok()??;
    serde_json::from_str(&resp).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_state_dirs_get_a_short_socket_path() {
        let long = format!("/tmp/{}", "x".repeat(90));
        let _g = bp_core::session::tests_env::home(std::path::Path::new(&long));
        let p = path_for("01a126b8-d4f4-7d57-8277-3f837d54b74a");
        assert!(p.as_os_str().len() <= MAX_SOCKET_PATH, "{}", p.display());
        assert_eq!(p, path_for("01a126b8-d4f4-7d57-8277-3f837d54b74a"), "stable");
    }

    #[tokio::test]
    async fn prompt_over_the_socket_reaches_an_idle_session() {
        let home = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(home.path());
        let m = bp_core::testkit::Mock::default();
        let url = m.serve().await;
        let agent = bp_core::Agent::new(bp_core::AgentSetup {
            model: bp_core::testkit::model(&url),
            thinking: None,
            cwd: std::env::temp_dir(),
            system: "s".into(),
            tools: bp_core::ToolRegistry::new(),
            hooks: vec![],
            session: None,
            messages: vec![],
            env: Default::default(),
            instant_interrupt: true,
            retry: Default::default(),
            client: reqwest::Client::new(),
            compaction: Default::default(),
            small_model: None,
            message_ids: vec![],
            snapshots: None,
            title_prompt: None,
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let me = Me { session_id: "sock-test".into(), cwd: std::env::temp_dir(), summary: Default::default(), jobs: None };
        let _l = serve(me, agent.handle(), tx).unwrap();
        let r = send("sock-test", &serde_json::json!({"id": 1, "type": "prompt", "message": "hello"})).await.unwrap();
        assert_eq!(r["success"], true, "{r}");
        assert_eq!(rx.recv().await.unwrap().text, "hello");
        let st = send("sock-test", &serde_json::json!({"id": 2, "type": "get_state"})).await.unwrap();
        assert_eq!(st["data"]["running"], false);
    }

    #[tokio::test]
    async fn dropping_listener_closes_its_prompt_sender() {
        let home = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(home.path());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let me = Me { session_id: "drop-test".into(), cwd: std::env::temp_dir(), summary: Default::default(), jobs: None };
        let listening = serve(me, Handle::detached(), tx).unwrap();
        drop(listening);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv()).await.expect("socket task did not stop");
        assert!(closed.is_none());
    }
}
