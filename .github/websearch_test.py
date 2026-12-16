import io
import json
import os
import runpy
import sys
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class FakeResponse:
    def __init__(self, payload):
        self.payload = payload
        if isinstance(payload, str):
            self.payload = payload.encode("utf-8")

    def read(self):
        return self.payload


class WebsearchTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "websearch"))
        self.g = self.module["web_search"].__globals__

    def test_ddg_html_unwraps_links_and_unescapes_titles(self):
        page = (
            '<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&rut=1">'
            'First &amp; <b>best</b></a>'
            '<a class="result__a" href="https://example.org/b">Second</a>'
        )
        self.g["http_get"] = lambda url, timeout=15: page
        rows = self.module["_ddg_html"]("query", 5)
        self.assertEqual(rows, [("First & best", "https://example.com/a", ""),
                                 ("Second", "https://example.org/b", "")])
        self.assertEqual(self.module["_ddg_unwrap"]("//duckduckgo.com/l/?uddg=https%3A%2F%2Fx"),
                         "https://x")
        self.assertEqual(self.module["_ddg_html"]("query", 1), rows[:1])

    def test_ddg_instant_and_wikipedia_parsers(self):
        def fake_json(url, timeout=15):
            if "duckduckgo" in url:
                return {"RelatedTopics": [
                    {"Text": "Topic", "FirstURL": "https://t/1"},
                    {"Topics": [{"Text": "Nested", "FirstURL": "https://t/2"}]},
                ]}
            self.assertIn("srsearch=a+b%2Bc", url)
            return {"query": {"search": [{"title": "Some Page"},
                                         {"title": "Other"}]}}

        self.g["http_get_json"] = fake_json
        self.assertEqual(self.module["_ddg_instant"]("q", 5),
                         [("Topic", "https://t/1", ""), ("Nested", "https://t/2", "")])
        self.assertEqual(
            self.module["_wikipedia"]("a b+c", 5),
            [("Some Page", "https://en.wikipedia.org/wiki/Some_Page", ""),
             ("Other", "https://en.wikipedia.org/wiki/Other", "")])

    def test_brave_uses_its_key_and_rejects_a_bad_one(self):
        seen = {}

        def fake_urlopen(req, timeout=None):
            seen["url"] = req.full_url
            seen["token"] = req.get_header("X-subscription-token")
            return FakeResponse(json.dumps({"web": {"results": [
                {"title": "T", "url": "https://u", "description": "<b>D</b> & stuff"},
                {"title": "Two", "url": "https://v", "description": "d2"},
            ]}}))

        with patch.dict(os.environ, {"BRAVE_API_KEY": ""}), patch.object(
                urllib.request, "urlopen", fake_urlopen):
            with self.assertRaises(RuntimeError):
                self.module["_brave"]("q", 5)
        with patch.dict(os.environ, {"BRAVE_API_KEY": "k"}), patch.object(
                urllib.request, "urlopen", fake_urlopen):
            rows = self.module["_brave"]("a b", 1)
        self.assertEqual(rows, [("T — D & stuff", "https://u", "")])
        self.assertIn("q=a+b", seen["url"])
        self.assertIn("count=1", seen["url"])
        self.assertEqual(seen["token"], "k")

        def rejecting(req, timeout=None):
            raise urllib.error.HTTPError(req.full_url, 403, "Forbidden", {}, io.BytesIO(b""))

        with patch.dict(os.environ, {"BRAVE_API_KEY": "k"}), patch.object(
                urllib.request, "urlopen", rejecting):
            with self.assertRaises(RuntimeError) as caught:
                self.module["_brave"]("q", 5)
        self.assertIn("BRAVE_API_KEY rejected (HTTP 403)", str(caught.exception))

    def test_deepseek_gating_and_result_shape(self):
        seen = {}

        def fake_urlopen(req, timeout=None):
            seen["auth"] = req.get_header("Authorization")
            seen["body"] = json.loads(req.data.decode("utf-8"))
            return FakeResponse(json.dumps({"results": [
                {"title": "T", "url": "https://u", "date": "2026-01-02T03:04:05Z",
                 "summary": "S"}]}))

        self.g["DEEPSEEK_MODEL"]["on"] = True
        self.g["DEEPSEEK_KEY"]["v"] = "ds-key"
        self.assertEqual(self.module["backends"]()[0][0], "deepseek")
        self.g["DEEPSEEK_MODEL"]["on"] = False
        self.assertEqual(self.module["backends"]()[0][0], "brave")
        self.g["DEEPSEEK_MODEL"]["on"] = True
        with patch.object(urllib.request, "urlopen", fake_urlopen):
            rows = self.module["_deepseek"]("q", 99)
        self.assertEqual(rows, [("T [2026-01-02]", "https://u", "S")])
        self.assertEqual(seen["auth"], "Bearer ds-key")
        self.assertEqual(seen["body"]["count"], 50)

    def test_the_chain_falls_through_and_names_what_failed(self):
        self.g["_brave"] = lambda q, l: (_ for _ in ()).throw(RuntimeError("BRAVE_API_KEY not set"))
        self.g["_ddg_html"] = lambda q, l: (_ for _ in ()).throw(RuntimeError("ddg down"))
        self.g["_ddg_instant"] = lambda q, l: (_ for _ in ()).throw(RuntimeError("instant down"))
        self.g["_wikipedia"] = lambda q, l: [("Wiki", "https://en.wikipedia.org/wiki/Wiki", "")]
        with patch.dict(os.environ, {"BRAVE_API_KEY": ""}):
            result = self.module["web_search"]("hello world")
        self.assertTrue(result.startswith("via wikipedia (encyclopedia only)\n"), result)
        self.assertIn("1. Wiki\n   https://en.wikipedia.org/wiki/Wiki", result)
        for name in ("_ddg_instant", "_wikipedia"):
            self.g[name] = lambda q, l: (_ for _ in ()).throw(RuntimeError(name + " down"))
        with patch.dict(os.environ, {"BRAVE_API_KEY": ""}):
            empty = self.module["web_search"]("hello world")
        self.assertIn("no results for 'hello world'", empty)
        self.assertIn("ddg down", empty)
        self.assertIn("set BRAVE_API_KEY", empty)
        self.assertEqual(self.module["web_search"]("   "), "error: empty query")

    def test_as_u64_is_strict(self):
        as_u64 = self.module["as_u64"]
        self.assertIsNone(as_u64(True))
        self.assertIsNone(as_u64(-1))
        self.assertIsNone(as_u64(1.5))
        self.assertIsNone(as_u64("5"))
        self.assertEqual(as_u64(0), 0)
        self.assertEqual(as_u64(7), 7)

    def test_the_protocol_loop_answers_tool_and_command(self):
        module = self.module
        g = module["web_search"].__globals__
        g["backends"] = lambda: [("mock", lambda q, l: [("Title", "https://u", "Summary")])]
        frames = [
            {"type": "initialize", "id": 1, "params": {"user_dir": str(ROOT)}},
            {"type": "event", "id": 2, "name": "agent_start",
             "params": {"model": "deepseek/deepseek-chat"}},
            {"type": "call_tool", "id": 3, "name": "web_search", "args": {"query": "q"}},
            {"type": "run_command", "id": 4, "name": "web", "args": "q"},
        ]
        stdin = io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))
        stdout = io.StringIO()
        with patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
            module["main"]()
        replies = [json.loads(line) for line in stdout.getvalue().splitlines()]
        self.assertEqual(replies[0]["result"]["commands"], ["web"])
        self.assertEqual(replies[0]["result"]["events"], ["agent_start"])
        self.assertTrue(module["DEEPSEEK_MODEL"]["on"])
        for reply in replies[2:]:
            self.assertEqual(reply["result"], "via mock\n1. Title\n   https://u\n   Summary")


if __name__ == "__main__":
    unittest.main()
