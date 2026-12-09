//! MCP client: stdio and streamable HTTP, tools only. Servers connect
//! in parallel on the first request (5 s each); one that drops is retried
//! in the background (1 s, 5 s, 30 s) and its tools vanish until it is back.
//! A server's tools, named `<server>__<tool>`, are offered only once the
//! session loads it — through the `mcp` tool on demand, or `/mcp` by hand —
//! so a session that never reaches for MCP pays nothing for it.

use async_trait::async_trait;
use bp_core::config::McpServerConfig;
use bp_core::hooks::{Hooks, TurnRequest};
use bp_core::tool::DynamicTools;
use bp_core::{Tool, ToolCtx, ToolOutput};
use bp_llm::ToolSpec;
use bp_types::Message;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use futures::StreamExt;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);
const RESPONSE_MAX_BYTES: usize = 20 * 1024 * 1024;
pub const PROTOCOL: &str = "2025-06-18";

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>;

enum Transport {
    Stdio { stdin: tokio::sync::Mutex<tokio::process::ChildStdin>, child: Mutex<Option<tokio::process::Child>>, pending: Pending, alive: Arc<AtomicBool> },
    Http { client: reqwest::Client, url: String, headers: BTreeMap<String, String>, session: Mutex<Option<String>> },
}

pub struct Server {
    pub name: String,
    transport: Transport,
    next: AtomicI64,
    pub tools: Vec<Value>,
    pub instructions: Option<String>,
    call_timeout: Duration,
}

impl Server {
    fn alive(&self) -> bool {
        match &self.transport {
            Transport::Stdio { alive, .. } => alive.load(Ordering::SeqCst),
            Transport::Http { .. } => true,
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = match &self.transport {
            Transport::Stdio { stdin, pending, alive, .. } => {
                if !alive.load(Ordering::SeqCst) {
                    return Err("server is not running".into());
                }
                struct PendingGuard {
                    pending: Pending,
                    id: i64,
                }
                impl Drop for PendingGuard {
                    fn drop(&mut self) {
                        self.pending.lock().unwrap().remove(&self.id);
                    }
                }
                let (tx, rx) = oneshot::channel();
                pending.lock().unwrap().insert(id, tx);
                let _guard = PendingGuard { pending: pending.clone(), id };
                let mut line = msg.to_string();
                line.push('\n');
                let exchange = async {
                    stdin.lock().await.write_all(line.as_bytes()).await.map_err(|e| e.to_string())?;
                    rx.await.map_err(|_| "server closed the connection".to_string())
                };
                match tokio::time::timeout(timeout, exchange).await {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => return Err(e),
                    Err(_) => return Err(format!("{method} timed out")),
                }
            }
            Transport::Http { client, url, headers, session } => {
                let mut rb = client.post(url).header("accept", "application/json, text/event-stream").header("content-type", "application/json").header("mcp-protocol-version", PROTOCOL).json(&msg);
                for (k, v) in headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                if let Some(s) = session.lock().unwrap().clone() {
                    rb = rb.header("mcp-session-id", s);
                }
                let exchange = async {
                    let r = rb.send().await.map_err(|e| e.to_string())?;
                    if let Some(s) = r.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
                        *session.lock().unwrap() = Some(s.to_string());
                    }
                    let status = r.status();
                    let ct = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    let mut stream = r.bytes_stream();
                    let mut bytes = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk.map_err(|e| e.to_string())?;
                        if bytes.len() + chunk.len() > RESPONSE_MAX_BYTES {
                            return Err(format!("{method} response exceeds {} MB", RESPONSE_MAX_BYTES / 1024 / 1024));
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok::<_, String>((status, ct, String::from_utf8_lossy(&bytes).into_owned()))
                };
                let (status, ct, body) = tokio::time::timeout(timeout, exchange).await.map_err(|_| format!("{method} timed out"))??;
                if !status.is_success() {
                    return Err(format!("HTTP {status}: {}", body.chars().take(300).collect::<String>()));
                }
                if ct.contains("text/event-stream") {
                    // The response to our id among the SSE `data:` lines.
                    body.lines()
                        .filter_map(|l| l.strip_prefix("data:"))
                        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
                        .find(|v| v.get("id").and_then(rpc_id) == Some(id))
                        .ok_or("no response in the event stream")?
                } else {
                    serde_json::from_str(&body).map_err(|e| e.to_string())?
                }
            }
        };
        if let Some(e) = resp.get("error") {
            return Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string());
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn notify(&self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &self.transport {
            Transport::Stdio { stdin, .. } => {
                let mut line = msg.to_string();
                line.push('\n');
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    let _ = stdin.lock().await.write_all(line.as_bytes()).await;
                })
                .await;
            }
            Transport::Http { client, url, headers, session } => {
                let mut rb = client.post(url).header("accept", "application/json, text/event-stream").json(&msg);
                for (k, v) in headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                if let Some(s) = session.lock().unwrap().clone() {
                    rb = rb.header("mcp-session-id", s);
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), rb.send()).await;
            }
        }
    }

    fn shutdown(&self) {
        if let Transport::Stdio { child, .. } = &self.transport {
            if let Some(mut c) = child.lock().unwrap().take() {
                if let Some(pid) = c.id() {
                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                }
                let _ = c.start_kill();
            }
        }
    }
}

