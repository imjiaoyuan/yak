"""Generate capabilities.json from the provider modules.

Usage:
    python build_index.py           rewrite capabilities.json
    python build_index.py --check   fail when the checked-in artifact is stale
"""
from __future__ import annotations

import argparse
import sys

import capabilities


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true",
                        help="verify capabilities.json matches the provider modules")
    args = parser.parse_args(argv)
    index = capabilities.build()
    content = capabilities.dumps(index)
    tools = sum(len(provider["tools"]) for provider in index["providers"])
    if args.check:
        try:
            current = capabilities.INDEX_PATH.read_text(encoding="utf-8")
        except OSError as exc:
            print(f"build_index: cannot read {capabilities.INDEX_PATH}: {exc}", file=sys.stderr)
            return 1
        if current != content:
            print(f"build_index: {capabilities.INDEX_PATH.name} is stale; "
                  "run python build_index.py", file=sys.stderr)
            return 1
        print(f"build_index: {len(index['providers'])} providers and {tools} "
              "capabilities are up to date")
        return 0
    capabilities.INDEX_PATH.write_text(content, encoding="utf-8")
    print(f"build_index: wrote {capabilities.INDEX_PATH.name} with "
          f"{len(index['providers'])} providers and {tools} capabilities")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
