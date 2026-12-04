#!/usr/bin/env python3
"""Automatic task-end reflection; install this directory as extensions/evolve.

The memory and skills extensions own all knowledge writes. This resident only
schedules a restricted yak child and exposes /refine [focus]. Python stdlib only.
"""

import json
import os
import shutil
import sys
import threading
import uuid

import review
import worker

BACKGROUND_TIMEOUT = 300
MANUAL_WAIT = 105
DEFAULT_MIN_TOOL_CALLS = 3
EVENTS = ["agent_start", "input", "tool_result", "agent_end", "session_before_tree"]
_OUT_LOCK = threading.Lock()


def min_tool_calls():
    """The automatic-review gate: a task that made fewer model-driven tool
    calls than this is chat, not work, and is not reviewed. Override per host
    with YAK_EVOLVE_MIN_TOOL_CALLS (0 reviews every finished task)."""
    raw = os.environ.get("YAK_EVOLVE_MIN_TOOL_CALLS")
    if raw is None:
        return DEFAULT_MIN_TOOL_CALLS
    try:
        return max(0, int(raw))
    except ValueError:
        return DEFAULT_MIN_TOOL_CALLS


def note(text):
    print("evolve: " + str(text), file=sys.stderr, flush=True)


def reply(message):
    with _OUT_LOCK:
        print(json.dumps(message), flush=True)


def child_marker():
    depth = os.environ.get("YAK_SUBAGENT_DEPTH", "0")
    return bool(os.environ.get("YAK_EVOLVE_REVIEW")) or depth != "0"