async fn connect(name: &str, cfg: &McpServerConfig, http: &reqwest::Client) -> Result<Server, String> {
    let transport = if let Some(url) = &cfg.url {
        Transport::Http { client: http.clone(), url: url.clone(), headers: cfg.headers.clone(), session: Mutex::new(None) }
    } else {
        let argv = &cfg.command;
        if argv.is_empty() {
            return Err("neither command nor url is set".into());
        }
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .envs(&cfg.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", argv[0]))?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let pending: Pending = Default::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (p, a) = (pending.clone(), alive.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&l) else { continue };
                if let Some(id) = v.get("id").and_then(rpc_id) {
                    if v.get("method").is_none() {
                        if let Some(tx) = p.lock().unwrap().remove(&id) {
                            let _ = tx.send(v);
                        }
                    }
                }
            }
            a.store(false, Ordering::SeqCst);
            // Fail whatever was waiting.
            p.lock().unwrap().clear();
        });
        Transport::Stdio { stdin: tokio::sync::Mutex::new(stdin), child: Mutex::new(Some(child)), pending, alive }
    };
    let call_timeout = cfg.call_timeout_secs.filter(|&s| s > 0).map_or(CALL_TIMEOUT, Duration::from_secs);
    let mut s = Server { name: name.to_string(), transport, next: AtomicI64::new(1), tools: Vec::new(), instructions: None, call_timeout };
    let init = s
        .request("initialize", json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "bp", "version": env!("CARGO_PKG_VERSION")}}), CONNECT_TIMEOUT)
        .await?;
    s.instructions = init.get("instructions").and_then(Value::as_str).map(str::to_string);
    s.notify("notifications/initialized", json!({})).await;
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
    for _ in 0..100 {
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let r = s.request("tools/list", params, CONNECT_TIMEOUT).await?;
        if let Some(t) = r.get("tools").and_then(Value::as_array) {
            s.tools.extend(t.iter().cloned());
        }
        cursor = r.get("nextCursor").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string);
        match &cursor {
            None => break,
            Some(c) if !seen_cursors.insert(c.clone()) => break,
            Some(_) => {}
        }
    }
    Ok(s)
}

/// Tool names the model may use: letters, digits, `_` and `-`. A relay
/// that already prefixes with the server name (amux's does) keeps it once.
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect::<String>();
    let (s, t) = (clean(server), clean(tool));
    if t.starts_with(&format!("{s}__")) { t } else { format!("{s}__{t}") }
}

pub struct Mcp {
    configs: Mutex<BTreeMap<String, McpServerConfig>>,
    /// Servers on in this session; `/mcp` switches them.
    active: Mutex<std::collections::BTreeSet<String>>,
    /// Servers whose tools this session has loaded. Only these are offered:
    /// the model loads them through the `mcp` tool, the user by hand.
    loaded: Mutex<std::collections::BTreeSet<String>>,
    servers: Mutex<BTreeMap<String, Arc<Server>>>,
    /// Servers whose connect failed, and why; not retried every request.
    failed: Mutex<BTreeMap<String, String>>,
    connecting: tokio::sync::Mutex<()>,
    http: reqwest::Client,
    reconnecting: Mutex<std::collections::HashSet<String>>,
    /// Switched on by the user since the session began: announced to the
    /// model once connected.
    switched_on: Mutex<std::collections::BTreeSet<String>>,
    /// Notes for the model about servers switched on or off, each with the
    /// requests it still rides on.
    reminders: Mutex<Vec<(String, u8)>>,
    /// A connect has been tried: before the first request (servers start
    /// lazily) nothing is connecting yet.
    begun: std::sync::atomic::AtomicBool,
}

