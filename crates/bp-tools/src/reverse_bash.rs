//! What Reverse Mode lets bash run. Before the Startup Gate is locked, only
//! read-only probes: every command of the line must be on a list (with its
//! arguments checked where a command can also write), output may go only
//! to /dev/null, `.bp/reverse/` or a temp dir, and nothing whose commands
//! cannot be read here (`$(…)`, backticks, `sh -c`, `eval`, `xargs`) runs.
//! A list of what is allowed, unlike one of what is not, cannot be got
//! round by a flag order or a wrapper. After a circuit breaker trips, the
//! dynamic-injection CLIs (frida and kin) are refused, wrappers included.

use std::path::Path;

/// One command of a shell line: its words, and where its output goes.
#[derive(Debug, Default)]
struct Command {
    words: Vec<String>,
    writes: Vec<String>,
}

#[derive(Debug, Default)]
struct Line {
    commands: Vec<Command>,
    /// `$(…)` or backticks: commands this parser does not see.
    opaque: bool,
}

/// Words being read into a line.
#[derive(Default)]
struct Reader {
    line: Line,
    cmd: Command,
    word: String,
    in_word: bool,
    /// The next word is a redirect's target (`Some(true)`: output).
    target: Option<bool>,
    /// The next word is a here-document's delimiter.
    heredoc_next: bool,
    heredocs: Vec<String>,
}

impl Reader {
    fn end_word(&mut self) {
        if !self.in_word {
            return;
        }
        let w = std::mem::take(&mut self.word);
        self.in_word = false;
        if std::mem::take(&mut self.heredoc_next) {
            self.heredocs.push(w.trim_start_matches('-').to_string());
            return;
        }
        match self.target.take() {
            Some(true) => self.cmd.writes.push(w),
            Some(false) => {}
            None => self.cmd.words.push(w),
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.cmd.words.is_empty() || !self.cmd.writes.is_empty() {
            self.line.commands.push(std::mem::take(&mut self.cmd));
        }
    }
}

/// A shell line split into commands: quotes, escapes, comments, redirects
/// and here-documents handled; enough of sh to see what runs and what is
/// written, not to run it.
fn parse(src: &str) -> Line {
    let chars: Vec<char> = src.chars().collect();
    let mut r = Reader::default();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' => r.end_word(),
            '\n' => {
                r.end_command();
                // Here-document bodies are data, not commands.
                for delim in std::mem::take(&mut r.heredocs) {
                    loop {
                        let start = i + 1;
                        if start >= chars.len() {
                            i = chars.len();
                            break;
                        }
                        let end = chars[start..].iter().position(|&c| c == '\n').map_or(chars.len(), |p| start + p);
                        let body: String = chars[start..end].iter().collect();
                        i = end;
                        if body.trim() == delim {
                            break;
                        }
                    }
                }
            }
            ';' | '|' | '(' | ')' => r.end_command(),
            '&' => {
                if chars.get(i + 1) == Some(&'>') {
                    r.end_word();
                    i += 1;
                    if chars.get(i + 1) == Some(&'>') {
                        i += 1;
                    }
                    r.target = Some(true);
                } else {
                    r.end_command();
                }
            }
            '>' => {
                // `2>`: the fd number is not a r.word.
                if r.in_word && r.word.chars().all(|c| c.is_ascii_digit()) {
                    r.word.clear();
                    r.in_word = false;
                }
                r.end_word();
                if matches!(chars.get(i + 1), Some('>') | Some('|')) {
                    i += 1;
                }
                // `>&2`, `2>&1`: a descriptor, no file.
                if chars.get(i + 1) == Some(&'&') {
                    i += 1;
                    while chars.get(i + 1).is_some_and(|c| c.is_ascii_digit() || *c == '-') {
                        i += 1;
                    }
                } else {
                    r.target = Some(true);
                }
            }
            '<' => {
                r.end_word();
                if chars.get(i + 1) == Some(&'<') {
                    i += 1;
                    if chars.get(i + 1) == Some(&'<') {
                        // Here-string: its word is data.
                        i += 1;
                        r.target = Some(false);
                    } else {
                        r.heredoc_next = true;
                    }
                } else {
                    r.target = Some(false);
                }
            }
            '#' if !r.in_word => {
                while i + 1 < chars.len() && chars[i + 1] != '\n' {
                    i += 1;
                }
            }
            '\'' => {
                r.in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    r.word.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                r.in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    match chars[i] {
                        '\\' if i + 1 < chars.len() => {
                            i += 1;
                            r.word.push(chars[i]);
                        }
                        '`' => r.line.opaque = true,
                        '$' if chars.get(i + 1) == Some(&'(') => r.line.opaque = true,
                        ch => r.word.push(ch),
                    }
                    i += 1;
                }
            }
            '`' => r.line.opaque = true,
            '$' if chars.get(i + 1) == Some(&'(') => r.line.opaque = true,
            '\\' => {
                r.in_word = true;
                if let Some(&n) = chars.get(i + 1) {
                    if n != '\n' {
                        r.word.push(n);
                    }
                    i += 1;
                }
            }
            _ => {
                r.in_word = true;
                r.word.push(c);
            }
        }
        i += 1;
    }
    r.end_command();
    r.line
}

