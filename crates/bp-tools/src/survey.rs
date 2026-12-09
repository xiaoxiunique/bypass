//! A first look at the workspace, before the model says anything: how big
//! it is, how it is split (one repository or many), what documentation it
//! has. Bounded so a huge tree cannot slow the start. Its summary goes into
//! the system prompt with a way of working to match: an empty folder is for
//! planning, a small one can be shown whole, a huge or multi-repo one is
//! not to be scanned blindly — docs first, then the part the user names,
//! and a question when they named none.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Entries looked at before the count is called "at least".
const MAX_ENTRIES: usize = 20_000;
const MAX_TIME: Duration = Duration::from_millis(200);
/// Files up to which the tree itself is shown.
const SMALL: usize = 200;
/// Files from which the workspace is treated as large.
const LARGE: usize = 5_000;
/// Separate repositories from which it is treated as a multi-repo.
const MANY_REPOS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Size {
    Empty,
    Small,
    Medium,
    Large,
}

#[derive(Debug, Clone)]
pub struct Survey {
    pub size: Size,
    /// Files seen (not ignored); a lower bound when `truncated`.
    pub files: usize,
    pub truncated: bool,
    /// Top-level entries and the files under each, largest first.
    pub top: Vec<(String, usize, bool)>,
    /// Repositories below the root (relative paths), the root's own aside.
    pub repos: Vec<String>,
    /// Documentation worth reading first.
    pub docs: Vec<String>,
    /// For a small workspace: its files, two levels deep.
    pub tree: Vec<String>,
    /// The home folder (or `/`): no project at all.
    pub home: bool,
}

/// The survey, given at most `DEADLINE`: one directory read can block on
/// its own for long (macOS privacy prompts, iCloud placeholders), which no
/// budget checked between entries can cut short. Past it the workspace is
/// called large and left unread.
pub fn survey(cwd: &Path) -> Survey {
    const DEADLINE: Duration = Duration::from_millis(400);
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = cwd.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(walk(&dir));
    });
    rx.recv_timeout(DEADLINE).unwrap_or_else(|_| Survey {
        size: Size::Large,
        files: 0,
        truncated: true,
        top: Vec::new(),
        repos: Vec::new(),
        docs: Vec::new(),
        tree: Vec::new(),
        home: false,
    })
}

fn walk(cwd: &Path) -> Survey {
    let home = std::env::var_os("HOME").map(PathBuf::from).is_some_and(|h| h == cwd) || cwd == Path::new("/");
    // Not a project: its folders are the user's whole disk (and macOS
    // guards some of them). Named, not walked.
    if home {
        return Survey { size: Size::Large, files: 0, truncated: true, top: Vec::new(), repos: Vec::new(), docs: docs_in(cwd), tree: Vec::new(), home: true };
    }
    let started = Instant::now();
    let mut files = 0usize;
    let mut seen = 0usize;
    let mut truncated = false;
    let mut top: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    let mut tree = Vec::new();
    for entry in ignore::WalkBuilder::new(cwd).hidden(true).build().flatten() {
        seen += 1;
        if seen > MAX_ENTRIES || started.elapsed() > MAX_TIME {
            truncated = true;
            break;
        }
        let Ok(rel) = entry.path().strip_prefix(cwd) else { continue };
        let Some(first) = rel.components().next() else { continue };
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        let first = first.as_os_str().to_string_lossy().into_owned();
        let slot = top.entry(first).or_insert((0, false));
        if is_dir && rel.components().count() == 1 {
            slot.1 = true;
        }
        if !is_dir {
            files += 1;
            slot.0 += 1;
            if rel.components().count() <= 2 && tree.len() <= SMALL {
                tree.push(rel.display().to_string());
            }
        }
    }
    let mut top: Vec<(String, usize, bool)> = top.into_iter().map(|(n, (c, d))| (n, c, d)).collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    tree.sort();
    let repos = repos_below(cwd, 3);
    let docs = docs_in(cwd);
    let size = if truncated || files > LARGE || repos.len() >= MANY_REPOS {
        Size::Large
    } else if files == 0 {
        Size::Empty
    } else if files <= SMALL {
        Size::Small
    } else {
        Size::Medium
    };
    Survey { size, files, truncated, top, repos, docs, tree, home }
}

