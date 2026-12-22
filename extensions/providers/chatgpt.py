#!/usr/bin/env python3
"""ChatGPT subscription provider plugin.

Owns the codex provider kind: OAuth PKCE login/logout commands, token
storage and refresh, the model catalog and Responses request preparation.
The core keeps the generic OpenAI Responses codec for wire: "responses".
"""

import base64
import hashlib
import html
import json
import os
import secrets
import socket
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import webbrowser

VERSION = "0"
USER_DIR = os.path.expanduser("~/.yak")
WRITE_LOCK = threading.Lock()
LOGIN_LOCK = threading.Lock()
PENDING_LOGIN = None

PROVIDER_NAME = "chatgpt"
PROVIDER_BASE_URL = "https://chatgpt.com/backend-api"
LOGIN_TTL_SECS = 600

CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann"
AUTHORIZE_URL = "https://auth.openai.com/oauth/authorize"
TOKEN_URL = "https://auth.openai.com/oauth/token"
SCOPE = "openid profile email offline_access"
JWT_AUTH_CLAIM = "https://api.openai.com/auth"
EXPIRY_MARGIN_SECS = 180
CODEX_CLIENT_VERSION = "0.166.0"


class ProviderError(Exception):
    pass


class CatalogStatusError(Exception):
    def __init__(self, status):
        self.status = status


def send(obj):
    line = json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n"
    with WRITE_LOCK:
        sys.stdout.write(line)
        sys.stdout.flush()


def reply(rid, result):
    send({"id": rid, "result": result})


def fail(rid, message):
    send({"id": rid, "error": str(message)})


def user_dir():
    return USER_DIR


def auth_path():
    return os.path.join(user_dir(), "auth.json")


def config_path():
    return os.path.join(user_dir(), "config.json")


def metadata_path():
    return os.path.join(user_dir(), "extensions", "providers", "chatgpt_metadata.json")


def token_url():
    return os.environ.get("YAK_CHATGPT_TOKEN_URL") or TOKEN_URL


def positive_int(value):
    return (
        value
        if isinstance(value, int) and not isinstance(value, bool) and value > 0
        else None
    )


def extract_context_window(model):
    if not isinstance(model, dict):
        return None
    for key in (
        "context_window",
        "contextWindow",
        "context_limit",
        "contextLimit",
        "max_context_window",
        "maxContextWindow",
        "input_token_limit",
        "inputTokenLimit",
    ):
        window = positive_int(model.get(key))
        if window is not None:
            return window
    limit = model.get("limit")
    if isinstance(limit, dict):
        for key in ("input", "context"):
            window = positive_int(limit.get(key))
            if window is not None:
                return window
    return None


def load_metadata_cache():
    path = metadata_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.load(f)
    except FileNotFoundError:
        return {}
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not a model metadata table")
    return root


def write_private_json(path, root):
    directory = os.path.dirname(path)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    body = json.dumps(root, ensure_ascii=False, indent=2) + "\n"
    tmp = f"{path}.tmp-{os.getpid()}-{threading.get_ident()}"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(body)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    finally:
        try:
            if os.path.exists(tmp):
                os.unlink(tmp)
        except OSError:
            pass


def save_model_metadata(kind, entries):
    if not entries:
        return
    cache = load_metadata_cache()
    previous = cache.get(kind)
    table = dict(previous) if isinstance(previous, dict) else {}
    for model_id, meta in entries.items():
        if not isinstance(meta, dict) or not meta:
            continue
        merged = dict(table.get(model_id) or {})
        merged.update(meta)
        table[model_id] = merged
    cache[kind] = table
    write_private_json(metadata_path(), cache)


def metadata_window(kind, model_id):
    if not model_id:
        return None
    table = load_metadata_cache().get(kind)
    if isinstance(table, dict):
        entry = table.get(model_id)
        if isinstance(entry, dict):
            window = positive_int(entry.get("context_window"))
            if window is not None:
                return window
    return None


