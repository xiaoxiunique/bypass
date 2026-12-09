#!/bin/sh
set -e
git diff --quiet -- src/range.test.ts
bun test >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
