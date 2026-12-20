#!/usr/bin/env python3
"""skills — the skills plugin: SKILL.md discovery and lifecycle as a resident
yak extension.

Copy to ~/.yak/extensions/skills (global) or .yak/extensions/skills
(project) , chmod +x. This is the built-in skills surface moved onto the
extension protocol: the same discovery order, the same spec validation, the
same <available_skills> block in the system prompt, the same /skill:<name>
slash commands. Nothing mounts unless this file is installed. The block
lists each skill's capability sentences (whole sentences up to 300
characters), not the trigger list a pack writes for its own host: the
full description stays in the file and the body loads on demand.

Discovery, lowest priority first so later entries shadow earlier by name:

  ~/.agents/skills/            the agentskills interop dir
  <user_dir>/skills/           our own global dir
  <project>/.agents/skills/    interop, project-level (nearest walking up)
  <project>/.yak/skills/       our own project dir (nearest walking up)

A skill is <dir>/<name>/SKILL.md (the standard layout) or a flat
<dir>/<name>.md. The `description` is required — it is what the model
matches a task against. `disable-model-invocation: true` hides it from the
system prompt (`/skill:<name>` still works). The skills home's own
settings.json `{"disabled": [...]}` drops entries by name; the legacy
config `[agent] disabled_skills` key still reads.

The namespace is the skills home itself: real directories are your own or
model-written skills; collection skills are installed there as symlinks
into `repos/` — the clone store beside the namespace, never scanned
wholesale. `registry.json` records provenance for every skill: `user`
(hand-written), `evolve` (written by an automatic review child), or
`collection:<repo>` (installed from a clone); /curator status shows it.

The `skill_manage` tool is the write side: list/view/write one skill under
`extensions/skills/` (global) or `<project>/.yak/extensions/skills/`
(project, the default); it refuses symlinked skills and everything under
`repos/`. A write must view the current file in this
resident session and pass its SHA256 as `expected_hash` (empty for a new
skill). `file_path` selects a text helper under the skill's `references/` or
`templates/` directory instead of SKILL.md; scripts, absolute paths, `..`
segments and symlinks are refused. A successful SKILL.md update snapshots
the previous file to SKILL.md.bak in the same skill directory. Third-party
`repos/` are read-only. Automatic review children write through this same
guarded tool; their views do not count as skill usage.

Lifecycle metadata lives in `extensions/skills/state.json` (global) and
`<project>/.yak/extensions/skills/state.json` (project): usage, provenance,
pin/lock flags and archive records. `/curator` reports it and runs the local
maintenance pass (30d unused managed skills are stale, 90d are archived to
`.archive/` beside the state file; pin keeps a skill out of auto archive,
lock refuses every model write). The first pass only indexes, and the
automatic pass is a lightweight local check at most once every 24h.

Protocol: newline-delimited JSON on stdio (docs/extensions.md).
"""

import json
import os
import re
import sys
import threading
import time

from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path


def _extension_root():
    """The directory that contains the shared `_learning` package. The source
    plugin lives at extensions/skills/main.py; an installed plugin is
    <extensions>/skills/main.py."""
    here = Path(__file__).resolve()
    return here.parent.parent if here.name == "main.py" else here.parent


_EXTENSION_ROOT = _extension_root()
if str(_EXTENSION_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXTENSION_ROOT))
try:
    from _learning import storage
except ImportError as exc:  # a missing shared package is a loud install error
    raise ImportError(
        "skills needs the shared _learning.storage package under %s "
        "(install extensions/_learning beside the plugin)" % _EXTENSION_ROOT
    ) from exc


FRONT = re.compile(r"\A---\s*\n(.*?)\n---\s*\n?", re.S)
LINK = re.compile(r"!?\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+['\"][^)]*['\"])?\s*\)")
LINK_DEF = re.compile(r"^\s*\[[^\]]+\]:\s*<?([^\s>]+)>?", re.M)

MAX_NAME_LENGTH = 64
MAX_DESCRIPTION_LENGTH = 1024
MAX_SKILL_BYTES = 32 * 1024
MAX_SKILL_LINES = 1800
MAX_AUX_BYTES = 32 * 1024
MAX_AUX_LINES = 1800
PROMPT_DESCRIPTION_MAX = 300
MANAGE_ACTIONS = ("list", "view", "write")
AUX_DIRS = ("references", "templates")
SCRIPT_SUFFIXES = {
    ".a", ".app", ".bash", ".bat", ".bin", ".c", ".cc", ".class", ".cmd",
    ".com", ".cpp", ".cxx", ".dll", ".dylib", ".exe", ".fish", ".go",
    ".h", ".hpp", ".jar", ".java", ".js", ".jsx", ".kt", ".lua", ".mjs",
    ".o", ".php", ".pl", ".ps1", ".py", ".pyw", ".r", ".rb", ".rs", ".run",
    ".sh", ".so", ".swift", ".ts", ".tsx", ".vb", ".wasm", ".zsh",
}
STALE_AFTER = 30 * 86400
ARCHIVE_AFTER = 90 * 86400
CURATOR_INTERVAL = 24 * 3600
STATE_VERSION = 1

SKILL_MANAGE_TOOL = {
    "name": "skill_manage",
    "description": (
        "List, view or write one managed skill under the project's "
        ".yak/extensions/skills/ (default) or the user's "
        "extensions/skills/. view returns the content and its SHA256; "
        "writing an existing skill requires a view in this resident session "
        "and an expected_hash matching the current bytes; a new skill passes "
        "an empty expected_hash and an absent target. file_path selects a "
        "text helper under references/ or templates/ instead of SKILL.md. "
        "List rows carry description, usage, provenance and lifecycle status."
    ),
    "parameters": {
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": list(MANAGE_ACTIONS)},
            "scope": {
                "type": "string",
                "enum": ["project", "global"],
                "description": "managed home (project is the default)",
            },
            "name": {
                "type": "string",
                "description": "skill name: lowercase a-z, 0-9, hyphens",
            },
            "content": {
                "type": "string",
                "description": "full SKILL.md or helper text for write",
            },
            "expected_hash": {
                "type": "string",
                "description": (
                    "SHA256 returned by view; omit or empty only when "
                    "creating a new skill or helper file"
                ),
            },
            "file_path": {
                "type": "string",
                "description": (
                    "optional text helper path under references/ or templates/"
                ),
            },
        },
        "required": ["action"],
    },
    "tier": "write",
}

SYSTEM_HEAD = (
    "The following skills provide specialized instructions for specific tasks.\n"
    "Use the read tool to load a skill's file when the task matches its description.\n"
    "When a skill file references a relative path, resolve it against the skill "
    "directory (parent of SKILL.md / dirname of the path) and use that absolute "
    "path in tool commands.\n"
    "\n"
    "<available_skills>\n"
)
SYSTEM_TAIL = "</available_skills>"

CURATOR_HELP = (
    "usage:\n"
    "  /curator status [scope] [name]    description, usage, origin (user|evolve|collection:<repo>), pin/lock, stale/archive state, overlap candidates\n"
    "  /curator run [scope] [--dry-run]  index skills, dedupe complete copies, archive managed skills unused for 90d (first pass only indexes)\n"
    "  /curator install [scope] <repo>/<skill>  symlink a collection skill into the namespace (default scope global)\n"
    "  /curator uninstall [scope] <name> remove an installed collection symlink (default scope global)\n"
    "  /curator pin|unpin [scope] <name> pin: keep a skill out of automatic archiving\n"
    "  /curator lock|unlock [scope] <name> lock: refuse every model write to the skill\n"
    "  /curator archive|restore [scope] <name> move a real skill to .archive/ or back\n"
    "scope is project (default) or global; status without a scope shows both.\n"
    "Automatic: a lightweight local pass at task end and at most once every 24h; managed = created by the model, 30d unused = stale, 90d = archived."
)


def warn(msg):
    print(f"skills: {msg}", file=sys.stderr)


def parse_frontmatter(text):
    """The flat subset core parsed: `key: value` pairs, quoted scalars, and
    the `>`/`|` block scalars packs use for a long description (a folded
    block joins its lines with spaces, a literal one keeps the newlines).
    Returns a dict or None when the file carries no parseable frontmatter."""
    m = FRONT.match(text)
    if not m:
        return None
    meta = {}
    key = None
    block = None          # (literal, lines) while a block scalar is open

    def close():
        if block is None or key is None:
            return
        literal, lines = block
        meta[key] = ("\n".join(lines) if literal
                     else " ".join(part for part in lines if part)).strip()

    for line in m.group(1).splitlines():
        if block is not None and (not line.strip() or line.startswith((" ", "\t"))):
            block[1].append(line.strip())
            continue
        close()
        block = None
        kv = re.match(r"(\w[\w-]*):\s?(.*)", line)
        if kv:
            key = kv.group(1)
            rest = kv.group(2).strip()
            if rest in (">", ">-", ">+", "|", "|-", "|+"):
                block = (rest[0] == "|", [])
                meta[key] = ""
            else:
                if len(rest) >= 2 and rest[0] == rest[-1] and rest[0] in "\"'":
                    rest = rest[1:-1]
                meta[key] = rest
        elif key and isinstance(meta.get(key), str):
            meta[key] = (meta[key] + " " + line.strip()).strip()
    close()
    return meta


def parse_skill_md(path, fallback):
    """One SKILL.md -> dict, or None when it is not a usable skill. A
    missing description or unparseable frontmatter skips the skill with a
    warning; an invalid name only warns and the skill still loads."""
    try:
        with path.open(encoding="utf-8", errors="replace") as stream:
            lines = [stream.readline()]
            if re.fullmatch(r"---\s*\n", lines[0]):
                for line in stream:
                    lines.append(line)
                    if line.startswith("---") and FRONT.match("".join(lines)):
                        break
        text = "".join(lines)
    except OSError as e:
        warn(f"cannot read {path}: {e}")
        return None
    meta = parse_frontmatter(text)
    if meta is None:
        warn(f"{path}: no frontmatter")
        return None
    description = (meta.get("description") or "").strip()
    if not description:
        warn(f"{path}: description is required")
        return None
    if len(description) > MAX_DESCRIPTION_LENGTH:
        warn(f"{path}: description exceeds {MAX_DESCRIPTION_LENGTH} characters")
    name = (meta.get("name") or "").strip() or fallback
    if len(name) > MAX_NAME_LENGTH:
        warn(f"{path}: name exceeds {MAX_NAME_LENGTH} characters")
    if not re.fullmatch(r"[a-z0-9-]+", name):
        warn(f"{path}: name must be lowercase a-z, 0-9, hyphens only")
    if name.startswith("-") or name.endswith("-") or "--" in name:
        warn(f"{path}: name must not start/end with a hyphen or contain --")
    return {
        "name": name,
        "description": description,
        "path": str(path),
        "model_invocation": meta.get("disable-model-invocation", "").strip().lower() != "true",
    }