class Evolve:
    def __init__(self, params):
        self.user_dir = params.get("user_dir") or os.environ.get("YAK_USER_PATH") or os.path.expanduser("~/.yak")
        self.cwd = params.get("cwd") or os.getcwd()
        self.model = None
        self.task = ""
        self.final_text = ""
        self.task_id = uuid.uuid4().hex
        self.tool_calls = 0
        self.notified_old_core = False
        self.review_enabled = not child_marker()
        self.state = worker.ReviewState(os.path.join(self.user_dir, "extensions", "evolve", "state.json"))
        self.workers = worker.WorkerManager(self._review_finished)

    def initialize(self):
        return {
            "commands": ["refine"] if self.review_enabled else [],
            "events": EVENTS if self.review_enabled else [],
        }

    def handle_event(self, name, params, context):
        if not self.review_enabled:
            return
        if name == "agent_start":
            self.workers.cancel_all("a new task started")
            self.model = params.get("model")
            self.cwd = context.get("cwd") or params.get("cwd") or self.cwd
            self.task = params.get("task") or ""
            self.final_text = ""
            self.tool_calls = 0
        elif name == "input":
            self.workers.cancel_all("new user input")
        elif name == "tool_result":
            self.tool_calls += 1
        elif name == "session_before_tree":
            self.workers.cancel_all("session branch changed")
            self.task_id = uuid.uuid4().hex
            self.task, self.final_text, self.tool_calls = "", "", 0
        elif name == "agent_end" and not params.get("interrupted"):
            self.final_text = params.get("final_text") or ""
            if not context:
                # a core without event context cannot name the thread to
                # fork; say so once, then stay quiet on every later task
                if not self.notified_old_core:
                    self.notified_old_core = True
                    note("this yak build sends no event context; automatic "
                         "reviews are skipped — /refine works, and rebuilding "
                         "the rust-yak package enables automatic learning")
                return
            self.background_review(context)

    def capabilities(self, context):
        names = context.get("tool_names")
        if isinstance(names, list):
            return {"memory": "yes" if "memory" in names else "no",
                    "skills": "yes" if "skill_manage" in names else "no"}
        # an older core reports mounted plugins instead of tool names: a
        # healthy resident row means its tools are callable
        rows = context.get("plugins")
        if isinstance(rows, list):
            def mounted(name):
                return any(isinstance(row, dict) and row.get("name") == name
                           and not row.get("error") for row in rows)
            return {"memory": "yes" if mounted("memory") else "no",
                    "skills": "yes" if mounted("skills") else "no"}
        raise ValueError("the event context carries neither tool_names nor "
                         "plugins; capabilities cannot be detected")

    def _turn(self, context):
        """The persisted turn id: stable across context refreshes, unique per
        round, shared by every process that saw the turn."""
        turn = (context or {}).get("turn")
        return turn if isinstance(turn, str) and turn else "task-" + self.task_id

    def child_argv(self, thread, prompt, capabilities):
        binary = os.environ.get("YAK_BIN") or shutil.which("yak")
        if not binary:
            raise ValueError("cannot find yak; the extension host must supply YAK_BIN")
        tools = ["read"]
        if capabilities["memory"] == "yes":
            tools.append("memory")
        if capabilities["skills"] == "yes":
            tools.append("skill_manage")
        argv = [binary, "--json", "--session", thread, "--fork", "--tools", ",".join(tools)]
        model = self.model
        if model:
            argv += ["-m", model]
        return argv + [prompt]

    def child_environment(self):
        env = dict(os.environ)
        env["YAK_USER_PATH"] = self.user_dir
        env["YAK_EVOLVE_REVIEW"] = "1"
        env["YAK_SUBAGENT_DEPTH"] = "1"
        return env

    def _prepare(self, context, focus=None):
        if context.get("persist_error"):
            raise ValueError("cannot review an incompletely persisted conversation: " + str(context["persist_error"]))
        thread = context.get("thread")
        if not isinstance(thread, str) or not thread:
            raise ValueError("no persisted thread in context; --no-session tasks cannot be reviewed")
        self.model = context.get("qualified_model") or self.model or context.get("model")
        capabilities = self.capabilities(context)
        if all(value == "no" for value in capabilities.values()):
            raise ValueError("no memory or skill_manage tool mounted; install memory and/or skills")
        prompt = review.build_prompt(self.task, self.final_text, focus, capabilities)
        return thread, self._turn(context), self.child_argv(thread, prompt, capabilities)

    def background_review(self, context):
        if self.tool_calls < min_tool_calls():
            return  # chat, not work: no evidence to mine
        thread, turn, argv = self._prepare(context)
        if not self.state.claim(thread, turn):
            return  # already reviewed or running, here or in another yak
        self.workers.start(thread, turn, argv, self.child_environment(), BACKGROUND_TIMEOUT,
                           cwd=context.get("cwd") or self.cwd)

    def _review_finished(self, thread, turn, result):
        self.state.record(thread, turn, result.status, result.text, result.error,
                          child_thread=result.child_thread, usage=result.usage)
        if result.cancelled:
            return
        if result.ok and result.text.strip() == "Nothing to save.":
            return
        note(review.format_result(result))

    def refine(self, args, context):
        if not self.review_enabled:
            return "review is disabled inside a subagent or review child"
        focus = args.strip()
        thread, turn, argv = self._prepare(context, focus or None)
        if not focus:
            entry = self.state.get(thread)
            if entry and entry.get("last_key") == turn and entry.get("status") == "ok":
                return review.format_last(entry) + "\nPass a focus to run another review."
        self.workers.cancel(thread, "manual review started")
        self.state.mark_running(thread, turn)
        result = self.workers.run_blocking(thread, turn, argv, self.child_environment(),
                                           BACKGROUND_TIMEOUT, MANUAL_WAIT,
                                           cwd=context.get("cwd") or self.cwd)
        return review.format_result(result, include_timing=True)

    def shutdown(self):
        self.workers.cancel_all("shutdown")


def run_command(evolve, message):
    try:
        if message.get("name") != "refine":
            raise ValueError("unknown command")
        result = evolve.refine(message.get("args") or "", message.get("context") or {})
        reply({"id": message["id"], "result": result})
    except (ValueError, OSError, RuntimeError) as error:
        reply({"id": message["id"], "error": str(error)})


def main():
    evolve = None
    try:
        for line in sys.stdin:
            try:
                message = json.loads(line)
                kind = message.get("type")
                if kind == "shutdown":
                    break
                if kind == "initialize":
                    if evolve:
                        evolve.shutdown()
                    evolve = Evolve(message.get("params") or {})
                    reply({"id": message["id"], "result": evolve.initialize()})
                elif evolve is None:
                    reply({"id": message.get("id"), "error": "not initialized"})
                elif kind == "run_command":
                    # Keep reading shutdown/interrupt while /refine waits.
                    threading.Thread(target=run_command, args=(evolve, message), daemon=True).start()
                elif kind == "event":
                    evolve.handle_event(message.get("name"), message.get("params") or {}, message.get("context") or {})
                    reply({"id": message["id"], "result": None})
                elif kind == "interrupt":
                    evolve.workers.cancel_all("interrupted")
            except (ValueError, OSError, RuntimeError) as error:
                note(str(error))
    finally:
        if evolve:
            evolve.shutdown()


if __name__ == "__main__":
    main()
