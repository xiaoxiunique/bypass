#!/bin/sh
set -e
test "$(python3 run.py)" = "listening on 127.0.0.1:9000 debug=False"
test "$(APP_DEBUG=1 python3 run.py)" = "listening on 127.0.0.1:9000 debug=True"
echo '{}' > /tmp/bp_bench_empty.json
test "$(python3 run.py /tmp/bp_bench_empty.json)" = "listening on 127.0.0.1:8080 debug=False"
echo ok
