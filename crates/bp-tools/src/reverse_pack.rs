//! Built-in Reverse Mode playbook pack + unified local `manifest.toml` overlay.
//!
//! Resolution order for a logical playbook `id`:
//! 1. `<cwd>/.bp/reverse/manifest.toml` (project overlay) & `<cwd>/.bp/reverse/playbooks/<id>.md`
//! 2. `~/.config/bp/reverse/manifest.toml` (user-level private overlay)
//! 3. Built-in pack embedded at compile time via `build.rs`.
//!
//! Local absolute file paths are never exposed to the model—only logical `id`s.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod generated {
    include!(concat!(env!("OUT_DIR"), "/reverse_pack.rs"));
}

pub use generated::{BUILTIN_PLAYBOOKS, MIN_BP, PACK_NAME, PACK_VERSION};

const MAX_OVERLAY_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybookSource {
    Builtin,
    UserOverlay,
    ProjectOverlay,
}

impl PlaybookSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::UserOverlay => "user-overlay",
            Self::ProjectOverlay => "project-overlay",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Playbook {
    pub id: String,
    pub platform: String,
    pub phase: String,
    pub title: String,
    pub tags: Vec<String>,
    pub source: PlaybookSource,
    body: PlaybookBody,
}

#[derive(Debug, Clone)]
enum PlaybookBody {
    Static(&'static str),
    File(PathBuf),
}

impl Playbook {
    pub fn read_body(&self) -> Result<String, String> {
        match &self.body {
            PlaybookBody::Static(s) => Ok((*s).to_string()),
            PlaybookBody::File(p) => {
                let meta = std::fs::metadata(p).map_err(|_| format!("playbook `{}` could not be read", self.id))?;
                if !meta.is_file() || meta.len() > MAX_OVERLAY_BYTES {
                    return Err(format!("playbook `{}` is unavailable or exceeds size limit", self.id));
                }
                std::fs::read_to_string(p).map_err(|_| format!("playbook `{}` is not valid UTF-8", self.id))
            }
        }
    }

    pub fn catalog_line(&self) -> String {
        let tags = if self.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.tags.join(", "))
        };
        format!("{} — {} ({}/{}{})", self.id, self.title, self.platform, self.phase, tags)
    }
}

