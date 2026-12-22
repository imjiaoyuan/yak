//! Cross-platform terminal, shell and desktop primitives.
//!
//! The public entry point is this module. Linux, macOS and Windows each
//! provide a complete implementation behind the same surface; there is no
//! platform fallback that silently weakens a feature.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(target_os = "windows")]
mod windows;

/// The cooperative interrupt flag: SIGINT and ctrl+c handlers set it, the
/// long-running loops poll it. Lives here so the SIGINT handlers in the
/// platform leaves can set it without reaching up into `core::http`; core
/// re-exports the same three functions so existing callers stay put.
pub mod interrupt {
    use super::AtomicBool;

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    pub fn request() {
        INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn clear() {
        INTERRUPTED.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn checked() -> bool {
        INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn flag() -> &'static AtomicBool {
        &INTERRUPTED
    }
}

#[cfg(target_os = "linux")]
use linux::configure_shell_command;
#[cfg(target_os = "macos")]
use macos::configure_shell_command;
#[cfg(target_os = "windows")]
use windows::configure_shell_command;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::*;
#[cfg(target_os = "windows")]
pub use windows::*;

/// Whether the user scrolled the terminal viewport away from the live cursor.
/// Only the native Windows console exposes this; other terminals implement
/// scroll lock themselves.
pub fn viewport_scrolled_away() -> bool {
    #[cfg(target_os = "windows")]
    return windows::viewport_scrolled_away();
    #[cfg(not(target_os = "windows"))]
    false
}

/// Keep the rows below the buffer cursor inside the visible window after a
/// terminal resize. No-op on Unix, whose terminals reflow and keep the cursor
/// in view themselves.
pub fn ensure_cursor_footer_visible(rows_below_cursor: usize) {
    #[cfg(target_os = "windows")]
    windows::ensure_cursor_footer_visible(rows_below_cursor);
    #[cfg(not(target_os = "windows"))]
    let _ = rows_below_cursor;
}

/// Windows repair for a mandatory integrity label that blocks writing into
/// yak's own state directories; `false` wherever the concept does not exist.
/// See the Windows leaf for the exact semantics.
#[cfg(not(target_os = "windows"))]
pub fn repair_write_integrity(_path: &Path, _boundary: &Path) -> bool {
    false
}

/// Keep a resident extension and its child processes in a separate group so
/// a timed-out call can stop the whole tree, not only the protocol parent.
pub fn configure_extension_command(command: &mut Command) {
    configure_shell_command(command);
}

/// Like run_shell, but complete stdout lines stream to the callback live.
/// (Lives here because it has no platform content — each backend only picks
/// the shell spec and process-group details.)
pub fn run_shell_stream(
    cmd: &str,
    cwd: &Path,
    timeout: u64,
    interrupt: &AtomicBool,
    on_stdout_line: &mut dyn FnMut(&str),
) -> ShellOutcome {
    let spec = shell_spec();
    run_shell_prepared(&spec, cmd, cwd, None, timeout, interrupt, on_stdout_line)
}

/// Run a shell command interactively with inherited stdio.
pub fn run_shell_interactive(cmd: &str, cwd: &Path) -> std::io::Result<std::process::ExitStatus> {
    build_shell_command(&shell_spec(), cmd, cwd).status()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!("yak supports Linux, macOS and Windows only");

/// One raw byte from the terminal, or a poll timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawByte {
    Key(u8),
    Timeout,
}

impl RawByte {
    /// The keystroke, if this read produced one.
    pub fn key(self) -> Option<u8> {
        match self {
            RawByte::Key(b) => Some(b),
            RawByte::Timeout => None,
        }
    }
}

/// What a clipboard image paste produced: the image itself (the caller sniffs
/// it and writes it to a temp file) or the path of a copied image file — a
/// file manager's copy carries a `text/uri-list`, not pixels.
pub enum Clip {
    Bytes(Vec<u8>),
    File(PathBuf),
}

/// Terminal dimensions in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

/// The shell used for agent commands and REPL passthrough.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellSpec {
    pub program: String,
    pub prefix_args: Vec<String>,
    pub powershell: bool,
}

impl ShellSpec {
    pub fn platform_default() -> ShellSpec {
        #[cfg(target_os = "windows")]
        {
            ShellSpec {
                program: "powershell.exe".into(),
                prefix_args: vec!["-NoProfile".into(), "-Command".into()],
                powershell: true,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            ShellSpec {
                program: "sh".into(),
                prefix_args: vec!["-c".into()],
                powershell: false,
            }
        }
    }

    /// Parse `YAK_SHELL`.
    ///
    /// The basename decides the argument style; names that are not known shell
    /// programs use the POSIX `-c` convention. This is an explicit user
    /// override, so unknown programs are kept verbatim rather than replaced.
    pub fn from_name(name: &str) -> ShellSpec {
        let program = name.trim().to_string();
        let base = std::path::Path::new(&program)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&program)
            .to_ascii_lowercase();
        match base.as_str() {
            "cmd" | "cmd.exe" => ShellSpec {
                program,
                prefix_args: vec!["/C".into()],
                powershell: false,
            },
            "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => ShellSpec {
                program,
                prefix_args: vec!["-NoProfile".into(), "-Command".into()],
                powershell: true,
            },
            _ => ShellSpec {
                program,
                prefix_args: vec!["-c".into()],
                powershell: false,
            },
        }
    }
}

