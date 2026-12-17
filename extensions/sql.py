#!/usr/bin/env python3
# --- yak-tool: sql
# description: Query data files in place with DuckDB SQL — read_parquet('x.parquet'), read_csv('x.tsv.gz'), read_json('x.json'), sqlite_scan('x.sqlite3', 'table'), or FROM 'file' directly — read-only. SELECT and WITH results come back as a table of at most 200 rows (fetched with LIMIT 201, so add LIMIT or aggregate for exact counts); DESCRIBE and SHOW return their own rows
# args: query (string) one SQL statement, or a duckdb dot command such as .tables
# tier: exec
# timeout: 120
"""sql: DuckDB over files, without loading them into anything. The
database is opened read-only; a bare SELECT is fetched with LIMIT 201 so a
million-row answer costs one bounded read, and the table shows the first 200
rows with a note instead of a count. Needs the duckdb CLI or the duckdb
Python package, whichever is installed; the CLI also takes dot commands."""

import json
import shutil
import subprocess
import sys

MAX_ROWS = 200
FETCH = MAX_ROWS + 1  # one extra row tells "more"
CELL_CAP = 60


def fmt(value):
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (list, dict)):
        value = json.dumps(value)
    text = str(value).replace("\n", " ").replace("\t", " ")
    return text if len(text) <= CELL_CAP else text[:CELL_CAP - 1] + "…"


def table(rows):
    names = list(dict.fromkeys(key for row in rows for key in row))
    cells = [[fmt(row.get(name)) for name in names] for row in rows]
    widths = [max(len(name), *(len(row[i]) for row in cells)) for i, name in enumerate(names)]

    def line(values):
        return "  ".join(str(v).ljust(w) for v, w in zip(values, widths)).rstrip()

    out = [line(names), "  ".join("-" * w for w in widths)] + [line(row) for row in cells[:MAX_ROWS]]
    if len(rows) > MAX_ROWS:
        out.append(f"… (more than {MAX_ROWS} rows: add LIMIT, filter or aggregate)")
    return "\n".join(out)


def cli(query):
    """(rows as dicts, raw text) through the duckdb CLI; dot commands are
    the CLI's own and come back as text."""
    if query.startswith("."):
        proc = subprocess.run(["duckdb", "-readonly", "-c", query], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if proc.returncode != 0:
            raise SystemExit(f"sql: duckdb failed: {proc.stderr.strip()}")
        return None, proc.stdout.rstrip("\n") or "(no output)"
    proc = subprocess.run(["duckdb", "-readonly", "-json", "-c", query], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if proc.returncode != 0:
        raise SystemExit(f"sql: duckdb failed: {proc.stderr.strip()}")
    return (json.loads(proc.stdout) if proc.stdout.strip() else []), None


def module(query):
    """The duckdb Python package: same engine, no dot commands."""
    if query.startswith("."):
        raise SystemExit("sql: dot commands need the duckdb CLI; use SHOW TABLES / DESCRIBE instead")
    import duckdb
    try:
        result = duckdb.connect().sql(query)
    except Exception as e:  # duckdb raises its own error types
        raise SystemExit(f"sql: duckdb failed: {e}")
    return ([dict(zip(result.columns, row)) for row in result.fetchall()] if result is not None else []), None


def backend(query):
    if shutil.which("duckdb"):
        return cli(query)
    try:
        import duckdb  # noqa: F401
    except ImportError:
        raise SystemExit("sql: needs DuckDB — the duckdb CLI (e.g. pacman -S duckdb) or the duckdb Python package")
    return module(query)


def main():
    # the host speaks UTF-8 on all three pipes; a Windows pipe would otherwise
    # default to the console codepage and choke on the first "—" or "≥"
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    if "-h" in sys.argv or "--help" in sys.argv:
        print(__doc__.strip())
        return
    query = json.loads(sys.stdin.readline())["query"].strip()
    if not query:
        raise SystemExit("sql: `query` is empty")
    if not query.startswith("."):
        body = query.rstrip().rstrip(";")
        first = body.lstrip().split(None, 1)[0].upper() if body.strip() else ""
        if first in ("SELECT", "WITH", "FROM", "VALUES", "TABLE"):
            body = f"SELECT * FROM ({body}) LIMIT {FETCH}"
        query = body
    rows, raw = backend(query)
    print(raw if raw is not None else (table(rows) if rows else "(no rows)"))


if __name__ == "__main__":
    main()
