//! A minimal LSP client: just enough to get diagnostics after an edit.
//! Servers start on first use per (language, project root) and shut
//! down after sitting idle. Server table and timing follow OpenCode
//! (`lsp/server.ts`, `lsp/diagnostic.ts`).

use crate::fs_tools::Diagnostics;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Notify};

pub const MAX_PER_FILE: usize = 20;
const DEBOUNCE: Duration = Duration::from_millis(150);
const WAIT: Duration = Duration::from_secs(5);
/// How long an edit waits on a server that has not published anything yet:
/// one still loading the project (rust-analyzer before its first `cargo
/// check`) would only make every edit sit out the whole `WAIT`.
const COLD_WAIT: Duration = Duration::from_secs(1);
const PULL_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct ServerSpec {
    pub id: &'static str,
    pub extensions: &'static [&'static str],
    pub roots: &'static [&'static str],
    pub language_id: fn(&str) -> &'static str,
}

fn ts_lang(ext: &str) -> &'static str {
    match ext {
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        _ => "javascript",
    }
}

pub const SERVERS: &[ServerSpec] = &[
    ServerSpec { id: "typescript", extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"], roots: &["package.json", "tsconfig.json"], language_id: ts_lang },
    ServerSpec { id: "pyright", extensions: &["py", "pyi"], roots: &["pyproject.toml", "setup.py", "setup.cfg", "requirements.txt", "Pipfile", "pyrightconfig.json"], language_id: |_| "python" },
    ServerSpec { id: "gopls", extensions: &["go"], roots: &["go.work", "go.mod"], language_id: |_| "go" },
    ServerSpec { id: "rust", extensions: &["rs"], roots: &["Cargo.toml"], language_id: |_| "rust" },
    ServerSpec { id: "sourcekit-lsp", extensions: &["swift"], roots: &["Package.swift", "*.xcodeproj", "*.xcworkspace"], language_id: |_| "swift" },
    ServerSpec { id: "dart", extensions: &["dart"], roots: &["pubspec.yaml"], language_id: |_| "dart" },
];

pub(crate) fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| p.is_file())
}

/// argv to start `id`, if installed.
pub fn command_for(id: &str) -> Option<Vec<String>> {
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    match id {
        "typescript" => which("typescript-language-server").map(|p| vec![s(p), "--stdio".into()]),
        "pyright" => which("pyright-langserver").or_else(|| which("basedpyright-langserver")).map(|p| vec![s(p), "--stdio".into()]),
        "gopls" => which("gopls").map(|p| vec![s(p)]),
        "rust" => which("rust-analyzer").map(|p| vec![s(p)]),
        "sourcekit-lsp" => which("sourcekit-lsp").map(|p| vec![s(p)]).or_else(|| {
            let out = std::process::Command::new("xcrun").args(["--find", "sourcekit-lsp"]).output().ok()?;
            out.status.success().then(|| vec![String::from_utf8_lossy(&out.stdout).trim().to_string()])
        }),
        "dart" => which("dart").map(|p| vec![s(p), "language-server".into(), "--protocol=lsp".into()]),
        _ => None,
    }
}

pub fn spec_for(file: &Path) -> Option<&'static ServerSpec> {
    let ext = file.extension()?.to_str()?.to_ascii_lowercase();
    SERVERS.iter().find(|s| s.extensions.contains(&ext.as_str()))
}

fn has_marker(dir: &Path, marker: &str) -> bool {
    if let Some(ext) = marker.strip_prefix("*.") {
        std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == ext))
    } else {
        dir.join(marker).exists()
    }
}

/// The project root for `file`: nearest marker directory, except Rust,
/// which uses the outermost Cargo.toml (the workspace).
pub fn root_for(spec: &ServerSpec, file: &Path, fallback: &Path) -> PathBuf {
    let mut found: Option<PathBuf> = None;
    let mut d = file.parent();
    while let Some(dir) = d {
        if spec.roots.iter().any(|m| has_marker(dir, m)) {
            found = Some(dir.to_path_buf());
            if spec.id != "rust" {
                break;
            }
        }
        if dir.join(".git").exists() {
            break;
        }
        d = dir.parent();
    }
    found.unwrap_or_else(|| fallback.to_path_buf())
}

