"""Remote submissions must not be retried automatically after an HTTP failure."""
from __future__ import annotations

import httpx

from providers import enrichr, ncbi, uniprot
from tests.helpers import HTTPTestCase


class SubmissionTests(HTTPTestCase):
    async def check_not_retried(self, submit):
        calls = []
        def handler(request):
            calls.append(request)
            return httpx.Response(503)
        with self.mock_http(handler):
            with self.assertRaises(httpx.HTTPStatusError):
                await submit()
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0].method, "POST")

    async def test_blast_submission_is_not_retried(self):
        await self.check_not_retried(lambda: ncbi.blast_submit(
            "MKVLWAALLVTFLAGCIPAKFQRSALGKAVDLEK", email="researcher@example.org"))

    async def test_enrichr_submission_is_not_retried(self):
        await self.check_not_retried(lambda: enrichr.enrichr_submit_genes(["TP53"]))

    async def test_uniprot_mapping_submission_is_not_retried(self):
        await self.check_not_retried(lambda: uniprot.uniprot_mapping_submit(["7157"]))
