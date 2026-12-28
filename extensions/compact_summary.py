#!/usr/bin/env python3
# Structured compaction support: when a compaction is due, this resident
# answers the `compact` seam. Its sidecar declares `"model": true`, so it
# can take over the whole fold: the host includes `dropped_prefix` (the
# same bounded serialization the built-in summarizer would see), and this
# plugin sends one `model_request` round with its own summary format. The
# summary prompt/format policy therefore lives here, editable, not in the
# core binary.
#
# Fallback ladder, all fail-open:
#   1. model round succeeds        -> `{"decision": "compact", "summary": ..}`
#      (the built-in summarizer call is skipped entirely)
#   2. no usable prefix, model
#      error/timeout/empty text    -> `preserved` digest only; the built-in
#      summarizer still runs
#   3. plugin dead or silent       -> host ignores the reply; built-in runs
#
# The digest (which tools ran, first line of each dropped result) rides
# every reply as a `preserved` block: the host appends it to whichever
# summary wins. The model round's real deadline is the host's 125s compact
# hook budget; the inner wait ends when the correlated reply arrives.
#
# Install into ~/.yak/extensions/ (plus this sidecar), /reload.
import json
from collections import deque
import sys

DIGEST_CHARS = 120
MAX_ENTRIES = 40

SYSTEM = (
    "You are a compaction summarizer. You write the context checkpoint another "
    "instance of the same assistant will continue from. Be concrete: preserve "
    "exact file paths, function names, commands, error messages and numbers."
)

FORMAT = """Summarize the conversation above. Use EXACTLY these sections:

## Task
What the user asked for, and any constraints stated along the way.

## Progress
Completed work, one bullet each, concrete (file written, command run, result).

## In Progress
What was mid-flight when this summary was taken, and the exact next step.

## Decisions & Context
Choices made and why; environment facts; data, examples or references needed
to continue. Write "(none)" under an empty section. Keep it tight."""

USAGE_NOTE = (
    "This summary replaces the dropped conversation prefix; anything not "
    "recorded here is unavailable after compaction."
)


def digest(content):
    """The result's first line, cut with an explicit ellipsis."""
    for line in (content or "").splitlines():
        line = line.strip()
        if line:
            return line[:DIGEST_CHARS] + ("…" if len(line) > DIGEST_CHARS else "")
    return "(empty)"


def preserved_blocks(params):
    dropped = params.get("dropped_tool_results") or []
    if not dropped:
        return []
    lines = []
    counts = {}
    for entry in dropped[:MAX_ENTRIES]:
        tool = entry.get("tool") or "unknown"
        counts[tool] = counts.get(tool, 0) + 1
        lines.append(f"- {tool}: {digest(entry.get('content'))}")
    if len(dropped) > MAX_ENTRIES:
        lines.append(f"- … and {len(dropped) - MAX_ENTRIES} more dropped results")
    counts_line = ", ".join(f"{tool}×{n}" for tool, n in sorted(counts.items()))
    header = (
        f"Tool activity from the compacted prefix ({counts_line}); "
        "first line of each dropped result:"
    )
    return [
        {
            "label": "dropped tool activity (digest)",
            "content": f"{header}\n" + "\n".join(lines),
        }
    ]


def summarizer_prompt(prefix, instructions):
    parts = [prefix.strip(), FORMAT, USAGE_NOTE]
    if instructions:
        parts.append(f"Additional focus from the user: {instructions.strip()}")
    return "\n\n".join(part for part in parts if part)


def handle(msg, ask=None):
    """One compact event -> reply result. `ask(system, prompt)` runs one
    model round (the loop wires a real model_request; tests inject a fake).
    Returns None for any other frame."""
    if msg.get("type") != "event" or msg.get("name") != "compact":
        return None
    params = msg.get("params") or {}
    blocks = preserved_blocks(params)
    prefix = params.get("dropped_prefix") or ""
    if prefix.strip() and ask is not None:
        try:
            summary = (ask(SYSTEM, summarizer_prompt(prefix, params.get("instructions"))) or "").strip()
        except Exception:
            summary = ""
        if summary:
            return {"decision": "compact", "summary": summary, "preserved": blocks}
    return {"preserved": blocks} if blocks else {}


def main():
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    ask_counter = 0

    def write_line(text):
        sys.stdout.write(text + "\n")
        sys.stdout.flush()

    lines = iter(sys.stdin)
    held = deque()  # frames read while waiting on a model round: the main loop owns them

    def next_raw():
        while True:
            line = next(lines, None)
            if line is None:
                return None
            try:
                return json.loads(line)
            except json.JSONDecodeError:
                continue

    def read_frame():
        if held:
            return held.popleft()
        return next_raw()

    for msg in iter(read_frame, None):
        kind, mid = msg.get("type"), msg.get("id")
        if kind == "shutdown":
            return
        if kind == "initialize":
            print(json.dumps({"id": mid, "result": {"events": ["compact"]}}), flush=True)
            continue
        if kind != "event" or msg.get("name") != "compact":
            continue

        def ask(system, prompt):
            nonlocal ask_counter
            ask_counter += 1
            mine = f"compact-summary-{ask_counter}"
            write_line(json.dumps({
                "id": mine,
                "type": "model_request",
                "v": 1,
                "params": {"system": system, "prompt": prompt},
            }))
            while True:
                # only fresh lines: foreign frames are held for the main
                # loop, never re-entered into this wait
                reply = next_raw()
                if reply is None:
                    raise RuntimeError("host closed the connection mid-fold")
                if reply.get("id") != mine:
                    held.append(reply)
                    continue
                if reply.get("error"):
                    raise RuntimeError(str(reply["error"]))
                return (reply.get("result") or {}).get("text") or ""

        try:
            result = handle(msg, ask)
        except Exception as e:
            sys.stderr.write(f"compact_summary: {e}\n")
            result = handle(msg)
        print(json.dumps({"id": mid, "result": result}), flush=True)


if __name__ == "__main__":
    main()