fn base(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

/// The command's words without what only sets up how it runs: variable
/// assignments, `env`, `time`, `nice`, `nohup`, `timeout <d>`, `exec`.
fn unwrap(words: &[String]) -> &[String] {
    let mut w = words;
    loop {
        match w.first().map(|s| s.as_str()) {
            Some(s) if s.contains('=') && !s.starts_with('-') && !s.starts_with('=') => w = &w[1..],
            Some("env" | "time" | "nohup" | "exec") => w = &w[1..],
            Some("nice") => {
                w = &w[1..];
                if w.first().is_some_and(|a| a == "-n") {
                    w = &w[w.len().min(2)..];
                }
            }
            Some("timeout") => {
                w = &w[1..];
                while w.first().is_some_and(|a| a.starts_with('-')) {
                    w = &w[1..];
                }
                w = &w[w.len().min(1)..];
            }
            _ => return w,
        }
    }
}

const VERSION_FLAGS: &[&str] = &["--version", "-version", "-V", "-v", "version", "--help", "-h", "help"];

/// Commands that only read, whatever their arguments.
const READS: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "file", "strings", "otool", "nm", "objdump", "readelf", "ldd", "xxd", "hexdump", "od", "md5",
    "md5sum", "shasum", "sha1sum", "sha256sum", "grep", "egrep", "fgrep", "rg", "stat", "du", "df", "ps", "pgrep", "lsof", "uname",
    "sw_vers", "whoami", "id", "pwd", "echo", "printf", "which", "type", "whereis", "date", "printenv", "tree", "sort", "uniq", "cut",
    "tr", "column", "diff", "cmp", "comm", "basename", "dirname", "realpath", "readlink", "jq", "zipinfo", "aapt", "aapt2",
    "dyld_info", "vtool", "nslookup", "dig", "host", "true", "false", "test", "[", "arch",
];

