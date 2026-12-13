"""Offline tests for the lazy provider registry."""
from __future__ import annotations

import importlib.util
import sys
import tempfile
import types
import unittest
from pathlib import Path
from typing import Annotated, Any, Literal
from unittest import mock

from pydantic import Field, ValidationError

import capabilities
import registry
from registry import PROVIDERS, Registry

CALLS: list[tuple[str, str, dict[str, Any]]] = []
RESOURCE_CALLS: list[str] = []
SLICE = ("pdb", "uniprot", "ncbi")


async def pdb_search(query: str, max_results: Annotated[int, Field(ge=1, le=100)] = 20) -> dict:
    """Search RCSB PDB by text query."""
    CALLS.append(("pdb", "pdb_search", {"query": query, "max_results": max_results}))
    return {"provider": "pdb", "name": "pdb_search",
            "arguments": {"query": query, "max_results": max_results}}


async def pdb_entry(pdb_id: str) -> dict:
    """Get structured metadata for a PDB entry."""
    CALLS.append(("pdb", "pdb_entry", {"pdb_id": pdb_id}))
    return {"provider": "pdb", "name": "pdb_entry", "arguments": {"pdb_id": pdb_id}}


async def pdb_lookup(identifier: str) -> dict:
    """Look up a shared identifier in PDB."""
    CALLS.append(("pdb", "shared_lookup", {"identifier": identifier}))
    return {"provider": "pdb", "name": "shared_lookup", "arguments": {"identifier": identifier}}


pdb_lookup.__name__ = "shared_lookup"


async def uniprot_search(query: str, limit: Annotated[int, Field(ge=1, le=100)] = 20,
                         cursor: str | None = None) -> dict:
    """Search UniProtKB and return a next-page link."""
    CALLS.append(("uniprot", "uniprot_search", {"query": query, "limit": limit, "cursor": cursor}))
    return {"provider": "uniprot", "name": "uniprot_search",
            "arguments": {"query": query, "limit": limit, "cursor": cursor}}


async def uniprot_mapping_submit(ids: list[str], from_database: str = "GeneID") -> dict:
    """Submit an identifier mapping job."""
    CALLS.append(("uniprot", "uniprot_mapping_submit",
                  {"ids": ids, "from_database": from_database}))
    return {"provider": "uniprot", "name": "uniprot_mapping_submit",
            "arguments": {"ids": ids, "from_database": from_database}}


async def uniprot_declared_write(value: str) -> dict:
    """Change a value declared as mutating."""
    CALLS.append(("uniprot", "uniprot_declared_write", {"value": value}))
    return {"provider": "uniprot", "name": "uniprot_declared_write", "arguments": {"value": value}}


async def uniprot_lookup(identifier: str) -> dict:
    """Look up a shared identifier in UniProt."""
    CALLS.append(("uniprot", "shared_lookup", {"identifier": identifier}))
    return {"provider": "uniprot", "name": "shared_lookup", "arguments": {"identifier": identifier}}


uniprot_lookup.__name__ = "shared_lookup"


async def ncbi_search(database: Literal["pubmed", "protein"], query: str) -> dict:
    """Search NCBI Entrez databases."""
    CALLS.append(("ncbi", "ncbi_search", {"database": database, "query": query}))
    return {"provider": "ncbi", "name": "ncbi_search",
            "arguments": {"database": database, "query": query}}


async def blast_submit(sequence: str) -> dict:
    """Submit a BLAST search job."""
    CALLS.append(("ncbi", "blast_submit", {"sequence": sequence}))
    return {"provider": "ncbi", "name": "blast_submit", "arguments": {"sequence": sequence}}


def pdb_resource() -> str:
    RESOURCE_CALLS.append("pdb")
    return "PDB search scopes and download formats"


def uniprot_resource() -> dict:
    RESOURCE_CALLS.append("uniprot")
    return {"resource": "uniprot://databases", "id_mapping": "GeneID to UniProtKB"}


