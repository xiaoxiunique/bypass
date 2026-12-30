//! Isolated git worktree runner (`bp --worktree [name]`).
//!
//! Creates a dedicated branch and worktree under `~/.bp/worktrees/` so
//! autonomous runs (`/auto`, `/goal --verify`) never risk polluting the main
//! working tree. Clean runs auto-remove the worktree; runs with changes keep
//! the branch and print exact merge / cleanup commands on exit.

use anyhow::{bail, Context, Result};
use bp_core::hooks::{Hooks, ToolCallView, ToolGate};
use bp_tools::fleet::Worktree;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WorktreeGuard {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub work_cwd: PathBuf,
    pub branch: String,
    pub base_head: String,
    finished: bool,
}

/// Fork prompts may contain absolute paths from the parent. Keep the
/// built-in file editors on the child's checkout, including move targets
/// and existing symlinks. Shell commands still run with the user's rights.
pub struct IsolatedFiles {
    pub root: PathBuf,
    pub cwd: PathBuf,
}

impl IsolatedFiles {
    fn local(&self, path: &str) -> bool {
        let path = bp_tools::fs_tools::resolve(&self.cwd, path);
        if !path.starts_with(&self.root) || path.starts_with(self.root.join(".git")) { return false; }
        for ancestor in path.ancestors() {
            match ancestor.symlink_metadata() {
                Ok(_) => return ancestor.canonicalize().is_ok_and(|p| p.starts_with(&self.root) && !p.starts_with(self.root.join(".git"))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            }
        }
        false
    }
}

#[async_trait::async_trait]
impl Hooks for IsolatedFiles {
    async fn before_tool(&self, call: &ToolCallView<'_>) -> ToolGate {
        let paths = match call.name {
            "edit" | "write" => vec![call.args["filePath"].as_str().unwrap_or("")],
            "apply_patch" => bp_tools::patch::touched_paths(call.args["input"].as_str().or_else(|| call.args["patch"].as_str()).unwrap_or("")),
            _ => return ToolGate::Allow,
        };
        if let Some(p) = paths.iter().find(|p| !self.local(p)) {
            return ToolGate::Block(format!("Path {p} is outside this isolated checkout. Edit the copy in {} using a relative path.", self.root.display()));
        }
        ToolGate::Allow
    }
}

#[derive(Debug)]
pub struct WorktreeOutcome {
    pub branch: String,
    pub worktree_path: PathBuf,
    pub commits: usize,
    pub dirty_files: usize,
    pub removed: bool,
}

impl WorktreeGuard {
    /// Create a fresh git worktree branched from `HEAD` for the repository
    /// containing `cwd`.
    pub fn enter(cwd: &Path, name: Option<&str>) -> Result<Self> {
        Self::enter_at(cwd, name, "HEAD")
    }

    fn enter_at(cwd: &Path, name: Option<&str>, base: &str) -> Result<Self> {
        let abs = std::fs::canonicalize(cwd).with_context(|| format!("cwd {}", cwd.display()))?;
        let repo_root = git_output(&abs, &["rev-parse", "--show-toplevel"])
            .context("--worktree requires a git repository")?;
        let repo_root = std::fs::canonicalize(PathBuf::from(repo_root.trim()))?;
        let base_head = git_output(&repo_root, &["rev-parse", "--verify", base])
            .context("repository has no commits yet (HEAD cannot be resolved)")?
            .trim()
            .to_string();

        let rel = abs.strip_prefix(&repo_root).unwrap_or(Path::new("")).to_path_buf();
        let slug = sanitize_name(name.filter(|s| !s.trim().is_empty()));
        let branch = format!("bp/{slug}");
        let repo_name = repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".into());
        let base_dir = bp_core::config::state_dir().join("worktrees");
        std::fs::create_dir_all(&base_dir)?;
        let base_dir = base_dir.canonicalize()?;
        let worktree_path = base_dir.join(format!("{repo_name}-{slug}"));
        if worktree_path.exists() {
            bail!("worktree path already exists: {}", worktree_path.display());
        }

        let out = Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["worktree", "add", "-b", &branch])
            .arg(&worktree_path)
            .arg(&base_head)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .context("running git worktree add")?;
        if !out.status.success() {
            bail!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let work_cwd = if rel.as_os_str().is_empty() {
            worktree_path.clone()
        } else {
            let candidate = worktree_path.join(rel);
            if candidate.is_dir() {
                candidate
            } else {
                worktree_path.clone()
            }
        };
        Ok(WorktreeGuard {
            repo_root,
            worktree_path,
            work_cwd,
            branch,
            base_head,
            finished: false,
        })
    }

