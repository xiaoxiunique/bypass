"""User lookups with a cache in front of a slow fetch."""
from cache import LRUCache


class UserService:
    def __init__(self, fetch, capacity=128):
        self._fetch = fetch
        self._cache = LRUCache(capacity)

    def user(self, user_id):
        u = self._cache.get(user_id)
        if u is None:
            u = self._fetch(user_id)
            self._cache.put(user_id, u)
        return u

    def stats(self):
        return self._cache.stats()
