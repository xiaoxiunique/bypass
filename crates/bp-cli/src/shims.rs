//! `~/.bp/shims`: argv0 aliases of bp, put first on PATH for the shells bp
//! starts. Today only `timeout`, and only when the system has none.

use std::path::{Path, PathBuf};

pub fn system_has(cmd: &str, skip: &Path) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).filter(|d| d != skip).any(|d| d.join(cmd).is_file())
}

/// The shims directory, populated; `None` if it cannot be set up.
pub fn ensure(dir: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let link = dir.join("timeout");
    if system_has("timeout", dir) {
        let _ = std::fs::remove_file(&link);
        return Some(dir.to_path_buf());
    }
    let exe = std::env::current_exe().ok()?;
    let current = std::fs::read_link(&link).ok();
    if current.as_deref() != Some(exe.as_path()) {
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&exe, &link).ok()?;
    }
    Some(dir.to_path_buf())
}

/// GNU `timeout [-s SIG] [-k DUR] DURATION cmd...`, exit 124 on timeout.
pub fn timeout_main(args: Vec<String>) -> i32 {
    let mut sig = libc::SIGTERM;
    let mut kill_after: Option<f64> = None;
    let mut i = 0;
    let mut foreground = false;
    let mut preserve = false;
    while i < args.len() && args[i].starts_with('-') && args[i] != "-" {
        match args[i].as_str() {
            "-s" | "--signal" => {
                i += 1;
                sig = parse_signal(args.get(i).map(String::as_str).unwrap_or("TERM"));
            }
            "-k" | "--kill-after" => {
                i += 1;
                kill_after = args.get(i).and_then(|d| parse_duration(d));
            }
            "--foreground" => foreground = true,
            "--preserve-status" => preserve = true,
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with("--signal=") => sig = parse_signal(&a[9..]),
            a if a.starts_with("--kill-after=") => kill_after = parse_duration(&a[13..]),
            _ => break,
        }
        i += 1;
    }
    let _ = foreground;
    let Some(secs) = args.get(i).and_then(|d| parse_duration(d)) else {
        eprintln!("timeout: invalid or missing duration");
        return 125;
    };
    let cmd = &args[i + 1..];
    if cmd.is_empty() {
        eprintln!("timeout: missing command");
        return 125;
    }
    // Its own process group, as GNU timeout does, so the signal reaches
    // whatever the command started too.
    use std::os::unix::process::CommandExt;
    let mut child = match std::process::Command::new(&cmd[0]).args(&cmd[1..]).process_group(0).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("timeout: failed to run command '{}': {e}", cmd[0]);
            return if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 };
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            return st.code().unwrap_or(128 + 9);
        }
        if secs > 0.0 && std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    unsafe { libc::kill(-(child.id() as i32), sig) };
    if let Some(k) = kill_after {
        let end = std::time::Instant::now() + std::time::Duration::from_secs_f64(k);
        let mut exited = false;
        while std::time::Instant::now() < end {
            if let Ok(Some(_)) = child.try_wait() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !exited {
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        }
    }
    let st = child.wait().ok();
    if preserve {
        st.and_then(|s| s.code()).unwrap_or(124)
    } else {
        124
    }
}

fn parse_signal(s: &str) -> i32 {
    let s = s.trim_start_matches("SIG").to_ascii_uppercase();
    match s.as_str() {
        "KILL" | "9" => libc::SIGKILL,
        "INT" | "2" => libc::SIGINT,
        "HUP" | "1" => libc::SIGHUP,
        "QUIT" | "3" => libc::SIGQUIT,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        other => other.parse::<i32>().ok().filter(|&n| n > 0).unwrap_or(libc::SIGTERM),
    }
}

pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1.0),
        'm' => (&s[..s.len() - 1], 60.0),
        'h' => (&s[..s.len() - 1], 3600.0),
        'd' => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    let secs = num.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)? * mult;
    (secs.is_finite() && secs <= 31_536_000.0 * 10.0).then_some(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("10"), Some(10.0));
        assert_eq!(parse_duration("1.5m"), Some(90.0));
        assert_eq!(parse_duration("2h"), Some(7200.0));
        assert_eq!(parse_duration("x"), None);
        assert_eq!(parse_duration("inf"), None);
        assert_eq!(parse_duration("NaN"), None);
        assert_eq!(parse_duration("1e308d"), None);
        assert_eq!(parse_signal("0"), libc::SIGTERM);
        assert_eq!(parse_signal("-9"), libc::SIGTERM);
    }

    #[test]
    fn times_out_with_124() {
        assert_eq!(timeout_main(vec!["0.2".into(), "sleep".into(), "5".into()]), 124);
        assert_eq!(timeout_main(vec!["5".into(), "true".into()]), 0);
        assert_eq!(timeout_main(vec!["5".into(), "sh".into(), "-c".into(), "exit 7".into()]), 7);
    }

    #[test]
    fn what_the_command_started_dies_with_it() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        assert_eq!(timeout_main(vec!["0.5".into(), "sh".into(), "-c".into(), script]), 124);
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the background sleep was left running");
    }
}
