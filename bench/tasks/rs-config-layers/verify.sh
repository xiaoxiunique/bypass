#!/bin/sh
set -e
grep -q 'fn file_then_env' src/lib.rs
grep -q 'assert_eq!(c\["server.port"\], "9100");' src/lib.rs
mkdir -p tests
cp "$(dirname "$0")/hidden/hidden.rs" tests/
cargo test -q >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