def load_dir(d, out):
    """Every skill in one directory: <dir>/<name>/SKILL.md plus flat
    <dir>/<name>.md files. Symlinked skill directories are followed: an
    installed collection skill is a symlink into repos/."""
    try:
        entries = sorted(Path(d).iterdir())
    except OSError:
        return
    for p in entries:
        if p.name in RESERVED_NAMES:
            continue
        if p.is_dir():
            f = p / "SKILL.md"
            if f.is_file():
                defn = parse_skill_md(f, p.name)
                if defn:
                    out.append(defn)
        elif p.suffix == ".md":
            defn = parse_skill_md(p, p.stem)
            if defn:
                out.append(defn)


def nearest_dir_up(cwd, rel, stop_at_git_root=True):
    """The nearest directory named `rel` walking up, stopping at a git root
    (skills belong to their repository)."""
    d = cwd.resolve()
    while True:
        candidate = d / rel
        if candidate.is_dir():
            return candidate
        if stop_at_git_root and (d / ".git").exists():
            return None
        parent = d.parent
        if parent == d:
            return None
        d = parent


def discover(user_dir, cwd, disabled):
    """The merged, shadowed, disabled-filtered list — lowest priority
    loaded first so later entries replace earlier by name. The user
    namespace is the skills home itself: real directories are user or
    evolve skills, symlinks are installed collection skills. The repos/
    store beside it is never scanned wholesale."""
    defs = []
    home = Path.home()
    load_dir(home / ".agents" / "skills", defs)
    skills_home = Path(user_dir) / "extensions" / "skills"
    load_dir(skills_home / "local", defs)  # legacy window: pre-registry installs
    load_dir(skills_home, defs)
    for rel in (".agents/skills", ".yak/skills", ".llm/skills",
                ".yak/extensions/skills/local", ".yak/extensions/skills"):
        d = nearest_dir_up(cwd, rel)
        if d:
            load_dir(d, defs)
    merged = {}
    for defn in defs:
        if defn["name"] in disabled:
            continue
        merged[defn["name"]] = defn
    return list(merged.values())


def xml_escape(value):
    return (value.replace("&", "&amp;").replace("<", "&lt;")
            .replace(">", "&gt;").replace('"', "&quot;").replace("'", "&apos;"))


def prompt_description(description):
    """The prompt index keeps the capability sentences, not the trigger
    list a pack writes for its own host: whole sentences up to
    PROMPT_DESCRIPTION_MAX characters, the rest loads with the body."""
    if len(description) <= PROMPT_DESCRIPTION_MAX:
        return description.strip()
    cut = description[:PROMPT_DESCRIPTION_MAX]
    ends = [m.end() for m in re.finditer(r"[.。!?！？](?=\s|$)", cut)]
    if ends:
        return cut[:ends[-1]].strip()
    return cut.rstrip() + "…"


def system_section(skills):
    """The <available_skills> block for the agent system prompt: one entry
    per model-invocable skill, name + description + location."""
    visible = [s for s in skills if s["model_invocation"]]
    if not visible:
        return None
    out = [SYSTEM_HEAD]
    for s in visible:
        out.append("  <skill>\n")
        out.append(f"    <name>{xml_escape(s['name'])}</name>\n")
        out.append(f"    <description>{xml_escape(prompt_description(s['description']))}</description>\n")
        out.append(f"    <location>{xml_escape(s['path'])}</location>\n")
        out.append("  </skill>\n")
    out.append(SYSTEM_TAIL)
    return "".join(out)


def skill_task(defn):
    """The task a /skill:<name> run submits: the SKILL.md body plus its
    directory, so references/ and scripts/ resolve from anywhere. Rides the
    run_command reply's result as {"task": ...} — the host reads `task` from
    the result object and submits it as one agent task."""
    try:
        text = Path(defn["path"]).read_text(encoding="utf-8", errors="replace")
    except OSError as e:
        return None, f"cannot read {defn['path']}: {e}"
    body = FRONT.sub("", text, count=1) if FRONT.match(text) else text
    d = str(Path(defn["path"]).parent)
    task = (
        f'<skill name="{defn["name"]}" dir="{d}">\n{body.strip()}\n</skill>\n\n'
        "Apply this skill. The files it references (references/, scripts/) "
        "live in that dir."
    )
    return {"task": task}, None


def disabled_names(config_path):
    try:
        with open(config_path, encoding="utf-8") as f:
            root = json.load(f)
    except FileNotFoundError:
        return []
    if not isinstance(root, dict):
        raise ValueError(f"{config_path}: expected a JSON object")
    agent = root.get("agent", {})
    if not isinstance(agent, dict):
        raise ValueError(f"{config_path}: agent must be an object")
    names = agent.get("disabled_skills", [])
    if not isinstance(names, list) or any(not isinstance(n, str) for n in names):
        raise ValueError(f"{config_path}: agent.disabled_skills must be an array of strings")
    return names


def settings_disabled(base):
    """The skills extension's own disable list, from settings.json in the
    skills home ({"disabled": [names]}). This is where skill toggles live
    now; the config.json agent.disabled_skills key stays readable as a
    legacy input so an old config keeps working untouched."""
    path = Path(base) / "settings.json"
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    names = data.get("disabled") if isinstance(data, dict) else None
    if names is None:
        return []
    if not isinstance(names, list) or any(not isinstance(n, str) for n in names):
        raise ValueError(f"{path}: settings.disabled must be an array of strings")
    return names


def registry_path(root, scope):
    return plugin_base(root, scope) / "registry.json"


