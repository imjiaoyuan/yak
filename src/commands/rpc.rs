//! `yak --rpc` — a long-lived headless session driven over JSONL on
//! stdin/stdout: the surface a phone bridge, an editor plugin or another
//! agent supervises this process through. Where `--json` is one task and a
//! one-way event stream, rpc mode is a bidirectional protocol:
//!
//! ```text
//! → {"id":"1","type":"prompt","message":"fix the test"}    one command per line
//! ← {"id":"1","type":"response","command":"prompt","success":true,"data":{...}}
//! ← {"type":"text","text":"..."}                            events, same shapes as --json
//! ← {"type":"approval_request","id":"a1",...}              an ask answered by
//! → {"id":"2","type":"approval_response","request":"a1","answer":"allow"}
//! ```
//!
//! Commands: `prompt` (with attachments), `steer` (a message the run picks
//! up between its current tool round and the next model request),
//! `follow_up` (queued for after the run settles), `clear_queue`, `abort`,
//! `get_state`, `set_model`, `list_models`, `compact`, `new_session`,
//! `switch_session`, `fork`, `name`, `list_sessions`, `get_session`,
//! `get_messages`, `get_tree`, `get_last_assistant_text`,
//! `interrupt` (ctrl-c), `approval_response` and `exit`. Every command may
//! carry a string `id`; its response repeats it, so a client can correlate
//! under concurrency. Events carry a monotonically increasing `seq` and
//! `created` timestamp; task events also carry `thread` and `turn` (the
//! preallocated persisted round id), and tool/approval events carry the
//! model's `call_id`. Events have no request id — they describe session
//! activity, not command results.
//!
//! stdout is protocol records only (diagnostics to stderr, like `--json`);
//! stdin is commands until EOF, which ends the process cleanly.

use std::io::{BufRead, Write};

use crate::agent::session::Session;
use crate::core::args::{OptSpec, ParsedArgs, render_help};
use crate::core::events::Journal;
use crate::providers::Attachment;
use crate::{flag_spec, multi_spec, value_spec};

const SPECS: &[OptSpec] = &[
    flag_spec!(
        "rpc",
        None,
        "Run as a long-lived JSONL control process (commands on stdin, events on stdout)"
    ),
    value_spec!("model", Some('m'), "Model to use", "MODEL"),
    multi_spec!(
        "option",
        Some('o'),
        "key/value options for the model",
        "KEY=VALUE"
    ),
    value_spec!(
        "system-prompt",
        Some('s'),
        "Replace the built-in system prompt",
        "TEXT"
    ),
    value_spec!(
        "append-system-prompt",
        None,
        "Append to the system prompt",
        "TEXT"
    ),
    value_spec!(
        "tools",
        None,
        "Tool subset: names or * patterns replace the default set; +name/-name entries add or remove",
        "NAMES"
    ),
    value_spec!(
        "thinking",
        None,
        "Reasoning effort: off, minimal, low, medium, high or xhigh",
        "LEVEL"
    ),
    value_spec!(
        "max-request-bytes",
        None,
        "Largest request body to send, in bytes (32MB by default)",
        "N"
    ),
    value_spec!(
        "max-rounds",
        None,
        "Stop the run after this many model rounds (500 by default)",
        "N"
    ),
    value_spec!(
        "approval",
        None,
        "Unattended approval answer: allow (installed gates still decide)",
        "MODE"
    ),
    flag_spec!(
        "no-session",
        None,
        "Don't log the conversation to the thread store"
    ),
    flag_spec!("continue", Some('c'), "Continue the most recent session"),
    value_spec!(
        "session",
        Some('S'),
        "Continue the session with the given ID",
        "ID"
    ),
    value_spec!("cid", None, "(alias of --session)", "ID"),
    value_spec!("sess", None, "(alias of --session)", "ID"),
    flag_spec!(
        "fork",
        None,
        "Continue a session on a new branch (original untouched; combine with --session)"
    ),
    multi_spec!(
        "attachment",
        Some('a'),
        "Attachment path or URL or -",
        "ATTACHMENT"
    ),
    flag_spec!("no-stream", None, "Do not stream output"),
    value_spec!("key", None, "API key to use", "KEY"),
    flag_spec!("help", Some('h'), "Show this message and exit"),
];

fn help() -> String {
    render_help(
        "yak --rpc",
        "Long-lived JSONL control mode: commands on stdin, events and responses on stdout",
        SPECS,
        &[],
    )
}

