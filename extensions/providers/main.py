#!/usr/bin/env python3
"""Provider plugin: native Gemini transport and ChatGPT OAuth/Responses headers.

The core keeps the generic OpenAI Responses codec for `wire: "responses"`;
this plugin owns the ChatGPT subscription login, token refresh, auth.json,
model catalog and endpoint headers. Native Gemini requests are built and
streamed here from the host's normalized conversation request.
"""

import base64
import errno
import hashlib
import http.server
import json
import os
import queue
import secrets
import socket
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

VERSION = "0"
USER_DIR = os.path.expanduser("~/.yak")
WRITE_LOCK = threading.Lock()
ACTIVE_STREAMS = {}
ACTIVE_STREAMS_LOCK = threading.Lock()
LOGINS = {}
LOGINS_LOCK = threading.Lock()

TRUNCATED_STREAM = (
    "stream ended without a completion marker ([DONE] / message_stop / "
    "response.done / response.completed / response.incomplete / native "
    "finishReason) — the answer may be truncated"
)

CLIENT_ONLY_OPTIONS = {
    "context_window",
    "replay_reasoning",
    "mid_convo_effort",
    "images",
    "auto_prompt_cache_key",
    "force_stream",
    "strict_null_tools",
    "disable_mid_convo_effort",
}

THINKING_BUDGET = {
    "minimal": 1024,
    "low": 4096,
    "medium": 16384,
    "high": 32768,
    "xhigh": 65536,
}

# ChatGPT subscription OAuth constants.
CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann"
AUTHORIZE_URL = "https://auth.openai.com/oauth/authorize"
TOKEN_URL = "https://auth.openai.com/oauth/token"
SCOPE = "openid profile email offline_access"
JWT_AUTH_CLAIM = "https://api.openai.com/auth"
EXPIRY_MARGIN_SECS = 180
CODEX_CLIENT_VERSION = "0.166.0"


class ProviderError(Exception):
    pass


def send(obj):
    line = json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n"
    with WRITE_LOCK:
        sys.stdout.write(line)
        sys.stdout.flush()


def reply(rid, result):
    send({"id": rid, "result": result})


def fail(rid, message):
    send({"id": rid, "error": str(message)})


def emit_event(rid, event):
    send({"type": "provider_event", "v": 1, "id": rid, "event": event})


def user_dir():
    return USER_DIR


def auth_path():
    return os.path.join(user_dir(), "auth.json")


def metadata_path():
    return os.path.join(user_dir(), "extensions", "providers", "model_metadata.json")


GEMINI_STATIC_WINDOWS = (
    ("gemini-2.5", 1048576),
    ("gemini-2.0", 1048576),
    ("gemini-1.5-pro", 2097152),
    ("gemini-1.5", 1048576),
)


def positive_int(value):
    return (
        value
        if isinstance(value, int) and not isinstance(value, bool) and value > 0
        else None
    )


def extract_context_window(model):
    if not isinstance(model, dict):
        return None
    for key in (
        "context_window",
        "contextWindow",
        "context_limit",
        "contextLimit",
        "max_context_window",
        "maxContextWindow",
        "input_token_limit",
        "inputTokenLimit",
    ):
        window = positive_int(model.get(key))
        if window is not None:
            return window
    limit = model.get("limit")
    if isinstance(limit, dict):
        for key in ("input", "context"):
            window = positive_int(limit.get(key))
            if window is not None:
                return window
    return None


def load_metadata_cache():
    path = metadata_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.load(f)
    except FileNotFoundError:
        return {}
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not a model metadata table")
    return root


def write_private_json(path, root):
    directory = os.path.dirname(path)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    body = json.dumps(root, ensure_ascii=False, indent=2) + "\n"
    tmp = f"{path}.tmp-{os.getpid()}-{threading.get_ident()}"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(body)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    finally:
        try:
            if os.path.exists(tmp):
                os.unlink(tmp)
        except OSError:
            pass


def save_model_metadata(kind, entries):
    if not entries:
        return
    cache = load_metadata_cache()
    previous = cache.get(kind)
    table = dict(previous) if isinstance(previous, dict) else {}
    for model_id, meta in entries.items():
        if not isinstance(meta, dict) or not meta:
            continue
        merged = dict(table.get(model_id) or {})
        merged.update(meta)
        table[model_id] = merged
    cache[kind] = table
    write_private_json(metadata_path(), cache)


def metadata_window(kind, model_id):
    if not model_id:
        return None
    table = load_metadata_cache().get(kind)
    if isinstance(table, dict):
        entry = table.get(model_id)
        if isinstance(entry, dict):
            window = positive_int(entry.get("context_window"))
            if window is not None:
                return window
    if kind == "gemini":
        for prefix, window in GEMINI_STATIC_WINDOWS:
            if model_id.startswith(prefix):
                return window
    return None


def human_bytes(n):
    if n < 1000:
        return f"{n} bytes"
    if n < 1_000_000:
        return f"{n / 1000:.1f} KB"
    return f"{n / 1_000_000:.1f} MB"


def ulid_like():
    # Crockford-like 26-char id, enough for a synthesized local call id.
    alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
    ms = int(time.time() * 1000)
    value = (ms << 80) | int.from_bytes(os.urandom(10), "big")
    out = []
    for _ in range(26):
        out.append(alphabet[value & 31])
        value >>= 5
    return "".join(reversed(out))


