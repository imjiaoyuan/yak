import contextlib
import io
import json
import os
import runpy
import tempfile
import unittest
from datetime import datetime
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class TodoBoardTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "todo_board.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = os.path.join(self.scratch.name, "user")
        self.cwd = os.path.join(self.scratch.name, "work")

    def test_a_written_board_persists_in_the_plugin_home_and_reads_back(self):
        module = self.module
        state = {}
        module["handle"]({"type": "initialize", "id": 1,
                          "params": {"user_dir": self.user}}, state)
        with patch.object(os, "getcwd", return_value=self.cwd), \
                contextlib.redirect_stdout(io.StringIO()):
            reply = module["handle"]({
                "type": "call_tool", "id": 2, "name": "todo_write",
                "args": {"todos": [{"step": "one", "status": "in_progress"},
                                   {"step": "two", "status": "pending"}]},
            }, state)
        self.assertIn("board updated", reply)
        saved = os.path.join(self.user, "extensions", "todo_board", "todos.json")
        self.assertTrue(os.path.isfile(saved))
        fresh = {}
        module["handle"]({"type": "initialize", "id": 3,
                          "params": {"user_dir": self.user}}, fresh)
        with patch.object(os, "getcwd", return_value=self.cwd):
            read = module["handle"]({"type": "call_tool", "id": 4,
                                     "name": "todo_read", "args": {}}, fresh)
        self.assertIn("one", read)
        self.assertIn("two", read)

    def test_two_in_progress_steps_are_refused(self):
        module = self.module
        state = {}
        module["handle"]({"type": "initialize", "id": 1,
                          "params": {"user_dir": self.user}}, state)
        with patch.object(os, "getcwd", return_value=self.cwd):
            reply = module["handle"]({
                "type": "call_tool", "id": 2, "name": "todo_write",
                "args": {"todos": [{"step": "a", "status": "in_progress"},
                                   {"step": "b", "status": "in_progress"}]},
            }, state)
        self.assertIn("at most one", reply["error"])


class UsageTrackerTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "usage_tracker.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = os.path.join(self.scratch.name, "user")

    def test_a_turn_end_appends_to_the_plugin_ledger(self):
        module = self.module
        state = {}
        init = module["handle"]({"type": "initialize", "id": 1,
                                 "params": {"user_dir": self.user}}, state)
        self.assertEqual(init["context_fields"], ["qualified_model", "cwd"])
        module["handle"]({"type": "event", "name": "agent_start",
                          "params": {"model": "mock-model-1", "cwd": "/w"}}, state)
        module["handle"]({"type": "event", "name": "turn_end",
                          "params": {"usage": [1_000_000, 500_000, 0, 0]}}, state)
        ledger = os.path.join(self.user, "extensions", "usage_tracker", "usage.jsonl")
        self.assertTrue(os.path.isfile(ledger))
        records = module["read_records"](self.user)
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["model"], "mock-model-1")
        self.assertEqual(records[0]["input"], 1_000_000)
        report = module["handle"]({"type": "run_command", "name": "usage",
                                   "args": "all"}, state)
        self.assertIn("mock-model-1", report)
        self.assertIn("1.50M", report)

    def test_turn_end_prefers_projected_context_over_stale_agent_start(self):
        module = self.module
        state = {}
        module["handle"]({"type": "initialize", "id": 1,
                          "params": {"user_dir": self.user}}, state)
        module["handle"]({"type": "event", "name": "agent_start",
                          "params": {"model": "old/model-a", "cwd": "/old"}}, state)
        module["handle"]({
            "type": "event",
            "name": "turn_end",
            "params": {"usage": [10, 2, 3, 4]},
            "context": {"qualified_model": "new/model-b", "cwd": "/new"},
        }, state)
        records = module["read_records"](self.user)
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["model"], "new/model-b")
        self.assertEqual(records[0]["cwd"], "/new")
        self.assertEqual(records[0]["cached_write"], 4)

    def test_a_known_price_estimates_cost_and_an_unknown_one_does_not(self):
        module = self.module
        prices = {"mock-model": {"input": 1.0, "output": 2.0,
                                 "cached": 0.0, "cached_write": 0.0}}
        record = {"model": "mock-model-1", "input": 1_000_000, "output": 500_000}
        report = module["report"]([record], prices, "all time")
        self.assertIn("$2.0000", report)
        unmatched = module["report"]([record], {}, "all time")
        self.assertIn("no prices known", unmatched)


class SchedulerTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "scheduler.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = os.path.join(self.scratch.name, "user")

    def write_schedules(self, entries):
        path = self.module["state_path"](self.user)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            json.dump(entries, f)

    def test_a_malformed_entry_is_named_once_and_does_not_starve_the_rest(self):
        self.write_schedules([
            {"name": "bad", "at": "25:00", "prompt": "x"},
            {"name": "good", "at": "09:00", "prompt": "y"},
            "not an object",
        ])
        sched = self.module["Scheduler"](self.user)  # no thread: poll by hand
        stderr = io.StringIO()
        now = datetime(2026, 1, 1, 8, 0)
        with contextlib.redirect_stderr(stderr):
            sched.poll(now)
            sched.poll(now)
        self.assertIn("good", sched.next)
        self.assertNotIn("bad", sched.next)
        logged = stderr.getvalue()
        self.assertIn("bad: schedule entry is invalid", logged)
        self.assertIn("every schedule entry must be a JSON object", logged)
        self.assertEqual(logged.count("bad: schedule entry is invalid"), 1,
                         "a bad entry is named once per edit, not on every poll")

    def test_a_due_schedule_fires_and_advances_to_its_next_slot(self):
        self.write_schedules([{"name": "daily", "at": "09:00", "prompt": "go"}])
        sched = self.module["Scheduler"](self.user)
        with contextlib.redirect_stderr(io.StringIO()):
            sched.poll(datetime(2026, 1, 1, 8, 0))
        self.assertEqual(sched.next["daily"], datetime(2026, 1, 1, 9, 0))
        fired = []

        class FakePopen:
            def __init__(self, argv, **kwargs):
                fired.append((argv, kwargs))
            def poll(self):
                return 0

        with contextlib.redirect_stderr(io.StringIO()), \
                patch.object(self.module["subprocess"], "Popen", FakePopen):
            sched.poll(datetime(2026, 1, 1, 9, 1))
        self.assertEqual(len(fired), 1)
        self.assertIn("-p", fired[0][0])
        self.assertEqual(sched.next["daily"], datetime(2026, 1, 2, 9, 0))

    def test_a_schedule_name_cannot_steer_the_transcript_log_path(self):
        self.write_schedules([{"name": "../../escape", "at": "09:00", "prompt": "go"}])
        sched = self.module["Scheduler"](self.user)
        fired = []

        class FakePopen:
            def __init__(self, argv, **kwargs):
                fired.append(kwargs)
            def poll(self):
                return 0

        with contextlib.redirect_stderr(io.StringIO()), \
                patch.object(self.module["subprocess"], "Popen", FakePopen):
            sched.fire({"name": "../../escape", "prompt": "go"}, "manual")
        logs = self.module["logs_dir"](self.user)
        names = os.listdir(logs)
        self.assertEqual(len(names), 1)
        self.assertTrue(names[0].startswith("escape-"), names)
        self.assertFalse(os.path.exists(os.path.join(self.scratch.name, "escape")))

    def test_first_due_rejects_what_can_never_fire(self):
        first_due = self.module["first_due"]
        now = datetime(2026, 1, 1, 8, 0)
        for entry in ({"name": "a", "at": "9"},
                      {"name": "a", "at": "25:00"},
                      {"name": "a", "at": "09:75"},
                      {"name": "a", "every_minutes": "soon"},
                      {"name": "a", "every_minutes": 0},
                      {"name": "a"}):
            with self.assertRaises(ValueError):
                first_due(entry, now)
        self.assertEqual(first_due({"at": "09:30"}, now), datetime(2026, 1, 1, 9, 30))
        self.assertEqual(first_due({"at": "07:00"}, now), datetime(2026, 1, 2, 7, 0))


class TeamBoardTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "team_board.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.env = patch.dict(os.environ, {
            "YAK_USER_PATH": self.scratch.name,
            "YAK_TEAM_BOARD": "board-test",
            "YAK_TEAM_NAME": "",
            "YAK_TEAM_ROLE": "",
        })
        self.env.start()
        self.addCleanup(self.env.stop)
        os.environ.pop("YAK_TEAM_NAME", None)
        os.environ.pop("YAK_TEAM_ROLE", None)

    def make_task(self, **args):
        task = self.module["create"]({}, dict({"subject": "s", "description": "d"}, **args))
        return json.loads(task)

    def test_a_stale_revision_refuses_the_claim(self):
        module = self.module
        task = self.make_task(write_scopes=["src/"])
        claimed = json.loads(module["update"]({}, {
            "task_id": task["id"], "action": "claim", "expected_revision": 1}))
        self.assertEqual(claimed["status"], "in_progress")
        self.assertEqual(claimed["owner"], "lead")
        with self.assertRaises(module["BoardError"]) as caught:
            module["update"]({}, {"task_id": task["id"], "action": "complete",
                                 "expected_revision": 1})
        self.assertEqual(caught.exception.code, "TEAM_TASK_STALE_REVISION")

    def test_a_dependency_cycle_is_refused(self):
        module = self.module
        first = self.make_task()
        second = self.make_task(blocked_by=[first["id"]])
        with self.assertRaises(module["BoardError"]) as caught:
            module["update"]({}, {
                "task_id": first["id"], "action": "set_dependencies",
                "expected_revision": 1, "blocked_by": [second["id"]]})
        self.assertEqual(caught.exception.code, "TEAM_TASK_DEPENDENCY_CYCLE")

    def test_overlapping_write_scopes_warn_without_locking(self):
        module = self.module
        first = self.make_task(write_scopes=["src/"])
        module["update"]({}, {"task_id": first["id"], "action": "claim",
                             "expected_revision": 1})
        second = self.make_task(write_scopes=["src/api"])
        self.assertEqual(second["writeScopeWarnings"],
                         ["write scopes overlap with %s" % first["id"]])


class SessionLogTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "session_log.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = self.scratch.name
        threads = Path(self.user) / "threads"
        threads.mkdir()
        self.thread = "01thread"
        turns = [
            {"v": 2, "ts": "2026-01-01T00:00:00Z", "prompt": "first question",
             "response": "first answer", "model": "m", "usage": [1000, 500, 0]},
            {"v": 2, "ts": "2026-01-01T00:01:00Z", "prompt": "second question",
             "response": "second answer", "model": "m", "usage": [2000, 900, 0]},
        ]
        with open(threads / (self.thread + ".jsonl"), "w", encoding="utf-8") as f:
            for turn in turns:
                f.write(json.dumps(turn) + "\n")

    def test_list_gives_one_row_per_round_and_show_replays_a_range(self):
        module = self.module
        listed = module["handle"]({"action": "list"}, self.thread, self.user)
        self.assertIn("turns #1–#2 of #2", listed)
        self.assertIn("first question", listed)
        self.assertIn("→ second answer", listed)
        shown = module["handle"]({"action": "show", "from": 2}, self.thread, self.user)
        self.assertIn("== turn #2", shown)
        self.assertIn("[prompt] second question", shown)
        self.assertIn("[response] second answer", shown)
        self.assertNotIn("first answer", shown)

    def test_no_thread_or_a_corrupt_file_is_a_typed_error(self):
        module = self.module
        with self.assertRaises(module["ToolError"]):
            module["handle"]({"action": "list"}, None, self.user)
        threads = Path(self.user) / "threads"
        (threads / "01broken.jsonl").write_text('{"v": 99}\n', encoding="utf-8")
        with self.assertRaises(module["ToolError"]) as caught:
            module["handle"]({"action": "list"}, "01broken", self.user)
        self.assertIn("upgrade", str(caught.exception))

    def test_an_out_of_range_show_window_is_refused(self):
        module = self.module
        with self.assertRaises(module["ToolError"]) as caught:
            module["handle"]({"action": "show", "from": 3}, self.thread, self.user)
        self.assertIn("past the newest turn", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
