"""Regression checks for the generated capability index and lazy runtime imports."""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import build_index
import capabilities
from catalog import PROVIDERS
from registry import Registry
from tests.test_inventory import EXPECTED_MUTATING, EXPECTED_RESOURCES, EXPECTED_TOOLS

PLUGIN_ROOT = Path(__file__).resolve().parents[1]


class IndexParityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.index = capabilities.build()

    def test_checked_in_index_matches_generated_providers(self):
        self.assertEqual(capabilities.dumps(self.index),
                         capabilities.INDEX_PATH.read_text(encoding="utf-8"))
        self.assertEqual(build_index.main(["--check"]), 0)

    def test_index_is_reproducible(self):
        self.assertEqual(capabilities.dumps(capabilities.build()),
                         capabilities.dumps(self.index))

    def test_index_preserves_the_complete_inventory(self):
        self.assertEqual([provider["name"] for provider in self.index["providers"]],
                         list(PROVIDERS))
        for provider in self.index["providers"]:
            name = provider["name"]
            with self.subTest(provider=name):
                self.assertEqual(tuple(tool["name"] for tool in provider["tools"]),
                                 EXPECTED_TOOLS[name])
                self.assertEqual(tuple(resource["uri"] for resource in provider["resources"]),
                                 EXPECTED_RESOURCES[name])
        self.assertEqual(sum(len(provider["tools"]) for provider in self.index["providers"]), 357)
        self.assertEqual(sum(len(provider["resources"]) for provider in self.index["providers"]), 59)
        mutating = {(provider["name"], tool["name"]) for provider in self.index["providers"]
                    for tool in provider["tools"] if tool["mutating"]}
        self.assertEqual(mutating, EXPECTED_MUTATING)

    def test_indexed_schemas_are_self_contained(self):
        for provider in self.index["providers"]:
            for tool in provider["tools"]:
                schema = tool["parameters"]
                with self.subTest(provider=provider["name"], tool=tool["name"]):
                    self.assertEqual(schema["type"], "object")
                    self.assertFalse(schema["additionalProperties"])
                    self.assertNotIn("$ref", json.dumps(schema))
                    self.assertNotIn("$defs", json.dumps(schema))
                    for name, property_schema in schema["properties"].items():
                        if name not in schema.get("required", []):
                            self.assertIn("default", property_schema)


class RuntimeImportTests(unittest.TestCase):
    def run_python(self, code: str) -> subprocess.CompletedProcess:
        environment = os.environ.copy()
        environment["PYTHONPATH"] = str(PLUGIN_ROOT)
        environment["PYTHONDONTWRITEBYTECODE"] = "1"
        return subprocess.run([sys.executable, "-c", code], cwd=str(PLUGIN_ROOT),
                              capture_output=True, text=True, env=environment, timeout=60)

    def test_search_imports_no_provider_modules_or_pydantic(self):
        result = self.run_python(
            "import sys\n"
            "from registry import Registry\n"
            "page = Registry().search('gene', limit=8)\n"
            "assert page['total'] > 0\n"
            "assert 'pydantic' not in sys.modules\n"
            "assert not [name for name in sys.modules\n"
            "            if name == 'providers' or name.startswith('providers.')]\n")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_call_imports_only_the_selected_provider_and_its_model(self):
        result = self.run_python(
            "import asyncio\n"
            "import sys\n"
            "from registry import Registry\n"
            "registry = Registry({'providers': ['pdb', 'uniprot']})\n"
            "result = asyncio.run(registry.call('pdb', 'pdb_download_url',\n"
            "                                   {'pdb_id': '4HHB'}))\n"
            "assert result['pdb_id'] == '4HHB'\n"
            "loaded = {name for name in sys.modules\n"
            "          if name == 'providers' or name.startswith('providers.')}\n"
            "assert loaded == {'providers', 'providers.pdb'}, loaded\n"
            "assert 'pydantic' in sys.modules\n")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_an_unknown_tool_is_rejected_without_importing_the_provider(self):
        result = self.run_python(
            "import asyncio\n"
            "import sys\n"
            "from registry import Registry\n"
            "registry = Registry({'providers': ['pdb']})\n"
            "try:\n"
            "    asyncio.run(registry.call('pdb', 'no_such_tool', {}))\n"
            "except ValueError as exc:\n"
            "    assert 'unknown tool' in str(exc), exc\n"
            "else:\n"
            "    raise AssertionError('unknown tool was accepted')\n"
            "assert not [name for name in sys.modules\n"
            "            if name == 'providers' or name.startswith('providers.')]\n"
            "assert 'pydantic' not in sys.modules\n")
        self.assertEqual(result.returncode, 0, result.stderr)


class IndexFailureTests(unittest.TestCase):
    def test_a_missing_index_is_an_explicit_error(self):
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / "capabilities.json"
            registry = Registry({"providers": ["pdb"]}, index_path=path)
            with self.assertRaisesRegex(ValueError, "cannot read capability index"):
                registry.search()

    def test_stale_or_corrupt_indexes_are_rejected(self):
        cases = {
            "broken.json": "{",
            "format.json": json.dumps({"format": 99, "providers": []}),
            "shape.json": json.dumps({"format": 1, "providers": [{"name": "pdb"}]}),
            "unknown.json": json.dumps({"format": 1, "providers": [
                {"name": "pdb", "tools": [], "resources": []},
                {"name": "missing", "tools": [], "resources": []}]}),
            "content.json": json.dumps({"format": 1, "providers": [
                {"name": "pdb", "tools": [], "resources": [
                    {"uri": "pdb://x", "content": ["not", "str", "or", "dict"]}]}]}),
        }
        with tempfile.TemporaryDirectory() as scratch:
            for name, content in cases.items():
                with self.subTest(name=name):
                    path = Path(scratch) / name
                    path.write_text(content, encoding="utf-8")
                    registry = Registry({"providers": ["pdb"]}, index_path=path)
                    with self.assertRaises(ValueError):
                        registry.search()

    def test_an_index_missing_an_enabled_provider_says_how_to_fix_it(self):
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / "capabilities.json"
            path.write_text(capabilities.dumps(capabilities.build(["pdb"])), encoding="utf-8")
            registry = Registry({"providers": ["pdb", "uniprot"]}, index_path=path)
            with self.assertRaisesRegex(ValueError, "build_index.py"):
                registry.search()


if __name__ == "__main__":
    unittest.main()
