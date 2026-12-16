#!/usr/bin/env python3
"""hooks — declarative shell hooks for extension events.

A resident extension is the full surface (tools, commands, state, gates);
"run this command when the event happens" should not need one. This
extension reads `hooks.json` files and runs a shell command per matching
event, passing the event frame as JSON on stdin:

  - ~/.yak/extensions/hooks/hooks.json        (user, every project)
  - <dir>/.yak/hooks.json                     (nearest .yak walking up from
                                               the session cwd, bounded by
                                               the git root; runs first)

    {"hooks": {
      "agent_end": ["./scripts/notify.sh"],
      "tool_result": [
        {"match": {"tool": "write"}, "command": "prettier --write", "timeout": 4}
      ],
      "tool_call": [
        {"match": {"tool": "bash"}, "command": "guard.sh", "on_error": "closed"}
      ]
    }}

Each entry is either a command string or an object with `command` plus
optional `match` (`{"tool": "name" | ["a", "b"]}` against the event's
`tool`), `timeout` (seconds), `on_error` (`"closed"` default for
`tool_call`, `"open"` otherwise) and `name` (a label for diagnostics).
Every command runs through the system shell with these environment
variables: `YAK_EVENT`, `YAK_CWD`, and `YAK_TOOL` when the event has one.
Its stdin receives one JSON object `{"event", "params", "context"}`; its
stderr is forwarded to the extension diagnostics.

What a hook's stdout means, by event:

  - `tool_call` (the host's gate event; this extension declares `"gate":
    true` whenever a `tool_call` hook is configured): empty stdout (exit
    0) is "no opinion"; otherwise the JSON object must name `decision`
    (`allow`/`ask`/`deny`, optional `reason`, `pattern`) and/or rewrite
    `args`. Several matching hooks merge with the strictest decision
    winning (deny > ask > allow). A crash, timeout or malformed stdout is
    a deny for the call unless that hook set `"on_error": "open"`.
  - `tool_result`: `{"content": "..."}` replaces the tool result the model
    reads, `{"append": "..."}` appends to it; a failing hook is ignored
    (the host's fail-open seam).
  - every other event: output is ignored (logged to stderr if non-empty);
    the hooks run for their side effects only.
  - `session_end` is not an event frame: the host's `shutdown` frame
    triggers it, and its hooks should finish well within the host's
    shared shutdown grace (default 0.8s, clamped to 0.9s).

The hooks extension cannot add tools, commands, or message rewrites — for
those, write a real extension. Malformed config files and entries are
named on stderr and skipped; the rest still load.

Install into ~/.yak/extensions/hooks/ (main.py is the entry), /reload.
"""

import json
import os
import subprocess
import sys

EVENT_NAMES = (
    "agent_start", "input", "turn_start", "before_request", "turn_end",
    "tool_call", "tool_result", "compact", "approval", "approval_granted",
    "agent_end", "session_before_tree",
)
REPLY_EVENTS = ("before_request", "tool_call", "tool_result", "compact",
                "session_before_tree")
EXTRA_EVENTS = ("session_end",)
ALL_EVENTS = EVENT_NAMES + EXTRA_EVENTS
DECISIONS = ("allow", "ask", "deny")
RANK = {"allow": 0, "ask": 1, "deny": 2}
HOST_DEADLINE = 5.0

USER_DIR = None
SESSION_CWD = None
HOOKS = []          # list of (event, hook) in execution order
PROJECT_PATH = None
USER_PATH = None
WARNED = set()


def user_config_path(user_dir):
    return os.path.join(user_dir or os.path.expanduser("~/.yak"),
                        "extensions", "hooks", "hooks.json")


def find_project_config(cwd):
    """`<dir>/.yak/hooks.json` for the nearest `.yak` walking up from cwd,
    never past the git root."""
    if not cwd:
        return None
    path = os.path.abspath(cwd)
    while True:
        candidate = os.path.join(path, ".yak")
        if os.path.isdir(candidate):
            hooks = os.path.join(candidate, "hooks.json")
            return hooks if os.path.isfile(hooks) else None
        if os.path.exists(os.path.join(path, ".git")):
            return None
        parent = os.path.dirname(path)
        if parent == path:
            return None
        path = parent


