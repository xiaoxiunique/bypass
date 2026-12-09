//! Read-only specialized inspection primitives for Reverse Mode:
//! - `probe`: Step 0 target/format/entropy/toolchain/MCP one-shot triage
//! - `slice_text`: byte-offset window & search + lightweight JS beautifier for minified bundles
//! - `inspect_bin`: hex dump, ASCII string scan with offsets, and block Shannon entropy map
//! - `triage_har`: group HAR captures into business APIs while redacting sensitive values

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MAX_TEXT_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BIN_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HAR_BYTES: u64 = 80 * 1024 * 1024;
const MAX_SLICE_LEN: usize = 16 * 1024;
const MAX_HEX_LEN: usize = 4096;

/// Step 0 read-only probe: target metadata, binary classification, entropy,
/// workspace docs, local reverse toolchain versions, and configured MCP servers.
pub fn probe(cwd: &Path, target: Option<&str>, mcp_servers: &[(String, bool)]) -> Result<String, String> {
    let mut out = Vec::new();
    out.push("=== Reverse Mode Step 0 Probe ===".to_string());
    out.push(format!("cwd: {}", cwd.display()));

    // 1. Existing workspace records
    let mut existing = Vec::new();
    for name in [
        "README.md",
        "ANALYSIS.md",
        "APP_ANALYSIS_INDEX.md",
        ".bp/reverse/state.json",
    ] {
        if cwd.join(name).is_file() {
            existing.push(name);
        }
    }
    out.push(format!(
        "existing docs: {}",
        if existing.is_empty() {
            "none".into()
        } else {
            existing.join(", ")
        }
    ));

    // 2. Target inspection (if local path provided)
    if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
        let path = crate::fs_tools::resolve(cwd, raw);
        out.push(String::new());
        out.push(format!("target path: {}", path.display()));
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                probe_directory(&path, &mut out);
            }
            Ok(meta) if meta.is_file() => {
                probe_file(&path, meta.len(), &mut out);
            }
            Ok(_) => out.push("type: special filesystem node".into()),
            Err(_) => {
                out.push("type: not a local path (treated as domain / package / bundle id)".into());
            }
        }
    }

    // 3. Available reverse toolchain on PATH
    let tools = probe_toolchain();
    out.push(String::new());
    out.push("installed tools:".into());
    if tools.is_empty() {
        out.push("  (none of the standard reverse tools found on PATH)".into());
    } else {
        for (name, ver) in tools {
            out.push(format!("  - {name}: {ver}"));
        }
    }

    // 4. Configured MCP servers
    if !mcp_servers.is_empty() {
        out.push(String::new());
        out.push("configured MCP servers:".into());
        for (name, enabled) in mcp_servers {
            let st = if *enabled {
                "enabled"
            } else {
                "available (off; load via `mcp` tool if needed)"
            };
            out.push(format!("  - {name}: {st}"));
        }
    }

    // 5. Web reverse MCP readiness check (when target looks like a web URL/domain/JS/HAR)
    if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
        if looks_like_web_target(raw) {
            let has_devtools = mcp_servers.iter().any(|(n, _)| {
                let l = n.to_ascii_lowercase();
                l.contains("chrome-devtools") || l.contains("devtools")
            });
            let has_js_rev = mcp_servers.iter().any(|(n, _)| {
                let l = n.to_ascii_lowercase();
                l.contains("js-reverse") || l.contains("jsreverser")
            });
            let mut missing = Vec::new();
            if !has_devtools {
                missing.push("chrome-devtools");
            }
            if !has_js_rev {
                missing.push("js-reverse");
            }
            out.push(String::new());
            if missing.is_empty() {
                out.push("web reverse MCP check: chrome-devtools & js-reverse are configured.".into());
            } else {
                out.push(format!(
                    "web reverse MCP check: MISSING [{}] — essential for live browser/JS reverse engineering.",
                    missing.join(", ")
                ));
                out.push("  install & hot-load in TUI: `/reverse setup web`  (or CLI: `bp reverse setup web`)".into());
                out.push("  ask the user for confirmation before installing external MCP packages.".into());
            }
        }
    }

    Ok(out.join("\n"))
}

fn looks_like_web_target(target: &str) -> bool {
    let low = target.to_ascii_lowercase();
    if low.starts_with("http://") || low.starts_with("https://") || low.starts_with("ws://") || low.starts_with("wss://") {
        return true;
    }
    if [".js", ".mjs", ".cjs", ".har", ".html", ".htm"].iter().any(|ext| low.ends_with(ext)) {
        return true;
    }
    // Domain-like string (no path separators, contains dot, not a common native/mobile binary extension).
    if !low.contains('/') && !low.contains('\\') && low.contains('.') {
        let non_web_ext = [
            ".so", ".dylib", ".dll", ".exe", ".bin", ".elf", ".apk", ".ipa", ".app", ".jar", ".dex",
            ".wasm", ".zip", ".tar", ".gz", ".pdf", ".db", ".sqlite", ".py", ".rs", ".go", ".md",
        ];
        return !non_web_ext.iter().any(|ext| low.ends_with(ext));
    }
    false
}

