//! `/features`: the agent indexes the project's features into
//! `.bp/features.md`, one section per feature under a stable id; `#id` in a
//! message then sends that feature's entry along, so a change can be pointed
//! at a feature by name rather than by files.

use std::path::Path;

/// Where the index lives, under the project root.
pub const INDEX: &str = ".bp/features.md";

/// Marks a feature entry appended to a message (the view shows a line for it).
pub const FEATURE_MARK: &str = "\n\n<feature ";

const FORMAT: &str = "One section per feature or subsystem a person would ask to change — not one per file or function. Group the small ones; a typical repository has 15 to 60. Each section exactly in this form:

## <id>
<one line: what it does, as its user sees it>
- files: <paths from the repository root, comma-separated, the main ones first>
- entry: <the functions or types where it starts, each as `name` (path:line)>
- tests: <where its tests are, or none>
- notes: <what is surprising: invariants, coupling to other features> (leave the line out when there is nothing)

The id is short kebab-case English (side-chat, file-picker), unique, and stable. Write the one-liners in the language of the existing docs. Find things out by reading the code, not guessing, and check that every path and path:line you write is right.";

const FEATURES_PROMPT: &str = "Build an index of this repository's features at .bp/features.md, so the user can point at a feature by name (`#id` in a message) and you know where it lives.";

const UPDATE_PROMPT: &str = "Update the index of this repository's features at .bp/features.md: the code changed since it was written. Change only what these changes call for — fix what moved, add what is new, drop what is gone — and leave every other section as it is. Keep the ids (the user types them).";

/// `text` as sent: `/features [notes]` becomes the index request — an update
/// of what changed when there is an index already, the whole of it with
/// `/features all` or when there is none. `/features check` is not a message.
pub fn expand(cwd: &Path, text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("/features")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) || rest.trim() == "check" {
        return None;
    }
    let (all, notes) = match rest.trim().strip_prefix("all") {
        Some(n) if n.is_empty() || n.starts_with(char::is_whitespace) => (true, n.trim()),
        _ => (false, rest.trim()),
    };
    let extra = if notes.is_empty() {
        String::new()
    } else {
        format!("\n\nThe user adds: {notes}")
    };
    let stamp = match head(cwd) {
        Some(h) => format!(" Put `<!-- indexed: {h} -->` on the line after `# Features` (it records what the index describes)."),
        None => String::new(),
    };
    let existing = std::fs::read_to_string(cwd.join(INDEX))
        .ok()
        .filter(|t| !t.trim().is_empty());
    let body = match existing {
        Some(text) if !all => {
            let r = report(cwd, &text, String::new());
            format!("{UPDATE_PROMPT}\n\nWhat changed, {}:\n{}\n\n{FORMAT}\n\nStart the file with `# Features` and put nothing else outside the sections.{stamp} End by saying which sections you changed, added or dropped.", r.since, r.lines().join("\n"))
        }
        _ => format!("{FEATURES_PROMPT} If the file exists, rewrite it: keep the ids that still apply.\n\n{FORMAT}\n\nStart the file with `# Features` and put nothing else outside the sections.{stamp} End by saying how many features you listed and what you left out."),
    };
    Some(format!(
        "<command-name>/features</command-name>\n{body}{extra}"
    ))
}

/// A notice instead of a request: `/features` with nothing to update.
pub fn up_to_date(cwd: &Path, text: &str) -> Option<String> {
    (text.trim() == "/features").then_some(())?;
    let index = std::fs::read_to_string(cwd.join(INDEX)).ok()?;
    let r = report(cwd, &index, String::new());
    r.lines().is_empty().then(|| {
        format!(
            "The feature index is up to date ({}): nothing to update. `/features all` rewrites it.",
            r.since
        )
    })
}

/// One section of the index.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Feature {
    /// As typed after `#`: the project's directory first when the index is
    /// one of a project below (`bypass/side-chat`).
    pub id: String,
    /// Its one-line description.
    pub about: String,
    /// The section as written, heading left out.
    pub body: String,
    /// Paths on its `files:` line that no longer exist.
    pub missing: Vec<String>,
    /// Where its paths start: "" for the working directory, else the
    /// project's directory (relative below it, absolute above it).
    pub root: String,
    /// Its `files:` line.
    pub files: Vec<String>,
    /// Of those, the ones changed since the index was written.
    pub changed: Vec<String>,
    /// `entry:` items whose path:line no longer holds their name.
    pub moved: Vec<String>,
}

