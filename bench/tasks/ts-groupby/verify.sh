#!/bin/sh
set -e
git diff --quiet -- src/collections.test.ts
! grep -n "any" src/collections.ts
bun test >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
tsc --noEmit -p .
