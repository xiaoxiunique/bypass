#!/bin/sh
set -e
git diff --quiet -- src/cart.test.ts
test -f src/events.ts
! grep -nw any src/bus.ts src/cart.ts src/notify.ts src/events.ts
cp "$(dirname "$0")/hidden/hidden.test.ts" "$(dirname "$0")/hidden/hidden-types.ts" src/
bun test >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
tsc --noEmit -p . >/tmp/bp_bench_out 2>&1 || { tail -30 /tmp/bp_bench_out; exit 1; }
