//! Formatting after write and edit, as OpenCode's `format/formatter.ts`
//! does for the six languages bp targets. A formatter runs only when the
//! project opts in where OpenCode requires that (prettier, biome, ruff),
//! plus Swift, which OpenCode lacks and which runs only with a
//! `.swift-format` file so Xcode projects keep their own style.

use crate::lsp::which;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Runs the project's formatter on files the model wrote.
pub struct Formatter;

impl Formatter {
    /// Formats `file` in place; returns the formatter's name if one ran
    /// and succeeded. `before` is the file as it was before this edit: one
    /// that was not formatted then is left alone, so that an edit does not
    /// drag a reformat of the whole file into the diff.
    pub async fn file(&self, file: &Path, before: Option<&str>) -> Option<&'static str> {
        let ext = file.extension()?.to_str()?;
        let dir = file.parent()?;
        let (name, cmd) = command_for(ext, dir)?;
        if let Some(b) = before.filter(|b| !b.is_empty()) {
            if let Some(argv) = stdin_argv(name, &cmd, file, dir) {
                if pipe(&argv, dir, b.as_bytes().to_vec()).await.is_some_and(|f| f != b.as_bytes()) {
                    return None;
                }
            }
        }
        if name == "rustfmt" {
            return rustfmt(&cmd, file, dir).await.then_some(name);
        }
        let argv: Vec<String> = cmd.into_iter().map(|a| if a == "$FILE" { file.to_string_lossy().into_owned() } else { a }).collect();
        let mut child = tokio::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(dir)
            .env("BUN_BE_BUN", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let status = tokio::time::timeout(TIMEOUT, child.wait()).await.ok()?.ok()?;
        status.success().then_some(name)
    }
}

/// The formatter for a file with extension `ext` in `dir`, as argv with a
/// `$FILE` placeholder.
fn command_for(ext: &str, dir: &Path) -> Option<(&'static str, Vec<String>)> {
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    let v = |items: &[&str]| items.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match ext {
        "go" => Some(("gofmt", [vec![s(which("gofmt")?)], v(&["-w", "$FILE"])].concat())),
        "rs" => Some(("rustfmt", vec![s(which("rustfmt")?)])),
        "dart" => Some(("dart", [vec![s(which("dart")?)], v(&["format", "$FILE"])].concat())),
        "py" | "pyi" => {
            if ruff_enabled(dir) {
                return Some(("ruff", [vec![s(which("ruff")?)], v(&["format", "$FILE"])].concat()));
            }
            let uv = which("uv")?;
            uv_has_format(&uv).then(|| ("uv", [vec![s(uv)], v(&["format", "--", "$FILE"])].concat()))
        }
        "swift" => {
            find_up(dir, &[".swift-format"])?;
            Some(("swift-format", [swift_format()?, v(&["-i", "$FILE"])].concat()))
        }
        _ => js_formatter(ext, dir),
    }
}

const JS_EXTS: &[&str] = &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "html", "htm", "css", "scss", "sass", "less", "vue", "svelte", "json", "jsonc", "yaml", "yml", "toml", "xml", "md", "mdx", "graphql", "gql"];

/// prettier when a package.json lists it, otherwise biome when configured
/// (OpenCode runs every enabled formatter; one is enough).
fn js_formatter(ext: &str, dir: &Path) -> Option<(&'static str, Vec<String>)> {
    if !JS_EXTS.contains(&ext) {
        return None;
    }
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    for pkg in ancestors_with(dir, "package.json") {
        let Ok(text) = std::fs::read_to_string(&pkg) else { continue };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let lists = |dep: &str| ["dependencies", "devDependencies"].iter().any(|k| json.get(k).and_then(|d| d.get(dep)).is_some());
        if lists("prettier") {
            if let Some(bin) = node_bin(dir, "prettier") {
                return Some(("prettier", vec![s(bin), "--write".into(), "$FILE".into()]));
            }
        }
    }
    find_up(dir, &["biome.json", "biome.jsonc"])?;
    let bin = node_bin(dir, "biome")?;
    Some(("biome", vec![s(bin), "format".into(), "--write".into(), "$FILE".into()]))
}

