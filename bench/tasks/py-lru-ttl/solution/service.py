"""User lookups with a cache in front of a slow fetch."""
import time

from cache import LRUCache

_MISSING = object()


class UserService:
    def __init__(self, fetch, capacity=128, ttl=None, clock=time.monotonic):
        self._fetch = fetch
        self._cache = LRUCache(capacity, ttl=ttl, clock=clock)

    def user(self, user_id):
        u = self._cache.get(user_id, _MISSING)
        if u is _MISSING:
            u = self._fetch(user_id)
            self._cache.put(user_id, u)
        return u

    def stats(self):
        return self._cache.stats()
