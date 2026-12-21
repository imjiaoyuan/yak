#!/usr/bin/env python3
"""subagent — delegate a task to a fresh yak in its own context window.

Copy to `~/.yak/extensions/subagent` (chmod +x) and `/reload`. The tool it
mounts is the reference's subagent idea in this repo's shape: the child is a real `yak`
process with its own window, its own tool subset and its own system prompt,
so a long reconnaissance burns the *child's* context and you receive the
conclusion instead of the transcript.

Agent definitions are markdown with frontmatter, one file per agent:

    ~/.yak/extensions/subagent/agents/scout.md   user-level (the plugin's
                                                 own home, like its main.py)
    <project>/.yak/extensions/subagent/agents/   project-level, walks up
                                 from cwd; the legacy <project>/.yak/agents/
                                 is still read after it and loses to it

    ---
    name: scout
    description: fast reconnaissance; returns compressed findings
    tools: -write, -edit, -bash   # like the CLI --tools flag: plain names
                                  # name tools outright, +name/-name edits the
                                  # mounted set, so this line is "everything
                                  # except the writers" and never names a tool
                                  # the child does not have
    model: openai/gpt-5-mini    # optional, else the child resolves like any yak
    thinking: low               # off|minimal|low|medium|high|xhigh, optional
    ---
    You are a scout. Report file:line facts, not prose. Never edit anything.

Four sample definitions ship in `extensions/subagent/agents/` — scout and reviewer
(inspect and report; the shipped reviewer also runs commands), planner
(think-only), worker (edits and runs commands) — and
two built-ins of the same names cover the case where no file exists at all.

How a child runs
----------------
    yak --json --no-session --tools <definition> \
        [--model M] [--thinking L] --append-system-prompt <body> "Task: ..."

With `fork: true` the child continues this conversation instead:
    yak --json --session <this thread> --fork "Task: ..."
inheriting the discussion so far on a branch of its own (the parent
transcript is untouched); the parent thread id rides every `call_tool`
frame's `context` — the extension never guesses it.

`--json` is the line-delimited event stream this extension parses: tool calls
become progress lines, the closing `result` object is the answer. Because the
child is a plain yak, everything the CLI can do (models, thinking levels,
tool subsets) is available to a definition, and nothing here can outlive a
`/reload`.

*Progress.* The child's stderr is streamed, and so is ours: every line this
extension writes to stderr while a call is in flight reaches the parent's
live tool log (`docs/extensions.md`). None of it enters either model's
context — the tool result is exactly the string we return.
*Budget.* A subagent takes minutes, so the initialize reply asks the host
for a matching `tool_timeout`. The deadline is enforced here, and the host's
kill is only the backstop: one call (a child, a batch or a chain) is bounded
by a shape-derived estimate — one child for a single, `MAX_PARALLEL` at a
time for a batch, all of them sequentially for a chain — capped by the
host's one-hour clamp (`YAK_SUBAGENT_CALL_TIMEOUT` narrows it further), and
each child by `YAK_SUBAGENT_TIMEOUT`. An estimate past the host clamp warns
on stderr before the wall ends the call, naming the split. A kill
reaches the child's own process group, because a child yak's bash tool leaves
`cargo`/`pytest` holding the stdout pipe this file reads.
*Env.* `YAK_SUBAGENT_TIMEOUT` (per child, 1500s), `YAK_SUBAGENT_CALL_TIMEOUT`
(per call, 3300s), `YAK_SUBAGENT_PARALLEL` (batch width, 4),
`YAK_SUBAGENT_WORKTREES=0` (no isolation), `YAK_SUBAGENT_MODEL` (default
child model), `YAK_SUBAGENT_APPROVAL=allow` (children run without approvals).
*Depth.* A child cannot spawn a child: we pass YAK_SUBAGENT_DEPTH down and
refuse when it is at the limit. The child's `--tools` whitelist excludes this
extension anyway, so the guard only has to catch a hand-run child.
*Team.* `mode: "team"` (with `task` and an optional `name`) starts a
RESIDENT teammate instead of a one-shot child: the teammate is a long-lived
`yak --rpc` process that keeps its session and stays addressable for the
rest of the conversation. Spawn it with its first task, then talk to it with
`send_message` (mid-run it steers the teammate's current round, idle it runs
as the next task), collect answers with `wait_agent`, check who is alive and
what they are doing with `list_agents`, stop a teammate's current run with
`interrupt_agent`. Teammates share the working directory — no worktree — and
coordinate on the shared task board `team_board.py` mounts (the spawn stamps
each teammate with `YAK_TEAM_BOARD`/`YAK_TEAM_NAME`/`YAK_TEAM_ROLE`, so its
board calls land on this team's board as its named owner). Teammates die
with the extension (their rpc stdin hits EOF) and cannot outlive a
`/reload`; ctrl+c disbands the team. Depth rules hold: a teammate cannot
spawn anything.
*Isolation.* Writers get a git worktree: when the working directory is a git
repo and the agent's `tools:` line names a mutating tool (write, edit or
bash), the child runs in `<tmp>/yak-wt-<pid>/<n>` on a fresh branch
`yak/subagent-<pid>-<n>`, so parallel writers never touch one tree. A
terminating writer commits its diff there (if any) and the parent repo
merges the branch back: a clean merge lands the changes, a conflict aborts
the merge and reports the branch for you to resolve, and the branch always
survives (deleted only after a clean merge) — nothing a writer did is ever
lost. Readers run in place. Writers refuse to start if a worktree cannot
be created, unless YAK_SUBAGENT_WORKTREES=0 explicitly disables isolation.
*Abort.* ctrl+c in the parent abandons the call; the host tells us with an
`interrupt` message, which a reader thread picks up while the main thread is
busy — every running child is killed on the spot (this is why stdin is read
by a thread rather than by the protocol loop).
*Trust.* The child runs without approvals: there is nobody at its terminal
to answer a prompt. The parent call is the approval point — this is an
ordinary exec-tier extension tool, and the definition's `tools:` line is
what the child may then touch. A read-only definition (the shipped scout) therefore
stays read-only.
"""

import json
import os
import queue
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

# A Windows console (and a CI runner with a legacy codepage) defaults to
# cp437/cp1252, where the progress glyphs below raise UnicodeEncodeError —
# inside a worker thread that costs the child's whole answer. Pin both streams
# to UTF-8; the host reads them as UTF-8 either way.
for _stream in (sys.stdout, sys.stderr):
    try:
        _stream.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, OSError, ValueError):
        pass

# Children allowed to run at once for a `tasks` batch.
MAX_PARALLEL = int(os.environ.get("YAK_SUBAGENT_PARALLEL") or 4)
# Nesting limit: a child may not delegate further.
MAX_DEPTH = 1
# Wall-clock deadline per child.
CHILD_TIMEOUT = int(os.environ.get("YAK_SUBAGENT_TIMEOUT") or 1500)
# Wall-clock deadline for one CALL. A chain or a batch runs several children
# and the host kills the call at its own `tool_timeout`, so the children share
# this bound instead of discovering it as a SIGKILL mid-write.
CALL_TIMEOUT = int(os.environ.get("YAK_SUBAGENT_CALL_TIMEOUT") or 3300)
# The host clamps an extension's `tool_timeout` to an hour (agent/ext/mod.rs).
HOST_MAX_TIMEOUT = 3600
# How long the stdout drain keeps waiting after the child itself exited: a
# process the child left behind used to hold that pipe for the whole run.
EOF_GRACE = 2.0
# The answer we hand back is a conclusion, not a transcript.
MAX_RESULT = 20000
# Writers (agents with a mutating tool) run in git worktrees unless this
# is set to 0.
WORKTREES = os.environ.get("YAK_SUBAGENT_WORKTREES", "1") != "0"
# The tools that make an agent a writer: any one of them means its edits
# need the worktree isolation.
MUTATING_TOOLS = {"write", "edit", "bash"}
# Lead-side default model for children whose definition names none: the
# definition's `model:` line still wins.
DEFAULT_MODEL = os.environ.get("YAK_SUBAGENT_MODEL", "").strip()
# Resident teammates: how long wait_agent blocks, and how many may live.
TEAM_WAIT_TIMEOUT = int(os.environ.get("YAK_TEAM_WAIT_TIMEOUT") or 600)
MAX_TEAMMATES = int(os.environ.get("YAK_TEAM_MAX") or 4)
# worktree roots are shared per process (parallel steps under one call).
_WORKTREE_SEQ = [0]
_WORKTREE_LOCK = threading.Lock()

