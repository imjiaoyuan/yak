#!/usr/bin/env python3
"""team_board — the shared task board for agent teams (dsh's Agent Teams, yak shape).

Copy to `~/.yak/extensions/team_board.py` (or the project's `.yak/extensions/`)
and `/reload`. Mounts four tools around one durable task board keyed by the
team's root session:

    team_task_create  subject, description, blocked_by?, write_scopes?
    team_task_get     task_id
    team_task_list    the non-deleted board
    team_task_update  task_id, expected_revision, action, ...

The actions and their rules are deepseek-harness's dsh-agent-team carried over:

* claim/release/edit/set_dependencies/complete/reopen/delete require the task's
  owner (or the lead); reassign is lead-only.
* every update carries `expected_revision` — a compare-and-set precondition.
  A stale revision is refused (`TEAM_TASK_STALE_REVISION`), so the model
  re-reads and retries instead of overwriting newer work.
* a task is claimable only while `pending` and only once every `blocked_by`
  dependency is `completed`; the dependency graph must stay acyclic.
* `write_scopes` are workspace-relative path prefixes. Two in-progress tasks
  whose scopes overlap produce a warning in the task view — advisory, not a
  lock. Every teammate shares one working directory, so split write work into
  disjoint scopes; the board coordinates ownership, the filesystem stays raw.

Who is who: the lead is whatever session created the board; teammates are
children started by subagent.py's `mode: "team"`, which sets `YAK_TEAM_NAME`
(their owner identity) and `YAK_TEAM_ROLE=worker`. The board itself keeps no
roster: membership lives in the `<user_dir>/teams/<key>.members.json` file
subagent.py writes, and only names found there may be reassigned work.

Where state lives: `<user_dir>/teams/<key>.json` (0600, atomic replace),
`key = YAK_TEAM_BOARD, else the session thread, else "cwd:" + cwd`. Children
inherit `YAK_TEAM_BOARD` from the team spawn, so every member lands on one
board without sharing any process. Mutations run read-check-write under an
exclusive file lock, so claims from separate processes cannot interleave.

`/team` prints the board as it stands.

Install alongside subagent.py; neither requires the other (the board works
solo as a Lead-side scratch plan; teammates need subagent.py to exist).
"""
import json
import os
import sys

try:
    import fcntl

    def _lock(f):
        fcntl.flock(f.fileno(), fcntl.LOCK_EX)

    def _unlock(f):
        fcntl.flock(f.fileno(), fcntl.LOCK_UN)
except ImportError:  # Windows
    import msvcrt

    def _lock(f):
        f.seek(0)
        msvcrt.locking(f.fileno(), msvcrt.LK_LOCK, 1)

    def _unlock(f):
        f.seek(0)
        msvcrt.locking(f.fileno(), msvcrt.LK_UNLCK, 1)


MAX_TASKS = int(os.environ.get("YAK_TEAM_MAX_TASKS") or 256)
SUBJECT_MAX, DESCRIPTION_MAX = 200, 16384
ACTIONS = ("claim", "release", "edit", "set_dependencies", "complete", "reopen", "reassign", "delete")
STATUSES = ("pending", "in_progress", "completed", "deleted")

POLICY = """Agent-team task board mounted. Work delegated to teammates (subagent mode:"team")
is tracked on a shared task board; every member shares one working directory.
Shared-work loop: team_task_list -> claim a ready task with
team_task_update(action:"claim", task_id, expected_revision:<the revision
team_task_list just showed>) -> do the work -> complete it the same way.
Record write_scopes (workspace-relative path prefixes) when creating tasks;
overlapping scopes between in-progress tasks warn but never lock — split write
work into disjoint scopes and order it with blocked_by instead. Task changes
wake nobody: message a teammate (send_message) when it must act."""


class BoardError(Exception):
    """One typed board refusal; the code rides the tool result."""

    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


# board identity — subagent.py's team spawn derives the same key
def board_key(context):
    key = os.environ.get("YAK_TEAM_BOARD")
    if not key:
        key = (context or {}).get("thread") or ("cwd:" + os.getcwd())
    return "".join(c if c.isalnum() or c in "._-" else "_" for c in key)


