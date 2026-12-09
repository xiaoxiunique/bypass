#!/usr/bin/env python3
"""Run the evaluation set against bp and other coding agents.

Each run gets a fresh git copy of the task's repo, the agent runs headless
with the task prompt, then the task's verify.sh decides pass/fail. Wall
time, peak memory (RSS of the agent's own processes, sampled) and tokens
(from the agent's JSON events) are recorded.

Agents are `name[:model]` (name: bp, claude, codex, agy, opencode); a bare
name uses BENCH_MODEL. bp's model is `provider/model`, the others' as they
name it. Compare agents on the same model, through the same endpoint:

    BENCH_BP_PROVIDERS=bench-providers.toml \
      bench/run.py --runs 3 --agents bp:relay/claude-sonnet-5-5,claude:claude-sonnet-5-5

where bench-providers.toml gives bp the endpoint Claude Code uses (keep it
out of the repository, it holds a key):

    [provider.relay]
    api = "anthropic"
    base_url = "https://relay.example/v1"
    api_key = "..."
    models = ["claude-sonnet-5-5"]

Every agent runs from a clean profile built for the run (see `profiles`):
the auth and providers it needs to reach the model, and none of the user's
own instructions, plugins, hooks, skills or MCP servers. bp's providers are
those of ~/.config/bp/config.toml plus BENCH_BP_PROVIDERS'.

Environment: BENCH_MODEL (the model of a bare agent name), BENCH_TIMEOUT
(seconds a run may take, 600), BENCH_BP_PROVIDERS, BENCH_AGY_PROXY (a proxy
for agy), BENCH_TRACE (a folder to keep every run's event stream in),
BP_BIN (the bp binary, target/release/bp).
"""
import argparse
import atexit
import concurrent.futures as cf
import ctypes
import hashlib
import fnmatch
import json
import os
import shutil
import subprocess
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
TASKS = ROOT / "tasks"
BP = os.environ.get("BP_BIN", str(ROOT.parent / "target" / "release" / "bp"))
MODEL = os.environ.get("BENCH_MODEL", "")
TIMEOUT = int(os.environ.get("BENCH_TIMEOUT", "600"))
HOME = Path.home()
# Stale bytecode once made a task pass with no fix at all.
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"


def split_agent(spec):
    name, _, model = spec.partition(":")
    return name, model or MODEL


