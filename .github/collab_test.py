import importlib.util
import json
import os
from pathlib import Path
import queue
import re
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "examples" / "extensions" / "collab" / "main.py"


def load_plugin():
    spec = importlib.util.spec_from_file_location("yak_collab", PLUGIN)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


COLLAB = load_plugin()


class NativeIdentityTests(unittest.TestCase):
    def test_missing_path_has_no_native_identity(self):
        with mock.patch.object(COLLAB.os, "stat", side_effect=FileNotFoundError):
            self.assertIsNone(COLLAB.native_identity("missing"))

    def test_native_identity_permission_errors_surface(self):
        with mock.patch.object(COLLAB.os, "stat", side_effect=PermissionError("denied")):
            with self.assertRaises(PermissionError):
                COLLAB.native_identity("unreadable")


class Window:
    """A real plugin subprocess speaking the resident protocol."""

    def __init__(self, testcase, cwd, user_dir, entry):
        environment = dict(os.environ)
        environment["YAK_USER_PATH"] = str(user_dir)
        environment["PYTHONUNBUFFERED"] = "1"
        environment["PYTHONIOENCODING"] = "cp1252"
        self.proc = subprocess.Popen(
            [sys.executable, "-u", str(entry)],
            cwd=str(cwd),
            env=environment,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.replies = queue.Queue()

        def read_replies():
            for line in self.proc.stdout:
                self.replies.put(line)
            self.replies.put(None)

        self.reader = threading.Thread(target=read_replies, daemon=True)
        self.reader.start()
        self.counter = 0
        self.cwd = str(cwd)
        self.user_dir = str(user_dir)
        testcase.addCleanup(self.stop)

    def request(self, **frame):
        self.counter += 1
        frame = {"id": self.counter, "v": 1, **frame}
        self.proc.stdin.write(json.dumps(frame, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        try:
            line = self.replies.get(timeout=10)
        except queue.Empty:
            raise RuntimeError("plugin did not reply within 10 seconds") from None
        if line is None:
            raise RuntimeError("plugin closed its protocol stream before replying")
        reply = json.loads(line)
        if reply.get("id") != self.counter:
            raise RuntimeError(f"unexpected reply: {reply}")
        return reply

    def initialize(self):
        return self.request(
            type="initialize",
            params={"version": "test", "cwd": self.cwd, "user_dir": self.user_dir},
        )

    def event(self, name, params, cwd=None):
        return self.request(
            type="event",
            name=name,
            params=params,
            context={"cwd": cwd or self.cwd},
        )

    def tool(self, args):
        return self.request(
            type="call_tool", name="collab", args=args, context={"cwd": self.cwd}
        )

    def window_id(self):
        data = json.loads(self.tool({"action": "status"})["result"])
        return data["window"]

    def stop(self):
        try:
            if self.proc.poll() is not None:
                return
            self.proc.stdin.write('{"type":"shutdown"}\n')
            self.proc.stdin.flush()
            self.proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            self.proc.kill()
            self.proc.wait(timeout=5)
        finally:
            self.reader.join(timeout=5)
            for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
                try:
                    stream.close()
                except OSError:
                    pass


class TempProject(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.project = self.root / "project"
        (self.project / ".yak").mkdir(parents=True)
        self.sub = self.project / "sub"
        self.sub.mkdir()
        self.user = self.root / "user"
        self.user.mkdir()
        self.cwd = str(self.sub)


class CollabCase(TempProject):

    def engine(self, project=None, cwd=None, **kwargs):
        kwargs.setdefault("start_heartbeat", False)
        engine = COLLAB.Engine(
            str(project or self.project),
            str(cwd or self.sub),
            str(PLUGIN),
            user_dir=str(self.user),
            **kwargs,
        )
        self.addCleanup(engine.close)
        return engine

    def ctx(self, cwd=None):
        return {"cwd": str(cwd or self.sub)}

    def event(self, engine, name, params=None, cwd=None):
        return engine.event(name, params or {}, self.ctx(cwd))

    def write(self, engine, path, tool="write", cwd=None):
        return self.event(
            engine, "tool_call", {"tool": tool, "args": {"path": path}}, cwd=cwd
        )

    def send(self, engine, message, target=None):
        args = {"action": "send", "message": message}
        if target is not None:
            args["target"] = target
        return int(re.search(r"#(\d+)", engine.tool(args, self.ctx())).group(1))

    def status(self, engine):
        return json.loads(engine.tool({"action": "status"}, self.ctx()))

    def backdate(self, engine, seconds=3600):
        connection = sqlite3.connect(engine.db_path, timeout=5)
        try:
            connection.execute(
                "UPDATE windows SET heartbeat_at=? WHERE id=?",
                (time.time() - seconds, engine.window_id),
            )
            connection.commit()
        finally:
            connection.close()

    def test_archived_message_is_readable_in_full_by_id(self):
        sender, recipient = self.engine(), self.engine()
        body = "original line\n" + "字" * 1000
        message_id = self.send(sender, body, recipient.window_id)
        recipient.tool({"action": "ack", "ids": [message_id]}, self.ctx())
        for _ in range(COLLAB.MAX_MESSAGES + 1):
            self.send(sender, "newer message", recipient.window_id)
        reader = self.engine()
        stored = json.loads(reader.tool(
            {"action": "status", "ids": [message_id]}, self.ctx()
        ))
        self.assertEqual(stored[0]["body"], body)
        self.assertEqual(stored[0]["id"], message_id)
        with self.assertRaises(COLLAB.CollabError):
            reader.tool({"action": "status", "ids": [message_id + 1000]}, self.ctx())

    def test_exact_claim_release_does_not_require_native_identity(self):
        owner = self.engine()
        owner.tool({"action": "claim", "paths": ["file.txt"]}, self.ctx())
        key = COLLAB.canonical(self.cwd, "file.txt")
        with mock.patch.object(COLLAB, "native_identity", side_effect=PermissionError):
            released = owner.store.release(owner.window_id, [key])
        self.assertEqual(released, ["sub/file.txt"])

    def test_project_root_prefers_project_installed_plugin(self):
        local = self.project / ".yak" / "extensions" / "collab" / "main.py"
        global_plugin = self.user / "extensions" / "collab" / "main.py"
        outside = self.root / "outside"
        outside.mkdir()
        self.assertEqual(
            os.path.realpath(
                COLLAB.derive_project_root(str(self.sub), str(self.user), str(local))
            ),
            os.path.realpath(self.project),
        )
        self.assertEqual(
            os.path.realpath(
                COLLAB.derive_project_root(
                    str(self.sub), str(self.user), str(global_plugin)
                )
            ),
            os.path.realpath(self.project),
        )
        with mock.patch.object(COLLAB.os.path, "isdir", return_value=False):
            self.assertEqual(
                os.path.realpath(
                    COLLAB.derive_project_root(
                        str(outside), str(self.user), str(global_plugin)
                    )
                ),
                os.path.realpath(outside),
            )

    def test_state_is_private_and_project_owned(self):
        engine = self.engine()
        database = Path(engine.db_path)
        self.assertTrue(database.is_file())
        self.assertEqual(
            os.path.realpath(str(database)),
            os.path.realpath(
                str(self.project / ".yak" / "extensions" / "collab" / "state.sqlite3")
            ),
        )
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(database.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(database.parent.stat().st_mode), 0o700)

    def test_exact_file_claims_resolve_aliases_and_symlinks(self):
        first, second = self.engine(), self.engine()
        self.assertIsNone(self.write(first, "sub/../shared.txt", cwd=self.project))
        denied = self.write(second, "./shared.txt", tool="edit", cwd=self.project)
        self.assertEqual(denied["decision"], "deny")
        self.assertIn("shared.txt", denied["reason"])
        denied = self.write(second, str(self.project / "shared.txt"), cwd=self.project)
        self.assertEqual(denied["decision"], "deny")

        (self.project / "target.txt").write_text("x", encoding="utf-8")
        try:
            (self.project / "alias.txt").symlink_to(self.project / "target.txt")
            (self.project / "real").mkdir()
            (self.project / "link").symlink_to(self.project / "real", target_is_directory=True)
        except (OSError, NotImplementedError):
            self.skipTest("symlinks unavailable")
        self.assertIsNone(self.write(first, "target.txt", cwd=self.project))
        denied = self.write(second, "alias.txt", cwd=self.project)
        self.assertEqual(denied["decision"], "deny")
        self.assertIsNone(self.write(first, "link/new.txt", cwd=self.project))
        denied = self.write(second, "real/new.txt", cwd=self.project)
        self.assertEqual(denied["decision"], "deny")

    def test_claims_last_through_task_and_clear_on_agent_end_or_next_start(self):
        first, second = self.engine(), self.engine()
        self.assertIsNone(self.write(first, "one.txt"))
        self.assertIsNone(self.write(first, "one.txt", tool="edit"))
        self.assertEqual(self.write(second, "one.txt")["decision"], "deny")
        self.event(first, "agent_end", {})
        self.assertIsNone(self.write(second, "one.txt"))
        self.event(second, "agent_end", {})

        self.assertIsNone(self.write(first, "two.txt"))
        self.assertEqual(self.write(second, "two.txt")["decision"], "deny")
        self.event(first, "agent_start", {"task": "a new task"})
        self.assertIsNone(self.write(second, "two.txt"))

        claimed = first.tool({"action": "claim", "paths": ["three.txt"]}, self.ctx())
        self.assertIn("three.txt", claimed)
        self.event(first, "agent_end", {})
        self.assertIsNone(self.write(second, "three.txt"))

    def test_stale_claim_is_flagged_but_never_stolen_automatically(self):
        holder, other = self.engine(), self.engine()
        self.assertIsNone(self.write(holder, "stale.txt"))
        self.backdate(holder)
        denied = self.write(other, "stale.txt")
        self.assertEqual(denied["decision"], "deny")
        self.assertIn("stale", denied["reason"])
        with self.assertRaises(COLLAB.CollabError):
            other.tool({"action": "claim", "paths": ["stale.txt"]}, self.ctx())
        self.assertEqual(
            self.write(other, "stale.txt")["decision"], "deny"
        )
        claimed = other.tool(
            {"action": "claim", "paths": ["stale.txt"], "steal": True}, self.ctx()
        )
        self.assertIn("stale.txt", claimed)
        self.assertIsNone(self.write(other, "stale.txt"))

        third, live = self.engine(), self.engine()
        self.assertIsNone(self.write(live, "live.txt"))
        with self.assertRaises(COLLAB.CollabError):
            third.tool(
                {"action": "claim", "paths": ["live.txt"], "steal": True}, self.ctx()
            )

    def test_before_request_is_explicit_change_only_and_acknowledged(self):
        me = self.engine()
        empty = self.event(me, "before_request", {"turn": "t0"})
        self.assertIn("no other windows", empty["context"])
        self.assertIsNone(self.event(me, "before_request", {"turn": "t1"}))

        peer = self.engine()
        self.event(peer, "agent_start", {"task": "peer task"})
        message_id = self.send(peer, "hello peer", me.window_id)
        self.assertIsNone(self.write(peer, "claimed.txt"))
        shown = self.event(me, "before_request", {"turn": "t2"})["context"]
        self.assertIn("peer task", shown)
        self.assertIn("hello peer", shown)
        self.assertIn(f"#{message_id}", shown)
        self.assertIn("claimed.txt", shown)
        self.assertIn(COLLAB.short(peer.window_id), shown)
        self.assertIsNone(self.event(me, "before_request", {"turn": "t3"}))

        me.tool({"action": "ack", "ids": [message_id]}, self.ctx())
        shown = self.event(me, "before_request", {"turn": "t4"})["context"]
        self.assertNotIn("hello peer", shown)
        self.assertIn("claimed.txt", shown)

        self.event(peer, "agent_end", {})
        peer.close()
        cleared = self.event(me, "before_request", {"turn": "t5"})["context"]
        self.assertIn("no other windows", cleared)
        self.assertIsNone(self.event(me, "before_request", {"turn": "t6"}))

    def test_snapshot_is_bounded_and_reports_more(self):
        me, peer = self.engine(), self.engine()
        for number in range(10):
            self.send(peer, f"message {number} " + "x" * 500, me.window_id)
        shown = self.event(me, "before_request", {"turn": "t"})["context"]
        self.assertIn("2 more unread", shown)
        self.assertIn("full text via collab status", shown)
        self.assertLessEqual(len(shown.encode("utf-8")), 16384)
        status = self.status(me)
        self.assertEqual(len(status["unread"]), 8)
        self.assertEqual(status["truncated"]["unread"], 2)
        self.assertEqual(len(status["unread"][0]["body"]), 500 + len("message 0 "))

        with mock.patch.object(COLLAB, "CONTEXT_CAP", 400):
            me._last_snapshot = None
            capped = self.event(me, "before_request", {"turn": "t2"})["context"]
        self.assertLessEqual(len(capped.encode("utf-8")), 400)
        self.assertIn("truncated", capped)

        other = self.engine()
        self.assertLessEqual(COLLAB.CONTEXT_CAP, 16384)
        with mock.patch.object(COLLAB, "MAX_WINDOWS", 1), mock.patch.object(
            COLLAB, "MAX_CLAIMS", 1
        ):
            self.assertIsNone(self.write(peer, "one.txt"))
            self.assertIsNone(self.write(other, "two.txt"))
            me._last_snapshot = None
            limited = self.event(me, "before_request", {"turn": "t3"})["context"]
        self.assertIn("more windows", limited)
        self.assertIn("more claims", limited)

    def test_restart_does_not_reassign_another_windows_inbox(self):
        first, peer = self.engine(), self.engine()
        message_id = self.send(peer, "durable note", first.window_id)
        shown = self.event(first, "before_request", {"turn": "t1"})["context"]
        self.assertIn("durable note", shown)
        first.close()

        restart = self.engine()
        shown = self.event(restart, "before_request", {"turn": "t2"})
        text = (shown or {}).get("context", "")
        self.assertNotIn("durable note", text)
        status = self.status(restart)
        self.assertTrue(
            any(row["id"] == message_id and row["body"] == "durable note"
                for row in status["recent_messages"])
        )

    def test_tilde_paths_expand_like_the_host(self):
        home = self.root / "home"
        home.mkdir()
        with mock.patch.dict(
            os.environ, {"HOME": str(home), "USERPROFILE": str(home)}
        ):
            key = COLLAB.canonical(str(self.sub), "~/notes.txt")
        self.assertEqual(
            key, os.path.normcase(os.path.realpath(str(home / "notes.txt")))
        )

    def test_native_identity_blocks_hardlink_alias(self):
        source = self.sub / "real.txt"
        alias = self.sub / "hard.txt"
        source.write_text("x", encoding="utf-8")
        try:
            os.link(str(source), str(alias))
        except (OSError, NotImplementedError):
            self.skipTest("hardlinks unavailable")
        first, second = self.engine(), self.engine()
        self.assertIsNone(self.write(first, "real.txt"))
        denied = self.write(second, "hard.txt")
        self.assertEqual(denied["decision"], "deny")

    def test_claim_conflict_scan_never_caps(self):
        holder, writer = self.engine(), self.engine()
        stamp = time.time()
        with holder.store.write() as connection:
            for number in range(501):
                name = f"f{number}.txt"
                connection.execute(
                    "INSERT INTO claims(path,display,window_id,created_at) "
                    "VALUES(?,?,?,?)",
                    (COLLAB.canonical(holder.cwd, name), name, holder.window_id, stamp),
                )
        denied = self.write(writer, "f500.txt")
        self.assertEqual(denied["decision"], "deny")

    @unittest.skipUnless(sys.platform == "darwin", "macOS case-insensitive aliases")
    def test_macos_case_alias_uses_native_identity(self):
        path = self.sub / "Case.txt"
        path.write_text("x", encoding="utf-8")
        alias = self.sub / "case.txt"
        try:
            same = os.path.samefile(str(path), str(alias))
        except OSError:
            same = False
        if not same:
            self.skipTest("filesystem is case-sensitive")
        first, second = self.engine(), self.engine()
        self.assertIsNone(self.write(first, "Case.txt"))
        denied = self.write(second, "case.txt")
        self.assertEqual(denied["decision"], "deny")

    def test_heartbeat_failures_fail_closed(self):
        engine = self.engine(
            start_heartbeat=True, heartbeat_seconds=0.01, stale_seconds=30
        )

        def boom(*_args, **_kwargs):
            raise COLLAB.CollabError("disk gone")

        engine.store.heartbeat = boom
        deadline = time.time() + 3
        while time.time() < deadline and engine._heartbeat_problem() is None:
            time.sleep(0.02)
        self.assertIsNotNone(engine._heartbeat_problem())
        with self.assertRaises(COLLAB.CollabError):
            self.event(engine, "before_request", {"turn": "t"})
        denied = self.write(engine, "blocked.txt")
        self.assertEqual(denied["decision"], "deny")
        self.assertIn("heartbeat", denied["reason"])

    def test_heartbeat_keeps_idle_peer_live_and_shutdown_closes(self):
        engine = self.engine(
            start_heartbeat=True, heartbeat_seconds=0.02, stale_seconds=0.25
        )
        self.assertIsNone(self.write(engine, "background.txt"))
        time.sleep(0.4)
        data = self.status(engine)
        mine = next(row for row in data["windows"] if row["id"] == engine.window_id)
        self.assertEqual(mine["status"], "live")
        engine.close()
        self.assertFalse(engine._thread.is_alive())
        connection = sqlite3.connect(engine.db_path, timeout=5)
        try:
            row = connection.execute(
                "SELECT status FROM windows WHERE id=?", (engine.window_id,)
            ).fetchone()
            claims = connection.execute(
                "SELECT COUNT(*) FROM claims WHERE window_id=?", (engine.window_id,)
            ).fetchone()[0]
        finally:
            connection.close()
        self.assertEqual(row[0], "closed")
        self.assertEqual(claims, 0)

    def test_bash_and_collab_state_cannot_enter_the_claim_board(self):
        engine = self.engine()
        self.assertIsNone(
            self.event(engine, "tool_call", {"tool": "bash", "args": {"command": "rm -rf x"}})
        )
        self.assertIsNone(self.write(engine, engine.db_path))
        with self.assertRaises(COLLAB.CollabError):
            engine.tool({"action": "claim", "paths": [engine.db_path]}, self.ctx())
        with self.assertRaises(COLLAB.CollabError):
            engine.tool({"action": "claim", "paths": ["."]}, self.ctx())
        self.assertEqual(self.status(engine)["claims"], [])

    def test_gate_errors_are_denials_not_gate_error_envelopes(self):
        engine = self.engine()

        def boom(*_args, **_kwargs):
            raise COLLAB.CollabError("database unavailable")

        engine.store.auto_claim = boom
        result = self.write(engine, "blocked.txt")
        self.assertEqual(result["decision"], "deny")
        self.assertIn("database unavailable", result["reason"])

    def test_send_targets_broadcast_and_ack(self):
        first, second, third = self.engine(), self.engine(), self.engine()
        args = {"action": "send", "message": "broadcast"}
        answer = first.tool(args, self.ctx())
        self.assertIn("delivered to", answer)
        message_id = int(re.search(r"#(\d+)", answer).group(1))
        self.send(first, "direct", second.window_id[:8])
        with self.assertRaises(COLLAB.CollabError):
            first.tool(
                {"action": "send", "message": "self", "target": first.window_id},
                self.ctx(),
            )
        with self.assertRaises(COLLAB.CollabError):
            first.tool({"action": "send", "message": "nobody", "target": "zzzz"}, self.ctx())
        third.close()
        with self.assertRaises(COLLAB.CollabError):
            first.tool(
                {"action": "send", "message": "late", "target": third.window_id},
                self.ctx(),
            )
        self.assertEqual(
            second.tool({"action": "ack", "ids": [message_id]}, self.ctx()),
            "acknowledged 1 of 1 message(s)",
        )
        self.assertEqual(
            second.tool({"action": "ack", "ids": [message_id]}, self.ctx()),
            "acknowledged 0 of 1 message(s)",
        )

    @unittest.skipUnless(os.name == "nt", "Windows path case folding")
    def test_windows_casefolded_project_membership(self):
        self.assertTrue(COLLAB.within("C:\\PROJ\\Sub\\a.txt", "c:\\proj"))
        self.assertFalse(COLLAB.within("C:\\OTHER\\a.txt", "c:\\proj"))


class ProtocolTests(TempProject):
    def installed_plugin(self):
        target = self.project / ".yak" / "extensions" / "collab"
        target.mkdir(parents=True, exist_ok=True)
        entry = target / "main.py"
        shutil.copy2(PLUGIN, entry)
        return entry

    def test_protocol_uses_utf8_despite_inherited_legacy_encoding(self):
        window = Window(self, self.sub, self.user, self.installed_plugin())
        self.assertIn("result", window.initialize())
        task = "修改接口 — 保留完整文本"
        self.assertIn("result", window.event("agent_start", {"task": task}))
        data = json.loads(window.tool({"action": "status"})["result"])
        self.assertEqual(data["windows"][0]["task"], task)

    def test_two_processes_claim_atomically_and_release_on_agent_end(self):
        entry = self.installed_plugin()
        first = Window(self, self.sub, self.user, entry)
        second = Window(self, self.sub, self.user, entry)
        for window in (first, second):
            reply = window.initialize()
            self.assertIn("before_request", reply["result"]["events"])
            self.assertIn("bash writes are not inferred", reply["result"]["system"])
            self.assertEqual(reply["result"]["tools"][0]["name"], "collab")

        broken = first.event("before_request", {})
        self.assertIn("error", broken)
        self.assertNotIn("result", broken)

        results = {}

        def claim(name, window):
            results[name] = window.event(
                "tool_call", {"tool": "write", "args": {"path": "shared.txt"}}
            )

        threads = [
            threading.Thread(target=claim, args=("first", first)),
            threading.Thread(target=claim, args=("second", second)),
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=10)
        allowed = [name for name, reply in results.items() if reply.get("result") is None]
        denied = [
            name
            for name, reply in results.items()
            if isinstance(reply.get("result"), dict)
            and reply["result"].get("decision") == "deny"
        ]
        self.assertEqual(len(allowed), 1)
        self.assertEqual(len(denied), 1)

        winner, loser = (first, second) if allowed[0] == "first" else (second, first)
        winner.event("agent_end", {})
        self.assertIsNone(
            loser.event("tool_call", {"tool": "write", "args": {"path": "shared.txt"}})["result"]
        )

        message_id = int(
            re.search(
                r"#(\d+)",
                winner.tool({"action": "send", "message": "across processes", "target": loser.window_id()})["result"],
            ).group(1)
        )
        context = loser.event("before_request", {"turn": "t1"})["result"]["context"]
        self.assertIn(f"#{message_id}", context)
        self.assertIn("across processes", context)
        loser.tool({"action": "ack", "ids": [message_id]})

        for window in (first, second):
            window.stop()
        connection = sqlite3.connect(
            str(self.project / ".yak" / "extensions" / "collab" / "state.sqlite3"),
            timeout=5,
        )
        try:
            open_windows = connection.execute(
                "SELECT COUNT(*) FROM windows WHERE status='open'"
            ).fetchone()[0]
            claims = connection.execute("SELECT COUNT(*) FROM claims").fetchone()[0]
        finally:
            connection.close()
        self.assertEqual(open_windows, 0)
        self.assertEqual(claims, 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
