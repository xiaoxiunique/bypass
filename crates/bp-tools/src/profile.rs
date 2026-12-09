//! Project profiles: which of the six languages a project uses, the
//! commands that check and test it, and output filters that keep only what
//! a model needs — errors, failures, locations.

use async_trait::async_trait;
use bp_core::tool::arg_opt_str;
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    TypeScript,
    Python,
    Go,
    Rust,
    Swift,
    Flutter,
    Dart,
}

impl Lang {
    pub fn name(self) -> &'static str {
        match self {
            Lang::TypeScript => "typescript",
            Lang::Python => "python",
            Lang::Go => "go",
            Lang::Rust => "rust",
            Lang::Swift => "swift",
            Lang::Flutter => "flutter",
            Lang::Dart => "dart",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub lang: Lang,
    /// Directory the commands run in.
    pub root: PathBuf,
    pub note: Option<String>,
    pub check: String,
    pub test: String,
}

fn on_path(cmd: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| d.join(cmd).is_file())
}

fn has_any(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|n| dir.join(n).exists())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn has_ext(dir: &Path, ext: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == ext))
}

/// JS package manager from the lockfile: (runner for binaries, script runner).
fn js_pm(dir: &Path) -> (&'static str, &'static str) {
    if has_any(dir, &["bun.lock", "bun.lockb"]) {
        ("bunx", "bun run")
    } else if dir.join("pnpm-lock.yaml").exists() {
        ("pnpm exec", "pnpm run")
    } else if dir.join("yarn.lock").exists() {
        ("yarn", "yarn run")
    } else {
        ("npx", "npm run")
    }
}

