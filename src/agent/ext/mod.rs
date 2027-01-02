//! The extension host: user-built executables that extend the agent with
//! custom tools, slash commands and event hooks (the extensions, done
//! out-of-process). One extension = one executable speaking newline-delimited
//! JSON over stdio:
//!
//! ```text
//! → {"id":1,"type":"initialize","params":{"version":..,"cwd":..}}
//! ← {"id":1,"result":{"tools":[{"name","description","parameters"}],..}}
//! → {"id":2,"type":"call_tool","name":..,"args":{..}}   ← {"id":2,"result":..}
//! → {"id":3,"type":"run_command","name":..,"args":"..","context":{..}} ← {"id":3,"result":".."}
//! → {"id":4,"type":"event","name":"tool_call","params":{..},"context":{..}} ← {"id":4,"result":{..}}
//! ← {"id":"m1","type":"model_request","params":{..}}   → {"id":"m1","result":{..}}
//! → {"type":"shutdown"}                                  (then stdin closes)
//! ```
//!
//! Discovery is two homes, project overriding user by name: `~/.yak/extensions/`
//! and the nearest `.yak/extensions/` walking up from the working directory.
//! An entry is any executable file (shebang decides the language) or any file
//! its sidecar's explicit `command` launches (`<stem>.yak.json`; a directory
//! extension's `main.yak.json`, which may also select the entry file with
//! `entry`); config `extensions.disabled` skips one by name. Extension tools
//! are Exec-tier — extension calls run free unless a gate plugin says otherwise. stdout carries only
//! the protocol; stderr is dimmed into a diagnostics tail.
//!
//! This file is the host itself — connection state, request dispatch and the
//! tool wrappers. `manifest.rs` parses the `# --- yak-tool:` headers (and the
//! argv execution of those scripts), `proto.rs` holds the two stdio loops the
//! connections run on, and `roots.rs` finds the homes.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::approval::Tier;
#[cfg(test)]
use super::tools::MAX_BYTES;
use super::tools::{Tool, ToolOutput};
use proto::{lossy_lines, reader_loop, writer_loop};
use script::ScriptTool;

/// Budget for spawn + initialize at startup and on `/reload`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Ceiling for a sidecar's `initialize_timeout_secs`, matching the tool-call
/// ceiling: a plugin may ask for a slow cold start, never an unbounded one.
const CONNECT_TIMEOUT_MAX: Duration = Duration::from_secs(3600);
/// Per-tool-call timeout (config `extensions.tool_timeout` overrides).
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);
/// Ceiling for a per-tool `timeout_secs`, so a sidecar cannot pin a call open
/// for the rest of the session.
const TOOL_TIMEOUT_MAX: Duration = Duration::from_secs(3600);
/// Images one tool result may carry, and the byte cap on each: a screenshot
/// surface returns pixels, but a result is not a file transfer. Over either
/// limit the call fails loudly instead of dropping an image.
const TOOL_ATTACHMENT_MAX: usize = 4;
const TOOL_ATTACHMENT_MAX_BYTES: usize = 8 * 1024 * 1024;
/// stderr lines kept for diagnostics.
const TAIL_LINES: usize = 20;
/// stderr lines held for the live tool log while a call is in flight; a
/// chatty extension cannot grow the buffer without bound.
const PROGRESS_LINES: usize = 64;
/// `recv_timeout` slice; keeps ctrl+c responsive while waiting.
const POLL_SLICE: Duration = Duration::from_millis(40);
/// Concurrent extension-initiated model rounds one session may run at once:
/// enough for parallel compaction/distiller hooks, while a broken plugin
/// cannot spawn unbounded provider streams.
const MAX_MODEL_REQUEST_WORKERS: usize = 4;
/// Collect at most this much model-request text: six bytes per byte covers
/// worst-case JSON escaping, keeping the reply safely under the outbound
/// frame ceiling without letting a generator grow the collector unboundedly.
const MAX_MODEL_REQUEST_TEXT_BYTES: usize = (proto::MAX_OUTBOUND_FRAME_BYTES - 4096) / 6;
/// After an ordinary request timeout, how long the resident gets to react to
/// the `interrupt` frame and exit on its own before it is force-retired.
const CANCEL_GRACE: Duration = Duration::from_millis(250);
/// Poll slice while waiting out `CANCEL_GRACE`.
const CANCEL_POLL: Duration = Duration::from_millis(10);

/// One tool advertised by the initialize handshake.
#[derive(Clone)]
pub struct ToolMeta {
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// declared trust tier; an absent or unknown value stays exec
    pub tier: Tier,
    /// per-tool timeout override in seconds (`timeout_secs` in the initialize
    /// reply); `None` follows the extension/default timeout
    pub timeout: Option<Duration>,
}

/// One skill advertised by the initialize reply: name, description and
/// whether the model may pick it up on its own. The REPL surface (banner,
/// `/help`, `/skill:<name>`) reads these; the system-prompt listing rides
/// whatever `system` section the extension contributes.
#[derive(Clone)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    /// false = excluded from the system-prompt list; only /skill:name works
    pub model_invocation: bool,
    /// Optional plugin-declared provenance; never used as file authority.
    pub metadata: Value,
}

/// Transport family a provider plugin asks the host to speak for it.
/// `Native` means the plugin builds and sends the wire request itself and
/// streams normalized events through `provider_event` frames. `Responses`
/// means the plugin supplies authentication/endpoint headers while the core
/// OpenAI Responses codec builds, sends and decodes the request.
pub use crate::providers::ProviderWire;

/// One provider kind advertised by an extension's `initialize` reply.
#[derive(Clone, Debug)]
pub struct ProviderMeta {
    pub kind: String,
    pub wire: ProviderWire,
    /// plugin default request options (lower precedence than config/model/CLI
    /// options); e.g. a Responses wire can declare force_stream/strict rules
    pub options: Vec<(String, String)>,
}

pub struct ExtState {
    /// advertised tools, commands and event subscriptions
    tools: Vec<ToolMeta>,
    commands: Vec<String>,
    command_metadata: std::collections::HashMap<String, Value>,
    events: Vec<String>,
    /// a section appended to the agent system prompt (the `<available_skills>`
    /// block when this is the skills plugin); None when the extension
    /// contributes nothing
    system_section: Option<String>,
    /// advertised skills, for the REPL surfaces
    skills: Vec<SkillMeta>,
    /// optional initialize `context_fields` projection: absent keeps the
    /// full legacy snapshot, an empty list omits the context field entirely
    context_fields: Option<Vec<String>>,
    /// how long tool calls wait before the extension is dropped
    tool_timeout: Duration,
    /// an approval gate: its tool_call reply is authoritative and
    /// fail-closed — a timeout, crash or malformed reply denies the call
    /// instead of letting it run
    gate: bool,
    /// provider kinds this plugin implements (from the validated
    /// initialize reply); empty for an ordinary extension
    providers: Vec<ProviderMeta>,
}

/// What the tool_call gate decided about one call. Both `Ask` and `Allow`
/// carry the last argument rewrite (a rewrite rides along even when the call
/// asks first); `Ask` also carries the prompt reason and, when a gate matched
/// a rule, the pattern (shown in the prompt, reusable by the gate when the
/// user answers "always").
pub enum GateVerdict {
    Deny(String),
    Ask {
        reason: String,
        pattern: Option<String>,
        args: Option<Value>,
    },
    Allow {
        args: Option<Value>,
    },
}

/// One message delivered to an in-flight request waiter. A provider plugin
/// may stream `Event` frames before its final `Reply`.
pub(super) enum Wait {
    Reply(Result<Value, String>),
    Event(Value),
}

/// One request waiter: a bounded queue so a provider stream cannot grow the
/// host's memory without limit, plus an overflow flag the waiting loop checks
/// without requiring the reader thread to block on a full queue.
#[derive(Clone)]
pub(super) struct PendingWaiter {
    tx: std::sync::mpsc::SyncSender<Wait>,
    overflow: Arc<AtomicBool>,
}

impl PendingWaiter {
    pub(super) fn deliver_event(&self, event: Value) -> bool {
        match self.tx.try_send(Wait::Event(event)) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                self.overflow.store(true, Ordering::Relaxed);
                false
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
        }
    }
}

/// Request-id → waiter map: the reader thread delivers replies and provider
/// stream events here.
type PendingMap = Arc<Mutex<HashMap<u64, PendingWaiter>>>;

/// Owned handles one request needs while waiting, so the connection mutex is
/// not held across blocking waits and concurrent provider streams can share
/// one resident process safely by request id.
struct ConnHandles {
    writer: proto::Outbound,
    pending: PendingMap,
    dead: Arc<AtomicBool>,
    progress: Arc<Mutex<VecDeque<String>>>,
    lanes: Arc<Mutex<VecDeque<(String, String)>>>,
}

fn drain_progress(queue: &Mutex<VecDeque<String>>) -> std::collections::VecDeque<String> {
    std::mem::take(&mut *crate::core::sync::lock(queue))
}

fn drain_lanes(
    queue: &Mutex<VecDeque<(String, String)>>,
) -> std::collections::VecDeque<(String, String)> {
    std::mem::take(&mut *crate::core::sync::lock(queue))
}

/// The live child plus everything its reader thread needs without touching
/// `Ext` (threads must not keep the host alive).
struct Conn {
    child: Arc<Mutex<Child>>,
    writer: proto::Outbound,
    pending: PendingMap,
    dead: Arc<AtomicBool>,
    /// stderr the extension wrote since the last drain: the tool-call waiter
    /// hands these to the live tool log, so progress a resident extension
    /// prints is visible while it works and still never enters the model's
    /// context (the tool result is the protocol reply alone)
    progress: Arc<Mutex<VecDeque<String>>>,
    /// id-less `{"type":"lane", ..}` frames the extension streamed since
    /// the last drain: same delivery shape as stderr progress, but these
    /// are live status rows the view rewrites in place
    lanes: Arc<Mutex<VecDeque<(String, String)>>>,
    /// cancellation tokens of in-flight `model_request` workers owned by
    /// this connection; connection death trips them so workers finish promptly
    cancels: ModelCancels,
    /// set once settle ran so `Drop` does not repeat shutdown/settle
    settled: bool,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.cancels.cancel_all();
        if !self.settled {
            self.request_shutdown();
            self.settle(Instant::now() + SHUTDOWN_GRACE);
        }
    }
}

/// Registry of in-flight model-request cancellation tokens for one resident
/// connection. The worker installs its token in a thread-local HTTP cancel
/// scope; timeout, connection death or an abandoned reply flips only that
/// token, never the process-wide interrupt flag.
#[derive(Clone, Default)]
pub(super) struct ModelCancels {
    tokens: Arc<Mutex<Vec<Arc<AtomicBool>>>>,
}

impl ModelCancels {
    pub(super) fn register(&self, token: &Arc<AtomicBool>) {
        crate::core::sync::lock(&self.tokens).push(Arc::clone(token));
    }

    pub(super) fn cancel_all(&self) {
        for token in crate::core::sync::lock(&self.tokens).iter() {
            token.store(true, Ordering::Relaxed);
        }
    }

    fn remove(&self, token: &Arc<AtomicBool>) {
        crate::core::sync::lock(&self.tokens).retain(|held| !Arc::ptr_eq(held, token));
    }
}

struct ModelCancelGuard {
    token: Arc<AtomicBool>,
    cancels: ModelCancels,
}

impl Drop for ModelCancelGuard {
    fn drop(&mut self) {
        self.cancels.remove(&self.token);
    }
}

/// How long a shutdown frame (and the stdin EOF behind it) may take to let
/// the child exit on its own before it is killed. One grace period covers the
/// whole host (see `Extensions::drop`), not one per resident. EOF-only
/// plugins exit in milliseconds now, so the grace is sized for a plugin whose
/// `shutdown` handler runs real cleanup (retiring ssh masters, say) rather
/// than for process teardown.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1000);

impl Conn {
    /// Hand the documented shutdown frame to the writer, then close the
    /// child's stdin behind it. The frame is queued first (the writer is
    /// asynchronous, so the kill below used to win that race and the frame
    /// never arrived); the EOF that follows lets a plugin that only leaves
    /// on end of input exit on its own inside the grace instead of being
    /// killed. Order is preserved by the writer thread's single queue.
    fn request_shutdown(&self) {
        let shutdown = self
            .writer
            .push_control(proto::frame_line(&json!({"type": "shutdown"})));
        let close = self.writer.push_control(proto::CLOSE_STDIN.to_string());
        if shutdown.is_err() || close.is_err() {
            self.writer
                .fail("shutdown frame could not be queued".to_string());
        }
    }

