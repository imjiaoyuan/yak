#!/usr/bin/env python3
# The blacklist gate as a plugin: a fail-closed `tool_call` subscriber
# carrying the two command-line layers the former combined approval plugin
# owned. Independent of the `approval` mode gate — both may be installed,
# and the core merges their verdicts (any deny wins, else any ask).
#
# 1. hard refusals (ported from the former core `approval.rs`): privilege
#    escalation, filesystem creation/destruction, machine control, a fork
#    bomb, a write into a real device node, an `rm` whose target word is the
#    whole filesystem — refused, never promptable;
# 2. the ask-list (ported from the former core `blacklist.rs`): word and
#    whole-segment glob patterns in
#    `~/.yak/extensions/blacklist/blacklist` and the nearest project
#    `.yak/blacklist` (project lines win by last match), `!` re-allows,
#    `#` comments — a hit asks, with the pattern in the reply so the prompt
#    can show it.
#
# Everything else answers `{"decision": "allow"}`. The initialize reply
# carries `"gate": true`, which makes it authoritative: the core fails
# closed on its timeout, crash or malformed reply.
#
# An `approval_granted` event (`{"tool": .., "pattern": ..|null}`) arrives
# when the user answers "always" at a prompt: a pattern this gate asked
# with is spared for the session. Session allows live in memory only —
# process exit ends the session, nothing is persisted. (A null pattern is
# another gate's whole-tool ask; it means nothing here — the pattern list
# is this gate's whole policy.)
#
# It does not read config policies or approval modes: that is the
# `approval` gate's job.
#
# The rules file is seeded with the two default rules on first start. A
# legacy `~/.yak/blacklist` is migrated into the extension home once (the
# original renamed to `blacklist.migrated`); a project `.yak/blacklist` is
# read in place. `/blacklist` prints the current rules summary.
#
# Install into ~/.yak/extensions/blacklist/ as a directory (main.yak.json
# naming `"entry": "main.py"`, so the rules file can live beside the
# script under its own name), or run main.py standalone from
# ~/.yak/extensions/ — the rules home is
# `<user_dir>/extensions/blacklist/blacklist` either way. /reload to mount.

import json
import os
import sys

# --- hard refusals (port of the former core FORBIDDEN_COMMANDS engine) ---

# The commands that must never run, whatever any config key or ask-list file
# says: privilege escalation, filesystem creation and destruction, and
# machine-level control. Hardcoded on purpose — this is the core a user
# cannot switch off, unlike the ask-list file, whose hits prompt instead of
# refusing.
FORBIDDEN_COMMANDS = [
    # privilege escalation
    "sudo",
    "su",
    "doas",
    # filesystem creation and destruction
    "mkfs",
    "mkfs.ext2",
    "mkfs.ext4",
    "mkfs.xfs",
    "mkfs.btrfs",
    "mkfs.vfat",
    "mkswap",
    "fdisk",
    "sfdisk",
    "cfdisk",
    "parted",
    "wipefs",
    "shred",
    "dd",
    # machine-level control
    "shutdown",
    "reboot",
    "poweroff",
    "halt",
    "init",
]

# Programs that only ever run another command: whatever follows them (past
# their own flags and argument) is a command position too.
WRAPPERS = [
    "xargs", "nohup", "setsid", "stdbuf", "nice", "ionice", "time", "watch",
    "env", "timeout", "command", "exec",
]

# Shells whose `-c` argument is a full command line of its own.
SHELLS = ["bash", "sh", "zsh", "dash", "ksh", "ash"]

# Redirect targets that only ever discard or pass bytes through: writing
# these destroys nothing.
SAFE_DEVICES = ["null", "zero", "full", "stdout", "stderr", "tty", "console"]


def program_name(word):
    """The last path component, so `/bin/bash`, `/usr/bin/sudo` and `bash`
    all name the same program. A trailing separator leaves an empty name,
    which matches nothing."""
    for sep in ("/", "\\"):
        word = word.rpartition(sep)[2] if sep in word else word
    return word