def merged_headers(defaults, extra):
    out = {}
    order = []
    for source in (defaults, extra or {}):
        for name, value in source.items():
            key = name.lower()
            if key not in out:
                order.append(key)
            out[key] = (name, value)
    return {out[key][0]: out[key][1] for key in order}


# --- Credentials -----------------------------------------------------------


def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def jwt_payload(token):
    parts = token.split(".")
    if len(parts) < 2:
        return None
    part = parts[1].replace("-", "+").replace("_", "/")
    padding = "=" * ((4 - len(part) % 4) % 4)
    try:
        return json.loads(base64.b64decode(part + padding).decode("utf-8"))
    except Exception:
        return None


def account_id(access):
    payload = jwt_payload(access)
    if not isinstance(payload, dict):
        return None
    claim = payload.get(JWT_AUTH_CLAIM)
    if not isinstance(claim, dict):
        return None
    value = claim.get("chatgpt_account_id")
    return value if isinstance(value, str) else None


def read_auth():
    path = auth_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            text = f.read()
    except FileNotFoundError:
        return {}
    try:
        root = json.loads(text)
    except Exception as e:
        sys.stderr.write(f"Warning: cannot parse {path}: {e}\n")
        return {}
    if not isinstance(root, dict):
        return {}
    out = {}
    for name, value in root.items():
        if not isinstance(value, dict):
            continue
        access = value.get("access")
        refresh = value.get("refresh")
        if not isinstance(access, str) or not isinstance(refresh, str):
            continue
        expires = value.get("expires")
        if not isinstance(expires, int) or isinstance(expires, bool) or expires < 0:
            expires = 0
        out[name] = {"access": access, "refresh": refresh, "expires": expires}
    return out


def write_token(name, token):
    path = auth_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.loads(f.read())
    except FileNotFoundError:
        root = {}
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not an auth table")
    root[name] = {
        "access": token["access"],
        "refresh": token["refresh"],
        "expires": token["expires"],
    }
    write_private_json(path, root)


def remove_token(name):
    path = auth_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.loads(f.read())
    except FileNotFoundError:
        return False
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not an auth table")
    if name not in root:
        return False
    root.pop(name, None)
    write_private_json(path, root)
    return True


def ensure_provider_config(name=PROVIDER_NAME):
    path = config_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.loads(f.read())
    except FileNotFoundError:
        root = {}
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not a config object")
    providers = root.get("providers")
    if providers is None:
        providers = {}
        root["providers"] = providers
    elif not isinstance(providers, dict):
        raise ProviderError(f"{path} \"providers\" is not an object")
    if name in providers:
        return False
    providers[name] = {"kind": "codex", "base_url": PROVIDER_BASE_URL}
    write_private_json(path, root)
    return True


def remove_provider_config(name=PROVIDER_NAME):
    path = config_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.loads(f.read())
    except FileNotFoundError:
        return {
            "removed_provider": False,
            "other_kind": None,
            "removed_default": False,
            "removed_thinking": False,
        }
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not a config object")
    removed_provider = False
    other_kind = None
    changed = False
    providers = root.get("providers")
    if isinstance(providers, dict) and name in providers:
        entry = providers[name]
        if isinstance(entry, dict) and entry.get("kind") == "codex":
            providers.pop(name, None)
            removed_provider = True
            changed = True
        elif isinstance(entry, dict):
            other_kind = entry.get("kind")
    removed_default = False
    removed_thinking = False
    models = root.get("models")
    if isinstance(models, dict):
        default = models.get("default")
        if isinstance(default, str) and default.startswith(name + "/"):
            models.pop("default", None)
            removed_default = True
            changed = True
            if "thinking" in models:
                models.pop("thinking", None)
                removed_thinking = True
    if changed:
        write_private_json(path, root)
    return {
        "removed_provider": removed_provider,
        "other_kind": other_kind,
        "removed_default": removed_default,
        "removed_thinking": removed_thinking,
    }


