//! The agent session: one model + tools + accumulated history, driving
//! tasks and persisting turns. Shared by the one-shot CLI and the REPL.

use std::path::PathBuf;

use crate::agent::approval;
use crate::agent::compact::CompactConfig;
use crate::agent::{
    AgentOptions, AgentUpdate, ApprovalRequest, ApprovalResponse, RunCallbacks, RunRequest,
    SteerPoint, SteerResult, run_agent,
};
use crate::core::threads::{self, StoredTurn, ThreadLock};
use crate::providers::{Msg, ResolvedModel};

/// Metadata stamped onto RPC-mode events for the live round: the thread and
/// the preallocated turn id every persisted round under it uses.
#[derive(Default)]
struct EventMeta {
    task_id: Option<String>,
    thread: Option<String>,
    turn: Option<String>,
}

/// Take the writer lock after the first persisted round created a thread;
/// failure is reported loudly and recorded as a persistence problem rather
/// than crashing the round that is already on disk.
fn ensure_thread_lock(
    store: Option<&threads::Store>,
    conversation_id: Option<&str>,
    thread_lock: &mut Option<ThreadLock>,
    persist_error: &mut Option<String>,
) {
    if thread_lock.is_some() {
        return;
    }
    let (Some(store), Some(cid)) = (store, conversation_id) else {
        return;
    };
    match store.lock_thread(cid) {
        Ok(lock) => *thread_lock = Some(lock),
        Err(e) => {
            if persist_error.is_none() {
                *persist_error = Some(e.clone());
            }
            eprintln!("Warning: {e}");
        }
    }
}

/// The one builder for the [`AgentOptions`] both `run_task` paths share.
/// It takes fields, not the session: a `&Session` borrow would live as
/// long as the returned hooks reference and lock out the `&mut self.seed`
/// the same call still needs, while disjoint field borrows coexist with it.
/// field borrows coexist with them.
#[allow(clippy::too_many_arguments)] // the fields are AgentOptions' own
fn agent_opts<'a>(
    max_request_bytes: usize,
    max_rounds: Option<usize>,
    max_tokens: Option<u64>,
    system: Option<&'a str>,
    cwd: &std::path::Path,
    stream: bool,
    compact: &CompactConfig,
    reasoning: Option<&str>,
    hooks: &'a crate::agent::ext::Extensions,
    cache_key: &'a str,
    cache_anchor: Option<usize>,
    cache_ttl: Option<crate::providers::CacheTtl>,
) -> AgentOptions<'a> {
    AgentOptions {
        max_request_bytes,
        max_rounds,
        max_tokens,
        system,
        cwd: cwd.to_path_buf(),
        stream,
        compact: Some(compact.clone()),
        reasoning: reasoning.map(str::to_string),
        hooks,
        cache_key: Some(cache_key),
        cache_anchor,
        cache_ttl,
    }
}

/// A resolved `--tools` selection, kept across registry rebuilds. `keep` is
/// the final mounted-name set (generic delegated surfaces included);
/// `lazy_targets` is the canonical `plugin__tool` allowlist for the lazy
/// catalog and `restrict` says whether that allowlist applies. A restricted
/// selection with no surviving target permits nothing — a `/reload` that
/// removes a selected plugin must fail closed, never fall back to the whole
/// catalog.
#[derive(Clone, Debug)]
pub struct ToolFilter {
    pub keep: Vec<String>,
    pub lazy_targets: Vec<String>,
    pub restrict: bool,
}

/// Everything one agent task needs; the interactive REPL reuses this across
/// tasks, evolving `seed`/`conversation_id` as it goes.
pub struct Session {
    /// The active model. None until `/model` sets one: a fresh
    /// install has no stored default, and the REPL still has to open so those
    /// commands are reachable. `run_task` fails loudly while it is None.
    pub model: Option<ResolvedModel>,
    pub tools: Vec<Box<dyn crate::agent::tools::Tool>>,
    /// the resolved `--tools` selection, reapplied by every registry rebuild
    /// so `/reload` and a model switch cannot mount the full default set and
    /// silently widen access
    pub tool_filter: Option<ToolFilter>,
    pub system: Option<String>,
    pub cwd: PathBuf,
    /// ceiling on one serialized request body; a gateway in front of the
    /// model may refuse far less than the provider documents
    pub max_request_bytes: usize,
    /// hard cap on model rounds per task (`agent.max_rounds` / `--max-rounds`);
    /// None keeps the built-in 500-round cap
    pub max_rounds: Option<usize>,
    /// hard cap on cumulative input+output tokens per task
    /// (`agent.max_tokens`); None = no token budget
    pub max_tokens: Option<u64>,
    pub stream: bool,
    pub compact: CompactConfig,
    /// how long to ask the provider to hold this conversation's prompt-cache
    /// entries (`agent.cache_ttl`); None uses the provider's own default
    pub cache_ttl: Option<crate::providers::CacheTtl>,
    /// None when --no-session was asked: the flag's whole effect is that no
    /// store exists to write to
    pub store: Option<threads::Store>,
    pub conversation_id: Option<String>,
    /// exclusive writer lock held for `conversation_id`, from open/resume or
    /// the first persisted round; dropped on clear/switch/process exit
    pub thread_lock: Option<ThreadLock>,
    /// opaque id sent as `prompt_cache_key` so a gateway keeps this
    /// conversation on one cache replica; distinct from `conversation_id`,
    /// which is a thread filename and only exists once a turn is persisted
    pub cache_key: String,
    pub seed: Vec<Msg>,
    /// the turn id the next persisted round continues: None is the linear
    /// rule (the round follows the thread's last line), Some names the turn
    /// a `/tree` jump landed on, so the rounds after it branch the thread
    /// instead of extending it. Cleared when the conversation is left for a
    /// fresh one (`/clear`, a resume) — a new thread has no parent to name.
    pub branch_parent: Option<String>,
    /// reasoning effort level; None sends no parameter
    pub thinking: Option<String>,
    /// the extension host: user executables registering tools (and, later,
    /// commands and event hooks); re-mounted by [`Session::rebuild_tools`]
    pub extensions: crate::agent::ext::Extensions,
    /// cumulative usage across the session, for `/status`: every field a round
    /// reports, folded through `Usage::add` so the cache split survives to the
    /// end of the run instead of counting as one undifferentiated input total
    pub usage: crate::core::http::Usage,
    /// the latest model round's usage: a per-turn cache view the cumulative
    /// totals cannot show (a compaction or prefix change makes one round a
    /// full miss while the session average stays high)
    pub last_usage: Option<crate::core::http::Usage>,
    /// Occupancy calibration, independent of the last round's billing report.
    pub context_marker: Option<(usize, crate::core::http::Usage)>,
    /// `--json`: write the task as a line-delimited JSON event stream instead
    /// of driving the terminal UI (one-shot mode only)
    pub json: bool,
    /// `--approval allow`: answer approval prompts with allow instead of
    /// failing closed. Meant for unattended children (a subagent has no
    /// terminal to answer at); the interactive path never sets it.
    pub unattended_allow: bool,
    /// the last persistence failure, kept sticky: the run continues in
    /// memory, but the banner and /status must say the transcript is not
    /// being written — a disk-full session that looks healthy is lost work
    /// nobody noticed until /resume
    pub persist_error: Option<String>,
    /// the last persisted round's turn id: context frames carry it so a
    /// resident can name the exact turn it saw (`agent_end`'s review target)
    pub last_turn: Option<String>,
}

