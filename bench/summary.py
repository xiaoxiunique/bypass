#!/usr/bin/env python3
"""Markdown tables from run.py results: one row per agent, the 17 original
tasks and the harder ones apart.

    bench/summary.py results/<stamp>.json [more.json ...]
"""
import json
import sys

from run import median

HARD = {"py-dst-report", "py-lru-ttl", "rs-config-layers", "go-worker-pool", "ts-event-bus"}


def table(rs, title):
    print(f"\n### {title}\n")
    print("| agent | pass | median time / task | peak memory, median (max) | language servers, max | input tokens / task, median | output tokens / task, median |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for spec in dict.fromkeys(r["agent"] for r in rs):
        a = [r for r in rs if r["agent"] == spec]
        lsp = max(r.get("lsp_mb", 0) for r in a)
        print(f"| {spec} | {sum(r['pass'] for r in a)} / {len(a)} | {median([r['wall_s'] for r in a])} s | {median([r['peak_mb'] for r in a])} MB ({max(r['peak_mb'] for r in a)}) | {f'{lsp} MB' if lsp else '—'} | {median([r['tokens']['input'] for r in a]) // 1000}k | {median([r['tokens']['output'] for r in a]) / 1000:.1f}k |")


def main():
    rs = [r for f in sys.argv[1:] for r in json.load(open(f))]
    table([r for r in rs if r["task"] not in HARD], "Original tasks")
    table([r for r in rs if r["task"] in HARD], "Harder tasks")
    fails = [r for r in rs if not r["pass"]]
    if fails:
        print("\n### Failures\n")
        for r in sorted(fails, key=lambda r: (r["agent"], r["task"], r["run"])):
            print(f"- {r['agent']} · {r['task']} #{r['run']} (exit {r['exit']}, {r['wall_s']} s)")


if __name__ == "__main__":
    main()