pub fn run(argv: &[String]) -> i32 {
    // `--rpc` may sit anywhere in argv (main routes on it); the spec above
    // accepts it so parsing never rejects what dispatched us here
    let argv: Vec<String> = argv
        .iter()
        .filter(|a| *a != "--rpc" && *a != "agent")
        .cloned()
        .collect();
    let (args, code) = crate::core::args::parse_with_help(&argv, SPECS, help);
    let Some(args) = args else { return code };
    match rpc(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// One record on stdout, flushed: a supervising client reads live.
fn emit(value: &serde_json::Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

/// Emit one event record: stamp it, persist it to the per-thread journal
/// when a thread identity is known (buffering a fresh session's first-round
/// events until its thread id arrives), then write it to stdout.
fn emit_event(events: &std::sync::Arc<std::sync::Mutex<RpcEvents>>, event: &serde_json::Value) {
    let mut events = crate::core::sync::lock(events);
    let stamped = events.emit(event);
    emit(&stamped);
}

/// A command's response envelope.
fn respond(id: Option<&str>, command: &str, data: serde_json::Value) {
    emit(&serde_json::json!({
        "id": id,
        "type": "response",
        "command": command,
        "success": true,
        "data": data,
    }));
}

fn respond_err(id: Option<&str>, command: &str, message: &str) {
    respond_err_code(
        id,
        command,
        if command == "parse" {
            "invalid_argument"
        } else {
            "operation_failed"
        },
        message,
    );
}

fn respond_err_code(id: Option<&str>, command: &str, code: &str, message: &str) {
    emit(&serde_json::json!({
        "id": id,
        "type": "response",
        "command": command,
        "success": false,
        "error": message,
        "error_code": code,
        "retryable": code == "busy",
    }));
}

/// An approval ask on the wire, answered by an `approval_response` command.
fn approval_json(request_id: &str, req: &crate::agent::ApprovalRequest) -> serde_json::Value {
    let mut v = serde_json::json!({
        "type": "approval_request",
        "id": request_id,
        "call_id": req.call_id,
        "tier": req.tier,
        "tool": req.tool,
        "preview": req.preview,
        "reason": req.reason,
    });
    if let Some(pattern) = req.pattern {
        v["pattern"] = serde_json::json!(pattern);
    }
    if let Some(diff) = req.diff {
        v["diff"] = serde_json::json!(diff);
    }
    v
}

/// The shared runtime state one rpc process holds: the session, the queued
/// messages, and the pending approval (an ask blocks its run's thread until
/// answered or the process dies).
struct Rpc {
    session: Session,
    /// steer/follow_up/prompt texts with their attachments, in arrival
    /// order; each entry runs as one task when the previous settles
    queue: Vec<QueuedMessage>,
    /// commands that arrived mid-run and can wait for the idle loop
    deferred: Vec<Command>,
    /// monotonic event sequence and per-thread journal, shared with run
    /// callbacks so every event wire line is stamped and persisted once
    events: std::sync::Arc<std::sync::Mutex<RpcEvents>>,
    /// accepted prompt/steer/follow_up message ids for retry idempotency,
    /// shared with the mid-run command drain
    seen_messages: std::sync::Arc<std::sync::Mutex<SeenMap>>,
    interactions: std::sync::Arc<crate::agent::ext::InteractionBroker>,
    idle_snapshot: std::sync::Arc<std::sync::Mutex<serde_json::Value>>,
    resources_revision: u64,
    operation: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    queries: std::sync::mpsc::SyncSender<queries::Work>,
    interaction_context:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>>,
}

/// The RPC process's event stamper and per-thread journal. Events seen before
/// a fresh thread's id exists are buffered and flushed into that thread's
/// journal as soon as its first `session` event names it.
struct RpcEvents {
    process_id: String,
    seq: std::cell::Cell<u64>,
    journal: Option<Journal>,
    /// one cached append handle for the active thread's journal
    writer: Option<(String, crate::core::events::JournalWriter)>,
    active_thread: Option<String>,
    pending: Vec<serde_json::Value>,
    buffer_unthreaded: bool,
}

impl RpcEvents {
    fn new(buffer_unthreaded: bool) -> Self {
        let journal = if buffer_unthreaded {
            match Journal::open() {
                Ok(journal) => Some(journal),
                Err(e) => {
                    eprintln!("Warning: event journal disabled: {e}");
                    None
                }
            }
        } else {
            None
        };
        RpcEvents {
            process_id: crate::core::db::ulid(),
            seq: std::cell::Cell::new(0),
            journal,
            writer: None,
            active_thread: None,
            pending: Vec::new(),
            buffer_unthreaded,
        }
    }

    fn emit(&mut self, event: &serde_json::Value) -> serde_json::Value {
        let mut stamped = event.clone();
        let next = self.seq.get().saturating_add(1);
        self.seq.set(next);
        stamped["seq"] = serde_json::json!(next);
        stamped["process_id"] = serde_json::json!(self.process_id);
        stamped["created"] = serde_json::json!(crate::core::db::now_ms());
        self.record(&stamped);
        stamped
    }

    fn append(&mut self, thread: &str, event: &serde_json::Value) {
        if !matches!(&self.writer, Some((id, _)) if id == thread) {
            let opened = self.journal.as_ref().map(|journal| journal.writer(thread));
            match opened {
                None => self.writer = None,
                Some(Ok(writer)) => self.writer = Some((thread.to_string(), writer)),
                Some(Err(e)) => {
                    eprintln!("Warning: event journal disabled: {e}");
                    self.journal = None;
                    self.writer = None;
                    return;
                }
            }
        }
        let error = self
            .writer
            .as_mut()
            .and_then(|(_, writer)| writer.append(event).err());
        if let Some(e) = error {
            eprintln!("Warning: event journal disabled: {e}");
            self.journal = None;
            self.writer = None;
        }
    }

    fn flush_pending(&mut self, thread: &str) {
        let pending = std::mem::take(&mut self.pending);
        for event in pending {
            self.append(thread, &event);
        }
    }

    fn record(&mut self, event: &serde_json::Value) {
        let kind = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let explicit = event.get("thread");
        let explicit_thread = match explicit {
            Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        };
        if kind == "session" {
            match explicit_thread {
                Some(thread) => {
                    self.active_thread = Some(thread.clone());
                    self.flush_pending(&thread);
                    self.append(&thread, event);
                }
                None => {
                    self.active_thread = None;
                    self.pending.clear();
                    if self.journal.is_some() && self.buffer_unthreaded {
                        self.pending.push(event.clone());
                    }
                }
            }
            return;
        }
        let dest = match explicit {
            Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(serde_json::Value::Null) => None,
            _ => self.active_thread.clone(),
        };
        if let Some(thread) = dest {
            self.active_thread = Some(thread.clone());
            self.flush_pending(&thread);
            self.append(&thread, event);
        } else if self.journal.is_some() && self.buffer_unthreaded {
            self.pending.push(event.clone());
        }
    }
}

/// One accepted message under a client-supplied `message_id`: its kind,
/// content fingerprint and original acknowledgement.
#[derive(Clone)]
struct SeenMessage {
    kind: String,
    fingerprint: String,
    data: serde_json::Value,
}

type SeenMap = std::collections::HashMap<String, SeenMessage>;

struct QueuedMessage {
    text: String,
    attachments: Vec<Attachment>,
    system: Option<String>,
}

impl Rpc {
    fn resources_changed(&mut self, reason: &str, resources: &[&str]) {
        self.resources_revision = self.resources_revision.saturating_add(1);
        emit_event(
            &self.events,
            &serde_json::json!({
                "type": "resources_changed",
                "thread": self.session.conversation_id,
                "revision": self.resources_revision,
                "reason": reason,
                "resources": resources,
            }),
        );
        *crate::core::sync::lock(&self.idle_snapshot) = self.state();
    }

    fn session_changed(&mut self, reason: &str) {
        emit_event(
            &self.events,
            &serde_json::json!({
                "type": "session", "protocol": RPC_PROTOCOL,
                "thread": self.session.conversation_id,
                "cwd": self.session.cwd.display().to_string(),
            }),
        );
        self.resources_changed(
            reason,
            &[
                "session", "models", "tools", "commands", "skills", "plugins",
            ],
        );
    }

    /// `get_state`'s data: everything a supervisor pins its UI to.
    fn state(&self) -> serde_json::Value {
        let context = self.session.context_stats();
        let events = crate::core::sync::lock(&self.events);
        serde_json::json!({
            "running": false,
            "busy": false,
            "operation": null,
            "task_id": null,
            "pending_approval": null,
            "pending_interactions": self.interactions.pending(),
            "resources_revision": self.resources_revision,
            "process_id": events.process_id,
            "event_seq": events.seq.get(),
            "journal_available": events.journal.is_some(),
            "snapshot": "idle",
            "model": self.session.model.as_ref().map(|m| m.qualified_id()),
            "thinking": self.session.thinking,
            "cwd": self.session.cwd.display().to_string(),
            "thread": self.session.conversation_id,
            "name": crate::agent::names::thread_name(self.session.conversation_id.as_deref()),
            "messages": self.session.seed.len(),
            "context_tokens": context.tokens,
            "context": context,
            "queued": self.queue.len(),
            "usage": {
                "input": self.session.usage.input,
                "output": self.session.usage.output,
                "cached": self.session.usage.cached,
                "cached_write": self.session.usage.cached_write,
            },
            "tools": self.session.tools.iter().map(|t| t.name().to_string()).collect::<Vec<_>>(),
        })
    }
}

fn apply_command_outcome(
    rpc: &mut Rpc,
    outcome: crate::agent::session::CommandOutcome,
) -> Result<serde_json::Value, String> {
    use crate::agent::session::CommandOutcome;
    match outcome {
        CommandOutcome::Text(text) => Ok(serde_json::json!({"kind": "text", "text": text})),
        CommandOutcome::Task { prompt, system } => {
            rpc.queue.push(QueuedMessage {
                text: prompt,
                attachments: Vec::new(),
                system,
            });
            Ok(serde_json::json!({"kind": "task", "disposition": "queued"}))
        }
        CommandOutcome::Compact { focus } => {
            rpc.session.compact_manual(focus.as_deref())?;
            Ok(serde_json::json!({"kind": "action", "action": "compact", "done": true}))
        }
        CommandOutcome::Thinking { level } => {
            let level = level.ok_or("this command requires a thinking picker; supply an explicit level in its arguments")?;
            crate::core::config::try_set_default_thinking(level.as_deref())
                .map_err(|error| format!("cannot save thinking level: {error}"))?;
            rpc.session.thinking = level;
            rpc.session.refresh_extension_context();
            rpc.resources_changed("thinking", &["models"]);
            Ok(
                serde_json::json!({"kind": "action", "action": "thinking", "thinking": rpc.session.thinking}),
            )
        }
    }
}

/// One command off the wire, parsed: what a client asked for.
#[derive(Debug)]
enum Command {
    Initialize {
        id: Option<String>,
        interaction_methods: Vec<String>,
    },
    InteractionResponse {
        id: Option<String>,
        request: String,
        value: Option<serde_json::Value>,
        cancelled: bool,
    },
    Prompt {
        id: Option<String>,
        message_id: Option<String>,
        text: String,
        attachments: Vec<Attachment>,
    },
    Steer {
        task_id: Option<String>,
        id: Option<String>,
        message_id: Option<String>,
        text: String,
        attachments: Vec<Attachment>,
    },
    FollowUp {
        id: Option<String>,
        message_id: Option<String>,
        text: String,
        attachments: Vec<Attachment>,
    },
    ClearQueue {
        id: Option<String>,
    },
    Abort {
        id: Option<String>,
    },
    Interrupt {
        id: Option<String>,
    },
    GetState {
        id: Option<String>,
    },
    GetCapabilities {
        id: Option<String>,
    },
    GetSchema {
        id: Option<String>,
    },
    GetCommands {
        id: Option<String>,
    },
    GetSkills {
        id: Option<String>,
    },
    GetPlugins {
        id: Option<String>,
    },
    RunExtension {
        id: Option<String>,
        name: String,
        args: String,
    },
    Reload {
        id: Option<String>,
    },
    SetModel {
        id: Option<String>,
        model: String,
    },
    ListModels {
        id: Option<String>,
    },
    Compact {
        id: Option<String>,
        focus: Option<String>,
    },
    NewSession {
        id: Option<String>,
    },
    SwitchSession {
        id: Option<String>,
        thread: String,
    },
    Fork {
        id: Option<String>,
    },
    Name {
        id: Option<String>,
        name: Option<String>,
    },
    GetTree {
        id: Option<String>,
    },
    ListSessions {
        id: Option<String>,
        limit: usize,
        ascending: bool,
        cwd: Option<String>,
        search: Option<String>,
    },
    GetSession {
        id: Option<String>,
        thread: Option<String>,
    },
    GetMessages {
        id: Option<String>,
        thread: Option<String>,
        limit: Option<usize>,
        before: Option<String>,
    },
    GetEvents {
        id: Option<String>,
        thread: Option<String>,
        after: usize,
        limit: usize,
    },
    GetAttachment {
        id: Option<String>,
        thread: Option<String>,
        message: String,
        index: usize,
    },
    /// pi-parity: the last persisted assistant text, so a supervisor that
    /// attached late (or dropped a delta) can still read the answer
    GetLastAssistantText {
        id: Option<String>,
    },
    ApprovalResponse {
        id: Option<String>,
        request: String,
        answer: String,
    },
    Quit,
}

fn optional_string(v: &serde_json::Value, key: &str) -> Result<Option<String>, String> {
    match v.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{key}` must be a non-empty string")),
    }
}

fn positive_usize(v: &serde_json::Value, key: &str) -> Result<Option<usize>, String> {
    match v.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(raw) => raw
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| Some(n as usize))
            .ok_or_else(|| format!("`{key}` must be a positive integer")),
    }
}

/// An inline data: upload has no path of its own; spool it to the private
/// user tmp so the persisted thread can rehydrate it and get_attachment can
/// serve it later. `root` is the user state directory.
fn spool_data_upload(
    loaded: &mut crate::core::attachments::Loaded,
    root: &std::path::Path,
) -> Result<(), String> {
    let dir = root.join("tmp");
    crate::core::fsx::create_private_dir_all(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(format!("data-{}.bin", crate::core::db::ulid()));
    crate::core::fsx::write_private(&path, &loaded.content)
        .map_err(|e| format!("cannot save data: attachment: {e}"))?;
    loaded.path = Some(path.display().to_string());
    Ok(())
}

fn nonnegative_usize(v: &serde_json::Value, key: &str) -> Result<Option<usize>, String> {
    match v.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(raw) => raw
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| format!("`{key}` must be a non-negative integer")),
    }
}

/// Parse one stdin line into a command; Err carries the message back to
/// the client as a failed `parse` response.
fn parse_command(line: &str) -> Result<Command, String> {
    let v: serde_json::Value =
        serde_json::from_str(line).map_err(|e| format!("cannot parse command: {e}"))?;
    let id = v.get("id").and_then(|i| i.as_str()).map(str::to_string);
    let kind = v
        .get("type")
        .and_then(|t| t.as_str())
        .ok_or("a command needs a \"type\" field")?
        .to_string();
    let text_of = |v: &serde_json::Value| -> String {
        v.get("message")
            .or_else(|| v.get("text"))
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string()
    };
    // attachments by local path or URL, loaded now (fail the command when a
    // source is unreadable — a silent drop would bill the model for nothing)
    let attachments_of = |v: &serde_json::Value| -> Result<Vec<Attachment>, String> {
        let Some(list) = v.get("attachments").and_then(|a| a.as_array()) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for item in list {
            let reference = item
                .as_str()
                .or_else(|| item.get("path").and_then(|p| p.as_str()))
                .or_else(|| item.get("url").and_then(|u| u.as_str()))
                .or_else(|| item.get("uri").and_then(|u| u.as_str()))
                .ok_or("an attachment entry must be a path, URL or uri string")?;
            let mut loaded = crate::core::attachments::load(reference, None)?;
            if reference.starts_with("data:") {
                spool_data_upload(&mut loaded, &crate::core::config::user_dir())?;
            }
            out.push(loaded.request());
        }
        Ok(out)
    };
    match kind.as_str() {
        "initialize" => {
            let methods = match v.get("interaction_methods") {
                None => Vec::new(),
                Some(serde_json::Value::Array(methods)) => methods
                    .iter()
                    .map(|method| {
                        method.as_str().map(str::to_string).ok_or_else(|| {
                            "initialize `interaction_methods` must contain strings".to_string()
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => return Err("initialize `interaction_methods` must be an array".into()),
            };
            Ok(Command::Initialize {
                id,
                interaction_methods: methods,
            })
        }
        "interaction_response" => {
            let request = optional_string(&v, "request")?
                .ok_or("interaction_response needs a \"request\" id")?;
            let cancelled = match v.get("cancelled") {
                None => false,
                Some(serde_json::Value::Bool(value)) => *value,
                Some(_) => return Err("interaction_response `cancelled` must be boolean".into()),
            };
            Ok(Command::InteractionResponse {
                id,
                request,
                value: v.get("value").cloned(),
                cancelled,
            })
        }
        "prompt" => Ok(Command::Prompt {
            id,
            message_id: optional_string(&v, "message_id")?,
            text: text_of(&v),
            attachments: attachments_of(&v)?,
        }),
        "steer" => Ok(Command::Steer {
            task_id: optional_string(&v, "task_id")?,
            id,
            message_id: optional_string(&v, "message_id")?,
            text: text_of(&v),
            attachments: attachments_of(&v)?,
        }),
        "follow_up" => Ok(Command::FollowUp {
            id,
            message_id: optional_string(&v, "message_id")?,
            text: text_of(&v),
            attachments: attachments_of(&v)?,
        }),
        "clear_queue" => Ok(Command::ClearQueue { id }),
        "abort" => Ok(Command::Abort { id }),
        "interrupt" => Ok(Command::Interrupt { id }),
        "get_state" => Ok(Command::GetState { id }),
        "get_capabilities" => Ok(Command::GetCapabilities { id }),
        "get_schema" => Ok(Command::GetSchema { id }),
        "get_commands" => Ok(Command::GetCommands { id }),
        "get_skills" => Ok(Command::GetSkills { id }),
        "get_plugins" => Ok(Command::GetPlugins { id }),
        "run_command" => {
            let name =
                optional_string(&v, "name")?.ok_or("run_command needs a nonempty \"name\"")?;
            let args = match v.get("args") {
                None => String::new(),
                Some(serde_json::Value::String(args)) => args.clone(),
                Some(_) => return Err("run_command `args` must be a string".into()),
            };
            Ok(Command::RunExtension { id, name, args })
        }
        "reload" => Ok(Command::Reload { id }),
        "set_model" => {
            let model = v
                .get("model")
                .and_then(|m| m.as_str())
                .ok_or("set_model needs a \"model\" string")?
                .to_string();
            Ok(Command::SetModel { id, model })
        }
        "list_models" => Ok(Command::ListModels { id }),
        "compact" => Ok(Command::Compact {
            id,
            focus: v
                .get("instructions")
                .or_else(|| v.get("focus"))
                .and_then(|f| f.as_str())
                .filter(|f| !f.trim().is_empty())
                .map(str::to_string),
        }),
        "new_session" => Ok(Command::NewSession { id }),
        "switch_session" => {
            let thread = v
                .get("thread")
                .or_else(|| v.get("session"))
                .and_then(|s| s.as_str())
                .ok_or("switch_session needs a \"thread\" id")?
                .to_string();
            Ok(Command::SwitchSession { id, thread })
        }
        "fork" => Ok(Command::Fork { id }),
        "name" => Ok(Command::Name {
            id,
            name: v.get("name").and_then(|n| n.as_str()).map(str::to_string),
        }),
        "get_tree" => Ok(Command::GetTree { id }),
        "list_sessions" => {
            let ascending = match v.get("order").and_then(|o| o.as_str()) {
                None | Some("desc") => false,
                Some("asc") => true,
                Some(other) => {
                    return Err(format!(
                        "list_sessions `order` must be \"asc\" or \"desc\" (got {other:?})"
                    ));
                }
            };
            Ok(Command::ListSessions {
                id,
                limit: positive_usize(&v, "limit")?.unwrap_or(50),
                ascending,
                cwd: optional_string(&v, "cwd")?.or(optional_string(&v, "directory")?),
                search: optional_string(&v, "search")?,
            })
        }
        "get_session" => Ok(Command::GetSession {
            id,
            thread: optional_string(&v, "thread")?.or(optional_string(&v, "session")?),
        }),
        "get_messages" => Ok(Command::GetMessages {
            id,
            thread: optional_string(&v, "thread")?.or(optional_string(&v, "session")?),
            limit: positive_usize(&v, "limit")?,
            before: optional_string(&v, "before")?,
        }),
        "get_events" => Ok(Command::GetEvents {
            id,
            thread: optional_string(&v, "thread")?.or(optional_string(&v, "session")?),
            after: nonnegative_usize(&v, "after")?.unwrap_or(0),
            limit: positive_usize(&v, "limit")?.unwrap_or(200),
        }),
        "get_attachment" => {
            let message = optional_string(&v, "message")?
                .ok_or("get_attachment needs a \"message\" id (from get_messages)")?;
            Ok(Command::GetAttachment {
                id,
                thread: optional_string(&v, "thread")?.or(optional_string(&v, "session")?),
                message,
                index: nonnegative_usize(&v, "index")?.unwrap_or(0),
            })
        }
        "get_last_assistant_text" => Ok(Command::GetLastAssistantText { id }),
        "approval_response" => Ok(Command::ApprovalResponse {
            id,
            request: v
                .get("request")
                .and_then(|r| r.as_str())
                .ok_or("approval_response needs the \"request\" id it answers")?
                .to_string(),
            answer: v
                .get("answer")
                .and_then(|a| a.as_str())
                .unwrap_or("deny")
                .to_string(),
        }),
        "exit" | "quit" => Ok(Command::Quit),
        other => Err(format!("unknown command type '{other}'")),
    }
}

/// The pending approval: its wire id and the reply slot. The run's approval
/// callback parks here until an answer arrives (or the run is aborted).
struct PendingApproval {
    wire_id: String,
    event: serde_json::Value,
    reply: std::sync::mpsc::Sender<crate::agent::ApprovalResponse>,
}

/// What the reader thread feeds: one parsed command per line. Err carries
/// the (salvaged) id and the parse error for a failed `parse` response.
type CmdItem = Result<Command, (Option<String>, String)>;
type CmdRx = std::sync::mpsc::Receiver<CmdItem>;

/// Set by the reader thread when stdin closes: the one way an abandoned
/// client's approval wait can end without an answer.
static STDIN_EOF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The wire protocol version, stamped on the up-front `session` event: a
/// client that sees a number it does not know can refuse early instead of
/// mis-parsing records later. Version 2 added event `seq`/`created` stamps,
/// `thread`/`turn` metadata, `call_id` on tool/approval records, unique
/// approval ids and the session/history/model query commands. Version 3
/// removed `export_html`: exporting is the `export` plugin's command, and a
/// client renders `get_messages`/`get_tree` itself when it is not installed.
/// Version 4 adds stable `task_id` metadata and the mid-task steering
/// lifecycle (`steer_unprocessed`, current-task prompt/steer acks).
const RPC_PROTOCOL: u32 = 4;

/// Stable feature tags for clients that negotiate behavior before issuing a
/// command. Additive names, never renumbered within a protocol version.
const RPC_FEATURES: &[&str] = &[
    "event-envelope",
    "event-turn-ids",
    "event-call-ids",
    "unique-approval-ids",
    "idempotent-messages",
    "mid-task-steering",
    "event-task-ids",
    "thread-writer-lock",
    "session-queries",
    "message-history",
    "model-catalog",
    "data-url-attachments",
    "event-journal",
    "attachment-content",
    "live-state",
    "event-process-id",
    "command-discovery",
    "skill-discovery",
    "extension-commands",
    "resource-reload",
    "plugin-interactions",
    "live-queries",
    "structured-errors",
    "interaction-lifecycle",
    "resource-metadata",
    "plugin-inventory",
    "protocol-schema",
];

const RPC_COMMANDS: &[&str] = &[
    "initialize",
    "interaction_response",
    "prompt",
    "steer",
    "follow_up",
    "clear_queue",
    "abort",
    "interrupt",
    "get_state",
    "get_capabilities",
    "get_schema",
    "get_commands",
    "get_skills",
    "get_plugins",
    "run_command",
    "reload",
    "set_model",
    "list_models",
    "compact",
    "new_session",
    "switch_session",
    "fork",
    "name",
    "list_sessions",
    "get_session",
    "get_messages",
    "get_events",
    "get_attachment",
    "get_tree",
    "get_last_assistant_text",
    "approval_response",
    "exit",
];

const RPC_EVENTS: &[&str] = &[
    "session",
    "resources_changed",
    "interaction_request",
    "interaction_closed",
    "text",
    "reasoning",
    "tool_start",
    "tool_log",
    "lane",
    "tool_receiving",
    "tool_end",
    "turn_end",
    "compacted",
    "compacting",
    "compact_stalled",
    "stream_recovered",
    "stream_continued",
    "tool_results_pruned",
    "approval_request",
    "steer_unprocessed",
    "result",
    "error",
];

const RPC_ERROR_CODES: &[&str] = &[
    "invalid_argument",
    "unsupported",
    "busy",
    "not_found",
    "failed_precondition",
    "operation_failed",
];

fn schema_json() -> serde_json::Value {
    serde_json::from_str(include_str!("rpc/schema.json")).expect("bundled RPC schema is valid JSON")
}

fn capabilities_json() -> serde_json::Value {
    serde_json::json!({
        "protocol": RPC_PROTOCOL,
        "features": RPC_FEATURES,
        "commands": RPC_COMMANDS,
        "events": RPC_EVENTS,
        "error_codes": RPC_ERROR_CODES,
    })
}

/// Content identity for an idempotent message: kind, text and every loaded
/// attachment field (metadata plus payload digest through the combined hash).
fn message_fingerprint(kind: &str, text: &str, attachments: &[Attachment]) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(kind.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(text.as_bytes());
    for a in attachments {
        bytes.push(0);
        bytes.extend_from_slice(a.mime_type.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(a.base64_data.as_bytes());
        for field in [&a.filename, &a.path, &a.url].into_iter().flatten() {
            bytes.push(0);
            bytes.extend_from_slice(field.as_bytes());
        }
    }
    crate::b64::encode(&crate::core::sha256::digest(&bytes))
}

/// Accept one prompt-like message under an optional client `message_id`.
/// Returns `(acknowledgement, fresh)`: a repeated id with identical content
/// replays the original acknowledgement and `fresh == false` (the caller
/// must not enqueue again); reusing an id for another kind/content fails
/// loudly instead of silently dropping the new message.
fn accept_message(
    seen: &mut SeenMap,
    kind: &str,
    message_id: Option<&str>,
    text: &str,
    attachments: &[Attachment],
    data: serde_json::Value,
) -> Result<(serde_json::Value, bool), String> {
    let Some(message_id) = message_id else {
        return Ok((data, true));
    };
    let fingerprint = message_fingerprint(kind, text, attachments);
    if let Some(prior) = seen.get(message_id) {
        if prior.kind != kind || prior.fingerprint != fingerprint {
            return Err(format!(
                "message_id '{message_id}' was already used for a different message"
            ));
        }
        return Ok((prior.data.clone(), false));
    }
    let mut data = data;
    data["message_id"] = serde_json::json!(message_id);
    seen.insert(
        message_id.to_string(),
        SeenMessage {
            kind: kind.to_string(),
            fingerprint,
            data: data.clone(),
        },
    );
    Ok((data, true))
}

mod queries;

type ActiveRun =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<std::sync::Mutex<LiveRun>>>>>;

fn spawn_stdin_reader(
    active: ActiveRun,
    interactions: std::sync::Arc<crate::agent::ext::InteractionBroker>,
    idle_snapshot: std::sync::Arc<std::sync::Mutex<serde_json::Value>>,
    operation: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    events: std::sync::Arc<std::sync::Mutex<RpcEvents>>,
    query_tx: std::sync::mpsc::SyncSender<queries::Work>,
) -> CmdRx {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        let mut buf = String::new();
        loop {
            buf.clear();
            match lock.read_line(&mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let line = buf.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let item = match parse_command(line) {
                        Ok(cmd) => Ok(cmd),
                        Err(msg) => {
                            let id = serde_json::from_str::<serde_json::Value>(line)
                                .ok()
                                .and_then(|v| {
                                    v.get("id").and_then(|i| i.as_str()).map(str::to_string)
                                });
                            Err((id, msg))
                        }
                    };
                    let item = match item {
                        Ok(Command::Initialize {
                            id,
                            interaction_methods,
                        }) => {
                            if interaction_methods.iter().any(|method| {
                                !["confirm", "select", "input"].contains(&method.as_str())
                            }) {
                                respond_err_code(
                                    id.as_deref(),
                                    "initialize",
                                    "unsupported",
                                    &format!(
                                        "unsupported interaction methods in {interaction_methods:?}; supported methods are confirm, select, input"
                                    ),
                                );
                                continue;
                            }
                            let pending =
                                !interactions.pending().as_array().is_none_or(Vec::is_empty);
                            match interactions.configure(&interaction_methods) {
                                Ok(()) => respond(
                                    id.as_deref(),
                                    "initialize",
                                    serde_json::json!({"protocol": RPC_PROTOCOL, "interaction_methods": interaction_methods}),
                                ),
                                Err(error) => respond_err_code(
                                    id.as_deref(),
                                    "initialize",
                                    if pending {
                                        "busy"
                                    } else {
                                        "failed_precondition"
                                    },
                                    &error,
                                ),
                            }
                            continue;
                        }
                        Ok(Command::InteractionResponse {
                            id,
                            request,
                            value,
                            cancelled,
                        }) => {
                            match interactions.respond(&request, value, cancelled) {
                                Ok(delivered) => respond(
                                    id.as_deref(),
                                    "interaction_response",
                                    serde_json::json!({"disposition": if delivered { "delivered" } else { "dropped" }}),
                                ),
                                Err(error) => respond_err_code(
                                    id.as_deref(),
                                    "interaction_response",
                                    "invalid_argument",
                                    &error,
                                ),
                            }
                            continue;
                        }
                        Ok(Command::GetCapabilities { id }) => {
                            respond(id.as_deref(), "get_capabilities", capabilities_json());
                            continue;
                        }
                        Ok(Command::GetSchema { id }) => {
                            respond(id.as_deref(), "get_schema", schema_json());
                            continue;
                        }
                        other => other,
                    };
                    if let Ok(command) = &item
                        && queries::is_query(command)
                    {
                        let state = {
                            let active = crate::core::sync::lock(&active);
                            match active.as_ref() {
                                Some(live) => crate::core::sync::lock(live).state.clone(),
                                None => crate::core::sync::lock(&idle_snapshot).clone(),
                            }
                        };
                        if let Ok(command) = item {
                            queries::submit(&query_tx, command, &state);
                        }
                        continue;
                    }
                    let active = crate::core::sync::lock(&active);
                    if let Some(live) = active.as_ref() {
                        // Accept and acknowledge steering even while the main
                        // thread is blocked on an HTTP response or tool.
                        handle_run_item(&mut crate::core::sync::lock(live), item);
                    } else if let Some(operation) = crate::core::sync::lock(&operation).clone() {
                        match item {
                            Ok(Command::GetState { id }) => {
                                let mut state = crate::core::sync::lock(&idle_snapshot).clone();
                                state["pending_interactions"] = interactions.pending();
                                state["busy"] = serde_json::json!(true);
                                state["operation"] = serde_json::json!(operation);
                                {
                                    let events = crate::core::sync::lock(&events);
                                    state["event_seq"] = serde_json::json!(events.seq.get());
                                    state["journal_available"] =
                                        serde_json::json!(events.journal.is_some());
                                }
                                respond(id.as_deref(), "get_state", state);
                            }
                            Ok(cmd @ (Command::Interrupt { .. } | Command::Abort { .. })) => {
                                let (id, name) = match cmd {
                                    Command::Interrupt { id } => (id, "interrupt"),
                                    Command::Abort { id } => (id, "abort"),
                                    _ => unreachable!(),
                                };
                                crate::core::http::request_interrupt();
                                interactions.cancel_all();
                                respond(
                                    id.as_deref(),
                                    name,
                                    serde_json::json!({"running": false, "busy": true, "operation": operation}),
                                );
                            }
                            other => {
                                if tx.send(other).is_err() {
                                    break;
                                }
                            }
                        }
                    } else if tx.send(item).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        // stdin closed (EOF or a read error): an approval waiting on the
        // wire must not park its run forever
        STDIN_EOF.store(true, std::sync::atomic::Ordering::SeqCst);
        interactions.close();
        // dropping tx closes the channel: the main loop reads the
        // disconnect as client EOF and winds down
    });
    rx
}

/// Deliver one approval answer: true when a live ask took it. The waiter
/// exists only while its ask is live, so a late or unknown id is a no-op
/// (the client may have raced the run's own end) — the ack says "dropped".
fn resolve_approval(pending: &mut Option<PendingApproval>, request: &str, answer: &str) -> bool {
    if pending.as_ref().is_some_and(|p| p.wire_id == request)
        && let Some(p) = pending.take()
    {
        let verdict = match answer {
            "allow" => crate::agent::ApprovalResponse::Allow,
            "allow_session" | "always" => crate::agent::ApprovalResponse::AllowSession,
            _ => crate::agent::ApprovalResponse::Deny,
        };
        let _ = p.reply.send(verdict);
        return true;
    }
    false
}

/// The rpc process: commands in, events and responses out, one session.
fn rpc(args: &ParsedArgs) -> Result<i32, String> {
    let session = super::session::open(args, super::session::Mode::Rpc)?.session;
    let buffer_events = session.store.is_some();
    let events = std::sync::Arc::new(std::sync::Mutex::new(RpcEvents::new(buffer_events)));
    let active: ActiveRun = std::sync::Arc::new(std::sync::Mutex::new(None));
    let interaction_active = active.clone();
    let interaction_events = events.clone();
    let interaction_context =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
            String,
            serde_json::Value,
        >::new()));
    let broker_context = interaction_context.clone();
    let interaction_state_context = broker_context.clone();
    let interactions = crate::agent::ext::InteractionBroker::new(move |mut event| {
        let request = event["request"]
            .as_str()
            .expect("broker request id")
            .to_string();
        if event["type"] == "interaction_request" {
            {
                let active = crate::core::sync::lock(&interaction_active);
                if let Some(live) = active.as_ref() {
                    let live = crate::core::sync::lock(live);
                    event["task_id"] = serde_json::json!(live.task_id);
                    event["thread"] = live.state["thread"].clone();
                } else {
                    event["thread"] = serde_json::json!(
                        crate::core::sync::lock(&interaction_events).active_thread
                    );
                }
            }
            crate::core::sync::lock(&interaction_state_context).insert(
                request,
                serde_json::json!({
                    "thread": event["thread"], "task_id": event["task_id"],
                }),
            );
        } else if let Some(context) =
            crate::core::sync::lock(&interaction_state_context).remove(&request)
        {
            event["thread"] = context["thread"].clone();
            if !context["task_id"].is_null() {
                event["task_id"] = context["task_id"].clone();
            }
        }
        emit_event(&interaction_events, &event);
    });
    session
        .extensions
        .set_interaction_broker(interactions.clone());
    let mut rpc = Rpc {
        session,
        queue: Vec::new(),
        deferred: Vec::new(),
        events,
        seen_messages: std::sync::Arc::new(std::sync::Mutex::new(SeenMap::new())),
        interactions,
        idle_snapshot: std::sync::Arc::new(std::sync::Mutex::new(serde_json::Value::Null)),
        resources_revision: 0,
        operation: std::sync::Arc::new(std::sync::Mutex::new(None)),
        queries: queries::spawn(),
        interaction_context: broker_context,
    };
    *crate::core::sync::lock(&rpc.idle_snapshot) = rpc.state();
    let rx = spawn_stdin_reader(
        active.clone(),
        rpc.interactions.clone(),
        rpc.idle_snapshot.clone(),
        rpc.operation.clone(),
        rpc.events.clone(),
        rpc.queries.clone(),
    );
    // the session event up front: the thread a client may address, and the
    // protocol stamp it pins its parser to (bumped when a record changes)
    emit_event(
        &rpc.events,
        &serde_json::json!({
            "type": "session",
            "protocol": RPC_PROTOCOL,
            "features": RPC_FEATURES,
            "thread": rpc.session.conversation_id,
            "cwd": rpc.session.cwd.display().to_string(),
        }),
    );
    // ctrl-c on the host console is a plain interrupt, not a death
    crate::term::install_sigint_handler();
    let mut exit_code = 0;
    loop {
        // a queued message runs as the next task once no run is in flight
        if rpc.queue.is_empty() {
            match rx.recv() {
                Ok(item) => {
                    if !handle_idle_item(&mut rpc, item, &mut exit_code) {
                        break;
                    }
                }
                Err(_) => break, // client closed stdin: clean exit
            }
        } else {
            let next = rpc.queue.remove(0);
            run_one_task(&mut rpc, &rx, &active, next);
            // commands that parked while the run was live now get answers
            let deferred = std::mem::take(&mut rpc.deferred);
            for item in deferred {
                if !handle_idle_item(&mut rpc, Ok(item), &mut exit_code) {
                    let result = finish_rpc(&rpc);
                    crate::term::restore_sigint_handler();
                    result?;
                    return Ok(exit_code);
                }
            }
        }
    }
    let result = finish_rpc(&rpc);
    crate::term::restore_sigint_handler();
    result?;
    Ok(exit_code)
}

fn finish_rpc(rpc: &Rpc) -> Result<(), String> {
    let queries = queries::flush(&rpc.queries);
    let interactions = rpc.interactions.shutdown();
    queries?;
    interactions
}

/// Handle one command while idle (or one deferred from a run). Returns
/// false when the process should exit.
fn handle_idle_item(rpc: &mut Rpc, item: CmdItem, exit_code: &mut i32) -> bool {
    let cmd = match item {
        Ok(cmd) => cmd,
        Err((id, msg)) => {
            respond_err(id.as_deref(), "parse", &msg);
            return true;
        }
    };
    *crate::core::sync::lock(&rpc.idle_snapshot) = rpc.state();
    let operation = match &cmd {
        Command::RunExtension { .. } => Some("run_command"),
        Command::Reload { .. } => Some("reload"),
        Command::Compact { .. } => Some("compact"),
        _ => None,
    };
    *crate::core::sync::lock(&rpc.operation) = operation.map(str::to_string);
    let keep_running = dispatch_idle(rpc, cmd, exit_code);
    *crate::core::sync::lock(&rpc.operation) = None;
    *crate::core::sync::lock(&rpc.idle_snapshot) = rpc.state();
    keep_running
}

/// The idle command table itself, split from [`handle_idle_item`] so the
/// early-return parse arm above reads as what it is.
fn dispatch_idle(rpc: &mut Rpc, cmd: Command, exit_code: &mut i32) -> bool {
    match cmd {
        Command::Initialize { .. } | Command::InteractionResponse { .. } => {
            unreachable!("handled by RPC reader")
        }
        Command::Prompt {
            id,
            message_id,
            text,
            attachments,
        } => {
            if text.trim().is_empty() {
                respond_err(id.as_deref(), "prompt", "the message is empty");
                return true;
            }
            // the disposition tells the truth about what happens next: a
            // task already in flight (or queued ahead) means this one waits
            let disposition = if rpc.queue.is_empty() {
                "started"
            } else {
                "queued"
            };
            let data = serde_json::json!({ "disposition": disposition });
            match accept_message(
                &mut crate::core::sync::lock(&rpc.seen_messages),
                "prompt",
                message_id.as_deref(),
                &text,
                &attachments,
                data,
            ) {
                Ok((data, fresh)) => {
                    respond(id.as_deref(), "prompt", data);
                    if fresh {
                        rpc.queue.push(QueuedMessage {
                            text,
                            attachments,
                            system: None,
                        });
                    }
                }
                Err(e) => respond_err(id.as_deref(), "prompt", &e),
            }
            true
        }
        Command::Steer {
            task_id,
            id,
            message_id,
            text,
            attachments,
        } => {
            // An idempotent retry of an accepted message still returns its
            // original acknowledgement after completion. A fresh steer
            // needs an active task and must not silently start another one.
            let mut seen = crate::core::sync::lock(&rpc.seen_messages);
            if message_id
                .as_ref()
                .is_some_and(|mid| seen.contains_key(mid))
            {
                match accept_message(
                    &mut seen,
                    "steer",
                    message_id.as_deref(),
                    &text,
                    &attachments,
                    serde_json::Value::Null,
                ) {
                    Ok((data, _))
                        if task_id
                            .as_deref()
                            .is_none_or(|task| data["task_id"].as_str() == Some(task)) =>
                    {
                        respond(id.as_deref(), "steer", data)
                    }
                    Ok(_) => respond_err(
                        id.as_deref(),
                        "steer",
                        "task_id does not match the acknowledged message",
                    ),
                    Err(e) => respond_err(id.as_deref(), "steer", &e),
                }
            } else {
                respond_err(
                    id.as_deref(),
                    "steer",
                    "no active task; use prompt to start a new task",
                );
            }
            true
        }
        Command::FollowUp {
            id,
            message_id,
            text,
            attachments,
        } => {
            if text.trim().is_empty() {
                respond_err(id.as_deref(), "follow_up", "the message is empty");
                return true;
            }
            let data = serde_json::json!({"disposition": "queued"});
            match accept_message(
                &mut crate::core::sync::lock(&rpc.seen_messages),
                "follow_up",
                message_id.as_deref(),
                &text,
                &attachments,
                data,
            ) {
                Ok((data, fresh)) => {
                    respond(id.as_deref(), "follow_up", data);
                    if fresh {
                        rpc.queue.push(QueuedMessage {
                            text,
                            attachments,
                            system: None,
                        });
                    }
                }
                Err(e) => respond_err(id.as_deref(), "follow_up", &e),
            }
            true
        }
        Command::ClearQueue { id } => {
            let dropped: Vec<String> = rpc.queue.drain(..).map(|q| q.text).collect();
            respond(
                id.as_deref(),
                "clear_queue",
                serde_json::json!({"cleared": dropped}),
            );
            true
        }
        Command::Abort { id } => {
            // idle: nothing to interrupt, and a stale request must not kill
            // the *next* task's first round
            crate::core::http::clear_interrupt();
            respond(
                id.as_deref(),
                "abort",
                serde_json::json!({"running": false}),
            );
            true
        }
        Command::Interrupt { id } => {
            crate::core::http::clear_interrupt();
            respond(
                id.as_deref(),
                "interrupt",
                serde_json::json!({"running": false}),
            );
            true
        }
        Command::GetState { id } => {
            respond(id.as_deref(), "get_state", rpc.state());
            true
        }
        Command::GetCapabilities { id } => {
            respond(id.as_deref(), "get_capabilities", capabilities_json());
            true
        }
        Command::GetSchema { id } => {
            respond(id.as_deref(), "get_schema", schema_json());
            true
        }
        Command::GetCommands { id } => {
            respond(
                id.as_deref(),
                "get_commands",
                rpc.session.available_commands(),
            );
            true
        }
        Command::GetSkills { id } => {
            respond(id.as_deref(), "get_skills", rpc.session.available_skills());
            true
        }
        Command::GetPlugins { id } => {
            respond(
                id.as_deref(),
                "get_plugins",
                rpc.session.available_plugins(),
            );
            true
        }
        Command::RunExtension { id, name, args } => {
            if name.starts_with('/') || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
                respond_err_code(
                    id.as_deref(),
                    "run_command",
                    "invalid_argument",
                    "command names must omit '/' and contain no whitespace or control characters",
                );
                return true;
            }
            if rpc.session.extensions.command_owner(&name).is_none() {
                respond_err_code(
                    id.as_deref(),
                    "run_command",
                    "not_found",
                    &format!("unknown extension command '{name}'"),
                );
                return true;
            }
            if let Err(error) = rpc.session.extensions.ensure_required() {
                respond_err_code(id.as_deref(), "run_command", "failed_precondition", &error);
                return true;
            }
            crate::core::http::clear_interrupt();
            let result = rpc
                .session
                .run_extension_command(&name, &args)
                .and_then(|outcome| apply_command_outcome(rpc, outcome));
            rpc.interactions.cancel_all();
            if let Err(error) = rpc
                .interactions
                .settle_workers(std::time::Duration::from_secs(2))
            {
                eprintln!("Warning: {error}");
            }
            rpc.resources_changed("command_completed", &["plugins", "models"]);
            match result {
                Ok(data) => respond(id.as_deref(), "run_command", data),
                Err(error) => respond_err(id.as_deref(), "run_command", &error),
            }
            true
        }
        Command::Reload { id } => {
            let result = rpc.session.reload_extensions();
            // A reload can apply a new host yet fail required-plugin readiness.
            // Clients must invalidate lists even when execution remains blocked.
            rpc.resources_changed(
                "reload",
                &["commands", "skills", "plugins", "tools", "models"],
            );
            match result {
                Ok(()) => respond(
                    id.as_deref(),
                    "reload",
                    serde_json::json!({"done": true, "resources_revision": rpc.resources_revision}),
                ),
                Err(error) => respond_err(id.as_deref(), "reload", &error),
            }
            true
        }
        Command::SetModel { id, model } => {
            match rpc.session.switch_model(&model) {
                Ok(()) => {
                    rpc.resources_changed("set_model", &["models", "tools"]);
                    respond(
                        id.as_deref(),
                        "set_model",
                        serde_json::json!({
                            "model": rpc.session.model.as_ref().map(|m| m.qualified_id())
                        }),
                    );
                }
                Err(e) => respond_err(id.as_deref(), "set_model", &e),
            }
            true
        }
        Command::Compact { id, focus } => {
            // the manual fold runs synchronously here; its events (the
            // `compacting` notice) stream as they happen
            match rpc.session.compact_manual(focus.as_deref()) {
                Ok(()) => respond(id.as_deref(), "compact", serde_json::json!({"done": true})),
                Err(e) => respond_err(id.as_deref(), "compact", &e),
            }
            true
        }
        Command::NewSession { id } => {
            rpc.session.clear();
            rpc.session_changed("new_session");
            respond(
                id.as_deref(),
                "new_session",
                serde_json::json!({"thread": serde_json::Value::Null}),
            );
            true
        }
        Command::SwitchSession { id, thread } => {
            match switch_session(&mut rpc.session, &thread) {
                Ok(()) => {
                    rpc.session_changed("switch_session");
                    respond(
                        id.as_deref(),
                        "switch_session",
                        serde_json::json!({"thread": rpc.session.conversation_id}),
                    );
                }
                Err(e) => respond_err(id.as_deref(), "switch_session", &e),
            }
            true
        }
        Command::Fork { id } => {
            let forked = rpc.session.store.as_ref().and_then(|store| {
                rpc.session
                    .conversation_id
                    .as_deref()
                    .and_then(|cid| store.fork_thread(cid).ok().flatten())
            });
            match forked {
                Some(forked) => {
                    // the fork shares turns so far; this session continues
                    // on the new id and owns that thread's writer lock
                    let lock = match rpc.session.store.as_ref() {
                        Some(store) => match store.lock_thread(&forked) {
                            Ok(lock) => Some(lock),
                            Err(e) => {
                                respond_err(id.as_deref(), "fork", &e);
                                return true;
                            }
                        },
                        None => None,
                    };
                    rpc.session.conversation_id = Some(forked.clone());
                    rpc.session.thread_lock = lock;
                    rpc.session.branch_parent = None;
                    rpc.session.refresh_extension_context();
                    rpc.session_changed("fork");
                    respond(id.as_deref(), "fork", serde_json::json!({"thread": forked}));
                }
                None => respond_err(
                    id.as_deref(),
                    "fork",
                    "no stored session to fork (run a prompt first)",
                ),
            }
            true
        }
        Command::Name { id, name } => {
            let cleared = name.as_deref().map(str::trim).unwrap_or("").is_empty();
            match rpc.session.conversation_id.as_deref() {
                Some(cid) => {
                    let result = crate::agent::names::set_thread_name(
                        cid,
                        if cleared { None } else { name.as_deref() },
                    );
                    match result {
                        Ok(()) => {
                            rpc.resources_changed("name", &["sessions"]);
                            respond(
                                id.as_deref(),
                                "name",
                                serde_json::json!({"name": if cleared { None } else { name }}),
                            );
                        }
                        Err(e) => respond_err(id.as_deref(), "name", &e),
                    }
                }
                None => respond_err(id.as_deref(), "name", "no session yet"),
            }
            true
        }
        query @ (Command::GetTree { .. }
        | Command::ListModels { .. }
        | Command::ListSessions { .. }
        | Command::GetSession { .. }
        | Command::GetMessages { .. }
        | Command::GetEvents { .. }
        | Command::GetAttachment { .. }
        | Command::GetLastAssistantText { .. }) => {
            queries::submit(&rpc.queries, query, &rpc.state());
            true
        }
        // no ask is live; ack the stray answer so the client knows it landed
        // nowhere rather than wondering
        Command::ApprovalResponse { id, .. } => {
            respond(
                id.as_deref(),
                "approval_response",
                serde_json::json!({ "disposition": "dropped" }),
            );
            true
        }
        Command::Quit => {
            *exit_code = 0;
            false
        }
    }
}

/// Load another thread into the live session (the `switch_session`
/// command): the same rebuild a `/resume` does.
fn switch_session(session: &mut Session, raw: &str) -> Result<(), String> {
    let store = session
        .store
        .as_ref()
        .ok_or("this rpc process runs --no-session")?;
    // no terminal to answer on: an ambiguous prefix comes back as the error
    // naming its candidates, which the client can put in front of its user
    let cid = crate::commands::threads::resolve_or_explain(store, &session.cwd, raw)?;
    let turns = store.read_thread(&cid)?;
    session.restore_thread(&cid, &turns)?;
    session.prune_seed_to_fit();
    Ok(())
}

fn usage_value(usage: &crate::core::http::Usage) -> serde_json::Value {
    serde_json::json!({
        "input": usage.input,
        "output": usage.output,
        "cached": usage.cached,
        "cached_write": usage.cached_write,
    })
}

/// Resolve an optional explicit thread reference (full id or unambiguous
/// prefix) or fall back to the RPC session's current thread.
fn target_thread(
    store: &crate::core::threads::Store,
    cwd: &std::path::Path,
    current: Option<&str>,
    raw: Option<&str>,
) -> Result<Option<String>, String> {
    match raw {
        Some(raw) => Ok(Some(crate::commands::threads::resolve_or_explain(
            store, cwd, raw,
        )?)),
        None => Ok(current.map(str::to_string)),
    }
}

fn session_summary_json(t: &crate::core::threads::ThreadSummary) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": t.id,
        "cwd": t.cwd,
        "model": t.model,
        "turns": t.turns,
        "turns_exact": t.turns_exact,
        "last": t.last,
        "preview": t.preview,
    });
    if let Some(name) = &t.name {
        v["name"] = serde_json::json!(name);
    }
    v
}

fn list_sessions(
    limit: usize,
    ascending: bool,
    cwd: Option<&str>,
    search: Option<&str>,
) -> Result<serde_json::Value, String> {
    let store = crate::core::threads::Store::open()?;
    Ok(list_sessions_data(&store, limit, ascending, cwd, search))
}

fn list_sessions_data(
    store: &crate::core::threads::Store,
    limit: usize,
    ascending: bool,
    cwd: Option<&str>,
    search: Option<&str>,
) -> serde_json::Value {
    let mut rows = store.recent_threads(usize::MAX, cwd);
    if let Some(search) = search {
        let needle = search.to_lowercase();
        rows.retain(|t| {
            t.id.to_lowercase().contains(&needle)
                || t.name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(&needle))
                || t.preview.to_lowercase().contains(&needle)
                || t.cwd
                    .as_deref()
                    .is_some_and(|c| c.to_lowercase().contains(&needle))
        });
    }
    if ascending {
        rows.reverse();
    }
    rows.truncate(limit);
    serde_json::json!({
        "sessions": rows.iter().map(session_summary_json).collect::<Vec<_>>(),
    })
}

fn get_session_data(
    store: &crate::core::threads::Store,
    cwd: &std::path::Path,
    current: Option<&str>,
    raw: Option<&str>,
) -> Result<serde_json::Value, String> {
    let id = target_thread(store, cwd, current, raw)?.ok_or("no session yet")?;
    let turns = store.read_thread_snapshot(&id)?;
    if turns.is_empty() {
        return Ok(serde_json::json!({
            "id": id,
            "name": crate::agent::names::thread_name(Some(&id)),
            "cwd": null,
            "model": null,
            "created": null,
            "updated": null,
            "turns": 0,
            "messages": 0,
            "preview": "",
            "usage": usage_value(&crate::core::http::Usage::default()),
        }));
    }
    let chain = crate::core::threads::chain_indices(&turns, turns.len() - 1)?;
    let mut usage = crate::core::http::Usage::default();
    let mut message_count = 0usize;
    let mut preview_prompt: Option<String> = None;
    let mut last_response: Option<String> = None;
    for &idx in &chain {
        let turn = &turns[idx];
        if let Some(u) = turn.usage {
            usage.add(u.into());
        }
        message_count += turn.messages.len() + usize::from(turn.has_unstored_response());
        if !turn.prompt.is_empty() {
            preview_prompt = Some(turn.prompt.clone());
        }
        if !turn.response.is_empty() {
            last_response = Some(
                turn.response
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            );
        }
    }
    let first = chain.first().map(|&i| &turns[i]);
    let last = chain.last().map(|&i| &turns[i]);
    let model = last.map(|t| t.model.clone()).filter(|m| !m.is_empty());
    let mut v = serde_json::json!({
        "id": id,
        "name": crate::agent::names::thread_name(Some(&id)),
        "cwd": last.and_then(|t| t.cwd.clone()),
        "model": model,
        "created": first.map(|t| t.ts.clone()),
        "updated": last.map(|t| t.ts.clone()),
        "turns": chain.len(),
        "messages": message_count,
        "preview": preview_prompt.or(last_response).unwrap_or_default(),
        "usage": usage_value(&usage),
    });
    if v["name"].is_null()
        && let Some(obj) = v.as_object_mut()
    {
        obj.remove("name");
    }
    Ok(v)
}

fn attachments_json(attachments: &[crate::providers::Attachment]) -> serde_json::Value {
    serde_json::to_value(
        attachments
            .iter()
            .map(|a| a.without_payload())
            .collect::<Vec<_>>(),
    )
    .unwrap_or(serde_json::Value::Null)
}

fn message_json(
    turn: &crate::core::threads::StoredTurn,
    index: usize,
    msg: &crate::providers::Msg,
) -> serde_json::Value {
    let mut v = match msg {
        crate::providers::Msg::User { text, attachments } => {
            let mut v = serde_json::json!({"role": "user", "text": text});
            if !attachments.is_empty() {
                v["attachments"] = attachments_json(attachments);
            }
            v
        }
        crate::providers::Msg::Assistant {
            text,
            tool_calls,
            reasoning,
            effort,
            ..
        } => {
            let mut v = serde_json::json!({"role": "assistant", "text": text});
            if !tool_calls.is_empty() {
                v["tool_calls"] =
                    serde_json::to_value(tool_calls).unwrap_or(serde_json::Value::Null);
            }
            if let Some(reasoning) = reasoning {
                v["reasoning"] = serde_json::json!(reasoning);
            }
            if let Some(effort) = effort {
                v["effort"] = serde_json::json!(effort);
            }
            v
        }
        crate::providers::Msg::ToolResult {
            call_id,
            name,
            content,
            error,
            attachments,
        } => {
            let mut v = serde_json::json!({
                "role": "tool",
                "call_id": call_id,
                "name": name,
                "content": content,
                "is_error": error.is_some(),
            });
            if let Some(error) = error {
                v["error"] = serde_json::to_value(error).unwrap_or(serde_json::Value::Null);
            }
            if !attachments.is_empty() {
                v["attachments"] = attachments_json(attachments);
            }
            v
        }
        crate::providers::Msg::Summary { text } => {
            serde_json::json!({"role": "summary", "text": text})
        }
    };
    v["id"] = serde_json::json!(format!("{}:{index}", turn.id));
    v["turn"] = serde_json::json!(turn.id);
    v["index"] = serde_json::json!(index);
    v["created"] = serde_json::json!(turn.ts);
    v
}

fn get_messages_data(
    store: &crate::core::threads::Store,
    cwd: &std::path::Path,
    current: Option<&str>,
    raw: Option<&str>,
    limit: Option<usize>,
    before: Option<&str>,
) -> Result<serde_json::Value, String> {
    let Some(id) = target_thread(store, cwd, current, raw)? else {
        return Ok(serde_json::json!({
            "thread": null,
            "messages": [],
            "has_more": false,
            "total": 0,
        }));
    };
    let turns = store.read_thread_snapshot(&id)?;
    let chain = if turns.is_empty() {
        Vec::new()
    } else {
        crate::core::threads::chain_indices(&turns, turns.len() - 1)?
    };
    let mut all = Vec::new();
    for &idx in &chain {
        let turn = &turns[idx];
        for (i, msg) in turn.messages.iter().enumerate() {
            all.push(message_json(turn, i, msg));
        }
        if let Some(response) = turn.unstored_response() {
            all.push(message_json(turn, turn.messages.len(), &response));
        }
    }
    let total = all.len();
    let end = match before {
        Some(cursor) => all
            .iter()
            .position(|m| m.get("id").and_then(|id| id.as_str()) == Some(cursor))
            .ok_or_else(|| format!("unknown message cursor: {cursor}"))?,
        None => total,
    };
    let slice = &all[..end];
    let start = match limit {
        Some(limit) if slice.len() > limit => slice.len() - limit,
        _ => 0,
    };
    let mut v = serde_json::json!({
        "thread": id,
        "name": crate::agent::names::thread_name(Some(&id)),
        "cwd": chain.last().and_then(|&i| turns[i].cwd.clone()),
        "model": chain
            .last()
            .map(|&i| turns[i].model.clone())
            .filter(|m| !m.is_empty()),
        "messages": &slice[start..],
        "has_more": start > 0,
        "total": total,
    });
    if v["name"].is_null()
        && let Some(obj) = v.as_object_mut()
    {
        obj.remove("name");
    }
    Ok(v)
}

fn get_events_data(
    journal: &Journal,
    thread: &str,
    after: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    if limit == 0 {
        return Err("get_events `limit` must be a positive integer".into());
    }
    let (events, next, has_more) = journal.read_page(thread, after, limit)?;
    Ok(serde_json::json!({
        "thread": thread,
        "events": events,
        "next": next,
        "has_more": has_more,
    }))
}

fn get_attachment_data(
    store: &crate::core::threads::Store,
    cwd: &std::path::Path,
    current: Option<&str>,
    raw: Option<&str>,
    message: &str,
    index: usize,
) -> Result<serde_json::Value, String> {
    let id = target_thread(store, cwd, current, raw)?.ok_or("no session yet")?;
    let turns = store.read_thread_snapshot(&id)?;
    let chain = if turns.is_empty() {
        Vec::new()
    } else {
        crate::core::threads::chain_indices(&turns, turns.len() - 1)?
    };
    for &ti in &chain {
        let turn = &turns[ti];
        for (mi, msg) in turn.messages.iter().enumerate() {
            if format!("{}:{}", turn.id, mi) != message {
                continue;
            }
            let attachments = match msg {
                crate::providers::Msg::User { attachments, .. }
                | crate::providers::Msg::ToolResult { attachments, .. } => attachments,
                _ => return Err(format!("message {message} has no attachments")),
            };
            let Some(att) = attachments.get(index) else {
                return Err(format!(
                    "message {message} has {} attachments, no index {index}",
                    attachments.len()
                ));
            };
            let bytes = crate::core::attachments::read_persisted(att)?;
            let mut data = serde_json::json!({
                "thread": id,
                "message": message,
                "index": index,
                "mime_type": att.mime_type,
                "size": bytes.len(),
                "base64": crate::b64::encode(&bytes),
            });
            if let Some(filename) = &att.filename {
                data["filename"] = serde_json::json!(filename);
            }
            if let Some(path) = &att.path {
                data["path"] = serde_json::json!(path);
            }
            if let Some(url) = &att.url {
                data["url"] = serde_json::json!(url);
            }
            return Ok(data);
        }
    }
    Err(format!(
        "no message '{message}' in active branch of thread {id}"
    ))
}

fn model_row(
    id: &str,
    provider: &str,
    model: &str,
    kind: &str,
    default: Option<&str>,
    current: Option<&str>,
    context_window: Option<u64>,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": id,
        "provider": provider,
        "model": model,
        "kind": kind,
        "default": default == Some(id) || default == Some(model),
        "current": current == Some(id),
    });
    if let Some(window) = context_window {
        v["context_window"] = serde_json::json!(window);
    }
    v
}

fn models_json(cfg: &crate::core::config::Config, current: Option<&str>) -> serde_json::Value {
    let default = cfg.default_model.as_deref();
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (provider, p) in &cfg.providers {
        for model in &p.models {
            let id = format!("{provider}/{model}");
            seen.insert(id.clone());
            let window = cfg
                .model_options
                .get(&id)
                .or_else(|| cfg.model_options.get(model))
                .and_then(|opts| opts.get("context_window"))
                .and_then(|raw| raw.parse::<u64>().ok());
            rows.push(model_row(
                &id, provider, model, &p.kind, default, current, window,
            ));
        }
    }
    if let Some(current) = current
        && !seen.contains(current)
    {
        let (provider, model) = current.split_once('/').unwrap_or(("", current));
        let kind = cfg
            .providers
            .get(provider)
            .map(|p| p.kind.as_str())
            .unwrap_or("unknown");
        let window = cfg
            .model_options
            .get(current)
            .or_else(|| cfg.model_options.get(model))
            .and_then(|opts| opts.get("context_window"))
            .and_then(|raw| raw.parse::<u64>().ok());
        rows.push(model_row(
            current,
            provider,
            model,
            kind,
            default,
            Some(current),
            window,
        ));
    }
    serde_json::json!({
        "models": rows,
        "default": default,
        "current": current,
        "aliases": cfg.aliases,
    })
}

fn list_models(current: &Option<String>) -> Result<serde_json::Value, String> {
    let cfg = crate::core::config::load();
    Ok(models_json(&cfg, current.as_deref()))
}

/// `get_tree`'s payload: every turn of the file with its depth and label,
/// plus which indices form the active branch.
fn tree_json(cid: &str) -> Result<serde_json::Value, String> {
    let store = crate::core::threads::Store::open()?;
    let turns = store.read_thread_snapshot(cid)?;
    if turns.is_empty() {
        return Ok(serde_json::json!({"turns": [], "active": []}));
    }
    let active = crate::core::threads::chain_indices(&turns, turns.len() - 1)?;
    let on_chain: std::collections::HashSet<usize> = active.iter().copied().collect();
    let depths = crate::core::threads::tree_depths(&turns);
    let rows: Vec<serde_json::Value> = turns
        .iter()
        .enumerate()
        .map(|(i, t)| {
            serde_json::json!({
                "index": i,
                "id": t.id,
                "ts": t.ts,
                "depth": depths[i],
                "label": crate::term::render::turn_label(t).chars().take(80).collect::<String>(),
                "active": on_chain.contains(&i),
            })
        })
        .collect();
    Ok(serde_json::json!({"turns": rows, "active": active}))
}

/// Run one queued message as a task, handling the commands that matter
/// mid-run (steer, interrupt, approval answers) from the wire as they
/// arrive. Everything else waits for the idle loop (`rpc.deferred`).
fn run_one_task(rpc: &mut Rpc, rx: &CmdRx, active: &ActiveRun, next: QueuedMessage) {
    // the ask state both closures share, pre-split from `rpc` so the two
    // closures borrow disjoint fields: the ask itself, its id sequence, and
    // the deferred/requeue sides land in a small struct the closures own
    // through the cell
    let task_id = crate::core::db::ulid();
    let live = std::sync::Arc::new(std::sync::Mutex::new(LiveRun {
        task_id: task_id.clone(),
        steer_queue: Vec::new(),
        accepting: true,
        pending_approval: None,
        deferred: Vec::new(),
        prompts: Vec::new(),
        seen_messages: rpc.seen_messages.clone(),
        state: rpc.state(),
        queued_before_run: rpc.queue.len(),
        events: rpc.events.clone(),
        interactions: rpc.interactions.clone(),
        commands: rpc.session.available_commands(),
        skills: rpc.session.available_skills(),
        plugins: rpc.session.available_plugins(),
    }));
    {
        // The reader publishes either to the idle channel or to this run
        // while holding the same lock. Drain the earlier channel messages
        // first, so their ordering relative to later live arrivals is exact.
        let mut active = crate::core::sync::lock(active);
        *active = Some(live.clone());
        let mut l = crate::core::sync::lock(&live);
        while let Ok(item) = rx.try_recv() {
            handle_run_item(&mut l, item);
        }
    }
    let events = rpc.events.clone();
    // the wire callback: the same event shapes as --json (RoundEnd never
    // reaches it — persistence, not stream), stamped with this process's
    // monotonic event seq/timestamp and journaled by thread
    let wire_events = events.clone();
    let mut terminal_event = None;
    let interaction_context = rpc.interaction_context.clone();
    let mut wire = |event: &serde_json::Value| {
        crate::core::sync::lock(&live).observe(event);
        if let Some(thread) = event["thread"].as_str() {
            let mut contexts = crate::core::sync::lock(&interaction_context);
            for context in contexts.values_mut() {
                if context["task_id"].as_str() == Some(task_id.as_str())
                    && context["thread"].is_null()
                {
                    context["thread"] = serde_json::json!(thread);
                }
            }
        }
        if matches!(event["type"].as_str(), Some("result" | "error")) {
            terminal_event = Some(event.clone());
        } else {
            emit_event(&wire_events, event);
        }
    };

    // Drain all arrivals at each safe point. Probe merely checks whether
    // planned calls need re-evaluation. The final empty drain closes the
    // active task under the same gate used by the stdin reader.
    let mut on_steer = |point| -> crate::agent::SteerResult {
        use crate::agent::{SteerPoint, SteerResult};
        let mut l = crate::core::sync::lock(&live);
        if point == SteerPoint::Probe {
            return if l.steer_queue.is_empty() {
                SteerResult::Empty
            } else {
                SteerResult::Pending
            };
        }
        if point == SteerPoint::Finish && l.steer_queue.is_empty() && l.accepting {
            l.accepting = false;
        }
        if l.steer_queue.is_empty() {
            SteerResult::Empty
        } else {
            SteerResult::Messages(
                std::mem::take(&mut l.steer_queue)
                    .into_iter()
                    .map(|q| (q.text, q.attachments))
                    .collect(),
            )
        }
    };

    let unattended_allow = rpc.session.unattended_allow;
    let ask_events = events.clone();
    let mut on_approval = |req: crate::agent::ApprovalRequest| -> crate::agent::ApprovalResponse {
        let (wire_id, answer_rx) = {
            let mut l = crate::core::sync::lock(&live);
            let wire_id = format!("ap{}", crate::core::db::ulid());
            let mut event = approval_json(&wire_id, &req);
            event["task_id"] = serde_json::json!(l.task_id);
            event["thread"] = l.state["thread"].clone();
            emit_event(&ask_events, &event);
            let (tx, answer_rx) = std::sync::mpsc::channel();
            l.pending_approval = Some(PendingApproval {
                wire_id: wire_id.clone(),
                event,
                reply: tx,
            });
            (wire_id, answer_rx)
        };
        let _ = &wire_id;
        // --approval allow answers unattended without asking the wire
        if unattended_allow && let Some(p) = crate::core::sync::lock(&live).pending_approval.take()
        {
            let _ = p.reply.send(crate::agent::ApprovalResponse::Allow);
        }
        loop {
            // The stdin reader delivers approval answers and steering
            // directly to the shared run while this thread waits.
            match answer_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(verdict) => return verdict,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if crate::core::http::interrupted() {
                        crate::core::sync::lock(&live).pending_approval.take();
                        return crate::agent::ApprovalResponse::Deny;
                    }
                    // stdin closed while an ask is live: fail closed, the
                    // same way a terminal prompt without a terminal does
                    if stdin_closed() {
                        crate::core::sync::lock(&live).pending_approval.take();
                        return crate::agent::ApprovalResponse::Deny;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return crate::agent::ApprovalResponse::Deny;
                }
            }
        }
    };

    let QueuedMessage {
        text,
        attachments,
        system,
    } = next;
    let base_system = rpc.session.system.clone();
    if let Some(system) = system {
        rpc.session.task_system_base = Some(base_system.clone());
        rpc.session.system = Some(match &base_system {
            Some(base) => format!("{base}\n\n{system}"),
            None => system,
        });
        rpc.session.context_marker = None;
    }
    let _ = rpc.session.run_task_streamed_pub(
        &text,
        &task_id,
        attachments,
        &mut wire,
        &mut on_approval,
        &mut on_steer,
    );
    rpc.session.task_system_base = None;
    if rpc.session.system != base_system {
        rpc.session.system = base_system;
        rpc.session.context_marker = None;
        rpc.session.refresh_extension_context();
    }
    // Normal completion already closed an empty steer queue. An error,
    // cancellation or resource cap can leave accepted messages unprocessed;
    // expose them explicitly, never execute them as an independent task.
    let (unprocessed, prompts, deferred) = {
        let mut active = crate::core::sync::lock(active);
        let mut l = crate::core::sync::lock(&live);
        l.accepting = false;
        *active = None;
        (
            std::mem::take(&mut l.steer_queue),
            std::mem::take(&mut l.prompts),
            std::mem::take(&mut l.deferred),
        )
    };
    for q in unprocessed {
        emit_event(
            &events,
            &serde_json::json!({
                "type": "steer_unprocessed", "thread": rpc.session.conversation_id, "task_id": task_id,
                "message": q.text, "attachments": q.attachments.iter().map(|a| serde_json::json!({"path": a.path, "url": a.url, "mime_type": a.mime_type})).collect::<Vec<_>>()
            }),
        );
    }
    for q in prompts {
        rpc.queue.push(q);
    }
    rpc.deferred.extend(deferred);
    rpc.interactions.cancel_all();
    if let Err(error) = rpc
        .interactions
        .settle_workers(std::time::Duration::from_secs(2))
    {
        eprintln!("Warning: {error}");
    }
    rpc.resources_changed("task_settled", &["plugins", "tools"]);
    *crate::core::sync::lock(&rpc.idle_snapshot) = rpc.state();
    // Only publish completion after retiring the active run. A prompt sent
    // in response to result can now be accepted as a new idle task.
    if let Some(event) = terminal_event {
        emit_event(&events, &event);
    }
    // an unresolved ask never made it back: drop the waiter
    crate::core::http::clear_interrupt();
    // the task settled: a client that asked for the thread id gets it
    if let Some(cid) = rpc.session.conversation_id.as_deref() {
        emit_event(
            &events,
            &serde_json::json!({
                "type": "session",
                "protocol": RPC_PROTOCOL,
                "thread": cid,
                "cwd": rpc.session.cwd.display().to_string(),
            }),
        );
    }
}

/// The state a running task and the wire share, disjoint from the session
/// borrow the task itself holds.
struct LiveRun {
    task_id: String,
    steer_queue: Vec<QueuedMessage>,
    accepting: bool,
    pending_approval: Option<PendingApproval>,
    deferred: Vec<Command>,
    prompts: Vec<QueuedMessage>,
    seen_messages: std::sync::Arc<std::sync::Mutex<SeenMap>>,
    state: serde_json::Value,
    queued_before_run: usize,
    events: std::sync::Arc<std::sync::Mutex<RpcEvents>>,
    interactions: std::sync::Arc<crate::agent::ext::InteractionBroker>,
    commands: serde_json::Value,
    skills: serde_json::Value,
    plugins: serde_json::Value,
}

impl LiveRun {
    fn state(&self) -> serde_json::Value {
        let mut state = self.state.clone();
        state["running"] = serde_json::json!(true);
        state["busy"] = serde_json::json!(true);
        state["operation"] = serde_json::json!("task");
        state["task_id"] = serde_json::json!(self.task_id);
        state["accepting"] = serde_json::json!(self.accepting);
        state["queued"] = serde_json::json!(self.queued_before_run + self.prompts.len());
        state["steering_queued"] = serde_json::json!(self.steer_queue.len());
        state["pending_approval"] = self
            .pending_approval
            .as_ref()
            .map(|pending| pending.event.clone())
            .unwrap_or(serde_json::Value::Null);
        state["pending_interactions"] = self.interactions.pending();
        state["snapshot"] = serde_json::json!("task_boundary");
        let events = crate::core::sync::lock(&self.events);
        state["event_seq"] = serde_json::json!(events.seq.get());
        state["journal_available"] = serde_json::json!(events.journal.is_some());
        state
    }

    fn observe(&mut self, event: &serde_json::Value) {
        for key in ["thread", "turn"] {
            if let Some(value) = event.get(key) {
                self.state[key] = value.clone();
            }
        }
        if let Some(kind) = event["type"].as_str() {
            self.state["phase"] = serde_json::json!(kind);
            if matches!(kind, "turn_end" | "compacted") {
                for key in ["input", "output", "cached", "cached_write"] {
                    if let Some(value) = event["usage"][key].as_u64() {
                        let previous = self.state["usage"][key].as_u64().unwrap_or(0);
                        self.state["usage"][key] =
                            serde_json::json!(previous.saturating_add(value));
                    }
                }
            }
        }
    }
}

/// Handle an incoming command for the active task. The same mutex covers
/// submission, message-id deduplication, and the final empty steering drain.
fn handle_run_item(l: &mut LiveRun, item: CmdItem) {
    match item {
        Ok(Command::GetState { id }) => respond(id.as_deref(), "get_state", l.state()),
        Ok(Command::GetCapabilities { id }) => {
            respond(id.as_deref(), "get_capabilities", capabilities_json())
        }
        Ok(Command::GetCommands { id }) => {
            respond(id.as_deref(), "get_commands", l.commands.clone())
        }
        Ok(Command::GetSkills { id }) => respond(id.as_deref(), "get_skills", l.skills.clone()),
        Ok(Command::GetPlugins { id }) => respond(id.as_deref(), "get_plugins", l.plugins.clone()),
        Ok(Command::RunExtension { id, .. }) => respond_err_code(
            id.as_deref(),
            "run_command",
            "busy",
            "a task is active; wait for its result before running an extension command",
        ),
        Ok(Command::Reload { id }) => respond_err_code(
            id.as_deref(),
            "reload",
            "busy",
            "a task is active; wait for its result before reloading",
        ),
        Ok(Command::Steer {
            task_id,
            id,
            message_id,
            text,
            attachments,
        }) => {
            // the ack is immediate even mid-run: the message is queued
            // for the next round boundary, and the client need not wait
            // for the run to settle to know it landed
            if text.trim().is_empty() {
                respond_err(id.as_deref(), "steer", "the message is empty");
            } else if task_id.as_ref().is_some_and(|task| {
                let seen = crate::core::sync::lock(&l.seen_messages);
                let prior = message_id.as_ref().and_then(|mid| seen.get(mid));
                prior.map_or(task != &l.task_id, |prior| {
                    prior.data["task_id"].as_str() != Some(task)
                })
            }) {
                respond_err(
                    id.as_deref(),
                    "steer",
                    "task_id does not match the active task",
                );
            } else if !l.accepting
                && !message_id
                    .as_ref()
                    .is_some_and(|mid| crate::core::sync::lock(&l.seen_messages).contains_key(mid))
            {
                respond_err(
                    id.as_deref(),
                    "steer",
                    "active task has completed; use prompt to start a new task",
                );
            } else {
                let data = serde_json::json!({"disposition": "queued", "target": "current_task", "task_id": l.task_id});
                let accepted = accept_message(
                    &mut crate::core::sync::lock(&l.seen_messages),
                    "steer",
                    message_id.as_deref(),
                    &text,
                    &attachments,
                    data,
                );
                match accepted {
                    Ok((data, fresh)) => {
                        respond(id.as_deref(), "steer", data);
                        if fresh {
                            l.steer_queue.push(QueuedMessage {
                                text,
                                attachments,
                                system: None,
                            });
                        }
                    }
                    Err(e) => respond_err(id.as_deref(), "steer", &e),
                }
            }
        }
        Ok(cmd @ (Command::Prompt { .. } | Command::FollowUp { .. })) => {
            // Ordinary prompts received during a task are steering.
            // Only explicit follow_up requests wait for a separate run.
            let (id, message_id, text, attachments, name) = match cmd {
                Command::Prompt {
                    id,
                    message_id,
                    text,
                    attachments,
                } => (id, message_id, text, attachments, "prompt"),
                Command::FollowUp {
                    id,
                    message_id,
                    text,
                    attachments,
                } => (id, message_id, text, attachments, "follow_up"),
                _ => unreachable!(),
            };
            if text.trim().is_empty() {
                respond_err(id.as_deref(), name, "the message is empty");
            } else if name == "prompt"
                && !l.accepting
                && !message_id
                    .as_ref()
                    .is_some_and(|mid| crate::core::sync::lock(&l.seen_messages).contains_key(mid))
            {
                respond_err(
                    id.as_deref(),
                    name,
                    "active task is finishing; use follow_up explicitly or prompt after result",
                );
            } else {
                let steer = name == "prompt" && l.accepting;
                let mut data = serde_json::json!({"disposition": "queued", "target": if steer { "current_task" } else { "next_task" }});
                if steer {
                    data["task_id"] = serde_json::json!(l.task_id);
                }
                let accepted = accept_message(
                    &mut crate::core::sync::lock(&l.seen_messages),
                    name,
                    message_id.as_deref(),
                    &text,
                    &attachments,
                    data,
                );
                match accepted {
                    Ok((data, fresh)) => {
                        respond(id.as_deref(), name, data);
                        if fresh {
                            if steer {
                                l.steer_queue.push(QueuedMessage {
                                    text,
                                    attachments,
                                    system: None,
                                });
                            } else {
                                l.prompts.push(QueuedMessage {
                                    text,
                                    attachments,
                                    system: None,
                                });
                            }
                        }
                    }
                    Err(e) => respond_err(id.as_deref(), name, &e),
                }
            }
        }
        Ok(Command::Interrupt { id }) => {
            l.accepting = false;
            l.interactions.cancel_all();
            crate::core::http::request_interrupt();
            respond(
                id.as_deref(),
                "interrupt",
                serde_json::json!({"running": true}),
            );
        }
        Ok(Command::Abort { id }) => {
            l.accepting = false;
            l.interactions.cancel_all();
            crate::core::http::request_interrupt();
            respond(id.as_deref(), "abort", serde_json::json!({"running": true}));
        }
        Ok(Command::ApprovalResponse {
            id,
            request,
            answer,
        }) => {
            // an ack either way: a client that raced the run's end must
            // learn its answer landed nowhere rather than hang
            let delivered = resolve_approval(&mut l.pending_approval, &request, &answer);
            respond(
                id.as_deref(),
                "approval_response",
                serde_json::json!({ "disposition": if delivered { "delivered" } else { "dropped" } }),
            );
        }
        Ok(other) => l.deferred.push(other),
        Err((id, msg)) => respond_err(id.as_deref(), "parse", &msg),
    }
}

/// Whether stdin has closed (the reader thread ended): polled only while an
/// approval waits, so an abandoned client cannot leave a run parked forever.
fn stdin_closed() -> bool {
    STDIN_EOF.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(line: &str) -> Command {
        parse_command(line).expect("parse")
    }

    fn error(line: &str) -> String {
        parse_command(line).expect_err("parse error")
    }

    #[test]
    fn prompt_parse_carries_text_and_id() {
        let Command::Prompt { id, text, .. } =
            command(r#"{"id":"7","type":"prompt","message":"fix it"}"#)
        else {
            panic!("prompt arm");
        };
        assert_eq!(id.as_deref(), Some("7"));
        assert_eq!(text, "fix it");
    }

    #[test]
    fn unreadable_attachment_fails_the_command() {
        // attachments load at parse time: an unreadable path fails the
        // command rather than billing the model for a dropped image
        assert!(
            error(r#"{"type":"prompt","message":"x","attachments":["/nonexistent/a.png"]}"#)
                .contains("attachment")
        );
    }

    #[test]
    fn unknown_type_names_the_offender() {
        assert!(error(r#"{"type":"reboot"}"#).contains("reboot"));
    }

    #[test]
    fn missing_type_is_a_parse_error() {
        assert!(error(r#"{"id":"1"}"#).contains("type"));
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        assert!(error("{oops").contains("cannot parse"));
    }

    #[test]
    fn bundled_schema_matches_advertised_commands_events_and_errors() {
        let schema = schema_json();
        assert_eq!(schema["x-yak-protocol"], RPC_PROTOCOL);
        let names = |values: &serde_json::Value| -> std::collections::BTreeSet<String> {
            values
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect()
        };
        let mut commands = names(&schema["$defs"]["request"]["properties"]["type"]["enum"]);
        commands.remove("quit");
        assert_eq!(
            commands,
            RPC_COMMANDS.iter().map(|name| name.to_string()).collect()
        );
        assert_eq!(
            names(&schema["$defs"]["event"]["properties"]["type"]["enum"]),
            RPC_EVENTS.iter().map(|name| name.to_string()).collect()
        );
        assert_eq!(
            names(&schema["$defs"]["errorCode"]["enum"]),
            RPC_ERROR_CODES
                .iter()
                .map(|name| name.to_string())
                .collect()
        );
    }

    #[test]
    fn extension_command_arguments_and_interaction_frames_are_strict() {
        assert!(
            matches!(command(r#"{"type":"run_command","name":"skill:example","args":"one two"}"#),
            Command::RunExtension { name, args, .. } if name == "skill:example" && args == "one two")
        );
        assert!(error(r#"{"type":"run_command","name":"example","args":{}}"#).contains("string"));
        assert!(
            error(r#"{"type":"initialize","interaction_methods":[false]}"#).contains("strings")
        );
        assert!(
            error(r#"{"type":"interaction_response","request":"i1","cancelled":"true"}"#)
                .contains("boolean")
        );
    }

    #[test]
    fn live_snapshot_tracks_usage_and_pending_approval_without_repricing_context() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(RpcEvents::new(false)));
        let mut live = LiveRun {
            task_id: "task-1".into(),
            steer_queue: Vec::new(),
            accepting: true,
            pending_approval: pending("ap1").0,
            deferred: Vec::new(),
            prompts: Vec::new(),
            seen_messages: std::sync::Arc::new(std::sync::Mutex::new(SeenMap::new())),
            state: serde_json::json!({"context_tokens": 123, "usage": {"input": 10, "output": 2, "cached": 0, "cached_write": 0}}),
            queued_before_run: 2,
            events,
            interactions: crate::agent::ext::InteractionBroker::new(|_| {}),
            commands: serde_json::json!({"commands": []}),
            skills: serde_json::json!({"skills": []}),
            plugins: serde_json::json!({"plugins": []}),
        };
        live.observe(&serde_json::json!({"type": "turn_end", "thread": "thread-1", "turn": "round-1", "usage": {"input": 4, "output": 3}}));
        let state = live.state();
        assert_eq!(state["running"], true);
        assert_eq!(state["busy"], true);
        assert_eq!(state["task_id"], "task-1");
        assert_eq!(state["thread"], "thread-1");
        assert_eq!(state["pending_approval"]["id"], "ap1");
        assert_eq!(state["usage"]["input"], 14);
        assert_eq!(state["context_tokens"], 123);
        assert_eq!(state["snapshot"], "task_boundary");
        live.pending_approval.take();
        assert!(live.state()["pending_approval"].is_null());
    }

    #[test]
    fn approval_response_defaults_to_deny_without_an_answer() {
        let Command::ApprovalResponse {
            request, answer, ..
        } = command(r#"{"type":"approval_response","request":"ap1"}"#)
        else {
            panic!("approval arm");
        };
        assert_eq!(request, "ap1");
        assert_eq!(answer, "deny");
    }

    #[test]
    fn approval_response_without_a_request_is_a_parse_error() {
        assert!(error(r#"{"type":"approval_response","answer":"allow"}"#).contains("request"));
    }

    fn pending(
        id: &str,
    ) -> (
        Option<PendingApproval>,
        std::sync::mpsc::Receiver<crate::agent::ApprovalResponse>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Some(PendingApproval {
                wire_id: id.to_string(),
                event: serde_json::json!({"type": "approval_request", "id": id}),
                reply: tx,
            }),
            rx,
        )
    }

    #[test]
    fn matching_answer_resolves_and_says_so() {
        let (mut pending, rx) = pending("ap1");
        assert!(resolve_approval(&mut pending, "ap1", "allow"));
        assert_eq!(rx.recv().unwrap(), crate::agent::ApprovalResponse::Allow);
        assert!(pending.is_none());
    }

    #[test]
    fn unknown_request_id_drops_the_answer() {
        let (mut pending, _rx) = pending("ap1");
        assert!(!resolve_approval(&mut pending, "ap9", "allow"));
        assert!(pending.is_some(), "the live ask stays live");
    }

    #[test]
    fn unknown_answer_word_is_a_deny() {
        let (mut pending, rx) = pending("ap1");
        assert!(resolve_approval(&mut pending, "ap1", "sure"));
        assert_eq!(rx.recv().unwrap(), crate::agent::ApprovalResponse::Deny);
    }

    #[test]
    fn only_the_first_ask_takes_a_second_answer() {
        let (mut first, first_rx) = pending("ap1");
        assert!(resolve_approval(&mut first, "ap1", "allow_session"));
        let (mut second, second_rx) = pending("ap2");
        assert!(resolve_approval(&mut second, "ap2", "deny"));
        assert_eq!(
            first_rx.recv().unwrap(),
            crate::agent::ApprovalResponse::AllowSession
        );
        assert_eq!(
            second_rx.recv().unwrap(),
            crate::agent::ApprovalResponse::Deny
        );
    }

    #[test]
    fn get_last_assistant_text_parses_without_payload() {
        assert!(matches!(
            command(r#"{"id":"3","type":"get_last_assistant_text"}"#),
            Command::GetLastAssistantText { .. }
        ));
    }

    #[test]
    fn new_query_commands_parse_and_reject_bad_values() {
        assert!(matches!(
            command(
                r#"{"type":"list_sessions","limit":10,"order":"asc","cwd":"/p","search":"fix"}"#
            ),
            Command::ListSessions {
                limit: 10,
                ascending: true,
                cwd: Some(_),
                search: Some(_),
                ..
            }
        ));
        assert!(matches!(
            command(r#"{"type":"get_session","thread":"th1"}"#),
            Command::GetSession {
                thread: Some(_),
                ..
            }
        ));
        assert!(matches!(
            command(r#"{"type":"get_messages","session":"th1","limit":5,"before":"t1:0"}"#),
            Command::GetMessages {
                thread: Some(_),
                limit: Some(5),
                before: Some(_),
                ..
            }
        ));
        assert!(matches!(
            command(r#"{"type":"list_models"}"#),
            Command::ListModels { .. }
        ));
        assert!(matches!(
            command(r#"{"type":"get_capabilities"}"#),
            Command::GetCapabilities { .. }
        ));
        assert!(matches!(
            command(r#"{"type":"prompt","message":"hi","message_id":"m1"}"#),
            Command::Prompt {
                message_id: Some(_),
                ..
            }
        ));
        assert!(matches!(
            command(r#"{"type":"get_events","thread":"th1","after":2,"limit":5}"#),
            Command::GetEvents {
                after: 2,
                limit: 5,
                ..
            }
        ));
        assert!(matches!(
            command(r#"{"type":"get_attachment","message":"t1:0","index":1}"#),
            Command::GetAttachment { index: 1, .. }
        ));
        assert!(error(r#"{"type":"get_events","after":-1}"#).contains("non-negative"));
        assert!(error(r#"{"type":"get_events","limit":0}"#).contains("positive"));
        assert!(error(r#"{"type":"get_attachment"}"#).contains("message"));
        assert!(error(r#"{"type":"list_sessions","limit":0}"#).contains("positive"));
        assert!(error(r#"{"type":"list_sessions","order":"sideways"}"#).contains("order"));
        assert!(error(r#"{"type":"get_messages","thread":7}"#).contains("thread"));
    }

    #[test]
    fn capabilities_advertise_protocol_and_idempotency() {
        let caps = capabilities_json();
        assert_eq!(caps["protocol"], RPC_PROTOCOL);
        let features = caps["features"].as_array().unwrap();
        assert!(features.iter().any(|f| f == "idempotent-messages"));
        assert!(features.iter().any(|f| f == "thread-writer-lock"));
        assert!(
            caps["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == "get_messages")
        );
    }

    #[test]
    fn message_ids_replay_exact_acks_and_reject_conflicts() {
        let mut seen = SeenMap::new();
        let ack = serde_json::json!({"disposition": "started"});
        let (first, fresh) =
            accept_message(&mut seen, "prompt", Some("m1"), "fix it", &[], ack.clone()).unwrap();
        assert!(fresh);
        assert_eq!(first["message_id"], "m1");
        assert_eq!(first["disposition"], "started");
        let (again, fresh) =
            accept_message(&mut seen, "prompt", Some("m1"), "fix it", &[], ack.clone()).unwrap();
        assert!(!fresh);
        assert_eq!(again, first);
        assert!(
            accept_message(
                &mut seen,
                "prompt",
                Some("m1"),
                "different",
                &[],
                ack.clone()
            )
            .unwrap_err()
            .contains("already used")
        );
        assert!(
            accept_message(&mut seen, "steer", Some("m1"), "fix it", &[], ack)
                .unwrap_err()
                .contains("already used")
        );
        // no message id means every command is fresh and unstamped
        let (plain, fresh) = accept_message(
            &mut seen,
            "prompt",
            None,
            "fix it",
            &[],
            serde_json::json!({"disposition": "started"}),
        )
        .unwrap();
        assert!(fresh);
        assert!(plain.get("message_id").is_none());
    }

    #[allow(clippy::too_many_arguments)]
    fn test_turn(
        id: &str,
        ts: &str,
        cwd: &str,
        model: &str,
        prompt: &str,
        response: &str,
        usage: Option<crate::core::threads::TurnUsage>,
        messages: Vec<crate::providers::Msg>,
    ) -> crate::core::threads::StoredTurn {
        crate::core::threads::StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: id.to_string(),
            parent: None,
            ts: ts.to_string(),
            mode: "agent".to_string(),
            model: model.to_string(),
            cwd: Some(cwd.to_string()),
            system: None,
            prompt: prompt.to_string(),
            response: response.to_string(),
            reasoning: None,
            usage,
            duration_ms: None,
            options: Vec::new(),
            messages,
        }
    }

    #[test]
    fn message_queries_restore_plain_responses_without_mutating_transcripts() {
        let dir = crate::core::testutil::scratch_path("rpc-plain-response");
        let store = crate::core::threads::Store::open_path(&dir).unwrap();
        let turn = test_turn(
            "t1",
            "2026-01-01T00:00:00+00:00",
            "/p",
            "mock/m",
            "hello",
            "answer",
            None,
            vec![crate::providers::Msg::user("hello")],
        );
        let id = store.append_turn(None, &turn).unwrap();
        let data = get_messages_data(
            &store,
            std::path::Path::new("/p"),
            Some(&id),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(data["total"], 2);
        assert_eq!(data["messages"][1]["id"], "t1:1");
        assert_eq!(data["messages"][1]["role"], "assistant");
        assert_eq!(data["messages"][1]["text"], "answer");
        assert_eq!(store.read_thread(&id).unwrap()[0].messages.len(), 1);
        let info = get_session_data(&store, std::path::Path::new("/p"), Some(&id), None).unwrap();
        assert_eq!(info["messages"], 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn get_messages_projects_tools_and_paginates_with_stable_ids() {
        let dir = crate::core::testutil::scratch_path("rpc-messages");
        let store = crate::core::threads::Store::open_path(&dir).unwrap();
        let first = test_turn(
            "t1",
            "2026-01-01T00:00:00+00:00",
            "/p",
            "mock/m",
            "hi",
            "",
            None,
            vec![
                crate::providers::Msg::user("hi"),
                crate::providers::Msg::Assistant {
                    text: String::new(),
                    tool_calls: vec![crate::providers::ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "ls"}),
                    }],
                    reasoning: Some("think".into()),
                    reasoning_meta: None,
                    effort: None,
                },
            ],
        );
        let second = test_turn(
            "t2",
            "2026-01-02T00:00:00+00:00",
            "/p",
            "mock/m",
            "",
            "done",
            None,
            vec![
                crate::providers::Msg::ToolResult {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    content: "ok".into(),
                    error: None,
                    attachments: Vec::new(),
                },
                crate::providers::Msg::assistant("done"),
            ],
        );
        store.append_turn(Some("th1"), &first).unwrap();
        store.append_turn(Some("th1"), &second).unwrap();
        let data = get_messages_data(
            &store,
            std::path::Path::new("/p"),
            None,
            Some("th1"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(data["total"], 4);
        let messages = data["messages"].as_array().unwrap();
        let ids: Vec<_> = messages.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["t1:0", "t1:1", "t2:0", "t2:1"]);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "c1");
        assert_eq!(messages[1]["tool_calls"][0]["arguments"]["command"], "ls");
        assert_eq!(messages[1]["reasoning"], "think");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["call_id"], "c1");
        assert_eq!(messages[2]["is_error"], false);
        assert_eq!(messages[3]["text"], "done");

        let page = get_messages_data(
            &store,
            std::path::Path::new("/p"),
            None,
            Some("th1"),
            Some(2),
            None,
        )
        .unwrap();
        let page_ids: Vec<_> = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(page_ids, ["t2:0", "t2:1"]);
        assert_eq!(page["has_more"], true);
        let older = get_messages_data(
            &store,
            std::path::Path::new("/p"),
            None,
            Some("th1"),
            Some(2),
            Some("t2:1"),
        )
        .unwrap();
        let older_ids: Vec<_> = older["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(older_ids, ["t1:1", "t2:0"]);
        assert!(
            get_messages_data(
                &store,
                std::path::Path::new("/p"),
                None,
                Some("th1"),
                None,
                Some("missing")
            )
            .unwrap_err()
            .contains("unknown message cursor")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_sessions_filters_searches_orders_and_bounds() {
        let dir = crate::core::testutil::scratch_path("rpc-sessions");
        let store = crate::core::threads::Store::open_path(&dir).unwrap();
        let one = test_turn(
            "t1",
            "2026-01-01T00:00:00+00:00",
            "/p/a",
            "mock/m",
            "first",
            "one",
            None,
            vec![crate::providers::Msg::user("first")],
        );
        let two = test_turn(
            "t2",
            "2026-01-02T00:00:00+00:00",
            "/p/a",
            "mock/m",
            "",
            "two",
            None,
            vec![crate::providers::Msg::assistant("two")],
        );
        let other = test_turn(
            "t3",
            "2026-01-03T00:00:00+00:00",
            "/p/b",
            "mock/n",
            "other task",
            "three",
            None,
            vec![crate::providers::Msg::user("other task")],
        );
        store.append_turn(Some("th_b"), &other).unwrap();
        store.append_turn(Some("th_a"), &one).unwrap();
        store.append_turn(Some("th_a"), &two).unwrap();

        let all = list_sessions_data(&store, 50, false, None, None);
        let ids: Vec<_> = all["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["th_b", "th_a"]);
        let asc = list_sessions_data(&store, 1, true, None, None);
        assert_eq!(asc["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(asc["sessions"][0]["id"], "th_a");
        let scoped = list_sessions_data(&store, 50, false, Some("/p/a"), None);
        assert_eq!(scoped["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(scoped["sessions"][0]["model"], "mock/m");
        let searched = list_sessions_data(&store, 50, false, None, Some("OTHER"));
        assert_eq!(searched["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(searched["sessions"][0]["id"], "th_b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_session_reports_active_branch_usage_and_timeline() {
        let dir = crate::core::testutil::scratch_path("rpc-session");
        let store = crate::core::threads::Store::open_path(&dir).unwrap();
        let first = test_turn(
            "t1",
            "2026-01-01T00:00:00+00:00",
            "/p/a",
            "mock/m",
            "first",
            "one",
            Some(crate::core::threads::TurnUsage {
                input: 10,
                output: 2,
                cached: 1,
                cached_write: 0,
            }),
            vec![
                crate::providers::Msg::user("first"),
                crate::providers::Msg::assistant("one"),
            ],
        );
        let second = test_turn(
            "t2",
            "2026-01-02T00:00:00+00:00",
            "/p/a",
            "mock/m",
            "",
            "second",
            Some(crate::core::threads::TurnUsage {
                input: 5,
                output: 1,
                cached: 0,
                cached_write: 2,
            }),
            vec![crate::providers::Msg::assistant("second")],
        );
        store.append_turn(Some("th1"), &first).unwrap();
        store.append_turn(Some("th1"), &second).unwrap();
        let info = get_session_data(&store, std::path::Path::new("/p"), None, Some("th1")).unwrap();
        assert_eq!(info["id"], "th1");
        assert_eq!(info["cwd"], "/p/a");
        assert_eq!(info["model"], "mock/m");
        assert_eq!(info["created"], "2026-01-01T00:00:00+00:00");
        assert_eq!(info["updated"], "2026-01-02T00:00:00+00:00");
        assert_eq!(info["turns"], 2);
        assert_eq!(info["messages"], 3);
        assert_eq!(info["preview"], "first");
        assert_eq!(info["usage"]["input"], 15);
        assert_eq!(info["usage"]["output"], 3);
        assert_eq!(info["usage"]["cached"], 1);
        assert_eq!(info["usage"]["cached_write"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_upload_attachments_spool_into_private_tmp() {
        let dir = crate::core::testutil::scratch_path("rpc-spool");
        let mut loaded =
            crate::core::attachments::load("data:text/plain;base64,aGk=", None).unwrap();
        spool_data_upload(&mut loaded, &dir).unwrap();
        let path = std::path::PathBuf::from(loaded.path.expect("spooled path"));
        assert!(path.starts_with(dir.join("tmp")), "{}", path.display());
        assert_eq!(std::fs::read(&path).unwrap(), b"hi");
        assert_eq!(loaded.mime_type.as_deref(), Some("text/plain"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_events_replays_journal_pages_with_cursors() {
        let dir = crate::core::testutil::scratch_path("rpc-events");
        let journal = Journal::open_path(&dir).unwrap();
        for seq in 1..=3 {
            journal
                .append(
                    "th1",
                    &serde_json::json!({"type": "text", "seq": seq, "text": format!("chunk {seq}")}),
                )
                .unwrap();
        }
        let page = get_events_data(&journal, "th1", 0, 2).unwrap();
        assert_eq!(page["thread"], "th1");
        assert_eq!(page["events"].as_array().unwrap().len(), 2);
        assert_eq!(page["events"][0]["text"], "chunk 1");
        assert_eq!(page["next"], 2);
        assert_eq!(page["has_more"], true);
        let rest = get_events_data(&journal, "th1", 2, 2).unwrap();
        assert_eq!(rest["events"].as_array().unwrap().len(), 1);
        assert_eq!(rest["events"][0]["seq"], 3);
        assert_eq!(rest["next"], 3);
        assert_eq!(rest["has_more"], false);
        assert!(get_events_data(&journal, "th1", 0, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_attachment_reads_message_bytes_with_metadata() {
        let dir = crate::core::testutil::scratch_path("rpc-attachment");
        let store = crate::core::threads::Store::open_path(&dir).unwrap();
        let shot = dir.join("shot.png");
        std::fs::write(&shot, b"PNG-bytes").unwrap();
        let turn = test_turn(
            "t1",
            "2026-01-01T00:00:00+00:00",
            "/p",
            "mock/m",
            "see",
            "ok",
            None,
            vec![
                crate::providers::Msg::User {
                    text: "see".into(),
                    attachments: vec![crate::providers::Attachment {
                        mime_type: "image/png".into(),
                        base64_data: String::new(),
                        filename: Some("shot.png".into()),
                        path: Some(shot.display().to_string()),
                        url: None,
                    }],
                },
                crate::providers::Msg::assistant("ok"),
            ],
        );
        store.append_turn(Some("th1"), &turn).unwrap();
        let data = get_attachment_data(
            &store,
            std::path::Path::new("/p"),
            None,
            Some("th1"),
            "t1:0",
            0,
        )
        .unwrap();
        assert_eq!(data["thread"], "th1");
        assert_eq!(data["message"], "t1:0");
        assert_eq!(data["mime_type"], "image/png");
        assert_eq!(data["filename"], "shot.png");
        assert_eq!(data["size"], 9);
        assert_eq!(data["base64"], crate::b64::encode(b"PNG-bytes"));
        assert!(
            get_attachment_data(
                &store,
                std::path::Path::new("/p"),
                None,
                Some("th1"),
                "t1:1",
                0,
            )
            .unwrap_err()
            .contains("no attachments")
        );
        assert!(
            get_attachment_data(
                &store,
                std::path::Path::new("/p"),
                None,
                Some("th1"),
                "t1:0",
                1,
            )
            .unwrap_err()
            .contains("no index 1")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn models_json_lists_configured_models_with_flags_and_window() {
        let mut providers = std::collections::BTreeMap::new();
        providers.insert(
            "mock".to_string(),
            crate::core::config::Provider {
                kind: "openai-compat".into(),
                base_url: "http://localhost/v1".into(),
                api_key: None,
                models: vec!["m1".into(), "m2".into()],
                ..Default::default()
            },
        );
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "mock/m2".to_string(),
            std::collections::BTreeMap::from([(
                "context_window".to_string(),
                "128000".to_string(),
            )]),
        );
        let cfg = crate::core::config::Config {
            providers,
            aliases: std::collections::BTreeMap::from([("fast".into(), "mock/m1".into())]),
            default_model: Some("mock/m1".into()),
            default_thinking: None,
            model_options: options,
        };
        let data = models_json(&cfg, Some("mock/m2"));
        let models = data["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "mock/m1");
        assert_eq!(models[0]["default"], true);
        assert_eq!(models[0]["current"], false);
        assert_eq!(models[1]["current"], true);
        assert_eq!(models[1]["context_window"], 128000);
        assert_eq!(data["current"], "mock/m2");
        assert_eq!(data["aliases"]["fast"], "mock/m1");
    }
}