def token_post(form):
    data = urllib.parse.urlencode(form).encode("utf-8")
    req = urllib.request.Request(
        token_url(),
        data=data,
        headers={
            "Content-Type": "application/x-www-form-urlencoded",
            "Accept": "application/json",
            "User-Agent": f"yak/{VERSION}",
        },
        method="POST",
    )
    try:
        resp = urllib.request.urlopen(req, timeout=30)
    except urllib.error.HTTPError as e:
        status = e.code
        try:
            body = e.read().decode("utf-8", errors="replace")
        except Exception:
            body = ""
        finally:
            e.close()
    except Exception as e:
        raise ProviderError(f"token endpoint unreachable: {e}")
    else:
        status = resp.status
        try:
            body = resp.read().decode("utf-8", errors="replace")
        finally:
            resp.close()
    try:
        value = json.loads(body)
    except Exception as e:
        raise ProviderError(f"token response not JSON ({status}): {e}")
    if status >= 400:
        msg = (
            value.get("error")
            if isinstance(value, dict) and isinstance(value.get("error"), str)
            else body
        )
        raise ProviderError(f"token exchange failed (HTTP {status}): {msg}")
    return value


def token_from_response(value, fallback_refresh=None):
    if not isinstance(value, dict):
        raise ProviderError("token response must be a JSON object")
    access = value.get("access_token")
    if not isinstance(access, str) or not access:
        raise ProviderError("token response missing access_token")
    refresh = value.get("refresh_token")
    if not isinstance(refresh, str) or not refresh:
        if fallback_refresh is None:
            raise ProviderError("token response missing refresh_token")
        refresh = fallback_refresh
    expires_in = value.get("expires_in")
    if not isinstance(expires_in, int) or isinstance(expires_in, bool):
        raise ProviderError("no expires_in")
    return {
        "access": access,
        "refresh": refresh,
        "expires": int(time.time()) + max(expires_in - EXPIRY_MARGIN_SECS, 0),
    }


def refresh_token(name, refresh):
    try:
        value = token_post(
            {
                "grant_type": "refresh_token",
                "client_id": CLIENT_ID,
                "refresh_token": refresh,
            }
        )
        token = token_from_response(value, fallback_refresh=refresh)
    except ProviderError as e:
        raise ProviderError(f"refresh failed for '{name}': {e} — run /login")
    write_token(name, token)
    return token


def access_token(name, force=False):
    if force:
        tokens = read_auth()
        token = tokens.get(name)
        if token is None:
            raise ProviderError(f"no saved ChatGPT login for '{name}' — run /login")
        return refresh_token(name, token["refresh"])["access"]
    tokens = read_auth()
    token = tokens.get(name)
    if token is None:
        raise ProviderError(f"no saved ChatGPT login for '{name}' — run /login")
    if token["expires"] > int(time.time()):
        return token["access"]
    return refresh_token(name, token["refresh"])["access"]


def codex_headers(name, cache_key=None, stale=False):
    token = access_token(name, force=stale)
    account = account_id(token)
    if account is None:
        raise ProviderError(
            "the ChatGPT access token carries no account id — run /login"
        )
    headers = {
        "Authorization": f"Bearer {token}",
        "chatgpt-account-id": account,
        "OpenAI-Beta": "responses=experimental",
        "originator": "yak",
        "Accept": "text/event-stream",
    }
    if cache_key:
        headers["session-id"] = cache_key
        headers["x-client-request-id"] = cache_key
    return headers


def codex_catalog_url(provider):
    base = (provider.get("base_url") or "").rstrip("/")
    if base.endswith("/responses"):
        base = base[: -len("/responses")]
    if not base.endswith("/codex"):
        base = base + "/codex"
    return f"{base}/models?client_version={CODEX_CLIENT_VERSION}"


def fetch_codex_catalog(url, token, account, provider):
    headers = merged_headers(
        {
            "Authorization": f"Bearer {token}",
            "chatgpt-account-id": account,
            "originator": "codex_cli_rs",
            "Accept": "application/json",
            "User-Agent": f"yak/{VERSION}",
        },
        provider.get("headers"),
    )
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        resp = urllib.request.urlopen(req, timeout=30)
    except urllib.error.HTTPError as e:
        status = e.code
        e.close()
        raise CatalogStatusError(status)
    except Exception as e:
        raise ProviderError(f"Codex model catalog unreachable: {e}")
    with resp:
        try:
            return json.loads(resp.read().decode("utf-8"))
        except Exception as e:
            raise ProviderError(f"invalid Codex model catalog: {e}")


