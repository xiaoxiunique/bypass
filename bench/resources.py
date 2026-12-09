#!/usr/bin/env python3
"""What each agent costs before it does any work: install size, startup
time, and the memory of an idle interactive session. No model is called.

    bench/resources.py [--agents bp,claude,codex,agy,opencode] [--trials 3]

Agents run from the same clean profiles as run.py. Memory is RSS of the
agent's own processes (run.agent_rss_kb), 8 s after start, in a 120x40
pseudo-terminal, in an empty git repository.
"""
import argparse
import atexit
import fcntl
import os
import pty
import shutil
import struct
import subprocess
import tempfile
import termios
import threading
import time
from pathlib import Path

import run

BIN = {"bp": "bp", "claude": "claude", "codex": "codex", "agy": "agy", "opencode": "opencode"}


def size_mb(paths):
    kb = 0
    for p in paths:
        kb += int(subprocess.run(["du", "-sk", str(p)], capture_output=True, text=True).stdout.split()[0])
    return round(kb / 1024, 1)


def startup_ms(exe, env, n=10):
    ts = []
    for _ in range(n):
        t0 = time.perf_counter()
        subprocess.run([exe, "--version"], env=env, capture_output=True)
        ts.append((time.perf_counter() - t0) * 1000)
    return round(run.median(ts))


def idle_mb(exe, env, roots, wait=8.0):
    work = Path(tempfile.mkdtemp(prefix="bench-idle-"))
    subprocess.run(["git", "init", "-q"], cwd=work, check=True)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    env = {**env, "TERM": "xterm-256color", "PWD": str(work), "BP_HOME": str(work) + ".bp-home"}
    p = subprocess.Popen([exe], cwd=work, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
    os.close(slave)
    stop = threading.Event()

    def drain():
        # A full pty would block the TUI.
        while not stop.is_set():
            try:
                if not os.read(master, 65536):
                    break
            except OSError:
                break
    threading.Thread(target=drain, daemon=True).start()
    time.sleep(wait)
    agent, lsp = run.agent_rss_kb(p.pid, [str(r) for r in roots])
    alive = p.poll() is None
    stop.set()
    try:
        os.killpg(p.pid, 9)
    except ProcessLookupError:
        pass
    p.wait()
    os.close(master)
    shutil.rmtree(work, ignore_errors=True)
    shutil.rmtree(str(work) + ".bp-home", ignore_errors=True)
    return round((agent + lsp) / 1024, 1) if alive else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--agents", default="bp,claude,codex,agy,opencode")
    ap.add_argument("--trials", type=int, default=3)
    a = ap.parse_args()
    tmp = Path(tempfile.mkdtemp(prefix="bench-profiles-"))
    atexit.register(shutil.rmtree, tmp, True)
    profiles = run.profiles(tmp)
    print(f"{'agent':10} {'version':28} {'install MB':>10} {'startup ms':>10} {'idle MB':>8}  measured")
    for name in a.agents.split(","):
        exe = shutil.which(BIN[name])
        if not exe:
            print(f"{name:10} not installed")
            continue
        env = {**os.environ, **profiles.get(name, {})}
        version = subprocess.run([exe, "--version"], env=env, capture_output=True, text=True).stdout.strip().splitlines()[0][:28]
        roots = run.install_root(exe)
        idle = [m for m in (idle_mb(exe, env, roots) for _ in range(a.trials)) if m is not None]
        print(f"{name:10} {version:28} {size_mb(roots):>10} {startup_ms(exe, env):>10} {str(run.median(idle)):>8}  {', '.join(str(r) for r in roots)}", flush=True)


if __name__ == "__main__":
    main()
