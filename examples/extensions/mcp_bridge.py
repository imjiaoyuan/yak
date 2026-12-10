#!/usr/bin/env python3
"""mcp-bridge — Model Context Protocol servers as yak tools (resident extension).

The host speaks its own newline-delimited protocol; MCP servers speak
JSON-RPC 2.0 over stdio or streamable HTTP. This extension sits between
them and translates, so an MCP server needs no host-side support: it is
started once, its tools/list is forwarded as the extension's own tool
list (each exposed as `<server>__<tool>`, the MCP convention), and every
call_tool is forwarded to the matching server's tools/call with the text
content pieces joined.

Configuration lives next to this file in `config.json` (same directory), a
flat map of server entries — the usual `{"mcpServers": {...}}` wrapper is
unwrapped when present:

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

Startup is lazy: a server's tool listing is cached in `cache.json`,
keyed by a hash of its entry, and a warm cache mounts the tools instantly
without spawning the server — the child starts on its first tools/call
instead, so a cold host start touches no MCP child. An entry whose hash
misses (first run, or a changed config) starts right away as before, and
a lazily started server refreshes its cached listing whenever it has
drifted from a fresh tools/list.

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

Deadlines: initialize a server waits the entry's `init_timeout` (10s); a
tools/call waits its `call_timeout` (30s) and then errors the call,
sending `notifications/cancelled` for the id (a stdio server may ignore
it — the id has left the pending map either way, so a late reply is
dropped as unknown).
"""

import fnmatch
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import urllib.error
import urllib.request

INIT_TIMEOUT = 10.0     # seconds: a server's initialize handshake
CALL_TIMEOUT = 30.0     # seconds: one tools/call round
CONFIG_NAME = "config.json"
CACHE_NAME = "cache.json"
RESOURCE_BYTES = 48000   # one rendered resource read: text cut to this size
PROTOCOL_VERSION = "2025-06-18"
# versions the bridge knows how to speak; anything else fails the
# handshake instead of running half-translated
SUPPORTED_VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")
PROTOCOL_VERSION_HEADER = "MCP-Protocol-Version"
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