def codex_models(provider):
    name = provider.get("name", "")
    url = codex_catalog_url(provider)
    token = access_token(name)
    value = None
    for attempt in (0, 1):
        account = account_id(token)
        if account is None:
            raise ProviderError(
                "the ChatGPT access token carries no account id — run /login"
            )
        try:
            value = fetch_codex_catalog(url, token, account, provider)
            break
        except CatalogStatusError as e:
            if e.status == 401 and attempt == 0:
                token = access_token(name, force=True)
                continue
            raise ProviderError(f"Codex model catalog returned HTTP {e.status}")
    models = value.get("models") if isinstance(value, dict) else None
    if not isinstance(models, list):
        raise ProviderError("Codex catalog missing models array")
    visible = []
    metadata = {}
    for model in models:
        if not isinstance(model, dict):
            raise ProviderError("Codex model missing visibility")
        visibility = model.get("visibility")
        if not isinstance(visibility, str):
            raise ProviderError("Codex model missing visibility")
        slug = model.get("slug")
        if not isinstance(slug, str) or not slug:
            raise ProviderError("Codex model missing slug")
        window = extract_context_window(model)
        if window is not None:
            metadata[slug] = {"context_window": window}
        levels = model.get("supported_reasoning_levels")
        if isinstance(levels, list):
            efforts = [level.get("effort") for level in levels if isinstance(level, dict) and isinstance(level.get("effort"), str)]
            metadata.setdefault(slug, {})["thinking_levels"] = efforts
        if visibility == "list":
            priority = model.get("priority")
            if not isinstance(priority, int) or isinstance(priority, bool):
                priority = 2**63 - 1
            visible.append((priority, slug))
    visible.sort(key=lambda item: (item[0], item[1]))
    entries = []
    seen = set()
    for _, slug in visible:
        if slug in seen:
            continue
        seen.add(slug)
        entry = {"id": slug}
        window = (metadata.get(slug) or {}).get("context_window")
        if window is not None:
            entry["context_window"] = window
        entries.append(entry)
    save_model_metadata("codex", metadata)
    return {"url": url, "models": entries}


def codex_prepare(provider, cache_key, stale=False):
    name = provider.get("name", "")
    headers = codex_headers(name, cache_key, stale=stale)
    base = (provider.get("base_url") or "").rstrip("/")
    if base.endswith("/responses"):
        url = base
    elif base.endswith("/codex"):
        url = f"{base}/responses"
    else:
        url = f"{base}/codex/responses"
    return {"url": url, "headers": headers, "force_stream": True}


def provider_model_info(provider):
    kind = provider.get("kind")
    if kind != "codex":
        raise ProviderError(f"unsupported provider kind '{kind}'")
    model_id = provider.get("model_id") or ""
    result = {"context_window": metadata_window("codex", model_id)}
    entry = (load_metadata_cache().get("codex") or {}).get(model_id) or {}
    if isinstance(entry.get("thinking_levels"), list):
        result["thinking_levels"] = entry["thinking_levels"]
    return result


# --- OAuth login flow ------------------------------------------------------


def redirect_uri(port):
    return f"http://127.0.0.1:{port}/auth/callback"


def pkce():
    verifier = b64url(secrets.token_bytes(64))
    challenge = b64url(hashlib.sha256(verifier.encode("ascii")).digest())
    return verifier, challenge


def start_login_request(redirect):
    verifier, challenge = pkce()
    state = b64url(secrets.token_bytes(32))
    url = (
        f"{AUTHORIZE_URL}?response_type=code&client_id={CLIENT_ID}"
        f"&redirect_uri={redirect}&scope={SCOPE}"
        f"&code_challenge={challenge}&code_challenge_method=S256&state={state}"
        f"&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=yak"
    )
    url = url.replace(" ", "%20")
    return url, verifier, state


