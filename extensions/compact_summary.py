#!/usr/bin/env python3
# Structured compaction support: when a compaction is due, this resident
# answers the `compact` seam. Its sidecar declares `"model": true`, so it
# can take over the whole fold: the host now includes `dropped_prefix`
# (the same bounded serialization the built-in summarizer would see), and
# this plugin sends one `model_request` round with its own summary format.
# The summary prompt/format policy therefore lives here, editable, not in
# the core binary.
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
# summary wins. A model round in flight is answered by a fallback reply
# after 110s so the host's 125s hook deadline never becomes the outcome.
#
# Install into ~/.yak/extensions/ (plus this sidecar), /reload.
import json
import sys
import threading

DIGEST_CHARS = 120
MAX_ENTRIES = 40
ASK_TIMEOUT_S = 110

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


def preserved_reply(mid, blocks):
    print(json.dumps({"id": mid, "result": {"preserved": blocks} if blocks else {}}), flush=True)


def replacement_reply(mid, summary, blocks):
    print(json.dumps({
        "id": mid,
        "result": {"decision": "compact", "summary": summary, "preserved": blocks},
    }), flush=True)


def main():
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    lock = threading.Lock()
    pending = None
    ask_counter = 0

    def fallback(mid, blocks, token):
        nonlocal pending
        with lock:
            if pending is None or pending["token"] is not token:
                return
            pending = None
        preserved_reply(mid, blocks)

    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        kind, mid = msg.get("type"), msg.get("id")
        if kind == "shutdown":
            return
        if kind == "initialize":
            print(json.dumps({"id": mid, "result": {"events": ["compact"]}}), flush=True)
            continue
        if kind != "event" or msg.get("name") != "compact":
            with lock:
                waiting = pending
            if waiting and msg.get("id") == waiting["ask_id"]:
                # the model round came back (or failed): settle its fold now;
                # the deadline timer no-ops because the token is consumed
                with lock:
                    pending = None
                text = ((msg.get("result") or {}).get("text") or "").strip()
                if msg.get("error") or not text:
                    preserved_reply(waiting["event_id"], waiting["blocks"])
                else:
                    replacement_reply(waiting["event_id"], text, waiting["blocks"])
            continue
        params = msg.get("params") or {}
        blocks = preserved_blocks(params)
        prefix = params.get("dropped_prefix") or ""
        with lock:
            in_flight = pending is not None
        if prefix.strip() and not in_flight:
            ask_counter += 1
            ask_id = f"compact-summary-{ask_counter}"
            token = object()
            pending = {"ask_id": ask_id, "event_id": mid, "blocks": blocks, "token": token}
            print(json.dumps({
                "id": ask_id,
                "type": "model_request",
                "v": 1,
                "params": {
                    "system": SYSTEM,
                    "prompt": summarizer_prompt(prefix, params.get("instructions")),
                },
            }), flush=True)
            timer = threading.Timer(
                ASK_TIMEOUT_S, fallback, args=(mid, blocks, token)
            )
            # daemon: a pending deadline must never hold the process open past
            # shutdown (the host's 125s hook deadline is the real backstop)
            timer.daemon = True
            timer.start()
            continue
        if in_flight and prefix.strip():
            # a model round is already answering one fold; never stack a second
            preserved_reply(mid, blocks)
            continue
        preserved_reply(mid, blocks)
        continue


if __name__ == "__main__":
    main()
