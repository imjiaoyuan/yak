//! Inline live footer: the status bar and running-task composer follow the
//! current content instead of being pinned to the terminal bottom.
//!
//! The footer is a transient block painted immediately after the content
//! cursor. Every content write erases the old footer relative to that cursor,
//! writes the new text, and repaints the footer below the new content. When
//! content is short the remaining blank rows stay below the input; once the
//! content reaches the bottom the terminal's normal screen scroll carries the
//! transcript into scrollback and the footer naturally reaches the bottom.
//!
//! No absolute cursor coordinates or scroll regions are used, so manual
//! scrollback and window resizes do not get yanked by explicit positioning.

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::core::sync::lock;
use crate::term::lineedit::LiveInput;

/// A native conhost resize reflows the screen buffer on its own window thread.
/// Repainting while the geometry is still moving is both wrong (the cached
/// row/column no longer matches) and unsafe on legacy conhost, which has
/// fast-failed on erase/repaint bursts while its buffer is mid-resize. Wait
/// for the size to stay put for this long, then repaint once from its final
/// geometry. Streaming output is held during the same window and flushed in
/// order as soon as the size is stable.
const RESIZE_SETTLE: Duration = Duration::from_millis(80);

struct LiveState {
    active: bool,
    painted: bool,
    input: Option<LiveInput>,
    lanes: Vec<(String, String)>,
    /// Output held back while the user reads scrollback; flushed as soon as
    /// the viewport returns to the live cursor.
    deferred: String,
    /// Physical cursor column relative to the current content line (1-based,
    /// clamped to `cols`; `pending_wrap` records the exact-margin state).
    col: usize,
    /// The last content character filled the final column; the next printable
    /// character wraps to the following row.
    pending_wrap: bool,
    /// The footer draw already moved past a full content line; one following
    /// newline belongs to that wrap and must not create a blank row.
    after_wrap: bool,
    last: Option<(usize, Vec<String>, bool, usize)>,
    /// Last observed console geometry and when it last changed. A change
    /// starts (or extends) the resize settle window; geometry that has not
    /// been observed yet is accepted immediately (first paint).
    geometry: Option<(usize, usize, Instant)>,
}

impl LiveState {
    const fn new() -> Self {
        Self {
            active: false,
            painted: false,
            input: None,
            lanes: Vec::new(),
            deferred: String::new(),
            col: 1,
            pending_wrap: false,
            after_wrap: false,
            last: None,
            geometry: None,
        }
    }

    /// Whether painting must wait for the console window to stop moving.
    fn geometry_settling(&mut self, cols: usize, rows: usize, now: Instant) -> bool {
        match self.geometry {
            None => {
                self.geometry = Some((cols, rows, now));
                false
            }
            Some((old_cols, old_rows, since)) if old_cols == cols && old_rows == rows => {
                now.saturating_duration_since(since) < RESIZE_SETTLE
            }
            _ => {
                self.geometry = Some((cols, rows, now));
                true
            }
        }
    }
}

fn state() -> &'static Mutex<LiveState> {
    static STATE: OnceLock<Mutex<LiveState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(LiveState::new()))
}

/// Start the inline footer for one running task. `input` is the shared live
/// composer state the footer renders.
pub(crate) fn activate(input: LiveInput) -> bool {
    use std::io::IsTerminal;
    if !crate::theme::cursor().rows_live || !std::io::stdout().is_terminal() {
        return false;
    }
    if super::rows() < 2 {
        return false;
    }
    let _row = lock(crate::theme::row_lock());
    let mut st = lock(state());
    if st.active {
        // replace an older session's footer without leaving stale rows
        let clear = erase_sequence(&st);
        if !clear.is_empty() {
            let _ = std::io::stderr().write_all(clear.as_bytes());
            let _ = std::io::stderr().flush();
        }
        st.painted = false;
    }
    st.active = true;
    st.painted = false;
    st.input = Some(input);
    st.lanes.clear();
    st.deferred.clear();
    st.col = 1;
    st.pending_wrap = false;
    st.after_wrap = false;
    st.last = None;
    st.geometry = None;
    draw_locked(&mut st, true);
    true
}