    /// Give the child until `deadline` to exit on its own, then kill it and
    /// reap it. A child that has already exited (including one reaped by an
    /// earlier settle) is left alone: signalling a recycled pid is the one
    /// way this could hurt somebody else.
    fn settle(&mut self, deadline: Instant) {
        if self.settled {
            return;
        }
        {
            let mut child = crate::core::sync::lock(&self.child);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Ok(None) | Err(_) => {
                        crate::platform::kill_process_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        // always release the writer thread and drop any frames still queued
        // (including when the child had already exited before settle began)
        self.writer.close();
        self.settled = true;
    }

    /// Has the child exited? The reader thread marks `dead` only once it sees
    /// EOF, which can lag the process by a moment — and a request written
    /// into that gap waits out the whole timeout instead of respawning.
    /// Asking the OS directly closes it.
    fn exited(&mut self) -> bool {
        matches!(crate::core::sync::lock(&self.child).try_wait(), Ok(Some(_)))
    }
}

pub struct Ext {
    pub name: String,
    target: String,
    /// the discovered file; `None` for a placeholder that never connected
    path: Option<PathBuf>,
    python: bool,
    /// the sidecar's explicit launch command; `Some` = the extension is
    /// launched as program + fixed arguments + entry path, overriding the
    /// Python default and direct spawn
    command: Option<Vec<String>>,
    /// the sidecar manifest's declared version, shown by the listings
    pub version: Option<String>,
    /// the sidecar's environment whitelist; `Some` narrows every spawn of
    /// this extension to the baseline plus the declared variables
    env: Option<Vec<String>>,
    /// budget for spawn + initialize: the sidecar's `initialize_timeout_secs`
    /// when declared, else the 10s default
    initialize_timeout: Duration,
    /// (mtime, len) of the source and its sidecar: `/reload` compares this
    /// to keep an unchanged resident running instead of respawning it
    fingerprint: (u64, u64, u64, u64),
    /// the sidecar manifest's `model: true` declaration: only a resident
    /// that asked for it may send `model_request` frames
    model_allowed: bool,
    /// provider kinds the sidecar declares; the initialize reply must match
    /// this set before the plugin is mounted as a provider
    declared_providers: Vec<String>,
    /// the sidecar's static `lazy` catalog: `Some` means this is a pure-tool
    /// plugin that does not start until `extension_call` names one of its
    /// tools. The declaration is the routing contract; the initialize reply
    /// must match it before any call runs.
    lazy: Option<LazyDecl>,
    /// set once a spawn was attempted, so a lazy extension can be told apart
    /// from a failed one: dormant (never started) versus failed (started
    /// and failed, or eager and failed)
    activated: AtomicBool,
    /// marked by [`Extensions::mark_required`] from the user's
    /// `extensions.required` list alone: the session cannot run tasks or
    /// tools while this plugin is not ready. The host owns the mark; a
    /// plugin can never declare itself required (that would let a plugin
    /// grant itself a startup veto).
    required: AtomicBool,
    /// the session's model cell, shared with every resident: `model_request`
    /// frames read it when the extension asks the host for a model round
    model: ModelCell,
    state: Mutex<Result<ExtState, String>>,
    tail: Arc<Mutex<VecDeque<String>>>,
    conn: Mutex<Option<Conn>>,
    /// serializes respawns: two concurrent tool calls on a dead extension
    /// must not race two children into the same slot
    respawn: Mutex<()>,
    /// the live session context every `call_tool` frame carries (`thread`,
    /// `cwd`, `model`, usage — the same shape `run_command`'s context has).
    /// Shared with the [`Extensions`] container, so the session refreshes
    /// it once and every resident sees the update.
    context: Arc<Mutex<Value>>,
}

impl Ext {
    /// A lazy extension whose process has never been started: the banner and
    /// `/status` label it dormant, never failed.
    pub(crate) fn is_dormant(&self) -> bool {
        self.lazy.is_some() && !self.activated.load(Ordering::Relaxed)
    }

    /// Start a dormant resident (when needed) and prove its initialize reply
    /// is exactly the static catalog: pure tools, same names, same schemas,
    /// same tiers. A mismatch is refused loudly and retires the connection:
    /// a plugin whose declaration drifted must not keep contributing events,
    /// commands or a system section to the session it was refused in.
    fn ensure_lazy_started(&self) -> Result<(), String> {
        self.ensure_alive()?;
        let Some(decl) = &self.lazy else {
            return Ok(());
        };
        let checked = {
            let state = crate::core::sync::lock(&self.state);
            match &*state {
                Err(reason) => Err(reason.clone()),
                Ok(state) => Self::verify_lazy(&self.name, decl, state),
            }
        };
        match checked {
            Ok(()) => Ok(()),
            Err(reason) => {
                *crate::core::sync::lock(&self.state) = Err(reason.clone());
                *crate::core::sync::lock(&self.conn) = None;
                Err(reason)
            }
        }
    }

    /// The static-catalog contract: pure tools, every declared tool present
    /// with its declared schema and tier, and no undeclared tool or surface.
    fn verify_lazy(name: &str, decl: &LazyDecl, state: &ExtState) -> Result<(), String> {
        if state.gate
            || !state.commands.is_empty()
            || !state.events.is_empty()
            || state.system_section.is_some()
            || !state.skills.is_empty()
        {
            return Err(format!(
                "lazy extension '{name}' must be a pure-tool plugin: its initialize reply advertises commands, events, system text, skills or a gate. Remove \"lazy\" from its manifest so it starts eagerly."
            ));
        }
        for declared in &decl.tools {
            let Some(advertised) = state.tools.iter().find(|t| t.name == declared.name) else {
                return Err(format!(
                    "lazy extension '{name}' declares tool '{}' in its manifest but its initialize reply omits it; keep \"lazy.tools\" in sync with the plugin",
                    declared.name
                ));
            };
            if advertised.schema != declared.schema {
                return Err(format!(
                    "lazy extension '{name}' tool '{}' advertises different parameters than its manifest declares; keep \"lazy.tools\" in sync or remove \"lazy\"",
                    declared.name
                ));
            }
            if advertised.tier != declared.tier {
                return Err(format!(
                    "lazy extension '{name}' tool '{}' advertises tier {} but its manifest declares {}; keep \"lazy.tools\" in sync or remove \"lazy\"",
                    declared.name,
                    tier_label(advertised.tier),
                    tier_label(declared.tier)
                ));
            }
            let declared_timeout = declared
                .timeout
                .filter(|secs| *secs > 0)
                .map(|secs| Duration::from_secs(secs).min(TOOL_TIMEOUT_MAX));
            if advertised.timeout != declared_timeout {
                return Err(format!(
                    "lazy extension '{name}' tool '{}' advertises timeout_secs {:?} but its manifest declares {:?}; keep \"lazy.tools\" in sync or remove \"lazy\"",
                    declared.name,
                    advertised.timeout.map(|t| t.as_secs()),
                    declared_timeout.map(|t| t.as_secs())
                ));
            }
        }
        for advertised in &state.tools {
            if !decl.tools.iter().any(|t| t.name == advertised.name) {
                return Err(format!(
                    "lazy extension '{name}' advertises tool '{}' that its manifest does not declare; add it to \"lazy.tools\" or remove \"lazy\"",
                    advertised.name
                ));
            }
        }
        Ok(())
    }

    /// A required plugin that has already been started is never revived
    /// implicitly. A fresh initialize could advertise a different catalog, or
    /// no gate at all, after the session approved the earlier one; `/reload`
    /// builds a fresh `Ext` and is the operator's deliberate retry. The
    /// first launch of a dormant lazy plugin is not a revival, which is why
    /// `activated` (not `required` alone) decides.
    fn required_restart_hint(&self) -> Option<String> {
        (self.required.load(Ordering::Relaxed) && self.activated.load(Ordering::Relaxed)).then(
            || {
                format!(
                    "extension '{}' is required and stopped; run /reload to restart it",
                    self.name
                )
            },
        )
    }

    /// Bring a dead extension back before using it: a crash or an exit no
    /// longer kills the tool until `/reload`. Runs at most one spawn per
    /// request; if the respawn itself fails, `state` carries the reason.
    fn ensure_alive(&self) -> Result<(), String> {
        if self.is_alive() {
            return Ok(());
        }
        // a protocol refusal is terminal for this session: replaying the
        // handshake could repeat the plugin's initialize side effects, and
        // `/reload` (which builds a fresh `Ext`) is the deliberate retry
        if let Err(reason) = &*crate::core::sync::lock(&self.state)
            && proto::is_terminal_protocol_error(reason)
        {
            return Err(format!("extension '{}': {reason}", self.name));
        }
        if self.path.is_none() {
            return Err(format!("extension '{}' is not running", self.name));
        }
        self.respawn()?;
        match &*crate::core::sync::lock(&self.state) {
            Ok(_) => Ok(()),
            Err(reason) if proto::is_terminal_protocol_error(reason) => {
                Err(format!("extension '{}': {reason}", self.name))
            }
            Err(reason) => Err(reason.clone()),
        }
    }

    fn is_alive(&self) -> bool {
        let mut guard = crate::core::sync::lock(&self.conn);
        let Some(conn) = guard.as_mut() else {
            return false;
        };
        if conn.dead.load(Ordering::Relaxed) {
            return false;
        }
        if conn.exited() {
            conn.dead.store(true, Ordering::Relaxed);
            return false;
        }
        conn.writer.fatal().is_none()
    }

    /// Spawn a fresh child under the respawn lock, re-checking liveness after
    /// acquiring it (another caller may have finished the job while we
    /// waited). A no-op for a placeholder that never had a path. Every
    /// implicit revival goes through here — tool calls, events, commands,
    /// the post-crash retry — so the required-plugin refusal covers them all
    /// instead of being repeated at each call site. Only a fresh `Ext` from
    /// startup or `/reload` may launch a required plugin again.
    fn respawn(&self) -> Result<(), String> {
        if let Some(reason) = self.required_restart_hint() {
            return Err(reason);
        }
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let _serialize = crate::core::sync::lock(&self.respawn);
        if !self.is_alive() {
            self.spawn_and_handshake(&path);
        }
        Ok(())
    }

    /// The child can die between `ensure_alive`'s liveness check and the
    /// write — the reader thread marks `dead` a moment later — so a call that
    /// fails on a broken pipe gets one respawn and retry instead of leaking
    /// the race to the model.
    fn recoverable(error: &str) -> bool {
        error.contains("closed its stdout")
            || error.contains("pipe closed")
            || error.contains("is not running")
    }

    /// Send one request and await its reply, slicing the wait so ctrl+c
    /// stays responsive. The connection is revived on demand first. `log`,
    /// when given, receives the extension's stderr as live progress.
    /// Serialize one host-built request frame as a newline-terminated JSON
    /// line.
    fn serialize_frame(msg: &Value) -> String {
        proto::frame_line(msg)
    }

    fn frame_id(msg: &Value) -> u64 {
        msg.get("id")
            .and_then(Value::as_u64)
            .expect("host messages always carry an id")
    }

    fn request<'a, 'b>(
        &self,
        msg: &Value,
        timeout: Duration,
        log: Option<&'a mut (dyn FnMut(crate::agent::tools::ToolProgress) + 'b)>,
    ) -> Result<Value, String> {
        let id = Self::frame_id(msg);
        let line = Self::serialize_frame(msg);
        self.request_line(id, &line, timeout, log)
    }

    /// Send one request and await its reply, slicing the wait so ctrl+c
    /// stays responsive. The connection is revived on demand first. `log`,
    /// when given, receives the extension's stderr as live progress.
    fn request_line<'a, 'b>(
        &self,
        id: u64,
        line: &str,
        timeout: Duration,
        mut log: Option<&'a mut (dyn FnMut(crate::agent::tools::ToolProgress) + 'b)>,
    ) -> Result<Value, String> {
        self.ensure_alive()?;
        match self.request_live_line(id, line, timeout, log.as_deref_mut()) {
            Err(e) if self.should_retry(&e) => {
                // the crash landed between `ensure_alive` and the write; the
                // same refusal applies instead of a silent revival
                self.respawn()?;
                let refused = {
                    let state = crate::core::sync::lock(&self.state);
                    state.as_ref().err().cloned()
                };
                match refused {
                    Some(reason) => Err(reason),
                    None => self.request_live_line(id, line, timeout, log),
                }
            }
            other => other,
        }
    }

    /// A call that failed because the child died is worth one respawn and a
    /// retry: the pipe was closed, the process was gone, or the reply never
    /// came *because* the process had exited. A live-but-slow extension keeps
    /// its single timeout instead, so a slow tool is never run twice.
    fn should_retry(&self, error: &str) -> bool {
        !error.contains(" timed out after ")
            && !error.contains("frame exceeded")
            && !error.contains("interrupted")
            && !error.contains("writer failed")
            && !crate::core::http::interrupted()
            && self.path.is_some()
            && (Self::recoverable(error) || !self.is_alive())
    }

