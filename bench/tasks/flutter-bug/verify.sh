#!/bin/sh
set -e
git diff --quiet -- test/numstats_test.dart
flutter pub get >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
flutter test test/numstats_test.dart >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
