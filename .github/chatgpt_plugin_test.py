"""Behavior tests for the ChatGPT backend in extensions/providers with local mocks."""

import base64
import http.server
import json
import os
import queue
import re
import runpy
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "extensions/providers/main.py"
CHATGPT_MODULE = ROOT / "extensions/providers/chatgpt.py"

WRAPPER = (
    "import runpy, sys, webbrowser\n"
    "webbrowser.open = lambda *a, **k: True\n"
    "path = sys.argv[1]\n"
    "sys.argv = [path]\n"
    "runpy.run_path(path, run_name='__main__')\n"
)


def jwt(claims):
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip("=")
    return f"e30.{payload}.signature"


def account_claims(account):
    return {"https://api.openai.com/auth": {"chatgpt_account_id": account}}


def wait_for(predicate, timeout=3.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(0.02)
    return False


class MockServer:
    def __init__(self):
        self.token_requests = []
        self.catalog_requests = []
        self.token_script = []
        self.catalog_script = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def respond(self, status, body, headers=None):
                data = body if isinstance(body, bytes) else json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                for name, value in (headers or {}).items():
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                raw = self.rfile.read(length).decode("utf-8")
                form = urllib.parse.parse_qs(raw)
                outer.token_requests.append((self.path, form))
                if outer.token_script:
                    item = outer.token_script.pop(0)
                else:
                    grant = form.get("grant_type", [""])[0]
                    if grant == "authorization_code":
                        item = (
                            200,
                            {
                                "access_token": jwt(account_claims("acct-login")),
                                "refresh_token": "refresh-1",
                                "expires_in": 3600,
                            },
                        )
                    elif grant == "refresh_token":
                        item = (
                            200,
                            {
                                "access_token": jwt(account_claims("acct-refreshed")),
                                "refresh_token": "refresh-2",
                                "expires_in": 3600,
                            },
                        )
                    else:
                        item = (400, {"error": "bad grant"})
                status, body = item[0], item[1]
                headers = item[2] if len(item) > 2 else None
                self.respond(status, body, headers)

            def do_GET(self):
                outer.catalog_requests.append(
                    (
                        self.path,
                        self.headers.get("Authorization"),
                        self.headers.get("chatgpt-account-id"),
                        self.headers.get("originator"),
                    )
                )
                if outer.catalog_script:
                    item = outer.catalog_script.pop(0)
                else:
                    item = (
                        200,
                        {
                            "models": [
                                {"slug": "second", "visibility": "list", "priority": 2},
                                {"slug": "first", "visibility": "list", "priority": 1},
                            ]
                        },
                    )
                status, body = item[0], item[1]
                headers = item[2] if len(item) > 2 else None
                self.respond(status, body, headers)

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_port
        self.thread = threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
        )
        self.thread.start()

    @property
    def token_url(self):
        return f"http://127.0.0.1:{self.port}/oauth/token"

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)