pub fn uri(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => s.push(b as char),
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

pub fn path_of(uri: &str) -> PathBuf {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let mut out = Vec::new();
    let b = raw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Diag {
    pub line: u64,
    pub col: u64,
    pub severity: u64,
    pub message: String,
}

/// OpenCode's `LSP.Diagnostic.report`: errors only, 20 per file.
pub fn report(file: &Path, diags: &[Diag]) -> Option<String> {
    let errors: Vec<&Diag> = diags.iter().filter(|d| d.severity == 1).collect();
    if errors.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = errors
        .iter()
        .take(MAX_PER_FILE)
        .map(|d| format!("ERROR [{}:{}] {}", d.line + 1, d.col + 1, d.message.lines().next().unwrap_or("")))
        .collect();
    if errors.len() > MAX_PER_FILE {
        lines.push(format!("... and {} more", errors.len() - MAX_PER_FILE));
    }
    Some(format!("<diagnostics file=\"{}\">\n{}\n</diagnostics>", file.display(), lines.join("\n")))
}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>;
type DiagMap = Arc<Mutex<HashMap<PathBuf, (Instant, Vec<Diag>)>>>;
type ClientMap = tokio::sync::Mutex<HashMap<(String, PathBuf), Option<Arc<Client>>>>;

/// The least time between restarts of a server that keeps dying.
const RESTART_AFTER: Duration = Duration::from_secs(30);

struct Client {
    stdin: tokio::sync::Mutex<tokio::process::ChildStdin>,
    pending: Pending,
    next_id: AtomicI64,
    diags: DiagMap,
    published: Arc<Notify>,
    /// Has published diagnostics at least once.
    warm: Arc<AtomicBool>,
    versions: Mutex<HashMap<PathBuf, i64>>,
    pull: AtomicBool,
    last_used: Mutex<Instant>,
    child: Mutex<Option<tokio::process::Child>>,
    language_id: fn(&str) -> &'static str,
    started: Instant,
}

fn parse_diags(arr: &Value) -> Vec<Diag> {
    arr.as_array()
        .into_iter()
        .flatten()
        .map(|d| Diag {
            line: d.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0),
            col: d.pointer("/range/start/character").and_then(Value::as_u64).unwrap_or(0),
            severity: d.get("severity").and_then(Value::as_u64).unwrap_or(1),
            message: d.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        })
        .collect()
}

impl Client {
    async fn start(argv: &[String], root: &Path, language_id: fn(&str) -> &'static str) -> anyhow::Result<Arc<Client>> {
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let pending: Pending = Default::default();
        let diags: DiagMap = Default::default();
        let published = Arc::new(Notify::new());
        let warm = Arc::new(AtomicBool::new(false));
        let client = Arc::new(Client {
            stdin: tokio::sync::Mutex::new(stdin),
            pending: pending.clone(),
            next_id: AtomicI64::new(1),
            diags: diags.clone(),
            published: published.clone(),
            warm: warm.clone(),
            versions: Default::default(),
            pull: AtomicBool::new(false),
            last_used: Mutex::new(Instant::now()),
            child: Mutex::new(Some(child)),
            language_id,
            started: Instant::now(),
        });
        // Reader: responses complete pending requests; server requests get
        // a null result so servers that ask (workspace/configuration) move on.
        let weak = Arc::downgrade(&client);
        tokio::spawn(async move {
            let mut r = BufReader::new(stdout);
            loop {
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let l = line.trim();
                    if l.is_empty() {
                        break;
                    }
                    if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                if r.read_exact(&mut body).await.is_err() {
                    return;
                }
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else { continue };
                let method = msg.get("method").and_then(Value::as_str);
                match (method, msg.get("id")) {
                    (Some("textDocument/publishDiagnostics"), _) => {
                        let p = msg.pointer("/params/uri").and_then(Value::as_str).map(path_of);
                        if let Some(p) = p {
                            let d = parse_diags(msg.pointer("/params/diagnostics").unwrap_or(&Value::Null));
                            diags.lock().unwrap().insert(p, (Instant::now(), d));
                            warm.store(true, Ordering::SeqCst);
                            published.notify_waiters();
                        }
                    }
                    (Some(_), Some(id)) => {
                        if let Some(c) = weak.upgrade() {
                            let m = method.unwrap_or("");
                            let result = if m == "workspace/configuration" {
                                let n = msg.pointer("/params/items").and_then(Value::as_array).map(|a| a.len()).unwrap_or(1);
                                Value::Array(vec![Value::Null; n])
                            } else {
                                Value::Null
                            };
                            let _ = c.send(&json!({"jsonrpc": "2.0", "id": id, "result": result})).await;
                        }
                    }
                    (None, Some(id)) => {
                        if let Some(id) = id.as_i64() {
                            if let Some(tx) = pending.lock().unwrap().remove(&id) {
                                let _ = tx.send(msg);
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        let init = client
            .request(
                "initialize",
                json!({
                    "processId": std::process::id(),
                    "rootUri": uri(root),
                    "workspaceFolders": [{"uri": uri(root), "name": root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()}],
                    "capabilities": {
                        "textDocument": {
                            "synchronization": {"didSave": true, "dynamicRegistration": false},
                            "publishDiagnostics": {"versionSupport": true},
                            "diagnostic": {"dynamicRegistration": false}
                        },
                        "workspace": {"configuration": true, "workspaceFolders": true}
                    }
                }),
                Duration::from_secs(30),
            )
            .await?;
        let pull = init.pointer("/result/capabilities/diagnosticProvider").is_some_and(|v| !v.is_null());
        client.pull.store(pull, Ordering::SeqCst);
        client.notify("initialized", json!({})).await?;
        Ok(client)
    }

    /// The server process is gone.
    fn exited(&self) -> bool {
        match self.child.lock().unwrap().as_mut() {
            Some(c) => c.try_wait().map(|s| s.is_some()).unwrap_or(true),
            None => true,
        }
    }

    async fn send(&self, v: &Value) -> anyhow::Result<()> {
        let body = serde_json::to_vec(v)?;
        let mut w = self.stdin.lock().await;
        w.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes()).await?;
        w.write_all(&body).await?;
        w.flush().await?;
        Ok(())
    }

    async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(v)) => Ok(v),
            _ => {
                self.pending.lock().unwrap().remove(&id);
                anyhow::bail!("{method} timed out")
            }
        }
    }

    /// Tell the server about `file`'s current content and wait for its
    /// diagnostics.
    async fn touch(&self, file: &Path) -> Vec<Diag> {
        *self.last_used.lock().unwrap() = Instant::now();
        let Ok(text) = std::fs::read_to_string(file) else { return Vec::new() };
        let u = uri(file);
        let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
        let sent_at = Instant::now();
        let version = {
            let mut v = self.versions.lock().unwrap();
            let n = v.entry(file.to_path_buf()).or_insert(0);
            *n += 1;
            *n
        };
        let r = if version == 1 {
            self.notify("textDocument/didOpen", json!({"textDocument": {"uri": u, "languageId": (self.language_id)(ext), "version": version, "text": text}})).await
        } else {
            self.notify("textDocument/didChange", json!({"textDocument": {"uri": u, "version": version}, "contentChanges": [{"text": text}]})).await
        };
        if r.is_err() {
            return Vec::new();
        }
        let _ = self.notify("textDocument/didSave", json!({"textDocument": {"uri": u}, "text": text})).await;
        if self.pull.load(Ordering::SeqCst) {
            if let Ok(v) = self.request("textDocument/diagnostic", json!({"textDocument": {"uri": u}}), PULL_TIMEOUT).await {
                if let Some(items) = v.pointer("/result/items") {
                    let d = parse_diags(items);
                    // An empty pull can just mean "not loaded yet"; the push
                    // below is the authority then.
                    if d.iter().any(|x| x.severity == 1) {
                        return d;
                    }
                }
            }
        }
        // Push: wait for a publish for this file after we sent, then let it
        // settle for the debounce window.
        let deadline = sent_at + if self.warm.load(Ordering::SeqCst) { WAIT } else { COLD_WAIT };
        loop {
            let fresh = self.diags.lock().unwrap().get(file).filter(|(t, _)| *t >= sent_at).map(|(t, d)| (*t, d.clone()));
            if let Some((t, d)) = fresh {
                if t.elapsed() >= DEBOUNCE {
                    return d;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return fresh_or_last(&self.diags, file);
            }
            let wait = (deadline - now).min(DEBOUNCE);
            let _ = tokio::time::timeout(wait, self.published.notified()).await;
        }
    }

    fn shutdown(&self) {
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.start_kill();
        }
    }
}

fn fresh_or_last(map: &Mutex<HashMap<PathBuf, (Instant, Vec<Diag>)>>, file: &Path) -> Vec<Diag> {
    map.lock().unwrap().get(file).map(|(_, d)| d.clone()).unwrap_or_default()
}

/// All language servers for a session.
pub struct Lsp {
    cwd: PathBuf,
    clients: ClientMap,
    idle: Duration,
    me: std::sync::Weak<Lsp>,
}

impl Lsp {
    pub fn new(cwd: PathBuf, idle: Duration) -> Arc<Self> {
        let lsp = Arc::new_cyclic(|me| Lsp { cwd, clients: Default::default(), idle, me: me.clone() });
        let weak = Arc::downgrade(&lsp);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(l) = weak.upgrade() else { return };
                let mut map = l.clients.lock().await;
                map.retain(|_, c| match c {
                    Some(c) if c.last_used.lock().unwrap().elapsed() > l.idle => {
                        c.shutdown();
                        false
                    }
                    _ => true,
                });
            }
        });
        lsp
    }

    async fn client_for(&self, file: &Path) -> Option<Arc<Client>> {
        let spec = spec_for(file)?;
        let root = root_for(spec, file, &self.cwd);
        let key = (spec.id.to_string(), root.clone());
        let mut map = self.clients.lock().await;
        match map.get(&key) {
            // A server that died is started again, at most every 30 s (one
            // that crashes on start should not be restarted at every edit).
            Some(Some(c)) if c.exited() => {
                if c.started.elapsed() < RESTART_AFTER {
                    return None;
                }
                tracing::warn!("lsp {} exited; restarting", spec.id);
                map.remove(&key);
            }
            Some(c) => return c.clone(),
            None => {}
        }
        let started = match command_for(spec.id) {
            Some(argv) => match Client::start(&argv, &root, spec.language_id).await {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!("lsp {} failed to start in {}: {e}", spec.id, root.display());
                    None
                }
            },
            None => None,
        };
        map.insert(key, started.clone());
        started
    }

    /// Start the servers for these files in the background, so they load
    /// the project while the model reads it rather than at the first edit.
    /// The files need not exist: they pick the server and its root.
    pub fn prewarm(self: &Arc<Self>, files: Vec<PathBuf>) {
        for f in files {
            let l = self.clone();
            tokio::spawn(async move {
                l.client_for(&f).await;
            });
        }
    }

    /// An edit never waits for a server to start: one that is not running
    /// yet is started in the background and this edit goes without; the next
    /// one gets diagnostics.
    pub async fn diagnostics(&self, file: &Path) -> Option<Vec<Diag>> {
        let spec = spec_for(file)?;
        let key = (spec.id.to_string(), root_for(spec, file, &self.cwd));
        // Held while a server starts: nothing to wait for either.
        let ready = self.clients.try_lock().ok()?.get(&key).cloned();
        match ready {
            Some(Some(c)) if !c.exited() => Some(c.touch(file).await),
            // No server for this language, or one that would not start.
            Some(None) => None,
            _ => {
                if let Some(me) = self.me.upgrade() {
                    me.prewarm(vec![file.to_path_buf()]);
                }
                None
            }
        }
    }

    /// Errors the servers currently know about in files other than `file`.
    pub async fn other_errors(&self, file: &Path, max_files: usize) -> Vec<(PathBuf, Vec<Diag>)> {
        let map = self.clients.lock().await;
        let mut out = Vec::new();
        for c in map.values().flatten() {
            for (p, (_, d)) in c.diags.lock().unwrap().iter() {
                if p != file && d.iter().any(|x| x.severity == 1) && out.len() < max_files {
                    out.push((p.clone(), d.clone()));
                }
            }
        }
        out
    }

    pub async fn shutdown_all(&self) {
        for c in self.clients.lock().await.values().flatten() {
            c.shutdown();
        }
    }
}

