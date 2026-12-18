#!/usr/bin/env python3
"""memory — a resident yak extension: durable facts, audited and budgeted.

Copy this file to ~/.yak/extensions/memory.py (with the shared
extensions/_learning package beside it), chmod +x, /reload. An older
`extensions/memory/main.py` install still works. It mounts one
tool:

  memory {text}                        append one dated fact (global)
  memory {text, project=true}          append one dated fact (project)
  memory {action="list"}               read the file, its sha256 and facts
  memory {action="patch", old_text, text, expected_hash}
  memory {action="remove", old_text, expected_hash}
  memory {action="compact", content, expected_hash}

Global memory is <user_dir>/YAK.md (YAK_USER_PATH overrides the whole user
dir, else ~/.yak); project memory is <project>/.yak/YAK.md — the nearest
.yak walking up from cwd, bounded by the git root, or a newly created .yak
at the git root when none exists. Both are injected into the system prompt
(the <user_memory> and <project_memory> blocks). A legacy <user_dir>/LLM.md
left by the llm-era rename is migrated to YAK.md once; an existing YAK.md
is never overwritten (conflict and IO errors are reported explicitly).

Appends are exact-fact deduplicated and refused once the file would exceed
the 16 KiB injection budget; the refusal names the compact action instead of
writing a fact that could never load. patch/remove match old_text exactly
once and require the current sha256; compact takes the complete rewritten
content and refuses to drop an existing dated fact (remove it explicitly).
Every manual change is an audited change record under
<user_dir>/extensions/evolve/changes/; the previous file is also kept as
YAK.md.bak (kept in this extension's own directory for the global file,
beside a project memory file). YAK_EVOLVE_REVIEW=1 may only add facts: patch, remove and compact
are explicit maintenance and are refused there.

Writes are target-locked and atomic (0700 dirs, 0600 files) through
_learning.storage. Protocol: newline-delimited JSON on stdio, one reply per
request id (docs/extensions.md has the reference).
"""

import json
import os
import re
import sys
import time

SECTION_CAP = 16 * 1024
LOCK_TIMEOUT = 10.0
ACTIONS = ("list", "add", "patch", "remove", "compact")


def _load_storage():
    """Import _learning.storage from the two supported layouts only.

    Source: extensions/memory.py -> extensions.
    Installed: extensions/memory.py (or legacy extensions/memory/main.py) -> extensions.
    """
    try:
        here = os.path.dirname(os.path.abspath(__file__))
    except NameError:
        raise RuntimeError("memory: __file__ is unavailable; cannot locate _learning") from None
    candidates = [here]
    if os.path.basename(here) == "memory":
        candidates.append(os.path.dirname(here))
    for base in candidates:
        if os.path.isdir(os.path.join(base, "_learning")):
            if base not in sys.path:
                sys.path.insert(0, base)
            from _learning import storage

            return storage
    raise RuntimeError(
        "memory: the _learning package is missing; install extensions/_learning "
        f"next to {here}"
    )


storage = _load_storage()