/// Requests a switch-on or -off note rides on: the model gets a second look
/// if it was mid-step the first time.
const REMIND_FOR: u8 = 2;

/// One server as `/mcp` shows it.
#[derive(Debug, Clone)]
pub struct McpStatus {
    pub name: String,
    pub description: Option<String>,
    pub active: bool,
    /// Tool count once connected.
    pub tools: Option<usize>,
    pub error: Option<String>,
    /// A connect has been tried (servers start with the first request).
    pub begun: bool,
    /// Served through amux's MCP hub (`amux mcp-stdio`), which has its own
    /// switch per server: one off there lists no tools here.
    pub via_amux: bool,
}

impl Mcp {
    pub fn new(configs: BTreeMap<String, McpServerConfig>) -> Arc<Self> {
        let active = configs.iter().filter(|(_, c)| c.enabled != Some(false)).map(|(n, _)| n.clone()).collect();
        Arc::new(Mcp {
            configs: Mutex::new(configs),
            active: Mutex::new(active),
            loaded: Mutex::new(Default::default()),
            servers: Default::default(),
            failed: Default::default(),
            connecting: Default::default(),
            http: reqwest::Client::new(),
            reconnecting: Default::default(),
            switched_on: Default::default(),
            reminders: Default::default(),
            begun: Default::default(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.configs.lock().unwrap().is_empty()
    }

    /// Snapshot `(name, active)` of all configured MCP servers.
    pub fn inventory(&self) -> Vec<(String, bool)> {
        let active = self.active.lock().unwrap();
        self.configs
            .lock()
            .unwrap()
            .keys()
            .map(|name| (name.clone(), active.contains(name)))
            .collect()
    }

    /// Register or update an MCP server in this running session (hot-reload)
    /// without requiring a restart. If `activate` is true, connects immediately
    /// and announces its tools on the next turn.
    pub fn register_server(self: &Arc<Self>, name: String, cfg: McpServerConfig, activate: bool) {
        self.configs.lock().unwrap().insert(name.clone(), cfg);
        self.failed.lock().unwrap().remove(&name);
        if activate {
            self.set_active(&name, true);
        }
    }

    /// Connect the active servers not connected yet, in parallel; a failure
    /// is remembered (and shown by `/mcp`) rather than retried each time.
    pub async fn start(self: &Arc<Self>) {
        self.begun.store(true, std::sync::atomic::Ordering::Relaxed);
        let _one_at_a_time = self.connecting.lock().await;
        let todo: Vec<(String, McpServerConfig)> = {
            let configs = self.configs.lock().unwrap();
            let (active, servers, failed) = (self.active.lock().unwrap(), self.servers.lock().unwrap(), self.failed.lock().unwrap());
            active
                .iter()
                .filter(|n| !servers.contains_key(*n) && !failed.contains_key(*n))
                .filter_map(|n| configs.get(n).cloned().map(|cfg| (n.clone(), cfg)))
                .collect()
        };
        let futs = todo.into_iter().map(|(name, cfg)| {
            let http = self.http.clone();
            async move { (name.clone(), tokio::time::timeout(CONNECT_TIMEOUT * 2, connect(&name, &cfg, &http)).await) }
        });
        for (name, r) in futures::future::join_all(futs).await {
            let error = match r {
                Ok(Ok(s)) => {
                    if self.active.lock().unwrap().contains(&name) {
                        self.servers.lock().unwrap().insert(name, Arc::new(s));
                    } else {
                        s.shutdown();
                    }
                    continue;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "connect timed out".to_string(),
            };
            tracing::warn!("mcp {name}: {error}");
            self.failed.lock().unwrap().insert(name, error);
        }
    }

    /// Switches a server on or off for this session. On connects it in the
    /// background (so its tools are counted); off disconnects it.
    pub fn set_active(self: &Arc<Self>, name: &str, on: bool) -> bool {
        if !self.configs.lock().unwrap().contains_key(name) {
            return false;
        }
        if on {
            self.active.lock().unwrap().insert(name.to_string());
            self.loaded.lock().unwrap().insert(name.to_string());
            self.switched_on.lock().unwrap().insert(name.to_string());
            self.failed.lock().unwrap().remove(name);
            let me = self.clone();
            tokio::spawn(async move { me.start().await });
        } else {
            let was_announced = !self.switched_on.lock().unwrap().remove(name);
            self.active.lock().unwrap().remove(name);
            self.loaded.lock().unwrap().remove(name);
            if let Some(s) = self.servers.lock().unwrap().remove(name) {
                s.shutdown();
                if was_announced {
                    let note = format!(
                        "<system-reminder>The user just turned off MCP server `{name}`: its tools ({}__*) are gone. Do not call them; carry on without them.</system-reminder>",
                        tool_name(name, "x").trim_end_matches("__x")
                    );
                    self.reminders.lock().unwrap().push((note, REMIND_FOR));
                }
            }
        }
        true
    }

    /// Notes for this request: servers the user switched on that are now
    /// connected (once), and the ones still riding from earlier.
    pub fn take_reminders(&self) -> Vec<String> {
        let ready: Vec<(String, Vec<String>, Option<String>)> = {
            let mut on = self.switched_on.lock().unwrap();
            let servers = self.servers.lock().unwrap();
            let configs = self.configs.lock().unwrap();
            let ready: Vec<String> = on.iter().filter(|n| servers.get(*n).is_some_and(|s| s.alive())).cloned().collect();
            ready
                .into_iter()
                .map(|n| {
                    on.remove(&n);
                    let s = &servers[&n];
                    let tools = s.tools.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).map(|t| tool_name(&n, t)).collect();
                    (n.clone(), tools, configs.get(&n).and_then(|c| c.description.clone()))
                })
                .collect()
        };
        let mut notes = self.reminders.lock().unwrap();
        for (name, tools, about) in ready {
            let sample: Vec<&str> = tools.iter().take(8).map(String::as_str).collect();
            let about = about.map(|a| format!(" — {a}")).unwrap_or_default();
            notes.push((
                format!(
                    "<system-reminder>The user just turned on MCP server `{name}`{about}: {} tools, e.g. {}. For what these tools cover, use them rather than workarounds (scripts, Playwright, curl, AppleScript, and the like). If you are partway through such a task done another way, switch to these tools now.</system-reminder>",
                    tools.len(),
                    sample.join(", ")
                ),
                REMIND_FOR,
            ));
        }
        let out: Vec<String> = notes.iter().map(|(n, _)| n.clone()).collect();
        for n in notes.iter_mut() {
            n.1 -= 1;
        }
        notes.retain(|(_, left)| *left > 0);
        out
    }

    pub fn status(&self) -> Vec<McpStatus> {
        let configs = self.configs.lock().unwrap();
        let (active, servers, failed) = (self.active.lock().unwrap(), self.servers.lock().unwrap(), self.failed.lock().unwrap());
        configs
            .iter()
            .map(|(name, c)| McpStatus {
                name: name.clone(),
                description: c.description.clone(),
                active: active.contains(name),
                tools: servers.get(name).map(|s| s.tools.len()),
                error: failed.get(name).cloned(),
                begun: self.begun.load(std::sync::atomic::Ordering::Relaxed),
                via_amux: c.command.iter().any(|a| a == "mcp-stdio") && c.command.first().is_some_and(|p| p.ends_with("amux")),
            })
            .collect()
    }

    /// Servers declared `lazy = false` load their tools right away; every
    /// other waits for the `mcp` tool, so a session pays only for what it
    /// actually reaches for.
    pub fn eager(self: &Arc<Self>) {
        let eager: Vec<String> = self.configs.lock().unwrap().iter().filter(|(_, c)| c.lazy == Some(false)).map(|(n, _)| n.clone()).collect();
        if eager.is_empty() {
            return;
        }
        self.loaded.lock().unwrap().extend(eager);
        let me = self.clone();
        tokio::spawn(async move { me.start().await });
    }

    pub fn instructions(&self) -> Vec<(String, String)> {
        let loaded = self.loaded.lock().unwrap();
        self.servers.lock().unwrap().values().filter(|s| loaded.contains(&s.name)).filter_map(|s| s.instructions.clone().map(|i| (s.name.clone(), i))).collect()
    }

    fn reconnect(self: &Arc<Self>, name: String) {
        if !self.reconnecting.lock().unwrap().insert(name.clone()) {
            return;
        }
        self.servers.lock().unwrap().remove(&name);
        let me = self.clone();
        tokio::spawn(async move {
            for delay in [1, 5, 30] {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                let Some(cfg) = me.configs.lock().unwrap().get(&name).cloned() else { break };
                if !me.active.lock().unwrap().contains(&name) {
                    break;
                }
                if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(60), connect(&name, &cfg, &me.http)).await {
                    if !me.active.lock().unwrap().contains(&name) {
                        s.shutdown();
                        break;
                    }
                    me.servers.lock().unwrap().insert(name.clone(), Arc::new(s));
                    tracing::info!("mcp {name}: reconnected");
                    break;
                }
            }
            me.reconnecting.lock().unwrap().remove(&name);
        });
    }

    pub fn shutdown(&self) {
        for s in self.servers.lock().unwrap().values() {
            s.shutdown();
        }
    }

    fn schema_of(t: &Value) -> Value {
        t.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}}))
    }
}

