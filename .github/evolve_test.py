"""Hermetic stdlib tests: python .github/evolve_test.py."""

import importlib.util
import json
import os
from pathlib import Path
import queue
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "examples/extensions/evolve"
sys.path.insert(0, str(PLUGIN))
import review
import worker

spec = importlib.util.spec_from_file_location("evolve_main", PLUGIN / "main.py")
main = importlib.util.module_from_spec(spec)
spec.loader.exec_module(main)

MOCK = '''#!/usr/bin/env python3
import json, os, subprocess, sys, time
with open(os.environ["MOCK_LOG"], "a", encoding="utf-8") as stream:
    stream.write(json.dumps({"pid": os.getpid(), "argv": sys.argv[1:], "marker": os.environ.get("YAK_EVOLVE_REVIEW")}) + "\\n")
print(json.dumps({"type":"session", "thread":"child-thread"}), flush=True)
mode = os.environ.get("MOCK_MODE", "ok")
if mode == "grandchild":
    subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    time.sleep(60)
if mode == "sleep":
    time.sleep(60)
if mode == "badtool":
    print(json.dumps({"type":"tool_start", "name":"skill_manage"}), flush=True)
    print(json.dumps({"type":"tool_end", "is_error":True, "summary":"write conflict"}), flush=True)
if mode == "fail":
    print(json.dumps({"type":"error", "message":"deliberate failure"}), flush=True)
    sys.exit(1)
if mode == "noresult":
    sys.exit(0)
if mode == "budget":
    print(json.dumps({"type":"turn_end", "usage":{"input":120001}}), flush=True)
    time.sleep(60)
print(json.dumps({"type":"result", "thread":"child-thread", "text":"Nothing to save.", "usage":{"input":10,"output":2}}), flush=True)
'''


def wait_for(predicate, timeout=5):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.02)
    raise AssertionError("condition did not become true")


class Fixture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="evolve-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.project = self.root / "project"
        self.project.mkdir()
        (self.project / ".git").mkdir()
        self.user = self.root / "user"
        self.mock = self.root / "mock.py"
        self.mock.write_text(MOCK, encoding="utf-8")
        self.mock.chmod(0o700)
        self.log = self.root / "calls.jsonl"
        self.env = dict(os.environ, YAK_USER_PATH=str(self.user), YAK_BIN=str(self.mock), MOCK_LOG=str(self.log))
        self.env.pop("YAK_EVOLVE_REVIEW", None)
        self.env.pop("YAK_SUBAGENT_DEPTH", None)

    def context(self, thread="parent-thread", names=None):
        return {"thread": thread, "cwd": str(self.project), "model":"provider/model", "messages":4,
                "tool_names": names if names is not None else ["read", "memory", "skill_manage", "bash"]}

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]


