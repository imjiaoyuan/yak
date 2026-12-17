"""Behavior tests for the context_window plugin."""

import json
import os
import runpy
import tempfile
import unittest

from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "extensions/context_window.py"


class ContextWindowTests(unittest.TestCase):
    def setUp(self):
        namespace = runpy.run_path(str(PLUGIN))
        self.module = namespace["render"].__globals__
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-context-plugin-")
        self.user = Path(self.tmp.name)
        self.module["USER_DIR"] = str(self.user)
        config = {
            "providers": {
                "alpha": {
                    "kind": "openai-compat",
                    "base_url": "http://localhost",
                    "models": ["m1", "m2"],
                    "options": {"context_window": "100000"},
                },
                "beta": {
                    "kind": "anthropic",
                    "base_url": "http://localhost",
                    "models": ["m3"],
                },
            },
            "models": {
                "options": {
                    "alpha/m2": {"context_window": "200000"},
                    "m3": {"context_window": 128000},
                }
            },
        }
        (self.user / "config.json").write_text(json.dumps(config), encoding="utf-8")

    def tearDown(self):
        self.tmp.cleanup()

    def test_current_session_shows_bar_percent_and_remaining(self):
        context = {
            "qualified_model": "alpha/m2",
            "model": "m2",
            "messages": 4,
            "context": {
                "tokens": 50000,
                "window": 200000,
                "percent": 25.0,
                "remaining": 150000,
                "compact_at": 183616,
                "source": "provider_calibrated",
                "breakdown": {"system": 100, "tools": 200, "messages": 300},
                "unpriced_attachments": 1,
            },
        }
        text = self.module["render"](context, "")
        self.assertIn("alpha/m2", text)
        self.assertIn("50,000 / 200,000 tokens", text)
        self.assertIn("25.0%", text)
        self.assertIn("[#####---------------] 25.0%", text)
        self.assertIn("150,000 remaining", text)
        self.assertIn("auto at 183,616", text)
        self.assertIn("1 attachment(s)", text)
        context["context"]["tokens"] = 190000
        message = self.module["render"](context, "")
        self.assertIn("at/over the auto-compaction threshold", message)

    def test_configured_model_uses_provider_and_model_options(self):
        context = {
            "qualified_model": "alpha/m2",
            "context": {"tokens": 50000, "window": 200000},
        }
        text = self.module["render"](context, "alpha/m1")
        self.assertIn("alpha/m1", text)
        self.assertIn("100,000 tokens", text)
        self.assertIn("50.0% of this window", text)
        self.assertIn("[##########----------] 50.0%", text)
        self.assertIn("note     active session uses alpha/m2", text)
        text = self.module["render"](context, "m3")
        self.assertIn("beta/m3", text)
        self.assertIn("128,000 tokens", text)
        self.assertIn("39.1% of this window", text)

    def test_unknown_window_and_all_listing(self):
        context = {
            "qualified_model": "beta/m3",
            "context": {
                "tokens": 1000,
                "window": None,
                "percent": None,
                "remaining": None,
                "compact_at": None,
                "source": "estimated",
                "breakdown": {},
                "unpriced_attachments": 0,
            },
        }
        text = self.module["render"]({"qualified_model": "unknown/m"}, "")
        self.assertIn("window unknown", text)
        self.assertIn("context_window", text)
        listed = self.module["render"]({"qualified_model": "alpha/m2"}, "all")
        self.assertIn("alpha/m1", listed)
        self.assertIn("alpha/m2", listed)
        self.assertIn("beta/m3", listed)
        self.assertIn("128,000 tokens", listed)
        self.assertIn("← current", listed)


if __name__ == "__main__":
    unittest.main()
