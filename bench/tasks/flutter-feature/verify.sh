#!/bin/sh
set -e
git diff --quiet -- test/task_list_test.dart
flutter pub get >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
flutter test test/task_list_test.dart >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
