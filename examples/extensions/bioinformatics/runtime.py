"""Resident yak protocol over one event loop and a cancellable task per request."""
from __future__ import annotations

import asyncio
import json
import sys
import threading
from pathlib import Path
from typing import Any

from common.api import close_requests
from common.http import UpstreamResponseError, close_client, redact
from registry import MAX_RESULT_BYTES, MAX_RESULT_LINES, Registry

CALL_TIMEOUT = 240
HOST_TIMEOUT = 300
MAX_FRAME_BYTES = 1_048_576

TOOLS = [
    {
        "name": "bioinformatics_search",
        "description": "Find bioinformatics capabilities by name or purpose. Search first, then call a returned provider/tool with its argument schema. Includes provider constraints; no upstream requests. Pages may contain fewer than limit to fit the output budget; continue with next_offset.",
        "tier": "read",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "maxLength": 2000, "default": ""},
                "provider": {"type": ["string", "null"], "default": None},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 8},
                "offset": {"type": "integer", "minimum": 0, "maximum": 1_000_000, "default": 0},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "bioinformatics_call",
        "description": "Call a capability returned by bioinformatics_search using its provider, tool name and arguments. Some capabilities submit sequences or gene identifiers to upstream services; inspect mutating and provider constraints before calling.",
        "tier": "exec",
        "parameters": {
            "type": "object",
            "properties": {
                "provider": {"type": "string"},
                "tool": {"type": "string"},
                "arguments": {"type": "object"},
            },
            "required": ["provider", "tool", "arguments"],
            "additionalProperties": False,
        },
    },
]


def load_config(path: Path) -> dict:
    if not path.exists():
        return {}
    value = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(value, dict) or set(value) - {"providers"}:
        raise ValueError("config.json must be an object with only the optional providers list")
    return value


def result_frame(request_id: int, result: Any) -> dict:
    # A JSON list has segment semantics in yak; encode data as text to preserve it.
    content = json.dumps(result, ensure_ascii=False, indent=2, allow_nan=False)
    if len(content.encode("utf-8")) > MAX_RESULT_BYTES or content.count("\n") >= MAX_RESULT_LINES:
        return {"id": request_id, "error": "result_too_large: no result was returned; reduce limit, narrow the query, or request a smaller sequence/record. No data was saved."}
    frame = {"id": request_id, "result": content}
    if len(json.dumps(frame, ensure_ascii=False).encode("utf-8")) >= MAX_FRAME_BYTES:
        return {"id": request_id, "error": "result_too_large: narrow the query or reduce limit"}
    return frame


def error_message(exc: Exception) -> str:
    # deferred with the registry's models: the initialize handshake never needs pydantic
    from pydantic import ValidationError

    if isinstance(exc, ValidationError):
        errors = [{"field": list(row["loc"]), "message": row["msg"], "type": row["type"]}
                  for row in exc.errors(include_input=False, include_context=False, include_url=False)]
        return "validation_error: " + json.dumps(errors, ensure_ascii=False)[:2000]
    if isinstance(exc, (json.JSONDecodeError, UpstreamResponseError)):
        return "upstream_error: " + redact(str(exc))[:2000]
    if isinstance(exc, ValueError):
        return "validation_error: " + redact(str(exc))[:2000]
    return "upstream_error: " + redact(str(exc))[:2000]


class Resident:
    def __init__(self, registry: Registry, timeout: float = CALL_TIMEOUT) -> None:
        self.registry = registry
        self.timeout = timeout
        self.pending: dict[int, asyncio.Task] = {}

    async def dispatch(self, frame: dict) -> Any:
        if frame.get("type") != "call_tool":
            raise ValueError("unsupported request type")
        args = frame.get("args", {})
        if not isinstance(args, dict):
            raise ValueError("args must be an object")
        name = frame.get("name")
        if name == "bioinformatics_search":
            if set(args) - {"query", "provider", "limit", "offset"}:
                raise ValueError("unknown search arguments")
            return self.registry.search(**args)
        if name == "bioinformatics_call":
            if set(args) != {"provider", "tool", "arguments"}:
                raise ValueError("call requires provider, tool and arguments only")
            return await self.registry.call(**args)
        raise ValueError("unknown plugin tool")

    async def execute(self, frame: dict) -> None:
        request_id = frame["id"]
        try:
            result = await asyncio.wait_for(self.dispatch(frame), timeout=self.timeout)
            reply = result_frame(request_id, result)
        except asyncio.CancelledError:
            return  # The host abandoned this id; no reply is expected.
        except asyncio.TimeoutError:
            reply = {"id": request_id, "error": "timeout: provider call exceeded the plugin deadline"}
        except Exception as exc:
            reply = {"id": request_id, "error": error_message(exc)}
        self.send(reply)

    def send(self, frame: dict) -> None:
        print(json.dumps(frame, ensure_ascii=False, allow_nan=False), flush=True)

    async def run(self) -> None:
        loop = asyncio.get_running_loop()
        incoming: asyncio.Queue = asyncio.Queue()

        def read_stdin() -> None:
            try:
                for line in sys.stdin:
                    try:
                        frame = json.loads(line)
                    except (ValueError, RecursionError):
                        frame = None
                    loop.call_soon_threadsafe(incoming.put_nowait, frame)
            except (UnicodeError, OSError):
                print("bioinformatics: stdin could not be read as UTF-8 protocol data", file=sys.stderr, flush=True)
            except RuntimeError:
                return  # Shutdown completed while stdin was still open.
            finally:
                try:
                    loop.call_soon_threadsafe(incoming.put_nowait, {"type": "shutdown"})
                except RuntimeError:
                    pass

        threading.Thread(target=read_stdin, daemon=True).start()
        try:
            while True:
                frame = await incoming.get()
                if not isinstance(frame, dict):
                    print("bioinformatics: invalid protocol frame", file=sys.stderr, flush=True)
                    continue
                kind = frame.get("type")
                if kind == "shutdown":
                    break
                if kind == "interrupt":
                    cancelled = frame.get("cancelled")
                    if isinstance(cancelled, bool) or not isinstance(cancelled, int):
                        print("bioinformatics: interrupt id must be an integer", file=sys.stderr, flush=True)
                        continue
                    task = self.pending.get(cancelled)
                    if task is not None:
                        task.cancel()
                    continue
                request_id = frame.get("id")
                if isinstance(request_id, bool) or not isinstance(request_id, int):
                    print("bioinformatics: request id must be an integer", file=sys.stderr, flush=True)
                    continue
                if request_id in self.pending:
                    self.send({"id": request_id, "error": "protocol_error: duplicate active request id"})
                    continue
                if kind == "initialize":
                    self.send({"id": request_id, "result": {"tools": TOOLS, "tool_timeout": HOST_TIMEOUT}})
                elif kind == "event":
                    self.send({"id": request_id, "result": None})
                else:
                    task = asyncio.create_task(self.execute(frame))
                    self.pending[request_id] = task
                    task.add_done_callback(lambda done, key=request_id: self.pending.pop(key, None))
        finally:
            tasks = list(self.pending.values())
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            await close_requests()
            await close_client()


def main() -> None:
    try:
        config = load_config(Path(__file__).with_name("config.json"))
        asyncio.run(Resident(Registry(config)).run())
    except (ValueError, OSError) as exc:
        print("bioinformatics: " + redact(str(exc)), file=sys.stderr)
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