def user_dir():
    return os.environ.get("YAK_USER_PATH") or os.path.join(os.path.expanduser("~"), ".yak")


def board_path(context):
    return os.path.join(user_dir(), "teams", board_key(context) + ".json")


def members_path(context):
    return os.path.join(user_dir(), "teams", board_key(context) + ".members.json")


def whoami():
    """The caller's owner identity: a named teammate, or the lead."""
    return os.environ.get("YAK_TEAM_NAME") or "lead"


def is_lead():
    return os.environ.get("YAK_TEAM_ROLE") != "worker"


def load(path):
    """The board state, or an empty board when none exists yet. A file that
    exists but cannot be parsed is quarantined as <path>.bad and refused:
    fail loudly rather than reset tasks the file may still hold."""
    empty = {"v": 1, "next": 1, "tasks": {}}
    try:
        with open(path, encoding="utf-8") as f:
            state = json.load(f)
    except FileNotFoundError:
        return empty
    except (OSError, json.JSONDecodeError) as exc:
        _quarantine(path)
        raise BoardError("TEAM_BOARD_CORRUPT", "board file %s is unreadable (%s); moved to %s.bad — fix or remove it before any mutation" % (path, exc, path)) from None
    if state.get("v") != 1 or not isinstance(state.get("tasks"), dict):
        _quarantine(path)
        raise BoardError("TEAM_BOARD_CORRUPT", "board file %s has an invalid shape; moved to %s.bad — fix or remove it before any mutation" % (path, path))
    return state


def _quarantine(path):
    os.replace(path, path + ".bad")


def save(path, state):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, json.dumps(state, indent=1).encode("utf-8"))
    finally:
        os.close(fd)
    os.replace(tmp, path)


def mutate(context, fn):
    """Read-check-write under the board's exclusive lock; `fn` returns the
    reply and may raise BoardError — a refusal writes nothing."""
    path = board_path(context)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".lock", "a+") as lf:
        _lock(lf)
        try:
            state = load(path)
            reply = fn(state)
            save(path, state)
            return reply
        finally:
            _unlock(lf)


# board rules — dsh-agent-team's transitions, one for one
def task_ready(state, task):
    return all(
        state["tasks"].get(dep, {}).get("status") == "completed" for dep in task["blockedBy"]
    )


def scopes_overlap(left, right):
    return left == right or left.startswith(right + "/") or right.startswith(left + "/")


def write_scopes(values):
    cleaned = []
    for value in values or []:
        if not isinstance(value, str) or not value.strip():
            raise BoardError("TEAM_INVALID_ARGUMENT", "write_scopes entries must be non-empty path strings")
        scope = value.strip().rstrip("/")
        if scope in (".", ""):
            scope = "."
        if scope not in cleaned:
            cleaned.append(scope)
    return cleaned


def dependencies(state, values, self_id=None):
    seen = []
    for dep in values or []:
        if not isinstance(dep, str):
            raise BoardError("TEAM_INVALID_ARGUMENT", "blocked_by entries must be task-id strings")
        if dep == self_id:
            raise BoardError("TEAM_TASK_DEPENDENCY_CYCLE", "a team task cannot block itself")
        if dep in seen:
            raise BoardError("TEAM_INVALID_ARGUMENT", 'duplicate blocker "%s"' % dep)
        other = state["tasks"].get(dep)
        if other is None or other["status"] == "deleted":
            raise BoardError("TEAM_TASK_NOT_FOUND", 'blocker task "%s" not found' % dep)
        seen.append(dep)
    return seen


def assert_acyclic(state):
    """Every blockedBy edge must keep the graph acyclic: a DFS per task."""
    for start in state["tasks"]:
        seen, stack = set(), [dep for dep in state["tasks"][start]["blockedBy"]]
        while stack:
            current = stack.pop()
            if current == start:
                raise BoardError("TEAM_TASK_DEPENDENCY_CYCLE", "the blocked_by graph has a cycle through %s" % start)
            if current in seen:
                continue
            seen.add(current)
            stack.extend(state["tasks"].get(current, {}).get("blockedBy", []))


