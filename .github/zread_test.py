import bz2
import gzip
import json
import lzma
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

EXT = Path(__file__).resolve().parents[1] / "extensions" / "zread.py"


def has_zstd():
    try:
        import compression.zstd  # noqa: F401  (Python 3.14+)
        return True
    except ImportError:
        return shutil.which("zstd") is not None


def zstd_compress(data):
    try:
        from compression.zstd import compress
        return compress(data)
    except ImportError:
        return subprocess.run(["zstd", "-q", "-c"], input=data, stdout=subprocess.PIPE, check=True).stdout


class ZreadTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-zread-")
        self.root = Path(self.scratch.name)
        self.lines = [f"line {i}" for i in range(300)]

    def tearDown(self):
        self.scratch.cleanup()

    def gz(self, name, lines):
        path = self.root / name
        with gzip.open(path, "wt") as f:
            f.write("\n".join(lines) + "\n")
        return path

    def read(self, path, **window):
        args = {"path": str(path), "offset": 0, "limit": 0, **window}
        return subprocess.run([sys.executable, str(EXT)], input=json.dumps(args) + "\n",
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")

    def test_a_window_names_its_lines_and_the_resume_offset(self):
        out = self.read(self.gz("a.gz", self.lines), limit=5)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout.splitlines(), self.lines[:5] + ["", "[Showing lines 1-5 of ≥5. Use offset=6 to continue.]"])

    def test_the_whole_file_reads_bare_like_read(self):
        out = self.read(self.gz("a.gz", self.lines[:3]))
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout, "line 0\nline 1\nline 2\n")
        # a window that reaches the end from a later offset still reports the total
        out = self.read(self.gz("a.gz", self.lines[:3]), offset=2)
        self.assertTrue(out.stdout.endswith("[Showing lines 2-3 of 3.]\n"), out.stdout)

    def test_an_offset_past_the_end_is_an_error(self):
        out = self.read(self.gz("a.gz", self.lines), offset=400)
        self.assertEqual(out.returncode, 1)
        self.assertIn("offset 400 is past the end of the file (300 lines)", out.stderr)

    def test_the_format_comes_from_the_bytes_not_the_name(self):
        path = self.root / "notes.dat"
        with bz2.open(path, "wt") as f:
            f.write("b1\nb2\n")
        out = self.read(path)
        self.assertEqual(out.stdout, "b1\nb2\n")
        with lzma.open(path, "wt") as f:
            f.write("x1\nx2\n")
        self.assertEqual(self.read(path).stdout, "x1\nx2\n")

    @unittest.skipUnless(has_zstd(), "needs zstd or Python 3.14+")
    def test_zstd_opens_through_the_stdlib_or_zstdcat(self):
        path = self.root / "s.zst"
        path.write_bytes(zstd_compress(b"s1\ns2\ns3\n"))
        out = self.read(path, limit=2)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout.splitlines(), ["s1", "s2", "", "[Showing lines 1-2 of ≥2. Use offset=3 to continue.]"])

    @unittest.skipUnless(shutil.which("zstd") or shutil.which("zstdcat"), "needs the zstd CLI")
    def test_the_zstd_cli_serves_when_the_stdlib_cannot(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("zread", EXT)
        zread = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(zread)
        path = self.root / "s.zst"
        path.write_bytes(zstd_compress(b"c1\nc2\n"))
        saved = sys.modules.get("compression.zstd")
        sys.modules["compression.zstd"] = None  # makes `from compression.zstd import ...` fail
        try:
            stream, kind = zread.open_stream(str(path))
            self.assertEqual(kind, "zstd")
            self.assertEqual(zread.window(stream, str(path), 1, 10), (["c1", "c2"], True, 2))
            stream.close()
        finally:
            sys.modules["compression.zstd"] = saved

    def test_a_long_line_is_capped_and_says_by_how_much(self):
        out = self.read(self.gz("long.gz", ["x" * 5000, "short"]))
        first = out.stdout.splitlines()[0]
        self.assertEqual(len(first), 2000 + len(" …[+3000 chars]"))
        self.assertTrue(first.endswith(" …[+3000 chars]"))

    def test_plain_text_and_a_missing_file_are_refused_with_the_right_tool(self):
        plain = self.root / "p.txt"
        plain.write_text("hello\n")
        out = self.read(plain)
        self.assertEqual(out.returncode, 1)
        self.assertIn("not a compressed file", out.stderr)
        self.assertIn("`read`", out.stderr)
        out = self.read(self.root / "absent.gz")
        self.assertEqual(out.returncode, 1)
        self.assertIn("no such file", out.stderr)

    def test_help_prints_the_usage(self):
        out = subprocess.run([sys.executable, str(EXT), "-h"], stdout=subprocess.PIPE, text=True, encoding="utf-8")
        self.assertEqual(out.returncode, 0)
        self.assertIn("zread", out.stdout)


if __name__ == "__main__":
    unittest.main()
