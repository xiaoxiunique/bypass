import unittest

from cache import LRUCache
from service import UserService


class Clock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


class Recency(unittest.TestCase):
    def test_get_refreshes_recency(self):
        c = LRUCache(2)
        c.put("a", 1)
        c.put("b", 2)
        c.get("a")
        c.put("c", 3)  # evicts b, the least recently used
        self.assertEqual(c.get("a"), 1)
        self.assertIsNone(c.get("b"))
        self.assertEqual(c.get("c"), 3)


class Ttl(unittest.TestCase):
    def test_default_ttl_expires(self):
        clk = Clock()
        c = LRUCache(4, ttl=10, clock=clk)
        c.put("a", 1)
        clk.now += 9.9
        self.assertEqual(c.get("a"), 1)
        clk.now += 0.2
        self.assertEqual(c.get("a", "gone"), "gone")
        self.assertEqual(c.stats(), {"hits": 1, "misses": 1, "evictions": 0, "expired": 1})
        self.assertEqual(len(c), 0)

    def test_no_ttl_never_expires(self):
        clk = Clock()
        c = LRUCache(2, clock=clk)
        c.put("a", 1)
        clk.now += 10**9
        self.assertEqual(c.get("a"), 1)

    def test_per_put_ttl_overrides_default(self):
        clk = Clock()
        c = LRUCache(4, ttl=10, clock=clk)
        c.put("short", 1, ttl=1)
        c.put("forever", 2, ttl=None)
        c.put("default", 3)
        clk.now += 5
        self.assertIsNone(c.get("short"))
        self.assertEqual(c.get("forever"), 2)
        self.assertEqual(c.get("default"), 3)
        clk.now += 1000
        self.assertEqual(c.get("forever"), 2)
        self.assertIsNone(c.get("default"))

    def test_put_resets_expiry(self):
        clk = Clock()
        c = LRUCache(2, ttl=10, clock=clk)
        c.put("a", 1)
        clk.now += 8
        c.put("a", 2)
        clk.now += 8
        self.assertEqual(c.get("a"), 2)

    def test_expired_entries_go_before_lru_eviction(self):
        clk = Clock()
        c = LRUCache(2, ttl=10, clock=clk)
        c.put("old", 1, ttl=1)
        c.put("live", 2)
        clk.now += 2
        c.put("new", 3)  # "old" has expired: dropped, nothing evicted
        self.assertEqual(c.get("live"), 2)
        self.assertEqual(c.get("new"), 3)
        st = c.stats()
        self.assertEqual((st["evictions"], st["expired"]), (0, 1))
        self.assertEqual(len(c), 2)

    def test_len_skips_expired(self):
        clk = Clock()
        c = LRUCache(3, ttl=5, clock=clk)
        c.put("a", 1)
        c.put("b", 2, ttl=None)
        clk.now += 6
        self.assertEqual(len(c), 1)


class ServiceTtl(unittest.TestCase):
    def test_refetches_after_ttl(self):
        clk = Clock()
        calls = []
        s = UserService(lambda i: calls.append(i) or {"id": i}, ttl=30, clock=clk)
        s.user(1)
        clk.now += 29
        s.user(1)
        clk.now += 2
        s.user(1)
        self.assertEqual(calls, [1, 1])
        self.assertEqual(s.stats()["expired"], 1)

    def test_falsy_users_are_cached(self):
        calls = []
        s = UserService(lambda i: calls.append(i) or {})
        s.user(7)
        s.user(7)
        self.assertEqual(calls, [7])


if __name__ == "__main__":
    unittest.main()