class MemoryFailure(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def user_dir():
    """config::user_dir(): YAK_USER_PATH wins, else ~/.yak (HOME else
    USERPROFILE on Windows). The core's one-time ~/.llm directory move is
    separate; the legacy LLM.md -> YAK.md rename belongs to this plugin."""
    override = os.environ.get("YAK_USER_PATH")
    if override:
        return override
    home = os.environ.get("HOME") or (
        os.environ.get("USERPROFILE") if os.name == "nt" else None
    )
    if not home:
        raise MemoryFailure(
            "MEMORY_NO_HOME",
            "cannot locate the yak user dir: set HOME (USERPROFILE on Windows) "
            "or YAK_USER_PATH",
        )
    return os.path.join(home, ".yak")


def _migration_paths(root):
    return os.path.join(root, "LLM.md"), os.path.join(root, "YAK.md")


def _migration_conflict(legacy, target):
    return MemoryFailure(
        "MEMORY_MIGRATE_CONFLICT",
        f"both {legacy} and {target} exist; refusing to overwrite "
        f"{target} — merge or remove one file by hand",
    )


def _check_migration(legacy, target):
    if os.path.lexists(target):
        raise _migration_conflict(legacy, target)
    if os.path.islink(legacy):
        raise MemoryFailure(
            "MEMORY_SYMLINK", f"refusing symlinked memory file: {legacy}"
        )
    if not os.path.isfile(legacy):
        raise MemoryFailure(
            "MEMORY_MIGRATE",
            f"cannot migrate {legacy} to {target}: not a regular file",
        )


def migrate_legacy_memory(root=None):
    """Move a pre-rename global LLM.md to YAK.md once, without clobbering.

    The old core ~/.llm -> ~/.yak move used to rename LLM.md too and dropped
    any error; that file belongs to the memory plugin. The link-then-unlink
    keeps creation atomic: an existing YAK.md, even one created concurrently,
    is never overwritten. Returns True when the move happened. A conflict or
    an IO failure raises MemoryFailure; if only unlinking the legacy name
    fails, the complete content stays at both names instead of rolling back."""
    root = os.path.abspath(root or user_dir())
    legacy, target = _migration_paths(root)
    if not os.path.lexists(legacy):
        return False
    lock_base = os.path.join(root, "extensions", "memory", os.path.basename(target))
    try:
        storage.private_dir(os.path.dirname(lock_base))
        with storage.locked(lock_base, timeout=LOCK_TIMEOUT):
            if not os.path.lexists(legacy):
                return False
            _check_migration(legacy, target)
            try:
                os.link(legacy, target)
            except FileExistsError:
                raise _migration_conflict(legacy, target) from None
            except OSError as error:
                raise MemoryFailure(
                    "MEMORY_MIGRATE",
                    f"cannot migrate {legacy} to {target}: {error}",
                ) from None
            try:
                os.unlink(legacy)
            except OSError as error:
                raise MemoryFailure(
                    "MEMORY_MIGRATE",
                    f"migrated {legacy} to {target}, but cannot remove the "
                    f"legacy file: {error}",
                ) from None
    except storage.LearningError as error:
        raise MemoryFailure(_map_code(error), str(error)) from None
    except OSError as error:
        raise MemoryFailure(
            "MEMORY_MIGRATE",
            f"cannot prepare migration of {legacy} to {target}: {error}",
        ) from None
    print(
        "memory: migrated %s -> %s" % (legacy, target),
        file=sys.stderr,
        flush=True,
    )
    return True


def _migrate_global_path(path):
    root = user_dir()
    target = os.path.join(root, "YAK.md")
    if os.path.abspath(path) == os.path.abspath(target):
        migrate_legacy_memory(root)


def _walk_project(cwd=None):
    """Return (yak_dir, exists): the nearest .yak walking up from cwd, bounded
    by the git root. When no .yak exists, yak_dir is the git root's .yak (to
    be created), or None outside any project."""
    path = os.path.abspath(cwd or os.getcwd())
    while True:
        yak = os.path.join(path, ".yak")
        if os.path.isdir(yak):
            return yak, True
        if os.path.exists(os.path.join(path, ".git")):
            return yak, False
        parent = os.path.dirname(path)
        if parent == path:
            return None, False
        path = parent


def project_yak_dir():
    """The nearest existing .yak, bounded by the git root (legacy surface)."""
    yak, exists = _walk_project()
    return yak if exists else None


def project_memory_path(cwd=None):
    """The project memory file, either the nearest .yak/YAK.md or the one a
    write may create at the git root. None outside any project."""
    yak, _ = _walk_project(cwd)
    return os.path.join(yak, "YAK.md") if yak else None


def rust_trim(s, chars=('"', ".")):
    """str::trim_matches(['"', '.']): both characters, both ends,
    repeatedly — and nothing else (spaces survive)."""
    start, end = 0, len(s)
    while start < end and s[start] in chars:
        start += 1
    while end > start and s[end - 1] in chars:
        end -= 1
    return s[start:end]


def rust_lines(text):
    """str::lines(): no trailing empty piece, "" has no lines."""
    if text == "":
        return []
    lines = text.split("\n")
    if text.endswith("\n"):
        lines = lines[:-1]
    return lines


DATED_LINE = re.compile(r"^- \[\d{4}-\d{2}-\d{2}\] (.*)$")


def same_fact(existing, candidate):
    """A recorded line is `- [date] fact`; compare the fact itself,
    case-insensitively, so a short fact does not shadow a longer one."""
    match = DATED_LINE.match(existing)
    body = match.group(1) if match else existing.removeprefix("- ")
    return rust_trim(body.strip()).lower() == candidate.lower()


def review_mode():
    return os.environ.get("YAK_EVOLVE_REVIEW") == "1"


def source_metadata(action, scope):
    """The source recorded on every change: the tool/action/scope plus a
    review run's thread, turn and review marker when the harness sets them."""
    source = {"tool": "memory", "action": action, "scope": scope}
    for key, names in (
        ("thread", ("YAK_EVOLVE_SOURCE_THREAD",)),
        ("turn", ("YAK_EVOLVE_SOURCE_TURN",)),
        ("review", ("YAK_EVOLVE_SOURCE_REVIEW", "YAK_EVOLVE_REVIEW")),
    ):
        for name in names:
            value = os.environ.get(name)
            if value:
                source[key] = value
                break
    return source


def _map_code(error):
    code = getattr(error, "code", "") or ""
    if code.startswith("LEARNING_"):
        return "MEMORY_" + code[len("LEARNING_") :]
    return "MEMORY_ERROR"


def load_memory(path):
    """Return (text, sha256 or None when absent); corrupt files raise."""
    path = os.path.abspath(path)
    if os.path.islink(path):
        raise MemoryFailure("MEMORY_SYMLINK", f"refusing symlinked memory file: {path}")
    try:
        with open(path, "rb") as stream:
            data = stream.read()
    except FileNotFoundError:
        return "", None
    except OSError as error:
        raise MemoryFailure("MEMORY_READ", f"cannot read {path}: {error}") from None
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise MemoryFailure("MEMORY_DECODE", f"cannot read {path}: {error}") from None
    # The file is hand-edited, so its line endings are not ours: a Windows
    # editor writes CRLF. Normalize the text every reader sees (facts, hashes
    # shown to the model, exact-match maintenance), but keep the guard hash
    # over the raw bytes — that is what storage.commit_text re-verifies under
    # the lock, and atomic_write stores LF from the first write on.
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    return text, storage.digest(data)


def memory_section(path, tag):
    try:
        text, _ = load_memory(path)
    except MemoryFailure as error:
        body = f"(unreadable: {error.code}: {error})"
    else:
        if not text.strip():
            body = f"(empty — durable {tag} notes belong here, one line each)"
        else:
            encoded = text.encode("utf-8")
            if len(encoded) > SECTION_CAP:
                shown = encoded[:SECTION_CAP].decode("utf-8", "ignore")
                body = (
                    f"{shown}\n[memory is over its injection budget: "
                    f"{len(encoded)} bytes > {SECTION_CAP}; only the first "
                    f"{SECTION_CAP} bytes are shown — run the memory tool with "
                    "action=compact to rewrite it]"
                )
            else:
                body = text
    return (
        "Memory: durable, reusable facts about the user (preferences, "
        "environment, ways of working) live in the file below. Append with "
        "the `memory` tool only after the user explicitly asks in the "
        "current request — never on your own judgment, and never state the "
        "filesystem or git already say. Project-scoped facts use "
        "project=true; global is only for machine-wide facts. One short "
        "line per fact, essentials only. Never secrets or one-off task "
        "details.\n"
        f'<{tag} path="{path}">\n{body}\n</{tag}>'
    )


def system_section(params):
    root = params.get("user_dir") or user_dir()
    migrate_legacy_memory(root)
    parts = [memory_section(os.path.join(root, "YAK.md"), "user_memory")]
    project_path = project_memory_path(params.get("cwd") or os.getcwd())
    if project_path and os.path.exists(project_path):
        parts.append(memory_section(project_path, "project_memory"))
    return "\n\n".join(parts)


DESCRIPTION = (
    "Maintain durable memory, injected into every future session. "
    "action=add appends one fact and requires the user's explicit ask in "
    "the current request — never write on your own judgment. Prefer "
    "project=true (this project's .yak/YAK.md); global (the user's YAK.md) "
    "only for machine-wide facts. Keep each entry one short line, "
    "essentials only. action=list returns the content, its sha256 and the "
    "recorded facts. patch replaces one exact old_text with text, remove "
    "deletes one exact old_text, and compact rewrites the whole file from "
    "content; those three require expected_hash (the sha256 list returned) "
    "and refuse to drop an existing logical fact. Use them only when the "
    "user asks to correct, remove or tidy memory."
)

TOOLS = [
    {
        "name": "memory",
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": list(ACTIONS),
                    "description": "add (default), list, patch, remove or compact",
                },
                "text": {
                    "type": "string",
                    "description": "The fact to add, or the replacement text for patch",
                },
                "project": {
                    "type": "boolean",
                    "description": (
                        "Write to this project's .yak/YAK.md instead of the "
                        "global memory (default false)"
                    ),
                },
                "old_text": {
                    "type": "string",
                    "description": (
                        "patch/remove: exact text to replace or delete; it "
                        "must occur exactly once in the file"
                    ),
                },
                "content": {
                    "type": "string",
                    "description": "compact: the complete rewritten file",
                },
                "expected_hash": {
                    "type": "string",
                    "description": (
                        "patch/remove/compact: current file sha256 from "
                        "action=list"
                    ),
                },
            },
            "required": [],
        },
        "tier": "write",
    },
]


