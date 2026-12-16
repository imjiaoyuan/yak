#!/usr/bin/env python3
"""collab — project-local collaboration for concurrent yak windows.

Install this file as `<project>/.yak/extensions/collab.py` or
`~/.yak/extensions/collab.py`, then `/reload` or restart yak. State always lives
in `<project>/.yak/extensions/collab/state.sqlite3`; see docs/collab.md for
actions, limits and failure semantics.

The plugin registers one UUID window per resident process, heartbeats in a
background thread, claims exact file paths before `write`/`edit` runs, and
publishes a bounded peer/claim/inbox snapshot through the synchronous
`before_request` hook. Claims are advisory: they are not OS locks, and a
crashed or timed-out tool_call gate fails open in the host.
"""
import hashlib
import json
import os
import sqlite3
import sys
import threading
import time
import uuid

CONTEXT_CAP = 16000  # UTF-8 bytes, under the host's 16 KiB per-section cap
MAX_WINDOWS = 8
MAX_UNREAD = 8
MAX_CLAIMS = 40
MAX_STATUS_CLAIMS = 20
MAX_STATUS_WINDOWS = 20
MAX_PATHS = 32
MAX_MESSAGES = 8
MESSAGE_MAX = 2000
TASK_MAX = 160
BODY_SHOWN = 300
DEFAULT_HEARTBEAT = 5.0
DEFAULT_STALE = 30.0
DB_TIMEOUT = 1.0

SCHEMA = """
CREATE TABLE IF NOT EXISTS windows(
    id TEXT PRIMARY KEY,
    cwd TEXT NOT NULL,
    task TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL,
    pid INTEGER,
    started_at REAL NOT NULL,
    heartbeat_at REAL NOT NULL,
    closed_at REAL
);
CREATE TABLE IF NOT EXISTS claims(
    path TEXT PRIMARY KEY,
    display TEXT NOT NULL,
    window_id TEXT NOT NULL,
    created_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS messages(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_window TEXT NOT NULL,
    to_window TEXT,
    body TEXT NOT NULL,
    created_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS deliveries(
    window_id TEXT NOT NULL,
    message_id INTEGER NOT NULL,
    acked_at REAL,
    PRIMARY KEY(window_id, message_id)
);
CREATE INDEX IF NOT EXISTS deliveries_window ON deliveries(window_id, acked_at);
"""

POLICY = """<collab>
Project-local collaboration is active. Every yak window in this project shares
one board of windows, exact-file claims and messages.

- A file claimed by another window is exclusive: do not edit it. write/edit are
  claimed automatically before the tool runs and held until agent_end; a new
  task clears this window's previous claims. Do not release between edits.
- bash writes are not inferred. Before a bash command that creates, edits or
  deletes files, claim each exact file with collab(action="claim", paths=[...]).
  Directory claims are not supported.
- collab(action="status") shows windows, tasks, claims and unread messages.
  collab(action="send", message=..., target="all"|window) talks to peers.
  Unread messages arrive as bounded user context with durable ids; read the
  full stored body with collab(action="status", ids=[...]) before acking
  clipped text; this also reads archived messages by id. Clear handled
  messages with collab(action="ack", ids=[...]) — delivery alone is not read.
- A stale heartbeat flags a window; it never releases or steals its claims.
  Use collab(action="claim", paths=[...], steal=true) only after confirming
  the holder is stale and its work is not needed.

Claims are advisory coordination, not an OS lock. bash, external edits and
checkpoint undo can bypass them, and a crashed/timed-out tool_call gate fails
open in the host; never treat a claim as write protection.
</collab>"""


class CollabError(Exception):
    """A refusal that must surface as an explicit error reply."""


def now():
    return time.time()


def default_user_dir():
    return os.environ.get("YAK_USER_PATH") or os.path.join(os.path.expanduser("~"), ".yak")


def derive_project_root(cwd, user_dir, plugin_file):
    """Project root: the plugin's project copy wins, else the nearest `.yak`
    above cwd, else cwd. Never uses git."""
    cwd = os.path.realpath(cwd)
    plugin_dir = os.path.realpath(os.path.dirname(plugin_file))
    user_extensions = (
        os.path.realpath(os.path.join(user_dir, "extensions")) if user_dir else None
    )
    is_user_plugin = (
        user_extensions is not None
        and plugin_dir in (user_extensions, os.path.join(user_extensions, "collab"))
    )
    if not is_user_plugin:
        if os.path.basename(plugin_dir) == "collab":
            extensions = os.path.dirname(plugin_dir)
        else:
            extensions = plugin_dir
        yak = os.path.dirname(extensions)
        if os.path.basename(extensions) == "extensions" and os.path.basename(yak) == ".yak":
            return os.path.dirname(yak)
    current = cwd
    while True:
        if os.path.isdir(os.path.join(current, ".yak")):
            return current
        parent = os.path.dirname(current)
        if parent == current:
            return cwd
        current = parent


def canonical(cwd, raw):
    """One key per real file. `~/` expands the way the host expands it;
    realpath resolves `.`/`..`, existing symlinks and the existing parents of
    a file that does not exist yet."""
    if not isinstance(raw, str) or not raw.strip():
        raise CollabError("paths must be non-empty strings")
    if raw.startswith("~/"):
        value = os.path.join(os.path.expanduser("~"), raw[2:])
    elif os.path.isabs(raw):
        value = raw
    else:
        value = os.path.join(cwd, raw)
    return os.path.normcase(os.path.realpath(os.path.abspath(value)))


