#!/usr/bin/env python3
"""Gemini provider plugin: native wire streaming with pre-stream retries."""

import base64
import http.client
import json
import os
import random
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

REQUEST_MAX_RETRIES = 4
CONNECTION_MAX_RETRIES = 6
REQUEST_BASE_DELAY = 1.0
REQUEST_MAX_DELAY = 30.0
CONNECTION_BASE_DELAY = 5.0
CONNECTION_MAX_DELAY = 60.0
SLEEP_SLICE = 0.25

TRUNCATED_STREAM = (
    "stream ended without a completion marker ([DONE] / message_stop / "
    "response.done / response.completed / response.incomplete / native "
    "finishReason) — the answer may be truncated"
)

CLIENT_ONLY_OPTIONS = {
    "context_window",
    "thinking_levels",
    "thinking_style",
    "thinking_live",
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

GEMINI_STATIC_WINDOWS = (
    ("gemini-2.5", 1048576),
    ("gemini-2.0", 1048576),
    ("gemini-1.5-pro", 2097152),
    ("gemini-1.5", 1048576),
)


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


def metadata_path():
    return os.path.join(user_dir(), "extensions", "providers", "gemini_metadata.json")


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
            budget = 0 if reasoning == "none" else THINKING_BUDGET.get(reasoning)
            if budget is not None:
                budget = min(budget, 32768 if model_id.startswith("gemini-2.5-pro") else 24576)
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


def parse_retry_after(value):
    if not isinstance(value, str):
        return None
    try:
        seconds = int(value.strip())
    except ValueError:
        return None
    return seconds if seconds >= 0 else None


def backoff_delay(attempt, connection):
    if connection:
        base, cap = CONNECTION_BASE_DELAY, CONNECTION_MAX_DELAY
    else:
        base, cap = REQUEST_BASE_DELAY, REQUEST_MAX_DELAY
    plain = min(base * (2 ** (attempt - 1)), cap)
    return max(plain * (0.9 + 0.2 * random.random()), 0.05)


def check_cancel(cancel):
    if cancel is not None and cancel.is_set():
        raise ProviderError("interrupted")


def sleep_interruptible(delay, cancel):
    deadline = time.monotonic() + delay
    while True:
        check_cancel(cancel)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        time.sleep(min(SLEEP_SLICE, remaining))


def open_http(req, timeout, cancel=None):
    connection_attempts = 0
    response_attempts = 0
    while True:
        check_cancel(cancel)
        try:
            return urllib.request.urlopen(req, timeout=timeout)
        except urllib.error.HTTPError as e:
            status = e.code
            try:
                body = e.read()
            except Exception:
                body = b""
            finally:
                try:
                    e.close()
                except Exception:
                    pass
            message = http_error_text(status, body)
            try:
                retry_header = e.headers.get("Retry-After") if e.headers else None
            except Exception:
                retry_header = None
            # 408 is the server giving up on a request it accepted: the
            # same retry shape as a 5xx, as in core/http.rs
            if status == 408 or status == 429 or 500 <= status <= 599:
                response_attempts += 1
                if response_attempts > REQUEST_MAX_RETRIES:
                    raise ProviderError(message)
                retry_after = parse_retry_after(retry_header)
                if retry_after is not None:
                    delay = min(float(retry_after), REQUEST_MAX_DELAY)
                else:
                    delay = backoff_delay(response_attempts, False)
                sleep_interruptible(delay, cancel)
                continue
            raise ProviderError(message)
        except (urllib.error.URLError, OSError, http.client.HTTPException) as e:
            connection_attempts += 1
            if connection_attempts > CONNECTION_MAX_RETRIES:
                raise ProviderError(str(e))
            sleep_interruptible(
                backoff_delay(connection_attempts, True), cancel
            )
            continue
        except ProviderError:
            raise
        except Exception as e:
            raise ProviderError(str(e))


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
            resp = open_http(req, 300, cancel)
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
            resp = open_http(req, 300, cancel)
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


def provider_model_info(provider):
    kind = provider.get("kind")
    if kind != "gemini":
        raise ProviderError(f"unsupported provider kind '{kind}'")
    model_id = provider.get("model_id") or ""
    return {"context_window": metadata_window("gemini", model_id)}


def handle_provider(data):
    rid = data.get("id")
    action = data.get("action")
    params = data.get("params") or {}
    try:
        if action == "model_info":
            return reply(rid, provider_model_info(params.get("provider") or {}))
        if action == "models":
            provider = params.get("provider") or {}
            kind = provider.get("kind")
            if kind == "gemini":
                return reply(rid, gemini_models(provider))
            raise ProviderError(f"unsupported provider kind '{kind}'")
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
        USER_DIR = (req.get("params") or {}).get("user_dir") or os.path.expanduser(
            "~/.yak"
        )
        reply(
            req.get("id"),
            {
                "providers": [
                    {
                        "kind": "gemini",
                        "wire": "native",
                    }
                ],
                "commands": [],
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
        return False
    return True


def main():
    global VERSION, USER_DIR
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
