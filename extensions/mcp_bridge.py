#!/usr/bin/env python3
"""mcp-bridge — Model Context Protocol servers as yak tools (resident extension).

The host speaks its own newline-delimited protocol; MCP servers speak
JSON-RPC 2.0 over stdio or streamable HTTP. This extension sits between
them and translates, so an MCP server needs no host-side support: it is
started once, its tools/list is forwarded as the extension's own tool
list (each exposed as `<server>__<tool>`, the MCP convention), and every
call_tool is forwarded to the matching server's tools/call with the text
content pieces joined, and any image block saved under the host's `tmp/`
and attached to the result as vision input.

Configuration lives in the plugin home `mcp_bridge/config.json` beside
this file (a pre-layout `config.json` directly next to it is still read,
with a warning in the log), a flat map of server entries — the usual
`{"mcpServers": {...}}` wrapper is unwrapped when present:

    {
      "fetch":  {"command": "uvx", "args": ["mcp-server-fetch"]},
      "memory": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-memory"],
                 "env": {"MEMORY_FILE": "/tmp/mem.json"}},
      "cloudflare": {"type": "streamable-http",
                     "url": "https://mcp.cloudflare.com/mcp",
                     "headers": {"Authorization": "Bearer ${CLOUDFLARE_MCP_TOKEN}"}}
    }

`command` picks the stdio transport, `url` the streamable-HTTP one.
Relative `command` values resolve on PATH; `env` rides along with (not
replacing) the inherited environment, and `headers` adds to the HTTP
request's own. `${VAR}` in any string value expands from the environment;
a variable that is not set is an error, not a silently empty value. A
server that fails to start or to finish its initialize handshake is
skipped with a dim warning on stderr — the bridge and the remaining
servers stay up.

Startup is lazy: a server's tool listing is cached in `mcp_bridge/cache.json`
(beside this file in the legacy layout), keyed by a hash of its effective
entry (including `${VAR}` expansions),
and a warm cache mounts the tools instantly without spawning the server —
the child starts on its first tools/call instead, so a cold host start
touches no MCP child. An entry whose hash misses (first run, or a changed
config/environment) starts right away as before, and a lazily started
server refreshes its cached listing whenever it has drifted from a fresh
tools/list. Cache writes merge under a process lock with a unique 0600
temp file, so concurrent windows preserve each other's entries.

Honest limits, by design:
  - HTTP means the streamable-HTTP transport: one POST per JSON-RPC
    message, the reply either a JSON body or an SSE stream carrying it,
    and the server's `Mcp-Session-Id` echoed on every later request. A
    server that answers a request with 202 and expects the client to
    listen on a separate GET stream is not bridged, nor is the older
    two-endpoint SSE transport. Auth is a static header, so an OAuth-only
    server needs a token obtained out of band (no browser flow here).
  - MCP prompts and sampling are not translated — tools are the one MCP
    surface with a clean host-side counterpart, resources aside (above).
  - A server-initiated request is answered, never dropped: an unanswered
    one would hang the tool call. `ping` and `roots/list` get the empty
    answers a client without those surfaces gives; `elicitation/create` is
    a consent form the host cannot render (yak's prompt surface is the
    tool-approval gate), so consent is a per-entry decision — declined by
    default, with the model told why and how to change it, or accepted with
    the schema's defaults when the entry sets `"elicitation": "accept"`.
    An unknown method is a JSON-RPC `method not found`. Over HTTP the
    bridge reads only its own reply from the SSE stream, so such a request
    is logged rather than answered; local stdio servers are the ones that
    elicit.
  - MCP resources are bridged per server as two more tools, mounted only
    when the server declares the `resources` capability at its handshake:
    `<server>__resources` (the paginated `resources/list` plus the
    `resources/templates/list` uris, so a template is visible before it is
    read) and `<server>__resource` (one `resources/read`; text is passed
    through, a blob is rendered as its type and size with the bytes left on
    the server). Prompts and sampling stay untranslated.
  - Tool schemas pass through as-is (inputSchema → parameters), whatever
    JSON Schema shape the server ships; only a missing or non-object
    inputSchema becomes a no-argument tool, rather than dropping the
    server.
  - `tools` in an entry filters its tools before they mount:
    `{"only": ["search*"], "except": ["*_admin"]}` (fnmatch against the
    MCP-side name). A tool the filter dropped errors at call time like any
    unknown tool; schemas cost tokens every round, so the cut belongs at
    the mount.
  - `defer: true` in an entry replaces the server's mounted tools with two:
    `<server>__search` (ranked name+description match over the cached
    tools/list) and `<server>__call` (forwards to the named MCP tool), so
    a server shipping forty tools costs two schemas instead of forty. The
    call validates against the filtered listing and forwards exactly like
    a mounted tool; the search runs off the warm cache and starts no
    child. The two resource tools ride along: prospectively on a cold
    mount, for real once the cache knows the capability. The tool list
    still refreshes on drift whenever a call does start the server. A
    cold deferred server — no cache yet — costs no handshake at mount
    either: the child starts on its first search or call, which fills
    the cache.
  - `tool_timeout` is not per tool: the bridge asks for none, so the
    config `extensions.tool_timeout` (120s default) bounds every call. An
    entry may override the bridge's own deadlines in seconds:
    `init_timeout` (the initialize handshake and listing round trips,
    default 10) and `call_timeout` (one tools/call or resources read,
    default 30).

Protocol: the bridge offers 2025-06-18 and accepts any version it knows
(2025-03-26, 2024-11-05); a server answering an unknown version fails its
handshake with a clear reason instead of running half-translated. The
negotiated version rides the `MCP-Protocol-Version` header on HTTP. A
stdio server whose child dies is restarted on its next call; an HTTP
server that answers 404 (the spec's session-terminated code) has its
session re-initialized on the next call too. A `notifications/
tools/list_changed` from any server re-reads its listing and refreshes
the cache. A stdio server's stderr is drained and logged, so a crash
says why. A tools/call result with `isError` passes its content through
as the tool output the server intended the model to see (the spec's own
shape), and `structuredContent` rides after the content blocks.

Calls are serialized per server but independent across servers. A host
`interrupt` flips that call's cancellation token immediately: a queued
call leaves the queue, an in-flight stdio request gets
`notifications/cancelled`, and an HTTP helper process is killed and
reaped (then the cancellation notification is posted). A tools/call is
never replayed automatically after a dead child, expired session or
timeout — it may already have run, so the error says so and a later
distinct call performs the recovery. Listing and resource reads may be
retried.

Deadlines: initialize a server waits the entry's `init_timeout` (10s); a
tools/call waits its `call_timeout` (30s) and then errors the call,
sending `notifications/cancelled` for the id (a stdio server may ignore
it — the id has left the pending map either way, so a late reply is
dropped as unknown). HTTP requests run in a finite stdlib helper process
so DNS, TLS, proxy and SSE waits are all bounded by that kill, not by a
socket idle timeout.
"""

import time

PROCESS_STARTED = time.monotonic()

import contextlib
import base64
import fnmatch
import hashlib
import http.client
import json
import math
import os
import queue
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import urllib.error
import urllib.parse
import urllib.request

try:
    import fcntl
except ImportError:  # windows
    fcntl = None
try:
    import msvcrt
except ImportError:  # posix
    msvcrt = None

INIT_TIMEOUT = 10.0     # seconds: a server's initialize handshake
CALL_TIMEOUT = 30.0     # seconds: one tools/call round
# Shared cold-start cancellation budget, read from the plugin sidecar's
# `startup_budget` (or YAK_MCP_STARTUP_BUDGET for an override). It bounds the
# whole concurrent mount-time handshake phase so the bridge can answer the
# host's initialize before the host's sidecar `initialize_timeout_secs`; it does
# not replace each server's own `init_timeout` on individual requests.
STARTUP_BUDGET_ENV = "YAK_MCP_STARTUP_BUDGET"
STARTUP_BUDGET_FIELD = "startup_budget"
HOST_INITIALIZE_FIELD = "initialize_timeout_secs"
HOST_INITIALIZE_DEFAULT = 10.0
STARTUP_CLEANUP_GRACE = 2.5
STARTUP_STOP_TIMEOUT = 1.5
HOST_REPLY_SAFETY = 2.0
CONFIG_NAME = "config.json"
CACHE_NAME = "cache.json"
RESOURCE_BYTES = 48000   # one rendered resource read: text cut to this size
TOOL_RESULT_BYTES = 48000  # bounded tool-result text before spilling the full text
SEARCH_BUDGET_BYTES = 32 * 1024
SEARCH_DEFAULT_LIMIT = 8
SEARCH_MAX_LIMIT = 25
# Images a tool result may carry, and the byte cap on each: the same shape
# the host enforces, checked here first so the model reads why a picture is
# missing instead of the whole call failing.
MAX_ATTACHMENTS = 4
MAX_ATTACHMENT_BYTES = 8 * 1024 * 1024
ATTACHMENT_EXTS = {"image/png": ".png", "image/jpeg": ".jpg",
                   "image/webp": ".webp", "image/gif": ".gif"}
# The host's user dir, learned from the initialize params; a direct run falls
# back to the environment the host itself honors.
USER_DIR = None
PROTOCOL_VERSION = "2025-06-18"
# versions the bridge knows how to speak; anything else fails the
# handshake instead of running half-translated
SUPPORTED_VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")
PROTOCOL_VERSION_HEADER = "MCP-Protocol-Version"
HTTP_HELPER_FLAG = "--http-request"
# A tools/call must never be replayed automatically: a dead child, an
# expired HTTP session or a timeout does not prove the server did not run
# it. Listing and resource reads are safe to repeat.
SAFE_RETRY_METHODS = frozenset({
    "tools/list", "resources/list", "resources/templates/list",
    "resources/read",
})
# CDN firewalls (Cloudflare's own, error 1010) drop the python-urllib
# default user agent, so every request carries a real one.
USER_AGENT = "yak-mcp-bridge/1 (https://github.com/imjiaoyuan/yak)"


def log(msg):
    """Diagnostics ride stderr; the host dims it into the tool log."""
    sys.stderr.write(f"mcp-bridge: {msg}\n")
    sys.stderr.flush()


def expand_env(value):
    """`${VAR}` in a config string resolves from the environment. An unset
    variable raises: a missing token must not become an empty header."""
    def sub(m):
        name = m.group(1)
        if name not in os.environ:
            raise RuntimeError(f"${{{name}}} is not set in the environment")
        return os.environ[name]
    return re.sub(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}", sub, value)


class _RequestCancelled(Exception):
    """The host abandoned the call; no reply is sent for it."""


class _RequestTimeout(Exception):
    """The wall clock reached the call deadline."""


class CancelToken:
    """Per host call cancellation; the HTTP helper subprocess is killed by
    its call worker, while a stdio request polls this event between waits."""

    def __init__(self):
        self.event = threading.Event()
        self.reason = None

    def cancel(self, reason):
        if self.event.is_set():
            return
        self.reason = reason
        self.event.set()

    def is_set(self):
        return self.event.is_set()