class StdioTransport:
    """One MCP server child: a locked request pipe and a reader thread
    that routes replies by JSON-RPC id to the waiting caller."""

    def __init__(self, name, spec):
        self.name = name
        self.spec = spec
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

    def close(self):
        if self.proc and self.proc.poll() is None:
            try:
                self.proc.stdin.close()
            except OSError:
                pass
            try:
                self.proc.wait(timeout=2)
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

    def request(self, method, params, timeout):
        """One JSON-RPC round. Returns the result object, or None on
        failure — `last_error_kind` says which: "dead" (the child is gone
        or the round was cut by its death), "timeout", or "error" (the
        server answered with a JSON-RPC error)."""
        self.last_error_kind = "dead"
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
        if not ready.wait(timeout):
            self.last_error_kind = "timeout"
            with self.plock:
                self.pending.pop(rid, None)
            self.notify("notifications/cancelled",
                        {"requestId": rid, "reason": "timeout"})
            return None
        result = slot[0] if slot else None
        if result is None:
            self.last_error_kind = "dead"   # pending failed by the child's death
        if isinstance(result, dict) and "__error__" in result:
            self.last_error_kind = "error"
            log(f"{self.name}: {method} error: {result['__error__']}")
            return None
        return result

    def notify(self, method, params):
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        try:
            with self.wlock:
                self.proc.stdin.write((json.dumps(frame) + "\n").encode())
                self.proc.stdin.flush()
        except (BrokenPipeError, OSError):
            pass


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

    # lifecycle

    def open(self):
        self.url = expand_env(str(self.spec["url"]))
        if not self.url.startswith(("http://", "https://")):
            raise RuntimeError(f"'{self.url}' is not an http(s) url")
        for k, v in (self.spec.get("headers") or {}).items():
            self.headers[str(k)] = expand_env(str(v))

    def close(self):
        """DELETE ends the session, as the spec asks; a server that does
        not implement it is not an error worth surfacing."""
        if not self.session_id:
            return
        req = urllib.request.Request(
            self.url, method="DELETE",
            headers={**self.headers, "Mcp-Session-Id": self.session_id,
                     "User-Agent": USER_AGENT})
        try:
            urllib.request.urlopen(req, timeout=5).close()
        except (urllib.error.URLError, OSError):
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

    def _post(self, frame, timeout, expect_reply):
        headers = dict(self.headers)
        headers["Content-Type"] = "application/json"
        headers["Accept"] = "application/json, text/event-stream"
        headers["User-Agent"] = USER_AGENT
        headers[PROTOCOL_VERSION_HEADER] = self.protocol_version
        if self.session_id:
            headers["Mcp-Session-Id"] = self.session_id
        req = urllib.request.Request(
            self.url, data=json.dumps(frame).encode(), headers=headers,
            method="POST")
        with urllib.request.urlopen(req, timeout=timeout) as r:
            sid = r.headers.get("Mcp-Session-Id")
            if sid:
                self.session_id = sid
            if not expect_reply:
                return None
            ctype = (r.headers.get("Content-Type") or "").split(";")[0].strip().lower()
            if ctype == "text/event-stream":
                return self._sse_reply(r, frame.get("id"))
            body = r.read(8 * 1024 * 1024)
        return json.loads(body) if body.strip() else None

    def _sse_reply(self, stream, rid):
        """Read the response stream until the frame carrying our id shows
        up. Server-initiated notifications are watched for a tools change;
        other server-initiated messages are ignored."""
        data = []
        for line in stream:
            line = line.decode("utf-8", "replace").rstrip("\r\n")
            if not line:
                if data:
                    msg = self._parse("\n".join(data))
                    data = []
                    if isinstance(msg, dict):
                        if msg.get("id") == rid:
                            return msg
                        if msg.get("method") == "notifications/tools/list_changed":
                            self.list_changed = True
                continue
            if line.startswith("data:"):
                data.append(line[5:].lstrip())
        return None

    @staticmethod
    def _parse(text):
        try:
            return json.loads(text)
        except json.JSONDecodeError:
            return None

    def request(self, method, params, timeout):
        """One JSON-RPC round over HTTP. Same contract as the stdio
        transport, plus `last_error_kind`: "session_expired" (a 404 —
        the spec's session-terminated answer), "timeout", "dead", or
        "error"."""
        self.last_error_kind = "error"
        self.next_id += 1
        rid = self.next_id
        frame = {"jsonrpc": "2.0", "id": rid, "method": method,
                 "params": params}
        try:
            reply = self._post(frame, timeout, True)
        except urllib.error.HTTPError as e:
            if e.code == 404:
                self.expired = True      # the session has ended
                self.last_error_kind = "session_expired"
            log(f"{self.name}: {method} failed: HTTP {e.code} {e.reason}")
            return None
        except (urllib.error.URLError, TimeoutError, OSError,
                json.JSONDecodeError, UnicodeDecodeError) as e:
            self.last_error_kind = ("timeout" if isinstance(e, TimeoutError)
                                    else "error")
            log(f"{self.name}: {method} failed: {e}")
            return None
        if not isinstance(reply, dict):
            log(f"{self.name}: {method} returned no reply")
            return None
        if "error" in reply:
            log(f"{self.name}: {method} error: {reply['error']}")
            return None
        return reply.get("result")

    def notify(self, method, params):
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        try:
            self._post(frame, 10.0, False)
        except (urllib.error.URLError, TimeoutError, OSError,
                json.JSONDecodeError, UnicodeDecodeError):
            pass


