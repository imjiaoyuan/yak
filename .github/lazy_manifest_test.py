"""Keep lazy tool declarations identical to their Python implementations.

Only literal declarations are read: checking the catalog must not import a
provider, create a client or require the plugin's runtime dependencies.
"""
import ast
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1] / "extensions"
CATALOGS = {
    "bioinformatics/main.yak.json": "bioinformatics/runtime.py",
    "webfetch.yak.json": "webfetch",
    "ls.yak.json": "ls",
    "search.yak.json": "search",
    "jq.yak.json": "jq",
    "session_search.yak.json": "session_search.py",
    "vector_search.yak.json": "vector_search.py",
    "kernel.yak.json": "kernel.py",
    "bash_bg.yak.json": "bash_bg.py",
    "session_log.yak.json": "session_log.py",
}


def declared_tools(path):
    constants = {}

    class Resolve(ast.NodeTransformer):
        def visit_Name(self, node):
            if node.id in constants and isinstance(constants[node.id], str):
                return ast.copy_location(ast.Constant(constants[node.id]), node)
            return node

    for node in ast.parse(path.read_text(encoding="utf-8")).body:
        if not isinstance(node, ast.Assign) or len(node.targets) != 1:
            continue
        target = node.targets[0]
        if not isinstance(target, ast.Name):
            continue
        try:
            value = ast.literal_eval(Resolve().visit(node.value))
        except (ValueError, TypeError):
            continue
        constants[target.id] = value
    if "TOOLS" in constants:
        return constants["TOOLS"]
    return [constants["TOOL"]]


class LazyManifestTests(unittest.TestCase):
    def test_resident_catalogs_match_runtime_tool_declarations(self):
        for manifest, source in CATALOGS.items():
            with self.subTest(plugin=manifest):
                catalog = json.loads((ROOT / manifest).read_text(encoding="utf-8"))
                self.assertTrue(catalog["lazy"]["description"].strip())
                self.assertEqual(catalog["lazy"]["tools"], declared_tools(ROOT / source))

    def test_r_script_catalog_uses_its_header_as_source_of_truth(self):
        manifest = json.loads((ROOT / "r_stats.yak.json").read_text(encoding="utf-8"))
        self.assertTrue(manifest["lazy"]["description"].strip())
        self.assertNotIn("tools", manifest["lazy"])
        self.assertIn("yak-tool: r_stats", (ROOT / "r_stats.R").read_text(encoding="utf-8"))

    def test_new_lazy_python_plugins_advertise_only_their_declared_tools(self):
        # the handshake is the runtime side of the manifest contract: no
        # extra commands, events, system text, skills or gate may appear.
        for manifest, source in (
            ("kernel.yak.json", "kernel.py"),
            ("bash_bg.yak.json", "bash_bg.py"),
            ("session_log.yak.json", "session_log.py"),
        ):
            with self.subTest(plugin=manifest), tempfile.TemporaryDirectory() as scratch:
                root = Path(scratch)
                user = root / "user"
                user.mkdir()
                work = root / "work"
                work.mkdir()
                proc = subprocess.Popen(
                    [sys.executable, str(ROOT / source)],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE, text=True, encoding="utf-8")
                try:
                    proc.stdin.write(json.dumps({
                        "id": 1, "type": "initialize", "v": 1,
                        "params": {"version": "test", "cwd": str(work),
                                   "user_dir": str(user)},
                    }) + "\n")
                    proc.stdin.flush()
                    reply = json.loads(proc.stdout.readline())
                    self.assertNotIn("error", reply)
                    result = reply["result"]
                    proc.stdin.write('{"type": "shutdown"}\n')
                    proc.stdin.flush()
                    proc.stdin.close()
                    proc.wait(timeout=10)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
                    if proc.stdout is not None:
                        proc.stdout.close()
                    if proc.stderr is not None:
                        proc.stderr.close()
                declared = json.loads((ROOT / manifest).read_text(encoding="utf-8"))
                self.assertEqual(result["tools"], declared["lazy"]["tools"])
                self.assertEqual(result["context_fields"], {
                    "kernel.py": ["cwd", "images"],
                    "bash_bg.py": ["cwd"],
                    "session_log.py": ["thread"],
                }[source])
                self.assertEqual(result.get("commands", []), [])
                self.assertEqual(result.get("events", []), [])
                self.assertIsNone(result.get("system"))
                self.assertEqual(result.get("skills", []), [])
                self.assertFalse(result.get("gate", False))


if __name__ == "__main__":
    unittest.main()
