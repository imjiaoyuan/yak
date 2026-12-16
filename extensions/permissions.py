#!/usr/bin/env python3
# The argument-pattern gate as a plugin: a fail-closed `tool_call`
# subscriber that answers on the shape of a call, not just its tool name —
# which path a write/edit touches, what a shell command looks like, which
# host a fetch targets. The approval gate owns modes and per-tool policy;
# the blacklist gate owns command refusals; this one owns argument rules.
#
# Rules live in
#   - ~/.yak/extensions/permissions/rules.json   (user, every project)
#   - <dir>/.yak/permissions.json                 (nearest .yak walking up
#                                                  from the call frame's cwd,
#                                                  bounded by the git root)
# Both are read on every gate call, so edits take effect without /reload.
#
#   {"rules": [
#     {"tool": "edit",     "path": "**/.git/**",     "decision": "deny"},
#     {"tool": "write",    "path": "src/**",         "decision": "allow"},
#     {"tool": "bash",     "command": "rm -rf *",    "decision": "deny"},
#     {"tool": "webfetch", "domain": "*.example.com", "decision": "ask"}
#   ]}
#
# Each rule names a tool (or "*" for every tool) and exactly one matcher:
#   - "path"    matches the tool's `path` argument: the path is resolved
#               against the call frame's cwd and `..` folded first, then
#               glob-matched both relative to cwd and as an absolute path;
#   - "command" matches the tool's `command` argument with whitespace
#               collapsed; it is glob-matched against the whole string and
#               each `;` / `&&` / `||` / `|` / newline segment. This is
#               lexical matching, not shell parsing — a command built at
#               runtime is not seen;
#   - "domain"  matches the lowercased host of the tool's `url` argument.
# Matching is case-sensitive fnmatch (`*` and `?` already cross `/`, so
# `src/*` matches nested paths); a rule names exactly one matcher.
#
# Decisions merge across every matching rule and both files with the
# strictest winning: deny > ask > allow. No match answers
# `{"decision": "allow"}`, which in the core's independent-gate merge only
# declines to object — the approval gate's ask/deny still applies. The
# project file can only tighten: its `allow` rules are ignored with a
# warning on stderr.
#
# A malformed rules file fails closed: every tool call is denied with the
# file path and the parse problem in the reason, so a typo cannot silently
# drop the policy. A missing file is simply no rules.
#
# `/permissions` prints the rule files and what they contain.
#
# Install into ~/.yak/extensions/permissions.py, /reload to mount.

import fnmatch
import json
import os
import re
import sys
from urllib.parse import urlsplit

PLUGIN = "permissions"
MATCHERS = ("path", "command", "domain")
DECISIONS = ("allow", "ask", "deny")
RANK = {"allow": 0, "ask": 1, "deny": 2}
SEGMENT_SPLIT = re.compile(r"&&|\|\||[;|\n]")

USER_DIR = None
WARNED = set()


def user_rules_path(user_dir):
    return os.path.join(user_dir or os.path.expanduser("~/.yak"),
                        "extensions", PLUGIN, "rules.json")


def find_project_rules(cwd):
    """`<dir>/.yak/permissions.json` for the nearest `.yak` walking up from
    cwd, never past the git root (the rules every other extension follows)."""
    if not cwd:
        return None
    path = os.path.abspath(cwd)
    while True:
        candidate = os.path.join(path, ".yak")
        if os.path.isdir(candidate):
            rules = os.path.join(candidate, "permissions.json")
            return rules if os.path.isfile(rules) else None
        if os.path.exists(os.path.join(path, ".git")):
            return None
        parent = os.path.dirname(path)
        if parent == path:
            return None
        path = parent


class RulesError(Exception):
    """One unusable rules file; the gate denies every call with this text."""