def exchange_code(code, verifier, redirect):
    try:
        value = token_post(
            {
                "grant_type": "authorization_code",
                "client_id": CLIENT_ID,
                "code": code,
                "code_verifier": verifier,
                "redirect_uri": redirect,
            }
        )
        return token_from_response(value)
    except ProviderError as e:
        raise ProviderError(f"login exchange failed: {e} — run /login")


def parse_callback(entry, callback_url):
    parts = urllib.parse.urlsplit(callback_url)
    if not parts.query:
        raise ProviderError("the callback must be a URL with a query string")
    query = urllib.parse.parse_qs(parts.query, keep_blank_values=True)
    if "error" in query:
        error = query["error"][0]
        description = (query.get("error_description") or [None])[0]
        message = f"authorization failed: {error}"
        if description:
            message += f" ({description})"
        raise ProviderError(message)
    state = (query.get("state") or [None])[0]
    if state != entry["state"]:
        raise ProviderError("state mismatch — not your login callback")
    code = (query.get("code") or [None])[0]
    if not code:
        raise ProviderError("callback carried no authorization code")
    return code


def complete_login(entry, callback_url):
    code = parse_callback(entry, callback_url)
    return exchange_code(code, entry["verifier"], entry["redirect_uri"])


def callback_state(path):
    query = urllib.parse.parse_qs(
        urllib.parse.urlsplit(path).query, keep_blank_values=True
    )
    return (query.get("state") or [None])[0]


class CallbackServer:
    def __init__(self):
        self.stop = threading.Event()
        listener = None
        try:
            listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", 1455))
        except OSError:
            if listener is not None:
                listener.close()
            try:
                listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                listener.bind(("127.0.0.1", 0))
            except OSError as inner:
                if listener is not None:
                    listener.close()
                raise ProviderError(
                    f"cannot bind a loopback port for the login callback ({inner})"
                )
        listener.listen(5)
        listener.settimeout(0.05)
        self.listener = listener
        self.port = listener.getsockname()[1]
        self.thread = None

    def start(self, entry, handler):
        self.thread = threading.Thread(
            target=self._serve, args=(entry, handler), daemon=True
        )
        self.thread.start()

    def _serve(self, entry, handler):
        try:
            while not self.stop.is_set():
                if time.monotonic() >= entry["deadline"]:
                    expire_entry(entry)
                    return
                try:
                    conn, _ = self.listener.accept()
                except socket.timeout:
                    continue
                except OSError:
                    return
                try:
                    conn.settimeout(2.0)
                    data = b""
                    while b"\r\n" not in data and len(data) < 8192:
                        chunk = conn.recv(1024)
                        if not chunk:
                            break
                        data += chunk
                    request_line = data.split(b"\r\n", 1)[0].decode(
                        "utf-8", errors="replace"
                    )
                    parts = request_line.split()
                    path = parts[1] if len(parts) > 1 else ""
                    if not path.startswith("/auth/callback"):
                        send_page(conn, 404, "Not found", "No callback here.")
                        continue
                    # a probe or a stale link from an earlier login is not
                    # this login's answer: refuse it and keep waiting
                    if callback_state(path) != entry["state"]:
                        send_page(
                            conn,
                            400,
                            "Not your login callback",
                            "This link does not belong to the pending sign-in; "
                            "the sign-in is still waiting for its browser redirect.",
                        )
                        continue
                    url = f"http://127.0.0.1:{self.port}{path}"
                    ok, title, message = handler(entry, url)
                    send_page(conn, 200 if ok else 400, title, message)
                    return
                finally:
                    try:
                        conn.close()
                    except OSError:
                        pass
        finally:
            self.close()

    def close(self):
        self.stop.set()
        try:
            self.listener.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self.listener.close()
        except OSError:
            pass
        thread = self.thread
        if thread is not None and thread is not threading.current_thread():
            thread.join(timeout=0.5)