BUILTIN_AGENTS = {
    "scout": {
        "description": "fast reconnaissance: returns compressed file:line facts",
        "tools": "-write,-edit,-bash",
        "prompt": (
            "You are a scout. Survey what was asked and report only what you "
            "found, as file:line facts and short quotes rather than prose. Say "
            "plainly what you did not find. Never edit anything."
        ),
    },
    "worker": {
        "description": "does the work: edits files, runs commands, verifies",
        "tools": "read,write,edit,bash",
        "prompt": (
            "You are a worker. Do the task, then verify it with the narrowest "
            "command that proves it. Report what changed and what you ran. "
            "Leave nothing half-applied."
        ),
    },
}

TOOL = {
    "name": "subagent",
    "description": (
        "Delegate to a subagent: a fresh yak with its own context window, its "
        "own tool subset and its own system prompt. Use it for reconnaissance "
        "that would flood this context, or to run one task several ways at "
        "once. Modes (pass exactly one): `task` plus optional `agent` for a "
        "single subagent; `tasks` for a parallel batch; `chain` for a "
        "pipeline where each step receives the previous answer; add `fork` "
        "(single task only) to run the child on a FORKED BRANCH of this "
        "conversation instead of a blank window, so it inherits the "
        "discussion so far (the parent transcript is untouched). mode team "
        "(with `task`, optional `agent` and `name`) instead starts "
        "a RESIDENT teammate: a long-lived agent you address by name with "
        "send_message, collect from with wait_agent, and track with "
        "list_agents — teammates share this working directory and the task "
        "board (team_task_*) and coordinate there. A subagent cannot ask "
        "questions, cannot spawn another subagent, and its tool access comes "
        "from its agent definition (read-only unless the definition says "
        "otherwise). You get its final answer, not its transcript."
    ),
    "parameters": {
        "type": "object",
        "properties": {
            "task": {"type": "string", "description": "the instruction for one subagent"},
            "agent": {
                "type": "string",
                "description": "agent definition name (scout, worker, or a *.md in extensions/subagent/agents)",
            },
            "mode": {
                "type": "string",
                "enum": ["task", "team"],
                "description": "task (default) runs to completion and returns the answer; team starts a resident teammate and returns its name at once",
            },
            "name": {
                "type": "string",
                "description": "teammate name for mode team (1-32 lowercase letters/digits/hyphens; default member-N); also the teammate's owner identity on the shared task board",
            },
            "tasks": {
                "type": "array",
                "description": "parallel batch",
                "items": {
                    "type": "object",
                    "properties": {
                        "agent": {"type": "string"},
                        "task": {"type": "string"},
                    },
                },
            },
            "chain": {
                "type": "array",
                "description": "sequential pipeline; each step sees the previous answer",
                "items": {
                    "type": "object",
                    "properties": {
                        "agent": {"type": "string"},
                        "task": {"type": "string"},
                    },
                },
            },
            "fork": {
                "type": "boolean",
                "description": (
                    "run the child on a forked branch of this conversation "
                    "so it inherits the context so far (single task only; "
                    "needs a persisted session — a --no-session parent has "
                    "no thread to fork)"
                ),
            },
        },
    },
}

# the four team surfaces: who is alive, talk, collect, stop — all no-ops
# with a clear refusal until a teammate exists
TEAM_TOOLS = [
    {
        "name": "list_agents",
        "description": (
            "List this session's resident teammates (started via subagent "
            "mode:\"team\"): who is running what, who has answered, and each "
            "teammate's own conversation thread"
        ),
        "parameters": {"type": "object", "properties": {}, "required": []},
    },
    {
        "name": "send_message",
        "description": (
            "Message one resident teammate by name: mid-run it steers the "
            "teammate's current work (picked up between tool rounds), idle it "
            "starts as the teammate's next task. The teammate's answer is "
            "collected with wait_agent, not here"
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "teammate name from subagent mode:\"team\" or list_agents"},
                "message": {"type": "string"},
            },
            "required": ["name", "message"],
        },
    },
    {
        "name": "wait_agent",
        "description": (
            "Wait for resident teammate(s) to finish their current run and "
            "return the final answer(s). Without `name`, waits for every "
            "running teammate. YAK_TEAM_WAIT_TIMEOUT bounds the wait (600s "
            "default)"
        ),
        "parameters": {
            "type": "object",
            "properties": {"name": {"type": "string", "description": "one teammate, or omit for all running ones"}},
            "required": [],
        },
    },
    {
        "name": "interrupt_agent",
        "description": (
            "Stop one resident teammate's current run (its queued messages "
            "still run afterwards); task-board ownership is unchanged"
        ),
        "parameters": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        },
    },
]

# progress
# One lock: the stdout parser and the stderr pump both write progress, and a
# half-written line would reach the parent as garbage.
_note_lock = threading.Lock()

# Live children, so an interrupt from the host can stop them: the protocol
# loop is blocked inside the call when it arrives, and only a reader thread
# is awake to hear it.
_children = set()
_children_lock = threading.Lock()
_abandoned = threading.Event()

# One call's wall clock, set by handle() and read by every child it spawns: a
# chain or a batch shares it, so the last step of a long call gets only what is
# left instead of outliving the host's cap.
_CALL_DEADLINE = [0.0]


def child_budget():
    """Seconds this child may run: its own deadline, or what the call has left
    when that is smaller. The small floor keeps a drained call from spawning a
    child it kills on sight."""
    own = float(CHILD_TIMEOUT)
    if not _CALL_DEADLINE[0]:
        return own
    return min(own, max(5.0, _CALL_DEADLINE[0] - time.time()))


def timeout_reason(budget):
    if budget + 0.5 < CHILD_TIMEOUT:
        return ("timed out after %ds — this call ran out of budget, not the child "
                "its own deadline (YAK_SUBAGENT_CALL_TIMEOUT)" % budget)
    return "timed out after %ds" % budget


