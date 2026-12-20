#!/usr/bin/env python3
"""bash_bg — session-scoped background shell jobs as an extension.

The built-in `bash` tool runs one command to completion (or a timeout);
a dev server, watcher or long build has no place to go. This extension
mounts four exec/read-tier tools that run a command in the background and
leave it reachable for the rest of the session:

  bash_bg       start `command` (optional `cwd`) in the background; returns
                the job id immediately; `detach: true` lets it outlive the
                session
  bash_bg_list  every job: this session's plus records left on disk by
                earlier sessions (id, state, exit code, pid, command)
  bash_bg_read  read a job's captured output (stdout+stderr merged), with
                the built-in read tool's `offset`/`limit` line window and a
                stated truncation marker; works across sessions
  bash_bg_kill  terminate a running job's process tree; works across
                sessions via the recorded pid

Design notes:

- Shell selection matches the core `bash` tool: `YAK_SHELL` decides, else
  `sh -c` on Unix and `powershell -NoProfile -Command` on Windows (`cmd`
  gets `/C`). The command is wrapped so the wrapped shell writes the
  command's exit status to `<jobs>/<id>.exit` — PowerShell does not
  propagate a native command's exit code through `-Command` reliably, and
  an exit file works the same everywhere without probing processes.
- Jobs are children of this resident extension, kept in memory for the
  session. Jobs still running when the host shuts the extension down are
  terminated (nothing is left running behind your back) unless they were
  started with `detach: true` — an explicit opt-in for pipelines that
  must outlive the session (a crash bypasses any cleanup regardless).
  Logs, exit files and per-job metadata stay under
  `<user_dir>/extensions/bash_bg/jobs/` (0600), so a finished command's
  output is still readable with the `read` tool and a job from an
  earlier session is still listable, readable and killable from its
  recorded pid.
- A job known only from its metadata (an earlier session's) is probed
  best-effort: the `.exit` file is authoritative once present; while it
  is absent the pid is checked with `kill(pid, 0)` plus a `/proc`
  cmdline identity check on Linux (a reused pid is not mistaken for the
  job), plain `tasklist` on Windows. A vanished pid without an exit
  file reports `dead`, not a guessed exit code.
- The process starts in its own session/process group (`setsid` on Unix,
  `CREATE_NEW_PROCESS_GROUP` on Windows) so `bash_bg_kill` takes the whole
  tree, and stdin is `/dev/null`: a background job must never read the
  pipe this extension speaks protocol on.
- `bash_bg` is exec-tier, so the approval gate applies like any other
  exec tool; the blacklist gate inspects any tool's `command` argument,
  so its hard refusals and ask-list cover `bash_bg` too.

Install into ~/.yak/extensions/bash_bg.py, /reload.
"""

import json
import os
import signal
import subprocess
import sys
import threading
import time

PLUGIN = "bash_bg"
MAX_READ_CHARS = 60000
DEFAULT_READ_LINES = 200
DEFAULT_READ_LIMIT = 200

USER_DIR = None
JOBS = {}
LOCK = threading.Lock()
COUNTER = [0]


def jobs_dir(user_dir):
    base = user_dir or os.path.expanduser("~/.yak")
    return os.path.join(base, "extensions", PLUGIN, "jobs")


def shell_spec():
    """The shell argv prefix and its flavor, mirroring the core bash tool:
    `YAK_SHELL` overrides; the default is `sh -c` on Unix and
    `powershell -NoProfile -Command` on Windows."""
    name = (os.environ.get("YAK_SHELL") or "").strip()
    if not name:
        if os.name == "nt":
            return "powershell.exe", ["-NoProfile", "-Command"], "powershell"
        return "sh", ["-c"], "posix"
    base = os.path.basename(name).lower()
    if base in ("powershell", "powershell.exe", "pwsh", "pwsh.exe"):
        return name, ["-NoProfile", "-Command"], "powershell"
    if base in ("cmd", "cmd.exe"):
        return name, ["/C"], "cmd"
    return name, ["-c"], "posix"


