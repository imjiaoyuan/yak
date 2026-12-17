//! File reading behind the agent's `read` tool: plain text only,
//! streamed through a line window (`window`). Everything else is refused
//! as binary with a bounded local command (pdftotext, samtools, duckdb,
//! ...) — parsing other formats is the model's job via the bash tool, not
//! the binary's.

mod lines;

use std::io::{BufRead, BufReader};
use std::path::Path;

/// Per-line character cap applied to windowed lines.
pub(crate) const LINE_CHAR_CAP: usize = 2000;

/// Suffixes refused before any sniffing: known-binary families and the
/// formats deliberately left to local tooling.
const BINARY_EXTS: &[&str] = &[
    // images, documents, archives, executables, media
    "png", "jpg", "jpeg", "gif", "webp", "ico", "pdf", "xls", "doc", "ppt", "zip", "gz", "bgz",
    "tgz", "tar", "7z", "rar", "zst", "xz", "bz2", "lz4", "exe", "dll", "so", "dylib", "class",
    "jar", "wasm", "mp3", "mp4", "mov", "avi",
    // databases, columnar stores, arrays, serialized objects
    "sqlite", "sqlite3", "db", "duckdb", "parquet", "feather", "arrow", "ipc", "avro", "orc",
    "hdf5", "h5", "npy", "npz", "pkl", "joblib", "rds", "rda", "rdata", "dta", "sav", "sas7bdat",
    // alignments, their indexes, single-cell and genome-browser formats
    "bam", "cram", "bcf", "bai", "csi", "tbi", "crai", "gzi", "h5ad", "loom", "bw", "bigwig", "bb",
    "bigbed",
];

/// Trailing suffixes that only compress: the suffix before them names the
/// format (`x.vcf.gz` is a VCF) and picks the hint.
const COMPRESS_EXTS: &[&str] = &["gz", "bgz", "zst", "xz", "bz2", "lz4"];

/// Leading signatures of binary streams whose first 8 KiB need not hold a
/// NUL; the suffix table names them, these catch the nameless ones.
const BINARY_MAGICS: &[(&[u8], &str)] = &[
    (b"\x28\xb5\x2f\xfd", "zst"), // zstd
    (b"\x04\x22\x4d\x18", "lz4"), // lz4 frame
    (b"BZh", "bz2"),              // bzip2
    (b"PAR1", "parquet"),         // parquet
];

/// A line count that is exact only when the scan reached end-of-input.
pub enum LineCount {
    Exact(usize),
    AtLeast(usize),
}

impl LineCount {
    /// "3" or "≥3": rendered into headers and continuation notes.
    pub fn describe(&self) -> String {
        match self {
            LineCount::Exact(n) => n.to_string(),
            LineCount::AtLeast(n) => format!("≥{n}"),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io(String),
    /// the scan was aborted by a cooperative interrupt (ctrl-c) mid-read.
    Interrupted,
    /// a format we do not parse: the suffix that named it ("" when only
    /// the bytes did) and a bounded local command when one is known.
    Binary {
        format: String,
        hint: Option<&'static str>,
    },
    /// the bytes are not UTF-8 — reported instead of transliterated.
    NonUtf8,
}

pub struct Window {
    pub lines: Vec<String>,
    pub total: LineCount,
    /// 1-based file line number of `lines[0]`; 0 when offset ran past EOF.
    pub start: usize,
    /// the scan reached end-of-input inside the window.
    pub eof: bool,
    /// true byte length of `lines[0]` before the per-line char cap.
    pub first_line_bytes: usize,
    /// whether `lines[0]` was char-capped.
    pub first_line_capped: bool,
}

/// Windowed read for the agent's read tool: one open, one stat; the sniff
/// peeks the buffer without consuming, so the scan rereads it.
pub fn window(path: &Path, offset: usize, limit: usize) -> Result<Window, Error> {
    let ext = ext_of(path);
    if BINARY_EXTS.contains(&ext.as_str()) {
        let format = format_ext(path);
        let command = hint(&format).or_else(|| hint(&ext));
        return Err(Error::Binary {
            format,
            hint: command,
        });
    }
    let file = std::fs::File::open(path).map_err(io_err)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let head = reader.fill_buf().map_err(io_err)?;
    if let Some(format) = sniffed(head) {
        return Err(Error::Binary {
            format: format.to_string(),
            hint: hint(format),
        });
    }
    let w =
        lines::window_reader(&mut reader, offset.max(1), limit.max(1)).map_err(|e| match e {
            lines::WindowError::Io(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                Error::Interrupted
            }
            lines::WindowError::Io(e) => io_err(e),
            lines::WindowError::NonUtf8 => Error::NonUtf8,
        })?;
    Ok(Window {
        lines: w.lines,
        total: w.total,
        start: w.start,
        eof: w.eof,
        first_line_bytes: w.first_line_bytes,
        first_line_capped: w.first_line_capped,
    })
}

/// A NUL in the first 8 KiB means binary; a signature we can name
/// comes first, so a suffix-less file is still told apart. The nameless
/// NUL case yields "".
fn sniffed(head: &[u8]) -> Option<&'static str> {
    if let Some((_, ext)) = BINARY_MAGICS.iter().find(|(sig, _)| head.starts_with(sig)) {
        return Some(ext);
    }
    if head.iter().take(8192).any(|&b| b == 0) {
        return Some("");
    }
    None
}

/// The suffix naming the format: a trailing compression suffix gives way
/// to the one before it, and `tgz` is a tar.
fn format_ext(path: &Path) -> String {
    let ext = ext_of(path);
    if ext == "tgz" {
        return "tar".to_string();
    }
    if COMPRESS_EXTS.contains(&ext.as_str())
        && let Some(inner) = path
            .file_stem()
            .and_then(|stem| Path::new(stem).extension())
            .and_then(|e| e.to_str())
    {
        return inner.to_lowercase();
    }
    ext
}

/// Bounded local commands for the formats we refuse to parse; `FILE`
/// stands for the path. Headers and streams are capped: an unbounded dump
/// only ever shows the model its tail.
fn hint(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "pdf" => "pdftotext FILE -",
        "bam" | "cram" => "samtools view -H FILE",
        "bcf" | "vcf" => "bcftools view -h FILE",
        "parquet" | "feather" | "arrow" | "ipc" | "avro" | "orc" => {
            "duckdb -c \"DESCRIBE SELECT * FROM 'FILE'\""
        }
        "hdf5" | "h5" | "h5ad" | "loom" => "h5ls FILE",
        "sqlite" | "sqlite3" | "db" => "sqlite3 FILE .schema",
        "duckdb" => "duckdb FILE -c \"SHOW TABLES\"",
        "bw" | "bigwig" => "bigWigInfo FILE",
        "bb" | "bigbed" => "bigBedInfo FILE",
        "npy" => "python -c \"import numpy as np; print(np.load('FILE').shape)\"",
        "npz" => "python -c \"import numpy as np; print(np.load('FILE').files)\"",
        "rds" => "Rscript -e \"print(readRDS('FILE'))\"",
        "rda" | "rdata" => "Rscript -e \"load('FILE'); print(ls())\"",
        "xls" | "doc" | "ppt" => "libreoffice --headless --convert-to csv FILE",
        "tar" => "tar tf FILE | head -100",
        "zip" => "unzip -l FILE | head -100",
        "7z" => "7z l FILE | head -100",
        "gz" | "bgz" => "zcat FILE | head -200",
        "zst" => "zstdcat FILE | head -200",
        "xz" => "xzcat FILE | head -200",
        "bz2" => "bzcat FILE | head -200",
        "lz4" => "lz4cat FILE | head -200",
        _ => return None,
    })
}