def warn(text):
    sys.stderr.write(f"hooks: {text}\n")


def warn_once(key, text):
    if key in WARNED:
        return
    WARNED.add(key)
    warn(text)


def parse_hook(raw, where):
    """One normalized hook object, or None after naming the problem."""
    if isinstance(raw, str):
        raw = {"command": raw}
    if not isinstance(raw, dict):
        warn(f"{where} must be a command string or an object; skipped")
        return None
    command = raw.get("command")
    if not isinstance(command, str) or not command.strip():
        warn(f'{where} needs a non-empty "command"; skipped')
        return None
    hook = {"command": command.strip()}
    if raw.get("name"):
        hook["name"] = str(raw["name"])
    match = raw.get("match")
    if match is not None:
        if not isinstance(match, dict) or not match:
            warn(f'{where}: "match" must be an object with "tool"; skipped')
            return None
        tool = match.get("tool")
        if isinstance(tool, str):
            tool = [tool]
        if not isinstance(tool, list) or not tool or not all(
                isinstance(t, str) and t for t in tool):
            warn(f'{where}: "match.tool" must be a tool name or a list of them; skipped')
            return None
        hook["match"] = {"tool": tool}
    timeout = raw.get("timeout")
    if timeout is not None:
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or timeout <= 0:
            warn(f'{where}: "timeout" must be a positive number of seconds; skipped')
            return None
        hook["timeout"] = float(timeout)
    on_error = raw.get("on_error")
    if on_error is not None:
        if on_error not in ("open", "closed"):
            warn(f'{where}: "on_error" must be "open" or "closed"; skipped')
            return None
        hook["on_error"] = on_error
    return hook


def load_hooks_file(path, label):
    """The (event, hook) pairs of one hooks.json; missing file is [],
    malformed entries are named and skipped, a malformed file loads none."""
    try:
        with open(path, encoding="utf-8") as f:
            raw = f.read()
    except FileNotFoundError:
        return []
    except OSError as e:
        warn(f"cannot read {label} config {path}: {e}")
        return []
    try:
        root = json.loads(raw)
    except ValueError as e:
        warn(f"{label} config {path} is not valid JSON: {e} — ignored")
        return []
    if not isinstance(root, dict) or not isinstance(root.get("hooks"), dict):
        warn(f'{label} config {path} must be {{"hooks": {{...}}}} — ignored')
        return []
    loaded = []
    for event, entries in root["hooks"].items():
        if event not in ALL_EVENTS:
            warn(f"{path}: unknown event {event!r} (known: {', '.join(ALL_EVENTS)}) — ignored")
            continue
        if isinstance(entries, (str, dict)):
            entries = [entries]
        if not isinstance(entries, list):
            warn(f'{path}: hooks.{event} must be a list — ignored')
            continue
        for index, raw_hook in enumerate(entries):
            hook = parse_hook(raw_hook, f"{path}: hooks.{event}[{index}]")
            if hook:
                loaded.append((event, hook))
    return loaded


def configured_hooks(user_dir, cwd):
    global PROJECT_PATH, USER_PATH
    USER_PATH = user_config_path(user_dir)
    PROJECT_PATH = find_project_config(cwd)
    hooks = []
    if PROJECT_PATH:
        hooks.extend(load_hooks_file(PROJECT_PATH, "project"))
    hooks.extend(load_hooks_file(USER_PATH, "user"))
    return hooks


def timeout_for(event, hook):
    """The clamped timeout for one hook: reply-bearing events must finish
    inside the host's 5s deadline, session_end inside the shutdown grace."""
    if event in REPLY_EVENTS:
        default, maximum = 4.0, 4.0
    elif event == "session_end":
        default, maximum = 0.8, 0.9
    else:
        default, maximum = 5.0, 30.0
    wanted = hook.get("timeout", default)
    if wanted > maximum:
        warn_once(
            ("clamp", event, hook["command"]),
            f"{event} hook {hook['command']!r} timeout {wanted}s clamped to "
            f"{maximum}s (the host's deadline)",
        )
        return maximum
    return wanted