class StateTests(Fixture):
    def test_state_merges_writers_and_rejects_corruption(self):
        path = self.user / "extensions/evolve/state.json"
        first, second = worker.ReviewState(path), worker.ReviewState(path)
        first.record("a", "one", "ok")
        second.record("b", "two", "ok")
        self.assertEqual(first.get("b")["last_key"], "two")
        self.assertEqual(second.get("a")["last_key"], "one")
        path.write_text("broken", encoding="utf-8")
        with self.assertRaises(ValueError):
            first.get("a")
        self.assertEqual(path.read_text(encoding="utf-8"), "broken")

    @unittest.skipIf(os.name == "nt", "POSIX permissions")
    def test_state_files_are_private(self):
        state = worker.ReviewState(self.user / "extensions/evolve/state.json")
        state.record("a", "one", "ok")
        self.assertEqual(stat.S_IMODE(state.path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(state.path.parent.stat().st_mode), 0o700)

    @unittest.skipIf(os.name == "nt", "POSIX permissions")
    def test_creating_state_does_not_chmod_unmanaged_ancestors(self):
        self.root.chmod(0o755)
        state = worker.ReviewState(self.user / "extensions/evolve/state.json")
        state.record("a", "one", "ok")
        self.assertEqual(stat.S_IMODE(self.root.stat().st_mode), 0o755)

    def test_old_completion_cannot_overwrite_a_newer_review(self):
        state = worker.ReviewState(self.user / "extensions/evolve/state.json")
        state.mark_running("a", "old")
        state.mark_running("a", "new")
        state.record("a", "old", "ok")
        self.assertEqual(state.get("a")["last_key"], "new")

    def test_state_is_bounded(self):
        state = worker.ReviewState(self.user / "extensions/evolve/state.json")
        for n in range(worker.MAX_THREADS + 2):
            state.record(str(n), "one", "ok")
        self.assertIsNone(state.get("0"))
        self.assertEqual(len(json.loads(state.path.read_text())["threads"]), worker.MAX_THREADS)


class WorkerTests(Fixture):
    def start_child(self, mode="ok", timeout=3):
        child = worker.ChildReview("parent", "turn", [sys.executable, str(self.mock)],
                                   dict(self.env, MOCK_MODE=mode), timeout, lambda *args: None,
                                   cwd=str(self.project))
        child.start()
        self.addCleanup(child.cancel)
        return child

    def test_child_result_and_usage_are_captured(self):
        result = self.start_child().wait(5)
        self.assertTrue(result.ok)
        self.assertEqual(result.child_thread, "child-thread")
        self.assertEqual(result.usage["input"], 10)

    def test_child_failures_and_missing_result_are_not_success(self):
        for mode in ("fail", "noresult"):
            with self.subTest(mode=mode):
                result = self.start_child(mode).wait(5)
                self.assertEqual(result.status, "failed")
                self.assertTrue(result.error)

    def test_failed_tool_is_not_hidden_by_a_successful_final_answer(self):
        result = self.start_child("badtool").wait(5)
        self.assertEqual(result.status, "failed")
        self.assertIn("write conflict", result.error)

    def test_cancellation_stops_descendants_holding_the_pipes(self):
        child = self.start_child("grandchild")
        wait_for(self.calls)
        child.cancel("new task")
        self.assertEqual(child.wait(5).status, "cancelled")

    def test_timeout_and_budget_stop_the_child(self):
        for mode in ("sleep", "budget"):
            with self.subTest(mode=mode):
                result = self.start_child(mode, timeout=0.3).wait(5)
                self.assertFalse(result.ok)
                self.assertIn(result.status, ("timeout", "failed"))

    def test_cancellation_reaps_the_process(self):
        child = self.start_child("sleep")
        wait_for(self.calls)
        child.cancel("new task")
        result = child.wait(5)
        self.assertEqual(result.status, "cancelled")
        self.assertIsNotNone(child._process.poll())


@unittest.skipIf(os.name == "nt", "resident fake executable uses a POSIX shebang")
class ResidentTests(Fixture):
    def start(self, mode="ok", marker=False):
        env = dict(self.env, MOCK_MODE=mode)
        if marker:
            env["YAK_EVOLVE_REVIEW"] = "1"
        self.process = subprocess.Popen([sys.executable, str(PLUGIN / "main.py")],
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=subprocess.PIPE, text=True, encoding="utf-8",
                                        env=env, cwd=self.project)
        self.output = queue.Queue()
        self.errors = []
        def pump():
            for line in self.process.stdout:
                self.output.put(json.loads(line))
        def errors():
            self.errors.extend(self.process.stderr)
        self.reader = threading.Thread(target=pump, daemon=True)
        self.err_reader = threading.Thread(target=errors, daemon=True)
        self.reader.start()
        self.err_reader.start()
        self.addCleanup(self.stop)
        return self.request({"type":"initialize", "params":{"user_dir":str(self.user), "cwd":str(self.project)}})

    def send(self, message):
        message["id"] = time.time_ns()
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def request(self, message):
        self.send(message)
        return self.output.get(timeout=5)

    def event(self, name, context=None, **params):
        return self.request({"type":"event", "name":name, "params":params, "context":context or self.context()})

    def begin(self):
        self.event("agent_start", task="fix parser", model="provider/model")

    def end(self, context=None, interrupted=False):
        return self.event("agent_end", context, final_text="tests passed", interrupted=interrupted)

    def entry(self, status="ok"):
        path = self.user / "extensions/evolve/state.json"
        if not path.exists():
            return None
        entry = json.loads(path.read_text(encoding="utf-8"))["threads"].get("parent-thread")
        return entry if entry and entry["status"] == status else None

    def stop(self):
        if self.process.poll() is None:
            self.send({"type":"shutdown"})
            self.process.stdin.close()
            self.process.wait(timeout=5)
        self.reader.join(timeout=1)
        self.err_reader.join(timeout=1)
        self.process.stdout.close()
        self.process.stderr.close()

    def test_automatic_review_is_restricted_and_deduplicated(self):
        mounted = self.start()["result"]
        self.assertNotIn("tools", mounted)  # maintenance lives in memory/skills
        self.begin()
        self.end()
        entry = wait_for(self.entry)
        self.assertEqual(entry["child_thread"], "child-thread")
        calls = self.calls()
        argv = calls[0]["argv"]
        self.assertEqual(argv[argv.index("--tools") + 1], "read,memory,skill_manage")
        self.assertIn("--fork", argv)
        self.assertEqual(calls[0]["marker"], "1")
        self.end()
        time.sleep(0.1)
        self.assertEqual(len(self.calls()), 1)
        refreshed = self.context()
        refreshed["messages"] = 8
        response = self.request({"type":"run_command", "name":"refine", "args":"", "context":refreshed})
        self.assertIn("last review", response["result"])
        self.assertEqual(len(self.calls()), 1)
        self.begin()  # identical task text is still a different task
        self.end()
        wait_for(lambda: len(self.calls()) == 2)

    def test_only_available_maintenance_tools_are_selected(self):
        self.start()
        self.begin()
        self.end(self.context(names=["read", "skill_manage"]))
        wait_for(self.entry)
        argv = self.calls()[0]["argv"]
        self.assertEqual(argv[argv.index("--tools") + 1], "read,skill_manage")

    def test_new_input_cancels_review(self):
        self.start("sleep")
        self.begin()
        self.end()
        wait_for(self.calls)
        self.event("input", text="next task")
        wait_for(lambda: self.entry("cancelled"))

    def test_branch_change_cancels_review(self):
        self.start("sleep")
        self.begin()
        self.end()
        wait_for(self.calls)
        self.event("session_before_tree", thread="parent-thread", kept_turns=1)
        wait_for(lambda: self.entry("cancelled"))

    def test_shutdown_and_eof_reap_review(self):
        self.start("sleep")
        self.begin()
        self.end()
        wait_for(self.calls)
        self.process.stdin.close()
        self.process.wait(timeout=5)
        self.reader.join(timeout=1)
        self.err_reader.join(timeout=1)
        self.assertIsNotNone(self.entry("cancelled"))

    def test_recursion_and_interrupted_tasks_do_not_run(self):
        result = self.start(marker=True)["result"]
        self.assertEqual(result["events"], [])
        self.begin()
        self.end()
        time.sleep(0.1)
        self.assertEqual(self.calls(), [])

    def test_interrupted_task_does_not_run(self):
        self.start()
        self.begin()
        self.end(interrupted=True)
        time.sleep(0.1)
        self.assertEqual(self.calls(), [])

    def test_manual_refine_returns_a_result(self):
        self.start()
        self.begin()
        response = self.request({"type":"run_command", "name":"refine", "args":"parser lesson", "context":self.context()})
        self.assertIn("Nothing to save.", response["result"])

    def test_persistence_failure_is_not_reviewed_as_an_old_transcript(self):
        self.start()
        context = dict(self.context(), persist_error="disk full")
        response = self.request({"type":"run_command", "name":"refine", "args":"", "context":context})
        self.assertIn("disk full", response["error"])
        self.assertEqual(self.calls(), [])

    def test_missing_thread_is_reported_without_guessing(self):
        self.start()
        response = self.request({"type":"run_command", "name":"refine", "args":"", "context":self.context(thread=None)})
        self.assertIn("no persisted thread", response["error"])
        self.assertEqual(self.calls(), [])


class PromptTests(unittest.TestCase):
    def test_unavailable_tools_are_excluded_and_failures_report_errors(self):
        prompt = review.build_prompt("task", "answer", "focus", {"memory":"no", "skills":"yes"})
        self.assertIn("memory tool is not mounted", prompt)
        self.assertIn("focus", prompt)
        result = review.ReviewResult("failed", text="partial answer", error="write failed")
        self.assertEqual(result.report(), "write failed")


if __name__ == "__main__":
    unittest.main()
