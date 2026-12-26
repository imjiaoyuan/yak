#!/usr/bin/env python3
"""model_pin — a resident yak extension: no commands, one file.

Copy to ~/.yak/extensions/model_pin.py, chmod +x, /reload. It listens to
`agent_start` and writes each non-subagent task's directory to
`extensions/model_pin/pins.json` under the user directory — the table yak's
startup model resolution reads (the nearest pinned ancestor of cwd wins).
A pin records the effective thinking depth beside the model:
`{"model": "provider/model", "thinking": "high"}`, with `null` meaning the
model default. Legacy `{"<dir>": "provider/model"}` entries still read as
model-only pins. Each task therefore remembers the model and effort it ran
on for its directory, and the next yak started there picks them up. `/model`
changes the global default and the current session; this extension
separately remembers the current directory when its next task starts. The
core reads this table but never writes directory pins.

No slash command: to stop remembering in a project, delete the entry (or
the file); to pin a directory you never run tasks in, write the JSON by
hand. Removing the extension leaves the core reading the same file.

`agent_start` is an observational event: it carries no reply, and a
broken pins table is reported on stderr (the host's diagnostics tail)
instead of vanishing. The effective effort rides the event frame's
top-level `context.thinking` field (`null` for model default).
"""

import json
import os
import sys


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def user_dir():
    """config::user_dir(): YAK_USER_PATH wins, else ~/.yak. The initialize
    handshake carries the same path; the env fallback covers a test that
    talks the protocol without one."""
    override = os.environ.get("YAK_USER_PATH")
    if override:
        return override
    home = os.environ.get("HOME") or (
        os.environ.get("USERPROFILE") if os.name == "nt" else None
    )
    return os.path.join(home, ".yak") if home else os.path.join(".yak")


def pins_path():
    return os.path.join(user_dir(), "extensions", "model_pin", "pins.json")


_UNSET = object()


def _existing_pin(value):
    """Return (model, recorded_thinking) for either pin format."""
    if isinstance(value, str):
        return value, _UNSET
    if isinstance(value, dict):
        thinking = value.get("thinking", _UNSET)
        if thinking is not _UNSET and thinking is not None and not isinstance(thinking, str):
            raise ValueError(f"thinking must be a string or null, not {thinking!r}")
        return value.get("model"), thinking
    return None, _UNSET


def record(cwd, model, thinking=_UNSET):
    path = pins_path()
    try:
        with open(path, encoding="utf-8") as f:
            pins = json.load(f)
    except OSError:
        pins = {}
    except json.JSONDecodeError as e:
        raise SystemExit(f"error: {path} does not parse: {e}")
    if not isinstance(pins, dict):
        raise ValueError(f"{path} must hold a JSON object")
    old_model, old_thinking = _existing_pin(pins.get(cwd))
    if thinking is _UNSET:
        # No context.thinking from an older host: keep an explicitly recorded
        # effort, otherwise leave the legacy model-only shape.
        entry = (
            {"model": model, "thinking": old_thinking}
            if old_thinking is not _UNSET
            else model
        )
    else:
        if thinking is not None and not isinstance(thinking, str):
            raise ValueError(f"thinking must be a string or null, not {thinking!r}")
        entry = {"model": model, "thinking": thinking}
    if pins.get(cwd) == entry and old_model == model:
        return
    pins[cwd] = entry
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        json.dump(pins, f, indent=2)
        f.write("\n")


def main():
    child = os.environ.get("YAK_SUBAGENT_DEPTH", "0").strip() not in ("", "0")
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        mid, kind = msg.get("id"), msg.get("type")
        if kind == "initialize":
            reply({"id": mid, "result": {"events": [] if child else ["agent_start"]}})
        elif not child and kind == "event" and msg.get("name") == "agent_start":
            p = msg.get("params") or {}
            cwd, model = p.get("cwd"), p.get("model")
            if cwd and model:
                context = msg.get("context")
                thinking = (
                    context.get("thinking", _UNSET)
                    if isinstance(context, dict)
                    else _UNSET
                )
                try:
                    record(cwd, model, thinking)
                except (SystemExit, OSError, ValueError) as e:
                    sys.stderr.write(f"model_pin: {e}\n")
        elif kind == "shutdown":
            return


if __name__ == "__main__":
    main()
