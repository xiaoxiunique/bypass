//! Switching a running TUI to a rebuilt `bp`: the binary it was started from
//! is watched, and once a new one has settled there the session, when idle,
//! replaces this process with it and resumes itself — same terminal, same
//! pane, same conversation (its stored system prompt keeps the cache).

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Set in the new process, to say it came from a switch.
pub const ENV: &str = "BP_UPGRADED";

/// How often the binary is looked at.
const EVERY: Duration = Duration::from_secs(2);

/// What identifies one build of the binary on disk.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stamp {
    ino: u64,
    len: u64,
    mtime: i64,
}

fn stamp(path: &PathBuf) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some(Stamp {
        ino: m.ino(),
        len: m.len(),
        mtime: m.mtime(),
    })
}

/// The binary this process runs, and whether a new build has replaced it.
pub struct Watch {
    pub path: PathBuf,
    started: Option<Stamp>,
    /// A changed stamp seen at the last look, waiting to settle.
    seen: Option<Stamp>,
    last: Instant,
    /// A new build has settled and answers `--version`.
    pub ready: bool,
}

impl Watch {
    pub fn new() -> Option<Self> {
        let path = std::env::current_exe().ok()?.canonicalize().ok()?;
        let started = stamp(&path);
        Some(Self {
            path,
            started,
            seen: None,
            last: Instant::now(),
            ready: false,
        })
    }

    /// Looks again when it is time; true when a new build has just become
    /// ready. A build is ready once its file has stayed the same for one
    /// look (the linker has finished writing it) and it runs.
    pub fn poll(&mut self) -> bool {
        if self.ready || self.last.elapsed() < EVERY {
            return false;
        }
        self.last = Instant::now();
        let now = stamp(&self.path);
        if now.is_none() || now == self.started {
            self.seen = None;
            return false;
        }
        if self.seen != now {
            self.seen = now;
            return false;
        }
        let runs = std::process::Command::new(&self.path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if runs {
            self.ready = true;
        } else {
            // Broken or half-written: wait for the next one.
            self.started = now;
            self.seen = None;
        }
        self.ready
    }
}

/// Replaces this process with `exe` resuming `session` in `cwd`. Returns
/// only when exec fails.
pub fn exec(exe: &PathBuf, session: &str, cwd: &str) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(exe)
        .arg("--resume")
        .arg(session)
        .arg("--cwd")
        .arg(cwd)
        .env(ENV, "1")
        .exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_build_is_ready_once_it_settles_and_runs() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bp");
        let write = |body: &str| {
            let tmp = d.path().join("bp.tmp");
            std::fs::write(&tmp, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            std::fs::rename(&tmp, &p).unwrap();
        };
        write("exit 0");
        let mut w = Watch {
            path: p.clone(),
            started: stamp(&p),
            seen: None,
            last: Instant::now() - EVERY,
            ready: false,
        };
        let tick = |w: &mut Watch| {
            w.last = Instant::now() - EVERY;
            w.poll()
        };
        assert!(!tick(&mut w), "nothing changed");
        write("exit 1");
        assert!(!tick(&mut w), "changed, not yet settled");
        assert!(!tick(&mut w), "settled but it does not run");
        write("exit 0 # new");
        assert!(!tick(&mut w));
        assert!(tick(&mut w), "settled and runs");
        assert!(w.ready && !tick(&mut w), "said once");
    }
}