def shape_budget(mode, count):
    """The wall clock one call can honestly need: a chain pays every child,
    a batch pays ceil(count / MAX_PARALLEL) waves, a single pays one. The
    60s slack covers the merges and the result assembly around the children."""
    if mode == "chain":
        need = count * CHILD_TIMEOUT
    elif mode == "parallel":
        need = -(-count // MAX_PARALLEL) * CHILD_TIMEOUT
    else:
        need = CHILD_TIMEOUT
    return need + 60


def set_call_budget(mode, count):
    """Derive the call deadline from the call's shape instead of one fixed
    number: a two-step chain died at the old fixed 3300s wall it never
    should have shared with a single child. An explicit
    YAK_SUBAGENT_CALL_TIMEOUT stays the ceiling; an estimate past the host's
    clamp cannot be honored, so say so (stderr reaches the live tool log,
    never the context) and run under the backstop."""
    need = shape_budget(mode, count)
    if os.environ.get("YAK_SUBAGENT_CALL_TIMEOUT"):
        need = min(need, CALL_TIMEOUT)
    cap = HOST_MAX_TIMEOUT - 30
    if need > cap:
        note("this %s of %d children needs ~%ds but the host caps one call at "
             "%ds — split it into several calls or lower YAK_SUBAGENT_TIMEOUT"
             % (mode, count, need, HOST_MAX_TIMEOUT))
        need = cap
    _CALL_DEADLINE[0] = time.time() + need


# Children lead their own process group so a kill reaches what they spawned:
# a child yak's bash tool leaves `cargo`/`pytest` holding its stdout pipe, and
# a kill of the yak alone leaves the reader below blocked on a pipe nobody
# closes — the host then SIGKILLs the whole call and every cleanup is lost.
_CHILD_GROUP = (
    {"creationflags": getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)}
    if os.name == "nt"
    else {"start_new_session": True}
)


def kill_child(child):
    """Kill one child and everything it spawned; never raises. `taskkill /T`
    walks the spawn chain on windows, killpg needs the child's own group."""
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/F", "/T", "/PID", str(child.pid)],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=15,
            )
            return
        except (OSError, subprocess.SubprocessError):
            pass
    else:
        try:
            os.killpg(child.pid, signal.SIGKILL)
            return
        except OSError:
            pass  # no group left to signal: fall back to the process itself
    try:
        child.kill()
    except OSError:
        pass


def note(line):
    line = line.rstrip("\n")
    with _note_lock:
        try:
            sys.stderr.write(line + "\n")
        except UnicodeError:
            # progress is best-effort: never let a glyph take down a run
            sys.stderr.write(line.encode("ascii", "replace").decode("ascii") + "\n")
        sys.stderr.flush()


def stop_children():
    _abandoned.set()
    with _children_lock:
        running = list(_children)
    if running:
        note("[subagent] interrupted: stopping %d child agent(s)" % len(running))
    for child in running:
        kill_child(child)


def reply(obj):
    # stdout carries the protocol: a reply must never interleave with a
    # lane frame another thread is writing mid-line
    with _out_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()


# Lane frames: id-less `{"type":"lane",..}` lines the host renders as
# one rewritten status row per lane while the call is in flight (the
# parallel-progress display). stderr stays the fire-and-forget channel.
_out_lock = threading.RLock()

# The live-lane registry: one row per child, in start order. `run` rows are
# repainted every second with a spinner frame and the elapsed time (the
# quiet minutes while a child's first model round streams are the dead
# window this exists to kill), `queued`/`done`/`fail` rows stay put.
_LIVE = {}
_LIVE_LOCK = threading.Lock()
_SPINNER = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
_TICK_MS = 0.125  # ~8fps: a lane's spinner and elapsed clock must move as
                 # smoothly as the host's own 16fps frame, not once a second


def _send_lane(name, text):
    text = text.rstrip("\n")[:160]
    with _out_lock:
        try:
            sys.stdout.write(json.dumps({"type": "lane", "lane": name, "text": text}) + "\n")
            sys.stdout.flush()
        except (OSError, ValueError):
            pass  # progress is best-effort, never worth a crash


def _render_lane(label, frame=None):
    with _LIVE_LOCK:
        slot = _LIVE.get(label) or {"state": "run", "t0": time.time(), "text": ""}
        state, text, t0 = slot["state"], slot["text"], slot["t0"]
    if state == "queued":
        return "· queued%s" % ((" · " + text) if text else "")
    if state == "done":
        return "✓ %s" % text
    if state == "fail":
        return "✗ %s" % text
    spin = frame or _SPINNER[int(t0 * 7) % len(_SPINNER)]
    return "%s %ds · %s" % (spin, max(0, int(time.time() - t0)), text)


def lane(name, text, state="run"):
    """Update one lane's status text; `state` moves it queued/run/done/fail.
    A `run` update from a queued lane starts its clock."""
    with _LIVE_LOCK:
        slot = _LIVE.setdefault(name, {"t0": time.time(), "state": "run", "text": ""})
        slot["text"] = text
        if state in ("done", "fail"):
            slot["state"] = state
        elif state == "run":
            if slot["state"] == "queued":
                slot["t0"] = time.time()
            slot["state"] = "run"
        else:
            slot["state"] = state
    _send_lane(name, _render_lane(name))


def _tick_loop(stop):
    frame = 0
    while not stop.wait(_TICK_MS):
        frame += 1
        spin = _SPINNER[frame % len(_SPINNER)]
        with _LIVE_LOCK:
            labels = [l for l, s in _LIVE.items() if s["state"] == "run"]
        for l in labels:
            _send_lane(l, _render_lane(l, frame=spin))


def start_ticker():
    stop = threading.Event()
    t = threading.Thread(target=_tick_loop, args=(stop,), daemon=True)
    t.start()
    return stop


def stop_ticker(stop):
    stop.set()


# agents
def user_dir():
    return os.environ.get("YAK_USER_PATH") or os.path.join(os.path.expanduser("~"), ".yak")


def project_agent_dirs(start):
    """`.yak` agent dirs from the filesystem root down to cwd: the nearest
    one is last, and a later definition replaces an earlier one by name.
    The plugin-owned home (extensions/subagent/agents) wins over the legacy
    bare .yak/agents beside it."""
    dirs, path = [], os.path.abspath(start)
    while True:
        dirs.append(os.path.join(path, ".yak", "agents"))
        dirs.append(os.path.join(path, ".yak", "extensions", "subagent", "agents"))
        parent = os.path.dirname(path)
        if parent == path:
            return list(reversed(dirs))
        path = parent


def parse_definition(path):
    """Frontmatter + body; anything unreadable is skipped, never fatal."""
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            text = f.read()
    except OSError:
        return None
    fields, body = {}, text
    if text.startswith("---"):
        end = text.find("\n---", 3)
        if end != -1:
            fields = {}
            for line in text[3:end].splitlines():
                key, _, value = line.partition(":")
                if value.strip():
                    # an unquoted ` # ` starts a comment, the yaml convention:
                    # the shipped samples annotate their tools: lines inline
                    value = value.split(" #", 1)[0].strip()
                    if value:
                        fields[key.strip().lower()] = value.strip()
            body = text[end + 4:]
    name = fields.get("name") or os.path.splitext(os.path.basename(path))[0]
    return {
        "name": name,
        "description": fields.get("description", ""),
        "tools": fields.get("tools", ""),
        "model": fields.get("model", ""),
        "thinking": fields.get("thinking", ""),
        "prompt": body.strip(),
        "source": path,
    }


def load_agents():
    """Built-ins first, then user definitions, then project ones: discovery
    from the outside in, each layer overriding the one before it."""
    agents = {}
    for name, spec in BUILTIN_AGENTS.items():
        agents[name] = dict(spec, name=name, model="", thinking="", source="built-in")
    homes = [os.path.join(user_dir(), "extensions", "subagent", "agents")]
    homes += project_agent_dirs(os.getcwd())
    for home in homes:
        if not os.path.isdir(home):
            continue
        for entry in sorted(os.listdir(home)):
            if not entry.endswith(".md"):
                continue
            spec = parse_definition(os.path.join(home, entry))
            if spec and spec["prompt"]:
                agents[spec["name"]] = spec
    return agents


def child_tools(agent):
    """The definition's whitelist, minus this extension: a child that cannot
    name the tool cannot call it, whatever the depth guard says."""
    names = [t.strip() for t in agent.get("tools", "").split(",")]
    return [t for t in names if t and t not in ("subagent", "task")]