fn combined_round_usage(
    round: Option<crate::core::http::Usage>,
    pending: crate::core::http::Usage,
) -> Option<crate::core::http::Usage> {
    let mut extra = pending;
    if let Some(usage) = round {
        extra.input = extra.input.saturating_sub(usage.input);
        extra.output = extra.output.saturating_sub(usage.output);
        extra.cached = extra.cached.saturating_sub(usage.cached);
        extra.cached_write = extra.cached_write.saturating_sub(usage.cached_write);
    }
    let mut combined = round.unwrap_or_default();
    combined.add(extra);
    (combined != crate::core::http::Usage::default()).then_some(combined)
}

impl Session {
    /// A resumed thread can already be over the window. Project its
    /// oversized tool results down before the first request — the very cut
    /// the loop's own prune would make at the first turn end, only silent, so
    /// resuming a big thread does not repeat that notice turn after turn. A
    /// thread that fits costs one estimate.
    pub fn prune_seed_to_fit(&mut self) {
        if self.seed.is_empty() {
            return;
        }
        // a resumed thread is priced against the model's real window when one
        // is recorded, else the configured fallback; with compaction off
        // there is no line to cross and no estimate to compute
        let trigger = self
            .compact
            .effective_trigger(self.model.as_ref().and_then(|m| m.context_window));
        if trigger == 0 {
            return;
        }
        let overhead = if self.context_marker.is_some() {
            0
        } else {
            crate::agent::context::request_overhead_registry(self.system.as_deref(), &self.tools)
        };
        let estimate = crate::agent::compact::estimate_request_tokens(
            &self.seed,
            self.context_marker,
            None,
            overhead,
        );
        if crate::agent::compact::should_compact(estimate, trigger) {
            crate::agent::compact::prune_tool_results(&mut self.seed);
            self.context_marker = None;
        }
    }

    /// How much of the carried history the previous request in this
    /// conversation already sent, as a prefix length — what the next run
    /// starts its cache breakpoints from. None on a session's first task:
    /// nothing was sent yet, and a marker on a prefix no request ever carried
    /// is a breakpoint the provider cannot match.
    pub fn cache_anchor(&self) -> Option<usize> {
        (!self.seed.is_empty()).then_some(self.seed.len())
    }

    /// Reset the in-memory session: drop history, forget the conversation id
    /// and token counters (picked up again from a thread on the next resume).
    /// The stored log is untouched.
    pub fn clear(&mut self) {
        self.seed.clear();
        self.conversation_id = None;
        self.thread_lock = None;
        self.branch_parent = None;
        self.last_turn = None;
        self.usage = crate::core::http::Usage::default();
        self.last_usage = None;
        self.context_marker = None;
        // A new conversation starts from the configured default, not the
        // thinking level another conversation happened to use.
        self.thinking = self.configured_default_thinking();
        self.refresh_extension_context();
    }

    /// Parse a raw thinking spelling against the active model, matching the
    /// startup path in `commands::session`.
    fn normalize_thinking(&self, raw: Option<&str>) -> Option<String> {
        let raw = raw?;
        let parsed = match self
            .model
            .as_ref()
            .filter(|model| model.has_thinking_profile())
        {
            Some(model) => model.parse_thinking(raw),
            None => crate::providers::parse_thinking_level(raw),
        };
        parsed.ok().flatten()
    }

    /// The global `models.thinking` default normalized for the active model.
    fn configured_default_thinking(&self) -> Option<String> {
        let raw = crate::agent::settings::load().default_thinking;
        self.normalize_thinking(raw.as_deref())
    }

    /// Persist this conversation's current thinking effort to the thread
    /// sidecar (a no-op for a fresh conversation without an id yet).
    pub fn persist_thread_thinking(&self) -> Result<(), String> {
        let Some(cid) = self.conversation_id.as_deref() else {
            return Ok(());
        };
        crate::agent::thread_prefs::set_thinking(cid, self.thinking.as_deref())
    }

    /// Claim the writer lock for the current conversation. Returns Ok when
    /// there is no store or no thread yet (a fresh first round locks itself
    /// after persisting); a thread another live yak process is writing fails
    /// loudly with that thread id.
    pub fn acquire_thread_lock(&mut self) -> Result<(), String> {
        if self.thread_lock.is_some() {
            return Ok(());
        }
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        let Some(cid) = self.conversation_id.clone() else {
            return Ok(());
        };
        let lock = store.lock_thread(&cid)?;
        self.thread_lock = Some(lock);
        Ok(())
    }

    /// One occupancy projection for terminal extensions and RPC clients.
    pub fn context_stats(&self) -> crate::agent::context::ContextStats {
        crate::agent::context::measure_registry(
            self.system.as_deref(),
            &self.tools,
            &self.seed,
            self.context_marker,
            self.model.as_ref().and_then(|m| m.context_window),
            &self.compact,
        )
    }