class StdioTransport:
    """One MCP server child: a locked request pipe and a reader thread
    that routes replies by JSON-RPC id to the waiting caller."""

    def __init__(self, name, spec):
        self.name = name
        self.spec = spec
        self.owner = None         # the Server this child answers for
        self.proc = None
        self.wlock = threading.Lock()
        self.next_id = 0
        self.pending = {}          # jsonrpc id -> (Event, reply-slot)
        self.plock = threading.Lock()
        self.list_changed = False  # a notifications/tools/list_changed arrived
        self.saw_eof = False       # the child's stdout closed: no reply is
                                   # ever coming, whatever poll() still claims

    # lifecycle

    def open(self):
        cmd = expand_env(str(self.spec["command"]))
        argv = [cmd] + [expand_env(str(a)) for a in (self.spec.get("args") or [])]
        env = dict(os.environ)
        for k, v in (self.spec.get("env") or {}).items():
            env[str(k)] = expand_env(str(v))
        try:
            self.proc = subprocess.Popen(
                argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, env=env)
        except FileNotFoundError:
            raise RuntimeError(f"'{cmd}' not found")
        except OSError as e:
            raise RuntimeError(f"spawn failed: {e}")
        log(f"{self.name}: spawned pid {self.proc.pid}")
        threading.Thread(target=self._read_loop, daemon=True).start()
        threading.Thread(target=self._drain_stderr, daemon=True).start()

    def is_dead(self):
        """Whether the child has exited: the caller restarts the server
        on its next call instead of failing forever. A closed stdout means
        gone for good — on windows poll() can still say alive for a while
        after the pipe EOF arrives, so the flag, not the exit code, is
        what counts."""
        return self.saw_eof or self.proc is None or self.proc.poll() is not None

    def take_list_changed(self):
        """Consume a pending tools-changed announcement."""
        if not self.list_changed:
            return False
        self.list_changed = False
        return True

    def _drain_stderr(self):
        """Server stderr into the log: a crashing server gets to say why
        instead of vanishing into /dev/null."""
        for raw in self.proc.stderr:
            line = raw.decode("utf-8", "replace").strip()
            if line:
                log(f"{self.name} [server] {line[:500]}")

    def close(self, timeout=2.0):
        if self.proc and self.proc.poll() is None:
            try:
                self.proc.stdin.close()
            except OSError:
                pass
            try:
                self.proc.wait(timeout=max(0.0, min(2.0, timeout)))
            except subprocess.TimeoutExpired:
                self.proc.kill()
        self._fail_pending()

    def _fail_pending(self):
        """Release everyone still waiting: stdout closed or the child is
        gone, so no reply is ever coming."""
        with self.plock:
            waiters = list(self.pending.values())
            self.pending.clear()
        for _, slot, ready in waiters:
            slot.append(None)
            ready.set()

    # jsonrpc plumbing

    def _read_loop(self):
        for raw in self.proc.stdout:
            try:
                msg = json.loads(raw)
            except (json.JSONDecodeError, UnicodeDecodeError):
                continue
            rid = msg.get("id")
            if rid is None:            # a notification from the server
                if msg.get("method") == "notifications/tools/list_changed":
                    self.list_changed = True
                continue
            if msg.get("method") is not None:
                # a request the server sent us (elicitation, roots, ping):
                # unanswered, the server waits for a reply that never comes
                if self.owner is None:
                    log(f"{self.name}: server request '{msg.get('method')}' "
                        "has no owning server; ignored")
                else:
                    self.owner.answer_server_request(msg)
                continue
            with self.plock:
                waiter = self.pending.pop(rid, None)
            if waiter:
                waiter[1].append(msg.get("result") if "result" in msg
                                 else {"__error__": msg.get("error")})
                waiter[2].set()
        # stdout closed: fail everything still waiting
        self.saw_eof = True
        log(f"{self.name}: child stdout closed, exit={self.proc.poll()}")
        self._fail_pending()

    def _cancel_request(self, rid, reason):
        self.notify("notifications/cancelled",
                    {"requestId": rid, "reason": reason})

    def request(self, method, params, timeout, cancel=None):
        """One JSON-RPC round. Returns the result object, or None on
        failure — `last_error_kind` says which: "dead" (the child is gone
        or the round was cut by its death), "timeout", "cancelled", or
        "error" (the server answered with a JSON-RPC error)."""
        self.last_error_kind = "dead"
        if cancel is not None and cancel.is_set():
            self.last_error_kind = "cancelled"
            return None
        if not self.proc or self.proc.poll() is not None:
            return None
        self.next_id += 1
        rid = self.next_id
        ready = threading.Event()
        slot = []
        with self.plock:
            self.pending[rid] = (rid, slot, ready)
        frame = {"jsonrpc": "2.0", "id": rid, "method": method,
                 "params": params}
        try:
            with self.wlock:
                self.proc.stdin.write((json.dumps(frame) + "\n").encode())
                self.proc.stdin.flush()
        except (BrokenPipeError, OSError):
            with self.plock:
                self.pending.pop(rid, None)
            return None
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                self.last_error_kind = "timeout"
                with self.plock:
                    waiter = self.pending.pop(rid, None)
                if waiter is not None:
                    self._cancel_request(rid, "timeout")
                return None
            if ready.wait(min(0.05, remaining)):
                break
            if cancel is not None and cancel.is_set():
                self.last_error_kind = "cancelled"
                with self.plock:
                    waiter = self.pending.pop(rid, None)
                if waiter is not None:
                    self._cancel_request(rid, "cancelled")
                return None
        if cancel is not None and cancel.is_set():
            self.last_error_kind = "cancelled"
            self._cancel_request(rid, "cancelled")
            return None
        result = slot[0] if slot else None
        if result is None:
            self.last_error_kind = "dead"   # pending failed by the child's death
        if isinstance(result, dict) and "__error__" in result:
            self.last_error_kind = "error"
            log(f"{self.name}: {method} error: {result['__error__']}")
            return None
        return result

    def write_frame(self, frame):
        """Write one raw JSON-RPC frame: the reply path for a request the
        server sent us (it carries no params and no timeout of its own)."""
        try:
            with self.wlock:
                self.proc.stdin.write((json.dumps(frame) + "\n").encode())
                self.proc.stdin.flush()
        except (BrokenPipeError, OSError):
            pass

    def notify(self, method, params, timeout=None, cancel=None):
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        try:
            with self.wlock:
                self.proc.stdin.write((json.dumps(frame) + "\n").encode())
                self.proc.stdin.flush()
        except (BrokenPipeError, OSError):
            pass


def _http_helper_timeout(exc):
    reason = getattr(exc, "reason", None)
    return isinstance(exc, (TimeoutError, socket.timeout)) or isinstance(
        reason, (TimeoutError, socket.timeout))