def load_registry(root, scope):
    """The provenance registry: skill name -> {origin, since, ...}. A
    missing or unreadable file is an empty registry; every writer goes
    through save_registry's atomic replace."""
    try:
        data = json.loads(registry_path(root, scope).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return data.get("skills", {}) if isinstance(data, dict) else {}


def save_registry(root, scope, registry):
    storage.atomic_write(
        str(registry_path(root, scope)),
        json.dumps(
            {"version": 1, "skills": registry}, ensure_ascii=False, indent=1
        ).encode("utf-8"),
    )


def migrate_layout(user_dir, cwd):
    """One-time, idempotent move from the two-layer layout (skills under
    local/, repos/ scanned wholesale) to the single namespace: every local/
    entry that is a skill — its own directory with a SKILL.md, a symlink to
    one, or a flat <name>.md — moves to the namespace root; non-skill
    helper directories stay behind and are reported. A collision never
    overwrites. Runs before discovery so an old install needs no manual
    step, and reports once to stderr when it moved anything."""
    bases = [plugin_base(user_dir, "global")]
    project_root = nearest_dir_up(cwd, ".yak", stop_at_git_root=False)
    if project_root:
        bases.append(Path(project_root) / "extensions" / "skills")
    for base in bases:
        local = base / "local"
        if not local.is_dir():
            continue
        moved, kept = [], []
        for entry in sorted(local.iterdir()):
            target = base / entry.name
            if target.exists() or target.is_symlink():
                kept.append(entry.name)
                continue
            is_skill = (
                entry.suffix == ".md"
                or (entry.is_dir() and (entry / "SKILL.md").is_file())
            )  # is_file() follows symlinks: an installed collection skill is a
               # symlink whose target has a SKILL.md; a helper symlink is not a skill
            if not is_skill:
                kept.append(entry.name)
                continue
            try:
                os.replace(entry, target)
                moved.append(entry.name)
            except OSError:
                kept.append(entry.name)
        if not moved:
            continue
        try:
            next(local.iterdir())
        except StopIteration:
            try:
                local.rmdir()
            except OSError:
                pass
        tail = "; kept in local/: %s" % ", ".join(kept) if kept else ""
        print("skills: migrated %s into %s%s" % (", ".join(moved), base, tail),
              file=sys.stderr, flush=True)


class ManageError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def review_mode():
    return os.environ.get("YAK_EVOLVE_REVIEW") == "1"


def now_epoch():
    return time.time()


def iso_time(value):
    if not value:
        return None
    try:
        return datetime.fromtimestamp(float(value), timezone.utc).isoformat(
            timespec="seconds"
        )
    except (TypeError, ValueError, OSError):
        return None


def sha256_bytes(data):
    return storage.digest(data)


def ensure_private_dir(path):
    try:
        storage.private_dir(path)
    except FileExistsError:
        # a sibling won the mkdir race; a non-directory at the path is still
        # an error
        if not os.path.isdir(path):
            raise


def atomic_write(target, data):
    storage.atomic_write(target, data)


@contextmanager
def target_lock(target):
    try:
        with storage.locked(str(target)):
            yield
    except storage.LearningError as e:
        raise ManageError("SKILL_LOCKED", str(e)) from None


def ensure_private_tree(root, target):
    """Tighten every managed directory from the target's parent up to (but
    not including) the project/user root."""
    current = os.path.abspath(target)
    root = os.path.abspath(root)
    while current != root:
        try:
            if os.path.commonpath([root, current]) != root:
                break
        except ValueError:
            break
        ensure_private_dir(current)
        parent = os.path.dirname(current)
        if parent == current:
            break
        current = parent


def reject_symlinks(root, target):
    root = os.path.abspath(root)
    target = os.path.abspath(target)
    try:
        if os.path.commonpath([root, target]) != root:
            raise ManageError("SKILL_PATH_ESCAPE", f"{target} escapes {root}")
    except ValueError:
        raise ManageError("SKILL_PATH_ESCAPE", f"{target} escapes {root}") from None
    current = root
    for part in os.path.relpath(target, root).split(os.sep):
        current = os.path.join(current, part)
        if os.path.islink(current):
            raise ManageError(
                "SKILL_SYMLINK", f"refusing symlink in managed path: {current}"
            )


def validate_name(name):
    if not isinstance(name, str) or not name:
        raise ManageError("SKILL_NAME_INVALID", "name is required")
    if len(name) > MAX_NAME_LENGTH:
        raise ManageError(
            "SKILL_NAME_INVALID", f"name exceeds {MAX_NAME_LENGTH} characters"
        )
    if not re.fullmatch(r"[a-z0-9-]+", name):
        raise ManageError(
            "SKILL_NAME_INVALID", "name must be lowercase a-z, 0-9, hyphens only"
        )
    if name.startswith("-") or name.endswith("-") or "--" in name:
        raise ManageError(
            "SKILL_NAME_INVALID",
            "name must not start/end with a hyphen or contain --",
        )
    return name


def validate_content(name, content):
    if not isinstance(content, str):
        raise ManageError("SKILL_CONTENT", "content must be a string")
    try:
        data = content.encode("utf-8")
    except UnicodeEncodeError as e:
        raise ManageError("SKILL_CONTENT", f"content is not valid UTF-8: {e}") from None
    if len(data) > MAX_SKILL_BYTES:
        raise ManageError(
            "SKILL_CONTENT_TOO_LARGE", f"content exceeds {MAX_SKILL_BYTES} bytes"
        )
    if len(data.splitlines()) > MAX_SKILL_LINES:
        raise ManageError(
            "SKILL_CONTENT_TOO_LARGE",
            "content exceeds the line limit a tool result can carry in full",
        )
    meta = parse_frontmatter(content)
    if meta is None:
        raise ManageError("SKILL_FRONTMATTER", "content has no frontmatter")
    front_name = (meta.get("name") or "").strip()
    if front_name != name:
        raise ManageError("SKILL_FRONTMATTER", f"frontmatter name must be {name!r}")
    description = (meta.get("description") or "").strip()
    if not description:
        raise ManageError("SKILL_FRONTMATTER", "frontmatter description is required")
    if len(description) > MAX_DESCRIPTION_LENGTH:
        raise ManageError(
            "SKILL_FRONTMATTER",
            f"description exceeds {MAX_DESCRIPTION_LENGTH} characters",
        )
    return data


def _scan_findings(findings):
    """The shared scan may already have raised; if it reports instead, accept
    the common clean shapes and reject anything else."""
    if not findings:
        return []
    if isinstance(findings, dict):
        status = str(findings.get("status") or findings.get("decision") or "").lower()
        items = findings.get("findings") or findings.get("matches") or findings.get("reasons")
        if findings.get("ok") is False or findings.get("allowed") is False:
            return [findings]
        if status in ("ok", "clean", "allow", "pass"):
            return []
        if status in ("reject", "rejected", "block", "blocked", "danger", "unsafe"):
            return [findings]
        if isinstance(items, (list, tuple, set)):
            return list(items)
        if items:
            return [items]
        return []
    if isinstance(findings, bool):
        return ["suspicious content"] if findings else []
    if isinstance(findings, (list, tuple, set)):
        return list(findings)
    return [findings]


def scan_or_reject(text):
    try:
        findings = storage.scan_content(text)
    except storage.LearningError as e:
        raise ManageError("SKILL_SCAN_REJECTED", str(e)) from None
    except Exception as e:
        raise ManageError("SKILL_SCAN", f"content scan failed: {e}") from None
    rejected = _scan_findings(findings)
    if rejected:
        detail = ", ".join(str(item) for item in rejected[:4])
        raise ManageError("SKILL_SCAN_REJECTED", f"content scan rejected: {detail}")


def validate_aux_path(file_path):
    if not isinstance(file_path, str) or not file_path.strip():
        raise ManageError("SKILL_FILE_PATH", "file_path must be a non-empty string")
    if "\x00" in file_path:
        raise ManageError("SKILL_FILE_PATH", "file_path must not contain NUL")
    raw = file_path.replace("\\", "/")
    if raw.startswith("/") or re.match(r"^[A-Za-z]:", raw):
        raise ManageError("SKILL_FILE_PATH", "file_path must be relative")
    parts = [part for part in raw.split("/") if part]
    if not parts or any(part in (".", "..") for part in parts):
        raise ManageError("SKILL_FILE_PATH", "file_path must not contain . or ..")
    if any(os.path.isabs(part) for part in parts):
        raise ManageError("SKILL_FILE_PATH", "file_path must be relative")
    if len(parts) < 2 or parts[0] not in AUX_DIRS:
        raise ManageError(
            "SKILL_FILE_PATH",
            "file_path must be under references/ or templates/",
        )
    suffix = Path(parts[-1]).suffix.lower()
    if suffix in SCRIPT_SUFFIXES:
        raise ManageError(
            "SKILL_SCRIPT_REFUSED", f"scripts are not helper text: {file_path}"
        )
    return "/".join(parts)


def validate_aux_content(file_path, content):
    if not isinstance(content, str):
        raise ManageError("SKILL_CONTENT", "content must be a string")
    try:
        data = content.encode("utf-8")
    except UnicodeEncodeError as e:
        raise ManageError("SKILL_CONTENT", f"content is not valid UTF-8: {e}") from None
    if len(data) > MAX_AUX_BYTES:
        raise ManageError(
            "SKILL_CONTENT_TOO_LARGE",
            f"helper file exceeds {MAX_AUX_BYTES} bytes",
        )
    if len(content.splitlines()) > MAX_AUX_LINES:
        raise ManageError(
            "SKILL_CONTENT_TOO_LARGE",
            f"helper file exceeds {MAX_AUX_LINES} lines",
        )
    if "\x00" in content:
        raise ManageError("SKILL_CONTENT", "helper file is binary")
    if content.startswith("#!"):
        raise ManageError("SKILL_SCRIPT_REFUSED", "helper files cannot be scripts")
    scan_or_reject(content)
    return data


def _local_links(text):
    found = set()
    for match in LINK.finditer(text or ""):
        found.add(match.group(1))
    for match in LINK_DEF.finditer(text or ""):
        found.add(match.group(1))
    return found


def _normalize_link(link):
    link = (link or "").strip().strip("<>")
    if not link or link.startswith("#"):
        return None
    if re.match(r"^[A-Za-z][A-Za-z0-9+.-]*:", link):
        return None
    link = link.split("#", 1)[0].split("?", 1)[0].replace("\\", "/")
    while link.startswith("./"):
        link = link[2:]
    if not link:
        return None
    if link.startswith("/"):
        return None
    parts = [part for part in link.split("/") if part not in ("", ".")]
    if not parts or parts[0] not in AUX_DIRS:
        return None
    if any(part == ".." for part in parts):
        raise ManageError("SKILL_REFERENCE_INVALID", f"reference escapes the skill: {link}")
    return "/".join(parts)


def validate_skill_links(content, old_content, skill_dir):
    """Validate links to helper files. A link that already dangled in the
    previous SKILL.md is left alone; a newly added dangling link is refused."""
    old = {path for path in (_normalize_link(link) for link in _local_links(old_content)) if path}
    for raw in _local_links(content):
        link = _normalize_link(raw)
        if not link:
            continue
        target = skill_dir / link
        try:
            if os.path.commonpath([str(skill_dir), str(target)]) != str(skill_dir):
                raise ManageError("SKILL_REFERENCE_INVALID", f"reference escapes the skill: {raw}")
        except ValueError:
            raise ManageError("SKILL_REFERENCE_INVALID", f"reference escapes the skill: {raw}") from None
        if os.path.islink(target):
            raise ManageError("SKILL_SYMLINK", f"refusing symlinked reference: {target}")
        if target.is_file():
            continue
        if link in old:
            continue
        raise ManageError(
            "SKILL_DANGLING_REFERENCE",
            f"new reference does not exist: {link} (create it first)",
        )


def project_root(cwd):
    """The nearest .yak, else the nearest git root (where a write creates
    .yak), walking up. None when the directory belongs to no project."""
    current = Path(cwd).resolve()
    while True:
        if (current / ".yak").is_dir():
            return current
        if (current / ".git").exists():
            return current
        if current.parent == current:
            return None
        current = current.parent


def managed_root(user_dir, cwd, scope):
    if scope == "global":
        return Path(os.path.abspath(user_dir))
    if scope == "project":
        root = project_root(cwd)
        if root is None:
            raise ManageError(
                "SKILL_NO_PROJECT_ROOT",
                "no .yak or .git directory up from cwd; project skills need a "
                "project root",
            )
        return root
    raise ManageError("SKILL_SCOPE_INVALID", "scope must be project or global")


def plugin_base(root, scope):
    if scope == "global":
        return root / "extensions" / "skills"
    return root / ".yak" / "extensions" / "skills"


def managed_base(root, scope):
    """The writable skill namespace: the skills home itself. Collection
    clones live beside it under repos/ and are never scanned wholesale — a
    collection skill enters the namespace only by being installed there as
    a symlink (/curator install), which keeps model writes away from git
    working trees and keeps the prompt to what was deliberately picked."""
    return plugin_base(root, scope)


RESERVED_NAMES = {"repos", ".archive"}


def state_path(root, scope):
    return plugin_base(root, scope) / "state.json"


def archive_base(root, scope):
    return plugin_base(root, scope) / ".archive"


def _default_state():
    return {
        "version": STATE_VERSION,
        "updated": None,
        "last_curator": None,
        "runs": 0,
        "skills": {},
        "duplicates": [],
    }


def _new_entry(name, scope, now):
    return {
        "name": name,
        "scope": scope,
        "managed": False,
        "source": {"kind": "existing"},
        "created_at": now,
        "last_used": None,
        "uses": 0,
        "usage": 0,
        "status": "active",
        "pinned": False,
        "locked": False,
        "description": "",
        "path": None,
        "hash": None,
        "fingerprint": None,
        "archived_at": None,
        "archived_path": None,
        "archived_reason": None,
        "duplicate_of": None,
    }


class StateStore:
    """One scope's state.json. Reads are atomic-file reads; every update
    re-reads under the shared OS lock so concurrent processes cannot lose a
    record."""

    def __init__(self, path):
        self.path = str(path)
        self._lock = threading.RLock()

    def _read_unlocked(self):
        # Windows: another process swapping state.json into place can
        # momentarily make open fail with PermissionError; retry briefly the
        # way atomic_write retries the replace itself.
        for attempt in range(50):
            try:
                with open(self.path, encoding="utf-8") as stream:
                    data = json.load(stream)
                break
            except FileNotFoundError:
                return _default_state()
            except PermissionError as e:
                if os.name != "nt" or attempt == 49:
                    raise ManageError(
                        "SKILL_STATE_READ", f"cannot read {self.path}: {e}"
                    ) from None
                time.sleep(0.02)
            except OSError as e:
                raise ManageError("SKILL_STATE_READ", f"cannot read {self.path}: {e}") from None
            except json.JSONDecodeError as e:
                raise ManageError(
                    "SKILL_STATE_CORRUPT", f"{self.path} is not valid JSON: {e}"
                ) from None
        if not isinstance(data, dict):
            raise ManageError("SKILL_STATE_CORRUPT", f"{self.path} must hold an object")
        data.setdefault("version", STATE_VERSION)
        data.setdefault("runs", 0)
        data.setdefault("skills", {})
        data.setdefault("duplicates", [])
        if not isinstance(data["skills"], dict):
            raise ManageError("SKILL_STATE_CORRUPT", f"{self.path}: skills must be an object")
        return data

    def read(self):
        with self._lock:
            return self._read_unlocked()

    def update(self, mutate):
        with self._lock:
            ensure_private_dir(os.path.dirname(self.path))
            try:
                with storage.locked(self.path):
                    data = self._read_unlocked()
                    result = mutate(data)
                    data["version"] = STATE_VERSION
                    data["updated"] = now_epoch()
                    payload = json.dumps(
                        data, ensure_ascii=False, indent=2, sort_keys=True
                    ) + "\n"
                    storage.atomic_write(self.path, payload.encode("utf-8"))
                    return result if result is not None else data
            except storage.LearningError as e:
                raise ManageError("SKILL_STATE_LOCKED", str(e)) from None


def source_for(tool=None, action=None, context=None, reason=None):
    context = context or {}
    review = review_mode()
    env_thread = os.environ.get("YAK_EVOLVE_SOURCE_THREAD") or None
    env_turn = os.environ.get("YAK_EVOLVE_SOURCE_TURN") or None
    if review:
        thread = env_thread or context.get("thread") or None
        turn = env_turn or context.get("turn") or None
    else:
        thread = context.get("thread") or env_thread or None
        turn = context.get("turn") or env_turn or None
    source = {
        "kind": "review" if review else (reason or "model"),
        "thread": thread if isinstance(thread, str) else None,
        "turn": turn,
    }
    if tool:
        source["tool"] = tool
    if action:
        source["action"] = action
    return source


def _entry_age_days(entry, now):
    reference = entry.get("last_used") or entry.get("created_at") or now
    try:
        return max(0.0, (now - float(reference)) / 86400.0)
    except (TypeError, ValueError):
        return 0.0


def _entry_stale(entry, now):
    if entry.get("status") != "active":
        return False
    return _entry_age_days(entry, now) >= STALE_AFTER / 86400.0


def _tree_fingerprint(path):
    """A complete-content fingerprint: every regular file under the skill
    (or the flat file itself), relative name + digest. Symlinks are skipped,
    so the scan never follows them."""
    path = Path(path)
    if path.is_file() and not path.is_symlink():
        try:
            return storage.digest(path.read_bytes())
        except OSError:
            return None
    if not path.is_dir() or path.is_symlink():
        return None
    parts = []
    for dirpath, dirnames, filenames in os.walk(path):
        dirnames[:] = sorted(
            name for name in dirnames
            if not name.endswith(".lock")
            and not os.path.islink(os.path.join(dirpath, name))
        )
        for filename in sorted(filenames):
            full = os.path.join(dirpath, filename)
            if os.path.islink(full):
                continue
            if filename.endswith((".bak", ".lock")) or filename == ".lock":
                continue
            try:
                data = Path(full).read_bytes()
            except OSError:
                return None
            rel = os.path.relpath(full, path).replace(os.sep, "/")
            parts.append(rel + "\0" + storage.digest(data))
    if not parts:
        return None
    return storage.digest("\n".join(parts).encode("utf-8"))


def _skill_description(path):
    try:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    meta = parse_frontmatter(text)
    return (meta or {}).get("description", "").strip()


class Skills:
    """Discovered at initialize (and on respawn after a crash): skills are
    read-once metadata, and /reload respawns the process, which is the
    documented refresh path. Lifecycle state is read on demand so another
    process's update is visible without a reload."""

    def __init__(self, user_dir, cwd):
        user_dir = Path(user_dir)
        cwd = Path(cwd)
        migrate_layout(user_dir, cwd)
        disabled = disabled_names(user_dir / "config.json")
        # the project config can tighten further; a missing table is empty
        proj_cfg = nearest_dir_up(cwd, ".yak/config.json", stop_at_git_root=False)
        if proj_cfg:
            disabled += disabled_names(proj_cfg)
        disabled += settings_disabled(plugin_base(user_dir, "global"))
        proj_home = nearest_dir_up(cwd, ".yak/extensions/skills", stop_at_git_root=False)
        if proj_home:
            disabled += settings_disabled(proj_home)
        self.skills = discover(user_dir, cwd, set(disabled))
        self.by_command = {f"skill:{s['name']}": s for s in self.skills}
        self.user_dir = str(user_dir)
        self.cwd = str(cwd)
        self.viewed = {}
        self._context = {}
        self._pending_reads = {}
        self._counted_reads = set()
        self._pending_usage = {}
        self._pending_lock = threading.Lock()
        self._curator_stop = threading.Event()
        self._curator_thread = None
        self._curator_thread_lock = threading.Lock()
        self._curator_busy = threading.Lock()

    # -- paths and state -------------------------------------------------

    def _root(self, scope):
        return managed_root(self.user_dir, self.cwd, scope)

    def _plugin_base(self, scope):
        return plugin_base(self._root(scope), scope)

    def _base(self, scope):
        return managed_base(self._root(scope), scope)

    def _state(self, scope):
        return StateStore(state_path(self._root(scope), scope))

    def _archive(self, scope):
        return archive_base(self._root(scope), scope)

    def _target(self, scope, name):
        validate_name(name)
        if name in RESERVED_NAMES:
            raise ManageError(
                "SKILL_NAME_RESERVED", f"{name!r} is reserved for the skills home layout"
            )
        root = self._root(scope)
        target = managed_base(root, scope) / name / "SKILL.md"
        reject_symlinks(root, target)
        return root, target

    def _aux_target(self, scope, name, file_path):
        rel = validate_aux_path(file_path)
        root, target = self._target(scope, name)
        helper = target.parent.joinpath(*rel.split("/"))
        reject_symlinks(root, helper)
        if not target.is_file() or target.is_symlink():
            raise ManageError(
                "SKILL_NOT_FOUND",
                f"create {name}/SKILL.md before adding helper files",
            )
        return root, target, helper, rel

    def set_context(self, context):
        if isinstance(context, dict):
            self._context = context

    def _set_source(self, tool=None, action=None, reason=None):
        return source_for(tool=tool, action=action, context=self._context, reason=reason)

    # -- skill_manage ----------------------------------------------------

    def manage_list(self, scope="project"):
        root = self._root(scope)
        base = managed_base(root, scope)
        if os.path.islink(base):
            raise ManageError(
                "SKILL_SYMLINK", f"refusing symlink in managed path: {base}"
            )
        if not os.path.exists(base):
            return {"scope": scope, "skills": [], "details": [], "archive": []}
        if not base.is_dir():
            raise ManageError("SKILL_PATH", f"managed skills home is not a directory: {base}")
        try:
            entries = sorted(base.iterdir())
        except OSError as e:
            raise ManageError("SKILL_READ", f"cannot list {base}: {e}") from None
        rows = []
        details = []
        now = now_epoch()
        state = self._state(scope).read()
        for entry in entries:
            if entry.is_symlink() or not entry.is_dir():
                continue
            try:
                validate_name(entry.name)
            except ManageError:
                continue
            target = entry / "SKILL.md"
            if target.is_symlink() or not target.is_file():
                continue
            try:
                data = target.read_bytes()
            except OSError as e:
                raise ManageError("SKILL_READ", f"cannot read {target}: {e}") from None
            rows.append(
                {
                    "name": entry.name,
                    "path": str(target),
                    "bytes": len(data),
                    "sha256": sha256_bytes(data),
                }
            )
            record = state["skills"].get(entry.name) or _new_entry(entry.name, scope, now)
            detail = self._detail_row(scope, record, now)
            detail.update({
                "path": str(target),
                "bytes": len(data),
                "sha256": sha256_bytes(data),
                "description": _skill_description(target) or record.get("description", ""),
            })
            details.append(detail)
        archived = [
            self._detail_row(scope, record, now)
            for record in state["skills"].values()
            if record.get("status") == "archived"
        ]
        return {"scope": scope, "skills": rows, "details": details, "archive": archived}

    def _detail_row(self, scope, record, now):
        status = record.get("status") or "active"
        if status == "active" and _entry_stale(record, now):
            status = "stale"
        return {
            "name": record.get("name"),
            "scope": scope,
            "description": record.get("description") or "",
            "managed": bool(record.get("managed")),
            "source": record.get("source") or {"kind": "existing"},
            "provenance": record.get("source") or {"kind": "existing"},
            "uses": int(record.get("uses") or 0),
            "usage": int(record.get("uses") or 0),
            "last_used": iso_time(record.get("last_used")),
            "created_at": iso_time(record.get("created_at")),
            "status": status,
            "pinned": bool(record.get("pinned")),
            "locked": bool(record.get("locked")),
            "archived_at": iso_time(record.get("archived_at")),
            "archived_path": record.get("archived_path"),
            "archived_reason": record.get("archived_reason"),
            "duplicate_of": record.get("duplicate_of"),
        }

    def manage_view(self, scope, name, file_path=None):
        if file_path is not None:
            _, _, target, rel = self._aux_target(scope, name, file_path)
        else:
            rel = None
            _, target = self._target(scope, name)
        try:
            data = target.read_bytes()
        except FileNotFoundError:
            raise ManageError("SKILL_NOT_FOUND", f"no managed skill at {target}") from None
        except OSError as e:
            raise ManageError("SKILL_READ", f"cannot read {target}: {e}") from None
        try:
            content = data.decode("utf-8")
        except UnicodeDecodeError as e:
            raise ManageError("SKILL_DECODE", f"{target} is not UTF-8: {e}") from None
        if rel is not None:
            if len(data) > MAX_AUX_BYTES:
                raise ManageError("SKILL_CONTENT_TOO_LARGE", f"helper file exceeds {MAX_AUX_BYTES} bytes")
            if len(content.splitlines()) > MAX_AUX_LINES:
                raise ManageError("SKILL_CONTENT_TOO_LARGE", f"helper file exceeds {MAX_AUX_LINES} lines")
        else:
            if len(data) > MAX_SKILL_BYTES or len(content.splitlines()) > MAX_SKILL_LINES:
                raise ManageError("SKILL_CONTENT_TOO_LARGE", "skill exceeds the safe read/write limit")
        digest = sha256_bytes(data)
        self.viewed[str(target)] = digest
        result = {
            "scope": scope,
            "name": name,
            "path": str(target),
            "bytes": len(data),
            "sha256": digest,
            "content": content,
        }
        if rel is not None:
            result["file_path"] = rel
        return result

    def _require_lock_state(self, store, name):
        entry = store.read()["skills"].get(name)
        if entry and entry.get("locked"):
            raise ManageError(
                "SKILL_LOCKED", f"skill {name!r} is locked; /curator unlock it first"
            )

    def _remember_skill(self, store, scope, name, content, created, source):
        description = (parse_frontmatter(content) or {}).get("description", "").strip()
        digest = sha256_bytes(content.encode("utf-8"))

        def mutate(data):
            entry = data["skills"].get(name)
            if entry is None:
                entry = _new_entry(name, scope, now_epoch())
                data["skills"][name] = entry
            entry["description"] = description
            entry["path"] = str(self._base(scope) / name / "SKILL.md")
            entry["hash"] = digest
            entry["fingerprint"] = _tree_fingerprint(self._base(scope) / name)
            if created:
                entry["managed"] = True
                entry["source"] = source
                entry["created_at"] = now_epoch()
                entry["status"] = "active"
            elif not entry.get("source") or entry.get("source", {}).get("kind") == "existing":
                entry["source"] = source
            return entry

        store.update(mutate)

    def manage_write(self, scope, name, content, expected_hash, file_path=None):
        if file_path is not None:
            return self._write_aux(scope, name, file_path, content, expected_hash)
        root, target = self._target(scope, name)
        data = validate_content(name, content)
        scan_or_reject(content)
        if expected_hash is None:
            expected_hash = ""
        if not isinstance(expected_hash, str):
            raise ManageError("SKILL_EXPECTED_HASH", "expected_hash must be a string")
        store = self._state(scope)
        self._require_lock_state(store, name)
        if scope == "global":
            ensure_private_dir(str(root))
        ensure_private_tree(root, str(target.parent))
        with target_lock(target.parent):
            reject_symlinks(root, target)
            snapshot = Path(str(target) + ".bak")
            if os.path.islink(snapshot):
                raise ManageError(
                    "SKILL_SYMLINK", f"refusing symlink snapshot path: {snapshot}"
                )
            current = None
            if target.exists() or os.path.islink(target):
                if os.path.islink(target):
                    raise ManageError(
                        "SKILL_SYMLINK", f"refusing symlink skill file: {target}"
                    )
                if not target.is_file():
                    raise ManageError("SKILL_PATH", f"skill target is not a file: {target}")
                if not expected_hash:
                    raise ManageError(
                        "SKILL_EXPECTED_HASH",
                        "updating an existing skill needs expected_hash from view",
                    )
                viewed_hash = self.viewed.get(str(target))
                if viewed_hash is None:
                    raise ManageError(
                        "SKILL_VIEW_REQUIRED",
                        "view this skill before writing it in this resident session",
                    )
                try:
                    current = target.read_bytes()
                except OSError as e:
                    raise ManageError("SKILL_READ", f"cannot read {target}: {e}") from None
                current_hash = sha256_bytes(current)
                if expected_hash != viewed_hash:
                    raise ManageError(
                        "SKILL_CONFLICT",
                        f"expected_hash does not match the viewed version "
                        f"(current {current_hash})",
                    )
                if current_hash != viewed_hash:
                    raise ManageError(
                        "SKILL_CONFLICT",
                        f"{target} changed since view (current {current_hash})",
                    )
                old_content = current.decode("utf-8", errors="replace")
            else:
                if expected_hash:
                    raise ManageError(
                        "SKILL_NEW_EXPECTED_HASH",
                        "a new skill needs an omitted or empty expected_hash",
                    )
                old_content = None
            validate_skill_links(content, old_content, target.parent)
            source = self._set_source(tool="skill_manage", action="write")
            try:
                if current is not None:
                    atomic_write(snapshot, current)
                    receipt = storage.commit_text(
                        self.user_dir,
                        str(target),
                        content,
                        source=source,
                        operation="skill.update",
                        expected_hash=sha256_bytes(current),
                        scope=scope,
                    )
                else:
                    receipt = storage.commit_text(
                        self.user_dir,
                        str(target),
                        content,
                        source=source,
                        operation="skill.create",
                        expected_hash=None,
                        scope=scope,
                    )
            except storage.LearningError as e:
                raise ManageError("SKILL_SCAN_REJECTED", str(e)) from None
            self.viewed.pop(str(target), None)
            created = current is None
            self._remember_skill(store, scope, name, content, created, source)
            if created:
                try:
                    registry = load_registry(root, scope)
                    registry[name] = {
                        "origin": "evolve" if review_mode() else "user",
                        "since": now_epoch(),
                    }
                    save_registry(root, scope, registry)
                except OSError as error:
                    warn(f"cannot record {name!r} provenance: {error}")
            return {
                "scope": scope,
                "name": name,
                "path": str(target),
                "bytes": len(data),
                "sha256": sha256_bytes(data),
                "created": created,
                "snapshot": str(snapshot) if not created else None,
                "receipt": receipt,
            }

    def _write_aux(self, scope, name, file_path, content, expected_hash):
        root, _, target, rel = self._aux_target(scope, name, file_path)
        data = validate_aux_content(rel, content)
        if expected_hash is None:
            expected_hash = ""
        if not isinstance(expected_hash, str):
            raise ManageError("SKILL_EXPECTED_HASH", "expected_hash must be a string")
        store = self._state(scope)
        self._require_lock_state(store, name)
        ensure_private_dir(str(target.parent))
        with target_lock(target):
            reject_symlinks(root, target)
            current = None
            if target.exists() or os.path.islink(target):
                if os.path.islink(target):
                    raise ManageError(
                        "SKILL_SYMLINK", f"refusing symlink helper file: {target}"
                    )
                if not target.is_file():
                    raise ManageError("SKILL_PATH", f"helper target is not a file: {target}")
                if not expected_hash:
                    raise ManageError(
                        "SKILL_EXPECTED_HASH",
                        "updating a helper needs expected_hash from a fresh view",
                    )
                viewed_hash = self.viewed.get(str(target))
                if viewed_hash is None:
                    raise ManageError(
                        "SKILL_VIEW_REQUIRED",
                        "view this helper before writing it in this resident session",
                    )
                try:
                    current = target.read_bytes()
                except OSError as e:
                    raise ManageError("SKILL_READ", f"cannot read {target}: {e}") from None
                current_hash = sha256_bytes(current)
                if expected_hash != viewed_hash:
                    raise ManageError(
                        "SKILL_CONFLICT",
                        f"expected_hash does not match the viewed helper "
                        f"(current {current_hash})",
                    )
                if current_hash != viewed_hash:
                    raise ManageError(
                        "SKILL_CONFLICT",
                        f"{target} changed since view (current {current_hash})",
                    )
            else:
                if expected_hash:
                    raise ManageError(
                        "SKILL_NEW_EXPECTED_HASH",
                        "a new helper needs an omitted or empty expected_hash",
                    )
            source = self._set_source(tool="skill_manage", action="write")
            created = current is None
            try:
                receipt = storage.commit_text(
                    self.user_dir,
                    str(target),
                    content,
                    source=source,
                    operation="skill.helper.create" if created else "skill.helper.update",
                    expected_hash=None if created else sha256_bytes(current),
                    scope=scope,
                )
            except storage.LearningError as e:
                raise ManageError("SKILL_SCAN_REJECTED", str(e)) from None
            self.viewed.pop(str(target), None)
            return {
                "scope": scope,
                "name": name,
                "file_path": rel,
                "path": str(target),
                "bytes": len(data),
                "sha256": sha256_bytes(data),
                "created": created,
                "receipt": receipt,
            }

    # -- usage records ---------------------------------------------------

    def _scope_of_skill_path(self, path):
        absolute = os.path.normcase(os.path.abspath(path))
        for scope in ("project", "global"):
            try:
                base = os.path.normcase(os.path.abspath(str(self._base(scope))))
            except ManageError:
                continue
            try:
                if os.path.commonpath([base, absolute]) != base:
                    continue
            except ValueError:
                continue
            rel = os.path.relpath(absolute, base)
            part = rel.split(os.sep)[0]
            if not part or part in (".", ".."):
                continue
            if part == "repos":
                # a direct read of a collection skill counts too:
                # repos/<repo>[/skills]/<name>/SKILL.md (or a flat <name>.md)
                parts = rel.split(os.sep)
                if len(parts) >= 4:
                    index = 3 if parts[2] == "skills" else 2
                    candidate = parts[index]
                    if candidate.endswith(".md") and len(parts) == index + 1:
                        return scope, candidate[:-3]
                    if len(parts) == index + 2 and parts[-1] == "SKILL.md":
                        try:
                            validate_name(candidate)
                        except ManageError:
                            return None, None
                        return scope, candidate
                continue
            if part.endswith(".md"):
                target = os.path.join(base, part)
                if os.path.isfile(target) and not os.path.islink(target):
                    return scope, part[:-3]
                continue
            target = os.path.join(base, part, "SKILL.md")
            if os.path.isfile(target) and not os.path.islink(target):
                return scope, part
        return None, None

    def _record_usage(self, scope, name, source, count=1):
        if review_mode():
            return None
        if not name:
            return None
        store = self._state(scope)

        def mutate(data):
            entry = data["skills"].get(name)
            if entry is None:
                path = self._skill_source_path(scope, name)
                if path is None:
                    path = self._base(scope) / name / "SKILL.md"
                entry = _new_entry(name, scope, now_epoch())
                entry["path"] = str(path)
                entry["description"] = _skill_description(path)
                data["skills"][name] = entry
            entry["uses"] = int(entry.get("uses") or 0) + count
            entry["usage"] = entry["uses"]
            entry["last_used"] = now_epoch()
            entry["last_source"] = source
            return entry

        try:
            return store.update(mutate)
        except ManageError as e:
            warn(f"usage record skipped: {e}")
            return None

    def record_command_usage(self, defn):
        scope, name = self._scope_of_skill_path(defn["path"])
        if name:
            self._record_usage(
                scope, name, self._set_source(reason="skill_command", action="run")
            )

    # -- events ----------------------------------------------------------

    def _locked_skill_for_path(self, path, context):
        resolved = path
        if not os.path.isabs(resolved):
            resolved = os.path.join(context.get("cwd") or self.cwd, resolved)
        absolute = os.path.normcase(os.path.abspath(resolved))
        for scope in ("project", "global"):
            try:
                base = os.path.normcase(os.path.abspath(str(self._base(scope))))
            except ManageError:
                continue
            try:
                if os.path.commonpath([base, absolute]) != base:
                    continue
            except ValueError:
                continue
            rel = os.path.relpath(absolute, base)
            part = rel.split(os.sep)[0]
            if not part or part in (".", ".."):
                continue
            if part.endswith(".md"):
                part = part[:-3]
            try:
                validate_name(part)
            except ManageError:
                continue
            entry = self._state(scope).read()["skills"].get(part)
            if entry and entry.get("locked"):
                return scope, part
        return None, None

    def _record_read(self, path, context):
        if review_mode():
            return False
        resolved = path
        if not os.path.isabs(resolved):
            resolved = os.path.join(context.get("cwd") or self.cwd, resolved)
        scope, name = self._scope_of_skill_path(resolved)
        if not name:
            return False
        source = self._set_source(tool="read", reason="model_read", action="read")
        with self._pending_lock:
            pending = self._pending_usage.setdefault((scope, name), [0, source])
            pending[0] += 1
            pending[1] = source
        return True

    def _flush_usage(self):
        with self._pending_lock:
            pending = self._pending_usage
            self._pending_usage = {}
        for (scope, name), (count, source) in pending.items():
            self._record_usage(scope, name, source, count)

    def handle_event(self, event, params, context=None):
        params = params or {}
        context = context or {}
        if context:
            self._context = context
        if event == "agent_start":
            self._context = context
            return None
        if event == "tool_call":
            if review_mode():
                return None
            tool = params.get("tool")
            args = params.get("args") or {}
            if tool in ("write", "edit"):
                path = args.get("path")
                if isinstance(path, str):
                    _, locked = self._locked_skill_for_path(path, context)
                    if locked:
                        return {
                            "decision": "deny",
                            "reason": f"skill {locked!r} is locked; /curator unlock it first",
                        }
            if tool == "read":
                path = args.get("path") or args.get("file_path")
                if isinstance(path, str):
                    call_id = params.get("tool_call_id")
                    key = call_id or path
                    with self._pending_lock:
                        self._pending_reads[key] = path
                        already = key in self._counted_reads
                    if not already and self._record_read(path, context):
                        with self._pending_lock:
                            self._counted_reads.add(key)
            return None
        if event == "tool_result":
            if review_mode():
                return None
            if params.get("tool") != "read":
                return None
            args = params.get("args") or {}
            path = args.get("path") or args.get("file_path")
            call_id = params.get("tool_call_id")
            key = call_id or path
            with self._pending_lock:
                path = path or self._pending_reads.pop(key, None)
                self._pending_reads.pop(call_id, None)
                already = key in self._counted_reads
                if already:
                    self._counted_reads.discard(key)
            if params.get("is_error"):
                return None
            if isinstance(path, str) and not already:
                self._record_read(path, context)
            return None
        if event == "agent_end":
            if review_mode() or os.environ.get("YAK_SUBAGENT_DEPTH", "0") not in ("", "0"):
                return None
            self._flush_usage()
            self.schedule_curator()
            return None
        return None

    # -- curator ---------------------------------------------------------

    def _scan_scope(self, scope):
        """Local skill rows, never following symlinks."""
        try:
            base = self._base(scope)
        except ManageError:
            return []
        if os.path.islink(base) or not os.path.isdir(base):
            return []
        rows = []
        try:
            entries = sorted(os.scandir(base), key=lambda e: e.name)
        except OSError as e:
            raise ManageError("SKILL_READ", f"cannot scan {base}: {e}") from None
        for entry in entries:
            if entry.is_symlink():
                continue
            if entry.is_dir(follow_symlinks=False):
                target = Path(entry.path) / "SKILL.md"
                if target.is_symlink() or not target.is_file():
                    continue
            elif entry.is_file(follow_symlinks=False) and entry.name.endswith(".md"):
                target = Path(entry.path)
            else:
                continue
            name = target.parent.name if target.name == "SKILL.md" else target.stem
            try:
                validate_name(name)
            except ManageError:
                continue
            try:
                data = target.read_bytes()
            except OSError:
                continue
            rows.append({
                "name": name,
                "path": str(target),
                "bytes": len(data),
                "sha256": sha256_bytes(data),
                "description": _skill_description(target),
                "fingerprint": _tree_fingerprint(target.parent if target.name == "SKILL.md" else target),
            })
        return rows

    def _index_in_memory(self, data, rows, scope, now):
        data.setdefault("version", STATE_VERSION)
        data.setdefault("skills", {})
        seen = set()
        for row in rows:
            name = row["name"]
            seen.add(name)
            entry = data["skills"].get(name)
            if entry is None:
                entry = _new_entry(name, scope, now)
                entry["description"] = row["description"]
                entry["path"] = row["path"]
                entry["hash"] = row["sha256"]
                entry["fingerprint"] = row["fingerprint"]
                entry["present"] = True
                data["skills"][name] = entry
                continue
            if entry.get("status") == "archived":
                continue
            entry["description"] = row["description"] or entry.get("description", "")
            entry["path"] = row["path"]
            entry["hash"] = row["sha256"]
            entry["fingerprint"] = row["fingerprint"]
        for name, entry in data["skills"].items():
            if entry.get("status") == "active":
                entry["present"] = name in seen
        return data

    def curator_run(self, scope="project", dry_run=False):
        now = now_epoch()
        rows = self._scan_scope(scope)
        store = self._state(scope)
        before = store.read()
        first = int(before.get("runs") or 0) == 0
        if dry_run:
            data = self._index_in_memory(json.loads(json.dumps(before)), rows, scope, now)
        else:
            def index(state):
                return self._index_in_memory(state, rows, scope, now)
            data = store.update(index)
        summary = {
            "scope": scope,
            "dry_run": bool(dry_run),
            "first_run": first,
            "indexed": len(rows),
            "deduped": [],
            "archived": [],
            "stale": [],
            "candidates": [],
        }
        if first and not dry_run:
            def mark_indexed(state):
                state["last_curator"] = now
                state["runs"] = 1
            store.update(mark_indexed)
            summary["note"] = "first pass indexed only; the next pass may archive"
            summary["stale"] = [
                name for name, entry in data["skills"].items()
                if entry.get("status") == "active" and _entry_stale(entry, now)
            ]
            return summary
        if first and dry_run:
            summary["note"] = "first pass would only index"
            return summary
        # exact duplicate copies: only complete-content equality is automatic
        groups = {}
        for name, entry in data["skills"].items():
            if entry.get("status") != "active" or not entry.get("managed"):
                continue
            if entry.get("pinned") or entry.get("locked"):
                continue
            fingerprint = entry.get("fingerprint")
            if fingerprint:
                groups.setdefault(fingerprint, []).append(name)
        for fingerprint, names in groups.items():
            names = [name for name in names if self._skill_source_path(scope, name)]
            if len(names) < 2:
                continue
            names = sorted(
                names,
                key=lambda n: (
                    -int(data["skills"][n].get("uses") or 0),
                    data["skills"][n].get("created_at") or 0,
                    n,
                ),
            )
            keep = names[0]
            for duplicate in names[1:]:
                result = self._archive_skill(
                    scope, duplicate, "duplicate", duplicate_of=keep, dry_run=dry_run
                )
                summary["deduped"].append(result)
                if not dry_run:
                    data = store.read()
        for name, entry in list(data["skills"].items()):
            if entry.get("status") != "active" or not entry.get("managed"):
                continue
            if entry.get("pinned") or entry.get("locked"):
                continue
            if self._skill_source_path(scope, name) is None:
                continue
            age = _entry_age_days(entry, now)
            if age >= ARCHIVE_AFTER / 86400.0:
                already = any(item.get("name") == name for item in summary["deduped"])
                if already:
                    continue
                result = self._archive_skill(scope, name, "unused", dry_run=dry_run)
                summary["archived"].append(result)
            elif age >= STALE_AFTER / 86400.0:
                summary["stale"].append(name)
        summary["deduped"].extend(self._cross_scope_duplicates(scope, dry_run=dry_run))
        try:
            summary["candidates"] = self._overlap_candidates(scope)
        except ManageError as e:
            summary["candidates"] = []
            summary["candidate_error"] = str(e)
        if not dry_run:
            def finish(state):
                state["last_curator"] = now
                state["runs"] = int(state.get("runs") or 0) + 1
            store.update(finish)
            summary["archived_count"] = len(summary["archived"])
        return summary

    def _skill_source_path(self, scope, name):
        base = self._base(scope)
        directory = base / name
        if directory.is_dir() and not directory.is_symlink():
            return directory
        flat = base / (name + ".md")
        if flat.is_file() and not flat.is_symlink():
            return flat
        return None

    def _archive_skill(self, scope, name, reason, duplicate_of=None, dry_run=False):
        source = self._skill_source_path(scope, name)
        archive = self._archive(scope)
        suffix = name + (".md" if source is not None and source.is_file() else "")
        destination = archive / suffix
        if destination.exists() or os.path.islink(str(destination)):
            stamp = time.strftime("%Y%m%d%H%M%S")
            destination = archive / (suffix + "-" + stamp)
            counter = 1
            while destination.exists() or os.path.islink(str(destination)):
                destination = archive / (suffix + "-" + stamp + "-" + str(counter))
                counter += 1
        result = {
            "scope": scope,
            "name": name,
            "action": "archive",
            "reason": reason,
            "source": str(source) if source else None,
            "destination": str(destination),
            "duplicate_of": duplicate_of,
        }
        if dry_run:
            return result
        if source is None:
            raise ManageError("SKILL_NOT_FOUND", f"no local skill {name!r} to archive")
        store = self._state(scope)
        if os.path.islink(str(archive)):
            raise ManageError("SKILL_SYMLINK", f"refusing symlinked archive: {archive}")
        with target_lock(source):
            ensure_private_dir(str(archive))
            if os.path.islink(str(archive)):
                raise ManageError("SKILL_SYMLINK", f"refusing symlinked archive: {archive}")
            if not os.path.exists(str(source)):
                result["archived"] = False
                result["note"] = "already archived by another pass"
                return result
            destination = archive / suffix
            if destination.exists() or os.path.islink(str(destination)):
                stamp = time.strftime("%Y%m%d%H%M%S")
                destination = archive / (suffix + "-" + stamp)
                counter = 1
                while destination.exists() or os.path.islink(str(destination)):
                    destination = archive / (suffix + "-" + stamp + "-" + str(counter))
                    counter += 1
            result["destination"] = str(destination)
            os.replace(str(source), str(destination))
            now = now_epoch()

            def mutate(data):
                entry = data["skills"].get(name) or _new_entry(name, scope, now)
                data["skills"][name] = entry
                entry["status"] = "archived"
                entry["archived_at"] = now
                entry["archived_path"] = str(destination)
                entry["archived_reason"] = reason
                entry["duplicate_of"] = duplicate_of
                if duplicate_of:
                    data.setdefault("duplicates", []).append({
                        "kept": duplicate_of,
                        "archived": name,
                        "path": str(destination),
                        "at": now,
                    })
            store.update(mutate)
        result["archived"] = True
        return result

    def curator_set(self, scope, name, field, value):
        validate_name(name)
        source = self._skill_source_path(scope, name)
        store = self._state(scope)
        if store.read()["skills"].get(name) is None and source is None:
            raise ManageError("SKILL_NOT_FOUND", f"no local skill {name!r}")

        def mutate(state):
            current = state["skills"].get(name)
            if current is None:
                current = _new_entry(name, scope, now_epoch())
                current["path"] = str(source)
                current["description"] = _skill_description(source)
                state["skills"][name] = current
            current[field] = bool(value)
            return current

        return store.update(mutate)

    def curator_archive(self, scope, name, reason="manual"):
        validate_name(name)
        entry = self._state(scope).read()["skills"].get(name)
        if entry is None or entry.get("status") != "archived":
            if self._skill_source_path(scope, name) is None:
                raise ManageError("SKILL_NOT_FOUND", f"no local skill {name!r}")
        if entry and entry.get("locked"):
            raise ManageError("SKILL_LOCKED", f"skill {name!r} is locked")
        return self._archive_skill(scope, name, reason)

    def curator_restore(self, scope, name):
        validate_name(name)
        store = self._state(scope)
        entry = store.read()["skills"].get(name)
        if entry is None or entry.get("status") != "archived":
            raise ManageError("SKILL_NOT_ARCHIVED", f"skill {name!r} is not archived")
        archived = entry.get("archived_path")
        if not archived or not os.path.exists(archived):
            raise ManageError(
                "SKILL_ARCHIVE_MISSING", f"archive for {name!r} is missing: {archived}"
            )
        if os.path.islink(archived):
            raise ManageError("SKILL_SYMLINK", f"refusing symlinked archive: {archived}")
        base = self._base(scope)
        if os.path.isdir(archived) and not os.path.islink(archived):
            destination = base / name
        else:
            destination = base / (name + ".md")
        if destination.exists() or os.path.islink(str(destination)):
            raise ManageError(
                "SKILL_RESTORE_CONFLICT", f"{destination} already exists"
            )
        storage.private_dir(str(base))
        with target_lock(archived):
            def mutate(data):
                current = data["skills"].setdefault(name, _new_entry(name, scope, now_epoch()))
                current["status"] = "active"
                current["path"] = str(destination / "SKILL.md") if destination.is_dir() else str(destination)
                current["archived_at"] = None
                current["archived_path"] = None
                current["archived_reason"] = None
                current["duplicate_of"] = None
                current["present"] = True
                return current
            store.update(mutate)
            try:
                os.replace(archived, str(destination))
            except OSError as e:
                def rollback(data):
                    current = data["skills"].get(name)
                    if current is not None:
                        current["status"] = "archived"
                        current["path"] = entry.get("path")
                        current["archived_at"] = entry.get("archived_at")
                        current["archived_path"] = str(archived)
                        current["archived_reason"] = entry.get("archived_reason")
                        current["duplicate_of"] = entry.get("duplicate_of")
                        current["present"] = False
                store.update(rollback)
                raise ManageError(
                    "SKILL_RESTORE", f"cannot move {archived} to {destination}: {e}"
                ) from None
        return {"scope": scope, "name": name, "action": "restore", "path": str(destination)}

    def _cross_scope_duplicates(self, scope, dry_run=False):
        """A project copy shadows the global one. Archive the global copy only
        when both are managed and complete-content identical; a semantic
        overlap stays a status candidate."""
        try:
            if scope == "project":
                project_state = self._state("project").read()["skills"]
                global_state = self._state("global").read()["skills"]
            else:
                global_state = self._state("global").read()["skills"]
                project_state = self._state("project").read()["skills"]
        except ManageError:
            return []
        project_rows = {row["name"]: row for row in self._scan_scope("project")}
        global_rows = {row["name"]: row for row in self._scan_scope("global")}
        results = []
        for name, project in project_state.items():
            if project.get("status") != "active" or not project.get("managed"):
                continue
            if name not in project_rows:
                continue
            global_entry = global_state.get(name)
            if not global_entry or global_entry.get("status") != "active":
                continue
            if not global_entry.get("managed") or global_entry.get("pinned") or global_entry.get("locked"):
                continue
            if name not in global_rows or self._skill_source_path("global", name) is None:
                continue
            fingerprint = project_rows[name].get("fingerprint")
            if not fingerprint or fingerprint != global_rows[name].get("fingerprint"):
                continue
            results.append(self._archive_skill(
                "global", name, "duplicate", duplicate_of=name, dry_run=dry_run
            ))
        return results

    def _overlap_candidates(self, scope):
        state = self._state(scope).read()
        rows = self._scan_scope(scope)
        tokens = {}
        for row in rows:
            entry = state["skills"].get(row["name"]) or {}
            text = (entry.get("description") or row["description"] or "").lower()
            words = {word for word in re.findall(r"[a-z0-9]{3,}", text)}
            tokens[row["name"]] = words
        candidates = []
        names = sorted(tokens)
        for index, left in enumerate(names):
            for right in names[index + 1:]:
                a, b = tokens[left], tokens[right]
                if not a or not b:
                    continue
                overlap = len(a & b) / float(len(a | b))
                if overlap >= 0.35:
                    candidates.append({
                        "a": left,
                        "b": right,
                        "overlap": round(overlap, 3),
                    })
        return candidates

    def curator_install(self, scope, spec):
        """Symlink one collection skill into the namespace and register its
        provenance: the prompt only ever carries what was deliberately
        picked; the repos/ store itself stays unscanned."""
        root = self._root(scope)
        base = managed_base(root, scope)
        repo, _, skill = (spec or "").strip().partition("/")
        if not repo or not skill or ".." in repo or ".." in skill or repo.startswith("/") or skill.startswith("/"):
            raise ManageError("SKILL_INSTALL", f"install takes <collection>/<skill>, got {spec!r}")
        try:
            validate_name(skill)
        except ManageError as error:
            raise ManageError("SKILL_INSTALL", str(error)) from None
        repos_dir = base / "repos"
        for candidate in (repos_dir / repo / skill, repos_dir / repo / "skills" / skill):
            if (candidate / "SKILL.md").is_file():
                source = candidate
                break
        else:
            raise ManageError("SKILL_NOT_FOUND", f"no collection skill {spec!r} under {repos_dir}")
        target = base / skill
        if not (target.is_symlink() and os.path.realpath(target) == os.path.realpath(source)):
            if target.exists() or target.is_symlink():
                raise ManageError("SKILL_EXISTS", f"{skill!r} already exists in {base}")
            os.symlink(os.path.relpath(source, base), target)
        defn = parse_skill_md(target / "SKILL.md", skill)
        registry = load_registry(root, scope)
        registry[skill] = {"origin": "collection:" + repo, "source": str(source), "since": now_epoch()}
        try:
            save_registry(root, scope, registry)
        except OSError as error:
            warn(f"cannot record {skill!r} provenance: {error}")
        return {
            "installed": skill,
            "name": defn["name"] if defn else skill,
            "origin": "collection:" + repo,
            "path": str(target),
            "source": str(source),
        }

    def curator_uninstall(self, scope, name):
        """Remove an installed collection symlink (never a real directory:
        skills you own go through /curator archive) and its registry entry;
        usage history in state.json is kept."""
        root = self._root(scope)
        base = managed_base(root, scope)
        validate_name(name)
        target = base / name
        if not target.is_symlink():
            raise ManageError(
                "SKILL_UNINSTALL", f"{name!r} is not an installed collection skill; /curator archive owns real skills"
            )
        target.unlink()
        registry = load_registry(root, scope)
        registry.pop(name, None)
        try:
            save_registry(root, scope, registry)
        except OSError as error:
            warn(f"cannot record {name!r} uninstall: {error}")
        return {"uninstalled": name, "path": str(target)}

    def curator_status(self, scope=None, name=None):
        scopes = [scope] if scope in ("project", "global") else ["project", "global"]
        result = []
        found = False
        for item in scopes:
            try:
                state = self._state(item).read()
            except ManageError as e:
                result.append({"scope": item, "error": str(e)})
                continue
            rows = {row["name"]: row for row in self._scan_scope(item)}
            entries = state["skills"]
            registry = load_registry(self._root(item), item)
            try:
                overlaps_for_scope = self._overlap_candidates(item)
            except ManageError:
                overlaps_for_scope = []
            for skill_name in sorted(set(rows) | set(entries)):
                if name and skill_name != name:
                    continue
                entry = entries.get(skill_name)
                if entry is None:
                    entry = _new_entry(skill_name, item, now_epoch())
                    entry.update({
                        "description": rows[skill_name]["description"],
                        "path": rows[skill_name]["path"],
                        "hash": rows[skill_name]["sha256"],
                        "fingerprint": rows[skill_name]["fingerprint"],
                    })
                detail = self._detail_row(item, entry, now_epoch())
                detail["present"] = skill_name in rows
                detail["origin"] = registry.get(skill_name, {}).get("origin") or (
                    "collection"
                    if os.path.islink(os.path.dirname(str(entry.get("path") or "")))
                    else "user"
                )
                detail["overlap_candidates"] = [
                    candidate["a"] if candidate["b"] == skill_name else candidate["b"]
                    for candidate in overlaps_for_scope
                    if skill_name in (candidate["a"], candidate["b"])
                ]
                result.append(detail)
                found = True
        if name and not found:
            raise ManageError("SKILL_NOT_FOUND", f"no skill named {name!r}")
        overlaps = []
        for item in scopes:
            try:
                overlaps.extend(self._overlap_candidates(item))
            except ManageError:
                continue
        return {"skills": result, "overlaps": overlaps}

    def start_curator(self):
        with self._curator_thread_lock:
            if self._curator_thread and self._curator_thread.is_alive():
                return
            self._curator_stop.clear()
            self._curator_thread = threading.Thread(
                target=self._curator_loop, name="skills-curator", daemon=True
            )
            self._curator_thread.start()

    def stop_curator(self):
        self._curator_stop.set()
        with self._curator_thread_lock:
            thread = self._curator_thread
        if thread and thread is not threading.current_thread():
            thread.join(timeout=1.0)

    def _curator_due(self, scope):
        try:
            data = self._state(scope).read()
        except ManageError:
            return True
        last = data.get("last_curator")
        try:
            return not last or (now_epoch() - float(last)) >= CURATOR_INTERVAL
        except (TypeError, ValueError):
            return True

    def _curator_loop(self):
        while not self._curator_stop.is_set():
            self.curator_tick(background=True)
            self._curator_stop.wait(3600)

    def schedule_curator(self):
        if not self._curator_busy.acquire(blocking=False):
            return
        def run():
            try:
                self.curator_tick(background=True)
            finally:
                self._curator_busy.release()
        threading.Thread(target=run, name="skills-curator-check", daemon=True).start()

    def curator_tick(self, background=False):
        for scope in ("global", "project"):
            if self._curator_stop.is_set():
                return
            try:
                root = self._root(scope)
            except ManageError:
                continue
            if scope == "project" and not (Path(root) / ".yak").is_dir():
                continue
            if not self._curator_due(scope):
                continue
            try:
                self.curator_run(scope)
            except ManageError as e:
                warn(f"curator {scope}: {e}")
            except Exception as e:  # a background pass must not kill the session
                warn(f"curator {scope}: {type(e).__name__}: {e}")


def parse_curator_args(args):
    tokens = (args or "").split()
    if not tokens:
        return "help", None, None, False
    action = tokens[0].lower()
    rest = tokens[1:]
    dry_run = False
    filtered = []
    for token in rest:
        if token in ("--dry-run", "-n"):
            dry_run = True
        else:
            filtered.append(token)
    scope = None
    name = None
    if filtered and filtered[0] in ("project", "global"):
        scope = filtered.pop(0)
    if filtered:
        name = filtered[0]
    return action, scope, name, dry_run


def curator_command(skills, args):
    action, scope, name, dry_run = parse_curator_args(args)
    if action in ("help", "-h", "--help"):
        return CURATOR_HELP
    if action == "status":
        return json.dumps(skills.curator_status(scope, name), ensure_ascii=False, indent=2)
    if action == "run":
        targets = [scope] if scope else ["project", "global"]
        results = []
        for target in targets:
            try:
                results.append(skills.curator_run(target, dry_run=dry_run))
            except ManageError as e:
                results.append({"scope": target, "error": str(e)})
        return json.dumps(results if len(results) > 1 else results[0], ensure_ascii=False, indent=2)
    if action in ("pin", "unpin", "lock", "unlock"):
        if not name:
            return CURATOR_HELP
        field = "pinned" if action in ("pin", "unpin") else "locked"
        value = action in ("pin", "lock")
        try:
            skills.curator_set(scope or "project", name, field, value)
        except ManageError as e:
            return f"{e.code}: {e}"
        return f"{action}ned {name} in {scope or 'project'}"
    if action in ("archive", "restore"):
        if not name:
            return CURATOR_HELP
        try:
            result = (
                skills.curator_archive(scope or "project", name)
                if action == "archive"
                else skills.curator_restore(scope or "project", name)
            )
        except ManageError as e:
            return f"{e.code}: {e}"
        return json.dumps(result, ensure_ascii=False, indent=2)
    if action == "install":
        if not name:
            return CURATOR_HELP
        try:
            result = skills.curator_install(scope or "global", name)
        except ManageError as e:
            return f"{e.code}: {e}"
        return json.dumps(result, ensure_ascii=False, indent=2)
    if action == "uninstall":
        if not name:
            return CURATOR_HELP
        try:
            result = skills.curator_uninstall(scope or "global", name)
        except ManageError as e:
            return f"{e.code}: {e}"
        return json.dumps(result, ensure_ascii=False, indent=2)
    return CURATOR_HELP


def handle_manage(skills, args):
    action = args.get("action")
    if action not in MANAGE_ACTIONS:
        raise ManageError(
            "SKILL_ACTION_INVALID",
            f"action must be one of {', '.join(MANAGE_ACTIONS)}",
        )
    scope = args.get("scope") or "project"
    file_path = args.get("file_path")
    if action == "list":
        return skills.manage_list(scope)
    name = args.get("name")
    if action == "view":
        return skills.manage_view(scope, name, file_path)
    return skills.manage_write(
        scope, name, args.get("content"), args.get("expected_hash"), file_path
    )


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main():
    skills = None
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        kind, mid = msg.get("type"), msg.get("id")
        if kind == "initialize":
            params = msg.get("params") or {}
            skills = Skills(params.get("user_dir") or os.path.expanduser("~/.yak"),
                            Path(params.get("cwd") or os.getcwd()))
            skills.start_curator()
            section = system_section(skills.skills)
            reply({"id": mid, "result": {
                "tools": [SKILL_MANAGE_TOOL],
                "commands": list(skills.by_command) + ["curator"],
                "events": ["agent_start", "agent_end", "tool_call", "tool_result"],
                "skills": skills.skills,
                **({"system": section} if section else {}),
            }})
        elif kind == "call_tool":
            if skills is None:
                reply({"id": mid, "error": "not initialized"})
                continue
            if msg.get("name") != "skill_manage":
                reply({"id": mid, "error": f"unknown tool {msg.get('name')}"})
                continue
            skills.set_context(msg.get("context"))
            args = msg.get("args") or {}
            try:
                result = handle_manage(skills, args)
            except ManageError as e:
                reply({"id": mid, "error": f"{e.code}: {e}"})
                continue
            except Exception as e:
                reply({"id": mid, "error": f"SKILL_ERROR: {type(e).__name__}: {e}"})
                continue
            if args.get("action") == "view":
                reply({"id": mid, "result": (
                    f"scope: {result['scope']}\n"
                    f"name: {result['name']}\n"
                    f"path: {result['path']}\n"
                    f"sha256: {result['sha256']}\n"
                    f"bytes: {result['bytes']}\n"
                    f"---\n{result['content']}"
                )})
            else:
                reply({"id": mid, "result": json.dumps(result, ensure_ascii=False)})
        elif kind == "run_command":
            if skills is None:
                reply({"id": mid, "error": "not initialized"})
                continue
            skills.set_context(msg.get("context"))
            name = msg.get("name") or ""
            if name == "curator":
                try:
                    result = curator_command(skills, msg.get("args") or "")
                except ManageError as e:
                    result = f"{e.code}: {e}"
                except Exception as e:
                    result = f"CURATOR_ERROR: {type(e).__name__}: {e}"
                reply({"id": mid, "result": result})
                continue
            defn = skills.by_command.get(name)
            if defn is None:
                bare = name[6:] if name.startswith("skill:") else name
                reply({"id": mid, "error": f"unknown skill '{bare}' (see /help)"})
            else:
                result, err = skill_task(defn)
                if err:
                    reply({"id": mid, "error": err})
                else:
                    skills.record_command_usage(defn)
                    reply({"id": mid, "result": result})
        elif kind == "event":
            if skills is None:
                reply({"id": mid, "result": None})
                continue
            try:
                result = skills.handle_event(
                    msg.get("name"), msg.get("params") or {}, msg.get("context") or {}
                )
            except Exception as e:
                warn(f"event {msg.get('name')}: {type(e).__name__}: {e}")
                result = (
                    {"decision": "deny", "reason": f"skills state unreadable: {e}"}
                    if msg.get("name") == "tool_call" else None
                )
            reply({"id": mid, "result": result})
        elif kind == "shutdown":
            if skills is not None:
                skills.stop_curator()
            return


if __name__ == "__main__":
    main()