def ncbi_resource() -> str:
    RESOURCE_CALLS.append("ncbi")
    return "NCBI Entrez databases such as pubmed and protein"


def bad_resource() -> list:
    return ["this resource return type is not supported"]


def fake_modules() -> list[types.ModuleType]:
    pdb = types.ModuleType("providers.pdb")
    pdb.TOOLS = (pdb_search, pdb_entry, pdb_lookup)
    pdb.RESOURCES = (("pdb://search-scopes", pdb_resource),)

    uniprot = types.ModuleType("providers.uniprot")
    uniprot.TOOLS = (uniprot_search, uniprot_mapping_submit, uniprot_declared_write, uniprot_lookup)
    uniprot.RESOURCES = (("uniprot://databases", uniprot_resource),)
    uniprot.MUTATING = ("uniprot_declared_write", "uniprot_mapping_submit")

    ncbi = types.ModuleType("providers.ncbi")
    ncbi.TOOLS = (ncbi_search, blast_submit)
    ncbi.RESOURCES = (("ncbi://databases", ncbi_resource),)
    ncbi.MUTATING = ("blast_submit",)
    return [pdb, uniprot, ncbi]


class ProviderModules:
    """Install fake provider modules and restore whatever was in sys.modules."""

    def setUp(self) -> None:
        super().setUp()
        CALLS.clear()
        RESOURCE_CALLS.clear()
        self._saved = {name: module for name, module in sys.modules.items()
                       if name == "providers" or name.startswith("providers.")}
        for name in self._saved:
            del sys.modules[name]
        self.install(*fake_modules())
        self._scratch = tempfile.TemporaryDirectory()
        self.index_path = Path(self._scratch.name) / "capabilities.json"
        self.index_path.write_text(capabilities.dumps(capabilities.build(SLICE)),
                                   encoding="utf-8")
        RESOURCE_CALLS.clear()  # Later searches must serve docs from the artifact.

    def install(self, *modules: types.ModuleType) -> None:
        package = types.ModuleType("providers")
        package.__path__ = []
        sys.modules["providers"] = package
        for module in modules:
            sys.modules[module.__name__] = module

    def tearDown(self) -> None:
        self._scratch.cleanup()
        for name in [name for name in sys.modules
                     if name == "providers" or name.startswith("providers.")]:
            del sys.modules[name]
        sys.modules.update(self._saved)
        super().tearDown()

    def build_registry(self) -> Registry:
        """Fake modules exist only for these three providers, so select them explicitly."""
        return Registry({"providers": list(SLICE)}, index_path=self.index_path)


def row(result: dict, provider: str, name: str) -> dict:
    for candidate in result["results"]:
        if candidate["provider"] == provider and candidate["name"] == name:
            return candidate
    raise AssertionError(f"{provider}/{name} is missing from {result['results']!r}")


class ConfigTests(unittest.TestCase):
    def test_defaults_to_every_catalog_provider(self):
        self.assertEqual(Registry().providers, PROVIDERS)
        self.assertEqual(len(PROVIDERS), 74)
        self.assertEqual(len(set(PROVIDERS)), len(PROVIDERS))

    def test_custom_subset_keeps_config_order(self):
        self.assertEqual(Registry({"providers": ["ncbi", "pdb"]}).providers, ("ncbi", "pdb"))

    def test_invalid_configs_are_rejected_early(self):
        configs = [
            [],
            {"providers": "pdb"},
            {"providers": []},
            {"providers": ["pdb", 3]},
            {"providers": ["pdb", "pdb"]},
            {"providers": ["ensembl_unknown"]},
        ]
        for config in configs:
            with self.subTest(config=config), self.assertRaises(ValueError):
                Registry(config)

    def test_unknown_provider_lists_the_choices(self):
        with self.assertRaisesRegex(ValueError, "uniprot, pdb"):
            Registry({"providers": ["missing"]})

    def test_default_registry_does_not_import_providers(self):
        with mock.patch.object(registry, "import_module", wraps=registry.import_module) as load:
            instance = Registry()
            self.assertEqual(instance.providers, PROVIDERS)
            load.assert_not_called()


