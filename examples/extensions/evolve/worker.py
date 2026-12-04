"""Bounded child reviews and private, cross-process serialized review state."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

import review

MAX_THREADS = 64
MAX_ROUNDS = 16
MAX_INPUT_TOKENS = 120_000


def private_dir(path):
    path = Path(path)
    if path.is_symlink():
        raise ValueError("refusing symlinked evolve state directory")
    missing, current = [], path
    while not current.exists():
        missing.append(current)
        current = current.parent
    for directory in reversed(missing):
        directory.mkdir(mode=0o700, exist_ok=True)
    if not path.is_dir():
        raise NotADirectoryError(str(path))
    if os.name != "nt":
        os.chmod(path, 0o700)


class ReviewState:
    VERSION = 1

    def __init__(self, path):
        self.path = Path(path)
        self._lock = threading.RLock()

    @contextmanager
    def transaction(self):
        with self._lock:
            private_dir(self.path.parent)
            lock = self.path.with_suffix(".lock")
            deadline = time.monotonic() + 2
            while True:
                try:
                    lock.mkdir(mode=0o700)
                    break
                except FileExistsError:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("evolve state is locked; inspect stale lock: " + str(lock))
                    time.sleep(0.02)
            try:
                yield
            finally:
                lock.rmdir()

    def _load(self):
        if self.path.is_symlink():
            raise ValueError("refusing symlinked evolve state")
        try:
            with self.path.open(encoding="utf-8") as stream:
                data = json.load(stream)
        except FileNotFoundError:
            return {"version": self.VERSION, "threads": {}}
        if (not isinstance(data, dict) or data.get("version") != self.VERSION
                or not isinstance(data.get("threads"), dict)
                or any(not isinstance(entry, dict) for entry in data["threads"].values())):
            raise ValueError("invalid evolve state: " + str(self.path))
        return data

    def _save(self, data):
        fd, temp = tempfile.mkstemp(prefix=".state-", dir=self.path.parent)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as stream:
                json.dump(data, stream, ensure_ascii=False)
                stream.write("\n")
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temp, self.path)
        finally:
            if os.path.exists(temp):
                os.unlink(temp)

    def get(self, thread):
        with self.transaction():
            return self._load()["threads"].get(thread)

    def mark_running(self, thread, turn):
        self.record(thread, turn, "running")

    def record(self, thread, turn, status, text="", error="", child_thread=None, usage=None):
        with self.transaction():
            data = self._load()
            entries = data["threads"]
            if status != "running" and thread in entries and entries[thread].get("last_key") != turn:
                return
            entries[thread] = {
                "last_key": turn, "status": status, "result": text[:4000],
                "error": error[:1500], "updated": time.time(),
                "child_thread": child_thread, "usage": usage or {},
            }
            for key in sorted(entries, key=lambda key: entries[key].get("updated", 0))[:-MAX_THREADS]:
                del entries[key]
            self._save(data)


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
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            self._kill()
            self.outcome = review.ReviewResult("failed", error=str(error))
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
        # Consume both pipes concurrently, but retain only bounded diagnostics
        # and structured outcomes, not streamed reasoning or the full transcript.
        events, errors = [], []
        budget_error = []
        tool_errors = {}

        def read_stdout():
            rounds, inputs = 0, 0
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
                elif kind == "tool_end" and active_tool:
                    if event.get("is_error"):
                        tool_errors[active_tool] = event.get("summary") or "tool failed"
                    else:
                        tool_errors.pop(active_tool, None)
                elif kind == "turn_end":
                    rounds += 1
                    usage = event.get("usage") or {}
                    inputs += usage.get("input", 0) or 0
                    if rounds >= MAX_ROUNDS or inputs > MAX_INPUT_TOKENS:
                        budget_error.append("review exceeded its round/input-token budget")
                        self._kill()
                        return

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
                                   child_thread=found["child_thread"], usage=found["usage"],
                                   returncode=process.returncode, cancelled=self._cancelled.is_set(),
                                   interrupted=found["interrupted"], timed_out=timed_out,
                                   duration=time.monotonic() - started)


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