fn package_scripts(dir: &Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("scripts").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn profile_in(dir: &Path) -> Vec<Profile> {
    let mut out = Vec::new();
    if dir.join("Cargo.toml").exists() {
        let ws = std::fs::read_to_string(dir.join("Cargo.toml")).is_ok_and(|t| t.contains("[workspace]"));
        let w = if ws { " --workspace" } else { "" };
        out.push(Profile {
            lang: Lang::Rust,
            root: dir.into(),
            note: ws.then(|| "cargo workspace".into()),
            check: format!("cargo check{w} --all-targets --message-format=short"),
            test: format!("cargo test{w}"),
        });
    }
    if dir.join("go.mod").exists() || dir.join("go.work").exists() {
        out.push(Profile { lang: Lang::Go, root: dir.into(), note: None, check: "go build ./... && go vet ./...".into(), test: "go test ./...".into() });
    }
    if dir.join("package.json").exists() && (dir.join("tsconfig.json").exists() || has_ext(dir, "ts").is_some()) {
        let (bin, run) = js_pm(dir);
        let scripts = package_scripts(dir);
        // Without a local typescript, `npx tsc` runs an unrelated package
        // named `tsc` that only prints "This is not the tsc command you are
        // looking for".
        let tsc = if dir.join("node_modules/.bin/tsc").exists() {
            format!("{bin} tsc")
        } else if on_path("tsc") {
            "tsc".into()
        } else if matches!(bin, "npx" | "bunx") {
            format!("{bin} -p typescript tsc")
        } else {
            format!("{bin} tsc")
        };
        let check = if scripts.contains_key("typecheck") { format!("{run} typecheck") } else { format!("{tsc} --noEmit") };
        let test = if scripts.contains_key("test") {
            format!("{run} test")
        } else if bin == "bunx" {
            "bun test".into()
        } else {
            format!("{run} test")
        };
        out.push(Profile { lang: Lang::TypeScript, root: dir.into(), note: Some(run.split(' ').next().unwrap_or("npm").into()), check, test });
    }
    if has_any(dir, &["pyproject.toml", "requirements.txt", "setup.py", "uv.lock"]) {
        let uv = dir.join("uv.lock").exists() && on_path("uv");
        let pre = if uv { "uv run " } else { "" };
        let check = if on_path("ruff") || uv { format!("{pre}ruff check .") } else { "python3 -m compileall -q .".into() };
        let test = if uv { "uv run pytest -q --tb=short".into() } else { "python3 -m pytest -q --tb=short".into() };
        out.push(Profile { lang: Lang::Python, root: dir.into(), note: uv.then(|| "uv".into()), check, test });
    }
    if let Ok(t) = std::fs::read_to_string(dir.join("pubspec.yaml")) {
        let flutter = t.contains("flutter:") || t.contains("sdk: flutter");
        if flutter {
            // `--no-pub` keeps every run off the network, but a fresh checkout
            // has no package config yet: resolve it once, from the local
            // package cache first and from pub.dev only if that fails.
            let pub_get = "{ test -f .dart_tool/package_config.json || flutter pub get --offline >/dev/null 2>&1 || flutter pub get; } && ";
            out.push(Profile { lang: Lang::Flutter, root: dir.into(), note: None, check: format!("{pub_get}flutter analyze --no-pub"), test: format!("{pub_get}flutter test --no-pub") });
        } else {
            out.push(Profile { lang: Lang::Dart, root: dir.into(), note: None, check: "dart analyze".into(), test: "dart test".into() });
        }
    }
    if dir.join("Package.swift").exists() {
        out.push(Profile { lang: Lang::Swift, root: dir.into(), note: Some("swiftpm".into()), check: "swift build".into(), test: "swift test".into() });
    } else if let Some(proj) = has_ext(dir, "xcworkspace").or_else(|| has_ext(dir, "xcodeproj")) {
        let flag = if proj.extension().is_some_and(|e| e == "xcworkspace") { "-workspace" } else { "-project" };
        let name = proj.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let qname = shell_quote(&name);
        out.push(Profile {
            lang: Lang::Swift,
            root: dir.into(),
            note: Some(format!("xcode {name}")),
            check: format!("xcodebuild {flag} {qname} -scheme \"$BP_SCHEME\" -destination 'generic/platform=iOS Simulator' build"),
            test: format!("xcodebuild {flag} {qname} -scheme \"$BP_SCHEME\" -destination 'platform=iOS Simulator,name=iPhone 16' test"),
        });
    }
    out
}

/// Profiles from `cwd` up to the git root; the nearest marker wins per
/// language. A Flutter project's `ios/` Xcode project is not picked up from
/// the Flutter root, which is what the user wants there.
pub fn detect(cwd: &Path) -> Vec<Profile> {
    let stop = bp_core::config::git_root(cwd);
    let mut found: Vec<Profile> = Vec::new();
    let mut d = Some(cwd);
    while let Some(dir) = d {
        for p in profile_in(dir) {
            if !found.iter().any(|f| f.lang == p.lang) {
                found.push(p);
            }
        }
        if Some(dir) == stop.as_deref() || stop.is_none() {
            break;
        }
        d = dir.parent();
    }
    found
}

/// The `<env>` line describing the project, for the system prompt.
pub fn env_line(profiles: &[Profile], cwd: &Path) -> Option<String> {
    if profiles.is_empty() {
        return None;
    }
    let parts: Vec<String> = profiles
        .iter()
        .map(|p| {
            let at = if p.root == cwd { String::new() } else { format!(" at {}", p.root.display()) };
            let note = p.note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
            format!("{}{note}{at}, check: `{}`, test: `{}`", p.lang.name(), p.check, p.test)
        })
        .collect();
    Some(format!("Project: {}. Prefer the `check` and `test` tools, which run these with filtered output.", parts.join("; ")))
}

/// Keep the lines that matter for `lang`; `None` when nothing matched (the
/// caller then falls back to the output's tail).
pub fn filter_output(lang: Lang, text: &str, testing: bool) -> Option<String> {
    let keep = |l: &str| -> bool {
        let t = l.trim_start();
        match lang {
            Lang::Rust => {
                t.starts_with("error")
                    || (t.contains(".rs:") && (t.contains(": error") || t.contains(": warning")))
                    || t.starts_with("-->")
                    || t.starts_with("test result:")
                    || t.contains("panicked at")
                    || t.starts_with("---- ")
                    || (testing && (t.starts_with("assertion") || t.starts_with("left:") || t.starts_with("right:")))
                    || t.ends_with("FAILED")
                    || t.starts_with("failures:")
            }
            Lang::Go => {
                t.starts_with("--- FAIL")
                    || t.starts_with("FAIL")
                    || t.starts_with("panic:")
                    || t.starts_with("ok ")
                    || (t.contains(".go:") && t.split(':').nth(1).is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())))
            }
            Lang::TypeScript => {
                t.contains("error TS")
                    || t.contains(" ✗ ")
                    || t.contains("(fail)")
                    || t.starts_with("FAIL")
                    || t.starts_with("✕")
                    || t.starts_with("Expected")
                    || t.starts_with("Received")
                    || t.contains("Tests:")
                    || t.contains(" pass")
                    || t.contains(" fail")
                    || t.starts_with("error:")
            }
            Lang::Python => {
                t.starts_with("FAILED")
                    || t.starts_with("ERROR")
                    || t.starts_with("E ")
                    || t.contains(".py:")
                    || t.contains(" passed")
                    || t.contains(" failed")
                    || t.starts_with("Found ")
            }
            Lang::Swift => {
                t.contains(": error:")
                    || t.contains(": warning:") && !t.contains("deprecated")
                    || t.contains("** BUILD FAILED **")
                    || t.contains("** BUILD SUCCEEDED **")
                    || t.contains("** TEST FAILED **")
                    || t.contains("** TEST SUCCEEDED **")
                    || (t.starts_with("Test Case") && t.contains("failed"))
                    || t.contains("XCTAssert")
                    || t.starts_with("error:")
            }
            Lang::Flutter | Lang::Dart => {
                t.starts_with("error •")
                    || t.starts_with("warning •")
                    || t.contains(" error - ")
                    || t.contains(" warning - ")
                    || t.contains("[E]")
                    || t.contains("FAILED")
                    || t.starts_with("Expected:")
                    || t.starts_with("Actual:")
                    || t.contains("issues found")
                    || t.contains("No issues found")
                    || t.contains("All tests passed")
                    || t.contains("Some tests failed")
            }
        }
    };
    let lines: Vec<&str> = text.lines().filter(|l| keep(l)).collect();
    if lines.is_empty() {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for l in lines {
        if out.last() != Some(&l) {
            out.push(l);
        }
    }
    const CAP: usize = 200;
    let more = out.len().saturating_sub(CAP);
    let mut s = out.into_iter().take(CAP).collect::<Vec<_>>().join("\n");
    if more > 0 {
        s.push_str(&format!("\n... {more} more lines"));
    }
    Some(s)
}