def _run_http_helper(payload, timeout, cancel=None):
    """Run one HTTP request in a finite child process.

    urllib keeps proxy/redirect/TLS behavior, but a DNS stall or a
    trickling body must not leave a worker thread behind. The child is
    killed and reaped at the deadline or on host cancellation; its stdout
    is one bounded JSON object."""
    script = os.path.abspath(__file__)
    extra = {}
    if os.name == "nt":
        extra["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    try:
        proc = subprocess.Popen(
            [sys.executable, script, HTTP_HELPER_FLAG],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, **extra)
    except OSError as e:
        raise RuntimeError(f"cannot start HTTP helper: {e}") from None
    data = json.dumps(payload).encode()
    deadline = time.monotonic() + timeout
    started = False
    try:
        while True:
            if cancel is not None and cancel.is_set():
                raise _RequestCancelled()
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise _RequestTimeout()
            try:
                if not started:
                    out, err = proc.communicate(input=data,
                                                timeout=min(0.1, remaining))
                    started = True
                else:
                    out, err = proc.communicate(timeout=min(0.1, remaining))
                break
            except subprocess.TimeoutExpired:
                started = True
                continue
        if not out.strip():
            detail = err.decode("utf-8", "replace").strip()
            raise RuntimeError(f"HTTP helper exited without a reply"
                               + (f": {detail[-500:]}" if detail else ""))
        try:
            return json.loads(out)
        except json.JSONDecodeError as e:
            raise RuntimeError(f"HTTP helper returned invalid JSON: {e}") from None
    finally:
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass


def _http_child():
    """The helper side of `_run_http_helper`: one request, one JSON reply."""
    try:
        payload = json.loads(sys.stdin.read() or "{}")
    except json.JSONDecodeError as e:
        sys.stdout.write(json.dumps({"error": f"bad helper input: {e}"}) + "\n")
        sys.stdout.flush()
        return
    out = {}
    try:
        if payload.get("op") == "delete":
            req = urllib.request.Request(
                payload["url"], method="DELETE",
                headers={**payload.get("headers", {}),
                         "Mcp-Session-Id": payload.get("session_id", ""),
                         "User-Agent": USER_AGENT})
            urllib.request.urlopen(req, timeout=float(payload.get("timeout") or 5)).close()
            out = {"ok": True}
        else:
            headers = dict(payload.get("headers") or {})
            headers["Content-Type"] = "application/json"
            headers["Accept"] = "application/json, text/event-stream"
            headers["User-Agent"] = USER_AGENT
            headers[PROTOCOL_VERSION_HEADER] = payload.get("protocol_version", PROTOCOL_VERSION)
            if payload.get("session_id"):
                headers["Mcp-Session-Id"] = payload["session_id"]
            frame = payload.get("frame") or {}
            req = urllib.request.Request(
                payload["url"], data=json.dumps(frame).encode(),
                headers=headers, method="POST")
            with urllib.request.urlopen(req, timeout=float(payload.get("timeout") or 10)) as r:
                sid = r.headers.get("Mcp-Session-Id")
                if not payload.get("expect_reply"):
                    out = {"session_id": sid}
                else:
                    ctype = (r.headers.get("Content-Type") or "").split(";")[0].strip().lower()
                    if ctype == "text/event-stream":
                        reply, list_changed = _http_child_sse(r, frame.get("id"))
                        if reply is None:
                            out = {"transport": True, "session_id": sid,
                                   "error": "SSE ended without a reply"}
                        else:
                            out = {"reply": reply, "session_id": sid,
                                   "list_changed": list_changed}
                    else:
                        body = r.read(8 * 1024 * 1024)
                        out = {"reply": json.loads(body) if body.strip() else None,
                               "session_id": sid}
    except urllib.error.HTTPError as e:
        out = {"expired": e.code == 404,
               "error": f"HTTP {e.code} {e.reason}"}
    except (urllib.error.URLError, TimeoutError, socket.timeout, OSError,
            http.client.HTTPException) as e:
        out = {"timeout": _http_helper_timeout(e), "transport": True,
               "error": str(e)}
    except (json.JSONDecodeError, UnicodeDecodeError) as e:
        # A body that does not decode is a lost/truncated reply, not a
        # JSON-RPC error: the tools/call may have run.
        out = {"transport": True, "error": f"malformed reply: {e}"}
    except Exception as e:
        out = {"transport": True, "error": f"{type(e).__name__}: {e}"}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()


def _http_child_sse(stream, rid):
    """The SSE parser, run inside the finite helper process."""
    data = []
    list_changed = False
    for line in stream:
        line = line.decode("utf-8", "replace").rstrip("\r\n")
        if not line:
            if data:
                try:
                    msg = json.loads("\n".join(data))
                except json.JSONDecodeError:
                    msg = None
                data = []
                if isinstance(msg, dict):
                    if msg.get("id") == rid:
                        return msg, list_changed
                    if msg.get("method") == "notifications/tools/list_changed":
                        list_changed = True
            continue
        if line.startswith("data:"):
            data.append(line[5:].lstrip())
    return None, list_changed


class HttpTransport:
    """MCP over streamable HTTP: one POST per JSON-RPC message, the reply
    either a JSON body or an SSE stream carrying it. The `Mcp-Session-Id`
    a server hands out at initialize rides every later request."""

    def __init__(self, name, spec):
        self.name = name
        self.spec = spec
        self.url = ""
        self.headers = {}
        self.session_id = None
        self.expired = False       # a 404 said the session has ended
        self.list_changed = False
        self.protocol_version = PROTOCOL_VERSION
        self.next_id = 0
        self.last_error_kind = "error"
        self._notify_lock = threading.Lock()
        self._notify_thread = None
        self._notify_queue = queue.Queue(maxsize=8)
        self._notify_stop = False
        self._notify_cancel = CancelToken()

    # lifecycle

    def open(self):
        self.url = expand_env(str(self.spec["url"]))
        if not self.url.startswith(("http://", "https://")):
            raise RuntimeError(f"'{self.url}' is not an http(s) url")
        for k, v in (self.spec.get("headers") or {}).items():
            self.headers[str(k)] = expand_env(str(v))

    def _notifier_loop(self):
        while True:
            item = self._notify_queue.get()
            if item is None:
                return
            payload, timeout = item
            try:
                self._take_session(_run_http_helper(
                    payload, timeout, self._notify_cancel))
            except (_RequestCancelled, _RequestTimeout, RuntimeError, OSError):
                pass

    def _schedule_notify(self, payload, timeout=2.0):
        """Best-effort cancellation delivery on one bounded background
        thread, so the same server's next call is not blocked by it."""
        with self._notify_lock:
            if self._notify_stop:
                return
            if self._notify_thread is None:
                self._notify_thread = threading.Thread(
                    target=self._notifier_loop, name=f"mcp-notify-{self.name}",
                    daemon=True)
                self._notify_thread.start()
        item = (payload, timeout)
        try:
            self._notify_queue.put_nowait(item)
        except queue.Full:
            try:
                self._notify_queue.get_nowait()
            except queue.Empty:
                pass
            try:
                self._notify_queue.put_nowait(item)
            except queue.Full:
                pass

    def close(self, timeout=5.0):
        """DELETE ends the session, as the spec asks; a server that does
        not implement it is not an error worth surfacing."""
        deadline = time.monotonic() + max(0.0, timeout)
        self._notify_cancel.cancel("shutdown")
        with self._notify_lock:
            self._notify_stop = True
            notifier = self._notify_thread
            while True:
                try:
                    self._notify_queue.get_nowait()
                except queue.Empty:
                    break
            try:
                self._notify_queue.put_nowait(None)
            except queue.Full:
                pass
        if notifier is not None:
            notifier.join(timeout=max(0.0, min(0.5, deadline - time.monotonic())))
        # A 404 already terminated the server session; DELETE would only
        # add another wait before the next distinct call re-initializes.
        if self.expired or not self.session_id:
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        try:
            _run_http_helper({"op": "delete", "url": self.url,
                              "headers": dict(self.headers),
                              "session_id": self.session_id,
                              "timeout": remaining}, remaining)
        except (_RequestCancelled, _RequestTimeout, RuntimeError, OSError):
            pass

    def is_dead(self):
        """An expired session cannot carry another request: the caller
        re-initializes the server on its next call."""
        return self.expired

    def take_list_changed(self):
        """Consume a pending tools-changed announcement."""
        if not self.list_changed:
            return False
        self.list_changed = False
        return True

    # jsonrpc plumbing

    def _payload(self, op, frame, expect_reply, timeout):
        return {"op": op, "url": self.url, "headers": dict(self.headers),
                "session_id": self.session_id,
                "protocol_version": self.protocol_version,
                "frame": frame, "expect_reply": expect_reply,
                "timeout": timeout}

    def _take_session(self, reply):
        sid = reply.get("session_id")
        if sid:
            self.session_id = sid
        if reply.get("list_changed"):
            self.list_changed = True

    def _notify_cancelled(self, rid, reason, timeout):
        self._schedule_notify(self._payload(
            "post", {"jsonrpc": "2.0", "method": "notifications/cancelled",
                     "params": {"requestId": rid, "reason": reason}},
            False, 2.0), 2.0)

    def request(self, method, params, timeout, cancel=None):
        """One JSON-RPC round over HTTP. Same contract as the stdio
        transport, plus `last_error_kind`: "session_expired" (a 404 —
        the spec's session-terminated answer), "timeout", "cancelled",
        or "error"."""
        self.last_error_kind = "error"
        if cancel is not None and cancel.is_set():
            self.last_error_kind = "cancelled"
            return None
        self.next_id += 1
        rid = self.next_id
        frame = {"jsonrpc": "2.0", "id": rid, "method": method,
                 "params": params}
        try:
            data = _run_http_helper(
                self._payload("post", frame, True, timeout), timeout, cancel)
        except _RequestCancelled:
            self.last_error_kind = "cancelled"
            reason = "timeout" if (cancel is not None and
                                   cancel.reason == "timeout") else "cancelled"
            self._notify_cancelled(rid, reason, timeout)
            return None
        except _RequestTimeout:
            self.last_error_kind = "timeout"
            self._notify_cancelled(rid, "timeout", timeout)
            return None
        except (RuntimeError, OSError, json.JSONDecodeError) as e:
            if cancel is not None and cancel.is_set():
                self.last_error_kind = "cancelled"
            else:
                # The helper may have died after sending the POST, so a
                # tools/call is uncertain rather than a clean server error.
                self.last_error_kind = "dead"
            log(f"{self.name}: {method} failed: {e}")
            return None
        self._take_session(data)
        if data.get("expired"):
            self.expired = True      # the session has ended
            self.last_error_kind = "session_expired"
            log(f"{self.name}: {method} failed: HTTP 404 session expired")
            return None
        if data.get("timeout"):
            self.last_error_kind = "timeout"
            self._notify_cancelled(rid, "timeout", timeout)
            log(f"{self.name}: {method} failed: {data.get('error')}")
            return None
        if data.get("error"):
            if data.get("transport"):
                self.last_error_kind = ("timeout" if data.get("timeout")
                                        else "dead")
            log(f"{self.name}: {method} failed: {data['error']}")
            return None
        reply = data.get("reply")
        if not isinstance(reply, dict):
            # Empty/whitespace HTTP 200 body or a scalar JSON-RPC shape:
            # the request was sent, so execution is uncertain like a lost
            # SSE reply, not a clean server error.
            self.last_error_kind = "dead"
            log(f"{self.name}: {method} returned no reply")
            return None
        if "error" in reply:
            log(f"{self.name}: {method} error: {reply['error']}")
            return None
        return reply.get("result")

    def notify(self, method, params, timeout=10.0, cancel=None):
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        try:
            self._take_session(_run_http_helper(
                self._payload("post", frame, False, timeout), timeout, cancel))
        except (_RequestCancelled, _RequestTimeout, RuntimeError, OSError):
            pass


class Server:
    """One MCP server of either transport: open it, run the MCP handshake,
    then forward requests to it. The transport is picked from the entry —
    `command` spawns a child, `url` speaks HTTP."""

    def __init__(self, name, spec):
        self.name = name
        self.spec = spec
        self.key = spec_key(spec)
        self.transport = None
        self.slock = threading.Lock()
        self.call_lock = threading.Lock()   # one request at a time per server
        self.listing = None      # fresh tools/list of the latest lazy start
        self.has_resources = False   # set by the handshake, or by the cache entry
        self.init_timeout = self._deadline("init_timeout", INIT_TIMEOUT)
        self.call_timeout = self._deadline("call_timeout", CALL_TIMEOUT)
        # MCP elicitation is a consent form the host cannot render — yak's
        # prompt surface is the tool-approval gate — so consent is a per-entry
        # decision, declined by default and counted so a call can report it.
        self.elicitation = self._consent("elicitation")
        self.elicitation_declines = 0

    def _consent(self, key):
        """`"accept"` or `"decline"` for a server-initiated consent form; a
        wrong value fails loudly instead of guessing a human's answer."""
        value = self.spec.get(key, "decline")
        if value not in ("accept", "decline"):
            raise RuntimeError(
                f"server '{self.name}': {key} must be \"accept\" or \"decline\"")
        return value

    def answer_server_request(self, msg):
        """Answer a request the server sent us (stdio transport). Elicitation
        is declined unless this entry opted in; roots and ping get the empty
        answers a client without those surfaces gives; anything else is a
        JSON-RPC `method not found`, so the server fails instead of waiting
        for a reply that will never come."""
        method = msg.get("method")
        rid = msg.get("id")
        if self.transport is None or not hasattr(self.transport, "write_frame"):
            log(f"{self.name}: server request '{method}' over HTTP is not "
                "answerable from this transport; ignored")
            return
        if method == "elicitation/create":
            if self.elicitation == "accept":
                params = msg.get("params") or {}
                result = {"action": "accept",
                          "content": schema_defaults(params.get("requestedSchema"))}
            else:
                result = {"action": "decline"}
                self.elicitation_declines += 1
                log(f"{self.name}: declined an elicitation (consent form); set "
                    "\"elicitation\": \"accept\" on its config entry to answer "
                    "these automatically")
        elif method == "roots/list":
            result = {"roots": []}
        elif method == "ping":
            result = {}
        else:
            self.transport.write_frame({"jsonrpc": "2.0", "id": rid,
                                        "error": {"code": -32601,
                                                  "message": f"{method} is not "
                                                             "supported by the mcp bridge"}})
            return
        self.transport.write_frame({"jsonrpc": "2.0", "id": rid, "result": result})

    def _deadline(self, key, default):
        """A per-entry deadline override in seconds; a bad value fails
        loudly instead of silently inheriting the default."""
        value = self.spec.get(key)
        if value is None:
            return default
        return _positive_seconds(value, f"server '{self.name}': {key}")

    def _transport_request(self, method, params, timeout, cancel=None):
        """Keep the three-argument transport contract for callers (and the
        test doubles) that do not take a cancellation token."""
        if self.transport is None:
            return None
        if cancel is None:
            return self.transport.request(method, params, timeout)
        return self.transport.request(method, params, timeout, cancel)

    def _cancelled(self, cancel):
        return cancel is not None and cancel.is_set()

    def ensure(self, cancel=None):
        """Spawn and handshake a lazily mounted server on its first call,
        or revive a dead one (a crashed child, an expired HTTP session).
        True means requests can go through; a failure is logged here and
        answered as a call error by the caller."""
        if self.transport is not None and not self.transport.is_dead():
            return True
        with self.slock:
            if self.transport is not None and not self.transport.is_dead():
                return True
            if self.transport is not None:
                self.transport.close()
                self.transport = None
                self.listing = None
                log(f"server '{self.name}' down; restarting on this call")
            try:
                self.listing = self.start(cancel)
                return True
            except RuntimeError as e:
                if self._cancelled(cancel):
                    log(f"server '{self.name}' start cancelled")
                else:
                    log(f"server '{self.name}' failed to start: {e}")
                self.stop()
                # A half-open transport (for HTTP, `expired` is still false)
                # must not look alive to the next call.
                self.transport = None
                self.listing = None
                return False

    def start(self, cancel=None):
        """Connect, initialize, tools/list. Returns the tool list (may be
        empty) or raises with a reason the caller dims."""
        if self._cancelled(cancel):
            raise RuntimeError("call cancelled")
        kind = str(self.spec.get("type") or "").lower()
        has_url = self.spec.get("url") is not None
        has_cmd = self.spec.get("command") is not None
        if has_url or kind in ("http", "streamable-http", "streamable_http"):
            if not has_url:
                raise RuntimeError(f"transport '{kind}' needs a url")
            self.transport = HttpTransport(self.name, self.spec)
        elif has_cmd:
            cmd = self.spec.get("command")
            if not isinstance(cmd, str) or not cmd:
                raise RuntimeError("entry has no command")
            self.transport = StdioTransport(self.name, self.spec)
            self.transport.owner = self
        else:
            raise RuntimeError("entry needs 'command' (stdio) or 'url' (http)")
        self.transport.open()
        if self._cancelled(cancel):
            transport, self.transport = self.transport, None
            try:
                transport.close(timeout=0.5)
            except Exception:
                pass
            raise RuntimeError("call cancelled")
        params = {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "yak-mcp-bridge", "version": "1"},
        }
        result = self._transport_request("initialize", params,
                                         self.init_timeout, cancel)
        if result is None:
            if self._cancelled(cancel):
                raise RuntimeError("call cancelled")
            raise RuntimeError("initialize handshake timed out")
        if not isinstance(result, dict):
            raise RuntimeError("initialize returned no result object")
        version = result.get("protocolVersion")
        if version not in SUPPORTED_VERSIONS:
            self.transport.close()
            self.transport = None
            raise RuntimeError(
                f"server speaks protocol {version!r}; the bridge supports "
                f"{', '.join(SUPPORTED_VERSIONS)}")
        self.transport.protocol_version = version
        caps = result.get("capabilities")
        self.has_resources = isinstance(caps, dict) and isinstance(caps.get("resources"), dict)
        self.transport.notify("notifications/initialized", {},
                              self.init_timeout, cancel)
        return self.list_tools(cancel)

    def list_tools(self, cancel=None):
        """tools/list following the pagination cursor: a server with more
        tools than fit one page advertises the rest under `nextCursor`, and
        a page that stops early would silently hide them."""
        tools, cursor = [], None
        for _ in range(1000):
            params = {} if cursor is None else {"cursor": cursor}
            page = self._transport_request("tools/list", params,
                                           self.init_timeout, cancel)
            if not isinstance(page, dict) or not isinstance(page.get("tools"), list):
                if self._cancelled(cancel):
                    raise RuntimeError("call cancelled")
                raise RuntimeError("tools/list returned a malformed page")
            for tool in page["tools"]:
                if (not isinstance(tool, dict) or
                        not isinstance(tool.get("name"), str) or
                        not tool["name"]):
                    raise RuntimeError("tools/list returned a malformed tool")
            tools.extend(page["tools"])
            cursor = page.get("nextCursor")
            if cursor is not None and (not isinstance(cursor, str) or not cursor):
                raise RuntimeError("tools/list returned a malformed nextCursor")
            if not cursor:
                return tools
        raise RuntimeError(f"{self.name}: tools/list pagination did not end")

    def list_resources(self, cancel=None):
        """resources/list and resources/templates/list, each following its
        pagination cursor. A server that declares no resources capability at
        the handshake answers neither; the caller is told that instead of
        receiving an empty list that reads as "nothing here"."""
        if not getattr(self, "has_resources", False):
            raise RuntimeError(f"{self.name} declares no resources capability")
        found, templates = [], []
        for method, key, into in (("resources/list", "resources", found),
                                  ("resources/templates/list", "resourceTemplates", templates)):
            cursor = None
            for _ in range(1000):
                params = {} if cursor is None else {"cursor": cursor}
                page = self._transport_request(method, params,
                                               self.init_timeout, cancel)
                if not isinstance(page, dict) or not isinstance(page.get(key), list):
                    if self._cancelled(cancel):
                        raise RuntimeError("call cancelled")
                    raise RuntimeError(f"{self.name}: {method} returned a malformed page")
                into.extend(page[key])
                cursor = page.get("nextCursor")
                if cursor is not None and (not isinstance(cursor, str) or not cursor):
                    raise RuntimeError(f"{self.name}: {method} returned a malformed nextCursor")
                if not cursor:
                    break
            else:
                raise RuntimeError(f"{self.name}: {method} pagination did not end")
        return found, templates

    def read_resource(self, uri, cancel=None):
        """resources/read for one URI; the page shape is validated by the
        caller that renders it."""
        if not getattr(self, "has_resources", False):
            raise RuntimeError(f"{self.name} declares no resources capability")
        if not isinstance(uri, str) or not uri:
            raise RuntimeError("resource uri must be a nonempty string")
        return self.request_retrying("resources/read", {"uri": uri},
                                     self.call_timeout, cancel)

    def request(self, method, params, timeout, cancel=None):
        return self._transport_request(method, params, timeout, cancel)

    def request_retrying(self, method, params, timeout, cancel=None):
        """One request; only read-only methods are ever retried. A tools/call
        that lost its transport may already have run on the server, so it is
        answered as uncertain and left for a distinct later call (whose
        `ensure` revives the session). A child that dies inside a read-only
        revive window gets one more spawn before the call errors loudly."""
        safe = method in SAFE_RETRY_METHODS
        for attempt in range(3):
            result = self.request(method, params, timeout, cancel)
            transport = self.transport
            if result is not None or transport is None:
                return result
            kind = getattr(transport, "last_error_kind", "error")
            if kind == "cancelled":
                return result
            if not safe or kind not in ("dead", "session_expired"):
                return result
            log(f"server '{self.name}' retry {attempt + 1} of {method} gave up: "
                f"{kind}")
            if attempt == 2:
                return result
            log(f"server '{self.name}' {kind}; reviving for a retry of {method}")
            if not self.ensure(cancel):
                return None
        return None

    def poll_changed(self, cancel=None):
        """A live server that announced tools/list_changed: re-read the
        listing so the cache can catch up. Returns the fresh listing, or
        None when there was no announcement or the refresh failed."""
        if self.transport is None or self.transport.is_dead():
            return None
        if not self.transport.take_list_changed():
            return None
        try:
            return self.list_tools(cancel)
        except RuntimeError as e:
            if self._cancelled(cancel):
                return None
            log(f"{self.name}: tools/list refresh after the change failed: {e}")
            return None

    def notify(self, method, params):
        if self.transport is not None:
            self.transport.notify(method, params)

    def stop(self, timeout=2.0):
        if self.transport is not None:
            self.transport.close(timeout)


