#!/bin/sh
set -e
git diff --quiet -- src/money.ts
tsc --noEmit -p .
cat > /tmp/bp_bench_ts.ts <<TS
import { line, total } from "$PWD/src/invoice";
import { tip } from "$PWD/src/receipt";
if (line("a", 250) !== "a: \$2.50") throw new Error(line("a", 250));
if (total([100, 250]) !== "Total \$3.50") throw new Error(total([100, 250]));
if (!tip(300).includes("3.00") || !tip(300).includes("€")) throw new Error(tip(300));
console.log("ok");
TS
bun /tmp/bp_bench_ts.ts
