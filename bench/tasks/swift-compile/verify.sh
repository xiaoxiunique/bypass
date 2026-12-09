#!/bin/sh
set -e
git diff --quiet -- Tests/GeometryTests/GeometryTests.swift
swift build >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
swift test >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