    /// Send one request and await its reply without the respawn-and-retry
    /// policy. A dispatched tool call, command or event hook may already have
    /// taken effect when the process dies before its reply, so a second
    /// attempt could duplicate the side effect: report the failure instead.
    /// Reviving a dead resident happens before the frame is written.
    fn request_once_line<'a, 'b>(
        &self,
        id: u64,
        line: &str,
        timeout: Duration,
        log: Option<&'a mut (dyn FnMut(crate::agent::tools::ToolProgress) + 'b)>,
    ) -> Result<Value, String> {
        // spawning here happens before the frame is written, so a dormant
        // plugin (or one that died between calls) is safe to revive
        self.ensure_alive()?;
        self.request_live_line(id, line, timeout, log).map_err(|e| {
            format!("{e}; the call was not retried because its effect may already have happened")
        })
    }

    /// The transport half of `request`, for callers that already hold a
    /// live connection (the handshake itself: respawning from inside
    /// `ensure_alive` would re-enter the respawn lock).
    /// Copy the shared connection handles out of the mutex so a request does
    /// not hold the connection lock while waiting. Provider plugins may serve
    /// concurrent model streams (for example a background compaction summary
    /// beside the live round), and their events are correlated by request id.
    fn conn_handles(&self) -> Result<ConnHandles, String> {
        let guard = crate::core::sync::lock(&self.conn);
        let conn = guard
            .as_ref()
            .ok_or_else(|| format!("extension '{}' is not running", self.name))?;
        if conn.dead.load(Ordering::Relaxed) {
            return Err(format!("extension '{}' is not running", self.name));
        }
        Ok(ConnHandles {
            writer: conn.writer.clone(),
            pending: Arc::clone(&conn.pending),
            dead: Arc::clone(&conn.dead),
            progress: Arc::clone(&conn.progress),
            lanes: Arc::clone(&conn.lanes),
        })
    }

    fn conn_exited(&self) -> bool {
        let mut guard = crate::core::sync::lock(&self.conn);
        guard.as_mut().is_some_and(|conn| conn.exited())
    }

    /// Register a waiter only if this connection is still live, under the
    /// same pending mutex that retirement takes before marking it dead. This
    /// closes the timeout-vs-new-request race: once retirement decides the
    /// pending map is empty, no later request can insert a frame for it.
    fn register_pending(
        &self,
        handles: &ConnHandles,
        id: u64,
    ) -> Result<(std::sync::mpsc::Receiver<Wait>, Arc<AtomicBool>), String> {
        let (tx, rx) = std::sync::mpsc::sync_channel(proto::MAX_PENDING_FRAMES);
        let overflow = Arc::new(AtomicBool::new(false));
        let mut pending = crate::core::sync::lock(&handles.pending);
        if handles.dead.load(Ordering::Relaxed) {
            return Err(format!("extension '{}' is not running", self.name));
        }
        pending.insert(
            id,
            PendingWaiter {
                tx,
                overflow: Arc::clone(&overflow),
            },
        );
        Ok((rx, overflow))
    }

    fn timeout_error(&self, timeout: Duration) -> String {
        let secs = timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0);
        format!("extension '{}' timed out after {secs}s", self.name)
    }

    fn abandon_request(&self, handles: &ConnHandles, id: u64, timeout: Duration) -> String {
        crate::core::sync::lock(&handles.pending).remove(&id);
        self.cancel_timed_out(handles, id);
        self.timeout_error(timeout)
    }

    /// Retire the connection matching `expected_dead` after killing and
    /// reaping it. The identity check keeps stale handles from killing a
    /// replacement connection that took the same `Ext` slot.
    fn retire_matching(&self, expected_dead: &Arc<AtomicBool>) {
        let mut guard = crate::core::sync::lock(&self.conn);
        let Some(conn) = guard.as_mut() else {
            return;
        };
        if !Arc::ptr_eq(&conn.dead, expected_dead) {
            return;
        }
        let mut child = crate::core::sync::lock(&conn.child);
        if matches!(child.try_wait(), Ok(Some(_))) {
            conn.dead.store(true, Ordering::Relaxed);
            return;
        }
        crate::platform::kill_process_tree(child.id());
        let _ = child.kill();
        let _ = child.wait();
        conn.dead.store(true, Ordering::Relaxed);
    }

    /// Abandon a timed-out request: tell the resident `interrupt`, give it a
    /// bounded grace to exit on its own, then force-retire it unless another
    /// request is still pending (a concurrent provider stream keeps its
    /// resident alive, mirroring the streaming timeout policy). The caller
    /// has already removed `id` from the pending map and returns a timeout
    /// error regardless of any reply that arrives during the grace.
    fn cancel_timed_out(&self, handles: &ConnHandles, id: u64) {
        let _ = handles.writer.push_control(interrupt_frame(id));
        if !crate::core::sync::lock(&handles.pending).is_empty() {
            return;
        }
        let deadline = Instant::now() + CANCEL_GRACE;
        loop {
            let status = {
                let mut guard = crate::core::sync::lock(&self.conn);
                let Some(conn) = guard.as_mut() else {
                    return;
                };
                if !Arc::ptr_eq(&conn.dead, &handles.dead) || conn.dead.load(Ordering::Relaxed) {
                    return;
                }
                match crate::core::sync::lock(&conn.child).try_wait() {
                    Ok(Some(_)) => Some(true),
                    Ok(None) if Instant::now() < deadline => Some(false),
                    _ => None,
                }
            };
            match status {
                Some(true) => {
                    let _pending = crate::core::sync::lock(&handles.pending);
                    handles.dead.store(true, Ordering::Relaxed);
                    return;
                }
                Some(false) => std::thread::sleep(CANCEL_POLL),
                None => break,
            }
        }
        {
            let pending = crate::core::sync::lock(&handles.pending);
            if !pending.is_empty() {
                return;
            }
            handles.dead.store(true, Ordering::Relaxed);
        }
        self.retire_matching(&handles.dead);
    }

    fn request_live<'a, 'b>(
        &self,
        msg: &Value,
        timeout: Duration,
        log: Option<&'a mut (dyn FnMut(crate::agent::tools::ToolProgress) + 'b)>,
    ) -> Result<Value, String> {
        let id = Self::frame_id(msg);
        let line = Self::serialize_frame(msg);
        self.request_live_line(id, &line, timeout, log)
    }

    fn request_live_line<'a, 'b>(
        &self,
        id: u64,
        line: &str,
        timeout: Duration,
        mut log: Option<&'a mut (dyn FnMut(crate::agent::tools::ToolProgress) + 'b)>,
    ) -> Result<Value, String> {
        let handles = self.conn_handles()?;
        let (rx, overflow) = self.register_pending(&handles, id)?;
        // a call starts on a clean slate: stderr or lanes from an earlier
        // call (or an idle chatty extension) must not replay as this call's
        // progress
        drain_progress(&handles.progress);
        drain_lanes(&handles.lanes);
        if let Err(error) = handles.writer.push(line.to_string()) {
            crate::core::sync::lock(&handles.pending).remove(&id);
            return Err(format!("extension '{}': {error}", self.name));
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(fatal) = handles.writer.fatal() {
                crate::core::sync::lock(&handles.pending).remove(&id);
                return Err(format!("extension '{}' writer failed: {fatal}", self.name));
            }
            if overflow.load(Ordering::Relaxed) {
                crate::core::sync::lock(&handles.pending).remove(&id);
                return Err(if handles.dead.load(Ordering::Relaxed) {
                    format!("extension '{}' closed its stdout", self.name)
                } else {
                    format!(
                        "extension '{}' provider event queue exceeded {} frames",
                        self.name,
                        proto::MAX_PENDING_FRAMES
                    )
                });
            }
            match rx.recv_timeout(POLL_SLICE) {
                Ok(Wait::Reply(result)) => {
                    if let Some(fatal) = handles.writer.fatal() {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        return Err(format!("extension '{}' writer failed: {fatal}", self.name));
                    }
                    if Instant::now() >= deadline {
                        return Err(self.abandon_request(&handles, id, timeout));
                    }
                    // whatever stderr or lanes arrived alongside the reply
                    // still counts as progress for this call
                    if let Some(f) = log.as_mut() {
                        for line in drain_progress(&handles.progress) {
                            (**f)(crate::agent::tools::ToolProgress::line(line));
                        }
                        for (lane, text) in drain_lanes(&handles.lanes) {
                            (**f)(crate::agent::tools::ToolProgress::Lane { lane, text });
                        }
                    }
                    return result;
                }
                Ok(Wait::Event(_)) => {
                    if Instant::now() >= deadline {
                        return Err(self.abandon_request(&handles, id, timeout));
                    }
                    crate::core::sync::lock(&handles.pending).remove(&id);
                    return Err(format!(
                        "extension '{}' sent a provider_event for a non-streaming request",
                        self.name
                    ));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(f) = log.as_mut() {
                        for line in drain_progress(&handles.progress) {
                            (**f)(crate::agent::tools::ToolProgress::line(line));
                        }
                        for (lane, text) in drain_lanes(&handles.lanes) {
                            (**f)(crate::agent::tools::ToolProgress::Lane { lane, text });
                        }
                    }
                    if crate::core::http::interrupted() {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        let _ = handles.writer.push_control(interrupt_frame(id));
                        return Err("interrupted".to_string());
                    }
                    if handles.dead.load(Ordering::Relaxed) || self.conn_exited() {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        return Err(format!("extension '{}' is not running", self.name));
                    }
                    if Instant::now() >= deadline {
                        return Err(self.abandon_request(&handles, id, timeout));
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    crate::core::sync::lock(&handles.pending).remove(&id);
                    if let Some(fatal) = handles.writer.fatal() {
                        return Err(format!("extension '{}' writer failed: {fatal}", self.name));
                    }
                    return Err(format!("extension '{}' closed its stdout", self.name));
                }
            }
        }
    }

    /// Send one request that may stream correlated `provider_event` frames
    /// before its final reply. Each event is handed to `on_event` in wire
    /// order; its error aborts the wait and tells the plugin to cancel.
    fn request_stream(
        &self,
        msg: &Value,
        timeout: Duration,
        on_event: &mut dyn FnMut(Value) -> Result<(), String>,
    ) -> Result<(), String> {
        self.ensure_alive()?;
        let handles = self.conn_handles()?;
        let id = Self::frame_id(msg);
        let (rx, overflow) = self.register_pending(&handles, id)?;
        drain_progress(&handles.progress);
        drain_lanes(&handles.lanes);
        let frame = Self::serialize_frame(msg);
        if let Err(error) = handles.writer.push(frame) {
            crate::core::sync::lock(&handles.pending).remove(&id);
            return Err(format!("extension '{}': {error}", self.name));
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(fatal) = handles.writer.fatal() {
                crate::core::sync::lock(&handles.pending).remove(&id);
                return Err(format!("extension '{}' writer failed: {fatal}", self.name));
            }
            if overflow.load(Ordering::Relaxed) {
                crate::core::sync::lock(&handles.pending).remove(&id);
                return Err(if handles.dead.load(Ordering::Relaxed) {
                    format!("extension '{}' closed its stdout", self.name)
                } else {
                    format!(
                        "extension '{}' provider event queue exceeded {} frames",
                        self.name,
                        proto::MAX_PENDING_FRAMES
                    )
                });
            }
            if Instant::now() >= deadline {
                return Err(self.abandon_request(&handles, id, timeout));
            }
            match rx.recv_timeout(POLL_SLICE) {
                Ok(Wait::Event(event)) => {
                    if Instant::now() >= deadline {
                        return Err(self.abandon_request(&handles, id, timeout));
                    }
                    if let Err(error) = on_event(event) {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        let _ = handles.writer.push_control(interrupt_frame(id));
                        return Err(error);
                    }
                }
                Ok(Wait::Reply(result)) => {
                    if let Some(fatal) = handles.writer.fatal() {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        return Err(format!("extension '{}' writer failed: {fatal}", self.name));
                    }
                    if Instant::now() >= deadline {
                        return Err(self.abandon_request(&handles, id, timeout));
                    }
                    return result.map(|_| ());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if crate::core::http::interrupted() {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        let _ = handles.writer.push_control(interrupt_frame(id));
                        return Err("interrupted".to_string());
                    }
                    if handles.dead.load(Ordering::Relaxed) || self.conn_exited() {
                        crate::core::sync::lock(&handles.pending).remove(&id);
                        return Err(format!("extension '{}' is not running", self.name));
                    }
                    if Instant::now() >= deadline {
                        return Err(self.abandon_request(&handles, id, timeout));
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    crate::core::sync::lock(&handles.pending).remove(&id);
                    if let Some(fatal) = handles.writer.fatal() {
                        return Err(format!("extension '{}' writer failed: {fatal}", self.name));
                    }
                    return Err(format!("extension '{}' closed its stdout", self.name));
                }
            }
        }
    }

    /// Run one extension tool: the reply's text is the tool output, and any
    /// images it names ride the same attachment channel the built-in `read`
    /// tool uses.
    pub fn call_tool(
        &self,
        name: &str,
        args: &Value,
        call_id: Option<&str>,
        timeout: Option<Duration>,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> Result<ToolReply, String> {
        // a lazy plugin is verified on every call, including one that
        // follows a crash respawn: the static manifest is the contract
        if self.lazy.is_some() {
            self.ensure_lazy_started()?;
        }
        let timeout = match &*crate::core::sync::lock(&self.state) {
            Ok(state) => timeout.unwrap_or(state.tool_timeout),
            Err(_) => timeout.unwrap_or(TOOL_TIMEOUT),
        };
        let id = next_id();
        let mut frame = json!({"id": id, "type": "call_tool", "v": proto::FRAME_VERSION, "name": name, "args": args});
        if let Some(call_id) = call_id {
            // the model's own tool_call_id, so a stateful extension can key
            // per-call state (calls in the read-only batch run concurrently)
            frame["tool_call_id"] = json!(call_id);
        }
        // the live session context (thread id, cwd, model, usage): the same
        // shape `run_command` frames carry. `thread` is null until the first
        // round persists — a tool that needs the thread says so, never guesses.
        let line = self.shared_frame_line(&frame);
        // every dispatched tool call is sent exactly once: an uncertain
        // failure or cancellation must surface, never be replayed into a
        // duplicate side effect. A dead resident is still revived before
        // dispatch, inside `request_once_line`.
        let result = self.request_once_line(id, &line, timeout, Some(log))?;
        tool_reply(result.get("result"), &self.name)
    }

    /// Run one extension-registered slash command. The envelope's `result`
    /// comes back: a string prints, `task` submits as one agent task (the
    /// `/skill:<name>` shape — a command whose answer is work for the model,
    /// not text for the terminal), so the caller, not the host, interprets.
    pub fn run_command(
        &self,
        name: &str,
        args: &str,
        context: Option<&Value>,
    ) -> Result<Value, String> {
        let id = next_id();
        let frame = json!({
            "id": id,
            "type": "run_command",
            "v": proto::FRAME_VERSION,
            "name": name,
            "args": args
        });
        let line = self.contextual_frame_line(&frame, context);
        // a slash command may have side effects (login, compaction, file
        // edits): dispatch once, never replay an uncertain failure
        let result = self.request_once_line(id, &line, TOOL_TIMEOUT, None)?;
        result
            .get("result")
            .cloned()
            .ok_or_else(|| format!("extension '{}' replied without a result", self.name))
    }

    /// Fire an event hook and wait for its reply. `tool_call` expects one —
    /// the extension may deny the call (`{"decision":"deny","reason":..}`)
    /// or rewrite its arguments (`{"args":{..}}`) — and so do the other
    /// interpreted hooks (`before_request`, `tool_result`, `compact`,
    /// `session_before_tree`); every observational event goes through
    /// [`Ext::emit`] instead.
    pub fn fire(&self, name: &str, params: &Value) -> Result<Option<Value>, String> {
        let Some(spec) = events::spec(name) else {
            return Err(format!("unknown extension event '{name}'"));
        };
        debug_assert!(spec.waits, "observational event '{name}' must use emit");
        let subscribed = crate::core::sync::lock(&self.state)
            .as_ref()
            .is_ok_and(|s| s.events.iter().any(|e| e == name));
        if !subscribed {
            return Ok(None);
        }
        let id = next_id();
        let frame = json!({"id": id, "type": "event", "v": proto::FRAME_VERSION, "name": name, "params": params});
        let line = self.shared_frame_line(&frame);
        let timeout = event_timeout(spec, self.model_allowed);
        // hooks can have side effects too (workspace restore, summary calls);
        // conservative policy is the same one-shot dispatch as tool calls
        let result = self.request_once_line(id, &line, timeout, None)?;
        if spec.failure == events::Failure::FailClosed && result.get("result").is_none() {
            return Err(format!(
                "extension '{}' {name} replied without a result",
                self.name
            ));
        }
        Ok(result.get("result").cloned())
    }

    /// Deliver an observational event and return at once. The protocol
    /// interprets no reply to these, so waiting for one charges every silent
    /// subscriber the whole `EVENT_TIMEOUT` — 5s at `agent_start`, and 5s per
    /// model round for a `turn_start` or `input` subscriber that answers
    /// nothing, which the protocol explicitly allows. The frame keeps its id
    /// for legacy echoers and carries `reply_expected: false` so aware
    /// subscribers can skip the useless reply. A reply a subscriber sends
    /// anyway finds no waiter and is dropped, exactly like a late reply.
    pub fn emit(&self, name: &str, params: &Value) -> Result<(), String> {
        let Some(spec) = events::spec(name) else {
            return Err(format!("unknown extension event '{name}'"));
        };
        debug_assert!(!spec.waits, "reply-bearing event '{name}' must use fire");
        let subscribed = crate::core::sync::lock(&self.state)
            .as_ref()
            .is_ok_and(|s| s.events.iter().any(|e| e == name));
        if !subscribed {
            return Ok(());
        }
        let frame = json!({
            "id": next_id(),
            "type": "event",
            "v": proto::FRAME_VERSION,
            "name": name,
            "params": params,
            "reply_expected": false
        });
        let line = self.shared_frame_line(&frame);
        self.emit_line(&line)
    }

    /// Observability must not turn a dead optional resident into a
    /// synchronous respawn (or block on one): deliver only to the live
    /// connection. Required-plugin readiness is enforced by
    /// `ensure_required` at the gate, not by observational events.
    fn emit_line(&self, line: &str) -> Result<(), String> {
        let mut guard = crate::core::sync::lock(&self.conn);
        let Some(conn) = guard.as_mut() else {
            return Err(format!("extension '{}' is not running", self.name));
        };
        if conn.dead.load(Ordering::Relaxed) {
            return Err(format!("extension '{}' is not running", self.name));
        }
        if conn.exited() {
            conn.dead.store(true, Ordering::Relaxed);
            return Err(format!("extension '{}' is not running", self.name));
        }
        conn.writer
            .push(line.to_string())
            .map_err(|error| format!("extension '{}': {error}", self.name))
    }

    /// Serialize a frame with the shared session context, projected through
    /// the plugin's optional `context_fields` subscription. The snapshot is
    /// serialized straight from the lock, so the legacy full context is not
    /// cloned into an intermediate Value for every frame.
    fn shared_frame_line(&self, frame: &Value) -> String {
        let fields = {
            let state = crate::core::sync::lock(&self.state);
            match &*state {
                Ok(state) => state.context_fields.clone(),
                Err(_) => None,
            }
        };
        let context = crate::core::sync::lock(&self.context);
        Self::frame_line(frame, Some(&context), fields.as_deref())
    }

    /// Serialize a frame with an explicit context (or none), applying the
    /// same `context_fields` projection.
    fn contextual_frame_line(&self, frame: &Value, context: Option<&Value>) -> String {
        let fields = {
            let state = crate::core::sync::lock(&self.state);
            match &*state {
                Ok(state) => state.context_fields.clone(),
                Err(_) => None,
            }
        };
        Self::frame_line(frame, context, fields.as_deref())
    }

    /// One newline-terminated frame line. `context_fields` is `None` for the
    /// legacy full snapshot, `Some([])` to omit the field entirely, and a
    /// nonempty list to keep just those top-level fields.
    fn frame_line(
        frame: &Value,
        context: Option<&Value>,
        context_fields: Option<&[String]>,
    ) -> String {
        let mut line = proto::frame_line(frame);
        if let Some(context) = context {
            let projected = match context_fields {
                None => Some(
                    serde_json::to_string(&inventory::LegacyContext(context))
                        .expect("session context serializes"),
                ),
                Some([]) => None,
                Some(fields) => {
                    let mut selected = serde_json::Map::new();
                    if let Some(object) = context.as_object() {
                        for field in fields {
                            if let Some(value) = object.get(field) {
                                selected.insert(field.clone(), value.clone());
                            }
                        }
                    }
                    Some(
                        serde_json::to_string(&Value::Object(selected))
                            .expect("projected context serializes"),
                    )
                }
            };
            if let Some(projected) = projected {
                debug_assert!(line.ends_with("}\n"));
                line.truncate(line.len() - 2);
                line.push_str(",\"context\":");
                line.push_str(&projected);
                line.push_str("}\n");
            }
        }
        line
    }

    /// Write one frame and register no waiter: the transport half of
    /// [`Ext::emit`]. The writer owns the pipe, so this only fails when the
    /// connection is already gone — which the next request notices anyway.
    #[cfg(test)]
    fn send(&self, msg: &Value) -> Result<(), String> {
        let line = Self::serialize_frame(msg);
        self.send_line(&line)
    }

    #[cfg(test)]
    fn send_line(&self, line: &str) -> Result<(), String> {
        self.ensure_alive()?;
        let mut guard = crate::core::sync::lock(&self.conn);
        let conn = guard
            .as_mut()
            .ok_or_else(|| format!("extension '{}' is not running", self.name))?;
        if conn.dead.load(Ordering::Relaxed) {
            return Err(format!("extension '{}' is not running", self.name));
        }
        conn.writer
            .push(line.to_string())
            .map_err(|error| format!("extension '{}': {error}", self.name))
    }

    /// A dim diagnostics line (extension errors at event boundaries).
    fn note(&self, line: String) {
        let mut tail = crate::core::sync::lock(&self.tail);
        if tail.len() >= TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }

    /// This connection's own system-prompt section, when its initialize
    /// reply contributed one (a failed extension contributes nothing).
    pub fn system_section(&self) -> Option<String> {
        crate::core::sync::lock(&self.state)
            .as_ref()
            .ok()
            .and_then(|s| s.system_section.clone())
    }

    pub fn command_metadata(&self, name: &str) -> Value {
        let state = crate::core::sync::lock(&self.state);
        let mut row = state
            .as_ref()
            .ok()
            .and_then(|state| state.command_metadata.get(name))
            .cloned()
            .unwrap_or_else(|| json!({"name": name}));
        row["owner"] = json!(self.name);
        row["requires_idle"] = json!(true);
        if let Some(path) = &self.path {
            row["plugin_path"] = json!(path);
        }
        row
    }

    /// This connection's own advertised skills (empty on any failure).
    pub fn skills(&self) -> Vec<SkillMeta> {
        crate::core::sync::lock(&self.state)
            .as_ref()
            .map(|s| s.skills.clone())
            .unwrap_or_default()
    }
}

/// The wire spelling of a trust tier (gate frames, catalog listings and
/// manifest-mismatch errors all use it).
fn tier_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Read => "read",
        Tier::Write => "write",
        Tier::Exec => "exec",
    }
}

