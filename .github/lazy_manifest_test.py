"""Keep lazy tool declarations identical to their Python implementations.

Only literal declarations are read: checking the catalog must not import a
provider, create a client or require the plugin's runtime dependencies.
"""
import ast
import json
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1] / "extensions"
CATALOGS = {
    "bioinformatics/main.yak.json": "bioinformatics/runtime.py",
    "webfetch.yak.json": "webfetch",
    "ls.yak.json": "ls",
    "search.yak.json": "search",
    "jq.yak.json": "jq",
    "session_search/main.yak.json": "session_search/main.py",
    "vector_search/main.yak.json": "vector_search/main.py",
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
        manifest = json.loads((ROOT / "r_stats/main.yak.json").read_text(encoding="utf-8"))
        self.assertTrue(manifest["lazy"]["description"].strip())
        self.assertNotIn("tools", manifest["lazy"])
        self.assertIn("yak-tool: r_stats", (ROOT / "r_stats/main.R").read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