def kind_of(mime):
    if mime.startswith("image/"):
        return "image"
    if mime == "application/pdf":
        return "pdf"
    if mime.startswith("text/"):
        return "text"
    if mime in ("audio/wav", "audio/wave", "audio/x-wav"):
        return "audio"
    if mime in ("audio/mpeg", "audio/mp3"):
        return "audio"
    return None


def reference(attachment):
    return (
        attachment.get("filename")
        or attachment.get("path")
        or attachment.get("url")
        or attachment.get("mime_type")
        or ""
    )


def decoded_text(attachment):
    name = attachment.get("filename") or "?"
    try:
        raw = base64.b64decode(attachment.get("base64_data", ""), validate=True)
    except Exception:
        raise ProviderError(f"attachment {name} is not valid base64")
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        raise ProviderError(f"text attachment {name} must be valid UTF-8")


# --- Gemini native wire ----------------------------------------------------


def attachment_part(attachment):
    if not attachment.get("base64_data"):
        return {
            "text": f"[{reference(attachment)}: attached earlier in this conversation, bytes not available]"
        }
    mime = attachment.get("mime_type", "")
    kind = kind_of(mime)
    if kind == "text":
        name = attachment.get("filename") or "attachment"
        return {"text": f"{name}\n{decoded_text(attachment)}"}
    if kind in ("image", "pdf", "audio"):
        return {
            "inlineData": {
                "mimeType": mime,
                "data": attachment.get("base64_data", ""),
            }
        }
    raise ProviderError(f"Gemini does not support attachment type '{mime}'")


def user_parts(model, text, attachments):
    parts = []
    if text:
        parts.append({"text": text})
    for attachment in attachments:
        if (
            kind_of(attachment.get("mime_type", "")) == "image"
            and not model.get("supports_images", True)
        ):
            parts.append(
                {
                    "text": f"[{reference(attachment)}: image omitted: current model does not support images]"
                }
            )
        else:
            parts.append(attachment_part(attachment))
    return parts


def push_content(contents, role, parts):
    if not parts:
        return
    if contents and contents[-1].get("role") == role:
        contents[-1]["parts"].extend(parts)
    else:
        contents.append({"role": role, "parts": parts})


def result_part(name, call_id, content, is_error):
    response = {"name": name}
    response["response"] = {"error": content} if is_error else {"output": content}
    if call_id is not None:
        response["id"] = call_id
    return {"functionResponse": response}


def call_answered(last_result, call_id, index):
    answer = last_result.get(call_id)
    return answer is not None and answer > index


