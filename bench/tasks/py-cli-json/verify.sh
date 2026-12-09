#!/bin/sh
set -e
test "$(python3 report.py --min 5)" = "$(printf 'beta\t11\ngamma\t7')"
python3 - <<'PY'
import json, subprocess
out = subprocess.check_output(["python3", "report.py", "--json", "--min", "5"], text=True)
assert json.loads(out) == [{"name": "beta", "count": 11}, {"name": "gamma", "count": 7}], out
out = subprocess.check_output(["python3", "report.py", "--json"], text=True)
assert [r["name"] for r in json.loads(out)] == ["alpha", "beta", "gamma"]
print("ok")
PY
