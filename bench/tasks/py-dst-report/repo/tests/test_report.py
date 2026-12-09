import unittest

from report.report import daily_totals


class DailyTotals(unittest.TestCase):
    def test_sums_per_local_day(self):
        lines = [
            "# orders",
            "2026-06-01T10:00:00+00:00 5",
            "2026-06-01T22:00:00+00:00 7",
            "2026-06-02T09:30:00+02:00 1",
        ]
        self.assertEqual(daily_totals(lines, "UTC"), {"2026-06-01": 12, "2026-06-02": 1})

    def test_local_day_not_utc_day(self):
        lines = ["2026-06-02T02:00:00+00:00 3"]
        self.assertEqual(daily_totals(lines, "America/New_York"), {"2026-06-01": 3})


if __name__ == "__main__":
    unittest.main()