def native_identity(path):
    try:
        info = os.stat(path)
    except (FileNotFoundError, NotADirectoryError):
        return None
    if info.st_ino == 0:
        return None
    return (info.st_dev, info.st_ino)


def within(path, root):
    try:
        return os.path.commonpath(
            [os.path.normcase(path), os.path.normcase(root)]
        ) == os.path.normcase(root)
    except ValueError:
        return False


def clip(value, limit):
    value = value or ""
    return value if len(value) <= limit else value[: limit - 1] + "…"


def quote(value, limit):
    return clip(" ".join((value or "").split()), limit)


def short(window_id):
    return (window_id or "?")[:8]


def cap_text(text):
    encoded = text.encode("utf-8")
    if len(encoded) <= CONTEXT_CAP:
        return text
    marker = "\n[collab snapshot truncated; use collab status for the rest]"
    limit = max(0, CONTEXT_CAP - len(marker.encode("utf-8")))
    return encoded[:limit].decode("utf-8", "ignore") + marker


class Store:
    """The project's one SQLite file. Every transaction holds an RLock for its
    whole lifetime, so the heartbeat thread cannot interleave a statement on
    the shared connection. BEGIN IMMEDIATE serializes writers across processes;
    the 1s busy timeout leaves time for a gate to answer before the host's 5s
    event deadline."""

    def __init__(self, path):
        self.path = path
        self.lock = threading.RLock()
        directory = os.path.dirname(path)
        os.makedirs(directory, mode=0o700, exist_ok=True)
        if os.name != "nt":
            os.chmod(directory, 0o700)
        descriptor = os.open(path, os.O_CREAT | os.O_RDWR, 0o600)
        os.close(descriptor)
        if os.name != "nt":
            os.chmod(path, 0o600)
        # the restrictive umask must cover connect: SQLite creates the -wal
        # and -shm siblings lazily, so they would otherwise appear 0644
        old_umask = os.umask(0o077) if os.name != "nt" else None
        try:
            self.conn = sqlite3.connect(
                path, timeout=5.0, isolation_level=None, check_same_thread=False
            )
            self.conn.row_factory = sqlite3.Row
            self.conn.execute("PRAGMA journal_mode=WAL")
            self.conn.execute("PRAGMA synchronous=FULL")
            self.conn.executescript(SCHEMA)
            self.conn.execute(f"PRAGMA busy_timeout={int(DB_TIMEOUT * 1000)}")
            self._private()
        except sqlite3.Error as exc:
            raise CollabError(f"cannot open collaboration database {path}: {exc}") from None
        finally:
            if old_umask is not None:
                os.umask(old_umask)

    def _private(self):
        if os.name == "nt":
            return
        for suffix in ("", "-wal", "-shm"):
            path = self.path + suffix
            if os.path.exists(path):
                os.chmod(path, 0o600)

    def close(self):
        with self.lock:
            self.conn.close()

    class _Transaction:
        def __init__(self, store, statement):
            self.store = store
            self.statement = statement

        def __enter__(self):
            self.store.lock.acquire()
            try:
                self.store.conn.execute(self.statement)
            except sqlite3.Error as exc:
                self.store.lock.release()
                raise CollabError(
                    f"collaboration database {self.store.path}: {exc}"
                ) from None
            return self.store.conn

        def __exit__(self, kind, value, traceback):
            try:
                if kind is None:
                    try:
                        self.store.conn.execute("COMMIT")
                    except sqlite3.Error as exc:
                        try:
                            self.store.conn.execute("ROLLBACK")
                        except sqlite3.Error:
                            pass
                        raise CollabError(
                            f"collaboration database {self.store.path}: commit failed: {exc}"
                        ) from None
                else:
                    try:
                        self.store.conn.execute("ROLLBACK")
                    except sqlite3.Error as exc:
                        raise CollabError(
                            f"collaboration database {self.store.path}: rollback failed: {exc}"
                        ) from value
            finally:
                self.store.lock.release()
            return False

    def write(self):
        return Store._Transaction(self, "BEGIN IMMEDIATE")

    def read(self):
        return Store._Transaction(self, "BEGIN")

    def register(self, window_id, cwd, pid, started):
        with self.write() as conn:
            conn.execute(
                "INSERT INTO windows(id,cwd,task,status,pid,started_at,heartbeat_at) "
                "VALUES(?,?,?,?,?,?,?)",
                (window_id, cwd, "", "open", pid, started, started),
            )

    def heartbeat(self, window_id, stamp):
        with self.write() as conn:
            conn.execute(
                "UPDATE windows SET heartbeat_at=? WHERE id=? AND status='open'",
                (stamp, window_id),
            )

    def set_task(self, window_id, task):
        with self.write() as conn:
            conn.execute("UPDATE windows SET task=? WHERE id=?", (task, window_id))

    def close_window(self, window_id, stamp):
        with self.write() as conn:
            conn.execute("DELETE FROM claims WHERE window_id=?", (window_id,))
            conn.execute(
                "UPDATE windows SET status='closed', task='', closed_at=?, "
                "heartbeat_at=? WHERE id=?",
                (stamp, stamp, window_id),
            )

    def release(self, window_id, keys=None):
        with self.write() as conn:
            rows = conn.execute(
                "SELECT path,display FROM claims WHERE window_id=?", (window_id,)
            ).fetchall()
            if keys is None:
                conn.execute("DELETE FROM claims WHERE window_id=?", (window_id,))
                return [row["display"] for row in rows]
            selected = self._matching_claims(conn, window_id, set(keys), False)
            for row in selected:
                conn.execute("DELETE FROM claims WHERE path=?", (row["path"],))
            return [row["display"] for row in selected]

    def _holder(self, row, stamp, stale_seconds):
        if row["status"] is None:
            return {"task": "", "status": "missing", "stale": True}
        stale = row["status"] == "open" and stamp - row["heartbeat_at"] > stale_seconds
        return {
            "task": row["task"] or "",
            "status": "closed" if row["status"] != "open" else (
                "stale" if stale else "live"
            ),
            "stale": stale or row["status"] != "open",
        }

    def _claim_rows(self, conn, window_id, other, limit):
        operator = "<>" if other else "="
        return conn.execute(
            "SELECT c.path,c.display,c.window_id,w.task,w.status,w.heartbeat_at "
            "FROM claims c LEFT JOIN windows w ON w.id=c.window_id "
            f"WHERE c.window_id{operator}? ORDER BY c.display LIMIT ?",
            (window_id, limit),
        ).fetchall()

    def _matching_claims(self, conn, window_id, keys, other):
        """Correctness lookup: exact keys via SQL IN, plus the native identity
        of existing files so case-insensitive/hardlink aliases cannot slip
        past. Never capped."""
        keys = set(keys)
        if not keys:
            return []
        operator = "<>" if other else "="
        ordered = sorted(keys)
        marks = ",".join("?" for _ in ordered)
        select = (
            "SELECT c.path,c.display,c.window_id,w.task,w.status,w.heartbeat_at "
            "FROM claims c LEFT JOIN windows w ON w.id=c.window_id "
            f"WHERE c.window_id{operator}? AND c.path IN ({marks})"
        )
        rows = list(conn.execute(select, (window_id, *ordered)).fetchall())
        found = {row["path"] for row in rows}
        unmatched = keys - found
        if not unmatched:
            return rows
        identities = {value for value in (native_identity(key) for key in unmatched) if value}
        if identities:
            scan = (
                "SELECT c.path,c.display,c.window_id,w.task,w.status,w.heartbeat_at "
                "FROM claims c LEFT JOIN windows w ON w.id=c.window_id "
                f"WHERE c.window_id{operator}?"
            )
            for row in conn.execute(scan, (window_id,)).fetchall():
                if row["path"] in found:
                    continue
                if native_identity(row["path"]) in identities:
                    rows.append(row)
                    found.add(row["path"])
        return rows

    def _blockers(self, conn, window_id, keys, stamp, stale_seconds):
        found = []
        for row in self._matching_claims(conn, window_id, keys, True):
            holder = self._holder(row, stamp, stale_seconds)
            found.append(
                {
                    "key": row["path"],
                    "path": row["display"],
                    "window": row["window_id"],
                    "task": holder["task"],
                    "status": holder["status"],
                    "stale": holder["stale"],
                }
            )
        return found

    def _insert_claim(self, conn, key, display, window_id, stamp):
        try:
            conn.execute(
                "INSERT INTO claims(path,display,window_id,created_at) VALUES(?,?,?,?)",
                (key, display, window_id, stamp),
            )
        except sqlite3.IntegrityError:
            owner = conn.execute(
                "SELECT window_id FROM claims WHERE path=?", (key,)
            ).fetchone()
            if owner is None or owner["window_id"] != window_id:
                raise CollabError(f"claim conflict on {display}") from None

    def auto_claim(self, window_id, key, display, stamp, stale_seconds):
        with self.write() as conn:
            blockers = self._blockers(conn, window_id, {key}, stamp, stale_seconds)
            if blockers:
                return blockers
            if not self._matching_claims(conn, window_id, {key}, False):
                self._insert_claim(conn, key, display, window_id, stamp)
            return []

    def claim(self, window_id, targets, steal, stamp, stale_seconds):
        keys = {key for key, _ in targets}
        with self.write() as conn:
            blockers = self._blockers(conn, window_id, keys, stamp, stale_seconds)
            if blockers and not steal:
                return {"claimed": [], "conflicts": blockers, "steal_refused": []}
            if blockers:
                refused = [row for row in blockers if not row["stale"]]
                if refused:
                    return {"claimed": [], "conflicts": blockers, "steal_refused": refused}
                for row in blockers:
                    conn.execute("DELETE FROM claims WHERE path=?", (row["key"],))
            for key, display in targets:
                if not self._matching_claims(conn, window_id, {key}, False):
                    self._insert_claim(conn, key, display, window_id, stamp)
            return {
                "claimed": [display for _, display in targets],
                "conflicts": blockers,
                "steal_refused": [],
            }

    def _resolve_target(self, conn, from_window, target):
        if target in (None, "", "all", "*"):
            return None
        windows = conn.execute("SELECT id,status FROM windows").fetchall()
        exact = [row for row in windows if row["id"] == target]
        if exact:
            row = exact[0]
        else:
            matches = [row for row in windows if row["id"].startswith(target)]
            if not matches:
                raise CollabError(f'no collaboration window matches "{target}"')
            if len({row["id"] for row in matches}) > 1:
                raise CollabError(
                    f'window prefix "{target}" is ambiguous; pass more characters or "all"'
                )
            row = matches[0]
        if row["id"] == from_window:
            raise CollabError('cannot send a message to yourself; use target="all"')
        if row["status"] != "open":
            raise CollabError(
                f'window {short(row["id"])} is closed; use target="all" or an open window'
            )
        return row["id"]

    def send(self, from_window, body, target, stamp):
        with self.write() as conn:
            to_window = self._resolve_target(conn, from_window, target)
            if to_window is None:
                recipients = [
                    row["id"]
                    for row in conn.execute(
                        "SELECT id FROM windows WHERE status='open' AND id<>?",
                        (from_window,),
                    ).fetchall()
                ]
            else:
                recipients = [to_window]
            cursor = conn.execute(
                "INSERT INTO messages(from_window,to_window,body,created_at) "
                "VALUES(?,?,?,?)",
                (from_window, to_window, body, stamp),
            )
            message_id = cursor.lastrowid
            for recipient in recipients:
                conn.execute(
                    "INSERT OR IGNORE INTO deliveries(window_id,message_id) VALUES(?,?)",
                    (recipient, message_id),
                )
            return {
                "message_id": message_id,
                "target": to_window,
                "recipients": recipients,
            }

    def read_messages(self, message_ids):
        ids = sorted(set(message_ids))
        with self.read() as conn:
            marks = ",".join("?" for _ in ids)
            rows = conn.execute(
                f"SELECT * FROM messages WHERE id IN ({marks}) ORDER BY id", ids
            ).fetchall()
            missing = set(ids) - {row["id"] for row in rows}
            if missing:
                raise CollabError(f"unknown message ids: {sorted(missing)}")
            return [dict(row) for row in rows]

    def ack(self, window_id, message_ids, stamp):
        with self.write() as conn:
            changed = 0
            for message_id in message_ids:
                cursor = conn.execute(
                    "UPDATE deliveries SET acked_at=? WHERE window_id=? "
                    "AND message_id=? AND acked_at IS NULL",
                    (stamp, window_id, message_id),
                )
                changed += cursor.rowcount
            return changed

    def snapshot(
        self, window_id, stamp, stale_seconds, claim_limit, unread_limit, recent_limit
    ):
        with self.read() as conn:
            windows = conn.execute(
                "SELECT * FROM windows WHERE status='open' ORDER BY started_at, id"
            ).fetchall()
            other_claims = self._claim_rows(conn, window_id, True, claim_limit)
            my_claims = self._claim_rows(conn, window_id, False, claim_limit)
            unread = conn.execute(
                "SELECT m.id,m.from_window,m.to_window,m.body,m.created_at "
                "FROM deliveries d JOIN messages m ON m.id=d.message_id "
                "WHERE d.window_id=? AND d.acked_at IS NULL ORDER BY m.id LIMIT ?",
                (window_id, unread_limit),
            ).fetchall()
            recent = conn.execute(
                "SELECT id,from_window,to_window,body,created_at FROM messages "
                "ORDER BY id DESC LIMIT ?",
                (recent_limit,),
            ).fetchall()
            me = conn.execute("SELECT * FROM windows WHERE id=?", (window_id,)).fetchone()
            totals = {
                "open_windows": conn.execute(
                    "SELECT COUNT(*) FROM windows WHERE status='open'"
                ).fetchone()[0],
                "other_windows": conn.execute(
                    "SELECT COUNT(*) FROM windows WHERE status='open' AND id<>?",
                    (window_id,),
                ).fetchone()[0],
                "other_claims": conn.execute(
                    "SELECT COUNT(*) FROM claims WHERE window_id<>?", (window_id,)
                ).fetchone()[0],
                "my_claims": conn.execute(
                    "SELECT COUNT(*) FROM claims WHERE window_id=?", (window_id,)
                ).fetchone()[0],
                "unread": conn.execute(
                    "SELECT COUNT(*) FROM deliveries WHERE window_id=? AND acked_at IS NULL",
                    (window_id,),
                ).fetchone()[0],
            }
            result = {
                "me": dict(me) if me else None,
                "windows": [
                    {
                        "id": row["id"],
                        "cwd": row["cwd"],
                        "task": row["task"],
                        "status": (
                            "live"
                            if stamp - row["heartbeat_at"] <= stale_seconds
                            else "stale"
                        ),
                        "pid": row["pid"],
                        "age": max(0.0, stamp - row["heartbeat_at"]),
                        "started_at": row["started_at"],
                    }
                    for row in windows
                ],
                "claims": [],
                "unread": [dict(row) for row in unread],
                "recent": [dict(row) for row in reversed(recent)],
                "totals": totals,
            }
            for rows in (other_claims, my_claims):
                for row in rows:
                    holder = self._holder(row, stamp, stale_seconds)
                    result["claims"].append(
                        {
                            "key": row["path"],
                            "path": row["display"],
                            "window": row["window_id"],
                            "task": holder["task"],
                            "status": holder["status"],
                            "stale": holder["stale"],
                        }
                    )
            return result


