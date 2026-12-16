import contextlib
import http.server
import io
import json
import os
import runpy
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"

PAGE = (
    "<html><head><title>Example   Page</title>"
    "<style>body{color:red}</style>"
    "<script>var secret = 1;</script></head>"
    "<body><p>Hello &amp; &lt;world&gt;</p><div>Body   text here</div></body></html>"
)
HOLLOW = ("<html><head><title>App</title><script>render()</script></head>"
          "<body><div id='root'></div></body></html>")


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        routes = {
            "/page": (200, "text/html", PAGE.encode("utf-8")),
            "/hollow": (200, "text/html", HOLLOW.encode("utf-8")),
            "/json": (200, "application/json", b'{"a": 1}'),
            "/plain": (200, "text/plain", ("z" * 400).encode("utf-8")),
            "/big": (200, "text/plain", b"a" * 5000),
            "/badutf8": (200, "text/plain", b"\xff\xfe"),
            "/jsonpage": (200, "text/html",
                          (PAGE + "<p>" + "word " * 100 + "</p>").encode("utf-8")),
        }
        if self.path == "/redirect":
            self.send_response(302)
            self.send_header("Location", "/page")
            self.end_headers()
            return
        status, content_type, body = routes.get(self.path, (404, "text/plain", b"nope"))
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class WebfetchTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        cls.base = "http://127.0.0.1:%d" % cls.server.server_port
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "webfetch"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = Path(self.scratch.name)

    def drive(self, frames):
        stdin = io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))
        stdout = io.StringIO()
        with patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
            self.module["main"]()
        return [json.loads(line) for line in stdout.getvalue().splitlines()]

    def fetch(self, path):
        return self.drive([
            {"type": "initialize", "id": 1,
             "params": {"user_dir": str(self.user)}},
            {"type": "call_tool", "id": 2, "name": "webfetch",
             "args": {"url": self.base + path}, "context": {}},
        ])[1]

    def test_html_comes_back_as_text_with_its_title_and_no_scripts(self):
        reply = self.fetch("/page")
        result = reply["result"]
        self.assertTrue(result.startswith("Example Page\n\n"), result)
        self.assertIn("Hello & <world>", result)
        self.assertIn("text here", result)
        self.assertNotIn("secret", result)
        self.assertNotIn("color:red", result)

    def test_a_redirect_reports_the_final_url(self):
        result = self.fetch("/redirect")["result"]
        self.assertIn("[final URL: %s/page]" % self.base, result)
        self.assertIn("text here", result)

    def test_a_json_body_passes_through_unchanged(self):
        self.assertEqual(self.fetch("/json")["result"], '{"a": 1}')

    def test_an_http_error_and_a_bad_url_are_typed_errors(self):
        missing = self.fetch("/missing")
        self.assertIn("HTTP 404", missing["error"])
        refused = self.fetch("/page") and self.drive([
            {"type": "initialize", "id": 1, "params": {"user_dir": str(self.user)}},
            {"type": "call_tool", "id": 2, "name": "webfetch",
             "args": {"url": "ftp://example.com/x"}, "context": {}},
        ])[1]
        self.assertIn("only http(s) URLs are allowed", refused["error"])

    def test_a_non_utf8_body_is_an_error(self):
        reply = self.fetch("/badutf8")
        self.assertIn("non-UTF-8 body", reply["error"])

    def test_an_oversized_body_is_refused_with_its_cap_named(self):
        g = self.module["fetch"].__globals__
        g["DOWNLOAD_MAX_BYTES"] = 500
        reply = self.fetch("/big")
        self.assertIn("body exceeds 500 B", reply["error"])

    def test_truncation_keeps_the_head_and_marks_the_cut(self):
        truncated = self.module["truncate_head_marked"]
        self.assertEqual(truncated("a\nb\nc\n", max_lines=2),
                         "a\nb\n[output truncated]\n")
        cut = truncated("x" * 100, max_bytes=10)
        self.assertTrue(cut.startswith("x"))
        self.assertLess(len(cut), 60)
        self.assertIn("[output truncated]", cut)

    def test_html_stripping_and_title_helpers(self):
        module = self.module
        self.assertEqual(module["extract_title"](PAGE), "Example Page")
        self.assertIsNone(module["extract_title"]("<p>no title</p>"))
        self.assertEqual(module["html_to_text"]("<p>a</p><p>b</p>"), "a\n\nb")
        self.assertEqual(module["ds_unescape"](r"\# heading"), "# heading")
        fenced = "```\n\\# code\n```\n\\- item"
        self.assertEqual(module["ds_unescape"](fenced), "```\n\\# code\n```\n- item")

    def test_a_deepseek_key_comes_from_the_env_or_the_provider_config(self):
        module = self.module
        with patch.dict(os.environ, {"DEEPSEEK_API_KEY": "env-key"}):
            self.assertEqual(module["deepseek_key"](str(self.user)), "env-key")
        with patch.dict(os.environ, {"DEEPSEEK_API_KEY": "", "DS_TOKEN": "expanded"}):
            (self.user / "config.json").write_text(json.dumps({
                "providers": {"deepseek": {"api_key": "${DS_TOKEN}"}}}), encoding="utf-8")
            self.assertEqual(module["deepseek_key"](str(self.user)), "expanded")
            self.drive([{"type": "initialize", "id": 1,
                         "params": {"user_dir": str(self.user)}}])
            self.assertEqual(module["DEEPSEEK_KEY"]["v"], "expanded")

    def test_markdown_requires_a_deepseek_session_and_uses_that_path(self):
        module = self.module
        refused = self.drive([
            {"type": "initialize", "id": 1, "params": {"user_dir": str(self.user)}},
            {"type": "call_tool", "id": 2, "name": "webfetch",
             "args": {"url": self.base + "/page", "markdown": True}, "context": {}},
        ])[1]
        self.assertIn("needs a deepseek-model session", refused["error"])
        g = module["webfetch"].__globals__
        g["DEEPSEEK_MODEL"]["on"] = True
        g["DEEPSEEK_KEY"]["v"] = "k"
        g["ds_fetch"] = lambda url: ("# Title\nbody", "Title")
        result = module["webfetch"]({"url": self.base + "/page", "markdown": True})
        self.assertEqual(result, ("[via deepseek fetch]\n# Title\nbody", None))

    def test_a_direct_failure_or_hollow_page_falls_back_to_deepseek(self):
        module = self.module
        g = module["webfetch"].__globals__
        g["DEEPSEEK_MODEL"]["on"] = True
        g["DEEPSEEK_KEY"]["v"] = "k"
        g["ds_fetch"] = lambda url: ("# Rendered\nbody", "Rendered")
        failed = module["webfetch"]({"url": self.base + "/missing"})
        self.assertTrue(failed[0].startswith("[via deepseek fetch (direct fetch failed)]"))
        self.assertIn("[direct: Failed to fetch", failed[0])
        hollow = module["webfetch"]({"url": self.base + "/hollow"})
        self.assertTrue(hollow[0].startswith("[via deepseek fetch (empty page)]"))

        def boom(url):
            raise Exception("DeepSeek fetch: HTTP 500")

        g["ds_fetch"] = boom
        err = module["webfetch"]({"url": self.base + "/missing"})[1]
        self.assertIn("HTTP 404", err)
        self.assertIn("DeepSeek fetch: HTTP 500", err)


if __name__ == "__main__":
    unittest.main()