fn io_err(e: std::io::Error) -> Error {
    Error::Io(e.to_string())
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nul_or_a_named_signature_means_binary() {
        assert_eq!(sniffed(b"plain text\nlines"), None);
        assert_eq!(sniffed(b"tex\0t"), Some(""));
        assert_eq!(sniffed(b"\x28\xb5\x2f\xfd\x01\x02\x03"), Some("zst"));
        assert_eq!(sniffed(b"\x04\x22\x4d\x18\x10\x20"), Some("lz4"));
        assert_eq!(sniffed(b"BZh91AY&SY"), Some("bz2"));
        assert_eq!(
            sniffed(b"PAR1\x15\x02\x00"),
            Some("parquet"),
            "the signature names it even with a NUL"
        );
        let mut far = vec![b'a'; 9000];
        far.push(0);
        assert_eq!(
            sniffed(&far),
            None,
            "a NUL past the first 8 KiB is not a signal"
        );
    }

    /// The suffix under a trailing compression suffix names the format and
    /// picks the hint; without one the compression itself does.
    #[test]
    fn a_compressed_format_keeps_its_own_hint() {
        assert_eq!(format_ext(Path::new("x.vcf.gz")), "vcf");
        assert_eq!(format_ext(Path::new("x.fa.zst")), "fa");
        assert_eq!(format_ext(Path::new("x.tgz")), "tar");
        assert_eq!(format_ext(Path::new("x.GZ")), "gz");
        assert_eq!(format_ext(Path::new("x.txt")), "txt");
        assert_eq!(hint("vcf"), Some("bcftools view -h FILE"));
        assert_eq!(hint("fa"), None);
        assert_eq!(hint("gz"), Some("zcat FILE | head -200"));
        assert_eq!(hint("txt"), None);
    }

    #[test]
    fn a_compressed_file_falls_back_to_its_compression_hint() {
        let dir = crate::core::testutil::scratch_dir("read-gz");
        let path = dir.join("x.fa.gz");
        std::fs::write(&path, [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]).unwrap();
        match window(&path, 1, 10) {
            Err(Error::Binary { format, hint }) => {
                assert_eq!(format, "fa");
                assert_eq!(hint, Some("zcat FILE | head -200"));
            }
            other => panic!("expected a binary refusal, got ok={}", other.is_ok()),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A suffix-less stream is still refused by its bytes, and named.
    #[test]
    fn a_nameless_stream_is_refused_by_its_signature() {
        let dir = crate::core::testutil::scratch_dir("read-nameless");
        let path = dir.join("blob");
        std::fs::write(&path, b"\x28\xb5\x2f\xfd\x01\x02\x03\x04\x05\x06\x07\x08").unwrap();
        match window(&path, 1, 10) {
            Err(Error::Binary { format, hint }) => {
                assert_eq!(format, "zst");
                assert_eq!(hint, Some("zstdcat FILE | head -200"));
            }
            other => panic!("expected a binary refusal, got ok={}", other.is_ok()),
        }
        std::fs::write(&path, b"plain text\n").unwrap();
        assert!(window(&path, 1, 10).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