class Server:
    """One MCP server of either transport: open it, run the MCP handshake,
    then forward requests to it. The transport is picked from the entry —
    `command` spawns a child, `url` speaks HTTP."""

    def __init__(self, name, spec):
        self.name = name
        self.spec = spec
        self.transport = None
        self.slock = threading.Lock()
        self.listing = None      # fresh tools/list of the latest lazy start
        self.has_resources = False   # set by the handshake, or by the cache entry
        self.init_timeout = self._deadline("init_timeout", INIT_TIMEOUT)
        self.call_timeout = self._deadline("call_timeout", CALL_TIMEOUT)

    def _deadline(self, key, default):
        """A per-entry deadline override in seconds; a bad value fails
        loudly instead of silently inheriting the default."""
        value = self.spec.get(key)
        if value is None:
            return default
        if isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0:
            raise RuntimeError(
                f"server '{self.name}': {key} must be a positive number of seconds")
        return float(value)

    def ensure(self):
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
                self.listing = self.start()
                return True
            except RuntimeError as e:
                log(f"server '{self.name}' failed to start: {e}")
                self.stop()
                return False

    def start(self):
        """Connect, initialize, tools/list. Returns the tool list (may be
        empty) or raises with a reason the caller dims."""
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
        else:
            raise RuntimeError("entry needs 'command' (stdio) or 'url' (http)")
        self.transport.open()
        params = {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "yak-mcp-bridge", "version": "1"},
        }
        result = self.transport.request("initialize", params, self.init_timeout)
        if result is None:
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
        self.transport.notify("notifications/initialized", {})
        return self.list_tools()

    def list_tools(self):
        """tools/list following the pagination cursor: a server with more
        tools than fit one page advertises the rest under `nextCursor`, and
        a page that stops early would silently hide them."""
        tools, cursor = [], None
        for _ in range(1000):
            params = {} if cursor is None else {"cursor": cursor}
            page = self.transport.request("tools/list", params, self.init_timeout)
            if not isinstance(page, dict) or not isinstance(page.get("tools"), list):
                raise RuntimeError("tools/list returned a malformed page")
            tools.extend(page["tools"])
            cursor = page.get("nextCursor")
            if cursor is not None and (not isinstance(cursor, str) or not cursor):
                raise RuntimeError("tools/list returned a malformed nextCursor")
            if not cursor:
                return tools
        raise RuntimeError(f"{self.name}: tools/list pagination did not end")

    def list_resources(self):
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
                page = self.transport.request(method, params, self.init_timeout)
                if not isinstance(page, dict) or not isinstance(page.get(key), list):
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

    def read_resource(self, uri):
        """resources/read for one URI; the page shape is validated by the
        caller that renders it."""
        if not getattr(self, "has_resources", False):
            raise RuntimeError(f"{self.name} declares no resources capability")
        if not isinstance(uri, str) or not uri:
            raise RuntimeError("resource uri must be a nonempty string")
        return self.request_retrying("resources/read", {"uri": uri}, self.call_timeout)

    def request(self, method, params, timeout):
        if self.transport is None:
            return None
        return self.transport.request(method, params, timeout)

    def request_retrying(self, method, params, timeout):
        """One request; when the round failed because the child died or
        the HTTP session expired — not when the server was merely slow —
        revive the server and try again, so a reply racing a crash does
        not cost the call. Two revives: a child that dies inside the
        revive window itself (seen on windows, where a freshly respawned
        child can lose the race against its parent's handle teardown) gets
        one more spawn before the call errors loudly."""
        for attempt in range(3):
            result = self.request(method, params, timeout)
            transport = self.transport
            if result is not None or transport is None:
                return result
            kind = getattr(transport, "last_error_kind", "error")
            if kind not in ("dead", "session_expired"):
                return result
            log(f"server '{self.name}' retry {attempt + 1} of {method} gave up: "
                f"{kind}")
            if attempt == 2:
                return result
            log(f"server '{self.name}' {kind}; reviving for a retry of {method}")
            if not self.ensure():
                return None
        return None

    def poll_changed(self):
        """A live server that announced tools/list_changed: re-read the
        listing so the cache can catch up. Returns the fresh listing, or
        None when there was no announcement or the refresh failed."""
        if self.transport is None or self.transport.is_dead():
            return None
        if not self.transport.take_list_changed():
            return None
        try:
            return self.list_tools()
        except RuntimeError as e:
            log(f"{self.name}: tools/list refresh after the change failed: {e}")
            return None

    def notify(self, method, params):
        if self.transport is not None:
            self.transport.notify(method, params)

    def stop(self):
        if self.transport is not None:
            self.transport.close()