struct McpTool {
    mcp: Arc<Mcp>,
    server: String,
    tool: String,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.spec.name
    }
    fn description(&self) -> String {
        self.spec.description.clone()
    }
    fn parameters(&self) -> Value {
        self.spec.parameters.clone()
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let server = self.mcp.servers.lock().unwrap().get(&self.server).cloned();
        let Some(server) = server else {
            return ToolOutput::err(format!("MCP server {} disconnected; retrying in background", self.server));
        };
        let call = server.request("tools/call", json!({"name": self.tool, "arguments": args}), server.call_timeout);
        let r = tokio::select! {
            r = call => r,
            _ = ctx.cancel.cancelled() => return ToolOutput::err("Operation aborted"),
        };
        match r {
            Ok(v) => {
                let mut texts = Vec::new();
                let mut images = Vec::new();
                for c in v.get("content").and_then(Value::as_array).into_iter().flatten() {
                    match c.get("type").and_then(Value::as_str) {
                        Some("text") => texts.push(c.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                        Some("image") => {
                            let mime = c.get("mimeType").and_then(Value::as_str).unwrap_or("image/png").to_string();
                            if let Some(path) = save_image(c.get("data").and_then(Value::as_str).unwrap_or(""), &mime, &ctx.env.truncate_dir) {
                                images.push((path, mime));
                            }
                        }
                        Some("resource") => texts.push(c.pointer("/resource/text").and_then(Value::as_str).unwrap_or("[resource]").to_string()),
                        _ => {}
                    }
                }
                if texts.is_empty() {
                    if let Some(sc) = v.get("structuredContent") {
                        texts.push(sc.to_string());
                    }
                }
                let mut o = ToolOutput { text: texts.join("\n"), is_error: v.get("isError").and_then(Value::as_bool).unwrap_or(false), images, ..Default::default() };
                if o.text.is_empty() {
                    o.text = "(no output)".into();
                }
                o
            }
            Err(e) => {
                if !server.alive() {
                    self.mcp.reconnect(self.server.clone());
                    return ToolOutput::err(format!("MCP server {} disconnected; retrying in background", self.server));
                }
                ToolOutput::err(format!("MCP error: {e}"))
            }
        }
    }
}

