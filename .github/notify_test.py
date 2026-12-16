import contextlib
import io
import json
import os
import runpy
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class NotifyExtensionTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "notify.py"))
        self.calls = []
        globals_ = self.module["handle"].__globals__
        self.globals = globals_
        globals_["notify"] = lambda title, body: self.calls.append((title, body))

    def event(self, name, params):
        return self.module["handle"]({"type": "event", "name": name, "params": params})

    def test_agent_end_body_carries_the_first_line_and_cwd(self):
        self.event("agent_end", {"final_text": "\n  line one  \nline two", "cwd": "/proj/x"})
        self.assertEqual(self.calls, [("yak", "line one\n/proj/x")])
        long_line = "x" * (self.module["SUMMARY_CHARS"] + 10)
        self.event("agent_end", {"final_text": long_line, "cwd": "/p"})
        self.assertEqual(
            self.calls[-1][1],
            "x" * self.module["SUMMARY_CHARS"] + "…\n/p",
        )

    def test_focus_and_interrupt_suppress_and_always_overrides_focus(self):
        self.event("agent_end", {"final_text": "done", "focused": True, "cwd": "/p"})
        self.event("approval", {"tool": "bash", "preview": "ls", "focused": True, "cwd": "/p"})
        self.event("agent_end", {"final_text": "done", "interrupted": True, "cwd": "/p"})
        self.assertEqual(self.calls, [])
        self.globals["NOTIFY_WHEN"] = "always"
        self.event("agent_end", {"final_text": "done", "focused": True, "cwd": "/p"})
        self.assertEqual(len(self.calls), 1)

    def test_approval_pings_stay_quiet_per_cwd_for_the_window(self):
        ticks = iter([0.0, 1.0, 2.0, 121.0])
        self.globals["time"] = types.SimpleNamespace(monotonic=lambda: next(ticks))
        self.event("approval", {"tool": "bash", "preview": "rm -rf build", "cwd": "/a"})
        self.event("approval", {"tool": "bash", "preview": "again", "cwd": "/a"})
        self.event("approval", {"tool": "write", "preview": "x", "cwd": "/b"})
        self.event("approval", {"tool": "bash", "preview": "later", "cwd": "/a"})
        self.assertEqual([title for title, _ in self.calls],
                         ["yak — approval requested"] * 3)
        self.assertEqual(self.calls[0][1], "bash: rm -rf build\n/a")
        self.assertEqual(self.calls[1][1], "write: x\n/b")
        self.assertEqual(self.calls[2][1], "bash: later\n/a")

    def test_a_subagent_child_runs_silent(self):
        stderr = io.StringIO()
        with patch.dict(os.environ, {"YAK_SUBAGENT_DEPTH": "1"}), \
                contextlib.redirect_stderr(stderr):
            module = runpy.run_path(str(ROOT / "notify.py"))
            calls = []
            module["handle"].__globals__["notify"] = lambda t, b: calls.append((t, b))
            module["handle"]({"type": "event", "name": "agent_end",
                              "params": {"final_text": "child done", "cwd": "/tmp/wt"}})
        self.assertEqual(calls, [])

    def test_platform_dispatch_and_quoted_payloads(self):
        notify = self.module["notify"]
        with patch("platform.system", return_value="Linux"), \
                patch.dict(os.environ, {}, clear=False), \
                patch("shutil.which", return_value=None):
            os.environ.pop("KONSOLE_DBUS_SESSION", None)
            self.assertEqual(notify("yak", "body"), "notify-send not found")
        with patch("platform.system", return_value="FreeBSD"):
            self.assertEqual(notify("yak", "body"), "no notifier for FreeBSD")
        with patch("platform.system", return_value="Darwin"), \
                patch("subprocess.Popen") as popen:
            self.assertIsNone(notify('say "hi"', "a < b\nc"))
        argv = popen.call_args.args[0]
        self.assertEqual(argv[0], "osascript")
        self.assertIn("display notification", argv[2])
        self.assertIn("a < b", argv[2])
        self.assertIn('with title "say \\"hi\\""', argv[2])
        with patch("platform.system", return_value="Windows"), \
                patch("subprocess.Popen") as popen:
            self.assertIsNone(notify("it's", "b'o'dy"))
        argv = popen.call_args.args[0]
        self.assertEqual(argv[0], "powershell")
        self.assertIn("it''s", argv[-1])
        self.assertIn("b''o''dy", argv[-1])
        self.assertEqual(popen.call_args.kwargs["creationflags"], 0x08000000)

    def test_escape_and_first_line_helpers(self):
        module = self.module
        self.assertEqual(module["escape"]("a < b & c > d"), "a &lt; b &amp; c &gt; d")
        self.assertEqual(module["first_line"](""), "(no text)")
        self.assertEqual(module["first_line"]("\n\n  hello \nworld"), "hello")


if __name__ == "__main__":
    unittest.main()
