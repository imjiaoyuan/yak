"""Offline tests for the native plugin's local-environment bootstrap."""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PLUGIN_ROOT = Path(__file__).resolve().parents[1]
MAIN = PLUGIN_ROOT / "main.py"


def clean_environment() -> dict[str, str]:
    environment = os.environ.copy()
    environment.pop("PYTHONPATH", None)
    environment["PYTHONDONTWRITEBYTECODE"] = "1"
    return environment


def local_python(root: Path) -> Path:
    return root / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")


class MainBootstrapTests(unittest.TestCase):
    def test_missing_local_environment_fails_cleanly(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            shutil.copy2(MAIN, root / "main.py")
            result = subprocess.run(
                [sys.executable, "-u", str(root / "main.py")],
                cwd=root, env=clean_environment(), capture_output=True, text=True, timeout=10,
            )
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing plugin environment", result.stderr)
        self.assertIn(str(root / ".venv"), result.stderr)
        self.assertEqual(result.stdout, "")

    @unittest.skipIf(os.name == "nt", "the fake environment uses a POSIX shell script")
    def test_bootstrap_execs_the_local_environment(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            shutil.copy2(MAIN, root / "main.py")
            python = local_python(root)
            python.parent.mkdir(parents=True)
            python.write_text(
                '#!/bin/sh\nprintf \'%s\\n\' "$0" "$@" > "$BIOINFO_FAKE_ARGS"\n',
                encoding="utf-8",
            )
            python.chmod(0o755)
            arguments = root / "arguments.txt"
            environment = clean_environment()
            environment["BIOINFO_FAKE_ARGS"] = str(arguments)
            result = subprocess.run(
                [sys.executable, "-u", str(root / "main.py")],
                cwd=root, env=environment, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(arguments.read_text(encoding="utf-8").splitlines(),
                             [str(python), "-u", str(root / "main.py")])

    def test_matching_prefix_runs_runtime_without_exec(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            shutil.copy2(MAIN, root / "main.py")
            local_python_path = local_python(root)
            local_python_path.parent.mkdir(parents=True)
            local_python_path.write_text("", encoding="utf-8")
            code = f"""
import runpy
import sys
import types

sys.prefix = {str(root / '.venv')!r}
runtime = types.ModuleType("runtime")
runtime.main = lambda: print("runtime-main-called")
sys.modules["runtime"] = runtime
runpy.run_path({str(root / 'main.py')!r}, run_name="__main__")
"""
            result = subprocess.run(
                [sys.executable, "-u", "-c", code], cwd=root, input="",
                env=clean_environment(), capture_output=True, text=True, timeout=10,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("runtime-main-called", result.stdout)

    def test_missing_runtime_dependency_is_reported(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            shutil.copy2(MAIN, root / "main.py")
            local_python_path = local_python(root)
            local_python_path.parent.mkdir(parents=True)
            local_python_path.write_text("", encoding="utf-8")
            code = f"""
import runpy
import sys

class _NoRuntime:
    def find_spec(self, name, path=None, target=None):
        if name == "runtime" or name.startswith("runtime."):
            raise ModuleNotFoundError(name, name=name)

sys.meta_path.insert(0, _NoRuntime())
sys.prefix = {str(root / '.venv')!r}
runpy.run_path({str(root / 'main.py')!r}, run_name="__main__")
"""
            result = subprocess.run(
                [sys.executable, "-u", "-c", code], cwd=root, input="",
                env=clean_environment(), capture_output=True, text=True, timeout=10,
            )
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing dependency 'runtime'", result.stderr)
        self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