def _assert_budget(text, path):
    size = len(text.encode("utf-8"))
    if size > SECTION_CAP:
        raise MemoryFailure(
            "MEMORY_BUDGET",
            f"{path} would be {size} bytes, over the {SECTION_CAP}-byte "
            "injection budget; nothing was written — run the memory tool with "
            "action=compact and a complete rewritten `content` to trim it",
        )


def memory_facts(text):
    facts = []
    for line in rust_lines(text):
        match = DATED_LINE.match(line)
        if match:
            facts.append(match.group(1))
    return facts


def list_memory(path):
    path = os.path.abspath(path)
    text, sha = load_memory(path)
    return {
        "path": path,
        "sha256": sha,
        "bytes": len(text.encode("utf-8")),
        "budget": SECTION_CAP,
        "facts": memory_facts(text),
        "content": text,
    }


def _sidecar_dir(path):
    """Where this memory file's lock and snapshot live: the extension's own
    directory for the global file (the user root keeps only the memory file
    itself), beside the file for a project memory (its .yak is that
    project's home; a scanned extensions dir there would be host noise)."""
    parent = os.path.dirname(os.path.abspath(path))
    if os.path.abspath(parent) == os.path.abspath(user_dir()):
        return os.path.join(user_dir(), "extensions", "memory")
    return parent


