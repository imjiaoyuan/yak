"""Run the bioinformatics extension's offline unittest suite from its own root."""
from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path


def main() -> int:
    plugin = Path(__file__).resolve().parents[1] / "examples" / "extensions" / "bioinformatics"
    environment = os.environ.copy()
    existing = environment.get("PYTHONPATH")
    environment["PYTHONPATH"] = str(plugin) + (os.pathsep + existing if existing else "")
    environment["PYTHONDONTWRITEBYTECODE"] = "1"
    result = subprocess.run(
        [sys.executable, "-m", "unittest", "discover", "-s", "tests", "-t", ".", "-v"],
        cwd=plugin, env=environment,
    )
    return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