fn probe_directory(path: &Path, out: &mut Vec<String>) {
    let is_app = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("app"))
        || path.join("Contents/Info.plist").is_file();
    if is_app {
        out.push("platform hint: macos (.app bundle)".into());
        let asar = path.join("Contents/Resources/app.asar");
        let frameworks = path.join("Contents/Frameworks");
        let macos_dir = path.join("Contents/MacOS");
        if asar.is_file() {
            let sz = std::fs::metadata(&asar).map(|m| m.len()).unwrap_or(0);
            out.push(format!("bundle form: Electron (`Contents/Resources/app.asar`, {sz} bytes) — load `macos/electron`"));
        } else if frameworks.join("Sparkle.framework").exists() {
            out.push("update channel: Sparkle.framework detected".into());
        }
        if let Ok(rd) = std::fs::read_dir(&macos_dir) {
            let bins: Vec<String> = rd
                .flatten()
                .filter_map(|e| {
                    let meta = e.metadata().ok()?;
                    meta.is_file().then(|| format!("{} ({} B)", e.file_name().to_string_lossy(), meta.len()))
                })
                .collect();
            if !bins.is_empty() {
                out.push(format!("Contents/MacOS binaries: {}", bins.join(", ")));
            }
        }
        let plist = path.join("Contents/Info.plist");
        if plist.is_file() {
            if let Some(info) = read_plist_summary(&plist) {
                out.push(format!("Info.plist: {info}"));
            }
        }
    } else {
        out.push("type: directory".into());
        let mut items = Vec::new();
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten().take(25) {
                let suffix = if e.path().is_dir() { "/" } else { "" };
                items.push(format!("{}{suffix}", e.file_name().to_string_lossy()));
            }
        }
        items.sort();
        out.push(format!("entries (first 25): {}", items.join(", ")));
    }
}