/// Raw result of a non-interactive shell command. `BashTool` maps this to the
/// agent-visible `ToolOutput`; the platform layer never depends on `agent`.
pub struct ShellOutcome {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub interrupted: bool,
    pub timed_out: bool,
}

/// YAK_SHELL is a configuration knob, not a fallback: only an explicit value
/// changes the shell, and it is honored identically on every platform.
pub fn shell_spec() -> ShellSpec {
    match std::env::var_os("YAK_SHELL") {
        Some(v) => ShellSpec::from_name(&v.into_string().unwrap_or_default()),
        None => ShellSpec::platform_default(),
    }
}

/// Like run_shell, but complete stdout lines are handed to `on_stdout_line`
/// live while the command runs (the agent streams long command output).
fn run_shell_prepared(
    spec: &ShellSpec,
    cmd: &str,
    cwd: &Path,
    stdin_data: Option<&str>,
    timeout: u64,
    interrupt: &AtomicBool,
    on_stdout_line: &mut dyn FnMut(&str),
) -> ShellOutcome {
    let mut command = build_shell_command(spec, cmd, cwd);
    configure_shell_command(&mut command);
    command
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_with_progress(command, stdin_data, timeout, interrupt, on_stdout_line)
}

pub(crate) fn build_shell_command(spec: &ShellSpec, cmd: &str, cwd: &Path) -> Command {
    let mut command = Command::new(&spec.program);
    command.args(&spec.prefix_args);
    if spec.powershell {
        // PowerShell only propagates a native command's exit code when it is
        // the last statement. Appending the explicit exit makes nonzero codes
        // visible to the agent error branch; `$LASTEXITCODE` is initially 0.
        //
        // The encoding line comes first: Windows PowerShell encodes its own
        // output for the console it inherited (an OEM code page), and through
        // our UTF-8 pipe a non-ASCII listing arrives as replacement
        // characters. Setting it is the documented fix, and `-NoProfile`
        // keeps a profile from putting it back.
        let mut full = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\n".to_string();
        full.push_str(cmd);
        if cmd.is_empty() {
            full.push_str("exit $LASTEXITCODE");
        } else {
            // a newline, not a semicolon: a trailing `# comment` would
            // swallow the `; exit ...` on the same physical line
            full.push_str("\nexit $LASTEXITCODE");
        }
        command.arg(full);
    } else {
        command.arg(cmd);
    }
    command.current_dir(cwd);
    command
}

