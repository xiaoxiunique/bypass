//! File snapshots for `/undo`, OpenCode's design: a shadow git
//! directory per project, driven with `--git-dir/--work-tree`, recording
//! only tree objects. The project's own `.git` is never touched.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Build output and dependency caches never worth restoring.
const EXCLUDES: &[&str] = &[
    "node_modules/", "target/", "build/", "dist/", ".dart_tool/", "Pods/", "DerivedData/", ".gradle/", "__pycache__/",
    ".venv/", "venv/", ".next/", ".turbo/", ".cache/", "*.pyc", ".DS_Store",
];

#[derive(Debug, Clone)]
pub struct Snapshots {
    git_dir: PathBuf,
    work_tree: PathBuf,
}

impl Snapshots {
    /// Snapshots for the project at `root`, stored under `store`.
    pub fn open(store: &Path, root: &Path) -> Result<Self> {
        use sha2_lite::hash_hex;
        let key = hash_hex(root.to_string_lossy().as_bytes());
        let git_dir = store.join(&key[..16]);
        let s = Snapshots { git_dir, work_tree: root.to_path_buf() };
        if !s.git_dir.join("HEAD").exists() {
            std::fs::create_dir_all(&s.git_dir)?;
            let out = Command::new("git").arg("init").arg("-q").arg("--bare").arg(&s.git_dir).output().context("running git")?;
            if !out.status.success() {
                bail!("git init failed: {}", String::from_utf8_lossy(&out.stderr));
            }
            s.git(&["config", "core.autocrlf", "false"])?;
            s.git(&["config", "core.bare", "false"])?;
            s.git(&["config", "core.quotePath", "false"])?;
            s.git(&["config", "gc.auto", "0"])?;
            std::fs::create_dir_all(s.git_dir.join("info"))?;
            std::fs::write(s.git_dir.join("info/exclude"), EXCLUDES.join("\n") + "\n")?;
        }
        Ok(s)
    }

    pub fn root(&self) -> &Path {
        &self.work_tree
    }

    fn git_raw(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            .args(args)
            .current_dir(&self.work_tree)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .context("running git")?;
        if !out.status.success() {
            bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.git_raw(args)?).trim().to_string())
    }

    /// Record the work tree; returns its tree id.
    pub fn track(&self) -> Result<String> {
        self.git(&["add", "-A", "--", "."])?;
        self.git(&["write-tree"])
    }

    /// Paths that differ between two trees.
    pub fn changed(&self, before: &str, after: &str) -> Result<Vec<String>> {
        if before == after {
            return Ok(Vec::new());
        }
        let raw = self.git_raw(&["-c", "core.quotePath=false", "diff-tree", "-r", "--name-only", "--no-commit-id", "-z", before, after])?;
        Ok(raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect())
    }

    /// Unified patch for a pair of recorded snapshot trees. Never read a
    /// caller-supplied Git revision or consult the project's live index.
    pub fn diff(&self, before: &str, after: &str, files: &[String]) -> Result<String> {
        let mut args = vec!["--literal-pathspecs", "diff", "--no-ext-diff", "--no-textconv", "--no-color", before, after, "--"];
        args.extend(files.iter().map(String::as_str));
        let raw = self.git_raw(&args)?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    pub fn restore_checked(&self, before: &str, after: &str, files: &[String]) -> Result<()> {
        let now = self.track()?;
        let later = self.changed(after, &now)?;
        if let Some(f) = files.iter().find(|f| later.contains(f)) {
            bail!("{f} changed since this snapshot; refusing to overwrite it");
        }
        self.restore(before, files)
    }

    /// Put `files` back as they were in `tree`; files that did not exist
    /// there are removed.
    pub fn restore(&self, tree: &str, files: &[String]) -> Result<()> {
        for f in files {
            if !Path::new(f).components().all(|c| matches!(c, std::path::Component::Normal(_))) || f.is_empty() {
                bail!("invalid snapshot path {f:?}");
            }
            let exists = !self.git(&["--literal-pathspecs", "ls-tree", "--name-only", tree, "--", f])?.is_empty();
            if exists {
                self.git(&["--literal-pathspecs", "checkout", tree, "--", f])?;
            } else {
                let p = self.work_tree.join(f);
                if p.exists() || p.symlink_metadata().is_ok() {
                    std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
                }
            }
        }
        Ok(())
    }

    /// Drop objects older than 30 days.
    pub fn gc(&self) {
        let _ = self.git(&["prune", "--expire=30.days.ago"]);
    }
}

/// A tiny FNV-1a based hex digest; enough to key a directory by path.
mod sha2_lite {
    pub fn hash_hex(bytes: &[u8]) -> String {
        let mut a: u64 = 0xcbf29ce484222325;
        let mut b: u64 = 0x84222325cbf29ce4;
        for &x in bytes {
            a ^= x as u64;
            a = a.wrapping_mul(0x100000001b3);
            b ^= (x as u64).rotate_left(5);
            b = b.wrapping_mul(0x100000001b3);
        }
        format!("{a:016x}{b:016x}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_change_restore() {
        let store = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        std::fs::write(proj.path().join("a.txt"), "one").unwrap();
        std::fs::create_dir(proj.path().join("node_modules")).unwrap();
        std::fs::write(proj.path().join("node_modules/x.js"), "ignored").unwrap();
        let s = Snapshots::open(store.path(), proj.path()).unwrap();
        let before = s.track().unwrap();
        std::fs::write(proj.path().join("a.txt"), "two").unwrap();
        std::fs::write(proj.path().join("new.txt"), "fresh").unwrap();
        std::fs::write(proj.path().join("node_modules/x.js"), "changed").unwrap();
        let after = s.track().unwrap();
        let files = s.changed(&before, &after).unwrap();
        assert_eq!(files, ["a.txt", "new.txt"]);
        s.restore(&before, &files).unwrap();
        assert_eq!(std::fs::read_to_string(proj.path().join("a.txt")).unwrap(), "one");
        assert!(!proj.path().join("new.txt").exists());
        // Redo is a restore to the later tree.
        s.restore(&after, &files).unwrap();
        assert_eq!(std::fs::read_to_string(proj.path().join("new.txt")).unwrap(), "fresh");
        // The project has no .git of its own and gets none.
        assert!(!proj.path().join(".git").exists());
    }

    #[test]
    fn non_ascii_paths_and_dangling_symlinks_restore() {
        let store = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        std::fs::write(proj.path().join("中文 文件.txt"), "old").unwrap();
        let s = Snapshots::open(store.path(), proj.path()).unwrap();
        let before = s.track().unwrap();
        std::fs::write(proj.path().join("中文 文件.txt"), "new").unwrap();
        std::fs::write(proj.path().join("新增.txt"), "created").unwrap();
        std::os::unix::fs::symlink("/nonexistent-target-for-bp-test", proj.path().join("broken-link")).unwrap();
        let after = s.track().unwrap();
        let files = s.changed(&before, &after).unwrap();
        assert!(files.contains(&"中文 文件.txt".to_string()), "{files:?}");
        assert!(files.contains(&"新增.txt".to_string()), "{files:?}");
        assert!(files.contains(&"broken-link".to_string()), "{files:?}");
        s.restore(&before, &files).unwrap();
        assert_eq!(std::fs::read_to_string(proj.path().join("中文 文件.txt")).unwrap(), "old");
        assert!(!proj.path().join("新增.txt").exists());
        assert!(proj.path().join("broken-link").symlink_metadata().is_err());
    }
}