/// One `call_tool` answer: the text the model reads plus images the call
/// produced. Attachments ride `Msg::ToolResult` into the next request, where
/// each provider places them by its own wire rules (anthropic inside the
/// tool result, openai-compatible in a user message after the run).
#[derive(Debug, PartialEq)]
pub struct ToolReply {
    pub text: String,
    pub attachments: Vec<crate::providers::Attachment>,
}

/// Interpret a `call_tool` reply. Three shapes share the field: a string (the
/// tool's text), a segment list (several outputs), and an image envelope —
/// `{"text": .., "attachments": [absolute image paths]}`. An object with
/// neither `text` nor `attachments` (or with extra keys) stays pretty JSON,
/// so a tool that answers structured data keeps answering structured data.
fn tool_reply(result: Option<&Value>, ext: &str) -> Result<ToolReply, String> {
    let plain = |text: String| ToolReply {
        attachments: Vec::new(),
        text,
    };
    Ok(match result {
        Some(Value::String(s)) => plain(s.clone()),
        // a segment list: each item is a string, or `{"text": ..,
        // "console": true}` for console lines — laid out
        // segmented way, so several output items cannot run together
        Some(Value::Array(items)) if !items.is_empty() => plain(format_segments(items)),
        Some(Value::Object(object)) if is_reply_envelope(object) => {
            let text = match object.get("text") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => crate::jsonfmt::dumps_indent(other, 2),
            };
            let attachments = load_tool_attachments(object.get("attachments"))?;
            // an image-only reply still needs one line of text: the model
            // reads the result before it sees the pixels, and a provider
            // rejects an empty text block next to an image
            let text = if text.trim().is_empty() && !attachments.is_empty() {
                format!(
                    "[{} image attachment{} — passed to the model as vision input]",
                    attachments.len(),
                    if attachments.len() == 1 { "" } else { "s" }
                )
            } else {
                text
            };
            ToolReply { text, attachments }
        }
        Some(other) => plain(crate::jsonfmt::dumps_indent(other, 2)),
        // an error frame already surfaced as Err from `request`, so a
        // reply with neither result nor error broke the protocol — say
        // so instead of handing the model an empty success
        None => return Err(format!("extension '{ext}' replied without a result")),
    })
}

/// `{"text": ..}` alone, or anything carrying `attachments`, is the image
/// envelope. Extra keys alongside `text` mean the tool's own structured
/// answer, which the model should see whole.
fn is_reply_envelope(object: &serde_json::Map<String, Value>) -> bool {
    object.contains_key("attachments")
        || (object.contains_key("text")
            && object
                .keys()
                .all(|key| key == "text" || key == "attachments"))
}

/// Load the images a reply names. Paths only: a tool result is not a fetcher,
/// so a URL, a relative path, a non-image file or an oversized image is the
/// extension's bug and fails the call. The bytes are sniffed, never trusted
/// from the file name.
fn load_tool_attachments(
    value: Option<&Value>,
) -> Result<Vec<crate::providers::Attachment>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or("\"attachments\" must be an array of absolute image paths")?;
    if items.len() > TOOL_ATTACHMENT_MAX {
        return Err(format!(
            "\"attachments\" carries {} images; a tool result takes at most {TOOL_ATTACHMENT_MAX}",
            items.len()
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let path = item
            .as_str()
            .ok_or("every \"attachments\" entry must be an absolute image path")?;
        if !Path::new(path).is_absolute() {
            return Err(format!(
                "attachment '{path}' must be an absolute path (a tool result never resolves one)"
            ));
        }
        let size = std::fs::metadata(path)
            .map_err(|e| format!("attachment '{path}' cannot be read ({e})"))?
            .len();
        if size as usize > TOOL_ATTACHMENT_MAX_BYTES {
            return Err(format!(
                "attachment '{path}' is {} (over the {} image limit)",
                crate::core::text::human_bytes(size),
                crate::core::text::human_bytes(TOOL_ATTACHMENT_MAX_BYTES as u64)
            ));
        }
        let bytes =
            std::fs::read(path).map_err(|e| format!("attachment '{path}' cannot be read ({e})"))?;
        let mime = crate::core::attachments::sniff_mime(&bytes)
            .ok_or_else(|| format!("attachment '{path}' is not an image the model APIs accept"))?;
        if !matches!(
            crate::core::attachments::kind_of(mime),
            Some(crate::core::attachments::Kind::Image)
        ) {
            return Err(format!(
                "attachment '{path}' is {mime}; a tool result carries images only"
            ));
        }
        out.push(crate::providers::Attachment {
            mime_type: mime.to_string(),
            base64_data: crate::b64::encode(&bytes),
            filename: Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            path: Some(path.to_string()),
            url: None,
        });
    }
    Ok(out)
}

/// Lay out a segmented tool result so the model can tell items apart when
/// more than one output segment rides the reply. Each non-console segment
/// starts with a `==> text N/M <==` line, and console segments follow all
/// other output in one `<console_output>` block. An empty list or a list
/// with no text and no console lines renders as its pretty JSON — the
/// extension probably meant a plain value.
fn format_segments(items: &[Value]) -> String {
    let segment_text = |v: &Value| -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Object(o) => o.get("text").map(|t| match t {
                Value::String(s) => s.clone(),
                other => crate::jsonfmt::dumps_indent(other, 2),
            }),
            _ => None,
        }
    };
    let mut text_segments = Vec::new();
    let mut console = Vec::new();
    for value in items {
        let is_console =
            matches!(value, Value::Object(o) if o.get("console") == Some(&Value::Bool(true)));
        if let Some(text) = segment_text(value) {
            if is_console {
                console.push(text);
            } else {
                text_segments.push(text);
            }
        }
    }
    let total = text_segments.len();
    let mut out: Vec<String> = text_segments
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            if total > 1 {
                format!("==> text {}/{total} <==\n{text}", index + 1)
            } else {
                text
            }
        })
        .collect();
    if out.is_empty() && console.is_empty() {
        return crate::jsonfmt::dumps_indent(&Value::Array(items.to_vec()), 2);
    }
    if !console.is_empty() {
        out.push(format!(
            "<console_output>\n{}\n</console_output>",
            console.join("\n")
        ));
    }
    out.join("\n")
}

#[derive(Clone)]
pub struct Extensions {
    /// the live session context shared with every resident: the session
    /// writes it (`set_context`), the residents read it per tool call
    pub(crate) context: Arc<Mutex<Value>>,
    /// the session's model, shared with every resident: `model_request`
    /// frames from a `model: true` extension run one round on it. The cell
    /// is empty until the session attaches a model (`set_model`) and is
    /// cleared with it when the model goes away.
    pub(crate) model: ModelCell,
    pub(crate) exts: Vec<Arc<Ext>>,
    pub(crate) script_tools: Vec<ExecToolSpec>,
}

/// State behind `model_request`: the session's attached model, any usage
/// reported by extension model rounds since the session last drained it, and
/// the bounded in-flight worker count.
pub(crate) struct ModelCellState {
    model: Option<crate::providers::ResolvedModel>,
    usage: crate::core::http::Usage,
    active_requests: usize,
    /// Optional host interaction broker shared by every resident connection.
    interaction_broker: Option<Arc<InteractionBroker>>,
}

/// The shared model cell behind `model_request`: the session writes the
/// resolved model, the residents' readers read it per request.
pub(crate) type ModelCell = Arc<Mutex<ModelCellState>>;

/// An empty cell: the constructors for hosts nobody attached a model to
/// yet (a failed connect, a test host).
pub(crate) fn empty_model_cell() -> ModelCell {
    Arc::new(Mutex::new(ModelCellState {
        model: None,
        usage: crate::core::http::Usage::default(),
        active_requests: 0,
        interaction_broker: None,
    }))
}

fn usage_value(usage: crate::core::http::Usage) -> Value {
    json!({
        "input": usage.input,
        "output": usage.output,
        "cached": usage.cached,
        "cached_write": usage.cached_write,
    })
}

struct ModelRequestSlot(ModelCell);

impl Drop for ModelRequestSlot {
    fn drop(&mut self) {
        let mut state = crate::core::sync::lock(&self.0);
        state.active_requests = state.active_requests.saturating_sub(1);
    }
}

/// One extension-initiated model round, validated and run on the session's
/// model. Validation replies immediately; the model round runs on a bounded
/// worker so the extension's reader stays responsive to other requests. A
/// late result after the deadline is discarded, while its usage is still
/// recorded. This never touches the process-wide interrupt flag, so concurrent
/// provider streams are not cancelled by a model-request timeout.
fn handle_model_request(
    model: &ModelCell,
    allowed: bool,
    id: &Value,
    params: &Value,
    writer: &proto::Outbound,
    cancels: &ModelCancels,
) {
    handle_model_request_with_timeout(
        model,
        allowed,
        id,
        params,
        writer,
        cancels,
        events::MODEL_REQUEST_TIMEOUT,
    );
}