/// Remove the inline footer and show the cursor again, leaving it parked at
/// the content end where the idle prompt (or next chrome) continues.
pub(crate) fn deactivate() {
    let _row = lock(crate::theme::row_lock());
    let mut st = lock(state());
    if !st.active {
        return;
    }
    let mut out = erase_sequence(&st);
    st.painted = false;
    if !st.deferred.is_empty() {
        out.push_str(&st.deferred);
        st.deferred.clear();
    }
    let c = crate::theme::cursor();
    out.push_str(c.show());
    let _ = std::io::stderr().write_all(out.as_bytes());
    let _ = std::io::stderr().flush();
    st.active = false;
    st.painted = false;
    st.input = None;
    st.lanes.clear();
    st.last = None;
}

/// Repaint the footer in place (input edit, status change, resize). Does
/// nothing when the footer is unchanged.
pub(crate) fn refresh() {
    let _row = lock(crate::theme::row_lock());
    let mut st = lock(state());
    if !st.active {
        return;
    }
    let cols = super::columns();
    let rows = super::rows();
    if st.geometry_settling(cols, rows, Instant::now()) {
        return;
    }
    // Do not disturb the viewport while the user is reading history; the
    // deferred stream is flushed once they return to the live bottom. A
    // resize is different: it is an explicit user action and the footer must
    // follow the new window geometry even when the old viewport no longer
    // contains the cursor.
    let resized = st
        .last
        .as_ref()
        .is_some_and(|(old_cols, _, _, old_rows)| *old_cols != cols || *old_rows != rows);
    if crate::platform::viewport_scrolled_away() && !resized {
        return;
    }
    if !st.deferred.is_empty() {
        let pending = std::mem::take(&mut st.deferred);
        emit_locked(&mut st, &pending, false);
        return;
    }
    draw_locked(&mut st, false);
}

/// Replace the transient tool lane rows shown above the status bar.
pub(crate) fn set_lanes(lanes: Vec<(String, String)>) {
    let _row = lock(crate::theme::row_lock());
    let mut st = lock(state());
    if !st.active {
        return;
    }
    if st.lanes == lanes {
        return;
    }
    st.lanes = lanes;
    let cols = super::columns();
    let rows = super::rows();
    if st.geometry_settling(cols, rows, Instant::now()) {
        return;
    }
    let resized = st
        .last
        .as_ref()
        .is_some_and(|(old_cols, _, _, old_rows)| *old_cols != cols || *old_rows != rows);
    if (!crate::platform::viewport_scrolled_away() || resized) && st.deferred.is_empty() {
        draw_locked(&mut st, false);
    }
}

/// Content written by the model stream or chrome. The footer is erased from
/// the current content end, the text is written, and the footer is repainted
/// directly beneath the new content.
pub(crate) fn write_stdout(text: &str) {
    write_content(text, true);
}

/// Chrome written to stderr while a task runs (tool lines, notices, steering).
pub(crate) fn write_stderr(text: &str) {
    write_content(text, false);
}

fn write_content(text: &str, to_stdout: bool) {
    if text.is_empty() {
        return;
    }
    let _row = lock(crate::theme::row_lock());
    let mut st = lock(state());
    if !st.active {
        use std::io::Write as _;
        if to_stdout {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        } else {
            let mut out = std::io::stderr().lock();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        }
        return;
    }
    let cols = super::columns();
    let rows = super::rows();
    if st.geometry_settling(cols, rows, Instant::now()) {
        // A resize reflows the buffer on conhost's own thread. Buffer the
        // stream until the geometry is stable instead of racing it with
        // erase/repaint sequences; the next refresh or write flushes this
        // text in order, so no transcript data is dropped.
        st.deferred.push_str(text);
        return;
    }
    if crate::platform::viewport_scrolled_away() {
        st.deferred.push_str(text);
        return;
    }
    if !st.deferred.is_empty() {
        // Output that was deferred while scrolled away or while the window
        // was settling must be emitted before this newer chunk, on the same
        // handle, or the transcript would arrive out of order.
        let mut combined = std::mem::take(&mut st.deferred);
        combined.push_str(text);
        emit_locked(&mut st, &combined, to_stdout);
    } else {
        emit_locked(&mut st, text, to_stdout);
    }
}