def send_page(conn, status, title, message):
    reason = {200: "OK", 400: "Bad Request", 404: "Not Found"}.get(status, "OK")
    body = (
        "<html><body style=\"font-family: sans-serif; text-align: center; padding-top: 3em\">"
        f"<h2>{html.escape(title)}</h2><p>{html.escape(message)}</p></body></html>\n"
    ).encode("utf-8")
    headers = (
        f"HTTP/1.1 {status} {reason}\r\n"
        "Content-Type: text/html; charset=utf-8\r\n"
        f"Content-Length: {len(body)}\r\n"
        "Connection: close\r\n\r\n"
    ).encode("ascii")
    try:
        conn.sendall(headers + body)
    except OSError:
        pass


def expire_entry(entry):
    global PENDING_LOGIN
    with LOGIN_LOCK:
        if PENDING_LOGIN is entry:
            PENDING_LOGIN = None
        if not entry.get("completed"):
            entry["cancelled"] = True
    entry["server"].close()


def cancel_pending_login():
    global PENDING_LOGIN
    with LOGIN_LOCK:
        entry = PENDING_LOGIN
        PENDING_LOGIN = None
        if entry is not None:
            entry["cancelled"] = True
    if entry is not None:
        entry["server"].close()
    return entry is not None


def finish_entry(entry, callback_url):
    global PENDING_LOGIN
    expired = False
    with LOGIN_LOCK:
        if entry.get("completed") or entry.get("cancelled"):
            raise ProviderError("login is no longer pending — run /login")
        if time.monotonic() >= entry["deadline"]:
            entry["cancelled"] = True
            expired = True
        else:
            entry["completed"] = True
        if PENDING_LOGIN is entry:
            PENDING_LOGIN = None
    if expired:
        entry["server"].close()
        raise ProviderError("the pending ChatGPT login expired — run /login")
    try:
        token = complete_login(entry, callback_url)
        ensure_provider_config(entry["name"])
        write_token(entry["name"], token)
        return True
    finally:
        entry["server"].close()


def handle_browser_callback(entry, callback_url):
    try:
        finish_entry(entry, callback_url)
        return (
            True,
            "Sign-in complete.",
            "You can close this tab and go back to the terminal.",
        )
    except Exception as e:
        return False, "Sign-in failed.", str(e)


def start_login():
    server = CallbackServer()
    redirect = redirect_uri(server.port)
    url, verifier, state = start_login_request(redirect)
    entry = {
        "name": PROVIDER_NAME,
        "server": server,
        "verifier": verifier,
        "state": state,
        "redirect_uri": redirect,
        "deadline": time.monotonic() + LOGIN_TTL_SECS,
    }
    global PENDING_LOGIN
    old = None
    with LOGIN_LOCK:
        old = PENDING_LOGIN
        if old is not None:
            old["cancelled"] = True
        PENDING_LOGIN = entry
    if old is not None:
        old["server"].close()
    server.start(entry, handle_browser_callback)
    return entry, url


def finish_pending(callback_url):
    entry = None
    with LOGIN_LOCK:
        entry = PENDING_LOGIN
    if entry is None:
        raise ProviderError("no pending ChatGPT login — run /login")
    if time.monotonic() >= entry["deadline"]:
        expire_entry(entry)
        raise ProviderError("the pending ChatGPT login expired — run /login")
    finish_entry(entry, callback_url)
    return entry


def pending_login_entry():
    with LOGIN_LOCK:
        return PENDING_LOGIN


def open_browser(url):
    try:
        webbrowser.open(url)
    except Exception:
        pass


def login_command(args):
    args = args.strip()
    if args:
        finish_pending(args)
        return (
            f"ChatGPT sign-in complete — credentials saved to {auth_path()}, "
            f"providers.{PROVIDER_NAME} is ready.\nThen run /model to pick a model."
        )
    entry, url = start_login()
    open_browser(url)
    return (
        f"Open this URL in a browser to sign in to ChatGPT:\n{url}\n\n"
        "If the browser cannot reach this machine, paste the redirect URL back:\n"
        "  /login <redirect URL>\n"
        f"(callback: {entry['redirect_uri']})\n\n"
        "After the browser sign-in completes, then run /model to pick a model."
    )