TOOL = {
    "name": "collab",
    "description": (
        "Project-local collaboration board for concurrent yak windows. "
        "action=status shows windows/tasks/claims/messages; status with ids=[...] "
        "reads full archived messages; action=claim "
        "paths=[...] claims exact files (steal=true only for a stale holder); "
        "action=release [paths] drops your claims; action=send message=... "
        "target=all|<window-id-prefix> messages peers; action=ack ids=[...] "
        "clears unread messages. write/edit are claimed automatically for the "
        "current task; claim exact files explicitly before writing through bash."
    ),
    "tier": "write",
    "parameters": {
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["status", "claim", "release", "send", "ack"],
            },
            "paths": {"type": "array", "items": {"type": "string"}},
            "message": {"type": "string"},
            "target": {
                "type": "string",
                "description": "all (default) or a window id/prefix",
            },
            "steal": {
                "type": "boolean",
                "description": "take over a stale holder's exact-file claim",
            },
            "ids": {"type": "array", "items": {"type": "integer"}},
        },
        "required": ["action"],
        "additionalProperties": False,
    },
}


class Engine:
    def __init__(
        self,
        project_root,
        cwd,
        plugin_file,
        user_dir=None,
        window_id=None,
        start_heartbeat=True,
        heartbeat_seconds=None,
        stale_seconds=None,
    ):
        def canonical_root(value):
            return os.path.normcase(os.path.realpath(value))

        self.project_root = canonical_root(project_root)
        self.cwd = canonical_root(cwd)
        self.user_dir = (
            canonical_root(user_dir) if user_dir else canonical_root(default_user_dir())
        )
        self.plugin_path = canonical_root(plugin_file)
        self.state_dir = canonical_root(
            os.path.join(self.project_root, ".yak", "extensions", "collab")
        )
        self.db_path = os.path.join(self.state_dir, "state.sqlite3")
        self.window_id = window_id or str(uuid.uuid4())
        self.heartbeat_seconds = heartbeat_seconds or DEFAULT_HEARTBEAT
        self.stale_seconds = stale_seconds or DEFAULT_STALE
        if self.stale_seconds <= self.heartbeat_seconds:
            raise CollabError("stale interval must be longer than the heartbeat interval")
        self._last_snapshot = None
        self._stop = threading.Event()
        self._thread = None
        self._closed = False
        self._state_lock = threading.Lock()
        self._heartbeat_failures = 0
        self._heartbeat_error = None
        self.store = Store(self.db_path)
        try:
            self.store.register(self.window_id, self.cwd, os.getpid(), now())
        except BaseException:
            self.store.close()
            raise
        if start_heartbeat:
            self._thread = threading.Thread(
                target=self._heartbeat_loop, name="collab-heartbeat", daemon=True
            )
            self._thread.start()

    @classmethod
    def from_initialize(cls, params):
        cwd = params.get("cwd") or os.getcwd()
        user_dir = params.get("user_dir") or default_user_dir()
        project_root = derive_project_root(cwd, user_dir, __file__)
        return cls(project_root, cwd, __file__, user_dir)

    def _heartbeat_loop(self):
        while not self._stop.wait(self.heartbeat_seconds):
            try:
                self.store.heartbeat(self.window_id, now())
            except Exception as exc:
                with self._state_lock:
                    self._heartbeat_failures += 1
                    self._heartbeat_error = str(exc)
                sys.stderr.write(f"collab: heartbeat failed: {exc}\n")
            else:
                with self._state_lock:
                    self._heartbeat_failures = 0
                    self._heartbeat_error = None

    def _heartbeat_problem(self):
        with self._state_lock:
            if self._heartbeat_failures >= 2:
                return self._heartbeat_error or "heartbeat failed repeatedly"
        return None

    def initialize_result(self):
        return {
            "tools": [TOOL],
            "commands": ["collab"],
            "events": ["agent_start", "agent_end", "tool_call", "before_request"],
            "system": POLICY,
        }

    def close(self):
        if self._closed:
            return
        self._closed = True
        self._stop.set()
        if self._thread is not None and self._thread.is_alive():
            self._thread.join(timeout=max(2.0, self.heartbeat_seconds * 3))
        try:
            self.store.close_window(self.window_id, now())
        finally:
            self.store.close()

    def _display(self, path):
        try:
            relative = os.path.relpath(path, self.project_root)
        except ValueError:
            return path
        if relative == ".." or relative.startswith(".." + os.sep):
            return path
        return relative.replace(os.sep, "/")

    def _inside_project(self, path):
        return within(path, self.project_root)

    def _protected(self, path):
        return path == self.plugin_path or within(path, self.state_dir)

    def _claim_targets(self, cwd, raw_paths):
        if not isinstance(raw_paths, list) or not raw_paths:
            raise CollabError("paths must be a non-empty array of exact file paths")
        if len(raw_paths) > MAX_PATHS:
            raise CollabError(f"at most {MAX_PATHS} paths per claim")
        targets, seen = [], set()
        for raw in raw_paths:
            key = canonical(cwd, raw)
            if not self._inside_project(key):
                raise CollabError(f"refusing to claim a path outside the project: {raw}")
            if self._protected(key):
                raise CollabError(
                    f"refusing to claim the collaboration plugin's own files: {raw}"
                )
            if os.path.isdir(key):
                raise CollabError(
                    f"directory claims are not supported; claim exact files: {raw}"
                )
            if key in seen:
                continue
            seen.add(key)
            targets.append((key, clip(self._display(key), 300)))
        return targets

    def gate(self, tool, args, cwd):
        if tool not in ("write", "edit") or not isinstance(args, dict):
            return None
        raw = args.get("path")
        if not isinstance(raw, str) or not raw.strip():
            return None
        problem = self._heartbeat_problem()
        if problem:
            return {
                "decision": "deny",
                "reason": (
                    f"collab: heartbeat is failing ({problem}); refusing the edit "
                    "because peer state cannot be trusted"
                ),
            }
        try:
            key = canonical(cwd, raw)
            if not self._inside_project(key) or self._protected(key):
                return None
            if os.path.isdir(key):
                return None
            blockers = self.store.auto_claim(
                self.window_id,
                key,
                clip(self._display(key), 300),
                now(),
                self.stale_seconds,
            )
            if not blockers:
                return None
            details = []
            for row in blockers:
                task = quote(row["task"], TASK_MAX) or "no task"
                hint = (
                    "the holder is stale; if its work is no longer needed, reclaim "
                    f'explicitly with collab(action="claim", paths=["{row["path"]}"], '
                    "steal=true)"
                    if row["stale"]
                    else f'send window {short(row["window"])} a message or wait for release'
                )
                details.append(
                    f'{row["path"]} is held by window {short(row["window"])} '
                    f'({row["status"]}, task: {task}); {hint}'
                )
            return {
                "decision": "deny",
                "reason": "collab: " + " | ".join(details),
            }
        except Exception as exc:
            return {
                "decision": "deny",
                "reason": (
                    f"collab: claim check failed ({exc}); refusing the edit while "
                    "collaboration state is unavailable"
                ),
            }

    def before_request(self, context):
        problem = self._heartbeat_problem()
        if problem:
            raise CollabError(
                f"collab heartbeat is failing ({problem}); refusing the request "
                "because collaboration state cannot be trusted"
            )
        stamp = now()
        data = self.store.snapshot(
            self.window_id,
            stamp,
            self.stale_seconds,
            MAX_CLAIMS,
            MAX_UNREAD,
            MAX_MESSAGES,
        )
        other_windows = [row for row in data["windows"] if row["id"] != self.window_id]
        # live peers first, then newest; old stale windows must not crowd
        # current neighbours out of the bounded snapshot
        other_windows.sort(
            key=lambda row: (0 if row["status"] == "live" else 1, -row["started_at"])
        )
        shown_windows = other_windows[:MAX_WINDOWS]
        other_claims = [
            row for row in data["claims"] if row["window"] != self.window_id
        ][:MAX_CLAIMS]
        mine = sorted(row["path"] for row in data["claims"] if row["window"] == self.window_id)
        unread = data["unread"][:MAX_UNREAD]
        payload = {
            "windows": [
                {
                    "id": row["id"],
                    "cwd": self._display(row["cwd"]),
                    "task": row["task"],
                    "status": row["status"],
                }
                for row in shown_windows
            ],
            "claims": [
                {
                    "path": row["path"],
                    "window": row["window"],
                    "task": row["task"],
                    "status": row["status"],
                }
                for row in other_claims
            ],
            "mine": mine,
            "unread": [
                {
                    "id": row["id"],
                    "from": row["from_window"],
                    "to": row["to_window"],
                    "body": row["body"],
                }
                for row in unread
            ],
            "more": {
                "windows": max(
                    0, data["totals"]["other_windows"] - len(shown_windows)
                ),
                "claims": max(
                    0, data["totals"]["other_claims"] - len(other_claims)
                ),
                "mine": max(0, data["totals"]["my_claims"] - len(mine)),
                "unread": max(0, data["totals"]["unread"] - len(unread)),
            },
        }
        signature = hashlib.sha256(
            json.dumps(
                {key: value for key, value in payload.items() if key != "mine"},
                sort_keys=True,
                ensure_ascii=False,
            ).encode("utf-8")
        ).hexdigest()
        if signature == self._last_snapshot:
            return None
        text = self._render_snapshot(payload)
        self._last_snapshot = signature
        return {"context": cap_text(text)}

    def _render_snapshot(self, payload):
        lines = []
        if payload["unread"]:
            lines.append("unread messages:")
            for row in payload["unread"]:
                target = "all" if row["to"] is None else short(row["to"])
                body = quote(row["body"], BODY_SHOWN)
                clipped = " [clipped; full text via collab status]" if len(row["body"]) > BODY_SHOWN else ""
                lines.append(
                    f'- #{row["id"]} from {short(row["from"])} to {target}: {body}{clipped}'
                )
        if payload["more"]["unread"]:
            lines.append(
                f'… {payload["more"]["unread"]} more unread; use collab status'
            )
        if payload["windows"]:
            lines.append("other windows:")
            for row in payload["windows"]:
                task = quote(row["task"], TASK_MAX) or "idle"
                lines.append(
                    f'- {short(row["id"])} in {row["cwd"]} [{row["status"]}] task: {task}'
                )
        if payload["more"]["windows"]:
            lines.append(
                f'… {payload["more"]["windows"]} more windows; use collab status'
            )
        if payload["claims"]:
            lines.append("files claimed by others:")
            for row in payload["claims"]:
                task = quote(row["task"], TASK_MAX) or "idle"
                lines.append(
                    f'- {row["path"]} held by {short(row["window"])} '
                    f'[{row["status"]}] task: {task}'
                )
        if payload["more"]["claims"]:
            lines.append(
                f'… {payload["more"]["claims"]} more claims; use collab status'
            )
        if payload["mine"]:
            lines.append("your claims: " + ", ".join(payload["mine"]))
        if payload["more"]["mine"]:
            lines.append(
                f'… {payload["more"]["mine"]} more of your claims; use collab status'
            )
        if not lines:
            lines.append("no other windows, claims or unread messages.")
        return "<collab>\n" + "\n".join(lines) + "\n</collab>"

    def status_data(self, context):
        stamp = now()
        data = self.store.snapshot(
            self.window_id,
            stamp,
            self.stale_seconds,
            MAX_STATUS_CLAIMS,
            MAX_UNREAD,
            MAX_MESSAGES,
        )
        totals = data["totals"]
        return {
            "project": self.project_root,
            "window": self.window_id,
            "stale_after_seconds": self.stale_seconds,
            "heartbeat_error": self._heartbeat_problem(),
            "windows": [
                {
                    "id": row["id"],
                    "cwd": self._display(row["cwd"]),
                    "task": row["task"],
                    "status": row["status"],
                    "age_seconds": round(row["age"], 1),
                    "pid": row["pid"],
                }
                for row in sorted(
                    data["windows"],
                    key=lambda row: (
                        0 if row["status"] == "live" else 1,
                        -row["started_at"],
                    ),
                )[:MAX_STATUS_WINDOWS]
            ],
            "claims": [
                {
                    "path": row["path"],
                    "window": row["window"],
                    "task": row["task"],
                    "status": row["status"],
                    "yours": row["window"] == self.window_id,
                }
                for row in data["claims"]
            ],
            "unread": [
                {
                    "id": row["id"],
                    "from": row["from_window"],
                    "to": row["to_window"],
                    "body": row["body"],
                    "created_at": row["created_at"],
                }
                for row in data["unread"]
            ],
            "recent_messages": [
                {
                    "id": row["id"],
                    "from": row["from_window"],
                    "to": row["to_window"],
                    "body": quote(row["body"], BODY_SHOWN),
                    "created_at": row["created_at"],
                }
                for row in data["recent"]
            ],
            "totals": totals,
            "truncated": {
                "claims": max(
                    0, totals["other_claims"] + totals["my_claims"] - len(data["claims"])
                ),
                "unread": max(0, totals["unread"] - len(data["unread"])),
                "windows": max(
                    0,
                    totals["open_windows"]
                    - min(len(data["windows"]), MAX_STATUS_WINDOWS),
                ),
            },
        }

    def render_status(self, context):
        data = self.status_data(context)
        lines = [f'collab project {data["project"]} window {short(data["window"])}']
        if data["heartbeat_error"]:
            lines.append(f'heartbeat failing: {data["heartbeat_error"]}')
        if not data["windows"] and not data["claims"] and not data["recent_messages"]:
            return lines[0] + "\nno windows, claims or messages"
        lines.append("windows:")
        for row in data["windows"]:
            task = quote(row["task"], TASK_MAX) or "idle"
            marker = " (you)" if row["id"] == data["window"] else ""
            lines.append(
                f'  {short(row["id"])} [{row["status"]}] {row["cwd"]} '
                f'{int(row["age_seconds"])}s task: {task}{marker}'
            )
        if data["truncated"]["windows"]:
            lines.append(f'  … {data["truncated"]["windows"]} more windows')
        lines.append("claims:" if data["claims"] else "claims: none")
        for row in data["claims"]:
            task = quote(row["task"], TASK_MAX) or "idle"
            marker = " (you)" if row["yours"] else ""
            lines.append(
                f'  {row["path"]} <- {short(row["window"])} '
                f'[{row["status"]}] task: {task}{marker}'
            )
        if data["truncated"]["claims"]:
            lines.append(f'  … {data["truncated"]["claims"]} more claims')
        if data["unread"]:
            lines.append("unread messages:")
            for row in data["unread"]:
                target = "all" if row["to"] is None else short(row["to"])
                lines.append(
                    f'  #{row["id"]} from {short(row["from"])} to {target}: {row["body"]}'
                )
        if data["truncated"]["unread"]:
            lines.append(f'  … {data["truncated"]["unread"]} more unread')
        if data["recent_messages"]:
            lines.append("recent messages:")
            for row in data["recent_messages"]:
                target = "all" if row["to"] is None else short(row["to"])
                lines.append(
                    f'  #{row["id"]} from {short(row["from"])} to {target}: '
                    f'{quote(row["body"], BODY_SHOWN)}'
                )
        return "\n".join(lines)

    def tool(self, args, context):
        if not isinstance(args, dict):
            raise CollabError("arguments must be an object")
        action = args.get("action")
        if action not in ("status", "claim", "release", "send", "ack"):
            raise CollabError("action must be status, claim, release, send or ack")
        cwd = os.path.realpath(context.get("cwd") or self.cwd)
        if action == "status":
            if "ids" in args:
                ids = args["ids"]
                if (not isinstance(ids, list) or not ids or len(ids) > MAX_UNREAD
                        or any(type(value) is not int or value <= 0 for value in ids)):
                    raise CollabError(f"status ids must contain 1 to {MAX_UNREAD} positive message integers")
                return json.dumps(self.store.read_messages(ids), ensure_ascii=False, indent=1)
            return json.dumps(self.status_data(context), ensure_ascii=False, indent=1)
        if action == "claim":
            targets = self._claim_targets(cwd, args.get("paths"))
            steal = args.get("steal", False)
            if not isinstance(steal, bool):
                raise CollabError("steal must be a boolean")
            result = self.store.claim(
                self.window_id, targets, steal, now(), self.stale_seconds
            )
            if result["steal_refused"]:
                rows = "; ".join(
                    f'{row["path"]} held by {short(row["window"])} ({row["status"]})'
                    for row in result["steal_refused"]
                )
                raise CollabError(f"cannot steal a live claim: {rows}")
            if result["conflicts"] and not steal:
                rows = "; ".join(
                    f'{row["path"]} held by {short(row["window"])} '
                    f'({row["status"]}, task: {quote(row["task"], TASK_MAX) or "idle"})'
                    for row in result["conflicts"]
                )
                raise CollabError(
                    f"claim refused: {rows}. Coordinate, or pass steal=true only "
                    "if the holder is stale"
                )
            return "claimed " + ", ".join(result["claimed"])
        if action == "release":
            raw_paths = args.get("paths")
            keys = None
            if raw_paths is not None:
                if not isinstance(raw_paths, list) or not raw_paths:
                    raise CollabError("release paths must be a non-empty array")
                if len(raw_paths) > MAX_PATHS:
                    raise CollabError(f"at most {MAX_PATHS} paths per release")
                keys = [canonical(cwd, raw) for raw in raw_paths]
            released = self.store.release(self.window_id, keys)
            if not released:
                raise CollabError(
                    "nothing released: no matching claim owned by this window"
                )
            return "released " + ", ".join(released)
        if action == "send":
            body = args.get("message")
            if not isinstance(body, str) or not body.strip():
                raise CollabError("message must be a non-empty string")
            if len(body) > MESSAGE_MAX:
                raise CollabError(f"message is longer than {MESSAGE_MAX} characters")
            target = args.get("target")
            if target is not None and not isinstance(target, str):
                raise CollabError("target must be a window id/prefix, or all")
            result = self.store.send(self.window_id, body, target, now())
            where = "all" if result["target"] is None else short(result["target"])
            recipients = (
                ", ".join(short(value) for value in result["recipients"]) or "nobody"
            )
            return (
                f'sent message #{result["message_id"]} to {where} '
                f"(delivered to: {recipients})"
            )
        ids = args.get("ids")
        if not isinstance(ids, list) or not ids or any(type(value) is not int for value in ids):
            raise CollabError("ack requires ids: a non-empty array of message integers")
        changed = self.store.ack(self.window_id, ids, now())
        return f"acknowledged {changed} of {len(set(ids))} message(s)"

    def event(self, name, params, context):
        cwd = os.path.realpath(context.get("cwd") or self.cwd)
        if name == "agent_start":
            task = params.get("task")
            if not isinstance(task, str):
                raise CollabError("agent_start task must be a string")
            self.store.release(self.window_id, None)
            self.store.set_task(self.window_id, quote(task, TASK_MAX))
            return None
        if name == "agent_end":
            self.store.release(self.window_id, None)
            self.store.set_task(self.window_id, "")
            return None
        if name == "tool_call":
            tool = params.get("tool")
            args = params.get("args")
            return self.gate(tool, args if isinstance(args, dict) else {}, cwd)
        if name == "before_request":
            if not isinstance(params, dict) or "turn" not in params:
                raise CollabError("before_request params must contain turn")
            return self.before_request(context)
        return None


