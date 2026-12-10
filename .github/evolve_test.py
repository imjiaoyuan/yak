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
sys.path.insert(0, str(ROOT / "examples/extensions"))
import review  # noqa: E402
import worker  # noqa: E402

spec = importlib.util.spec_from_file_location("evolve_main", PLUGIN / "main.py")
main = importlib.util.module_from_spec(spec)
spec.loader.exec_module(main)

MOCK = '''#!/usr/bin/env python3
import json, os, subprocess, sys, time
with open(os.environ["MOCK_LOG"], "a", encoding="utf-8") as stream:
    stream.write(json.dumps({"pid": os.getpid(), "argv": sys.argv[1:], "marker": os.environ.get("YAK_EVOLVE_REVIEW")}) + "\\n")
print(json.dumps({"type":"session", "thread":"child-thread"}), flush=True)
mode = os.environ.get("MOCK_MODE", "ok")
if mode == "sleep":
    time.sleep(60)
if mode == "grandchild":
    subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    time.sleep(60)
if mode == "fail":
    print(json.dumps({"type":"error", "message":"deliberate failure"}), flush=True)
    sys.exit(1)
if mode == "noresult":
    sys.exit(0)
if mode == "budget":
    print(json.dumps({"type":"turn_end", "usage":{"input":120001}}), flush=True)
    time.sleep(60)
if mode == "toolerror":
    print(json.dumps({"type":"tool_start", "name":"skill_manage"}), flush=True)
    print(json.dumps({"type":"tool_end", "is_error":True, "summary":"write conflict"}), flush=True)
rounds = int(os.environ.get("MOCK_ROUNDS", "0"))
for _ in range(rounds):
    print(json.dumps({"type":"turn_end", "usage":{"input":10}}), flush=True)
if os.environ.get("MOCK_TRAILING", "1") == "1":
    print(json.dumps({"type":"tool_start", "name":"read"}), flush=True)
    print(json.dumps({"type":"tool_end", "is_error":False, "summary":"ok"}), flush=True)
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
        self.env.pop("YAK_EVOLVE_MIN_TOOL_CALLS", None)
        self.env.pop("YAK_EVOLVE_WINDOW", None)
        self.write_thread("parent-thread", [
            {"id": "turn-000", "ts": "2026-01-01T00:00:00Z", "prompt": "earlier work",
             "response": "done earlier", "messages": []},
            {"id": "turn-001", "ts": "2026-01-01T00:01:00Z", "prompt": "do the thing",
             "response": "tests passed", "messages": [
                {"role": "user", "content": "do the thing"},
                {"role": "assistant", "text": "running", "tool_calls": [
                    {"id": "c1", "name": "bash", "arguments": {"command": "cargo test"}}]},
                {"role": "tool_result", "name": "bash", "content": "ok 42"},
                {"role": "assistant", "text": "tests passed", "tool_calls": []},
             ]},
            {"id": "turn-002", "ts": "2026-01-01T00:02:00Z", "prompt": "do it again",
             "response": "again done", "messages": [
                {"role": "user", "content": "do it again"},
                {"role": "assistant", "text": "again done", "tool_calls": []},
             ]},
        ])

    def write_thread(self, thread, turns):
        path = self.user / "threads"
        path.mkdir(parents=True, exist_ok=True)
        (path / (thread + ".jsonl")).write_text(
            "\n".join(json.dumps(turn) for turn in turns) + "\n", encoding="utf-8")

    def context(self, thread="parent-thread", names=None, turn="turn-001"):
        return {"thread": thread, "turn": turn, "cwd": str(self.project), "model":"provider/model",
                "messages":4,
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
        self.root.chmod(0o755)
        state = worker.ReviewState(self.user / "extensions/evolve/state.json")
        state.record("a", "one", "ok")
        self.assertEqual(stat.S_IMODE(state.path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(state.path.parent.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(self.root.stat().st_mode), 0o755)

    def test_claim_is_atomic_across_processes(self):
        path = self.user / "extensions/evolve/state.json"
        script = (
            "import sys\n"
            "sys.path.insert(0, %r)\n" % str(ROOT / "examples" / "extensions")
            + "from evolve import worker\n"
            "state = worker.ReviewState(%r)\n" % str(path)
            + "print('won' if state.claim('a', 'turn-x') else 'lost')\n"
        )
        racers = [subprocess.Popen([sys.executable, "-c", script], stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True) for _ in range(4)]
        outs = sorted(r.communicate() for r in racers)
        results = sorted(out[0].strip() for out in outs)
        for out in outs:
            if out[0].strip() not in ("won", "lost"):
                raise AssertionError("racer crashed: " + out[1])
        self.assertEqual(results, ["lost", "lost", "lost", "won"])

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
    def start_child(self, mode="ok", timeout=3, env=None):
        child = worker.ChildReview("parent", "turn", [sys.executable, str(self.mock)],
                                   dict(env or self.env, MOCK_MODE=mode), timeout,
                                   lambda *args: None, cwd=str(self.project))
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

    def test_a_full_round_budget_may_still_finish_cleanly(self):
        result = self.start_child("ok", env=dict(self.env, MOCK_ROUNDS=str(worker.MAX_ROUNDS),
                                                  MOCK_TRAILING="0")).wait(8)
        self.assertTrue(result.ok, result.error)

    def test_a_request_past_the_budget_is_stopped(self):
        result = self.start_child("ok", env=dict(self.env, MOCK_ROUNDS=str(worker.MAX_ROUNDS + 1))).wait(8)
        self.assertEqual(result.status, "failed")
        self.assertIn("budget", result.error)

    def test_failure_reports_usage_and_tool_errors(self):
        result = self.start_child("toolerror").wait(5)
        self.assertEqual(result.status, "failed")
        self.assertIn("write conflict", result.error)
        result = self.start_child("budget").wait(8)
        self.assertEqual(result.status, "failed")
        self.assertGreater(result.usage.get("input", 0), 120000 - 1)

    def test_timeout_and_budget_stop_the_child(self):
        for mode in ("sleep", "budget"):
            with self.subTest(mode=mode):
                result = self.start_child(mode, timeout=0.3).wait(5)
                self.assertFalse(result.ok)
                self.assertIn(result.status, ("timeout", "failed"))

    def test_cancellation_stops_descendants_holding_the_pipes(self):
        child = self.start_child("grandchild")
        wait_for(self.calls)
        child.cancel("new task")
        result = child.wait(5)
        self.assertEqual(result.status, "cancelled")

    def test_cancellation_reaps_the_process(self):
        child = self.start_child("sleep")
        wait_for(self.calls)
        child.cancel("new task")
        result = child.wait(5)
        self.assertEqual(result.status, "cancelled")
        self.assertIsNotNone(child._process.poll())


@unittest.skipIf(os.name == "nt", "resident fake executable uses a POSIX shebang")
class ResidentTests(Fixture):
    def start(self, mode="ok", marker=False, env_extra=None):
        env = dict(self.env, MOCK_MODE=mode)
        if marker:
            env["YAK_EVOLVE_REVIEW"] = "1"
        env.update(env_extra or {})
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

    def event(self, name, context="auto", **params):
        # "auto" fills the current full context; {} or None pass through so
        # old-core frames (which carry no context at all) can be simulated
        if context == "auto":
            context = self.context()
        return self.request({"type":"event", "name":name, "params":params, "context":context})

    def begin(self, tools=3):
        self.event("agent_start", task="fix parser", model="provider/model")
        for _ in range(tools):
            self.event("tool_result", tool="read")

    def end(self, context="auto", interrupted=False):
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
        self.assertEqual(entry["last_key"], "turn-001")
        self.assertEqual(entry["child_thread"], "child-thread")
        calls = self.calls()
        argv = calls[0]["argv"]
        self.assertEqual(argv[argv.index("--tools") + 1], "read,memory,skill_manage")
        # bounded window is the default: a fresh child reading a transcript,
        # not a fork re-billing the whole history
        self.assertIn("--no-session", argv)
        self.assertNotIn("--fork", argv)
        self.assertNotIn("--session", argv)
        # the transcript file carries the reviewer pid: two windows reviewing
        # the same turn never share one path
        self.assertRegex(argv[-1], r"evolve-turn-001-\d+\.md")
        self.assertEqual(calls[0]["marker"], "1")
        self.end()
        time.sleep(0.1)
        self.assertEqual(len(self.calls()), 1)
        self.begin()  # a new task means a new review, same text or not
        self.end(self.context(turn="turn-002"))
        wait_for(lambda: len(self.calls()) == 2)
        wait_for(lambda: self.entry("ok") and self.entry("ok")["last_key"] == "turn-002")
        # the transcript is evidence for the review only: gone once it ends
        self.assertFalse(list((self.user / "tmp").glob("evolve-turn-002*.md")))

    def test_window_zero_restores_the_full_history_fork(self):
        self.start(env_extra={"YAK_EVOLVE_WINDOW": "0"})
        self.begin()
        self.end()
        wait_for(self.entry)
        argv = self.calls()[0]["argv"]
        self.assertIn("--fork", argv)
        self.assertIn("--session", argv)
        self.assertNotIn("--no-session", argv)

    def test_a_missing_thread_fails_the_review_loudly(self):
        (self.user / "threads" / "parent-thread.jsonl").unlink()
        self.start()
        self.begin()
        self.end()
        wait_for(lambda: self.entry("failed"))
        self.assertIn("cannot read the persisted thread", self.entry("failed")["error"])

    def test_the_transcript_picks_the_reviewed_round_and_bounds_its_size(self):
        self.assertEqual(main.window_rounds(), 1)
        turns = [json.loads(line) for line in
                 (self.user / "threads" / "parent-thread.jsonl").read_text(encoding="utf-8").splitlines()]
        transcript = main.render_transcript("do the thing", "tests passed", [turns[-2]], main.DEFAULT_WINDOW_CHARS)
        self.assertIn("do the thing", transcript)
        self.assertIn('tool call bash({"command": "cargo test"})', transcript)
        self.assertIn("turn-001", transcript)
        self.assertNotIn("turn-000", transcript)  # the reviewed round only
        self.assertIn("Final answer", transcript)
        tiny = main.render_transcript("t", "f", [
            {"id": "cheap", "prompt": "small", "messages": []},
            {"id": "huge", "prompt": "p" * 5000, "messages": []},
            {"id": "huge2", "prompt": "q" * 5000, "messages": []},
        ], 1000)
        self.assertIn("transcript budget is spent", tiny)
        self.assertIn("## Round cheap", tiny)
        self.assertIn("## Round huge\n", tiny)
        self.assertNotIn("huge2", tiny)
        pictured = main.render_transcript("t", "f", [
            {"id": "r", "prompt": "look", "messages": [
                {"role": "user", "content": [{"type": "image"}, {"type": "text", "text": "the chart"}]},
            ]}], 2000)
        self.assertIn("[image omitted]", pictured)
        self.assertIn("the chart", pictured)

    def test_small_tasks_are_not_reviewed_by_default(self):
        self.start()
        self.begin(tools=0)
        self.end()
        time.sleep(0.2)
        self.assertEqual(self.calls(), [])
        # the override belongs to the review host, so a second resident runs
        # with YAK_EVOLVE_MIN_TOOL_CALLS=0 in its own environment
        self.stop()
        self.start(env_extra={"YAK_EVOLVE_MIN_TOOL_CALLS": "0"})
        self.begin(tools=0)
        self.end()
        wait_for(self.entry)

    def test_a_small_task_after_a_reviewed_one_is_still_skipped(self):
        # consecutive prompts in one session: the counter must reset per task
        self.start()
        self.begin(tools=3)
        self.end()
        wait_for(self.entry)
        self.begin(tools=0)
        self.end(self.context(turn="turn-002"))
        time.sleep(0.5)
        self.assertEqual(len(self.calls()), 1)
        self.assertEqual(json.loads(
            (self.user / "extensions/evolve/state.json").read_text(encoding="utf-8")
        )["threads"].get("parent-thread", {}).get("last_key"), "turn-001")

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

    def test_old_core_skips_quietly_and_refine_still_works(self):
        self.start()
        self.begin(tools=0)
        self.event("agent_end", context={}, final_text="done", interrupted=False)
        self.event("agent_end", context={}, final_text="done again", interrupted=False)
        wait_for(lambda: "automatic reviews are skipped" in "".join(self.errors))
        text = "".join(self.errors)
        self.assertEqual(text.count("automatic reviews are skipped"), 1, text)
        self.assertEqual(self.calls(), [])
        refreshed = {"thread": "parent-thread", "cwd": str(self.project),
                     "plugins": [{"name": "memory", "tools": 1, "error": None},
                                 {"name": "skills", "tools": 1, "error": None}]}
        response = self.request({"type":"run_command", "name":"refine", "args":"lesson", "context":refreshed})
        self.assertIn("Nothing to save.", response["result"])
        argv = self.calls()[0]["argv"]
        self.assertEqual(argv[argv.index("--tools") + 1], "read,memory,skill_manage")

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

    def test_manual_refine_without_focus_replays_the_last_result(self):
        self.start()
        self.begin()
        self.end()
        wait_for(self.entry)
        refreshed = self.context()
        refreshed["messages"] = 8  # the boundary refresh changes the count
        response = self.request({"type":"run_command", "name":"refine", "args":"", "context":refreshed})
        self.assertIn("last review", response["result"])
        self.assertEqual(len(self.calls()), 1)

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