fn handle_model_request_with_timeout(
    model: &ModelCell,
    allowed: bool,
    id: &Value,
    params: &Value,
    writer: &proto::Outbound,
    cancels: &ModelCancels,
    timeout: Duration,
) {
    let reply = |mut frame: serde_json::Value| {
        frame["id"] = id.clone();
        if let Err(error) = writer.push_control(proto::frame_line(&frame)) {
            writer.fail(format!(
                "model_request reply could not be delivered: {error}"
            ));
        }
    };
    let fail = |reason: &str| reply(json!({ "error": reason }));
    if !allowed {
        fail("model requests need the sidecar manifest to declare \"model\": true");
        return;
    }
    let resolved = {
        let state = crate::core::sync::lock(model);
        state.model.clone()
    };
    let Some(resolved) = resolved else {
        fail("no model is attached to model requests");
        return;
    };
    let system = params
        .get("system")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(prompt) = params
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        fail("model_request params need a \"prompt\" string");
        return;
    };
    {
        let mut state = crate::core::sync::lock(model);
        if state.active_requests >= MAX_MODEL_REQUEST_WORKERS {
            drop(state);
            fail(&format!(
                "too many concurrent model requests (max {MAX_MODEL_REQUEST_WORKERS})"
            ));
            return;
        }
        state.active_requests += 1;
    }
    let id = id.clone();
    let writer = writer.clone();
    let cell = Arc::clone(model);
    let cancel = Arc::new(AtomicBool::new(false));
    cancels.register(&cancel);
    let worker_cancels = cancels.clone();
    let worker_cancel = Arc::clone(&cancel);
    // one agent per round: cancelling it closes this round's sockets alone
    let http_agent = crate::core::http::owned_agent();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _slot = ModelRequestSlot(Arc::clone(&cell));
        let _guard = ModelCancelGuard {
            token: Arc::clone(&worker_cancel),
            cancels: worker_cancels,
        };
        let _scope = crate::core::http::cancel_scope_on(Arc::clone(&worker_cancel), http_agent);
        let input = crate::providers::PromptInput {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            system: system.as_deref(),
            history: &[],
            prompt: &prompt,
            attachments: &[],
            tools: &[],
            reasoning: None,
            cache_anchor: None,
            cache_key: None,
            cache_ttl: None,
        };
        let mut text = String::new();
        let mut usage: Option<crate::core::http::Usage> = None;
        let mut text_overflow = false;
        let outcome = resolved.stream(&input, true, &mut |event| match event {
            crate::core::http::Event::Delta(t) => {
                if !text_overflow {
                    if text.len().saturating_add(t.len()) > MAX_MODEL_REQUEST_TEXT_BYTES {
                        text_overflow = true;
                        worker_cancel.store(true, Ordering::Relaxed);
                    } else {
                        text.push_str(&t);
                    }
                }
            }
            crate::core::http::Event::Usage(u) => usage = Some(u),
            crate::core::http::Event::Done { usage: Some(u), .. } => usage = Some(u),
            _ => {}
        });
        let outcome = if text_overflow {
            Err(format!(
                "model response exceeded the {MAX_MODEL_REQUEST_TEXT_BYTES} byte text cap"
            ))
        } else {
            outcome
        };
        // whoever flipped the token (deadline, closed connection, text cap),
        // the round above has returned: close its sockets so the transport
        // thread it left blocked ends now, not at the network timeouts
        if worker_cancel.load(Ordering::Relaxed) {
            crate::core::http::shutdown_local_agent();
        }
        if let Some(usage) = usage {
            crate::core::sync::lock(&cell).usage.add(usage);
        }
        let _ = done_tx.send((text, usage, outcome));
    });
    let coordinator_cancel = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let send_reply = |mut frame: Value| {
            frame["id"] = id.clone();
            if let Err(error) = writer.push_control(proto::frame_line(&frame)) {
                writer.fail(format!(
                    "model_request reply could not be delivered: {error}"
                ));
                coordinator_cancel.store(true, Ordering::Relaxed);
            }
        };
        match done_rx.recv_timeout(timeout) {
            Ok((text, usage, Ok(()))) => {
                let mut result = json!({ "text": text });
                if let Some(usage) = usage {
                    result["usage"] = usage_value(usage);
                }
                send_reply(json!({ "result": result }));
            }
            Ok((_, _, Err(e))) => {
                send_reply(json!({ "error": format!("model round failed: {e}") }));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                coordinator_cancel.store(true, Ordering::Relaxed);
                let secs = timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0);
                send_reply(json!({
                    "error": format!("model round timed out after {secs}s")
                }));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                coordinator_cancel.store(true, Ordering::Relaxed);
                send_reply(json!({ "error": "model round worker died" }));
            }
        }
    });
}

impl Drop for Extensions {
    /// Exit is one grace period for the whole install, not one per resident.
    /// Every child gets the shutdown frame and then stdin EOF, and all of
    /// them share a single deadline to exit on their own before the
    /// stragglers are killed: a resident that only leaves on stdin EOF now
    /// exits immediately, so the grace is not paid per plugin.
    fn drop(&mut self) {
        let mut conns: Vec<Conn> = self
            .exts
            .iter()
            .filter_map(|ext| crate::core::sync::lock(&ext.conn).take())
            .collect();
        for conn in &conns {
            conn.request_shutdown();
        }
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        for conn in &mut conns {
            conn.settle(deadline);
        }
    }
}

/// A background connect started by [`Extensions::connect_async`]: discovery
/// has already run, the handshakes are still in flight. `join` settles them
/// into a ready host — until then the caller keeps doing its own startup
/// work, so the spawn cost overlaps instead of stacking.
pub struct ExtensionsConnecting {
    handle: Option<std::thread::JoinHandle<Vec<Arc<Ext>>>>,
    script_tools: Vec<ExecToolSpec>,
    context: Arc<Mutex<Value>>,
    model: ModelCell,
}

impl ExtensionsConnecting {
    pub fn join(mut self) -> Extensions {
        let exts = match self.handle.take() {
            Some(h) => h.join().unwrap_or_else(|_| {
                vec![failed(
                    "extension",
                    "connect thread panicked".to_string(),
                    Arc::clone(&self.context),
                )]
            }),
            None => Vec::new(),
        };
        // failure notes print here, on the caller's thread: from inside the
        // background connect they race the caller's own startup output
        // (banners, fork notices) on stderr and can tear a line in half
        for ext in &exts {
            if ext.is_dormant() {
                continue;
            }
            if let Err(reason) = &*crate::core::sync::lock(&ext.state) {
                eprintln!(
                    "{}extension '{}' failed: {reason}{}",
                    crate::theme::err().dim,
                    ext.name,
                    crate::theme::err().reset
                );
            }
        }
        Extensions {
            context: self.context,
            model: self.model,
            exts,
            script_tools: self.script_tools,
        }
    }
}

/// A context cell for a hand-built test host: empty, never refreshed.
#[cfg(test)]
pub(crate) fn test_host_context() -> Arc<Mutex<Value>> {
    Arc::new(Mutex::new(serde_json::json!({})))
}

