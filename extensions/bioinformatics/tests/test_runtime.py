"""Offline protocol and integration tests for the resident plugin runtime."""
from __future__ import annotations

import asyncio
import io
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import contextmanager
from pathlib import Path
from unittest import mock

from pydantic import BaseModel, ValidationError

import registry
import runtime
from registry import Registry

PLUGIN_ROOT = Path(__file__).resolve().parents[1]

FAKE_PROVIDER = """\
import os
from pathlib import Path


async def pdb_download_url(pdb_id: str) -> dict:
    return {"pdb_id": pdb_id.upper(), "format": "cif",
            "url": f"https://files.rcsb.org/download/{pdb_id.lower()}.cif"}


async def big_tool() -> str:
    return "x" * 50_000


Path(os.environ["BIOINFO_IMPORTED"]).write_text("imported", encoding="utf-8")
TOOLS = (pdb_download_url, big_tool)
"""

SLOW_PROVIDER = """\
import asyncio
import os
from pathlib import Path


async def slow_tool() -> dict:
    Path(os.environ["BIOINFO_STARTED"]).write_text("started", encoding="utf-8")
    await asyncio.sleep(30)
    return {"slow": True}


async def fast_tool() -> dict:
    return {"fast": True}


TOOLS = (slow_tool, fast_tool)
"""


class FakeRegistry:
    """Record dispatch without importing a real provider."""

    def __init__(self, *, search=None, call=None, fail=False) -> None:
        self.search_calls: list[dict] = []
        self.call_calls: list[tuple[str, str, dict]] = []
        self._search = search or (lambda **kwargs: {"query": kwargs.get("query", ""),
                                                    "results": [], "resources": [],
                                                    "total": 0, "truncated": False})
        self._call = call or self._default_call
        self.fail = fail

    @staticmethod
    async def _default_call(provider: str, tool: str, arguments: dict) -> dict:
        return {"provider": provider, "tool": tool, "arguments": arguments}

    def search(self, **kwargs):
        if self.fail:
            raise AssertionError("search must not run")
        self.search_calls.append(kwargs)
        return self._search(**kwargs)

    async def call(self, provider: str, tool: str, arguments: dict):
        if self.fail:
            raise AssertionError("call must not run")
        self.call_calls.append((provider, tool, arguments))
        return await self._call(provider, tool, arguments)


def line(frame: dict) -> str:
    return json.dumps(frame, ensure_ascii=False) + "\n"


def write_provider(root: Path, source: str) -> Path:
    package = root / "providers"
    package.mkdir(parents=True)
    (package / "__init__.py").write_text("", encoding="utf-8")
    (package / "pdb.py").write_text(source, encoding="utf-8")
    return root


