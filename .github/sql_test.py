import gzip
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

EXT = Path(__file__).resolve().parents[1] / "extensions" / "sql.py"


def has_duckdb():
    if shutil.which("duckdb"):
        return True
    try:
        import duckdb  # noqa: F401
        return True
    except ImportError:
        return False


@unittest.skipUnless(has_duckdb(), "needs the duckdb CLI or Python package")
class SqlTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-sql-")
        self.root = Path(self.scratch.name)
        (self.root / "x.tsv").write_text("chrom\tpos\nchr01\t5\nchr01\t7\nchr02\t9\n")
        with gzip.open(self.root / "y.csv.gz", "wt") as f:
            f.write("a,b\n1,x\n2,y\n")

    def tearDown(self):
        self.scratch.cleanup()

    def sql(self, query):
        return subprocess.run([sys.executable, str(EXT)], input=json.dumps({"query": query}) + "\n",
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8", cwd=self.root)

    def test_a_grouped_query_comes_back_as_an_aligned_table(self):
        out = self.sql("SELECT chrom, count(*) AS n, sum(pos) AS total FROM read_csv('x.tsv') GROUP BY chrom ORDER BY chrom;")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout.splitlines(),
                         ["chrom  n  total", "-----  -  -----", "chr01  2  12", "chr02  1  9"])

    def test_describe_reads_a_compressed_csv_and_from_first_works(self):
        out = self.sql("DESCRIBE SELECT * FROM read_csv('y.csv.gz')")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("column_name  column_type", out.stdout)
        self.assertIn("a            BIGINT", out.stdout)
        out = self.sql("FROM read_csv('x.tsv')")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("chr02  9", out.stdout)

    def test_a_bare_select_is_fetched_with_a_limit_and_says_so(self):
        out = self.sql("SELECT range AS i FROM range(250)")
        self.assertEqual(out.returncode, 0, out.stderr)
        lines = out.stdout.splitlines()
        self.assertEqual(len(lines), 2 + 200 + 1, lines[-3:])
        self.assertEqual(lines[-1], "… (more than 200 rows: add LIMIT, filter or aggregate)")
        out = self.sql("SELECT count(*) AS n FROM range(250)")
        self.assertEqual(out.stdout.splitlines(), ["n", "---", "250"])

    def test_errors_and_an_empty_query_fail_loudly(self):
        out = self.sql("SELECT nosuch FROM read_csv('x.tsv')")
        self.assertEqual(out.returncode, 1)
        self.assertIn("Binder Error", out.stderr)
        out = self.sql("   ")
        self.assertEqual(out.returncode, 1)
        self.assertIn("`query` is empty", out.stderr)

    def test_help_prints_the_usage(self):
        out = subprocess.run([sys.executable, str(EXT), "-h"], stdout=subprocess.PIPE, text=True, encoding="utf-8")
        self.assertEqual(out.returncode, 0)
        self.assertIn("DuckDB", out.stdout)


if __name__ == "__main__":
    unittest.main()
