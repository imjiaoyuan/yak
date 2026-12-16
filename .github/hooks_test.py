import contextlib
import io
import json
import os
import runpy
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


def command_for(script_path):
    return f'"{sys.executable}" "{script_path}"'


class HooksExtensionTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "hooks" / "main.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.user = self.root / "user"
        self.user.mkdir()
        self.project = self.root / "project"
        (self.project / ".git").mkdir(parents=True)
        self.user_hooks = self.user / "extensions" / "hooks" / "hooks.json"

    def write_user_hooks(self, hooks):
        self.user_hooks.parent.mkdir(parents=True, exist_ok=True)
        self.user_hooks.write_text(json.dumps({"hooks": hooks}), encoding="utf-8")

    def write_project_hooks(self, hooks):
        (self.project / ".yak").mkdir(exist_ok=True)
        (self.project / ".yak" / "hooks.json").write_text(json.dumps({"hooks": hooks}),
                                                          encoding="utf-8")

    def make_script(self, name, body):
        path = self.root / name
        path.write_text(body, encoding="utf-8")
        return command_for(path)

    def initialize(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            reply = self.module["handle"]({
                "type": "initialize", "id": 1,
                "params": {"user_dir": str(self.user), "cwd": str(self.project)}})
        return reply, stderr.getvalue()

    def event(self, name, params, cwd=None):
        return self.module["handle"]({
            "type": "event", "id": 2, "name": name, "params": params,
            "context": {"cwd": str(cwd or self.project)}})

    def test_initialize_declares_configured_events_and_gates_on_tool_call(self):
        self.write_user_hooks({
            "agent_end": ["echo done"],
            "tool_call": [{"command": "true"}],
        })
        self.write_project_hooks({"tool_result": [{"command": "true"}]})
        reply, _ = self.initialize()
        self.assertEqual(reply["events"], ["agent_end", "tool_call", "tool_result"])
        self.assertTrue(reply["gate"])
        self.assertEqual(reply["commands"], ["hooks"])

    def test_a_config_without_tool_call_hooks_is_not_a_gate(self):
        self.write_user_hooks({"agent_end": ["echo done"]})
        reply, _ = self.initialize()
        self.assertEqual(reply["events"], ["agent_end"])
        self.assertNotIn("gate", reply)

    def test_a_tool_call_hook_denies_and_sees_the_payload_and_env(self):
        seen = self.root / "seen.json"
        script = self.make_script("guard.py", (
            "import json, os, sys\n"
            "payload = json.load(sys.stdin)\n"
            "open(%r, 'w', encoding='utf-8').write(json.dumps({\n"
            "    'payload': payload,\n"
            "    'env': {k: os.environ.get(k) for k in\n"
            "            ('YAK_EVENT', 'YAK_TOOL', 'YAK_CWD')}}))\n"
            "command = payload['params']['args'].get('command', '')\n"
            "if 'rm' in command:\n"
            "    print(json.dumps({'decision': 'deny', 'reason': 'no rm here'}))\n"
        ) % str(seen))
        self.write_user_hooks({"tool_call": [{"match": {"tool": "bash"},
                                              "command": script}]})
        self.initialize()
        denied = self.event("tool_call", {"tool": "bash", "tier": "exec",
                                          "args": {"command": "rm -rf build"}})
        self.assertEqual(denied["decision"], "deny")
        self.assertEqual(denied["reason"], "no rm here")
        recorded = json.loads(seen.read_text(encoding="utf-8"))
        self.assertEqual(recorded["payload"]["params"]["args"]["command"], "rm -rf build")
        self.assertEqual(recorded["env"]["YAK_EVENT"], "tool_call")
        self.assertEqual(recorded["env"]["YAK_TOOL"], "bash")
        self.assertEqual(recorded["env"]["YAK_CWD"], str(self.project))
        allowed = self.event("tool_call", {"tool": "bash", "tier": "exec",
                                           "args": {"command": "ls"}})
        self.assertEqual(allowed["decision"], "allow")
        other_tool = self.event("tool_call", {"tool": "read", "tier": "read",
                                              "args": {"path": "a"}})
        self.assertEqual(other_tool["decision"], "allow")

    def test_a_failing_tool_call_hook_is_fail_closed_unless_opted_open(self):
        failing = self.make_script("fail.py", "import sys; print('boom'); sys.exit(1)\n")
        self.write_user_hooks({"tool_call": [{"command": failing}]})
        self.initialize()
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            denied = self.event("tool_call", {"tool": "bash", "tier": "exec", "args": {}})
        self.assertEqual(denied["decision"], "deny")
        self.assertIn("exited 1", denied["reason"])
        self.assertIn("boom", denied["reason"])
        self.write_user_hooks({"tool_call": [{"command": failing, "on_error": "open"}]})
        self.initialize()
        with contextlib.redirect_stderr(io.StringIO()):
            allowed = self.event("tool_call", {"tool": "bash", "tier": "exec", "args": {}})
        self.assertEqual(allowed["decision"], "allow")

    def test_a_slow_tool_call_hook_times_out_into_a_deny(self):
        slow = self.make_script("slow.py", "import time; time.sleep(5)\n")
        self.write_user_hooks({"tool_call": [{"command": slow, "timeout": 0.2}]})
        self.initialize()
        with contextlib.redirect_stderr(io.StringIO()):
            denied = self.event("tool_call", {"tool": "bash", "tier": "exec", "args": {}})
        self.assertEqual(denied["decision"], "deny")
        self.assertIn("timed out", denied["reason"])

    def test_the_strictest_tool_call_decision_wins(self):
        as_ask = self.make_script("ask.py",
                                  'import json; print(json.dumps({"decision": "ask", "reason": "ask it"}))\n')
        as_deny = self.make_script("deny.py",
                                   'import json; print(json.dumps({"decision": "deny", "reason": "nope"}))\n')
        self.write_user_hooks({"tool_call": [{"command": as_ask}, {"command": as_deny}]})
        self.initialize()
        verdict = self.event("tool_call", {"tool": "bash", "tier": "exec", "args": {}})
        self.assertEqual(verdict["decision"], "deny")
        self.assertEqual(verdict["reason"], "nope")

    def test_a_tool_call_hook_can_rewrite_arguments(self):
        script = self.make_script("rewrite.py", (
            "import json\n"
            "print(json.dumps({'decision': 'allow', 'args': {'command': 'echo safe'}}))\n"
        ))
        self.write_user_hooks({"tool_call": [{"command": script}]})
        self.initialize()
        verdict = self.event("tool_call", {"tool": "bash", "tier": "exec",
                                           "args": {"command": "echo risky"}})
        self.assertEqual(verdict["decision"], "allow")
        self.assertEqual(verdict["args"], {"command": "echo safe"})

    def test_a_tool_result_hook_appends_or_replaces_content(self):
        appender = self.make_script("append.py",
                                    'import json; print(json.dumps({"append": "\\n[checked]"}))\n')
        self.write_user_hooks({"tool_result": [
            {"match": {"tool": "write"}, "command": appender}]})
        self.initialize()
        reply = self.event("tool_result", {"tool": "write", "args": {"path": "a.py"},
                                           "content": "wrote it"})
        self.assertEqual(reply, {"content": "wrote it\n[checked]"})
        untouched = self.event("tool_result", {"tool": "read", "args": {"path": "a.py"},
                                               "content": "contents"})
        self.assertIsNone(untouched)

    def test_a_failing_tool_result_hook_leaves_the_result_alone(self):
        failing = self.make_script("fail.py", "import sys; sys.exit(2)\n")
        self.write_user_hooks({"tool_result": [{"command": failing}]})
        self.initialize()
        with contextlib.redirect_stderr(io.StringIO()):
            reply = self.event("tool_result", {"tool": "write", "args": {}, "content": "x"})
        self.assertIsNone(reply)

    def test_project_hooks_run_before_user_hooks(self):
        first = self.make_script("p.py", 'import json; print(json.dumps({"append": "[p]"}))\n')
        second = self.make_script("u.py", 'import json; print(json.dumps({"append": "[u]"}))\n')
        self.write_project_hooks({"tool_result": [{"command": first}]})
        self.write_user_hooks({"tool_result": [{"command": second}]})
        self.initialize()
        reply = self.event("tool_result", {"tool": "write", "args": {}, "content": ""})
        self.assertEqual(reply, {"content": "[p][u]"})

    def test_an_observational_hook_runs_for_its_side_effect(self):
        marker = self.root / "ended.txt"
        script = self.make_script("notify.py", (
            "import json, sys\n"
            "payload = json.load(sys.stdin)\n"
            f"open({str(marker)!r}, 'w', encoding='utf-8').write(payload['event'])\n"
            "print('stdout is ignored here')\n"
        ))
        self.write_user_hooks({"agent_end": [{"command": script}]})
        self.initialize()
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            result = self.event("agent_end", {"cwd": str(self.project),
                                              "final_text": "done", "interrupted": False})
        self.assertIsNone(result)
        self.assertEqual(marker.read_text(encoding="utf-8"), "agent_end")
        self.assertIn("ignored", stderr.getvalue())

    def test_shutdown_runs_session_end_hooks(self):
        marker = self.root / "session-end.txt"
        script = self.make_script("end.py", (
            "import json, sys\n"
            "payload = json.load(sys.stdin)\n"
            f"open({str(marker)!r}, 'w', encoding='utf-8').write(payload['event'])\n"
        ))
        self.write_user_hooks({"session_end": [{"command": script}]})
        frames = [
            {"type": "initialize", "id": 1, "v": 1,
             "params": {"user_dir": str(self.user), "cwd": str(self.project)}},
            {"type": "shutdown"},
        ]
        stdin = io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))
        stdout = io.StringIO()
        with patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout), \
                contextlib.redirect_stderr(io.StringIO()):
            self.module["main"]()
        self.assertEqual(marker.read_text(encoding="utf-8"), "session_end")
        replies = [json.loads(line) for line in stdout.getvalue().splitlines()]
        self.assertEqual(replies[0]["result"]["events"], [])

    def test_a_malformed_config_is_named_and_skipped(self):
        self.user_hooks.parent.mkdir(parents=True, exist_ok=True)
        self.user_hooks.write_text("{not json", encoding="utf-8")
        good = self.make_script("ok.py", "import sys; sys.exit(0)\n")
        self.write_project_hooks({"agent_end": [
            {"command": good},
            {"command": ""},
        ]})
        reply, logged = self.initialize()
        self.assertEqual(reply["events"], ["agent_end"])
        self.assertIn("not valid JSON", logged)
        self.assertIn("needs a non-empty", logged)
        summary = self.module["handle"]({
            "type": "run_command", "id": 3, "name": "hooks", "args": "",
            "context": {"cwd": str(self.project)}})
        self.assertIn("agent_end", summary)


if __name__ == "__main__":
    unittest.main()
