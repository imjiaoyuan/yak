"""Behavior tests for extensions/providers (no terminal/browser required)."""

import base64
import http.server
import json
import os
import runpy
import tempfile
import threading
import time
import unittest
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "extensions/providers/main.py"


def jwt(claims):
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip("=")
    return f"e30.{payload}.signature"


def account_claims(account):
    return {"https://api.openai.com/auth": {"chatgpt_account_id": account}}


class TokenAndCatalogServer:
    def __init__(self):
        self.token_requests = []
        self.catalog_request = None
        self.gemini_requests = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                if self.path.startswith("/v1beta/models"):
                    outer.gemini_requests.append(
                        (self.path, self.headers.get("x-goog-api-key"))
                    )
                    if "pageToken=" in self.path:
                        body = {
                            "models": [
                                {
                                    "name": "models/gemini-local-2",
                                    "supportedGenerationMethods": ["generateContent"],
                                    "inputTokenLimit": 77777,
                                },
                                {
                                    "name": "models/embed",
                                    "supportedGenerationMethods": ["embedContent"],
                                },
                            ]
                        }
                    else:
                        body = {
                            "models": [
                                {
                                    "name": "models/gemini-local",
                                    "supportedGenerationMethods": ["generateContent"],
                                    "inputTokenLimit": 55555,
                                    "outputTokenLimit": 1111,
                                }
                            ],
                            "nextPageToken": "a+/=",
                        }
                    data = json.dumps(body).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                outer.catalog_request = (
                    self.path,
                    self.headers.get("Authorization"),
                    self.headers.get("chatgpt-account-id"),
                    self.headers.get("originator"),
                )
                body = {
                    "models": [
                        {"slug": "hidden", "visibility": "hide", "priority": 0},
                        {"slug": "second", "visibility": "list", "priority": 2},
                        {"slug": "first", "visibility": "list", "priority": 1},
                        {"slug": "first", "visibility": "list", "priority": 5},
                    ]
                }
                data = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                form = urllib.parse.parse_qs(self.rfile.read(length).decode())
                outer.token_requests.append((self.path, form))
                grant = form.get("grant_type", [""])[0]
                if grant == "authorization_code":
                    token = {
                        "access_token": jwt(account_claims("acct-login")),
                        "refresh_token": "refresh-1",
                        "expires_in": 3600,
                    }
                elif grant == "refresh_token":
                    token = {
                        "access_token": jwt(account_claims("acct-refreshed")),
                        "refresh_token": "refresh-2",
                        "expires_in": 3600,
                    }
                else:
                    self.send_response(400)
                    data = json.dumps({"error": "bad grant"}).encode()
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                data = json.dumps(token).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class ProviderPluginTests(unittest.TestCase):
    def setUp(self):
        namespace = runpy.run_path(str(PLUGIN))
        # functions retain their own globals dict; update that dict, not the
        # copied mapping returned by run_path
        self.module = namespace["login_start"].__globals__
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-provider-plugin-")
        self.user = os.path.join(self.tmp.name, "user")
        os.makedirs(self.user)
        self.module["USER_DIR"] = self.user
        self.module["VERSION"] = "test"
        self.server = TokenAndCatalogServer()

    def tearDown(self):
        self.server.close()
        self.tmp.cleanup()

    def test_codex_catalog_uses_subscription_path_and_priority_order(self):
        self.module["write_token"](
            "chatgpt",
            {
                "access": jwt(account_claims("acct-catalog")),
                "refresh": "refresh",
                "expires": int(time.time()) + 3600,
            },
        )
        result = self.module["codex_models"](
            {
                "name": "chatgpt",
                "kind": "codex",
                "base_url": f"http://127.0.0.1:{self.server.port}/backend-api",
                "headers": {},
            }
        )
        self.assertEqual([m["id"] for m in result["models"]], ["first", "second"])
        path, auth, account, originator = self.server.catalog_request
        self.assertEqual(
            path, "/backend-api/codex/models?client_version=0.166.0"
        )
        self.assertTrue(auth.startswith("Bearer e30."))
        self.assertEqual(account, "acct-catalog")
        self.assertEqual(originator, "codex_cli_rs")

    def test_oauth_login_callback_polls_token_exchange_and_refresh(self):
        self.module["TOKEN_URL"] = f"http://127.0.0.1:{self.server.port}/oauth/token"
        started = self.module["login_start"](
            {
                "name": "chatgpt",
                "kind": "codex",
                "base_url": "http://127.0.0.1:1/backend-api",
            }
        )
        login_id = started["login_id"]
        self.assertTrue(started["url"].startswith("https://auth.openai.com/oauth/authorize?"))
        self.assertIn("redirect_uri=", started["url"])
        self.assertTrue(started["auth_file"].endswith("auth.json"))
        state = self.module["LOGINS"][login_id]["state"]
        redirect = started["redirect_uri"]
        callback = f"{redirect}?code=code-1&state={state}"
        with urllib.request.urlopen(callback, timeout=5) as response:
            self.assertEqual(response.status, 200)
            self.assertIn(b"Sign-in complete", response.read())
        deadline = time.time() + 3
        while time.time() < deadline:
            status = self.module["login_poll"](login_id)
            if status["status"] == "done":
                break
            time.sleep(0.02)
        else:
            self.fail("login poll never completed after browser callback")
        with open(os.path.join(self.user, "auth.json")) as f:
            auth = json.load(f)
        self.assertEqual(auth["chatgpt"]["refresh"], "refresh-1")
        self.assertEqual(
            self.module["account_id"](auth["chatgpt"]["access"]), "acct-login"
        )
        self.assertEqual(self.server.token_requests[0][1]["code"], ["code-1"])

        # expired token refreshes in place through the same endpoint
        auth["chatgpt"]["expires"] = 0
        with open(os.path.join(self.user, "auth.json"), "w") as f:
            json.dump(auth, f)
        access = self.module["access_token"]("chatgpt")
        self.assertEqual(self.module["account_id"](access), "acct-refreshed")
        self.assertEqual(
            self.server.token_requests[-1][1]["grant_type"], ["refresh_token"]
        )
        with open(os.path.join(self.user, "auth.json")) as f:
            self.assertEqual(json.load(f)["chatgpt"]["refresh"], "refresh-2")

    def test_state_mismatch_refuses_and_cancel_closes_listener(self):
        self.module["TOKEN_URL"] = f"http://127.0.0.1:{self.server.port}/oauth/token"
        started = self.module["login_start"](
            {"name": "chatgpt", "kind": "codex", "base_url": "http://x"}
        )
        with self.assertRaises(self.module["ProviderError"]) as caught:
            self.module["finish_login"](
                started["login_id"],
                started["redirect_uri"] + "?code=x&state=wrong",
            )
        self.assertIn("state mismatch", str(caught.exception))
        # the failed exchange already removed the listener on its own path;
        # an unrelated started login cancels explicitly
        second = self.module["login_start"](
            {"name": "chatgpt", "kind": "codex", "base_url": "http://x"}
        )
        self.module["cancel_login"](second["login_id"])
        self.assertNotIn(second["login_id"], self.module["LOGINS"])
        with self.assertRaises(self.module["ProviderError"]):
            self.module["login_poll"](second["login_id"])

    def test_model_info_presets_and_metadata_cache(self):
        presets = self.module["provider_presets"]()["presets"]
        self.assertEqual([p["id"] for p in presets], ["chatgpt", "google-native"])
        # model_info reads saved metadata, with a static Gemini fallback
        self.module["save_model_metadata"](
            "gemini", {"gemini-local": {"context_window": 123456}}
        )
        local = self.module["provider_model_info"](
            {"kind": "gemini", "model_id": "gemini-local"}
        )
        self.assertEqual(local["context_window"], 123456)
        fallback = self.module["provider_model_info"](
            {"kind": "gemini", "model_id": "gemini-2.5-pro"}
        )
        self.assertEqual(fallback["context_window"], 1048576)
        unknown = self.module["provider_model_info"](
            {"kind": "codex", "model_id": "unknown-codex"}
        )
        self.assertIsNone(unknown["context_window"])

    def test_gemini_models_follow_pages_and_cache_context_windows(self):
        result = self.module["gemini_models"](
            {
                "name": "google-native",
                "kind": "gemini",
                "base_url": f"http://127.0.0.1:{self.server.port}/v1beta",
                "api_key": "local-key",
                "headers": {},
            }
        )
        self.assertEqual(
            [m["id"] for m in result["models"]],
            ["gemini-local", "gemini-local-2"],
        )
        self.assertEqual(result["models"][0]["context_window"], 55555)
        self.assertEqual(result["models"][1]["context_window"], 77777)
        self.assertEqual(
            self.server.gemini_requests,
            [
                ("/v1beta/models", "local-key"),
                ("/v1beta/models?pageToken=a%2B%2F%3D", "local-key"),
            ],
        )
        info = self.module["provider_model_info"](
            {"kind": "gemini", "model_id": "gemini-local"}
        )
        self.assertEqual(info["context_window"], 55555)
        self.assertTrue(
            os.path.isfile(os.path.join(self.user, "extensions", "providers", "model_metadata.json"))
        )

    def test_codex_prepare_and_logout_use_saved_token(self):
        self.module["write_token"](
            "chatgpt",
            {
                "access": jwt(account_claims("acct-prepare")),
                "refresh": "refresh",
                "expires": int(time.time()) + 3600,
            },
        )
        prepared = self.module["codex_prepare"](
            {"name": "chatgpt", "base_url": "http://127.0.0.1:9/backend-api"},
            "session-1",
        )
        self.assertEqual(prepared["url"], "http://127.0.0.1:9/backend-api/codex/responses")
        self.assertTrue(prepared["force_stream"])
        self.assertEqual(prepared["headers"]["chatgpt-account-id"], "acct-prepare")
        self.assertEqual(prepared["headers"]["originator"], "yak")
        self.assertEqual(prepared["headers"]["session-id"], "session-1")
        self.assertEqual(
            prepared["headers"]["x-client-request-id"], "session-1"
        )
        self.module["remove_token"]("chatgpt")
        with open(os.path.join(self.user, "auth.json")) as f:
            auth = json.load(f)
        self.assertNotIn("chatgpt", auth)


if __name__ == "__main__":
    unittest.main()