def text_of(result):
    """Flatten a tools/call result to text. Text passes through; images
    and audio stay behind as typed markers; a resource_link or an embedded
    resource is rendered by uri and text so the model can follow up through
    the resource tools. structuredContent rides after the content blocks.
    Returns (text, is_error): an isError result keeps its content, since
    the content is what the server wanted the model to see."""
    out = []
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
        elif btype in ("image", "audio"):
            mime = block.get("mimeType")
            out.append(f"[{btype}{f' {mime}' if isinstance(mime, str) else ''} omitted]")
        else:
            out.append(f"[{btype or 'content'}]")
    text = "\n".join(out)
    structured = (result or {}).get("structuredContent")
    if isinstance(structured, (dict, list)):
        piece = json.dumps(structured, ensure_ascii=False)
        if len(piece) > RESOURCE_BYTES:
            piece = piece[:RESOURCE_BYTES] + " …[structuredContent truncated]"
        text = f"{text}\n[structuredContent]\n{piece}" if text else piece
    return text, bool((result or {}).get("isError"))


def load_config():
    """config.json beside this script. Missing file: no servers, no tools —
    the bridge mounts nothing and stays quiet. An `{"mcpServers": {...}}`
    wrapper (the agent-plugins.org shape MCP repos ship) is unwrapped."""
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), CONFIG_NAME)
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


def spec_key(spec):
    """Identity of a server entry: any config change — command, args,
    env, url, tools filter — produces a new hash and invalidates the
    cached listing for that server."""
    blob = json.dumps(spec, sort_keys=True)
    return hashlib.sha256(blob.encode()).hexdigest()


def load_cache():
    """Cached tool listings beside this script. Missing or unreadable
    cache costs nothing: every server just starts eagerly once."""
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), CACHE_NAME)
    try:
        with open(path, encoding="utf-8") as f:
            cache = json.load(f)
    except (OSError, json.JSONDecodeError):
        return {}
    return cache if isinstance(cache, dict) else {}


def save_cache(cache):
    """Write-through with an atomic rename, so a killed bridge never
    leaves a half-written cache behind."""
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), CACHE_NAME)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(cache, f)
    os.replace(tmp, path)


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


