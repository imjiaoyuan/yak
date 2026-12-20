#!/usr/bin/env python3
"""kernel: a Python session that stays warm across tool calls.

`bash` starts a fresh process per call, so loading a large frame or an index
is paid again at every step; the kernel keeps one interpreter alive and runs
each `kernel_run` cell inside it — variables, imports and loaded data survive
until `kernel_reset`, an interrupt or a crash (the session then restarts
empty and says so). The last expression's value returns as its repr, stdout
is captured, and open matplotlib figures come back as image attachments.
Standard library only; the child is the interpreter yak launched this
extension with, so a project venv applies when the plugin is started from it."""

import json
import os
import queue
import subprocess
import sys
import threading
import uuid

TOOLS = [
    {
        "name": "kernel_run",
        "description": "Run Python code in a persistent session: variables, imports and loaded data survive between "
                       "calls, so load a file once and explore it in steps. The last expression's value is returned "
                       "(its repr), stdout is captured, open matplotlib figures come back as images. State is lost on "
                       "kernel_reset, an interrupt or a crash — the next call then starts empty and says so.",
        "parameters": {"type": "object", "properties": {
            "code": {"type": "string", "description": "Python source to run in the session"}}, "required": ["code"]},
        "tier": "exec",
        "timeout_secs": 600,
    },
    {
        "name": "kernel_reset",
        "description": "Restart the persistent Python session: every variable is dropped. Use it after a crashed or "
                       "interrupted cell, or to free the memory a large dataset holds.",
        "parameters": {"type": "object", "properties": {}, "required": []},
        "tier": "exec",
    },
]
COMMANDS = {}
EVENTS = {}

# The child interpreter: one JSON line in, one out per cell. The last
# expression statement is evaluated on its own (the REPL rule), stdout and
# stderr are captured, and whatever matplotlib figures are open are saved.
CHILD = r'''
import ast, contextlib, io, json, os, sys, traceback, uuid
real = sys.stdout
ns = {"__name__": "__main__"}
def _no_input(*_):
    raise RuntimeError("input() is not available in the kernel")
ns["input"] = _no_input
for line in sys.stdin:
    req = json.loads(line)
    os.chdir(req["cwd"])
    out, result, error, plots = io.StringIO(), None, None, []
    try:
        tree = ast.parse(req["code"], "<cell>", "exec")
        last = tree.body.pop() if tree.body and isinstance(tree.body[-1], ast.Expr) else None
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            exec(compile(tree, "<cell>", "exec"), ns)
            if last is not None:
                result = eval(compile(ast.Expression(last.value), "<cell>", "eval"), ns)
    except BaseException as e:
        # the wrapper's own frame is skipped: the report opens at the cell line
        error = "".join(traceback.format_exception(type(e), e, e.__traceback__.tb_next))
    plt = sys.modules.get("matplotlib.pyplot")
    if plt is not None and plt.get_fignums():
        for num in plt.get_fignums()[:4]:
            path = os.path.join(req["plot_dir"], "kernel-%s.png" % uuid.uuid4().hex[:12])
            try:
                plt.figure(num).savefig(path, dpi=110, bbox_inches="tight")
                plots.append(path)
            except Exception:
                error = (error or "") + "saving the plot failed:\n" + traceback.format_exc()
        plt.close("all")
    real.write(json.dumps({"stdout": out.getvalue(), "result": None if result is None else repr(result),
                           "error": error, "plots": plots}) + "\n")
    real.flush()
'''


def reply(rid, result):
    sys.stdout.write(json.dumps({"id": rid, "result": result}) + "\n")
    sys.stdout.flush()