def sh_quote(text):
    return "'" + str(text).replace("'", "'\\''") + "'"


def ps_quote(text):
    return "'" + str(text).replace("'", "''") + "'"


def wrapped_command(command, exit_path, kind):
    """The command with an exit-status write appended in the shell's own
    syntax: the exit file is the one cross-platform source of truth for
    the inner command's status."""
    if kind == "powershell":
        return (
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\n"
            + command
            + "\n$__yak_ok = $?\n"
            + "$__yak_rc = if ($null -ne $LASTEXITCODE) { $LASTEXITCODE } "
              "elseif ($__yak_ok) { 0 } else { 1 }\n"
            + f"Set-Content -LiteralPath {ps_quote(exit_path)} -Value $__yak_rc -NoNewline\n"
            + "exit $__yak_rc"
        )
    if kind == "cmd":
        return f'({command}) & call echo %^ERRORLEVEL%> "{exit_path}"'
    return command + "\nprintf '%s' \"$?\" > " + sh_quote(exit_path)


def write_private(path, text):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, text.encode("utf-8"))
    finally:
        os.close(fd)


def start_job(user_dir, command, cwd, detach=False):
    jdir = jobs_dir(user_dir)
    os.makedirs(jdir, mode=0o700, exist_ok=True)
    with LOCK:
        COUNTER[0] += 1
        job_id = "bg-%d-%03d" % (int(time.time() * 1000), COUNTER[0])
    log_path = os.path.join(jdir, job_id + ".log")
    exit_path = os.path.join(jdir, job_id + ".exit")
    program, prefix, kind = shell_spec()
    wrapped = wrapped_command(command, exit_path, kind)
    fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        kwargs = dict(stdin=subprocess.DEVNULL, stdout=fd, stderr=subprocess.STDOUT)
        if cwd:
            kwargs["cwd"] = cwd
        if os.name == "nt":
            kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        else:
            kwargs["start_new_session"] = True
        proc = subprocess.Popen([program] + prefix + [wrapped], **kwargs)
    except OSError as e:
        os.close(fd)
        raise OSError(f"cannot start the background command: {e}") from None
    os.close(fd)
    job = {
        "id": job_id,
        "proc": proc,
        "command": command,
        "cwd": cwd or os.getcwd(),
        "log": log_path,
        "exit": exit_path,
        "started": time.time(),
        "detached": bool(detach),
    }
    with LOCK:
        JOBS[job_id] = job
    try:
        write_private(
            os.path.join(jdir, job_id + ".json"),
            json.dumps({
                "id": job_id,
                "command": command,
                "cwd": job["cwd"],
                "pid": proc.pid,
                "started": job["started"],
                "log": log_path,
                "detached": bool(detach),
            }, indent=1),
        )
    except OSError as e:
        sys.stderr.write(f"bash_bg: cannot record job metadata: {e}\n")
    return job


def read_exit_file(path):
    """The command's exit code from its exit file, or None while absent."""
    try:
        with open(path, encoding="utf-8") as f:
            return int(f.read().strip())
    except (OSError, ValueError):
        return None


def pid_alive(pid, job_id):
    """Best-effort aliveness for a pid recorded by an earlier session: a
    signal probe, narrowed on Linux by a /proc cmdline identity check so a
    reused pid is not mistaken for the job."""
    if os.name == "nt":
        try:
            out = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"],
                                 capture_output=True, text=True, timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            return False
        return str(pid) in out
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    try:
        with open(f"/proc/{pid}/stat", "rb") as f:
            stat = f.read()
    except OSError:
        stat = None
    if stat is not None:
        end = stat.rfind(b")")
        state = stat[end + 2:end + 3] if end != -1 else b""
        if state in (b"Z", b"X"):
            return False
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            cmdline = f.read()
    except OSError:
        return True  # no /proc (macOS, BSD): the signal probe passed
    if not cmdline:
        # A process on its way out clears its cmdline before it becomes
        # reapable; keep counting it as alive until it reaches Z/X so a
        # kill report never races a parent poll still seeing "running".
        return True
    return str(job_id).encode() in cmdline


