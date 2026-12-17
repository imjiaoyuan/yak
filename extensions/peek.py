#!/usr/bin/env python3
# --- yak-tool: peek
# description: Summarize a data file read-only, without loading it: columns, dtypes and head rows for delimited text (tsv/csv, optionally compressed), schema and row counts for parquet and sqlite, header and samples for VCF, header and index stats for BAM/CRAM, groups and shapes for HDF5 (h5ad/loom), arrays for npy/npz; for other known binary formats (pdf, archives, rds, bigwig, office documents, …) answers with the bounded local command to inspect it, and compressed text points at zread
# args: path (string) file to summarize
# tier: read
# timeout: 120
"""peek: what a data file holds, in a few dozen lines — the schema-level
look that `read` refuses and a bare `zcat | head` cannot give. Read-only:
files open read-only and the CLI helpers it may shell out to (duckdb,
samtools, h5ls) are only queried. Each summary names the backend it used; a
missing one is an error, never an empty summary."""

import bz2
import csv
import gzip
import json
import lzma
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path

HEAD_ROWS = 10     # lines echoed back from the top of a delimited file
SAMPLE_ROWS = 500  # rows the column types are inferred from
MAX_LINES = 120    # output lines before a cut
COMPRESS = {"gz", "bgz", "zst", "xz", "bz2", "lz4"}

# Bounded local commands for known binary formats peek does not summarize
# natively; FILE stands for the path. Keep headers and streams capped.
HINTS = {
    "pdf": "pdftotext FILE -",
    "bcf": "bcftools view -h FILE",
    "vcf": "bcftools view -h FILE",
    "feather": "duckdb -c \"DESCRIBE SELECT * FROM 'FILE'\"",
    "arrow": "duckdb -c \"DESCRIBE SELECT * FROM 'FILE'\"",
    "ipc": "duckdb -c \"DESCRIBE SELECT * FROM 'FILE'\"",
    "avro": "duckdb -c \"DESCRIBE SELECT * FROM 'FILE'\"",
    "orc": "duckdb -c \"DESCRIBE SELECT * FROM 'FILE'\"",
    "bw": "bigWigInfo FILE",
    "bigwig": "bigWigInfo FILE",
    "bb": "bigBedInfo FILE",
    "bigbed": "bigBedInfo FILE",
    "rds": "Rscript -e \"print(readRDS('FILE'))\"",
    "rda": "Rscript -e \"load('FILE'); print(ls())\"",
    "rdata": "Rscript -e \"load('FILE'); print(ls())\"",
    "xls": "libreoffice --headless --convert-to csv FILE",
    "doc": "libreoffice --headless --convert-to csv FILE",
    "ppt": "libreoffice --headless --convert-to csv FILE",
    "tar": "tar tf FILE | head -100",
    "zip": "unzip -l FILE | head -100",
    "7z": "7z l FILE | head -100",
    "gz": "zcat FILE | head -200",
    "bgz": "zcat FILE | head -200",
    "zst": "zstdcat FILE | head -200",
    "xz": "xzcat FILE | head -200",
    "bz2": "bzcat FILE | head -200",
    "lz4": "lz4cat FILE | head -200",
}

MAGICS = (
    (b"%PDF-", "pdf"),
    (b"\x28\xb5\x2f\xfd", "zst"),
    (b"\x04\x22\x4d\x18", "lz4"),
    (b"BZh", "bz2"),
    (b"PAR1", "parquet"),
)


class CatStream:
    """Decompressed bytes from a CLI decompressor; closing stops the child.
    `<tool> -dc` is the portable form (Windows ships only the bare exe),
    `<tool>cat` the Unix shorthand."""

    def __init__(self, path, tool):
        argv = [tool, "-dc", path] if shutil.which(tool) else [tool + "cat", path]
        if shutil.which(argv[0]) is None:
            raise SystemExit(f"peek: `{tool}` is not installed and this file needs it "
                             "(zstd: the zstd package or Python 3.14+; lz4: the lz4 package)")
        self.proc = subprocess.Popen(argv, stdout=subprocess.PIPE)

    def readline(self):
        return self.proc.stdout.readline()

    def close(self):
        self.proc.stdout.close()
        self.proc.wait()


