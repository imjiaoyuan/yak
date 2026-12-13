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
DEFAULT_WINDOW = 1
DEFAULT_WINDOW_CHARS = 24000
EVENTS = ["agent_start", "input", "tool_result", "agent_end", "session_before_tree"]
_OUT_LOCK = threading.Lock()


def window_rounds():
    """Trailing rounds the bounded transcript covers: 1 reviews the round
    that just finished against its own evidence, 0 restores the legacy
    full-history fork. Invalid values fall back to the default, matching
    YAK_EVOLVE_MIN_TOOL_CALLS's parsing."""
    raw = os.environ.get("YAK_EVOLVE_WINDOW")
    if raw is None:
        return DEFAULT_WINDOW
    try:
        return max(0, int(raw))
    except ValueError:
        return DEFAULT_WINDOW


def window_chars():
    raw = os.environ.get("YAK_EVOLVE_WINDOW_CHARS")
    if raw is None:
        return DEFAULT_WINDOW_CHARS
    try:
        return max(2000, int(raw))
    except ValueError:
        return DEFAULT_WINDOW_CHARS


def review_model():
    """The model the review child runs on: YAK_EVOLVE_MODEL overrides, else
    the session's own model."""
    return os.environ.get("YAK_EVOLVE_MODEL", "").strip()


def _render_message(message, per_message):
    """One stored wire message as transcript text: assistant text plus its
    tool calls, tool results, or a plain user/system line. Non-text content
    is named, never dropped silently."""
    role = message.get("role") or "message"
    parts = []
    if role == "assistant":
        text = message.get("text")
        if isinstance(text, str) and text.strip():
            parts.append(review.clip(text.strip(), per_message))
        for call in message.get("tool_calls") or []:
            if not isinstance(call, dict):
                continue
            args = call.get("arguments")
            args = args if isinstance(args, str) else json.dumps(args, ensure_ascii=False)
            parts.append("tool call %s(%s)" % (call.get("name") or "?", review.clip(args or "", 800)))
    else:
        content = message.get("content")
        if content is None:
            parts.append("(no text)")
        elif isinstance(content, str):
            parts.append(review.clip(content, per_message))
        elif isinstance(content, list):
            for block in content:
                if isinstance(block, dict) and isinstance(block.get("text"), str):
                    parts.append(review.clip(block["text"], per_message))
                elif isinstance(block, dict) and block.get("type") == "image":
                    parts.append("[image omitted]")
        else:
            parts.append("(%s content)" % type(content).__name__)
    return "### %s\n%s" % (role, "\n".join(parts))