/// Why `words` (one command, unwrapped) is not a read-only probe.
fn not_read_only(words: &[String], cwd: &Path) -> Option<String> {
    let head = base(&words[0]);
    let args = &words[1..];
    if !args.is_empty() && args.iter().all(|a| VERSION_FLAGS.contains(&a.as_str())) {
        return None;
    }
    let has = |flags: &[&str]| args.iter().any(|a| flags.contains(&a.as_str()));
    let refuse = |what: &str| Some(format!("`{head}` {what}"));
    match head {
        h if READS.contains(&h) => None,
        "command" if args.first().is_some_and(|a| a == "-v" || a == "-V") => None,
        "find" if has(&["-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls"]) => refuse("with an action that runs or writes"),
        "find" => None,
        "fd" if has(&["-x", "-X", "--exec", "--exec-batch"]) => refuse("with --exec"),
        "fd" => None,
        "sed" if args.iter().any(|a| a.starts_with("-i") || a.starts_with("--in-place")) => refuse("in place"),
        "sed" => None,
        "yq" if has(&["-i", "--inplace"]) => refuse("in place"),
        "yq" => None,
        "tee" => args.iter().filter(|a| !a.starts_with('-')).find(|a| !draft_or_null(a, cwd)).map(|a| format!("`tee` to `{a}`")),
        "unzip" if !has(&["-d", "-o"]) && args.iter().any(|a| a.starts_with('-') && a.chars().any(|c| "lZtpv".contains(c))) => None,
        "tar" if args.first().is_some_and(|a| a.contains('t') && !a.contains('x') && !a.contains('c')) => None,
        "lipo" if has(&["-info", "-archs", "-detailed_info", "-verify_arch"]) => None,
        "plutil" if has(&["-p", "-lint", "-help"]) => None,
        "codesign" if has(&["-d", "-dv", "-dvv", "-dvvv", "--display", "-v", "--verify"]) && !has(&["-s", "--sign", "-f", "--force", "--remove-signature"]) => None,
        "git" if git_reads(args) => None,
        "git" => refuse("other than status, log, diff, show and the like"),
        "adb" if adb_reads(args) => None,
        "adb" => refuse("other than a read (devices, getprop, pm list, dumpsys, logcat -d, ls, cat)"),
        _ => refuse("is not a read-only probe"),
    }
}