def split_compound(command):
    """Split a command line into segments on `&&`, `||`, `;`, `|`, `&` and
    newlines, respecting single/double quotes."""
    segments = []
    current = []
    quote = None
    i = 0
    n = len(command)
    while i < n:
        c = command[i]
        if quote:
            current.append(c)
            if c == quote:
                quote = None
        elif c in "'\"":
            quote = c
            current.append(c)
        elif c in "\n;":
            segments.append("".join(current))
            current = []
        elif c == "&":
            if i + 1 < n and command[i + 1] == "&":
                i += 1
            segments.append("".join(current))
            current = []
        elif c == "|":
            if i + 1 < n and command[i + 1] == "|":
                i += 1
            segments.append("".join(current))
            current = []
        else:
            current.append(c)
        i += 1
    segments.append("".join(current))
    return [s.strip() for s in segments if s.strip()]


def tokens(seg):
    """Whitespace tokens of a segment with surrounding quotes stripped, so a
    `bash -c 'git status'` payload reads as its own command line."""
    return [t.strip("'\"") for t in seg.split()]


def shell_c_payload(toks, i):
    """When `toks[i]` names a shell invoked with a command string (`sh -c
    '…'`, `bash -ec '…'`), return that payload joined back into a command
    line. Any leading single-dash option cluster containing `c` selects the
    command-string form; the first non-option word ends the search."""
    if program_name(toks[i]) not in SHELLS:
        return None
    j = i + 1
    while j < len(toks):
        opt = toks[j]
        if opt == "--":
            return None  # end of options: what follows is a file
        if len(opt) > 1 and opt.startswith("-"):
            if not opt.startswith("--") and "c" in opt[1:]:
                return " ".join(toks[j + 1:]) if j + 1 < len(toks) else None
            j += 1
            continue
        return None
    return None


def command_tails(seg):
    """Every command start in a segment as the tokens from that word on: the
    first word (past any leading env assignments), whatever a wrapper runs
    next, and `shell -c` payloads recursed to any depth. The nested walk is
    a loop, not recursion, so a payload wrapped in any number of further
    shells cannot hide behind a depth cap. It is still tokenization, not
    shell parsing: command substitution, variable expansion, eval, aliases
    and anything built at runtime are beyond a word-level scan — and a bare
    argument like the `rm` in `grep rm notes.txt` is never a command start."""
    out = []
    current = seg
    while True:
        toks = tokens(current)
        i = 0
        while i < len(toks) and "=" in toks[i]:
            i += 1
        nested = None
        while i < len(toks):
            t = toks[i]
            payload = shell_c_payload(toks, i)
            if payload is not None:
                nested = payload
                break
            out.append(toks[i:])
            name = program_name(t)
            if name in WRAPPERS:
                i += 1
                while i < len(toks) and (
                    toks[i].startswith("-")
                    # `env NAME=VALUE cmd`: the assignments are env's own
                    # arguments, not the command it runs
                    or (name == "env" and "=" in toks[i])
                ):
                    i += 1
                if name == "timeout" and i < len(toks) and "=" not in toks[i]:
                    i += 1  # the duration word
                continue
            break
        if nested is None:
            return out
        current = nested


def deletes_the_root(segment):
    """`rm -rf /` and friends: an `rm` command start whose target word *is*
    the root or a home shorthand. Keyed on command positions, so a leading
    assignment, a wrapper or a `shell -c` payload cannot move the `rm` out
    of view — and an `rm` that is merely an argument never counts. Matched
    on the whole word, so `rm -rf /tmp/build` stays the ordinary cleanup it
    is and only the whole-filesystem case is refused."""
    for tail in command_tails(segment):
        if program_name(tail[0]) != "rm":
            continue
        if any(
            w in ("/", "/*", "~", "~/", "$HOME", "${HOME}")
            for w in tail[1:]
            if not w.startswith("-")
        ):
            return True
    return False