/// Directories holding their own `.git`, up to `depth` levels down
/// (not descending into one once found, nor into hidden or vendored ones).
fn repos_below(cwd: &Path, depth: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut frontier = vec![(cwd.to_path_buf(), 0usize)];
    while let Some((dir, d)) = frontier.pop() {
        if d >= depth || out.len() >= 50 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || matches!(name.as_str(), "node_modules" | "target" | "build" | "dist" | "vendor" | "Pods" | "venv") {
                continue;
            }
            let p = e.path();
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if p.join(".git").exists() {
                out.push(p.strip_prefix(cwd).unwrap_or(&p).display().to_string());
            } else {
                frontier.push((p, d + 1));
            }
        }
    }
    out.sort();
    out
}

/// Top-level documents an agent should read before the code.
fn docs_in(cwd: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(cwd) else { return Vec::new() };
    let mut out: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            let u = n.to_uppercase();
            ["README", "AGENTS", "CLAUDE", "ARCHITECTURE", "CONTRIBUTING", "DESIGN", "OVERVIEW"].iter().any(|p| u.starts_with(p)) || n == "docs" || n == "doc"
        })
        .collect();
    out.sort();
    out.truncate(12);
    out
}

impl Survey {
    /// The system prompt's `<workspace>` section.
    pub fn section(&self) -> String {
        let count = if self.truncated { format!("at least {} files", self.files) } else { format!("{} files", self.files) };
        let docs = if self.docs.is_empty() { "none at the top level".to_string() } else { self.docs.join(", ") };
        let top = |n: usize| -> String {
            let mut v: Vec<String> = self.top.iter().take(n).map(|(name, c, dir)| if *dir { format!("{name}/ ({c})") } else { name.clone() }).collect();
            if self.top.len() > n {
                v.push(format!("… {} more", self.top.len() - n));
            }
            v.join(", ")
        };
        let body = match self.size {
            Size::Empty => "The working directory is empty: there is no code to read, so do not search for any. This is the start of something: work out the goal with the user, research and plan, and agree on the plan before creating files.".to_string(),
            Size::Small => format!("A small project ({count}). Its files, two levels deep:\n{}", self.tree.join("\n")),
            Size::Medium => format!("A project of {count}. Top level (files under each): {}.\nDocumentation: {docs}. Narrow down by this structure before searching.", top(20)),
            Size::Large => {
                let what = if self.home {
                    "This is the home folder (or /), not a project: find out which project the user means before reading anything".to_string()
                } else if self.files == 0 {
                    "A workspace too big to survey at start".to_string()
                } else if self.repos.len() >= MANY_REPOS {
                    format!("A large workspace of {} separate repositories ({count}): {}", self.repos.len(), self.repos.iter().take(30).cloned().collect::<Vec<_>>().join(", "))
                } else {
                    format!("A large workspace ({count}). Top level: {}", top(25))
                };
                format!(
                    "{what}.\nDocumentation: {docs}.\nDo not scan it broadly: no grep, glob or recursive listing from the root, no reading around to get oriented. Read the documentation above first (and any AGENTS.md of the area you go into). Then work only in the part the user's request names. If the request does not say which repository or area, ask before searching — and once agreed, offer to note the scope and conventions in AGENTS.md here so the next session starts from them."
                )
            }
        };
        format!("<workspace>\n{body}\n</workspace>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_small_and_multi_repo() {
        let d = tempfile::tempdir().unwrap();
        let s = survey(d.path());
        assert_eq!(s.size, Size::Empty);
        assert!(s.section().contains("empty"));

        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/main.rs"), "").unwrap();
        std::fs::write(d.path().join("README.md"), "").unwrap();
        let s = survey(d.path());
        assert_eq!((s.size, s.files), (Size::Small, 2));
        assert!(s.section().contains("src/main.rs") && s.docs == ["README.md"]);

        for r in ["api", "web", "infra/deploy"] {
            std::fs::create_dir_all(d.path().join(r).join(".git")).unwrap();
            std::fs::write(d.path().join(r).join("x.txt"), "").unwrap();
        }
        let s = survey(d.path());
        assert_eq!(s.size, Size::Large);
        assert_eq!(s.repos, ["api", "infra/deploy", "web"]);
        let text = s.section();
        assert!(text.contains("3 separate repositories") && text.contains("ask before searching"), "{text}");
    }

    #[test]
    fn many_files_make_it_large() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..(LARGE + 10) {
            let dir = d.path().join(format!("m{}", i % 40));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("f{i}")), "").unwrap();
        }
        let s = survey(d.path());
        assert_eq!(s.size, Size::Large);
        assert!(s.section().contains("Do not scan it broadly"));
    }
}