fn read_plist_summary(plist: &Path) -> Option<String> {
    // Works for XML plists directly; falls back gracefully on binary plists via `plutil` on macOS.
    let text = match std::fs::read_to_string(plist) {
        Ok(t) => t,
        Err(_) => {
            let o = std::process::Command::new("plutil")
                .args(["-convert", "xml1", "-o", "-"])
                .arg(plist)
                .output()
                .ok()?;
            if !o.status.success() {
                return None;
            }
            String::from_utf8_lossy(&o.stdout).into_owned()
        }
    };
    let extract = |key: &str| -> Option<String> {
        let needle = format!("<key>{key}</key>");
        let pos = text.find(&needle)?;
        let rest = &text[pos + needle.len()..];
        let s = rest.find("<string>")? + "<string>".len();
        let e = rest[s..].find("</string>")?;
        Some(rest[s..s + e].trim().to_string())
    };
    let mut parts = Vec::new();
    for (k, label) in [
        ("CFBundleIdentifier", "id"),
        ("CFBundleShortVersionString", "version"),
        ("CFBundleVersion", "build"),
        ("CFBundleExecutable", "exec"),
    ] {
        if let Some(v) = extract(k) {
            parts.push(format!("{label}={v}"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn probe_file(path: &Path, size: u64, out: &mut Vec<String>) {
    out.push(format!("type: file ({size} bytes)"));
    let Ok(mut f) = std::fs::File::open(path) else {
        out.push("error: cannot open file".into());
        return;
    };
    // Read up to 4 MB sample for magic, entropy, and hash (or full file when <= 32 MB for exact SHA-256).
    let mut sample = Vec::new();
    let sample_cap = size.min(4 * 1024 * 1024) as usize;
    let _ = f.by_ref().take(sample_cap as u64).read_to_end(&mut sample);
    let mut hasher = Sha256::new();
    hasher.update(&sample);
    let mut hashed = sample.len() as u64;
    if size <= 32 * 1024 * 1024 && hashed < size {
        let mut buf = [0u8; 64 * 1024];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed += n as u64;
        }
    }
    let digest = format!("{:x}", hasher.finalize());
    if hashed == size {
        out.push(format!("sha256: {digest}"));
    } else {
        out.push(format!("sha256 (first {} B): {digest}", hashed));
    }

    let kind = classify_magic(path, &sample);
    out.push(format!("format: {kind}"));

    if !sample.is_empty() {
        let ent = shannon_entropy(&sample);
        let flag = if ent >= 7.2 {
            " [HIGH ENTROPY: possibly packed, encrypted, or compressed]"
        } else if ent <= 3.5 {
            " [low entropy: sparse/structured/text]"
        } else {
            ""
        };
        out.push(format!("entropy: {ent:.2} / 8.00{flag}"));
    }

    // ZIP / APK / IPA lightweight Central Directory summary (no extraction)
    if sample.starts_with(b"PK\x03\x04") {
        if let Some(summary) = inspect_zip_summary(path) {
            out.push(format!("archive summary:\n{summary}"));
        }
    }

    // Minified JS / text hint
    if !sample.contains(&0) && !sample.is_empty() {
        let text = String::from_utf8_lossy(&sample);
        let lines = text.lines().count().max(1);
        let avg = text.len() / lines;
        if avg > 300 {
            out.push(format!(
                "text layout: minified / long lines (avg {avg} B/line across sample) — use `reverse(action=\"slice_text\", ...)` instead of line-based `read`"
            ));
        }
    }
}

fn classify_magic(path: &Path, b: &[u8]) -> String {
    if b.len() >= 20 && &b[0..4] == b"\x7fELF" {
        let class = match b[4] {
            1 => "ELF32",
            2 => "ELF64",
            _ => "ELF",
        };
        let le = b[5] == 1;
        let machine = if le {
            u16::from_le_bytes([b[18], b[19]])
        } else {
            u16::from_be_bytes([b[18], b[19]])
        };
        let arch = match machine {
            0xB7 => "aarch64/arm64",
            0x28 => "arm",
            0x3E => "x86_64",
            0x03 => "x86",
            _ => "other-arch",
        };
        return format!("{class} ({arch})");
    }
    if b.len() >= 4 {
        match &b[0..4] {
            b"\xcf\xfa\xed\xfe" | b"\xfe\xed\xfa\xcf" => return "Mach-O 64-bit".into(),
            b"\xce\xfa\xed\xfe" | b"\xfe\xed\xfa\xce" => return "Mach-O 32-bit".into(),
            b"\xca\xfe\xba\xbe" | b"\xbe\xba\xfe\xca" => return "Mach-O Universal (Fat) or Java class".into(),
            b"\x00asm" => return "WebAssembly (WASM)".into(),
            b"PK\x03\x04" => {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                return match ext.as_str() {
                    "apk" => "Android APK (ZIP archive)".into(),
                    "ipa" => "iOS IPA (ZIP archive)".into(),
                    "jar" => "JAR (ZIP archive)".into(),
                    _ => "ZIP archive".into(),
                };
            }
            b"dex\n" => return "Android DEX bytecode".into(),
            b"SQLi" if b.starts_with(b"SQLite format 3\0") => return "SQLite 3 database".into(),
            _ => {}
        }
    }
    if b.len() >= 2 && &b[0..2] == b"MZ" {
        return "PE/COFF Windows executable".into();
    }
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("har")) {
        return "HTTP Archive (HAR) — use `reverse(action=\"triage_har\", ...)`".into();
    }
    if !b.contains(&0) {
        return "UTF-8 / text".into();
    }
    "binary (unknown magic)".into()
}

pub fn shannon_entropy(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    let mut counts = [0u64; 256];
    for &byte in data {
        counts[byte as usize] += 1;
    }
    let len = data.len() as f64;
    let mut ent = 0.0;
    for &c in &counts {
        if c > 0 {
            let p = c as f64 / len;
            ent -= p * p.log2();
        }
    }
    ent
}

/// Pure-Rust ZIP Central Directory reader (no extraction, zero external deps).
fn inspect_zip_summary(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let tail_len = len.min(65536 + 22) as usize;
    f.seek(SeekFrom::Start(len - tail_len as u64)).ok()?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail).ok()?;
    // Find EOCD signature 0x06054b50 from end
    let eocd_pos = (0..=tail.len().saturating_sub(22))
        .rev()
        .find(|&i| &tail[i..i + 4] == b"PK\x05\x06")?;
    let cd_size = u32::from_le_bytes(tail[eocd_pos + 12..eocd_pos + 16].try_into().ok()?) as u64;
    let cd_offset = u32::from_le_bytes(tail[eocd_pos + 16..eocd_pos + 20].try_into().ok()?) as u64;
    if cd_offset + cd_size > len || cd_size > 16 * 1024 * 1024 {
        return None;
    }
    f.seek(SeekFrom::Start(cd_offset)).ok()?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd).ok()?;

    let mut total = 0usize;
    let mut dex = Vec::new();
    let mut sos = Vec::new();
    let mut apps = BTreeSet::new();
    let mut has_manifest = false;
    let mut pos = 0usize;
    while pos + 46 <= cd.len() && &cd[pos..pos + 4] == b"PK\x01\x02" {
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let name_end = pos + 46 + name_len;
        if name_end > cd.len() {
            break;
        }
        let name = String::from_utf8_lossy(&cd[pos + 46..name_end]).into_owned();
        total += 1;
        if name == "AndroidManifest.xml" {
            has_manifest = true;
        } else if name.ends_with(".dex") {
            dex.push(name);
        } else if name.ends_with(".so") {
            sos.push(name);
        } else if let Some(rest) = name.strip_prefix("Payload/") {
            if let Some((bundle, _)) = rest.split_once('/') {
                if bundle.ends_with(".app") {
                    apps.insert(bundle.to_string());
                }
            }
        }
        pos = name_end + extra_len + comment_len;
    }
    let mut lines = vec![format!("  entries: {total}")];
    if has_manifest {
        lines.push("  android: AndroidManifest.xml present".into());
    }
    if !dex.is_empty() {
        lines.push(format!("  dex ({}): {}", dex.len(), dex.iter().take(6).cloned().collect::<Vec<_>>().join(", ")));
    }
    if !sos.is_empty() {
        let shown: Vec<String> = sos.iter().take(12).cloned().collect();
        let more = if sos.len() > 12 { format!(" (+{} more)", sos.len() - 12) } else { String::new() };
        lines.push(format!("  native .so ({}): {}{more}", sos.len(), shown.join(", ")));
    }
    if !apps.is_empty() {
        lines.push(format!("  ios payload: {}", apps.into_iter().collect::<Vec<_>>().join(", ")));
    }
    Some(lines.join("\n"))
}

fn probe_toolchain() -> Vec<(&'static str, String)> {
    const CANDIDATES: &[(&str, &[&str])] = &[
        ("file", &["--version"]),
        ("otool", &["--version"]),
        ("readelf", &["--version"]),
        ("objdump", &["--version"]),
        ("nm", &["--version"]),
        ("codesign", &["--version"]),
        ("adb", &["--version"]),
        ("frida", &["--version"]),
        ("jadx", &["--version"]),
        ("mitmdump", &["--version"]),
        ("python3", &["--version"]),
        ("uv", &["--version"]),
        ("bun", &["--version"]),
        ("curl", &["--version"]),
    ];
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_env).collect();
    let mut found = Vec::new();
    for (bin, args) in CANDIDATES {
        let Some(full) = dirs.iter().map(|d| d.join(bin)).find(|p| p.is_file()) else {
            continue;
        };
        let ver = std::process::Command::new(&full)
            .args(*args)
            .output()
            .ok()
            .map(|o| {
                let s = if o.stdout.is_empty() {
                    String::from_utf8_lossy(&o.stderr)
                } else {
                    String::from_utf8_lossy(&o.stdout)
                };
                s.lines().next().unwrap_or("installed").trim().chars().take(80).collect::<String>()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "installed".into());
        found.push((*bin, ver));
    }
    found
}

/// Parse decimal or `0x`-prefixed hexadecimal byte offset.
pub fn parse_offset(val: Option<&Value>) -> Result<u64, String> {
    let Some(v) = val else {
        return Ok(0);
    };
    if let Some(n) = v.as_u64() {
        return Ok(n);
    }
    if let Some(s) = v.as_str() {
        let s = s.trim();
        if s.is_empty() {
            return Ok(0);
        }
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            return u64::from_str_radix(hex, 16).map_err(|_| format!("invalid hex offset `{s}`"));
        }
        return s.parse::<u64>().map_err(|_| format!("invalid offset `{s}`"));
    }
    Err("offset must be an integer or hex string like \"0x1000\"".into())
}