def selects_mutating(entries):
    """Whether a resolved tool list lets the child touch anything: a plain
    name must be one of the mutating tools; a `-name` list strips them
    instead (the CLI's modifier form), so it mutates only if some mutating
    tool survives the subtractions — `-bash` alone still leaves write."""
    plain = [e for e in entries if not e.startswith(("+", "-"))]
    if plain:
        return bool(MUTATING_TOOLS & set(plain))
    mutating = set(MUTATING_TOOLS)
    for entry in entries:
        if entry.startswith("-"):
            mutating.discard(entry[1:])
        elif entry.startswith("+"):
            if entry[1:] in MUTATING_TOOLS:
                mutating.add(entry[1:])
    return bool(mutating)


def yak_binary():
    return os.environ.get("YAK_BIN") or shutil.which("yak") or shutil.which("yak.exe")


TEAM_TOOL_NAMES = ["team_task_create", "team_task_get", "team_task_list", "team_task_update"]


def team_board_available():
    """Whether team_board.py is mounted anywhere the child would discover it:
    only then does the teammate's whitelist name the board tools (--tools is
    a strict allowlist; naming an absent extension's tool fails the child)."""
    homes = [os.path.join(user_dir(), "extensions")]
    path = os.path.abspath(os.getcwd())
    while True:
        homes.append(os.path.join(path, ".yak", "extensions"))
        parent = os.path.dirname(path)
        if parent == path:
            break
        path = parent
    for home in homes:
        for entry in ("team_board.py", os.path.join("team_board", "main.py")):
            if os.path.isfile(os.path.join(home, entry)):
                return True
    return False


# worktree isolation
def _hostname():
    import socket
    try:
        return socket.gethostname() or "localhost"
    except OSError:
        return "localhost"


def git(repo, *args, **kw):
    """One git invocation; returns (rc, out). Never raises and never hangs:
    a caller can report a failed git without crashing, and
    run(timeout=..) alone cannot guarantee that on Windows — after the kill
    it still waits for the pipes to close, and whatever holds them can hold
    the thread forever. The second, hard deadline leaks the git process
    rather than hanging the extension.

    The environment pins git to non-interactive mode: prompts, pagers and
    color must never block a pipe-only grandchild on a CI console. The
    global config stays in play except where it would break us: an
    `ident`-needing write (commit) gets an explicit `-c user.*` identity so
    it never depends on (nor reads) any gitconfig — a missing identity
    used to fail the commit silently and the worktree was then dropped
    with all the child's uncommitted changes gone.
    """
    env = dict(os.environ)
    env.update({
        "TERM": "dumb",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_PAGER": "cat",
        "PAGER": "cat",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_ATTR_NOSYSTEM": "1",
        "LC_ALL": "C",
    })
    argv = ["git", "-C", repo] + list(args)
    # an identity-needing write (commit) carries its own -c user.* identity:
    # it must never depend on (nor read) any gitconfig — a missing identity
    # used to fail the commit silently and the worktree was then dropped
    # with all the child's uncommitted changes gone
    if kw.get("ident"):
        env.pop("GIT_CONFIG_GLOBAL", None)
        argv[1:1] = [
            "-c", "user.name=yak-subagent",
            "-c", "user.email=yak-subagent@%s" % _hostname(),
        ]
    try:
        p = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", errors="replace",
            env=env,
        )
        try:
            out, err = p.communicate(timeout=30)
            return p.returncode, (out + err).strip()
        except subprocess.TimeoutExpired:
            p.kill()
            try:
                p.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                pass  # leaked on purpose: this thread must not hang with it
            return 1, "git timed out after 30s"
    except OSError as e:
        return 1, str(e)


def repo_root(start):
    """The repo root above `start`, or (None, why)."""
    rc, out = git(start, "rev-parse", "--show-toplevel")
    if rc != 0:
        return None, out or "git rev-parse failed"
    root = out.splitlines()[0] if out else None
    if not root:
        return None, "git rev-parse returned nothing"
    return root, ""


def is_writer(agent):
    return selects_mutating(child_tools(agent))


def make_worktree(root):
    """One worktree on its own branch: returns (path, branch) or (None, why).
    The whole add runs under the lock: concurrent `worktree add` on one repo
    races inside .git/worktrees (and its locks behave differently on Windows
    filesystems), so forking trees serializes — the child runs, which is the
    slow part, still overlap."""
    with _WORKTREE_LOCK:
        _WORKTREE_SEQ[0] += 1
        n = _WORKTREE_SEQ[0]
        base = os.path.join(
            tempfile.gettempdir(), "yak-wt-%d" % os.getpid())
        path = os.path.join(base, "wt-%d" % n)
        branch = "yak/subagent-%d-%d" % (os.getpid(), n)
        os.makedirs(base, exist_ok=True)
        rc, base_commit = git(root, "rev-parse", "--verify", "HEAD^{commit}")
        if rc != 0:
            return None, "cannot resolve a base commit: %s" % first_line(base_commit)
        rc, out = git(root, "worktree", "add", "-b", branch, path, base_commit)
    if rc != 0:
        return None, "git worktree add failed: %s" % (out.splitlines()[-1] if out else path)
    return path, branch


def commit_worktree(path):
    """Commit the child's diff inside the worktree. Returns (committed,
    why_not): `committed` is False for both an empty diff (nothing to do)
    and a failure (reported, never fatal — the tree stays for inspection)."""
    rc, _ = git(path, "add", "-A")
    if rc != 0:
        return False, "git add failed in the worktree"
    rc, out = git(path, "diff", "--cached", "--quiet")
    if rc == 0:
        return False, ""  # no changes: nothing to merge
    if rc != 1:  # not "differs": git itself failed
        return False, "git diff failed in the worktree"
    rc, out = git(
        path, "commit", "-m", "subagent changes",
        "--no-verify", "-q", ident=True)
    return (rc == 0), ("" if rc == 0 else "git commit failed: %s" % first_line(out))


def merge_back(root, branch, path):
    """Merge a writer's branch into the parent repo. Returns a one-line
    status for the tool result: merged|conflict|none, plus detail."""
    rc, out = git(root, "merge", "--no-edit", branch)
    if rc == 0:
        if "Already up to date" in out or "Already up-to-date" in out:
            return "none", "nothing to merge"
        return "merged", out.splitlines()[0] if out else branch
    # a conflict leaves MERGE_HEAD behind and must be aborted so the parent
    # tree is never left mid-merge; a dirty-tree refusal fails before any
    # merge state exists (there abort would itself error). Both keep the
    # branch for the human
    if git(root, "rev-parse", "-q", "--verify", "MERGE_HEAD")[0] == 0:
        git(root, "merge", "--abort")
    first = next((l for l in out.splitlines() if "CONFLICT" in l), None)
    detail = first or (out.splitlines()[0] if out else "merge failed")
    return "conflict", "%s — branch %s kept; resolve with git merge %s" % (
        detail, branch, branch)


def drop_worktree(root, path):
    rc, _ = git(root, "worktree", "remove", "--force", path)
    if rc != 0:
        note("[subagent] warning: could not remove the worktree %s; it stays on disk" % path)