pub struct CheckTool {
    pub testing: bool,
    pub shell: String,
    pub overrides: Option<String>,
}

async fn run(shell: &str, cmd: &str, cwd: &Path, timeout: Duration, ctx: &ToolCtx) -> (String, Option<i32>, bool) {
    let mut c = tokio::process::Command::new(shell);
    c.arg("-c").arg(format!("exec 2>&1\n{cmd}")).current_dir(cwd);
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    c.process_group(0).kill_on_drop(true);
    c.env("TERM", "dumb").env("NO_COLOR", "1").env("CARGO_TERM_COLOR", "never").env_remove("BP_LIFECYCLE_COMMAND");
    if let Some(s) = &ctx.env.shims_dir {
        c.env("PATH", format!("{}:{}", s.display(), std::env::var("PATH").unwrap_or_default()));
    }
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return (format!("failed to start: {e}"), None, false),
    };
    let pid = child.id().unwrap_or(0) as i32;
    let mut out = child.stdout.take().unwrap();
    let mut buf = Vec::new();
    let mut tmp = vec![0u8; 16384];
    let mut timed_out = false;
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            n = out.read(&mut tmp) => match n {
                Ok(0) | Err(_) => break,
                Ok(n) => { if buf.len() < 8 << 20 { buf.extend_from_slice(&tmp[..n]); } }
            },
            _ = &mut deadline => { timed_out = true; break; }
            _ = ctx.cancel.cancelled() => { timed_out = true; break; }
        }
    }
    // Never pid 0: `kill(0, …)` would hit bp's own process group.
    let kill_group = || {
        if pid > 0 {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    };
    if timed_out {
        kill_group();
    }
    let code = tokio::time::timeout(Duration::from_secs(5), child.wait()).await.ok().and_then(|r| r.ok()).and_then(|s| s.code());
    kill_group();
    (crate::bash::clean_output(&String::from_utf8_lossy(&buf)), code, timed_out)
}

