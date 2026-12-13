"""Generated capability index shared by the search tool and its build script.

Runtime search reads ``capabilities.json`` only: provider modules, their
schemas and their constraint documents are imported when a capability is
called. Regenerate the artifact with ``python build_index.py`` after changing
a provider signature, description, mutation flag or constraint reader; the
inventory tests fail when it no longer matches the provider modules.
"""
from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from catalog import PROVIDERS

INDEX_PATH = Path(__file__).with_name("capabilities.json")
FORMAT = 1
_ARGUMENTS_BASE: type | None = None


def argument_model(tool: Any) -> type:
    """Build the argument object model from a tool's full annotated signature."""
    import inspect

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


def _resources(name: str, module: Any) -> list[dict[str, Any]]:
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
    return resources


def build(provider_names: tuple[str, ...] = PROVIDERS) -> dict[str, Any]:
    """Derive the index from provider modules, signatures and constraint readers."""
    from importlib import import_module
    from inspect import getdoc

    providers: list[dict[str, Any]] = []
    for name in provider_names:
        module = import_module(f"providers.{name}")
        resources = _resources(name, module)
        uris = [resource["uri"] for resource in resources]
        declared = frozenset(getattr(module, "MUTATING", ()))
        tools: list[dict[str, Any]] = []
        for function in getattr(module, "TOOLS", ()):
            tool_name = getattr(function, "__name__", None)
            if not callable(function) or not isinstance(tool_name, str):
                raise TypeError(f"{name} TOOLS entries must be named callables")
            tools.append({
                "name": tool_name,
                "description": getdoc(function) or "",
                "parameters": argument_model(function).model_json_schema(),
                "mutating": tool_name in declared,
                "resource_uris": uris,
            })
        providers.append({"name": name, "tools": tools, "resources": resources})
    return {"format": FORMAT, "providers": providers}


def dumps(index: dict[str, Any]) -> str:
    """Canonical bytes for the checked-in artifact and parity checks."""
    return json.dumps(index, ensure_ascii=False, indent=2, allow_nan=False) + "\n"


def load(path: Path | str = INDEX_PATH) -> dict[str, Any]:
    """Read and validate the artifact without importing providers or pydantic."""
    path = Path(path)
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except OSError as exc:
        raise ValueError(f"cannot read capability index {path}: {exc}") from None
    except json.JSONDecodeError as exc:
        raise ValueError(f"capability index {path} is not valid JSON: {exc}") from None
    if not isinstance(payload, dict) or set(payload) != {"format", "providers"}:
        raise ValueError(f"capability index {path} must contain only format and providers")
    if payload["format"] != FORMAT:
        raise ValueError(f"capability index {path} has format {payload['format']!r}; "
                         "regenerate it with build_index.py")
    providers = payload["providers"]
    if not isinstance(providers, list) or not providers:
        raise ValueError(f"capability index {path} must list providers")
    names: set[str] = set()
    for entry in providers:
        _validate_provider(entry, path)
        if entry["name"] in names:
            raise ValueError(f"capability index {path} repeats provider {entry['name']!r}")
        if entry["name"] not in PROVIDERS:
            raise ValueError(f"capability index {path} names unknown provider "
                             f"{entry['name']!r}; regenerate it with build_index.py")
        names.add(entry["name"])
    return payload


def _validate_provider(entry: Any, path: Path) -> None:
    if not isinstance(entry, dict) or set(entry) != {"name", "tools", "resources"}:
        raise ValueError(f"capability index {path} has a malformed provider entry")
    if not isinstance(entry["name"], str):
        raise ValueError(f"capability index {path} has a non-string provider name")
    if not isinstance(entry["tools"], list) or not isinstance(entry["resources"], list):
        raise ValueError(f"capability index {path} provider {entry['name']!r} "
                         "must list tools and resources")
    for tool in entry["tools"]:
        if not isinstance(tool, dict) or set(tool) != {
                "name", "description", "parameters", "mutating", "resource_uris"}:
            raise ValueError(f"capability index {path} has a malformed tool entry")
        if not isinstance(tool["name"], str) or not isinstance(tool["description"], str):
            raise ValueError(f"capability index {path} has a malformed tool entry")
        if not isinstance(tool["parameters"], dict) or not isinstance(tool["mutating"], bool):
            raise ValueError(f"capability index {path} tool {tool['name']!r} "
                             "has malformed parameters or mutating")
        if not isinstance(tool["resource_uris"], list) or not all(
                isinstance(uri, str) for uri in tool["resource_uris"]):
            raise ValueError(f"capability index {path} tool {tool['name']!r} "
                             "has malformed resource_uris")
    for resource in entry["resources"]:
        if not isinstance(resource, dict) or set(resource) != {"uri", "content"}:
            raise ValueError(f"capability index {path} has a malformed resource entry")
        if not isinstance(resource["uri"], str) or not isinstance(resource["content"], (str, dict)):
            raise ValueError(f"capability index {path} has a malformed resource entry")