# one child
def run_child(binary, agent, prompt, label, depth, isolate=False, merge_lock=None,
              session=None):
    """Run one child to completion. Returns (ok, text). With `isolate` the
    child runs in a fresh git worktree whose diff is committed and merged
    back (see the module docstring); the merge verdict lands in the text.
    With `session` the child continues that thread on a FORKED BRANCH
    (`--session ID --fork`): it starts from this conversation's context
    and appends only its own branch — the parent transcript is untouched."""
    tools = child_tools(agent)
    cwd = None
    wt = None  # (path, branch, root) when isolated
    if isolate:
        # trace frames: a lane before each git stage, so a hang anywhere in
        # the chain is visible in the parent's --json stream instead of a
        # silent stall (the exact bug this pinned down on windows CI)
        lane(label, "resolving the repo")
        root, why_not = repo_root(os.getcwd())
        if not root:
            return False, "[%s] writer not started: %s" % (label, first_line(why_not))
        lane(label, "forking a worktree")
        path, branch = make_worktree(root)
        if not path:
            return False, "[%s] writer not started: %s" % (label, branch)
        wt = (path, branch, root)
        cwd = path
    if session:
        # a fork child keeps its session (its branch must persist in the
        # thread file, that is what a fork is) — so no --no-session here
        cmd = [binary, "--json", "--session", session, "--fork"]
    else:
        cmd = [binary, "--json", "--no-session"]
    if os.environ.get("YAK_SUBAGENT_APPROVAL") == "allow":
        # opt-in: answer the ask-list prompts with allow (hardcoded
        # refusals still deny); without it a child hitting `rm` fails
        # closed and the model quietly routes around the list
        cmd += ["--approval", "allow"]
    if tools:
        cmd += ["--tools", ",".join(tools)]
    model = agent.get("model") or DEFAULT_MODEL
    if model:
        cmd += ["-m", model]
    if agent.get("thinking"):
        cmd += ["--thinking", agent["thinking"]]
    if agent.get("prompt"):
        cmd += ["--append-system-prompt", agent["prompt"]]
    cmd.append(prompt)
    env = dict(os.environ, YAK_SUBAGENT_DEPTH=str(depth + 1))
    lane(label, "starting · tools: %s%s" % (
        ",".join(tools) or "none", " · worktree %s" % wt[1] if wt else ""))
    try:
        child = subprocess.Popen(
            cmd,
            # stdin is explicitly empty: the child must never read the pipe
            # this extension talks to the host over (a non-tty stdin makes
            # yak append it to the prompt, and it would block forever)
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            # the child yak writes UTF-8 whatever the platform default is;
            # the default locale decoder (cp1252 on Windows) dies on a byte
            # it has no glyph for, which would silently kill this reader
            encoding="utf-8", errors="replace",
            env=env,
            cwd=cwd,
            **_CHILD_GROUP,
        )
    except OSError as e:
        return False, "cannot start the subagent (%s); set YAK_BIN to the yak binary" % e

    tail = []

    def pump_stderr():
        # the child's stderr is status, not a transcript: the last line rides
        # the lane row (a retry notice, an approval refusal), the full tail
        # still lands in the result text when the child fails
        for line in child.stderr:
            line = line.rstrip("\n")
            if len(tail) == 8:
                tail.pop(0)
            tail.append(line)
            if line.strip():
                lane(label, first_line(line))

    pump = threading.Thread(target=pump_stderr, daemon=True)
    pump.start()
    with _children_lock:
        _children.add(child)
        abandoned = _abandoned.is_set()
    if abandoned:  # the interrupt landed between spawn and registration
        kill_child(child)

    started = time.time()
    budget = child_budget()
    deadline = started + budget
    final, error, calls, usage = None, None, 0, None

    # The deadline has to cover the stream, and the stream has to be
    # abandonable: `for line in child.stdout` blocks on readline with no bound,
    # so a child that stalls — or one whose killed grandchild still holds the
    # pipe — would hang this call until the host SIGKILLs the extension, and
    # the worktree verdict, the answer and the cleanup all die with it.
    events = queue.Queue()

    def pump_stdout():
        try:
            for line in child.stdout:
                events.put(line)
        except (OSError, ValueError):
            pass
        events.put(None)

    threading.Thread(target=pump_stdout, daemon=True).start()
    exited_at = None
    try:
        while True:
            if time.time() >= deadline:
                note("[%s] timed out after %ds: killing the child and what it spawned"
                     % (label, budget))
                kill_child(child)
                error = timeout_reason(budget)
                break
            try:
                line = events.get(timeout=0.5)
            except queue.Empty:
                now = time.time()
                if exited_at is None and child.poll() is not None:
                    exited_at = now
                elif exited_at is not None and now - exited_at > EOF_GRACE:
                    # the child is gone, so no protocol line can follow: its
                    # pipe is held open by something it spawned, take that down
                    kill_child(child)
                    break
                continue
            if line is None:
                break
            line = line.strip()
            if not line:
                continue
            try:
                event = json.loads(line)
            except ValueError:
                # not our protocol (a stray banner?): stderr's diagnostics
                # tail already has the reason, skip it rather than dying
                continue
            kind = event.get("type")
            if kind == "tool_start":
                calls += 1
                lane(label, "%s: %s" % (event.get("name"), event.get("preview", "")[:110]))
            elif kind == "tool_end" and event.get("is_error"):
                lane(label, "✗ %s" % event.get("summary", "")[:110])
            elif kind == "tool_results_pruned":
                lane(label, "pruned %s tool results" % event.get("count"))
            elif kind == "compacted":
                lane(label, "compacted context (%s messages)" % event.get("removed"))
            elif kind == "stream_recovered":
                lane(label, "stream dropped, recovered %s chars" % event.get("chars"))
            elif kind == "result":
                final = event.get("text") or ""
                usage = event.get("usage") or {}
            elif kind == "error":
                error = event.get("message") or "the subagent failed"
        try:
            status = child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            kill_child(child)
            status = -9
            error = error or "the child did not exit when it was killed"
        pump.join()
    finally:
        with _children_lock:
            _children.discard(child)

    secs = time.time() - started
    if wt:
        path, branch, root = wt
        verdict, detail = "none", ""
        if _abandoned.is_set():
            drop_worktree(root, path)  # interrupted: the branch survives
            lane(label, "interrupted (branch %s kept)" % branch, state="fail")
            return False, "[%s] interrupted (branch %s kept)" % (label, branch)
        if status != 0 or error:
            # a failed writer's tree may still hold partial edits: keep the
            # worktree and branch for inspection, report where they are
            lane(label, "failed; worktree kept: %s" % path)
            detail = error or ("the subagent exited with status %d" % status)
            if tail:
                detail += "\n" + "\n".join(tail)
            return False, "[%s] %s\nworktree kept: %s (branch %s)" % (label, detail, path, branch)
        committed, why = commit_worktree(path)
        if committed:
            if merge_lock is not None:
                with merge_lock:
                    verdict, detail = merge_back(root, branch, path)
            else:
                verdict, detail = merge_back(root, branch, path)
        else:
            verdict = "none"
            detail = why or "no changes"
            if why:
                lane(label, "worktree not committed: %s (kept for inspection)" % first_line(why))
        if verdict == "merged" or (verdict == "none" and not why):
            # only a truly clean tree (no diff at all) may be dropped, and a
            # merged or empty branch may go with it: a commit that failed
            # keeps both, so nothing the child wrote is ever lost
            drop_worktree(root, path)
            # only after the worktree is gone can the branch be deleted
            # (git refuses while a worktree holds it checked out)
            git(root, "branch", "-D", branch)
        lane(label, "worktree %s: %s" % (verdict, first_line(detail)))
    if _abandoned.is_set():
        lane(label, "interrupted", state="fail")
        return False, "[%s] interrupted" % label
    if status != 0 or error:
        detail = error or ("the subagent exited with status %d" % status)
        if tail:
            detail += "\n" + "\n".join(tail)
        lane(label, "failed: %s" % first_line(detail), state="fail")
        return False, "[%s] %s" % (label, detail)
    spent = ""
    if usage:
        spent = " · %s in / %s out" % (thousands(usage.get("input")), thousands(usage.get("output")))
    lane(label, "done: %d tool calls · %.0fs%s" % (calls, secs, spent), state="done")
    header = "[%s] %d tool calls · %.0fs%s\n" % (label, calls, secs, spent)
    if wt and verdict == "none" and why:
        # the diff never became a commit: say where it still lives
        header += "uncommitted changes kept in worktree %s (branch %s): %s\n" % (
            path, branch, first_line(why))
    if wt and verdict not in ("none",):
        header += "merge %s: %s\n" % (verdict, detail)
    return True, header + (final if final is not None else "(no answer)")