    /// The task-boundary session snapshot supplied to resident extensions.
    pub fn context_json(&self) -> serde_json::Value {
        let context = self.context_stats();
        serde_json::json!({
            "thread": self.conversation_id.as_deref(),
            "turn": self.last_turn.as_deref(),
            "persist_error": self.persist_error.as_deref(),
            "cwd": self.cwd,
            "model": self.model.as_ref().map(|model| model.model_id.clone()),
            "qualified_model": self.model.as_ref().map(|model| model.qualified_id()),
            // whether a tool's image attachment is worth producing at all:
            // a text-only model gets it back as an "image omitted" note
            "images": self
                .model
                .as_ref()
                .map(|model| model.supports_images())
                .unwrap_or(true),
            "context_tokens": context.tokens,
            "context": context,
            "messages": self.seed.len(),
            "usage": {
                "input": self.usage.input,
                "output": self.usage.output,
                "cached": self.usage.cached,
                "cached_write": self.usage.cached_write,
            },
            "last_usage": self.last_usage.map(|usage| serde_json::json!({
                "input": usage.input,
                "output": usage.output,
                "cached": usage.cached,
                "cached_write": usage.cached_write,
            })),
            "tools": self.tools.len(),
            "tool_names": self.tools.iter().map(|tool| tool.name()).collect::<Vec<_>>(),
            "thinking": self.thinking.as_deref(),
            "plugins": self.extensions.rows().into_iter().map(|(name, target, tools, commands, reason)| {
                serde_json::json!({
                    "name": name,
                    "target": target,
                    "tools": tools,
                    "commands": commands,
                    "error": (!reason.is_empty()).then_some(reason),
                })
            }).collect::<Vec<_>>(),
        })
    }

    /// Publish [`Session::context_json`] to the extension host. One shared
    /// cell, one write, every resident's next tool call sees it.
    pub fn refresh_extension_context(&self) {
        self.extensions.set_context(self.context_json());
    }

    /// Restore the active branch atomically; callers render before applying
    /// their context-size projection. A failed rebuild leaves this session intact.
    pub fn restore_thread(&mut self, cid: &str, turns: &[StoredTurn]) -> Result<(), String> {
        let keep_lock = self.conversation_id.as_deref() == Some(cid) && self.thread_lock.is_some();
        let next_lock = if keep_lock {
            None
        } else {
            self.store
                .as_ref()
                .map(|store| store.lock_thread(cid))
                .transpose()?
        };
        let rebuilt = rebuild_turns(turns)?;
        let rebuilt_thinking = rebuilt.thinking;
        let saved_pref = crate::agent::thread_prefs::thinking(cid)?;
        self.seed = rebuilt.messages;
        self.system = rebuilt.system;
        self.usage = rebuilt.usage;
        // Restore the conversation's own effort: sidecar first (idle
        // `/thinking` changes before the next turn), then the last turn's
        // recorded option, then the configured global default.
        self.thinking = match saved_pref {
            Some(level) => level.and_then(|value| self.normalize_thinking(Some(&value))),
            None => match rebuilt_thinking {
                Some(level) => level.and_then(|value| self.normalize_thinking(Some(&value))),
                None => self.configured_default_thinking(),
            },
        };
        self.conversation_id = Some(cid.to_string());
        if !keep_lock {
            self.thread_lock = next_lock;
        }
        self.branch_parent = None;
        self.last_usage = None;
        self.context_marker = None;
        self.refresh_extension_context();
        Ok(())
    }

    /// Switch the session's model (the `/model` command): re-resolve,
    /// keep history, rebuild the tool registry.
    pub fn switch_model(&mut self, qualified: &str) -> Result<(), String> {
        let mut model = crate::providers::resolve_model_by_id(qualified)?;
        self.extensions.attach_model_provider(&mut model)?;
        self.model = Some(model.clone());
        // `model_request` frames from a `model: true` extension run on the
        // session's own model: attach it the moment it exists
        self.extensions.set_model(Some(model));
        self.rebuild_tools();
        Ok(())
    }

    /// Rebuild the tool registry: built-ins plus extension-registered
    /// tools; called once at startup, and again on a model switch or
    /// `/reload`. A resolved `--tools` filter is reapplied here, so the
    /// rebuilt default set cannot broaden the session.
    pub fn rebuild_tools(&mut self) {
        let mut tools = crate::agent::tools::builtin_tools();
        self.extensions.mount_tools(&mut tools);
        self.tools = tools;
        self.apply_tool_filter();
        self.context_marker = None;
    }

    /// Reapply the resolved `--tools` selection: retain only the stored
    /// names and hand the lazy allowlist to every generic delegated surface.
    /// A removed plugin narrows the registry; a removed lazy target leaves
    /// the surfaces restricted to nothing (fail closed).
    pub(crate) fn apply_tool_filter(&mut self) {
        let Some(filter) = self.tool_filter.clone() else {
            return;
        };
        self.tools
            .retain(|tool| filter.keep.iter().any(|name| name == tool.name()));
        for tool in &self.tools {
            tool.select_delegated(&filter.lazy_targets, filter.restrict);
        }
    }

    /// Run one task against the accumulated history. Attachments ride the
    /// task's user message (multimodal input).
    pub fn run_task(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        self.run_task_terminal(prompt, attachments, None)
    }

    pub fn run_task_live(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
        input: &crate::term::lineedit::LiveInput,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        self.run_task_terminal(prompt, attachments, Some(input))
    }