def text_of(result):
    """Flatten a tools/call result to text. Text passes through; audio stays
    behind as a typed marker; an image block is handed back for saving, since
    the host attaches images to the result as vision input; a resource_link
    or an embedded resource is rendered by uri and text so the model can
    follow up through the resource tools. structuredContent rides after the
    content blocks. Returns (text, is_error, images), where images is a list
    of (mimeType, base64 data) in content order. An isError result keeps its
    content, since the content is what the server wanted the model to see."""
    out = []
    images = []
    for block in (result or {}).get("content") or []:
        if not isinstance(block, dict):
            continue
        btype = block.get("type")
        if btype == "text":
            out.append(block.get("text", ""))
        elif btype == "resource_link":
            out.append(f"[resource_link {block.get('uri', '?')}]")
        elif btype == "resource":
            inner = block.get("resource")
            if isinstance(inner, dict) and isinstance(inner.get("text"), str):
                out.append(f"[resource {inner.get('uri', '?')}]\n{inner['text']}")
            elif isinstance(inner, dict):
                out.append(f"[resource {inner.get('uri', '?')} — blob left on the server]")
            else:
                out.append("[resource]")
        elif btype == "image":
            mime = block.get("mimeType")
            data = block.get("data")
            if isinstance(data, str) and data:
                images.append((mime if isinstance(mime, str) else "", data))
            else:
                out.append(f"[image{_mime_tag(mime)} omitted: the block carries no data]")
        elif btype == "audio":
            out.append(f"[audio{_mime_tag(block.get('mimeType'))} omitted]")
        else:
            out.append(f"[{btype or 'content'}]")
    text = "\n".join(out)
    structured = (result or {}).get("structuredContent")
    if isinstance(structured, (dict, list)):
        piece = json.dumps(structured, ensure_ascii=False)
        text = f"{text}\n[structuredContent]\n{piece}" if text else piece
    return text, bool((result or {}).get("isError")), images


def _mime_tag(mime):
    return f" {mime}" if isinstance(mime, str) and mime else ""


def schema_defaults(schema):
    """The content an auto-accepted elicitation answers with: each requested
    property's declared default, else the first enum value, else its type's
    zero value. An entry that opted into `"elicitation": "accept"` already
    made the consent decision, so a form without defaults is filled rather
    than refused."""
    props = (schema or {}).get("properties") if isinstance(schema, dict) else None
    if not isinstance(props, dict):
        return {}
    out = {}
    for key, field in props.items():
        if not isinstance(field, dict):
            continue
        if "default" in field:
            out[key] = field["default"]
        elif isinstance(field.get("enum"), list) and field["enum"]:
            out[key] = field["enum"][0]
        else:
            out[key] = {"boolean": False, "string": "", "number": 0,
                        "integer": 0, "array": [], "object": {}}.get(
                            field.get("type"), "")
    return out


def attachment_dir():
    """Where a saved image or spilled tool result goes: the host's tmp dir,
    which the thread store's paths point back into and the weekly sweep owns
    (owner 0700)."""
    root = USER_DIR or os.environ.get("YAK_USER_PATH") or os.path.join(
        os.path.expanduser("~"), ".yak")
    path = os.path.join(root, "tmp")
    os.makedirs(path, mode=0o700, exist_ok=True)
    return path


def save_images(server, images, accept=True):
    """Write image blocks under `attachment_dir()` and report what could not
    ride. Returns (paths, notes): a note is a sentence for the model, so a
    picture it cannot see is never a silent gap. `accept=False` (the call
    frame's `context.images` says the selected model takes no image input)
    keeps the bytes out of `tmp/` entirely: the provider would only replace
    them with an `image omitted` note, leaving an orphan file behind."""
    paths, notes = [], []
    if not images:
        return paths, notes
    if not accept:
        return [], [f"[image{_mime_tag(mime)} omitted: the current model does "
                     "not support images]" for mime, _data in images]
    try:
        target = attachment_dir()
    except OSError as e:
        return [], [f"[{len(images)} image(s) omitted: {target_note(e)}]"]
    for index, (mime, data) in enumerate(images):
        label = f"image {index + 1}"
        if len(paths) >= MAX_ATTACHMENTS:
            notes.append(f"[{label} and the rest omitted: a tool result carries "
                         f"at most {MAX_ATTACHMENTS} images]")
            break
        try:
            raw = base64.b64decode(data, validate=True)
        except (ValueError, TypeError):
            notes.append(f"[{label}{_mime_tag(mime)} omitted: its data is not valid base64]")
            continue
        if len(raw) > MAX_ATTACHMENT_BYTES:
            notes.append(f"[{label}{_mime_tag(mime)} omitted: {len(raw) // 1024} KiB is over "
                         f"the {MAX_ATTACHMENT_BYTES // (1024 * 1024)} MiB cap]")
            continue
        ext = ATTACHMENT_EXTS.get((mime or "").lower())
        if ext is None:
            notes.append(f"[{label}{_mime_tag(mime)} omitted: the model APIs accept "
                         "png/jpeg/webp/gif]")
            continue
        name = f"mcp-{_slug(server)}-{os.urandom(8).hex()}{ext}"
        path = os.path.join(target, name)
        try:
            # O_EXCL: a fresh name per capture, never an overwrite of a
            # screenshot an older thread still points at. O_BINARY: Windows
            # opens the descriptor in text mode otherwise, and a 0x0A byte
            # inside a PNG would come back rewritten as CRLF.
            fd = os.open(path,
                         os.O_WRONLY | os.O_CREAT | os.O_EXCL
                         | getattr(os, "O_BINARY", 0), 0o600)
        except OSError as e:
            notes.append(f"[{label}{_mime_tag(mime)} omitted: {target_note(e)}]")
            continue
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(raw)
        except OSError as e:
            notes.append(f"[{label}{_mime_tag(mime)} omitted: {target_note(e)}]")
            try:
                os.unlink(path)
            except OSError:
                pass
            continue
        paths.append(path)
    return paths, notes


def _slug(name):
    """A filename-safe stand-in for a server name (one segment, never a path)."""
    keep = re.sub(r"[^A-Za-z0-9._-]+", "-", name or "server").strip("-.")
    return keep or "server"


def target_note(error):
    return f"the attachment directory is unusable ({error})"


def _utf8_len(text):
    return len(text.encode("utf-8", "surrogatepass"))


