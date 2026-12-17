import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest

EXT = Path(__file__).resolve().parents[1] / "extensions" / "kernel.py"


def has_matplotlib():
    try:
        import matplotlib  # noqa: F401
        return True
    except ImportError:
        return False


class Resident:
    """The host's side of the stdio protocol, with timed reads."""

    def __init__(self, user_dir, cwd):
        self.proc = subprocess.Popen([sys.executable, str(EXT)], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")
        self.lines = queue.Queue()
        threading.Thread(target=lambda: [self.lines.put(line) for line in self.proc.stdout], daemon=True).start()
        self.send({"id": 1, "type": "initialize", "v": 1,
                   "params": {"version": "test", "cwd": str(cwd), "user_dir": str(user_dir)}})
        init = self.recv()
        assert "kernel_run" in [t["name"] for t in init["result"]["tools"]], init

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()

    def recv(self, timeout=30):
        return json.loads(self.lines.get(timeout=timeout))

    def run(self, rid, code, **context):
        self.send({"id": rid, "type": "call_tool", "v": 1, "name": "kernel_run",
                   "args": {"code": code}, "context": {"cwd": os.getcwd(), **context}})
        return self.recv()["result"]

    def reset(self):
        self.send({"id": "reset", "type": "call_tool", "v": 1, "name": "kernel_reset", "args": {}})
        return self.recv()["result"]

    def close(self):
        self.send({"type": "shutdown", "v": 1})
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()


class KernelTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-kernel-")
        self.root = Path(self.scratch.name)
        self.kernel = Resident(self.root / "user", self.root)

    def tearDown(self):
        self.kernel.close()
        self.scratch.cleanup()

    def test_state_survives_between_calls_and_the_last_value_returns_as_repr(self):
        self.assertIn("no output", self.kernel.run("a", "x = 40"))
        self.assertEqual(self.kernel.run("b", "x + 2"), "→ 42")
        self.assertIn("[40]", self.kernel.run("c", "import sys; sys.version_info; [x]"))

    def test_an_error_opens_at_the_cell_line_and_the_session_survives(self):
        out = self.kernel.run("a", "x = 1\n1/0")
        self.assertIn("ZeroDivisionError", out)
        self.assertIn('File "<cell>", line 2', out)
        self.assertNotIn('<string>', out)
        self.assertEqual(self.kernel.run("b", "x"), "→ 1", "the kernel must not restart on an error")

    def test_reset_drops_the_state(self):
        self.kernel.run("a", "keep = 1")
        self.assertIn("starts empty", self.kernel.reset())
        self.assertIn("NameError", self.kernel.run("b", "keep"))

    def test_a_crashed_child_is_reported_and_restarts(self):
        out = self.kernel.run("a", "import os; os._exit(3)")
        self.assertIn("kernel process exited (code 3)", out)
        self.assertEqual(self.kernel.run("b", "6 * 7"), "→ 42")

    def test_an_interrupt_kills_the_cell_and_the_session(self):
        self.kernel.run("a", "keep = 1")
        self.kernel.send({"id": "slow", "type": "call_tool", "v": 1, "name": "kernel_run",
                          "args": {"code": "import time; time.sleep(60)"}, "context": {}})
        time.sleep(0.5)
        self.kernel.send({"id": 9, "type": "interrupt", "v": 1, "cancelled": "slow"})
        out = self.kernel.recv(timeout=10)
        self.assertEqual(out["id"], "slow")
        self.assertIn("kernel interrupted", out["result"])
        self.assertIn("NameError", self.kernel.run("b", "keep"), "the interrupted session is gone")

    def test_a_frame_arriving_during_a_call_is_answered_after_it(self):
        self.kernel.send({"id": "slow", "type": "call_tool", "v": 1, "name": "kernel_run",
                          "args": {"code": "import time; time.sleep(0.6); 1"}, "context": {}})
        self.kernel.send({"id": "next", "type": "call_tool", "v": 1, "name": "kernel_run",
                          "args": {"code": "2 + 2"}, "context": {}})
        first, second = self.kernel.recv(), self.kernel.recv()
        self.assertEqual((first["id"], second["id"]), ("slow", "next"))
        self.assertEqual((first["result"], second["result"]), ("→ 1", "→ 4"))

    def test_stdout_is_captured_and_input_is_refused(self):
        self.assertEqual(self.kernel.run("a", "print('hi', 1)"), "hi 1")
        self.assertIn("input() is not available", self.kernel.run("b", "input()"))

    @unittest.skipUnless(has_matplotlib(), "needs matplotlib")
    def test_open_figures_return_as_attachments_or_as_paths(self):
        code = "import matplotlib.pyplot as plt\nplt.plot([1, 2], [1, 2])"
        out = self.kernel.run("a", code, images=True)
        self.assertEqual(sorted(out), ["attachments", "text"])
        png = Path(out["attachments"][0])
        self.assertTrue(png.is_file() and png.read_bytes()[:4] == b"\x89PNG", png)
        self.assertTrue(str(png).startswith(str(self.root / "user" / "tmp")), png)
        out = self.kernel.run("b", code, images=False)
        self.assertIsInstance(out, str)
        self.assertIn("plots: ", out)

    @unittest.skipIf(os.name == "nt", "kill -0 is POSIX")
    def test_a_closed_stdin_ends_the_resident_and_its_child(self):
        init = json.dumps({"id": 1, "type": "initialize", "v": 1,
                           "params": {"cwd": str(self.root), "user_dir": str(self.root / "user")}}) + "\n"
        run = json.dumps({"id": 2, "type": "call_tool", "v": 1, "name": "kernel_run",
                          "args": {"code": "import os; open('pid', 'w').write(str(os.getpid()))"}, "context": {}}) + "\n"
        proc = subprocess.run([sys.executable, str(EXT)], input=init + run, cwd=self.root,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8", timeout=20)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        pid = int((self.root / "pid").read_text())
        time.sleep(0.3)
        self.assertNotEqual(subprocess.run(["kill", "-0", str(pid)], capture_output=True).returncode, 0, "the child outlived the resident")


if __name__ == "__main__":
    unittest.main()