    fn run_task_terminal(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
        input: Option<&crate::term::lineedit::LiveInput>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        if self.unattended_allow && !self.extensions.has_gate() {
            eprintln!(
                "{}--approval allow with no gate plugin installed: every tool call runs \
                 unchecked. Install the approval example to gate commands.{}",
                crate::theme::err().dim,
                crate::theme::err().reset
            );
        }
        if self.json {
            return self.run_task_json(prompt, attachments);
        }
        let unattended_allow = self.unattended_allow;
        if input.is_some()
            && let Some(model) = self.model.as_mut()
        {
            model.refresh_thinking_levels();
        }
        // no model yet: /model configures one, but a task cannot run without it
        let Some(model) = self.model.as_ref() else {
            return Err("No model configured. Use /model to pick one.".to_string());
        };
        let model_id = model.model_id.clone();
        // the shared TaskView owns the answer stream, spinner, thinking
        // trace and footer (indent 2); tool chrome stays local
        // shared behind a RefCell so the approval callback can pause the
        // spinner before printing its banner (otherwise they race mid-line)
        if let Some(input) = input {
            input.configure_thinking(model.thinking_levels(), self.thinking.clone());
        }
        let view = std::cell::RefCell::new(crate::term::render::TaskView::new_with_input(
            2,
            &model_id,
            true,
            input.cloned(),
        ));
        view.borrow_mut().terminal_md(2);
        let task_start = std::time::Instant::now();
        // an approval prompt already echoed the command; the matching
        // ToolStart must not print it a second time
        let approved_echo = std::cell::RefCell::new(None::<(String, String)>);
        // live-streamed tool output: ToolEnd must not print it again
        let streamed = std::cell::Cell::new(false);
        // only the first lines stream verbatim; the rest collapse into a
        // live-updating counter line
        let logged = std::cell::Cell::new(0usize);
        const LOG_HEAD: usize = 5;
        // extension lane rows (see AgentUpdate::Lane): ordered one-line
        // status rows rewritten in place while a tool runs. `rows` keeps
        // insertion order; `painted` says the block is on screen right now
        // — any other output must retract it first (`erase_lanes`) so rows
        // never interleave with streamed text, then a later lane update
        // repaints the whole block below the new output. Scoped to one tool
        // call: ToolStart resets it (a lane is progress, not transcript).
        let lane_rows = std::cell::RefCell::new(Vec::<(String, String)>::new());
        let lanes_painted = std::cell::Cell::new(0usize);
        let erase_lanes = |lanes_painted: &std::cell::Cell<usize>| {
            if input.is_some() {
                crate::term::live::set_lanes(Vec::new());
                lanes_painted.set(0);
                return;
            }
            let painted = lanes_painted.get();
            if painted == 0 {
                return;
            }
            let _guard = crate::core::sync::lock(crate::theme::row_lock());
            let c = crate::theme::cursor();
            eprint!("{}{}{}", c.up(painted), c.clear_line, c.clear_below());
            use std::io::Write;
            let _ = std::io::stderr().flush();
            lanes_painted.set(0);
        };
        let draw_lanes = |rows: &[(String, String)], lanes_painted: &std::cell::Cell<usize>| {
            if rows.is_empty() {
                return;
            }
            if input.is_some() {
                crate::term::live::set_lanes(rows.to_vec());
                lanes_painted.set(rows.len());
                return;
            }
            // one row-lock guard, one write, one flush per frame: an erase
            // pass followed by a repaint pass left a blank gap (and a window
            // where the spinner painted inside it), which read as flicker
            let _guard = crate::core::sync::lock(crate::theme::row_lock());
            let p = crate::theme::err();
            let c = crate::theme::cursor();
            // home over the previous block and repaint in place; each row
            // wipes itself whole before writing (a shorter row must not
            // leave the old tail on screen), and only a block that shrank
            // wipes the rows below it, so the spinner row under a stable
            // block is never cleared. The cursor ends one row below the
            // block — exactly where a live ticker paints its next frame
            let painted_before = lanes_painted.get();
            let width = crate::term::columns().max(20).saturating_sub(2);
            let mut out = String::new();
            out.push_str(c.hide());
            out.push_str(&c.up(painted_before));
            let mut painted = 0usize;
            for (lane, text) in rows {
                let row = crate::core::render_md::wrap_block(&format!("{lane}: {text}"), width, 2);
                // a wrapped row spans several terminal lines; the erase
                // count below must match what was printed, not the lane count
                painted += row.matches('\n').count() + 1;
                out.push_str(c.clear_line);
                out.push_str(&p.gray);
                out.push_str(&row);
                out.push_str(&p.reset);
                out.push('\n');
            }
            if painted < painted_before {
                out.push_str(c.clear_below());
            }
            // the cursor stays hidden: the spinner row below the block owns
            // it (a `show` here parked a visible cursor next to the running
            // frame until the next chrome print)
            eprint!("{out}");
            use std::io::Write;
            let _ = std::io::stderr().flush();
            lanes_painted.set(painted);
        };
        let mut on_update = |u: AgentUpdate| {
            match u {
                AgentUpdate::Delta(text) => {
                    view.borrow_mut().delta(&text);
                }
                AgentUpdate::ReasoningDelta(text) => {
                    view.borrow_mut().reasoning_delta(&text);
                }
                AgentUpdate::ToolStart {
                    name,
                    preview,
                    diff,
                    ..
                } => {
                    view.borrow_mut().tool_started();
                    streamed.set(false);
                    logged.set(0);
                    lane_rows.borrow_mut().clear();
                    erase_lanes(&lanes_painted);
                    // the approval prompt already echoed this exact call
                    let dup = approved_echo
                        .borrow()
                        .as_ref()
                        .is_some_and(|(n, p)| n == &name && p == &preview);
                    approved_echo.borrow_mut().take();
                    if !dup {
                        crate::agent::tools::print_action_line(
                            crate::agent::tools::display_verb(&name),
                            &preview,
                            diff.as_deref(),
                        );
                    }
                    view.borrow_mut().resume_running();
                }
                AgentUpdate::Lane { lane, text } => {
                    // one row per lane name: an update rewrites its row in
                    // place; a new lane appends below the block. One
                    // single-pass repaint per frame, no erase first
                    let mut rows = lane_rows.borrow_mut();
                    match rows.iter_mut().find(|(l, _)| l == &lane) {
                        Some(slot) => slot.1 = text,
                        None => rows.push((lane, text)),
                    }
                    draw_lanes(&rows, &lanes_painted);
                }
                AgentUpdate::ToolReceiving => {
                    // show a plain "running" status; the live argument
                    // size was confusing and the `$ run <cmd>` chrome
                    // line already shows the command
                    view.borrow_mut().receiving("running");
                }
                AgentUpdate::ToolLog(line) => {
                    {
                        erase_lanes(&lanes_painted);
                        streamed.set(true);
                        let n = logged.get() + 1;
                        logged.set(n);
                        if n <= LOG_HEAD {
                            crate::agent::tools::print_output_block(&line);
                        } else {
                            // beyond the head the count rides the spinner's
                            // own row as a phase swap: one row, redrawn by
                            // its owning thread, clock and count together
                            view.borrow_mut().relabel(&format!("+{n} lines"));
                        }
                    }
                }
                AgentUpdate::ToolEnd {
                    summary, is_error, ..
                } => {
                    {
                        erase_lanes(&lanes_painted);
                        view.borrow_mut().pause();
                        if streamed.get() && !is_error {
                            // the streamed lines are already on screen and
                            // the spinner's own stop retracted its row:
                            // nothing to add
                        } else {
                            crate::agent::tools::print_result_block(&summary, is_error);
                        }
                        // the measured duration stays on the `--json`
                        // `durationMs` event; the terminal shows the whole
                        // call's clock in the spinner row (kept live through
                        // streamed output as the `+N lines` phase), so a
                        // closing `Took` line would only repeat it
                        // the next model round is awaited right after: spin,
                        // or the time-to-first-token reads as a hang
                        view.borrow_mut().resume_wait();
                    }
                }
                AgentUpdate::TurnEnd { usage, .. } => {
                    view.borrow_mut().turn_end(usage);
                }
                AgentUpdate::Compacting => {
                    // maintenance the session runs on its own: swap the label
                    // and keep the clock, so a fold that takes minutes still
                    // reads as work in progress, not a dead terminal — the
                    // summarizer's output is folded silently
                    view.borrow_mut().relabel("compacting context");
                }
                AgentUpdate::Compacted { removed, usage } => {
                    view.borrow_mut().add_usage(usage);
                    if removed > 0 {
                        // settle the streaming partial line; auto-compaction is
                        // silent on the terminal
                        view.borrow_mut().pause();
                        // the next model round is awaited right after: spin, or
                        // the post-fold prefill reads as a hang
                        view.borrow_mut().resume_wait();
                    }
                }
                AgentUpdate::CompactStalled { reason } => {
                    // compaction is due and cannot run: the session keeps
                    // growing over the window, so the reason is the one thing
                    // the user needs (and the only place it is said)
                    view.borrow_mut().pause();
                    let p = crate::theme::err();
                    let line = format!(
                        "{}! compaction stalled: {reason} — the context stays over the window{}\n",
                        p.red, p.reset
                    );
                    crate::term::live::write_stderr(&line);
                    view.borrow_mut().resume_wait();
                }
                AgentUpdate::StreamRecovered { chars, error } => {
                    view.borrow_mut().pause();
                    let p = crate::theme::err();
                    // `chars` is thinking received and discarded: the cut
                    // landed in the reasoning phase, before any answer text
                    // or tool call a replay could duplicate
                    let what = if chars == 0 {
                        "no output received".to_string()
                    } else {
                        format!("thinking cut off ({chars} chars)")
                    };
                    let line = if crate::providers::is_truncation(&error) {
                        // the transport closed cleanly but the provider never
                        // said it was done: that is a warning about the answer
                        // on screen, not a failed link like a mid-stream drop
                        format!("{}! {error}; {what}, retrying{}\n", p.red, p.reset)
                    } else {
                        format!(
                            "{}{}stream dropped ({error}) — {what}{}\n",
                            p.dim,
                            crate::theme::NOTICE,
                            p.reset
                        )
                    };
                    crate::term::live::write_stderr(&line);
                    view.borrow_mut().resume_wait();
                }
                AgentUpdate::StreamContinued { chars, error } => {
                    view.borrow_mut().pause();
                    let p = crate::theme::err();
                    // the cut landed after answer text began: that text is
                    // kept and the next round continues from it
                    let line = if crate::providers::is_truncation(&error) {
                        format!(
                            "{}! {error}; partial answer kept ({chars} chars), continuing{}\n",
                            p.red, p.reset
                        )
                    } else {
                        format!(
                            "{}{}stream dropped ({error}) — partial answer kept ({chars} chars), continuing{}\n",
                            p.dim,
                            crate::theme::NOTICE,
                            p.reset
                        )
                    };
                    crate::term::live::write_stderr(&line);
                    view.borrow_mut().resume_wait();
                }
                AgentUpdate::ToolResultsPruned { count: _ } => {
                    // settle the row and stay quiet: like auto-compaction
                    // itself, this is maintenance the session does on its
                    // own (the --json event carries the count); the notice
                    // printed here was noise next to a task the user is
                    // watching anyway
                    view.borrow_mut().pause();
                    // a compaction may follow immediately (the prune freed
                    // too little): the spinner must be live for it and for
                    // the next round's prefill
                    view.borrow_mut().resume_wait();
                }
            }
        };
        let supports_pdf = model.kind == "anthropic";
        let mut steering = |point| {
            let Some(input) = input else {
                return SteerResult::Empty;
            };
            if point == SteerPoint::Probe {
                return if input.has_steering() {
                    SteerResult::Pending
                } else {
                    SteerResult::Empty
                };
            }
            let messages = input.take_steering(point == SteerPoint::Finish);
            if messages.is_empty() {
                return SteerResult::Empty;
            }
            view.borrow_mut().pause();
            let p = crate::theme::err();
            let mut batch = Vec::with_capacity(messages.len());
            for text in messages {
                {
                    let wrapped = crate::core::render_md::wrap_block(
                        &text,
                        crate::term::columns().max(20).saturating_sub(2),
                        2,
                    );
                    let block = format!("\n{}→ user supplement{}\n{wrapped}\n", p.bold, p.reset);
                    crate::term::live::write_stderr(&block);
                }
                let mut attachments = Vec::new();
                crate::agent::repl::attach_local_files(&text, &mut attachments, supports_pdf);
                batch.push((text, attachments));
            }
            view.borrow_mut().resume_wait();
            SteerResult::Messages(batch)
        };
        // Approval prompts retain exclusive ownership of stdin, while the
        // composer's queued messages and unfinished draft remain intact.
        let start_watcher = || match input {
            Some(input) => crate::term::lineedit::KeyWatcher::start_with_input(Some(input.clone())),
            None => crate::term::lineedit::KeyWatcher::start(),
        };
        let mut watcher = start_watcher();
        let mut on_approval = |req: ApprovalRequest| {
            // Pause the composer and hand stdin exclusively to the approval
            // prompt. Its saved draft and queued supplements survive.
            view.borrow_mut().pause();
            watcher.stop();
            let answer = if unattended_allow {
                ApprovalResponse::Allow
            } else {
                approval::prompt_approval(&req)
            };
            if !unattended_allow && !matches!(answer, ApprovalResponse::Deny) {
                *approved_echo.borrow_mut() = Some((req.tool.to_string(), req.preview.to_string()));
            }
            watcher = start_watcher();
            answer
        };
        let mut saved_effort = self.thinking.clone();
        let mut take_effort = || {
            let change = input.and_then(|input| input.take_effort());
            if let Some(level) = &change {
                match crate::core::config::try_set_default_thinking(level.as_deref()) {
                    Ok(()) => saved_effort = level.clone(),
                    Err(error) => {
                        crate::term::live::write_stderr(&format!(
                            "Warning: could not save thinking: {error}\n"
                        ));
                    }
                }
            }
            change
        };
        let result = self.run_task_core(
            prompt,
            attachments,
            RunCallbacks {
                on_update: &mut on_update,
                on_round_start: &mut || {},
                on_round_end: &mut |_, _| {},
                on_approval: &mut on_approval,
                steer: &mut steering,
                take_effort: Some(&mut take_effort),
            },
            &mut |_| {},
            None,
        );
        view.borrow_mut().abort();
        watcher.stop();
        if let Some(input) = input {
            let selected = input.selected_effort();
            if self.thinking != selected {
                self.thinking = selected;
                self.refresh_extension_context();
            }
            // The last selection can arrive after the last request, even
            // when it restores the effort that was active at task start.
            if self.thinking != saved_effort
                && let Err(error) =
                    crate::core::config::try_set_default_thinking(self.thinking.as_deref())
            {
                eprintln!("Warning: could not save thinking: {error}");
            }
            // Always record the conversation's final effort: a late change
            // back to the starting level must still override an intermediate
            // turn option on resume.
            if let Err(error) = self.persist_thread_thinking() {
                eprintln!("Warning: could not save conversation thinking: {error}");
            }
        }
        // The input thread can observe one last key after core cleanup.
        crate::core::http::clear_interrupt();
        match result {
            Ok(outcome) => {
                // one footer per completed task: totals across rounds and
                // wall time, right before the prompt returns. A user-initiated
                // interrupt already shows its own "interrupted" line and
                // should not dump a long-running elapsed/footer after it.
                if !outcome.interrupted {
                    view.borrow_mut().footer(task_start.elapsed().as_secs_f64());
                }
                let reasoning = view.into_inner().into_renderer().reasoning;
                Ok((outcome, reasoning))
            }
            Err(failure) => Err(failure.message),
        }
    }