def load_record(user_dir, job_id):
    """A previous session's job from its metadata file, or None."""
    path = os.path.join(jobs_dir(user_dir), job_id + ".json")
    try:
        with open(path, encoding="utf-8") as f:
            rec = json.load(f)
    except (OSError, ValueError):
        return None
    if not isinstance(rec, dict) or rec.get("id") != job_id or "pid" not in rec:
        return None
    log = rec.get("log") or os.path.join(jobs_dir(user_dir), job_id + ".log")
    rec["log"] = log
    rec["exit"] = rec.get("exit") or (log[:-4] + ".exit" if log.endswith(".log") else log + ".exit")
    rec["detached"] = bool(rec.get("detached"))
    return rec


def record_status(rec):
    """Status of a job known only from disk: the exit file is authoritative;
    while it is absent the pid probe decides running vs dead."""
    code = read_exit_file(rec["exit"])
    if code is not None:
        return {"state": "exited", "exit": code}
    if pid_alive(rec["pid"], rec["id"]):
        return {"state": "running", "exit": None}
    return {"state": "dead", "exit": None}


def job_status(job):
    """state: running | exited (| dead for a disk record), plus the
    command's exit code when known."""
    if "proc" not in job:
        return record_status(job)
    rc = job["proc"].poll()
    if rc is None:
        return {"state": "running", "exit": None}
    exit_code = read_exit_file(job["exit"])
    return {"state": "exited", "exit": exit_code if exit_code is not None else rc}