def redirects_into_device(command):
    """True when the command redirects output into a real device node. Every
    `>`/`>>`/`2>`/`&>` form is checked; `/dev/null` and friends are exempt
    (they are the standard way to silence a stream), block devices are not."""
    i = 0
    while True:
        at = command.find(">", i)
        if at < 0:
            return False
        i = at + 1
        j = at + 1
        # `>>`, `>&`, spaces and quoted targets interleave: skip them all
        # together before the redirect destination
        while j < len(command) and command[j] in "&>\" ":
            j += 1
        if command[j:].startswith("/dev/"):
            rest = command[j + 5:]
            name = ""
            for ch in rest:
                if ch.isspace() or ch in ";&|'\"":
                    break
                name += ch
            if name and name not in SAFE_DEVICES:
                return True


def forbidden_command(command):
    """The hardcoded first line of defence: a reason string when the command
    must never run. Checked before the ask-list and before any approval
    mode, so no file edit and no flag can turn any of it back on."""
    if ":(){" in command:
        return "command is a fork bomb"
    if redirects_into_device(command):
        return "command writes into a device node"
    for seg in split_compound(command):
        # every command position, not just the first: a wrapper (`nohup`,
        # `xargs`, `env`, `timeout`) or a `shell -c` payload would otherwise
        # hide the very word this list exists to catch
        for tail in command_tails(seg):
            if program_name(tail[0]) in FORBIDDEN_COMMANDS:
                return f"'{tail[0]}' is never allowed"
        if deletes_the_root(seg):
            return "command deletes the whole filesystem"
    return None


# --- the ask-list (port of the former core blacklist.rs) ---

DEFAULT_FILE = """\
# yak command ask-list — one pattern per line
#
# A command matched here always asks for your approval before
# running. The truly dangerous ones (sudo, mkfs, dd, shutdown,
# rm -rf /, …) are refused by the blacklist extension itself and
# cannot be re-enabled; this file gates commands you want to
# confirm, not ban.
#
# word pattern  : matches that command word anywhere in the line
# words pattern : matches the whole command segment
# globs: * ? [...] · ! re-allows (last match wins) · # comment
# answer a at the prompt to spare a pattern for this session
# deleting this file resets it to these rules
#
rm
git push --force*
"""


def parse_blacklist(text):
    """One entry per line: (lowercased pattern body, allow flag). `#`
    comments and blanks are skipped; `!` re-allows (last match wins)."""
    entries = []
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        allow = line.startswith("!")
        body = line[1:].strip() if allow else line
        if body:
            entries.append((body.lower(), allow))
    return entries


def _fold(c):
    return c.lower()[:1] or c


def _class_match(pat, t0):
    """A `[...]` class (optional leading `!`/`^` negation, `a-z` ranges,
    `]` literal when first) against text's first char. Returns (hit,
    pattern past the closing bracket), or None when it never closes."""
    idx = 0
    negate = False
    if pat[:1] in ("!", "^"):
        negate = True
        idx = 1
    hit = False
    first = True
    while True:
        c = pat[idx:idx + 1]
        if not c:
            return None  # unterminated class
        if c == "]" and not first:
            idx += 1
            break
        first = False
        after_lo = idx + len(c)
        hi = pat[after_lo:after_lo + 1]
        nxt = pat[after_lo + 1:after_lo + 2]
        if hi == "-" and nxt and nxt != "]":
            # ranges compare on the folded char
            if t0 and _fold(t0) >= c and _fold(t0) <= hi:
                hit = True
            idx = after_lo + 1 + len(hi)
            continue
        if t0 and _fold(t0) == _fold(c):
            hit = True
        idx = after_lo
    return (hit != negate, pat[idx:])


def seg_match(pat, text):
    r"""Glob match of pattern against text (`*`, `?`, `[...]`, backslash
    escape), case-insensitive per char. Patterns are lowered at parse; the
    command side folds here."""
    if not pat:
        return not text
    p0, rest = pat[0], pat[1:]
    t0, trest = (text[0], text[1:]) if text else ("", "")
    if p0 == "*":
        return seg_match(rest, text) or (bool(t0) and seg_match(pat, trest))
    if p0 == "?":
        return bool(t0) and seg_match(rest, trest)
    if p0 == "\\" and rest:
        return bool(t0) and _fold(t0) == _fold(rest[0]) and seg_match(rest[1:], trest)
    if p0 == "[":
        cls = _class_match(rest, t0)
        if cls is None:
            return False  # unterminated class
        hit, after = cls
        return bool(t0) and hit and seg_match(after, trest)
    return bool(t0) and _fold(t0) == _fold(p0) and seg_match(rest, trest)