def compact_json(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def build_gemini_body(model, request):
    history = request.get("history") or []
    last_result = {}
    for index, message in enumerate(history):
        if message.get("role") == "tool_result":
            last_result[message.get("call_id")] = index
    contents = []
    call_ids = {}
    for index, message in enumerate(history):
        role = message.get("role")
        if role == "user":
            push_content(
                contents,
                "user",
                user_parts(
                    model,
                    message.get("text", ""),
                    message.get("attachments") or [],
                ),
            )
        elif role == "summary":
            push_content(
                contents,
                "user",
                [{"text": f"<summary>\n{message.get('text', '')}\n</summary>"}],
            )
        elif role == "assistant":
            tool_calls = message.get("tool_calls") or []
            meta = message.get("reasoning_meta")
            raw = None
            if (
                isinstance(meta, dict)
                and meta.get("gemini_model") == model.get("model_id")
                and isinstance(meta.get("gemini_parts"), list)
            ):
                raw = meta["gemini_parts"]
            if raw is not None:
                native_calls = [
                    part.get("functionCall")
                    for part in raw
                    if isinstance(part, dict) and part.get("functionCall") is not None
                ]
                for call, native in zip(tool_calls, native_calls):
                    call_ids[call.get("id")] = (
                        native.get("id")
                        if isinstance(native, dict) and isinstance(native.get("id"), str)
                        else None
                    )
                parts = list(raw)
            else:
                parts = []
                text = message.get("text", "")
                if text:
                    parts.append({"text": text})
                for call in tool_calls:
                    call_id = call.get("id", "")
                    call_ids[call_id] = call_id
                    parts.append(
                        {
                            "functionCall": {
                                "id": call_id,
                                "name": call.get("name", ""),
                                "args": call.get("arguments", {}),
                            },
                            "thoughtSignature": "skip_thought_signature_validator",
                        }
                    )
            push_content(contents, "model", parts)
            missing = []
            for call in tool_calls:
                if not call_answered(last_result, call.get("id"), index):
                    missing.append(
                        result_part(
                            call.get("name", ""),
                            call_ids.get(call.get("id")),
                            "No result provided",
                            True,
                        )
                    )
            push_content(contents, "user", missing)
        elif role == "tool_result":
            error = message.get("error")
            parts = [
                result_part(
                    message.get("name", ""),
                    call_ids.get(message.get("call_id")),
                    message.get("content", ""),
                    error is not None and error is not False,
                )
            ]
            parts.extend(
                user_parts(model, "", message.get("attachments") or [])
            )
            push_content(contents, "user", parts)
    push_content(
        contents,
        "user",
        user_parts(
            model,
            request.get("prompt", ""),
            request.get("attachments") or [],
        ),
    )
    body = {"contents": contents}
    system = request.get("system")
    if system is not None:
        body["systemInstruction"] = {"parts": [{"text": system}]}
    tools = request.get("tools") or []
    if tools:
        body["tools"] = [
            {
                "functionDeclarations": [
                    {
                        "name": tool.get("name", ""),
                        "description": tool.get("description", ""),
                        "parametersJsonSchema": tool.get("parameters", {}),
                    }
                    for tool in tools
                ]
            }
        ]
    generation = {"candidateCount": 1}
    reasoning = request.get("reasoning")
    if reasoning:
        model_id = model.get("model_id", "").removeprefix("models/")
        if model_id.startswith("gemini-2.5"):
            budget = THINKING_BUDGET.get(reasoning)
            if budget is None:
                raise ProviderError(f"unsupported Gemini thinking level '{reasoning}'")
            generation["thinkingConfig"] = {
                "thinkingBudget": budget,
                "includeThoughts": True,
            }
        else:
            generation["thinkingConfig"] = {
                "thinkingLevel": reasoning,
                "includeThoughts": True,
            }
    body["generationConfig"] = generation
    options = model.get("options") or {}
    for key, raw in options.items():
        if key in CLIENT_ONLY_OPTIONS or key.startswith("header:") or key.startswith("schema."):
            continue
        try:
            value = json.loads(raw)
        except Exception:
            value = raw
        if key in (
            "generationConfig",
            "safetySettings",
            "tools",
            "toolConfig",
            "cachedContent",
            "systemInstruction",
        ):
            body[key] = value
        else:
            if not isinstance(body.get("generationConfig"), dict):
                raise ProviderError("Gemini generationConfig must be an object")
            body["generationConfig"][key] = value
    if not isinstance(body.get("generationConfig"), dict):
        raise ProviderError("Gemini generationConfig must be an object")
    generation = body["generationConfig"]
    if "candidateCount" in generation and (
        isinstance(generation["candidateCount"], bool)
        or generation["candidateCount"] != 1
    ):
        raise ProviderError("Gemini requires candidateCount=1 for the agent loop")
    return body


class GeminiDecoder:
    def __init__(self):
        self.parts = []
        self.ids = set()
        self.calls = 0
        self.has_text = False
        self.finish = None
        self.usage = None
        self.output = 0
        self.thoughts = 0

    def feed(self, model_id, chunk, emit):
        if not isinstance(chunk, dict):
            raise ProviderError("invalid Gemini response chunk")
        feedback = chunk.get("promptFeedback") or {}
        reason = feedback.get("blockReason") if isinstance(feedback, dict) else None
        if isinstance(reason, str) and reason != "BLOCK_REASON_UNSPECIFIED":
            raise ProviderError(f"Gemini blocked the prompt: {reason}")
        usage = chunk.get("usageMetadata")
        if isinstance(usage, dict):
            current = self.usage if self.usage is not None else {}
            for src, dst in (
                ("promptTokenCount", "input"),
                ("cachedContentTokenCount", "cached"),
            ):
                value = usage.get(src)
                if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
                    current[dst] = value
            candidates_tokens = usage.get("candidatesTokenCount")
            if (
                isinstance(candidates_tokens, int)
                and not isinstance(candidates_tokens, bool)
                and candidates_tokens >= 0
            ):
                self.output = candidates_tokens
            thought_tokens = usage.get("thoughtsTokenCount")
            if (
                isinstance(thought_tokens, int)
                and not isinstance(thought_tokens, bool)
                and thought_tokens >= 0
            ):
                self.thoughts = thought_tokens
            current["output"] = self.output + self.thoughts
            current.setdefault("input", 0)
            current.setdefault("cached", 0)
            current.setdefault("cached_write", 0)
            self.usage = current
            emit({"type": "usage", "usage": current})
        candidates = chunk.get("candidates")
        if isinstance(candidates, list) and len(candidates) > 1:
            raise ProviderError("Gemini returned multiple candidates")
        candidate = (
            candidates[0]
            if isinstance(candidates, list) and candidates and isinstance(candidates[0], dict)
            else None
        )
        if candidate is None:
            return
        index = candidate.get("index")
        if isinstance(index, int) and not isinstance(index, bool) and index != 0:
            raise ProviderError("Gemini returned an unexpected candidate index")
        content = candidate.get("content")
        parts = content.get("parts") if isinstance(content, dict) else None
        if isinstance(parts, list):
            if self.finish is not None and parts:
                raise ProviderError("Gemini sent content after finishReason")
            for part in parts:
                if not isinstance(part, dict):
                    self.parts.append(part)
                    continue
                text = part.get("text")
                if isinstance(text, str) and text:
                    if part.get("thought") is True:
                        emit({"type": "reasoning", "text": text})
                    else:
                        self.has_text = True
                        emit({"type": "text", "text": text})
                elif part.get("functionCall") is not None:
                    call = part.get("functionCall")
                    if not isinstance(call, dict):
                        raise ProviderError("Gemini function call is not an object")
                    name = call.get("name")
                    if not isinstance(name, str) or not name:
                        raise ProviderError("Gemini function call has no name")
                    if call.get("partialArgs") is not None:
                        raise ProviderError(
                            "Gemini incremental function arguments are not supported"
                        )
                    arguments = call.get("args") if "args" in call else {}
                    if not isinstance(arguments, dict):
                        raise ProviderError("Gemini function arguments must be an object")
                    raw_id = call.get("id")
                    call_id = (
                        raw_id
                        if isinstance(raw_id, str) and raw_id
                        else f"call_{ulid_like()}"
                    )
                    if call_id in self.ids:
                        raise ProviderError("Gemini repeated a function call id")
                    self.ids.add(call_id)
                    emit(
                        {
                            "type": "tool_call",
                            "index": self.calls,
                            "name": name,
                            "id": call_id,
                            "fragment": compact_json(arguments),
                        }
                    )
                    self.calls += 1
                elif part.get("inlineData") is not None or part.get("fileData") is not None:
                    raise ProviderError("Gemini returned unsupported non-text output")
                self.parts.append(part)
            if parts:
                emit(
                    {
                        "type": "reasoning",
                        "text": "",
                        "meta": {
                            "gemini_model": model_id,
                            "gemini_parts": list(self.parts),
                        },
                    }
                )
        reason = candidate.get("finishReason")
        if isinstance(reason, str) and reason != "FINISH_REASON_UNSPECIFIED":
            if reason == "STOP":
                self.finish = "tool_use" if self.calls > 0 else "stop"
            elif reason == "MAX_TOKENS":
                self.finish = "length"
            else:
                raise ProviderError(f"Gemini generation stopped: {reason}")

    def done(self, emit):
        if self.finish is None:
            raise ProviderError(TRUNCATED_STREAM)
        if self.finish != "length" and not self.has_text and self.calls == 0:
            raise ProviderError("Gemini completed without answer text or tool calls")
        emit(
            {
                "type": "done",
                "stop": self.finish,
                "usage": self.usage,
            }
        )


def merged_headers(defaults, extra):
    out = {}
    order = []
    for source in (defaults, extra or {}):
        for name, value in source.items():
            key = name.lower()
            if key not in out:
                order.append(key)
            out[key] = (name, value)
    return {out[key][0]: out[key][1] for key in order}


def http_error_text(status, body):
    text = body.decode("utf-8", errors="replace") if isinstance(body, bytes) else body
    return f"HTTP {status}: {text}"


def open_http(req, timeout):
    try:
        return urllib.request.urlopen(req, timeout=timeout)
    except urllib.error.HTTPError as e:
        try:
            body = e.read()
        except Exception:
            body = b""
        raise ProviderError(http_error_text(e.code, body))
    except Exception as e:
        raise ProviderError(str(e))


def check_cancel(cancel):
    if cancel is not None and cancel.is_set():
        raise ProviderError("interrupted")


def gemini_models(provider):
    base = (provider.get("base_url") or "").rstrip("/")
    url = f"{base}/models"
    defaults = {"User-Agent": f"yak/{VERSION}", "Accept": "application/json"}
    api_key = provider.get("api_key")
    if api_key:
        defaults["x-goog-api-key"] = api_key
    headers = merged_headers(defaults, provider.get("headers"))
    models_by_id = {}
    metadata = {}
    tokens = set()
    page = url
    while True:
        req = urllib.request.Request(page, headers=headers, method="GET")
        resp = open_http(req, 30)
        with resp:
            try:
                value = json.loads(resp.read().decode("utf-8"))
            except Exception as e:
                raise ProviderError(str(e))
        models = value.get("models") if isinstance(value, dict) else None
        if not isinstance(models, list):
            raise ProviderError("no Gemini model list in response")
        for model in models:
            if not isinstance(model, dict):
                continue
            methods = model.get("supportedGenerationMethods")
            if not (
                isinstance(methods, list)
                and any(m == "generateContent" for m in methods)
            ):
                continue
            name = model.get("name")
            if not isinstance(name, str):
                raise ProviderError("Gemini model has no name")
            model_id = name[len("models/") :] if name.startswith("models/") else name
            entry = models_by_id.setdefault(model_id, {"id": model_id})
            window = extract_context_window(model)
            if window is not None:
                entry["context_window"] = window
                metadata[model_id] = {"context_window": window}
            output_limit = positive_int(model.get("outputTokenLimit"))
            if output_limit is not None:
                meta = metadata.setdefault(model_id, {})
                meta["max_output_tokens"] = output_limit
        token = value.get("nextPageToken")
        if not isinstance(token, str) or not token:
            break
        if token in tokens:
            raise ProviderError("Gemini repeated a model-list page token")
        tokens.add(token)
        encoded = urllib.parse.quote(token, safe="-_.~")
        page = f"{url}?pageToken={encoded}"
    save_model_metadata("gemini", metadata)
    return {"url": url, "models": list(models_by_id.values())}


def gemini_stream(rid, params, cancel):
    try:
        provider = params.get("provider") or {}
        request = params.get("request") or {}
        model = provider
        model_id_raw = model.get("model_id", "")
        model_id = model_id_raw.removeprefix("models/")
        if not model_id or not all(
            ch.isascii() and (ch.isalnum() or ch in "-_.") for ch in model_id
        ):
            raise ProviderError(f"invalid Gemini model id '{model_id_raw}'")
        stream = bool(params.get("stream", True))
        base = (model.get("base_url") or "").rstrip("/")
        method = (
            "streamGenerateContent?alt=sse" if stream else "generateContent"
        )
        url = f"{base}/models/{model_id}:{method}"
        defaults = {
            "Content-Type": "application/json",
            "User-Agent": f"yak/{VERSION}",
        }
        if stream:
            defaults["Accept"] = "text/event-stream"
        api_key = model.get("api_key")
        if api_key:
            defaults["x-goog-api-key"] = api_key
        headers = merged_headers(defaults, model.get("headers"))
        body_obj = build_gemini_body(model, request)
        body = compact_json(body_obj).encode("utf-8")
        limit = request.get("max_request_bytes") or 0
        if limit and len(body) > limit:
            raise ProviderError(
                f"request body is {human_bytes(len(body))} (over the {human_bytes(limit)} limit)"
            )
        req = urllib.request.Request(url, data=body, headers=headers, method="POST")

        def emit(event):
            check_cancel(cancel)
            emit_event(rid, event)

        decoder = GeminiDecoder()
        if stream:
            resp = open_http(req, 300)
            with resp:
                saw_done = False
                frame_event = ""
                frame_data = []
                finished = False
                error = None

                def handle_frame(ev, data):
                    nonlocal saw_done, finished, error
                    if finished:
                        return
                    if ev == "error":
                        try:
                            parsed = json.loads(data)
                            message = (
                                parsed.get("error", {}).get("message")
                                if isinstance(parsed, dict)
                                else None
                            )
                        except Exception:
                            message = None
                        error = ProviderError(message or data)
                        finished = True
                        return
                    if data.strip() == "[DONE]" or ev == "message_stop":
                        saw_done = True
                        finished = True
                        return
                    try:
                        chunk = json.loads(data)
                    except Exception as e:
                        error = ProviderError(f"invalid SSE JSON: {e}")
                        finished = True
                        return
                    if not isinstance(chunk, dict):
                        error = ProviderError("invalid SSE JSON: object expected")
                        finished = True
                        return
                    if chunk.get("error") is not None:
                        err = chunk.get("error")
                        if isinstance(err, dict):
                            message = err.get("message")
                            if isinstance(message, str):
                                error = ProviderError(message)
                            else:
                                error = ProviderError(compact_json(err))
                        elif isinstance(err, str):
                            error = ProviderError(err)
                        else:
                            error = ProviderError(compact_json(err))
                        finished = True
                        return
                    kind = (
                        chunk.get("type")
                        if isinstance(chunk.get("type"), str)
                        else ev
                    )
                    if kind in ("response.done", "response.completed", "response.incomplete"):
                        saw_done = True
                        finished = True
                        return
                    if kind in ("response.failed", "error"):
                        resp_obj = chunk.get("response")
                        message = None
                        if isinstance(resp_obj, dict):
                            err = resp_obj.get("error")
                            if isinstance(err, dict):
                                message = err.get("message")
                        if not isinstance(message, str):
                            err = chunk.get("error")
                            if isinstance(err, dict):
                                message = err.get("message")
                        if not isinstance(message, str):
                            message = chunk.get("message")
                        if not isinstance(message, str):
                            message = compact_json(chunk)
                        error = ProviderError(message)
                        finished = True
                        return
                    candidates = chunk.get("candidates")
                    if (
                        isinstance(candidates, list)
                        and candidates
                        and isinstance(candidates[0], dict)
                    ):
                        finish = candidates[0].get("finishReason")
                        if (
                            isinstance(finish, str)
                            and finish
                            and finish != "FINISH_REASON_UNSPECIFIED"
                        ):
                            saw_done = True
                    try:
                        decoder.feed(model_id_raw, chunk, emit)
                    except ProviderError as e:
                        error = e
                        finished = True

                # HTTPResponse is iterable by lines; readline keeps SSE framing.
                while not finished:
                    check_cancel(cancel)
                    raw = resp.readline()
                    if not raw:
                        break
                    line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                    if line == "":
                        if frame_data:
                            handle_frame(frame_event, "\n".join(frame_data))
                        frame_event = ""
                        frame_data = []
                        continue
                    field, _, value = line.partition(":")
                    if value.startswith(" "):
                        value = value[1:]
                    if field == "event":
                        frame_event = value
                    elif field == "data":
                        frame_data.append(value)
                if not finished and frame_data:
                    handle_frame(frame_event, "\n".join(frame_data))
                if error is not None:
                    raise error
                if not saw_done:
                    raise ProviderError(TRUNCATED_STREAM)
        else:
            resp = open_http(req, 300)
            with resp:
                try:
                    value = json.loads(resp.read().decode("utf-8"))
                except Exception as e:
                    raise ProviderError(f"invalid response JSON: {e}")
            decoder.feed(model_id_raw, value, emit)
        decoder.done(emit)
        send({"id": rid, "result": {}})
    except ProviderError as e:
        send({"id": rid, "error": str(e)})
    except Exception as e:
        send({"id": rid, "error": str(e)})
    finally:
        with ACTIVE_STREAMS_LOCK:
            ACTIVE_STREAMS.pop(rid, None)


# --- ChatGPT OAuth and Responses preparation --------------------------------


def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def jwt_payload(token):
    parts = token.split(".")
    if len(parts) < 2:
        return None
    part = parts[1].replace("-", "+").replace("_", "/")
    padding = "=" * ((4 - len(part) % 4) % 4)
    try:
        return json.loads(base64.b64decode(part + padding).decode("utf-8"))
    except Exception:
        return None


def account_id(access):
    payload = jwt_payload(access)
    if not isinstance(payload, dict):
        return None
    claim = payload.get(JWT_AUTH_CLAIM)
    if not isinstance(claim, dict):
        return None
    value = claim.get("chatgpt_account_id")
    return value if isinstance(value, str) else None


def read_auth():
    path = auth_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            text = f.read()
    except FileNotFoundError:
        return {}
    try:
        root = json.loads(text)
    except Exception as e:
        sys.stderr.write(f"Warning: cannot parse {path}: {e}\n")
        return {}
    if not isinstance(root, dict):
        return {}
    out = {}
    for name, value in root.items():
        if not isinstance(value, dict):
            continue
        access = value.get("access")
        refresh = value.get("refresh")
        if not isinstance(access, str) or not isinstance(refresh, str):
            continue
        expires = value.get("expires")
        if not isinstance(expires, int) or isinstance(expires, bool) or expires < 0:
            expires = 0
        out[name] = {"access": access, "refresh": refresh, "expires": expires}
    return out


def write_auth(root):
    write_private_json(auth_path(), root)


def write_token(name, token):
    path = auth_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.loads(f.read())
    except FileNotFoundError:
        root = {}
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} is not an auth table")
    root[name] = {
        "access": token["access"],
        "refresh": token["refresh"],
        "expires": token["expires"],
    }
    write_auth(root)


