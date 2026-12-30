#!/usr/bin/env python3
"""Minimal zero-dependency Python client for `bp --rpc`.

Usage:
    python3 examples/rpc/python_client.py "summarize this repository" --cwd .
"""

import json
import subprocess
import sys


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: python_client.py <prompt> [extra bp flags...]", file=sys.stderr)
        return 2

    prompt = sys.argv[1]
    extra_args = sys.argv[2:]
    proc = subprocess.Popen(
        ["bp", "--rpc", *extra_args],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    assert proc.stdin and proc.stdout

    def send(cmd: dict) -> None:
        proc.stdin.write(json.dumps(cmd) + "\n")
        proc.stdin.flush()

    # First line is always session_info.
    first = json.loads(proc.stdout.readline())
    print(f"[session {first.get('session_id')}]", file=sys.stderr)

    send({"id": 1, "type": "prompt", "message": prompt})

    task_code = 1
    for raw in proc.stdout:
        ev = json.loads(raw)
        kind = ev.get("type")
        if kind == "message_update":
            delta = ev.get("delta", {})
            if delta.get("kind") == "text":
                print(delta["text"], end="", flush=True)
        elif kind == "tool_execution_start":
            print(f"\n[tool] {ev['name']}", file=sys.stderr)
        elif kind == "question":
            # Auto-select the first option for each question in headless demos.
            answers = [
                [q["options"][0]["label"]] if q.get("options") else ["continue"]
                for q in ev.get("questions", [])
            ]
            send({"id": 2, "type": "answer", "question_id": ev["id"], "answers": answers})
        elif kind == "run_result":
            task_code = ev["exit_code"]
            print(f"\n[{ev['status']}] {ev['reason']}", file=sys.stderr)
        elif kind == "response" and not ev["success"]:
            print(f"\n[request failed] {ev['error']}", file=sys.stderr)
            if ev["id"] == 1:
                break
        elif kind == "state" and ev.get("message") == "settled":
            print()
            break
        elif kind == "error":
            print(f"\n[error] {ev.get('message')}", file=sys.stderr)

    proc.stdin.close()
    return proc.wait() or task_code


if __name__ == "__main__":
    raise SystemExit(main())
