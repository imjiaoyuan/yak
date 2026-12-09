"""Lazy provider registry behind the plugin's external search and call tools.

Provider modules are imported only when a provider is first used. Their tool
functions remain the single source of truth: JSON Schema for search results and
argument validation for calls are both derived from the annotated signatures.
"""
from __future__ import annotations

import inspect
import json
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from importlib import import_module
from typing import Any

from catalog import PROVIDERS

DEFAULT_LIMIT = 8
MAX_LIMIT = 100
MAX_OFFSET = 1_000_000
MAX_QUERY = 2_000
MAX_RESULT_BYTES = 48_000
MAX_RESULT_LINES = 1900


_ARGUMENTS_BASE: type | None = None


def _arguments_base() -> type:
    """The shared argument base, built on first use so startup skips pydantic."""
    global _ARGUMENTS_BASE
    if _ARGUMENTS_BASE is None:
        from pydantic import BaseModel, ConfigDict

        class _Arguments(BaseModel):
            """Base for generated argument models: unknown keys fail before dispatch."""

            model_config = ConfigDict(extra="forbid", arbitrary_types_allowed=True)

        _ARGUMENTS_BASE = _Arguments
    return _ARGUMENTS_BASE


@dataclass(frozen=True)
class _Tool:
    provider: str
    position: int
    name: str
    description: str
    parameters: dict[str, Any]
    mutating: bool
    function: Callable[..., Any]
    model: type[BaseModel]
    resources: tuple[dict[str, Any], ...]


@dataclass(frozen=True)
class _Provider:
    name: str
    tools: tuple[_Tool, ...]
    resources: tuple[dict[str, Any], ...]


def _argument_model(tool: Callable[..., Any]) -> type[BaseModel]:
    """Build the argument object model from the tool's full annotated signature."""
    from pydantic import create_model

    try:
        signature = inspect.signature(tool, eval_str=True)
    except (NameError, TypeError) as exc:
        raise TypeError(f"cannot resolve the signature of {tool!r}") from exc
    fields: dict[str, Any] = {}
    for parameter in signature.parameters.values():
        if parameter.name.startswith("_"):
            raise TypeError(f"{tool!r} parameter {parameter.name!r} may not start with '_'")
        if parameter.kind in (parameter.VAR_POSITIONAL, parameter.VAR_KEYWORD):
            raise TypeError(f"{tool!r} parameter {parameter.name!r} is variadic")
        annotation = Any if parameter.annotation is parameter.empty else parameter.annotation
        default = ... if parameter.default is parameter.empty else parameter.default
        fields[parameter.name] = (annotation, default)
    return create_model(f"{tool.__name__}Arguments", __base__=_arguments_base(), **fields)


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


def _score(tool: _Tool, terms: tuple[str, ...]) -> int:
    """Rank one tool by name first, then by its description and resource docs."""
    if not terms:
        return 0
    name = tool.name.casefold()
    docs = [tool.provider.casefold(), tool.description.casefold()]
    for resource in tool.resources:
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
    """Enabled providers, their tools, schemas, resources and call dispatch."""

    def __init__(self, config: dict | None = None) -> None:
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
        self._loaded: dict[str, _Provider] = {}

    def _provider(self, name: str) -> _Provider:
        loaded = self._loaded.get(name)
        if loaded is None:
            loaded = self._read(name)
            self._loaded[name] = loaded
        return loaded

    def _read(self, name: str) -> _Provider:
        module = import_module(f"providers.{name}")
        resources: list[dict[str, Any]] = []
        for entry in getattr(module, "RESOURCES", ()):
            try:
                uri, reader = entry
            except (TypeError, ValueError) as exc:
                raise TypeError(f"{name} RESOURCES entries must be (uri, function) pairs") from exc
            if not isinstance(uri, str) or not callable(reader):
                raise TypeError(f"{name} RESOURCES entries must be (uri, function) pairs")
            content = reader()
            if not isinstance(content, (str, dict)):
                raise TypeError(f"{name} resource {uri!r} must return str or dict")
            resources.append({"uri": uri, "content": content})
        provider_resources = tuple(resources)
        declared = frozenset(getattr(module, "MUTATING", ()))
        tools: list[_Tool] = []
        for position, function in enumerate(getattr(module, "TOOLS", ())):
            tool_name = getattr(function, "__name__", None)
            if not callable(function) or not isinstance(tool_name, str):
                raise TypeError(f"{name} TOOLS entries must be named callables")
            model = _argument_model(function)
            tools.append(_Tool(
                provider=name,
                position=position,
                name=tool_name,
                description=inspect.getdoc(function) or "",
                parameters=model.model_json_schema(),
                mutating=tool_name in declared,
                function=function,
                model=model,
                resources=provider_resources,
            ))
        return _Provider(name=name, tools=tuple(tools), resources=provider_resources)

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
        """Rank matches and attach complete schemas and provider constraints."""
        if not isinstance(query, str):
            raise ValueError("query must be a string")
        if len(query) > MAX_QUERY:
            raise ValueError(f"query must contain at most {MAX_QUERY} characters")
        limit = _limit(limit)
        offset = _offset(offset)
        selected = self._selected(provider)
        terms = tuple(query.casefold().split())
        matches: list[tuple[int, int, int, _Tool]] = []
        for name in selected:
            for tool in self._provider(name).tools:
                score = _score(tool, terms)
                if terms and score == 0:
                    continue
                matches.append((score, PROVIDERS.index(name), tool.position, tool))
        matches.sort(key=lambda row: (-row[0], row[1], row[2]))
        page = matches[offset:offset + limit]
        results = [{
            "provider": tool.provider,
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
            "mutating": tool.mutating,
            "resource_uris": [resource["uri"] for resource in tool.resources],
        } for _, _, _, tool in page]
        # Document only providers represented on this page. An explicit filter
        # always returns its docs, including when the page or query is empty.
        if provider is None:
            documented = list(dict.fromkeys(tool.provider for _, _, _, tool in page))
        else:
            documented = list(selected)
        resources = [{"provider": name, "uri": resource["uri"], "content": resource["content"]}
                     for name in documented for resource in self._provider(name).resources]
        return {
            "query": query,
            "offset": offset,
            "results": results,
            "resources": resources,
            "total": len(matches),
            "truncated": offset + len(results) < len(matches),
        }

    async def call(self, provider: str, tool: str, arguments: dict[str, Any]) -> Any:
        """Validate arguments against the tool signature, then await the provider function."""
        if not isinstance(provider, str):
            raise ValueError("provider must be a provider name")
        selected = self._selected(provider)
        if not isinstance(tool, str):
            raise ValueError("tool must be a tool name")
        entry = next((candidate for candidate in self._provider(selected[0]).tools
                      if candidate.name == tool), None)
        if entry is None:
            raise ValueError(f"unknown tool {tool!r} for provider {provider!r}")
        if not isinstance(arguments, Mapping):
            raise ValueError("arguments must be a JSON object")
        values = entry.model.model_validate(dict(arguments))
        return await entry.function(**values.model_dump())