# team mode — resident teammates over `yak --rpc`
#
# A teammate is a long-lived child process driven by the rpc protocol: we
# write prompt when idle and steer while running. The reader accounts for
# actual acknowledgements, so racing completion cannot silently lose a message
# or inflate the count of expected results.
_TEAM = {}
_TEAM_LOCK = threading.RLock()
_TEAM_SEQ = [0]
_TEAM_IO = threading.Lock()  # one stdin write at a time, across teammates

if os.name == "nt":
    import msvcrt

    def _board_lock(f):
        msvcrt.locking(f.fileno(), msvcrt.LK_LOCK, 1)

    def _board_unlock(f):
        msvcrt.locking(f.fileno(), msvcrt.LK_UNLCK, 1)
else:
    import fcntl

    def _board_lock(f):
        fcntl.flock(f.fileno(), fcntl.LOCK_EX)

    def _board_unlock(f):
        fcntl.flock(f.fileno(), fcntl.LOCK_UN)


def team_key(session_thread):
    """The team's board identity, the same rule team_board.py applies."""
    key = os.environ.get("YAK_TEAM_BOARD") or session_thread or ("cwd:" + os.getcwd())
    return "".join(c if c.isalnum() or c in "._-" else "_" for c in key)


def team_register(session_thread, name, entry):
    """Append one teammate to the board's members registry so team_board.py
    can validate reassign owners; historical entries stay readable."""
    path = os.path.join(user_dir(), "teams", team_key(session_thread) + ".members.json")
    try:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        # The lock covers the read too: a registrar that read the members and
        # only then took the lock would overwrite an entry written in between.
        # `_TEAM_LOCK` serializes threads in this process (they share one temp
        # name); the file lock serializes processes.
        with _TEAM_LOCK:
            with open(os.path.join(os.path.dirname(path), team_key(session_thread) + ".json.lock"), "a+") as lf:
                _board_lock(lf)
                try:
                    try:
                        with open(path, encoding="utf-8") as f:
                            data = json.load(f)
                    except (OSError, json.JSONDecodeError):
                        data = {}
                    data.setdefault("lead", session_thread or ("cwd:" + os.getcwd()))
                    data.setdefault("members", {})[name] = entry
                    tmp = "%s.%d.tmp" % (path, os.getpid())
                    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                    try:
                        os.write(fd, json.dumps(data, indent=1).encode("utf-8"))
                        os.fsync(fd)
                    finally:
                        os.close(fd)
                    os.replace(tmp, path)
                finally:
                    _board_unlock(lf)
    except OSError as e:
        note("[subagent] warning: could not write the members registry: %s" % e)


def _mate_send(mate, message):
    """Submit one message and wait for its RPC acknowledgement."""
    with _TEAM_LOCK:
        idle = not mate["busy"]
        ident = "m%d" % _TEAM_SEQ[0]
        _TEAM_SEQ[0] += 1
        kind = "prompt" if idle else "steer"
        frame = json.dumps({"id": ident, "type": kind, "message": message})
        ready = threading.Event()
        response = {}
        mate["acks"][ident] = (ready, response)
    try:
        with _TEAM_IO:
            mate["proc"].stdin.write(frame + "\n")
            mate["proc"].stdin.flush()
        if not ready.wait(10):
            return False, idle, "timed out waiting for teammate acknowledgement"
        if not response.get("success"):
            return False, idle, response.get("error") or "teammate rejected the message"
        with _TEAM_LOCK:
            mate["last_activity"] = first_line(message)
        return True, response.get("data", {}).get("disposition") == "started", None
    except (OSError, ValueError):
        mate["alive"] = False
        return False, idle, "teammate %s is gone (its process exited)" % mate["name"]
    finally:
        with _TEAM_LOCK:
            mate["acks"].pop(ident, None)


def _mate_reader(mate):
    """One teammate's stdout: --json-shaped run events plus rpc responses."""
    for line in mate["proc"].stdout:
        line = line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        kind = event.get("type")
        if kind == "response":
            with _TEAM_LOCK:
                ack = mate["acks"].get(event.get("id"))
                if ack:
                    ready, response = ack
                    response.update(event)
                    if event.get("success") and event.get("data", {}).get("disposition") == "started":
                        mate["expected"] += 1
                        mate["busy"] = True
                    ready.set()
        elif kind == "session":
            mate["thread"] = event.get("thread")
        elif kind == "tool_start":
            mate["last_activity"] = "%s: %s" % (event.get("name"), first_line(event.get("preview", "")))
        elif kind == "tool_end" and event.get("is_error"):
            mate["last_activity"] = "✗ %s" % first_line(event.get("summary", ""))
        elif kind in ("result", "error"):
            with _TEAM_LOCK:
                mate["expected"] = max(0, mate["expected"] - 1)
                mate["busy"] = mate["expected"] > 0
                if kind == "result":
                    mate["last_text"] = event.get("text") or ""
                    mate["last_activity"] = "answered"
                else:
                    mate["last_text"] = ""
                    mate["last_error"] = event.get("message") or "the teammate failed"
                    mate["last_activity"] = "✗ %s" % first_line(mate["last_error"])
    mate["alive"] = False


def _mate_stderr(mate):
    tail = mate["stderr_tail"]
    for line in mate["proc"].stderr:
        line = line.rstrip("\n")
        if len(tail) == 8:
            tail.pop(0)
        tail.append(line)


def _reap(mate):
    if mate["proc"].poll() is not None:
        mate["alive"] = False


