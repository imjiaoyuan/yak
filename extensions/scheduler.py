#!/usr/bin/env python3
# A cron for yak: schedules in
# `~/.yak/extensions/scheduler/schedules.json` fire standalone `yak -p` runs
# in the background when due, each writing its transcript to
# `~/.yak/extensions/scheduler/logs/<name>-<stamp>.log` (0600, like
# everything else here). The shape other harnesses call scheduled tasks.
# A pre-layout `~/.yak/schedules.json` and `~/.yak/scheduler-logs/` are
# moved into the plugin home once, on first start.
#
#   [
#     {"name": "nightly-standup", "at": "09:00", "prompt": "summarize yesterday's commits in this repo", "cwd": "~/work/yak"},
#     {"name": "repo-sweep", "every_minutes": 240, "prompt": "check for failing CI artifacts and stale branches"}
#   ]
#
# Two honest limits, both from the wire protocol rather than lack of
# trying: there is no host-ward seam for an extension to inject a prompt
# into a *running* session, so a firing schedule starts a fresh headless
# run instead of nudging the one on screen (make prompts self-contained);
# and schedules are read from the file once a minute, so editing it takes
# effect without a /reload but a running task cannot be recalled.
#
#   /schedule            the list, each with its next fire time
#   /schedule run NAME   fire one now, without waiting for its slot
#   /schedule on|off     pause and resume the whole scheduler
#
# Install into ~/.yak/extensions/ or the project's .yak/extensions/, /reload.
import json
import os
import re
import subprocess
import sys
import threading
import time
from datetime import datetime, timedelta

POLL_SECS = 20
LOG_DIR = "logs"
PLUGIN = "scheduler"


def home(user_dir):
    base = user_dir or os.path.expanduser("~/.yak")
    return os.path.join(base, "extensions", PLUGIN)


def state_path(user_dir):
    return os.path.join(home(user_dir), "schedules.json")


def logs_dir(user_dir):
    return os.path.join(home(user_dir), LOG_DIR)


def migrate_legacy(user_dir):
    """Move the pre-layout root `schedules.json` and `scheduler-logs/` into
    the plugin home once. An existing destination wins and nothing is ever
    deleted: the legacy log directory is removed only when it is empty."""
    base = user_dir or os.path.expanduser("~/.yak")
    legacy_file = os.path.join(base, "schedules.json")
    target = state_path(user_dir)
    if os.path.isfile(legacy_file) and not os.path.exists(target):
        try:
            os.makedirs(os.path.dirname(target), mode=0o700, exist_ok=True)
            os.replace(legacy_file, target)
            print(f"scheduler: moved {legacy_file} to {target}",
                  file=sys.stderr, flush=True)
        except OSError as e:
            print(f"scheduler: cannot migrate {legacy_file}: {e}",
                  file=sys.stderr, flush=True)
    legacy_logs = os.path.join(base, "scheduler-logs")
    target_logs = logs_dir(user_dir)
    if os.path.isdir(legacy_logs):
        try:
            os.makedirs(target_logs, mode=0o700, exist_ok=True)
            for name in os.listdir(legacy_logs):
                src = os.path.join(legacy_logs, name)
                dst = os.path.join(target_logs, name)
                if os.path.isfile(src) and not os.path.exists(dst):
                    os.replace(src, dst)
            try:
                os.rmdir(legacy_logs)
            except OSError:
                pass  # something was left behind (or a destination existed)
            print(f"scheduler: moved {legacy_logs} to {target_logs}",
                  file=sys.stderr, flush=True)
        except OSError as e:
            print(f"scheduler: cannot migrate {legacy_logs}: {e}",
                  file=sys.stderr, flush=True)


def load_schedules(user_dir):
    try:
        with open(state_path(user_dir), encoding="utf-8") as f:
            entries = json.load(f)
        return entries if isinstance(entries, list) else []
    except (OSError, json.JSONDecodeError):
        return []


def expand(path):
    return os.path.expanduser(path)