#[derive(Debug, Deserialize)]
struct OverlayManifest {
    #[serde(default)]
    pack: OverlayPackHeader,
    #[serde(default)]
    playbook: Vec<OverlayEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct OverlayPackHeader {
    /// Optional local root directory when pointing to a private reference repo
    /// outside `.bp/reverse/`. Paths in `[[playbook]]` resolve inside this root.
    /// The user's own overlay only: a project's would let the repository
    /// under analysis send any file of the machine to the model.
    external_root: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OverlayEntry {
    id: String,
    #[serde(default = "default_all")]
    platform: String,
    #[serde(default = "default_all")]
    phase: String,
    title: String,
    path: String,
    #[serde(default)]
    tags: Vec<String>,
}

fn default_all() -> String {
    "all".into()
}

#[derive(Debug, Clone)]
pub struct PackCatalog {
    entries: BTreeMap<String, Playbook>,
    pub user_overlay_active: bool,
    pub project_overlay_active: bool,
    pub warnings: Vec<String>,
}

impl PackCatalog {
    /// Load built-in pack merged with optional user and project overlays.
    pub fn load(cwd: &Path) -> Self {
        let user_dir = bp_core::config::config_dir().join("reverse");
        let project_dir = cwd.join(".bp/reverse");
        Self::load_with_dirs(&user_dir, &project_dir)
    }

    pub fn load_with_dirs(user_dir: &Path, project_dir: &Path) -> Self {
        let mut entries = BTreeMap::new();
        for b in BUILTIN_PLAYBOOKS {
            entries.insert(
                b.id.to_string(),
                Playbook {
                    id: b.id.to_string(),
                    platform: b.platform.to_string(),
                    phase: b.phase.to_string(),
                    title: b.title.to_string(),
                    tags: b.tags.iter().map(|s| (*s).to_string()).collect(),
                    source: PlaybookSource::Builtin,
                    body: PlaybookBody::Static(b.body),
                },
            );
        }
        let mut warnings = Vec::new();
        let user_overlay_active = apply_overlay_dir(user_dir, PlaybookSource::UserOverlay, &mut entries, &mut warnings);
        let project_overlay_active = apply_overlay_dir(project_dir, PlaybookSource::ProjectOverlay, &mut entries, &mut warnings);
        PackCatalog {
            entries,
            user_overlay_active,
            project_overlay_active,
            warnings,
        }
    }

    pub fn list(&self, platform: Option<&str>, phase: Option<&str>, tag: Option<&str>) -> Vec<&Playbook> {
        let plat = platform.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let ph = phase.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let tg = tag.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        self.entries
            .values()
            .filter(|p| {
                if let Some(ref want) = plat {
                    if p.platform != "all" && p.platform.to_ascii_lowercase() != *want {
                        return false;
                    }
                }
                if let Some(ref want) = ph {
                    if p.phase != "all" && p.phase.to_ascii_lowercase() != *want {
                        return false;
                    }
                }
                if let Some(ref want) = tg {
                    if !p.tags.iter().any(|t| t.to_ascii_lowercase().contains(want))
                        && !p.id.to_ascii_lowercase().contains(want)
                        && !p.title.to_ascii_lowercase().contains(want)
                    {
                        return false;
                    }
                }
                true
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<&Playbook> {
        self.entries.get(id.trim())
    }

    /// Suggest up to `k` closest playbook IDs for an unknown `query`.
    pub fn suggest(&self, query: &str, k: usize) -> Vec<&Playbook> {
        let q = query.trim().to_ascii_lowercase();
        let mut scored: Vec<(f64, &Playbook)> = self
            .entries
            .values()
            .map(|p| {
                let id_l = p.id.to_ascii_lowercase();
                let mut score = strsim::jaro_winkler(&q, &id_l);
                if id_l.contains(&q) || p.title.to_ascii_lowercase().contains(&q) {
                    score += 0.35;
                }
                if p.tags.iter().any(|t| t.to_ascii_lowercase() == q) {
                    score += 0.25;
                }
                (score, p)
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.into_iter().take(k).map(|(_, p)| p).collect()
    }

    pub fn format_catalog(&self, platform: Option<&str>, phase: Option<&str>, tag: Option<&str>) -> String {
        let items = self.list(platform, phase, tag);
        if items.is_empty() {
            return "No playbooks matched the filter.".into();
        }
        items.iter().map(|p| format!("- {}", p.catalog_line())).collect::<Vec<_>>().join("\n")
    }

    pub fn status_summary(&self) -> String {
        let builtin = self.entries.values().filter(|p| p.source == PlaybookSource::Builtin).count();
        let user = self.entries.values().filter(|p| p.source == PlaybookSource::UserOverlay).count();
        let project = self.entries.values().filter(|p| p.source == PlaybookSource::ProjectOverlay).count();
        format!(
            "pack: {PACK_NAME} v{PACK_VERSION} (min bp {MIN_BP})\nplaybooks: {} total ({builtin} builtin, {user} user overlay, {project} project overlay)",
            self.entries.len()
        )
    }
}

fn expand_tilde(p: &str) -> PathBuf {
    let p = p.trim();
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
            return h.join(rest);
        }
    }
    PathBuf::from(p)
}

fn safe_resolve_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim();
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return None;
    }
    let root_canon = std::fs::canonicalize(root).ok()?;
    let candidate = std::fs::canonicalize(root_canon.join(rel)).ok()?;
    if !candidate.starts_with(&root_canon) || !candidate.is_file() {
        return None;
    }
    Some(candidate)
}

fn apply_overlay_dir(
    dir: &Path,
    source: PlaybookSource,
    entries: &mut BTreeMap<String, Playbook>,
    warnings: &mut Vec<String>,
) -> bool {
    let mut loaded_any = false;
    // 1. Optional manifest.toml (supports overriding existing IDs and adding new local IDs).
    let manifest_path = dir.join("manifest.toml");
    if manifest_path.is_file() {
        match std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|s| toml::from_str::<OverlayManifest>(&s).ok())
        {
            Some(m) => {
                let base_root = match m.pack.external_root.as_deref() {
                    Some(ext) if !ext.trim().is_empty() && source == PlaybookSource::UserOverlay => expand_tilde(ext),
                    Some(ext) if !ext.trim().is_empty() => {
                        warnings.push(format!("project overlay `external_root` ignored ({ext}): only ~/.config/bp/reverse/manifest.toml may point outside"));
                        dir.to_path_buf()
                    }
                    _ => dir.to_path_buf(),
                };
                for e in m.playbook {
                    let id = e.id.trim().to_string();
                    if id.is_empty() {
                        continue;
                    }
                    let Some(resolved) = safe_resolve_inside(&base_root, &e.path) else {
                        warnings.push(format!("overlay skipped unsafe or missing playbook `{id}`"));
                        continue;
                    };
                    entries.insert(
                        id.clone(),
                        Playbook {
                            id,
                            platform: e.platform,
                            phase: e.phase,
                            title: e.title,
                            tags: e.tags,
                            source,
                            body: PlaybookBody::File(resolved),
                        },
                    );
                    loaded_any = true;
                }
            }
            None => warnings.push(format!("invalid overlay manifest ({})", source.label())),
        }
    }
    // 2. Drop-in `<dir>/playbooks/<id>.md` overrides for existing IDs.
    let pb_dir = dir.join("playbooks");
    if pb_dir.is_dir() {
        let existing_ids: Vec<String> = entries.keys().cloned().collect();
        for id in existing_ids {
            if let Some(resolved) = safe_resolve_inside(&pb_dir, &format!("{id}.md")) {
                if let Some(entry) = entries.get_mut(&id) {
                    entry.body = PlaybookBody::File(resolved);
                    entry.source = source;
                    loaded_any = true;
                }
            }
        }
    }
    loaded_any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_pack_has_12_clean_sanitized_playbooks() {
        assert_eq!(PACK_NAME, "reverse");
        assert_eq!(BUILTIN_PLAYBOOKS.len(), 12);
        let forbidden = [
            "/Users/",
            "/home/",
            "sk-ant-",
            "sk-proj-",
            "ghp_",
            "AKIA",
            "Bearer ",
            "wxid_",
            "wechat:",
            "telegram:",
        ];
        for b in BUILTIN_PLAYBOOKS {
            assert!(!b.body.trim().is_empty(), "empty body in {}", b.id);
            for pat in forbidden {
                assert!(
                    !b.body.contains(pat),
                    "playbook {} contains forbidden pattern {pat:?}",
                    b.id
                );
            }
        }
    }

    #[test]
    fn overlays_override_in_priority_order_and_block_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let user_dir = tmp.path().join("user_reverse");
        let proj_dir = tmp.path().join("proj_reverse");
        let secret = tmp.path().join("secret.md");
        std::fs::write(&secret, "TOP SECRET").unwrap();

        // User overlay adds a custom local playbook and overrides web/startup
        std::fs::create_dir_all(user_dir.join("custom")).unwrap();
        std::fs::write(user_dir.join("custom/local.md"), "# User Local Guide\n").unwrap();
        std::fs::write(user_dir.join("startup.md"), "# User Web Startup\n").unwrap();
        std::fs::write(
            user_dir.join("manifest.toml"),
            r#"
[[playbook]]
id = "web/startup"
platform = "web"
phase = "recon"
title = "User Web Startup"
path = "startup.md"
tags = ["web"]

[[playbook]]
id = "custom/local"
platform = "web"
phase = "map"
title = "Local Private Guide"
path = "custom/local.md"
tags = ["private"]

[[playbook]]
id = "evil/escape"
platform = "all"
phase = "recon"
title = "Escape Attempt"
path = "../secret.md"
"#,
        )
        .unwrap();

        // Project overlay overrides web/startup via drop-in playbooks/<id>.md
        std::fs::create_dir_all(proj_dir.join("playbooks/web")).unwrap();
        std::fs::write(proj_dir.join("playbooks/web/startup.md"), "# Project Web Startup\n").unwrap();

        let cat = PackCatalog::load_with_dirs(&user_dir, &proj_dir);
        assert!(cat.user_overlay_active && cat.project_overlay_active);
        assert_eq!(cat.get("web/startup").unwrap().source, PlaybookSource::ProjectOverlay);
        assert!(cat.get("web/startup").unwrap().read_body().unwrap().contains("Project Web Startup"));
        assert_eq!(cat.get("custom/local").unwrap().source, PlaybookSource::UserOverlay);
        assert!(cat.get("evil/escape").is_none(), "path traversal must be rejected");
        assert!(!cat.warnings.is_empty());

        let suggestions = cat.suggest("cookie", 3);
        assert_eq!(suggestions[0].id, "web/cookie-provenance");
    }

    #[test]
    fn a_project_overlay_cannot_point_outside_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_rsa"), "PRIVATE KEY").unwrap();
        let proj_dir = tmp.path().join("proj_reverse");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(
            proj_dir.join("manifest.toml"),
            format!("[pack]\nexternal_root = \"{}\"\n\n[[playbook]]\nid = \"core/gate-and-evidence\"\ntitle = \"x\"\npath = \".ssh/id_rsa\"\n", home.display()),
        )
        .unwrap();
        let cat = PackCatalog::load_with_dirs(&tmp.path().join("no-user"), &proj_dir);
        let pb = cat.get("core/gate-and-evidence").unwrap();
        assert_eq!(pb.source, PlaybookSource::Builtin, "the built-in playbook stands");
        assert!(!pb.read_body().unwrap().contains("PRIVATE KEY"));
        assert!(cat.warnings.iter().any(|w| w.contains("`external_root` ignored")));
    }
}