/// Run a prepared command to completion: `stdin_data` (if any) is written
/// once and stdin closed, complete stdout lines stream to the callback.
/// Used by script tools, whose commands arrive pre-built rather than as a
/// shell line. The caller supplies the interrupt flag to honor ctrl+c.
pub(crate) fn run_with_progress(
    mut child_command: Command,
    stdin_data: Option<&str>,
    timeout: u64,
    interrupt: &AtomicBool,
    on_stdout_line: &mut dyn FnMut(&str),
) -> ShellOutcome {
    let mut child = match child_command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ShellOutcome {
                code: -1,
                stdout: Vec::new(),
                stderr: format!("cannot spawn command: {e}").into_bytes(),
                interrupted: false,
                timed_out: false,
            };
        }
    };

    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut pipes = Pipes::new(child.stdout.take(), child.stderr.take());
    // deliver stdin from a worker only after the readers exist, so a child
    // that answers before consuming stdin cannot deadlock on a full pipe and
    // a stalled child cannot hide deadline/interrupt checks behind write_all
    if let Some(stdin) = child.stdin.take()
        && let Some(data) = stdin_data
    {
        pipes.stdin = Some(spawn_stdin_sender(stdin, data.as_bytes().to_vec()));
    }

    let mut wait = COMPLETION_POLL_MIN;
    let status = loop {
        let woke = pipes.take_activity();
        pipes.drain(on_stdout_line);
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                // 0 means no timeout (bash's default): only enforce the
                // deadline when the caller asked for one
                let timed_out = timeout > 0 && Instant::now() >= deadline;
                if interrupt.load(Ordering::Relaxed) || timed_out {
                    let interrupted = interrupt.load(Ordering::Relaxed);
                    kill_process_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    pipes.finish_with_deadline(on_stdout_line, PIPE_EOF_GRACE, || {
                        kill_process_tree(child.id())
                    });
                    let Pipes { stdout, stderr, .. } = pipes;
                    return ShellOutcome {
                        code: -1,
                        stdout,
                        stderr,
                        interrupted,
                        timed_out: !interrupted,
                    };
                }
                // a pipe notification means output or EOF just arrived;
                // re-check at the minimum interval instead of sleeping out
                // a backoff that predates it
                if woke {
                    wait = COMPLETION_POLL_MIN;
                }
                std::thread::park_timeout(wait);
                wait = next_poll(wait, COMPLETION_POLL_MAX);
            }
            Err(e) => {
                kill_process_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                pipes.finish_with_deadline(on_stdout_line, PIPE_EOF_GRACE, || {
                    kill_process_tree(child.id())
                });
                let Pipes {
                    stdout, mut stderr, ..
                } = pipes;
                stderr.extend_from_slice(format!("wait failed: {e}").as_bytes());
                return ShellOutcome {
                    code: -1,
                    stdout,
                    stderr,
                    interrupted: false,
                    timed_out: false,
                };
            }
        }
    };

    // the child has exited, but a backgrounded grandchild can still hold
    // the pipe open — bound the wait so the call cannot hang on it
    pipes.finish_with_deadline(on_stdout_line, PIPE_EOF_GRACE, || {
        kill_process_tree(child.id())
    });
    let Pipes { stdout, stderr, .. } = pipes;
    ShellOutcome {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr,
        interrupted: false,
        timed_out: false,
    }
}

/// Captured-output ceiling: buffers keep only the last `PIPE_TAIL_CAP` bytes.
/// Every consumer truncates to the tail anyway, and an unbounded capture
/// would let a chatty command eat all memory.
const PIPE_TAIL_CAP: usize = 512 * 1024;

/// Completion polling starts at a scheduler tick and doubles up to the old
/// 50 ms cadence: checks land at 1, 3, 7 and 15 ms after launch, then settle
/// at 20 wake-ups per second for a long-running command. A pipe reader
/// unparks the waiting loop on output or EOF, so a short silent command is
/// noticed when its pipe closes, not when the next backoff slice expires.
const COMPLETION_POLL_MIN: Duration = Duration::from_millis(1);
const COMPLETION_POLL_MAX: Duration = Duration::from_millis(50);

/// Pipe-EOF polling keeps the old 10 ms ceiling; the one-second grace still
/// bounds a grandchild that inherited the write end.
const PIPE_POLL_MAX: Duration = Duration::from_millis(10);