def first_due(entry, now):
    """When a schedule first fires after it is loaded. A malformed entry
    raises ValueError naming what is wrong, so the caller can skip that one
    entry instead of dropping the whole poll."""
    if "every_minutes" in entry:
        try:
            minutes = float(entry["every_minutes"])
        except (TypeError, ValueError):
            raise ValueError(f"every_minutes {entry['every_minutes']!r} is not a number")
        if not minutes > 0:
            raise ValueError(f"every_minutes must be positive, not {minutes}")
        return now + timedelta(minutes=minutes)
    if not entry.get("at"):
        raise ValueError('needs "at" ("HH:MM") or "every_minutes"')
    hour, minute = _at_time(entry)
    fire = now.replace(hour=hour, minute=minute, second=0, microsecond=0)
    if fire <= now:
        fire += timedelta(days=1)
    return fire


def _at_time(entry):
    """The `at` time of day as (hour, minute); a malformed value raises."""
    at = entry.get("at")
    parts = str(at).split(":")
    if len(parts) != 2:
        raise ValueError(f"at {at!r} is not \"HH:MM\"")
    try:
        hour, minute = int(parts[0]), int(parts[1])
    except ValueError:
        raise ValueError(f"at {at!r} is not \"HH:MM\"")
    if not (0 <= hour < 24 and 0 <= minute < 60):
        raise ValueError(f"at {at!r} is not a valid time of day")
    return hour, minute


def next_due(entry, previous):
    if "every_minutes" in entry:
        return previous + timedelta(minutes=float(entry["every_minutes"]))
    # the slot one day after the one that just fired: deriving it from
    # `first_due(previous + 1 day)` used to land exactly on HH:MM and bump a
    # second day, so a daily schedule skipped every other day
    hour, minute = _at_time(entry)
    return (previous + timedelta(days=1)).replace(
        hour=hour, minute=minute, second=0, microsecond=0)


def _slug(name):
    """One filename-safe segment for a schedule name: a name like `../x`
    must not steer the transcript out of the log directory."""
    keep = re.sub(r"[^A-Za-z0-9._-]+", "-", str(name or "unnamed")).strip("-.")
    return keep or "unnamed"


class Scheduler(threading.Thread):
    def __init__(self, user_dir):
        super().__init__(daemon=True)
        self.user_dir = user_dir
        self.enabled = True
        self.next = {}      # name → datetime of the next fire
        self.config = {}    # name → entry signature at the time next was set
        self.children = []  # live fired processes, reaped in the loop
        self.lock = threading.Lock()
        self.run_now = []   # names requested via /schedule run
        self.bad = {}       # name → entry signature already reported invalid

    def log(self, line):
        sys.stderr.write(f"scheduler: {line}\n")

    def fire(self, entry, reason):
        now = datetime.now()
        name = entry.get("name") or "unnamed"
        prompt = entry.get("prompt")
        if not prompt:
            self.log(f"{name}: no prompt, skipped")
            return
        cwd = expand(entry["cwd"]) if entry.get("cwd") else os.getcwd()
        log_dir = logs_dir(self.user_dir)
        os.makedirs(log_dir, mode=0o700, exist_ok=True)
        stamp = now.strftime("%Y%m%d-%H%M%S")
        log_path = os.path.join(log_dir, f"{_slug(name)}-{stamp}.log")
        fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        argv = [os.environ.get("YAK_BIN") or "yak", "-p", prompt, "--no-session"]
        if entry.get("model"):
            argv += ["-m", entry["model"]]
        try:
            child = subprocess.Popen(
                argv, cwd=cwd if os.path.isdir(cwd) else None,
                stdout=fd, stderr=fd, stdin=subprocess.DEVNULL,
                start_new_session=True,
            )
            self.children.append(child)
            self.log(f"{name} fired ({reason}); transcript → {log_path}")
        except OSError as e:
            self.log(f"{name} failed to start: {e}")
        finally:
            os.close(fd)

    def report_bad(self, name, signature, reason):
        """Name a malformed schedule once per edit, not on every poll."""
        if self.bad.get(name) == signature:
            return
        self.bad[name] = signature
        self.log(f"{name}: schedule entry is invalid ({reason}); fix it in "
                 f"{state_path(self.user_dir)}")

    def poll(self, now):
        """One pass over the schedules file. Each entry stands on its own:
        a malformed one is named once and skipped, so it cannot starve the
        schedules listed after it."""
        entries = load_schedules(self.user_dir)
        if not self.enabled:
            return
        with self.lock:
            due_now, self.run_now = self.run_now, []
        for name in due_now:
            for entry in entries:
                if isinstance(entry, dict) and entry.get("name") == name:
                    self.fire(entry, "manual")
        seen = set()
        for entry in entries:
            if not isinstance(entry, dict):
                self.report_bad("<entry>", json.dumps(entry, sort_keys=True),
                                "every schedule entry must be a JSON object")
                continue
            name = entry.get("name") or "unnamed"
            seen.add(name)
            sig = json.dumps(entry, sort_keys=True)
            try:
                due = self.next.get(name)
                if due is None or self.config.get(name) != sig:
                    due = first_due(entry, now)
                    self.next[name] = due
                    self.config[name] = sig
                    continue
                if due <= now:
                    self.fire(entry, "scheduled")
                    self.next[name] = next_due(entry, due)
            except (ValueError, TypeError, KeyError) as e:
                self.next.pop(name, None)
                self.config.pop(name, None)
                self.report_bad(name, sig, str(e))
                continue
            self.bad.pop(name, None)
        for name in set(self.next) - seen:
            del self.next[name], self.config[name]

    def run(self):
        while True:
            time.sleep(POLL_SECS)
            try:
                self.children = [p for p in self.children if p.poll() is None]
                self.poll(datetime.now())
            except Exception as e:
                self.log(f"poll failed, continuing: {e}")

    def schedule_now(self, name):
        with self.lock:
            self.run_now.append(name)