/// Byte-offset window reader and search for minified JS / large single-line text files.
pub fn slice_text(
    cwd: &Path,
    rel_path: &str,
    offset: u64,
    length: usize,
    query: Option<&str>,
    format_js: Option<bool>,
) -> Result<String, String> {
    let path = crate::fs_tools::resolve(cwd, rel_path);
    let meta = std::fs::metadata(&path).map_err(|e| format!("Cannot access {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Not a file: {}", path.display()));
    }
    if meta.len() > MAX_TEXT_FILE_BYTES {
        return Err(format!("File too large ({} B > {} B cap)", meta.len(), MAX_TEXT_FILE_BYTES));
    }
    let raw = std::fs::read(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if raw.iter().take(4096).any(|&b| b == 0) {
        return Err("File appears binary; use `reverse(action=\"inspect_bin\", ...)` instead.".into());
    }
    let text = String::from_utf8_lossy(&raw);
    let total = text.len();

    // Mode 1: search all byte-offset matches with ±160 B context windows
    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        let re = regex::Regex::new(q).map_err(|e| format!("invalid regex `{q}`: {e}"))?;
        let mut hits = Vec::new();
        for m in re.find_iter(&text) {
            let start = text.floor_char_boundary(m.start().saturating_sub(160));
            let end = text.ceil_char_boundary((m.end() + 160).min(total));
            let snippet = text[start..end].replace(['\n', '\r'], " ");
            hits.push(format!("@ offset {} (0x{:x}): …{}…", m.start(), m.start(), snippet));
            if hits.len() >= 15 {
                break;
            }
        }
        if hits.is_empty() {
            return Ok(format!("No matches for `{q}` in {} ({total} bytes).", path.display()));
        }
        return Ok(format!(
            "Found {} match(es) for `{q}` in {} ({total} bytes, showing up to 15):\n{}\n\nTip: call `reverse(action=\"slice_text\", path=..., offset=<offset>, length=4000)` to inspect and beautify around any match.",
            hits.len(),
            path.display(),
            hits.join("\n")
        ));
    }

    // Mode 2: byte-offset window with optional lightweight JS beautifier
    let start = (offset as usize).min(total);
    let start = text.floor_char_boundary(start);
    let want = length.clamp(64, MAX_SLICE_LEN);
    let end = text.ceil_char_boundary((start + want).min(total));
    let slice = &text[start..end];

    let is_js = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs" | "json"));
    let lines = slice.lines().count().max(1);
    let auto_fmt = is_js && (slice.len() / lines > 240);
    let formatted = if format_js.unwrap_or(auto_fmt) {
        beautify_js_window(slice)
    } else {
        slice.to_string()
    };

    Ok(format!(
        "File: {} ({total} bytes)\nWindow: bytes [{}..{}] (0x{:x}..0x{:x}){}\n\n{formatted}",
        path.display(),
        start,
        end,
        start,
        end,
        if format_js.unwrap_or(auto_fmt) { " [beautified]" } else { "" }
    ))
}