def project(state, task):
    """The model-facing view: readiness and advisory write-scope overlaps."""
    warnings = []
    if task["status"] in ("pending", "in_progress"):
        for other in state["tasks"].values():
            if other["id"] == task["id"] or other["status"] != "in_progress":
                continue
            if any(
                scopes_overlap(left, right)
                for left in task["writeScopes"]
                for right in other["writeScopes"]
            ):
                warnings.append("write scopes overlap with %s" % other["id"])
    return {
        "id": task["id"],
        "revision": task["revision"],
        "subject": task["subject"],
        "description": task["description"],
        "status": task["status"],
        "owner": task["owner"],
        "blockedBy": list(task["blockedBy"]),
        "writeScopes": list(task["writeScopes"]),
        "ready": task["status"] == "pending" and task_ready(state, task),
        "writeScopeWarnings": warnings,
    }


def without_owner(task):
    return {**task, "owner": None}


def require_owner(task):
    if not is_lead() and task["owner"] != whoami():
        raise BoardError("TEAM_TASK_UNAUTHORIZED", 'task mutation requires its owner or the lead (task owned by %s)' % task["owner"])


def known_members(context):
    try:
        with open(members_path(context), encoding="utf-8") as f:
            return set(json.load(f).get("members") or {})
    except (OSError, json.JSONDecodeError):
        return set()


def update(context, args):
    task_id = (args.get("task_id") or "").strip()
    action = (args.get("action") or "").strip()
    if not task_id or action not in ACTIONS:
        return "error: pass task_id and action (one of %s)" % ", ".join(ACTIONS)
    try:
        expected = args.get("expected_revision")
        if type(expected) is not int:
            raise TypeError
    except (TypeError, ValueError):
        return "error: expected_revision must be the integer revision team_task_list/team_task_get showed"

    def apply(state):
        task = state["tasks"].get(task_id)
        if task is None:
            raise BoardError("TEAM_TASK_NOT_FOUND", 'team task "%s" not found' % task_id)
        if task["revision"] != expected:
            raise BoardError(
                "TEAM_TASK_STALE_REVISION",
                'stale team task "%s" revision %d; current revision is %d — re-read with team_task_get'
                % (task_id, expected, task["revision"]),
            )
        if task["status"] == "deleted":
            raise BoardError("TEAM_TASK_DELETED", 'team task "%s" is deleted' % task_id)
        caller = whoami()
        next_task = task
        if action == "claim":
            if task["owner"] not in (None, caller):
                raise BoardError("TEAM_TASK_ALREADY_CLAIMED", 'team task "%s" is owned by %s' % (task_id, task["owner"]))
            if task["status"] != "pending":
                raise BoardError("TEAM_TASK_BLOCKED", 'team task "%s" is %s; claim requires pending' % (task_id, task["status"]))
            if not task_ready(state, task):
                raise BoardError("TEAM_TASK_BLOCKED", 'team task "%s" has unfinished dependencies' % task_id)
            next_task = {**without_owner(task), "status": "in_progress", "owner": caller}
        elif action == "release":
            require_owner(task)
            if task["status"] != "in_progress":
                raise BoardError("TEAM_TASK_INVALID_TRANSITION", "only an in-progress task can be released")
            next_task = without_owner({**task, "status": "pending"})
        elif action == "edit":
            require_owner(task)
            if all(args.get(k) is None for k in ("subject", "description", "write_scopes")):
                raise BoardError("TEAM_INVALID_ARGUMENT", "edit requires subject, description, or write_scopes")
            next_task = {**task}
            if args.get("subject") is not None:
                next_task["subject"] = str(args["subject"]).strip()[:SUBJECT_MAX]
            if args.get("description") is not None:
                next_task["description"] = str(args["description"])[:DESCRIPTION_MAX]
            if args.get("write_scopes") is not None:
                next_task["writeScopes"] = write_scopes(args["write_scopes"])
        elif action == "set_dependencies":
            require_owner(task)
            if args.get("blocked_by") is None:
                raise BoardError("TEAM_INVALID_ARGUMENT", "set_dependencies requires blocked_by")
            next_task = {**task, "blockedBy": dependencies(state, args["blocked_by"], task_id)}
        elif action == "complete":
            require_owner(task)
            if task["status"] != "in_progress":
                raise BoardError("TEAM_TASK_INVALID_TRANSITION", "only an in-progress task can complete")
            next_task = {**task, "status": "completed"}
        elif action == "reopen":
            require_owner(task)
            if task["status"] != "completed":
                raise BoardError("TEAM_TASK_INVALID_TRANSITION", "only a completed task can reopen")
            next_task = without_owner({**task, "status": "pending"})
        elif action == "reassign":
            if not is_lead():
                raise BoardError("TEAM_LEAD_REQUIRED", "only the lead can reassign tasks")
            if task["status"] not in ("pending", "in_progress"):
                raise BoardError("TEAM_TASK_INVALID_TRANSITION", "only a pending or in-progress task can be reassigned")
            owner = (args.get("owner") or "").strip()
            if not owner:
                next_task = without_owner({**task, "status": "pending"})
            else:
                if owner != "lead" and owner not in known_members(context):
                    raise BoardError(
                        "TEAM_MEMBER_NOT_FOUND",
                        '"%s" is not a teammate of this board — names come from subagent mode:"team"' % owner,
                    )
                if not task_ready(state, task):
                    raise BoardError("TEAM_TASK_BLOCKED", 'team task "%s" is blocked' % task_id)
                next_task = {**without_owner(task), "status": "in_progress", "owner": owner}
        elif action == "delete":
            require_owner(task)
            for other in state["tasks"].values():
                if other["id"] != task_id and other["status"] != "deleted" and task_id in other["blockedBy"]:
                    raise BoardError("TEAM_TASK_HAS_DEPENDENTS", 'team task "%s" still blocks "%s"' % (task_id, other["id"]))
            next_task = {**task, "status": "deleted"}
        next_task["revision"] = task["revision"] + 1
        next_task["updatedAt"] = now()
        state["tasks"][task_id] = next_task
        assert_acyclic(state)
        return json.dumps(project(state, next_task))

    return mutate(context, apply)