    /// `/compact [instructions]`: fold the conversation now, on the user's
    /// word, not the window's. Runs only from an idle prompt (the REPL checks
    /// before calling); the instructions, when given, steer what the summary
    /// keeps. Refuses: nothing yet to compact, or a prefix that
    /// is already a summary. The compacted turn lands in the thread file as
    /// its own line, so a resume rebuilds the folded history, not the
    /// unfolded one.
    pub fn compact_manual(&mut self, focus: Option<&str>) -> Result<(), String> {
        let Some(model) = self.model.as_ref() else {
            return Err("No model configured. Use /model to pick one.".to_string());
        };
        if self.seed.is_empty() {
            return Err("nothing to compact (session too small)".to_string());
        }
        if matches!(self.seed.first(), Some(Msg::Summary { .. })) && self.seed.len() == 1 {
            return Err("already compacted".to_string());
        }
        let opts = agent_opts(
            self.max_request_bytes,
            self.max_rounds,
            self.max_tokens,
            self.system.as_deref(),
            &self.cwd,
            self.stream,
            &self.compact,
            self.thinking.as_deref(),
            &self.extensions,
            &self.cache_key,
            self.cache_anchor(),
            self.cache_ttl,
        );
        let model_id = model.model_id.clone();
        let view = std::cell::RefCell::new(crate::term::render::TaskView::new(2, &model_id, true));
        view.borrow_mut().terminal_md(2);
        let started = std::time::Instant::now();
        let identity = TaskIdentity {
            task_id: None,
            model,
            cwd: &self.cwd,
            system: self.system.as_deref(),
            thinking: self.thinking.as_deref(),
        };
        let manual_billing = std::cell::Cell::new(crate::core::http::Usage::default());
        let mut on_update = |u: AgentUpdate| {
            if let AgentUpdate::TurnEnd { usage: Some(usage) }
            | AgentUpdate::Compacted {
                usage: Some(usage), ..
            } = &u
            {
                let mut total = manual_billing.get();
                total.add(*usage);
                manual_billing.set(total);
            }
            match u {
                AgentUpdate::Compacting => {
                    view.borrow_mut().relabel("compacting context");
                }
                AgentUpdate::Compacted { .. } => {
                    view.borrow_mut().pause();
                }
                AgentUpdate::CompactStalled { reason } => {
                    view.borrow_mut().pause();
                    let p = crate::theme::err();
                    eprintln!(
                        "{}! compaction stalled: {reason} — the context stays over the window{}",
                        p.red, p.reset
                    );
                }
                _ => {}
            }
        };
        self.context_marker = None;
        let result = crate::agent::compact_manual(
            model,
            &mut self.seed,
            &self.compact,
            focus,
            &opts,
            &mut on_update,
        );
        view.borrow_mut().abort();
        crate::core::http::clear_interrupt();
        let mut billed = manual_billing.get();
        let helper_usage = self.extensions.take_model_request_usage();
        if helper_usage != crate::core::http::Usage::default() {
            billed.add(helper_usage);
        }
        let manual_usage = (billed != crate::core::http::Usage::default()).then_some(billed);
        if let Some(usage) = manual_usage {
            self.usage.add(usage);
            self.last_usage = Some(usage);
            self.refresh_extension_context();
            self.extensions.fire(
                "turn_end",
                &serde_json::json!({
                    "turn": 0,
                    "usage": [
                        usage.input,
                        usage.output,
                        usage.cached,
                        usage.cached_write
                    ]
                }),
            );
        }
        let result = result.map(|removed| {
            // the folded conversation is one round: the summary message plus
            // the kept tail, exactly the slice a resume rebuilds from
            persist_round(
                self.store.as_ref(),
                &mut self.conversation_id,
                &mut self.branch_parent,
                &mut self.persist_error,
                &identity,
                None,
                &self.seed,
                manual_usage,
                "",
                started,
            );
            ensure_thread_lock(
                self.store.as_ref(),
                self.conversation_id.as_deref(),
                &mut self.thread_lock,
                &mut self.persist_error,
            );
            let p = crate::theme::err();
            eprintln!(
                "{}compacted — {} messages folded into a summary{}",
                p.dim, removed, p.reset
            );
        });
        if result.is_err()
            && let Some(usage) = manual_usage
        {
            self.last_turn = persist_round(
                self.store.as_ref(),
                &mut self.conversation_id,
                &mut self.branch_parent,
                &mut self.persist_error,
                &identity,
                None,
                &[],
                Some(usage),
                "",
                started,
            );
            ensure_thread_lock(
                self.store.as_ref(),
                self.conversation_id.as_deref(),
                &mut self.thread_lock,
                &mut self.persist_error,
            );
        }
        self.refresh_extension_context();
        result
    }