def deferred_tools(server):
    """The two schemas a deferred server mounts instead of its real list."""
    return [
        {
            "name": f"{server}__search",
            "description": (
                f"search the {server} MCP server's tools by name or purpose; "
                "run this first, then call what it lists"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "words to match against tool names and descriptions; empty lists everything",
                    },
                    "limit": {
                        "type": "number",
                        "description": "max results (default 8, max 25)",
                    },
                },
            },
            "tier": "exec",
            "server": server,
            "deferred": "search",
        },
        {
            "name": f"{server}__call",
            "description": (
                f"run one {server} MCP tool by name — pass a name from "
                f"{server}__search results and its arguments"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "the MCP-side tool name"},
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
    cfg = load_config()
    cache = load_cache()
    servers = {}
    tools = []
    dirty = False
    cfg_admits = {}
    for name, spec in cfg.items():
        if not isinstance(spec, dict):
            log(f"server '{name}': entry must be an object, skipped")
            continue
        cmd = spec.get("command")
        if cmd is not None and not command_exists(cmd):
            log(f"server '{name}' dropped: command not found: {cmd} — "
                "fix the entry in config.json or reinstall the binary")
            if cache.pop(name, None) is not None:
                dirty = True
            continue
        admit = tool_filter(spec, name)
        cfg_admits[name] = admit
        try:
            srv = Server(name, spec)
        except RuntimeError as e:
            log(str(e))
            continue
        key = spec_key(spec)
        entry = cache.get(name)
        listing = (entry.get("tools")
                   if isinstance(entry, dict) and entry.get("key") == key
                   else None)
        if listing is not None:
            # a warm cache skips the handshake, so the capability rides the
            # entry: the mounted tool set is then the same cold or warm
            srv.has_resources = entry.get("resources") is True
        if listing is None:
            if spec.get("defer") is True:
                # a cold deferred server starts on its first search or call:
                # mounting costs no handshake and no child, and fills the
                # cache then. Its resource capability is not known yet, so
                # the two resource tools mount prospectively and decide at
                # call time.
                servers[name] = srv
                tools.extend(resource_tools(name))
                tools.extend(deferred_tools(name))
                continue
            try:
                listing = srv.start()
            except RuntimeError as e:
                log(f"server '{name}' skipped: {e}")
                srv.stop()
                continue
            cache[name] = {"key": key, "tools": listing, "resources": srv.has_resources}
            dirty = True
        servers[name] = srv
        if getattr(srv, "has_resources", False):
            tools.extend(resource_tools(name))
        if spec.get("defer") is True:
            tools.extend(deferred_tools(name))
            continue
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
        servers[name] = srv
    for stale in [name for name in cache if name not in cfg]:
        cache.pop(stale, None)
        dirty = True
    if dirty:
        save_cache(cache)

    by_tool = {t["name"]: t for t in tools}

    def listed_tools(sname):
        """A deferred server's filtered listing: the live refresh when the
        server happens to be up, else the warm cache. Empty when neither
        has the server at all."""
        admit = cfg_admits.get(sname, lambda _: True)
        srv = servers.get(sname)
        live = srv.listing if srv is not None else None
        entry = cache.get(sname)
        cached = entry.get("tools") if isinstance(entry, dict) else None
        return [t for t in (live or cached or []) if admit(t.get("name"))]

    def is_listed(sname):
        """Whether the server's tool list is known (cache or live): a cold
        deferred server is not, and its first search or call lists it."""
        entry = cache.get(sname)
        if isinstance(entry, dict) and "tools" in entry:
            return True
        srv = servers.get(sname)
        return srv is not None and srv.listing is not None

    def first_listing(sname):
        """The handshake a cold deferred mount skipped, on first use: start,
        tools/list, persist — exactly what a warm entry would have held."""
        srv = servers.get(sname)
        if not srv or not srv.ensure():
            return None
        listing = srv.listing or []
        admit = cfg_admits.get(sname, lambda _: True)
        cache[sname] = {"key": spec_key(srv.spec), "tools": listing,
                        "resources": srv.has_resources}
        save_cache(cache)
        srv.listing = None
        return [t for t in listing if admit(t.get("name"))]

    def reply(obj):
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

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
                reply({"id": mid, "result": {
                    "tools": [{k: v for k, v in t.items()
                               if k not in ("server", "tool")} for t in tools],
                    "commands": [],
                    "events": [],
                }})
                initialized = True
            elif kind == "shutdown":
                break
            elif mid is not None:
                reply({"id": mid, "result": None})
            continue
        if kind == "shutdown":
            break
        elif kind == "call_tool":
            spec = by_tool.get(msg.get("name"))
            if not spec:
                reply({"id": mid, "error": f"unknown tool {msg.get('name')}"})
                continue
            sname = spec["server"]
            deferred = spec.get("deferred")
            if deferred in ("resources", "resource"):
                srv = servers.get(sname)
                if not srv or not srv.ensure():
                    reply({"id": mid, "error": f"mcp server '{sname}' failed to start"})
                    continue
                if deferred == "resources":
                    try:
                        found, templates = srv.list_resources()
                    except RuntimeError as e:
                        reply({"id": mid, "error": str(e)})
                        continue
                    lines = [f"{r.get('uri', '?')} — {((r.get('name') or r.get('description') or '').splitlines() or ['?'])[0][:160]}"
                             for r in found if isinstance(r, dict)]
                    lines += [f"{t.get('uriTemplate', '?')} — template: {((t.get('name') or t.get('description') or '').splitlines() or ['?'])[0][:160]}"
                              for t in templates if isinstance(t, dict)]
                    if not lines:
                        lines = [f"the {sname} server exposes no resources"]
                    reply({"id": mid, "result": "\n".join(lines)})
                    continue
                uri = (msg.get("args") or {}).get("uri")
                try:
                    result = srv.read_resource(uri)
                except RuntimeError as e:
                    reply({"id": mid, "error": str(e)})
                    continue
                if result is None:
                    reply({"id": mid, "error": f"mcp server '{sname}' did not answer"})
                    continue
                text, err = render_resource(result)
                if err is not None:
                    reply({"id": mid, "error": err})
                else:
                    reply({"id": mid, "result": text})
                continue
            if deferred == "search":
                args = msg.get("args") or {}
                query = args.get("query") if isinstance(args.get("query"), str) else ""
                limit = args.get("limit") if isinstance(args.get("limit"), (int, float)) else 8
                limit = max(1, min(int(limit), 25))
                listing = listed_tools(sname)
                if not listing and not is_listed(sname):
                    listing = first_listing(sname) or []
                if query:
                    ranked = sorted(
                        (t for t in listing if search_rank(t, query) > 0),
                        key=lambda t: search_rank(t, query),
                        reverse=True,
                    )
                else:
                    ranked = listing
                shown = ranked[:limit]
                if not shown:
                    reply({"id": mid, "result": (
                        f"no {sname} tool matches {query!r} — search a different word, "
                        "or an empty query lists everything" if query else
                        f"the {sname} server exposes no tools")})
                    continue
                lines = [f"{t.get('name')} — {(t.get('description') or f'{sname} tool {t.get('name')}').splitlines()[0][:160]}"
                         for t in shown]
                more = len(ranked) - len(shown)
                reply({"id": mid, "result": "\n".join(lines) + (
                    f"\n…+{more} more (raise limit or narrow the query)" if more > 0 else "")})
                continue
            if deferred == "call":
                args = msg.get("args") or {}
                tname = args.get("name")
                if not isinstance(tname, str) or not tname:
                    reply({"id": mid, "error": "call needs the tool's name (from search results)"})
                    continue
                prefix = f"{sname}__"
                if tname.startswith(prefix):
                    tname = tname[len(prefix):]
                known = {t.get("name") for t in listed_tools(sname)}
                if not known and not is_listed(sname):
                    known = {t.get("name") for t in (first_listing(sname) or [])}
                if tname not in known:
                    reply({"id": mid, "error": (
                        f"unknown {sname} tool {tname!r} — run {prefix}search first; "
                        "the list drifts with the server")})
                    continue
                call_args = args.get("arguments") if isinstance(args.get("arguments"), dict) else {}
            else:
                tname, call_args = spec["tool"], msg.get("args") or {}
            srv = servers.get(sname)
            if not srv:
                reply({"id": mid, "error": f"server '{sname}' is down"})
                continue
            if not srv.ensure():
                reply({"id": mid,
                       "error": f"mcp server '{sname}' failed to start"})
                continue
            if srv.listing is not None:
                entry = cache.get(srv.name)
                if isinstance(entry, dict) and entry.get("tools") != srv.listing:
                    entry["tools"] = srv.listing
                    save_cache(cache)
                if isinstance(entry, dict):
                    entry["resources"] = srv.has_resources
                srv.listing = None
            result = srv.request_retrying(
                "tools/call",
                {"name": tname, "arguments": call_args},
                srv.call_timeout)
            if result is None:
                reply({"id": mid,
                       "error": f"mcp server '{sname}' did not answer"})
                continue
            text, is_error = text_of(result)
            # an isError result keeps its content as the tool output: the
            # content is the failure the server wanted the model to see
            reply({"id": mid, "result": text})
            if is_error:
                log(f"{sname}__{tname} reported an error")
        elif kind == "interrupt":
            # the host abandoned a call: the transport has already sent
            # notifications/cancelled on its own timeout, so the protocol
            # sends no reply for an interrupt
            pass
        # unknown request types stay silently ignored: the protocol has no
        # reply shape for them
        # a server that announced tools/list_changed between calls: catch
        # the cache up while the server is still warm
        for s in servers.values():
            fresh = s.poll_changed()
            if fresh is not None:
                entry = cache.get(s.name)
                if isinstance(entry, dict) and entry.get("tools") != fresh:
                    entry["tools"] = fresh
                    save_cache(cache)

    for srv in servers.values():
        srv.stop()


if __name__ == "__main__":
    main()
