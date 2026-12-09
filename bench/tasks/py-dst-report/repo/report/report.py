from .buckets import bucket
from .events import parse


def daily_totals(lines, tz_name):
    """{"YYYY-MM-DD": total} for each local day that has events, in order."""
    days = bucket(parse(lines), tz_name)
    return {d.isoformat(): sum(v) for d, v in sorted(days.items())}