impl Extensions {
    /// The plugins' file mtimes, newest first, as (mtime-or-zero, index)
    /// pairs: the listing surfaces order shared by the banner row and
    /// `/status`, so the two never disagree. A file that cannot be stat'ed
    /// (a placeholder, a deleted script) sorts last, in registry order.
    fn newest_first(paths: &[Option<std::path::PathBuf>]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..paths.len()).collect();
        order.sort_by_key(|&i| {
            let mtime = paths[i]
                .as_deref()
                .and_then(|p| std::fs::metadata(p).ok())
                .and_then(|m| m.modified().ok());
            match mtime {
                // Reverse: the newest mtime leads. None sinks, and equal
                // mtimes (a batch install) keep discovery order
                Some(t) => std::cmp::Reverse(
                    t.duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                ),
                None => std::cmp::Reverse(u64::MIN),
            }
        });
        order
    }

    /// Every mounted plugin, for the banner: a resident extension's stem
    /// (marked when it never connected, suffixed with its sidecar-declared
    /// version) followed by each manifest script tool's declared name —
    /// both live in the same registry, so both belong in the one row.
    /// Newest first: the row reads as "what landed lately", so a freshly
    /// added plugin leads instead of hiding behind the veterans in an
    /// arbitrary directory order.
    pub fn plugin_names(&self) -> Vec<String> {
        let display = |name: &str, version: &Option<String>| match version {
            Some(v) => format!("{name}@{v}"),
            None => name.to_string(),
        };
        let mut names: Vec<String> = self
            .exts
            .iter()
            .map(|ext| {
                if ext.is_dormant() {
                    return format!("{} (dormant)", display(&ext.name, &ext.version));
                }
                match &*crate::core::sync::lock(&ext.state) {
                    Ok(_) => display(&ext.name, &ext.version),
                    Err(_) => format!("{} (failed)", ext.name),
                }
            })
            .collect();
        names.extend(self.script_tools.iter().map(|s| {
            let mut name = display(
                &s.name,
                &s.manifest.as_ref().and_then(|m| m.version.clone()),
            );
            if s.manifest.as_ref().and_then(|m| m.lazy.as_ref()).is_some() {
                name.push_str(" (dormant)");
            }
            name
        }));
        let paths: Vec<Option<std::path::PathBuf>> = self
            .exts
            .iter()
            .map(|e| e.path.clone())
            .chain(self.script_tools.iter().map(|s| Some(s.path.clone())))
            .collect();
        let sorted: Vec<String> = Self::newest_first(&paths)
            .into_iter()
            .map(|i| names[i].clone())
            .collect();
        sorted
    }
    /// Every lazy `(plugin, tool)` pair, in catalog order.
    fn lazy_target_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        for ext in &self.exts {
            let Some(decl) = &ext.lazy else { continue };
            if !decl.uses_discovery() {
                continue;
            }
            for tool in &decl.tools {
                pairs.push((ext.name.clone(), tool.name.clone()));
            }
        }
        for spec in &self.script_tools {
            if spec
                .manifest
                .as_ref()
                .and_then(|m| m.lazy.as_ref())
                .is_none()
            {
                continue;
            }
            let owner = if spec.owner.is_empty() {
                spec.name.clone()
            } else {
                spec.owner.clone()
            };
            pairs.push((owner, spec.name.clone()));
        }
        pairs
    }

    /// Names a `--tools` entry could mean for a lazy plugin: the wire tool
    /// name, the plugin name and `plugin__tool`. The CLI adds these to the
    /// selectable list, so a lazy target can be named explicitly; the
    /// generic dispatcher and search are then kept and restricted to it.
    pub fn lazy_tool_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for (plugin, tool) in self.lazy_target_pairs() {
            names.push(tool.clone());
            names.push(plugin.clone());
            names.push(format!("{plugin}__{tool}"));
        }
        names
    }

    /// Resolve the lazy side of a `--tools` selection to the targets it
    /// permits. A target has three aliases (tool, plugin, `plugin__tool`), so
    /// `-webfetch` must remove the target even though `webfetch__webfetch`
    /// also matched the default list — editing the raw name list would leave
    /// an alias that re-permits it. Returns canonical `plugin__tool` names
    /// plus whether the surfaces are restricted: modifier mode always is
    /// (the default lazy set is every target), while a plain allowlist only
    /// is when it names at least one target — naming just the generic
    /// surfaces is the catalog grant.
    pub fn resolve_lazy_selection(&self, wanted: &[String], modifier: bool) -> (Vec<String>, bool) {
        let pairs = self.lazy_target_pairs();
        let alias = |plugin: &str, tool: &str| format!("{plugin}__{tool}");
        let mut allowed: Vec<(String, String)> = Vec::new();
        if modifier {
            allowed = pairs.clone();
            for entry in wanted {
                let (add, name) = match entry.strip_prefix('+') {
                    Some(name) => (true, name),
                    None => (false, entry.strip_prefix('-').unwrap_or(entry)),
                };
                let matches = |(plugin, tool): &(String, String)| {
                    name == tool || name == plugin || name == alias(plugin, tool)
                };
                if add {
                    for pair in pairs.iter().filter(|pair| matches(pair)) {
                        if !allowed.contains(pair) {
                            allowed.push(pair.clone());
                        }
                    }
                } else {
                    allowed.retain(|pair| !matches(pair));
                }
            }
        } else {
            for (plugin, tool) in &pairs {
                let canonical = alias(plugin, tool);
                if wanted.iter().any(|name| {
                    crate::agent::tools::tool_pattern_match(name, tool)
                        || crate::agent::tools::tool_pattern_match(name, plugin)
                        || crate::agent::tools::tool_pattern_match(name, &canonical)
                }) {
                    allowed.push((plugin.clone(), tool.clone()));
                }
            }
        }
        let restrict = modifier || !allowed.is_empty();
        (
            allowed
                .into_iter()
                .map(|(plugin, tool)| alias(&plugin, &tool))
                .collect(),
            restrict,
        )
    }

    /// The host with no extensions: fires nothing, mounts nothing (the
    /// function form of the old const — the shared context cannot live in a
    /// const). Tests only; production paths always hold a connected host.
    #[cfg(test)]
    pub fn empty() -> Extensions {
        Extensions {
            context: Arc::new(Mutex::new(serde_json::json!({}))),
            model: empty_model_cell(),
            exts: Vec::new(),
            script_tools: Vec::new(),
        }
    }

    /// Discover everything, and spawn+handshake the resident extensions on
    /// a background thread while the caller keeps doing startup work
    /// (stdin, attachments, the thread store, the system prompt); `join`
    /// settles the handshake. A slow or broken one costs at most
    /// `CONNECT_TIMEOUT` and never aborts the others — it lands in the
    /// list as Failed with a reason.
    ///
    /// An error return before `join` exits without waiting: the children
    /// see stdin EOF when this process dies and exit per the protocol —
    /// the same contract a crash or kill -9 already relies on. `Drop` must
    /// not join instead: a flag error would then block on a slow handshake.
    pub fn connect_async(cwd: &Path) -> Result<ExtensionsConnecting, String> {
        let found = discover(cwd)?;
        Ok(Self::connecting(found))
    }

    /// Publish the live session context every `call_tool` frame carries.
    /// The session calls this where the context can change: session build,
    /// each persisted round (the fresh thread id lands there), `/clear`,
    /// `/resume`. One write, all residents see it.
    pub fn set_context(&self, context: Value) {
        *crate::core::sync::lock(&self.context) = context;
    }

    /// Attach (or clear) the session's model for `model_request` frames.
    /// A cleared cell makes every request fail loudly — a session without
    /// a model has nothing to run them on.
    pub fn set_model(&self, model: Option<crate::providers::ResolvedModel>) {
        crate::core::sync::lock(&self.model).model = model;
    }

    /// Install the transport broker that handles plugin-initiated user
    /// interactions. Existing residents and every later reload/spawn share
    /// the same cell, so one call reaches all of them.
    #[allow(dead_code)] // wired by the RPC transport outside this module
    pub fn set_interaction_broker(&self, broker: Arc<InteractionBroker>) {
        crate::core::sync::lock(&self.model).interaction_broker = Some(Arc::clone(&broker));
        for ext in &self.exts {
            crate::core::sync::lock(&ext.model).interaction_broker = Some(Arc::clone(&broker));
        }
    }

    /// Drain usage reported by extension-initiated `model_request` rounds
    /// since the last call, so the session can fold it into its own totals.
    #[allow(dead_code)] // wired by session accounting outside this module
    pub(crate) fn take_model_request_usage(&self) -> crate::core::http::Usage {
        let mut state = crate::core::sync::lock(&self.model);
        std::mem::take(&mut state.usage)
    }

    /// Publish the thread id the moment a round persists it. The context a
    /// task starts with cannot carry a first task's thread (`null` until the
    /// thread file exists), and `agent_end` fires inside the run, before the
    /// task-level refresh — so the round boundary patches it here instead.
    pub fn set_context_thread(
        &self,
        thread: Option<&str>,
        turn: Option<&str>,
        persist_error: Option<&str>,
    ) {
        let mut context = crate::core::sync::lock(&self.context);
        if let Some(obj) = context.as_object_mut() {
            obj.insert("thread".to_string(), json!(thread));
            obj.insert("turn".to_string(), json!(turn));
            obj.insert("persist_error".to_string(), json!(persist_error));
        }
    }

    /// Shared body of connect/reload: discovery has run, the handshakes of
    /// the given residents are still in flight.
    fn connecting(found: Discovered) -> ExtensionsConnecting {
        let context = Arc::new(Mutex::new(serde_json::json!({})));
        let model: ModelCell = empty_model_cell();
        let handle_context = Arc::clone(&context);
        let handle_model = Arc::clone(&model);
        let handle = std::thread::spawn(move || {
            std::thread::scope(|scope| {
                let handles: Vec<_> = found
                    .resident
                    .iter()
                    .map(|entry| {
                        scope.spawn(|| {
                            connect_one(entry, Arc::clone(&handle_context), &handle_model)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            failed(
                                "extension",
                                "connect thread panicked".to_string(),
                                Arc::clone(&handle_context),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            })
        });
        ExtensionsConnecting {
            handle: Some(handle),
            script_tools: found.script_tools,
            context,
            model,
        }
    }

    /// Incremental reload: residents whose file (and sidecar) still carry
    /// the same fingerprint keep running untouched — their tool state,
    /// live progress and child processes survive the reload — while new
    /// and changed files are spawned fresh and removed ones are dropped
    /// (their `Conn` sends the shutdown frame on the way out). Script
    /// tools are stateless per-call spawns, so they swap wholesale. The
    /// discovery error path leaves the host untouched; every other path
    /// commits the rebuilt host and then re-resolves `extensions.required`
    /// — a required plugin that came back failed, dead or missing, or a
    /// config list that cannot be read, leaves the host gated (a failed
    /// `/reload` is not a return to the old state).
    pub fn reload(&mut self, cwd: &Path) -> Result<(), String> {
        let found = discover(cwd)?;
        self.reload_found(found);
        // the declared hard dependencies are re-resolved after the rebuild:
        // an edited list or a changed plugin must leave the host gated
        self.set_required()
    }

    /// The reload itself over an already-discovered set: the seam the
    /// hermetic test points `discover_in` at, so a test never scans the
    /// real user homes.
    pub(crate) fn reload_found(&mut self, found: Discovered) {
        let mut kept: Vec<Arc<Ext>> = Vec::new();
        let mut fresh: Vec<&ResidentFile> = Vec::new();
        for entry in &found.resident {
            let fp = file_fingerprint_with(&entry.path, entry.sidecar.as_deref());
            let reusable = self
                .exts
                .iter()
                .find(|e| e.path.as_deref() == Some(entry.path.as_path()) && e.fingerprint == fp)
                .is_some_and(|existing| {
                    // a required plugin is never carried over failed or
                    // dead: its gate, events and tools must come from a
                    // fresh handshake on this reload, never from a state
                    // that no longer describes a running process
                    if existing.required.load(Ordering::Relaxed)
                        && (crate::core::sync::lock(&existing.state).is_err()
                            || !existing.is_alive())
                    {
                        return false;
                    }
                    // a protocol refusal is terminal per instance, not per
                    // plugin: `/reload` is the deliberate retry, so the
                    // unchanged file is handshaked again instead of keeping
                    // the refused instance. Other optional failures keep
                    // the old reuse rule (a crash costs one call).
                    !matches!(
                        &*crate::core::sync::lock(&existing.state),
                        Err(reason) if proto::is_terminal_protocol_error(reason)
                    )
                });
            if reusable {
                let existing = self
                    .exts
                    .iter()
                    .find(|e| {
                        e.path.as_deref() == Some(entry.path.as_path()) && e.fingerprint == fp
                    })
                    .expect("reusable means a match exists");
                kept.push(Arc::clone(existing));
            } else {
                fresh.push(entry);
            }
        }
        // the handshakes run concurrently, like startup's; fresh residents
        // share the container's context Arc, so a later `set_context`
        // reaches them too
        let spawned: Vec<Arc<Ext>> = std::thread::scope(|scope| {
            let handles: Vec<_> = fresh
                .iter()
                .map(|entry| {
                    scope.spawn(|| connect_one(entry, Arc::clone(&self.context), &self.model))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        failed(
                            "extension",
                            "connect thread panicked".to_string(),
                            Arc::clone(&self.context),
                        )
                    })
                })
                .collect()
        });
        kept.extend(spawned);
        self.exts = kept;
        self.script_tools = found.script_tools;
    }

    /// Re-prove the session's declared hard dependencies at a boundary.
    /// `Err` names every plugin that cannot serve, with the same wording at
    /// startup, after `/reload` and inside a refused tool call.
    ///
    /// "Ready" means the plugin is alive, not merely that it completed one
    /// handshake in the past. A required plugin is never revived here: a
    /// fresh initialize could advertise a different catalog, or no gate at
    /// all, after the session already approved it. A dead required plugin is
    /// refused and `/reload` (which re-handshakes it, see [`Self::reload`])
    /// is the explicit retry. A lazy one starts here only while dormant —
    /// the first, catalog-checked activation — and is otherwise held to the
    /// same liveness rule.
    pub fn ensure_required(&self) -> Result<(), String> {
        let mut problems: Vec<String> = Vec::new();
        for ext in &self.exts {
            if !ext.required.load(Ordering::Relaxed) {
                continue;
            }
            if ext.lazy.is_some()
                && ext.is_dormant()
                && let Err(reason) = ext.ensure_lazy_started()
            {
                problems.push(required_not_ready(&ext.name, &reason));
                continue;
            }
            // the handshake's state is the source of truth. A placeholder
            // carries its whole refusal sentence; a real plugin's reason is
            // its own error, so the rule names it.
            if let Err(reason) = &*crate::core::sync::lock(&ext.state) {
                problems.push(if ext.path.is_none() {
                    reason.clone()
                } else {
                    required_not_ready(&ext.name, reason)
                });
                continue;
            }
            if !ext.is_alive() {
                problems.push(required_not_ready(
                    &ext.name,
                    "it stopped after starting; run /reload to restart it",
                ));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Resolve `extensions.required` through the core config loader and
    /// apply it to this host. Called at session startup and after every
    /// `/reload`, so the task boundary and the tool gate never re-read the
    /// user config and a fixture host stays independent of it.
    pub fn set_required(&mut self) -> Result<(), String> {
        let root = crate::core::config::read_root_or_die();
        let disabled = crate::core::config::disabled_extensions();
        self.apply_required_root(&root, &disabled)
    }

    /// The config snapshot half of [`Self::set_required`] (the seam a test
    /// uses). A list this host cannot read is itself a refusal: a fault
    /// placeholder is installed next to whatever was already marked, so a
    /// malformed `extensions.required` after a successful `/reload` closes
    /// the gate rather than leaving every rebuilt plugin unmarked.
    pub(crate) fn apply_required_root(
        &mut self,
        root: &Value,
        disabled: &[String],
    ) -> Result<(), String> {
        // only our own pathless placeholder goes; a real plugin can carry
        // any name on disk, so identity here is "never connected", not the
        // reserved display name
        self.exts
            .retain(|ext| ext.path.is_some() || ext.name != REQUIRED_CONFIG_FAULT);
        match required_from_root(root) {
            Ok(required) => self.mark_required(&required, disabled),
            Err(reason) => {
                let fault = failed(
                    REQUIRED_CONFIG_FAULT,
                    reason.clone(),
                    Arc::clone(&self.context),
                );
                fault.required.store(true, Ordering::Relaxed);
                self.exts.push(fault);
                Err(reason)
            }
        }
    }

    /// The `extensions.required` rule over an explicit list (the config read
    /// stays in [`Self::set_required`], the seam a test uses). Each name must
    /// be a discovered resident whose handshake succeeded or a discovered
    /// script tool; a missing or disabled one lands in the host as a failed
    /// placeholder, so the refusal survives a `/reload` that removed the
    /// plugin and the listings show what is wrong. Names no longer required
    /// lose their mark, which re-opens the gate for them.
    pub(crate) fn mark_required(
        &mut self,
        required: &[String],
        disabled: &[String],
    ) -> Result<(), String> {
        // a name that is no longer required must not keep gating: drop the
        // placeholders a previous check installed and clear every mark. A
        // placeholder from a panicked connect (pathless, unmarked) stays.
        self.exts
            .retain(|ext| ext.path.is_some() || !ext.required.load(Ordering::Relaxed));
        for ext in &self.exts {
            ext.required.store(false, Ordering::Relaxed);
        }
        for name in required {
            let disabled = disabled.iter().any(|d| d == name);
            if !disabled {
                if let Some(ext) = self.exts.iter().find(|ext| &ext.name == name) {
                    ext.required.store(true, Ordering::Relaxed);
                    continue;
                }
                if self
                    .script_tools
                    .iter()
                    .any(|spec| &spec.name == name || &spec.owner == name)
                {
                    continue;
                }
            }
            let reason = if disabled {
                format!(
                    "required plugin '{name}' is not ready: it is disabled by config \"extensions.disabled\""
                )
            } else {
                format!(
                    "required plugin '{name}' is not ready: it is not installed (listed in config \"extensions.required\")"
                )
            };
            let placeholder = failed(name, reason, Arc::clone(&self.context));
            placeholder.required.store(true, Ordering::Relaxed);
            self.exts.push(placeholder);
        }
        self.ensure_required()
    }

    /// Append one `ExtTool` per tool of every ready extension, plus one
    /// `ScriptTool` per manifest-carrying script. Names are flat across the
    /// whole registry (builtins included), so a collision — the obvious
    /// case is two extensions both shipping a `search` tool — would silently
    /// shadow one of them; instead the later tool is namespaced to
    /// `<stem>__<tool>`, which its own `call_tool` never sees (the wire name
    /// stays what the extension advertised).
    ///
    /// Discovery exposure mounts only the shared catalog tools. Direct
    /// exposure mounts static schemas even while the resident is dormant.
    pub fn mount_tools(&self, out: &mut Vec<Box<dyn Tool>>) {
        let mut taken: std::collections::HashSet<String> =
            out.iter().map(|t| t.name().to_string()).collect();
        for spec in &self.script_tools {
            // a lazy script keeps its schema out of the registry; the
            // catalog below is its only route
            if spec
                .manifest
                .as_ref()
                .and_then(|m| m.lazy.as_ref())
                .is_some()
            {
                continue;
            }
            let description = if spec.description.is_empty() {
                format!("Script tool {}", spec.name)
            } else {
                spec.description.clone()
            };
            let exposed = unique_tool_name(&spec.name, "script", &mut taken);
            out.push(Box::new(ScriptTool {
                spec: spec.clone(),
                description,
                exposed,
            }));
        }
        for ext in &self.exts {
            let tools = if let Some(decl) = &ext.lazy {
                if decl.uses_discovery() {
                    continue;
                }
                decl.tools
                    .iter()
                    .map(|tool| ToolMeta {
                        name: tool.name.clone(),
                        description: tool.description.clone(),
                        schema: tool.schema.clone(),
                        tier: tool.tier,
                        timeout: tool.timeout.map(Duration::from_secs),
                    })
                    .collect::<Vec<_>>()
            } else {
                let state = crate::core::sync::lock(&ext.state);
                let Ok(state) = &*state else { continue };
                state.tools.clone()
            };
            for meta in &tools {
                let description = if meta.description.is_empty() {
                    format!("Extension tool {} from {}", meta.name, ext.name)
                } else {
                    format!("{} (extension: {})", meta.description, ext.name)
                };
                let exposed = unique_tool_name(&meta.name, &ext.name, &mut taken);
                out.push(Box::new(ExtTool {
                    ext: Arc::clone(ext),
                    tool_name: meta.name.clone(),
                    exposed,
                    description,
                    schema: meta.schema.clone(),
                    tier: meta.tier,
                    timeout: meta.timeout,
                }));
            }
        }
        let catalog = lazy::catalog(&self.exts, &self.script_tools);
        if !catalog.is_empty() {
            let catalog = std::sync::Arc::new(catalog);
            let exposed = unique_tool_name("extension_search", "extensions", &mut taken);
            out.push(Box::new(lazy::LazySearchTool {
                catalog: std::sync::Arc::clone(&catalog),
                exposed,
                allowed: Mutex::new(None),
            }));
            let exposed = unique_tool_name("extension_call", "extensions", &mut taken);
            out.push(Box::new(lazy::LazyCallTool {
                catalog,
                exposed,
                allowed: Mutex::new(None),
            }));
        }
    }

    /// Does any ready extension subscribe to this event? Callers use it to
    /// skip building a large payload (a full tool result) when nobody will
    /// read it.
    pub fn subscribes(&self, name: &str) -> bool {
        self.exts.iter().any(|ext| {
            crate::core::sync::lock(&ext.state)
                .as_ref()
                .is_ok_and(|s| s.events.iter().any(|e| e == name))
        })
    }

    /// Collect bounded, durable request context. Unlike observational hooks,
    /// failure stops the request: missing coordination data must not look like
    /// an empty snapshot. The caller persists these blocks with the user input.
    pub fn before_request(&self, turn: usize) -> Result<Vec<String>, String> {
        let mut blocks = Vec::new();
        let mut total = 0;
        for ext in &self.exts {
            let Some(reply) = ext.fire("before_request", &json!({"turn": turn}))? else {
                continue;
            };
            if reply.is_null() {
                continue;
            }
            let object = reply.as_object().ok_or_else(|| {
                format!(
                    "extension '{}' before_request must return an object or null",
                    ext.name
                )
            })?;
            let Some(value) = object.get("context") else {
                continue;
            };
            let text = value.as_str().ok_or_else(|| {
                format!(
                    "extension '{}' before_request context must be a string",
                    ext.name
                )
            })?;
            if text.is_empty() {
                continue;
            }
            total += text.len();
            if text.len() > 16 * 1024 || total > 64 * 1024 {
                return Err(format!(
                    "extension '{}' before_request context exceeds the 16 KiB per-extension or 64 KiB total limit",
                    ext.name
                ));
            }
            blocks.push(format!("[Extension context: {}]\n{text}", ext.name));
        }
        Ok(blocks)
    }

    /// Fire `tool_result` and return a replacement for the model-visible
    /// result when an extension offers one (`{"content": ".."}`). The event
    /// carries the tool's full content, so merely subscribing is the opt-in
    /// to receive — and be trusted with — it; a reply without `content`
    /// observes only. Last rewrite wins, and the whole path is fail-open: a
    /// dead, slow, silent or malformed extension leaves the tool's own
    /// result exactly as produced. The caller re-caps the replacement.
    pub fn rewrite_tool_result(&self, params: &Value) -> Option<String> {
        let mut replacement: Option<String> = None;
        for ext in &self.exts {
            match ext.fire("tool_result", params) {
                Ok(Some(reply)) => {
                    if let Some(content) = reply.get("content").and_then(Value::as_str) {
                        replacement = Some(content.to_string());
                    }
                }
                Ok(None) => {}
                Err(e) => ext.note(e),
            }
        }
        replacement
    }

    /// Fire `compact` across every subscriber. An extension may replace the
    /// summary or return text that must survive beside the built-in summary.
    /// Both surfaces are generic: the host never knows which tool produced
    /// the preserved text. The path is fail-open on extension failures.
    pub fn compact_reply(&self, params: &Value) -> (Option<(String, Option<u32>)>, Vec<String>) {
        let mut replacement: Option<(String, Option<u32>)> = None;
        let mut preserved = Vec::new();
        for ext in &self.exts {
            match ext.fire("compact", params) {
                Ok(Some(reply)) => {
                    if reply.get("decision").and_then(Value::as_str) == Some("compact")
                        && let Some(summary) = reply.get("summary").and_then(Value::as_str)
                    {
                        replacement = Some((
                            summary.to_string(),
                            reply
                                .get("keep_recent_tokens")
                                .and_then(Value::as_u64)
                                .and_then(|n| u32::try_from(n).ok()),
                        ));
                    }
                    if let Some(items) = reply.get("preserved").and_then(Value::as_array) {
                        for item in items {
                            if let Some(content) = item.as_str().filter(|s| !s.trim().is_empty()) {
                                preserved.push(content.to_string());
                            } else if let Some(content) = item
                                .get("content")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                let label = item.get("label").and_then(Value::as_str);
                                preserved.push(match label {
                                    Some(label) if !label.is_empty() => {
                                        format!("[{label}]\n{content}")
                                    }
                                    _ => content.to_string(),
                                });
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => ext.note(e),
            }
        }
        (replacement, preserved)
    }

    /// Compatibility-shaped helper for callers that only need replacement.
    #[cfg(test)]
    pub fn replace_compaction(&self, params: &Value) -> Option<(String, Option<u32>)> {
        self.compact_reply(params).0
    }

    /// Fire an event on every extension subscribed to it. Replies are
    /// fire-and-forget: per the protocol only `tool_call`, `tool_result`,
    /// `compact` and `session_before_tree` replies are interpreted (here via
    /// [`Extensions::gate_tool_call`], in `rewrite_tool_result`,
    /// `compact_reply` and `before_tree`) — an extension answering any other
    /// event with a `decision` is out of contract and the reply is dropped,
    /// not acted on. Delivery never waits either: an observational event that
    /// blocked on a reply nobody reads would bill every silent subscriber the
    /// 5s event budget. Failures land in the extension's diagnostics tail.
    pub fn fire(&self, name: &str, params: &Value) {
        for ext in &self.exts {
            if let Err(e) = ext.emit(name, params) {
                ext.note(e);
            }
        }
    }

    /// A workspace rollback must complete before a `/tree` jump can move the
    /// conversation. Unlike observational events, report failures to the
    /// caller so the transcript cannot silently diverge from the workspace.
    pub fn before_tree(&self, params: &Value) -> Result<(), String> {
        for ext in &self.exts {
            ext.fire("session_before_tree", params)
                .map_err(|e| format!("workspace restore via '{}' failed: {e}", ext.name))?;
        }
        Ok(())
    }

    /// The `tool_call` gate across every subscriber. `Err` carries the deny
    /// reason (the call does not run; the model reads the reason as an error
    /// result). `Ok(verdict)` is [`GateVerdict`]: a gate extension's reply is
    /// authoritative — `deny` refuses, `ask` prompts with its reason and
    /// optional `pattern`, `allow` lets the other gates decide; a gate's
    /// timeout, crash or missing/malformed verdict is a deny (fail closed),
    /// never a pass. Plain subscribers keep the observational semantics: a
    /// deny wins, an ask is remembered, and the last argument rewrite rides
    /// along even when the call asks. No subscriber at all runs the call —
    /// the pass-everything default.
    pub fn gate_tool_call(&self, params: &Value) -> Result<GateVerdict, String> {
        self.refresh_inventory_context();
        // the session's declared hard dependencies come before any tool: a
        // `/reload` that broke or removed one must not be worked around by
        // calling tools of the plugins that still run. This is a deny in the
        // gate's own fail-closed shape, not a new kind of verdict.
        self.ensure_required()?;
        // gates are independent layers (the `approval` mode gate and the
        // `blacklist` pattern gate): they are consulted in order and the
        // verdicts merge — any deny wins, else any ask prompts, else the
        // call runs; a deny returns at once, so later gates do not hear that
        // call. Each gate is fail-closed on its own: its timeout, crash or
        // missing/malformed verdict denies, naming the gate. Only the
        // `decision` is validated; a wrongly typed `reason`/`pattern` is
        // absent, not malformed. A gate's ask is authoritative over any
        // plain subscriber's; between gates the first ask keeps the prompt
        // metadata. A `gate: true` extension that never subscribed to
        // `tool_call` stays inert for calls (it has no verdict to give).
        let mut gate_ask: Option<(String, Option<String>)> = None;
        let mut plain_ask: Option<(String, Option<String>)> = None;
        let mut args: Option<Value> = None;
        for ext in &self.exts {
            let (gate, hears_calls) = crate::core::sync::lock(&ext.state)
                .as_ref()
                .map(|s| (s.gate, s.events.iter().any(|e| e == "tool_call")))
                .unwrap_or((false, false));
            let gate = gate && hears_calls;
            let reply = match ext.fire("tool_call", params) {
                Ok(reply) => reply,
                Err(e) if gate => {
                    return Ok(GateVerdict::Deny(format!(
                        "approval gate '{}' unavailable: {e}",
                        ext.name
                    )));
                }
                Err(e) => {
                    ext.note(e);
                    continue;
                }
            };
            let Some(reply) = reply else {
                if gate {
                    return Ok(GateVerdict::Deny(format!(
                        "approval gate '{}' unavailable: no verdict",
                        ext.name
                    )));
                }
                continue;
            };
            let decision = reply.get("decision").and_then(Value::as_str);
            match decision {
                Some("deny") => {
                    let reason = reply
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("denied by extension");
                    return Ok(GateVerdict::Deny(reason.to_string()));
                }
                Some("ask") => {
                    let reason = reply
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("the approval gate asked")
                        .to_string();
                    let pattern = reply
                        .get("pattern")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    if let Some(rewritten) = reply.get("args") {
                        args = Some(rewritten.clone());
                    }
                    if gate {
                        if gate_ask.is_none() {
                            gate_ask = Some((reason, pattern));
                        }
                    } else {
                        plain_ask = Some((reason, pattern));
                    }
                }
                Some("allow") => {
                    if let Some(rewritten) = reply.get("args") {
                        args = Some(rewritten.clone());
                    }
                }
                Some(other) if gate => {
                    return Ok(GateVerdict::Deny(format!(
                        "approval gate '{}' unavailable: invalid verdict '{other}'",
                        ext.name
                    )));
                }
                Some(_) => {
                    if let Some(rewritten) = reply.get("args") {
                        args = Some(rewritten.clone());
                    }
                }
                None if gate => {
                    return Ok(GateVerdict::Deny(format!(
                        "approval gate '{}' unavailable: no verdict",
                        ext.name
                    )));
                }
                None => {
                    if let Some(rewritten) = reply.get("args") {
                        args = Some(rewritten.clone());
                    }
                }
            }
        }
        if let Some((reason, pattern)) = gate_ask.or(plain_ask) {
            return Ok(GateVerdict::Ask {
                reason,
                pattern,
                args,
            });
        }
        Ok(GateVerdict::Allow { args })
    }

    /// Whether any connected extension is an approval gate.
    pub fn has_gate(&self) -> bool {
        self.exts.iter().any(|ext| {
            crate::core::sync::lock(&ext.state)
                .as_ref()
                .is_ok_and(|s| s.gate)
        })
    }

    /// The extension that registered a slash command, if any.
    pub fn command_owner(&self, name: &str) -> Option<Arc<Ext>> {
        self.exts
            .iter()
            .find(|ext| {
                crate::core::sync::lock(&ext.state)
                    .as_ref()
                    .is_ok_and(|s| s.commands.iter().any(|c| c == name))
            })
            .cloned()
    }

    /// The system-prompt sections every ready extension contributes, in
    /// discovery order (a fresh prompt embeds them; a continuation keeps
    /// its stored prompt, sections included, verbatim).
    pub fn system_sections(&self) -> Vec<String> {
        self.exts
            .iter()
            .filter_map(|ext| ext.system_section())
            .collect()
    }

    /// Every skill the ready extensions advertise, for the banner, `/help`
    /// and completion. Registry order; name merging is the provider's
    /// business (the skills plugin shadows by name before advertising).
    pub fn skills(&self) -> Vec<SkillMeta> {
        self.exts.iter().flat_map(|ext| ext.skills()).collect()
    }

    pub fn skill_descriptors(&self) -> Vec<Value> {
        self.exts
            .iter()
            .flat_map(|ext| {
                ext.skills().into_iter().map(|skill| {
                    let mut row = skill.metadata;
                    row["name"] = json!(skill.name);
                    row["description"] = json!(skill.description);
                    row["model_invocation"] = json!(skill.model_invocation);
                    row["owner"] = json!(ext.name);
                    row
                })
            })
            .collect()
    }

    /// Every slash command any ready extension registered, for completion.
    pub fn command_names(&self) -> Vec<String> {
        self.exts
            .iter()
            .filter_map(|ext| {
                crate::core::sync::lock(&ext.state)
                    .as_ref()
                    .ok()
                    .map(|s| s.commands.clone())
            })
            .flatten()
            .collect()
    }

    /// Listing for `/tools`: (name, target, tools, commands, reason).
    pub fn rows(&self) -> Vec<(String, String, usize, usize, String)> {
        let paths: Vec<Option<PathBuf>> = self.exts.iter().map(|e| e.path.clone()).collect();
        let rows: Vec<_> = self
            .exts
            .iter()
            .map(|ext| {
                let name = match &ext.version {
                    Some(v) => format!("{}@{v}", ext.name),
                    None => ext.name.clone(),
                };
                if ext.is_dormant() {
                    let tools = ext.lazy.as_ref().map(|decl| decl.tools.len()).unwrap_or(0);
                    return (
                        format!("{name} (dormant)"),
                        ext.target.clone(),
                        tools,
                        0,
                        if ext.lazy.as_ref().is_some_and(|decl| decl.uses_discovery()) {
                            "starts on the first extension_call".to_string()
                        } else {
                            "starts on the first tool call (direct exposure)".to_string()
                        },
                    );
                }
                match &*crate::core::sync::lock(&ext.state) {
                    Ok(state) => (
                        name,
                        ext.target.clone(),
                        state.tools.len(),
                        state.commands.len(),
                        String::new(),
                    ),
                    Err(reason) => (name, ext.target.clone(), 0, 0, reason.clone()),
                }
            })
            .collect();
        // the same newest-first order the banner's plugin row shows, so the
        // two listings never disagree about who leads
        Self::newest_first(&paths)
            .into_iter()
            .map(|i| rows[i].clone())
            .collect()
    }
}

/// Claim a registry-wide tool name, namespacing with the owner when the
/// plain name is already taken (`search` → `websearch__search`); a rebuilt
/// registry is the only caller, so this needs no global state.
fn unique_tool_name(
    wanted: &str,
    owner: &str,
    taken: &mut std::collections::HashSet<String>,
) -> String {
    if taken.insert(wanted.to_string()) {
        return wanted.to_string();
    }
    let base = format!("{owner}__{wanted}");
    let mut candidate = base.clone();
    let mut n = 2;
    while !taken.insert(candidate.clone()) {
        candidate = format!("{base}{n}");
        n += 1;
    }
    candidate
}

/// Effective deadline for one event on one resident: a `model: true`
/// subscriber gets the longer compact budget so it can finish a host
/// `model_request` round before its compact reply is abandoned.
pub(super) fn event_timeout(spec: &events::EventSpec, model_allowed: bool) -> Duration {
    if model_allowed {
        spec.model_timeout.unwrap_or(spec.timeout)
    } else {
        spec.timeout
    }
}

/// The host-to-extension notice that a call was abandoned (ctrl+c): the
/// cancelled request's id, plus a fresh id so the frame keeps the protocol's
/// shape. No reply is expected, and an extension that ignores it simply
/// finishes into a reply nobody is waiting for.
fn interrupt_frame(cancelled: u64) -> String {
    proto::frame_line(
        &json!({"id": next_id(), "type": "interrupt", "v": proto::FRAME_VERSION, "cancelled": cancelled}),
    )
}

/// A per-extension tool-call budget, when the initialize reply asks for one:
/// `"tool_timeout": <seconds>`. Zero and non-numeric values are ignored, and
/// the long end is clamped so a wedged extension cannot park the turn past
/// an hour (ctrl+c still interrupts a running call at any point).
fn parse_tool_timeout(result: &Value) -> Option<Duration> {
    const MAX: u64 = 3600;
    let secs = result.get("tool_timeout")?.as_u64().filter(|s| *s > 0)?;
    Some(Duration::from_secs(secs.min(MAX)))
}

/// The display name of the placeholder a malformed `extensions.required`
/// installs. A plugin name on disk could spell it too, so the placeholder is
/// told apart by having no process path, never by this name alone; it is
/// dropped with the next readable config.
const REQUIRED_CONFIG_FAULT: &str = "<extensions.required>";

/// The one wording for a hard dependency that cannot run; the plugin name
/// leads, so startup, `/reload` and a refused tool call read as one rule.
fn required_not_ready(name: &str, reason: &str) -> String {
    format!("required plugin '{name}' is not ready: {reason}")
}

/// Names from config `extensions.required`: the user's declaration of the
/// plugins the session must not start or keep working without. Strict on
/// purpose — an entry this reader silently dropped would turn a mandatory
/// plugin back into an optional one, so a wrong shape (a non-object table, a
/// non-list value, a non-string or blank entry) is an error, never filtered.
fn required_from_root(root: &Value) -> Result<Vec<String>, String> {
    let Some(extensions) = root.get("extensions") else {
        return Ok(Vec::new());
    };
    if extensions.is_null() {
        return Ok(Vec::new());
    }
    let table = extensions
        .as_object()
        .ok_or("config \"extensions\" must be an object")?;
    let Some(required) = table.get("required") else {
        return Ok(Vec::new());
    };
    let list = required
        .as_array()
        .ok_or("config \"extensions.required\" must be a list of plugin names")?;
    let mut names: Vec<String> = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let name = entry.as_str().ok_or_else(|| {
            format!("config \"extensions.required[{index}]\" must be a plugin name string")
        })?;
        if name.trim().is_empty() {
            return Err(format!(
                "config \"extensions.required[{index}]\" is an empty plugin name"
            ));
        }
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

fn failed(name: &str, reason: String, context: Arc<Mutex<Value>>) -> Arc<Ext> {
    Arc::new(Ext {
        name: name.to_string(),
        target: String::new(),
        path: None,
        python: false,
        command: None,
        version: None,
        env: None,
        initialize_timeout: CONNECT_TIMEOUT,
        fingerprint: (0, 0, 0, 0),
        state: Mutex::new(Err(reason)),
        tail: Arc::new(Mutex::new(VecDeque::new())),
        conn: Mutex::new(None),
        respawn: Mutex::new(()),
        context,
        model_allowed: false,
        declared_providers: Vec::new(),
        model: empty_model_cell(),
        lazy: None,
        activated: AtomicBool::new(false),
        required: AtomicBool::new(false),
    })
}

/// Build the host-side `Ext` without starting it. [`connect_one`] applies
/// the startup policy; static tools remain available before activation.
fn build_ext(entry: &ResidentFile, context: Arc<Mutex<Value>>, model: &ModelCell) -> Arc<Ext> {
    let path = &entry.path;
    // keep the static lazy contract on the same one-hour timeout ceiling the
    // live handshake enforces, so runtime and verification compare one rule
    let lazy = entry
        .manifest
        .as_ref()
        .and_then(|m| m.lazy.clone())
        .map(|mut lazy| {
            for tool in &mut lazy.tools {
                tool.timeout = tool
                    .timeout
                    .filter(|secs| *secs > 0)
                    .map(|secs| secs.min(TOOL_TIMEOUT_MAX.as_secs()));
            }
            lazy
        });
    let state = if lazy.is_some() {
        "lazy: not started".to_string()
    } else {
        "connecting".to_string()
    };
    Arc::new(Ext {
        name: entry.name.clone(),
        target: path.display().to_string(),
        path: Some(path.to_path_buf()),
        python: entry.python,
        command: entry.manifest.as_ref().and_then(|m| m.command.clone()),
        version: entry.manifest.as_ref().and_then(|m| m.version.clone()),
        env: entry.manifest.as_ref().and_then(|m| m.env.clone()),
        initialize_timeout: entry
            .manifest
            .as_ref()
            .and_then(|m| m.initialize_timeout)
            .unwrap_or(CONNECT_TIMEOUT),
        model_allowed: entry.manifest.as_ref().is_some_and(|m| m.model),
        declared_providers: entry
            .manifest
            .as_ref()
            .map(|m| m.providers.clone())
            .unwrap_or_default(),
        model: Arc::clone(model),
        fingerprint: file_fingerprint_with(path, entry.sidecar.as_deref()),
        state: Mutex::new(Err(state)),
        tail: Arc::new(Mutex::new(VecDeque::new())),
        conn: Mutex::new(None),
        respawn: Mutex::new(()),
        context,
        lazy,
        activated: AtomicBool::new(false),
        required: AtomicBool::new(false),
    })
}

fn connect_one(entry: &ResidentFile, context: Arc<Mutex<Value>>, model: &ModelCell) -> Arc<Ext> {
    let ext = build_ext(entry, context, model);
    match &ext.lazy {
        None => ext.spawn_and_handshake(&entry.path),
        Some(decl) if decl.starts_eagerly() => {
            // Activation validates purity and the static schema before any
            // lifecycle surfaces can be used by the rest of the session.
            let _ = ext.ensure_lazy_started();
        }
        Some(_) => {}
    }
    ext
}

impl Ext {
    /// Spawn the process, install the connection, then run the initialize
    /// handshake. Any failure downgrades the state; the tool list is empty.
    fn spawn_and_handshake(&self, path: &Path) {
        self.activated.store(true, Ordering::Relaxed);
        let outcome = (|| -> Result<(), String> {
            let deadline = Instant::now() + self.initialize_timeout;
            let mut conn = self.spawn_conn(path)?;
            if Instant::now() >= deadline {
                conn.settle(Instant::now());
                return Err(self.timeout_error(self.initialize_timeout));
            }
            *crate::core::sync::lock(&self.conn) = Some(conn);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let result = self.request_live(
                &json!({
                    "id": next_id(),
                    "type": "initialize",
                    "v": proto::FRAME_VERSION,
                    "params": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "cwd": std::env::current_dir()
                            .unwrap_or_else(|_| Path::new(".").to_path_buf())
                            .display()
                            .to_string(),
                        "user_dir": crate::core::config::user_dir().display().to_string()
                    },
                }),
                remaining,
                None,
            )?;
            let result = result
                .get("result")
                .ok_or_else(|| "initialize reply carries no result".to_string())?;
            // the handshake is the second place a plugin declares its
            // protocol generation (the sidecar is the first); an explicit
            // unsupported one is refused here for eager, lazy-first-start
            // and crash-respawn alike
            proto::validate_initialize_protocol(result)?;
            let context_fields = parse_context_fields(result)?;
            let tools = parse_tools(result);
            let (commands, command_metadata) = parse_commands(result)?;
            let events = result
                .get("events")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let system_section = result
                .get("system")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            let skills = parse_skills(result);
            // a long-running tool (the subagent example) may ask for its
            // own call budget in the initialize reply; the config value
            // stays the default for extensions that do not
            let tool_timeout = parse_tool_timeout(result)
                .unwrap_or_else(crate::core::config::extension_tool_timeout);
            let gate = result.get("gate").and_then(Value::as_bool).unwrap_or(false);
            let providers = provider::parse_provider_meta(result, &self.declared_providers)?;
            *crate::core::sync::lock(&self.state) = Ok(ExtState {
                tools,
                commands,
                command_metadata,
                events,
                system_section,
                skills,
                context_fields,
                tool_timeout,
                gate,
                providers,
            });
            Ok(())
        })();
        if let Err(reason) = outcome {
            *crate::core::sync::lock(&self.conn) = None; // drop the child
            *crate::core::sync::lock(&self.state) = Err(reason);
        }
    }

    fn spawn_conn(&self, path: &Path) -> Result<Conn, String> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let mut command = match &self.command {
            // the sidecar's explicit command: program, fixed arguments, then
            // the entry path (see `explicit_launch`)
            Some(tokens) => explicit_launch(tokens, path)?,
            None if self.python => {
                let mut command = Command::new(if cfg!(windows) { "python" } else { "python3" });
                command.arg("-u").arg(path);
                command
            }
            None => Command::new(path),
        };
        // the sidecar's environment declaration, before anything else adds
        // its own variables (YAK_BIN below must survive the narrowing)
        apply_env_filter(&mut command, self.env.as_deref());
        // Children launched by an extension must use this harness build,
        // rather than an unrelated (possibly older) yak found on PATH.
        if std::env::var_os("YAK_BIN").is_none() {
            command.env(
                "YAK_BIN",
                std::env::current_exe()
                    .map_err(|e| format!("cannot resolve the running yak executable: {e}"))?,
            );
        }
        command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::platform::configure_extension_command(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot spawn {}: {e}", path.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "no stdin pipe".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "no stdout pipe".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "no stderr pipe".to_string())?;

        let outbound = proto::Outbound::new();
        let writer_outbound = outbound.clone();
        std::thread::spawn(move || writer_loop(stdin, writer_outbound));

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let dead = Arc::new(AtomicBool::new(false));
        let oversized = Arc::new(AtomicBool::new(false));
        let progress: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let lanes: Arc<Mutex<VecDeque<(String, String)>>> = Arc::new(Mutex::new(VecDeque::new()));
        let child = Arc::new(Mutex::new(child));
        let cancels = ModelCancels::default();

        let reader_pending = Arc::clone(&pending);
        let reader_dead = Arc::clone(&dead);
        let reader_oversized = Arc::clone(&oversized);
        let reader_tail = Arc::clone(&self.tail);
        let reader_lanes = Arc::clone(&lanes);
        let reader_model = Arc::clone(&self.model);
        let reader_allowed = self.model_allowed;
        let reader_writer = outbound.clone();
        let reader_child = Arc::clone(&child);
        let reader_cancels = cancels.clone();
        let reader_owner = self.name.clone();
        std::thread::spawn(move || {
            reader_loop(
                stdout,
                &reader_owner,
                &reader_pending,
                &reader_dead,
                &reader_oversized,
                &reader_tail,
                &reader_lanes,
                &reader_model,
                reader_allowed,
                &reader_writer,
                &reader_child,
                &reader_cancels,
            )
        });

        let stderr_tail = Arc::clone(&self.tail);
        let stderr_progress = Arc::clone(&progress);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            for line in lossy_lines(&mut reader, &mut buf) {
                {
                    let mut p = crate::core::sync::lock(&stderr_progress);
                    if p.len() >= PROGRESS_LINES {
                        p.pop_front();
                    }
                    p.push_back(line.clone());
                }
                let mut t = crate::core::sync::lock(&stderr_tail);
                if t.len() >= TAIL_LINES {
                    t.pop_front();
                }
                t.push_back(line);
            }
        });

        Ok(Conn {
            child,
            writer: outbound,
            pending,
            dead,
            progress,
            lanes,
            cancels,
            settled: false,
        })
    }
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Optional initialize `context_fields` projection: a list of top-level
/// session-context field names this plugin subscribes to. Absent keeps the
/// full legacy snapshot; an empty list omits the field entirely. Wrong shapes
/// fail the handshake loudly instead of silently widening or emptying it.
fn parse_context_fields(result: &Value) -> Result<Option<Vec<String>>, String> {
    let Some(value) = result.get("context_fields") else {
        return Ok(None);
    };
    let list = value.as_array().ok_or_else(|| {
        "initialize reply \"context_fields\" must be a list of context field names".to_string()
    })?;
    let mut fields: Vec<String> = Vec::with_capacity(list.len());
    for (index, item) in list.iter().enumerate() {
        let field = item.as_str().ok_or_else(|| {
            format!("initialize reply \"context_fields[{index}]\" must be a string")
        })?;
        if field.trim().is_empty() {
            return Err(format!(
                "initialize reply \"context_fields[{index}]\" must not be empty"
            ));
        }
        if field.trim() != field {
            return Err(format!(
                "initialize reply \"context_fields[{index}]\" must not have surrounding whitespace"
            ));
        }
        if !fields.iter().any(|seen| seen == field) {
            fields.push(field.to_string());
        }
    }
    Ok(Some(fields))
}

type CommandDeclarations = (Vec<String>, std::collections::HashMap<String, Value>);

fn parse_commands(result: &Value) -> Result<CommandDeclarations, String> {
    let Some(declarations) = result.get("commands") else {
        return Ok((Vec::new(), std::collections::HashMap::new()));
    };
    let declarations = declarations
        .as_array()
        .ok_or("initialize commands must be an array")?;
    let mut names = Vec::new();
    let mut metadata = std::collections::HashMap::new();
    for declaration in declarations {
        let name = declaration
            .as_str()
            .or_else(|| declaration.get("name").and_then(Value::as_str))
            .ok_or("a command needs a name string")?;
        if name.is_empty()
            || name.starts_with('/')
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("invalid command name '{name}'"));
        }
        if metadata.contains_key(name) {
            return Err(format!("duplicate command '{name}'"));
        }
        let mut row = json!({"name": name});
        if declaration.is_object() {
            for key in ["description", "usage"] {
                if let Some(value) = declaration.get(key) {
                    if !value.is_string() {
                        return Err(format!("command '{name}' {key} must be a string"));
                    }
                    row[key] = value.clone();
                }
            }
            if let Some(schema) = declaration.get("args_schema") {
                if !schema.is_object() || schema["type"] != "string" {
                    return Err(format!(
                        "command '{name}' args_schema must describe the raw argument string"
                    ));
                }
                row["args_schema"] = schema.clone();
            }
        }
        names.push(name.to_string());
        metadata.insert(name.to_string(), row);
    }
    Ok((names, metadata))
}

/// The `skills` array of an initialize reply: `{name, description,
/// model_invocation?}` objects, an absent `model_invocation` reading true
/// (the skill is listed to the model). Entries without a name are dropped.
fn parse_skills(result: &Value) -> Vec<SkillMeta> {
    result
        .get("skills")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| {
                    let name = s.get("name")?.as_str()?;
                    let mut metadata = serde_json::Map::new();
                    for key in ["path", "scope", "source"] {
                        if let Some(value) = s.get(key).filter(|value| value.is_string()) {
                            metadata.insert(key.to_string(), value.clone());
                        }
                    }
                    Some(SkillMeta {
                        metadata: Value::Object(metadata),
                        name: name.to_string(),
                        description: s
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        model_invocation: s
                            .get("model_invocation")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_tools(result: &Value) -> Vec<ToolMeta> {
    result
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| {
                    let name = t.get("name").and_then(Value::as_str)?;
                    Some(ToolMeta {
                        name: name.to_string(),
                        description: t
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        schema: t
                            .get("parameters")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                        tier: t
                            .get("tier")
                            .and_then(Value::as_str)
                            .and_then(Tier::parse)
                            .unwrap_or(Tier::Exec),
                        // an unreadable value is ignored: the timeout is a
                        // comfort knob, never a correctness one
                        timeout: t
                            .get("timeout_secs")
                            .and_then(Value::as_u64)
                            .filter(|secs| *secs > 0)
                            .map(|secs| Duration::from_secs(secs).min(TOOL_TIMEOUT_MAX)),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One extension tool mounted into the registry. The extension declares its
/// tier (`initialize`, or `# tier:` in a script manifest); an absent or
/// unknown value stays `exec`, and per-tool policies still win.
struct ExtTool {
    ext: Arc<Ext>,
    /// the name the extension knows over the wire
    tool_name: String,
    /// registry name; differs from `tool_name` only on a collision
    exposed: String,
    description: String,
    schema: Value,
    tier: Tier,
    /// per-tool timeout (`timeout_secs`); `None` follows the extension's own
    timeout: Option<Duration>,
}

impl Tool for ExtTool {
    fn name(&self) -> &str {
        &self.exposed
    }
    fn extension_identity(&self) -> Option<(&str, &str)> {
        Some((&self.ext.name, &self.tool_name))
    }
    fn tier(&self) -> Tier {
        self.tier
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    fn preview(&self, args: &Value) -> String {
        super::tools::args_preview(&self.tool_name, args)
    }
    fn execute(
        &self,
        args: &Value,
        cwd: &Path,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        // direct calls (tests) carry no call id: the frame then omits
        // `tool_call_id` rather than inventing one. The agent loop routes
        // through execute_call, which has the real id.
        self.run(args, None, cwd, log)
    }
    fn execute_call(
        &self,
        call: &crate::providers::ToolCall,
        cwd: &Path,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        self.run(&call.arguments, Some(call.id.as_str()), cwd, log)
    }
}

impl ExtTool {
    fn run(
        &self,
        args: &Value,
        call_id: Option<&str>,
        _cwd: &Path,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        match self
            .ext
            .call_tool(&self.tool_name, args, call_id, self.timeout, log)
        {
            Ok(reply) => {
                ToolOutput::ok(super::tools::extension_output(&reply.text, &self.tool_name))
                    .with_attachments(reply.attachments)
            }
            Err(e) => ToolOutput::err(e),
        }
    }
}

mod events;
#[allow(dead_code)] // the RPC transport consumes the broker API
mod interaction;
mod inventory;
mod lazy;
mod manifest;
mod proto;
mod provider;
mod roots;
mod script;

pub use interaction::InteractionBroker;
use manifest::{Discovered, LazyDecl, apply_env_filter, explicit_launch, file_fingerprint_with};
pub use manifest::{ExecToolSpec, ResidentFile, discover};
pub use roots::discover_dirs;

#[cfg(test)]
mod event_tests;
#[cfg(test)]
mod inventory_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod protocol_tests;
#[cfg(test)]
mod provider_tests;
#[cfg(test)]
mod required_tests;
#[cfg(test)]
pub(crate) mod tests;