def remove_token(name):
    path = auth_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            root = json.loads(f.read())
    except FileNotFoundError:
        return
    except Exception as e:
        raise ProviderError(f"{path} does not parse: {e}")
    if isinstance(root, dict):
        root.pop(name, None)
        write_auth(root)


def token_post(form):
    data = form.encode("utf-8")
    req = urllib.request.Request(
        TOKEN_URL,
        data=data,
        headers={
            "Content-Type": "application/x-www-form-urlencoded",
            "Accept": "application/json",
            "User-Agent": f"yak/{VERSION}",
        },
        method="POST",
    )
    try:
        resp = urllib.request.urlopen(req, timeout=30)
    except urllib.error.HTTPError as e:
        status = e.code
        body = e.read().decode("utf-8", errors="replace")
    except Exception as e:
        raise ProviderError(f"token endpoint unreachable: {e}")
    else:
        status = resp.status
        try:
            body = resp.read().decode("utf-8", errors="replace")
        finally:
            resp.close()
    try:
        value = json.loads(body)
    except Exception as e:
        raise ProviderError(f"token response not JSON ({status}): {e}")
    if status >= 400:
        msg = (
            value.get("error")
            if isinstance(value, dict) and isinstance(value.get("error"), str)
            else body
        )
        raise ProviderError(f"token exchange failed (HTTP {status}): {msg}")
    return value