def open_stream(path):
    """(binary line stream, kind): decompressed by magic when compressed,
    plain otherwise."""
    with open(path, "rb") as f:
        head = f.read(6)
    if head[:2] == b"\x1f\x8b":
        return gzip.open(path, "rb"), "gzip"
    if head[:3] == b"BZh":
        return bz2.open(path, "rb"), "bzip2"
    if head[:6] == b"\xfd7zXZ\x00":
        return lzma.open(path, "rb"), "xz"
    if head[:4] == b"\x28\xb5\x2f\xfd":
        try:
            from compression.zstd import open as zstd_open  # Python 3.14+
        except ImportError:
            return CatStream(path, "zstd"), "zstd"
        return zstd_open(path, "rb"), "zstd"
    if head[:4] == b"\x04\x22\x4d\x18":
        return CatStream(path, "lz4"), "lz4"
    return open(path, "rb"), "plain"


def lines(stream):
    return iter(stream.readline, b"")


def format_of(path):
    """The suffix naming the format: a compression suffix gives way to the
    one before it (`x.tsv.gz` is a tsv, `x.gz` a bare gzip stream)."""
    parts = os.path.basename(path).lower().split(".")
    if len(parts) > 1 and parts[-1] == "tgz":
        return "tar"
    if len(parts) > 2 and parts[-1] in COMPRESS:
        return parts[-2]
    return parts[-1] if len(parts) > 1 else ""


def sniff_format(path):
    """Name a format from its leading bytes when the suffix cannot."""
    try:
        with open(path, "rb") as f:
            head = f.read(16)
    except OSError:
        return ""
    for signature, name in MAGICS:
        if head.startswith(signature):
            return name
    return ""


def compressed_suffix(path):
    parts = os.path.basename(path).lower().split(".")
    return len(parts) > 1 and parts[-1] in COMPRESS


def is_number(text):
    try:
        float(text)
        return True
    except ValueError:
        return False


def run(argv):
    proc = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if proc.returncode != 0:
        raise SystemExit(f"peek: `{' '.join(argv[:3])}` failed: {proc.stderr.strip()}")
    return proc.stdout


def sql_literal(path):
    return os.path.abspath(path).replace("'", "''")


def json_statements(text):
    """duckdb -json prints one array per statement, back to back."""
    decoder, out, rest = json.JSONDecoder(), [], text.lstrip()
    while rest:
        value, end = decoder.raw_decode(rest)
        out.append(value)
        rest = rest[end:].lstrip()
    return out


# --- delimited text -------------------------------------------------------

def column_type(cells):
    filled = [c for c in cells if c != ""]
    if not filled:
        return "empty"
    numbers = [c for c in filled if is_number(c)]
    other = Counter(c for c in filled if not is_number(c))
    note = f" (empty {len(cells) - len(filled)})" if len(filled) < len(cells) else ""
    if not other:
        ints = all(re.fullmatch(r"[+-]?\d+", c) for c in numbers)
        return ("int" if ints else "float") + note
    if not numbers:
        return "str" + note
    codes = ", ".join(f"{k}×{v}" for k, v in other.most_common(3))
    return f"float (non-numeric: {codes}){note}"


def looks_like_header(table):
    """The first row names the columns when none of its cells is a number
    and either a data column below it is numeric or every cell is distinct."""
    first, data = table[0], table[1:]
    if any(is_number(c) for c in first):
        return False
    for i in range(len(first)):
        cells = [r[i] for r in data if i < len(r) and r[i] != ""]
        if cells and all(is_number(c) for c in cells):
            return True
    return all(first) and len(set(first)) == len(first)


