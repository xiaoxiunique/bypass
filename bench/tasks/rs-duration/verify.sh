#!/bin/sh
set -e
grep -q "assert_eq!(parse(\"5\"), None);" src/lib.rs
cargo test -q >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
