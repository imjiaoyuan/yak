"""Behavior tests for the provider preset login/logout commands."""

import collections
import faulthandler
import http.server
import json
import os
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

# A hung plugin or harness once burned the whole 6h CI budget silently (the
# macOS runner on the providers merge): dump every thread's traceback to the
# log and exit nonzero instead. The suite finishes in seconds locally, so the
# budget is generous.
faulthandler.dump_traceback_later(600, exit=True)

class ModelsHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        body = json.dumps({"data": [{"id": "local-model"}, {"id": "other-model"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "extensions/providers/main.py"


class PluginProcess:
    def __init__(self, user_dir, env_extra):
        env = dict(os.environ)
        for key in ("ANTHROPIC_API_KEY", "DEEPSEEK_API_KEY", "GEMINI_API_KEY", "OPENAI_API_KEY"):
            env.pop(key, None)
        env.update(env_extra)
        self.proc = subprocess.Popen(
            [sys.executable, "-u", str(PLUGIN)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
        )
        self.next_id = 0
        self.lines = queue.Queue()
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line:
                self.lines.put(json.loads(line))
        self.lines.put(None)

    def _read_stderr(self):
        for _ in self.proc.stderr:
            pass

    def request(self, frame, timeout=10.0):
        self.next_id += 1
        mid = self.next_id
        payload = dict(frame, id=mid, v=1)
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()
        while True:
            item = self.lines.get(timeout=timeout)
            if item is None:
                raise AssertionError("plugin exited early")
            if item.get("id") == mid:
                return item

    def initialize(self, user_dir):
        reply = self.request(
            {
                "type": "initialize",
                "params": {"version": "test", "cwd": user_dir, "user_dir": user_dir},
            }
        )
        if "error" in reply:
            raise AssertionError(reply)
        return reply["result"]

    def command(self, name, args=""):
        return self.request({"type": "run_command", "name": name, "args": args})

    def close(self):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.write(json.dumps({"type": "shutdown"}) + "\n")
                self.proc.stdin.flush()
                self.proc.stdin.close()
            except Exception:
                pass
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                # SIGKILL reaps promptly; a TimeoutExpired here is a real
                # hang and must surface, not wait on the CI job limit
                self.proc.wait(timeout=10)
        for stream in (self.proc.stdout, self.proc.stderr):
            try:
                stream.close()
            except Exception:
                pass


class ProviderLoginTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-provider-login-")
        self.user = os.path.join(self.tmp.name, "user")
        os.makedirs(self.user)
        self.plugin = PluginProcess(
            self.user, {"OPENAI_API_KEY": "test-key", "GEMINI_API_KEY": "gem-key"}
        )
        self.capabilities = self.plugin.initialize(self.user)

    def tearDown(self):
        self.plugin.close()
        self.tmp.cleanup()

    def config_path(self):
        return os.path.join(self.user, "config.json")

    def read_config(self):
        with open(self.config_path(), "r", encoding="utf-8") as f:
            return json.load(f)

    def write_config(self, value):
        with open(self.config_path(), "w", encoding="utf-8") as f:
            json.dump(value, f)

    def test_initialize_declares_both_provider_kinds_and_commands(self):
        kinds = sorted(p["kind"] for p in self.capabilities["providers"])
        self.assertEqual(kinds, ["codex", "gemini"])
        self.assertEqual(self.capabilities["commands"], ["login", "logout"])

    def test_login_preset_uses_env_reference_and_next_free_name(self):
        reply = self.plugin.command("login", "openai")
        self.assertNotIn("error", reply, reply)
        self.assertIn("Configured provider 'openai'", reply["result"])
        self.assertEqual(
            self.read_config()["providers"]["openai"],
            {
                "kind": "openai-compat",
                "base_url": "https://api.openai.com/v1",
                "api_key": "${OPENAI_API_KEY}",
            },
        )
        reply = self.plugin.command("login", "openai")
        self.assertNotIn("error", reply, reply)
        self.assertIn("Configured provider 'openai-2'", reply["result"])
        self.assertIn("openai-2", self.read_config()["providers"])

    def test_login_preset_can_use_explicit_name_and_key(self):
        reply = self.plugin.command("login", "deepseek --name ds --key sk-test")
        self.assertNotIn("error", reply, reply)
        self.assertEqual(
            self.read_config()["providers"]["ds"],
            {
                "kind": "openai-compat",
                "base_url": "https://api.deepseek.com",
                "api_key": "sk-test",
            },
        )
        if os.name != "nt":
            self.assertEqual(os.stat(self.config_path()).st_mode & 0o777, 0o600)

    def test_login_native_gemini_preset_uses_gemini_env(self):
        reply = self.plugin.command("login", "google-native")
        self.assertNotIn("error", reply, reply)
        self.assertEqual(
            self.read_config()["providers"]["google-native"],
            {
                "kind": "gemini",
                "base_url": "https://generativelanguage.googleapis.com/v1beta",
                "api_key": "${GEMINI_API_KEY}",
            },
        )

    def test_login_missing_env_fails_without_writing(self):
        reply = self.plugin.command("login", "anthropic")
        self.assertIn("error", reply)
        self.assertIn("ANTHROPIC_API_KEY", reply["error"])
        self.assertFalse(os.path.exists(self.config_path()))

    def test_login_custom_provider_and_unknown_preset(self):
        reply = self.plugin.command(
            "login", "custom --name proxy --kind openai-compat --base-url http://127.0.0.1:1234/v1 --key local"
        )
        self.assertNotIn("error", reply, reply)
        self.assertEqual(
            self.read_config()["providers"]["proxy"],
            {
                "kind": "openai-compat",
                "base_url": "http://127.0.0.1:1234/v1",
                "api_key": "local",
            },
        )
        reply = self.plugin.command("login", "does-not-exist")
        self.assertIn("error", reply)
        self.assertIn("/login --list", reply["error"])

    def test_logout_removes_provider_and_default(self):
        self.write_config(
            {
                "providers": {
                    "ds": {"kind": "openai-compat", "base_url": "https://api.deepseek.com"},
                    "other": {"kind": "openai-compat", "base_url": "https://example.invalid/v1"},
                },
                "models": {"default": "ds/model", "thinking": "high"},
            }
        )
        reply = self.plugin.command("logout", "ds")
        self.assertNotIn("error", reply, reply)
        self.assertIn("cleared the default model", reply["result"])
        config = self.read_config()
        self.assertNotIn("ds", config["providers"])
        self.assertIn("other", config["providers"])
        self.assertNotIn("default", config["models"])
        self.assertNotIn("thinking", config["models"])
        reply = self.plugin.command("logout", "ds")
        self.assertIn("error", reply)

    def test_login_list_shows_presets(self):
        reply = self.plugin.command("login", "--list")
        self.assertNotIn("error", reply, reply)
        self.assertIn("openai", reply["result"])
        self.assertIn("google-native", reply["result"])
        self.assertIn("/login <preset>", reply["result"])



@unittest.skipIf(os.name == "nt", "controlling-terminal test uses a POSIX pty")
class InteractiveLoginTests(unittest.TestCase):
    def setUp(self):
        import fcntl
        import pty
        import termios

        self.pty = pty
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-provider-tty-")
        self.user = os.path.join(self.tmp.name, "user")
        os.makedirs(self.user)
        self.master, slave = pty.openpty()
        self.term_output = b""

        def attach_ctty():
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

        env = dict(os.environ)
        env["YAK_USER_PATH"] = self.user
        for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            env.pop(key, None)
        self.server = http.server.HTTPServer(("127.0.0.1", 0), ModelsHandler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base_url = f"http://127.0.0.1:{self.server.server_port}/v1"
        self.proc = subprocess.Popen(
            [sys.executable, "-u", str(PLUGIN)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
            pass_fds=(slave,),
            preexec_fn=attach_ctty,
        )
        os.close(slave)
        self.lines = queue.Queue()
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()
        self.initialize()

    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line:
                self.lines.put(json.loads(line))
        self.lines.put(None)

    def _read_stderr(self):
        self.stderr_tail = collections.deque(maxlen=30)
        for line in self.proc.stderr:
            self.stderr_tail.append(line.rstrip())

    def show_stderr(self, why):
        """Print the plugin's stderr tail so a lingering login flow is
        diagnosed from the CI log instead of guessed at."""
        print(f"--- plugin stderr ({why}) ---", file=sys.stderr, flush=True)
        for line in getattr(self, "stderr_tail", ()):
            print(line, file=sys.stderr, flush=True)

    def initialize(self):
        payload = {
            "id": 1,
            "type": "initialize",
            "v": 1,
            "params": {"version": "test", "cwd": self.user, "user_dir": self.user},
        }
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()
        reply = self.lines.get(timeout=10)
        self.assertNotIn("error", reply, reply)

    def expect(self, needle, timeout=10.0):
        import select

        deadline = time.time() + timeout
        while needle not in self.term_output:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise AssertionError(
                    f"timed out waiting for {needle!r}; output={self.term_output!r}"
                )
            ready, _, _ = select.select([self.master], [], [], remaining)
            if ready:
                try:
                    chunk = os.read(self.master, 4096)
                except OSError:
                    chunk = b""
                if chunk:
                    self.term_output += chunk

    def send_term(self, text):
        os.write(self.master, text.encode("utf-8"))

    def test_login_without_args_lets_user_pick_provider_and_model(self):
        box = {}
        worker = threading.Thread(
            target=lambda: box.setdefault("reply", self._command("login", ""))
        )
        worker.start()
        self.expect(b"Provider (number or name, empty cancels): ")
        self.send_term("custom\r")
        self.expect(b"Provider name (e.g. my-proxy): ")
        self.send_term("local-proxy\r")
        self.expect(b"Kind [openai-compat/anthropic/responses/gemini]")
        self.send_term("\r")
        self.expect(b"Base URL: ")
        self.send_term(self.base_url + "\r")
        self.expect(b"API key (empty for none, esc cancels): ")
        self.send_term("local-key\r")
        self.expect(b"Default model (number or id, empty to pick later): ")
        self.send_term("left-model\r")
        self.expect(b"unknown model")
        self.send_term("2\r")
        worker.join(timeout=10)
        reply = box.get("reply")
        self.assertIsNotNone(reply, self.term_output)
        self.assertNotIn("error", reply, reply)
        self.assertIn("local-proxy", reply["result"])
        self.assertIn("local-proxy/other-model", reply["result"])
        with open(os.path.join(self.user, "config.json"), "r", encoding="utf-8") as f:
            config = json.load(f)
        self.assertEqual(
            config["providers"]["local-proxy"],
            {
                "kind": "openai-compat",
                "base_url": self.base_url,
                "api_key": "local-key",
            },
        )
        self.assertEqual(config["models"]["default"], "local-proxy/other-model")

    def _command(self, name, args):
        self.seq = getattr(self, "seq", 10) + 1
        self.proc.stdin.write(
            json.dumps(
                {"id": self.seq, "type": "run_command", "v": 1, "name": name, "args": args}
            )
            + "\n"
        )
        self.proc.stdin.flush()
        while True:
            item = self.lines.get(timeout=10)
            if item is None:
                raise AssertionError("plugin exited")
            if item.get("id") == self.seq:
                return item

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        if self.proc.poll() is None:
            try:
                self.proc.stdin.write(json.dumps({"type": "shutdown"}) + "\n")
                self.proc.stdin.flush()
                self.proc.stdin.close()
            except Exception:
                pass
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.show_stderr("plugin ignored shutdown; killing")
                # The interactive login reads the controlling tty, not stdin,
                # so it never sees the shutdown frame. Closing the pty master
                # ends that read with EIO; the child sits in its own session
                # (setsid), so signal the whole group. A tty-blocked child can
                # defer SIGKILL on macOS, so every wait stays bounded.
                try:
                    os.close(self.master)
                except OSError:
                    pass
                try:
                    self.proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    pass
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                try:
                    self.proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    self.show_stderr("plugin survived SIGKILL")
                    raise
        for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            try:
                stream.close()
            except Exception:
                pass
        try:
            os.close(self.master)
        except OSError:
            pass
        self.tmp.cleanup()

if __name__ == "__main__":
    unittest.main()
