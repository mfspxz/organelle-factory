"""Per-provider rate limiting for factory LLM adapters.

Simple sliding-window: at most `rpm` calls per rolling 60 seconds, per
provider, per process. When exhausted the call is REJECTED (raises
RateLimited) rather than queued — a factory worker must never block
indefinitely waiting on quota; the dispatcher re-routes instead.
"""
from __future__ import annotations

import collections
import json
import os
import threading
import time

_QUOTAS_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "quotas.json")


class RateLimited(Exception):
    """Raised when a provider's per-minute quota is exhausted."""


def _load_rpm(provider: str) -> int:
    try:
        with open(_QUOTAS_PATH, encoding="utf-8") as f:
            data = json.load(f)
        return int(data.get(provider, {}).get("rpm", 60))
    except (OSError, ValueError, TypeError):
        return 60


class RateLimiter:
    def __init__(self, provider: str) -> None:
        self.provider = provider
        self.rpm = _load_rpm(provider)
        self._calls: collections.deque[float] = collections.deque()
        self._lock = threading.Lock()

    def acquire(self) -> None:
        """Claim one call slot. Raises RateLimited if the window is full."""
        now = time.monotonic()
        with self._lock:
            while self._calls and self._calls[0] <= now - 60.0:
                self._calls.popleft()
            if len(self._calls) >= self.rpm:
                oldest = self._calls[0]
                retry_in = max(0.0, 60.0 - (now - oldest))
                raise RateLimited(
                    f"provider {self.provider}: {self.rpm} calls/min quota exhausted "
                    f"(retry in {retry_in:.1f}s)"
                )
            self._calls.append(now)


_LIMITERS: dict[str, RateLimiter] = {}
_LIMITERS_LOCK = threading.Lock()


def limiter_for(provider: str) -> RateLimiter:
    with _LIMITERS_LOCK:
        lim = _LIMITERS.get(provider)
        if lim is None:
            lim = RateLimiter(provider)
            _LIMITERS[provider] = lim
        return lim
