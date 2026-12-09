#!/bin/sh
set -e
git diff --quiet -- test_pager.py
python3 -m unittest -q
