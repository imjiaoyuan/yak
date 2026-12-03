"""Start the native plugin with its explicitly installed local Python environment."""
from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path


def main() -> None:
    root = Path(__file__).resolve().parent
    environment = root / ".venv"
    python = environment / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    if not python.is_file():
        print(f"bioinformatics: missing plugin environment at {environment}; see {root / 'README.md'} for installation instructions", file=sys.stderr)
        raise SystemExit(1)
    if Path(sys.prefix).resolve() != environment.resolve():
        arguments = [str(python), "-u", str(root / "main.py")]
        if os.name == "nt":
            # Windows has no process overlay: retain the tracked parent, inherit
            # protocol streams, and propagate the local interpreter's exit code.
            raise SystemExit(subprocess.call(arguments))
        os.execv(str(python), arguments)
    if sys.version_info < (3, 10):
        print("bioinformatics: Python 3.10 or newer is required", file=sys.stderr)
        raise SystemExit(1)
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    try:
        from runtime import main as run
    except ModuleNotFoundError as exc:
        print(f"bioinformatics: missing dependency {exc.name!r}; install {root / 'requirements.txt'} into {environment}", file=sys.stderr)
        raise SystemExit(1) from None
    run()


if __name__ == "__main__":
    main()