/// Write one content chunk to the live terminal with the footer moved below
/// it. Caller holds both the row lock and the live-state lock.
fn emit_locked(st: &mut LiveState, text: &str, to_stdout: bool) {
    // A footer draw can consume the newline that ends an exact-width row;
    // drop the following newline so it cannot turn into an empty row.
    let cleaned;
    let text = if st.after_wrap {
        let (adjusted, _consumed) = strip_leading_newline(text);
        st.after_wrap = false;
        cleaned = adjusted;
        cleaned.as_str()
    } else {
        text
    };

    let mut out = String::new();
    if st.painted {
        out.push_str(&erase_sequence(st));
        st.painted = false;
    }
    out.push_str(text);
    if to_stdout {
        let mut stream = std::io::stdout().lock();
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    } else {
        let mut stream = std::io::stderr().lock();
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    }
    track(st, text, super::columns().max(1));
    draw_locked(st, false);
}

fn draw_locked(st: &mut LiveState, force: bool) {
    if !st.active {
        return;
    }
    let Some(input) = st.input.clone() else {
        return;
    };
    let cols = super::columns().max(1);
    let rows = super::rows().max(1);
    let lines = input.footer_lines(&st.lanes, cols);
    let signature = (cols, lines.clone(), st.col == 1, rows);
    let resized = st
        .last
        .as_ref()
        .is_some_and(|(old_cols, _, _, old_rows)| *old_cols != cols || *old_rows != rows);
    if !force && !resized && st.painted && st.last.as_ref() == Some(&signature) {
        return;
    }

    let c = crate::theme::cursor();
    let mut out = String::new();
    if st.painted {
        out.push_str(&erase_sequence(st));
        st.painted = false;
    }

    // A full-width content row leaves the cursor pending on the last cell.
    // Move to the next row once here; the next newline (which belongs to
    // that row) is swallowed by `write_content`.
    if st.pending_wrap {
        out.push('\n');
        st.pending_wrap = false;
        st.col = 1;
        st.after_wrap = true;
    }

    let line_start = st.col == 1;
    let line_count = lines.len().max(1);
    out.push_str(c.hide());
    if line_start {
        out.push('\r');
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(c.clear_line);
            out.push_str(line);
        }
        if line_count > 1 {
            out.push_str(&c.up(line_count - 1));
        }
        out.push_str(&c.column(1));
    } else {
        // Start the footer on the row after the partial content line.
        out.push('\n');
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(c.clear_line);
            out.push_str(line);
        }
        out.push_str(&c.up(line_count));
        out.push_str(&c.column(st.col));
    }
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(out.as_bytes());
    let _ = err.flush();
    st.painted = true;
    st.last = Some(signature);
    if resized {
        let below = if line_start {
            line_count - 1
        } else {
            line_count
        };
        crate::platform::ensure_cursor_footer_visible(below);
    }
}

/// Erase the currently painted footer relative to the parked content cursor
/// and leave the cursor back at that content position.
fn erase_sequence(st: &LiveState) -> String {
    if !st.painted {
        return String::new();
    }
    let c = crate::theme::cursor();
    let mut out = String::new();
    if st.col == 1 {
        // Content ended at line start; the footer begins on this same row.
        out.push('\r');
        out.push_str(c.clear_below());
        out.push_str(&c.column(1));
    } else {
        // Content ends mid-line; the footer begins on the following row.
        out.push_str(&c.down(1));
        out.push('\r');
        out.push_str(c.clear_below());
        out.push_str(&c.up(1));
        out.push_str(&c.column(st.col));
    }
    out
}

