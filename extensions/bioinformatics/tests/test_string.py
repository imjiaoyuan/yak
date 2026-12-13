"""Offline tests for the STRING provider tools."""
import httpx

from providers import string
from tests.helpers import HTTPTestCase


class StringTests(HTTPTestCase):
    async def test_string_identifiers_encoded_once_and_edge_limit(self):
        def handler(request):
            self.assertEqual(request.url.params["identifiers"], "TP53\rMDM2")
            self.assertNotIn("%250d", str(request.url).lower())
            self.assertNotIn("limit", request.url.params)
            return httpx.Response(200, json=[{"score": 0.9}] * 8)
        with self.mock_http(handler):
            self.assertEqual(len(await string.string_interactions(["TP53", "MDM2"], limit=3)), 3)
            self.assertEqual(len(await string.string_interactions(["TP53", "MDM2"], limit=1)), 1)

    async def test_string_invalid_empty_list(self):
        with self.assertRaises(ValueError):
            await string.string_interactions([])

    async def test_string_validates_species_and_protein_names(self):
        with self.assertRaises(ValueError):
            await string.string_resolve(["TP53"], species=0)
        with self.assertRaises(ValueError):
            await string.string_resolve(["TP53"], species="9606")
        with self.assertRaises(ValueError):
            await string.string_resolve(["TP53,MDM2"])
        with self.assertRaises(ValueError):
            await string.string_resolve(["TP53;MDM2"])
        with self.assertRaises(ValueError):
            await string.string_interactions(["TP53"], required_score=1001)
