"""Offline regression checks for submission privacy and budget-aware discovery."""
from __future__ import annotations

import unittest

import httpx

from common.http import UpstreamResponseError, request
from providers import ncbi
from registry import Registry
from runtime import result_frame
from tests.helpers import HTTPTestCase


class RedirectTests(HTTPTestCase):
    async def test_submission_redirects_are_checked_before_forwarding(self):
        for status in (301, 302, 303, 307, 308):
            for target in ("https://other.invalid/", "http://example.org/", "https://example.org:8443/"):
                with self.subTest(status=status, target=target):
                    seen = []
                    def handler(req):
                        seen.append(req)
                        return httpx.Response(status, headers={"Location": target})
                    with self.mock_http(handler):
                        with self.assertRaises(UpstreamResponseError):
                            await request("POST", "https://example.org/submit", data={"sequence": "PRIVATE"}, interval=0)
                    self.assertEqual(len(seen), 1)

    async def test_same_origin_submission_redirect_preserves_body(self):
        seen = []
        def handler(req):
            seen.append(req)
            return (httpx.Response(307, headers={"Location": "/accepted"})
                    if len(seen) == 1 else httpx.Response(200))
        with self.mock_http(handler):
            await request("POST", "https://example.org/submit", data={"sequence": "PRIVATE"}, interval=0)
        self.assertEqual(len(seen), 2)
        self.assertEqual(seen[0].content, seen[1].content)

    async def test_get_redirect_cannot_downgrade_tls(self):
        seen = []
        def handler(req):
            seen.append(req)
            return httpx.Response(302, headers={"Location": "http://example.org/"})
        with self.mock_http(handler):
            with self.assertRaises(UpstreamResponseError):
                await request("GET", "https://example.org/", interval=0)
        self.assertEqual(len(seen), 1)

    async def test_blast_response_does_not_echo_arbitrary_fields(self):
        sequence = "MKVLWAALLVTFLAGCIPAKFQRSALGKAVDLEK"
        body = f"Message ID#{sequence} QUERY={sequence} EMAIL=private@example.org"
        with self.mock_http(lambda req: httpx.Response(200, text=body)):
            with self.assertRaises(RuntimeError) as caught:
                await ncbi.blast_submit(sequence, email="private@example.org")
        self.assertNotIn(sequence, str(caught.exception))
        self.assertNotIn("private@example.org", str(caught.exception))
        self.assertIn("body omitted", str(caught.exception))


class SearchBudgetTests(unittest.TestCase):
    def test_large_pages_fit_and_continue_without_gaps(self):
        registry = Registry()
        for limit in (40, 100):
            offset = 0
            names = []
            while True:
                page = registry.search(limit=limit, offset=offset)
                self.assertIn("result", result_frame(1, page))
                names.extend((row["provider"], row["name"]) for row in page["results"])
                if page["next_offset"] is None:
                    break
                self.assertGreater(page["next_offset"], offset)
                offset = page["next_offset"]
            self.assertEqual(len(names), page["total"])
            self.assertEqual(len(set(names)), len(names))