    /// `--json`: the same task, with a line-delimited JSON event stream as
    /// the output surface instead of the terminal UI. Every [`AgentUpdate`]
    /// becomes one object and the closing `result` object carries the final
    /// answer — the shape a supervising process parses (the `subagent`
    /// example extension, an editor plugin, CI). Approvals still work: their
    /// prompt goes to stderr, so stdout stays parseable.
    /// The public entry for a supervising surface (the rpc mode): the same
    /// streamed task with every callback injected — events, approvals and
    /// steering all belong to the caller.
    pub fn run_task_streamed_pub(
        &mut self,
        prompt: &str,
        task_id: &str,
        attachments: Vec<crate::providers::Attachment>,
        wire: &mut dyn FnMut(&serde_json::Value),
        approval_sink: &mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
        steer: &mut dyn FnMut(SteerPoint) -> SteerResult,
    ) -> Result<(), String> {
        self.run_task_streamed_impl(
            prompt,
            attachments,
            wire,
            approval_sink,
            steer,
            Some(task_id),
        )
        .map(|_| ())
    }

    /// The `--json` shape of [`Self::run_task_streamed`]: stdout events,
    /// the unattended-allow approval policy, no steering.
    fn run_task_json(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        // JSON tasks never read terminal input, including /dev/tty when
        // stdin is redirected. The flag answers asks only; gate denials
        // have already refused execution before this callback.
        let unattended_allow = self.unattended_allow;
        let mut wire = |event: &serde_json::Value| emit_event(event);
        let mut on_approval = move |req: ApprovalRequest| {
            if unattended_allow {
                emit_event(&serde_json::json!({
                    "type": "approval",
                    "tool": req.tool,
                    "preview": req.preview,
                    "pattern": req.pattern,
                    "answer": "allow",
                }));
                return ApprovalResponse::Allow;
            }
            eprintln!(
                "Error: approval needed for '{}' in --json mode. Use --approval allow \
                 or allow it in the approval gate's rules.",
                req.tool
            );
            ApprovalResponse::Deny
        };
        // a one-shot task has no input surface while it runs: nothing
        // can arrive to steer it
        let mut no_steering = |_| SteerResult::Empty;
        self.run_task_streamed(
            prompt,
            attachments,
            &mut wire,
            &mut on_approval,
            &mut no_steering,
        )
    }

