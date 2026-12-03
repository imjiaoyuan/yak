"""Small response and input helpers for bounded provider integrations."""
from __future__ import annotations

import asyncio
import time
from collections import OrderedDict
from typing import Any

from common.http import bounded, request, safe_url

_CACHE_MAX_ENTRIES = 256
_DEFAULT_TTL = 60
_cache: OrderedDict[str, tuple[float, Any]] = OrderedDict()


class _SharedFetch:
    """One upstream GET shared by every caller waiting for the same cache key."""

    __slots__ = ("task", "waiters")

    def __init__(self, task: asyncio.Task) -> None:
        self.task = task
        self.waiters = 0


_inflight: dict[str, _SharedFetch] = {}


def _cached(key: str, ttl: int) -> Any | None:
    entry = _cache.get(key)
    if entry is not None and time.monotonic() - entry[0] < ttl:
        _cache.move_to_end(key)
        return entry[1]
    return None


def _store(key: str, value: Any) -> None:
    _cache[key] = (time.monotonic(), value)
    _cache.move_to_end(key)
    while len(_cache) > _CACHE_MAX_ENTRIES:
        _cache.popitem(last=False)


async def _wait(key: str, shared: _SharedFetch, *, cached: bool) -> tuple[Any, dict]:
    """Wait for a shared fetch without owning it; the last caller leaving stops it."""
    shared.waiters += 1
    try:
        data, source = await asyncio.shield(shared.task)
    except asyncio.CancelledError:
        if shared.waiters == 1 and not shared.task.done():
            # Nobody else wants the result: drop the entry so the next call starts
            # a fresh request, and stop the upstream work still in progress.
            if _inflight.get(key) is shared:
                _inflight.pop(key)
            shared.task.cancel()
        raise
    finally:
        shared.waiters -= 1
    return (data, {**source, "cached": True} if cached else source)


def choice(value: str, values: set[str], name: str) -> str:
    if value not in values:
        raise ValueError(f"{name} must be one of {', '.join(sorted(values))}")
    return value


def page(limit: int, offset: int) -> dict:
    return {"limit": bounded(limit), "offset": bounded(offset, 1_000_000, "offset", 0)}


async def json_response(url: str, params: dict | None = None, *, body: Any = None,
                        headers: dict[str, str] | None = None,
                        interval: float = 0.35, max_bytes: int = 8_000_000,
                        ttl: int = _DEFAULT_TTL, retryable: bool = False) -> tuple[Any, dict]:
    """Fetch JSON, caching idempotent GETs for ``ttl`` seconds (256-entry LRU).

    Concurrent identical GETs share one in-flight request instead of hitting the
    upstream repeatedly; pass ``ttl=0`` to disable caching for a call. Cancelling a
    waiter leaves the shared request running for the others, while cancelling the
    last waiter cancels it and clears the in-flight entry. POST retries require
    an explicit retryable=True for endpoints known to be idempotent.
    """
    key: str | None = None
    if ttl > 0 and body is None:
        key = repr((url, sorted((params or {}).items()), sorted((headers or {}).items()), max_bytes))
        hit = _cached(key, ttl)
        if hit is not None:
            data, source = hit
            return data, {**source, "cached": True}
    if key is not None:
        shared = _inflight.get(key)
        if shared is not None:
            if shared.task.get_loop() is not asyncio.get_running_loop():
                raise RuntimeError("Shared GET left behind by another event loop; "
                                   "json_response requires a single running loop")
            return await _wait(key, shared, cached=True)

    async def fetch(cache_key: str | None) -> tuple[Any, dict]:
        response = await request("GET" if body is None else "POST", url, params=params,
                                 json=body, retryable=retryable, interval=interval,
                                 max_bytes=max_bytes, headers=headers)
        data, source = response.json(), {"source_url": safe_url(response.url)}
        if cache_key is not None:
            _store(cache_key, (data, source))
        return data, source

    if key is None:
        return await fetch(None)
    shared = _SharedFetch(asyncio.ensure_future(fetch(key)))
    _inflight[key] = shared

    def forget(done: asyncio.Task) -> None:
        if _inflight.get(key) is shared:
            _inflight.pop(key, None)
        if not done.cancelled():
            done.exception()  # Every waiter may have gone; retrieve it here.

    shared.task.add_done_callback(forget)
    return await _wait(key, shared, cached=False)


async def close_requests() -> None:
    """Cancel and drain shared fetches on the owning event loop during shutdown."""
    tasks = [shared.task for shared in _inflight.values()]
    for task in tasks:
        task.cancel()
    await asyncio.gather(*tasks, return_exceptions=True)
    _inflight.clear()
    _cache.clear()


def local_page(rows: list, limit: int, offset: int, **metadata: Any) -> dict:
    """Slice byte-bounded, unpaginated upstream lists; explicitly identify local paging."""
    paging = page(limit, offset)
    return {**metadata, **paging, "results": rows[offset:offset + limit], "total": len(rows),
            "truncated": offset + limit < len(rows), "pagination": "local"}
