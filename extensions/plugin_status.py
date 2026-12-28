#!/usr/bin/env python3
"""Read-only plugin diagnostics from the host's extension inventory."""

import json
import shlex
import sys

TOOL = {
    "name": "plugin_status",
    "description": "Inspect discovered plugins, runtime state, startup/exposure policy and tool selection without starting or retrying them. Query an exact plugin with detail tools to inspect its tools. Selection is not approval; declared scripts and dormant residents have not been runtime-validated.",
    "tier": "read",
    "parameters": {
        "type": "object",
        "properties": {
            "plugin": {"type": "string", "description": "Exact plugin identity; omit for a summary list"},
            "detail": {"type": "string", "enum": ["summary", "tools"], "description": "summary (default), or paginated tools for a specified plugin"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Page size, default 10"},
            "offset": {"type": "integer", "minimum": 0, "description": "Zero-based page offset, default 0"},
        },
        "additionalProperties": False,
    },
}
HELP = "usage: /plugins [PLUGIN]\nRead-only plugin summary or one exact plugin. Use plugin_status with detail tools and limit/offset to inspect tool selection. No plugins are started or retried."


def hint(plugin):
    state = plugin["state"]
    if state == "dormant":
        return "Not started or probed. A permitted first call starts and validates the resident."
    if state == "declared":
        return "Script declaration only; runtime dependencies are not checked. Each call starts a process."
    if state == "stopped":
        return "Inspect the previous result before retrying: an interrupted call may already have taken effect. Fix the plugin and /reload if appropriate."
    if state == "failed":
        return "Inspect the error and fix the plugin/runtime or static declaration, then /reload. No retry was issued."
    return "Runtime was ready at observation time. Selection does not override approvals or guarantee future availability."


def inspect(arguments, context):
    if not isinstance(arguments, dict):
        raise ValueError("arguments must be an object")
    if arguments.keys() - TOOL["parameters"]["properties"].keys():
        raise ValueError("unknown plugin_status argument")
    name = arguments.get("plugin")
    if name is not None and (not isinstance(name, str) or not name.strip()):
        raise ValueError("plugin must be a nonblank exact identity")
    detail = arguments.get("detail", "summary")
    if detail not in ("summary", "tools"):
        raise ValueError("detail must be summary or tools")
    if detail == "tools" and name is None:
        raise ValueError("detail tools requires an exact plugin")
    limit, offset = arguments.get("limit", 10), arguments.get("offset", 0)
    if type(limit) is not int or not 1 <= limit <= 50:
        raise ValueError("limit must be an integer from 1 to 50")
    if type(offset) is not int or offset < 0:
        raise ValueError("offset must be a non-negative integer")
    inventory = context.get("extension_inventory")
    if not isinstance(inventory, dict) or not isinstance(inventory.get("plugins"), list):
        raise ValueError("host extension_inventory is unavailable; use a yak build supporting this context field and /reload. No plugin state was inferred.")
    disabled = inventory.get("configured_disabled", [])
    plugins = inventory["plugins"]
    if name is not None:
        plugins = [plugin for plugin in plugins if plugin["name"] == name]
    result = {
        "observed_at_ms": inventory["observed_at_ms"],
        "note": "Point-in-time host observations, not an atomic process snapshot. Callable/discoverable describe tool selection only, not approval. No runtimes were probed or started.",
        "configured_disabled": disabled,
    }
    if name is not None and not plugins:
        result.update({
            "plugin": name,
            "state": "configured_disabled" if name in disabled else "not_discovered",
            "hint": "Check extensions.disabled, plugin installation and discovery errors; configuration changes need /reload. Disabled files were not scanned.",
        })
        return result
    rows = []
    for plugin in plugins:
        tools = plugin["tools"]
        row = {key: value for key, value in plugin.items() if key != "tools"}
        row.update({"tool_count": len(tools), "selected_tool_count": sum(bool(tool["selection"]["callable"]) for tool in tools), "hint": hint(plugin)})
        if row["selected_tool_count"] < len(tools):
            row["selection_hint"] = "Some tools are not selected. Check --tools and discovery/call entry points; /reload preserves the resolved selection. Start a session with the intended selection rather than retrying the tool."
        if detail == "tools":
            row["tools"] = tools[offset:offset + limit]
        rows.append(row)
    total = len(plugins[0]["tools"]) if detail == "tools" and plugins else len(rows)
    result.update({"total": total, "offset": offset, "limit": limit,
                   "next_offset": offset + limit if offset + limit < total else None,
                   "plugins": rows if detail == "tools" else rows[offset:offset + limit]})
    return result


def command(argument, context):
    words = shlex.split(argument)
    if words in (["-h"], ["--help"]):
        return HELP
    if len(words) > 1 or (words and words[0].startswith("-")):
        raise ValueError(HELP)
    result = inspect({"plugin": words[0]} if words else {}, context)
    if "state" in result:
        return f"{result['plugin']}: {result['state']}\n{result['hint']}"
    lines = [f"Plugin snapshot at {result['observed_at_ms']} ms (selection is not approval)"]
    for plugin in result["plugins"]:
        lines.append(f"{plugin['name']}: {plugin['state']} · {plugin['exposure']}/{plugin['startup']} · {plugin['selected_tool_count']}/{plugin['tool_count']} tool(s) selected")
        if plugin.get("error"):
            lines.append(f"  error: {plugin['error']}")
        lines.append(f"  {plugin['hint']}")
        if plugin.get("selection_hint"):
            lines.append(f"  {plugin['selection_hint']}")
    if result["configured_disabled"]:
        lines.append("Configured disabled: " + ", ".join(result["configured_disabled"]))
    if result["next_offset"] is not None:
        lines.append(f"More plugins: plugin_status offset={result['next_offset']}")
    return "\n".join(lines)


def main():
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    for line in sys.stdin:
        message = json.loads(line)
        kind = message.get("type")
        if kind == "shutdown":
            return
        try:
            if kind == "initialize":
                result = {"tools": [TOOL], "commands": ["plugins"], "context_fields": ["extension_inventory"]}
            elif kind == "call_tool":
                if message.get("name") != TOOL["name"]:
                    raise ValueError("unknown tool")
                result = json.dumps(inspect(message.get("args", {}), message.get("context") or {}), ensure_ascii=False)
            elif kind == "run_command":
                if message.get("name") != "plugins":
                    raise ValueError("unknown command")
                result = command(message.get("args", ""), message.get("context") or {})
            else:
                raise ValueError(f"unsupported message type: {kind}")
            reply = {"id": message.get("id"), "result": result}
        except ValueError as error:
            reply = {"id": message.get("id"), "error": str(error)}
        print(json.dumps(reply, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