def sidecar_path(path, suffix):
    """The relocated .lock/.bak path, with a one-time migration: a sidecar
    left beside the memory file by an older install moves into the sidecar
    directory (os.replace keeps it atomic); a failure that cannot move keeps
    the legacy location, reported once to stderr."""
    target = os.path.join(_sidecar_dir(path), os.path.basename(path) + suffix)
    legacy = path + suffix
    if os.path.isfile(legacy) and not os.path.exists(target):
        try:
            os.makedirs(os.path.dirname(target), exist_ok=True)
            os.replace(legacy, target)
        except OSError as error:
            if not _sidecar_warned:
                _sidecar_warned.append(True)
                print("memory: could not relocate %s: %s" % (legacy, error),
                      file=sys.stderr, flush=True)
            return legacy
    return target


_sidecar_warned = []


def append_fact(path, fact, *, scope, source=None, expected_hash=None):
    """Append one dated fact under the target lock. Returns the change
    receipt, or None when the fact is already recorded."""
    fact = rust_trim(fact.strip()) if isinstance(fact, str) else ""
    if not fact:
        raise MemoryFailure("MEMORY_EMPTY", "nothing to record")
    if expected_hash == "":
        expected_hash = None
    if expected_hash is not None and not isinstance(expected_hash, str):
        raise MemoryFailure(
            "MEMORY_EXPECTED_HASH", "expected_hash must be a sha256 string"
        )
    path = os.path.abspath(path)
    scope = scope or "memory"
    source = source or source_metadata("add", scope)
    _migrate_global_path(path)
    storage.private_dir(os.path.dirname(path) or ".")
    # storage.locked() appends ".lock" itself: hand it the sidecar base so
    # the lock lands as extensions/memory/YAK.md.lock (never .lock.lock)
    lock_base = os.path.join(_sidecar_dir(path), os.path.basename(path))
    storage.private_dir(os.path.dirname(lock_base))
    with storage.locked(lock_base, timeout=LOCK_TIMEOUT):
        text, before = load_memory(path)
        if expected_hash is not None:
            if not re.fullmatch(r"[0-9a-fA-F]{64}", expected_hash):
                raise MemoryFailure(
                    "MEMORY_EXPECTED_HASH",
                    "expected_hash must be a 64-character sha256 hex string",
                )
            if before is None:
                raise MemoryFailure(
                    "MEMORY_CONFLICT", f"expected_hash given but {path} does not exist"
                )
            if before != expected_hash.lower():
                raise MemoryFailure(
                    "MEMORY_CONFLICT",
                    f"expected_hash does not match {path} (current {before})",
                )
        for existing in rust_lines(text):
            if same_fact(existing, fact):
                return None
        if text and not text.endswith("\n"):
            text += "\n"
        today = time.strftime("%Y-%m-%d", time.gmtime(time.time()))
        updated = text + f"- [{today}] {fact}\n"
        _assert_budget(updated, path)
        try:
            storage.scan_content(updated)
        except storage.LearningError as error:
            raise MemoryFailure(_map_code(error), str(error)) from None
        if before is not None:
            snapshot = sidecar_path(path, ".bak")
            if os.path.islink(snapshot):
                raise MemoryFailure(
                    "MEMORY_SYMLINK", f"refusing symlinked snapshot: {snapshot}"
                )
            try:
                storage.atomic_write(snapshot, text.encode("utf-8"))
            except storage.LearningError as error:
                raise MemoryFailure(_map_code(error), str(error)) from None
        try:
            receipt = storage.commit_text(
                user_dir(),
                path,
                updated,
                source=source,
                operation="memory.add",
                expected_hash=before,
                scope=scope,
            )
        except storage.LearningError as error:
            raise MemoryFailure(_map_code(error), str(error)) from None
        return receipt