#[async_trait]
impl Diagnostics for Lsp {
    async fn after_write(&self, file: &Path) -> Option<String> {
        let d = self.diagnostics(file).await?;
        report(file, &d)
    }

    async fn others(&self, file: &Path) -> Option<String> {
        let blocks: Vec<String> = self.other_errors(file, 5).await.iter().filter_map(|(p, d)| report(p, d)).collect();
        (!blocks.is_empty()).then(|| blocks.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_matches_opencode() {
        let d = vec![
            Diag { line: 2, col: 4, severity: 1, message: "bad thing\nmore".into() },
            Diag { line: 0, col: 0, severity: 2, message: "just a warning".into() },
        ];
        assert_eq!(report(Path::new("/a/b.rs"), &d).unwrap(), "<diagnostics file=\"/a/b.rs\">\nERROR [3:5] bad thing\n</diagnostics>");
        assert!(report(Path::new("/a"), &d[1..]).is_none());
    }

    #[test]
    fn uris_round_trip() {
        let p = Path::new("/tmp/a b/c#d.rs");
        assert_eq!(uri(p), "file:///tmp/a%20b/c%23d.rs");
        assert_eq!(path_of(&uri(p)), p);
        assert_eq!(path_of("file:///tmp/%中"), Path::new("/tmp/%中"));
    }

    #[test]
    fn rust_root_is_the_workspace() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[workspace]").unwrap();
        std::fs::create_dir_all(d.path().join("crates/x/src")).unwrap();
        std::fs::write(d.path().join("crates/x/Cargo.toml"), "").unwrap();
        let f = d.path().join("crates/x/src/lib.rs");
        assert_eq!(root_for(spec_for(&f).unwrap(), &f, d.path()), d.path());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rust_analyzer_reports_a_type_error() {
        // rustup puts a `rust-analyzer` proxy on PATH even without the component.
        if !std::process::Command::new("rust-analyzer").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname=\"t\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
        std::fs::create_dir(d.path().join("src")).unwrap();
        let f = d.path().join("src/main.rs");
        std::fs::write(&f, "fn main() { let x: u32 = \"no\"; }\n").unwrap();
        let lsp = Lsp::new(d.path().to_path_buf(), Duration::from_secs(600));
        // rust-analyzer starts in the background and needs a moment to load
        // the workspace; poll like an agent editing now and then would.
        let mut got = None;
        for _ in 0..20 {
            if let Some(r) = lsp.after_write(&f).await {
                got = Some(r);
                break;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        lsp.shutdown_all().await;
        let r = got.expect("diagnostics from rust-analyzer");
        assert!(r.contains("ERROR [1:"), "{r}");
    }
}