def delimited(path, _fmt):
    stream, kind = open_stream(path)
    rows = []
    try:
        for raw in lines(stream):
            if len(rows) >= SAMPLE_ROWS:
                break
            try:
                rows.append(raw.rstrip(b"\r\n").decode("utf-8"))
            except UnicodeDecodeError:
                raise SystemExit(f"{path}: not UTF-8 text — use bash to inspect or convert it (e.g. iconv)")
    finally:
        stream.close()
    if not rows:
        return "empty file"
    first = rows[0]
    delim = "\t" if first.count("\t") >= first.count(",") else ","
    if delim not in first:
        return f"delimited ({kind}): one column, {len(rows)} lines read\n" + "\n".join(rows[:HEAD_ROWS])
    table = [r for r in csv.reader(rows, delimiter=delim) if r]
    widths = Counter(len(r) for r in table)
    width = widths.most_common(1)[0][0]
    header = table[0] if looks_like_header(table) else None
    data = table[1:] if header else table
    names = header if header else [f"col{i + 1}" for i in range(width)]
    out = [f"delimited ({kind}), {'TAB' if delim == '\t' else 'comma'} separated: {width} columns"
           + ("" if len(widths) == 1 else f" — ragged, widths {dict(widths)}")
           + f"; {len(data)} data rows in the first {len(rows)} lines"
           + ("" if header else " (no header detected: the first line is data)")]
    out.append("columns:")
    for i, name in enumerate(names[:width]):
        out.append(f"  {i + 1:>3}  {name:<24} {column_type([r[i] for r in data if i < len(r)])}")
    out.append(f"first {min(HEAD_ROWS, len(rows))} lines:")
    out.extend(rows[:HEAD_ROWS])
    return "\n".join(out)


# --- columnar and tabular stores -----------------------------------------

def parquet(path, _fmt):
    try:
        import pyarrow.parquet as pq
    except ImportError:
        return parquet_duckdb(path)
    meta = pq.ParquetFile(path).metadata
    schema = pq.ParquetFile(path).schema_arrow
    out = [f"parquet (pyarrow): {meta.num_rows:,} rows, {meta.num_row_groups} row groups, {meta.num_columns} columns"]
    out += [f"  {n:<24} {t}" for n, t in zip(schema.names, map(str, schema.types))]
    return "\n".join(out)


def parquet_duckdb(path):
    if shutil.which("duckdb") is None:
        raise SystemExit("peek: parquet needs pyarrow (pip install pyarrow) or the duckdb CLI")
    src = f"read_parquet('{sql_literal(path)}')"
    cols, rows = json_statements(run(["duckdb", "-json", "-c", f"DESCRIBE SELECT * FROM {src}; SELECT count(*) AS rows FROM {src}"]))
    out = [f"parquet (duckdb): {rows[0]['rows']:,} rows, {len(cols)} columns"]
    out += [f"  {c['column_name']:<24} {c['column_type']}" for c in cols]
    return "\n".join(out)


def count(n, word):
    return f"{n} {word}" if n == 1 else f"{n} {word}s"


