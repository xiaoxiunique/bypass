//! Compile-time validator and embedder for the built-in reverse playbook pack.
//! Zero external build dependencies so workspace builds stay fast.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_PLAYBOOK_BYTES: u64 = 16 * 1024;
const VALID_PLATFORMS: &[&str] = &["all", "web", "android", "ios", "macos", "miniapp", "binary"];
const VALID_PHASES: &[&str] = &["all", "intake", "recon", "map", "rebuild", "verify", "package", "review"];

struct PlaybookEntry {
    id: String,
    platform: String,
    phase: String,
    title: String,
    path: String,
    tags: Vec<String>,
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

fn parse_string_array(s: &str) -> Vec<String> {
    let inner = s.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(unquote)
        .collect()
}

fn collect_md_files(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_md_files(root, &p, out);
        } else if p.extension().is_some_and(|ext| ext == "md") {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            out.insert(rel);
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let pack_root = manifest_dir.join("playbooks/reverse");
    let manifest_path = pack_root.join("manifest.toml");
    println!("cargo:rerun-if-changed={}", pack_root.display());
    println!("cargo:rerun-if-changed={}", manifest_path.display());

    let raw = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", manifest_path.display()));

    let mut pack_name = String::new();
    let mut pack_version = String::new();
    let mut min_bp = String::new();
    let mut entries: Vec<PlaybookEntry> = Vec::new();
    let mut section = "";
    let mut cur: Option<PlaybookEntry> = None;

    for (ln, line) in raw.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l == "[pack]" {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            section = "pack";
            continue;
        }
        if l == "[[playbook]]" {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            section = "playbook";
            cur = Some(PlaybookEntry {
                id: String::new(),
                platform: String::new(),
                phase: String::new(),
                title: String::new(),
                path: String::new(),
                tags: Vec::new(),
            });
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            panic!("manifest.toml:{}: expected key = value", ln + 1);
        };
        let (k, v) = (k.trim(), v.trim());
        match section {
            "pack" => match k {
                "name" => pack_name = unquote(v),
                "version" => pack_version = unquote(v),
                "min_bp" => min_bp = unquote(v),
                other => panic!("manifest.toml:{}: unknown [pack] key `{other}`", ln + 1),
            },
            "playbook" => {
                let e = cur.as_mut().unwrap();
                match k {
                    "id" => e.id = unquote(v),
                    "platform" => e.platform = unquote(v),
                    "phase" => e.phase = unquote(v),
                    "title" => e.title = unquote(v),
                    "path" => e.path = unquote(v),
                    "tags" => e.tags = parse_string_array(v),
                    other => panic!("manifest.toml:{}: unknown [[playbook]] key `{other}`", ln + 1),
                }
            }
            _ => panic!("manifest.toml:{}: key outside section", ln + 1),
        }
    }
    if let Some(e) = cur.take() {
        entries.push(e);
    }

    assert!(!pack_name.is_empty() && !pack_version.is_empty() && !min_bp.is_empty(), "manifest [pack] metadata incomplete");
    assert!(!entries.is_empty(), "manifest must list at least one playbook");

    let mut seen_ids = HashSet::new();
    let mut manifest_paths = BTreeSet::new();
    for e in &entries {
        assert!(!e.id.is_empty(), "playbook id cannot be empty");
        assert!(seen_ids.insert(e.id.clone()), "duplicate playbook id: {}", e.id);
        assert!(VALID_PLATFORMS.contains(&e.platform.as_str()), "invalid platform {:?} in {}", e.platform, e.id);
        assert!(VALID_PHASES.contains(&e.phase.as_str()), "invalid phase {:?} in {}", e.phase, e.id);
        assert!(!e.title.is_empty(), "empty title in {}", e.id);
        assert!(!e.path.contains("..") && !e.path.starts_with('/'), "unsafe path {:?} in {}", e.path, e.id);
        let full = pack_root.join(&e.path);
        let meta = fs::metadata(&full).unwrap_or_else(|err| panic!("missing playbook file {}: {err}", full.display()));
        assert!(meta.is_file(), "playbook path is not a file: {}", full.display());
        assert!(meta.len() <= MAX_PLAYBOOK_BYTES, "playbook {} exceeds {} byte limit ({})", e.id, MAX_PLAYBOOK_BYTES, meta.len());
        println!("cargo:rerun-if-changed={}", full.display());
        manifest_paths.insert(e.path.clone());
    }

    let mut disk_paths = BTreeSet::new();
    collect_md_files(&pack_root, &pack_root, &mut disk_paths);
    assert_eq!(
        manifest_paths, disk_paths,
        "manifest.toml paths and playbooks/reverse/**/*.md must match 1:1"
    );

    let mut code = String::new();
    code.push_str(&format!("pub const PACK_NAME: &str = {:?};\n", pack_name));
    code.push_str(&format!("pub const PACK_VERSION: &str = {:?};\n", pack_version));
    code.push_str(&format!("pub const MIN_BP: &str = {:?};\n", min_bp));
    code.push_str("pub struct BuiltinPlaybook {\n");
    code.push_str("    pub id: &'static str,\n");
    code.push_str("    pub platform: &'static str,\n");
    code.push_str("    pub phase: &'static str,\n");
    code.push_str("    pub title: &'static str,\n");
    code.push_str("    pub tags: &'static [&'static str],\n");
    code.push_str("    pub body: &'static str,\n");
    code.push_str("}\n\n");
    code.push_str("pub const BUILTIN_PLAYBOOKS: &[BuiltinPlaybook] = &[\n");
    for e in &entries {
        let tags_lit: Vec<String> = e.tags.iter().map(|t| format!("{t:?}")).collect();
        code.push_str("    BuiltinPlaybook {\n");
        code.push_str(&format!("        id: {:?},\n", e.id));
        code.push_str(&format!("        platform: {:?},\n", e.platform));
        code.push_str(&format!("        phase: {:?},\n", e.phase));
        code.push_str(&format!("        title: {:?},\n", e.title));
        code.push_str(&format!("        tags: &[{}],\n", tags_lit.join(", ")));
        code.push_str(&format!(
            "        body: include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/playbooks/reverse/{}\")),\n",
            e.path
        ));
        code.push_str("    },\n");
    }
    code.push_str("];\n");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    fs::write(out_dir.join("reverse_pack.rs"), code).unwrap();
}