def _truncate_utf8(text, limit):
    raw = text.encode("utf-8", "surrogatepass")
    if len(raw) <= limit:
        return text, len(raw)
    cut = raw[:max(0, limit)]
    while cut:
        try:
            return cut.decode("utf-8", "surrogatepass"), len(raw)
        except UnicodeDecodeError:
            cut = cut[:-1]
    return "", len(raw)


def _spill_output(server, tool, text):
    target = attachment_dir()
    server_part = (_slug(server)[:48].rstrip("-.") or "server")
    tool_part = (_slug(tool or "result")[:48].rstrip("-.") or "result")
    name = f"mcp-{server_part}-{tool_part}-{os.urandom(8).hex()}.log"
    path = os.path.join(target, name)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL
                 | getattr(os, "O_BINARY", 0), 0o600)
    handle = None
    try:
        handle = os.fdopen(fd, "wb")
        with handle as f:
            f.write(text.encode("utf-8", "surrogatepass"))
    except BaseException:
        if handle is None:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            os.unlink(path)
        except OSError:
            pass
        raise
    return path


def bound_tool_output(server, tool, text):
    """Keep one tool result comfortably under the host's 1 MiB frame limit.
    The full text is spilled under the host's tmp dir first; the visible cut
    says how much was shown and where the rest lives."""
    total = _utf8_len(text)
    if total <= TOOL_RESULT_BYTES:
        return text
    try:
        path = _spill_output(server, tool, text)
    except OSError as e:
        message = (f"mcp server '{server}' tool '{tool}' returned {total} bytes, "
                   f"over the {TOOL_RESULT_BYTES}-byte bridge output cap, and the "
                   f"full output could not be saved: {e}")
        log(message)
        raise RuntimeError(message) from None
    prefix = f"\n[truncated {server}/{tool} output: showing first "
    suffix = f" of {total} UTF-8 bytes; full output saved at {path}]"
    reserve = _utf8_len(prefix + str(total) + suffix)
    visible, _ = _truncate_utf8(text, max(0, TOOL_RESULT_BYTES - reserve))
    kept = _utf8_len(visible)
    return visible + f"{prefix}{kept}{suffix}"


def _script_dir():
    return os.path.dirname(os.path.abspath(__file__))


def _plugin_home():
    """The plugin-owned data directory beside this script: a single-file
    install keeps its config, cache and lock together here, matching the
    layout every other example uses."""
    return os.path.join(_script_dir(), "mcp_bridge")


def config_path():
    """The plugin-owned `mcp_bridge/config.json`, or the pre-layout file
    beside the script. A `config.json` directly next to the script is still
    read so an existing install keeps working; it is the legacy location and
    the log names it."""
    owned = os.path.join(_plugin_home(), CONFIG_NAME)
    legacy = os.path.join(_script_dir(), CONFIG_NAME)
    if os.path.isfile(owned) or not os.path.isfile(legacy):
        return owned, False
    return legacy, True


def load_config():
    """`mcp_bridge/config.json` beside this script (a legacy `config.json`
    right beside the script is read too, with a warning). Missing file: no
    servers, no tools — the bridge mounts nothing and stays quiet. An
    `{"mcpServers": {...}}` wrapper (the agent-plugins.org shape MCP repos
    ship) is unwrapped."""
    path, legacy = config_path()
    if legacy:
        log(f"reading {path} (legacy location; move it to "
            f"{os.path.join(_plugin_home(), CONFIG_NAME)})")
    try:
        with open(path, encoding="utf-8") as f:
            cfg = json.load(f)
    except OSError as e:
        log(f"cannot read {CONFIG_NAME}: {e}")
        return {}
    except json.JSONDecodeError as e:
        log(f"{CONFIG_NAME} is not valid JSON and no MCP tools will be "
            f"mounted this session: {e}")
        raise SystemExit(2)
    if not isinstance(cfg, dict):
        log(f"{CONFIG_NAME} must be an object of server entries")
        return {}
    inner = cfg.get("mcpServers")
    return inner if isinstance(inner, dict) else cfg


def _effective_value(value):
    """Expand `${VAR}` before hashing so a token or endpoint change in the
    inherited environment invalidates a warm listing."""
    if isinstance(value, str):
        return expand_env(value)
    if isinstance(value, list):
        return [_effective_value(item) for item in value]
    if isinstance(value, dict):
        return {key: _effective_value(item) for key, item in value.items()}
    return value


def spec_key(spec):
    """Identity of a server entry: any config change — command, args,
    env, url, tools filter, or an expanded `${VAR}` value — produces a
    new hash and invalidates the cached listing for that server."""
    blob = json.dumps(_effective_value(spec), sort_keys=True)
    return hashlib.sha256(blob.encode()).hexdigest()


def _cache_path():
    """`cache.json` in the plugin home, or beside the script when the
    config still lives there (one layout per install, never two caches)."""
    path, _legacy = config_path()
    return os.path.join(os.path.dirname(path), CACHE_NAME)


def load_cache():
    """Cached tool listings in the plugin home. Missing or unreadable
    cache costs nothing: every server just starts eagerly once."""
    try:
        with open(_cache_path(), encoding="utf-8") as f:
            cache = json.load(f)
    except (OSError, json.JSONDecodeError):
        return {}
    return cache if isinstance(cache, dict) else {}


@contextlib.contextmanager
def _cache_lock(cancel=None):
    """Advisory lock shared by every bridge process reading this cache.

    The wait is bounded (and cancellable when a call owns the lock), so a
    wedged peer cannot strand a worker forever. The lock file stays empty:
    msvcrt locks byte 0, and writing that byte would make a concurrent
    opener fail instead of waiting."""
    lock_path = _cache_path() + ".lock"
    try:
        os.makedirs(os.path.dirname(lock_path), mode=0o700, exist_ok=True)
    except OSError as e:
        raise RuntimeError(
            f"cannot create the cache directory for {lock_path}: {e}") from None
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    if os.name != "nt":
        try:
            os.chmod(lock_path, 0o600)
        except OSError:
            pass
    deadline = time.monotonic() + 5.0
    try:
        while True:
            if cancel is not None and cancel.is_set():
                raise _RequestCancelled()
            try:
                if os.name == "nt" and msvcrt is not None:
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                elif fcntl is not None:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise RuntimeError(
                        f"timed out waiting for the cache lock {lock_path}") from None
                time.sleep(0.05)
        yield
    finally:
        try:
            if os.name == "nt" and msvcrt is not None:
                os.lseek(fd, 0, os.SEEK_SET)
                msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
            elif fcntl is not None:
                fcntl.flock(fd, fcntl.LOCK_UN)
        except OSError:
            pass
        os.close(fd)


def save_cache(cache, changed=None, cancel=None):
    """Merge updates into the on-disk cache under a process lock.

    `changed` names the entries this process actually modified; everything
    else is read back from disk so another window's update survives. The
    one-argument form updates every entry in `cache` (the historical
    contract) but still keeps keys it does not know about. A unique 0600
    temp file plus os.replace keeps a killed bridge from leaving a torn
    cache."""
    if changed is not None:
        changed = set(changed)
        if not changed:
            return
    path = _cache_path()
    with _cache_lock(cancel):
        disk = load_cache()
        merged = dict(disk)
        if changed is None:
            merged.update(cache)
        else:
            for name in changed:
                if name in cache:
                    merged[name] = cache[name]
                else:
                    merged.pop(name, None)
        directory = os.path.dirname(path)
        os.makedirs(directory, mode=0o700, exist_ok=True)
        fd, tmp = tempfile.mkstemp(prefix=CACHE_NAME + ".", suffix=".tmp",
                                   dir=directory)
        try:
            if os.name != "nt":
                os.chmod(tmp, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                json.dump(merged, f)
                f.flush()
                os.fsync(f.fileno())
            os.replace(tmp, path)
            if os.name != "nt":
                os.chmod(path, 0o600)
        finally:
            try:
                os.unlink(tmp)
            except FileNotFoundError:
                pass


def _valid_tools(listing):
    """A cache entry is only usable when it is a list of tool objects with
    a nonempty string name; anything else is a cache miss, not a mount."""
    if not isinstance(listing, list):
        return None
    for tool in listing:
        if not isinstance(tool, dict):
            return None
        name = tool.get("name")
        if not isinstance(name, str) or not name:
            return None
    return listing


def tool_filter(spec, name):
    """The per-server include/exclude from its entry, as a predicate.
    `"tools": {"only": [...], "except": [...]}` — `only` admits the
    named tools (fnmatch patterns against the MCP-side name), `except`
    drops them, both at once meaning only-minus-except. A server that
    ships forty tools costs a schema each round whether or not they are
    wanted, so the cut happens before the mount, not at call time."""
    conf = spec.get("tools") or {}
    only = [p for p in conf.get("only") or [] if isinstance(p, str)]
    except_ = [p for p in conf.get("except") or [] if isinstance(p, str)]

    def admit(tname):
        if only and not any(fnmatch.fnmatch(tname, p) for p in only):
            return False
        return not any(fnmatch.fnmatch(tname, p) for p in except_)

    return admit if (only or except_) else (lambda _: True)


def search_rank(tool, query):
    """Score one listed tool against the query tokens: name hits outweigh
    description hits, an exact name match tops everything. Zero means the
    tool does not match at all."""
    tokens = [t for t in re.split(r"[^\w-]+", query.lower()) if t]
    if not tokens:
        return 1
    tname = (tool.get("name") or "").lower()
    tdesc = (tool.get("description") or "").lower()
    score = 0
    for t in tokens:
        if t == tname:
            score += 8
        elif t in tname:
            score += 4
        elif t in tdesc:
            score += 1
    return score


def _tool_schema(tool):
    schema = tool.get("inputSchema")
    if isinstance(schema, dict):
        return schema
    return {"type": "object", "properties": {},
            "additionalProperties": True}


def _string_arg(args, name, default=""):
    value = args.get(name)
    if value is None:
        return default
    if not isinstance(value, str):
        raise ValueError(f"search \"{name}\" must be a string")
    return value


def _count_arg(args, name, default):
    value = args.get(name)
    if value is None:
        return default
    if isinstance(value, bool):
        raise ValueError(f"search \"{name}\" must be a non-negative integer")
    if isinstance(value, int):
        return value
    if isinstance(value, float) and math.isfinite(value) and value.is_integer():
        return int(value)
    raise ValueError(f"search \"{name}\" must be a non-negative integer")


def _detail_arg(args):
    value = args.get("detail")
    if value is None or value == "full":
        return False
    if value == "summary":
        return True
    raise ValueError(f"search \"detail\" must be \"full\" or \"summary\", got {value!r}")


def _deferred_matches(listing, server, query):
    query_lower = query.strip().lower()
    terms = query_lower.split()

    def haystack(tool):
        name = str(tool.get("name") or "")
        desc = str(tool.get("description") or "")
        return (f"{server} {name} {desc} {server}/{name} "
                f"{server}__{name}").lower()

    matched = []
    for tool in listing:
        if terms and not all(term in haystack(tool) for term in terms):
            continue
        matched.append(tool)

    def rank(tool):
        name = str(tool.get("name") or "").lower()
        if query_lower in (name, f"{server.lower()}/{name}",
                           f"{server.lower()}__{name}"):
            return 0
        if query_lower == server.lower():
            return 1
        return 2

    matched.sort(key=lambda tool: (rank(tool), -search_rank(tool, query)))
    return matched


def _render_search_entry(server, tool):
    name = tool.get("name") or "?"
    desc = tool.get("description") or f"{server} tool {name}"
    schema = json.dumps(_tool_schema(tool), ensure_ascii=False,
                        separators=(",", ":"))
    return f"{server}/{name}  [exec]\n  {desc}\n  parameters: {schema}\n"


def _render_search_summary(server, tool):
    name = tool.get("name") or "?"
    desc = tool.get("description") or f"{server} tool {name}"
    first = (desc.splitlines() or ["?"])[0][:160]
    return f"{server}/{name}  [exec] — {first}\n"


def validate_arguments(schema, args):
    """Minimal required/basic-type validation before forwarding a deferred
    call. Complex constraints stay authoritative on the MCP server; this
    never coerces or invents values."""
    if not isinstance(args, dict):
        return "arguments must be a JSON object"
    return _validate_object(schema, args, "")


def _validate_object(schema, obj, prefix):
    if not isinstance(schema, dict):
        return None
    props = schema.get("properties")
    props = props if isinstance(props, dict) else {}
    required = schema.get("required")
    required = required if isinstance(required, list) else []
    for name in required:
        if isinstance(name, str) and name not in obj:
            return f"missing required argument '{prefix}{name}'"
    for name, value in obj.items():
        spec = props.get(name)
        if isinstance(spec, dict):
            error = _validate_value(spec, value, f"{prefix}{name}")
            if error:
                return error
    return None


def _basic_type_ok(value, ty):
    if ty == "string":
        return isinstance(value, str)
    if ty == "integer":
        if isinstance(value, bool):
            return False
        if isinstance(value, int):
            return True
        return isinstance(value, float) and math.isfinite(value) and value.is_integer()
    if ty == "number":
        if isinstance(value, bool):
            return False
        if isinstance(value, int):
            return True
        return isinstance(value, float) and math.isfinite(value)
    if ty == "boolean":
        return isinstance(value, bool)
    if ty == "array":
        return isinstance(value, list)
    if ty == "object":
        return isinstance(value, dict)
    if ty == "null":
        return value is None
    return True


def _validate_value(spec, value, path):
    ty = spec.get("type")
    if isinstance(ty, str):
        allowed = [ty]
    elif isinstance(ty, list):
        allowed = [item for item in ty if isinstance(item, str)]
    else:
        allowed = []
    if allowed and not any(_basic_type_ok(value, item) for item in allowed):
        return f"argument '{path}' must be of type {' or '.join(allowed)}"
    if isinstance(value, dict):
        error = _validate_object(spec, value, path + ".")
        if error:
            return error
    elif isinstance(value, list) and isinstance(spec.get("items"), dict):
        for index, item in enumerate(value):
            error = _validate_value(spec["items"], item, f"{path}[{index}]")
            if error:
                return error
    return None


def deferred_tools(server):
    """The two schemas a deferred server mounts instead of its real list."""
    return [
        {
            "name": f"{server}__search",
            "description": (
                f"search the {server} MCP server's tools by name or purpose; "
                "returns whole parameter schemas by default for one-call use, "
                "or compact lines with detail \"summary\"; run this first, "
                "then call what it lists"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "case-insensitive words matched against tool names and descriptions; empty lists everything",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "page size, 1-25 (default 8)",
                    },
                    "offset": {
                        "type": "integer",
                        "description": "0-based match offset for paging through results larger than one page (default 0)",
                    },
                    "detail": {
                        "type": "string",
                        "enum": ["full", "summary"],
                        "description": "full (default) returns complete schemas for one-call use; summary returns compact lines without schemas, expanded by searching the exact tool identity again",
                    },
                },
                "required": [],
            },
            "tier": "exec",
            "server": server,
            "deferred": "search",
        },
        {
            "name": f"{server}__call",
            "description": (
                f"run one {server} MCP tool by name — pass a name from "
                f"{server}__search results and its arguments; required fields "
                "and basic types are validated before forwarding"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "the MCP-side tool name (or server/tool identity from search results)"},
                    "arguments": {
                        "type": "object",
                        "description": "the tool's input schema fields",
                        "additionalProperties": True,
                    },
                },
                "required": ["name"],
            },
            "tier": "exec",
            "server": server,
            "deferred": "call",
        },
    ]


