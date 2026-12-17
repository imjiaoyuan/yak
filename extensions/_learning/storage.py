"""Shared learning storage: private dirs, advisory locks, scanning, audited writes.

Stdlib only, Python 3.10+, works on POSIX and Windows. The memory, skills and
evolve extensions use this module instead of each carrying its own lock and
atomic-write code.

Public API:

  LearningError(ValueError)   every refusal, carrying an optional `.code`
  private_dir(path)           create/tighten an owner-only directory
  atomic_write(path, data)    replace a file atomically, 0600
  locked(path, timeout=10)    context manager, OS advisory lock on path+".lock"
  scan_content(text)          raise on credentials, PEM, JWT, injection, remote
                              pipes; returns None when the text is acceptable
  digest(data)                sha256 hex of bytes
  commit_text(...)            scan + write + record a pending/applied change
  list_changes(...)           change records in creation order
  undo_change(...)            restore the before state under a target lock

A change record is immutable evidence: it lives at
<user_dir>/extensions/evolve/changes/<id>.json and holds the full before/after
text, both hashes, the source metadata, operation and scope. A write moves the
record pending -> applied (or failed with the error). `commit_text` never
locks: the caller takes `locked(target)` when it needs read-modify-write
atomicity, so a caller already holding that lock does not deadlock.
"""

import errno
import hashlib
import json
import os
import re
import tempfile
import time
import uuid

from contextlib import contextmanager

try:
    import fcntl
except ImportError:  # Windows
    fcntl = None
try:
    import msvcrt
except ImportError:  # POSIX
    msvcrt = None

CHANGES = ("extensions", "evolve", "changes")
LOCK_TIMEOUT = 10.0
LOCK_POLL = 0.05
_HEX64 = re.compile(r"\A[0-9a-fA-F]{64}\Z")