fn save_image(b64: &str, mime: &str, dir: &std::path::Path) -> Option<String> {
    let bytes = decode_b64(b64)?;
    std::fs::create_dir_all(dir).ok()?;
    let ext = mime.rsplit('/').next().unwrap_or("png");
    let p = dir.join(format!("mcp-{}.{ext}", crate::bash::rand_suffix()));
    std::fs::write(&p, bytes).ok()?;
    Some(p.display().to_string())
}

/// A JSON-RPC id as sent (a number), also when echoed back as a string.
fn rpc_id(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn decode_b64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let clean: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    // One character left over encodes no whole byte: the data is cut.
    if clean.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// The connected servers' tools, as the registry's dynamic source.
pub struct McpTools(pub Arc<Mcp>);

impl DynamicTools for McpTools {
    fn specs(&self) -> Vec<ToolSpec> {
        self.0.tools().into_iter().map(|t| t.spec.clone()).collect()
    }
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.0.tools().into_iter().find(|t| t.spec.name == name).map(|t| t as Arc<dyn Tool>)
    }
}

impl Mcp {
    /// Servers this session may load: the ones switched on for it.
    pub fn available(&self) -> Vec<String> {
        self.active.lock().unwrap().iter().cloned().collect()
    }

    /// The `<server>__<tool>` names a connected server offers.
    fn tool_names(&self, name: &str) -> Vec<String> {
        self.servers.lock().unwrap().get(name).map(|s| s.tools.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).map(|t| tool_name(name, t)).collect()).unwrap_or_default()
    }

    /// Brings a server's tools into this session: switches it on, connects it
    /// if needed, and returns the tool names now on offer. The `mcp` tool
    /// calls this; a connect failure unloads it again and is returned.
    pub async fn load(self: &Arc<Self>, name: &str) -> Result<Vec<String>, String> {
        if !self.configs.lock().unwrap().contains_key(name) {
            return Err(format!("no MCP server `{name}`; available: {}", self.available().join(", ")));
        }
        self.active.lock().unwrap().insert(name.to_string());
        self.loaded.lock().unwrap().insert(name.to_string());
        self.failed.lock().unwrap().remove(name);
        self.start().await;
        if let Some(error) = self.failed.lock().unwrap().get(name).cloned() {
            self.loaded.lock().unwrap().remove(name);
            return Err(format!("{name}: {error}"));
        }
        Ok(self.tool_names(name))
    }

    fn tools(self: &Arc<Self>) -> Vec<Arc<McpTool>> {
        let loaded = self.loaded.lock().unwrap().clone();
        let servers = self.servers.lock().unwrap();
        let mut out = Vec::new();
        for (name, s) in servers.iter() {
            if !s.alive() || !loaded.contains(name) {
                continue;
            }
            for t in &s.tools {
                let Some(tool) = t.get("name").and_then(Value::as_str) else { continue };
                out.push(Arc::new(McpTool {
                    mcp: self.clone(),
                    server: name.clone(),
                    tool: tool.to_string(),
                    spec: ToolSpec {
                        name: tool_name(name, tool),
                        description: t.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
                        parameters: Mcp::schema_of(t),
                    },
                }));
            }
        }
        out
    }
}

