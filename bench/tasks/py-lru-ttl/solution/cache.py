"""A small least-recently-used cache with optional expiry."""
import time
from collections import OrderedDict

_DEFAULT = object()


class LRUCache:
    def __init__(self, capacity, ttl=None, clock=time.monotonic):
        if capacity < 1:
            raise ValueError("capacity must be at least 1")
        self.capacity = capacity
        self.ttl = ttl
        self._clock = clock
        self._data = OrderedDict()  # key -> (value, expires_at or None)
        self._hits = self._misses = self._evictions = self._expired = 0

    def _live(self, key):
        value, exp = self._data[key]
        if exp is not None and self._clock() >= exp:
            del self._data[key]
            self._expired += 1
            return False
        return True

    def get(self, key, default=None):
        if key in self._data and self._live(key):
            self._data.move_to_end(key)
            self._hits += 1
            return self._data[key][0]
        self._misses += 1
        return default

    def put(self, key, value, ttl=_DEFAULT):
        ttl = self.ttl if ttl is _DEFAULT else ttl
        exp = None if ttl is None else self._clock() + ttl
        if key in self._data:
            self._data[key] = (value, exp)
            self._data.move_to_end(key)
            return
        if len(self._data) >= self.capacity:
            for k in list(self._data):
                self._live(k)
        if len(self._data) >= self.capacity:
            self._data.popitem(last=False)
            self._evictions += 1
        self._data[key] = (value, exp)

    def __contains__(self, key):
        return key in self._data and self._live(key)

    def __len__(self):
        for k in list(self._data):
            self._live(k)
        return len(self._data)

    def stats(self):
        return {"hits": self._hits, "misses": self._misses, "evictions": self._evictions, "expired": self._expired}