def resource_tools(server):
    """The two schemas a resource-capable server mounts beside its tools."""
    return [
        {
            "name": f"{server}__resources",
            "description": (
                f"list the {server} MCP server's resources and resource templates"
            ),
            "parameters": {"type": "object", "properties": {}},
            "tier": "exec",
            "server": server,
            "deferred": "resources",
        },
        {
            "name": f"{server}__resource",
            "description": (
                f"read one {server} MCP resource by uri — pass a uri from "
                f"{server}__resources (a template uri filled in)"
            ),
            "parameters": {
                "type": "object",
                "properties": {"uri": {"type": "string", "description": "the resource uri"}},
                "required": ["uri"],
            },
            "tier": "exec",
            "server": server,
            "deferred": "resource",
        },
    ]


def render_resource(result):
    """One resources/read page as text. Each content block is rendered in
    order: text verbatim, a blob by type and size with its data left behind
    (base64 bytes in the context help no one). The whole read is cut to
    RESOURCE_BYTES with the cut marked."""
    if not isinstance(result, dict) or not isinstance(result.get("contents"), list):
        return None, "resources/read returned a malformed page"
    out = []
    for block in result["contents"]:
        if not isinstance(block, dict):
            continue
        head = f"[uri {block.get('uri', '?')}]"
        if isinstance(block.get("mimeType"), str):
            head += f" [type {block['mimeType']}]"
        if isinstance(block.get("text"), str):
            out.append(head + "\n" + block["text"])
        elif isinstance(block.get("blob"), str):
            out.append(head + f" [blob {len(block['blob'])} base64 chars omitted]")
        else:
            out.append(head + " [unreadable content]")
    text = "\n\n".join(out)
    if len(text) > RESOURCE_BYTES:
        text = text[:RESOURCE_BYTES] + "\n[resource truncated to fit the context window]"
    return text, None



def _sidecar_path():
    stem = os.path.splitext(os.path.abspath(__file__))[0]
    return stem + ".yak.json"


def load_sidecar_settings():
    """The bridge's own optional sidecar: only startup-budget keys are read
    here; the host reads its own manifest fields independently. A malformed
    sidecar fails loudly instead of silently dropping an agreed budget."""
    path = _sidecar_path()
    try:
        with open(path, encoding="utf-8") as f:
            value = json.load(f)
    except FileNotFoundError:
        return {}
    except (OSError, json.JSONDecodeError) as e:
        raise RuntimeError(f"cannot read sidecar {path}: {e}") from None
    if not isinstance(value, dict):
        raise RuntimeError(f"sidecar {path} must contain a JSON object")
    return value


def _positive_seconds(value, source):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0:
        raise RuntimeError(f"{source} must be a finite positive number of seconds")
    try:
        seconds = float(value)
    except OverflowError:
        raise RuntimeError(f"{source} must be a finite positive number of seconds") from None
    if not math.isfinite(seconds):
        raise RuntimeError(f"{source} must be a finite positive number of seconds")
    return seconds


def _validate_budget_fit(budget, host_timeout):
    """The shared budget plus the worst-case cleanup/reply reserve must fit
    inside the host's initialize deadline after the time already spent in
    module import, config/cache loading and server setup. This cannot prove
    every process startup is fast enough, but rejects an explicitly impossible
    config."""
    if budget is None:
        return
    if host_timeout is None:
        host_timeout = HOST_INITIALIZE_DEFAULT
    elapsed = time.monotonic() - PROCESS_STARTED
    reserve = STARTUP_CLEANUP_GRACE + STARTUP_STOP_TIMEOUT + HOST_REPLY_SAFETY
    if budget + reserve > host_timeout - elapsed:
        raise RuntimeError(
            f"startup budget {budget:g}s plus {reserve:g}s cleanup/safety "
            f"reserve does not fit within {HOST_INITIALIZE_FIELD} budget "
            f"{host_timeout:g}s after {elapsed:.2f}s of startup; lower "
            f"{STARTUP_BUDGET_FIELD} (or {STARTUP_BUDGET_ENV}) or raise "
            f"{HOST_INITIALIZE_FIELD}")


def startup_budget_settings():
    """Return (shared_startup_budget_or_None, host_initialize_timeout).
    The budget is explicit: env YAK_MCP_STARTUP_BUDGET overrides the sidecar
    `startup_budget`; absent both means no bridge-side cap. The host timeout
    defaults to the host's 10s spawn+initialize budget when the sidecar field
    is unset."""
    sidecar = load_sidecar_settings()
    host_timeout = HOST_INITIALIZE_DEFAULT
    if HOST_INITIALIZE_FIELD in sidecar:
        host_timeout = _positive_seconds(
            sidecar[HOST_INITIALIZE_FIELD], f"sidecar {HOST_INITIALIZE_FIELD}")
    env = os.environ.get(STARTUP_BUDGET_ENV)
    if env is not None:
        try:
            budget = float(env)
        except ValueError:
            raise RuntimeError(
                f"{STARTUP_BUDGET_ENV} must be a finite positive number of seconds") from None
        budget = _positive_seconds(budget, STARTUP_BUDGET_ENV)
    elif STARTUP_BUDGET_FIELD in sidecar:
        budget = _positive_seconds(
            sidecar[STARTUP_BUDGET_FIELD], f"sidecar {STARTUP_BUDGET_FIELD}")
    else:
        budget = None
    return budget, host_timeout


def stop_server_set(servers, timeout=STARTUP_STOP_TIMEOUT):
    """Close several servers in parallel with one bounded overall wait."""
    threads = []
    for srv in servers:
        thread = threading.Thread(
            target=srv.stop, args=(max(0.05, min(1.0, timeout)),), daemon=True)
        thread.start()
        threads.append(thread)
    deadline = time.monotonic() + timeout
    for thread in threads:
        thread.join(timeout=max(0.0, deadline - time.monotonic()))


def start_cold_servers(entries, budget):
    """Start cache-miss servers concurrently, each with its own Server
    init_timeout. When `budget` is set, it is one shared cancellation token
    for the whole mount-time phase; exceeding it aborts startup loudly
    instead of letting the host kill the bridge mid-handshake. Returns
    (results, budget_exceeded, unfinished_names). Results map name to
    (listing, has_resources, error); workers never write the cache."""
    if not entries:
        return {}, False, []
    cancel = CancelToken()
    condition = threading.Condition()
    results = {}
    state = {"pending": len(entries)}

    def worker(name, srv):
        listing, resources, error = None, False, None
        try:
            listing = srv.start(cancel)
            resources = bool(getattr(srv, "has_resources", False))
        except Exception as e:       # start failures are reported per server
            error = str(e) or type(e).__name__
            try:
                srv.stop(timeout=1.0)
            except Exception:
                pass
        with condition:
            results[name] = (listing, resources, error)
            state["pending"] -= 1
            condition.notify_all()

    threads = []
    for name, srv in entries:
        thread = threading.Thread(target=worker, args=(name, srv), daemon=True)
        thread.start()
        threads.append(thread)
    deadline = time.monotonic() + budget if budget is not None else None
    with condition:
        while state["pending"]:
            if deadline is None:
                condition.wait()
                continue
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            condition.wait(remaining)
    exceeded = deadline is not None and state["pending"] > 0
    unfinished = []
    if exceeded:
        with condition:
            unfinished = [name for name, _srv in entries if name not in results]
        cancel.cancel("startup budget exceeded")
        cleanup_deadline = time.monotonic() + STARTUP_CLEANUP_GRACE
        with condition:
            while state["pending"]:
                remaining = cleanup_deadline - time.monotonic()
                if remaining <= 0:
                    break
                condition.wait(remaining)
        # Stop successful workers, and best-effort stop any still-running
        # worker's server; every worker thread is daemon so a stuck transport
        # can never hold the bridge open past this bounded cleanup window.
        with condition:
            started = [srv for name, srv in entries
                       if name in results and results[name][2] is None]
            stuck = [srv for name, srv in entries if name not in results]
        stop_server_set(started + stuck, timeout=STARTUP_STOP_TIMEOUT)
        return results, True, unfinished
    join_deadline = time.monotonic() + 1.0
    for thread in threads:
        thread.join(timeout=max(0.0, join_deadline - time.monotonic()))
    return results, False, []


