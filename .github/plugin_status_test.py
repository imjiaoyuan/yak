"""Read-only diagnostics formatting, pagination and resident protocol."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import faulthandler
import unittest

PLUGIN = Path(__file__).resolve().parents[1] / "extensions" / "plugin_status.py"
MODULE = runpy.run_path(str(PLUGIN))


def fixture(count=3):
    plugins = []
    for index in range(count):
        plugins.append({
            "name": f"plugin-{index}", "kind": "resident", "state": "dormant",
            "error": None, "version": None, "required": False,
            "exposure": "discovery", "startup": "on_call", "commands": 0,
            "tools": [{"name": f"tool-{tool}", "tier": "read", "timeout_secs": None,
                       "selection": {"exposed": None, "discoverable": True,
                                     "callable": tool == 0}} for tool in range(3)],
        })
    return {"extension_inventory": {"observed_at_ms": 123, "plugins": plugins,
                                    "configured_disabled": ["disabled"]}}


class PluginStatusTests(unittest.TestCase):
    def test_summary_pages_plugins_without_returning_tool_lists(self):
        result = MODULE["inspect"]({"limit": 2}, fixture())
        self.assertEqual(result["total"], 3)
        self.assertEqual(result["next_offset"], 2)
        self.assertEqual(len(result["plugins"]), 2)
        self.assertEqual(result["plugins"][0]["selected_tool_count"], 1)
        self.assertNotIn("tools", result["plugins"][0])
        self.assertIn("--tools", result["plugins"][0]["selection_hint"])
        last = MODULE["inspect"]({"offset": 2}, fixture())
        self.assertEqual(last["plugins"][0]["name"], "plugin-2")
        self.assertIsNone(last["next_offset"])

    def test_tool_detail_pages_exact_plugin_and_retains_selection(self):
        result = MODULE["inspect"]({"plugin": "plugin-1", "detail": "tools", "limit": 1, "offset": 1}, fixture())
        self.assertEqual(result["total"], 3)
        self.assertEqual(result["next_offset"], 2)
        tool = result["plugins"][0]["tools"][0]
        self.assertEqual(tool["name"], "tool-1")
        self.assertFalse(tool["selection"]["callable"])

    def test_missing_and_configured_disabled_are_not_conflated(self):
        for name, state in (("disabled", "configured_disabled"), ("missing", "not_discovered"),
                            ("PLUGIN-1", "not_discovered")):
            result = MODULE["inspect"]({"plugin": name}, fixture())
            self.assertEqual(result["state"], state)
            self.assertIn("/reload", result["hint"])

    def test_missing_host_inventory_is_an_explicit_error(self):
        with self.assertRaisesRegex(ValueError, "unavailable"):
            MODULE["inspect"]({}, {})

    def test_invalid_queries_are_rejected(self):
        for arguments in ([], {"plugin": " "}, {"plugin": 1}, {"detail": "tools"},
                          {"detail": "unknown"}, {"limit": True}, {"limit": 0},
                          {"limit": 51}, {"offset": -1}, {"offset": 0.5}, {"unknown": 1}):
            with self.subTest(arguments=arguments), self.assertRaises(ValueError):
                MODULE["inspect"](arguments, fixture())

    def test_state_hints_do_not_claim_runtime_validation_or_safe_retry(self):
        for state, expected in (("dormant", "Not started"), ("declared", "not checked"),
                                ("stopped", "already have taken effect"),
                                ("failed", "No retry"), ("ready", "observation time")):
            context = fixture(1)
            context["extension_inventory"]["plugins"][0]["state"] = state
            result = MODULE["inspect"]({}, context)
            self.assertIn(expected, result["plugins"][0]["hint"])

    def test_commands_render_states_and_support_help(self):
        self.assertIn("usage:", MODULE["command"]("-h", {}))
        rendered = MODULE["command"]("plugin-1", fixture())
        self.assertIn("plugin-1: dormant", rendered)
        self.assertIn("1/3 tool(s) selected", rendered)
        self.assertIn("/reload preserves", rendered)
        self.assertIn("Configured disabled: disabled", rendered)
        self.assertNotIn("plugin-0:", rendered)
        with self.assertRaises(ValueError):
            MODULE["command"]("one two", fixture())

    def test_resident_protocol_is_read_only_and_utf8(self):
        context = fixture(1)
        context["extension_inventory"]["plugins"][0]["error"] = "参数声明不匹配"
        frames = [
            {"id": 1, "type": "initialize", "params": {}},
            {"id": 2, "type": "call_tool", "name": "plugin_status", "args": {}, "context": context},
            {"id": 3, "type": "run_command", "name": "plugins", "args": "plugin-0", "context": context},
            {"id": 4, "type": "call_tool", "name": "unknown", "args": {}, "context": context},
            {"id": 5, "type": "call_tool", "name": "plugin_status", "args": {}},
            {"type": "shutdown"},
        ]
        with tempfile.TemporaryDirectory() as scratch:
            out = subprocess.run([sys.executable, str(PLUGIN)],
                                 input="".join(json.dumps(frame) + "\n" for frame in frames),
                                 capture_output=True, text=True, encoding="utf-8", cwd=scratch, timeout=10)
            self.assertEqual(out.returncode, 0, out.stderr)
            self.assertEqual(list(Path(scratch).iterdir()), [])
        replies = [json.loads(line) for line in out.stdout.splitlines()]
        self.assertEqual(len(replies), 5)
        handshake = replies[0]["result"]
        self.assertEqual(handshake["tools"][0]["tier"], "read")
        self.assertEqual(handshake["context_fields"], ["extension_inventory"])
        self.assertNotIn("events", handshake)
        self.assertNotIn("gate", handshake)
        self.assertIn("参数声明不匹配", replies[1]["result"])
        self.assertIn("plugin-0", replies[2]["result"])
        self.assertIn("unknown tool", replies[3]["error"])
        self.assertIn("unavailable", replies[4]["error"])


faulthandler.dump_traceback_later(240, exit=True)


if __name__ == "__main__":
    unittest.main()
