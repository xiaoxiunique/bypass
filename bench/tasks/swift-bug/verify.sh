#!/bin/sh
set -e
git diff --quiet -- Tests/ScoresTests/ScoresTests.swift
swift test >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
