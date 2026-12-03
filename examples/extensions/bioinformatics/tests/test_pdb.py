"""Offline tests for the PDB provider tools."""
from __future__ import annotations

import json
import unittest
from unittest.mock import AsyncMock, patch

import httpx

from providers import pdb as api
from tests.helpers import HTTPTestCase


class PdbTests(HTTPTestCase):
    async def test_search_payload_and_result_mapping(self):
        captured: dict = {}

        def handler(request):
            captured["url"] = str(request.url)
            captured["payload"] = json.loads(request.content)
            return httpx.Response(200, json={
                "total_count": 1,
                "result_set": [{"identifier": "4HHB", "score": 0.99}],
            })

        with self.mock_http(handler), patch("common.http.asyncio.sleep", new_callable=AsyncMock):
            result = await api.pdb_search("hemoglobin", max_results=2)

        self.assertEqual(result, {
            "query": "hemoglobin",
            "total_count": 1,
            "entries": [{"pdb_id": "4HHB", "score": 0.99}],
        })
        self.assertEqual(captured["url"], api.SEARCH)
        self.assertEqual(captured["payload"]["query"]["parameters"]["value"], "hemoglobin")
        self.assertEqual(captured["payload"]["request_options"]["paginate"]["rows"], 2)

    async def test_search_validation_rejects_before_network(self):
        calls: list[httpx.Request] = []

        def handler(request):
            calls.append(request)
            raise AssertionError("validation should fail before the network")

        with self.mock_http(handler):
            for query in ("", "   ", "bad\nquery"):
                with self.subTest(query=query), self.assertRaises(ValueError):
                    await api.pdb_search(query)
            for max_results in (0, 101, True, "2", 2.0):
                with self.subTest(max_results=max_results), self.assertRaises(ValueError):
                    await api.pdb_search("x", max_results=max_results)
        self.assertEqual(calls, [])

    async def test_entry_normalizes_the_identifier_and_returns_metadata(self):
        captured: dict = {}

        def handler(request):
            captured["path"] = request.url.path
            return httpx.Response(200, json={"rcsb_id": "4HHB"})

        with self.mock_http(handler):
            result = await api.pdb_entry("4hhb")

        self.assertEqual(result, {"rcsb_id": "4HHB"})
        self.assertEqual(captured["path"], "/rest/v1/core/entry/4HHB")

    async def test_entry_validation_rejects_before_network(self):
        calls: list[httpx.Request] = []

        def handler(request):
            calls.append(request)
            raise AssertionError("validation should fail before the network")

        with self.mock_http(handler):
            for pdb_id in ("", "4HB", "4HHB1", "4H-B"):
                with self.subTest(pdb_id=pdb_id), self.assertRaises(ValueError):
                    await api.pdb_entry(pdb_id)
        self.assertEqual(calls, [])

    async def test_entry_upstream_error_is_explicit(self):
        def handler(request):
            return httpx.Response(500, request=request)

        with self.mock_http(handler), patch("common.http.asyncio.sleep", new_callable=AsyncMock):
            with self.assertRaises(httpx.HTTPStatusError) as raised:
                await api.pdb_entry("4HHB")
        self.assertIn("HTTP 500", str(raised.exception))

    async def test_download_url_formats_and_validation(self):
        self.assertEqual(await api.pdb_download_url("4hhb"), {
            "pdb_id": "4HHB",
            "format": "cif",
            "url": "https://files.rcsb.org/download/4hhb.cif",
        })
        self.assertEqual((await api.pdb_download_url("1cbs", "pdb"))["url"],
                         "https://files.rcsb.org/download/1cbs.pdb")
        self.assertEqual((await api.pdb_download_url("1cbs", "bcif"))["url"],
                         "https://files.rcsb.org/download/1cbs.bcif")
        with self.assertRaises(ValueError):
            await api.pdb_download_url("4hhb", "mmcif")
        with self.assertRaises(ValueError):
            await api.pdb_download_url("bad")

    def test_search_scopes_resource(self):
        scopes = json.loads(api.search_scopes())
        self.assertEqual(scopes["resource"], "pdb://search-scopes")
        self.assertEqual(scopes["download_formats"], list(api.DOWNLOAD_FORMATS))
        self.assertEqual(scopes["search"]["max_results"], "1-100")


if __name__ == "__main__":
    unittest.main()