    fn run_task_streamed(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
        wire: &mut dyn FnMut(&serde_json::Value),
        approval_sink: &mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
        steer: &mut dyn FnMut(SteerPoint) -> SteerResult,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        self.run_task_streamed_impl(prompt, attachments, wire, approval_sink, steer, None)
    }

    fn run_task_streamed_impl(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
        wire: &mut dyn FnMut(&serde_json::Value),
        approval_sink: &mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
        steer: &mut dyn FnMut(SteerPoint) -> SteerResult,
        task_id: Option<&str>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        // No KeyWatcher: stdin and approval delivery belong to the caller.
        let wire = std::cell::RefCell::new(wire);
        let enrich_events = task_id.is_some();
        let event_meta = std::cell::RefCell::new(EventMeta {
            task_id: task_id.map(str::to_string),
            ..EventMeta::default()
        });
        let cwd = self.cwd.clone();
        let mut reasoning = String::new();
        let mut on_update = |update: AgentUpdate| {
            if let AgentUpdate::ReasoningDelta(text) = &update {
                reasoning.push_str(text);
            }
            let mut event = event_json(&update);
            if enrich_events {
                let meta = event_meta.borrow();
                event["task_id"] = serde_json::json!(meta.task_id);
                event["thread"] = serde_json::json!(meta.thread);
                event["turn"] = serde_json::json!(meta.turn);
            }
            wire.borrow_mut()(&event);
        };
        let mut on_session = |id: Option<&str>| {
            event_meta.borrow_mut().thread = id.map(str::to_string);
            wire.borrow_mut()(&session_json(id, &cwd));
        };
        let result = self.run_task_core(
            prompt,
            attachments,
            RunCallbacks {
                on_update: &mut on_update,
                on_round_start: &mut || {},
                on_round_end: &mut |_, _| {},
                on_approval: approval_sink,
                steer,
                take_effort: None,
            },
            &mut on_session,
            enrich_events.then_some(&event_meta),
        );
        match result {
            Ok(outcome) => {
                let mut event = serde_json::json!({
                    "type": "result", "thread": self.conversation_id,
                    "text": &outcome.final_text, "usage": usage_json(outcome.usage.as_ref()),
                    "interrupted": outcome.interrupted,
                });
                if enrich_events {
                    event["task_id"] = serde_json::json!(event_meta.borrow().task_id);
                }
                wire.borrow_mut()(&event);
                Ok((outcome, reasoning))
            }
            Err(failure) => {
                let mut event = serde_json::json!({
                    "type": "error", "thread": self.conversation_id,
                    "message": &failure.message, "text": &failure.text,
                });
                if enrich_events {
                    event["task_id"] = serde_json::json!(event_meta.borrow().task_id);
                }
                wire.borrow_mut()(&event);
                Err(failure.message)
            }
        }
    }