def load_rules(path, source):
    """The rules list of one file: [] when the file is absent, RulesError
    when it exists and is not a valid rule list (fail closed)."""
    try:
        with open(path, encoding="utf-8") as f:
            raw = f.read()
    except FileNotFoundError:
        return []
    except OSError as e:
        raise RulesError(f"{path}: cannot read rules ({e})")
    try:
        root = json.loads(raw)
    except ValueError as e:
        raise RulesError(f"{path}: not valid JSON ({e})")
    if not isinstance(root, dict) or not isinstance(root.get("rules"), list):
        raise RulesError(f'{path}: expected {{"rules": [...]}}')
    rules = []
    for index, rule in enumerate(root["rules"]):
        where = f"{path}: rules[{index}]"
        if not isinstance(rule, dict):
            raise RulesError(f"{where} must be an object")
        tool = rule.get("tool")
        if not isinstance(tool, str) or not tool.strip():
            raise RulesError(f'{where} needs a non-empty "tool"')
        decision = rule.get("decision")
        if decision not in DECISIONS:
            raise RulesError(f"{where} needs a decision (one of {', '.join(DECISIONS)})")
        matchers = [key for key in MATCHERS if key in rule]
        if len(matchers) != 1:
            raise RulesError(
                f"{where} needs exactly one of {', '.join(MATCHERS)}")
        matcher = matchers[0]
        pattern = rule[matcher]
        if not isinstance(pattern, str) or not pattern:
            raise RulesError(f'{where}: "{matcher}" must be a non-empty string')
        rules.append({
            "tool": tool.strip(),
            "matcher": matcher,
            "pattern": pattern.replace("\\", "/") if matcher == "path" else pattern,
            "decision": decision,
            "source": source,
            "where": where,
        })
    return rules


def warn_once(key, text):
    if key in WARNED:
        return
    WARNED.add(key)
    sys.stderr.write(f"permissions: {text}\n")


def active_rules(user_dir, cwd):
    """Every rule in force for this call. A project `allow` rule is dropped
    with a one-time warning: project policy can only tighten the user's."""
    rules = []
    user_path = user_rules_path(user_dir)
    rules.extend(load_rules(user_path, "user"))
    project_path = find_project_rules(cwd)
    if project_path:
        project = load_rules(project_path, "project")
        kept = []
        for rule in project:
            if rule["decision"] == "allow":
                warn_once(
                    ("project-allow", project_path),
                    f"project {project_path} has allow rule(s) for tool "
                    f"'{rule['tool']}' — project policy can only tighten; ignored",
                )
                continue
            kept.append(rule)
        rules.extend(kept)
    return rules, user_path, project_path


def normalize_path(raw, cwd):
    """(relative-posix-or-None, absolute-posix) for a tool's path argument:
    resolved against cwd and `..` folded before any rule sees it, so
    `src/../.git/config` cannot dodge a `.git` rule."""
    text = str(raw or "").replace("\\", "/").strip()
    if not text:
        return None, None
    if os.path.isabs(text) or (len(text) > 1 and text[1] == ":"):
        absolute = os.path.normpath(text)
    else:
        absolute = os.path.normpath(os.path.join(cwd, text))
    absolute_posix = absolute.replace("\\", "/")
    cwd_norm = os.path.normpath(cwd)
    relative = None
    try:
        if os.path.commonpath([absolute, cwd_norm]) == cwd_norm:
            relative = os.path.relpath(absolute, cwd_norm).replace("\\", "/")
    except ValueError:
        pass  # different drives on Windows
    return relative, absolute_posix


def path_matches(rule, args, cwd):
    relative, absolute = normalize_path(args.get("path"), cwd)
    if absolute is None:
        return False
    pattern = rule["pattern"]
    if relative is not None and fnmatch.fnmatchcase(relative, pattern):
        return True
    return fnmatch.fnmatchcase(absolute, pattern)