def agent_cmd(name, model, prompt):
    if name == "bp":
        return [BP, "-p", prompt, "--json", "--model", model]
    if name == "opencode":
        return ["opencode", "run", "--auto", "--format", "json", "--model", model, prompt]
    if name == "claude":
        return ["claude", "-p", prompt, "--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions", "--model", model]
    if name == "codex":
        return ["codex", "exec", "--json", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", "-m", model, prompt]
    if name == "agy":
        return ["agy", "-p", prompt, "--output-format", "json", "--dangerously-skip-permissions", "--model", model]
    raise SystemExit(f"unknown agent {name}")


def tokens_from(name, out):
    """Input counts every input token, cached or not; cache_read is the
    cached part of it. Output counts reasoning once: bp's and Codex's
    reasoning counts are part of their output count (as in the APIs they
    come from), OpenCode's and agy's are separate from it."""
    t = {"input": 0, "cache_read": 0, "output": 0}
    steps = 0
    for line in out.splitlines():
        try:
            ev = json.loads(line)
        except Exception:
            continue
        if not isinstance(ev, dict):
            continue
        if name == "bp" and ev.get("type") == "turn_end":
            u = ev.get("usage", {})
            t["input"] += u.get("input", 0) + u.get("cache_read", 0) + u.get("cache_write", 0)
            t["cache_read"] += u.get("cache_read", 0)
            t["output"] += u.get("output", 0)
            steps += ev.get("steps", 0)
        elif name == "opencode":
            part = ev.get("part") or {}
            if ev.get("type") == "step_finish" or part.get("type") == "step-finish":
                u = part.get("tokens") or ev.get("tokens") or {}
                cache = u.get("cache") or {}
                t["input"] += u.get("input", 0) + cache.get("read", 0) + cache.get("write", 0)
                t["cache_read"] += cache.get("read", 0)
                t["output"] += u.get("output", 0) + u.get("reasoning", 0)
                steps += 1
        elif name == "claude" and ev.get("type") == "result":
            u = ev.get("usage", {})
            t["input"] = u.get("input_tokens", 0) + u.get("cache_creation_input_tokens", 0) + u.get("cache_read_input_tokens", 0)
            t["cache_read"] = u.get("cache_read_input_tokens", 0)
            t["output"] = u.get("output_tokens", 0)
            steps = ev.get("num_turns", 0)
        elif name == "codex":
            if ev.get("type") == "turn.completed":
                u = ev.get("usage", {})
                t["input"] += u.get("input_tokens", 0) + u.get("cache_write_input_tokens", 0)
                t["cache_read"] += u.get("cached_input_tokens", 0)
                t["output"] += u.get("output_tokens", 0)
            elif ev.get("type") == "item.completed" and (ev.get("item") or {}).get("type") not in ("agent_message", "reasoning", "error"):
                steps += 1
        elif name == "agy" and "usage" in ev:
            u = ev["usage"]
            t["input"] = u.get("input_tokens", 0) + u.get("cache_read_tokens", 0)
            t["cache_read"] = u.get("cache_read_tokens", 0)
            t["output"] = u.get("output_tokens", 0) + u.get("thinking_tokens", 0)
            steps = ev.get("num_turns", 0)
    return t, steps


def tree_hash(root):
    h = hashlib.sha256()
    for p in sorted(root.rglob("*")):
        if p.is_file() and "__pycache__" not in p.parts:
            h.update(str(p.relative_to(root)).encode())
            h.update(p.read_bytes())
    return h.hexdigest()


def is_lsp(args):
    exe = os.path.basename(args.split(" ", 1)[0])
    return exe in ("rust-analyzer", "gopls", "sourcekit-lsp") or "language-server" in args or "langserver" in args


_libproc = ctypes.CDLL("/usr/lib/libproc.dylib")


def exe_path(pid):
    """The executable a process runs, resolved (ps shows argv[0] as given)."""
    buf = ctypes.create_string_buffer(4096)
    return buf.value.decode(errors="replace") if _libproc.proc_pidpath(pid, buf, 4096) > 0 else ""


def install_root(exe):
    """The installed package an executable belongs to, and its platform
    siblings (npm ships native binaries as `<pkg>-<platform>` packages)."""
    p = Path(os.path.realpath(exe))
    parts = p.parts
    if "node_modules" in parts:
        i = len(parts) - 1 - parts[::-1].index("node_modules")
        n = 2 if parts[i + 1].startswith("@") else 1
        root = Path(*parts[:i + 1 + n])
        return [root] + sorted(root.parent.glob(root.name + "-*"))
    for marker in ("Cellar", "Caskroom"):
        if marker in parts:
            i = parts.index(marker)
            return [Path(*parts[:i + 3])]
    return [p]


def agent_rss_kb(root, roots):
    """RSS of root's process tree as (agent, language servers). Agent: the
    processes running the agent's own installed files (`roots`; a JS runtime
    counts when its script is there). Language servers apart, since bp starts
    them for diagnostics and the others do not. The rest is the task's
    toolchain (cargo, flutter, …), run by the agent's tools: not counted.
    Shells cannot mark that line, as `sh -c` execs into the command."""
    ps = subprocess.run(["ps", "-axo", "pid=,ppid=,rss=,args="], capture_output=True, text=True).stdout
    kids, info = {}, {}
    for line in ps.splitlines():
        f = line.split(None, 3)
        if len(f) < 4:
            continue
        pid, ppid, rss = int(f[0]), int(f[1]), int(f[2])
        kids.setdefault(ppid, []).append(pid)
        info[pid] = (rss, f[3])
    inside = lambda s: any(s.startswith(r) for r in roots)
    agent, lsp, stack = 0, 0, [root]
    while stack:
        pid = stack.pop()
        if pid not in info:
            continue
        rss, args = info[pid]
        exe = exe_path(pid)
        if pid == root or inside(exe) or (os.path.basename(exe) in ("node", "bun") and any(inside(os.path.realpath(a)) for a in args.split()[1:3])):
            agent += rss
        elif is_lsp(args):
            lsp += rss
        stack += kids.get(pid, [])
    return agent, lsp


def roots_for(name):
    exe = BP if name == "bp" else shutil.which(name)
    return [str(r) for r in install_root(exe)] if exe else []


def section(text, prefix):
    """The `[prefix…]` tables of a TOML file, as written."""
    out, keep = [], False
    for line in text.splitlines():
        if line.startswith("["):
            keep = line.startswith(prefix)
        if keep:
            out.append(line)
    return "\n".join(out)


def proxy_env():
    """agy through BENCH_AGY_PROXY (`http://host:port`) when set, for where
    Google is reached through a proxy."""
    p = os.environ.get("BENCH_AGY_PROXY", "").strip()
    return {"http_proxy": p, "https_proxy": p, "HTTP_PROXY": p, "HTTPS_PROXY": p} if p else {}


def profiles(tmp):
    """Per-agent environment pointing each one at a clean config."""
    env = {}
    d = tmp / "bp"
    d.mkdir()
    text = (HOME / ".config/bp/config.toml").read_text()
    # The default model only matters to an interactive session (resources.py).
    cfg = "\n".join(l for l in text.split("\n[", 1)[0].splitlines() if l.split("=")[0].strip() == "model")
    # Skills come from the user's home (~/.claude/skills and the like), as
    # the other agents' would: none, like theirs in a clean profile.
    cfg += "\nskills = false\n\n" + section(text, "[provider.")
    extra = os.environ.get("BENCH_BP_PROVIDERS")
    if extra:
        cfg += "\n\n" + Path(extra).read_text()
    (d / "config.toml").write_text(cfg + "\n")
    # Found first, so bp does not fall back to ~/.claude/CLAUDE.md.
    (d / "AGENTS.md").write_text("")
    # One state dir for the whole run, as the other agents keep one config
    # dir: bp names paths under it in its prompt (the bash tool's scratch
    # dir), so a fresh one per task would change the prefix every run and
    # keep sessions from sharing the prompt cache, which a user's ~/.bp does.
    env["bp"] = {"BP_CONFIG_DIR": str(d), "BP_HOME": str(tmp / "bp-home")}
    s = HOME / ".claude/settings.json"
    if s.exists():
        d = tmp / "claude"
        d.mkdir()
        (d / "settings.json").write_text(json.dumps({"env": json.loads(s.read_text()).get("env", {}), "skipDangerousModePermissionPrompt": True}))
        env["claude"] = {"CLAUDE_CONFIG_DIR": str(d)}
    c = HOME / ".codex/config.toml"
    if c.exists():
        d = tmp / "codex"
        d.mkdir()
        text = c.read_text()
        top = [l for l in text.split("\n[", 1)[0].splitlines() if l.split("=")[0].strip() in ("model_provider", "experimental_bearer_token")]
        (d / "config.toml").write_text("\n".join(top) + "\n\n" + section(text, "[model_providers.") + "\n")
        if (HOME / ".codex/auth.json").exists():
            shutil.copy(HOME / ".codex/auth.json", d / "auth.json")
        env["codex"] = {"CODEX_HOME": str(d)}
    d = tmp / "opencode"
    (d / "opencode").mkdir(parents=True)
    (d / "opencode/opencode.json").write_text('{"$schema": "https://opencode.ai/config.json"}\n')
    env["opencode"] = {"XDG_CONFIG_HOME": str(d), "OPENCODE_DISABLE_CLAUDE_CODE": "1"}
    # agy keeps its login in ~/.gemini next to GEMINI.md, skills and MCP:
    # a home of its own with only the login files (and ~/Library, where the
    # rest of its sign-in lives), settings without MCP servers.
    g = HOME / ".gemini"
    if g.exists():
        d = tmp / "agy-home"
        (d / ".gemini/antigravity").mkdir(parents=True)
        (d / "Library").symlink_to(HOME / "Library")
        for f in ("oauth_creds.json", "google_accounts.json", "user_id", "antigravity/antigravity-oauth-token", "antigravity/installation_id"):
            if (g / f).exists():
                shutil.copy(g / f, d / ".gemini" / f)
        if (g / "settings.json").exists():
            s = json.loads((g / "settings.json").read_text())
            s.pop("mcpServers", None)
            (d / ".gemini/settings.json").write_text(json.dumps(s))
        env["agy"] = {"HOME": str(d), **proxy_env()}
    return env


PROFILES = {}


def env_for(work, name=None):
    # `opencode run` takes its project root from $PWD before the process
    # cwd (cli/cmd/run.ts). An inherited PWD pointed it at this repo, where
    # it "fixed" the task sources themselves.
    env = dict(os.environ)
    env["PWD"] = str(work)
    # Keep benchmark sessions out of the real history (~/.bp).
    env["BP_HOME"] = str(Path(str(work) + ".bp-home"))
    env.pop("OLDPWD", None)
    env.update(PROFILES.get(name, {}))
    return env


def run_one(spec, task, n):
    name, model = split_agent(spec)
    work = Path(tempfile.mkdtemp(prefix=f"bench-{name}-{task}-"))
    shutil.copytree(TASKS / task / "repo", work, dirs_exist_ok=True,
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "target", "node_modules", "Cargo.lock", ".dart_tool", ".build", "build"))
    git = ["git", "-c", "user.email=b@b", "-c", "user.name=bench"]
    subprocess.run(["git", "init", "-q"], cwd=work, check=True)
    subprocess.run(["git", "add", "-A"], cwd=work, check=True)
    subprocess.run(git + ["commit", "-qm", "init"], cwd=work, check=True)
    prompt = (TASKS / task / "prompt.txt").read_text().strip()
    out_f, err_f = tempfile.TemporaryFile("w+"), tempfile.TemporaryFile("w+")
    t0 = time.time()
    p = subprocess.Popen(agent_cmd(name, model, prompt), cwd=work, env=env_for(work, name), stdin=subprocess.DEVNULL, stdout=out_f, stderr=err_f, text=True, start_new_session=True)
    peak, done, roots = [0, 0], threading.Event(), roots_for(name)

    def sample():
        while not done.is_set():
            agent, lsp = agent_rss_kb(p.pid, roots)
            peak[0], peak[1] = max(peak[0], agent), max(peak[1], lsp)
            done.wait(.2)
    th = threading.Thread(target=sample, daemon=True)
    th.start()
    try:
        code = p.wait(timeout=TIMEOUT)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
        code = -1
    wall = time.time() - t0
    done.set()
    th.join()
    # Whatever the agent left running (language servers, background shells).
    try:
        os.killpg(p.pid, 9)
    except OSError:
        pass
    out_f.seek(0)
    err_f.seek(0)
    out, err = out_f.read(), err_f.read()
    if os.environ.get("BENCH_TRACE"):
        d = Path(os.environ["BENCH_TRACE"])
        d.mkdir(parents=True, exist_ok=True)
        (d / f"{name}-{model.replace('/', '_')}-{task}-{n}.jsonl").write_text(out)
    v = subprocess.run(["sh", str(TASKS / task / "verify.sh")], cwd=work, env=env_for(work), capture_output=True, text=True, timeout=600)
    toks, steps = tokens_from(name, out)
    res = {
        "agent": spec, "task": task, "run": n, "pass": v.returncode == 0, "exit": code,
        "wall_s": round(wall, 1), "peak_mb": round(peak[0] / 1024, 1), "lsp_mb": round(peak[1] / 1024, 1),
        "steps": steps, "tokens": toks, "verify_tail": (v.stdout + v.stderr)[-400:],
        "agent_err_tail": err[-400:] if code else "",
    }
    shutil.rmtree(work, ignore_errors=True)
    shutil.rmtree(str(work) + ".bp-home", ignore_errors=True)
    return res