def terminate(job, wait=2.0):
    """Take down a job's whole process tree; returns the final state."""
    current = job_status(job)
    if current["state"] != "running":
        return current
    pid = job["proc"].pid
    if os.name == "nt":
        try:
            subprocess.run(["taskkill", "/PID", str(pid), "/T", "/F"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                           timeout=5)
        except (OSError, subprocess.SubprocessError):
            pass
    else:
        try:
            os.killpg(pid, signal.SIGTERM)
        except OSError:
            pass
        deadline = time.monotonic() + max(0.0, wait)
        while job["proc"].poll() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        if job["proc"].poll() is None:
            try:
                os.killpg(pid, signal.SIGKILL)
            except OSError:
                pass
    try:
        job["proc"].wait(timeout=2)
    except subprocess.TimeoutExpired:
        pass
    return job_status(job)


def find_job(args):
    job_id = str(args.get("id") or "").strip()
    with LOCK:
        job = JOBS.get(job_id)
    if job is None:
        # not this session's: a job an earlier session left on disk still
        # answers read/kill via its recorded metadata
        job = load_record(USER_DIR, job_id)
    if job is None:
        known = ", ".join(sorted(JOBS)) or "none"
        raise KeyError(f"unknown job id {job_id!r} (this session's jobs: {known})")
    return job


def state_text(status):
    if status["state"] == "running":
        return "running"
    if status["state"] == "dead":
        return "dead"
    return "exited %s" % status["exit"] if status["exit"] is not None else "exited"


def do_start(args, context):
    command = args.get("command")
    if not isinstance(command, str) or not command.strip():
        return {"error": "command is required and must be non-empty"}
    cwd = args.get("cwd")
    if cwd in (None, ""):
        cwd = (context or {}).get("cwd") or os.getcwd()
    if not os.path.isdir(cwd):
        return {"error": f"cwd is not a directory: {cwd}"}
    detach = bool(args.get("detach"))
    try:
        job = start_job(USER_DIR, command, cwd, detach)
    except OSError as e:
        return {"error": str(e)}
    tail = ("read it with bash_bg_read id=%s, list with bash_bg_list, "
            "stop it with bash_bg_kill" % job["id"])
    if detach:
        return (f"started {job['id']} detached in the background (cwd {job['cwd']}); "
                f"it keeps running after this session ends — {tail}")
    return (f"started {job['id']} in the background (cwd {job['cwd']}); "
            f"it is terminated when the session ends unless detached — {tail}")


def do_list(_args):
    with LOCK:
        jobs = list(JOBS.values())
    seen = set()
    lines = []
    for job in jobs:
        seen.add(job["id"])
        mark = " · detached" if job.get("detached") else ""
        lines.append(f"{job['id']}: {state_text(job_status(job))} · "
                     f"pid {job['proc'].pid} · {job['cwd']} · {job['command']}{mark}")
    # records left on disk by earlier sessions
    jdir = jobs_dir(USER_DIR)
    try:
        names = sorted(os.listdir(jdir))
    except OSError:
        names = []
    for name in names:
        if not name.endswith(".json"):
            continue
        rec = load_record(USER_DIR, name[:-5])
        if rec is None or rec["id"] in seen:
            continue
        seen.add(rec["id"])
        mark = " · detached" if rec.get("detached") else " · from an earlier session"
        lines.append(f"{rec['id']}: {state_text(record_status(rec))} · "
                     f"pid {rec['pid']} · {rec['cwd']} · {rec['command']}{mark}")
    if not lines:
        return "no background jobs"
    return "\n".join(lines)


def do_read(args):
    try:
        job = find_job(args)
    except KeyError as e:
        return {"error": e.args[0]}
    offset = args.get("offset")
    limit = args.get("limit")
    try:
        offset = 1 if offset in (None, "") else int(offset)
        limit = DEFAULT_READ_LINES if limit in (None, "") else int(limit)
    except (TypeError, ValueError):
        return {"error": "offset and limit must be integers"}
    if offset < 1 or limit < 1:
        return {"error": "offset and limit must be positive integers"}
    try:
        with open(job["log"], encoding="utf-8", errors="replace") as f:
            lines = f.read().splitlines()
    except OSError as e:
        return {"error": f"cannot read the job log {job['log']}: {e}"}
    status = job_status(job)
    state = state_text(status)
    picked = lines[offset - 1: offset - 1 + limit]
    body = "\n".join(picked)
    notes = []
    if len(lines) > offset - 1 + len(picked):
        notes.append(f"[+{len(lines) - (offset - 1 + len(picked))} more lines; "
                     f"read with offset={offset + len(picked)}]")
    if len(body) > MAX_READ_CHARS:
        body = body[:MAX_READ_CHARS]
        notes.append(f"[output truncated at {MAX_READ_CHARS} chars]")
    header = f"{job['id']} ({state}) lines {offset}-{offset - 1 + len(picked)} of {len(lines)}"
    parts = [header]
    if body:
        parts.append(body)
    parts.extend(notes)
    return "\n".join(parts)


def terminate_record(rec, wait=2.0):
    """Take down an earlier session's job by its recorded pid (the recorded
    leader is its own process group); returns the final status."""
    pid = rec["pid"]
    if os.name == "nt":
        try:
            subprocess.run(["taskkill", "/PID", str(pid), "/T", "/F"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                           timeout=5)
        except (OSError, subprocess.SubprocessError):
            pass
    else:
        try:
            os.killpg(pid, signal.SIGTERM)
        except OSError:
            pass
        deadline = time.monotonic() + max(0.0, wait)
        while time.monotonic() < deadline:
            if read_exit_file(rec["exit"]) is not None or not pid_alive(pid, rec["id"]):
                break
            time.sleep(0.05)
        if read_exit_file(rec["exit"]) is None and pid_alive(pid, rec["id"]):
            try:
                os.killpg(pid, signal.SIGKILL)
            except OSError:
                pass
    return record_status(rec)


def do_kill(args):
    try:
        job = find_job(args)
    except KeyError as e:
        return {"error": e.args[0]}
    before = job_status(job)
    if before["state"] != "running":
        return f"{job['id']} already {state_text(before)}"
    if "proc" in job:
        after = terminate(job)
    else:
        after = terminate_record(job)
    return f"{job['id']} terminated ({state_text(after)})"


TOOLS = [
    {
        "name": "bash_bg",
        "description": "Start a shell command in the background and return its job id "
                       "immediately. Output (stdout+stderr) goes to a log read with "
                       "bash_bg_read; the job is terminated when the session ends "
                       "unless detach is true.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "shell command to run"},
                "cwd": {"type": "string", "description": "working directory (defaults to the session cwd)"},
                "detach": {"type": "boolean", "description": "keep the job running after this session "
                                                          "ends (default false)"},
            },
            "required": ["command"],
        },
        "tier": "exec",
    },
    {
        "name": "bash_bg_list",
        "description": "List background jobs — this session's plus records left by earlier "
                       "sessions: id, state (running, exited with its exit code, or dead), "
                       "pid, cwd, command, detached mark.",
        "parameters": {"type": "object", "properties": {}, "required": []},
        "tier": "read",
    },
    {
        "name": "bash_bg_read",
        "description": "Read a background job's captured output with a line window (like the "
                       "built-in read tool).",
        "parameters": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "job id from bash_bg or bash_bg_list"},
                "offset": {"type": "integer", "description": "1-based first line (default 1)"},
                "limit": {"type": "integer", "description": "max lines (default 200)"},
            },
            "required": ["id"],
        },
        "tier": "read",
    },
    {
        "name": "bash_bg_kill",
        "description": "Terminate a running background job and its whole process tree.",
        "parameters": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "job id from bash_bg or bash_bg_list"},
            },
            "required": ["id"],
        },
        "tier": "exec",
    },
]


