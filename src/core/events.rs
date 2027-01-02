//! Append-only RPC event journal: one JSONL file per conversation under
//! `user_dir()/events/<thread id>.jsonl`. Records are the exact stamped event
//! objects the RPC wire emitted, so a supervising client can replay past
//! events after a reconnect or process restart by line cursor.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Handle over the event-journal directory.
pub struct Journal {
    dir: PathBuf,
}

/// One open append handle for a thread's journal: the per-event cost is one
/// write instead of open/append/close on every streaming record.
pub struct JournalWriter {
    file: fs::File,
    path: PathBuf,
}

impl JournalWriter {
    pub fn append(&mut self, event: &serde_json::Value) -> Result<(), String> {
        let mut line = serde_json::to_string(event).map_err(|e| e.to_string())?;
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .map_err(|e| format!("cannot write event journal {}: {e}", self.path.display()))
    }
}

impl Journal {
    /// Default journal under the user state root.
    pub fn open() -> Result<Journal, String> {
        Journal::open_path(&crate::core::config::events_dir())
    }

    pub fn open_path(dir: &Path) -> Result<Journal, String> {
        Ok(Journal {
            dir: dir.to_path_buf(),
        })
    }

    fn path(&self, thread: &str) -> Result<PathBuf, String> {
        if thread.is_empty() || thread.contains(['/', '\\']) || thread.contains("..") {
            return Err(format!("invalid thread id for event journal: {thread:?}"));
        }
        Ok(self.dir.join(format!("{thread}.jsonl")))
    }

    /// Open one append handle for `thread`, creating the private directory
    /// and 0600 file on first use. One `write_all` under append keeps
    /// concurrent processes from interleaving records.
    pub fn writer(&self, thread: &str) -> Result<JournalWriter, String> {
        let path = self.path(thread)?;
        crate::core::fsx::create_private_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&path)
            .map_err(|e| format!("cannot write event journal {}: {e}", path.display()))?;
        Ok(JournalWriter { file, path })
    }

    /// Append one event record for `thread` through a fresh short-lived
    /// handle; long-lived writers keep a [`JournalWriter`] instead.
    #[cfg(test)]
    pub fn append(&self, thread: &str, event: &serde_json::Value) -> Result<(), String> {
        self.writer(thread)?.append(event)
    }

    /// Read up to `limit` records starting at line offset `after`; returns
    /// `(records, has_more)`. A missing journal is an empty replay; a corrupt
    /// line fails loudly instead of silently skipping history.
    #[cfg(test)]
    pub fn read(
        &self,
        thread: &str,
        after: usize,
        limit: usize,
    ) -> Result<(Vec<serde_json::Value>, bool), String> {
        self.read_page(thread, after, limit)
            .map(|(records, _, more)| (records, more))
    }

    /// Snapshot the sealed prefix without blocking a live writer. The cursor
    /// counts physical lines, including blank lines, not just returned events.
    pub fn read_page(
        &self,
        thread: &str,
        after: usize,
        limit: usize,
    ) -> Result<(Vec<serde_json::Value>, usize, bool), String> {
        use std::io::Read;
        if limit == 0 {
            return Err("event journal `limit` must be positive".to_string());
        }
        let path = self.path(thread)?;
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), after, false));
            }
            Err(e) => {
                return Err(format!("cannot read event journal {}: {e}", path.display()));
            }
        };
        let ceiling = file
            .metadata()
            .map_err(|e| format!("cannot stat event journal {}: {e}", path.display()))?
            .len();
        let mut reader = BufReader::new(file.take(ceiling));
        let mut records = Vec::new();
        let mut next = after;
        let mut line_no = 0;
        let mut raw = Vec::new();
        loop {
            raw.clear();
            let read = reader
                .read_until(b'\n', &mut raw)
                .map_err(|e| format!("cannot read event journal {}: {e}", path.display()))?;
            if read == 0 || raw.last() != Some(&b'\n') {
                break;
            }
            let cursor = line_no;
            line_no += 1;
            if cursor < after {
                continue;
            }
            if raw.iter().all(u8::is_ascii_whitespace) {
                next = line_no;
                continue;
            }
            if records.len() == limit {
                return Ok((records, next, true));
            }
            let record: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| {
                format!(
                    "event journal {}: corrupt record on line {line_no} ({e})",
                    path.display()
                )
            })?;
            records.push(record);
            next = line_no;
        }
        Ok((records, next, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        crate::core::testutil::scratch_path(&format!("events-{tag}"))
    }

    #[test]
    fn replay_cursor_counts_blank_lines_and_ignores_unsealed_bytes() {
        let dir = scratch("live-page");
        fs::create_dir_all(&dir).unwrap();
        let journal = Journal::open_path(&dir).unwrap();
        let path = dir.join("th1.jsonl");
        let bytes = b"{\"type\":\"a\"}\n\n{\"type\":\"b\"}\n{\"partial\":\"\xe4";
        fs::write(&path, bytes).unwrap();
        let (first, next, more) = journal.read_page("th1", 0, 1).unwrap();
        assert_eq!(first[0]["type"], "a");
        assert_eq!(next, 2);
        assert!(more);
        let (second, next, more) = journal.read_page("th1", next, 1).unwrap();
        assert_eq!(second[0]["type"], "b");
        assert_eq!(next, 3);
        assert!(!more);
        assert_eq!(fs::read(path).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn append_and_read_pages_with_line_cursors() {
        let dir = scratch("pages");
        let journal = Journal::open_path(&dir).unwrap();
        for i in 1..=5 {
            journal
                .append(
                    "th1",
                    &serde_json::json!({"type":"text", "seq": i, "text": format!("chunk {i}")}),
                )
                .unwrap();
        }
        let (page, more) = journal.read("th1", 0, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0]["text"], "chunk 1");
        assert!(more);
        let (page, more) = journal.read("th1", 2, 2).unwrap();
        assert_eq!(page[0]["seq"], 3);
        assert_eq!(page[1]["seq"], 4);
        assert!(more);
        let (page, more) = journal.read("th1", 4, 2).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["seq"], 5);
        assert!(!more);
        let (page, more) = journal.read("th1", 99, 2).unwrap();
        assert!(page.is_empty() && !more);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_journal_reads_empty_and_corrupt_records_fail_loudly() {
        let dir = scratch("missing");
        let journal = Journal::open_path(&dir).unwrap();
        let (page, more) = journal.read("th1", 0, 10).unwrap();
        assert!(page.is_empty() && !more);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("th1.jsonl"), "not json\n").unwrap();
        let err = journal.read("th1", 0, 10).unwrap_err();
        assert!(err.contains("corrupt record"), "{err}");
        assert!(
            journal
                .read("../bad", 0, 10)
                .unwrap_err()
                .contains("invalid thread id")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