def handle(msg, state):
    if msg.get("type") == "initialize":
        state["user_dir"] = (msg.get("params") or {}).get("user_dir")
        migrate_legacy(state["user_dir"])
        state["scheduler"] = Scheduler(state["user_dir"])
        state["scheduler"].start()
        return {"events": [], "commands": ["schedule"]}
    if msg.get("type") == "run_command" and msg.get("name") == "schedule":
        sched = state["scheduler"]
        entries = load_schedules(state.get("user_dir"))
        args = (msg.get("args") or "").strip()
        if args == "on":
            sched.enabled = True
            return "scheduler resumed"
        if args == "off":
            sched.enabled = False
            return "scheduler paused (running tasks continue; `schedule on` resumes)"
        if args.startswith("run "):
            name = args[4:].strip()
            if not any(isinstance(e, dict) and e.get("name") == name for e in entries):
                return (f"no schedule named {name!r} — edit "
                        f"{state_path(state.get('user_dir'))}")
            sched.schedule_now(name)
            return (f"{name} firing now (transcript lands in "
                    f"{logs_dir(state.get('user_dir'))}/)")
        if not entries:
            return (
                f"no schedules — add entries to {state_path(state.get('user_dir'))}:\n"
                '  [{"name": "daily", "at": "09:00", "prompt": "...", "cwd": "..."}]'
            )
        lines = ["schedules:" + ("" if sched.enabled else " (paused — /schedule on)")]
        for entry in entries:
            if not isinstance(entry, dict):
                continue
            name = entry.get("name") or "unnamed"
            cadence = (
                f"every {entry['every_minutes']}m" if "every_minutes" in entry
                else f"daily at {entry.get('at')}"
            )
            nxt = sched.next.get(name)
            when = f", next {nxt:%Y-%m-%d %H:%M}" if nxt else ""
            lines.append(f"  {name} ({cadence}{when}): {str(entry.get('prompt'))[:80]}")
        return "\n".join(lines)
    return None


def main():
    state = {}
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        kind, mid = msg.get("type"), msg.get("id")
        if kind == "shutdown":
            return
        try:
            reply = handle(msg, state)
        except Exception as e:
            sys.stderr.write(f"scheduler: {e}\n")
            reply = None
        if kind in ("run_command", "initialize"):
            print(json.dumps({"id": mid, "result": reply}), flush=True)


if __name__ == "__main__":
    main()