def reply(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False, allow_nan=False) + "\n")
    sys.stdout.flush()


def run():
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    engine = None
    try:
        for line in sys.stdin:
            try:
                request = json.loads(line)
            except json.JSONDecodeError as exc:
                sys.stderr.write(f"collab: invalid protocol line: {exc}\n")
                continue
            kind = request.get("type")
            if kind == "shutdown":
                break
            identifier = request.get("id")
            try:
                if kind == "initialize":
                    engine = Engine.from_initialize(request.get("params") or {})
                    result = engine.initialize_result()
                elif engine is None:
                    raise CollabError("collab was not initialized")
                elif kind == "call_tool":
                    if request.get("name") != "collab":
                        raise CollabError(f'unknown tool "{request.get("name")}"')
                    result = engine.tool(
                        request.get("args") or {}, request.get("context") or {}
                    )
                elif kind == "run_command":
                    if request.get("name") != "collab":
                        raise CollabError(f'unknown command "{request.get("name")}"')
                    result = engine.render_status(request.get("context") or {})
                elif kind == "event":
                    result = engine.event(
                        request.get("name"),
                        request.get("params") or {},
                        request.get("context") or {},
                    )
                elif kind == "interrupt":
                    continue
                else:
                    continue
                reply({"id": identifier, "result": result})
            except Exception as exc:
                sys.stderr.write(f"collab: {exc}\n")
                if kind == "event" and request.get("name") == "tool_call":
                    reply(
                        {
                            "id": identifier,
                            "result": {
                                "decision": "deny",
                                "reason": (
                                    f"collab: claim check failed ({exc}); refusing "
                                    "the call while collaboration state is unavailable"
                                ),
                            },
                        }
                    )
                else:
                    reply({"id": identifier, "error": str(exc)})
    finally:
        if engine is not None:
            engine.close()


if __name__ == "__main__":
    run()