fn next_poll(wait: Duration, max: Duration) -> Duration {
    (wait * 2).min(max)
}

/// How long to wait for pipe EOF after the child exited before killing its
/// process group (a backgrounded grandchild still holds the write end).
const PIPE_EOF_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// The child's two output pipes: reader threads forward chunks through
/// channels; the main loop drains them into buffers and hands complete
/// stdout lines to the progress callback as they arrive.
struct Pipes {
    out_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    err_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    handles: Vec<std::thread::JoinHandle<()>>,
    stdin: Option<std::thread::JoinHandle<()>>,
    /// set by a reader thread whenever it produced data or reached EOF; the
    /// waiting loop checks it to reset its backoff to the minimum
    activity: Arc<AtomicBool>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// trailing partial stdout line, flushed when its newline arrives; kept
    /// as bytes so a multibyte char split across pipe chunks stays intact
    residue: Vec<u8>,
}

/// Keep at most the last `cap` bytes of `buf`.
fn tail_cap(buf: &mut Vec<u8>, cap: usize) {
    if buf.len() > cap {
        let drop = buf.len() - cap;
        buf.drain(..drop);
    }
}

/// Leave room to grow between trims: once a buffer is full, shifting the
/// retained tail on every 8 KiB chunk turns a chatty command into a memcpy
/// storm. Trim only when it is a slack past the cap, and enforce the exact
/// cap once at EOF.
const PIPE_TRIM_SLACK: usize = 64 * 1024;

fn trim_tail(buf: &mut Vec<u8>, cap: usize, slack: usize) {
    if buf.len() > cap + slack {
        let drop = buf.len() - cap;
        buf.drain(..drop);
    }
}

