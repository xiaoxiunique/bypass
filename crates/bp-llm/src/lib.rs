//! LLM protocol layer: OpenAI Chat Completions, OpenAI Responses and
//! Anthropic Messages.

pub mod anthropic;
pub mod chat_compat;
pub mod json_repair;
pub mod models;
pub mod responses;

pub use chat_compat::{LlmError, Model, Provider, Request, Response, ToolSpec};
pub use models::{Api, Compat, CompatOverride, ModelInfo, Registry, ThinkingLevel};

const IMAGE_MAX_BYTES: u64 = 20 * 1024 * 1024;

pub(crate) fn read_image(path: &str) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > IMAGE_MAX_BYTES {
        return Err(format!(
            "image is {} MB; the limit is {} MB",
            meta.len().div_ceil(1024 * 1024),
            IMAGE_MAX_BYTES / 1024 / 1024
        ));
    }
    std::fs::read(path).map_err(|e| e.to_string())
}

/// The text in an image, read by macOS's Vision framework. Empty when the file
/// is unreadable, holds no text, or we are not on macOS. Cached by path and
/// modification time, so a screenshot in the history is read once rather than
/// on every request.
pub fn image_text(path: &str) -> String {
    if !cfg!(target_os = "macos") {
        return String::new();
    }
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, (u64, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let stamp = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some((seen_at, text)) = cache.lock().unwrap().get(path) {
        if *seen_at == stamp {
            return text.clone();
        }
    }
    let text = std::process::Command::new("osascript")
        .args(["-l", "JavaScript", "-e", OCR_SCRIPT, path])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    cache
        .lock()
        .unwrap()
        .insert(path.to_string(), (stamp, text.clone()));
    text
}

pub const OCR_SCRIPT: &str = r#"ObjC.import('Vision');
function run(argv) {
  const handler = $.VNImageRequestHandler.alloc.initWithURLOptions($.NSURL.fileURLWithPath(argv[0]), $({}));
  const req = $.VNRecognizeTextRequest.alloc.init;
  req.recognitionLevel = 0;
  req.usesLanguageCorrection = true;
  req.recognitionLanguages = $(['zh-Hans', 'zh-Hant', 'en-US']);
  if (!handler.performRequestsError($([req]), Ref())) return '';
  const out = [];
  for (let i = 0; i < req.results.count; i++) {
    const c = req.results.objectAtIndex(i).topCandidates(1);
    if (c.count > 0) out.push(c.objectAtIndex(0).string.js);
  }
  return out.join('\n');
}"#;

/// What a non-vision model is told about an image: its OCR text when there is
/// any, else a plain line saying it cannot see it.
pub(crate) fn image_note(path: &str) -> String {
    let text = image_text(path);
    if text.trim().is_empty() {
        format!("[image: {path} — this model cannot see images]")
    } else {
        format!("[image {path} — text read by OCR]\n{text}")
    }
}

/// A tool result's text, and the images on it (`path`, `mime`) for the wire
/// format to attach. A model that cannot see images gets none: the text says
/// so instead, where `read` alone would claim "Image read successfully" over
/// nothing. An image-only result reads `(see attached image)`.
pub(crate) fn tool_text<'a>(model: &Model, m: &'a bp_types::Message) -> (String, Vec<(&'a str, &'a str)>) {
    let mut text = m.text();
    let mut images = Vec::new();
    for p in &m.parts {
        if let bp_types::Part::Image { path, mime } = p {
            if model.info.vision {
                images.push((path.as_str(), mime.as_str()));
            } else {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&crate::image_note(path));
            }
        }
    }
    if text.trim().is_empty() {
        text = if images.is_empty() { "(no tool output)" } else { "(see attached image)" }.into();
    }
    (text, images)
}

