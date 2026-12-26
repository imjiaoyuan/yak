#!/usr/bin/env python3
"""thinking — the manual `/thinking [level]` command as a yak extension.

The core keeps the thinking mechanism (the session's effort, request wire
encoding and the global `models.thinking` default); this plugin owns the
slash-command surface. Bare `/thinking` asks the host to open the effort
picker; `/thinking off` restores the model default; a level selects it for
this session and saves it as the global default like `/model` does.

Install: copy to ~/.yak/extensions/thinking.py, /reload.
Protocol: newline-delimited JSON on stdio (docs/extensions.md).
"""

import json
import sys

COMMANDS = ["thinking"]
LEVELS = ("minimal", "low", "medium", "high", "xhigh")


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def command(args, context):
    arg = str(args or "").strip().lower()
    if not arg:
        return {"action": "thinking"}
    if arg in ("off", "default"):
        return {"action": "thinking", "level": "off"}
    if arg in LEVELS:
        return {"action": "thinking", "level": arg}
    current = (context or {}).get("thinking") or "model default"
    return (
        "usage: /thinking [off|default|minimal|low|medium|high|xhigh] "
        f"(current: {current})"
    )


def main():
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        mid, kind = msg.get("id"), msg.get("type")
        if kind == "initialize":
            reply({"id": mid, "result": {"commands": COMMANDS}})
        elif kind == "run_command" and msg.get("name") == "thinking":
            reply({
                "id": mid,
                "result": command(msg.get("args"), msg.get("context")),
            })
        elif kind == "shutdown":
            return


if __name__ == "__main__":
    main()
