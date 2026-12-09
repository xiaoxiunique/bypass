import unittest

from cache import LRUCache
from service import UserService


class Cache(unittest.TestCase):
    def test_get_put(self):
        c = LRUCache(2)
        c.put("a", 1)
        self.assertEqual(c.get("a"), 1)
        self.assertIsNone(c.get("b"))
        st = c.stats()
        self.assertEqual((st["hits"], st["misses"], st["evictions"]), (1, 1, 0))

    def test_capacity(self):
        c = LRUCache(2)
        for k in "abc":
            c.put(k, k)
        self.assertEqual(len(c), 2)
        self.assertEqual(c.stats()["evictions"], 1)


class Service(unittest.TestCase):
    def test_fetches_once(self):
        calls = []
        s = UserService(lambda i: calls.append(i) or {"id": i})
        s.user(1)
        s.user(1)
        self.assertEqual(calls, [1])


if __name__ == "__main__":
    unittest.main()