    /// The shared task lifecycle: approvals and presentation are callbacks;
    /// accounting, persistence, cancellation cleanup and seed ownership live here.
    fn run_task_core(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
        callbacks: RunCallbacks<'_>,
        on_session: &mut dyn FnMut(Option<&str>),
        event_meta: Option<&std::cell::RefCell<EventMeta>>,
    ) -> Result<crate::agent::AgentOutcome, TaskFailure> {
        // the declared hard dependencies are re-proven at every task
        // boundary: a `/reload` that broke or removed one, or a required
        // plugin that died since, stops the task instead of letting the
        // round run without the surface the user called mandatory. The
        // marks come from startup and `/reload`, so nothing is re-read here.
        if let Err(reason) = self.extensions.ensure_required() {
            return Err(TaskFailure {
                message: reason,
                text: String::new(),
            });
        }
        let Some(model) = self.model.as_ref() else {
            return Err(TaskFailure {
                message: "No model configured. Use /model to pick one.".into(),
                text: String::new(),
            });
        };
        let opts = agent_opts(
            self.max_request_bytes,
            self.max_rounds,
            self.max_tokens,
            self.system.as_deref(),
            &self.cwd,
            self.stream,
            &self.compact,
            self.thinking.as_deref(),
            &self.extensions,
            &self.cache_key,
            self.cache_anchor(),
            self.cache_ttl,
        );
        let RunCallbacks {
            on_update,
            on_round_start: _,
            on_round_end: _, // run_task_core persists at its own round boundary
            on_approval,
            steer,
            mut take_effort,
        } = callbacks;
        let mut read_effort = || take_effort.as_mut().and_then(|take| take());
        // per-round state shared between the two callbacks: reasoning deltas
        // land through `record_update`, the round boundary consumes and
        // clears it. Interior mutability keeps both closures borrowable at
        // once (they are handed to `run_agent` together).
        let round_reasoning = std::cell::RefCell::new(String::new());
        let round_started = std::cell::Cell::new(std::time::Instant::now());
        let mut total = crate::core::http::Usage::default();
        let mut last_usage = None;
        // Usage emitted by any model call (main rounds, summarizers, helper
        // model_request rounds) since the last persisted round. A normal
        // round boundary consumes its own reported usage and attaches the
        // remaining auxiliary billing to that round; anything left after the
        // last round becomes an append-only usage-only turn.
        let pending_billing = std::cell::Cell::new(crate::core::http::Usage::default());
        let task_id = event_meta
            .and_then(|meta| meta.borrow().task_id.clone())
            .unwrap_or_else(crate::core::db::ulid);
        if let Some(meta) = event_meta {
            meta.borrow_mut().task_id = Some(task_id.clone());
        }
        let identity = TaskIdentity {
            task_id: Some(&task_id),
            model,
            cwd: &self.cwd,
            system: self.system.as_deref(),
            thinking: self.thinking.as_deref(),
        };
        on_session(self.conversation_id.as_deref());
        self.refresh_extension_context();
        let mut record_update = |update: AgentUpdate| {
            match &update {
                AgentUpdate::ReasoningDelta(text) => round_reasoning.borrow_mut().push_str(text),
                AgentUpdate::TurnEnd { usage: Some(usage) }
                | AgentUpdate::Compacted {
                    usage: Some(usage), ..
                } => {
                    total.add(*usage);
                    last_usage = Some(*usage);
                    let mut pending = pending_billing.get();
                    pending.add(*usage);
                    pending_billing.set(pending);
                }
                _ => {}
            }
            on_update(update);
        };
        let active_turn = std::cell::RefCell::new(None::<String>);
        let mut on_round_start = || {
            let id = crate::core::db::ulid();
            *active_turn.borrow_mut() = Some(id.clone());
            if let Some(meta) = event_meta {
                meta.borrow_mut().turn = Some(id);
            }
        };
        let mut on_round_end =
            |messages: &[crate::providers::Msg], usage: Option<crate::core::http::Usage>| {
                let created = self.conversation_id.is_none();
                let turn_id = active_turn.borrow_mut().take();
                let persisted_usage = combined_round_usage(usage, pending_billing.take());
                let turn_id = persist_round(
                    self.store.as_ref(),
                    &mut self.conversation_id,
                    &mut self.branch_parent,
                    &mut self.persist_error,
                    &identity,
                    turn_id.as_deref(),
                    messages,
                    persisted_usage,
                    &round_reasoning.borrow(),
                    round_started.get(),
                );
                self.last_turn = turn_id.clone();
                ensure_thread_lock(
                    self.store.as_ref(),
                    self.conversation_id.as_deref(),
                    &mut self.thread_lock,
                    &mut self.persist_error,
                );
                if created && self.conversation_id.is_some() {
                    on_session(self.conversation_id.as_deref());
                }
                // a first task's thread only exists now, and `agent_end`
                // fires inside the run right after this callback: publish the
                // id to the shared context here, not at task end
                self.extensions.set_context_thread(
                    self.conversation_id.as_deref(),
                    turn_id.as_deref(),
                    self.persist_error.as_deref(),
                );
                round_reasoning.borrow_mut().clear();
                round_started.set(std::time::Instant::now());
            };
        let result = run_agent(
            RunRequest {
                model,
                tools: &self.tools,
                prompt,
                attachments,
                seed: std::mem::take(&mut self.seed),
                opts: &opts,
            },
            RunCallbacks {
                on_update: &mut record_update,
                on_round_start: &mut on_round_start,
                on_round_end: &mut on_round_end,
                on_approval,
                steer,
                take_effort: Some(&mut read_effort),
            },
        );
        crate::core::http::clear_interrupt();
        // a helper round that finished after the loop's last drain still bills
        // to this task: its usage joins the leftover below, never the next task
        let late_helper = self.extensions.take_model_request_usage();
        if late_helper != crate::core::http::Usage::default() {
            total.add(late_helper);
            last_usage = Some(late_helper);
            let mut pending = pending_billing.get();
            pending.add(late_helper);
            pending_billing.set(pending);
            self.extensions.fire(
                "turn_end",
                &serde_json::json!({
                    "turn": null,
                    "usage": [late_helper.input, late_helper.output, late_helper.cached, late_helper.cached_write],
                }),
            );
        }
        self.usage.add(total);
        self.last_usage = last_usage;
        match result {
            Ok(mut outcome) => {
                let leftover = pending_billing.take();
                if leftover != crate::core::http::Usage::default() {
                    let created = self.conversation_id.is_none();
                    self.last_turn = persist_round(
                        self.store.as_ref(),
                        &mut self.conversation_id,
                        &mut self.branch_parent,
                        &mut self.persist_error,
                        &identity,
                        None,
                        &[],
                        Some(leftover),
                        "",
                        std::time::Instant::now(),
                    );
                    ensure_thread_lock(
                        self.store.as_ref(),
                        self.conversation_id.as_deref(),
                        &mut self.thread_lock,
                        &mut self.persist_error,
                    );
                    if created && self.conversation_id.is_some() {
                        on_session(self.conversation_id.as_deref());
                    }
                }
                self.context_marker = outcome.context_marker;
                self.seed = std::mem::take(&mut outcome.history);
                self.refresh_extension_context();
                Ok(outcome)
            }
            Err(failure) => {
                let turn_id = active_turn.borrow_mut().take();
                let persisted_usage = combined_round_usage(failure.usage, pending_billing.take());
                self.last_turn = persist_round(
                    self.store.as_ref(),
                    &mut self.conversation_id,
                    &mut self.branch_parent,
                    &mut self.persist_error,
                    &identity,
                    turn_id.as_deref(),
                    &failure.history[failure.round_start.min(failure.history.len())..],
                    persisted_usage,
                    &round_reasoning.borrow(),
                    round_started.get(),
                );
                ensure_thread_lock(
                    self.store.as_ref(),
                    self.conversation_id.as_deref(),
                    &mut self.thread_lock,
                    &mut self.persist_error,
                );
                self.context_marker = None;
                self.seed = failure.history;
                // the restored history makes this context the accurate one
                // for the next `call_tool` frame (a fresh thread id included)
                self.refresh_extension_context();
                Err(TaskFailure {
                    message: failure.message,
                    text: failure.final_text,
                })
            }
        }
    }
}

/// Presentation needs the received text on error; history stays in the session.
mod images;
mod persistence;
#[cfg(test)]
mod tests;

pub(crate) use images::budget_images;
#[allow(unused_imports)]
use persistence::stored_messages;
use persistence::{
    TaskFailure, TaskIdentity, emit_event, event_json, persist_round, session_json, usage_json,
};
pub use persistence::{rebuild_chain, rebuild_turns};
