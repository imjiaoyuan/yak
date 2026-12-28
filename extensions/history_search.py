#!/usr/bin/env python3
"""history_search — bounded read-only search over the REPL input history.

The line editor keeps every submitted input in `<user_dir>/history.jsonl`
(one JSON object per line: `ts`, `text`); ↑/↓ walks only its in-memory
tail. This tool gives the model (or `/history` users) the whole file:
case-insensitive AND-substring terms over input text and timestamps,
newest first, paginated. Multiline submissions stay one searchable entry.

Read-only: the file is never written, trimmed or reordered; malformed or
torn lines are skipped and counted, never guessed. No session thread is
touched — use `session_search` for conversation transcripts.

Install next to its `.yak.json` sidecar, chmod +x, `/reload`.
"""
import json
import os
import sys

ENTRY_CAP = 2000
DEFAULT_LIMIT = 20
MAX_LIMIT = 50

TOOLS = [
    {
        "name": "history_search",
        "description": (
            "Search the user's past REPL inputs (the persisted line-editing "
            "history, not conversation transcripts). Case-insensitive "
            "words, all required, matched against input text and "
            "timestamps; empty query lists recent inputs. Newest first, "
            "paginated. Read-only."
        ),
        "tier": "read",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": (
                        "whitespace-separated words, all required "
                        "(e.g. a command fragment or a YYYY-MM-DD stamp); "
                        "empty lists the newest entries"
                    ),
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 50,
                    "description": "page size, default 20",
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "zero-based page offset over matches",
                },
            },
            "additionalProperties": False,
        },
    }
]


class ToolError(Exception):
    """Typed failure reply: the host renders it as a tool error, not output."""


def load_entries(path):
    """(entries, malformed) oldest first; `None` when the file is absent."""
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            lines = f.read().splitlines()
    except OSError:
        return None, 0
    entries, malformed = [], 0
    for raw in lines:
        if not raw.strip():
            continue
        try:
            entry = json.loads(raw)
        except ValueError:
            malformed += 1
            continue
        if isinstance(entry, dict) and isinstance(entry.get("text"), str):
            entries.append((entry.get("ts") or "", entry["text"]))
        else:
            malformed += 1
    return entries, malformed


def row(age, ts, text):
    cells = ["#%d" % age, ts or "-", text.replace("\n", " ⏎ ")]
    out = " | ".join(cells)
    if len(out) > ENTRY_CAP:
        out = out[:ENTRY_CAP] + " …[+%d chars]" % (len(out) - ENTRY_CAP)
    return out


def handle(args, user_dir):
    if not isinstance(args, dict):
        raise ToolError("arguments must be an object")
    unknown = args.keys() - {"query", "limit", "offset"}
    if unknown:
        raise ToolError("unknown argument(s): %s" % ", ".join(sorted(unknown)))
    query = args.get("query", "")
    if not isinstance(query, str):
        raise ToolError("query must be a string")
    limit = args.get("limit", DEFAULT_LIMIT)
    offset = args.get("offset", 0)
    if isinstance(limit, bool) or not isinstance(limit, int) or not 1 <= limit <= MAX_LIMIT:
        raise ToolError("limit must be an integer from 1 to %d" % MAX_LIMIT)
    if isinstance(offset, bool) or not isinstance(offset, int) or offset < 0:
        raise ToolError("offset must be a non-negative integer")
    path = os.path.join(user_dir, "history.jsonl")
    entries, malformed = load_entries(path)
    if entries is None:
        return "no REPL history recorded yet at %s (nothing has been submitted)" % path
    terms = query.lower().split()
    matches = [
        (index + 1, ts, text)
        for index, (ts, text) in enumerate(reversed(entries))
        if not terms or all(
            term in ("%s %s" % (ts, text)).lower() for term in terms
        )
    ]
    note = ", %d malformed line(s) skipped" % malformed if malformed else ""
    head = "history.jsonl: %d entries, %d match(es)%s; newest first" % (
        len(entries), len(matches), note
    )
    if offset >= len(matches):
        return head + "\noffset %d is past the %d matches; start again at 0" % (
            offset, len(matches)
        )
    window = matches[offset:offset + limit]
    out = head + "\n" + "\n".join(row(*entry) for entry in window)
    if offset + limit < len(matches):
        out += "\n[matches %d-%d of %d; next_offset: %d]" % (
            offset + 1, offset + len(window), len(matches), offset + limit
        )
    return out


def main():
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    user_dir = None
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        kind = msg.get("type")
        if kind == "shutdown":
            return
        if kind == "initialize":
            params = msg.get("params") or {}
            user_dir = params.get("user_dir") or os.path.join(
                os.path.expanduser("~"), ".yak"
            )
            print(
                json.dumps({"id": msg.get("id"), "result": {"tools": TOOLS}}),
                flush=True,
            )
        elif kind == "call_tool":
            if msg.get("name") != "history_search":
                print(json.dumps(
                    {"id": msg.get("id"), "error": "unknown tool"}), flush=True)
                continue
            try:
                out = handle(msg.get("args") or {}, user_dir)
            except ToolError as e:
                print(json.dumps({"id": msg.get("id"), "error": str(e)}), flush=True)
            except Exception as e:
                print(json.dumps(
                    {"id": msg.get("id"), "error": "history_search failed: %s" % e}),
                    flush=True)
            else:
                print(json.dumps({"id": msg.get("id"), "result": out}), flush=True)


if __name__ == "__main__":
    main()