def team_spawn(args, agents, depth, session_thread):
    """Start one resident teammate; returns the tool result string."""
    task = (args.get("task") or "").strip()
    if not task:
        return "error: mode team needs a `task` — the teammate's first assignment"
    agent_name = (args.get("agent") or "worker").strip()
    if agent_name not in agents:
        return unknown(agents, agent_name)
    binary = yak_binary()
    if not binary:
        return "error: cannot find the yak binary; set YAK_BIN"
    name = (args.get("name") or "").strip()
    with _TEAM_LOCK:
        for mate in _TEAM.values():
            _reap(mate)
        taken = {n for n, m in _TEAM.items() if m["alive"]}
        if len(taken) >= MAX_TEAMMATES:
            return "error: %d teammates already live (YAK_TEAM_MAX); collect or interrupt one first" % MAX_TEAMMATES
    if not name:
        n = 1
        while "member-%d" % n in taken:
            n += 1
        name = "member-%d" % n
    if not (1 <= len(name) <= 32) or not all(c.islower() or c.isdigit() or c == "-" for c in name) or not name[0].isalpha() or name == "lead":
        return "error: name must be 1-32 lowercase letters/digits/hyphens starting with a letter, not 'lead'"
    with _TEAM_LOCK:
        if name in taken:
            return "error: a teammate named %s already lives; pick another name" % name

    agent = agents[agent_name]
    tools = child_tools(agent)
    # a definition with an explicit whitelist would lock the teammate out of
    # the shared board: name the board tools too, but only when the board
    # extension is actually mounted (--tools is strict)
    if tools and team_board_available():
        tools = tools + [t for t in TEAM_TOOL_NAMES if t not in tools]
    cmd = [binary, "--rpc"]
    if os.environ.get("YAK_SUBAGENT_APPROVAL") == "allow":
        cmd += ["--approval", "allow"]
    if tools:
        cmd += ["--tools", ",".join(tools)]
    model = agent.get("model") or DEFAULT_MODEL
    if model:
        cmd += ["-m", model]
    if agent.get("thinking"):
        cmd += ["--thinking", agent["thinking"]]
    if agent.get("prompt"):
        cmd += ["--append-system-prompt", agent["prompt"]]
    # teammates share this working directory on purpose (one checkout is what
    # the board coordinates): no worktree, unlike one-shot writers
    env = dict(
        os.environ,
        YAK_SUBAGENT_DEPTH=str(depth + 1),
        YAK_TEAM_BOARD=team_key(session_thread),
        YAK_TEAM_NAME=name,
        YAK_TEAM_ROLE="worker",
    )
    mate = {
        "name": name,
        "agent": agent_name,
        "proc": None,
        "busy": False,
        "expected": 0,
        "acks": {},
        "alive": True,
        "thread": None,
        "last_text": "",
        "last_error": "",
        "last_activity": "",
        "stderr_tail": [],
        "started": time.time(),
    }
    try:
        mate["proc"] = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            **_CHILD_GROUP,
        )
    except OSError as e:
        return "error: cannot start the teammate (%s); set YAK_BIN" % e
    threading.Thread(target=_mate_reader, args=(mate,), daemon=True).start()
    threading.Thread(target=_mate_stderr, args=(mate,), daemon=True).start()
    with _children_lock:
        _children.add(mate["proc"])
    team_register(session_thread, name, {"agent": agent_name, "started": int(mate["started"])})
    accepted, _was_idle, why = _mate_send(mate, "Task: " + task)
    if not accepted:
        return "error: %s\n%s" % (why, "\n".join(mate["stderr_tail"]))
    with _TEAM_LOCK:
        _TEAM[name] = mate
    return (
        "[%s] teammate started (%s)\n"
        "Address it with send_message, collect with wait_agent, see it on "
        "list_agents. Its board identity is %s; team_board tools land on this "
        "team's shared board when installed. Task: %s"
        % (name, agent_name, name, first_line(task))
    )


def team_list(_args):
    with _TEAM_LOCK:
        mates = list(_TEAM.values())
        for mate in mates:
            _reap(mate)
        alive = [m for m in mates if m["alive"]]
    if not alive:
        return "no resident teammates — start one with subagent mode:\"team\""
    rows = []
    for m in sorted(alive, key=lambda m: m["started"]):
        state = "running: %s" % m["last_activity"] if m["busy"] else ("idle · last: %s" % first_line(m["last_text"]) if m["last_text"] else "idle")
        rows.append("%s (%s, thread %s)\n    %s" % (m["name"], m["agent"], m["thread"] or "starting", state))
    return "resident teammates:\n\n" + "\n".join(rows)


def team_send(args):
    name = (args.get("name") or "").strip()
    message = str(args.get("message") or "").strip()
    if not name or not message:
        return "error: pass the teammate `name` and the `message`"
    with _TEAM_LOCK:
        mate = _TEAM.get(name)
        if mate:
            _reap(mate)
    if mate is None or not mate["alive"]:
        return "error: no teammate named %s — list_agents shows who lives" % name
    accepted, was_idle, why = _mate_send(mate, message)
    if not accepted:
        return "error: %s" % why
    return (
        "[%s] %s\ncollect the answer with wait_agent name:\"%s\""
        % (name, "queued as its next task" if was_idle else "steered its current run", name)
    )


def team_interrupt(args):
    name = (args.get("name") or "").strip()
    with _TEAM_LOCK:
        mate = _TEAM.get(name)
        if mate:
            _reap(mate)
    if mate is None or not mate["alive"]:
        return "error: no teammate named %s" % name
    with _TEAM_LOCK:
        frame = json.dumps({"id": "m%d" % _TEAM_SEQ[0], "type": "abort"})
        _TEAM_SEQ[0] += 1
    try:
        with _TEAM_IO:
            mate["proc"].stdin.write(frame + "\n")
            mate["proc"].stdin.flush()
    except (OSError, ValueError):
        mate["alive"] = False
        return "error: teammate %s is gone" % name
    return (
        "[%s] run aborted; it ends with an interrupted result (collect with "
        "wait_agent). Queued messages still run afterwards; its task-board "
        "ownership is unchanged" % name
    )


def team_wait(args):
    name = (args.get("name") or "").strip()
    deadline = time.time() + TEAM_WAIT_TIMEOUT
    ticker = start_ticker()
    try:
        while True:
            if _abandoned.is_set():
                return "[team] interrupted"
            with _TEAM_LOCK:
                mates = list(_TEAM.values())
                for mate in mates:
                    _reap(mate)
                targets = [m for m in mates if m["alive"] and (not name or m["name"] == name)]
                if name and not targets:
                    return "error: no teammate named %s" % name
                busy = [m for m in targets if m["busy"]]
                snapshot = {m["name"]: dict(m) for m in targets}
            if not busy:
                break
            for m in busy:
                lane("team %s" % m["name"], m["last_activity"] or "working")
            if time.time() >= deadline:
                still = ", ".join(m["name"] for m in busy)
                return "error: wait_agent timed out after %ds; still running: %s (their answers stay collectable)" % (TEAM_WAIT_TIMEOUT, still)
            time.sleep(0.5)
    finally:
        stop_ticker(ticker)
        with _LIVE_LOCK:
            for label in [l for l in _LIVE if l.startswith("team ")]:
                _LIVE.pop(label, None)
    if not snapshot:
        return "no resident teammates"
    blocks = []
    for mate_name in sorted(snapshot):
        m = snapshot[mate_name]
        if m["last_error"]:
            blocks.append("[%s] failed: %s\n%s" % (mate_name, m["last_error"], "\n".join(m["stderr_tail"])))
        elif m["last_text"]:
            blocks.append("[%s] %s" % (mate_name, m["last_text"]))
        else:
            blocks.append("[%s] idle, no answer collected yet" % mate_name)
    return clamp("\n\n".join(blocks))


def first_line(text):
    """A lane row is one line; a verdict detail that spans lines keeps its
    first (the report carries the whole text)."""
    return (text or "").strip().split("\n", 1)[0][:160]


def thousands(value):
    if not isinstance(value, (int, float)):
        return "?"
    return "%.1fk" % (value / 1000.0) if value >= 1000 else "%d" % value


def clamp(text):
    if len(text) <= MAX_RESULT:
        return text
    return text[:MAX_RESULT] + "\n…[%d more chars truncated]" % (len(text) - MAX_RESULT)


# modes
def steps_of(raw, default_agent):
    """Normalize a batch entry list into [{agent, task}]; malformed entries
    become errors the model can fix rather than a crash."""
    steps = []
    for i, item in enumerate(raw):
        if not isinstance(item, dict) or not (item.get("task") or "").strip():
            return None, "entry %d needs a `task` string" % (i + 1)
        steps.append(
            {"agent": (item.get("agent") or default_agent).strip(), "task": item["task"].strip()}
        )
    return steps, None


def unknown(agents, name):
    known = ", ".join(sorted(agents))
    return "error: no agent named '%s'; available: %s" % (name, known)