class SearchTests(ProviderModules, unittest.TestCase):
    def setUp(self):
        super().setUp()
        self.registry = self.build_registry()

    def test_empty_query_returns_tools_with_full_metadata(self):
        result = self.registry.search(limit=registry.MAX_LIMIT)
        self.assertEqual(result["total"], len(result["results"]))
        self.assertEqual(result["offset"], 0)
        self.assertFalse(result["truncated"])
        self.assertEqual({candidate["provider"] for candidate in result["results"]},
                         {"pdb", "uniprot", "ncbi"})
        candidate = row(result, "pdb", "pdb_search")
        self.assertEqual(candidate["description"], "Search RCSB PDB by text query.")
        self.assertFalse(candidate["mutating"])
        self.assertEqual(candidate["resource_uris"], ["pdb://search-scopes"])
        self.assertEqual({entry["uri"] for entry in result["resources"]},
                         {"pdb://search-scopes", "uniprot://databases", "ncbi://databases"})

    def test_parameters_are_the_argument_object_with_bounds(self):
        schema = row(self.registry.search("pdb_search"), "pdb", "pdb_search")["parameters"]
        self.assertEqual(schema["type"], "object")
        self.assertEqual(schema["required"], ["query"])
        self.assertFalse(schema["additionalProperties"])
        self.assertEqual(schema["properties"]["max_results"]["type"], "integer")
        self.assertEqual(schema["properties"]["max_results"]["minimum"], 1)
        self.assertEqual(schema["properties"]["max_results"]["maximum"], 100)
        self.assertEqual(schema["properties"]["max_results"]["default"], 20)

    def test_parameters_preserve_enums_and_optional_defaults(self):
        ncbi = row(self.registry.search("ncbi_search"), "ncbi", "ncbi_search")
        self.assertEqual(ncbi["parameters"]["properties"]["database"]["enum"],
                         ["pubmed", "protein"])
        uniprot = row(self.registry.search("uniprot_search"), "uniprot", "uniprot_search")
        self.assertEqual(uniprot["parameters"]["required"], ["query"])
        self.assertNotIn("cursor", uniprot["parameters"]["required"])
        self.assertEqual(uniprot["parameters"]["properties"]["cursor"]["default"], None)

    def test_mutating_tools_come_from_provider_declarations(self):
        rows = {(candidate["provider"], candidate["name"]): candidate
                for candidate in self.registry.search(limit=registry.MAX_LIMIT)["results"]}
        self.assertTrue(rows[("uniprot", "uniprot_declared_write")]["mutating"])
        self.assertTrue(rows[("uniprot", "uniprot_mapping_submit")]["mutating"])
        self.assertTrue(rows[("ncbi", "blast_submit")]["mutating"])
        self.assertFalse(rows[("pdb", "pdb_search")]["mutating"])

    def test_query_without_matches_returns_no_resources_without_a_filter(self):
        result = self.registry.search("no-such-keyword")
        self.assertEqual(result["results"], [])
        self.assertEqual(result["total"], 0)
        self.assertEqual(result["resources"], [])

    def test_explicit_provider_returns_docs_even_without_matches(self):
        result = self.registry.search("no-such-keyword", provider="pdb")
        self.assertEqual(result["results"], [])
        self.assertEqual([entry["uri"] for entry in result["resources"]],
                         ["pdb://search-scopes"])

    def test_resources_follow_the_returned_providers(self):
        result = self.registry.search(limit=1)
        self.assertEqual(len(result["results"]), 1)
        self.assertTrue(result["truncated"])
        provider = result["results"][0]["provider"]
        self.assertEqual([entry["provider"] for entry in result["resources"]], [provider])

    def test_resources_are_not_repeated_for_every_row(self):
        result = self.registry.search("pdb", limit=registry.MAX_LIMIT)
        uris = [entry["uri"] for entry in result["resources"]]
        self.assertEqual(len(uris), len(set(uris)))
        for candidate in result["results"]:
            self.assertEqual(candidate["resource_uris"], ["pdb://search-scopes"])

    def test_resource_readers_run_only_when_the_index_is_generated(self):
        self.registry.search()
        self.registry.search("pdb")
        self.assertEqual(RESOURCE_CALLS, [])

    def test_provider_filter_limits_tools_and_resources(self):
        result = self.registry.search(provider="pdb", limit=registry.MAX_LIMIT)
        self.assertEqual({candidate["provider"] for candidate in result["results"]}, {"pdb"})
        self.assertEqual([entry["provider"] for entry in result["resources"]], ["pdb"])

    def test_unknown_and_disabled_provider_filters_are_rejected(self):
        with self.assertRaises(ValueError):
            self.registry.search(provider="ensembl_unknown")
        disabled = Registry({"providers": ["pdb"]}, index_path=self.index_path)
        with self.assertRaises(ValueError):
            disabled.search(provider="uniprot")
        self.assertEqual({candidate["provider"] for candidate in disabled.search()["results"]},
                         {"pdb"})

    def test_limit_is_bounded_and_typed(self):
        for limit in (0, registry.MAX_LIMIT + 1, True, "3", 2.0):
            with self.subTest(limit=limit), self.assertRaises(ValueError):
                self.registry.search(limit=limit)

    def test_offset_pages_are_disjoint_and_report_total(self):
        everything = self.registry.search(limit=registry.MAX_LIMIT)["results"]
        first = self.registry.search(limit=2)
        second = self.registry.search(limit=2, offset=2)
        self.assertEqual(first["total"], len(everything))
        self.assertEqual(second["total"], first["total"])
        self.assertEqual(first["results"] + second["results"], everything[:4])
        self.assertTrue(first["truncated"])
        self.assertTrue(second["truncated"])

    def test_last_and_past_last_offsets_are_not_truncated(self):
        total = self.registry.search()["total"]
        self.assertGreater(total, 3)
        last = self.registry.search(limit=3, offset=total - 3)
        self.assertEqual(last["offset"], total - 3)
        self.assertEqual(len(last["results"]), 3)
        self.assertFalse(last["truncated"])
        beyond = self.registry.search(limit=3, offset=total)
        self.assertEqual(beyond["results"], [])
        self.assertFalse(beyond["truncated"])

    def test_offset_combined_with_a_provider_filter_keeps_its_docs(self):
        result = self.registry.search(provider="pdb", offset=3)
        self.assertEqual(result["results"], [])
        self.assertFalse(result["truncated"])
        self.assertEqual([entry["uri"] for entry in result["resources"]],
                         ["pdb://search-scopes"])

    def test_offset_is_bounded_and_typed(self):
        for offset in (-1, registry.MAX_OFFSET + 1, True, "0", 1.0):
            with self.subTest(offset=offset), self.assertRaises(ValueError):
                self.registry.search(offset=offset)

    def test_query_and_provider_are_typed(self):
        with self.assertRaises(ValueError):
            self.registry.search(query=3)
        with self.assertRaises(ValueError):
            self.registry.search(provider=3)
        with self.assertRaises(ValueError):
            self.registry.search(query="x" * (registry.MAX_QUERY + 1))

    def test_ranking_is_deterministic_and_name_first(self):
        first = self.registry.search("pdb_entry")
        self.assertEqual((first["results"][0]["provider"], first["results"][0]["name"]),
                         ("pdb", "pdb_entry"))
        self.assertEqual(first, self.registry.search("pdb_entry"))
        metadata = self.registry.search("metadata")
        self.assertEqual(metadata["results"][0]["name"], "pdb_entry")

    def test_document_and_resource_keywords_match(self):
        for query in ("databases", "scopes", "entrez"):
            with self.subTest(query=query):
                self.assertGreater(self.registry.search(query)["total"], 0)

    def test_duplicate_tool_names_are_listed_per_provider(self):
        rows = self.registry.search("shared_lookup", limit=registry.MAX_LIMIT)["results"]
        self.assertEqual({(entry["provider"], entry["name"]) for entry in rows},
                         {("pdb", "shared_lookup"), ("uniprot", "shared_lookup")})

    def test_search_never_imports_provider_modules(self):
        with mock.patch.object(registry, "import_module",
                               side_effect=AssertionError("search imported a provider")):
            instance = self.build_registry()
            instance.search()
            instance.search("pdb")

    def test_missing_provider_entry_fails_loudly(self):
        path = self.index_path.with_name("pdb-only.json")
        path.write_text(capabilities.dumps(capabilities.build(["pdb"])), encoding="utf-8")
        instance = Registry({"providers": ["pdb", "uniprot"]}, index_path=path)
        with self.assertRaisesRegex(ValueError, "regenerate"):
            instance.search()

    def test_unsupported_resource_return_type_fails_index_generation(self):
        pdb = types.ModuleType("providers.pdb")
        pdb.TOOLS = (pdb_search,)
        pdb.RESOURCES = (("pdb://bad", bad_resource),)
        self.install(pdb)
        with self.assertRaises(TypeError):
            capabilities.build(["pdb"])


