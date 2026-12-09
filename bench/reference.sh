#!/usr/bin/env bash
# Apply a known-good fix to each task in a scratch copy and run its
# verifier: proves every task is solvable and its verifier is sound.
set -u
B="$(cd "$(dirname "$0")" && pwd)/tasks"
W=$(mktemp -d)
sol(){ cp -R "$B/$1/repo" "$W/$1"; (cd "$W/$1" && git init -q && git add -A && git -c user.email=b@b -c user.name=b commit -qm init); }
sol py-pagination; (cd "$W/py-pagination" && python3 - <<'EOF'
s=open('pager.py').read().replace("start = page * per_page","start = (page - 1) * per_page").replace("return n_items // per_page","return -(-n_items // per_page)"); open('pager.py','w').write(s)
EOF
)
sol py-rename; (cd "$W/py-rename" && sed -i '' 's/fetch_user/load_user/g' app/*.py)
sol py-cli-json; (cd "$W/py-cli-json" && python3 - <<'EOF'
s=open('report.py').read()
s=s.replace('import argparse','import argparse\nimport json').replace('    p.add_argument("--min", type=int, default=0)','    p.add_argument("--min", type=int, default=0)\n    p.add_argument("--json", action="store_true")')
s=s.replace('    for name, count in rows:','    if args.json:\n        print(json.dumps([{"name": n, "count": c} for n, c in rows]))\n        return 0\n    for name, count in rows:')
open('report.py','w').write(s)
EOF
)
sol py-config-crash; (cd "$W/py-config-crash" && sed -i '' 's/cfg\[key\] = raw\[key\]/cfg[key] = raw.get(key, DEFAULTS[key])/' config.py)
sol rs-compile; (cd "$W/rs-compile" && sed -i '' 's/entry(name)/entry(name.to_string())/; s/^        have$/        Ok(*have)/' src/lib.rs)
sol rs-duration; (cd "$W/rs-duration" && python3 - <<'EOF'
s=open('src/lib.rs').read()
s=s.replace("    let mut num = 0;\n","    let mut num = 0;\n    let mut pending = false;\n",1)
s=s.replace("'0'..='9' => num = num * 10 + c.to_digit(10)? as u64,","'0'..='9' => { num = num * 10 + c.to_digit(10)? as u64; pending = true; }")
s=s.replace("'h' => total += num * 60,","'h' => { total += num * 3600; num = 0; pending = false; }").replace("'m' => total += num * 60,","'m' => { total += num * 60; num = 0; pending = false; }").replace("'s' => total += num,","'s' => { total += num; num = 0; pending = false; }")
s=s.replace("    Some(total)\n}","    if pending || s.is_empty() { return None; }\n    Some(total)\n}",1)
open('src/lib.rs','w').write(s)
EOF
)
sol rs-display; cat > "$W/rs-display/src/lib.rs" <<'EOF'
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level { Debug, Info, Warn, Error }
impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self { Level::Debug => "debug", Level::Info => "info", Level::Warn => "warn", Level::Error => "error" })
    }
}
impl std::str::FromStr for Level {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() { "debug" => Ok(Level::Debug), "info" => Ok(Level::Info), "warn" => Ok(Level::Warn), "error" => Ok(Level::Error), o => Err(o.into()) }
    }
}
EOF
sol ts-types; (cd "$W/ts-types" && sed -i '' 's|format(cents / 100, "USD")|format({ amount: cents / 100, currency: "USD" })|; s|format(sum / 100, "USD", "en-US")|format({ amount: sum / 100, currency: "USD" }, "en-US")|' src/invoice.ts && sed -i '' 's|format(cents / 100, "EUR")|format({ amount: cents / 100, currency: "EUR" })|' src/receipt.ts)
sol ts-dates; (cd "$W/ts-dates" && sed -i '' 's/while (d < end)/while (d <= end)/; s/Math.round(days/Math.floor(days/' src/range.ts)
sol ts-groupby; cat >> "$W/ts-groupby/src/collections.ts" <<'EOF'

export function groupBy<T, K extends PropertyKey>(xs: T[], key: (x: T) => K): Record<K, T[]> {
  const out = {} as Record<K, T[]>;
  for (const x of xs) (out[key(x)] ??= []).push(x);
  return out;
}

export function countBy<T, K extends PropertyKey>(xs: T[], key: (x: T) => K): Record<K, number> {
  const out = {} as Record<K, number>;
  for (const x of xs) out[key(x)] = (out[key(x)] ?? 0) + 1;
  return out;
}
EOF
sol go-bug; (cd "$W/go-bug" && sed -i '' 's/for i := 0; i <= n && i < len(pairs)/for i := 0; i < n \&\& i < len(pairs)/' freq.go)
sol go-compile; (cd "$W/go-compile" && sed -i '' 's/return sum \/ len(nums), nil/return sum \/ float64(len(nums)), nil/' stats.go)
sol go-feature; (cd "$W/go-feature" && python3 - <<'EOF'
s = open('cart.go').read()
s = 'package cart\n\nimport "errors"\n' + s.split('\n', 1)[1]
s += '\n// Remove removes the named item from the cart, or returns an error.\nfunc (c *Cart) Remove(name string) error {\n\tfor i, it := range c.Items {\n\t\tif it.Name == name {\n\t\t\tc.Items = append(c.Items[:i], c.Items[i+1:]...)\n\t\t\treturn nil\n\t\t}\n\t}\n\treturn errors.New("item not found: " + name)\n}\n'
open('cart.go', 'w').write(s)
EOF
)
sol swift-bug; (cd "$W/swift-bug" && sed -i '' 's/return Double(sum \/ scores.count)/return Double(sum) \/ Double(scores.count)/' Sources/Scores/Scores.swift)
sol swift-compile; (cd "$W/swift-compile" && sed -i '' 's/by factor: Int/by factor: Double/' Sources/Geometry/Geometry.swift)
sol flutter-bug; (cd "$W/flutter-bug" && python3 -c "
s=open('lib/numstats.dart').read()
s=s.replace('return (sum ~/ nums.length).toDouble();','return sum / nums.length;')
open('lib/numstats.dart','w').write(s)
")
sol flutter-feature; (cd "$W/flutter-feature" && python3 -c "
s=open('lib/task_list.dart').read()
s=s.replace('  int get length => _tasks.length;\n}','  int get length => _tasks.length;\n\n  void clear() => _tasks.clear();\n}')
open('lib/task_list.dart','w').write(s)
")
# The harder tasks keep their reference fix as whole files in solution/.
for t in py-dst-report py-lru-ttl rs-config-layers go-worker-pool ts-event-bus; do sol $t; cp -R "$B/$t/solution/." "$W/$t"; done
fail=0
for d in "$W"/*/; do t=$(basename "$d"); if (cd "$d" && sh "$B/$t/verify.sh" >/tmp/bp_ref.log 2>&1); then echo "$t: solvable"; else echo "$t: REFERENCE FAILS"; tail -5 /tmp/bp_ref.log; fail=1; fi; done
rm -rf "$W"; exit $fail