/// Lightweight, string/comment-aware JS/JSON formatter for a small slice window.
fn beautify_js_window(src: &str) -> String {
    let mut out = String::with_capacity(src.len() + src.len() / 4);
    let mut indent: usize = 0;
    let mut in_str: Option<char> = None;
    let mut esc = false;
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == q {
                in_str = None;
            }
            continue;
        }
        match c {
            '"' | '\'' | '`' => {
                in_str = Some(c);
                out.push(c);
            }
            '{' => {
                out.push('{');
                indent = (indent + 1).min(12);
                out.push('\n');
                for _ in 0..indent {
                    out.push_str("  ");
                }
            }
            '}' => {
                indent = indent.saturating_sub(1);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                for _ in 0..indent {
                    out.push_str("  ");
                }
                out.push('}');
                if chars.peek().is_some_and(|&n| !matches!(n, ';' | ',' | ')' | ']' | '}')) {
                    out.push('\n');
                    for _ in 0..indent {
                        out.push_str("  ");
                    }
                }
            }
            ';' => {
                out.push(';');
                out.push('\n');
                for _ in 0..indent {
                    out.push_str("  ");
                }
            }
            '\n' | '\r' => {
                if !out.ends_with('\n') {
                    out.push('\n');
                    for _ in 0..indent {
                        out.push_str("  ");
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Binary file inspection: `hex`, `strings`, or `entropy`.
pub fn inspect_bin(
    cwd: &Path,
    rel_path: &str,
    offset: u64,
    length: usize,
    mode: &str,
    min_len: usize,
    query: Option<&str>,
) -> Result<String, String> {
    let path = crate::fs_tools::resolve(cwd, rel_path);
    let meta = std::fs::metadata(&path).map_err(|e| format!("Cannot access {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Not a file: {}", path.display()));
    }
    let total = meta.len();
    match mode.trim().to_ascii_lowercase().as_str() {
        "hex" => {
            if offset >= total {
                return Err(format!("offset 0x{offset:x} >= file size {total}"));
            }
            let want = length.clamp(16, MAX_HEX_LEN);
            let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
            f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; want.min((total - offset) as usize)];
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            buf.truncate(n);
            let mut lines = vec![format!(
                "Hex dump: {} ({total} bytes) @ 0x{offset:08x}..0x{:08x}",
                path.display(),
                offset + n as u64
            )];
            for (row, chunk) in buf.chunks(16).enumerate() {
                let addr = offset + (row * 16) as u64;
                let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
                let ascii: String = chunk
                    .iter()
                    .map(|&b| if (0x20..=0x7e).contains(&b) { b as char } else { '.' })
                    .collect();
                lines.push(format!("{addr:08x}  {:<47}  |{ascii}|", hex.join(" ")));
            }
            Ok(lines.join("\n"))
        }
        "strings" => {
            if total > MAX_BIN_SCAN_BYTES {
                return Err(format!("File too large for in-process string scan ({total} B > {MAX_BIN_SCAN_BYTES} B)"));
            }
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            let min_l = min_len.clamp(4, 64);
            let filter = query.map(|q| q.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
            let mut hits = Vec::new();
            let mut i = 0usize;
            while i < bytes.len() {
                if bytes[i].is_ascii_graphic() || bytes[i] == b' ' {
                    let start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_graphic() || bytes[i] == b' ') {
                        i += 1;
                    }
                    if i - start >= min_l {
                        let s = String::from_utf8_lossy(&bytes[start..i]);
                        let ok = filter
                            .as_ref()
                            .is_none_or(|f| s.to_ascii_lowercase().contains(f));
                        if ok {
                            let clipped: String = s.chars().take(160).collect();
                            hits.push(format!("0x{start:08x}: {clipped}"));
                            if hits.len() >= 80 {
                                break;
                            }
                        }
                    }
                } else {
                    i += 1;
                }
            }
            if hits.is_empty() {
                return Ok(format!("No ASCII strings (min_len={min_l}) matched in {}.", path.display()));
            }
            Ok(format!(
                "Strings in {} (min_len={min_l}, showing {}):\n{}",
                path.display(),
                hits.len(),
                hits.join("\n")
            ))
        }
        "entropy" => {
            if total == 0 {
                return Ok("Empty file (entropy 0.00).".into());
            }
            if total > MAX_BIN_SCAN_BYTES {
                return Err(format!("File too large for entropy map ({total} B > {MAX_BIN_SCAN_BYTES} B)"));
            }
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            let overall = shannon_entropy(&bytes);
            let blocks = 32usize.min(bytes.len().div_ceil(4096).max(1));
            let chunk_size = bytes.len().div_ceil(blocks);
            let mut lines = vec![format!(
                "Entropy map: {} ({total} bytes, overall {overall:.2}/8.00)",
                path.display()
            )];
            for (idx, chunk) in bytes.chunks(chunk_size).enumerate() {
                let start = idx * chunk_size;
                let end = start + chunk.len();
                let e = shannon_entropy(chunk);
                let bars = ((e / 8.0) * 16.0).round() as usize;
                let bar = format!("{}{}", "#".repeat(bars), ".".repeat(16usize.saturating_sub(bars)));
                let tag = if e >= 7.2 {
                    "  <-- HIGH (packed/encrypted?)"
                } else if e <= 2.5 {
                    "  (sparse)"
                } else {
                    ""
                };
                lines.push(format!("  0x{start:08x}..0x{end:08x}  [{bar}]  {e:.2}{tag}"));
            }
            Ok(lines.join("\n"))
        }
        other => Err(format!("unknown inspect_bin mode `{other}`; expected hex | strings | entropy")),
    }
}

/// Group HAR traffic into business API endpoints, filtering static assets and
/// redacting header/cookie values (showing only header names & lengths).
pub fn triage_har(cwd: &Path, rel_path: &str, host_filter: Option<&str>, query: Option<&str>) -> Result<String, String> {
    let path = crate::fs_tools::resolve(cwd, rel_path);
    let meta = std::fs::metadata(&path).map_err(|e| format!("Cannot access {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Not a file: {}", path.display()));
    }
    if meta.len() > MAX_HAR_BYTES {
        return Err(format!("HAR too large ({} B > {MAX_HAR_BYTES} B cap)", meta.len()));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("Cannot read HAR: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("Invalid HAR JSON: {e}"))?;
    let Some(entries) = v.pointer("/log/entries").and_then(Value::as_array) else {
        return Err("HAR missing `/log/entries` array".into());
    };

    #[derive(Default)]
    struct Group {
        count: usize,
        statuses: BTreeSet<i64>,
        mimes: BTreeSet<String>,
        auth_headers: BTreeSet<String>,
        query_keys: BTreeSet<String>,
        total_resp_bytes: u64,
    }

    let host_f = host_filter.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    let query_f = query.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    let mut groups: BTreeMap<(String, String, String), Group> = BTreeMap::new();
    let mut skipped_static = 0usize;

    for e in entries {
        let method = e.pointer("/request/method").and_then(Value::as_str).unwrap_or("GET").to_string();
        let url = e.pointer("/request/url").and_then(Value::as_str).unwrap_or("");
        let (host, norm_path, qkeys) = parse_url_parts(url);
        if is_static_path(&norm_path) {
            skipped_static += 1;
            continue;
        }
        if let Some(ref hf) = host_f {
            if !host.to_ascii_lowercase().contains(hf) {
                continue;
            }
        }
        if let Some(ref qf) = query_f {
            if !url.to_ascii_lowercase().contains(qf) {
                continue;
            }
        }
        let g = groups.entry((method, host, norm_path)).or_default();
        g.count += 1;
        if let Some(st) = e.pointer("/response/status").and_then(Value::as_i64) {
            g.statuses.insert(st);
        }
        if let Some(mime) = e.pointer("/response/content/mimeType").and_then(Value::as_str) {
            let short = mime.split(';').next().unwrap_or(mime).trim();
            if !short.is_empty() {
                g.mimes.insert(short.to_string());
            }
        }
        if let Some(sz) = e.pointer("/response/content/size").and_then(Value::as_i64) {
            if sz > 0 {
                g.total_resp_bytes += sz as u64;
            }
        }
        for k in qkeys {
            g.query_keys.insert(k);
        }
        if let Some(hdrs) = e.pointer("/request/headers").and_then(Value::as_array) {
            for h in hdrs {
                let name = h.get("name").and_then(Value::as_str).unwrap_or("");
                let val = h.get("value").and_then(Value::as_str).unwrap_or("");
                let low = name.to_ascii_lowercase();
                if low == "authorization"
                    || low == "cookie"
                    || low.contains("sign")
                    || low.contains("token")
                    || low.contains("nonce")
                    || low.contains("csrf")
                    || low.starts_with("x-")
                {
                    // Redact actual value; report only header name + byte length!
                    g.auth_headers.insert(format!("{name}({}B)", val.len()));
                }
            }
        }
    }

    if groups.is_empty() {
        return Ok(format!(
            "No business API endpoints matched in {} ({} total entries, {} static skipped).",
            path.display(),
            entries.len(),
            skipped_static
        ));
    }

    let mut lines = vec![format!(
        "HAR triage: {} ({} total entries, {} static skipped, {} unique API endpoints; header values redacted)",
        path.display(),
        entries.len(),
        skipped_static,
        groups.len()
    )];
    for ((method, host, p), g) in groups.iter().take(40) {
        let sts: Vec<String> = g.statuses.iter().map(ToString::to_string).collect();
        let mimes: Vec<&str> = g.mimes.iter().map(String::as_str).collect();
        let avg = g.total_resp_bytes / g.count.max(1) as u64;
        lines.push(format!(
            "- {method} https://{host}{p}  ×{}  status=[{}]  mime=[{}]  avg={}B",
            g.count,
            sts.join(","),
            mimes.join(","),
            avg
        ));
        if !g.query_keys.is_empty() {
            let ks: Vec<&str> = g.query_keys.iter().take(10).map(String::as_str).collect();
            lines.push(format!("    query keys: {}", ks.join(", ")));
        }
        if !g.auth_headers.is_empty() {
            let hs: Vec<&str> = g.auth_headers.iter().take(10).map(String::as_str).collect();
            lines.push(format!("    interesting headers: {}", hs.join(", ")));
        }
    }
    if groups.len() > 40 {
        lines.push(format!("… ({} more endpoints; filter with `host` or `query`)", groups.len() - 40));
    }
    Ok(lines.join("\n"))
}

fn parse_url_parts(url: &str) -> (String, String, Vec<String>) {
    let without_scheme = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url);
    let (host_port, rest) = match without_scheme.find('/') {
        Some(i) => (&without_scheme[..i], &without_scheme[i..]),
        None => (without_scheme, "/"),
    };
    let (raw_path, qs) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let norm_path = raw_path
        .split('/')
        .map(|seg| {
            if !seg.is_empty() && seg.len() >= 4 && seg.chars().all(|c| c.is_ascii_digit()) {
                ":id"
            } else if seg.len() >= 24 && seg.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                ":uuid"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    let qkeys: Vec<String> = qs
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter_map(|pair| pair.split('=').next())
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect();
    (host_port.to_string(), norm_path, qkeys)
}

fn is_static_path(p: &str) -> bool {
    let low = p.to_ascii_lowercase();
    [
        ".js", ".css", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".woff", ".woff2",
        ".ttf", ".eot", ".map", ".mp4", ".webm",
    ]
    .iter()
    .any(|ext| low.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_classifies_elf_high_entropy_and_macos_electron_bundle() {
        let dir = tempfile::tempdir().unwrap();
        // Fake ELF64 aarch64 header + pseudo-random high-entropy body
        let mut elf = vec![0u8; 4096];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little-endian
        elf[18..20].copy_from_slice(&0xB7u16.to_le_bytes()); // aarch64
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for b in &mut elf[64..] {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xff) as u8;
        }
        std::fs::write(dir.path().join("libguard.so"), &elf).unwrap();
        let rep = probe(dir.path(), Some("libguard.so"), &[("ida-pro".into(), false)]).unwrap();
        assert!(rep.contains("ELF64 (aarch64/arm64)"), "{rep}");
        assert!(rep.contains("HIGH ENTROPY"), "{rep}");
        assert!(rep.contains("ida-pro: available (off"), "{rep}");

        // Fake macOS Electron .app
        let app = dir.path().join("Demo.app");
        std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        std::fs::write(app.join("Contents/Resources/app.asar"), b"asar").unwrap();
        let app_rep = probe(dir.path(), Some("Demo.app"), &[]).unwrap();
        assert!(app_rep.contains("Electron"), "{app_rep}");
    }

    #[test]
    fn slice_text_searches_and_beautifies_minified_js() {
        let dir = tempfile::tempdir().unwrap();
        let big = format!(
            "{}function signRequest(a,b){{const k=\"secret\";return a+b;}}{}",
            "var x=1;".repeat(2000),
            "var y=2;".repeat(2000)
        );
        std::fs::write(dir.path().join("bundle.js"), &big).unwrap();
        let found = slice_text(dir.path(), "bundle.js", 0, 2000, Some("signRequest"), None).unwrap();
        assert!(found.contains("@ offset 16009"), "{found}");
        let win = slice_text(dir.path(), "bundle.js", 16000, 120, None, Some(true)).unwrap();
        assert!(win.contains("function signRequest") && win.contains("[beautified]"), "{win}");
        assert!(win.lines().count() > 3, "should split minified statements across lines: {win}");
    }

    #[test]
    fn inspect_bin_dumps_hex_strings_and_entropy() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = vec![0u8; 64];
        data[16..34].copy_from_slice(b"https://api.test/v");
        std::fs::write(dir.path().join("sample.bin"), &data).unwrap();
        let h = inspect_bin(dir.path(), "sample.bin", 16, 32, "hex", 6, None).unwrap();
        assert!(h.contains("00000010") && h.contains("https://api.test"), "{h}");
        let s = inspect_bin(dir.path(), "sample.bin", 0, 0, "strings", 6, Some("api.test")).unwrap();
        assert!(s.contains("0x00000010: https://api.test/v"), "{s}");
        let e = inspect_bin(dir.path(), "sample.bin", 0, 0, "entropy", 6, None).unwrap();
        assert!(e.contains("Entropy map:"), "{e}");
    }

    #[test]
    fn triage_har_filters_static_groups_apis_and_redacts_headers() {
        let dir = tempfile::tempdir().unwrap();
        let har = serde_json::json!({
            "log": {
                "entries": [
                    {
                        "request": {"method": "GET", "url": "https://cdn.test/app.png", "headers": []},
                        "response": {"status": 200, "content": {"size": 1024, "mimeType": "image/png"}}
                    },
                    {
                        "request": {
                            "method": "POST",
                            "url": "https://api.test/v1/items/12345?cursor=abc",
                            "headers": [
                                {"name": "Authorization", "value": "Bearer super_secret_token_value"},
                                {"name": "X-Sign", "value": "deadbeef1234"}
                            ]
                        },
                        "response": {"status": 200, "content": {"size": 512, "mimeType": "application/json; charset=utf-8"}}
                    }
                ]
            }
        });
        std::fs::write(dir.path().join("cap.har"), serde_json::to_string(&har).unwrap()).unwrap();
        let out = triage_har(dir.path(), "cap.har", None, None).unwrap();
        assert!(out.contains("POST https://api.test/v1/items/:id"), "{out}");
        assert!(out.contains("1 static skipped"), "{out}");
        assert!(out.contains("Authorization(31B)") && out.contains("X-Sign(12B)"), "{out}");
        assert!(!out.contains("super_secret_token_value"), "must never leak raw header values: {out}");
    }

    #[test]
    fn probe_flags_missing_web_reverse_mcps_for_web_targets() {
        let dir = tempfile::tempdir().unwrap();
        let miss = probe(dir.path(), Some("https://app.example.com/login"), &[]).unwrap();
        assert!(miss.contains("MISSING [chrome-devtools, js-reverse]"), "{miss}");
        assert!(miss.contains("/reverse setup web"), "{miss}");

        let ok = probe(
            dir.path(),
            Some("https://app.example.com/login"),
            &[("chrome-devtools".into(), false), ("js-reverse".into(), true)],
        )
        .unwrap();
        assert!(ok.contains("chrome-devtools & js-reverse are configured"), "{ok}");
    }
}
