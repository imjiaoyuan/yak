"""Tests for the json_response TTL cache."""
from __future__ import annotations

import asyncio
import unittest

import httpx

from common import api

from tests.helpers import HTTPTestCase


async def until(predicate) -> None:
    """Yield to the loop until ``predicate`` holds, so waiter ordering stays deterministic."""
    for _ in range(200):
        if predicate():
            return
        await asyncio.sleep(0)
    raise AssertionError("the shared fetch never reached the expected state")


def shared_fetch() -> api._SharedFetch:
    (shared,) = api._inflight.values()
    return shared


class JsonCacheTests(HTTPTestCase):
    def setUp(self):
        super().setUp()
        api._cache.clear()

    async def test_ttl_reuses_the_first_response_within_the_window(self):
        calls = []

        def handler(request: httpx.Request) -> httpx.Response:
            calls.append(request.url.params.get("id"))
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(handler):
            first, meta1 = await api.json_response("https://example.org/x", {"id": "7"}, ttl=300)
            second, meta2 = await api.json_response("https://example.org/x", {"id": "7"}, ttl=300)
            different, _ = await api.json_response("https://example.org/x", {"id": "8"}, ttl=300)
        self.assertEqual(first, second)
        self.assertTrue(meta2.get("cached"))
        self.assertEqual(len(calls), 2)
        self.assertEqual(different["n"], 2)

    async def test_expired_entries_refetch(self):
        calls = []

        def handler(request: httpx.Request) -> httpx.Response:
            calls.append(1)
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(handler):
            await api.json_response("https://example.org/y", {"id": "1"}, ttl=300)
            # Simulate expiry without sleeping: rewind the stored timestamp.
            api._cache[next(iter(api._cache))] = (api._cache[next(iter(api._cache))][0] - 301,
                                                  api._cache[next(iter(api._cache))][1])
            refreshed, _ = await api.json_response("https://example.org/y", {"id": "1"}, ttl=300)
        self.assertEqual(refreshed["n"], 2)

    async def test_post_bodies_are_never_cached(self):
        calls = []

        def handler(request: httpx.Request) -> httpx.Response:
            calls.append(1)
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(handler):
            await api.json_response("https://example.org/z", body={"q": "1"}, ttl=300)
            await api.json_response("https://example.org/z", body={"q": "1"}, ttl=300)
        self.assertEqual(len(calls), 2)

    async def test_gets_are_cached_by_default_and_ttl_zero_opts_out(self):
        calls = []

        def handler(request: httpx.Request) -> httpx.Response:
            calls.append(1)
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(handler):
            await api.json_response("https://example.org/a", {"id": "1"})
            _, cached_meta = await api.json_response("https://example.org/a", {"id": "1"})
            await api.json_response("https://example.org/a", {"id": "1"}, ttl=0)
        self.assertEqual(len(calls), 2)
        self.assertTrue(cached_meta.get("cached"))

    async def test_concurrent_identical_gets_share_one_request(self):
        calls = []

        async def delayed(request: httpx.Request) -> httpx.Response:
            await asyncio.sleep(0.05)
            calls.append(1)
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(delayed):
            first, second = await asyncio.gather(
                api.json_response("https://example.org/s", {"id": "1"}),
                api.json_response("https://example.org/s", {"id": "1"}))
        self.assertEqual(first[0], second[0])
        self.assertEqual(len(calls), 1)

    async def test_cancelled_creator_keeps_the_fetch_for_the_other_waiter(self):
        started, release, stopped = asyncio.Event(), asyncio.Event(), asyncio.Event()
        calls = []

        async def delayed(request: httpx.Request) -> httpx.Response:
            calls.append(1)
            started.set()
            try:
                await release.wait()
            except asyncio.CancelledError:
                stopped.set()
                raise
            return httpx.Response(200, json={"ok": True})

        with self.mock_http(delayed):
            first = asyncio.ensure_future(api.json_response("https://example.org/c", {"id": "1"}))
            await started.wait()
            second = asyncio.ensure_future(api.json_response("https://example.org/c", {"id": "1"}))
            await until(lambda: shared_fetch().waiters == 2)
            first.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await first
            self.assertFalse(stopped.is_set())
            self.assertEqual(len(api._inflight), 1)
            release.set()
            data, meta = await second
            await until(lambda: not api._inflight)
        self.assertEqual(data, {"ok": True})
        self.assertTrue(meta.get("cached"))
        self.assertEqual(len(calls), 1)

    async def test_cancelling_the_last_waiter_stops_the_fetch_and_clears_state(self):
        started, stopped, hang = asyncio.Event(), asyncio.Event(), asyncio.Event()
        calls = []

        async def first_hangs(request: httpx.Request) -> httpx.Response:
            calls.append(1)
            if len(calls) == 1:
                started.set()
                try:
                    await hang.wait()
                except asyncio.CancelledError:
                    stopped.set()
                    raise
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(first_hangs):
            only = asyncio.ensure_future(api.json_response("https://example.org/d", {"id": "1"}))
            await started.wait()
            only.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await only
            self.assertEqual(api._inflight, {})
            await until(stopped.is_set)
            retried, retried_meta = await api.json_response("https://example.org/d", {"id": "1"})
            again, cached_meta = await api.json_response("https://example.org/d", {"id": "1"})
        self.assertEqual(retried, {"n": 2})
        self.assertNotIn("cached", retried_meta)
        self.assertEqual(again, retried)
        self.assertTrue(cached_meta.get("cached"))
        self.assertEqual(len(calls), 2)
        self.assertEqual(api._inflight, {})

    async def test_a_failed_fetch_reaches_every_waiter_and_does_not_poison_retries(self):
        started, hang = asyncio.Event(), asyncio.Event()
        calls = []

        async def fails_once(request: httpx.Request) -> httpx.Response:
            calls.append(1)
            if len(calls) == 1:
                started.set()
                await hang.wait()
                raise httpx.ConnectError("boom", request=request)
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(fails_once):
            first = asyncio.ensure_future(api.json_response("https://example.org/e", {"id": "1"}))
            await started.wait()
            second = asyncio.ensure_future(api.json_response("https://example.org/e", {"id": "1"}))
            await until(lambda: shared_fetch().waiters == 2)
            hang.set()
            for waiter in (first, second):
                with self.assertRaises(httpx.ConnectError):
                    await waiter
            await until(lambda: not api._inflight)
            retried, meta = await api.json_response("https://example.org/e", {"id": "1"})
            cached, cached_meta = await api.json_response("https://example.org/e", {"id": "1"})
        self.assertEqual(retried, {"n": 2})
        self.assertNotIn("cached", meta)
        self.assertEqual(cached, retried)
        self.assertTrue(cached_meta.get("cached"))
        self.assertEqual(len(calls), 2)

    async def test_cache_key_distinguishes_headers(self):
        calls = []

        def handler(request: httpx.Request) -> httpx.Response:
            calls.append(request.headers.get("x-scope"))
            return httpx.Response(200, json={"n": len(calls)})

        with self.mock_http(handler):
            await api.json_response("https://example.org/h", {"id": "1"}, headers={"x-scope": "a"}, ttl=300)
            _, meta = await api.json_response("https://example.org/h", {"id": "1"}, headers={"x-scope": "b"}, ttl=300)
        self.assertEqual(calls, ["a", "b"])
        self.assertNotIn("cached", meta)


if __name__ == "__main__":
    unittest.main()
