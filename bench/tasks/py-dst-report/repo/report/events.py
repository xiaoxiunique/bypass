"""Event lines: `<ISO-8601 timestamp with UTC offset> <amount>`, `#` comments."""
from datetime import datetime


def parse(lines):
    out = []
    for line in lines:
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        ts, amount = line.split()
        out.append((datetime.fromisoformat(ts), int(amount)))
    return out