    /// Re-open an isolated child only in its original, verified checkout.
    /// Never silently redirect an old child to the parent's working directory.
    pub fn resume(cwd: &Path, w: &Worktree) -> Result<Self> {
        if !w.branch.starts_with("bp/agent-") || w.base_head.len() < 40 || !w.base_head.bytes().all(|c| c.is_ascii_hexdigit()) {
            bail!("invalid child checkout metadata");
        }
        if w.removed {
            // A clean agent can still be continued. Recreate its named
            // checkout at the same commit, even if the parent has moved on.
            return Self::enter_at(cwd, w.branch.strip_prefix("bp/"), &w.base_head);
        }
        let repo_root = PathBuf::from(git_output(cwd, &["rev-parse", "--show-toplevel"])?.trim()).canonicalize()?;
        let root = bp_core::config::state_dir().join("worktrees").canonicalize()?;
        let path = w.path.canonicalize().context("the child's worktree is gone; start a new task")?;
        let work_cwd = w.cwd.canonicalize()?;
        let common = |p: &Path| -> Result<PathBuf> {
            let d = git_output(p, &["rev-parse", "--git-common-dir"])?;
            Ok(p.join(d.trim()).canonicalize()?)
        };
        if path.parent() != Some(root.as_path())
            || !work_cwd.starts_with(&path) || !path.join(".git").is_file()
            || common(&path)? != common(&repo_root)? || repo_root == path
            || git_output(&path, &["symbolic-ref", "--short", "HEAD"])?.trim() != w.branch {
            bail!("the child's checkout or branch changed; inspect {} before resuming", w.path.display());
        }
        Ok(Self { repo_root, worktree_path: path, work_cwd, branch: w.branch.clone(), base_head: w.base_head.clone(), finished: false })
    }

    pub fn info(&self) -> Worktree {
        Worktree { path: self.worktree_path.clone(), cwd: self.work_cwd.clone(), branch: self.branch.clone(), base_head: self.base_head.clone(), ..Default::default() }
    }

    pub fn finish_child(self) -> Worktree {
        let mut w = self.info();
        match changed_paths(&self.worktree_path, &self.base_head) {
            Ok(paths) => {
                if !paths.is_empty() {
                    match changed_paths(&self.repo_root, &self.base_head) {
                        Ok(parent) => w.overlaps = parent.intersection(&paths).cloned().collect(),
                        Err(e) => w.warning = Some(format!("Parent overlap check unavailable: {e}")),
                    }
                }
                w.files = paths.into_iter().collect();
            }
            Err(e) => w.warning = Some(format!("Cannot list changes: {e}")),
        }
        let result = self.finish();
        w.commits = result.commits;
        w.dirty_files = result.dirty_files;
        w.removed = result.removed;
        w
    }

    fn inspect_and_maybe_remove(&self) -> (usize, usize, bool) {
        let head_unchanged = git_output(&self.worktree_path, &["rev-parse", "HEAD"])
            .ok()
            .is_some_and(|h| h.trim() == self.base_head);
        let commits_opt = git_output(
            &self.worktree_path,
            &["rev-list", "--count", &format!("{}..HEAD", self.base_head)],
        )
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok());
        let dirty_opt = git_output(&self.worktree_path, &["status", "--porcelain", "--untracked-files=all"])
            .ok()
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count());

