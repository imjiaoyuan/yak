"""Static capability index behind the plugin's external search and call tools.

Search reads the generated ``capabilities.json`` artifact and imports no
provider modules or pydantic. A call validates the requested provider and tool
against that index, then imports only the selected provider module and builds
only the selected tool's argument model from its signature.
"""
from __future__ import annotations

import json
from collections.abc import Callable, Mapping
from importlib import import_module
from pathlib import Path
from typing import Any

import capabilities
from catalog import PROVIDERS

DEFAULT_LIMIT = 8
MAX_LIMIT = 100
MAX_OFFSET = 1_000_000
MAX_QUERY = 2_000
MAX_RESULT_BYTES = 48_000
MAX_RESULT_LINES = 1900


def _limit(value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError("limit must be an integer")
    if not 1 <= value <= MAX_LIMIT:
        raise ValueError(f"limit must be between 1 and {MAX_LIMIT}")
    return value


def _offset(value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError("offset must be an integer")
    if not 0 <= value <= MAX_OFFSET:
        raise ValueError(f"offset must be between 0 and {MAX_OFFSET}")
    return value


def _score(provider: str, tool: dict[str, Any],
           resources: list[dict[str, Any]], terms: tuple[str, ...]) -> int:
    """Rank one tool by name first, then by its description and resource docs."""
    if not terms:
        return 0
    name = tool["name"].casefold()
    docs = [provider.casefold(), tool["description"].casefold()]
    for resource in resources:
        content = resource["content"]
        docs.append(resource["uri"].casefold())
        docs.append(content.casefold() if isinstance(content, str)
                    else json.dumps(content, sort_keys=True, default=str).casefold())
    haystack = " ".join(docs)
    score = 0
    for term in terms:
        if term == name:
            score += 100
        elif name.startswith(term):
            score += 50
        elif term in name:
            score += 20
        if term in haystack:
            score += 5
    return score


class Registry:
    """Enabled providers, indexed capabilities, resources and call dispatch."""

    def __init__(self, config: dict | None = None,
                 index_path: Path | str | None = None) -> None:
        config = {} if config is None else config
        if not isinstance(config, dict):
            raise ValueError("config must be a JSON object")
        names = config.get("providers", list(PROVIDERS))
        if not isinstance(names, (list, tuple)):
            raise ValueError("config providers must be a list of provider names")
        if not names:
            raise ValueError("config providers must not be empty")
        selected: list[str] = []
        for name in names:
            if not isinstance(name, str):
                raise ValueError("config providers must contain only provider names")
            if name not in PROVIDERS:
                raise ValueError(f"unknown provider {name!r}; choose from {', '.join(PROVIDERS)}")
            if name in selected:
                raise ValueError(f"duplicate provider {name!r}")
            selected.append(name)
        self.providers: tuple[str, ...] = tuple(selected)
        self._index_path = capabilities.INDEX_PATH if index_path is None else Path(index_path)
        self._index: dict[str, dict[str, Any]] | None = None
        self._loaded_functions: dict[str, dict[str, Callable[..., Any]]] = {}
        self._models: dict[tuple[str, str], type] = {}

    def _capabilities(self) -> dict[str, dict[str, Any]]:
        """Load the generated artifact on first search or call, never at initialize."""
        if self._index is None:
            payload = capabilities.load(self._index_path)
            self._index = {provider["name"]: provider for provider in payload["providers"]}
        return self._index

    def _entry(self, name: str) -> dict[str, Any]:
        entry = self._capabilities().get(name)
        if entry is None:
            raise ValueError(f"capability index {self._index_path} has no provider {name!r}; "
                             "regenerate it with build_index.py")
        return entry

    def _selected(self, provider: str | None) -> tuple[str, ...]:
        if provider is None:
            return self.providers
        if not isinstance(provider, str):
            raise ValueError("provider must be a provider name")
        if provider not in PROVIDERS:
            raise ValueError(f"unknown provider {provider!r}; choose from {', '.join(PROVIDERS)}")
        if provider not in self.providers:
            raise ValueError(f"provider {provider!r} is not enabled by this registry")
        return (provider,)

    def search(self, query: str = "", provider: str | None = None,
               limit: int = DEFAULT_LIMIT, offset: int = 0) -> dict[str, Any]:
        """Return a budget-bounded page; next_offset continues without skipping tools."""
        result = self._search(query, provider, limit, offset)
        while True:
            end = offset + len(result["results"])
            result["truncated"] = end < result["total"]
            result["next_offset"] = end if result["truncated"] else None
            content = json.dumps(result, ensure_ascii=False, indent=2, allow_nan=False)
            if len(content.encode("utf-8")) <= MAX_RESULT_BYTES and content.count("\n") < MAX_RESULT_LINES:
                return result
            if len(result["results"]) <= 1:
                raise ValueError("Search entry exceeds output budget; narrow the query or provider")
            result["results"].pop()
            represented = {row["provider"] for row in result["results"]}
            result["resources"] = [row for row in result["resources"] if row["provider"] in represented]

    def _search(self, query: str, provider: str | None,
                limit: int, offset: int) -> dict[str, Any]:
        """Rank indexed matches and attach complete schemas and provider constraints."""
        if not isinstance(query, str):
            raise ValueError("query must be a string")
        if len(query) > MAX_QUERY:
            raise ValueError(f"query must contain at most {MAX_QUERY} characters")
        limit = _limit(limit)
        offset = _offset(offset)
        selected = self._selected(provider)
        terms = tuple(query.casefold().split())
        matches: list[tuple[int, int, int, dict[str, Any], dict[str, Any]]] = []
        for name in selected:
            entry = self._entry(name)
            resources = entry["resources"]
            for position, tool in enumerate(entry["tools"]):
                score = _score(name, tool, resources, terms)
                if terms and score == 0:
                    continue
                matches.append((score, PROVIDERS.index(name), position, tool, entry))
        matches.sort(key=lambda row: (-row[0], row[1], row[2]))
        page = matches[offset:offset + limit]
        results = [{
            "provider": entry["name"],
            "name": tool["name"],
            "description": tool["description"],
            "parameters": tool["parameters"],
            "mutating": tool["mutating"],
            "resource_uris": tool["resource_uris"],
        } for _, _, _, tool, entry in page]
        # Document only providers represented on this page. An explicit filter
        # always returns its docs, including when the page or query is empty.
        if provider is None:
            documented = list(dict.fromkeys(entry["name"] for _, _, _, _, entry in page))
        else:
            documented = list(selected)
        resources = [{"provider": name, "uri": resource["uri"], "content": resource["content"]}
                     for name in documented for resource in self._entry(name)["resources"]]
        return {
            "query": query,
            "offset": offset,
            "results": results,
            "resources": resources,
            "total": len(matches),
            "truncated": offset + len(results) < len(matches),
        }

    async def call(self, provider: str, tool: str, arguments: dict[str, Any]) -> Any:
        """Validate against the selected signature, then await the provider function."""
        if not isinstance(provider, str):
            raise ValueError("provider must be a provider name")
        selected = self._selected(provider)
        if not isinstance(tool, str):
            raise ValueError("tool must be a tool name")
        if not isinstance(arguments, Mapping):
            raise ValueError("arguments must be a JSON object")
        entry = self._entry(selected[0])
        if tool not in {candidate["name"] for candidate in entry["tools"]}:
            raise ValueError(f"unknown tool {tool!r} for provider {provider!r}")
        function = self._functions(selected[0]).get(tool)
        if function is None:
            raise ValueError(f"provider {provider!r} does not implement {tool!r}; "
                             "regenerate the capability index with build_index.py")
        key = (selected[0], tool)
        model = self._models.get(key)
        if model is None:
            model = capabilities.argument_model(function)
            self._models[key] = model
        values = model.model_validate(dict(arguments))
        return await function(**values.model_dump())

    def _functions(self, name: str) -> dict[str, Callable[..., Any]]:
        """Import one selected provider module and index its callables by tool name."""
        functions = self._loaded_functions.get(name)
        if functions is not None:
            return functions
        module = import_module(f"providers.{name}")
        functions = {}
        for function in getattr(module, "TOOLS", ()):
            tool_name = getattr(function, "__name__", None)
            if not callable(function) or not isinstance(tool_name, str):
                raise TypeError(f"{name} TOOLS entries must be named callables")
            functions[tool_name] = function
        self._loaded_functions[name] = functions
        return functions