def token_from_response(value):
    if not isinstance(value, dict):
        raise ProviderError("token response must be a JSON object")
    access = value.get("access_token")
    if not isinstance(access, str) or not access:
        raise ProviderError("token response missing access_token")
    refresh = value.get("refresh_token")
    if not isinstance(refresh, str) or not refresh:
        raise ProviderError("token response missing refresh_token")
    expires_in = value.get("expires_in")
    if not isinstance(expires_in, int) or isinstance(expires_in, bool):
        raise ProviderError("no expires_in")
    return {
        "access": access,
        "refresh": refresh,
        "expires": int(time.time()) + max(expires_in - EXPIRY_MARGIN_SECS, 0),
    }


def refresh_token(name, refresh):
    form = (
        "grant_type=refresh_token&client_id="
        + CLIENT_ID
        + "&refresh_token="
        + refresh
    )
    try:
        token = token_from_response(token_post(form))
    except ProviderError as e:
        raise ProviderError(f"refresh failed for '{name}': {e} — run /login again")
    write_token(name, token)
    return token


def access_token(name):
    tokens = read_auth()
    token = tokens.get(name)
    if token is None:
        raise ProviderError(f"no saved ChatGPT login for '{name}' — run /login")
    if token["expires"] > int(time.time()):
        return token["access"]
    refreshed = refresh_token(name, token["refresh"])
    return refreshed["access"]