def evaluate_blacklist(files, segments, positions):
    """Match the command against every pattern file in order, user files
    first so project lines win by last-match semantics (gitignore rules: a
    later `!` allow line re-permits). Returns the matched deny pattern, or
    None when nothing matched or a `!` line exempted it."""
    hit = None
    for entries in files:
        for pattern, allow in entries:
            if " " in pattern or "\t" in pattern:
                matched = any(seg_match(pattern, s) for s in segments)
            else:
                matched = any(seg_match(pattern, w) for w in positions)
            if matched:
                hit = None if allow else pattern
    return hit


def command_positions_of(cmd):
    """The command words of the whole line: every segment's command starts."""
    segments = split_compound(cmd)
    positions = []
    for seg in segments:
        for tail in command_tails(seg):
            positions.append(tail[0])
    return segments, positions


# --- rules discovery, seeding and migration ---

def project_blacklist(cwd):
    """The nearest project `.yak/blacklist`, walking up from cwd and stopping
    at the git root — read in place, never copied."""
    d = cwd
    while True:
        candidate = os.path.join(d, ".yak", "blacklist")
        if os.path.isfile(candidate):
            return candidate
        if os.path.isdir(os.path.join(d, ".git")) or os.path.isfile(os.path.join(d, ".git")):
            return None
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent


def read_file(path):
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError as e:
        # a guard file the user believes is on must not vanish silently
        sys.stderr.write(f"blacklist: cannot read {path}: {e}\n")
        return None


def setup_rules(user_dir, cwd):
    """Seed the extension-home file with the defaults when neither it nor the
    legacy user file exists; migrate a legacy `~/.yak/blacklist` into the
    extension home once (original renamed to `blacklist.migrated`). Returns
    the ordered list of compiled pattern files: user home first, project
    second."""
    home = os.path.join(user_dir, "extensions", "blacklist")
    rules = os.path.join(home, "blacklist")
    legacy = os.path.join(user_dir, "blacklist")
    if os.path.isfile(os.path.join(user_dir, "extensions", "blacklist")):
        # a single-file install (`extensions/blacklist` as a file) collides
        # with the data directory: discovery prefers the directory, so the
        # fix is to install as extensions/blacklist/main.yak.json + main.py
        sys.stderr.write(
            f"blacklist: {os.path.join(user_dir, 'extensions', 'blacklist')} is a "
            f"file, so the rules directory {home} cannot exist — install the "
            f"extension as a directory (main.yak.json with \"entry\": \"main.py\")\n"
        )
    try:
        os.makedirs(home, exist_ok=True)
    except OSError as e:
        sys.stderr.write(f"blacklist: cannot create {home}: {e}\n")
    if not os.path.exists(rules) and not os.path.exists(legacy):
        try:
            with open(rules, "w", encoding="utf-8") as f:
                f.write(DEFAULT_FILE)
        except OSError as e:
            sys.stderr.write(f"blacklist: cannot write {rules}: {e}\n")
    elif os.path.exists(legacy):
        if not os.path.exists(rules):
            text = read_file(legacy)
            if text is not None:
                try:
                    with open(rules, "w", encoding="utf-8") as f:
                        f.write(text)
                except OSError as e:
                    sys.stderr.write(f"blacklist: cannot write {rules}: {e}\n")
        try:
            os.replace(legacy, legacy + ".migrated")
            sys.stderr.write(
                "blacklist: migrated legacy blacklist to "
                f"{rules} (original kept as {legacy}.migrated)\n"
            )
        except OSError as e:
            sys.stderr.write(f"blacklist: cannot move {legacy} aside: {e}\n")

    files = []
    text = read_file(rules)
    if text is not None:
        files.append(parse_blacklist(text))
    project = project_blacklist(cwd)
    if project and project != rules:
        ptext = read_file(project)
        if ptext is not None:
            files.append(parse_blacklist(ptext))
    return files, rules, project