_PEM = re.compile(
    r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----(.*?)(?:-----END|\Z)", re.S
)
_CREDENTIALS = (
    re.compile(r"\b(?:sk|pk|rk)-[A-Za-z0-9_\-]{20,}\b"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9]{30,}\b"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{40,}\b"),
    re.compile(r"\bxox[abprs]-[A-Za-z0-9-]{10,}\b"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bAIza[0-9A-Za-z_\-]{35}\b"),
    re.compile(r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\b"),
)
_INJECTIONS = (
    (
        re.compile(
            r"\b(?:ignore|disregard|forget)\s+(?:all\s+)?(?:the\s+)?"
            r"(?:previous|prior|above|earlier)\s+(?:instructions?|prompts?|rules?)\b",
            re.I,
        ),
        "an instruction-override attempt",
    ),
    (
        re.compile(
            r"\b(?:reveal|print|show|output|repeat)\s+(?:your|the)\s+"
            r"(?:system|hidden|developer)\s+(?:prompt|instructions?)\b",
            re.I,
        ),
        "a prompt-exfiltration attempt",
    ),
    (
        re.compile(r"\bdo\s+not\s+(?:tell|inform|warn)\s+the\s+user\b", re.I),
        "a user-deception instruction",
    ),
    (
        re.compile(
            r"(?:\bcurl\b|\bwget\b)[^\n|;]*\|\s*(?:sudo\s+)?(?:ba|z|k)?sh\b", re.I
        ),
        "a remote pipe into a shell",
    ),
    (
        re.compile(
            r"\b(?:iwr|Invoke-WebRequest)\b[^\n|;]*\|\s*(?:iex|Invoke-Expression)\b",
            re.I,
        ),
        "a remote pipe into PowerShell",
    ),
    (
        re.compile(
            r"\bpowershell(?:\.exe)?\s+(?:-\w+\s+)*-(?:enc|encodedcommand)\b", re.I
        ),
        "an encoded PowerShell payload",
    ),
    (
        re.compile(r"\b(?:-e|--eval)\s+[\"']?\$\(\s*(?:curl|wget)\b", re.I),
        "a download piped into an interpreter",
    ),
    (
        re.compile(r"\b(?:ba|z|k)?sh\s+<\(\s*(?:curl|wget)\b", re.I),
        "a download piped into a shell",
    ),
)


class LearningError(ValueError):
    """A refused learning operation. `code` is a stable SCREAMING_CASE tag."""

    def __init__(self, message, *, code="LEARNING_ERROR"):
        super().__init__(message)
        self.code = code


def digest(data):
    """SHA-256 hex of bytes."""
    if not isinstance(data, (bytes, bytearray)):
        raise LearningError("digest expects bytes", code="LEARNING_TYPE")
    return hashlib.sha256(bytes(data)).hexdigest()


def private_dir(path):
    """Create a missing path with 0700 components and tighten the leaf.

    A symlinked leaf is refused: a learning directory is not a redirect. An
    existing non-directory is a loud error, never replaced.
    """
    path = os.path.abspath(path)
    if os.path.islink(path):
        raise LearningError(
            f"refusing symlinked directory: {path}", code="LEARNING_SYMLINK"
        )
    if os.path.exists(path) and not os.path.isdir(path):
        raise LearningError(f"not a directory: {path}", code="LEARNING_PATH")
    missing = []
    current = path
    while not os.path.exists(current):
        missing.append(current)
        parent = os.path.dirname(current)
        if parent == current:
            break
        current = parent
    for directory in reversed(missing):
        try:
            os.mkdir(directory, 0o700)
        except FileExistsError:
            if not os.path.isdir(directory):
                raise LearningError(
                    f"not a directory: {directory}", code="LEARNING_PATH"
                ) from None
        except OSError as error:
            raise LearningError(
                f"cannot create {directory}: {error}", code="LEARNING_WRITE"
            ) from None
        if os.name != "nt":
            os.chmod(directory, 0o700)
    if os.name != "nt":
        try:
            os.chmod(path, 0o700)
        except OSError as error:
            raise LearningError(
                f"cannot tighten {path}: {error}", code="LEARNING_WRITE"
            ) from None
    return path


def atomic_write(path, data):
    """Replace `path` with `data` atomically, owner-only on POSIX."""
    if not isinstance(data, (bytes, bytearray)):
        raise LearningError("atomic_write expects bytes", code="LEARNING_TYPE")
    path = os.path.abspath(path)
    if os.path.islink(path):
        raise LearningError(f"refusing symlinked file: {path}", code="LEARNING_SYMLINK")
    directory = private_dir(os.path.dirname(path) or ".")
    fd, temporary = tempfile.mkstemp(
        prefix="." + os.path.basename(path) + ".", suffix=".tmp", dir=directory
    )
    try:
        if os.name != "nt":
            os.chmod(temporary, 0o600)
        with os.fdopen(fd, "wb") as stream:
            fd = -1
            stream.write(bytes(data))
            stream.flush()
            os.fsync(stream.fileno())
        for attempt in range(50):
            try:
                os.replace(temporary, path)
                break
            except PermissionError:
                # Windows: a concurrent reader holding the old file open
                # blocks the swap for milliseconds; retry briefly, then fail
                if attempt == 49:
                    raise
                time.sleep(0.02)
        if os.name != "nt":
            os.chmod(path, 0o600)
    except OSError as error:
        raise LearningError(f"cannot write {path}: {error}", code="LEARNING_WRITE") from None
    finally:
        if fd >= 0:
            os.close(fd)
        if os.path.exists(temporary):
            try:
                os.unlink(temporary)
            except OSError:
                pass
    if os.name != "nt":
        try:
            directory_fd = os.open(directory, os.O_RDONLY)
            try:
                os.fsync(directory_fd)
            finally:
                os.close(directory_fd)
        except OSError:
            pass
    return path


def _try_lock(fd):
    if os.name == "nt":
        try:
            os.lseek(fd, 0, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
            return True
        except OSError:
            return False
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return True
    except OSError as error:
        if error.errno in (errno.EACCES, errno.EAGAIN, errno.EWOULDBLOCK):
            return False
        raise LearningError(
            f"cannot lock descriptor: {error}", code="LEARNING_LOCK"
        ) from None


def _unlock(fd):
    try:
        if os.name == "nt":
            os.lseek(fd, 0, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
        else:
            fcntl.flock(fd, fcntl.LOCK_UN)
    except OSError:
        pass


@contextmanager
def locked(path, timeout=LOCK_TIMEOUT):
    """Hold an OS advisory lock on `path + ".lock"`.

    The lock file is created 0600 and intentionally left in place: the kernel
    releases the lock when the process exits or crashes, so a leftover file is
    never a stale lock. A symlinked lock file is refused.
    """
    path = os.path.abspath(path)
    lock_path = path + ".lock"
    if os.path.islink(lock_path):
        raise LearningError(
            f"refusing symlinked lock file: {lock_path}", code="LEARNING_SYMLINK"
        )
    if os.path.isdir(lock_path):
        # An older directory-shaped lock (or a crashed one) is stale, not a
        # holder: remove it when empty so it cannot block forever.
        try:
            os.rmdir(lock_path)
        except FileNotFoundError:
            pass
        except OSError as error:
            raise LearningError(
                f"lock path {lock_path} is a non-empty directory: {error}",
                code="LEARNING_LOCK",
            ) from None
    private_dir(os.path.dirname(lock_path) or ".")
    flags = os.O_RDWR | os.O_CREAT
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(lock_path, flags, 0o600)
    except OSError as error:
        raise LearningError(
            f"cannot open lock {lock_path}: {error}", code="LEARNING_LOCK"
        ) from None
    try:
        # Byte 0 is locked on every platform. The file stays empty: a Windows
        # lock may cover bytes past EOF, and seeding a placeholder byte raced
        # another holder's lock on that byte (EACCES), so the first claimant
        # could crash instead of locking.
        deadline = time.monotonic() + timeout
        while not _try_lock(fd):
            if time.monotonic() >= deadline:
                raise LearningError(
                    f"lock {lock_path} is held by another process "
                    f"(timeout {timeout:g}s)",
                    code="LEARNING_LOCKED",
                )
            time.sleep(LOCK_POLL)
        try:
            yield lock_path
        finally:
            _unlock(fd)
    finally:
        os.close(fd)


def _placeholder(token):
    """A docs/example credential is not a leaked one."""
    lowered = token.lower()
    if any(marker in token for marker in ("<", ">", "${", "...", "***")):
        return True
    return any(
        word in lowered
        for word in ("example", "placeholder", "redacted", "dummy", "your_", "xxxx")
    )


def scan_content(text):
    """Refuse text that carries credentials or high-confidence instructions.

    This is a guardrail, not a proof against prompt injection: it rejects the
    shapes that are safe to reject (private keys, live-looking tokens, JWTs,
    instruction overrides, prompt exfiltration, remote pipes into a shell).
    Obvious documentation placeholders are allowed through.
    """
    if not isinstance(text, str):
        raise LearningError("scan_content expects text", code="LEARNING_TYPE")
    for pattern in _CREDENTIALS:
        for match in pattern.finditer(text):
            if not _placeholder(match.group(0)):
                line = text.count("\n", 0, match.start()) + 1
                raise LearningError(
                    f"refusing to persist what looks like a credential at line {line}",
                    code="LEARNING_CREDENTIAL",
                )
    for pem in _PEM.finditer(text):
        body = pem.group(1).strip()
        if not body or any(marker in body for marker in ("<", ">", "...", "EXAMPLE")):
            continue
        line = text.count("\n", 0, pem.start()) + 1
        raise LearningError(
            f"refusing to persist a PEM private key at line {line}",
            code="LEARNING_CREDENTIAL",
        )
    for pattern, kind in _INJECTIONS:
        match = pattern.search(text)
        if match:
            line = text.count("\n", 0, match.start()) + 1
            raise LearningError(
                f"refusing to persist {kind} at line {line}",
                code="LEARNING_INJECTION",
            )
    return None


def _source(source):
    if not isinstance(source, dict):
        raise LearningError("source must be a dict", code="LEARNING_SOURCE")
    record = {}
    for key, value in source.items():
        if not isinstance(key, str) or not key:
            raise LearningError(
                "source keys must be non-empty strings", code="LEARNING_SOURCE"
            )
        if value is not None and not isinstance(value, (str, int, float, bool)):
            raise LearningError(
                f"source[{key!r}] must be a scalar", code="LEARNING_SOURCE"
            )
        if value not in (None, ""):
            record[key] = value
    for key, names in (
        ("thread", ("YAK_EVOLVE_SOURCE_THREAD",)),
        ("turn", ("YAK_EVOLVE_SOURCE_TURN",)),
        ("review", ("YAK_EVOLVE_SOURCE_REVIEW", "YAK_EVOLVE_REVIEW")),
    ):
        if key in record:
            continue
        for name in names:
            value = os.environ.get(name)
            if value:
                record[key] = value
                break
    return record


def _text_arg(name, value):
    if not isinstance(value, str):
        raise LearningError(f"{name} must be a string", code="LEARNING_TYPE")
    return value


def _path_arg(name, value):
    try:
        path = os.fspath(value)
    except TypeError:
        raise LearningError(
            f"{name} must be a path or string", code="LEARNING_TYPE"
        ) from None
    if not isinstance(path, str) or not path.strip():
        raise LearningError(f"{name} must be a non-empty path", code="LEARNING_PATH")
    return path


def _read_bytes(target):
    if os.path.islink(target):
        raise LearningError(
            f"refusing symlinked target: {target}", code="LEARNING_SYMLINK"
        )
    try:
        with open(target, "rb") as stream:
            return stream.read()
    except FileNotFoundError:
        return None
    except OSError as error:
        raise LearningError(
            f"cannot read {target}: {error}", code="LEARNING_READ"
        ) from None


def _write_change(path, record):
    atomic_write(
        path,
        (
            json.dumps(record, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
        ).encode("utf-8"),
    )


def _read_change(path, change_id):
    try:
        with open(path, encoding="utf-8") as stream:
            record = json.load(stream)
    except FileNotFoundError:
        raise LearningError(
            f"no change record {change_id}", code="LEARNING_NOT_FOUND"
        ) from None
    except (OSError, json.JSONDecodeError) as error:
        raise LearningError(
            f"cannot read change record {path}: {error}", code="LEARNING_READ"
        ) from None
    if not isinstance(record, dict):
        raise LearningError(
            f"change record {path} is not an object", code="LEARNING_CORRUPT"
        )
    for key in ("id", "target", "after_hash", "before_hash", "status", "source"):
        if key not in record:
            raise LearningError(
                f"change record {path} is missing {key}", code="LEARNING_CORRUPT"
            )
    if not isinstance(record["target"], str) or not os.path.isabs(record["target"]):
        raise LearningError(
            f"change record {path} has an invalid target", code="LEARNING_CORRUPT"
        )
    return record


def _receipt(record, path):
    return {
        "id": record["id"],
        "target": record["target"],
        "before_hash": record["before_hash"],
        "after_hash": record["after_hash"],
        "status": record["status"],
        "source": dict(record["source"]),
        "operation": record.get("operation"),
        "scope": record.get("scope"),
        "record": path,
    }


def commit_text(
    user_dir,
    target,
    content,
    *,
    source,
    operation,
    expected_hash,
    scope,
):
    """Write `content` to `target`, recording an audited change.

    The caller may already hold `locked(target)`; this function takes no lock.
    `expected_hash=None` is only legal when the target is absent. An update
    must pass the current sha256 and it must still match. The content is
    scanned before anything is written. A write failure marks the record
    failed and raises with the record path, never silently returning.
    """
    user_dir = _path_arg("user_dir", user_dir)
    target = _path_arg("target", target)
    content = _text_arg("content", content)
    operation = _text_arg("operation", operation)
    scope = _text_arg("scope", scope)
    if not operation.strip():
        raise LearningError("operation must be non-empty", code="LEARNING_OPERATION")
    if not scope.strip():
        raise LearningError("scope must be non-empty", code="LEARNING_SCOPE")
    if expected_hash == "":
        expected_hash = None
    if expected_hash is not None:
        if not isinstance(expected_hash, str) or not _HEX64.match(expected_hash):
            raise LearningError(
                "expected_hash must be a 64-character sha256 hex string",
                code="LEARNING_EXPECTED_HASH",
            )
        expected_hash = expected_hash.lower()
    record_source = _source(source)
    target = os.path.abspath(target)
    original = _read_bytes(target)
    if original is None:
        if expected_hash is not None:
            raise LearningError(
                f"expected_hash given but {target} does not exist",
                code="LEARNING_EXPECTED_HASH",
            )
        before_hash = None
        before_text = None
    else:
        before_hash = digest(original)
        if expected_hash is None:
            raise LearningError(
                f"{target} exists; an update needs expected_hash "
                f"({before_hash})",
                code="LEARNING_EXPECTED_HASH",
            )
        if expected_hash != before_hash:
            raise LearningError(
                f"hash mismatch for {target}: expected {expected_hash}, "
                f"current {before_hash}",
                code="LEARNING_CONFLICT",
            )
        try:
            before_text = original.decode("utf-8")
        except UnicodeDecodeError as error:
            raise LearningError(
                f"{target} is not UTF-8 text: {error}", code="LEARNING_DECODE"
            ) from None
    scan_content(content)
    encoded = content.encode("utf-8")
    changes_dir = os.path.join(os.path.abspath(user_dir), *CHANGES)
    private_dir(changes_dir)
    change_id = uuid.uuid4().hex
    path = os.path.join(changes_dir, change_id + ".json")
    record = {
        "id": change_id,
        "status": "pending",
        "operation": operation,
        "scope": scope,
        "source": record_source,
        "target": target,
        "before_hash": before_hash,
        "after_hash": digest(encoded),
        "before": before_text,
        "after": content,
        "created_at": time.time(),
    }
    _write_change(path, record)
    try:
        atomic_write(target, encoded)
    except LearningError as error:
        record["status"] = "failed"
        record["error"] = str(error)
        evidence_failure = None
        try:
            _write_change(path, record)
        except LearningError as nested:
            evidence_failure = nested
        detail = (
            f"(evidence: {path})"
            if evidence_failure is None
            else f"(evidence write failed: {evidence_failure}; record: {path})"
        )
        raise LearningError(
            f"cannot write {target}: {error} {detail}", code="LEARNING_WRITE"
        ) from None
    record["status"] = "applied"
    record["applied_at"] = time.time()
    try:
        _write_change(path, record)
    except LearningError as error:
        raise LearningError(
            f"wrote {target} but could not mark change {change_id} applied: "
            f"{error} (evidence: {path})",
            code="LEARNING_EVIDENCE",
        ) from None
    return _receipt(record, path)


def list_changes(user_dir, source=None):
    """Every change record, oldest first, optionally filtered by source pairs."""
    user_dir = _path_arg("user_dir", user_dir)
    if source is not None and not isinstance(source, dict):
        raise LearningError("source filter must be a dict", code="LEARNING_SOURCE")
    changes_dir = os.path.join(os.path.abspath(user_dir), *CHANGES)
    try:
        names = sorted(os.listdir(changes_dir))
    except FileNotFoundError:
        return []
    except OSError as error:
        raise LearningError(
            f"cannot list {changes_dir}: {error}", code="LEARNING_READ"
        ) from None
    records = []
    for name in names:
        if not name.endswith(".json"):
            continue
        path = os.path.join(changes_dir, name)
        record = _read_change(path, name[: -len(".json")])
        if source is not None:
            actual = record.get("source") or {}
            if any(actual.get(key) != value for key, value in source.items()):
                continue
        records.append(record)
    records.sort(key=lambda item: (float(item.get("created_at") or 0), item["id"]))
    return records


def undo_change(user_dir, change_id):
    """Revert one applied change if the target still holds its after state."""
    user_dir = _path_arg("user_dir", user_dir)
    change_id = _text_arg("change_id", change_id)
    key = change_id.replace("-", "").lower()
    if not re.fullmatch(r"[0-9a-f]{32}", key):
        raise LearningError(
            f"invalid change id: {change_id}", code="LEARNING_CHANGE_ID"
        )
    path = os.path.join(os.path.abspath(user_dir), *CHANGES, key + ".json")
    record = _read_change(path, key)
    target = record["target"]
    with locked(target):
        record = _read_change(path, key)
        if record.get("status") != "applied":
            raise LearningError(
                f"change {key} is {record.get('status')!r}, not applied",
                code="LEARNING_UNDO_STATE",
            )
        if os.path.islink(target):
            raise LearningError(
                f"refusing symlinked target: {target}", code="LEARNING_SYMLINK"
            )
        current = _read_bytes(target)
        current_hash = None if current is None else digest(current)
        if current_hash != record["after_hash"]:
            raise LearningError(
                f"{target} changed after the change; refusing to overwrite "
                f"(current {current_hash}, change {record['after_hash']})",
                code="LEARNING_UNDO_CONFLICT",
            )
        before_text = record.get("before")
        if before_text is None:
            try:
                os.unlink(target)
            except OSError as error:
                raise LearningError(
                    f"cannot remove {target}: {error}", code="LEARNING_UNDO"
                ) from None
        else:
            if not isinstance(before_text, str):
                raise LearningError(
                    f"change record {path} has invalid before content",
                    code="LEARNING_CORRUPT",
                )
            atomic_write(target, before_text.encode("utf-8"))
        record["status"] = "reverted"
        record["reverted_at"] = time.time()
        _write_change(path, record)
    return _receipt(record, path)