def _replace(old_text, new_text, action):
    if not isinstance(old_text, str) or not old_text:
        raise MemoryFailure(
            "MEMORY_OLD_TEXT", f"{action} requires a non-empty old_text"
        )
    if not isinstance(new_text, str):
        raise MemoryFailure("MEMORY_ARGS", f"{action} text must be a string")

    def mutate(text):
        count = text.count(old_text)
        if count != 1:
            raise MemoryFailure(
                "MEMORY_MATCH",
                f"old_text occurs {count} times in {action}; expected exactly once",
            )
        return text.replace(old_text, new_text, 1)

    return mutate


def _missing_facts(text, updated):
    candidates = rust_lines(updated)
    missing = []
    for fact in memory_facts(text):
        if not any(same_fact(line, fact) for line in candidates):
            missing.append(fact)
    return list(dict.fromkeys(missing))


def _compact_content(old, content):
    if not isinstance(content, str) or not content.strip():
        raise MemoryFailure(
            "MEMORY_EMPTY", "compact needs the complete rewritten content"
        )
    missing = _missing_facts(old, content)
    if missing:
        shown = "; ".join(missing[:3])
        more = "" if len(missing) <= 3 else f" (+{len(missing) - 3} more)"
        raise MemoryFailure(
            "MEMORY_DROP",
            f"compact would drop existing facts: {shown}{more}; remove a fact "
            "explicitly with action=remove if it should go",
        )
    return content


def _maintain(path, action, *, expected_hash, scope, source, mutate):
    if review_mode():
        raise MemoryFailure(
            "MEMORY_REVIEW_READ_ONLY",
            "review mode (YAK_EVOLVE_REVIEW=1) may only add facts; "
            "patch/remove/compact are explicit maintenance and require an "
            "interactive session with review mode off",
        )
    path = os.path.abspath(path)
    if not isinstance(expected_hash, str) or not re.fullmatch(
        r"[0-9a-fA-F]{64}", expected_hash
    ):
        raise MemoryFailure(
            "MEMORY_EXPECTED_HASH",
            f"action={action} requires the current file sha256 in expected_hash "
            "(action=list returns it)",
        )
    storage.private_dir(os.path.dirname(path) or ".")
    lock_base = os.path.join(_sidecar_dir(path), os.path.basename(path))
    storage.private_dir(os.path.dirname(lock_base))
    with storage.locked(lock_base, timeout=LOCK_TIMEOUT):
        text, before = load_memory(path)
        if before is None:
            raise MemoryFailure("MEMORY_NOT_FOUND", f"no memory file at {path}")
        if before != expected_hash.lower():
            raise MemoryFailure(
                "MEMORY_CONFLICT",
                f"expected_hash does not match {path} (current {before})",
            )
        updated = mutate(text)
        if updated == text:
            raise MemoryFailure("MEMORY_NOOP", f"{action} would not change {path}")
        _assert_budget(updated, path)
        try:
            receipt = storage.commit_text(
                user_dir(),
                path,
                updated,
                source=source or source_metadata(action, scope),
                operation="memory." + action,
                expected_hash=before,
                scope=scope,
            )
        except storage.LearningError as error:
            raise MemoryFailure(_map_code(error), str(error)) from None
        return receipt