class PluginProcess:
    def __init__(self, user_dir, token_url):
        env = dict(os.environ)
        env["YAK_USER_PATH"] = user_dir
        env["YAK_CHATGPT_TOKEN_URL"] = token_url
        self.proc = subprocess.Popen(
            [sys.executable, "-u", "-c", WRAPPER, str(PLUGIN)],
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
        self.stderr_lines = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                self.lines.put(json.loads(line))
            except json.JSONDecodeError:
                self.lines.put({"_raw": line})
        self.lines.put(None)

    def _read_stderr(self):
        for line in self.proc.stderr:
            self.stderr_lines.append(line.rstrip("\n"))

    def request(self, frame, timeout=10.0):
        self.next_id += 1
        rid = self.next_id
        message = dict(frame)
        message["id"] = rid
        self.proc.stdin.write(json.dumps(message) + "\n")
        self.proc.stdin.flush()
        events = []
        deadline = time.time() + timeout
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise AssertionError(
                    f"plugin timed out for id {rid}; stderr={self.stderr_lines!r}"
                )
            try:
                item = self.lines.get(timeout=remaining)
            except queue.Empty:
                raise AssertionError(
                    f"plugin timed out for id {rid}; stderr={self.stderr_lines!r}"
                )
            if item is None:
                raise AssertionError(
                    f"plugin exited early; stderr={self.stderr_lines!r}"
                )
            if item.get("id") != rid:
                continue
            if item.get("type") == "provider_event":
                events.append(item)
                continue
            return item, events

    def initialize(self, user_dir):
        reply, _ = self.request(
            {
                "type": "initialize",
                "v": 1,
                "params": {"version": "test", "cwd": user_dir, "user_dir": user_dir},
            }
        )
        if "error" in reply:
            raise AssertionError(f"initialize failed: {reply}")
        return reply["result"]

    def command(self, name, args=""):
        reply, _ = self.request(
            {"type": "run_command", "v": 1, "name": name, "args": args}
        )
        return reply

    def provider(self, action, params, timeout=10.0):
        return self.request(
            {"type": "provider", "v": 1, "action": action, "params": params},
            timeout=timeout,
        )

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
                self.proc.wait()
        for stream in (self.proc.stdout, self.proc.stderr):
            try:
                stream.close()
            except Exception:
                pass


class ChatGPTPluginTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-chatgpt-plugin-")
        self.user = os.path.join(self.tmp.name, "user")
        os.makedirs(self.user)
        self.server = MockServer()
        self.plugin = PluginProcess(self.user, self.server.token_url)
        self.capabilities = self.plugin.initialize(self.user)

    def tearDown(self):
        self.plugin.close()
        self.server.close()
        self.tmp.cleanup()

    def auth_file(self):
        return os.path.join(self.user, "auth.json")

    def config_file(self):
        return os.path.join(self.user, "config.json")

    def write_auth_entry(self, entry):
        with open(self.auth_file(), "w", encoding="utf-8") as f:
            json.dump({"chatgpt": entry}, f)

    def read_json(self, path):
        with open(path, "r", encoding="utf-8") as f:
            return json.load(f)

    def provider_payload(self):
        return {
            "name": "chatgpt",
            "kind": "codex",
            "base_url": f"http://127.0.0.1:{self.server.port}/backend-api",
            "headers": {},
        }

    def start_login(self):
        reply = self.plugin.command("login", "chatgpt")
        self.assertNotIn("error", reply, reply)
        text = reply["result"]
        match = re.search(r"https://auth\.openai\.com/oauth/authorize\?\S+", text)
        self.assertIsNotNone(match, text)
        url = match.group(0)
        query = urllib.parse.parse_qs(urllib.parse.urlsplit(url).query)
        return text, url, query

    def callback(self, query, code="code-1", state_key="state"):
        redirect = query["redirect_uri"][0]
        state = query[state_key][0]
        return redirect, f"{redirect}?code={code}&state={state}"

    def test_initialize_declares_codex_responses_options_and_commands(self):
        providers = self.capabilities["providers"]
        self.assertEqual(len(providers), 2)
        codex = next(p for p in providers if p["kind"] == "codex")
        self.assertEqual(codex["wire"], "responses")
        self.assertNotIn("auth", codex)
        self.assertEqual(
            codex["options"],
            {
                "force_stream": "true",
                "strict_null_tools": "true",
                "disable_mid_convo_effort": "true",
                "auto_prompt_cache_key": "true",
            },
        )
        self.assertIn("login", self.capabilities["commands"])
        self.assertIn("logout", self.capabilities["commands"])

    def test_login_command_returns_authorize_url_before_callback_completes(self):
        with open(self.config_file(), "w", encoding="utf-8") as f:
            json.dump(
                {
                    "providers": {
                        "other": {
                            "kind": "openai-compat",
                            "base_url": "http://example.invalid/v1",
                            "api_key": "secret",
                        }
                    },
                    "models": {"default": "other/model"},
                    "custom": "kept",
                },
                f,
            )
        started = time.monotonic()
        text, url, query = self.start_login()
        self.assertLess(time.monotonic() - started, 3.0)
        self.assertIn("/login <redirect URL>", text)
        self.assertIn("then run /model to pick a model", text)
        self.assertIn(query["redirect_uri"][0], text)
        self.assertFalse(os.path.exists(self.auth_file()))

        redirect, callback_url = self.callback(
            query, code="code%2F1%3A2"
        )
        with urllib.request.urlopen(callback_url, timeout=10) as response:
            status = response.status
            body = response.read()
        self.assertEqual(status, 200)
        self.assertIn(b"Sign-in complete", body)
        self.assertTrue(
            wait_for(
                lambda: os.path.exists(self.auth_file())
                and self.read_json(self.config_file())
                .get("providers", {})
                .get("chatgpt", {})
                .get("kind")
                == "codex"
            )
        )
        auth = self.read_json(self.auth_file())
        self.assertEqual(auth["chatgpt"]["refresh"], "refresh-1")
        self.assertEqual(
            json.loads(
                base64.urlsafe_b64decode(
                    auth["chatgpt"]["access"].split(".")[1] + "=="
                )
            )["https://api.openai.com/auth"]["chatgpt_account_id"],
            "acct-login",
        )
        config = self.read_json(self.config_file())
        self.assertEqual(
            config["providers"]["chatgpt"],
            {"kind": "codex", "base_url": "https://chatgpt.com/backend-api"},
        )
        self.assertEqual(config["providers"]["other"]["api_key"], "secret")
        self.assertEqual(config["models"]["default"], "other/model")
        self.assertEqual(config["custom"], "kept")
        form = self.server.token_requests[0][1]
        self.assertEqual(form["grant_type"], ["authorization_code"])
        self.assertEqual(form["code"], ["code/1:2"])
        self.assertEqual(form["redirect_uri"], [redirect])
        self.assertTrue(form.get("code_verifier"))
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(os.stat(self.auth_file()).st_mode), 0o600)
            self.assertEqual(
                stat.S_IMODE(os.stat(self.config_file()).st_mode), 0o600
            )

    def test_pasted_callback_url_completes_pending_login(self):
        _, _, query = self.start_login()
        redirect, callback_url = self.callback(
            query, code="pasted%20code"
        )
        reply = self.plugin.command("login", callback_url)
        self.assertNotIn("error", reply, reply)
        self.assertIn("complete", reply["result"].lower())
        auth = self.read_json(self.auth_file())
        self.assertEqual(auth["chatgpt"]["refresh"], "refresh-1")
        config = self.read_json(self.config_file())
        self.assertEqual(config["providers"]["chatgpt"]["kind"], "codex")
        forms = [form for _, form in self.server.token_requests]
        self.assertEqual(forms[0]["code"], ["pasted code"])
        port = urllib.parse.urlsplit(redirect).port
        with self.assertRaises(OSError):
            socket.create_connection(("127.0.0.1", port), timeout=0.5).close()

    def test_state_mismatch_refuses_and_reports(self):
        _, _, query = self.start_login()
        redirect = query["redirect_uri"][0]
        reply = self.plugin.command(
            "login", f"{redirect}?code=code-1&state=wrong-state"
        )
        self.assertIn("error", reply)
        self.assertIn("state mismatch", reply["error"])
        self.assertEqual(self.server.token_requests, [])
        self.assertFalse(os.path.exists(self.auth_file()))
        port = urllib.parse.urlsplit(redirect).port
        with self.assertRaises(OSError):
            socket.create_connection(("127.0.0.1", port), timeout=0.5).close()

    def test_stray_browser_callback_keeps_the_login_waiting(self):
        _, _, query = self.start_login()
        redirect = query["redirect_uri"][0]
        with self.assertRaises(urllib.error.HTTPError) as caught:
            urllib.request.urlopen(
                f"{redirect}?code=code-1&state=wrong-state", timeout=10
            )
        self.assertEqual(caught.exception.code, 400)
        body = caught.exception.read()
        caught.exception.close()
        self.assertIn(b"Not your login callback", body)
        self.assertEqual(self.server.token_requests, [])
        self.assertFalse(os.path.exists(self.auth_file()))
        # the real redirect still completes the same pending login
        _, callback_url = self.callback(query)
        with urllib.request.urlopen(callback_url, timeout=10) as response:
            self.assertEqual(response.status, 200)
            self.assertIn(b"Sign-in complete", response.read())
        self.assertTrue(wait_for(lambda: os.path.exists(self.auth_file())))
        self.assertEqual(
            self.read_json(self.auth_file())["chatgpt"]["refresh"], "refresh-1"
        )

    def test_unrelated_request_does_not_close_the_callback_listener(self):
        _, _, query = self.start_login()
        redirect, callback_url = self.callback(query)
        port = urllib.parse.urlsplit(redirect).port
        # a browser preconnect or a favicon probe must not end the wait
        for path in ("/favicon.ico", "/"):
            with self.assertRaises(urllib.error.HTTPError) as caught:
                urllib.request.urlopen(
                    f"http://127.0.0.1:{port}{path}", timeout=10
                )
            self.assertEqual(caught.exception.code, 404)
            caught.exception.close()
        with urllib.request.urlopen(callback_url, timeout=10) as response:
            self.assertEqual(response.status, 200)
        self.assertTrue(wait_for(lambda: os.path.exists(self.auth_file())))

    def test_logout_cancels_a_pending_login(self):
        _, _, query = self.start_login()
        _, callback_url = self.callback(query)
        reply = self.plugin.command("logout", "chatgpt")
        self.assertNotIn("error", reply, reply)
        self.assertIn("cancelled the pending sign-in", reply["result"])
        # a late browser redirect finds no listener and writes no token
        with self.assertRaises(OSError):
            urllib.request.urlopen(callback_url, timeout=2)
        self.assertFalse(os.path.exists(self.auth_file()))
        self.assertEqual(self.server.token_requests, [])

    def test_pending_login_expiry_closes_listener(self):
        namespace = runpy.run_path(str(CHATGPT_MODULE))
        module = namespace["start_login"].__globals__
        with tempfile.TemporaryDirectory(prefix="yak-chatgpt-expiry-") as tmp:
            module["USER_DIR"] = tmp
            module["VERSION"] = "test"
            module["LOGIN_TTL_SECS"] = 0.2
            try:
                entry, _ = module["start_login"]()
                port = entry["server"].port
                self.assertTrue(
                    wait_for(
                        lambda: module["pending_login_entry"]() is None
                        and entry["server"].listener.fileno() == -1,
                        timeout=3.0,
                    )
                )
                with self.assertRaises(OSError):
                    socket.create_connection(("127.0.0.1", port), timeout=0.5).close()
            finally:
                module["LOGIN_TTL_SECS"] = 600
                module["cancel_pending_login"]()

    def test_logout_removes_token_provider_and_default(self):
        with open(self.auth_file(), "w", encoding="utf-8") as f:
            json.dump(
                {
                    "chatgpt": {
                        "access": jwt(account_claims("acct-out")),
                        "refresh": "refresh-out",
                        "expires": int(time.time()) + 3600,
                    },
                    "other": {
                        "access": "other-access",
                        "refresh": "other-refresh",
                        "expires": 1,
                    },
                },
                f,
            )
        with open(self.config_file(), "w", encoding="utf-8") as f:
            json.dump(
                {
                    "providers": {
                        "chatgpt": {
                            "kind": "codex",
                            "base_url": "https://chatgpt.com/backend-api",
                        },
                        "other": {"kind": "openai-compat", "api_key": "k"},
                    },
                    "models": {
                        "default": "chatgpt/gpt-5",
                        "thinking": "high",
                        "options": {"chatgpt/gpt-5": {"context_window": 123}},
                    },
                    "custom": "kept",
                },
                f,
            )
        reply = self.plugin.command("logout", "chatgpt")
        self.assertNotIn("error", reply, reply)
        text = reply["result"]
        self.assertIn("auth.json", text)
        self.assertIn("chatgpt", text)
        self.assertIn("providers.chatgpt", text)
        self.assertIn("models.default", text)
        self.assertIn("models.thinking", text)
        self.assertIn("keeps its model until /model switches", text)
        auth = self.read_json(self.auth_file())
        self.assertNotIn("chatgpt", auth)
        self.assertEqual(auth["other"]["refresh"], "other-refresh")
        config = self.read_json(self.config_file())
        self.assertNotIn("chatgpt", config["providers"])
        self.assertEqual(config["providers"]["other"]["api_key"], "k")
        self.assertNotIn("default", config["models"])
        self.assertNotIn("thinking", config["models"])
        self.assertEqual(
            config["models"]["options"], {"chatgpt/gpt-5": {"context_window": 123}}
        )
        self.assertEqual(config["custom"], "kept")

    def test_logout_leaves_non_codex_provider_block(self):
        with open(self.config_file(), "w", encoding="utf-8") as f:
            json.dump(
                {
                    "providers": {"chatgpt": {"kind": "other-kind", "api_key": "k"}},
                    "models": {"default": "other/model"},
                },
                f,
            )
        reply = self.plugin.command("logout", "chatgpt")
        self.assertNotIn("error", reply, reply)
        self.assertIn("left config.json providers.chatgpt untouched", reply["result"])
        config = self.read_json(self.config_file())
        self.assertEqual(config["providers"]["chatgpt"]["kind"], "other-kind")
        self.assertEqual(config["models"]["default"], "other/model")

    def test_catalog_401_forces_refresh_and_retries_with_new_token(self):
        old_access = jwt(account_claims("acct-old"))
        new_access = jwt(account_claims("acct-new"))
        self.write_auth_entry(
            {
                "access": old_access,
                "refresh": "refresh-old",
                "expires": int(time.time()) + 3600,
            }
        )
        self.server.catalog_script = [
            (401, {"error": "unauthorized"}),
            (
                200,
                {
                    "models": [
                        {"slug": "first", "visibility": "list", "priority": 1},
                    ]
                },
            ),
        ]
        self.server.token_script = [
            (
                200,
                {
                    "access_token": new_access,
                    "refresh_token": "refresh-new",
                    "expires_in": 3600,
                },
            )
        ]
        reply, _ = self.plugin.provider(
            "models", {"provider": self.provider_payload()}
        )
        self.assertNotIn("error", reply, reply)
        self.assertEqual([m["id"] for m in reply["result"]["models"]], ["first"])
        self.assertEqual(len(self.server.catalog_requests), 2)
        self.assertEqual(
            self.server.catalog_requests[0][1], f"Bearer {old_access}"
        )
        self.assertEqual(
            self.server.catalog_requests[1][1], f"Bearer {new_access}"
        )
        self.assertEqual(self.server.catalog_requests[1][2], "acct-new")
        self.assertEqual(len(self.server.token_requests), 1)
        form = self.server.token_requests[0][1]
        self.assertEqual(form["grant_type"], ["refresh_token"])
        self.assertEqual(form["refresh_token"], ["refresh-old"])
        self.assertEqual(self.read_json(self.auth_file())["chatgpt"]["refresh"], "refresh-new")

    def test_catalog_second_401_surfaces_after_one_forced_refresh(self):
        old_access = jwt(account_claims("acct-old"))
        new_access = jwt(account_claims("acct-new"))
        self.write_auth_entry(
            {
                "access": old_access,
                "refresh": "refresh-old",
                "expires": int(time.time()) + 3600,
            }
        )
        self.server.catalog_script = [
            (401, {"error": "unauthorized"}),
            (401, {"error": "still unauthorized"}),
        ]
        self.server.token_script = [
            (
                200,
                {
                    "access_token": new_access,
                    "refresh_token": "refresh-new",
                    "expires_in": 3600,
                },
            )
        ]
        reply, _ = self.plugin.provider(
            "models", {"provider": self.provider_payload()}
        )
        self.assertIn("error", reply)
        self.assertIn("HTTP 401", reply["error"])
        self.assertEqual(len(self.server.catalog_requests), 2)
        self.assertEqual(len(self.server.token_requests), 1)

    def test_refresh_without_refresh_token_keeps_saved_refresh(self):
        new_access = jwt(account_claims("acct-new"))
        self.write_auth_entry(
            {
                "access": jwt(account_claims("acct-expired")),
                "refresh": "keep-me",
                "expires": 0,
            }
        )
        self.server.token_script = [
            (200, {"access_token": new_access, "expires_in": 3600})
        ]
        reply, _ = self.plugin.provider(
            "prepare",
            {
                "provider": self.provider_payload(),
                "cache_key": "session-1",
                "stream": True,
            },
        )
        self.assertNotIn("error", reply, reply)
        self.assertEqual(
            reply["result"]["headers"]["Authorization"], f"Bearer {new_access}"
        )
        self.assertEqual(
            self.read_json(self.auth_file())["chatgpt"]["refresh"], "keep-me"
        )
        self.assertEqual(len(self.server.token_requests), 1)
        form = self.server.token_requests[0][1]
        self.assertEqual(form["refresh_token"], ["keep-me"])

    def test_prepare_stale_forces_refresh_before_building_headers(self):
        old_access = jwt(account_claims("acct-old"))
        new_access = jwt(account_claims("acct-new"))
        self.write_auth_entry(
            {
                "access": old_access,
                "refresh": "refresh-old",
                "expires": int(time.time()) + 3600,
            }
        )
        self.server.token_script = [
            (
                200,
                {
                    "access_token": new_access,
                    "refresh_token": "refresh-new",
                    "expires_in": 3600,
                },
            )
        ]
        reply, _ = self.plugin.provider(
            "prepare",
            {
                "provider": self.provider_payload(),
                "cache_key": "session-2",
                "stream": True,
                "stale": True,
            },
        )
        self.assertNotIn("error", reply, reply)
        result = reply["result"]
        self.assertEqual(result["url"].split("/backend-api", 1)[1], "/codex/responses")
        self.assertTrue(result["force_stream"])
        headers = result["headers"]
        self.assertEqual(headers["Authorization"], f"Bearer {new_access}")
        self.assertEqual(headers["chatgpt-account-id"], "acct-new")
        self.assertEqual(headers["session-id"], "session-2")
        self.assertEqual(headers["x-client-request-id"], "session-2")
        self.assertEqual(headers["originator"], "yak")
        self.assertEqual(len(self.server.token_requests), 1)
        self.assertEqual(
            self.server.token_requests[0][1]["refresh_token"], ["refresh-old"]
        )
        self.assertEqual(
            self.read_json(self.auth_file())["chatgpt"]["refresh"], "refresh-new"
        )

    def test_models_metadata_cache_and_model_info(self):
        self.server.catalog_script = [
            (
                200,
                {
                    "models": [
                        {
                            "slug": "first",
                            "visibility": "list",
                            "priority": 1,
                            "context_window": 12345,
                        },
                        {"slug": "hidden", "visibility": "hide", "priority": 0},
                    ]
                },
            )
        ]
        self.write_auth_entry(
            {
                "access": jwt(account_claims("acct-cache")),
                "refresh": "refresh-cache",
                "expires": int(time.time()) + 3600,
            }
        )
        reply, _ = self.plugin.provider(
            "models", {"provider": self.provider_payload()}
        )
        self.assertNotIn("error", reply, reply)
        self.assertEqual(
            reply["result"]["models"],
            [{"id": "first", "context_window": 12345}],
        )
        cache_path = os.path.join(
            self.user, "extensions", "providers", "chatgpt_metadata.json"
        )
        self.assertTrue(os.path.isfile(cache_path))
        self.assertEqual(
            self.read_json(cache_path),
            {"codex": {"first": {"context_window": 12345}}},
        )
        info, _ = self.plugin.provider(
            "model_info",
            {"provider": {"kind": "codex", "model_id": "first"}},
        )
        self.assertEqual(info["result"]["context_window"], 12345)
        unknown, _ = self.plugin.provider(
            "model_info",
            {"provider": {"kind": "codex", "model_id": "unknown"}},
        )
        self.assertIsNone(unknown["result"]["context_window"])


if __name__ == "__main__":
    unittest.main()