impl Feature {
    /// What has changed under it since the index was written, in a line;
    /// `None` while the entry still holds.
    pub fn drift(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.changed.is_empty() {
            parts.push(format!("changed {}", self.changed.join(", ")));
        }
        if !self.missing.is_empty() {
            parts.push(format!("gone {}", self.missing.join(", ")));
        }
        if !self.moved.is_empty() {
            parts.push(format!("moved {}", self.moved.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The same, short, for the `#` menu.
    pub fn drift_label(&self) -> Option<String> {
        if !self.missing.is_empty() {
            Some(format!("stale, gone: {}", self.missing.join(", ")))
        } else if !self.moved.is_empty() {
            Some(format!("entry moved: {}", self.moved.join(", ")))
        } else if !self.changed.is_empty() {
            Some(format!(
                "changed: {} file{}",
                self.changed.len(),
                if self.changed.len() == 1 { "" } else { "s" }
            ))
        } else {
            None
        }
    }
}

/// One index checked against the code: its features, each with what changed
/// under it, and the new source files no feature lists.
pub struct Report {
    /// Where the index is, as shown ("" for the working directory's).
    pub root: String,
    /// "since commit 3f2a1c9", or "since the index was written".
    pub since: String,
    pub features: Vec<Feature>,
    pub unindexed: Vec<String>,
}

impl Report {
    /// What changed, a line each; none when the index still holds.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .features
            .iter()
            .filter_map(|f| f.drift().map(|d| format!("- {}: {d}", f.id)))
            .collect();
        if !self.unindexed.is_empty() {
            out.push(format!(
                "- new files no section lists: {}",
                self.unindexed.join(", ")
            ));
        }
        out
    }
}

/// The index at `dir` (its text `text`) against the code there.
fn report(dir: &Path, text: &str, root: String) -> Report {
    let mut features = parse(dir, text);
    let (since, changed, added) = changes(dir, text);
    let covers = |files: &[String], p: &str| {
        files.iter().any(|f| {
            let f = f.trim_end_matches('/');
            p == f || p.strip_prefix(f).is_some_and(|r| r.starts_with('/'))
        })
    };
    for f in &mut features {
        f.changed = changed
            .iter()
            .filter(|p| covers(&f.files, p))
            .cloned()
            .collect();
    }
    let unindexed = added
        .into_iter()
        .filter(|p| is_source(p) && !features.iter().any(|f| covers(&f.files, p)))
        .collect();
    Report {
        root,
        since,
        features,
        unindexed,
    }
}

/// A source file that could belong to a feature: not a test, doc or asset.
fn is_source(p: &str) -> bool {
    const EXT: &[&str] = &[
        "rs", "ts", "tsx", "js", "jsx", "mjs", "vue", "svelte", "swift", "m", "py", "go", "dart",
        "kt", "java", "c", "cc", "cpp", "h", "hpp", "rb", "php", "cs", "sh",
    ];
    let l = p.to_lowercase();
    let ext = l.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    EXT.contains(&ext) && !l.contains("test") && !l.contains(".spec.")
}

/// `git` in `dir`: its output when it succeeds.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The commit checked out at `dir`, short.
fn head(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The commit the index was written at, from its `<!-- indexed: … -->` line.
fn stamp(text: &str) -> Option<&str> {
    let rest = &text[text.find("<!-- indexed:")? + "<!-- indexed:".len()..];
    Some(rest[..rest.find("-->")?].trim()).filter(|s| !s.is_empty())
}

/// The files changed since the index was written, and of those the ones
/// that are new, relative to `dir`: by git from the commit it records,
/// else (no record, no git) by modification time against the index's own.
fn changes(dir: &Path, text: &str) -> (String, Vec<String>, Vec<String>) {
    let lines = |s: Option<String>| -> Vec<String> {
        s.unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != INDEX)
            .map(str::to_string)
            .collect()
    };
    if let Some(base) =
        stamp(text).filter(|b| git(dir, &["cat-file", "-e", &format!("{b}^{{commit}}")]).is_some())
    {
        let untracked = lines(git(dir, &["ls-files", "--others", "--exclude-standard"]));
        let mut changed = lines(git(dir, &["diff", "--name-only", "--relative", base]));
        let mut added = lines(git(
            dir,
            &["diff", "--name-only", "--relative", "--diff-filter=A", base],
        ));
        changed.extend(untracked.iter().cloned());
        added.extend(untracked);
        return (format!("since commit {base}"), changed, added);
    }
    let since = "since the index was written".to_string();
    let Some(written) = std::fs::metadata(dir.join(INDEX))
        .and_then(|m| m.modified())
        .ok()
    else {
        return (since, Vec::new(), Vec::new());
    };
    let newer: Vec<String> = ignore::WalkBuilder::new(dir)
        .filter_entry(|e| !SKIP.contains(&e.file_name().to_string_lossy().as_ref()))
        .build()
        .flatten()
        .filter(|e| {
            e.file_type().is_some_and(|t| t.is_file())
                && e.metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .is_some_and(|t| t > written)
        })
        .filter_map(|e| {
            e.path()
                .strip_prefix(dir)
                .ok()
                .map(|p| p.display().to_string())
        })
        .filter(|p| p != INDEX)
        .collect();
    (since, newer.clone(), newer)
}

/// Every index the working directory sees (as `load_all` finds them),
/// checked against the code.
pub fn check_all(cwd: &Path) -> Vec<Report> {
    indexes(cwd)
        .into_iter()
        .map(|(dir, root)| {
            let text = std::fs::read_to_string(dir.join(INDEX)).unwrap_or_default();
            report(&dir, &text, root)
        })
        .collect()
}

/// `/features check` as text: what changed under each index.
pub fn check_text(cwd: &Path) -> String {
    let reports = check_all(cwd);
    if reports.is_empty() {
        return "No feature index here or in the projects below. `/features` writes one.".into();
    }
    let mut out = Vec::new();
    for r in &reports {
        let at = if r.root.is_empty() {
            INDEX.to_string()
        } else {
            format!("{}/{INDEX}", r.root)
        };
        let lines = r.lines();
        if lines.is_empty() {
            out.push(format!(
                "{at}: up to date ({}), {} features",
                r.since,
                r.features.len()
            ));
        } else {
            out.push(format!(
                "{at}: {} of {} features changed {}",
                r.features.iter().filter(|f| f.drift().is_some()).count(),
                r.features.len(),
                r.since
            ));
            out.extend(lines.into_iter().map(|l| format!("  {l}")));
        }
    }
    out.push("`/features` updates what changed (run it in the project's folder).".into());
    out.join("\n")
}

/// How deep below the working directory other projects' indexes are looked
/// for: a workspace of repositories, or of a few groups of them.
const DEPTH: usize = 3;

/// Folders never searched for indexes: build output and dependencies.
const SKIP: &[&str] = &[
    "node_modules",
    "target",
    "build",
    "dist",
    "out",
    "vendor",
    "Vendor",
    "Pods",
    "DerivedData",
    "coverage",
    "__pycache__",
    "venv",
];

/// The features of the index that covers the working directory (its own, or
/// the nearest one above it), then those of every project below it, each
/// with what changed under it since its index was written.
pub fn load_all(cwd: &Path) -> Vec<Feature> {
    check_all(cwd)
        .into_iter()
        .flat_map(|r| {
            let prefix = if r.root.is_empty() || Path::new(&r.root).is_absolute() {
                String::new()
            } else {
                format!("{}/", r.root)
            };
            let root = r.root;
            r.features.into_iter().map(move |f| Feature {
                id: format!("{prefix}{}", f.id),
                root: root.clone(),
                ..f
            })
        })
        .collect()
}

/// The indexes the working directory sees: (folder, root as shown).
fn indexes(cwd: &Path) -> Vec<(std::path::PathBuf, String)> {
    let home = dirs::home_dir();
    let mut out = Vec::new();
    if let Some(dir) = cwd
        .ancestors()
        .take_while(|d| Some(*d) != home.as_deref())
        .find(|d| d.join(INDEX).is_file())
    {
        let root = if dir == cwd {
            String::new()
        } else {
            dir.display().to_string()
        };
        out.push((dir.to_path_buf(), root));
    }
    // Not from the home folder or `/`: that walk is all of the disk's projects.
    if Some(cwd) == home.as_deref() || cwd.parent().is_none() {
        return out;
    }
    // Ignore files are not followed: a workspace repository commonly ignores
    // the repositories inside it (`/apps/*`), and those are what is looked
    // for. Build and dependency folders are passed over by name instead.
    let mut below: Vec<_> = ignore::WalkBuilder::new(cwd)
        .max_depth(Some(DEPTH))
        .standard_filters(false)
        .hidden(true)
        .filter_entry(|e| {
            !e.file_type().is_some_and(|t| t.is_dir())
                || !SKIP.contains(&e.file_name().to_string_lossy().as_ref())
        })
        .build()
        .flatten()
        .filter(|e| {
            e.depth() > 0
                && e.file_type().is_some_and(|t| t.is_dir())
                && e.path().join(INDEX).is_file()
        })
        .filter_map(|e| {
            e.path()
                .strip_prefix(cwd)
                .ok()
                .map(|p| p.display().to_string())
        })
        .collect();
    below.sort();
    out.extend(below.into_iter().map(|rel| (cwd.join(&rel), rel)));
    out
}

/// The paths a list line names: comma-separated, backticks and `:line` off.
fn paths(line: &str) -> Vec<String> {
    line.split(',')
        .map(|p| p.trim().trim_matches('`'))
        .map(|p| p.split_once(':').map_or(p, |(p, _)| p))
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// `entry:` items, `name` (path:line), whose line no longer holds the name.
fn moved(dir: &Path, line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(a) = rest.find('`') {
        let Some(b) = rest[a + 1..].find('`') else {
            break;
        };
        let name = &rest[a + 1..a + 1 + b];
        rest = &rest[a + 2 + b..];
        let Some(loc) = rest
            .trim_start()
            .strip_prefix('(')
            .and_then(|r| r.split_once(')'))
            .map(|(l, _)| l)
        else {
            continue;
        };
        let Some((path, n)) = loc.rsplit_once(':') else {
            continue;
        };
        let Ok(n) = n.trim().parse::<usize>() else {
            continue;
        };
        let short = name.rsplit("::").next().unwrap_or(name);
        let holds = std::fs::read_to_string(dir.join(path.trim()))
            .ok()
            .and_then(|t| {
                t.lines()
                    .nth(n.saturating_sub(1))
                    .map(|l| l.contains(short))
            })
            .unwrap_or(false);
        if !holds {
            out.push(name.to_string());
        }
    }
    out
}

fn parse(cwd: &Path, text: &str) -> Vec<Feature> {
    let mut out: Vec<Feature> = Vec::new();
    for part in format!("\n{text}").split("\n## ").skip(1) {
        let (head, body) = part.split_once('\n').unwrap_or((part, ""));
        let id = head.trim().to_string();
        if id.is_empty() || id.contains(char::is_whitespace) || out.iter().any(|f| f.id == id) {
            continue;
        }
        let body = body.trim().to_string();
        let about = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("- "))
            .unwrap_or("")
            .to_string();
        let files = body
            .lines()
            .find_map(|l| l.trim().strip_prefix("- files:"))
            .map(paths)
            .unwrap_or_default();
        let missing = files
            .iter()
            .filter(|p| !cwd.join(p).exists())
            .cloned()
            .collect();
        let moved = body
            .lines()
            .find_map(|l| l.trim().strip_prefix("- entry:"))
            .map(|l| moved(cwd, l))
            .unwrap_or_default();
        out.push(Feature {
            id,
            about,
            body,
            missing,
            files,
            moved,
            ..Default::default()
        });
    }
    out
}

/// How well `q` (lowercase) names `f`, best first; `None` when it does not.
/// Dashes are optional (`tuiinput` is `tui-input`) and the project's
/// directory need not be typed (`side` finds `bypass/side-chat`).
fn rank(f: &Feature, q: &str) -> Option<u8> {
    let squash = |s: &str| s.replace('-', "");
    let subseq = |q: &str, s: &str| {
        let mut it = s.chars();
        q.chars().all(|c| it.any(|x| x == c))
    };
    let id = f.id.to_lowercase();
    let name = squash(id.rsplit('/').next().unwrap_or(&id));
    let qs = squash(q);
    if id == q || name == qs {
        Some(0)
    } else if name.starts_with(&qs) || id.starts_with(q) {
        Some(1)
    } else if subseq(&qs, &name) {
        Some(2)
    } else if subseq(&qs, &squash(&id)) {
        Some(3)
    } else if f.about.to_lowercase().contains(q) {
        Some(4)
    } else {
        None
    }
}

/// Features matching what was typed after `#`, the best named first.
pub fn matching<'a>(features: &'a [Feature], typed: &str) -> Vec<&'a Feature> {
    let q = typed.to_lowercase();
    let mut hits: Vec<(u8, &Feature)> = features
        .iter()
        .filter_map(|f| rank(f, &q).map(|r| (r, f)))
        .collect();
    hits.sort_by_key(|(r, _)| *r);
    hits.into_iter().map(|(_, f)| f).collect()
}

/// The feature `#typed` means: its id, else the one that alone matches it best
/// by name (`#tuiinput`). An ambiguous or loose match (`#tui`, a word of a
/// description) means none, so nothing is sent that was not asked for.
pub fn resolve<'a>(features: &'a [Feature], typed: &str) -> Option<&'a Feature> {
    if let Some(f) = features.iter().find(|f| f.id == typed) {
        return Some(f);
    }
    let q = typed.to_lowercase();
    let best = features
        .iter()
        .filter_map(|f| rank(f, &q).filter(|r| *r <= 3).map(|r| (r, f)))
        .min_by_key(|(r, _)| *r)?
        .0;
    let mut at_best = features.iter().filter(|f| rank(f, &q) == Some(best));
    let one = at_best.next()?;
    at_best.next().is_none().then_some(one)
}

