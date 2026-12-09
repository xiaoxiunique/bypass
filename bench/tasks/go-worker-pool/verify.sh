#!/bin/sh
set -e
git diff --quiet -- pool_test.go
cp "$(dirname "$0")/hidden/hidden_test.go" .
go test -race -count=1 -timeout 60s ./... >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