/// Advance the tracked cursor over visible output, ignoring ANSI sequences.
fn track(st: &mut LiveState, text: &str, cols: usize) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i = skip_escape(bytes, i);
            continue;
        }
        match b {
            b'\r' | b'\n' => {
                st.col = 1;
                st.pending_wrap = false;
                st.after_wrap = false;
                i += 1;
            }
            b'\t' => {
                let next = ((st.col.saturating_sub(1)) / 8 + 1) * 8 + 1;
                st.col = next.min(cols);
                st.pending_wrap = st.col >= cols;
                i += 1;
            }
            0x20..=0x7e | 0x80..=0xff => {
                let rest = &text[i..];
                let ch = rest.chars().next().unwrap_or(' ');
                let len = ch.len_utf8();
                let w = crate::core::render_md::char_width(ch);
                i += len;
                if w == 0 {
                    continue;
                }
                if st.pending_wrap {
                    st.pending_wrap = false;
                    st.col = 1;
                }
                if st.col + w - 1 > cols {
                    st.col = 1;
                }
                st.col += w;
                if st.col > cols {
                    st.col = cols;
                    st.pending_wrap = true;
                }
            }
            _ => i += 1,
        }
    }
}

fn skip_escape(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    if i >= bytes.len() {
        return i;
    }
    match bytes[i] {
        b'[' => {
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
        }
        b']' => {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    i += 1;
                    break;
                }
                if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                    i += 2;
                    break;
                }
                i += 1;
            }
        }
        _ => i += 1,
    }
    i
}

/// Drop the first newline in `text`, preserving any leading ANSI sequences.
/// Returns the adjusted text and whether a newline was consumed.
fn strip_leading_newline(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i = skip_escape(bytes, i);
            continue;
        }
        if bytes[i] == b'\r' || bytes[i] == b'\n' {
            let end = if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i + 2
            } else {
                i + 1
            };
            let mut adjusted = String::with_capacity(text.len());
            adjusted.push_str(&text[..i]);
            adjusted.push_str(&text[end..]);
            return (adjusted, true);
        }
        break;
    }
    (text.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_wraps_at_the_terminal_edge_and_tracks_newlines() {
        let mut st = LiveState::new();
        st.active = true;
        track(&mut st, "hello", 80);
        assert_eq!(st.col, 6);
        assert!(!st.pending_wrap);
        st.col = 79;
        track(&mut st, "ab", 80);
        assert_eq!(st.col, 80);
        assert!(st.pending_wrap);
        track(&mut st, "c", 80);
        assert_eq!(st.col, 2);
        assert!(!st.pending_wrap);
        track(&mut st, "\n", 80);
        assert_eq!(st.col, 1);
    }

    #[test]
    fn tracking_ignores_ansi_and_counts_wide_characters() {
        let mut st = LiveState::new();
        st.active = true;
        track(&mut st, "\x1b[31m中\x1b[0m", 80);
        assert_eq!(st.col, 3);
        track(&mut st, "\t", 80);
        assert_eq!(st.col, 9);
    }

    #[test]
    fn strip_leading_newline_keeps_ansi_prefix_and_consumes_one_break() {
        let (text, consumed) = strip_leading_newline("\nnext");
        assert!(consumed);
        assert_eq!(text, "next");
        let (text, consumed) = strip_leading_newline("\r\nnext");
        assert!(consumed);
        assert_eq!(text, "next");
        let (text, consumed) = strip_leading_newline("\x1b[31m\nnext");
        assert!(consumed);
        assert_eq!(text, "\x1b[31mnext");
        let (text, consumed) = strip_leading_newline("plain\nline");
        assert!(!consumed);
        assert_eq!(text, "plain\nline");
    }

    #[test]
    fn geometry_changes_wait_until_the_console_size_is_stable() {
        let mut st = LiveState::new();
        let t0 = Instant::now();
        assert!(!st.geometry_settling(100, 30, t0));
        // A new size starts the settle window and suppresses painting.
        assert!(st.geometry_settling(80, 30, t0 + Duration::from_millis(1)));
        assert!(st.geometry_settling(80, 30, t0 + Duration::from_millis(40)));
        // Another drag step restarts it.
        assert!(st.geometry_settling(70, 30, t0 + Duration::from_millis(50)));
        assert!(st.geometry_settling(70, 30, t0 + Duration::from_millis(90)));
        // Once the same geometry survives the settle window, repaint again.
        assert!(!st.geometry_settling(70, 30, t0 + Duration::from_millis(200)));
        assert!(!st.geometry_settling(70, 30, t0 + Duration::from_millis(300)));
    }
}
