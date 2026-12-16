import json
import os
import runpy
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "extensions"


def py(code):
    exe = sys.executable
    if os.name == "nt":
        return f'& "{exe}" -c "{code}"'
    return f'"{exe}" -c "{code}"'


class BashBgTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "bash_bg.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = Path(self.scratch.name) / "user"
        self.user.mkdir()
        self.cwd = Path(self.scratch.name) / "work"
        self.cwd.mkdir()
        self.module["handle"]({"type": "initialize", "id": 1,
                               "params": {"user_dir": str(self.user), "cwd": str(self.cwd)}})
        self.addCleanup(self.module["shutdown_jobs"])

    def call(self, name, args):
        return self.module["handle"]({"type": "call_tool", "id": 2, "name": name,
                                      "args": args, "context": {"cwd": str(self.cwd)}})

    def start(self, code):
        reply = self.call("bash_bg", {"command": py(code)})
        self.assertIn("started bg-", reply)
        return reply.split()[1]

    def wait_for(self, probe, what, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            result = probe()
            if result:
                return result
            time.sleep(0.05)
        self.fail("timed out waiting for " + what)

    def test_start_read_list_kill_round_trip(self):
        job = self.start("import time; print('bg-ready', flush=True); time.sleep(30)")
        self.wait_for(lambda: "bg-ready" in self.call("bash_bg_read", {"id": job}),
                      "the job to print")
        listed = self.call("bash_bg_list", {})
        self.assertIn(job, listed)
        self.assertIn("running", listed)
        killed = self.call("bash_bg_kill", {"id": job})
        self.assertIn("terminated", killed)
        listed = self.call("bash_bg_list", {})
        self.assertRegex(listed, job + r": exited")
        self.assertTrue(os.path.isfile(self.user / "extensions" / "bash_bg" / "jobs"
                                       / (job + ".log")))

    def test_the_command_exit_code_lands_in_the_exit_file(self):
        job = self.start("import sys; sys.exit(3)")
        listed = self.wait_for(
            lambda: self.call("bash_bg_list", {}) if f"{job}: exited 3" in self.call("bash_bg_list", {}) else None,
            "the exit code 3")
        self.assertIn(f"{job}: exited 3", listed)
        read = self.call("bash_bg_read", {"id": job})
        self.assertIn("(exited 3)", read)

    def test_read_windows_output_with_offset_and_limit(self):
        job = self.start("for i in range(1, 6): print(i)")
        self.wait_for(lambda: "exited" in self.call("bash_bg_list", {}), "the job to exit")
        read = self.call("bash_bg_read", {"id": job, "offset": 2, "limit": 2})
        self.assertIn("lines 2-3 of 5", read)
        self.assertIn("\n2\n3\n", "\n" + read + "\n")
        self.assertIn("+2 more lines", read)

    def test_blank_commands_and_unknown_ids_are_typed_errors(self):
        self.assertIn("error", self.call("bash_bg", {"command": "   "}))
        missing = self.call("bash_bg_read", {"id": "bg-nope"})
        self.assertIn("error", missing)
        self.assertIn("unknown job id", missing["error"])
        self.assertIn("error", self.call("bash_bg_kill", {"id": "bg-nope"}))

    def test_a_bad_cwd_is_refused(self):
        reply = self.call("bash_bg", {"command": py("print('x')"),
                                      "cwd": str(self.cwd / "missing")})
        self.assertIn("not a directory", reply["error"])

    def test_the_shutdown_terminates_running_jobs(self):
        job = self.start("import time; time.sleep(30)")
        self.wait_for(lambda: "running" in self.call("bash_bg_list", {}), "the job to start")
        self.module["shutdown_jobs"]()
        self.assertIn("exited", self.call("bash_bg_list", {}))

    def metadata_pid(self, job):
        with open(self.user / "extensions" / "bash_bg" / "jobs" / (job + ".json"),
                  encoding="utf-8") as f:
            return json.load(f)["pid"]

    def test_a_detached_job_survives_shutdown_and_stays_killable(self):
        job = self.call("bash_bg", {"command": py("import time; print('bg-ready', flush=True); "
                                                  "time.sleep(30)"),
                                     "detach": True}).split()[1]
        reply = self.call("bash_bg", {"command": py("print('x')"), "detach": False})
        self.assertIn("terminated when the session ends", reply)
        reply = self.call("bash_bg", {"command": py("print('x')"), "detach": True})
        self.assertIn("keeps running after this session ends", reply)
        self.wait_for(lambda: "bg-ready" in self.call("bash_bg_read", {"id": job}),
                      "the job to print")
        pid = self.metadata_pid(job)
        self.module["shutdown_jobs"]()
        self.assertTrue(self.module["pid_alive"](pid, job),
                        "a detached job must outlive the host shutdown")
        listed = self.call("bash_bg_list", {})
        self.assertIn(job + ": running", listed)
        self.assertIn("· detached", listed)
        killed = self.call("bash_bg_kill", {"id": job})
        self.assertIn("terminated", killed)
        self.assertFalse(self.module["pid_alive"](pid, job))

    def test_a_job_from_an_earlier_session_is_listed_read_and_killable(self):
        job = self.call("bash_bg", {"command": py("print('old-ready', flush=True); "
                                                  "import time; time.sleep(30)"),
                                     "detach": True}).split()[1]
        self.wait_for(lambda: "old-ready" in self.call("bash_bg_read", {"id": job}),
                      "the job to print")
        # a fresh extension instance over the same user dir: no memory of the job
        fresh = runpy.run_path(str(ROOT / "bash_bg.py"))
        fresh["handle"]({"type": "initialize", "id": 1,
                         "params": {"user_dir": str(self.user), "cwd": str(self.cwd)}})
        listed = fresh["handle"]({"type": "call_tool", "id": 2, "name": "bash_bg_list",
                                  "args": {}, "context": {"cwd": str(self.cwd)}})
        self.assertIn(job + ": running", listed)
        self.assertIn("· detached", listed)
        read = fresh["handle"]({"type": "call_tool", "id": 2, "name": "bash_bg_read",
                                "args": {"id": job}, "context": {"cwd": str(self.cwd)}})
        self.assertIn("old-ready", read)
        killed = fresh["handle"]({"type": "call_tool", "id": 2, "name": "bash_bg_kill",
                                  "args": {"id": job}, "context": {"cwd": str(self.cwd)}})
        self.assertIn("terminated", killed)
        # the origin instance polls first: it reaps the killed child so no
        # platform waits on an unreaped zombie before the fresh list probes
        self.assertNotIn(job + ": running", self.call("bash_bg_list", {}))
        listed = fresh["handle"]({"type": "call_tool", "id": 2, "name": "bash_bg_list",
                                  "args": {}, "context": {"cwd": str(self.cwd)}})
        self.assertNotIn(job + ": running", listed)

    def test_a_dead_record_reports_dead_not_a_guessed_exit_code(self):
        jdir = self.user / "extensions" / "bash_bg" / "jobs"
        jdir.mkdir(parents=True, exist_ok=True)
        rec = {"id": "bg-0-999", "command": "true", "cwd": str(self.cwd),
               "pid": 2 ** 22, "started": 0.0,
               "log": str(jdir / "bg-0-999.log"), "detached": True}
        with open(jdir / "bg-0-999.json", "w", encoding="utf-8") as f:
            json.dump(rec, f)
        listed = self.call("bash_bg_list", {})
        self.assertIn("bg-0-999: dead", listed)

    def test_the_blacklist_gate_reads_bash_bg_commands(self):
        blacklist = runpy.run_path(str(ROOT / "blacklist.py"))
        blacklist["handle"]({"type": "initialize", "id": 1,
                             "params": {"user_dir": str(self.user), "cwd": str(self.cwd)}})
        denied = blacklist["gate"]({"tool": "bash_bg", "tier": "exec",
                                    "args": {"command": "sudo reboot"}})
        self.assertEqual(denied["decision"], "deny")
        asked = blacklist["gate"]({"tool": "bash_bg", "tier": "exec",
                                   "args": {"command": "rm -rf build"}})
        self.assertEqual(asked["decision"], "ask")


if __name__ == "__main__":
    unittest.main()