def now():
    import time

    return int(time.time())


def create(context, args):
    subject = str(args.get("subject") or "").strip()
    description = str(args.get("description") or "").strip()
    if not subject:
        return "error: subject is required"
    if not description:
        return "error: description is required — say what done looks like"

    def apply(state):
        active = sum(1 for t in state["tasks"].values() if t["status"] != "deleted")
        if active >= MAX_TASKS:
            raise BoardError("TEAM_TASK_LIMIT", "team task limit %d reached" % MAX_TASKS)
        task_id = "task-%d" % state["next"]
        state["next"] += 1
        state["tasks"][task_id] = {
            "id": task_id,
            "revision": 1,
            "subject": subject[:SUBJECT_MAX],
            "description": description[:DESCRIPTION_MAX],
            "status": "pending",
            "owner": None,
            "blockedBy": dependencies(state, args.get("blocked_by")),
            "writeScopes": write_scopes(args.get("write_scopes")),
            "createdAt": now(),
            "updatedAt": now(),
        }
        assert_acyclic(state)
        return json.dumps(project(state, state["tasks"][task_id]))

    return mutate(context, apply)


def get(context, args):
    state = load(board_path(context))
    task = state["tasks"].get((args.get("task_id") or "").strip())
    if task is None:
        return 'error: TEAM_TASK_NOT_FOUND — team task "%s" not found' % args.get("task_id")
    return json.dumps(project(state, task))


def listing(context, _args):
    state = load(board_path(context))
    tasks = [project(state, t) for t in state["tasks"].values() if t["status"] != "deleted"]
    tasks.sort(key=lambda t: int(t["id"].split("-")[1]))
    return json.dumps({"tasks": tasks})