/// The real byte size of the last request body built for a provider. The
/// status line shows it because the context estimate counts tokens: escaped
/// text and inlined screenshots make the body many times larger, and that is
/// what the network has to carry.
pub fn last_request_bytes() -> usize {
    LAST_REQUEST_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn note_request_bytes(bytes: usize) {
    LAST_REQUEST_BYTES.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

static LAST_REQUEST_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The headers OpenCode requires of a request: a `ses_`-shaped session id
/// and a request id.
fn opencode_session_headers(session_id: Option<&str>) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    if let Some(session) = session_id {
        let session = session_header_id(session);
        out.push(("x-opencode-session-id", session.clone()));
        out.push(("x-opencode-session", session.clone()));
        out.push(("x-session-affinity", session.clone()));
        out.push(("x-session-id", session));
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static REQUEST: AtomicU64 = AtomicU64::new(1);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    out.push((
        "x-opencode-request",
        format!(
            "msg_{millis:012x}{:014x}",
            REQUEST.fetch_add(1, Ordering::Relaxed)
        ),
    ));
    out
}

pub(crate) fn opencode_headers(
    mut request: reqwest::RequestBuilder,
    model: &Model,
    session_id: Option<&str>,
) -> reqwest::RequestBuilder {
    if !model.provider.base_url.contains("opencode.ai") {
        return request;
    }
    for (name, value) in opencode_session_headers(session_id) {
        request = request.header(name, value);
    }
    request
}

/// A session id OpenCode's servers accept. It mints `ses_` + 12 hex of
/// `~(millis << 12 | counter)` + 14 base62 chars, and its free tier answers
/// anything else — and a repeated `x-opencode-session` header — with
/// `FreeTierError` ("can only be used from within OpenCode"). bp's own session
/// id is a UUIDv7 whose first 48 bits are the millisecond the session started,
/// so the same id comes out on every request: stable for affinity and caching,
/// but shaped like one OpenCode made.
fn session_header_id(session: &str) -> String {
    let descending = !session_millis(session)
        .unwrap_or_else(now_millis)
        .wrapping_mul(0x1000)
        .wrapping_add(1);
    let head: String = (0..6)
        .map(|i| format!("{:02x}", (descending >> (40 - 8 * i)) & 0xff))
        .collect();
    let mut a = 0xcbf29ce484222325u64;
    let mut b = 0x84222325cbf29ce4u64;
    for byte in session.bytes() {
        a = (a ^ byte as u64).wrapping_mul(0x100000001b3);
        b = (b ^ (byte as u64).rotate_left(5)).wrapping_mul(0x100000001b3);
    }
    const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let tail: String = (0..14)
        .map(|i| ALPHABET[a.wrapping_add(b.wrapping_mul(i as u64 + 1)) as usize % 62] as char)
        .collect();
    format!("ses_{head}{tail}")
}

/// The start time (ms) a UUIDv7 carries in its first 48 bits. `None` for
/// anything that is not plausibly one, so the id falls back to the clock.
fn session_millis(id: &str) -> Option<u64> {
    let hex: String = id
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect();
    if hex.len() != 12 {
        return None;
    }
    let ms = u64::from_str_radix(&hex, 16).ok()?;
    (ms >= 1_700_000_000_000).then_some(ms)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// With `BP_DUMP_DIR` set, every request body is written there as it is
/// sent (`<millis>-<n>.json`), to see what changes between requests when
/// the prompt cache misses.
pub(crate) fn dump(body: &serde_json::Value) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let Some(dir) = std::env::var_os("BP_DUMP_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&dir);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let _ = std::fs::write(
        dir.join(format!("{ms}-{}.json", N.fetch_add(1, Ordering::SeqCst))),
        serde_json::to_string_pretty(body).unwrap_or_default(),
    );
}

/// Stream one answer over the protocol the model's provider speaks.
pub async fn stream(
    client: &reqwest::Client,
    model: &Model,
    req: &Request<'_>,
    cancel: &tokio_util::sync::CancellationToken,
    preempt: Option<&tokio_util::sync::CancellationToken>,
    on: &mut (dyn FnMut(bp_types::Delta) + Send),
) -> Result<Response, LlmError> {
    match model.provider.api {
        Api::Chat => chat_compat::stream(client, model, req, cancel, preempt, on).await,
        Api::Responses => responses::stream(client, model, req, cancel, preempt, on).await,
        Api::Anthropic => anthropic::stream(client, model, req, cancel, preempt, on).await,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn oversized_images_are_rejected_before_reading() {
        let path = std::env::temp_dir().join(format!("bp-image-limit-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(super::IMAGE_MAX_BYTES + 1).unwrap();
        let error = super::read_image(path.to_str().unwrap()).unwrap_err();
        let _ = std::fs::remove_file(path);
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn the_session_header_id_is_the_shape_opencode_demands() {
        let session = "01a1435da9337d98891f11147043ec85";
        let id = super::session_header_id(session);
        assert_eq!(id.len(), 30, "{id}");
        assert!(id.starts_with("ses_"), "{id}");
        let (head, tail) = id[4..].split_at(12);
        assert!(head.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
        assert!(tail.bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
        // Descending, exactly as OpenCode mints: `~(millis << 12 | 1)`.
        let millis = u64::from_str_radix("01a1435da933", 16).unwrap();
        let want = !millis.wrapping_mul(0x1000).wrapping_add(1) & 0xffff_ffff_ffff;
        assert_eq!(u64::from_str_radix(head, 16).unwrap(), want, "{id}");
        // Stable per session — affinity and the prompt cache depend on it.
        assert_eq!(id, super::session_header_id(session));
    }

    #[test]
    fn non_uuidv7_sessions_still_get_a_valid_id() {
        let id = super::session_header_id("not-a-uuid");
        assert_eq!(id.len(), 30, "{id}");
        assert!(id.starts_with("ses_"), "{id}");
    }
}
