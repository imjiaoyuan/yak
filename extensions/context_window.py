#!/usr/bin/env python3
"""Resident `/context` command: context-window occupancy for configured providers.

The host supplies the live session context snapshot and the plugin owns the
display: a bar and numbers for the active model, configured model windows from
config.json, and `/context all` for every configured provider/model.
"""

import json
import os
import sys

USER_DIR = os.path.expanduser("~/.yak")


def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def token_number(raw):
    if isinstance(raw, bool):
        return None
    if isinstance(raw, (int, float)) and raw > 0:
        return int(raw)
    if isinstance(raw, str):
        try:
            value = int(raw.strip())
        except ValueError:
            return None
        return value if value > 0 else None
    return None


def config_path():
    return os.path.join(USER_DIR, "config.json")


def load_config():
    try:
        with open(config_path(), "r", encoding="utf-8") as f:
            root = json.load(f)
        return root if isinstance(root, dict) else {}
    except (OSError, ValueError):
        return {}


def number(n):
    return f"{int(n):,}"


def configured_window(config, qualified):
    if not qualified or "/" not in qualified:
        return None
    pname, model = qualified.split("/", 1)
    provider = (config.get("providers") or {}).get(pname)
    if not isinstance(provider, dict):
        return None
    options = provider.get("options") or {}
    window = token_number(options.get("context_window")) if isinstance(options, dict) else None
    model_options = (config.get("models") or {}).get("options") or {}
    if isinstance(model_options, dict):
        for key in (qualified, model):
            entry = model_options.get(key)
            if isinstance(entry, dict):
                value = token_number(entry.get("context_window"))
                if value is not None:
                    window = value
                    break
    return window


def resolve_target(config, query):
    if not query:
        return None, None
    providers = config.get("providers") or {}
    if "/" in query:
        pname = query.split("/", 1)[0]
        if pname in providers:
            return query, None
        return None, f"unknown provider '{pname}' in config.json"
    hits = []
    for pname, provider in providers.items():
        if not isinstance(provider, dict):
            continue
        models = provider.get("models") or []
        if isinstance(models, list) and query in models:
            hits.append(f"{pname}/{query}")
    if len(hits) == 1:
        return hits[0], None
    if len(hits) > 1:
        return None, f"'{query}' is configured under multiple providers: {', '.join(hits)}"
    return None, f"unknown configured model '{query}'"


def bar(percent):
    width = 20
    if percent is None:
        return None
    filled = max(0, min(width, int(percent * width / 100)))
    marker = "#" * filled + "-" * (width - filled)
    return f"[{marker}] {percent:.1f}%"


def occupancy_lines(context, window):
    stats = context.get("context")
    if isinstance(stats, dict):
        tokens = stats.get("tokens")
        window = stats.get("window", window)
        if window is None:
            window = configured_window(load_config(), context.get("qualified_model"))
        percent = stats.get("percent")
        remaining = stats.get("remaining")
        source = stats.get("source")
        breakdown = stats.get("breakdown") or {}
        unpriced = stats.get("unpriced_attachments", 0)
        compact_at = stats.get("compact_at")
    else:
        # older hosts only carry context_tokens
        tokens = context.get("context_tokens", 0)
        percent = tokens * 100 / window if window else None
        remaining = max(window - tokens, 0) if window else None
        source = "estimated"
        breakdown = {}
        unpriced = 0
        compact_at = None
    if percent is None and window and tokens is not None:
        percent = tokens * 100 / window
    if remaining is None and window and tokens is not None:
        remaining = max(window - tokens, 0)
    if window:
        lines = [
            f"context  ~{number(tokens)} / {number(window)} tokens · "
            f"{percent:.1f}% · {number(remaining)} remaining"
        ]
        rendered = bar(percent)
        if rendered:
            lines.append(f"bar      {rendered}")
    else:
        lines = [
            f"context  ~{number(tokens)} tokens · window unknown",
            "hint     record models.options[\"provider/model\"].context_window in config.json",
        ]
    if compact_at is not None:
        lines.append(f"compact  auto at {number(compact_at)} tokens (window reserve)")
        if tokens is not None and tokens >= compact_at:
            lines.append(
                "warning  at/over the auto-compaction threshold — the next model round compacts"
            )
        elif tokens is not None and compact_at > 0 and tokens * 10 >= compact_at * 9:
            lines.append("warning  approaching the auto-compaction threshold")
    elif window:
        lines.append("compact  auto off")
    if source:
        lines.append(f"source   {source}")
    if breakdown:
        lines.append(
            "parts    estimates: "
            f"system ~{number(breakdown.get('system', 0))} · "
            f"tools ~{number(breakdown.get('tools', 0))} · "
            f"messages ~{number(breakdown.get('messages', 0))}"
        )
    if unpriced:
        lines.append(
            f"note     {unpriced} attachment(s): payload cost excluded from local estimates"
        )
    return lines