def command_matches(rule, args, _cwd):
    raw = args.get("command")
    if not isinstance(raw, str) or not raw.strip():
        return False
    full = " ".join(raw.split())
    pattern = " ".join(rule["pattern"].split())
    if fnmatch.fnmatchcase(full, pattern):
        return True
    for segment in SEGMENT_SPLIT.split(raw):
        segment = " ".join(segment.split())
        if segment and fnmatch.fnmatchcase(segment, pattern):
            return True
    return False


def domain_matches(rule, args, _cwd):
    raw = args.get("url")
    if not isinstance(raw, str) or not raw.strip():
        return False
    host = (urlsplit(raw).hostname or "").lower()
    if not host:
        return False
    return fnmatch.fnmatchcase(host, rule["pattern"].lower())


MATCHERS_FN = {
    "path": path_matches,
    "command": command_matches,
    "domain": domain_matches,
}


def gate(params, context):
    """The authoritative tool_call reply for one call."""
    tool = params.get("tool") or ""
    args = params.get("args")
    if not isinstance(args, dict):
        args = {}
    cwd = (context or {}).get("cwd") or os.getcwd()
    try:
        rules, _user_path, _project_path = active_rules(
            USER_DIR or os.path.expanduser("~/.yak"), cwd)
    except RulesError as e:
        return {"decision": "deny",
                "reason": f"permissions rules are unusable — {e}; fix or remove the file"}
    matched = []
    for rule in rules:
        if rule["tool"] != tool and rule["tool"] != "*":
            continue
        if MATCHERS_FN[rule["matcher"]](rule, args, cwd):
            matched.append(rule)
    if not matched:
        return {"decision": "allow"}
    strictest = max(matched, key=lambda rule: RANK[rule["decision"]])["decision"]
    if strictest == "allow":
        return {"decision": "allow"}
    rule = max(matched, key=lambda rule: RANK[rule["decision"]])
    pattern = f"{rule['matcher']}:{rule['pattern']}"
    reason = (f"tool '{tool}' matches permissions rule '{pattern}' "
              f"({rule['decision']}, {rule['source']})")
    if strictest == "deny":
        return {"decision": "deny", "reason": reason}
    return {"decision": "ask", "reason": reason, "pattern": pattern}


def permissions_summary(cwd):
    user_dir = USER_DIR or os.path.expanduser("~/.yak")
    lines = ["permissions gate — argument rules:"]
    try:
        rules, user_path, project_path = active_rules(user_dir, cwd)
    except RulesError as e:
        return "\n".join(lines + [f"  ERROR: {e}", "  every tool call is denied until it is fixed"])
    lines.append(f"  user rules    : {user_path}")
    if project_path:
        lines.append(f"  project rules : {project_path} (tightens only)")
    else:
        lines.append("  project rules : none up from cwd (bounded by the git root)")
    if not rules:
        lines.append("  no rules configured — everything runs")
    for rule in rules:
        lines.append(f"  [{rule['decision']:<5}] {rule['tool']} "
                     f"{rule['matcher']} {rule['pattern']!r} ({rule['source']})")
    return "\n".join(lines)


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def handle(req):
    global USER_DIR
    kind = req.get("type")
    if kind == "initialize":
        USER_DIR = (req.get("params") or {}).get("user_dir") or os.path.expanduser("~/.yak")
        return {
            "tools": [],
            "commands": ["permissions"],
            "events": ["tool_call"],
            "gate": True,
        }
    if kind == "event" and req.get("name") == "tool_call":
        return gate(req.get("params") or {}, req.get("context") or {})
    if kind == "run_command" and req.get("name") == "permissions":
        cwd = (req.get("context") or {}).get("cwd") or os.getcwd()
        return permissions_summary(cwd)
    return None


def run():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        if req.get("type") == "shutdown":
            return
        try:
            result = handle(req)
        except Exception as e:
            sys.stderr.write(f"permissions: {req.get('type')} handler failed: {e}\n")
            result = None
        mid = req.get("id")
        if mid is not None:
            reply({"id": mid, "result": result})


if __name__ == "__main__":
    run()