/// The first scheme `xcodebuild -list` reports.
async fn xcode_scheme(shell: &str, p: &Profile, ctx: &ToolCtx) -> Option<String> {
    let list = p.check.split(" -scheme").next()?.replace(" build", "") + " -list";
    let (out, _, _) = run(shell, &list, &p.root, Duration::from_secs(60), ctx).await;
    let mut in_schemes = false;
    for l in out.lines() {
        let t = l.trim();
        if t == "Schemes:" {
            in_schemes = true;
        } else if in_schemes {
            if t.is_empty() {
                break;
            }
            return Some(t.to_string());
        }
    }
    None
}

#[async_trait]
impl Tool for CheckTool {
    fn name(&self) -> &str {
        if self.testing { "test" } else { "check" }
    }
    fn description(&self) -> String {
        if self.testing {
            "Run the project's tests with the right command for its toolchain (cargo test, go test, bun/pnpm/npm test, uv run pytest, swift test / xcodebuild test, flutter test), detected from the project files. Output is filtered to failures, assertion diffs and locations, plus the summary line. Pass `target` to narrow the run (a test name, package or file; appended to the command). Prefer this over running test commands through bash.".into()
        } else {
            "Type-check / build the project with the right command for its toolchain (cargo check, go build+vet, tsc --noEmit, ruff, swift build / xcodebuild build, flutter analyze), detected from the project files. Output is filtered to errors and warnings with file:line locations. Pass `target` to narrow it (appended to the command, e.g. `-p mycrate` or a path). Prefer this over running build commands through bash; run it after edits to confirm they compile.".into()
        }
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": {"type": "string", "description": "Optional: appended to the command to narrow it (test name, package, path)"},
                "language": {"type": "string", "description": "Optional: which project language to run when several are detected (typescript, python, go, rust, swift, flutter, dart)"}
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let profiles = detect(&ctx.cwd);
        let want = arg_opt_str(&args, "language").map(str::to_ascii_lowercase);
        let Some(p) = profiles.iter().find(|p| want.as_deref().is_none_or(|w| p.lang.name() == w)).cloned() else {
            return ToolOutput::err(if profiles.is_empty() {
                "No project detected here (looked for Cargo.toml, go.mod, package.json+tsconfig.json, pyproject.toml/requirements.txt, Package.swift/*.xcodeproj, pubspec.yaml). Use bash instead.".to_string()
            } else {
                format!("No {} project here; detected: {}", want.unwrap_or_default(), profiles.iter().map(|p| p.lang.name()).collect::<Vec<_>>().join(", "))
            });
        };
        let mut cmd = self.overrides.clone().unwrap_or_else(|| if self.testing { p.test.clone() } else { p.check.clone() });
        if cmd.contains("$BP_SCHEME") {
            match xcode_scheme(&self.shell, &p, ctx).await {
                Some(s) => cmd = cmd.replace("\"$BP_SCHEME\"", &shell_quote(&s)),
                None => return ToolOutput::err("Could not find an Xcode scheme (xcodebuild -list); run xcodebuild through bash with -scheme."),
            }
        }
        if let Some(t) = arg_opt_str(&args, "target").filter(|t| !t.trim().is_empty()) {
            cmd = format!("{cmd} {t}");
        }
        let timeout = Duration::from_secs(if self.testing { 900 } else { 600 });
        let (out, code, timed_out) = run(&self.shell, &cmd, &p.root, timeout, ctx).await;
        let ok = code == Some(0) && !timed_out;
        let filtered = filter_output(p.lang, &out, self.testing);
        let body = match (&filtered, ok) {
            (Some(f), _) => f.clone(),
            (None, true) => crate::bash::tail(&out, 10, 4096).0,
            (None, false) => crate::bash::tail(&out, 80, 16384).0,
        };
        let status = if timed_out {
            format!("timed out after {}s", timeout.as_secs())
        } else if ok {
            "passed".into()
        } else {
            format!("failed (exit {})", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()))
        };
        let mut text = format!("$ {cmd}\n{} {status}", if self.testing { "test" } else { "check" });
        if !body.trim().is_empty() {
            text.push_str("\n\n");
            text.push_str(body.trim_end());
        }
        let mut o = ToolOutput { text, is_error: !ok, ..Default::default() };
        o.metadata = json!({"command": cmd, "exit": code, "language": p.lang.name()});
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_by_marker_and_lockfile() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[workspace]\nmembers=[]\n").unwrap();
        std::fs::write(d.path().join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        std::fs::write(d.path().join("tsconfig.json"), "{}").unwrap();
        std::fs::write(d.path().join("bun.lock"), "").unwrap();
        std::fs::create_dir_all(d.path().join("node_modules/.bin")).unwrap();
        std::fs::write(d.path().join("node_modules/.bin/tsc"), "").unwrap();
        let p = detect(d.path());
        let rust = p.iter().find(|p| p.lang == Lang::Rust).unwrap();
        assert_eq!(rust.check, "cargo check --workspace --all-targets --message-format=short");
        let ts = p.iter().find(|p| p.lang == Lang::TypeScript).unwrap();
        assert_eq!(ts.check, "bunx tsc --noEmit");
        assert_eq!(ts.test, "bun run test");
        assert!(env_line(&p, d.path()).unwrap().contains("rust (cargo workspace), check: `cargo check --workspace"));
    }