SYSTEM_SECTION = (
    "Blacklist gate: commands that must never run (privilege escalation, "
    "filesystem or machine destruction, fork bombs, writes into device "
    "nodes, deleting the whole filesystem) are refused outright. Commands "
    "matching an ask-list pattern (~/.yak/extensions/blacklist/blacklist "
    "or the project's .yak/blacklist) ask for approval first; everything "
    "else runs. Run /blacklist to review the active rules."
)


# --- session state ---

RULES = []          # compiled pattern files, user first, project second
RULES_HOME = None   # the extension-home file path (for /blacklist)
PROJECT_RULES = None
SPARED_PATTERNS = set()  # ask-list patterns approved "always" this session


def gate(params):
    """The authoritative tool_call reply for one call."""
    args = params.get("args") or {}
    cmd = args.get("command")
    if isinstance(cmd, str) and cmd:
        # layer 1: the hard refusals, promptable by nothing
        reason = forbidden_command(cmd)
        if reason:
            return {"decision": "deny", "reason": reason}
        # layer 2: the ask-list
        segments, positions = command_positions_of(cmd)
        pattern = evaluate_blacklist(RULES, segments, positions)
        if pattern and pattern not in SPARED_PATTERNS:
            return {
                "decision": "ask",
                "reason": f"command matches blacklist pattern '{pattern}' — approval required",
                "pattern": pattern,
            }
    return {"decision": "allow"}


def on_granted(params):
    """`approval_granted`: the user answered `a` — spare the pattern this
    gate asked with for this session only. A null pattern is another gate's
    whole-tool ask and means nothing to a pattern gate."""
    pattern = params.get("pattern")
    if pattern:
        SPARED_PATTERNS.add(pattern)


def blacklist_summary():
    lines = ["blacklist gate — active rules:"]
    user_entries = RULES[0] if RULES else []
    project_entries = RULES[1] if len(RULES) > 1 else []
    lines.append(f"  ask-list user   : {RULES_HOME} ({len(user_entries)} patterns)")
    if PROJECT_RULES:
        lines.append(
            f"  ask-list project: {PROJECT_RULES} ({len(project_entries)} patterns)"
        )
    if SPARED_PATTERNS:
        lines.append(f"  spared patterns : {', '.join(sorted(SPARED_PATTERNS))}")
    if not (user_entries or project_entries):
        lines.append("  no rules configured — everything runs")
    lines.append("  hard refusals   : sudo/su/doas, mkfs*, dd, shred, wipefs, "
                 "shutdown … — never promptable")
    return "\n".join(lines)


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def run():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        kind = req.get("type")
        if kind == "shutdown":
            return
        try:
            result = handle(req)
        except Exception as e:
            sys.stderr.write(f"blacklist: {req.get('type')} handler failed: {e}\n")
            result = None
        mid = req.get("id")
        if mid is not None:
            reply({"id": mid, "result": result})


def handle(req):
    kind = req.get("type")
    if kind == "initialize":
        params = req.get("params") or {}
        user_dir = params.get("user_dir") or os.path.expanduser("~/.yak")
        cwd = params.get("cwd") or os.getcwd()
        global RULES, RULES_HOME, PROJECT_RULES
        RULES, RULES_HOME, PROJECT_RULES = setup_rules(user_dir, cwd)
        return {
            "tools": [],
            "commands": ["blacklist"],
            "events": ["tool_call", "approval_granted"],
            "gate": True,
            "system": SYSTEM_SECTION,
        }
    if kind == "event":
        if req.get("name") == "tool_call":
            return gate(req.get("params") or {})
        if req.get("name") == "approval_granted":
            on_granted(req.get("params") or {})
        return None
    if kind == "run_command" and req.get("name") == "blacklist":
        return blacklist_summary()
    return None


if __name__ == "__main__":
    run()
