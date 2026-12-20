#!/usr/bin/env python3
"""Measure isolated startup and request sizes against a local SSE mock.

Usage: python .github/efficiency_bench.py target/release/yak --plugins memory kernel bash_bg
Results are local timings and UTF-8 byte counts, not provider token or billing estimates.
"""

import argparse
import http.server
import json
import math
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]


def compact_bytes(value):
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


def install_plugins(destination, names, eager):
    destination.mkdir()
    for name in names:
        source = ROOT / "extensions" / name
        if not source.exists():
            source = source.with_suffix(".py")
        if not source.exists():
            raise ValueError(f"unknown bundled plugin: {name}")
        target = destination / source.name
        if source.is_dir():
            shutil.copytree(source, target, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
            sidecar = target / "main.yak.json"
        else:
            shutil.copy2(source, target)
            sidecar = target.with_suffix(".yak.json")
            original = source.with_suffix(".yak.json")
            if original.exists():
                shutil.copy2(original, sidecar)
        if eager and sidecar.exists():
            manifest = json.loads(sidecar.read_text(encoding="utf-8"))
            manifest.pop("lazy", None)
            sidecar.write_text(json.dumps(manifest), encoding="utf-8")
    shutil.copytree(ROOT / "extensions" / "_learning", destination / "_learning",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))


def check(binary, samples, plugins):
    observations = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(raw)
            observations.append((time.perf_counter(), len(raw), body))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for chunk in [
                {"choices": [{"index": 0, "delta": {"content": "OK"}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ]:
                self.wfile.write(b"data: " + json.dumps(chunk).encode("utf-8") + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    rows = []
    try:
        with tempfile.TemporaryDirectory(prefix="yak-efficiency-") as scratch:
            scenarios = [("core", [], False)]
            if plugins:
                scenarios.extend([("plugins", plugins, False), ("plugins_eager", plugins, True)])
            for scenario, names, eager in scenarios:
                first_request, total, sizes = [], [], []
                for sample in range(samples):
                    root = Path(scratch) / f"{len(rows)}-{sample:04d}"
                    user, project = root / "user", root / "project"
                    user.mkdir(parents=True)
                    project.mkdir()
                    home = root / "home"
                    home.mkdir()
                    (project / ".git").mkdir()
                    if names:
                        install_plugins(user / "extensions", names, eager)
                    (user / "config.json").write_text(json.dumps({
                        "providers": {"mock": {
                            "kind": "openai-compat",
                            "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                            "api_key": "local-mock-only", "models": ["m"],
                        }},
                        "models": {"default": "mock/m"},
                    }), encoding="utf-8")
                    env = dict(os.environ, YAK_USER_PATH=str(user), HOME=str(home), USERPROFILE=str(home))
                    for key in ("YAK_MODEL", "YAK_EVOLVE_REVIEW", "YAK_SUBAGENT_DEPTH",
                                "http_proxy", "https_proxy", "all_proxy",
                                "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
                        env.pop(key, None)
                    env["NO_PROXY"] = env["no_proxy"] = "127.0.0.1,localhost"
                    before = len(observations)
                    start = time.perf_counter()
                    result = subprocess.run(
                        [binary, "--json", "--no-session", "Reply OK without tools."],
                        cwd=project, env=env, stdin=subprocess.DEVNULL,
                        capture_output=True, text=True, encoding="utf-8", timeout=30,
                    )
                    stop = time.perf_counter()
                    if result.returncode or any(
                        "extension '" in line and "' failed:" in line
                        for line in result.stderr.splitlines()
                    ):
                        raise RuntimeError(result.stderr or result.stdout)
                    if len(observations) != before + 1:
                        raise AssertionError(f"expected one mock request: {result.stdout}")
                    events = [json.loads(line) for line in result.stdout.splitlines()]
                    if not any(event.get("type") == "result" for event in events):
                        raise AssertionError(f"missing result event: {result.stdout}")
                    received, wire_bytes, body = observations[-1]
                    first_request.append((received - start) * 1000)
                    total.append((stop - start) * 1000)
                    sizes.append({
                        "request_bytes": wire_bytes,
                        "tool_schema_bytes": compact_bytes(body.get("tools", [])),
                        "system_content_bytes": sum(
                            len(str(message.get("content", "")).encode("utf-8"))
                            for message in body.get("messages", []) if message.get("role") == "system"
                        ),
                        "tool_count": len(body.get("tools", [])),
                    })
                if any(size != sizes[0] for size in sizes):
                    raise AssertionError(f"request sizes vary in {scenario}: {sizes}")
                rows.append({
                    "scenario": scenario, "samples": samples,
                    "first_request_median_ms": round(statistics.median(first_request), 3),
                    "first_request_p95_ms": round(sorted(first_request)[math.ceil(samples * .95) - 1], 3),
                    "process_total_median_ms": round(statistics.median(total), 3),
                    **sizes[0],
                })
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print(json.dumps({"binary": binary, "plugins": plugins, "results": rows}, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", help="freshly built yak executable")
    parser.add_argument("--samples", type=int, default=7, help="fresh processes per scenario (default: 7)")
    parser.add_argument("--plugins", nargs="*", default=["memory", "kernel", "bash_bg"],
                        help="trusted bundled plugins; an empty list measures core only")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    if any(Path(name).name != name or name in (".", "..", "_learning") for name in args.plugins):
        parser.error("--plugins expects bundled plugin names, not paths")
    check(str(Path(args.binary).resolve()), args.samples, args.plugins)