/// The message with the entry of each `#id` naming a feature appended.
/// A `#` that names none (`#123`, a heading) is left as it is.
pub fn attach(cwd: &Path, text: &str) -> String {
    let mut ids: Vec<&str> = Vec::new();
    for tok in text.split_whitespace() {
        let Some(id) = tok.strip_prefix('#') else {
            continue;
        };
        let id = id.trim_end_matches(['，', '。', ',', '.', ';', ':', ')', '?', '？', '!', '！']);
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return text.to_string();
    }
    let features = load_all(cwd);
    let mut out = text.to_string();
    let mut sent: Vec<&str> = Vec::new();
    for id in ids {
        if let Some(f) = resolve(&features, id).filter(|f| !sent.contains(&f.id.as_str())) {
            sent.push(&f.id);
            // A project other than this one: its paths start at its root.
            let (index, root) = if f.root.is_empty() {
                (INDEX.to_string(), String::new())
            } else {
                (
                    format!("{}/{INDEX}", f.root),
                    format!(
                        " root=\"{}\" note=\"paths are relative to the root\"",
                        f.root
                    ),
                )
            };
            // Changed since it was indexed: said, so the entry is checked
            // against the code rather than trusted.
            let drift = f
                .drift()
                .map(|d| format!("\nSince this entry was written: {d}. Check it against the code."))
                .unwrap_or_default();
            out.push_str(&format!(
                "{FEATURE_MARK}id=\"{}\" index=\"{index}\"{root}>\n{}{drift}\n</feature>",
                f.id, f.body
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX_TEXT: &str = "# Features\n\n## side-chat\nA second conversation beside the main one.\n- files: src/side.rs, `src/gone.rs:12`\n- entry: `on_side_key` (src/app.rs:2364)\n\n## file-picker\n- files: src/side.rs\nThe @ pop-up.\n";

    #[test]
    fn a_feature_is_found_without_dashes_or_its_project_and_never_guessed() {
        let f = |id: &str, about: &str| Feature {
            id: id.into(),
            about: about.into(),
            ..Default::default()
        };
        let fs = vec![
            f("bypass/tui-runtime", "The TUI process."),
            f("bypass/tui-input", "The input box."),
            f("bypass/side-chat", "A side talk."),
            f("amux/tui", "The input of amux."),
        ];
        let ids = |q: &str| {
            matching(&fs, q)
                .iter()
                .map(|f| f.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("tuiinput").first(), Some(&"bypass/tui-input"));
        assert_eq!(ids("tuiin").first(), Some(&"bypass/tui-input"));
        assert_eq!(ids("sidechat"), ["bypass/side-chat"]);
        assert_eq!(
            ids("input").last(),
            Some(&"amux/tui"),
            "a description match comes last"
        );
        let r = |q: &str| resolve(&fs, q).map(|f| f.id.as_str());
        assert_eq!(r("tuiinput"), Some("bypass/tui-input"));
        assert_eq!(r("bypass/side-chat"), Some("bypass/side-chat"));
        assert_eq!(
            r("tui"),
            Some("amux/tui"),
            "a whole name beats the names it starts"
        );
        assert_eq!(r("tuir"), Some("bypass/tui-runtime"));
        assert_eq!(r("tu"), None, "three names start with it");
        assert_eq!(r("box"), None, "a description is not a name");
    }

    #[test]
    fn slash_features_expands_with_notes() {
        let d = tempfile::tempdir().unwrap();
        let p = expand(d.path(), "/features only the tui").unwrap();
        assert!(
            p.starts_with("<command-name>/features</command-name>\nBuild an index")
                && p.ends_with("The user adds: only the tui")
        );
        assert!(expand(d.path(), "/featuresx").is_none());
        assert!(
            expand(d.path(), "/features check").is_none(),
            "a check is not a message"
        );
    }

    /// A git repository at `d` with one commit holding `files`.
    fn repo(d: &Path, files: &[(&str, &str)]) {
        let g = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(d)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            )
        };
        g(&["init", "-q"]);
        for (p, t) in files {
            std::fs::create_dir_all(d.join(p).parent().unwrap()).unwrap();
            std::fs::write(d.join(p), t).unwrap();
        }
        g(&["add", "-A"]);
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "one",
        ]);
    }

    #[test]
    fn what_changed_since_the_index_is_told_per_feature_and_drives_the_update() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        repo(
            p,
            &[
                ("src/side.rs", "fn side() {}\n"),
                ("src/pick.rs", "fn pick() {}\n"),
                ("src/app.rs", "fn other() {}\nfn on_key() {}\n"),
            ],
        );
        let h = head(p).unwrap();
        let index = format!("# Features\n<!-- indexed: {h} -->\n\n## side-chat\nSide.\n- files: src/side.rs\n- entry: `on_key` (src/app.rs:2)\n\n## file-picker\nPick.\n- files: src/pick.rs\n");
        std::fs::create_dir_all(p.join(".bp")).unwrap();
        std::fs::write(p.join(INDEX), &index).unwrap();
        assert!(up_to_date(p, "/features").is_some(), "nothing changed yet");
        // One feature's file edited, its entry pushed down a line, a new file.
        std::fs::write(p.join("src/side.rs"), "fn side() { 1; }\n").unwrap();
        std::fs::write(
            p.join("src/app.rs"),
            "// moved\nfn other() {}\nfn on_key() {}\n",
        )
        .unwrap();
        std::fs::write(p.join("src/share.rs"), "fn share() {}\n").unwrap();
        let fs = load_all(p);
        assert_eq!(
            (fs[0].changed.clone(), fs[0].moved.clone()),
            (vec!["src/side.rs".to_string()], vec!["on_key".to_string()])
        );
        assert!(fs[1].drift().is_none(), "{:?}", fs[1].drift());
        assert_eq!(fs[0].drift_label().as_deref(), Some("entry moved: on_key"));
        let check = check_text(p);
        assert!(
            check.contains("1 of 2 features changed since commit")
                && check.contains("- side-chat: changed src/side.rs; moved on_key")
                && check.contains("new files no section lists: src/share.rs"),
            "{check}"
        );
        let sent = attach(p, "fix #side-chat");
        assert!(sent.contains("Since this entry was written: changed src/side.rs; moved on_key. Check it against the code."), "{sent}");
        assert!(up_to_date(p, "/features").is_none());
        let update = expand(p, "/features").unwrap();
        assert!(
            update.contains("Update the index")
                && update.contains("- side-chat: changed src/side.rs")
                && update.contains("src/share.rs")
                && update.contains("<!-- indexed: "),
            "{update}"
        );
        assert!(
            expand(p, "/features all")
                .unwrap()
                .contains("Build an index"),
            "`all` rewrites it whole"
        );
    }

    #[test]
    fn without_git_files_newer_than_the_index_count_as_changed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir_all(p.join(".bp")).unwrap();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::write(p.join("src/a.rs"), "").unwrap();
        std::fs::write(p.join(INDEX), "## a\nA.\n- files: src/a.rs\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(p.join(INDEX))
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(p.join("src/a.rs"))
            .unwrap()
            .set_modified(old - std::time::Duration::from_secs(60))
            .unwrap();
        assert!(load_all(p)[0].drift().is_none());
        std::fs::write(p.join("src/a.rs"), "fn a() {}").unwrap();
        assert_eq!(load_all(p)[0].changed, ["src/a.rs"]);
        assert!(check_text(p).contains("since the index was written"));
    }

    #[test]
    fn the_index_parses_into_sections_and_flags_missing_files() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/side.rs"), "").unwrap();
        let fs = parse(d.path(), INDEX_TEXT);
        assert_eq!(
            fs.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["side-chat", "file-picker"]
        );
        assert_eq!(fs[0].about, "A second conversation beside the main one.");
        assert_eq!(fs[1].about, "The @ pop-up.");
        assert_eq!(fs[0].missing, ["src/gone.rs"]);
        assert!(fs[1].missing.is_empty());
        assert_eq!(
            matching(&fs, "pick").first().map(|f| f.id.as_str()),
            Some("file-picker")
        );
        assert_eq!(matching(&fs, "conversation").len(), 1);
    }

    #[test]
    fn a_mentioned_feature_goes_along_and_other_hashes_do_not() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(".bp")).unwrap();
        std::fs::write(d.path().join(INDEX), INDEX_TEXT).unwrap();
        let out = attach(d.path(), "make #side-chat wider, see #123 and @side-chat");
        assert!(out.starts_with("make #side-chat wider, see #123 and @side-chat\n\n<feature id=\"side-chat\" index=\".bp/features.md\">\nA second conversation"), "{out}");
        assert!(
            out.ends_with("(src/app.rs:2364)\nSince this entry was written: gone src/side.rs, src/gone.rs; moved on_side_key. Check it against the code.\n</feature>") && out.matches("<feature ").count() == 1,
            "{out}"
        );
        assert_eq!(attach(d.path(), "fix #123"), "fix #123");
    }

    #[test]
    fn projects_the_workspace_ignores_are_still_found_and_build_folders_are_not() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        for p in [".git", "apps/pocket/.bp", "node_modules/pkg/.bp"] {
            std::fs::create_dir_all(ws.join(p)).unwrap();
        }
        std::fs::write(ws.join(".gitignore"), "/apps/*\n").unwrap();
        std::fs::write(ws.join("apps/pocket").join(INDEX), "## share\nShares it.\n").unwrap();
        std::fs::write(
            ws.join("node_modules/pkg").join(INDEX),
            "## dep\nNot ours.\n",
        )
        .unwrap();
        assert_eq!(
            load_all(ws)
                .iter()
                .map(|f| f.id.as_str())
                .collect::<Vec<_>>(),
            ["apps/pocket/share"]
        );
    }

    #[test]
    fn a_workspace_sees_its_projects_indexes_and_a_subdirectory_its_projects() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        for p in ["app/.bp", "app/src/side", "group/lib/.bp"] {
            std::fs::create_dir_all(ws.join(p)).unwrap();
        }
        std::fs::write(ws.join("app").join(INDEX), INDEX_TEXT).unwrap();
        std::fs::write(
            ws.join("group/lib").join(INDEX),
            "## parser\nReads it.\n- files: src/p.rs\n",
        )
        .unwrap();
        let all = load_all(ws);
        assert_eq!(
            all.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["app/side-chat", "app/file-picker", "group/lib/parser"]
        );
        assert_eq!(
            all[2].missing,
            ["src/p.rs"],
            "paths are checked from the project's root"
        );
        let out = attach(ws, "fix #group/lib/parser");
        assert!(out.contains("<feature id=\"group/lib/parser\" index=\"group/lib/.bp/features.md\" root=\"group/lib\""), "{out}");
        // Inside a project, below its root: its own ids, its root named.
        let inner = load_all(&ws.join("app/src/side"));
        assert_eq!(
            inner.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["side-chat", "file-picker"]
        );
        assert_eq!(inner[0].root, ws.join("app").display().to_string());
    }
}