def run_tool(args):
    action = args.get("action") or "add"
    if action not in ACTIONS:
        raise MemoryFailure(
            "MEMORY_ACTION",
            f"unknown action {action!r}; expected one of {', '.join(ACTIONS)}",
        )
    project = bool(args.get("project"))
    if project:
        path = project_memory_path()
        if not path:
            raise MemoryFailure(
                "MEMORY_NO_PROJECT",
                "no .yak directory up from cwd and no git root to create one "
                "at; create .yak first: mkdir .yak",
            )
        scope = "project"
        label = f"project memory ({path})"
    else:
        root = user_dir()
        migrate_legacy_memory(root)
        path = os.path.join(root, "YAK.md")
        scope = "memory"
        label = "memory"
    expected_hash = args.get("expected_hash")
    if expected_hash == "":
        expected_hash = None
    source = source_metadata(action, scope)
    if action == "list":
        return json.dumps(list_memory(path), ensure_ascii=False)
    if action == "add":
        receipt = append_fact(
            path,
            args.get("text"),
            scope=scope,
            source=source,
            expected_hash=expected_hash,
        )
        if receipt is None:
            return "already in memory"
        return (
            f"noted in {label} — it will apply from the next session on "
            f"(change {receipt['id']})"
        )
    if action == "patch":
        receipt = _maintain(
            path,
            action,
            expected_hash=expected_hash,
            scope=scope,
            source=source,
            mutate=_replace(args.get("old_text"), args.get("text") or "", action),
        )
    elif action == "remove":
        receipt = _maintain(
            path,
            action,
            expected_hash=expected_hash,
            scope=scope,
            source=source,
            mutate=_replace(args.get("old_text"), "", action),
        )
    else:
        receipt = _maintain(
            path,
            action,
            expected_hash=expected_hash,
            scope=scope,
            source=source,
            mutate=lambda text: _compact_content(text, args.get("content")),
        )
    return (
        f"{action} applied to {label} (change {receipt['id']}, "
        f"sha256 {receipt['after_hash']})"
    )


def remember_at(path, line):
    """One dated deduped line into a memory file. Returns (wrote, error):
    wrote is False when the line dedups or trims away, error carries the
    failure (a read that is more than FileNotFoundError is not silently
    treated as an empty file)."""
    line = rust_trim(line.strip()) if isinstance(line, str) else ""
    if not line:
        return False, None
    path = os.path.abspath(path)
    scope = "project" if os.path.abspath(project_memory_path() or "") == path else "memory"
    try:
        receipt = append_fact(path, line, scope=scope, source=source_metadata("add", scope))
    except MemoryFailure as error:
        return None, f"{error.code}: {error}"
    except OSError as error:
        return None, f"{type(error).__name__}: {error}"
    return (False, None) if receipt is None else (True, None)


def main():
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        mid, kind = msg.get("id"), msg.get("type")
        if kind == "initialize":
            try:
                section = system_section(msg.get("params") or {})
            except MemoryFailure as error:
                reply({"id": mid, "error": f"{error.code}: {error}"})
            except Exception as error:  # parity with the call_tool error path
                reply({"id": mid, "error": f"{type(error).__name__}: {error}"})
            else:
                reply(
                    {
                        "id": mid,
                        "result": {
                            "tools": TOOLS,
                            "commands": [],
                            "events": [],
                            "system": section,
                        },
                    }
                )
        elif kind == "call_tool":
            if msg.get("name") != "memory":
                reply({"id": mid, "error": f"unknown tool {msg.get('name')}"})
                continue
            try:
                result = run_tool(msg.get("args") or {})
            except MemoryFailure as error:
                reply({"id": mid, "error": f"{error.code}: {error}"})
            except Exception as error:  # parity with the Rust error path
                reply({"id": mid, "error": f"{type(error).__name__}: {error}"})
            else:
                reply({"id": mid, "result": result})
        elif kind == "shutdown":
            return


if __name__ == "__main__":
    main()
