//! Isolated git worktree runner (`bp --worktree [name]`).
//!
//! Creates a dedicated branch and worktree under `~/.bp/worktrees/` so
//! autonomous runs (`/auto`, `/goal --verify`) never risk polluting the main
//! working tree. Clean runs auto-remove the worktree; runs with changes keep
//! the branch and print exact merge / cleanup commands on exit.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WorktreeGuard {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub work_cwd: PathBuf,
    pub branch: String,
    base_head: String,
    finished: bool,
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
        let abs = std::fs::canonicalize(cwd).with_context(|| format!("cwd {}", cwd.display()))?;
        let repo_root = git_output(&abs, &["rev-parse", "--show-toplevel"])
            .context("--worktree requires a git repository")?;
        let repo_root = std::fs::canonicalize(PathBuf::from(repo_root.trim()))?;
        let base_head = git_output(&repo_root, &["rev-parse", "HEAD"])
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
        let dirty_opt = git_output(&self.worktree_path, &["status", "--porcelain"])
            .ok()
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count());

        // Only auto-remove when every git check succeeded AND HEAD/working tree
        // are verifiably untouched. Never delete on git error or amend/reset.
        let removed = if head_unchanged && commits_opt == Some(0) && dirty_opt == Some(0) {
            let rm_wt = Command::new("git")
                .arg("-C")
                .arg(&self.repo_root)
                .args(["worktree", "remove", "--force"])
                .arg(&self.worktree_path)
                .output()
                .is_ok_and(|o| o.status.success());
            let _ = Command::new("git")
                .arg("-C")
                .arg(&self.repo_root)
                .args(["branch", "-D", &self.branch])
                .output();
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
                    "  next:     cd {path_q} && git add -A && git commit -m \"worktree changes\" && git merge {}",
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
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let rand_hex = format!("{:04x}", std::process::id() as u16 ^ (chrono::Utc::now().timestamp_subsec_nanos() as u16));
    format!("wt-{stamp}-{rand_hex}")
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
mod tests {
    use super::*;

    fn init_repo(dir: &Path) {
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
}
