import gzip
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

EXT = Path(__file__).resolve().parents[1] / "extensions" / "peek.py"


class PeekTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-peek-")
        self.root = Path(self.scratch.name)
        self.rows = ["chrom\tpos\tscore\tnote"] + [
            f"chr{i % 3 + 1}\t{i * 100}\t{i / 7:.3f}\t{'NA' if i % 5 == 0 else 'x'}" for i in range(1, 301)
        ]

    def tearDown(self):
        self.scratch.cleanup()

    def peek(self, path):
        return subprocess.run([sys.executable, str(EXT)], input=json.dumps({"path": str(path)}) + "\n",
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")

    def test_a_compressed_table_reports_columns_types_and_head(self):
        path = self.root / "x.tsv.gz"
        with gzip.open(path, "wt") as f:
            f.write("\n".join(self.rows) + "\n")
        out = self.peek(path)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertRegex(out.stdout, r"x\.tsv\.gz: tsv, [\d.]+ [KMG]?B, modified \d{4}-\d{2}-\d{2} \d{2}:\d{2}\n")
        self.assertIn("4 columns; 300 data rows in the first 301 lines", out.stdout)
        self.assertIn("    2  pos                      int", out.stdout)
        self.assertIn("    3  score                    float", out.stdout)
        self.assertIn("    4  note                     str", out.stdout)
        self.assertIn("first 10 lines:\nchrom\tpos\tscore\tnote\nchr2\t100\t0.143\tx\n", out.stdout)

    def test_numeric_first_row_is_data_not_a_header(self):
        path = self.root / "x.csv"
        path.write_text("1,2.5\n3,4\n")
        out = self.peek(path)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("comma separated: 2 columns; 2 data rows", out.stdout)
        self.assertIn("no header detected", out.stdout)
        self.assertIn("col1", out.stdout)
        self.assertNotIn("non-numeric", out.stdout)  # both columns are numeric

    def test_sqlite_schema_counts_and_views_without_touching_the_file(self):
        path = self.root / "alleles.sqlite3"
        con = sqlite3.connect(path)
        con.execute("create table alleles (id integer primary key, chrom text, pos integer)")
        con.executemany("insert into alleles values (?, ?, ?)", [(i, "chr01", i * 10) for i in range(7)])
        con.execute("create view v as select * from alleles")
        con.commit()
        con.close()
        before = hashlib.sha256(path.read_bytes()).hexdigest()
        out = self.peek(path)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("sqlite: 1 table, 1 view", out.stdout)
        self.assertIn("alleles: 7 rows — id INTEGER*, chrom TEXT, pos INTEGER", out.stdout)
        self.assertIn("views: v", out.stdout)
        self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), before, "read-only: the bytes must not move")

    def test_a_vcf_header_lists_contigs_samples_and_first_records(self):
        path = self.root / "v.vcf.gz"
        lines = ["##fileformat=VCFv4.2", "##contig=<ID=chr01,length=1000>", "##contig=<ID=chr02,length=2000>",
                 "##INFO=<ID=DP,Number=1,Type=Integer>", "##FILTER=<ID=PASS,Description=\"all passed\">",
                 "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tS1\tS2"] + [
                    f"chr01\t{i * 10}\t.\tA\tG\t.\tPASS\tDP=5\t0/1\t0/1" for i in range(5)]
        with gzip.open(path, "wt") as f:
            f.write("\n".join(lines) + "\n")
        out = self.peek(path)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("vcf (gzip): 2 contigs, 1 INFO, 0 FORMAT, 1 FILTER, 0 ALT definitions", out.stdout)
        self.assertIn("contigs: chr01(1000), chr02(2000)", out.stdout)
        self.assertIn("samples (2): S1, S2", out.stdout)
        self.assertIn("    chr01\t10\t.\tA\tG", out.stdout)
        self.assertIn("more records follow; counts need `bcftools index -s", out.stdout)

    def test_unknown_and_bare_compression_suffixes_are_errors(self):
        (self.root / "blob.bin").write_bytes(b"\x00\x01")
        out = self.peek(self.root / "blob.bin")
        self.assertEqual(out.returncode, 1)
        self.assertIn("`bin` is not a format it summarizes", out.stderr)
        (self.root / "bare.gz").write_bytes(gzip.compress(b"a\n"))
        out = self.peek(self.root / "bare.gz")
        self.assertEqual(out.returncode, 1)
        self.assertIn("`zread` pages through compressed text", out.stderr)
        out = self.peek(self.root / "absent.parquet")
        self.assertEqual(out.returncode, 1)
        self.assertIn("no such file", out.stderr)

    def test_known_binary_format_answers_with_its_bounded_command(self):
        path = self.root / "paper.pdf"
        path.write_bytes(b"%PDF-1.4\nnot really a pdf\n")
        out = self.peek(path)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout.strip(), f"pdftotext {path} -")

    def test_magic_names_a_known_binary_without_a_matching_suffix(self):
        path = self.root / "paper.bin"
        path.write_bytes(b"%PDF-1.4\nnot really a pdf\n")
        out = self.peek(path)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout.strip(), f"pdftotext {path} -")

    def test_magic_names_an_unknown_compressed_file_for_zread(self):
        path = self.root / "blob.dat"
        path.write_bytes(b"\x28\xb5\x2f\xfd\x01\x02")
        out = self.peek(path)
        self.assertEqual(out.returncode, 1)
        self.assertIn("`zread` pages through compressed text", out.stderr)

    def test_compressed_text_with_an_unknown_inner_format_points_at_zread(self):
        path = self.root / "x.fa.gz"
        path.write_bytes(gzip.compress(b">chr1\nACGT\n"))
        out = self.peek(path)
        self.assertEqual(out.returncode, 1)
        self.assertIn("`zread` pages through compressed text", out.stderr)

    def test_unknown_magic_still_fails(self):
        path = self.root / "blob.bin"
        path.write_bytes(b"\x00\x01unknown")
        out = self.peek(path)
        self.assertEqual(out.returncode, 1)
        self.assertIn("`bin` is not a format it summarizes", out.stderr)

    def test_help_prints_the_usage(self):
        out = subprocess.run([sys.executable, str(EXT), "-h"], stdout=subprocess.PIPE, text=True, encoding="utf-8")
        self.assertEqual(out.returncode, 0)
        self.assertIn("peek", out.stdout)


if __name__ == "__main__":
    unittest.main()