class Kernel:
    """One child interpreter at a time; `run` is only ever called serially."""

    def __init__(self):
        self.proc = None
        self.cwd = os.getcwd()
        self.plot_dir = None

    def start(self):
        env = dict(os.environ, MPLBACKEND="Agg", PYTHONUNBUFFERED="1")
        self.proc = subprocess.Popen([sys.executable, "-u", "-c", CHILD], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                     encoding="utf-8", env=env)
        # startup noise outside the cells is drained so the pipe never fills
        child = self.proc
        threading.Thread(target=lambda: [None for _ in child.stderr], daemon=True).start()

    def stop(self):
        proc, self.proc = self.proc, None
        if proc is not None:
            proc.kill()
            proc.wait()

    def run(self, code, cwd, plot_dir):
        """(reply, None) or (None, failure text) when the child is gone."""
        if self.proc is None or self.proc.poll() is not None:
            self.stop()
            self.start()
        proc = self.proc
        try:
            proc.stdin.write(json.dumps({"code": code, "cwd": cwd, "plot_dir": plot_dir}) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
        except (OSError, ValueError):
            line = ""
        if line:
            return json.loads(line), None
        proc.wait()
        if self.proc is proc:
            self.proc = None
        return None, f"kernel process exited (code {proc.returncode}) — the session state is lost; it restarts empty on the next call"


def text_of(result, images_ok):
    """The cell's report: stdout (head and tail when long), the value, the
    traceback tail; plots ride as attachments or as paths."""
    parts = []
    out = result["stdout"]
    if len(out) > 20000:
        out = out[:10000] + f"\n… ({len(out) - 20000} chars cut) …\n" + out[-10000:]
    if out.strip():
        parts.append(out.rstrip("\n"))
    if result["result"] is not None:
        value = result["result"]
        parts.append("→ " + (value if len(value) <= 20000 else value[:20000] + f"… (+{len(value) - 20000} chars)"))
    if result["error"]:
        lines = result["error"].splitlines()
        parts.append("\n".join(lines[-30:]))
    if result["plots"]:
        if images_ok:
            return {"text": "\n".join(parts), "attachments": result["plots"]}
        parts.append("plots: " + ", ".join(result["plots"]))
    return "\n".join(parts) or "(no output: assignments print nothing — end the cell with a bare expression to see its value)"


def call(kernel, req, frames):
    if req["name"] == "kernel_reset":
        kernel.stop()
        return "kernel reset: the Python session starts empty on the next call"
    code = (req.get("args") or {}).get("code")
    if not isinstance(code, str):
        return "kernel_run needs `code`: the Python source to run"
    context = req.get("context") or {}
    inbox = queue.Queue()
    threading.Thread(target=lambda: inbox.put(kernel.run(
        code, context.get("cwd") or kernel.cwd, kernel.plot_dir)), daemon=True).start()
    while True:
        try:
            result, failure = inbox.get(timeout=0.1)
            break
        except queue.Empty:
            pass
        try:
            other = frames.get_nowait()
        except queue.Empty:
            continue
        if is_interrupt(other):
            # a running interpreter can only be stopped from outside: the
            # process goes, and with it the session
            kernel.stop()
            return "kernel interrupted: the cell was killed and the session state is lost; it restarts empty on the next call"
        frames.put(other)  # not ours: the main loop reads it after this call
    if failure:
        return failure
    return text_of(result, context.get("images", True))


def is_interrupt(line):
    try:
        return json.loads(line).get("type") == "interrupt"
    except ValueError:
        return False


def feed(frames):
    """Host frames as they arrive; EOF reaches the main loop as an empty
    line, the way `readline` itself reports it."""
    for line in sys.stdin:
        frames.put(line)
    frames.put("")


def main():
    # the host speaks UTF-8 on all three pipes; a Windows pipe would default to the console codepage
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    frames = queue.Queue()
    threading.Thread(target=feed, args=(frames,), daemon=True).start()
    kernel = Kernel()
    while True:
        line = frames.get()
        if not line:
            break
        try:
            req = json.loads(line)
        except ValueError:
            continue
        kind, rid = req.get("type"), req.get("id")
        if kind == "initialize":
            params = req.get("params") or {}
            kernel.cwd = params.get("cwd") or kernel.cwd
            kernel.plot_dir = os.path.join(params.get("user_dir") or os.path.expanduser("~/.yak"), "tmp")
            os.makedirs(kernel.plot_dir, exist_ok=True)
            reply(rid, {"tools": TOOLS, "commands": [], "events": [],
                        "context_fields": ["cwd", "images"]})
        elif kind == "call_tool":
            reply(rid, call(kernel, req, frames))
        elif kind == "shutdown":
            break
    kernel.stop()  # a session left mid-cell must not outlive the host's exit


if __name__ == "__main__":
    main()
