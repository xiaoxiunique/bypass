//! `web_search`, as Claude Code does it: the search runs at the model
//! provider (Anthropic's `web_search` server tool, or OpenAI's Responses
//! `web_search`), asked by a side request to a model that has it — so any
//! session model can search. The answer comes back with its sources.

use async_trait::async_trait;
use bp_core::tool::arg_str;
use bp_core::{Tool, ToolCtx, ToolOutput};
use bp_llm::{Api, Model};
use serde_json::{json, Value};
use std::time::Duration;
use futures::StreamExt;

/// Searches one request may make.
const MAX_USES: u64 = 3;

pub struct WebSearchTool {
    /// A model whose provider runs searches (Anthropic Messages or OpenAI
    /// Responses).
    pub model: Model,
    pub client: reqwest::Client,
}

fn strings(args: &Value, key: &str) -> Vec<String> {
    args.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

const ASK: &str = "Search the web to answer the query below. Answer concisely with the facts found (dates, versions, numbers, names exactly as the sources give them), and say when sources disagree or nothing reliable was found. Do not answer from memory alone.";

impl WebSearchTool {
    fn account(&self, ctx: &ToolCtx, u: &Value) {
        let usage = if self.model.provider.api == Api::Responses {
            bp_llm::responses::parse_usage(u)
        } else {
            let n = |k: &str| u[k].as_u64().unwrap_or_default();
            bp_types::Usage { input: n("input_tokens"), output: n("output_tokens"), cache_read: n("cache_read_input_tokens"), cache_write: n("cache_creation_input_tokens"), reasoning: 0 }
        };
        ctx.env.budget.charge(self.model.info.price.as_ref(), usage);
    }

    /// (answer, sources as (title, url)).
    async fn anthropic(&self, ctx: &ToolCtx, query: &str, allowed: &[String], blocked: &[String]) -> Result<(String, Vec<(String, String)>), String> {
        let mut tool = json!({"type": "web_search_20250305", "name": "web_search", "max_uses": MAX_USES});
        if !allowed.is_empty() {
            tool["allowed_domains"] = json!(allowed);
        } else if !blocked.is_empty() {
            tool["blocked_domains"] = json!(blocked);
        }
        let body = json!({
            "model": self.model.info.id,
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": format!("{ASK}\n\nQuery: {query}")}],
            "tools": [tool],
        });
        let p = &self.model.provider;
        let mut rb = self.client.post(bp_llm::anthropic::messages_url(&p.base_url)).json(&body).header("anthropic-version", "2023-06-01").timeout(Duration::from_secs(120));
        if let Some(k) = p.api_key.as_deref().filter(|k| !k.is_empty()) {
            rb = rb.header("x-api-key", k);
        }
        for (k, v) in &p.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let v: Value = send(rb).await?;
        self.account(ctx, &v["usage"]);
        let mut text = String::new();
        let mut sources = Vec::new();
        // What the answer cites, else everything the search turned up.
        let mut cited = Vec::new();
        for c in v["content"].as_array().into_iter().flatten() {
            match c["type"].as_str() {
                Some("text") => {
                    text.push_str(c["text"].as_str().unwrap_or(""));
                    for cit in c["citations"].as_array().into_iter().flatten() {
                        if let Some(url) = cit["url"].as_str() {
                            cited.push((cit["title"].as_str().unwrap_or(url).to_string(), url.to_string()));
                        }
                    }
                }
                Some("web_search_tool_result") => {
                    if let Some(code) = c["content"]["error_code"].as_str() {
                        return Err(format!("the search failed: {code}"));
                    }
                    for r in c["content"].as_array().into_iter().flatten() {
                        if let Some(url) = r["url"].as_str() {
                            sources.push((r["title"].as_str().unwrap_or(url).to_string(), url.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok((text, if cited.is_empty() { sources } else { cited }))
    }

    async fn openai(&self, ctx: &ToolCtx, query: &str, allowed: &[String], blocked: &[String]) -> Result<(String, Vec<(String, String)>), String> {
        let mut tool = json!({"type": "web_search"});
        if !allowed.is_empty() {
            tool["filters"] = json!({"allowed_domains": allowed});
        }
        let blocked_note = if blocked.is_empty() { String::new() } else { format!("\nDo not use these sites: {}.", blocked.join(", ")) };
        let body = json!({
            "model": self.model.info.id,
            "input": format!("{ASK}{blocked_note}\n\nQuery: {query}"),
            "tools": [tool],
            "store": false,
            "reasoning": {"effort": "low"},
        });
        let p = &self.model.provider;
        let mut rb = self.client.post(bp_llm::responses::responses_url(&p.base_url)).json(&body).timeout(Duration::from_secs(180));
        if let Some(k) = p.api_key.as_deref().filter(|k| !k.is_empty()) {
            rb = rb.bearer_auth(k);
        }
        for (k, v) in &p.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let v: Value = send(rb).await?;
        self.account(ctx, &v["usage"]);
        let mut text = String::new();
        let mut sources = Vec::new();
        for o in v["output"].as_array().into_iter().flatten() {
            if o["type"] != "message" {
                continue;
            }
            for c in o["content"].as_array().into_iter().flatten() {
                text.push_str(c["text"].as_str().unwrap_or(""));
                for a in c["annotations"].as_array().into_iter().flatten() {
                    if let Some(url) = a["url"].as_str() {
                        let url = url.replace("?utm_source=openai", "").replace("&utm_source=openai", "");
                        sources.push((a["title"].as_str().unwrap_or(&url).to_string(), url));
                    }
                }
            }
        }
        Ok((text, sources))
    }
}

async fn send(rb: reqwest::RequestBuilder) -> Result<Value, String> {
    let resp = rb.send().await.map_err(|e| format!("search request failed: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("search request failed: HTTP {status}: {}", body.chars().take(300).collect::<String>()));
    }
    serde_json::from_str(&body).map_err(|e| format!("search answer unreadable: {e}"))
}

/// The answer, then its sources (each once), as the model gets it.
fn render(query: &str, text: &str, sources: &[(String, String)]) -> String {
    let mut seen = std::collections::HashSet::new();
    let list: Vec<String> = sources.iter().filter(|(_, u)| seen.insert(u.clone())).take(12).map(|(t, u)| format!("- [{t}]({u})")).collect();
    let src = if list.is_empty() { "(none returned)".to_string() } else { list.join("\n") };
    format!("Web search: {query}\n\n{}\n\nSources:\n{src}\n\nIn your answer to the user, cite the sources you rely on as markdown links.", text.trim())
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }
    fn description(&self) -> String {
        "Search the web and get an answer with its sources. Use it for anything that may be newer than your training or that you are not sure of: current versions and releases, recent events, API and library documentation, error messages. Make the query specific (names, versions, the exact error), but do not put in a year or month you assume: your training ends before today (today's date is in your environment), so for the newest say \"latest\" and let the search find it. Optionally keep to some sites (allowed_domains) or leave some out (blocked_domains). When you use what it finds, cite the sources as markdown links.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "The search query"},
                "allowed_domains": {"type": "array", "items": {"type": "string"}, "description": "Only search these sites (e.g. docs.rs)"},
                "blocked_domains": {"type": "array", "items": {"type": "string"}, "description": "Never use these sites"}
            },
            "required": ["query"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let query = match arg_str(&args, "query") {
            Ok(q) if !q.trim().is_empty() => q.trim().to_string(),
            _ => return ToolOutput::err("`query` must be a non-empty string"),
        };
        let (allowed, blocked) = (strings(&args, "allowed_domains"), strings(&args, "blocked_domains"));
        let search = async {
            match self.model.provider.api {
                Api::Anthropic => self.anthropic(ctx, &query, &allowed, &blocked).await,
                Api::Responses => self.openai(ctx, &query, &allowed, &blocked).await,
                Api::Chat => Err("this search model's provider has no web search".into()),
            }
        };
        let stop = ctx.env.budget.stop_token();
        let r = tokio::select! {
            biased;
            _ = stop.cancelled() => return ToolOutput::err("budget exhausted"),
            r = search => r,
            _ = ctx.cancel.cancelled() => return ToolOutput::err("cancelled"),
        };
        match r {
            Ok((text, sources)) if !text.trim().is_empty() || !sources.is_empty() => {
                let mut o = ToolOutput::ok(render(&query, &text, &sources));
                o.metadata = json!({"model": self.model.label(), "sources": sources.len()});
                o
            }
            Ok(_) => ToolOutput::err("The search returned nothing."),
            Err(e) => ToolOutput::err(e),
        }
    }
}

/// Fetched pages kept this long, as Claude Code does.
const FETCH_CACHE: Duration = Duration::from_secs(15 * 60);
/// A page's size cap, and how much of it a model is given.
const FETCH_MAX_BYTES: usize = 5 * 1024 * 1024;
const PAGE_MAX_CHARS: usize = 100_000;
const FETCH_CACHE_ENTRIES: usize = 16;

/// `web_fetch`, as Claude Code's WebFetch: the page as markdown, then —
/// when a prompt asks for something and a small model is at hand — that
/// model's answer from it, so a whole page need not enter the session.
pub struct WebFetchTool {
    /// The model that reads the page for the prompt (`None`: the page itself
    /// is returned, cut to size).
    pub reader: Option<Model>,
    pub client: reqwest::Client,
    cache: std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, String)>>,
}

impl WebFetchTool {
    pub fn new(reader: Option<Model>, client: reqwest::Client) -> Self {
        WebFetchTool { reader, client, cache: Default::default() }
    }

    /// The page at `url` as text: markdown for HTML, as is otherwise.
    async fn page(&self, url: &str) -> Result<String, String> {
        if let Some((t, page)) = self.cache.lock().unwrap().get(url) {
            if t.elapsed() < FETCH_CACHE {
                return Ok(page.clone());
            }
        }
        let resp = self.client.get(url).timeout(Duration::from_secs(30)).header("accept", "text/html,application/xhtml+xml,text/markdown,text/plain,application/json;q=0.9,*/*;q=0.5").send().await.map_err(|e| format!("fetch failed: {e}"))?;
        let status = resp.status();
        let final_url = resp.url().to_string();
        let kind = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        if !status.is_success() {
            return Err(format!("HTTP {status} for {final_url}"));
        }
        if kind.starts_with("image/") || kind.starts_with("audio/") || kind.starts_with("video/") || kind.contains("octet-stream") || kind.contains("pdf") {
            return Err(format!("{final_url} is {kind}, not a page; download it with bash if you need it"));
        }
        let mut stream = resp.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("fetch failed: {e}"))?;
            let room = FETCH_MAX_BYTES.saturating_sub(bytes.len());
            if room == 0 { break; }
            bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if bytes.len() == FETCH_MAX_BYTES { break; }
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let page = if kind.contains("html") || (kind.is_empty() && body.trim_start().starts_with('<')) {
            htmd::HtmlToMarkdown::builder().skip_tags(vec!["script", "style", "noscript", "svg", "nav", "footer", "iframe", "form"]).build().convert(&body).map_err(|e| format!("cannot read {final_url}: {e}"))?
        } else {
            body
        };
        let page = if final_url != url { format!("(redirected to {final_url})\n\n{page}") } else { page };
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < FETCH_CACHE);
        if cache.len() >= FETCH_CACHE_ENTRIES {
            if let Some(oldest) = cache.iter().min_by_key(|(_, (at, _))| *at).map(|(url, _)| url.clone()) {
                cache.remove(&oldest);
            }
        }
        cache.insert(url.to_string(), (std::time::Instant::now(), page.clone()));
        Ok(page)
    }

    /// The reader model's answer to `prompt` from `page`.
    async fn read(&self, model: &Model, url: &str, page: &str, prompt: &str, ctx: &ToolCtx) -> Result<String, String> {
        let content: String = page.chars().take(PAGE_MAX_CHARS).collect();
        let msgs = [bp_types::Message::user(format!("Web page content from {url}:\n---\n{content}\n---\n\n{prompt}\n\nAnswer from the page only, concisely. Quote exact values (versions, commands, code) as the page gives them. If the page does not say, say so."))];
        let req = bp_llm::Request { system: "You read a web page and answer a question about it.", messages: &msgs, tools: &[], thinking: Some(bp_llm::ThinkingLevel::Off), session_id: None, max_tokens: Some(4096) };
        let mut on = |_d: bp_types::Delta| {};
        let r = ctx.env.budget.stream(&self.client, model, &req, &ctx.cancel, None, &mut on).await.map_err(|e| format!("reading the page failed: {e}"))?;
        Ok(r.message.text().trim().to_string())
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn description(&self) -> String {
        "Fetch a web page (http/https URL) and read it: converted to markdown, then — when you give a `prompt` — read by a small model that returns just what the prompt asks for, so a whole page does not fill your context. Without a prompt you get the page itself, cut to size. Use it for documentation, changelogs, issues and articles, typically on a URL that web_search found. Pages are cached for 15 minutes. Not for authenticated pages, files or binaries (use bash for those).".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "The URL to fetch (http or https)"},
                "prompt": {"type": "string", "description": "What to get from the page (recommended)"}
            },
            "required": ["url"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let url = match arg_str(&args, "url") {
            Ok(u) => u.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return ToolOutput::err("`url` must start with http:// or https://");
        }
        let prompt = args.get("prompt").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        let page = tokio::select! {
            p = self.page(&url) => p,
            _ = ctx.cancel.cancelled() => return ToolOutput::err("cancelled"),
        };
        let page = match page {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let (text, how) = match (prompt, &self.reader) {
            (Some(p), Some(m)) => match self.read(m, &url, &page, p, ctx).await {
                Ok(t) => (t, format!("read by {}", m.label())),
                Err(e) => return ToolOutput::err(e),
            },
            _ => {
                let n = page.chars().count();
                let cut: String = page.chars().take(PAGE_MAX_CHARS / 2).collect();
                let more = if n > PAGE_MAX_CHARS / 2 { format!("\n\n… ({} more characters; give a prompt to have the whole page read)", n - PAGE_MAX_CHARS / 2) } else { String::new() };
                (format!("{cut}{more}"), "the page".into())
            }
        };
        let mut o = ToolOutput::ok(format!("{url} ({how}):\n\n{text}"));
        o.metadata = json!({"url": url, "chars": page.chars().count()});
        o
    }
}

/// The model `web_search` asks: `search_model` when set, else a Claude
/// Haiku (cheap) on an Anthropic provider, else any Claude there, else a
/// GPT on an OpenAI Responses provider. `None`: no provider can search.
pub fn pick(cfg: &bp_core::Config, registry: &bp_llm::Registry) -> Option<Model> {
    if let Some(spec) = cfg.search_model.as_deref() {
        return cfg.resolve_model(spec, registry).map_err(|e| tracing::warn!("search_model {spec}: {e}")).ok();
    }
    let api = |p: &bp_core::config::ProviderConfig| p.api.as_deref().and_then(Api::parse);
    let find = |want: Api, prefer: &dyn Fn(&str) -> bool| {
        cfg.provider.iter().filter(|(_, p)| api(p) == Some(want)).find_map(|(name, p)| p.models.iter().find(|m| prefer(m)).map(|m| format!("{name}/{m}")))
    };
    let spec = find(Api::Anthropic, &|m| m.starts_with("claude-haiku"))
        .or_else(|| find(Api::Anthropic, &|m| m.starts_with("claude-")))
        .or_else(|| find(Api::Responses, &|m| m.starts_with("gpt-5")))?;
    cfg.resolve_model(&spec, registry).ok()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn fetched_html_becomes_markdown_and_is_cached() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = "<html><head><script>evil()</script></head><body><h1>Release</h1><p>Added <code>retain_back</code>.</p></body></html>";
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        let t = super::WebFetchTool::new(None, reqwest::Client::new());
        let ctx = bp_core::ToolCtx { cwd: "/".into(), session_id: "s".into(), call_id: "c".into(), cancel: Default::default(), steered: Default::default(), env: Default::default() };
        let url = format!("http://{addr}/r");
        let o = bp_core::Tool::execute(&t, serde_json::json!({"url": url}), &ctx).await;
        assert!(!o.is_error && o.text.contains("# Release") && o.text.contains("`retain_back`") && !o.text.contains("evil"), "{}", o.text);
        bp_core::Tool::execute(&t, serde_json::json!({"url": url}), &ctx).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "the second fetch comes from the cache");
        assert!(bp_core::Tool::execute(&t, serde_json::json!({"url": "file:///etc/passwd"}), &ctx).await.is_error);
    }

    #[tokio::test]
    async fn fetch_stops_reading_at_the_response_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request).await;
            let body = vec![b'x'; super::FETCH_MAX_BYTES + 1024];
            let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        let tool = super::WebFetchTool::new(None, reqwest::Client::new());
        let page = tool.page(&format!("http://{addr}/large")).await.unwrap();
        assert_eq!(page.len(), super::FETCH_MAX_BYTES);
    }

    #[test]
    fn sources_are_listed_once() {
        let s = vec![("Rust 1.99".to_string(), "https://blog.rust-lang.org/a".to_string()), ("again".to_string(), "https://blog.rust-lang.org/a".to_string())];
        let out = super::render("rust", "1.99.0", &s);
        assert_eq!(out.matches("blog.rust-lang.org/a").count(), 1, "{out}");
        assert!(out.contains("Sources:\n- [Rust 1.99](https://blog.rust-lang.org/a)"));
    }
}
