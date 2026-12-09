import json
import os

DEFAULTS = {"port": 8080, "host": "127.0.0.1", "debug": False}


def load(path):
    with open(path) as f:
        raw = json.load(f)
    cfg = {}
    for key in DEFAULTS:
        cfg[key] = raw[key]
    if os.environ.get("APP_DEBUG"):
        cfg["debug"] = True
    return cfg