class CallTests(ProviderModules, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        super().setUp()
        self.registry = self.build_registry()

    async def test_call_returns_the_provider_result(self):
        result = await self.registry.call("ncbi", "ncbi_search",
                                          {"database": "pubmed", "query": "cancer"})
        self.assertEqual(result, {"provider": "ncbi", "name": "ncbi_search",
                                  "arguments": {"database": "pubmed", "query": "cancer"}})
        self.assertEqual(CALLS, [("ncbi", "ncbi_search",
                                  {"database": "pubmed", "query": "cancer"})])

    async def test_unknown_arguments_fail_before_the_provider_function(self):
        with self.assertRaises(ValidationError):
            await self.registry.call("pdb", "pdb_search", {"query": "kinase", "bogus": 1})
        self.assertEqual(CALLS, [])

    async def test_missing_required_arguments_fail_before_the_provider_function(self):
        with self.assertRaises(ValidationError):
            await self.registry.call("pdb", "pdb_search", {"max_results": 5})
        self.assertEqual(CALLS, [])

    async def test_field_bounds_and_enums_fail_before_the_provider_function(self):
        with self.assertRaises(ValidationError):
            await self.registry.call("pdb", "pdb_search", {"query": "x", "max_results": 101})
        with self.assertRaises(ValidationError):
            await self.registry.call("ncbi", "ncbi_search",
                                     {"database": "sra", "query": "x"})
        self.assertEqual(CALLS, [])

    async def test_arguments_use_non_strict_pydantic_coercion(self):
        result = await self.registry.call("pdb", "pdb_search",
                                          {"query": "x", "max_results": "5"})
        self.assertEqual(result["arguments"]["max_results"], 5)
        self.assertEqual(CALLS[-1][2]["max_results"], 5)

    async def test_defaults_and_optional_arguments_are_preserved(self):
        result = await self.registry.call("uniprot", "uniprot_search", {"query": "heat"})
        self.assertEqual(result["arguments"], {"query": "heat", "limit": 20, "cursor": None})

    async def test_arguments_must_be_an_object(self):
        for arguments in (None, [], "query", 3):
            with self.subTest(arguments=arguments), self.assertRaises(ValueError):
                await self.registry.call("pdb", "pdb_search", arguments)
        self.assertEqual(CALLS, [])

    async def test_a_call_imports_only_the_selected_provider(self):
        with mock.patch.object(registry, "import_module",
                               wraps=registry.import_module) as load:
            await self.registry.call("pdb", "pdb_search", {"query": "x"})
            self.assertEqual([call.args[0] for call in load.call_args_list],
                             ["providers.pdb"])
            await self.registry.call("pdb", "pdb_entry", {"pdb_id": "4HHB"})
            self.assertEqual(load.call_count, 1)
            await self.registry.call("uniprot", "uniprot_search", {"query": "heat"})
            self.assertEqual([call.args[0] for call in load.call_args_list],
                             ["providers.pdb", "providers.uniprot"])

    async def test_unknown_and_disabled_providers_are_rejected(self):
        with self.assertRaises(ValueError):
            await self.registry.call("ensembl_unknown", "pdb_search", {"query": "x"})
        with self.assertRaises(ValueError):
            await self.registry.call(None, "pdb_search", {"query": "x"})
        disabled = Registry({"providers": ["pdb"]}, index_path=self.index_path)
        with self.assertRaises(ValueError):
            await disabled.call("uniprot", "uniprot_entry", {"accession": "P69905"})
        self.assertEqual(CALLS, [])

    async def test_tools_cannot_be_called_through_another_provider(self):
        with self.assertRaises(ValueError):
            await self.registry.call("pdb", "ncbi_search",
                                     {"database": "pubmed", "query": "x"})
        with self.assertRaises(ValueError):
            await self.registry.call("pdb", "no_such_tool", {})
        self.assertEqual(CALLS, [])

    async def test_duplicate_tool_names_are_addressed_by_provider(self):
        pdb = await self.registry.call("pdb", "shared_lookup", {"identifier": "X"})
        uniprot = await self.registry.call("uniprot", "shared_lookup", {"identifier": "X"})
        self.assertEqual(pdb["provider"], "pdb")
        self.assertEqual(uniprot["provider"], "uniprot")
        self.assertEqual([call[0] for call in CALLS], ["pdb", "uniprot"])


@unittest.skipUnless(importlib.util.find_spec("providers.pdb") is not None,
                     "provider modules are not installed")
class RealProviderTests(unittest.IsolatedAsyncioTestCase):
    """Guards the registry against the migrated provider modules as they are."""

    def build_registry(self) -> Registry:
        return Registry({"providers": list(SLICE)})

    def test_real_tools_schemas_resources_and_a_local_call(self):
        instance = self.build_registry()
        result = instance.search(limit=registry.MAX_LIMIT)
        rows = {(candidate["provider"], candidate["name"]): candidate
                for candidate in result["results"]}
        self.assertEqual(result["total"], len(result["results"]))
        self.assertEqual(result["total"], 27)
        self.assertIn(("pdb", "pdb_search"), rows)
        self.assertIn(("uniprot", "uniprot_mapping_submit"), rows)
        self.assertIn(("ncbi", "blast_submit"), rows)
        self.assertTrue(rows[("uniprot", "uniprot_mapping_submit")]["mutating"])
        self.assertTrue(rows[("ncbi", "blast_submit")]["mutating"])
        schema = rows[("pdb", "pdb_search")]["parameters"]
        self.assertEqual(schema["properties"]["max_results"]["maximum"], 100)
        self.assertEqual(schema["required"], ["query"])
        self.assertEqual(rows[("pdb", "pdb_download_url")]["parameters"]
                         ["properties"]["format"]["enum"], ["cif", "pdb", "bcif"])
        self.assertIn("pdb://search-scopes", {entry["uri"] for entry in result["resources"]})

    async def test_real_local_tool_call_and_rejected_arguments(self):
        instance = self.build_registry()
        result = await instance.call("pdb", "pdb_download_url", {"pdb_id": "4hhb"})
        self.assertEqual(result["pdb_id"], "4HHB")
        self.assertEqual(result["format"], "cif")
        with self.assertRaises(ValidationError):
            await instance.call("pdb", "pdb_entry", {"pdb_id": "4HHB", "bogus": True})


if __name__ == "__main__":
    unittest.main()