def handle(args, session_thread=None, tool_name="subagent"):
    _abandoned.clear()
    _CALL_DEADLINE[0] = time.time() + CALL_TIMEOUT
    depth = int(os.environ.get("YAK_SUBAGENT_DEPTH") or 0)
    if depth >= MAX_DEPTH:
        return (
            "error: nested subagents are disabled (YAK_SUBAGENT_DEPTH=%d) — "
            "do this work here instead." % depth
        )
    binary = yak_binary()
    if not binary:
        return (
            "error: cannot find the yak binary; set YAK_BIN to its path "
            "(e.g. YAK_BIN=/path/to/target/release/yak)"
        )
    agents = load_agents()
    if tool_name == "list_agents":
        return team_list(args)
    if tool_name == "send_message":
        return team_send(args)
    if tool_name == "wait_agent":
        return team_wait(args)
    if tool_name == "interrupt_agent":
        return team_interrupt(args)
    if args.get("mode") == "team":
        if args.get("tasks") or args.get("chain") or args.get("fork"):
            return "error: mode team takes a single `task` (plus optional agent/name) — batches, chains and forks are one-shot shapes"
        return team_spawn(args, agents, depth, session_thread)
    default_agent = (args.get("agent") or "worker").strip()
    # writers run isolated when the working directory is a git repo;
    # readers never pay the worktree cost
    isolate = WORKTREES and is_writer(agents.get(default_agent, {}))
    for name in set(s.get("agent", default_agent) for s in (args.get("tasks") or []) + (args.get("chain") or []) if isinstance(s, dict)):
        if is_writer(agents.get(name, {})):
            isolate = True
    if not WORKTREES:
        isolate = False

    chain, batch = args.get("chain") or [], args.get("tasks") or []
    if chain and batch:
        return "error: pass either `tasks` (parallel) or `chain` (sequential), not both"
    fork = bool(args.get("fork"))
    if fork and (chain or batch):
        return "error: `fork` works with a single `task` only — a batch or chain of children would fork the same conversation repeatedly"
    fork_session = None
    if fork:
        # the host stamps every call_tool frame with the live session
        # context: the parent thread id, or null before the first round has
        # persisted (and on --no-session, which keeps no store at all)
        if not session_thread:
            return (
                "error: cannot fork — no persisted session thread yet. Run "
                "without `fork` for a fresh-context subagent, or complete one "
                "round first (a --no-session parent has no thread to fork)."
            )
        fork_session = session_thread
    if chain or batch:
        raw, mode = (chain, "chain") if chain else (batch, "parallel")
        steps, problem = steps_of(raw, default_agent)
        if problem:
            return "error: %s" % problem
    elif (args.get("task") or "").strip():
        steps, mode = [{"agent": default_agent, "task": args["task"].strip()}], "single"
    else:
        return (
            "error: pass `task` (+ optional `agent`), or a `tasks` batch, or a "
            "`chain`; run the `agents` command to list definitions"
        )
    for step in steps:
        if step["agent"] not in agents:
            return unknown(agents, step["agent"])
    set_call_budget(mode, len(steps))

    if mode != "chain":
        return run_batch(binary, agents, steps, mode, depth, isolate,
                         fork_session=fork_session)
    return run_chain(binary, agents, steps, depth, isolate)


def run_batch(binary, agents, steps, mode, depth, isolate=False, fork_session=None):
    results = [None] * len(steps)
    gate = threading.Semaphore(MAX_PARALLEL)
    # parallel writers each edit their own worktree concurrently; only the
    # merge back into the parent repo is serialized (git merges are not
    # concurrent), so the lock wraps merge_back alone, never the child run
    merge_gate = threading.Lock()
    ticker = start_ticker()

    def one(index, step):
        label = step["agent"] if mode == "single" else "%d/%d %s" % (index + 1, len(steps), step["agent"])
        writer = isolate and is_writer(agents[step["agent"]])
        lane(label, step["task"].splitlines()[0][:80] if step["task"] else "", state="queued")
        with gate:
            try:
                results[index] = run_child(
                    binary, agents[step["agent"]], "Task: " + step["task"], label, depth,
                    isolate=writer, merge_lock=merge_gate if writer else None,
                    session=fork_session)
            except Exception as e:  # a crashed thread must not read as "never ran"
                results[index] = (False, "[%s] the subagent runner crashed: %r" % (label, e))

    threads = [threading.Thread(target=one, args=(i, s)) for i, s in enumerate(steps)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    stop_ticker(ticker)
    with _LIVE_LOCK:
        _LIVE.clear()
    blocks, failed = [], []
    for step, result in zip(steps, results):
        ok, text = result or (False, "the subagent never ran")
        blocks.append(text)
        if not ok:
            failed.append(step["agent"])
    out = clamp("\n\n".join(blocks))
    if failed:
        return "error: %s failed\n\n%s" % (", ".join(failed), out)
    return out


def run_chain(binary, agents, steps, depth, isolate=False, fork_session=None):
    blocks, prior = [], None
    ticker = start_ticker()
    for index, step in enumerate(steps):
        if _abandoned.is_set():
            break
        label = "%d/%d %s" % (index + 1, len(steps), step["agent"])
        prompt = "Task: " + step["task"]
        if prior is not None:
            prompt += "\n\nWork from the previous subagent's result:\n\n" + prior
        ok, text = run_child(binary, agents[step["agent"]], prompt, label, depth,
                             isolate=isolate and is_writer(agents[step["agent"]]),
                             session=fork_session)
        if not ok:
            stop_ticker(ticker)
            return "error: %s\n\n%s" % (text, clamp("\n\n".join(blocks)))
        blocks.append(text)
        prior = text
    stop_ticker(ticker)
    with _LIVE_LOCK:
        _LIVE.clear()
    return clamp("\n\n".join(blocks[-1:]))


# protocol
def agents_report():
    agents = load_agents()
    lines = []
    for name in sorted(agents):
        spec = agents[name]
        where = spec["source"] if spec["source"] == "built-in" else os.path.relpath(spec["source"])
        tools = spec.get("tools") or "all"
        lines.append(
            "%s (%s)\n    tools: %s\n    %s" % (name, where, tools, spec.get("description", ""))
        )
    return "agent definitions:\n\n" + "\n".join(lines)


def read_stdin(requests):
    """Everything arrives on stdin, including the interrupt that says the
    parent walked away from the call we are in the middle of."""
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        if request.get("type") in ("interrupt", "shutdown"):
            stop_children()
        if request.get("type") == "interrupt":
            continue  # nothing is waiting for a reply
        requests.put(request)
    requests.put(None)


def main():
    requests = queue.Queue()
    threading.Thread(target=read_stdin, args=(requests,), daemon=True).start()
    while True:
        request = requests.get()
        if request is None:
            break
        kind = request.get("type")
        if kind == "initialize":
            reply(
                {
                    "id": request["id"],
                    "result": {
                        "tools": [TOOL] + TEAM_TOOLS,
                        "commands": ["agents"],
                        "events": [],
                        # a call runs a child, a batch or a chain and the
                        # host applies extensions.tool_timeout (120s) to the
                        # whole call, so ask for the call's budget plus slack
                        # (the host clamps it to an hour)
                        "tool_timeout": min(CALL_TIMEOUT + 120, HOST_MAX_TIMEOUT),
                    },
                }
            )
        elif kind == "call_tool":
            try:
                out = handle(
                    request.get("args") or {},
                    (request.get("context") or {}).get("thread"),
                    request.get("name") or "subagent",
                )
            except Exception as e:  # a tool error is a result, never a crash
                out = "error: subagent extension failed: %s" % e
            if isinstance(out, str) and out.startswith("error: "):
                reply({"id": request["id"], "error": out})
            else:
                reply({"id": request["id"], "result": out})
        elif kind == "run_command":
            try:
                out = agents_report() if request.get("name") == "agents" else "unknown command"
            except Exception as e:
                out = "error: %s" % e
            reply({"id": request["id"], "result": out})
        elif kind == "shutdown":
            break


if __name__ == "__main__":
    main()