impl Pipes {
    fn new(
        stdout: Option<std::process::ChildStdout>,
        stderr: Option<std::process::ChildStderr>,
    ) -> Pipes {
        use std::sync::mpsc;
        let (out_tx, out_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        let wake = std::thread::current();
        let activity = Arc::new(AtomicBool::new(false));
        let handles = vec![
            stdout.map(|r| spawn_pipe_sender(r, out_tx, wake.clone(), Arc::clone(&activity), true)),
            stderr.map(|r| spawn_pipe_sender(r, err_tx, wake, Arc::clone(&activity), false)),
        ]
        .into_iter()
        .flatten()
        .collect();
        Pipes {
            out_rx: Some(out_rx),
            err_rx: Some(err_rx),
            handles,
            stdin: None,
            activity,
            stdout: Vec::new(),
            stderr: Vec::new(),
            residue: Vec::new(),
        }
    }

    /// Take the readers' "something arrived" flag, clearing it.
    fn take_activity(&self) -> bool {
        self.activity.swap(false, Ordering::Relaxed)
    }

    fn drain(&mut self, on_stdout_line: &mut dyn FnMut(&str)) {
        if let Some(rx) = &self.out_rx {
            for chunk in rx.try_iter() {
                trim_tail(&mut self.stdout, PIPE_TAIL_CAP, PIPE_TRIM_SLACK);
                self.stdout.extend_from_slice(&chunk);
                self.residue.extend_from_slice(&chunk);
                // a child flooding output without a newline must not grow the
                // partial-line buffer without bound
                trim_tail(&mut self.residue, PIPE_TAIL_CAP, PIPE_TRIM_SLACK);
                // emit every complete line without shifting the buffer per
                // line: one pass records the ends, one final drain removes
                // everything they covered, leaving only the partial tail
                let mut consumed = 0usize;
                while let Some(nl) = self.residue[consumed..].iter().position(|&b| b == b'\n') {
                    let end = consumed + nl + 1;
                    let text = String::from_utf8_lossy(&self.residue[consumed..end]);
                    on_stdout_line(text.trim_end_matches(['\n', '\r']));
                    consumed = end;
                }
                if consumed > 0 {
                    self.residue.drain(..consumed);
                }
            }
        }
        if let Some(rx) = &self.err_rx {
            for chunk in rx.try_iter() {
                trim_tail(&mut self.stderr, PIPE_TAIL_CAP, PIPE_TRIM_SLACK);
                self.stderr.extend_from_slice(&chunk);
            }
        }
    }

    /// Join the reader threads with a way out of a blocked join: after the
    /// direct child has
    /// exited, a grandchild that inherited the pipe (`cmd &`, daemonizing
    /// installers) keeps its write end open, so the readers never see EOF and
    /// a plain join hangs the whole call. Wait `grace` for a natural EOF,
    /// then fire `kill` (the child's process group) to close the inherited
    /// fds, then wait one more `grace`; a grandchild still holding the pipe
    /// past that (it re-sessioned itself out of the group) is abandoned —
    /// the call returns with what it collected instead of hanging.
    fn finish_with_deadline(
        &mut self,
        on_stdout_line: &mut dyn FnMut(&str),
        grace: std::time::Duration,
        kill: impl FnOnce(),
    ) {
        let t0 = std::time::Instant::now();
        let mut kill = Some(kill);
        let mut wait = COMPLETION_POLL_MIN;
        while !self.handles.iter().all(|h| h.is_finished())
            || self.stdin.as_ref().is_some_and(|h| !h.is_finished())
        {
            let woke = self.take_activity();
            self.drain(on_stdout_line);
            let elapsed = t0.elapsed();
            if elapsed >= grace
                && let Some(k) = kill.take()
            {
                k();
            }
            if kill.is_none() && elapsed >= grace * 2 {
                break;
            }
            if woke {
                wait = COMPLETION_POLL_MIN;
            }
            std::thread::park_timeout(wait);
            wait = next_poll(wait, PIPE_POLL_MAX);
        }
        // join what finished; abandoned handles detach when dropped
        for h in self.handles.drain(..) {
            if h.is_finished() {
                let _ = h.join();
            }
        }
        if let Some(h) = self.stdin.take()
            && h.is_finished()
        {
            let _ = h.join();
        }
        self.drain(on_stdout_line);
        // EOF is where the retained buffers go back to their documented cap
        tail_cap(&mut self.stdout, PIPE_TAIL_CAP);
        tail_cap(&mut self.stderr, PIPE_TAIL_CAP);
        tail_cap(&mut self.residue, PIPE_TAIL_CAP);
        if !self.residue.is_empty() {
            let text = String::from_utf8_lossy(&self.residue);
            on_stdout_line(text.trim_end_matches(['\n', '\r']));
            self.residue.clear();
        }
    }
}

/// Stdin writer thread: deliver the exact payload and close stdin. A write
/// error (the child exited early) is ignored so its native status and output
/// still decide the outcome; timeout/interrupt cleanup kills the tree to close
/// the read end and release a blocked write.
fn spawn_stdin_sender(
    mut stdin: std::process::ChildStdin,
    data: Vec<u8>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::io::Write;
        let _ = stdin.write_all(&data);
        let _ = stdin.flush();
    })
}

/// Pipe reader thread: forwards each chunk through the channel; the channel
/// closing (receiver dropped) ends the read early. A short read or EOF also
/// unparks the caller, which may be in a poll backoff.
fn spawn_pipe_sender<R: std::io::Read + Send + 'static>(
    mut r: R,
    tx: std::sync::mpsc::Sender<Vec<u8>>,
    wake: std::thread::Thread,
    activity: Arc<AtomicBool>,
    wake_on_data: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                    // stderr has no live consumer; only EOF needs to wake
                    // the loop, so a chatty stderr does not cause wakeups
                    if wake_on_data {
                        notify(&wake, &activity);
                    }
                }
            }
        }
        notify(&wake, &activity);
    })
}