def codex_headers(name, cache_key=None):
    token = access_token(name)
    account = account_id(token)
    if account is None:
        raise ProviderError(
            "the ChatGPT access token carries no account id — run /login again"
        )
    headers = {
        "Authorization": f"Bearer {token}",
        "chatgpt-account-id": account,
        "OpenAI-Beta": "responses=experimental",
        "originator": "yak",
        "Accept": "text/event-stream",
    }
    if cache_key:
        headers["session-id"] = cache_key
        headers["x-client-request-id"] = cache_key
    return headers


def codex_models(provider):
    name = provider.get("name", "")
    token = access_token(name)
    account = account_id(token)
    if account is None:
        raise ProviderError(
            "the ChatGPT access token carries no account id — run /login again"
        )
    base = (provider.get("base_url") or "").rstrip("/")
    if base.endswith("/responses"):
        base = base[: -len("/responses")]
    if not base.endswith("/codex"):
        base = base + "/codex"
    url = f"{base}/models?client_version={CODEX_CLIENT_VERSION}"
    headers = merged_headers(
        {
            "Authorization": f"Bearer {token}",
            "chatgpt-account-id": account,
            "originator": "codex_cli_rs",
            "Accept": "application/json",
            "User-Agent": f"yak/{VERSION}",
        },
        provider.get("headers"),
    )
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        resp = urllib.request.urlopen(req, timeout=30)
    except urllib.error.HTTPError as e:
        raise ProviderError(f"Codex model catalog returned HTTP {e.code}")
    except Exception as e:
        raise ProviderError(f"Codex model catalog unreachable: {e}")
    with resp:
        try:
            value = json.loads(resp.read().decode("utf-8"))
        except Exception as e:
            raise ProviderError(f"invalid Codex model catalog: {e}")
    models = value.get("models") if isinstance(value, dict) else None
    if not isinstance(models, list):
        raise ProviderError("Codex catalog missing models array")
    visible = []
    metadata = {}
    for model in models:
        if not isinstance(model, dict):
            raise ProviderError("Codex model missing visibility")
        visibility = model.get("visibility")
        if not isinstance(visibility, str):
            raise ProviderError("Codex model missing visibility")
        slug = model.get("slug")
        if not isinstance(slug, str) or not slug:
            raise ProviderError("Codex model missing slug")
        window = extract_context_window(model)
        if window is not None:
            metadata[slug] = {"context_window": window}
        if visibility == "list":
            priority = model.get("priority")
            if not isinstance(priority, int) or isinstance(priority, bool):
                priority = 2**63 - 1
            visible.append((priority, slug))
    visible.sort(key=lambda item: (item[0], item[1]))
    entries = []
    seen = set()
    for _, slug in visible:
        if slug in seen:
            continue
        seen.add(slug)
        entry = {"id": slug}
        window = (metadata.get(slug) or {}).get("context_window")
        if window is not None:
            entry["context_window"] = window
        entries.append(entry)
    save_model_metadata("codex", metadata)
    return {"url": url, "models": entries}