def render_transcript(task, final_text, entries, budget):
    """The bounded transcript file: task header, the trailing rounds with
    their tool traffic, the final answer. Stops at `budget` chars with an
    explicit marker — evidence older than that stays in the thread file."""
    per_message = max(500, budget // 6)
    parts = ["# Review transcript", "## Task", review.clip(task or "(not captured)", 4000)]
    used = sum(len(part) for part in parts)
    for entry in entries:
        header = "## Round %s" % (entry.get("id") or "?")
        if entry.get("ts"):
            header += " (%s)" % entry["ts"]
        block = [header]
        prompt = entry.get("prompt")
        if isinstance(prompt, str) and prompt.strip():
            block.append("**Prompt:** " + review.clip(prompt.strip(), per_message))
        for message in entry.get("messages") or []:
            if isinstance(message, dict):
                block.append(_render_message(message, per_message))
        response = entry.get("response")
        if isinstance(response, str) and response.strip():
            block.append("**Final answer:** " + review.clip(response.strip(), per_message))
        text = "\n\n".join(block)
        if used + len(text) > budget:
            parts.append("[older rounds omitted: the %d-character transcript budget is spent]" % budget)
            break
        parts.append(text)
        used += len(text)
    if isinstance(final_text, str) and final_text.strip():
        parts.append("## Final answer of the last round\n" + review.clip(final_text.strip(), 6000))
    return "\n\n".join(parts) + "\n"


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
        self._transcripts = {}  # (thread, turn) -> bounded transcript path, removed when the review ends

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
            try:
                self.background_review(context)
            except Exception as error:
                # a review that cannot even start (unreadable thread, no
                # transcript) is recorded and reported, never a protocol
                # frame left unanswered
                self._review_failed(context, error)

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

    def child_argv(self, thread, prompt, capabilities, window=False):
        binary = os.environ.get("YAK_BIN") or shutil.which("yak")
        if not binary:
            raise ValueError("cannot find yak; the extension host must supply YAK_BIN")
        tools = ["read"]
        if capabilities["memory"] == "yes":
            tools.append("memory")
        if capabilities["skills"] == "yes":
            tools.append("skill_manage")
        model = review_model() or self.model
        if window:
            # A bounded review has no conversation to inherit: a fresh
            # --no-session child reads the transcript file and never
            # re-bills the session history the way the --fork path does.
            argv = [binary, "--json", "--no-session", "--tools", ",".join(tools)]
        else:
            argv = [binary, "--json", "--session", thread, "--fork", "--tools", ",".join(tools)]
        if model:
            argv += ["-m", model]
        return argv + [prompt]

    def child_environment(self):
        env = dict(os.environ)
        env["YAK_USER_PATH"] = self.user_dir
        env["YAK_EVOLVE_REVIEW"] = "1"
        env["YAK_SUBAGENT_DEPTH"] = "1"
        return env

    def _write_transcript(self, thread, turn, rounds):
        """Render the trailing rounds of the persisted thread into a private
        transcript file the review child reads: the bounded alternative to
        forking the whole conversation. Picks the line carrying this turn's
        id, else the last parseable line (the store's own torn-tail rule)."""
        path = os.path.join(self.user_dir, "threads", thread + ".jsonl")
        try:
            with open(path, "r", encoding="utf-8", errors="replace") as stream:
                lines = stream.readlines()[-(4 * rounds):]
        except OSError as error:
            raise ValueError("cannot read the persisted thread %s: %s" % (thread, error))
        entries, torn = [], False
        for line in lines:
            try:
                entry = json.loads(line)
            except ValueError:
                torn = True
                continue
            if isinstance(entry, dict):
                entries.append(entry)
        if torn:
            note("the thread tail carried an unparseable line; the transcript uses the last parseable round")
        if not entries:
            raise ValueError("no parseable round in %s; the turn cannot be reviewed from a transcript" % path)
        chosen = entries[-rounds:]
        for entry in chosen:
            if entry.get("id") == turn:
                chosen = [entry]
                break
        text = render_transcript(self.task, self.final_text, chosen, window_chars())
        tmp_dir = os.path.join(self.user_dir, "tmp")
        os.makedirs(tmp_dir, exist_ok=True)
        out = os.path.join(tmp_dir, "evolve-%s-%d.md" % (turn, os.getpid()))
        handle = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(handle, "w", encoding="utf-8") as stream:
            stream.write(text)
        return out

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
        turn = self._turn(context)
        rounds = window_rounds()
        if rounds:
            transcript = self._write_transcript(thread, turn, rounds)
            self._transcripts[(thread, turn)] = transcript
            prompt = review.build_window_prompt(transcript, focus, capabilities)
            return thread, turn, self.child_argv(thread, prompt, capabilities, window=True), transcript
        prompt = review.build_prompt(self.task, self.final_text, focus, capabilities)
        return thread, turn, self.child_argv(thread, prompt, capabilities), None

    def _drop_transcript(self, key):
        path = self._transcripts.pop(key, None)
        if path:
            try:
                os.unlink(path)
            except OSError:
                pass

    def _review_failed(self, context, error):
        thread = context.get("thread")
        turn = self._turn(context)
        if isinstance(thread, str) and thread:
            self.state.record(thread, turn, "failed", error=str(error))
        note(str(error))

    def background_review(self, context):
        if self.tool_calls < min_tool_calls():
            return  # chat, not work: no evidence to mine
        thread, turn, argv, _transcript = self._prepare(context)
        if not self.state.claim(thread, turn):
            self._drop_transcript((thread, turn))
            return  # already reviewed or running, here or in another yak
        self.workers.start(thread, turn, argv, self.child_environment(), BACKGROUND_TIMEOUT,
                           cwd=context.get("cwd") or self.cwd)

    def _review_finished(self, thread, turn, result):
        self._drop_transcript((thread, turn))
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
        thread, turn, argv, _transcript = self._prepare(context, focus or None)
        if not focus:
            entry = self.state.get(thread)
            if entry and entry.get("last_key") == turn and entry.get("status") == "ok":
                self._drop_transcript((thread, turn))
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
    except Exception as error:
        reply({"id": message["id"], "error": str(error) or repr(error)})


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
                    try:
                        evolve.handle_event(message.get("name"), message.get("params") or {}, message.get("context") or {})
                    except Exception as error:
                        # one bad event must not kill the resident mid-loop
                        note("event %s failed: %r" % (message.get("name"), error))
                    reply({"id": message["id"], "result": None})
                elif kind == "interrupt":
                    evolve.workers.cancel_all("interrupted")
            except Exception as error:
                note(str(error))
    finally:
        if evolve:
            evolve.shutdown()


if __name__ == "__main__":
    main()