def write_index(root: Path, tools: tuple[str, ...]) -> Path:
    """A minimal pdb index for overlay providers, matching their empty signatures."""
    schema = {"type": "object", "properties": {}, "required": [],
              "additionalProperties": False}
    index = {"format": 1, "providers": [{
        "name": "pdb",
        "tools": [{"name": name, "description": "", "parameters": schema,
                   "mutating": False, "resource_uris": []} for name in tools],
        "resources": [],
    }]}
    path = root / "capabilities.json"
    path.write_text(json.dumps(index, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return path


def harness(config: dict | None = None, *, timeout: float | None = None, overlay: Path | None = None,
            block_mcp: bool = False, main: bool = False,
            index_path: Path | None = None) -> str:
    if main and index_path is not None:
        raise ValueError("runtime.main loads the plugin's default capability index")
    config = {} if config is None else config
    lines = [
        "import asyncio",
        "import sys",
        f"sys.path.insert(0, {str(PLUGIN_ROOT)!r})",
    ]
    if overlay is not None:
        lines.append(f"sys.path.insert(0, {str(overlay)!r})")
    if block_mcp:
        lines += [
            "class _NoMcp:",
            "    def find_spec(self, name, path=None, target=None):",
            "        if name == 'mcp' or name.startswith('mcp.'):",
            "            raise ModuleNotFoundError(name)",
            "sys.meta_path.insert(0, _NoMcp())",
        ]
    lines += ["import registry", "import runtime"]
    if block_mcp:
        lines.append("assert not any(n == 'mcp' or n.startswith('mcp.') for n in sys.modules)")
    if main:
        lines.append("runtime.main()")
    else:
        lines += [
            f"config = {config!r}",
            "timeout = runtime.CALL_TIMEOUT" if timeout is None else f"timeout = {timeout!r}",
        ]
        if index_path is None:
            lines.append("asyncio.run(runtime.Resident(registry.Registry(config), "
                         "timeout=timeout).run())")
        else:
            lines.append("asyncio.run(runtime.Resident("
                         f"registry.Registry(config, index_path={str(index_path)!r}), "
                         "timeout=timeout).run())")
    return "\n".join(lines) + "\n"


class RunningPlugin:
    """Drive one real runtime subprocess over newline-delimited JSON."""

    def __init__(self, code: str, env: dict[str, str] | None = None) -> None:
        environment = os.environ.copy()
        environment["PYTHONDONTWRITEBYTECODE"] = "1"
        environment["PYTHONPATH"] = str(PLUGIN_ROOT)
        if env:
            environment.update(env)
        self.process = subprocess.Popen(
            [sys.executable, "-u", "-c", code],
            cwd=str(PLUGIN_ROOT), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, encoding="utf-8", bufsize=1, env=environment,
        )
        self.stdout: queue.Queue[str] = queue.Queue()
        self.stderr: queue.Queue[str] = queue.Queue()
        self.threads = [
            threading.Thread(target=self._read, args=(self.process.stdout, self.stdout), daemon=True),
            threading.Thread(target=self._read, args=(self.process.stderr, self.stderr), daemon=True),
        ]
        for thread in self.threads:
            thread.start()

    @staticmethod
    def _read(stream, destination: queue.Queue[str]) -> None:
        for line_text in stream:
            destination.put(line_text.rstrip("\n"))

    def send(self, frame: dict) -> None:
        self.send_raw(json.dumps(frame, ensure_ascii=False))

    def send_raw(self, text: str) -> None:
        self.process.stdin.write(text + "\n")
        self.process.stdin.flush()

    def reply(self, timeout: float = 5.0) -> dict:
        try:
            text = self.stdout.get(timeout=timeout)
        except queue.Empty:
            detail = self.stderr_text(0.2)
            raise AssertionError(
                f"no protocol reply; exit={self.process.poll()}; stderr={detail!r}") from None
        return json.loads(text)

    def expect_no_reply(self, timeout: float = 0.3) -> None:
        try:
            text = self.stdout.get(timeout=timeout)
        except queue.Empty:
            if self.process.poll() is not None:
                raise AssertionError(
                    f"plugin exited early; stderr={self.stderr_text(0.2)!r}") from None
            return
        raise AssertionError(f"unexpected protocol reply: {text!r}")

    def stderr_text(self, timeout: float = 1.0) -> str:
        lines: list[str] = []
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            try:
                lines.append(self.stderr.get(timeout=remaining))
            except queue.Empty:
                break
        return "\n".join(lines)

    def wait(self, timeout: float = 5.0) -> int:
        code = self.process.wait(timeout=timeout)
        for thread in self.threads:
            thread.join(timeout=1)
        return code

    def shutdown(self, timeout: float = 5.0) -> int:
        if self.process.poll() is None:
            try:
                self.send({"type": "shutdown"})
            except (BrokenPipeError, ValueError):
                pass
        return self.wait(timeout)

    def close(self) -> None:
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
            try:
                stream.close()
            except (AttributeError, OSError):
                pass


@contextmanager
def running_plugin(code: str, env: dict[str, str] | None = None):
    plugin = RunningPlugin(code, env)
    try:
        yield plugin
    finally:
        plugin.close()


def wait_for_path(path: Path, plugin: RunningPlugin, timeout: float = 3.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            return
        if plugin.process.poll() is not None:
            break
        time.sleep(0.02)
    raise AssertionError(
        f"{path} was not created; exit={plugin.process.poll()}; "
        f"stderr={plugin.stderr_text(0.2)!r}")


class ResultFrameTests(unittest.TestCase):
    def test_limits_match_the_host_contract(self):
        self.assertEqual(runtime.MAX_RESULT_BYTES, 48_000)
        self.assertEqual(runtime.MAX_FRAME_BYTES, 1_048_576)

    def test_result_is_json_text_and_preserves_list_semantics(self):
        frame = runtime.result_frame(7, [{"provider": "pdb"}])
        self.assertEqual(frame["id"], 7)
        self.assertIsInstance(frame["result"], str)
        self.assertEqual(json.loads(frame["result"]), [{"provider": "pdb"}])

    def test_result_over_budget_is_an_error_not_a_truncated_result(self):
        frame = runtime.result_frame(1, "x" * runtime.MAX_RESULT_BYTES)
        self.assertEqual(frame["id"], 1)
        self.assertIn("error", frame)
        self.assertTrue(frame["error"].startswith("result_too_large:"))
        self.assertNotIn("result", frame)

    def test_result_over_the_line_budget_is_an_error(self):
        frame = runtime.result_frame(2, [0] * 1_901)
        self.assertTrue(frame["error"].startswith("result_too_large:"))

    def test_frame_budget_backstop_is_enforced(self):
        with mock.patch.object(runtime, "MAX_RESULT_BYTES", 1_000_000), \
                mock.patch.object(runtime, "MAX_FRAME_BYTES", 100):
            frame = runtime.result_frame(3, "x" * 200)
        self.assertIn("error", frame)
        self.assertIn("narrow the query", frame["error"])

    def test_normal_frame_stays_under_the_byte_cap(self):
        frame = runtime.result_frame(4, {"text": "x" * 1_000})
        self.assertNotIn("error", frame)
        self.assertLess(len(json.dumps(frame, ensure_ascii=False).encode("utf-8")),
                        runtime.MAX_FRAME_BYTES)


class ConfigTests(unittest.TestCase):
    def test_missing_config_means_defaults(self):
        with tempfile.TemporaryDirectory() as scratch:
            self.assertEqual(runtime.load_config(Path(scratch) / "missing.json"), {})

    def test_valid_config_is_returned(self):
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / "config.json"
            path.write_text('{"providers": ["pdb"]}', encoding="utf-8")
            self.assertEqual(runtime.load_config(path), {"providers": ["pdb"]})

    def test_malformed_config_is_rejected(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            cases = {
                "broken.json": "{",
                "list.json": "[]",
                "extra.json": '{"providers": ["pdb"], "unknown": true}',
            }
            for name, content in cases.items():
                with self.subTest(name=name):
                    path = root / name
                    path.write_text(content, encoding="utf-8")
                    with self.assertRaises(ValueError):
                        runtime.load_config(path)
            with self.assertRaises(ValueError):
                registry.Registry({"providers": "pdb"})


class NativeInventoryTests(unittest.TestCase):
    def test_all_providers_and_tools_are_reachable_through_search_pages(self):
        index = Registry()
        rows = []
        offset = 0
        while True:
            result = index.search(limit=registry.MAX_LIMIT, offset=offset)
            self.assertEqual(result["total"], 357)
            rows.extend(result["results"])
            if result["next_offset"] is None:
                break
            self.assertGreater(result["next_offset"], offset)
            offset = result["next_offset"]
        self.assertEqual(len(registry.PROVIDERS), 74)
        self.assertEqual(len(rows), 357)
        self.assertEqual({row["provider"] for row in rows}, set(registry.PROVIDERS))


class ErrorMessageTests(unittest.TestCase):
    def test_validation_error_names_each_field(self):
        class Value(BaseModel):
            number: int

        try:
            Value(number="not a number")
        except ValidationError as exc:
            message = runtime.error_message(exc)
        else:
            self.fail("expected a validation error")
        self.assertTrue(message.startswith("validation_error: "))
        rows = json.loads(message.split(": ", 1)[1])
        self.assertEqual(rows[0]["field"], ["number"])
        self.assertEqual(rows[0]["type"], "int_parsing")

    def test_value_error_is_a_validation_error_with_redaction(self):
        message = runtime.error_message(ValueError("failed api_key=secret"))
        self.assertEqual(message, "validation_error: failed api_key=REDACTED")
        self.assertNotIn("secret", message)

    def test_other_errors_are_upstream_errors(self):
        self.assertEqual(runtime.error_message(RuntimeError("connection lost")),
                         "upstream_error: connection lost")


class DispatchTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.registry = FakeRegistry()
        self.resident = runtime.Resident(self.registry)

    async def test_search_dispatches_valid_arguments(self):
        result = await self.resident.dispatch({
            "type": "call_tool", "name": "bioinformatics_search",
            "args": {"query": "pdb", "provider": "pdb", "limit": 2},
        })
        self.assertEqual(result["query"], "pdb")
        self.assertEqual(self.registry.search_calls,
                         [{"query": "pdb", "provider": "pdb", "limit": 2}])

    async def test_call_dispatches_the_exact_triple(self):
        result = await self.resident.dispatch({
            "type": "call_tool", "name": "bioinformatics_call",
            "args": {"provider": "pdb", "tool": "pdb_download_url",
                     "arguments": {"pdb_id": "4HHB"}},
        })
        self.assertEqual(result["tool"], "pdb_download_url")
        self.assertEqual(self.registry.call_calls,
                         [("pdb", "pdb_download_url", {"pdb_id": "4HHB"})])

    async def test_unknown_search_arguments_are_rejected(self):
        with self.assertRaises(ValueError):
            await self.resident.dispatch({
                "type": "call_tool", "name": "bioinformatics_search",
                "args": {"bogus": 1},
            })
        self.assertEqual(self.registry.search_calls, [])

    async def test_call_requires_only_provider_tool_and_arguments(self):
        for args in (
            {"provider": "pdb", "tool": "pdb_download_url"},
            {"provider": "pdb", "tool": "pdb_download_url", "arguments": {}, "extra": 1},
        ):
            with self.subTest(args=args), self.assertRaises(ValueError):
                await self.resident.dispatch({
                    "type": "call_tool", "name": "bioinformatics_call", "args": args,
                })
        self.assertEqual(self.registry.call_calls, [])

    async def test_unknown_tool_and_bad_frame_shape_are_rejected(self):
        cases = [
            {"type": "call_tool", "name": "no_such_tool", "args": {}},
            {"type": "other", "name": "bioinformatics_search", "args": {}},
            {"type": "call_tool", "name": "bioinformatics_search", "args": []},
        ]
        for frame in cases:
            with self.subTest(frame=frame), self.assertRaises(ValueError):
                await self.resident.dispatch(frame)
        self.assertEqual(self.registry.search_calls, [])
        self.assertEqual(self.registry.call_calls, [])


class ExecuteTests(unittest.IsolatedAsyncioTestCase):
    def capture(self):
        replies: list[dict] = []
        resident = runtime.Resident(FakeRegistry(), timeout=1)
        resident.send = replies.append
        return resident, replies

    async def test_successful_execution_sends_a_json_text_result(self):
        resident, replies = self.capture()
        await resident.execute({
            "id": 3, "type": "call_tool", "name": "bioinformatics_search", "args": {},
        })
        self.assertEqual(replies[0]["id"], 3)
        self.assertIsInstance(replies[0]["result"], str)
        self.assertEqual(json.loads(replies[0]["result"])["results"], [])

    async def test_value_error_is_reported_as_a_validation_error(self):
        async def reject(provider, tool, arguments):
            raise ValueError("bad arguments")

        resident = runtime.Resident(FakeRegistry(call=reject), timeout=1)
        replies: list[dict] = []
        resident.send = replies.append
        await resident.execute({
            "id": 4, "type": "call_tool", "name": "bioinformatics_call",
            "args": {"provider": "pdb", "tool": "pdb_download_url", "arguments": {}},
        })
        self.assertTrue(replies[0]["error"].startswith("validation_error: "))

    async def test_upstream_error_is_reported_without_leaking_the_exception_class(self):
        async def fail(provider, tool, arguments):
            raise RuntimeError("upstream is down")

        resident = runtime.Resident(FakeRegistry(call=fail), timeout=1)
        replies: list[dict] = []
        resident.send = replies.append
        await resident.execute({
            "id": 5, "type": "call_tool", "name": "bioinformatics_call",
            "args": {"provider": "pdb", "tool": "pdb_download_url", "arguments": {}},
        })
        self.assertEqual(replies[0]["error"], "upstream_error: upstream is down")

    async def test_per_call_timeout_returns_an_error(self):
        async def slow(provider, tool, arguments):
            await asyncio.sleep(30)
            return {}

        resident = runtime.Resident(FakeRegistry(call=slow), timeout=0.05)
        replies: list[dict] = []
        resident.send = replies.append
        await resident.execute({
            "id": 6, "type": "call_tool", "name": "bioinformatics_call",
            "args": {"provider": "pdb", "tool": "pdb_download_url", "arguments": {}},
        })
        self.assertEqual(replies[0]["id"], 6)
        self.assertTrue(replies[0]["error"].startswith("timeout:"))

    async def test_cancelled_execution_sends_no_reply(self):
        started = asyncio.Event()

        async def slow(provider, tool, arguments):
            started.set()
            await asyncio.sleep(30)
            return {}

        resident = runtime.Resident(FakeRegistry(call=slow), timeout=30)
        replies: list[dict] = []
        resident.send = replies.append
        task = asyncio.create_task(resident.execute({
            "id": 7, "type": "call_tool", "name": "bioinformatics_call",
            "args": {"provider": "pdb", "tool": "pdb_download_url", "arguments": {}},
        }))
        await asyncio.wait_for(started.wait(), timeout=1)
        task.cancel()
        await task
        self.assertEqual(replies, [])


class RunTests(unittest.IsolatedAsyncioTestCase):
    async def run_plugin(self, text: str, registry_instance: FakeRegistry | None = None):
        resident = runtime.Resident(registry_instance or FakeRegistry())
        stdout, stderr = io.StringIO(), io.StringIO()
        close = mock.AsyncMock()
        with mock.patch.object(sys, "stdin", io.StringIO(text)), \
                mock.patch.object(sys, "stdout", stdout), \
                mock.patch.object(sys, "stderr", stderr), \
                mock.patch.object(runtime, "close_client", close):
            await resident.run()
        return stdout.getvalue(), stderr.getvalue(), close

    async def test_initialize_does_not_touch_the_registry_and_shutdown_cleans_up(self):
        output, _, close = await self.run_plugin(
            line({"id": 1, "type": "initialize", "v": 1, "params": {}})
            + line({"type": "shutdown"}),
            FakeRegistry(fail=True),
        )
        replies = [json.loads(row) for row in output.splitlines()]
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0]["id"], 1)
        self.assertEqual([tool["name"] for tool in replies[0]["result"]["tools"]],
                         ["bioinformatics_search", "bioinformatics_call"])
        self.assertEqual(replies[0]["result"]["tool_timeout"], runtime.HOST_TIMEOUT)
        close.assert_awaited_once()

    async def test_eof_acts_as_shutdown_and_cleans_up(self):
        output, _, close = await self.run_plugin(
            line({"id": 1, "type": "initialize", "v": 1, "params": {}}))
        replies = [json.loads(row) for row in output.splitlines()]
        self.assertEqual([reply["id"] for reply in replies], [1])
        close.assert_awaited_once()

    async def test_invalid_frames_and_non_integer_ids_are_diagnosed(self):
        output, errors, _ = await self.run_plugin(
            "not json\n"
            + line({"id": "eight", "type": "initialize"})
            + line({"id": True, "type": "initialize"})
            + line({"id": 1, "type": "initialize"})
            + line({"type": "shutdown"}))
        replies = [json.loads(row) for row in output.splitlines()]
        self.assertEqual([reply["id"] for reply in replies], [1])
        self.assertIn("invalid protocol frame", errors)
        self.assertEqual(errors.count("request id must be an integer"), 2)

    async def test_duplicate_active_id_is_answered_with_a_protocol_error(self):
        async def blocked(provider, tool, arguments):
            await asyncio.Event().wait()
            return {}

        output, _, _ = await self.run_plugin(
            line({"id": 5, "type": "call_tool", "name": "bioinformatics_call",
                  "args": {"provider": "pdb", "tool": "pdb_download_url",
                           "arguments": {}}})
            + line({"id": 5, "type": "initialize"})
            + line({"type": "shutdown"}),
            FakeRegistry(call=blocked),
        )
        replies = [json.loads(row) for row in output.splitlines()]
        self.assertEqual(len(replies), 1)
        self.assertIn("duplicate active request id", replies[0]["error"])


class RuntimeProcessTests(unittest.TestCase):
    def test_initialize_is_lazy_and_search_uses_the_capability_index(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            overlay = write_provider(root / "overlay", FAKE_PROVIDER)
            index = write_index(root, ("pdb_download_url", "big_tool"))
            imported = root / "imported"
            with running_plugin(harness(overlay=overlay, index_path=index),
                                {"BIOINFO_IMPORTED": str(imported)}) as plugin:
                plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
                reply = plugin.reply()
                self.assertEqual([tool["name"] for tool in reply["result"]["tools"]],
                                 ["bioinformatics_search", "bioinformatics_call"])
                self.assertFalse(imported.exists(),
                                 "initialize imported a provider")

                plugin.send({"id": 2, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_search",
                             "args": {"query": "download", "provider": "pdb", "limit": 5}})
                search = json.loads(plugin.reply()["result"])
                self.assertIn("pdb_download_url",
                              [row["name"] for row in search["results"]])
                self.assertFalse(imported.exists(),
                                 "search imported the provider instead of using the index")

                plugin.send({"id": 3, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_call",
                             "args": {"provider": "pdb", "tool": "pdb_download_url",
                                      "arguments": {"pdb_id": "4hhb"}}})
                result = json.loads(plugin.reply()["result"])
                self.assertEqual(result["pdb_id"], "4HHB")
                self.assertEqual(result["url"],
                                 "https://files.rcsb.org/download/4hhb.cif")
                self.assertTrue(imported.exists(), "the call did not import the provider")

                plugin.send({"id": 4, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_call",
                             "args": {"provider": "pdb", "tool": "big_tool", "arguments": {}}})
                large = plugin.reply()
                self.assertTrue(large["error"].startswith("result_too_large:"))
                self.assertEqual(plugin.shutdown(), 0)

    def test_real_pdb_download_url_works_without_the_mcp_package(self):
        with running_plugin(harness(main=True, block_mcp=True)) as plugin:
            plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
            self.assertEqual(plugin.reply()["id"], 1)

            plugin.send({"id": 2, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_search",
                         "args": {"query": "pdb_download_url", "provider": "pdb"}})
            search = json.loads(plugin.reply()["result"])
            self.assertIn("pdb_download_url",
                          [row["name"] for row in search["results"]])

            plugin.send({"id": 3, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_call",
                         "args": {"provider": "pdb", "tool": "pdb_download_url",
                                  "arguments": {"pdb_id": "4hhb"}}})
            result = json.loads(plugin.reply()["result"])
            self.assertEqual(result["url"],
                             "https://files.rcsb.org/download/4hhb.cif")

            plugin.send({"id": 4, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_call",
                         "args": {"provider": "pdb", "tool": "pdb_download_url",
                                  "arguments": {"pdb_id": "4hhb", "format": "mmcif"}}})
            self.assertTrue(plugin.reply()["error"].startswith("validation_error:"))
            self.assertEqual(plugin.shutdown(), 0)

    def test_disabled_provider_and_argument_validation(self):
        with running_plugin(harness({"providers": ["pdb"]})) as plugin:
            plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
            plugin.reply()

            plugin.send({"id": 2, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_search", "args": {}})
            search = json.loads(plugin.reply()["result"])
            self.assertEqual({row["provider"] for row in search["results"]}, {"pdb"})
            self.assertEqual([row["uri"] for row in search["resources"]],
                             ["pdb://search-scopes"])

            plugin.send({"id": 3, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_search",
                         "args": {"provider": "uniprot"}})
            self.assertTrue(plugin.reply()["error"].startswith("validation_error:"))

            plugin.send({"id": 4, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_call",
                         "args": {"provider": "uniprot", "tool": "uniprot_entry",
                                  "arguments": {"accession": "P69905"}}})
            self.assertTrue(plugin.reply()["error"].startswith("validation_error:"))

            plugin.send({"id": 5, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_call",
                         "args": {"provider": "pdb", "tool": "pdb_search",
                                  "arguments": {"query": "x", "max_results": 101}}})
            self.assertTrue(plugin.reply()["error"].startswith("validation_error:"))

            plugin.send({"id": 6, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_call",
                         "args": {"provider": "pdb", "tool": "pdb_search",
                                  "arguments": {"query": "x", "bogus": 1}}})
            self.assertTrue(plugin.reply()["error"].startswith("validation_error:"))

            plugin.send({"id": 7, "type": "call_tool", "v": 1,
                         "name": "bioinformatics_call",
                         "args": {"provider": "pdb", "tool": "no_such_tool",
                                  "arguments": {}}})
            self.assertTrue(plugin.reply()["error"].startswith("validation_error:"))
            self.assertEqual(plugin.shutdown(), 0)

    def test_timeout_returns_an_error_and_the_next_call_survives(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            overlay = write_provider(root / "overlay", SLOW_PROVIDER)
            index = write_index(root, ("slow_tool", "fast_tool"))
            started = root / "started"
            with running_plugin(harness({"providers": ["pdb"]}, timeout=0.2,
                                        overlay=overlay, index_path=index),
                                {"BIOINFO_STARTED": str(started)}) as plugin:
                plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
                plugin.reply()

                plugin.send({"id": 2, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_call",
                             "args": {"provider": "pdb", "tool": "slow_tool",
                                      "arguments": {}}})
                self.assertTrue(plugin.reply(timeout=2)["error"].startswith("timeout:"))

                plugin.send({"id": 3, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_call",
                             "args": {"provider": "pdb", "tool": "fast_tool",
                                      "arguments": {}}})
                self.assertEqual(json.loads(plugin.reply()["result"]), {"fast": True})
                self.assertEqual(plugin.shutdown(), 0)

    def test_interrupt_cancels_a_running_call_and_the_next_call_survives(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            overlay = write_provider(root / "overlay", SLOW_PROVIDER)
            index = write_index(root, ("slow_tool", "fast_tool"))
            started = root / "started"
            with running_plugin(harness({"providers": ["pdb"]}, timeout=60,
                                        overlay=overlay, index_path=index),
                                {"BIOINFO_STARTED": str(started)}) as plugin:
                plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
                plugin.reply()

                plugin.send({"id": 2, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_call",
                             "args": {"provider": "pdb", "tool": "slow_tool",
                                      "arguments": {}}})
                wait_for_path(started, plugin)
                plugin.send({"type": "interrupt", "v": 1, "cancelled": 2})

                plugin.send({"id": 3, "type": "call_tool", "v": 1,
                             "name": "bioinformatics_call",
                             "args": {"provider": "pdb", "tool": "fast_tool",
                                      "arguments": {}}})
                reply = plugin.reply(timeout=2)
                self.assertEqual(reply["id"], 3)
                self.assertEqual(json.loads(reply["result"]), {"fast": True})
                plugin.expect_no_reply(0.3)
                self.assertEqual(plugin.shutdown(), 0)

    def test_invalid_frames_and_non_integer_ids_are_diagnosed(self):
        with running_plugin(harness({"providers": ["pdb"]})) as plugin:
            plugin.send_raw("not json")
            plugin.send({"id": "eight", "type": "initialize"})
            plugin.send({"id": True, "type": "initialize"})
            plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
            self.assertEqual(plugin.reply()["id"], 1)
            errors = plugin.stderr_text(timeout=1)
            self.assertIn("invalid protocol frame", errors)
            self.assertEqual(errors.count("request id must be an integer"), 2)
            self.assertEqual(plugin.shutdown(), 0)

    def test_eof_and_explicit_shutdown_exit_cleanly(self):
        with running_plugin(harness({"providers": ["pdb"]})) as plugin:
            plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
            plugin.reply()
            plugin.process.stdin.close()
            self.assertEqual(plugin.wait(), 0)

        with running_plugin(harness({"providers": ["pdb"]})) as plugin:
            plugin.send({"id": 1, "type": "initialize", "v": 1, "params": {}})
            plugin.reply()
            self.assertEqual(plugin.shutdown(), 0)

    def test_malformed_config_exits_nonzero(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            (root / "runtime.py").write_text(
                (PLUGIN_ROOT / "runtime.py").read_text(encoding="utf-8"), encoding="utf-8")
            environment = os.environ.copy()
            environment["PYTHONPATH"] = str(PLUGIN_ROOT)
            environment["PYTHONDONTWRITEBYTECODE"] = "1"
            cases = {
                '{"providers": ["pdb"], "unknown": true}':
                    "only the optional providers list",
                "{": "Expecting",
            }
            for content, expected in cases.items():
                with self.subTest(content=content):
                    (root / "config.json").write_text(content, encoding="utf-8")
                    result = subprocess.run(
                        [sys.executable, "-u", str(root / "runtime.py")],
                        cwd=root, env=environment, capture_output=True, text=True,
                        timeout=10,
                    )
                    self.assertEqual(result.returncode, 1)
                    self.assertTrue(result.stderr.startswith("bioinformatics: "))
                    self.assertIn(expected, result.stderr)
                    self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