/// A package binary from the nearest node_modules/.bin, else PATH.
fn node_bin(dir: &Path, name: &str) -> Option<PathBuf> {
    dir.ancestors().map(|d| d.join("node_modules/.bin").join(name)).find(|p| p.is_file()).or_else(|| which(name))
}

/// OpenCode's test: a ruff config, `[tool.ruff]` in pyproject.toml, or ruff
/// named in the dependency files.
fn ruff_enabled(dir: &Path) -> bool {
    if which("ruff").is_none() {
        return false;
    }
    if find_up(dir, &["ruff.toml", ".ruff.toml"]).is_some() {
        return true;
    }
    if let Some(p) = find_up(dir, &["pyproject.toml"]) {
        if std::fs::read_to_string(p).is_ok_and(|t| t.contains("[tool.ruff]")) {
            return true;
        }
    }
    ["requirements.txt", "pyproject.toml", "Pipfile"]
        .iter()
        .filter_map(|f| find_up(dir, &[f]))
        .any(|p| std::fs::read_to_string(p).is_ok_and(|t| t.contains("ruff")))
}

/// `uv format` exists from uv 0.8; asked once per process.
fn uv_has_format(uv: &Path) -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| {
        std::process::Command::new(uv)
            .args(["format", "--help"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// swift-format on PATH, else the one in the active Xcode toolchain.
fn swift_format() -> Option<Vec<String>> {
    static CMD: OnceLock<Option<String>> = OnceLock::new();
    let bin = CMD.get_or_init(|| {
        if let Some(p) = which("swift-format") {
            return Some(p.to_string_lossy().into_owned());
        }
        let out = std::process::Command::new("xcrun").args(["--find", "swift-format"]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    });
    Some(vec![bin.clone()?, "format".into()])
}

/// rustfmt reads the file from stdin: given a path it would also reformat
/// every module the file declares. The edition comes from the nearest
/// Cargo.toml that names one (a crate's or its workspace's).
/// The formatter reading the source from stdin and writing it to stdout,
/// where it can (dart, uv and swift-format are left out).
fn stdin_argv(name: &str, cmd: &[String], file: &Path, dir: &Path) -> Option<Vec<String>> {
    let f = file.to_string_lossy().into_owned();
    let bin = cmd[0].clone();
    Some(match name {
        "rustfmt" => vec![bin, "--edition".into(), edition(dir), "--emit".into(), "stdout".into()],
        "gofmt" => vec![bin],
        "ruff" => vec![bin, "format".into(), "--stdin-filename".into(), f, "-".into()],
        "prettier" => vec![bin, "--stdin-filepath".into(), f],
        "biome" => vec![bin, "format".into(), "--stdin-file-path".into(), f],
        _ => return None,
    })
}

/// Runs `argv` with `input` on stdin; its stdout if it succeeded.
async fn pipe(argv: &[String], dir: &Path, input: Vec<u8>) -> Option<Vec<u8>> {
    let mut child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(dir)
        .env("BUN_BE_BUN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output()).await.ok()?.ok()?;
    let _ = writer.await;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

fn edition(dir: &Path) -> String {
    ancestors_with(dir, "Cargo.toml").find_map(|p| edition_of(&std::fs::read_to_string(p).ok()?)).unwrap_or_else(|| "2021".into())
}

async fn rustfmt(cmd: &[String], file: &Path, dir: &Path) -> bool {
    let Ok(source) = tokio::fs::read(file).await else { return false };
    let argv = stdin_argv("rustfmt", cmd, file, dir).unwrap_or_default();
    match pipe(&argv, dir, source).await {
        Some(out) => tokio::fs::write(file, out).await.is_ok(),
        None => false,
    }
}

fn edition_of(cargo_toml: &str) -> Option<String> {
    cargo_toml.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("edition")?.trim_start().strip_prefix('=')?;
        let ed = rest.trim().trim_matches('"');
        ed.chars().all(|c| c.is_ascii_digit()).then(|| ed.to_string())
    })
}

/// `dir` and its ancestors that contain `name`, nearest first, stopping
/// before the home directory.
fn ancestors_with<'a>(dir: &'a Path, name: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    dir.ancestors().take_while(move |d| home.as_deref() != Some(*d)).map(move |d| d.join(name)).filter(|p| p.is_file())
}

fn find_up(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|n| ancestors_with(dir, n).next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edition_from_crate_or_workspace() {
        assert_eq!(edition_of("[package]\nname = \"x\"\nedition = \"2024\"\n").as_deref(), Some("2024"));
        assert_eq!(edition_of("[package]\nedition.workspace = true\n"), None);
        assert_eq!(edition_of("[workspace.package]\nedition = \"2021\"\n").as_deref(), Some("2021"));
    }

    #[test]
    fn opt_in_formatters_need_project_config() {
        let d = tempfile::tempdir().unwrap();
        assert!(command_for("swift", d.path()).is_none());
        assert!(command_for("ts", d.path()).is_none());
        assert!(command_for("txt", d.path()).is_none());
    }

    #[tokio::test]
    async fn a_file_that_was_not_formatted_before_the_edit_is_left_alone() {
        // rustup puts a `rustfmt` proxy on PATH even without the component.
        if !std::process::Command::new("rustfmt").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname = \"x\"\nedition = \"2021\"\n").unwrap();
        let f = d.path().join("lib.rs");
        let messy = "fn a( ) {}\nfn b() {}\n";
        std::fs::write(&f, "fn a( ) {}\nfn b() { 1; }\n").unwrap();
        assert_eq!(Formatter.file(&f, Some(messy)).await, None);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "fn a( ) {}\nfn b() { 1; }\n");
        std::fs::write(&f, "fn a() {}\nfn b() {   1; }\n").unwrap();
        assert_eq!(Formatter.file(&f, Some("fn a() {}\nfn b() {}\n")).await, Some("rustfmt"), "it was formatted, so it stays formatted");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "fn a() {}\nfn b() {\n    1;\n}\n");
    }

    #[tokio::test]
    async fn rustfmt_formats_only_the_file() {
        // rustup puts a `rustfmt` proxy on PATH even without the component.
        if !std::process::Command::new("rustfmt").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname = \"x\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(d.path().join("lib.rs"), "mod child;\nasync fn f( ) {  }\n").unwrap();
        std::fs::write(d.path().join("child.rs"), "fn  g( ) {}\n").unwrap();
        assert_eq!(Formatter.file(&d.path().join("lib.rs"), None).await, Some("rustfmt"));
        assert_eq!(std::fs::read_to_string(d.path().join("lib.rs")).unwrap(), "mod child;\nasync fn f() {}\n");
        assert_eq!(std::fs::read_to_string(d.path().join("child.rs")).unwrap(), "fn  g( ) {}\n");
    }

    #[tokio::test]
    async fn gofmt_rewrites_in_place() {
        if which("gofmt").is_none() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.go");
        std::fs::write(&f, "package a\nfunc  F( ) {  }\n").unwrap();
        assert_eq!(Formatter.file(&f, None).await, Some("gofmt"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "package a\n\nfunc F() {}\n");
    }

    #[tokio::test]
    async fn broken_source_is_left_alone() {
        if which("rustfmt").is_none() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.rs");
        std::fs::write(&f, "fn f( {\n").unwrap();
        assert_eq!(Formatter.file(&f, None).await, None);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "fn f( {\n");
    }

    #[tokio::test]
    async fn swift_and_dart_format() {
        let d = tempfile::tempdir().unwrap();
        if swift_format().is_some() {
            let f = d.path().join("a.swift");
            std::fs::write(&f, "func  f( ) {  }\n").unwrap();
            assert_eq!(Formatter.file(&f, None).await, None, "no .swift-format, no formatting");
            std::fs::write(d.path().join(".swift-format"), "{}").unwrap();
            assert_eq!(Formatter.file(&f, None).await, Some("swift-format"));
            assert_eq!(std::fs::read_to_string(&f).unwrap(), "func f() {}\n");
        }
        if which("dart").is_some() {
            let f = d.path().join("a.dart");
            std::fs::write(&f, "void  main( ) {  }\n").unwrap();
            assert_eq!(Formatter.file(&f, None).await, Some("dart"));
            assert_eq!(std::fs::read_to_string(&f).unwrap(), "void main() {}\n");
        }
    }
}
