"""Bounded child reviews and private, cross-process serialized review state."""

import json
import os
import signal
import subprocess
import sys
import traceback
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from _learning import storage  # noqa: E402

import review  # noqa: E402

MAX_THREADS = 64
MAX_ROUNDS = 16
MAX_INPUT_TOKENS = 120_000
# a running claim older than this is a crash leftover (main.py's
# BACKGROUND_TIMEOUT * 2) and may be stolen
STALE_RUNNING = 600


class ReviewState:
    """One bounded result per thread, under an OS advisory lock: a crash
    releases the lock, and two yak processes can never both claim a turn."""

    VERSION = 1

    def __init__(self, path):
        self.path = path
        self._lock = threading.RLock()

    def transaction(self):
        storage.private_dir(self._dir())
        return storage.locked(self.path, timeout=10.0)

    def _dir(self):
        return os.path.dirname(self.path)

    def _load(self):
        if os.path.islink(self.path):
            raise ValueError("refusing symlinked evolve state")
        try:
            with open(self.path, encoding="utf-8") as stream:
                data = json.load(stream)
        except FileNotFoundError:
            return {"version": self.VERSION, "threads": {}}
        if (not isinstance(data, dict) or data.get("version") != self.VERSION
                or not isinstance(data.get("threads"), dict)
                or any(not isinstance(entry, dict) for entry in data["threads"].values())):
            raise ValueError("invalid evolve state: " + str(self.path))
        return data

    def _save(self, data):
        payload = json.dumps(data, ensure_ascii=False) + "\n"
        storage.atomic_write(self.path, payload.encode("utf-8"))

    def _prune(self, entries):
        for key in sorted(entries, key=lambda key: entries[key].get("updated", 0))[:-MAX_THREADS]:
            del entries[key]

    def get(self, thread):
        with self.transaction(), self._lock:
            return self._load()["threads"].get(thread)

    def claim(self, thread, turn):
        """Atomically take this turn: False when it is already reviewed or
        freshly running (this process or another one). A running entry older
        than STALE_RUNNING is a crash leftover and is stolen."""
        with self.transaction(), self._lock:
            entries = self._load()["threads"]
            entry = entries.get(thread)
            if entry:
                if entry.get("last_key") == turn:
                    return False
                if entry.get("status") == "running":
                    if time.time() - entry.get("updated", 0) <= STALE_RUNNING:
                        return False
                    print("evolve: stealing stale running claim on %s (age %.0fs)"
                          % (thread, time.time() - entry.get("updated", 0)),
                          file=sys.stderr, flush=True)
            entries[thread] = self._entry(turn, "running")
            self._prune(entries)
            self._save({"version": self.VERSION, "threads": entries})
            return True

    def mark_running(self, thread, turn):
        with self.transaction(), self._lock:
            entries = self._load()["threads"]
            entries[thread] = self._entry(turn, "running")
            self._prune(entries)
            self._save({"version": self.VERSION, "threads": entries})

    def record(self, thread, turn, status, text="", error="", child_thread=None, usage=None):
        with self.transaction(), self._lock:
            entries = self._load()["threads"]
            if thread in entries and entries[thread].get("last_key") != turn:
                return
            entries[thread] = self._entry(turn, status, text, error, child_thread, usage)
            self._prune(entries)
            self._save({"version": self.VERSION, "threads": entries})

    @staticmethod
    def _entry(turn, status, text="", error="", child_thread=None, usage=None):
        return {
            "last_key": turn, "status": status, "result": (text or "")[:4000],
            "error": (error or "")[:1500], "updated": time.time(),
            "child_thread": child_thread, "usage": usage or {},
        }


def kill_tree(process):
    if process.poll() is not None and os.name == "nt":
        return
    try:
        if os.name == "nt":
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2)
        else:
            os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