        // Only auto-remove when every git check succeeded AND HEAD/working tree
        // are verifiably untouched. Never delete on git error or amend/reset.
        let same_branch = git_output(&self.worktree_path, &["symbolic-ref", "--short", "HEAD"]).is_ok_and(|b| b.trim() == self.branch);
        let removed = if same_branch && head_unchanged && commits_opt == Some(0) && dirty_opt == Some(0) {
            let rm_wt = Command::new("git")
                .arg("-C")
                .arg(&self.repo_root)
                .args(["worktree", "remove"])
                .arg(&self.worktree_path)
                .output()
                .is_ok_and(|o| o.status.success());
            if rm_wt {
                // Check the expected ref atomically, even if another process
                // updated the branch between inspection and cleanup.
                let _ = git_output(&self.repo_root, &["update-ref", "-d", &format!("refs/heads/{}", self.branch), &self.base_head]);
            }
            rm_wt
        } else {
            false
        };
        (commits_opt.unwrap_or(0), dirty_opt.unwrap_or(0), removed)
    }

    /// Inspect changes on exit. Removes empty worktrees automatically; keeps
    /// worktrees that have commits, uncommitted edits, or modified HEAD.
    pub fn finish(mut self) -> WorktreeOutcome {
        self.finished = true;
        let (commits, dirty_files, removed) = self.inspect_and_maybe_remove();
        WorktreeOutcome {
            branch: self.branch.clone(),
            worktree_path: self.worktree_path.clone(),
            commits,
            dirty_files,
            removed,
        }
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = self.inspect_and_maybe_remove();
        }
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl WorktreeOutcome {
    pub fn report(&self) -> String {
        if self.removed {
            format!("bp: worktree clean — removed branch {}", self.branch)
        } else {
            let path_q = shell_quote(&self.worktree_path.display().to_string());
            let next_step = match (self.commits, self.dirty_files) {
                (0, d) if d > 0 => format!(
                    "  next:     (cd {path_q} && git add -A && git commit -m \"worktree changes\") && git merge {}",
                    self.branch
                ),
                (c, d) if c > 0 && d > 0 => format!(
                    "  merge:    git merge {} (note: {} uncommitted file(s) remain in {path_q})",
                    self.branch, d
                ),
                _ => format!("  merge:    git merge {}", self.branch),
            };
            format!(
                "bp: worktree kept ({} commit(s), {} uncommitted file(s))\n  branch:   {}\n  path:     {}\n{next_step}\n  cleanup:  git worktree remove --force {path_q} && git branch -D {}",
                self.commits,
                self.dirty_files,
                self.branch,
                self.worktree_path.display(),
                self.branch,
            )
        }
    }
}

fn sanitize_name(name: Option<&str>) -> String {
    if let Some(raw) = name {
        let s: String = raw
            .trim()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        let s = s.trim_matches('-').to_string();
        if !s.is_empty() {
            return s;
        }
    }
    format!("wt-{}", bp_core::session::new_session_id())
}

