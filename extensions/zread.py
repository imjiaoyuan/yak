#!/usr/bin/env python3
# --- yak-tool: zread
# description: Page through a compressed text file (.gz/.bgz/.bz2/.xz/.zst/.lz4) by line windows, decompressed; offset and limit work like read and 0 takes the default (1 / 2000). Plain text goes to read, other binary formats to peek
# args: path (string) compressed text file
# args: offset (int) 1-based first line to return, 0 for 1
# args: limit (int) lines to return, 0 for 2000
# tier: read
# timeout: 120
"""zread: the compressed counterpart of the read tool — a line window over
gzip/BGZF, bzip2, xz, zstd or lz4 text (a VCF.gz, a fa.gz, a log.gz) without
shelling out to zcat and reading its tail. It streams, so an offset costs a
decompression from the start; region access over an index stays with
samtools/bcftools."""

import bz2
import gzip
import json
import lzma
import os
import shutil
import subprocess
import sys

LINE_CHAR_CAP = 2000
MAX_LINES = 2000
MAX_BYTES = 48 * 1024  # the host caps a result at 50 KB of escaped text


class CatStream:
    """Decompressed bytes from a CLI decompressor; closing stops the child."""

    def __init__(self, argv):
        self.proc = subprocess.Popen(argv, stdout=subprocess.PIPE)

    def readline(self):
        return self.proc.stdout.readline()

    def close(self):
        self.proc.stdout.close()
        self.proc.wait()


def need(program):
    if shutil.which(program) is None:
        raise SystemExit(f"zread: `{program}` is not installed and this file needs it "
                         "(zstd: install the zstd package or use Python 3.14+; lz4: the lz4 package)")


def cat_argv(path, tool):
    """`<tool> -dc` is the portable decompress-to-stdout form (Windows ships
    only the bare exe); `<tool>cat` is the Unix shorthand."""
    if shutil.which(tool):
        return [tool, "-dc", path]
    need(tool + "cat")
    return [tool + "cat", path]


def open_stream(path):
    """(stream, kind) chosen by magic bytes, never by the name; anything
    else is refused with the tool that does read it."""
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
            return CatStream(cat_argv(path, "zstd")), "zstd"
        return zstd_open(path, "rb"), "zstd"
    if head[:4] == b"\x04\x22\x4d\x18":
        return CatStream(cat_argv(path, "lz4")), "lz4"
    raise SystemExit(f"{path}: not a compressed file — plain text goes to `read`, "
                     "other binary formats to `peek` or bash")


def window(stream, path, offset, limit):
    """Lines `offset..` up to `limit` lines or the byte cap. One lookahead
    line decides whether more remain; the total is known only at EOF.

    Returns (lines, eof, total_or_None)."""
    kept, size, n, eof = [], 0, 0, False
    while len(kept) < limit:
        raw = stream.readline()
        if not raw:
            eof = True
            break
        n += 1
        if n < offset:
            continue
        try:
            line = raw.rstrip(b"\r\n").decode("utf-8")
        except UnicodeDecodeError:
            raise SystemExit(f"{path}: not UTF-8 text — use bash to inspect or convert it (e.g. iconv)")
        if len(line) > LINE_CHAR_CAP:
            line = line[:LINE_CHAR_CAP] + f" …[+{len(line) - LINE_CHAR_CAP} chars]"
        if kept and size + len(line) + 1 > MAX_BYTES:
            break  # this line stays for the next window
        kept.append(line)
        size += len(line) + 1
    if not eof and len(kept) == limit:
        eof = not stream.readline()
    return kept, eof, n if eof else None


def main():
    # the host speaks UTF-8 on all three pipes; a Windows pipe would otherwise
    # default to the console codepage and choke on the first "—" or "≥"
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    if "-h" in sys.argv or "--help" in sys.argv:
        print(__doc__.strip())
        return
    args = json.loads(sys.stdin.readline())
    path = args["path"]
    offset = int(args.get("offset") or 1)
    limit = min(int(args.get("limit") or MAX_LINES), MAX_LINES)
    if offset < 1:
        raise SystemExit("zread: offset is 1-based (0 means 1)")
    if not os.path.isfile(path):
        raise SystemExit(f"cannot read {path}: no such file")
    stream, _ = open_stream(path)
    try:
        kept, eof, total = window(stream, path, offset, limit)
    finally:
        stream.close()
    if not kept:
        if offset == 1:
            return  # an empty file reads as empty, like `read`
        raise SystemExit(f"offset {offset} is past the end of the file ({total} lines)")
    out = "\n".join(kept)
    if offset == 1 and eof:
        print(out)  # the whole file fit: bare, like `read`
        return
    last = offset + len(kept) - 1
    note = f"[Showing lines {offset}-{last} of {total if eof else f'≥{last}'}."
    if not eof:
        note += f" Use offset={last + 1} to continue."
    print(out + "\n\n" + note + "]")


if __name__ == "__main__":
    main()