class ChildReview:
    def __init__(self, key, turn, argv, env, timeout, on_done, cwd=None):
        self.key, self.turn = key, turn
        self.argv, self.env, self.cwd = argv, env, cwd
        self.timeout, self.on_done = timeout, on_done
        self._process = None
        self._lock = threading.Lock()
        self._cancelled = threading.Event()
        self._done = threading.Event()
        self._cancel_reason = ""
        self.outcome = None

    def start(self):
        threading.Thread(target=self._run, name="evolve-review", daemon=True).start()

    def wait(self, timeout=None):
        self._done.wait(timeout)
        return self.outcome

    def _kill(self):
        with self._lock:
            if self._process is not None:
                kill_tree(self._process)

    def cancel(self, reason="superseded"):
        self._cancel_reason = reason
        self._cancelled.set()
        self._kill()
        self._done.wait(0.15)
        return self.outcome

    def _run(self):
        started = time.monotonic()
        try:
            self.outcome = self._execute(started)
        except Exception as error:  # a crashed worker must not read as "never ran"
            self._kill()
            where = traceback.extract_tb(sys.exc_info()[2]).tolist()
            origin = " at %s:%d in %s" % (where[-1].filename, where[-1].lineno, where[-1].name) if where else ""
            self.outcome = review.ReviewResult(
                "failed", error="the review worker crashed: %r%s" % (error, origin))
        try:
            self.on_done(self, self.outcome)
        finally:
            self._done.set()

    def _execute(self, started):
        with self._lock:
            if self._cancelled.is_set():
                return review.ReviewResult("cancelled", error=self._cancel_reason, cancelled=True)
            self._process = subprocess.Popen(
                self.argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, encoding="utf-8", errors="replace",
                env=self.env, cwd=self.cwd, start_new_session=os.name != "nt",
            )
            process = self._process
        # Consume both pipes concurrently; keep structured outcomes, bounded
        # diagnostics and the cumulative usage, never the streamed transcript.
        events, errors = [], []
        budget_error = []
        tool_errors = {}
        rounds = {"count": 0, "armed": False}

        def budget_trip(reason):
            if not budget_error:
                budget_error.append(reason)
            self._kill()

        def read_stdout():
            used = {"input": 0, "output": 0, "cached": 0, "cached_write": 0}
            active_tool = None
            for line in process.stdout:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(event, dict):
                    continue
                kind = event.get("type")
                if kind in ("session", "result", "error"):
                    events.append(line)
                elif kind == "tool_start":
                    active_tool = event.get("name")
                    # a tool call after the final round means one more
                    # provider request is coming: the budget is spent
                    if rounds["armed"]:
                        budget_trip("review exceeded its %d-round budget" % MAX_ROUNDS)
                        return
                elif kind == "tool_end" and active_tool:
                    if event.get("is_error"):
                        tool_errors[active_tool] = event.get("summary") or "tool failed"
                    else:
                        tool_errors.pop(active_tool, None)
                elif kind == "turn_end":
                    rounds["count"] += 1
                    usage = event.get("usage") or {}
                    for field in used:
                        used[field] += usage.get(field) or 0
                    events.append(json.dumps({"type": "usage", "usage": dict(used)}) + "\n")
                    inputs = used.get("input", 0) or 0
                    if rounds["count"] > MAX_ROUNDS or inputs > MAX_INPUT_TOKENS:
                        budget_trip(
                            "review exceeded its round/input-token budget "
                            "(%d rounds, %d input tokens)" % (rounds["count"], inputs)
                        )
                        return
                    if rounds["count"] >= MAX_ROUNDS:
                        # the round that lands ON the cap may still finish
                        # cleanly; only a further request is a violation
                        rounds["armed"] = True

        def read_stderr():
            for line in process.stderr:
                errors.append(line[-1500:])
                del errors[:-20]

        readers = [threading.Thread(target=read_stdout, daemon=True),
                   threading.Thread(target=read_stderr, daemon=True)]
        for reader in readers:
            reader.start()
        timed_out = False
        try:
            process.wait(timeout=self.timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            self._kill()
            process.wait(timeout=2)
        # A review may have resident extension grandchildren. Reap their group
        # even if the yak process itself has already exited.
        self._kill()
        for reader in readers:
            reader.join(timeout=2)
        for pipe in (process.stdout, process.stderr):
            pipe.close()
        found = review.parse_events("".join(events))
        usage = found["usage"] or _cumulative_usage(events)
        status, error = "ok", ""
        if self._cancelled.is_set():
            status, error = "cancelled", self._cancel_reason
        elif timed_out:
            status, error = "timeout", "review timed out after %ss" % self.timeout
        elif budget_error:
            status, error = "failed", budget_error[0]
        elif found["interrupted"]:
            status, error = "interrupted", "review child was interrupted"
        elif found["error"]:
            status, error = "failed", found["error"]
        elif tool_errors:
            status, error = "failed", "unresolved review tool errors: " + repr(tool_errors)
        elif process.returncode != 0:
            status, error = "failed", "review child exited with status %s" % process.returncode
        elif not found["result_seen"]:
            status, error = "failed", "review child produced no result"
        if error and errors:
            error += "\n" + "".join(errors)[-1500:]
        return review.ReviewResult(status, text=found["text"] or "", error=error,
                                   child_thread=found["child_thread"], usage=usage,
                                   returncode=process.returncode, cancelled=self._cancelled.is_set(),
                                   interrupted=found["interrupted"], timed_out=timed_out,
                                   duration=time.monotonic() - started)


def _cumulative_usage(events):
    """The summed turn_end usage lines the reader appended, so a cancelled or
    budget-tripped review still reports what it spent."""
    for line in reversed(events):
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if isinstance(event, dict) and event.get("type") == "usage":
            return event.get("usage") or {}
    return {}


class WorkerManager:
    def __init__(self, on_done):
        self.on_done = on_done
        self._lock = threading.RLock()
        self._workers = {}

    def start(self, key, turn, argv, env, timeout, cwd=None):
        with self._lock:
            previous = self._workers.get(key)
            if previous:
                previous.cancel("superseded by a new review")
            child = ChildReview(key, turn, argv, env, timeout, self._finished, cwd)
            self._workers[key] = child
            child.start()
            return child

    def _finished(self, child, outcome):
        with self._lock:
            if self._workers.get(child.key) is not child:
                return
            self._workers.pop(child.key)
        try:
            self.on_done(child.key, child.turn, outcome)
        except (ValueError, OSError, RuntimeError) as error:
            print("evolve: cannot record review: " + str(error), file=sys.stderr, flush=True)

    def cancel(self, key, reason):
        with self._lock:
            child = self._workers.get(key)
        if child:
            return child.cancel(reason)
        return None

    def cancel_all(self, reason):
        with self._lock:
            children = list(self._workers.values())
        for child in children:
            child.cancel(reason)

    def running(self, key):
        with self._lock:
            return key in self._workers

    def run_blocking(self, key, turn, argv, env, timeout, wait, cwd=None):
        child = self.start(key, turn, argv, env, timeout, cwd)
        outcome = child.wait(wait)
        if outcome is None:
            child.cancel("manual review exceeded its %ss wait" % wait)
            return review.ReviewResult("timeout", error="manual review wait expired")
        return outcome
