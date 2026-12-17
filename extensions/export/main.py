#!/usr/bin/env python3
"""export — render the current session's thread as Markdown or HTML.

`/export [--html] [PATH]` reads the thread file named by the command
context's `thread` id, walks its active branch (the chain ending at the last
line), and writes it atomically. `--html` forces a self-contained HTML file;
otherwise a `.html`/`.htm` suffix selects HTML and anything else Markdown.
The default name is `yak-<thread>.md`/`.html` in the context `cwd`; a
directory argument gets that name inside it. The reply is the written path.
"""

import base64
import json
import os
import shlex
import sys
import tempfile

THREAD_FORMAT_VERSION = 2
VERSION = "0"
USER_DIR = os.path.expanduser("~/.yak")
INIT_CWD = os.getcwd()


class ExportError(Exception):
    pass


def reply(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def fail(rid, message):
    reply({"id": rid, "error": str(message)})


def default_user_dir():
    return os.environ.get("YAK_USER_PATH") or os.path.expanduser("~/.yak")


def thread_path(user_dir, thread):
    return os.path.join(user_dir, "threads", f"{thread}.jsonl")


def read_thread(user_dir, thread):
    """Every turn of the thread, oldest first; corrupt lines fail loudly."""
    path = thread_path(user_dir, thread)
    try:
        with open(path, "rb") as f:
            raw_lines = f.readlines()
    except OSError as e:
        raise ExportError(f"cannot read thread {thread}: {e}")
    turns = []
    numbered = 0
    for raw in raw_lines:
        numbered += 1
        try:
            line = raw.decode("utf-8")
        except UnicodeDecodeError:
            raise ExportError(
                f"cannot read thread {thread}: line {numbered} is not valid UTF-8"
            )
        if not line.strip():
            continue
        try:
            turn = json.loads(line)
        except (ValueError, TypeError) as e:
            raise ExportError(
                f"thread {thread}: corrupt turn on line {numbered} ({e}) — refusing a damaged thread"
            )
        if not isinstance(turn, dict):
            raise ExportError(
                f"thread {thread}: corrupt turn on line {numbered} — refusing a damaged thread"
            )
        for field in ("id", "ts", "mode", "model"):
            if not isinstance(turn.get(field), str):
                raise ExportError(
                    f"thread {thread}: corrupt turn on line {numbered} "
                    f"(missing or invalid `{field}`) — refusing a damaged thread"
                )
        if not isinstance(turn.get("messages"), list):
            raise ExportError(
                f"thread {thread}: corrupt turn on line {numbered} "
                "(missing or invalid `messages`) — refusing a damaged thread"
            )
        version = turn.get("v", 0)
        if not isinstance(version, int) or isinstance(version, bool):
            raise ExportError(
                f"thread {thread}: corrupt turn on line {numbered} "
                "(invalid `v`) — refusing a damaged thread"
            )
        if version > THREAD_FORMAT_VERSION:
            raise ExportError(
                f"thread {thread}: format v{version} is newer than this export plugin "
                f"(reads v{THREAD_FORMAT_VERSION}); upgrade yak to export it"
            )
        turns.append(turn)
    return turns


def tree_depths(turns):
    by_id = {}
    for i, turn in enumerate(turns):
        by_id[turn.get("id")] = i
    depths = [0] * len(turns)
    for i, turn in enumerate(turns):
        parent = turn.get("parent")
        if parent is None:
            depths[i] = depths[i - 1] if i > 0 else 0
        else:
            p = by_id.get(parent)
            if p is not None and p < i:
                depths[i] = depths[p] + 1
            else:
                depths[i] = 0
    return depths


def chain_indices(turns, leaf):
    if not turns:
        return []
    if leaf >= len(turns):
        raise ExportError(
            f"chain leaf {leaf} is past the thread's {len(turns)} turns"
        )
    by_id = {}
    for i, turn in enumerate(turns):
        tid = turn.get("id")
        if tid in by_id:
            raise ExportError(f"duplicate turn id {tid} in thread")
        by_id[tid] = i
    chain = [leaf]
    cursor = leaf
    while True:
        parent = turns[cursor].get("parent")
        if parent is None:
            nxt = cursor - 1 if cursor > 0 else None
        elif cursor == 0:
            nxt = None
        else:
            p = by_id.get(parent)
            if p is None:
                raise ExportError(
                    f"turn {turns[cursor].get('id')} names parent {parent}, "
                    "which no line of this thread carries"
                )
            if p >= cursor:
                raise ExportError(
                    f"turn {turns[cursor].get('id')} branches off turn "
                    f"{turns[p].get('id')} below it — the edge must point at an earlier line"
                )
            nxt = p
        if nxt is None:
            break
        chain.append(nxt)
        cursor = nxt
    chain.reverse()
    return chain


def text_of(value):
    return value if isinstance(value, str) else ""


def attachments_of(obj):
    atts = obj.get("attachments") if isinstance(obj, dict) else None
    return atts if isinstance(atts, list) else []


def error_present(msg):
    value = msg.get("error", msg.get("is_error"))
    return value is not None and value is not False


def usage_values(usage):
    if isinstance(usage, list):
        if len(usage) >= 2:
            return usage[0], usage[1]
        return None
    if isinstance(usage, dict):
        return usage.get("input", 0), usage.get("output", 0)
    return None


def has_stored_response(turn):
    messages = turn.get("messages") or []
    if not messages:
        return False
    last = messages[-1]
    if not isinstance(last, dict) or last.get("role") != "assistant":
        return False
    if last.get("tool_calls") or []:
        return False
    return text_of(last.get("text")) == text_of(turn.get("response"))


def output_path(cwd, path, thread, extension):
    filename = f"yak-{thread}.{extension}"
    target = os.path.join(cwd, path) if path is not None else os.path.join(cwd, filename)
    if os.path.isdir(target):
        return os.path.join(target, filename)
    return target


def write_atomic(path, data):
    directory = os.path.dirname(os.path.abspath(path)) or "."
    fd, tmp = tempfile.mkstemp(prefix=".export-", suffix=".tmp", dir=directory)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        try:
            existing = os.stat(path).st_mode & 0o7777
            os.chmod(tmp, existing)
        except OSError:
            pass
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


# --- markdown -------------------------------------------------------------

def fenced(body, lang):
    body = body.rstrip("\n")
    longest = 0
    run = 0
    for c in body:
        if c == "`":
            run += 1
            if run > longest:
                longest = run
        else:
            run = 0
    bar = "`" * (max(longest, 2) + 1)
    return f"{bar}{lang}\n{body}\n{bar}\n"


def flatten(s, maximum):
    flat = " ".join(text_of(s).split())
    if len(flat) <= maximum:
        return flat
    return flat[:maximum] + "…"


def render_attachments_md(out, attachments):
    for a in attachments:
        if not isinstance(a, dict):
            continue
        kind = a.get("mime_type") or "application/octet-stream"
        path = a.get("path")
        url = a.get("url")
        if path is not None:
            origin = f"`{path}`"
        elif url is not None:
            origin = str(url)
        else:
            payload = a.get("base64_data", a.get("base64", "")) or ""
            kb = len(payload) * 3 // 4 // 1024
            origin = f"inline (~{kb} KB)"
        out.append(f"*attachment* `{kind}` — {origin}\n\n")


def render_message_md(out, m):
    if not isinstance(m, dict):
        return
    role = m.get("role")
    text = text_of(m.get("text"))
    if role == "user":
        if text.strip():
            out.append(f"**User**\n\n{text.rstrip()}\n\n")
        render_attachments_md(out, attachments_of(m))
    elif role == "assistant":
        if text.strip():
            out.append(f"**Assistant**\n\n{text.rstrip()}\n\n")
        for call in m.get("tool_calls") or []:
            if not isinstance(call, dict):
                continue
            name = call.get("name") or ""
            out.append(f"**Tool** `{name}`\n\n")
            arguments = call.get("arguments", {})
            try:
                args = json.dumps(arguments, ensure_ascii=False, indent=2)
            except (TypeError, ValueError):
                args = str(arguments)
            out.append(fenced(args, "json"))
            out.append("\n")
    elif role == "tool_result":
        label = "Tool error" if error_present(m) else "Tool result"
        name = m.get("name") or ""
        out.append(f"**{label}** `{name}`\n\n")
        content = text_of(m.get("content"))
        if content.strip():
            out.append(fenced(content, "text"))
        render_attachments_md(out, attachments_of(m))
        out.append("\n")
    elif role == "summary":
        if text.strip():
            out.append(f"**Compacted summary**\n\n{text.rstrip()}\n\n")


def to_markdown(cid, turns):
    out = []
    title = "Conversation " + cid
    if turns:
        candidate = flatten(turns[0].get("prompt"), 80)
        if candidate:
            title = candidate
    out.append(f"# {title}\n\n")

    first = turns[0] if turns else None
    meta = [f"`{cid}`"]
    if first is not None:
        meta.append(text_of(first.get("ts")))
        if first.get("cwd") is not None:
            meta.append(f"`{first.get('cwd')}`")
        if text_of(first.get("model")):
            meta.append(f"`{first.get('model')}`")
    count = len(turns)
    meta.append(f"{count} turn{'' if count == 1 else 's'}")
    out.append(" · ".join(meta) + " — exported by yak\n")

    last_model = text_of(first.get("model")) if first is not None else ""
    for n, turn in enumerate(turns, 1):
        out.append(f"\n---\n\n## {n} · {text_of(turn.get('ts'))}")
        model = text_of(turn.get("model"))
        if model != last_model:
            out.append(f" · `{model}`")
            last_model = model
        duration = turn.get("duration_ms")
        if duration is not None:
            out.append(f" · {float(duration) / 1000.0:.1f}s")
        usage = turn.get("usage")
        values = usage_values(usage) if usage is not None else None
        if values is not None:
            out.append(f" · ↑{values[0]} ↓{values[1]}")
        out.append("\n\n")

        messages = turn.get("messages") or []
        last_answer = None
        for m in messages:
            if isinstance(m, dict) and m.get("role") == "assistant":
                text = text_of(m.get("text"))
                if text.strip():
                    last_answer = text.rstrip()
            render_message_md(out, m)
        if not messages:
            prompt = text_of(turn.get("prompt"))
            if prompt.strip():
                out.append(f"**User**\n\n{prompt.rstrip()}\n\n")
        answer = text_of(turn.get("response")).rstrip()
        if answer.strip() and last_answer != answer:
            out.append(f"**Assistant**\n\n{answer}\n\n")
        reasoning = turn.get("reasoning")
        if isinstance(reasoning, str) and reasoning.strip():
            out.append("**Thinking**\n\n")
            out.append(fenced(reasoning.strip(), "text"))
            out.append("\n")

    if first is not None:
        system = first.get("system")
        if isinstance(system, str):
            system = system.rstrip()
            if system.strip():
                out.append("\n---\n\n## System prompt\n\n")
                out.append(fenced(system, "text"))
    return "".join(out)


# --- html -----------------------------------------------------------------

def esc(s):
    out = []
    for c in text_of(s):
        if c == "&":
            out.append("&amp;")
        elif c == "<":
            out.append("&lt;")
        elif c == ">":
            out.append("&gt;")
        elif c == '"':
            out.append("&quot;")
        elif c == "'":
            out.append("&#39;")
        else:
            out.append(c)
    return "".join(out)


def reload_base64(a):
    if a.get("base64_data", a.get("base64", "")):
        return a.get("base64_data", a.get("base64", ""))
    path = a.get("path")
    if path is None:
        return ""
    try:
        with open(path, "rb") as f:
            return base64.b64encode(f.read()).decode("ascii")
    except OSError:
        return ""


def html_attachment(a):
    if not isinstance(a, dict):
        return ""
    mime = text_of(a.get("mime_type"))
    if mime.startswith("image/"):
        payload = reload_base64(a)
        if not payload:
            origin = a.get("path") or a.get("url") or "(inline)"
            return (
                f'<p class="attachment">image {esc(mime)} — '
                f"<em>bytes gone (source: {esc(origin)})</em></p>\n"
            )
        return (
            f'<img src="data:{esc(mime)};base64,{payload}" '
            'alt="attachment" loading="lazy">\n'
        )
    path = a.get("path")
    url = a.get("url")
    if path is not None:
        origin = f"file {esc(path)}"
    elif url is not None:
        origin = esc(url)
    else:
        origin = "inline"
    return f'<p class="attachment">attachment {esc(mime)} — {origin}</p>\n'


def compact_json(value):
    try:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    except (TypeError, ValueError):
        return ""


def pretty_json(value):
    try:
        return json.dumps(value, ensure_ascii=False, indent=2)
    except (TypeError, ValueError):
        return ""


def html_message(m):
    if not isinstance(m, dict):
        return ""
    role = m.get("role")
    text = text_of(m.get("text"))
    if role == "user":
        out = []
        if text.strip():
            out.append(f'<div class="u">{esc(text)}</div>\n')
        for a in attachments_of(m):
            out.append(html_attachment(a))
        return "".join(out)
    if role == "assistant":
        out = []
        if text.strip():
            out.append(f'<div class="a">{esc(text)}</div>\n')
        for call in m.get("tool_calls") or []:
            if not isinstance(call, dict):
                continue
            arguments = call.get("arguments", {})
            out.append(
                f"<p><tool>{esc(call.get('name') or '')} "
                f"<code>{esc(flatten(compact_json(arguments), 100))}</code></p>\n"
                f"<pre>{esc(pretty_json(arguments))}</pre>\n"
            )
        return "".join(out)
    if role == "tool_result":
        label = "tool error" if error_present(m) else "tool result"
        out = [
            f"<p><tool>{label} {esc(m.get('name') or '')}</tool></p>\n"
            f"<pre>{esc(text_of(m.get('content')))}</pre>\n"
        ]
        for a in attachments_of(m):
            out.append(html_attachment(a))
        return "".join(out)
    if role == "summary":
        return f'<p><em>compacted summary</em></p>\n<div class="a">{esc(text)}</div>\n'
    return ""


def edit_prepare_args(args):
    """Strip the legacy flat edit shape down to an `edits` array count."""
    if not isinstance(args, dict):
        return args
    args = dict(args)
    edits = args.get("edits")
    if isinstance(edits, str):
        try:
            parsed = json.loads(edits)
        except ValueError:
            parsed = None
        if isinstance(parsed, list):
            args["edits"] = parsed
        elif isinstance(parsed, dict) and "oldText" in parsed:
            args["edits"] = [parsed]
    elif isinstance(edits, dict) and "oldText" in edits:
        args["edits"] = [edits]
    if isinstance(args.get("oldText"), str) and isinstance(args.get("newText"), str):
        current = args.get("edits")
        items = list(current) if isinstance(current, list) else []
        items.append({"oldText": args["oldText"], "newText": args["newText"]})
        args["edits"] = items
        args.pop("oldText", None)
        args.pop("newText", None)
    return args


def tool_preview(name, args):
    if not isinstance(args, dict):
        args = {}
    if name == "bash":
        value = args.get("command")
        return value if isinstance(value, str) else "?"
    if name == "read":
        path = args.get("path")
        path = path if isinstance(path, str) else "?"
        offset = args.get("offset")
        limit = args.get("limit")
        if not (isinstance(offset, int) and not isinstance(offset, bool) and offset >= 0):
            offset = None
        if not (isinstance(limit, int) and not isinstance(limit, bool) and limit >= 0):
            limit = None
        if offset is None and limit is None:
            return path
        start = max(offset or 1, 1)
        if limit is not None:
            return f"{path}:{start}-{start + max(limit, 1) - 1}"
        return f"{path}:{start}"
    if name == "write":
        path = args.get("path")
        path = path if isinstance(path, str) else "?"
        content = args.get("content")
        size = len(content.encode("utf-8")) if isinstance(content, str) else 0
        return f"{path} ({size} bytes)"
    if name == "edit":
        prepared = edit_prepare_args(args)
        path = prepared.get("path")
        path = path if isinstance(path, str) else "?"
        edits = prepared.get("edits")
        n = len(edits) if isinstance(edits, list) else 0
        return f"{path} ({n} change{'' if n == 1 else 's'})"
    return ""


def turn_label(turn):
    prompt = text_of(turn.get("prompt"))
    if prompt.strip():
        return prompt.replace("\n", " ")
    actions = []
    for m in turn.get("messages") or []:
        if not isinstance(m, dict) or m.get("role") != "assistant":
            continue
        for call in m.get("tool_calls") or []:
            if not isinstance(call, dict):
                continue
            name = text_of(call.get("name"))
            verb = "run" if name == "bash" else name
            preview = tool_preview(name, call.get("arguments", {}))
            actions.append(f"{verb}{'' if not preview else ' '}{preview}")
    if actions:
        return " · ".join(actions).replace("\n", " ")
    text = text_of(turn.get("response")).replace("\n", " ")
    return "--" if not text.strip() else text


def to_html(cid, turns, chain):
    active = set(chain)
    title = "Conversation " + cid
    if chain:
        first = turns[chain[0]]
        prompt = text_of(first.get("prompt"))
        if prompt.strip():
            title = flatten(prompt, 80)
    nav = []
    depths = tree_depths(turns)
    for i, turn in enumerate(turns):
        mark = ' class="on"' if i in active else ""
        ts = text_of(turn.get("ts"))
        nav.append(
            f'<a{mark} href="#t{i}" style="padding-left:{depths[i]}em">'
            f"<span>{esc(ts[:10])}</span> {esc(flatten(turn_label(turn), 34))}</a>\n"
        )
    body = []
    for i in chain:
        turn = turns[i]
        ts = text_of(turn.get("ts"))
        usage = turn.get("usage")
        values = usage_values(usage) if usage is not None else None
        usage_html = f" <small>↑{values[0]} ↓{values[1]}</small>" if values is not None else ""
        body.append(
            f'<section id="t{i}">\n<h2>{esc(ts[:19])} · {esc(turn.get("model"))}'
            f"{usage_html}</h2>\n"
        )
        for m in turn.get("messages") or []:
            body.append(html_message(m))
        answer = text_of(turn.get("response")).rstrip()
        if answer and not has_stored_response(turn):
            body.append(f'<div class="a">{esc(answer)}</div>\n')
        reasoning = turn.get("reasoning")
        if isinstance(reasoning, str) and reasoning.strip():
            body.append(
                f"<details><summary>thinking</summary>"
                f"<pre>{esc(reasoning.strip())}</pre></details>\n"
            )
        body.append("</section>\n")
    count = len(chain)
    style = (
        ":root { color-scheme: light dark; }\n"
        "* { box-sizing: border-box; }\n"
        "body { margin: 0; font: 15px/1.6 ui-sans-serif, system-ui, sans-serif; }\n"
        ".layout { display: grid; grid-template-columns: 18em 1fr; min-height: 100vh; }\n"
        "nav { border-right: 1px solid #8883; padding: 1em; overflow-x: hidden; }\n"
        "nav a { display: block; text-decoration: none; color: inherit; opacity: .75; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; padding: .15em .3em; border-radius: .3em; }\n"
        "nav a.on { opacity: 1; font-weight: 600; background: #8882; }\n"
        "nav span { opacity: .6; font-variant-numeric: tabular-nums; font-size: .85em; }\n"
        "main { padding: 1.5em; max-width: 46em; }\n"
        "section { border-top: 1px solid #8883; padding-top: 1em; margin-top: 1em; }\n"
        "h2 { font-size: .8em; font-weight: 500; opacity: .6; margin: 0 0 .8em; }\n"
        "h2 small { font-weight: 400; }\n"
        ".u { font-weight: 600; white-space: pre-wrap; }\n"
        ".a { white-space: pre-wrap; }\n"
        "pre { background: #8881; padding: .6em; overflow-x: auto; font-size: .85em; }\n"
        "code { font-family: ui-monospace, monospace; }\n"
        "tool { opacity: .7; font-size: .85em; }\n"
        ".attachment { opacity: .6; font-size: .85em; }\n"
        "img { max-width: 100%; }\n"
        "details { margin: .4em 0; opacity: .8; }\n"
        "summary { cursor: pointer; font-size: .85em; }\n"
        "@media (max-width: 48em) { .layout { grid-template-columns: 1fr; } nav { border: 0; border-bottom: 1px solid #8883; } }\n"
    )
    return (
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n"
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n"
        f"<title>{esc(title)}</title>\n<style>\n{style}</style>\n"
        "<div class=\"layout\">\n<nav>\n"
        f"{''.join(nav)}\n</nav>\n<main>\n<h1>{esc(title)}</h1>\n"
        f"<p class=\"attachment\">{esc(cid)} · {count} turn{'' if count == 1 else 's'} on the active branch</p>\n"
        f"{''.join(body)}\n</main>\n</div>\n"
    )


# --- command --------------------------------------------------------------

def parse_args(raw):
    raw = raw or ""
    try:
        tokens = shlex.split(raw, posix=(os.name != "nt"))
    except ValueError:
        tokens = raw.split()
    html_flag = False
    paths = []
    for token in tokens:
        if token == "--html":
            html_flag = True
        elif token.startswith("--"):
            raise ExportError(f"unknown option {token}; usage: export [--html] [PATH]")
        else:
            paths.append(token)
    if len(paths) > 1:
        raise ExportError("usage: export [--html] [PATH]")
    return html_flag, paths[0] if paths else None


def export_command(args, context):
    cwd = (context or {}).get("cwd") or INIT_CWD
    thread = (context or {}).get("thread")
    if not thread:
        return "nothing to export yet — the session has no thread"
    force_html, path = parse_args(args)
    use_html = force_html or (
        path is not None and path.lower().endswith((".html", ".htm"))
    )
    turns = read_thread(USER_DIR, thread)
    chain = chain_indices(turns, max(len(turns) - 1, 0))
    if use_html:
        document = to_html(thread, turns, chain)
        extension = "html"
    else:
        active = [turns[i] for i in chain]
        document = to_markdown(thread, active)
        extension = "md"
    target = output_path(cwd, path, thread, extension)
    try:
        write_atomic(target, document.encode("utf-8"))
    except OSError as e:
        raise ExportError(f"cannot write {target}: {e}")
    return target


def handle_message(req):
    global VERSION, USER_DIR, INIT_CWD
    kind = req.get("type")
    if kind == "initialize":
        params = req.get("params") or {}
        VERSION = params.get("version", "0")
        USER_DIR = params.get("user_dir") or default_user_dir()
        INIT_CWD = params.get("cwd") or os.getcwd()
        reply({"id": req.get("id"), "result": {"commands": ["export"]}})
    elif kind == "run_command":
        rid = req.get("id")
        if req.get("name") != "export":
            fail(rid, f"unknown command '{req.get('name')}'")
        else:
            try:
                result = export_command(req.get("args") or "", req.get("context") or {})
                reply({"id": rid, "result": result})
            except Exception as e:
                fail(rid, e)
    elif kind == "shutdown":
        return False
    return True


def main():
    # the host speaks UTF-8 on all three pipes; a Windows pipe would otherwise
    # default to the console codepage and choke on the first "—" or "≥"
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        if not handle_message(req):
            break


if __name__ == "__main__":
    main()
