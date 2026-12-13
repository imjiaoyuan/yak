"""Exercise the shipped bioinformatics plugin through a real yak and local model mock."""
from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import shutil
import site
import subprocess
import sys
import tempfile
import threading


class Model(http.server.BaseHTTPRequestHandler):
    requests: list[dict] = []

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.requests.append(body)
        round_number = len(self.requests)
        if round_number == 1:
            name, arguments = ("extension_search", {"query": "bioinformatics"})
            delta = {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                      "function": {"name": name, "arguments": json.dumps(arguments)}}]}
            reason = "tool_calls"
        elif round_number == 2:
            name = "extension_call"
            arguments = {"plugin": "bioinformatics", "tool": "bioinformatics_search",
                         "args": {"query": "pdb_download_url", "limit": 100}}
            delta = {"tool_calls": [{"index": 0, "id": "call_2", "type": "function",
                                      "function": {"name": name, "arguments": json.dumps(arguments)}}]}
            reason = "tool_calls"
        elif round_number == 3:
            name = "extension_call"
            arguments = {"plugin": "bioinformatics", "tool": "bioinformatics_call",
                         "args": {"provider": "pdb", "tool": "pdb_download_url",
                                  "arguments": {"pdb_id": "4HHB"}}}
            delta = {"tool_calls": [{"index": 0, "id": "call_3", "type": "function",
                                      "function": {"name": name, "arguments": json.dumps(arguments)}}]}
            reason = "tool_calls"
        else:
            delta, reason = {"content": "bioinformatics host smoke passed"}, "stop"
        chunks = [{"choices": [{"index": 0, "delta": delta}]},
                  {"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for chunk in chunks:
            self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def main() -> None:
    binary = str(Path(sys.argv[1]).resolve())
    source = Path(__file__).resolve().parents[1] / "extensions/bioinformatics"
    with tempfile.TemporaryDirectory(prefix="yak bioinformatics ") as scratch:
        root = Path(scratch).resolve()
        user = root / "user with spaces"
        plugin = user / "extensions/bioinformatics"
        shutil.copytree(source, plugin, ignore=shutil.ignore_patterns(".venv", "__pycache__", ".pytest_cache", "tests"))
        subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(plugin / ".venv")], check=True, timeout=30)
        python = plugin / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        locations = subprocess.run([str(python), "-c", "import json, site; print(json.dumps(site.getsitepackages()))"],
                                   capture_output=True, text=True, check=True, timeout=10)
        packages = Path(json.loads(locations.stdout)[-1])
        packages.mkdir(parents=True, exist_ok=True)
        (packages / "test-dependencies.pth").write_text("\n".join(site.getsitepackages()) + "\n", encoding="utf-8")
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            config = {"providers": {"mock": {"kind": "openai-compat", "api_key": "test",
                                            "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                                            "models": ["test"]}}, "models": {"default": "mock/test"}}
            (user / "config.json").write_text(json.dumps(config), encoding="utf-8")
            environment = dict(os.environ, YAK_USER_PATH=str(user), PYTHONUTF8="1")
            environment.pop("PYTHONPATH", None)
            try:
                result = subprocess.run([binary, "--no-session", "--json", "Find and call pdb_download_url for 4HHB"],
                                        cwd=root, env=environment, stdin=subprocess.DEVNULL,
                                        capture_output=True, text=True, encoding="utf-8", timeout=60)
            finally:
                server.shutdown()
                thread.join(timeout=5)
        assert result.returncode == 0, result.stderr
        assert "bioinformatics host smoke passed" in result.stdout, result.stdout
        assert len(Model.requests) == 4, len(Model.requests)
        for index, request in enumerate(Model.requests, 1):
            names = {row["function"]["name"] for row in request["tools"]}
            assert {"extension_search", "extension_call"} <= names, (index, names)
            assert not {"bioinformatics_search", "bioinformatics_call"} & names, \
                (index, names, "lazy plugin tools must stay out of every request")
        catalog = [row for row in Model.requests[1]["messages"] if row["role"] == "tool"]
        assert catalog and "bioinformatics_search" in catalog[-1]["content"], catalog
        search = [row for row in Model.requests[2]["messages"] if row["role"] == "tool"]
        assert search and "pdb_download_url" in search[-1]["content"], search
        calls = [row for row in Model.requests[3]["messages"] if row["role"] == "tool"]
        assert calls and "https://files.rcsb.org/download/4hhb.cif" in calls[-1]["content"], calls
    print("bioinformatics host e2e passed (lazy catalog, nested calls, local call, paths with spaces, shutdown)")


if __name__ == "__main__":
    main()
