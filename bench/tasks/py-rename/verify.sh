#!/bin/sh
set -e
! grep -rn "fetch_user" app
python3 -m unittest -q
