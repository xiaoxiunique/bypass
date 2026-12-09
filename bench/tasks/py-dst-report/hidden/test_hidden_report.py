import unittest

from report.report import daily_totals


class AcrossOffsetChanges(unittest.TestCase):
    def test_new_york_spring_forward(self):
        lines = [
            "2026-03-07T15:00:00+00:00 1",  # Mar 7 10:00 EST
            "2026-03-09T04:30:00+00:00 2",  # Mar 9 00:30 EDT
        ]
        self.assertEqual(daily_totals(lines, "America/New_York"), {"2026-03-07": 1, "2026-03-09": 2})

    def test_new_york_fall_back(self):
        lines = [
            "2026-10-31T16:00:00+00:00 4",  # Oct 31 12:00 EDT
            "2026-11-03T04:30:00+00:00 6",  # Nov 2 23:30 EST
        ]
        self.assertEqual(daily_totals(lines, "America/New_York"), {"2026-10-31": 4, "2026-11-02": 6})

    def test_sydney_and_london(self):
        sydney = [
            "2026-04-04T12:00:00+00:00 1",  # Apr 4 23:00 AEDT
            "2026-04-05T13:30:00+00:00 2",  # Apr 5 23:30 AEST
        ]
        self.assertEqual(daily_totals(sydney, "Australia/Sydney"), {"2026-04-04": 1, "2026-04-05": 2})
        london = [
            "2026-03-28T12:00:00+00:00 3",  # Mar 28 12:00 GMT
            "2026-03-29T23:30:00+00:00 5",  # Mar 30 00:30 BST
        ]
        self.assertEqual(daily_totals(london, "Europe/London"), {"2026-03-28": 3, "2026-03-30": 5})

    def test_input_order_does_not_matter(self):
        lines = [
            "2026-11-03T04:30:00+00:00 6",
            "2026-10-31T16:00:00+00:00 4",
        ]
        self.assertEqual(daily_totals(lines, "America/New_York"), {"2026-10-31": 4, "2026-11-02": 6})

    def test_empty(self):
        self.assertEqual(daily_totals(["# nothing"], "UTC"), {})


if __name__ == "__main__":
    unittest.main()
