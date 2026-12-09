#!/bin/sh
set -e
git diff --quiet -- test_cache.py
cp "$(dirname "$0")/hidden/test_hidden_cache.py" .
python3 -m unittest -q >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