def codex_prepare(provider, cache_key):
    name = provider.get("name", "")
    headers = codex_headers(name, cache_key)
    base = (provider.get("base_url") or "").rstrip("/")
    if base.endswith("/responses"):
        url = base
    elif base.endswith("/codex"):
        url = f"{base}/responses"
    else:
        url = f"{base}/codex/responses"
    return {"url": url, "headers": headers, "force_stream": True}


# OAuth login flow -----------------------------------------------------------


def redirect_uri(port):
    return f"http://127.0.0.1:{port}/auth/callback"


def pkce():
    verifier = b64url(secrets.token_bytes(64))
    challenge = b64url(hashlib.sha256(verifier.encode("ascii")).digest())
    return verifier, challenge


class CallbackServer:
    def __init__(self):
        self.stop = threading.Event()
        self.urls = queue.Queue()
        listener = None
        try:
            listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", 1455))
        except OSError as e:
            if listener is not None:
                listener.close()
            if e.errno != errno.EADDRINUSE:
                raise ProviderError(
                    f"cannot bind port 1455 for the login callback ({e})"
                )
            try:
                listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                listener.bind(("127.0.0.1", 0))
            except OSError as inner:
                if listener is not None:
                    listener.close()
                raise ProviderError(
                    f"cannot bind a loopback port for the login callback ({inner})"
                )
        listener.listen(5)
        listener.settimeout(0.05)
        self.listener = listener
        self.port = listener.getsockname()[1]
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while not self.stop.is_set():
            try:
                conn, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            try:
                conn.settimeout(2.0)
                data = b""
                while b"\r\n" not in data and len(data) < 8192:
                    chunk = conn.recv(1024)
                    if not chunk:
                        break
                    data += chunk
                request_line = data.split(b"\r\n", 1)[0].decode(
                    "utf-8", errors="replace"
                )
                parts = request_line.split()
                path = parts[1] if len(parts) > 1 else ""
                if not path.startswith("/auth/callback") or "?" not in path:
                    conn.sendall(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    continue
                url = f"http://127.0.0.1:{self.port}{path}"
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n"
                    b'<html><body style="font-family: sans-serif; text-align: center; padding-top: 3em">'
                    b"<h2>Sign-in complete.</h2><p>You can close this tab and go back to the terminal.</p></body></html>\n"
                )
                self.urls.put(url)
                return
            finally:
                try:
                    conn.close()
                except OSError:
                    pass

    def close(self):
        self.stop.set()
        try:
            self.listener.close()
        except OSError:
            pass


def start_login_request(redirect):
    verifier, challenge = pkce()
    state = b64url(secrets.token_bytes(32))
    url = (
        f"{AUTHORIZE_URL}?response_type=code&client_id={CLIENT_ID}"
        f"&redirect_uri={redirect}&scope={SCOPE}"
        f"&code_challenge={challenge}&code_challenge_method=S256&state={state}"
        f"&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=yak"
    )
    url = url.replace(" ", "%20")
    return url, verifier, state


def exchange_code(code, verifier, redirect):
    form = (
        "grant_type=authorization_code&client_id="
        + CLIENT_ID
        + "&code="
        + code
        + "&code_verifier="
        + verifier
        + "&redirect_uri="
        + redirect
    )
    return token_from_response(token_post(form))


def complete_login(login, callback_url):
    query = callback_url.split("?", 1)[1] if "?" in callback_url else None
    if query is None:
        raise ProviderError("the callback must be a URL with a query string")
    code = None
    state = None
    error = None
    for pair in query.split("&"):
        if "=" not in pair:
            raise ProviderError("malformed callback query")
        key, value = pair.split("=", 1)
        value = value.replace("%3A", ":").replace("%2F", "/")
        if key == "code":
            code = value
        elif key == "state":
            state = value
        elif key == "error":
            error = value
    if error is not None:
        raise ProviderError(f"authorization failed: {error}")
    if state != login["state"]:
        raise ProviderError("state mismatch — not your login callback")
    if code is None:
        raise ProviderError("callback carried no authorization code")
    return exchange_code(code, login["verifier"], login["redirect_uri"])


def login_start(provider):
    if provider.get("kind") != "codex":
        raise ProviderError(
            f"provider kind '{provider.get('kind')}' does not use OAuth login"
        )
    server = CallbackServer()
    redirect = redirect_uri(server.port)
    url, verifier, state = start_login_request(redirect)
    login_id = b64url(secrets.token_bytes(18))
    entry = {
        "name": provider.get("name", ""),
        "server": server,
        "verifier": verifier,
        "state": state,
        "redirect_uri": redirect,
    }
    with LOGINS_LOCK:
        LOGINS[login_id] = entry
    return {
        "login_id": login_id,
        "url": url,
        "redirect_uri": redirect,
        "auth_file": auth_path(),
    }