def tool_matches(hook, params):
    match = hook.get("match")
    if not match:
        return True
    tool = params.get("tool")
    return isinstance(tool, str) and tool in match["tool"]


class HookFailure(Exception):
    pass


def run_hook(hook, event, params, context):
    """Run one hook command: (returncode, stdout). Raises HookFailure on a
    timeout, a spawn error or a nonzero exit."""
    timeout = timeout_for(event, hook)
    payload = {"event": event, "params": params, "context": context}
    env = dict(os.environ)
    env["YAK_EVENT"] = event
    cwd = (context or {}).get("cwd") or params.get("cwd") or ""
    env["YAK_CWD"] = str(cwd)
    if isinstance(params.get("tool"), str):
        env["YAK_TOOL"] = params["tool"]
    label = hook.get("name") or hook["command"]
    try:
        done = subprocess.run(
            hook["command"], shell=True, input=json.dumps(payload),
            capture_output=True, text=True, timeout=timeout, env=env,
        )
    except subprocess.TimeoutExpired:
        raise HookFailure(f"hook {label!r} timed out after {timeout}s") from None
    except OSError as e:
        raise HookFailure(f"hook {label!r} could not start: {e}") from None
    if done.stderr.strip():
        for line in done.stderr.rstrip("\n").splitlines()[:20]:
            warn(f"[{event}] {line[:300]}")
    if done.returncode != 0:
        detail = done.stdout.strip().splitlines()
        tail = f": {detail[-1][:200]}" if detail else ""
        raise HookFailure(
            f"hook {label!r} exited {done.returncode}{tail}")
    return done.stdout


def on_error(hook, event):
    default = "closed" if event == "tool_call" else "open"
    return hook.get("on_error", default)


def parse_reply_json(hook, stdout):
    """A hook's stdout parsed as a JSON object, or None for empty output.
    Anything else is a failure the caller turns into its event's policy."""
    text = stdout.strip()
    if not text:
        return None
    try:
        value = json.loads(text)
    except ValueError as e:
        raise HookFailure(
            f"hook {hook.get('name') or hook['command']!r} printed non-JSON "
            f"stdout ({e}); a hook reply must be a JSON object") from None
    if not isinstance(value, dict):
        raise HookFailure(
            f"hook {hook.get('name') or hook['command']!r} stdout must be a JSON object")
    return value


def gate_tool_call(params, context):
    verdict = "allow"
    reason = None
    pattern = None
    rewrite = None
    for hook in (h for ev, h in HOOKS if ev == "tool_call"):
        if not tool_matches(hook, params):
            continue
        label = hook.get("name") or hook["command"]
        try:
            stdout = run_hook(hook, "tool_call", params, context)
            reply = parse_reply_json(hook, stdout)
        except HookFailure as e:
            if on_error(hook, "tool_call") == "open":
                warn(f"tool_call hook failed (on_error=open): {e}")
                continue
            return {"decision": "deny", "reason": str(e)}
        if not reply:
            continue
        decision = reply.get("decision", "allow")
        if decision not in DECISIONS:
            return {"decision": "deny",
                    "reason": f"hook {label!r} returned invalid decision {decision!r}"}
        if decision != "allow":
            if RANK[decision] > RANK[verdict]:
                verdict = decision
                reason = reply.get("reason") or f"hook {label!r} {decision}ed the call"
                pattern = reply.get("pattern")
        if isinstance(reply.get("args"), dict) and rewrite is None:
            rewrite = reply["args"]
    if verdict == "allow":
        if rewrite is not None:
            return {"decision": "allow", "args": rewrite}
        return {"decision": "allow"}
    out = {"decision": verdict, "reason": str(reason)}
    if pattern:
        out["pattern"] = str(pattern)
    if rewrite is not None:
        out["args"] = rewrite
    return out


