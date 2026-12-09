"""Group events into the calendar days of a timezone."""
from zoneinfo import ZoneInfo


def bucket(events, tz_name):
    """{date: [amount, ...]} with each event on its local day in tz_name."""
    tz = ZoneInfo(tz_name)
    days = {}
    for ts, amount in events:
        days.setdefault(ts.astimezone(tz).date(), []).append(amount)
    return days
