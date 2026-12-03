"""Regression checks for transport boundaries and a real standalone bootstrap."""
from __future__ import annotations

import asyncio
import io
import json
import os
from pathlib import Path
import queue
import shutil
import site
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import AsyncMock, patch

import httpx

from common import api
from common.http import UpstreamResponseError
from registry import Registry
import runtime

ROOT = Path(__file__).resolve().parents[1]


class LifecycleTests(unittest.IsolatedAsyncioTestCase):
    async def test_invalid_interrupt_ids_do_not_drop_other_requests(self):
        messages = [{"type": "interrupt", "cancelled": value} for value in (True, [], {}, None)]
        messages.append({"id": 2, "type": "initialize"})
        output = io.StringIO()
        with patch.object(sys, "stdin", io.StringIO("\n".join(json.dumps(m) for m in messages))), \
                patch.object(sys, "stdout", output), patch.object(sys, "stderr", io.StringIO()):
            await asyncio.wait_for(runtime.Resident(Registry()).run(), 3)
        self.assertEqual(json.loads(output.getvalue())["id"], 2)

    async def test_shutdown_does_not_cancel_unrelated_event_loop_tasks(self):
        other = asyncio.create_task(asyncio.sleep(10))
        try:
            with patch.object(sys, "stdin", io.StringIO("")):
                await asyncio.wait_for(runtime.Resident(Registry()).run(), 3)
            self.assertFalse(other.cancelled())
            self.assertFalse(other.done())
        finally:
            other.cancel()
            await asyncio.gather(other, return_exceptions=True)

    async def test_stdin_read_failure_still_shuts_down(self):
        class BrokenInput:
            def __iter__(self):
                raise UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid byte")
        errors = io.StringIO()
        with patch.object(sys, "stdin", BrokenInput()), patch.object(sys, "stderr", errors):
            await asyncio.wait_for(runtime.Resident(Registry()).run(), 3)
        self.assertIn("stdin could not be read", errors.getvalue())

    async def test_json_post_does_not_opt_into_retries_implicitly(self):
        response = httpx.Response(200, json={}, request=httpx.Request("POST", "https://example.org"))
        with patch.object(api, "request", AsyncMock(return_value=response)) as request:
            await api.json_response("https://example.org", body={"genes": ["TP53"]})
            self.assertFalse(request.call_args.kwargs["retryable"])
            await api.json_response("https://example.org", body={}, retryable=True)
            self.assertTrue(request.call_args.kwargs["retryable"])

    async def test_tighter_response_bound_does_not_reuse_larger_cached_response(self):
        api._cache.clear()
        response = httpx.Response(200, json={}, request=httpx.Request("GET", "https://example.org"))
        try:
            with patch.object(api, "request", AsyncMock(return_value=response)) as request:
                await api.json_response("https://example.org", max_bytes=8000)
                await api.json_response("https://example.org", max_bytes=80)
                self.assertEqual(request.await_count, 2)
        finally:
            await api.close_requests()

    def test_upstream_payload_errors_are_not_input_errors(self):
        for exc in (json.JSONDecodeError("invalid JSON", "x", 0), UpstreamResponseError("too large")):
            self.assertTrue(runtime.error_message(exc).startswith("upstream_error:"))


class StandaloneBootstrapTests(unittest.TestCase):
    def test_real_local_venv_starts_main_outside_the_source_repository(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve() / "bioinformatics plugin"
            shutil.copytree(ROOT, root, ignore=shutil.ignore_patterns(".venv", "__pycache__", ".pytest_cache", "tests"))
            created = subprocess.run(
                [sys.executable, "-m", "venv", "--without-pip", str(root / ".venv")],
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(created.returncode, 0, created.stderr)
            python = root / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
            locations = subprocess.run(
                [str(python), "-c", "import json, site; print(json.dumps(site.getsitepackages()))"],
                capture_output=True, text=True, check=True, timeout=10,
            )
            # Explicitly provision the test runner's installed dependencies, including
            # those installed only in an outer plugin venv. No pip/network needed.
            packages = Path(json.loads(locations.stdout)[-1])
            packages.mkdir(parents=True, exist_ok=True)
            (packages / "test-dependencies.pth").write_text(
                "\n".join(site.getsitepackages()) + "\n", encoding="utf-8")
            environment = os.environ.copy()
            environment.pop("PYTHONPATH", None)
            environment["PYTHONUTF8"] = "1"
            process = subprocess.Popen(
                [sys.executable, "-u", str(root / "main.py")], cwd=scratch, env=environment,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, encoding="utf-8",
            )
            replies: queue.Queue = queue.Queue()
            errors: list[str] = []
            def read_output():
                for line in process.stdout:
                    replies.put(line)
                replies.put(None)
            def read_errors():
                for line in process.stderr:
                    errors.append(line)
            reader = threading.Thread(target=read_output, daemon=True)
            error_reader = threading.Thread(target=read_errors, daemon=True)
            reader.start()
            error_reader.start()
            try:
                for frame in (
                    {"id": 1, "type": "initialize"},
                    {"id": 2, "type": "call_tool", "name": "bioinformatics_search", "args": {
                        "query": "enrichr_submit_genes", "limit": 1}},
                    {"id": 3, "type": "call_tool", "name": "bioinformatics_call", "args": {
                        "provider": "cncb", "tool": "cncb_database_catalog", "arguments": {}}},
                    {"id": 4, "type": "call_tool", "name": "bioinformatics_search", "args": {
                        "limit": 1, "offset": 356}},
                    {"id": 5, "type": "call_tool", "name": "bioinformatics_call", "args": {
                        "provider": "pdb", "tool": "pdb_download_url", "arguments": {"pdb_id": "4HHB"}}},
                ):
                    process.stdin.write(json.dumps(frame) + "\n")
                    process.stdin.flush()
                    try:
                        line = replies.get(timeout=30)
                    except queue.Empty:
                        self.fail(f"No reply for frame {frame['id']}; exit={process.poll()}; stderr={''.join(errors)}")
                    if line is None:
                        error_reader.join(timeout=2)
                        self.fail(f"Plugin closed stdout for frame {frame['id']}; exit={process.poll()}; stderr={''.join(errors)}")
                    reply = json.loads(line)
                    self.assertEqual(reply["id"], frame["id"])
                    self.assertIsNone(process.poll(), "Bootstrap parent exited while the resident was still active")
                    self.assertIn("result", reply)
                    if frame["id"] == 2:
                        match = json.loads(reply["result"])["results"][0]
                        self.assertEqual(match["name"], "enrichr_submit_genes")
                        self.assertTrue(match["mutating"])
                    elif frame["id"] == 3:
                        self.assertEqual(json.loads(reply["result"])["organization"], "CNCB-NGDC")
                    elif frame["id"] == 4:
                        page = json.loads(reply["result"])
                        self.assertEqual(page["total"], 357)
                        self.assertEqual(page["offset"], 356)
                        self.assertEqual(len(page["results"]), 1)
                        self.assertFalse(page["truncated"])
                self.assertIn("4HHB", reply["result"])
                process.stdin.write('{"type":"shutdown"}\n')
                process.stdin.flush()
                self.assertEqual(process.wait(timeout=10), 0)
                error_reader.join(timeout=2)
                self.assertEqual("".join(errors), "")
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)
                reader.join(timeout=2)
                error_reader.join(timeout=2)
                for stream in (process.stdin, process.stdout, process.stderr):
                    stream.close()


if __name__ == "__main__":
    unittest.main()