def replace_tool_result(params, context):
    content = params.get("content")
    content = content if isinstance(content, str) else ""
    changed = False
    for hook in (h for ev, h in HOOKS if ev == "tool_result"):
        if not tool_matches(hook, params):
            continue
        try:
            stdout = run_hook(hook, "tool_result", params, context)
            reply = parse_reply_json(hook, stdout)
        except HookFailure as e:
            warn(f"tool_result hook failed (ignored): {e}")
            continue
        if not reply:
            continue
        label = hook.get("name") or hook["command"]
        if isinstance(reply.get("content"), str):
            content = reply["content"]
            changed = True
        elif isinstance(reply.get("append"), str):
            content += reply["append"]
            changed = True
        else:
            warn(f"tool_result hook {label!r} replied with neither "
                 '"content" nor "append" — ignored')
    return {"content": content} if changed else None


def run_side_effects(event, params, context):
    for hook in (h for ev, h in HOOKS if ev == event):
        if event != "session_end" and not tool_matches(hook, params):
            continue
        try:
            stdout = run_hook(hook, event, params, context)
        except HookFailure as e:
            if on_error(hook, event) == "closed":
                warn(f"{event} hook failed (on_error=closed): {e}")
            else:
                warn(f"{event} hook failed (ignored): {e}")
            continue
        if stdout.strip():
            warn_once(
                ("output", event, hook["command"]),
                f"{event} hook {hook['command']!r} printed stdout, which is "
                "ignored for this event",
            )


def handle_event(event, params, context):
    if event == "tool_call":
        return gate_tool_call(params, context)
    if event == "tool_result":
        return replace_tool_result(params, context)
    run_side_effects(event, params, context)
    return None


def hooks_summary():
    lines = ["hooks extension — declarative shell hooks:"]
    lines.append(f"  user config    : {USER_PATH}")
    if PROJECT_PATH:
        lines.append(f"  project config : {PROJECT_PATH} (runs first)")
    else:
        lines.append("  project config : none up from cwd (bounded by the git root)")
    if not HOOKS:
        lines.append("  no hooks configured")
    for event, hook in HOOKS:
        extras = []
        if hook.get("match"):
            extras.append("match tool=" + ",".join(hook["match"]["tool"]))
        if hook.get("timeout") is not None:
            extras.append(f"timeout {hook['timeout']}s")
        if event == "tool_call":
            extras.append(f"on_error {on_error(hook, event)}")
        suffix = (" (" + "; ".join(extras) + ")") if extras else ""
        lines.append(f"  {event}: {hook['command']}{suffix}")
    return "\n".join(lines)


def handle(req):
    global USER_DIR, SESSION_CWD, HOOKS
    kind = req.get("type")
    if kind == "initialize":
        params = req.get("params") or {}
        USER_DIR = params.get("user_dir") or os.path.expanduser("~/.yak")
        SESSION_CWD = params.get("cwd") or os.getcwd()
        HOOKS = configured_hooks(USER_DIR, SESSION_CWD)
        events = sorted({event for event, _ in HOOKS if event in EVENT_NAMES})
        reply = {"tools": [], "commands": ["hooks"], "events": events}
        if any(event == "tool_call" for event, _ in HOOKS):
            reply["gate"] = True
        return reply
    if kind == "event":
        name = req.get("name")
        return handle_event(name, req.get("params") or {}, req.get("context") or {})
    if kind == "run_command" and req.get("name") == "hooks":
        return hooks_summary()
    return None


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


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
            cwd = SESSION_CWD or os.getcwd()
            run_side_effects("session_end", {"cwd": cwd}, {"cwd": cwd})
            return
        try:
            result = handle(req)
        except Exception as e:
            warn(f"{kind} handler failed: {e}")
            result = None
        if mid is not None and kind in ("initialize", "event", "run_command"):
            reply({"id": mid, "result": result})


if __name__ == "__main__":
    main()
