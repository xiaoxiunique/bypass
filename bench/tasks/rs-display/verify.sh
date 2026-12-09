#!/bin/sh
set -e
git diff --quiet -- tests
cargo test -q >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