fn git_reads(args: &[String]) -> bool {
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let flags_only = rest.iter().all(|a| a.starts_with('-'));
    match args.first().map(String::as_str) {
        Some("status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "describe" | "blame" | "grep" | "shortlog" | "cat-file") => true,
        Some("remote") => rest.is_empty() || rest == ["-v"],
        Some("branch") => flags_only && !rest.iter().any(|a| matches!(*a, "-d" | "-D" | "-m" | "-M" | "-c" | "-C" | "--delete" | "--move")),
        Some("tag") => rest.is_empty() || rest.iter().any(|a| matches!(*a, "-l" | "--list")),
        Some("config") => rest.iter().any(|a| matches!(*a, "--get" | "--get-all" | "--list" | "-l")),
        _ => false,
    }
}

fn adb_reads(args: &[String]) -> bool {
    let mut a = args;
    // Global options: which device, which server.
    while let Some(f) = a.first() {
        match f.as_str() {
            "-s" | "-t" | "-H" | "-P" | "-L" => a = &a[a.len().min(2)..],
            "-d" | "-e" | "-a" => a = &a[1..],
            _ => break,
        }
    }
    let w: Vec<&str> = a.iter().map(String::as_str).collect();
    match w.as_slice() {
        ["devices", ..] | ["version"] | ["get-state"] | ["get-serialno"] | ["get-devpath"] => true,
        ["logcat", rest @ ..] => rest.contains(&"-d"),
        ["shell", "getprop", ..] | ["shell", "dumpsys", ..] | ["shell", "ps", ..] | ["shell", "ls", ..] | ["shell", "cat", ..] | ["shell", "id"] | ["shell", "uname", ..] | ["shell", "df", ..] => true,
        ["shell", "pm", "list" | "path" | "dump", ..] => true,
        ["shell", "settings", "get" | "list", ..] => true,
        _ => false,
    }
}

fn draft_or_null(path: &str, cwd: &Path) -> bool {
    path == "/dev/null" || path == "/dev/stdout" || path == "/dev/stderr" || crate::reverse::is_reverse_draft_path(path, cwd)
}

/// Before the gate: `Err` says why `command` is not a read-only probe.
pub(crate) fn read_only(command: &str, cwd: &Path) -> Result<(), String> {
    let line = parse(command);
    if line.opaque {
        return Err("`$(…)` and backticks hide the commands they run".into());
    }
    for c in &line.commands {
        if let Some(t) = c.writes.iter().find(|t| !draft_or_null(t, cwd)) {
            return Err(format!("it writes to `{t}`"));
        }
        let words = unwrap(&c.words);
        if words.is_empty() {
            continue;
        }
        if matches!(base(&words[0]), "sh" | "bash" | "zsh" | "dash" | "eval" | "xargs" | "sudo" | "su" | "source" | ".") {
            return Err(format!("`{}` runs commands that cannot be checked here", base(&words[0])));
        }
        if let Some(why) = not_read_only(words, cwd) {
            return Err(why);
        }
    }
    Ok(())
}

/// The dynamic-injection CLI `command` runs, if any (`sh -c`, `sudo` and the
/// like looked through).
pub(crate) fn injection(command: &str) -> Option<String> {
    const INJECT: &[&str] = &["frida", "frida-trace", "frida-inject", "objection", "cycript"];
    for c in parse(command).commands {
        let mut words = unwrap(&c.words);
        while words.first().is_some_and(|w| matches!(base(w), "sudo" | "command")) {
            words = unwrap(&words[1..]);
        }
        let Some(head) = words.first().map(|w| base(w)) else { continue };
        if INJECT.contains(&head) {
            return Some(head.to_string());
        }
        if matches!(head, "sh" | "bash" | "zsh" | "dash") {
            if let Some(i) = words.iter().position(|w| w == "-c" || w == "-lc") {
                if let Some(found) = words.get(i + 1).and_then(|s| injection(s)) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(cmd: &str) -> bool {
        read_only(cmd, Path::new("/work")).is_ok()
    }

    #[test]
    fn read_only_probes_pass_before_the_gate() {
        for cmd in [
            "file app.apk && unzip -l app.apk | head -50",
            "strings libapp.so | grep frida-server",
            "which mitmproxy; file ./frida-server",
            "frida --version && adb devices",
            "adb -s emulator-5554 shell getprop ro.build.version.sdk",
            "adb logcat -d | tail -100 > /dev/null 2>&1",
            "otool -L App.app/App | sort",
            "rg -n 'sign' src > .bp/reverse/hits.txt",
            "git log --oneline -5 && git status",
            "codesign -dv --verbose=4 App.app",
            "cat <<'EOF' > /tmp/notes.txt\nfrida -U -f com.x\nEOF",
            "FOO=1 timeout 5 ls -la # list",
        ] {
            assert!(ok(cmd), "{cmd}: {:?}", read_only(cmd, Path::new("/work")));
        }
    }

    #[test]
    fn writes_injection_and_device_changes_do_not_pass() {
        for cmd in [
            "cat > client.py <<EOF\nprint(1)\nEOF",
            "echo x >> src/main.rs",
            "sed -i '' 's/a/b/' client.py",
            "cp hook.js lib/",
            "python3 -c \"open('client.py','w').write('x')\"",
            "adb -s emulator-5554 install x.apk",
            "adb shell am start com.x/.Main",
            "bash -c \"frida -U -f com.x\"",
            "(frida -U -f com.x -l hook.js)",
            "frida -U -f com.x",
            "ls $(cat list)",
            "find . -name '*.so' -exec rm {} \\;",
            "git checkout -- .",
            "tee client.py < x",
            "xargs rm < files",
        ] {
            assert!(!ok(cmd), "{cmd} should be refused");
        }
    }

    #[test]
    fn injection_is_found_through_wrappers() {
        assert_eq!(injection("sudo frida -U -l hook.js").as_deref(), Some("frida"));
        assert_eq!(injection("timeout 30 bash -c 'objection -g com.x explore'").as_deref(), Some("objection"));
        assert_eq!(injection("(frida-trace -U -i open com.x)").as_deref(), Some("frida-trace"));
        assert_eq!(injection("strings libapp.so | grep frida"), None);
        assert_eq!(injection("frida-ps -U"), None);
    }
}