def logout_command():
    # a sign-in still waiting for its browser would otherwise write a fresh
    # token right after this removal
    pending = cancel_pending_login()
    removed_auth = remove_token(PROVIDER_NAME)
    info = remove_provider_config(PROVIDER_NAME)
    lines = []
    if pending:
        lines.append("cancelled the pending sign-in")
    if removed_auth:
        lines.append(f"removed auth.json entry '{PROVIDER_NAME}'")
    else:
        lines.append(f"auth.json entry '{PROVIDER_NAME}' was not present")
    if info["removed_provider"]:
        lines.append(f"removed config.json providers.{PROVIDER_NAME} (kind codex)")
    elif info["other_kind"] is not None:
        lines.append(
            f"left config.json providers.{PROVIDER_NAME} untouched "
            f"(kind '{info['other_kind']}')"
        )
    else:
        lines.append(f"config.json providers.{PROVIDER_NAME} was not present")
    if info["removed_default"]:
        if info["removed_thinking"]:
            lines.append(
                f"cleared config.json models.default and models.thinking "
                f"(default pointed at {PROVIDER_NAME}/)"
            )
        else:
            lines.append(
                f"cleared config.json models.default "
                f"(default pointed at {PROVIDER_NAME}/)"
            )
    else:
        lines.append(
            f"config.json models.default did not point at {PROVIDER_NAME}/"
        )
    lines.append(
        "An active session keeps its model until /model switches."
    )
    return "\n".join(lines)


# --- Protocol --------------------------------------------------------------


def handle_provider(data):
    rid = data.get("id")
    action = data.get("action")
    params = data.get("params") or {}
    try:
        if action == "model_info":
            return reply(rid, provider_model_info(params.get("provider") or {}))
        if action == "prepare":
            provider = params.get("provider") or {}
            if provider.get("kind") != "codex":
                raise ProviderError(
                    f"provider kind '{provider.get('kind')}' does not use the responses wire"
                )
            return reply(
                rid,
                codex_prepare(
                    provider,
                    params.get("cache_key"),
                    stale=bool(params.get("stale")),
                ),
            )
        if action == "models":
            provider = params.get("provider") or {}
            kind = provider.get("kind")
            if kind == "codex":
                return reply(rid, codex_models(provider))
            raise ProviderError(f"unsupported provider kind '{kind}'")
        raise ProviderError(f"unknown provider action '{action}'")
    except ProviderError as e:
        fail(rid, e)
    except Exception as e:
        fail(rid, e)


def handle_command(req):
    rid = req.get("id")
    name = req.get("name")
    args = req.get("args") or ""
    try:
        if name == "login":
            return reply(rid, login_command(args))
        if name == "logout":
            return reply(rid, logout_command())
        raise ProviderError(f"unknown command '{name}'")
    except ProviderError as e:
        fail(rid, e)
    except Exception as e:
        fail(rid, e)


def handle_message(req):
    global VERSION, USER_DIR
    kind = req.get("type")
    if kind == "initialize":
        VERSION = (req.get("params") or {}).get("version", "0")
        USER_DIR = (req.get("params") or {}).get("user_dir") or os.path.expanduser(
            "~/.yak"
        )
        reply(
            req.get("id"),
            {
                "providers": [
                    {
                        "kind": "codex",
                        "wire": "responses",
                        "options": {
                            "force_stream": "true",
                            "strict_null_tools": "true",
                            "disable_mid_convo_effort": "true",
                            "auto_prompt_cache_key": "true",
                        },
                    }
                ],
                "commands": ["login", "logout"],
            },
        )
    elif kind == "provider":
        handle_provider(req)
    elif kind == "run_command":
        handle_command(req)
    elif kind == "shutdown":
        cancel_pending_login()
        return False
    return True


def main():
    global VERSION, USER_DIR
    # the host speaks UTF-8 on all three pipes; a Windows pipe would otherwise
    # default to the console codepage and choke on the first "—" or "≥"
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        if not handle_message(req):
            break


if __name__ == "__main__":
    main()
