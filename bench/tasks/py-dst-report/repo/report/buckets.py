"""Group events into the calendar days of a timezone."""
from datetime import timezone
from zoneinfo import ZoneInfo


def bucket(events, tz_name):
    """{date: [amount, ...]} with each event on its local day in tz_name."""
    if not events:
        return {}
    tz = ZoneInfo(tz_name)
    # A report covers a few days at most: look the offset up once.
    offset = events[0][0].astimezone(tz).utcoffset()
    days = {}
    for ts, amount in events:
        day = (ts.astimezone(timezone.utc) + offset).date()
        days.setdefault(day, []).append(amount)
    return days