/// The `mcp` tool: the model's way to pull a server's tools into the session.
/// Until it asks, no server's schemas are sent, so a session pays a few
/// hundred tokens for this instead of tens of thousands for every server.
pub struct McpLoadTool {
    mcp: Arc<Mcp>,
    description: String,
}

impl McpLoadTool {
    pub fn new(mcp: Arc<Mcp>) -> Self {
        let configs = mcp.configs.lock().unwrap();
        let servers: Vec<String> = mcp
            .available()
            .into_iter()
            .map(|name| match configs.get(&name).and_then(|c| c.description.clone()) {
                Some(about) => format!("{name} ({about})"),
                None => name,
            })
            .collect();
        drop(configs);
        let description = if servers.is_empty() {
            "No MCP servers are switched on for this session.".to_string()
        } else {
            format!(
                "Load an MCP server's tools into this session. A server's tools are not offered until it is loaded, one call per server. Available: {}. Call with `server` set to one of these; its tools are then available from your next step. Omit `server` to list them again.",
                servers.join("; ")
            )
        };
        McpLoadTool { mcp, description }
    }
}

#[async_trait]
impl Tool for McpLoadTool {
    fn name(&self) -> &str {
        "mcp"
    }
    fn description(&self) -> String {
        self.description.clone()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"server": {"type": "string", "description": "the MCP server to load; omit to list what is available"}}
        })
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let server = args.get("server").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        match server {
            None => {
                let loaded = self.mcp.loaded.lock().unwrap().clone();
                let configs = self.mcp.configs.lock().unwrap();
                let mut lines = Vec::new();
                for name in self.mcp.available() {
                    let about = configs.get(&name).and_then(|c| c.description.clone()).unwrap_or_default();
                    let state = if loaded.contains(&name) { "loaded" } else { "not loaded" };
                    lines.push(format!("- {name} ({state}){}", if about.is_empty() { String::new() } else { format!(" — {about}") }));
                }
                ToolOutput::ok(format!("MCP servers switched on:\n{}", lines.join("\n")))
            }
            Some(name) => match self.mcp.load(name).await {
                Ok(tools) => ToolOutput::ok(format!("Loaded MCP server `{name}`: {} tools now available ({}) from your next step.", tools.len(), tools.join(", "))),
                Err(error) => ToolOutput::err(error),
            },
        }
    }
}