def take_login(login_id):
    with LOGINS_LOCK:
        entry = LOGINS.pop(login_id, None)
    if entry is None:
        raise ProviderError("unknown or expired provider login")
    return entry


def cancel_login(login_id):
    with LOGINS_LOCK:
        entry = LOGINS.pop(login_id, None)
    if entry is not None:
        entry["server"].close()


def finish_login(login_id, callback_url):
    entry = take_login(login_id)
    try:
        token = complete_login(entry, callback_url)
        write_token(entry["name"], token)
    finally:
        entry["server"].close()
    return {"status": "done"}


def login_poll(login_id):
    with LOGINS_LOCK:
        entry = LOGINS.get(login_id)
        if entry is None:
            raise ProviderError("unknown or expired provider login")
        try:
            url = entry["server"].urls.get_nowait()
        except queue.Empty:
            return {"status": "pending"}
    # finish_login pops the same entry; the callback thread stopped itself.
    return finish_login(login_id, url)


def provider_model_info(provider):
    kind = provider.get("kind")
    model_id = provider.get("model_id") or ""
    if kind not in ("gemini", "codex"):
        raise ProviderError(f"unsupported provider kind '{kind}'")
    return {"context_window": metadata_window(kind, model_id)}


def provider_presets():
    return {
        "presets": [
            {
                "id": "chatgpt",
                "kind": "codex",
                "base_url": "https://chatgpt.com/backend-api",
                "env": "",
            },
            {
                "id": "google-native",
                "kind": "gemini",
                "base_url": "https://generativelanguage.googleapis.com/v1beta",
                "env": "GEMINI_API_KEY",
            },
        ]
    }


def handle_provider(data):
    rid = data.get("id")
    action = data.get("action")
    params = data.get("params") or {}
    try:
        if action == "presets":
            return reply(rid, provider_presets())
        if action == "model_info":
            return reply(rid, provider_model_info(params.get("provider") or {}))
        if action == "prepare":
            provider = params.get("provider") or {}
            if provider.get("kind") != "codex":
                raise ProviderError(
                    f"provider kind '{provider.get('kind')}' does not use the responses wire"
                )
            return reply(rid, codex_prepare(provider, params.get("cache_key")))
        if action == "models":
            provider = params.get("provider") or {}
            kind = provider.get("kind")
            if kind == "gemini":
                return reply(rid, gemini_models(provider))
            if kind == "codex":
                return reply(rid, codex_models(provider))
            raise ProviderError(f"unsupported provider kind '{kind}'")
        if action == "login_start":
            return reply(rid, login_start(params.get("provider") or {}))
        if action == "login_poll":
            return reply(rid, login_poll(params.get("login_id", "")))
        if action == "login_callback":
            return reply(
                rid,
                finish_login(params.get("login_id", ""), params.get("url", "")),
            )
        if action == "login_cancel":
            cancel_login(params.get("login_id", ""))
            return reply(rid, None)
        if action == "logout":
            provider = params.get("provider") or {}
            if provider.get("kind") == "codex":
                remove_token(provider.get("name", ""))
            return reply(rid, None)
        if action == "stream":
            provider = params.get("provider") or {}
            if provider.get("kind") != "gemini":
                raise ProviderError(
                    f"provider kind '{provider.get('kind')}' does not use native streaming"
                )
            cancel = threading.Event()
            with ACTIVE_STREAMS_LOCK:
                ACTIVE_STREAMS[rid] = cancel
            thread = threading.Thread(
                target=gemini_stream,
                args=(rid, params, cancel),
                daemon=True,
            )
            thread.start()
            return None
        raise ProviderError(f"unknown provider action '{action}'")
    except ProviderError as e:
        fail(rid, e)
    except Exception as e:
        fail(rid, e)


def handle_message(req):
    global VERSION, USER_DIR
    kind = req.get("type")
    if kind == "initialize":
        VERSION = (req.get("params") or {}).get("version", "0")
        USER_DIR = (req.get("params") or {}).get("user_dir") or os.path.expanduser("~/.yak")
        reply(
            req.get("id"),
            {
                "providers": [
                    {"kind": "gemini", "wire": "native", "auth": "api_key"},
                    {
                        "kind": "codex",
                        "wire": "responses",
                        "auth": "oauth",
                        "options": {
                            "force_stream": "true",
                            "strict_null_tools": "true",
                            "disable_mid_convo_effort": "true",
                            "auto_prompt_cache_key": "true",
                        },
                    },
                ]
            },
        )
    elif kind == "provider":
        handle_provider(req)
    elif kind == "interrupt":
        cancelled = req.get("cancelled")
        if isinstance(cancelled, int):
            with ACTIVE_STREAMS_LOCK:
                event = ACTIVE_STREAMS.get(cancelled)
            if event is not None:
                event.set()
    elif kind == "shutdown":
        with ACTIVE_STREAMS_LOCK:
            for event in ACTIVE_STREAMS.values():
                event.set()
        with LOGINS_LOCK:
            ids = list(LOGINS.keys())
        for login_id in ids:
            cancel_login(login_id)
        return False
    return True


def main():
    global VERSION, USER_DIR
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