def list_windows(config, current, context=None):
    lines = ["configured context windows:"]
    providers = config.get("providers") or {}
    current_window = None
    if isinstance(context, dict) and isinstance(context.get("context"), dict):
        value = token_number(context["context"].get("window"))
        if value is not None:
            current_window = value
    if not isinstance(providers, dict) or not providers:
        lines.append("  (no providers configured)")
        return lines
    count = 0
    for pname in sorted(providers):
        provider = providers[pname]
        if not isinstance(provider, dict):
            continue
        models = provider.get("models") or []
        if not isinstance(models, list) or not models:
            qualified = f"{pname}/*"
            window = configured_window(config, f"{pname}/")
            marker = ""
            lines.append(f"  {qualified:<38} {'unknown' if window is None else number(window)}{marker}")
            count += 1
            continue
        for model in models:
            qualified = f"{pname}/{model}"
            window = configured_window(config, qualified)
            is_current = qualified == current
            if is_current and window is None:
                window = current_window
            marker = " ← current" if is_current else ""
            lines.append(
                f"  {qualified:<38} {'unknown' if window is None else number(window) + ' tokens'}{marker}"
            )
            count += 1
    if count == 0:
        lines.append("  (no configured provider models)")
    return lines


def render(context, arg):
    config = load_config()
    current = context.get("qualified_model") or ""
    query = arg.strip()
    if query == "all":
        return "\n".join(list_windows(config, current, context))
    if query:
        target, error = resolve_target(config, query)
        if error:
            return error
    else:
        target = current
    model_line = target or context.get("model") or "(no model)"
    lines = [f"model    {model_line}"]
    is_current = not query or query == current or target == current
    if not is_current:
        window = configured_window(config, target)
        stats = context.get("context") if isinstance(context.get("context"), dict) else {}
        tokens = stats.get("tokens", context.get("context_tokens"))
        if window is None:
            lines.append('window   unknown (set models.options["context_window"])')
            lines.append(
                f"context  ~{number(tokens or 0)} tokens in the current conversation; "
                f"window capacity unknown for {target}"
            )
            return "\n".join(lines)
        lines.append(f"window   {number(window)} tokens")
        if tokens is not None:
            percent = tokens * 100 / window
            remaining = max(window - tokens, 0)
            lines.append(
                f"context  ~{number(tokens)} tokens (current conversation estimate) · "
                f"{percent:.1f}% of this window · {number(remaining)} remaining"
            )
            rendered = bar(percent)
            if rendered:
                lines.append(f"bar      {rendered}")
        lines.append(f"note     active session uses {current or 'no model'}; /model {target} switches")
        return "\n".join(lines)
    window = configured_window(config, target)
    lines.extend(occupancy_lines(context, window))
    if context.get("messages") is not None:
        lines.insert(2, f"messages {context.get('messages')}")
    return "\n".join(lines)


def main():
    global USER_DIR
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        kind = req.get("type")
        if kind == "initialize":
            params = req.get("params") or {}
            USER_DIR = params.get("user_dir") or USER_DIR
            reply({"id": req.get("id"), "result": {"commands": ["context", "ctx"]}})
        elif kind == "run_command":
            context = req.get("context") or {}
            reply(
                {
                    "id": req.get("id"),
                    "result": render(context, req.get("args") or ""),
                }
            )
        elif kind == "shutdown":
            return


if __name__ == "__main__":
    main()