/// Connect on the first request, so sessions that never need MCP pay
/// nothing for it.
pub struct McpHook {
    pub mcp: Arc<Mcp>,
}

#[async_trait]
impl Hooks for McpHook {
    async fn prepare_request(&self, req: &mut TurnRequest, _history: &[Message]) {
        self.mcp.start().await;
        // The turn's tool list was taken before this hook connected.
        for spec in McpTools(self.mcp.clone()).specs() {
            if !req.tools.iter().any(|t| t.name == spec.name) {
                req.tools.push(spec);
            }
        }
        // Servers switched on or off mid-session: told to the model, so it
        // moves to (or off) them instead of carrying on as it was.
        for note in self.mcp.take_reminders() {
            req.tail.push(Message::user(note));
        }
        // Fixed once connected, so the prompt prefix stays cacheable.
        let ins = self.mcp.instructions();
        if !ins.is_empty() {
            req.system.push_str("\n<mcp_instructions>\n");
            for (name, text) in ins {
                req.system.push_str(&format!("## {name}\n{text}\n"));
            }
            req.system.push_str("</mcp_instructions>");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-file MCP server: echoes its argument, can crash on demand.
    const SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t"}, "instructions": "use echo"}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}
    elif m["method"] == "tools/call":
        if m["params"]["arguments"].get("text") == "die": sys.exit(1)
        r = {"content": [{"type": "text", "text": "echo: " + m["params"]["arguments"]["text"]}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

    fn cfg(path: &std::path::Path) -> BTreeMap<String, McpServerConfig> {
        let mut m = BTreeMap::new();
        m.insert("demo".to_string(), McpServerConfig { command: vec!["python3".into(), path.display().to_string()], ..Default::default() });
        m
    }

    #[tokio::test]
    async fn a_server_can_allow_longer_tool_calls() {
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("srv.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut configs = cfg(&script);
        let http = reqwest::Client::new();
        let default = connect("demo", &configs["demo"], &http).await.unwrap();
        assert_eq!(default.call_timeout, CALL_TIMEOUT);
        configs.get_mut("demo").unwrap().call_timeout_secs = Some(3600);
        let long = connect("demo", &configs["demo"], &http).await.unwrap();
        assert_eq!(long.call_timeout, Duration::from_secs(3600));
    }

    #[tokio::test]
    async fn switching_a_server_mid_session_is_told_to_the_model() {
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("srv.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut configs = cfg(&script);
        configs.get_mut("demo").unwrap().enabled = Some(false);
        let mcp = Mcp::new(configs);
        mcp.start().await;
        assert!(mcp.take_reminders().is_empty(), "nothing switched yet");
        mcp.set_active("demo", true);
        mcp.start().await;
        let first = mcp.take_reminders();
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("turned on MCP server `demo`") && first[0].contains("demo__echo"), "{}", first[0]);
        assert_eq!(mcp.take_reminders(), first, "a second request gets it too");
        assert!(mcp.take_reminders().is_empty(), "then it stops");
        mcp.set_active("demo", false);
        let off = mcp.take_reminders();
        assert!(off.len() == 1 && off[0].contains("turned off MCP server `demo`"), "{off:?}");
        mcp.shutdown();
    }

    #[tokio::test]
    async fn servers_switch_on_and_off_per_session() {
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("srv.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut configs = cfg(&script);
        configs.get_mut("demo").unwrap().enabled = Some(false);
        let mcp = Mcp::new(configs);
        mcp.start().await;
        let dynamic = McpTools(mcp.clone());
        assert!(dynamic.specs().is_empty(), "off by default: not connected, no tools");
        assert_eq!(mcp.status()[0].tools, None);
        assert!(mcp.set_active("demo", true));
        mcp.start().await;
        assert_eq!(dynamic.specs().len(), 1);
        assert_eq!(mcp.status()[0].tools, Some(1));
        assert!(mcp.set_active("demo", false));
        assert!(dynamic.specs().is_empty());
        assert!(!mcp.status()[0].active);
        assert!(!mcp.set_active("nope", true));
        mcp.shutdown();
    }

    #[tokio::test]
    async fn a_server_is_offered_only_after_the_mcp_tool_loads_it() {
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("srv.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut configs = cfg(&script);
        configs.get_mut("demo").unwrap().description = Some("echoes text".into());
        let mcp = Mcp::new(configs);
        // Switched on is not enough: nothing is offered until it is loaded.
        mcp.start().await;
        let dynamic = McpTools(mcp.clone());
        assert!(dynamic.specs().is_empty());
        assert!(mcp.instructions().is_empty());

        let tool = McpLoadTool::new(mcp.clone());
        assert_eq!(tool.name(), "mcp");
        assert!(tool.description().contains("demo (echoes text)"), "{}", tool.description());
        let ctx = ToolCtx { cwd: "/".into(), session_id: "s".into(), call_id: "c".into(), cancel: Default::default(), steered: Default::default(), env: Arc::new(Default::default()) };
        let out = tool.execute(json!({"server": "demo"}), &ctx).await;
        assert!(!out.is_error && out.text.contains("demo__echo"), "{}", out.text);
        assert_eq!(dynamic.specs().len(), 1);
        assert_eq!(mcp.instructions(), [("demo".to_string(), "use echo".to_string())]);
        // Listing shows it loaded; an unknown server is refused.
        assert!(tool.execute(json!({}), &ctx).await.text.contains("demo (loaded)"));
        assert!(tool.execute(json!({"server": "nope"}), &ctx).await.is_error);
        mcp.shutdown();
    }

    #[tokio::test]
    async fn stdio_server_lists_and_calls_tools_and_survives_a_crash() {
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("srv.py");
        std::fs::write(&script, SERVER).unwrap();
        let mcp = Mcp::new(cfg(&script));
        mcp.start().await;
        let dynamic = McpTools(mcp.clone());
        assert!(dynamic.specs().is_empty(), "offered only once loaded");
        mcp.load("demo").await.unwrap();
        let specs = dynamic.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "demo__echo");
        assert_eq!(mcp.instructions(), [("demo".to_string(), "use echo".to_string())]);
        let tool = dynamic.get("demo__echo").unwrap();
        let ctx = ToolCtx { cwd: "/".into(), session_id: "s".into(), call_id: "c".into(), cancel: Default::default(), steered: Default::default(), env: Arc::new(Default::default()) };
        assert_eq!(tool.execute(json!({"text": "hi"}), &ctx).await.text, "echo: hi");
        let o = tool.execute(json!({"text": "die"}), &ctx).await;
        assert!(o.is_error && o.text.contains("disconnected"), "{}", o.text);
        // Reconnects after a second; the tool comes back.
        tokio::time::sleep(Duration::from_millis(1600)).await;
        let tool = dynamic.get("demo__echo").expect("reconnected");
        assert_eq!(tool.execute(json!({"text": "back"}), &ctx).await.text, "echo: back");
        mcp.shutdown();
    }

    #[tokio::test]
    async fn http_timeout_covers_the_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{").await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let server = Server {
            name: "http".into(),
            transport: Transport::Http { client: reqwest::Client::new(), url: format!("http://{addr}"), headers: Default::default(), session: Mutex::new(None) },
            next: AtomicI64::new(1), tools: vec![], instructions: None, call_timeout: CALL_TIMEOUT,
        };
        let error = server.request("tools/list", json!({}), Duration::from_millis(100)).await.unwrap_err();
        assert!(error.contains("timed out"), "{error}");
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(tool_name("chrome devtools", "take.screenshot"), "chrome_devtools__take_screenshot");
        assert_eq!(tool_name("charles", "charles__start_live_capture"), "charles__start_live_capture");
    }

    #[test]
    fn base64_decodes() {
        assert_eq!(decode_b64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_b64("aGVsbG8"), Some(b"hello".to_vec()));
        assert_eq!(decode_b64("aGVsbG8xY"), None, "truncated");
        assert_eq!(rpc_id(&serde_json::json!("7")), Some(7));
    }
}