def pin_binary():
    """Run a copy of bp: rebuilding target/release mid-run once made 18 runs
    exit 127 (command not found)."""
    global BP
    src = Path(BP)
    if src.exists():
        dst = Path(tempfile.gettempdir()) / f"bench-bp-{os.getpid()}"
        shutil.copy2(src, dst)
        BP = str(dst)


def median(xs):
    xs = sorted(xs)
    return xs[len(xs) // 2] if xs else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--agents", default="bp")
    ap.add_argument("--tasks", default="*")
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--out", default=str(ROOT / "results"))
    a = ap.parse_args()
    specs = a.agents.split(",")
    if any(not split_agent(s)[1] for s in specs):
        raise SystemExit("give every agent a model (name:model) or set BENCH_MODEL=<model>")
    if any(split_agent(s)[0] == "bp" for s in specs):
        pin_binary()
    tmp = Path(tempfile.mkdtemp(prefix="bench-profiles-"))
    atexit.register(shutil.rmtree, tmp, True)
    PROFILES.update(profiles(tmp))
    tasks = sorted(t.name for t in TASKS.iterdir() if t.is_dir() and any(fnmatch.fnmatch(t.name, g) for g in a.tasks.split(",")))
    before = tree_hash(TASKS)
    jobs = [(s, t, n) for n in range(a.runs) for t in tasks for s in specs]
    results = []
    with cf.ThreadPoolExecutor(a.jobs) as ex:
        for r in ex.map(lambda j: run_one(*j), jobs):
            if tree_hash(TASKS) != before:
                raise SystemExit(f"ABORT: task sources changed during {r['agent']} {r['task']}; results are invalid (git status bench/)")
            mark = "PASS" if r["pass"] else "FAIL"
            print(f"{r['agent']:34} {r['task']:18} #{r['run']} {mark}  {r['wall_s']:6.1f}s  {r['peak_mb']}MB (+lsp {r['lsp_mb']}MB)  steps={r['steps']} tok={r['tokens']}", flush=True)
            results.append(r)
    Path(a.out).mkdir(exist_ok=True)
    stamp = time.strftime("%Y%m%d-%H%M%S")
    (Path(a.out) / f"{stamp}.json").write_text(json.dumps(results, indent=1))
    print("\nsummary:")
    for s in specs:
        rs = [r for r in results if r["agent"] == s]
        if not rs:
            continue
        passed = sum(r["pass"] for r in rs)
        tin = median([r["tokens"]["input"] for r in rs])
        tout = median([r["tokens"]["output"] for r in rs])
        print(f"  {s:34} pass {passed}/{len(rs)}  median {median([r['wall_s'] for r in rs])}s  peak mem median {median([r['peak_mb'] for r in rs])}MB max {max(r['peak_mb'] for r in rs)}MB (+lsp max {max(r['lsp_mb'] for r in rs)}MB)  tokens/task in {tin} out {tout}")


if __name__ == "__main__":
    main()