def sqlite(path, _fmt):
    con = sqlite3.connect(Path(os.path.abspath(path)).as_uri() + "?mode=ro", uri=True)
    tables = [r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")]
    views = [r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type = 'view' ORDER BY name")]
    out = [f"sqlite: {count(len(tables), 'table')}" + (f", {count(len(views), 'view')}" if views else "")]
    for t in tables[:50]:
        cols = con.execute(f'PRAGMA table_info("{t}")').fetchall()
        n = con.execute(f'SELECT count(*) FROM "{t}"').fetchone()[0]
        out.append(f"  {t}: {n:,} rows — " + ", ".join(f"{name} {type}{'*' if pk else ''}" for _, name, type, _, _, pk in cols))
    if len(tables) > 50:
        out.append(f"  … (+{len(tables) - 50} more tables)")
    if views:
        out.append("  views: " + ", ".join(views[:20]))
    con.close()
    return "\n".join(out)


def duckdb_file(path, _fmt):
    if shutil.which("duckdb") is None:
        raise SystemExit("peek: a duckdb database needs the duckdb CLI")
    names = [r["name"] for r in json_statements(run(["duckdb", "-readonly", "-json", path, "-c", "SHOW TABLES"]))[0]]
    out = [f"duckdb: {count(len(names), 'table')}"]
    for t in names[:50]:
        cols, rows = json_statements(run(["duckdb", "-readonly", "-json", path, "-c", f"DESCRIBE {t}; SELECT count(*) AS rows FROM {t}"]))
        out.append(f"  {t}: {rows[0]['rows']:,} rows — " + ", ".join(f"{c['column_name']} {c['column_type']}" for c in cols))
    return "\n".join(out)


def numpy_file(path, fmt):
    try:
        import numpy as np
    except ImportError:
        raise SystemExit("peek: npy/npz needs numpy")
    if fmt == "npy":
        a = np.load(path, mmap_mode="r", allow_pickle=False)
        return f"npy (numpy): shape {a.shape}, dtype {a.dtype}"
    z = np.load(path, allow_pickle=False)
    return "npz (numpy): " + ", ".join(f"{k} {z[k].shape} {z[k].dtype}" for k in z.files)


# --- bioinformatics -------------------------------------------------------

def vcf(path, _fmt):
    stream, kind = open_stream(path)
    counts, contigs, samples, records, seen = Counter(), [], None, [], 0
    try:
        for raw in lines(stream):
            line = raw.decode("utf-8")
            if line.startswith("##"):
                key = line[2:].split("=", 1)[0]
                counts[key] += 1
                if key == "contig":
                    m = dict(re.findall(r"(ID|length)=([^,>]+)", line))
                    contigs.append((m.get("ID", "?"), m.get("length", "?")))
            elif line.startswith("#CHROM"):
                samples = line.rstrip("\r\n").split("\t")[9:]
            else:
                seen += 1
                if seen > 3:
                    break
                records.append("\t".join(line.rstrip("\r\n").split("\t")[:5]))
    finally:
        stream.close()
    out = [f"vcf ({kind}): {len(contigs)} contigs, {counts['INFO']} INFO, {counts['FORMAT']} FORMAT, "
           f"{counts['FILTER']} FILTER, {counts['ALT']} ALT definitions"]
    if contigs:
        shown = ", ".join(f"{c}({l})" for c, l in contigs[:12])
        out.append(f"  contigs: {shown}" + (f" … (+{len(contigs) - 12})" if len(contigs) > 12 else ""))
    if samples:
        shown = ", ".join(samples[:10])
        out.append(f"  samples ({len(samples)}): {shown}" + (f" … (+{len(samples) - 10})" if len(samples) > 10 else ""))
    if records:
        out.append("  first records (chrom pos id ref alt):")
        out += [f"    {r}" for r in records]
    if seen > 3:
        out.append(f"  more records follow; counts need `bcftools index -s {path}`")
    return "\n".join(out)


def alignment(path, fmt):
    if shutil.which("samtools") is None:
        raise SystemExit(f"peek: {fmt} needs samtools")
    refs, read_groups, programs = [], 0, 0
    for line in run(["samtools", "view", "-H", path]).splitlines():
        if line.startswith("@SQ"):
            m = dict(re.findall(r"(SN|LN):(\S+)", line))
            refs.append((m.get("SN", "?"), int(m.get("LN", "0"))))
        elif line.startswith("@RG"):
            read_groups += 1
        elif line.startswith("@PG"):
            programs += 1
    out = [f"{fmt} (samtools): {len(refs)} references, {sum(l for _, l in refs):,} bp, "
           f"{read_groups} read groups, {programs} programs"]
    shown = ", ".join(f"{n}({l:,})" for n, l in refs[:10])
    out.append(f"  references: {shown}" + (f" … (+{len(refs) - 10})" if len(refs) > 10 else ""))
    if os.path.exists(path + (".crai" if fmt == "cram" else ".bai")) or os.path.exists(path[:-4] + ".bai"):
        mapped = unmapped = 0
        for line in run(["samtools", "idxstats", path]).splitlines():
            f = line.split("\t")
            if len(f) == 4:
                mapped += int(f[2])
                unmapped += int(f[3])
        out.append(f"  index: {mapped:,} mapped, {unmapped:,} unmapped reads (idxstats)")
    else:
        out.append(f"  index: none — `samtools index {path}` for region access and counts")
    return "\n".join(out)


def hdf5(path, fmt):
    try:
        import h5py
    except ImportError:
        return hdf5_h5ls(path, fmt)
    out = []
    with h5py.File(path, "r") as f:
        if fmt == "h5ad" and "X" in f:
            x = f["X"]
            kind = f"sparse ({x['data'].shape[0]:,} stored)" if isinstance(x, h5py.Group) else f"dense {x.shape} {x.dtype}"
            obs = f["obs"][f["obs"].attrs.get("_index", "_index")]
            var = f["var"][f["var"].attrs.get("_index", "_index")]
            out.append(f"h5ad (h5py): {obs.shape[0]:,} obs × {var.shape[0]:,} var; X {kind}")
            out.append("  obs: " + ", ".join(k for k in f["obs"] if k != obs.name.rsplit("/", 1)[-1]))
            out.append("  var: " + ", ".join(k for k in f["var"] if k != var.name.rsplit("/", 1)[-1]))
            out.append("  other: " + ", ".join(k for k in f if k not in ("X", "obs", "var")))
        else:
            out.append(f"{fmt} (h5py): {len(f)} top-level entries")
            shown = 0

            def visit(name, obj):
                nonlocal shown
                if name.count("/") > 1 or shown >= 40:
                    return
                shown += 1
                out.append(f"  {name}: {obj.shape} {obj.dtype}" if isinstance(obj, h5py.Dataset) else f"  {name}/ ({len(obj)} entries)")

            f.visititems(visit)
            if shown >= 40:
                out.append("  … (cut at 40 entries)")
    return "\n".join(out)


def hdf5_h5ls(path, fmt):
    if shutil.which("h5ls") is None:
        raise SystemExit(f"peek: {fmt} needs h5py (pip install h5py) or the h5ls command")
    out = run(["h5ls", "-r", path]).splitlines()[:40]
    return f"{fmt} (h5ls):\n" + "\n".join(out)


HANDLERS = {
    "tsv": delimited, "csv": delimited, "tab": delimited, "txt": delimited,
    "parquet": parquet, "sqlite": sqlite, "sqlite3": sqlite, "db": sqlite, "duckdb": duckdb_file,
    "npy": numpy_file, "npz": numpy_file,
    "vcf": vcf, "bam": alignment, "cram": alignment, "sam": alignment,
    "h5": hdf5, "hdf5": hdf5, "h5ad": hdf5, "loom": hdf5,
}


def human(n):
    for unit in "B KB MB GB TB".split():
        if n < 1024 or unit == "TB":
            return f"{n:.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024


def main():
    # the host speaks UTF-8 on all three pipes; a Windows pipe would otherwise
    # default to the console codepage and choke on the first "—" or "≥"
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    if "-h" in sys.argv or "--help" in sys.argv:
        print(__doc__.strip())
        return
    path = json.loads(sys.stdin.readline())["path"]
    if not os.path.isfile(path):
        raise SystemExit(f"cannot read {path}: no such file")
    fmt = format_of(path)
    if fmt not in HANDLERS and fmt not in HINTS and fmt not in COMPRESS:
        sniffed = sniff_format(path)
        if sniffed:
            fmt = sniffed
    if fmt in COMPRESS:
        raise SystemExit(f"peek: `.{fmt}` names only the compression — `zread` pages through compressed text; "
                         "a data format needs its own suffix (`x.tsv.gz`)")
    if fmt in HANDLERS:
        st = os.stat(path)
        print(f"{path}: {fmt}, {human(st.st_size)}, modified {time.strftime('%Y-%m-%d %H:%M', time.localtime(st.st_mtime))}")
        body = HANDLERS[fmt](path, fmt).splitlines()
        print("\n".join(body[:MAX_LINES]) + (f"\n… (+{len(body) - MAX_LINES} more lines)" if len(body) > MAX_LINES else ""))
        return
    if fmt in HINTS:
        print(HINTS[fmt].replace("FILE", path))
        return
    if compressed_suffix(path) or sniff_format(path) in COMPRESS:
        raise SystemExit(f"peek: `{fmt}` is inside a compressed file — `zread` pages through compressed text; "
                         "decompress it or name a supported inner format (`x.tsv.gz`)")
    raise SystemExit(f"peek: `{fmt or 'no suffix'}` is not a format it summarizes — "
                     + ", ".join(sorted(set(HANDLERS))) + " (each optionally compressed)")


if __name__ == "__main__":
    main()