/// Include committed, staged, unstaged and untracked files, without touching
/// the real index. NUL delimiters preserve whitespace and non-ASCII names.
fn changed_paths(cwd: &Path, base: &str) -> Result<BTreeSet<String>> {
    let tracked = git_output(cwd, &["diff", "--no-ext-diff", "--no-renames", "--name-only", "-z", base, "--"])?;
    let new = git_output(cwd, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    Ok(tracked.split_terminator('\0').chain(new.split_terminator('\0')).map(str::to_owned).collect())
}

/// A read-only preview. Include untracked additions with `--no-index` so
/// inspecting a child never stages files or creates commits in either tree.
pub async fn preview(fleet: &bp_tools::fleet::Fleet, id: &str) -> Result<(String, bool), String> {
    let run = fleet.view(id).ok_or_else(|| format!("no agent {id}"))?;
    if !run.status.finished() { return Err("the agent is still running".into()); }
    let w = run.worktree.ok_or("the agent has no isolated worktree")?;
    if w.removed { return Ok((String::new(), false)); }
    tokio::task::spawn_blocking(move || preview_checkout(&w)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
}

fn preview_checkout(w: &Worktree) -> Result<(String, bool)> {
    use std::io::Read;
    use std::process::Stdio;
    const LIMIT: usize = 512 * 1024;
    if !w.path.join(".git").is_file() || w.path.canonicalize()? != w.path {
        bail!("the agent's checkout is unavailable or moved");
    }
    let mut bytes = Vec::new();
    let mut append = |args: &[&str], new: bool| -> Result<bool> {
        let mut git = Command::new("git").current_dir(&w.path)
            .args(["diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--no-color"])
            .args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let read = git.stdout.take().unwrap().take((LIMIT + 1 - bytes.len()) as u64).read_to_end(&mut bytes);
        let truncated = bytes.len() > LIMIT;
        if truncated || read.is_err() { let _ = git.kill(); }
        let status = git.wait()?;
        read?;
        if !(truncated || status.success() || new && status.code() == Some(1)) {
            bail!("cannot read the child diff in {}", w.path.display());
        }
        Ok(truncated)
    };
    let mut truncated = append(&[&w.base_head, "--"], false)?;
    if !truncated {
        let new = git_output(&w.path, &["ls-files", "--others", "--exclude-standard", "-z"])?;
        for (n, file) in new.split_terminator('\0').enumerate() {
            if n >= 100 || append(&["--no-index", "--", "/dev/null", file], true)? {
                truncated = true;
                break;
            }
        }
    }
    bytes.truncate(LIMIT);
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn init_repo(dir: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
        ] {
            assert!(Command::new("git").arg("-C").arg(dir).args(&args).status().unwrap().success());
        }
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        assert!(Command::new("git").arg("-C").arg(dir).args(["add", "."]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(dir).args(["commit", "-q", "-m", "init"]).status().unwrap().success());
    }

    #[test]
    fn clean_worktree_is_removed_and_dirty_one_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(home.path());
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());

        let wt1 = WorktreeGuard::enter(repo.path(), Some("clean-run")).unwrap();
        assert!(wt1.worktree_path.exists());
        assert_eq!(wt1.branch, "bp/clean-run");
        let p1 = wt1.worktree_path.clone();
        let o1 = wt1.finish();
        assert!(o1.removed);
        assert!(!p1.exists());

        let wt2 = WorktreeGuard::enter(repo.path(), Some("dirty-run")).unwrap();
        std::fs::write(wt2.worktree_path.join("a.txt"), "two\n").unwrap();
        let p2 = wt2.worktree_path.clone();
        let o2 = wt2.finish();
        assert!(!o2.removed);
        assert_eq!(o2.dirty_files, 1);
        assert!(p2.exists());
        let rep = o2.report();
        assert!(rep.contains("git add -A && git commit") && rep.contains("git merge bp/dirty-run"), "{rep}");
        // Clean up test worktree.
        let _ = Command::new("git").arg("-C").arg(repo.path()).args(["worktree", "remove", "--force"]).arg(&p2).status();

        // Drop cleans up an untouched worktree if finish() was never called.
        let p3 = {
            let wt3 = WorktreeGuard::enter(repo.path(), Some("drop-clean")).unwrap();
            assert!(wt3.worktree_path.exists());
            wt3.worktree_path.clone()
        };
        assert!(!p3.exists());
    }

    #[test]
    fn child_reopens_clean_base_and_keeps_edits_under_the_same_subdirectory() {
        let home = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(home.path());
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let cwd = repo.path().join("sub");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("b"), "base").unwrap();
        git_output(repo.path(), &["add", "sub"]).unwrap();
        git_output(repo.path(), &["commit", "-qm", "sub"]).unwrap();
        let wt = WorktreeGuard::enter(&cwd, Some("agent-clean")).unwrap();
        assert!(wt.work_cwd.ends_with("sub"));
        let info = wt.finish_child();
        assert!(info.removed);
        std::fs::write(cwd.join("b"), "new").unwrap();
        git_output(repo.path(), &["commit", "-qam", "change parent"]).unwrap();
        let wt = WorktreeGuard::resume(&cwd, &info).unwrap();
        assert_eq!(std::fs::read_to_string(wt.work_cwd.join("b")).unwrap(), "base");
        let check = IsolatedFiles { root: wt.worktree_path.clone(), cwd: wt.work_cwd.clone() };
        assert!(check.local("../a.txt"));
        assert!(!check.local("../../escape"));
        assert!(!check.local(&cwd.join("b").to_string_lossy()));
        std::os::unix::fs::symlink(&cwd, wt.work_cwd.join("outer")).unwrap();
        assert!(!check.local("outer/b"));
        assert!(!check.local("outer/new.txt"));
        std::fs::write(wt.work_cwd.join("b"), "child").unwrap();
        let info = wt.finish_child();
        assert_eq!(info.overlaps, ["sub/b"]);
        assert!(!info.removed);
    }
}
