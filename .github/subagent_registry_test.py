"""Hermetic stdlib tests for the subagent members registry: python .github/subagent_registry_test.py."""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "extensions" / "subagent" / "main.py"
THREAD = "registry-test"

spec = importlib.util.spec_from_file_location("yak_subagent", PLUGIN)
SUB = importlib.util.module_from_spec(spec)
spec.loader.exec_module(SUB)

# A child imports the repository plugin (never the installed copy), pauses
# after the members read so an unlocked read-modify-write loses the entry,
# and registers its own members.
CHILD = '''
import importlib.util, json, sys, time
plugin, members, thread, prefix, count = sys.argv[1:6]
spec = importlib.util.spec_from_file_location("yak_subagent_child", plugin)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
real_load = json.load
def slow_load(stream, *args, **kwargs):
    data = real_load(stream, *args, **kwargs)
    if getattr(stream, "name", "") == members:
        time.sleep(0.15)
    return data
json.load = slow_load
for index in range(int(count)):
    name = "%s-%d" % (prefix, index)
    mod.team_register(thread, name, {"thread": name})
'''


class RegistryFixture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="subagent-registry-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.user = self.root / "user"
        self.cwd = self.root / "cwd"
        self.user.mkdir()
        self.cwd.mkdir()
        patcher = patch.dict(
            os.environ, {"YAK_USER_PATH": str(self.user), "YAK_TEAM_BOARD": ""}
        )
        patcher.start()
        self.addCleanup(patcher.stop)
        self.registry = self.user / "teams" / (SUB.team_key(THREAD) + ".members.json")
        self.environment = {
            name: value
            for name, value in os.environ.items()
            if not name.startswith("YAK_")
        }
        self.environment["YAK_USER_PATH"] = str(self.user)
        self.environment["YAK_TEAM_BOARD"] = ""
        self.environment["PYTHONUNBUFFERED"] = "1"
        self.old_cwd = os.getcwd()
        os.chdir(self.cwd)
        self.addCleanup(os.chdir, self.old_cwd)

    def seed(self, names):
        self.registry.parent.mkdir(parents=True, exist_ok=True)
        self.registry.write_text(
            json.dumps(
                {"lead": THREAD, "members": {n: {"thread": n} for n in names}}
            ),
            encoding="utf-8",
        )

    def members(self):
        return json.loads(self.registry.read_text(encoding="utf-8"))["members"]


class RegistryConcurrencyTests(RegistryFixture):
    @staticmethod
    def _reap_child(child):
        if child.poll() is None:
            child.kill()
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass

    def test_processes_keep_every_member(self):
        self.seed(["base"])
        script = self.root / "register_child.py"
        script.write_text(CHILD, encoding="utf-8")
        children = []
        for index in range(4):
            child = subprocess.Popen(
                [
                    sys.executable,
                    str(script),
                    str(PLUGIN),
                    str(self.registry),
                    THREAD,
                    "p%d" % index,
                    "3",
                ],
                cwd=str(self.cwd),
                env=self.environment,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.addCleanup(self._reap_child, child)
            children.append(child)
        for child in children:
            out, err = child.communicate(timeout=60)
            self.assertEqual(child.returncode, 0, err or out)
        expected = {"base"} | {
            "p%d-%d" % (index, member) for index in range(4) for member in range(3)
        }
        self.assertEqual(set(self.members()), expected)

    def test_threads_keep_every_member(self):
        self.seed(["base"])
        real_load = json.load

        def slow_load(stream, *args, **kwargs):
            data = real_load(stream, *args, **kwargs)
            if getattr(stream, "name", "") == str(self.registry):
                time.sleep(0.01)
            return data

        start = threading.Barrier(8)
        errors = []

        def worker(index):
            try:
                start.wait()
                for member in range(5):
                    name = "t%d-%d" % (index, member)
                    SUB.team_register(THREAD, name, {"thread": name})
            except BaseException as error:  # a fatal thread error fails the test
                errors.append(error)

        with patch.object(json, "load", slow_load):
            threads = [
                threading.Thread(target=worker, args=(index,)) for index in range(8)
            ]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(timeout=60)
        self.assertEqual(errors, [])
        self.assertFalse(any(thread.is_alive() for thread in threads))
        expected = {"base"} | {
            "t%d-%d" % (index, member) for index in range(8) for member in range(5)
        }
        self.assertEqual(set(self.members()), expected)



class TeammateSteeringTests(unittest.TestCase):
    def test_idle_prompt_and_live_steer_use_acknowledged_dispositions(self):
        import queue
        from types import SimpleNamespace

        output = queue.Queue()
        commands = []

        class Wire:
            def write(self, line):
                command = json.loads(line)
                commands.append(command["type"])
                disposition = "started" if command["type"] == "prompt" else "queued"
                output.put(json.dumps({"type": "response", "id": command["id"],
                    "success": True, "data": {"disposition": disposition}}))

            def flush(self):
                pass

        mate = {"proc": SimpleNamespace(stdin=Wire(), stdout=iter(output.get, None)),
                "busy": False, "expected": 0, "acks": {}, "name": "probe", "alive": True}
        reader = threading.Thread(target=SUB._mate_reader, args=(mate,), daemon=True)
        reader.start()
        try:
            self.assertEqual(SUB._mate_send(mate, "first"), (True, True, None))
            self.assertEqual(SUB._mate_send(mate, "supplement"), (True, False, None))
            self.assertEqual(commands, ["prompt", "steer"])
            self.assertEqual(mate["expected"], 1)
            self.assertTrue(mate["busy"])
        finally:
            output.put(None)
            reader.join(timeout=5)
            self.assertFalse(reader.is_alive())


if __name__ == "__main__":
    unittest.main()