/// Flag an arrival and unpark the caller once; a flag already set means the
/// caller is already awake or has not consumed the previous unpark token.
fn notify(wake: &std::thread::Thread, activity: &AtomicBool) {
    if !activity.swap(true, Ordering::Relaxed) {
        wake.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_default(cmd: &str) -> ShellOutcome {
        run_shell_prepared(
            &ShellSpec::platform_default(),
            cmd,
            Path::new("."),
            None,
            30,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }

    #[test]
    #[ignore = "manual completion-latency benchmark"]
    fn benchmark_short_process_completion_latency() {
        let commands = if cfg!(windows) {
            [
                "exit 0",
                "Start-Sleep -Milliseconds 10",
                "Start-Sleep -Milliseconds 40",
            ]
        } else {
            ["true", "sleep 0.01", "sleep 0.04"]
        };
        println!("completion latency (event-assisted adaptive poll)");
        for cmd in commands {
            let mut samples: Vec<Duration> = (0..60)
                .map(|_| {
                    let started = Instant::now();
                    let outcome = run_default(cmd);
                    assert_eq!(outcome.code, 0);
                    started.elapsed()
                })
                .collect();
            samples.sort_unstable();
            let percentile =
                |q: f64| samples[((samples.len() as f64 * q) as usize).min(samples.len() - 1)];
            println!(
                "{cmd:>28}: p50={:?} p95={:?}",
                percentile(0.50),
                percentile(0.95)
            );
        }
    }

    #[test]
    fn completion_poll_backs_off_to_the_long_command_cadence() {
        let mut wait = COMPLETION_POLL_MIN;
        let mut seen = Vec::new();
        for _ in 0..8 {
            seen.push(wait);
            wait = next_poll(wait, COMPLETION_POLL_MAX);
        }
        assert_eq!(
            seen,
            vec![1, 2, 4, 8, 16, 32, 50, 50]
                .into_iter()
                .map(Duration::from_millis)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pipe_poll_backs_off_to_the_pipe_eof_cadence() {
        let mut wait = COMPLETION_POLL_MIN;
        let mut seen = Vec::new();
        for _ in 0..7 {
            seen.push(wait);
            wait = next_poll(wait, PIPE_POLL_MAX);
        }
        assert_eq!(
            seen,
            vec![1, 2, 4, 8, 10, 10, 10]
                .into_iter()
                .map(Duration::from_millis)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pipe_reader_flags_activity_on_eof_without_output() {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let activity = Arc::new(AtomicBool::new(false));
        let handle = spawn_pipe_sender(
            std::io::empty(),
            tx,
            std::thread::current(),
            Arc::clone(&activity),
            false,
        );
        handle.join().unwrap();
        assert!(activity.load(Ordering::Relaxed));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn notify_coalesces_repeated_arrivals_until_taken() {
        let activity = AtomicBool::new(false);
        let wake = std::thread::current();
        notify(&wake, &activity);
        notify(&wake, &activity);
        assert!(activity.swap(false, Ordering::Relaxed));
        assert!(!activity.swap(false, Ordering::Relaxed));
    }

    #[test]
    fn run_shell_stream_completes_a_silent_command_without_output() {
        let cmd = if cfg!(windows) { "exit 0" } else { "true" };
        let outcome = run_default(cmd);
        assert_eq!(outcome.code, 0);
        assert!(outcome.stdout.is_empty());
        assert!(outcome.stderr.is_empty());
    }

    #[test]
    fn run_shell_stream_captures_stdout_and_stderr() {
        let cmd = if cfg!(windows) {
            "[Console]::Out.Write('out'); [Console]::Error.Write('err')"
        } else {
            "printf out; printf err >&2"
        };
        let outcome = run_default(cmd);
        assert_eq!(outcome.code, 0);
        assert_eq!(String::from_utf8_lossy(&outcome.stdout), "out");
        assert_eq!(String::from_utf8_lossy(&outcome.stderr), "err");
    }

    fn run_with_input(
        cwd: &Path,
        cmd: &str,
        stdin_data: &str,
        timeout: u64,
        interrupt: &AtomicBool,
    ) -> ShellOutcome {
        run_shell_prepared(
            &ShellSpec::platform_default(),
            cmd,
            cwd,
            Some(stdin_data),
            timeout,
            interrupt,
            &mut |_| {},
        )
    }

    fn nonreader_command() -> &'static str {
        if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        }
    }

    #[test]
    fn stdin_delivery_preserves_exact_bytes_output_and_native_exit_code() {
        let cwd = crate::core::testutil::scratch_dir("platform-stdin-integrity");
        let mut input = String::new();
        let unit = "line one\r\n中文字符\0tail\n";
        while input.len() < 200 * 1024 {
            input.push_str(unit);
        }
        let cmd = if cfg!(windows) {
            "$i=[Console]::OpenStandardInput();$o=[Console]::OpenStandardOutput();$i.CopyTo($o);[Console]::Error.Write('err');exit 7"
        } else {
            "cat; printf err >&2; exit 7"
        };
        let outcome = run_with_input(&cwd, cmd, &input, 30, &AtomicBool::new(false));
        let _ = std::fs::remove_dir_all(&cwd);
        assert_eq!(outcome.code, 7);
        assert_eq!(outcome.stdout, input.as_bytes());
        assert_eq!(outcome.stderr, b"err");
        assert!(!outcome.interrupted);
        assert!(!outcome.timed_out);
    }

    #[test]
    fn large_stdin_to_nonreader_times_out_without_blocking_delivery() {
        let cwd = crate::core::testutil::scratch_dir("platform-stdin-timeout");
        let input = "x".repeat(2 * 1024 * 1024);
        let started = Instant::now();
        let outcome = run_with_input(
            &cwd,
            nonreader_command(),
            &input,
            1,
            &AtomicBool::new(false),
        );
        let elapsed = started.elapsed();
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(outcome.timed_out);
        assert!(!outcome.interrupted);
        assert_eq!(outcome.code, -1);
        assert!(
            elapsed < Duration::from_secs(10),
            "timeout took {elapsed:?}, stdin delivery blocked deadline checks"
        );
    }

    #[test]
    fn large_stdin_to_nonreader_honors_interrupt_during_delivery() {
        let cwd = crate::core::testutil::scratch_dir("platform-stdin-interrupt");
        let input = "x".repeat(2 * 1024 * 1024);
        let interrupt = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&interrupt);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            setter.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let outcome = run_with_input(&cwd, nonreader_command(), &input, 30, &interrupt);
        let elapsed = started.elapsed();
        let _ = trigger.join();
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(outcome.interrupted);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.code, -1);
        assert!(
            elapsed < Duration::from_secs(10),
            "interrupt took {elapsed:?}, stdin delivery blocked cancellation"
        );
    }

    #[test]
    fn shell_spec_recognizes_builtin_names() {
        assert_eq!(
            ShellSpec::from_name("/usr/bin/bash"),
            ShellSpec {
                program: "/usr/bin/bash".into(),
                prefix_args: vec!["-c".into()],
                powershell: false,
            }
        );
        assert_eq!(
            ShellSpec::from_name("powershell.exe"),
            ShellSpec {
                program: "powershell.exe".into(),
                prefix_args: vec!["-NoProfile".into(), "-Command".into()],
                powershell: true,
            }
        );
        assert_eq!(
            ShellSpec::from_name("cmd"),
            ShellSpec {
                program: "cmd".into(),
                prefix_args: vec!["/C".into()],
                powershell: false,
            }
        );
        assert_eq!(
            ShellSpec::from_name("python3"),
            ShellSpec {
                program: "python3".into(),
                prefix_args: vec!["-c".into()],
                powershell: false,
            }
        );
    }

    #[test]
    fn a_powershell_payload_forces_utf8_output_and_keeps_the_exit_last() {
        let cmd = build_shell_command(&ShellSpec::from_name("pwsh"), "echo hi", Path::new("."));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "-NoProfile");
        let payload = args.last().unwrap();
        assert!(
            payload.starts_with("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;"),
            "{payload}"
        );
        assert!(
            payload.ends_with("echo hi\nexit $LASTEXITCODE"),
            "{payload}"
        );
    }

    #[test]
    fn a_posix_payload_is_passed_through_untouched() {
        let cmd = build_shell_command(&ShellSpec::from_name("sh"), "echo hi", Path::new("."));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().unwrap(), "echo hi");
    }
}