def render(context):
    """The /team view: the board plus who is on it."""
    state = load(board_path(context))
    tasks = [t for t in state["tasks"].values() if t["status"] != "deleted"]
    tasks.sort(key=lambda t: int(t["id"].split("-")[1]))
    if not tasks:
        return "no tasks on board %s" % board_key(context)
    lines = ["board %s:" % board_key(context)]
    for t in tasks:
        owner = t["owner"] or "—"
        deps = " (blocked by %s)" % ", ".join(t["blockedBy"]) if t["blockedBy"] else ""
        scopes = " [scopes: %s]" % ", ".join(t["writeScopes"]) if t["writeScopes"] else ""
        lines.append("  %s r%d %-11s %s <- %s%s%s" % (t["id"], t["revision"], t["status"], t["subject"], owner, deps, scopes))
    members = known_members(context)
    if members:
        lines.append("teammates: %s" % ", ".join(sorted(members)))
    return "\n".join(lines)


# tools
def make_tool(name, description, properties, required):
    return {
        "name": name,
        "description": description,
        "parameters": {"type": "object", "properties": properties, "required": required},
    }


TOOLS = [
    make_tool(
        "team_task_create",
        "Create one pending task on the shared team board: subject, description "
        "(what done looks like), optional blocked_by task ids, optional "
        "write_scopes path prefixes the work will touch.",
        {
            "subject": {"type": "string"},
            "description": {"type": "string"},
            "blocked_by": {"type": "array", "items": {"type": "string"}},
            "write_scopes": {"type": "array", "items": {"type": "string"}},
        },
        ["subject", "description"],
    ),
    make_tool(
        "team_task_get",
        "One shared team task with its current revision, owner, readiness and "
        "write-scope overlap warnings.",
        {"task_id": {"type": "string"}},
        ["task_id"],
    ),
    make_tool(
        "team_task_list",
        "The shared team board: every non-deleted task with revision, owner, "
        "readiness and warnings. Read it before claiming.",
        {},
        [],
    ),
    make_tool(
        "team_task_update",
        "Compare-and-set a shared team task: pass the revision team_task_list "
        "or team_task_get showed as expected_revision. Actions: claim, release, "
        "edit, set_dependencies, complete, reopen, reassign (lead only, needs "
        "owner), delete.",
        {
            "task_id": {"type": "string"},
            "expected_revision": {"type": "integer", "description": "the CAS precondition: the revision you last read"},
            "action": {"type": "string", "enum": list(ACTIONS)},
            "subject": {"type": "string"},
            "description": {"type": "string"},
            "blocked_by": {"type": "array", "items": {"type": "string"}},
            "write_scopes": {"type": "array", "items": {"type": "string"}},
            "owner": {"type": "string", "description": "teammate name for reassign; omit to unassign"},
        },
        ["task_id", "expected_revision", "action"],
    ),
]


# protocol
def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def respond(request, out):
    """A tool/command outcome: "error: ..." strings become typed error
    replies, everything else a result."""
    if isinstance(out, str) and out.startswith("error: "):
        reply({"id": request["id"], "error": out[len("error: "):]})
    else:
        reply({"id": request["id"], "result": out})


def main():
    while True:
        line = sys.stdin.readline()
        if not line:
            break
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        kind = request.get("type")
        if kind == "initialize":
            reply(
                {
                    "id": request["id"],
                    "result": {
                        "tools": TOOLS,
                        "commands": ["team"],
                        "events": [],
                        "system": POLICY,
                    },
                }
            )
        elif kind == "call_tool":
            name = request.get("name")
            args = request.get("args") or {}
            context = request.get("context") or {}
            try:
                if name == "team_task_create":
                    out = create(context, args)
                elif name == "team_task_get":
                    out = get(context, args)
                elif name == "team_task_list":
                    out = listing(context, args)
                elif name == "team_task_update":
                    out = update(context, args)
                else:
                    out = "error: unknown tool %s" % name
            except BoardError as e:
                out = "error: %s — %s" % (e.code, e)
            except Exception as e:  # a tool error is a reply, never a crash
                out = "error: team_board failed: %r" % e
            respond(request, out)
        elif kind == "run_command":
            try:
                out = render(request.get("context")) if request.get("name") == "team" else "unknown command"
            except Exception as e:
                out = "error: %r" % e
            respond(request, out)
        elif kind == "shutdown":
            break


if __name__ == "__main__":
    main()