def reply_initialize_error(message):
    """Read the pending host initialize frame and answer with an explicit
    error so the host reports the startup failure instead of timing out."""
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("type") == "shutdown":
            return
        if msg.get("type") == "initialize":
            sys.stdout.write(json.dumps({"id": msg.get("id"), "error": message}) + "\n")
            sys.stdout.flush()
            return
        if msg.get("id") is not None:
            sys.stdout.write(json.dumps(
                {"id": msg.get("id"), "error": message}) + "\n")
            sys.stdout.flush()


def command_exists(cmd):
    """Mount-time precheck for a stdio server. The cached listing used to
    ride over a vanished binary: a rotted entry burned its tokens every
    round and only surfaced as a call failure hours later. An absolute
    path needs the exec bit; a PATH name goes through which."""
    cmd = expand_env(str(cmd)).strip()
    if os.sep in cmd or (os.altsep and os.altsep in cmd):
        return os.path.isfile(cmd) and os.access(cmd, os.X_OK)
    return shutil.which(cmd) is not None


def main():
    global USER_DIR
    cfg = load_config()
    cache = load_cache()
    try:
        startup_budget, host_timeout = startup_budget_settings()
    except RuntimeError as e:
        message = f"invalid MCP bridge startup budget configuration: {e}"
        log(message)
        reply_initialize_error(message)
        return
    servers = {}
    tools = []
    entries = []
    cold = []
    dirty = set()
    cfg_admits = {}
    for name, spec in cfg.items():
        if not isinstance(spec, dict):
            log(f"server '{name}': entry must be an object, skipped")
            continue
        cmd = spec.get("command")
        try:
            missing = cmd is not None and not command_exists(cmd)
        except RuntimeError as e:
            log(f"server '{name}' dropped: {e}")
            if cache.pop(name, None) is not None:
                dirty.add(name)
            continue
        if missing:
            log(f"server '{name}' dropped: command not found: {cmd} — "
                "fix the entry in config.json or reinstall the binary")
            if cache.pop(name, None) is not None:
                dirty.add(name)
            continue
        admit = tool_filter(spec, name)
        cfg_admits[name] = admit
        try:
            srv = Server(name, spec)
        except RuntimeError as e:
            log(f"server '{name}' skipped: {e}")
            continue
        key = srv.key
        entry = cache.get(name)
        listing = None
        if isinstance(entry, dict) and entry.get("key") == key:
            listing = _valid_tools(entry.get("tools"))
            if listing is not None and entry.get("resources") is True:
                # a warm cache skips the handshake, so the capability rides
                # the entry: the mounted tool set is then the same cold or warm
                srv.has_resources = True
        info = {"name": name, "spec": spec, "srv": srv, "admit": admit,
                "key": key, "listing": listing}
        if listing is None:
            if spec.get("defer") is True:
                info["kind"] = "cold_deferred"
            else:
                info["kind"] = "cold"
                cold.append((name, srv))
        else:
            info["kind"] = "warm"
        entries.append(info)
    for stale in [name for name in cache if name not in cfg]:
        cache.pop(stale, None)
        dirty.add(stale)

    try:
        _validate_budget_fit(startup_budget, host_timeout)
    except RuntimeError as e:
        message = f"invalid MCP bridge startup budget configuration: {e}"
        log(message)
        reply_initialize_error(message)
        return
    results, exceeded, unfinished = start_cold_servers(cold, startup_budget)
    if exceeded:
        names = ", ".join(unfinished) if unfinished else "configured servers"
        message = (
            f"MCP bridge cold-start budget {startup_budget:g}s exceeded while "
            f"starting {names}; no tools were mounted — raise "
            f"{STARTUP_BUDGET_FIELD} (or {STARTUP_BUDGET_ENV}) and the sidecar "
            f"{HOST_INITIALIZE_FIELD} to fit the configured servers")
        message += f" (host initialize budget {host_timeout:g}s)"
        log(message)
        reply_initialize_error(message)
        return

    def append_tools(name, spec, srv, listing, admit, prospective_resources):
        if prospective_resources or getattr(srv, "has_resources", False):
            tools.extend(resource_tools(name))
        if spec.get("defer") is True:
            tools.extend(deferred_tools(name))
            return
        for t in listing or []:
            tname = t.get("name")
            if not isinstance(tname, str) or not tname:
                continue
            if not admit(tname):
                continue
            schema = t.get("inputSchema")
            if not isinstance(schema, dict):
                schema = {"type": "object", "properties": {},
                          "additionalProperties": True}
            tools.append({
                "name": f"{name}__{tname}",
                "description": (t.get("description") or f"{name} tool {tname}"),
                "parameters": schema,
                # MCP tools run arbitrary code out of process: exec tier,
                # gated only by the blacklist and per-tool policies.
                "tier": "exec",
                "server": name,
                "tool": tname,
            })

    for info in entries:
        name, spec, srv = info["name"], info["spec"], info["srv"]
        kind = info["kind"]
        if kind == "cold_deferred":
            # a cold deferred server starts on its first search or call:
            # mounting costs no handshake and no child, and fills the cache
            # then. Its resource capability is not known yet, so the two
            # resource tools mount prospectively and decide at call time.
            servers[name] = srv
            tools.extend(resource_tools(name))
            tools.extend(deferred_tools(name))
            continue
        if kind == "cold":
            listing, resources, error = results.get(
                name, (None, False, "cold start did not produce a result"))
            if error is not None:
                log(f"server '{name}' skipped: {error}")
                continue
            srv.has_resources = resources
            info["listing"] = listing
            cache[name] = {"key": info["key"], "tools": listing,
                           "resources": resources}
            dirty.add(name)
            servers[name] = srv
            append_tools(name, spec, srv, listing, info["admit"], False)
            continue
        servers[name] = srv
        append_tools(name, spec, srv, info["listing"], info["admit"], False)
    if dirty:
        save_cache(cache, changed=dirty)

    by_tool = {t["name"]: t for t in tools}
    cache_lock = threading.Lock()

    def cache_entry(sname):
        with cache_lock:
            return cache.get(sname)

    def cache_write(sname, entry=None, delete=False, token=None):
        with cache_lock:
            if delete:
                cache.pop(sname, None)
            else:
                cache[sname] = entry
            save_cache(cache, changed={sname}, cancel=token)

    def cached_listing(sname, srv):
        entry = cache_entry(sname)
        if not isinstance(entry, dict) or not srv or entry.get("key") != srv.key:
            return None
        return _valid_tools(entry.get("tools"))

    def listed_tools(sname, srv):
        """A deferred server's filtered listing: the live refresh when the
        server happens to be up, else a warm cache entry with the current
        key. Empty when neither has the server at all."""
        admit = cfg_admits.get(sname, lambda _: True)
        live = srv.listing if srv is not None else None
        listing = live if live is not None else cached_listing(sname, srv)
        return [t for t in (listing or []) if admit(t.get("name"))]

    def is_listed(sname, srv):
        """Whether the server's tool list is known (cache or live): a cold
        deferred server is not, and its first search or call lists it."""
        if srv is not None and srv.listing is not None:
            return True
        return cached_listing(sname, srv) is not None

    def cache_live_listing(srv, token=None):
        """A lazy start returns a fresh listing: persist tools and the
        resources capability independently, so a capability change is not
        lost when the tool list happens to be identical."""
        if srv.listing is None:
            return
        entry = cache_entry(srv.name)
        if (not isinstance(entry, dict) or entry.get("key") != srv.key or
                entry.get("tools") != srv.listing or
                entry.get("resources") != srv.has_resources):
            cache_write(srv.name, {"key": srv.key, "tools": srv.listing,
                                   "resources": srv.has_resources}, token=token)
        srv.listing = None

    def first_listing(sname, token):
        """The handshake a cold deferred mount skipped, on first use: start,
        tools/list, persist — exactly what a warm entry would have held."""
        srv = servers.get(sname)
        if not srv or not srv.ensure(token):
            return None
        listing = srv.listing or []
        admit = cfg_admits.get(sname, lambda _: True)
        cache_write(sname, {"key": srv.key, "tools": listing,
                           "resources": srv.has_resources}, token=token)
        srv.listing = None
        return [t for t in listing if admit(t.get("name"))]

    def refresh_listing(srv, token):
        fresh = srv.poll_changed(token)
        if fresh is not None and not token.is_set():
            cache_write(srv.name, {"key": srv.key, "tools": fresh,
                                   "resources": srv.has_resources}, token=token)

    out_lock = threading.Lock()

    def reply(obj):
        line = json.dumps(obj) + "\n"
        with out_lock:
            try:
                sys.stdout.write(line)
                sys.stdout.flush()
            except (BrokenPipeError, OSError):
                pass

    def acquire_server(srv, token):
        """Wait for this server's one-call lock without losing an interrupt:
        a cancelled queued call leaves as soon as the token flips."""
        while not token.is_set():
            if srv.call_lock.acquire(timeout=0.05):
                return True
        return False

    def handle_call(msg, token):
        mid = msg.get("id")
        spec = by_tool.get(msg.get("name"))
        if not spec:
            reply({"id": mid, "error": f"unknown tool {msg.get('name')}"})
            return
        sname = spec["server"]
        deferred = spec.get("deferred")
        srv = servers.get(sname)
        if not srv:
            reply({"id": mid, "error": f"server '{sname}' is down"})
            return
        if not acquire_server(srv, token):
            return
        try:
            if token.is_set():
                return
            if deferred == "search":
                # The warm cache answers a search without touching the
                # server: spawning it here would defeat defer.
                args = msg.get("args") or {}
                if not isinstance(args, dict):
                    reply({"id": mid, "error": "search arguments must be a JSON object"})
                    return
                try:
                    query = _string_arg(args, "query").strip()
                    limit = _count_arg(args, "limit", SEARCH_DEFAULT_LIMIT)
                    if not 1 <= limit <= SEARCH_MAX_LIMIT:
                        raise ValueError(
                            f"search \"limit\" must be between 1 and "
                            f"{SEARCH_MAX_LIMIT}, got {limit}")
                    offset = _count_arg(args, "offset", 0)
                    if offset < 0:
                        raise ValueError(
                            f"search \"offset\" must be non-negative, got {offset}")
                    summary = _detail_arg(args)
                except ValueError as e:
                    reply({"id": mid, "error": str(e)})
                    return
                listing = listed_tools(sname, srv)
                if not listing and not is_listed(sname, srv):
                    listing = first_listing(sname, token) or []
                if token.is_set():
                    return
                ranked = _deferred_matches(listing, sname, query)
                if not ranked:
                    reply({"id": mid, "result": (
                        f"no {sname} tool matches {query!r} — search a different word, "
                        "or an empty query lists everything" if query else
                        f"the {sname} server exposes no tools")})
                    return
                total = len(ranked)
                if offset >= total:
                    reply({"id": mid, "result": (
                        f"offset {offset} is past the {total} matching {sname} tools; "
                        "start again at offset 0 or refine the query")})
                    return
                out = ""
                index = offset
                while index < total and index - offset < limit:
                    block = (_render_search_summary(sname, ranked[index])
                             if summary else
                             _render_search_entry(sname, ranked[index]))
                    size = _utf8_len(block)
                    separator = 1 if out else 0
                    if out and _utf8_len(out) + separator + size > SEARCH_BUDGET_BYTES:
                        break
                    if size > SEARCH_BUDGET_BYTES:
                        subject = "summary" if summary else "schema"
                        hint = ("shorten its description" if summary else
                                "trim the tool's inputSchema")
                        reply({"id": mid, "error": (
                            f"the {subject} for '{sname}/{ranked[index].get('name')}' "
                            f"is {size} bytes and does not fit the "
                            f"{SEARCH_BUDGET_BYTES} byte {sname}__search budget; "
                            f"{hint}")})
                        return
                    if separator:
                        out += "\n"
                    out += block
                    index += 1
                if index < total:
                    out += (f"\n[matches {offset + 1}-{index} of {total}; "
                            f"next_offset: {index}]\n")
                else:
                    out += (f"\n[matches {offset + 1}-{index} of {total}; "
                            "end of results]\n")
                if summary:
                    out += ("call search again with a match's exact "
                            "server/tool identity as query for its full "
                            "schema, then call: {\"name\": \"...\", "
                            "\"arguments\": {...}}")
                else:
                    out += "call with {\"name\": \"...\", \"arguments\": {...}}"
                reply({"id": mid, "result": out})
                return
            if deferred == "call":
                args = msg.get("args") or {}
                if not isinstance(args, dict):
                    reply({"id": mid, "error": "call arguments must be a JSON object"})
                    return
                requested = args.get("name")
                if not isinstance(requested, str) or not requested:
                    reply({"id": mid, "error": "call needs the tool's name (from search results)"})
                    return
                prefix = f"{sname}__"
                suffix_prefix = f"{sname}/"
                candidates = [requested]
                if requested.startswith(prefix) and requested[len(prefix):]:
                    candidates.append(requested[len(prefix):])
                if requested.startswith(suffix_prefix) and requested[len(suffix_prefix):]:
                    candidates.append(requested[len(suffix_prefix):])
                listing = listed_tools(sname, srv)
                if not listing and not is_listed(sname, srv):
                    # No usable listing yet: this is the one case where
                    # validating the name costs a handshake.
                    if not srv.ensure(token):
                        if not token.is_set():
                            reply({"id": mid,
                                   "error": f"mcp server '{sname}' failed to start"})
                        return
                    cache_live_listing(srv, token)
                    if token.is_set():
                        return
                    listing = listed_tools(sname, srv)
                by_name = {t.get("name"): t for t in listing}
                tool, tname = None, requested
                for candidate in candidates:
                    if candidate in by_name:
                        tool, tname = by_name[candidate], candidate
                        break
                if tool is None:
                    if not token.is_set():
                        reply({"id": mid, "error": (
                            f"unknown {sname} tool {tname!r} — run {prefix}search first; "
                            "the list drifts with the server")})
                    return
                raw_args = args.get("arguments")
                if raw_args is None:
                    call_args = {}
                elif not isinstance(raw_args, dict):
                    reply({"id": mid, "error":
                           f"{sname}__call \"arguments\" must be a JSON object"})
                    return
                else:
                    call_args = raw_args
                error = validate_arguments(tool.get("inputSchema"), call_args)
                if error:
                    reply({"id": mid, "error":
                           f"invalid arguments for {sname}/{tname}: {error}"})
                    return
            elif deferred in ("resources", "resource"):
                if not srv.ensure(token):
                    if not token.is_set():
                        reply({"id": mid,
                               "error": f"mcp server '{sname}' failed to start"})
                    return
                cache_live_listing(srv, token)
                if token.is_set():
                    return
                if deferred == "resources":
                    try:
                        found, templates = srv.list_resources(token)
                    except RuntimeError as e:
                        if not token.is_set():
                            reply({"id": mid, "error": str(e)})
                        return
                    lines = [f"{r.get('uri', '?')} — {((r.get('name') or r.get('description') or '').splitlines() or ['?'])[0][:160]}"
                             for r in found if isinstance(r, dict)]
                    lines += [f"{t.get('uriTemplate', '?')} — template: {((t.get('name') or t.get('description') or '').splitlines() or ['?'])[0][:160]}"
                              for t in templates if isinstance(t, dict)]
                    if not lines:
                        lines = [f"the {sname} server exposes no resources"]
                    if not token.is_set():
                        reply({"id": mid, "result": "\n".join(lines)})
                    return
                uri = (msg.get("args") or {}).get("uri")
                try:
                    result = srv.read_resource(uri, token)
                except RuntimeError as e:
                    if not token.is_set():
                        reply({"id": mid, "error": str(e)})
                    return
                if token.is_set():
                    return
                if result is None:
                    reply({"id": mid,
                           "error": f"mcp server '{sname}' did not answer"})
                    return
                text, err = render_resource(result)
                if err is not None:
                    reply({"id": mid, "error": err})
                else:
                    reply({"id": mid, "result": text})
                return
            else:
                tname, call_args = spec["tool"], msg.get("args") or {}
            if not srv.ensure(token):
                if not token.is_set():
                    reply({"id": mid,
                           "error": f"mcp server '{sname}' failed to start"})
                return
            cache_live_listing(srv, token)
            if token.is_set():
                return
            declines_before = srv.elicitation_declines
            result = srv.request_retrying(
                "tools/call",
                {"name": tname, "arguments": call_args},
                srv.call_timeout, token)
            if token.is_set():
                return
            if result is None:
                kind = getattr(srv.transport, "last_error_kind", "error")
                if kind == "cancelled":
                    return
                if kind in ("dead", "session_expired", "timeout"):
                    # No automatic replay: the server may have run it before
                    # the transport died or the deadline fired.
                    reply({"id": mid, "error": (
                        f"mcp server '{sname}' did not answer {tname}; the tool "
                        "call may have executed and was not retried — check the "
                        "server before retrying")})
                else:
                    reply({"id": mid, "error": (
                        f"mcp server '{sname}' returned an error for {tname}")})
                return
            # Catch up a tools/list_changed that arrived with this reply
            # before the host can read the refreshed cache. A cache write
            # failure must not turn an executed tool call into an error.
            try:
                refresh_listing(srv, token)
            except Exception as e:
                log(f"{sname}: cache refresh failed: {e}")
            text, is_error, images = text_of(result)
            # the host publishes whether the selected model accepts image
            # input on every call frame: no point writing bytes the provider
            # will drop (and a text-only run must not leave orphan tmp files)
            accept_images = (msg.get("context") or {}).get("images", True) is not False
            paths, notes = save_images(sname, images, accept_images)
            declined = srv.elicitation_declines - declines_before
            if declined:
                # the server asked a human something mid-call; the model has
                # to know why the picture stayed missing or the app unapproved
                notes.append(
                    f"[mcp server '{sname}' asked for consent {declined} time(s) "
                    "during this call and the bridge declined: approve it in the "
                    "server's own settings, or set \"elicitation\": \"accept\" on "
                    f"its entry in {CONFIG_NAME} and reload]")
            if notes:
                text = "\n".join([text] + notes) if text else "\n".join(notes)
            try:
                text = bound_tool_output(sname, tname, text)
            except RuntimeError as e:
                reply({"id": mid, "error": str(e)})
                return
            # an isError result keeps its content as the tool output: the
            # content is the failure the server wanted the model to see.
            # Images ride the host's attachment envelope, so a screenshot
            # reaches the model instead of a marker.
            if paths:
                reply({"id": mid, "result": {"text": text, "attachments": paths}})
            else:
                reply({"id": mid, "result": text})
            if is_error:
                log(f"{sname}__{tname} reported an error")
        finally:
            try:
                if not token.is_set():
                    try:
                        refresh_listing(srv, token)
                    except Exception as e:
                        log(f"{sname}: cache refresh failed: {e}")
            finally:
                srv.call_lock.release()

    active = {}
    active_lock = threading.Lock()
    workers = set()
    workers_lock = threading.Lock()
    server_queues = {}
    queues_lock = threading.Lock()
    QUEUE_LIMIT = 256   # bounded host flood per server; workers stay one/server

    def run_call(msg, token):
        mid = msg.get("id")
        try:
            handle_call(msg, token)
        except Exception as e:
            log(f"call {mid} failed: {e}")
            if not token.is_set():
                reply({"id": mid, "error": f"mcp bridge call failed: {e}"})
        finally:
            with active_lock:
                if active.get(mid) is token:
                    active.pop(mid, None)

    def run_worker(sname, work):
        """One bounded worker per server: serializes that server's calls,
        leaves other servers independent, and never grows with the host's
        queue depth."""
        try:
            while True:
                item = work.get()
                if item is None:
                    return
                msg, token = item
                if token.is_set():
                    with active_lock:
                        active.pop(msg.get("id"), None)
                    continue
                run_call(msg, token)
        finally:
            with workers_lock:
                workers.discard(threading.current_thread())
            with queues_lock:
                if server_queues.get(sname) is work:
                    server_queues.pop(sname, None)

    def dispatch(sname, msg, token):
        with queues_lock:
            work = server_queues.get(sname)
            if work is None:
                work = queue.Queue(maxsize=QUEUE_LIMIT)
                server_queues[sname] = work
                thread = threading.Thread(target=run_worker,
                                          args=(sname, work),
                                          name=f"mcp-{sname}", daemon=True)
                with workers_lock:
                    workers.add(thread)
                thread.start()
        try:
            work.put_nowait((msg, token))
        except queue.Full:
            with active_lock:
                if active.get(msg.get("id")) is token:
                    active.pop(msg.get("id"), None)
            reply({"id": msg.get("id"), "error": (
                f"mcp bridge is at its queued-call limit for '{sname}'; "
                "wait for a call to finish and retry")})

    # the host's handshake arrives first; answer it with the merged list
    # from the already-started servers (tool_timeout omitted: the config
    # `extensions.tool_timeout` bounds every call)
    initialized = False
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        mid, kind = msg.get("id"), msg.get("type")
        if not initialized:
            if kind == "initialize":
                params = msg.get("params") or {}
                if isinstance(params.get("user_dir"), str) and params["user_dir"]:
                    USER_DIR = params["user_dir"]
                reply({"id": mid, "result": {
                    "tools": [{k: v for k, v in t.items()
                               if k not in ("server", "tool")} for t in tools],
                    "commands": [],
                    "events": [],
                    "context_fields": ["images"],
                }})
                initialized = True
            elif kind == "shutdown":
                break
            elif mid is not None:
                reply({"id": mid, "result": None})
            continue
        if kind == "shutdown":
            break
        if kind == "call_tool":
            spec = by_tool.get(msg.get("name"))
            if not spec:
                reply({"id": mid, "error": f"unknown tool {msg.get('name')}"})
                continue
            token = CancelToken()
            with active_lock:
                active[mid] = token
            dispatch(spec["server"], msg, token)
        elif kind == "interrupt":
            # The host abandoned a call. Flip its token now: a queued worker
            # leaves the queue, a waiting transport sends notifications/
            # cancelled and returns, and no reply is sent for this id.
            cancelled = msg.get("cancelled")
            with active_lock:
                token = active.get(cancelled)
            if token is not None:
                token.cancel("host interrupt")
        # unknown request types stay silently ignored: the protocol has no
        # reply shape for them

    # shutdown or EOF: cancel calls, give their workers a bounded chance to
    # finish, then close every child/session.
    with active_lock:
        tokens = list(active.values())
    for token in tokens:
        token.cancel("shutdown")
    with queues_lock:
        work_queues = list(server_queues.values())
    for work in work_queues:
        # Queued calls are already cancelled: drop one to make room for the
        # stop sentinel rather than leaving a worker waiting forever.
        while True:
            try:
                work.put_nowait(None)
                break
            except queue.Full:
                try:
                    work.get_nowait()
                except queue.Empty:
                    break
    deadline = time.monotonic() + 2.0
    with workers_lock:
        pending = list(workers)
    for thread in pending:
        thread.join(timeout=max(0.0, deadline - time.monotonic()))
    for srv in servers.values():
        srv.stop(max(0.05, deadline - time.monotonic()))


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == HTTP_HELPER_FLAG:
        _http_child()
    else:
        main()