def shutdown_jobs():
    """Jobs still running when the host goes away are terminated — except
    the ones started with detach: true, which keep running by explicit
    request (a note lands on stderr so the shutdown says why)."""
    with LOCK:
        jobs = list(JOBS.values())
    for job in jobs:
        if job_status(job)["state"] != "running":
            continue
        if job.get("detached"):
            sys.stderr.write(
                f"bash_bg: detached job {job['id']} (pid {job['proc'].pid}) left running; "
                f"log {job['log']}\n")
            continue
        terminate(job, wait=0.3)


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def handle(req):
    global USER_DIR
    kind = req.get("type")
    if kind == "initialize":
        USER_DIR = (req.get("params") or {}).get("user_dir") or os.path.expanduser("~/.yak")
        return {"tools": TOOLS, "commands": [], "events": [], "context_fields": ["cwd"]}
    if kind == "call_tool":
        name = req.get("name")
        args = req.get("args")
        if not isinstance(args, dict):
            args = {}
        context = req.get("context") or {}
        if name == "bash_bg":
            return do_start(args, context)
        if name == "bash_bg_list":
            return do_list(args)
        if name == "bash_bg_read":
            return do_read(args)
        if name == "bash_bg_kill":
            return do_kill(args)
        return {"error": f"unknown tool {name}"}
    return None


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        kind, mid = req.get("type"), req.get("id")
        if kind == "shutdown":
            shutdown_jobs()
            return
        try:
            result = handle(req)
        except Exception as e:
            sys.stderr.write(f"bash_bg: {kind} handler failed: {e}\n")
            result = {"error": str(e)} if kind == "call_tool" else None
        if isinstance(result, dict) and "error" in result:
            reply({"id": mid, "error": result["error"]})
        elif kind in ("call_tool", "initialize", "run_command"):
            reply({"id": mid, "result": result})


if __name__ == "__main__":
    main()