    #[test]
    fn typescript_without_a_local_compiler_never_runs_the_tsc_package() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), "{}").unwrap();
        std::fs::write(d.path().join("tsconfig.json"), "{}").unwrap();
        let ts = detect(d.path()).into_iter().find(|p| p.lang == Lang::TypeScript).unwrap();
        assert_eq!(ts.check, if on_path("tsc") { "tsc --noEmit" } else { "npx -p typescript tsc --noEmit" });
    }

    #[test]
    fn flutter_vs_dart_and_swiftpm() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("pubspec.yaml"), "dependencies:\n  flutter:\n    sdk: flutter\n").unwrap();
        std::fs::write(d.path().join("Package.swift"), "").unwrap();
        let p = detect(d.path());
        assert!(p.iter().any(|p| p.lang == Lang::Flutter && p.check.ends_with("flutter analyze --no-pub") && p.test.ends_with("flutter test --no-pub")));
        assert!(p.iter().any(|p| p.lang == Lang::Swift && p.test == "swift test"));
    }

    #[test]
    fn rust_filter_keeps_errors_and_locations() {
        let out = "   Compiling foo v0.1.0\n    Checking bar\nsrc/main.rs:3:5: error[E0425]: cannot find value `x` in this scope\nerror: could not compile `foo` (bin \"foo\") due to 1 previous error\n";
        let f = filter_output(Lang::Rust, out, false).unwrap();
        assert!(!f.contains("Compiling"));
        assert!(f.contains("src/main.rs:3:5: error[E0425]"));
    }

    #[test]
    fn xcode_filter_drops_the_noise() {
        let out = "CompileSwift normal arm64 /a/B.swift\n/a/B.swift:10:5: error: cannot find 'y' in scope\n    y = 1\n** BUILD FAILED **\n";
        let f = filter_output(Lang::Swift, out, false).unwrap();
        assert_eq!(f, "/a/B.swift:10:5: error: cannot find 'y' in scope\n** BUILD FAILED **");
    }

    #[tokio::test]
    async fn check_tool_runs_a_real_cargo_project() {
        if !on_path("cargo") {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname=\"t\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/main.rs"), "fn main() { let y: u32 = \"s\"; }\n").unwrap();
        let ctx = ToolCtx {
            cwd: d.path().into(),
            session_id: "s".into(),
            call_id: "c".into(),
            cancel: Default::default(),
            steered: Default::default(),
            env: std::sync::Arc::new(Default::default()),
        };
        let t = CheckTool { testing: false, shell: "/bin/sh".into(), overrides: None };
        let o = t.execute(json!({}), &ctx).await;
        assert!(o.is_error, "{}", o.text);
        assert!(o.text.contains("src/main.rs:1:"), "{}", o.text);
        assert!(!o.text.contains("Compiling"), "{}", o.text);
    }
}
