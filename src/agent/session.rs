//! The agent session: one model + tools + accumulated history, driving
//! tasks and persisting turns. Shared by the one-shot CLI and the REPL.

use std::path::PathBuf;

use crate::agent::approval::{self, ApprovalConfig};
use crate::agent::compact::CompactConfig;
use crate::agent::{
    AgentOptions, AgentUpdate, ApprovalRequest, ApprovalResponse, RunCallbacks, RunRequest,
    run_agent,
};
use crate::core::threads::{self, StoredTurn};
use crate::providers::{Msg, ResolvedModel};

/// The one builder for the [`AgentOptions`] both `run_task` paths share.
/// It takes fields, not the session: a `&Session` borrow would live as
/// long as the returned hooks reference and lock out the `&mut self.seed`
/// and `&mut self.approval` the same call still needs, while disjoint
/// field borrows coexist with them.
#[allow(clippy::too_many_arguments)] // the fields are AgentOptions' own
fn agent_opts<'a>(
    max_request_bytes: usize,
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

/// Everything one agent task needs; the interactive REPL reuses this across
/// tasks, evolving `seed`/`conversation_id`/`approval` as it goes.
pub struct Session {
    /// The active model. None until `/login` or `/model` sets one: a fresh
    /// install has no stored default, and the REPL still has to open so those
    /// commands are reachable. `run_task` fails loudly while it is None.
    pub model: Option<ResolvedModel>,
    pub tools: Vec<Box<dyn crate::agent::tools::Tool>>,
    pub system: Option<String>,
    pub cwd: PathBuf,
    /// ceiling on one serialized request body; a gateway in front of the
    /// model may refuse far less than the provider documents
    pub max_request_bytes: usize,
    pub stream: bool,
    pub compact: CompactConfig,
    /// how long to ask the provider to hold this conversation's prompt-cache
    /// entries (`agent.cache_ttl`); None uses the provider's own default
    pub cache_ttl: Option<crate::providers::CacheTtl>,
    /// None when --no-session was asked: the flag's whole effect is that no
    /// store exists to write to
    pub store: Option<threads::Store>,
    pub approval: ApprovalConfig,
    pub conversation_id: Option<String>,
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
        let estimate = crate::agent::compact::estimate_tokens(&self.seed, None);
        // a resumed thread is priced against the model's real window when one
        // is recorded, else the configured fallback
        let trigger = crate::agent::compact::effective_trigger(
            self.compact.trigger_tokens,
            self.model.as_ref().and_then(|m| m.context_window),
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
        self.branch_parent = None;
        self.last_turn = None;
        self.usage = crate::core::http::Usage::default();
        self.last_usage = None;
        self.context_marker = None;
        self.refresh_extension_context();
    }

    /// One occupancy projection for terminal extensions and RPC clients.
    pub fn context_stats(&self) -> crate::agent::context::ContextStats {
        let tools: Vec<_> = self
            .tools
            .iter()
            .map(|tool| crate::providers::ToolDef {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters(),
            })
            .collect();
        crate::agent::context::measure(
            self.system.as_deref(),
            &tools,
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
        let rebuilt = rebuild_turns(turns)?;
        self.seed = rebuilt.messages;
        self.system = rebuilt.system;
        self.usage = rebuilt.usage;
        self.conversation_id = Some(cid.to_string());
        self.branch_parent = None;
        self.last_usage = None;
        self.context_marker = None;
        Ok(())
    }

    /// Switch the session's model (the `/model` command): re-resolve,
    /// keep history, rebuild the tool registry.
    pub fn switch_model(&mut self, qualified: &str) -> Result<(), String> {
        let model = crate::providers::resolve_model_by_id(qualified)?;
        self.model = Some(model);
        self.rebuild_tools();
        Ok(())
    }

    /// Rebuild the tool registry: built-ins plus extension-registered
    /// tools; called once at startup, and again on a model switch or
    /// `/reload`.
    pub fn rebuild_tools(&mut self) {
        let mut tools = crate::agent::tools::builtin_tools();
        self.extensions.mount_tools(&mut tools);
        self.tools = tools;
        self.context_marker = None;
    }

    /// Run one task against the accumulated history. Attachments ride the
    /// task's user message (multimodal input).
    pub fn run_task(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        if self.json {
            return self.run_task_json(prompt, attachments);
        }
        // no model yet: /login and /model configure one, but a task cannot
        // run without it
        let Some(model) = self.model.as_ref() else {
            return Err(
                "No model configured. Run /login to add a provider, then /model to pick one."
                    .to_string(),
            );
        };
        let model_id = model.model_id.clone();
        // the shared TaskView owns the answer stream, spinner, thinking
        // trace and footer (indent 2); tool chrome stays local
        // shared behind a RefCell so the approval callback can pause the
        // spinner before printing its banner (otherwise they race mid-line)
        let view = std::cell::RefCell::new(crate::term::render::TaskView::new(2, &model_id, true));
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
            let painted = lanes_painted.get();
            if painted == 0 {
                return;
            }
            let _guard = crate::theme::row_lock().lock();
            let c = crate::theme::cursor();
            // home the column too: `up` alone keeps it (mid-row after a
            // spinner frame), and a clear from column 20 would leave the
            // first 20 cells of the block's top row on screen
            eprint!("{}{}{}", c.up(painted), c.clear_line, c.clear_below());
            use std::io::Write;
            let _ = std::io::stderr().flush();
            lanes_painted.set(0);
        };
        let draw_lanes = |rows: &[(String, String)], lanes_painted: &std::cell::Cell<usize>| {
            if rows.is_empty() {
                return;
            }
            // one row-lock guard, one write, one flush per frame: an erase
            // pass followed by a repaint pass left a blank gap (and a window
            // where the spinner painted inside it), which read as flicker
            let _guard = crate::theme::row_lock().lock();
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
                            // the streamed line prints under the row lock —
                            // the spinner frame waits, then redraws on the
                            // fresh row below on its next tick, so the
                            // tool's clock runs for the whole call
                            let _guard = crate::theme::row_lock().lock();
                            eprint!("{}", crate::theme::cursor().clear_line);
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
                    summary,
                    is_error,
                    duration: _,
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
                AgentUpdate::Compacted { .. } => {
                    // settle the streaming partial line; auto-compaction is
                    // silent on the terminal
                    view.borrow_mut().pause();
                    // the next model round is awaited right after: spin, or
                    // the post-fold prefill reads as a hang
                    view.borrow_mut().resume_wait();
                }
                AgentUpdate::CompactStalled { reason } => {
                    // compaction is due and cannot run: the session keeps
                    // growing over the window, so the reason is the one thing
                    // the user needs (and the only place it is said)
                    view.borrow_mut().pause();
                    let p = crate::theme::err();
                    eprintln!(
                        "{}! compaction stalled: {reason} — the context stays over the window{}",
                        p.red, p.reset
                    );
                    view.borrow_mut().resume_wait();
                }
                AgentUpdate::StreamRecovered { chars, error } => {
                    // Only failures before any output can retry automatically.
                    debug_assert_eq!(chars, 0);
                    view.borrow_mut().pause();
                    let p = crate::theme::err();
                    let what = "no output received, retrying";
                    if crate::providers::is_truncation(&error) {
                        // the transport closed cleanly but the provider never
                        // said it was done: that is a warning about the answer
                        // on screen, not a failed link like a mid-stream drop
                        eprintln!("{}! {error}; {what}{}", p.red, p.reset);
                    } else {
                        eprintln!(
                            "{}{}stream dropped ({error}) — {what}{}",
                            p.dim,
                            crate::theme::NOTICE,
                            p.reset
                        );
                    }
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
        // the terminal has no live input surface mid-run (the KeyWatcher
        // swallows everything but the interrupt keys), so nothing can steer
        let mut no_steering = || None;
        // esc or ctrl-c during a running task requests a cooperative
        // interrupt; the watcher is paused around approval prompts, which
        // read the same stdin
        let mut watcher = crate::term::lineedit::KeyWatcher::start();
        let mut on_approval = |req: ApprovalRequest| {
            // keystrokes have no meaning while the watcher runs, so stopping
            // it just hands the terminal back to the approval prompt
            watcher.stop();
            // silence the spinner and close the thinking trace so the
            // banner lands on a clean line
            view.borrow_mut().pause();
            let answer = approval::prompt_approval(&req);
            if !matches!(answer, ApprovalResponse::Deny) {
                *approved_echo.borrow_mut() = Some((req.tool.to_string(), req.preview.to_string()));
            }
            watcher = crate::term::lineedit::KeyWatcher::start();
            answer
        };
        let result = self.run_task_core(
            prompt,
            attachments,
            RunCallbacks {
                on_update: &mut on_update,
                on_round_end: &mut |_, _| {},
                on_approval: &mut on_approval,
                steer: &mut no_steering,
            },
            &mut |_| {},
        );
        watcher.stop();
        // The input thread can observe one last key after core cleanup.
        crate::core::http::clear_interrupt();
        // an interrupted task may never see TurnEnd: flush any partial
        // markdown line here too (abort is idempotent)
        view.borrow_mut().abort();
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
            return Err(
                "No model configured. Run /login to add a provider, then /model to pick one."
                    .to_string(),
            );
        };
        if self.seed.is_empty() {
            return Err("nothing to compact (session too small)".to_string());
        }
        if matches!(self.seed.first(), Some(Msg::Summary { .. })) && self.seed.len() == 1 {
            return Err("already compacted".to_string());
        }
        let opts = agent_opts(
            self.max_request_bytes,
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
            model,
            cwd: &self.cwd,
            system: self.system.as_deref(),
        };
        let mut on_update = |u: AgentUpdate| match u {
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
        let result = result.map(|removed| {
            // the folded conversation is one round: the summary message plus
            // the kept tail, exactly the slice a resume rebuilds from
            persist_round(
                self.store.as_ref(),
                &mut self.conversation_id,
                &mut self.branch_parent,
                &mut self.persist_error,
                &identity,
                &self.seed,
                None,
                "",
                started,
            );
            let p = crate::theme::err();
            eprintln!(
                "{}compacted — {} messages folded into a summary{}",
                p.dim, removed, p.reset
            );
        });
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
        attachments: Vec<crate::providers::Attachment>,
        wire: &mut dyn FnMut(&serde_json::Value),
        approval_sink: &mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
        steer: &mut dyn FnMut() -> Option<(String, Vec<crate::providers::Attachment>)>,
    ) -> Result<(), String> {
        self.run_task_streamed(prompt, attachments, wire, approval_sink, steer)
            .map(|_| ())
    }

    /// The `--json` shape of [`Self::run_task_streamed`]: stdout events,
    /// the unattended-allow approval policy, no steering.
    fn run_task_json(
        &mut self,
        prompt: &str,
        attachments: Vec<crate::providers::Attachment>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        // --approval allow answers the ask-list prompt instead of failing
        // closed: a subagent child runs with stdin closed, and a hard deny
        // would just send the model looking for unlisted ways to do the same
        // thing. The hardcoded refusals never consult an approval prompt at
        // all, so they still deny under this flag.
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
            approval::prompt_approval(&req)
        };
        // a one-shot task has no input surface while it runs: nothing
        // can arrive to steer it
        let mut no_steering = || None;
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
        steer: &mut dyn FnMut() -> Option<(String, Vec<crate::providers::Attachment>)>,
    ) -> Result<(crate::agent::AgentOutcome, String), String> {
        // No KeyWatcher: stdin and approval delivery belong to the caller.
        let wire = std::cell::RefCell::new(wire);
        let cwd = self.cwd.clone();
        let mut reasoning = String::new();
        let mut on_update = |update: AgentUpdate| {
            if let AgentUpdate::ReasoningDelta(text) = &update {
                reasoning.push_str(text);
            }
            wire.borrow_mut()(&event_json(&update));
        };
        let mut on_session = |id: Option<&str>| {
            wire.borrow_mut()(&session_json(id, &cwd));
        };
        let result = self.run_task_core(
            prompt,
            attachments,
            RunCallbacks {
                on_update: &mut on_update,
                on_round_end: &mut |_, _| {},
                on_approval: approval_sink,
                steer,
            },
            &mut on_session,
        );
        match result {
            Ok(outcome) => {
                wire.borrow_mut()(&serde_json::json!({
                    "type": "result", "thread": self.conversation_id,
                    "text": &outcome.final_text, "usage": usage_json(outcome.usage.as_ref()),
                    "interrupted": outcome.interrupted,
                }));
                Ok((outcome, reasoning))
            }
            Err(failure) => {
                wire.borrow_mut()(&serde_json::json!({
                    "type": "error", "thread": self.conversation_id,
                    "message": &failure.message, "text": &failure.text,
                }));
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
    ) -> Result<crate::agent::AgentOutcome, TaskFailure> {
        let Some(model) = self.model.as_ref() else {
            return Err(TaskFailure {
                message:
                    "No model configured. Run /login to add a provider, then /model to pick one."
                        .into(),
                text: String::new(),
            });
        };
        let opts = agent_opts(
            self.max_request_bytes,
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
            on_round_end: _, // run_task_core persists at its own round boundary
            on_approval,
            steer,
        } = callbacks;
        // per-round state shared between the two callbacks: reasoning deltas
        // land through `record_update`, the round boundary consumes and
        // clears it. Interior mutability keeps both closures borrowable at
        // once (they are handed to `run_agent` together).
        let round_reasoning = std::cell::RefCell::new(String::new());
        let round_started = std::cell::Cell::new(std::time::Instant::now());
        let mut total = crate::core::http::Usage::default();
        let mut last_usage = None;
        let identity = TaskIdentity {
            model,
            cwd: &self.cwd,
            system: self.system.as_deref(),
        };
        on_session(self.conversation_id.as_deref());
        self.refresh_extension_context();
        let mut record_update = |update: AgentUpdate| {
            match &update {
                AgentUpdate::ReasoningDelta(text) => round_reasoning.borrow_mut().push_str(text),
                AgentUpdate::TurnEnd { usage: Some(usage) } => {
                    total.add(*usage);
                    last_usage = Some(*usage);
                }
                _ => {}
            }
            on_update(update);
        };
        let mut on_round_end =
            |messages: &[crate::providers::Msg], usage: Option<crate::core::http::Usage>| {
                let created = self.conversation_id.is_none();
                let turn_id = persist_round(
                    self.store.as_ref(),
                    &mut self.conversation_id,
                    &mut self.branch_parent,
                    &mut self.persist_error,
                    &identity,
                    messages,
                    usage,
                    &round_reasoning.borrow(),
                    round_started.get(),
                );
                self.last_turn = turn_id.clone();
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
            &mut self.approval,
            RunCallbacks {
                on_update: &mut record_update,
                on_round_end: &mut on_round_end,
                on_approval,
                steer,
            },
        );
        crate::core::http::clear_interrupt();
        self.usage.add(total);
        self.last_usage = last_usage;
        match result {
            Ok(mut outcome) => {
                self.context_marker = outcome.context_marker;
                self.seed = std::mem::take(&mut outcome.history);
                self.refresh_extension_context();
                Ok(outcome)
            }
            Err(failure) => {
                self.last_turn = persist_round(
                    self.store.as_ref(),
                    &mut self.conversation_id,
                    &mut self.branch_parent,
                    &mut self.persist_error,
                    &identity,
                    &failure.history[failure.round_start.min(failure.history.len())..],
                    failure.usage,
                    &round_reasoning.borrow(),
                    round_started.get(),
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
struct TaskFailure {
    message: String,
    text: String,
}

/// The per-task facts every round line carries.
struct TaskIdentity<'a> {
    model: &'a crate::providers::ResolvedModel,
    cwd: &'a std::path::Path,
    /// the assembled system prompt — stamped on the thread's first line only
    system: Option<&'a str>,
}

/// Append one agent round to the thread file. A round is the slice of
/// history one model call produced: the pending prompt, the assistant
/// message, its tool results. The trailing no-tool assistant doubles as the
/// line's `response`, exactly as the task-level turn did — a thread file is
/// still one `StoredTurn` JSON object per line, just at round granularity.
#[allow(clippy::too_many_arguments)]
fn persist_round(
    store: Option<&crate::core::threads::Store>,
    conversation_id: &mut Option<String>,
    branch_parent: &mut Option<String>,
    persist_error: &mut Option<String>,
    identity: &TaskIdentity<'_>,
    messages: &[Msg],
    usage: Option<crate::core::http::Usage>,
    reasoning: &str,
    started: std::time::Instant,
) -> Option<String> {
    let store = store?;
    if messages.is_empty() && usage.is_none() {
        return None;
    }
    // Only a text-only answer can live solely in response. Reasoning and
    // opaque state must keep their whole assistant message for replay.
    let ends_plain = matches!(messages.last(), Some(Msg::Assistant { tool_calls, reasoning: None, reasoning_meta: None, .. }) if tool_calls.is_empty());
    let stored_len = messages.len() - usize::from(ends_plain);
    let response = match messages.last() {
        Some(Msg::Assistant {
            text, tool_calls, ..
        }) if tool_calls.is_empty() => text.clone(),
        _ => String::new(),
    };
    // cwd rides in turn options as provenance so `yak logs` can show
    // and filter conversations by project directory
    let mut turn_options = identity.model.options.clone();
    turn_options.push(("cwd".to_string(), identity.cwd.display().to_string()));
    let attached: Vec<String> = messages
        .iter()
        .filter_map(|m| match m {
            Msg::User { attachments, .. } if !attachments.is_empty() => Some(
                attachments
                    .iter()
                    .map(|a| a.filename.clone().unwrap_or_else(|| a.mime_type.clone()))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            _ => None,
        })
        .collect();
    if !attached.is_empty() {
        turn_options.push(("attachments".to_string(), attached.join("; ")));
    }
    // the system prompt is the thread's head: stamp it on the first line
    // only, or every round line carries several KB of cached-prefix copy
    let system = conversation_id
        .is_none()
        .then_some(identity.system)
        .flatten()
        .map(str::to_string);
    // the round's user text is the line's prompt preview (empty on pure
    // tool rounds; the thread list scans back for the newest non-empty one)
    let prompt = messages
        .iter()
        .find_map(|m| match m {
            Msg::User { text, .. } if !text.is_empty() => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let turn = StoredTurn {
        v: crate::core::threads::THREAD_FORMAT_VERSION,
        id: crate::core::db::ulid(),
        // the tree edge: Some only on the first round after a /tree jump —
        // the rounds after it extend the new branch linearly
        parent: branch_parent.take(),
        ts: crate::core::db::now_turn_datetime(),
        mode: "agent".to_string(),
        model: identity.model.qualified_id(),
        cwd: Some(identity.cwd.display().to_string()),
        system,
        prompt,
        response,
        reasoning: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning.to_string())
        },
        usage: usage.map(crate::core::threads::TurnUsage::from),
        duration_ms: Some(started.elapsed().as_millis() as i64),
        options: turn_options,
        messages: stored_messages(&messages[..stored_len]),
    };
    let thread_id = match store.append_turn(conversation_id.as_deref(), &turn) {
        Ok(id) => id,
        Err(e) => {
            // sticky: the run continues in memory, but the banner and
            // /status keep saying the transcript is not being written
            eprintln!("Warning: {e}");
            *persist_error = Some(e);
            String::new()
        }
    };
    if conversation_id.is_none() && !thread_id.is_empty() {
        *conversation_id = Some(thread_id.clone());
    }
    (!thread_id.is_empty()).then_some(turn.id)
}
/// One event as the `--json` stream writes it. The mapping is a contract:
/// the field names are what supervising processes parse, so a new
/// [`AgentUpdate`] variant gets a new `type` rather than a reshuffle.
/// Public to the rpc mode, which emits the same shapes on its own wire.
pub(crate) fn event_json(u: &AgentUpdate) -> serde_json::Value {
    match u {
        AgentUpdate::Delta(text) => serde_json::json!({"type": "text", "text": text}),
        AgentUpdate::ReasoningDelta(text) => {
            serde_json::json!({"type": "reasoning", "text": text})
        }
        AgentUpdate::ToolStart {
            name,
            preview,
            diff,
        } => {
            let mut v = serde_json::json!({"type": "tool_start", "name": name, "preview": preview});
            if let Some(diff) = diff {
                v["diff"] = serde_json::json!(diff);
            }
            v
        }
        AgentUpdate::ToolLog(line) => serde_json::json!({"type": "tool_log", "line": line}),
        AgentUpdate::Lane { lane, text } => {
            serde_json::json!({"type": "lane", "lane": lane, "text": text})
        }
        AgentUpdate::ToolReceiving => serde_json::json!({"type": "tool_receiving"}),
        AgentUpdate::ToolEnd {
            summary,
            is_error,
            duration,
        } => serde_json::json!({
            "type": "tool_end",
            "summary": summary,
            "is_error": is_error,
            "durationMs": duration.as_millis() as u64
        }),
        AgentUpdate::TurnEnd { usage } => {
            serde_json::json!({"type": "turn_end", "usage": usage_json(usage.as_ref())})
        }
        AgentUpdate::Compacted { removed } => {
            serde_json::json!({"type": "compacted", "removed": removed})
        }
        AgentUpdate::Compacting => serde_json::json!({"type": "compacting"}),
        AgentUpdate::CompactStalled { reason } => {
            serde_json::json!({"type": "compact_stalled", "reason": reason})
        }
        AgentUpdate::StreamRecovered { chars, error } => {
            serde_json::json!({"type": "stream_recovered", "chars": chars, "error": error})
        }
        AgentUpdate::ToolResultsPruned { count } => {
            serde_json::json!({"type": "tool_results_pruned", "count": count})
        }
    }
}

/// One round's usage in the stream's shape; `null` when the provider reported
/// none (the field stays present so consumers never branch on its absence).
/// `input` is every prompt token the round sent, cached reads included, so the
/// two cache numbers are what a consumer prices: `cached` was read back,
/// `cached_write` was written into the provider's cache (Anthropic bills it;
/// the OpenAI-compatible wires keep no such count and report 0), and the rest
/// was billed at full price.
fn usage_json(usage: Option<&crate::core::http::Usage>) -> serde_json::Value {
    match usage {
        Some(u) => serde_json::json!({
            "input": u.input,
            "output": u.output,
            "cached": u.cached,
            "cached_write": u.cached_write,
        }),
        None => serde_json::Value::Null,
    }
}

/// The `session` event: the thread a caller can resume and the directory it
/// runs in. Emitted up front (the resumed id, or null for a fresh thread) and
/// again the moment a new thread's first round lands, so a supervisor always
/// learns the id it would pass to `--session`/`/resume`.
fn session_json(thread: Option<&str>, cwd: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "type": "session",
        "thread": thread,
        "cwd": cwd.display().to_string(),
    })
}

/// Write one event line and flush: consumers read the stream live, so a
/// buffered event would stall their progress display.
fn emit_event(event: &serde_json::Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

/// Stored turns keep provenance, not pixels: `threads/<id>.jsonl` would
/// otherwise hold every attachment of every round again — a handful of
/// screenshots grows a thread file into tens of MB — and `rehydrated` puts the
/// bytes back from their sources on resume.
fn stored_messages(msgs: &[Msg]) -> Vec<Msg> {
    msgs.iter()
        .map(|m| match m {
            Msg::User { text, attachments } => Msg::User {
                text: text.clone(),
                attachments: attachments.iter().map(|a| a.without_payload()).collect(),
            },
            Msg::ToolResult {
                call_id,
                name,
                content,
                error,
                attachments,
            } => Msg::ToolResult {
                call_id: call_id.clone(),
                name: name.clone(),
                content: content.clone(),
                error: *error,
                attachments: attachments.iter().map(|a| a.without_payload()).collect(),
            },
            other => other.clone(),
        })
        .collect()
}

/// The reverse for a resumed turn: reload payloads from their local sources,
/// keeping the record as stored when the bytes are gone — the adapters then
/// report the missing attachment to the model instead of sending an empty
/// block.
fn rehydrated(m: &Msg) -> Msg {
    let restore = |attachments: &[crate::providers::Attachment]| {
        attachments
            .iter()
            .map(|a| crate::core::attachments::reload(a).unwrap_or_else(|| a.clone()))
            .collect::<Vec<_>>()
    };
    match m {
        Msg::User { text, attachments } => Msg::User {
            text: text.clone(),
            attachments: restore(attachments),
        },
        Msg::ToolResult {
            call_id,
            name,
            content,
            error,
            attachments,
        } => Msg::ToolResult {
            call_id: call_id.clone(),
            name: name.clone(),
            content: content.clone(),
            error: *error,
            attachments: restore(attachments),
        },
        other => other.clone(),
    }
}

/// A thread read back for a resume.
pub struct Rebuilt {
    /// the wire-level history, ready to be a seed
    pub messages: Vec<Msg>,
    /// the original system prompt, from the first turn
    pub system: Option<String>,
    /// what the conversation has spent so far, per the transcript: a resumed
    /// session starts its totals here, so `/status` describes the conversation
    /// rather than the process that happened to reopen it
    pub usage: crate::core::http::Usage,
}

/// Rebuild a wire-level history (plus the original system prompt) from a
/// thread's stored turns — the thread's *active branch*: turns hang off a
/// `/tree` jump's abandoned siblings too, and only the chain from the last
/// line back to the root is the conversation (see
/// `threads::chain_indices`). On a linear thread that chain is every turn,
/// so old threads rebuild exactly as before. The messages *are* `Msg` —
/// the thread stores the same struct the request carries — so the walk
/// only filters empty user turns and restores the final assistant answer,
/// which the store pops out of `messages` and keeps as the turn's
/// `response` field. The first turn's system is the prompt; later
/// `Summary` messages are compaction summaries. A broken `parent` edge
/// fails loudly instead of resuming the wrong branch.
pub fn rebuild_turns(turns: &[StoredTurn]) -> Result<Rebuilt, String> {
    let chain = crate::core::threads::chain_indices(turns, turns.len().saturating_sub(1))?;
    rebuild_chain(turns, &chain)
}

/// [`rebuild_turns` over an explicit chain](`chain_indices`): the chain's
/// turns root-first as indices into `turns`. A chain prefix is itself a
/// valid linear thread (each turn's parent is the line before it in the
/// prefix), which is exactly what a `/tree` jump replays.
pub fn rebuild_chain(turns: &[StoredTurn], chain: &[usize]) -> Result<Rebuilt, String> {
    let mut msgs: Vec<Msg> = Vec::new();
    let mut system: Option<String> = None;
    let mut usage = crate::core::http::Usage::default();
    for turn in chain.iter().map(|&i| &turns[i]) {
        if system.is_none() {
            system = turn.system.clone();
        }
        if let Some(u) = turn.usage {
            usage.add(u.into());
        }
        // a turn whose messages open on a compaction summary folds the
        // replay: the summary replaces everything replayed before it (the
        // dropped messages stay archived in their earlier lines — the file
        // is append-only, the *context* is what shrinks). The summary's own
        // turn carries the kept tail after it, so the replay continues from
        // it exactly where the conversation stood when the fold ran
        if matches!(turn.messages.first(), Some(Msg::Summary { .. })) && !turn.messages.is_empty() {
            msgs.clear();
        }
        for m in &turn.messages {
            // a user turn with neither text nor attachments carries nothing
            // into the request, so it never enters the replay
            if let Msg::User { text, attachments } = m
                && text.is_empty()
                && attachments.is_empty()
            {
                continue;
            }
            msgs.push(m.clone());
        }
        // A signed final assistant is retained whole; older/plain responses
        // live only in `response`. Do not duplicate an already kept answer.
        let legacy_thinking_only = turn.reasoning.as_ref().is_some_and(|text| !text.is_empty())
            && !turn
                .messages
                .iter()
                .any(|msg| matches!(msg, Msg::Assistant { .. }));
        if !turn.has_stored_response() && (!turn.response.is_empty() || legacy_thinking_only) {
            msgs.push(Msg::Assistant {
                text: turn.response.clone(),
                tool_calls: Vec::new(),
                reasoning: turn.reasoning.clone(),
                reasoning_meta: None,
                effort: None,
            });
        }
    }
    // Only the kept window is worth reading off disk: an older image rides as
    // provenance and the adapters render the missing payload as a note.
    let start = image_window_start(&msgs).unwrap_or(0);
    for m in &mut msgs[start..] {
        let restored = rehydrated(m);
        *m = restored;
    }
    Ok(Rebuilt {
        messages: msgs,
        system,
        usage,
    })
}

/// How many of the newest user turns keep their pixels on a replay. Every
/// image in the request is billed on every request, so a thread that once
/// carried screenshots would keep paying for them; older turns keep their
/// provenance and the adapters render the dropped payload as a note.
/// A second, parallel cap ages attachments out of the context prefix at
/// compaction time: `compact::KEEP_ATTACHMENT_MESSAGES` (per message, not
/// per user turn) — the two are separate budgets and stay in step only
/// by deliberate change, not by accident.
const IMAGE_TURNS_KEPT: usize = 2;
/// A recent turn can still contain a single huge screenshot. Keep a byte
/// ceiling as well as the turn window so one attachment cannot consume the
/// whole request budget.
const IMAGE_BYTES_KEPT: usize = 8 * 1024 * 1024;

/// Drop the pixels from images older than the newest `IMAGE_TURNS_KEPT` user
/// turns — from tool results too, since a screenshot can enter as a `read`
/// result and belongs to the turn it ran in.
pub(crate) fn budget_images(msgs: &mut [Msg]) {
    let start = image_window_start(msgs).unwrap_or(0);
    for m in &mut msgs[..start] {
        drop_images(m);
    }
    let mut remaining = IMAGE_BYTES_KEPT;
    for m in msgs[start..].iter_mut().rev() {
        let attachments = match m {
            Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => attachments,
            _ => continue,
        };
        for attachment in attachments.iter_mut().rev().filter(|a| a.is_image()) {
            let bytes = attachment.base64_data.len().saturating_mul(3) / 4;
            if bytes > remaining {
                attachment.base64_data.clear();
            } else {
                remaining -= bytes;
            }
        }
    }
}

/// Where the kept image window starts: the index of the `IMAGE_TURNS_KEPT`-th
/// newest user turn. The window is anchored to turns, not to image-carrying
/// turns — a lone screenshot must age out as the conversation moves on, or a
/// thread that ever carried one pays for it forever. `None` when the history
/// holds fewer user turns than the cap, so nothing is taken away.
fn image_window_start(msgs: &[Msg]) -> Option<usize> {
    // walk from the end; the cap-th newest user turn is where the window
    // opens, and fewer than `IMAGE_TURNS_KEPT` user turns keeps everything.
    // saturating, not `left -= 1`: a cap of 0 must mean "drop everything
    // from the first user turn", not a usize underflow wrapping huge
    let mut left = IMAGE_TURNS_KEPT;
    for (i, m) in msgs.iter().enumerate().rev() {
        if matches!(m, Msg::User { .. }) {
            left = left.saturating_sub(1);
            if left == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Leave an attachment's provenance and take only its pixels.
fn drop_images(m: &mut Msg) {
    let attachments = match m {
        Msg::User { attachments, .. } => attachments,
        Msg::ToolResult { attachments, .. } => attachments,
        _ => return,
    };
    for a in attachments.iter_mut().filter(|a| a.is_image()) {
        a.base64_data.clear();
    }
}

/// The extension host the session tests run under: an empty one, shared as a
/// leaked static. `Extensions::connect` would discover and spawn the *real*
/// `~/.yak/extensions` (discovery falls through to the user dir when the
/// scratch cwd carries none), so every round a mock-server test finishes
/// fires the user's actual desktop notifier. `agent/tests.rs` already runs
/// its loop tests under `Extensions::empty()`; these do the same.
#[cfg(test)]
fn test_extensions() -> &'static crate::agent::ext::Extensions {
    static E: std::sync::OnceLock<crate::agent::ext::Extensions> = std::sync::OnceLock::new();
    E.get_or_init(crate::agent::ext::Extensions::empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_final_answers_survive_persistence_without_duplicate_replay() {
        let dir = crate::core::testutil::scratch_path("signed-final");
        let mut session = tight_session(Vec::new());
        session.store = Some(threads::Store::open_path(&dir).unwrap());
        let messages = vec![
            Msg::user("hello"),
            Msg::Assistant {
                text: "answer".into(),
                tool_calls: vec![],
                reasoning: None,
                reasoning_meta: Some(
                    serde_json::json!({"gemini_model":"m", "gemini_parts":[{"text":"answer", "thoughtSignature":"opaque"}]}),
                ),
                effort: None,
            },
        ];
        persist_test_round(&mut session, &messages);
        let turns = session
            .store
            .as_ref()
            .unwrap()
            .read_thread(session.conversation_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(turns[0].response, "answer");
        assert_eq!(turns[0].messages, messages);
        assert_eq!(rebuild_turns(&turns).unwrap().messages, messages);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plain_reasoning_survives_persistence_and_resume() {
        for text in ["answer", ""] {
            let dir = crate::core::testutil::scratch_path("plain-reasoning");
            let mut session = tight_session(Vec::new());
            session.store = Some(threads::Store::open_path(&dir).unwrap());
            let messages = vec![
                Msg::user("go"),
                Msg::Assistant {
                    text: text.into(),
                    tool_calls: vec![],
                    reasoning: Some("plan".into()),
                    reasoning_meta: None,
                    effort: None,
                },
            ];
            persist_test_round(&mut session, &messages);
            let turns = session
                .store
                .as_ref()
                .unwrap()
                .read_thread(session.conversation_id.as_deref().unwrap())
                .unwrap();
            assert_eq!(rebuild_turns(&turns).unwrap().messages, messages);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn legacy_response_reasoning_is_restored_without_rewriting_the_thread() {
        for text in ["answer", ""] {
            let dir = crate::core::testutil::scratch_path("legacy-reasoning");
            let mut session = tight_session(Vec::new());
            session.store = Some(threads::Store::open_path(&dir).unwrap());
            persist_test_round(&mut session, &[Msg::user("go"), Msg::assistant(text)]);
            let mut turns = session
                .store
                .as_ref()
                .unwrap()
                .read_thread(session.conversation_id.as_deref().unwrap())
                .unwrap();
            turns[0].reasoning = Some("plan".into());
            let rebuilt = rebuild_turns(&turns).unwrap();
            assert!(
                matches!(rebuilt.messages.last(), Some(Msg::Assistant { text: restored, reasoning: Some(reasoning), .. }) if restored == text && reasoning == "plan")
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn failed_usage_fixture(
        recover: bool,
        with_partial: bool,
    ) -> (
        crate::core::http::Usage,
        Vec<StoredTurn>,
        Vec<serde_json::Value>,
    ) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let chunk = serde_json::json!({"choices": if with_partial { serde_json::json!([{"delta":{"content":"partial","reasoning_content":"plan"}}]) } else { serde_json::json!([]) }, "usage":{"prompt_tokens":40,"completion_tokens":5}});
            let partial = format!("data: {chunk}\n\n");
            let mut bodies = vec![if recover {
                partial.to_string()
            } else {
                format!("{partial}data: {{\"error\":{{\"message\":\"failed\"}}}}\n\n")
            }];
            if recover && !with_partial {
                bodies.push("data: {\"choices\":[{\"delta\":{\"content\":\"rest\"}}],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n".into());
            }
            for body in bodies {
                let (mut connection, _) = listener.accept().unwrap();
                read_request(&mut connection);
                write!(connection, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let dir = crate::core::testutil::scratch_path("failed-usage");
        let mut session = tight_session(Vec::new());
        session.model.as_mut().unwrap().base_url = format!("http://{address}");
        session.store = Some(threads::Store::open_path(&dir).unwrap());
        let mut events = Vec::new();
        let result = session.run_task_streamed(
            "go",
            vec![],
            &mut |event| events.push(event.clone()),
            &mut |_| ApprovalResponse::Deny,
            &mut || None,
        );
        assert_eq!(result.is_ok(), recover && !with_partial);
        server.join().unwrap();
        let turns = session
            .store
            .as_ref()
            .unwrap()
            .read_thread(session.conversation_id.as_deref().unwrap())
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
        (session.usage, turns, events)
    }

    #[test]
    fn failed_round_usage_reaches_the_session_thread_and_json_once() {
        let (usage, turns, events) = failed_usage_fixture(false, true);
        assert_eq!((usage.input, usage.output), (40, 5));
        assert_eq!(rebuild_turns(&turns).unwrap().usage, usage);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "turn_end")
                .count(),
            1
        );
        assert_eq!(events.last().unwrap()["text"], "partial");
    }

    #[test]
    fn a_dropped_partial_round_is_saved_and_counted_once() {
        let (usage, turns, events) = failed_usage_fixture(true, true);
        assert_eq!((usage.input, usage.output), (40, 5));
        assert_eq!(turns.len(), 1);
        assert_eq!(rebuild_turns(&turns).unwrap().usage, usage);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "turn_end")
                .count(),
            1
        );
    }

    #[test]
    fn usage_before_any_output_is_retained_across_a_retry() {
        let (usage, turns, _) = failed_usage_fixture(true, false);
        assert_eq!((usage.input, usage.output), (90, 12));
        assert_eq!(turns.len(), 2);
        assert_eq!(rebuild_turns(&turns).unwrap().usage, usage);
        let rebuilt = rebuild_turns(&turns).unwrap().messages;
        assert_eq!(
            rebuilt
                .iter()
                .filter(|msg| matches!(msg, Msg::User { .. }))
                .count(),
            1
        );
    }

    /// Drive `persist_round` the way the loop's `RoundEnd` arm does.
    fn persist_test_round(session: &mut Session, messages: &[Msg]) {
        persist_round(
            session.store.as_ref(),
            &mut session.conversation_id,
            &mut session.branch_parent,
            &mut session.persist_error,
            &TaskIdentity {
                model: session.model.as_ref().expect("test session has a model"),
                cwd: &session.cwd,
                system: session.system.as_deref(),
            },
            messages,
            None,
            "",
            std::time::Instant::now(),
        );
    }

    /// Read one mock-server request: past the request head plus its
    /// content-length body (the same reader `agent::tests` uses).
    fn read_request(c: &mut std::net::TcpStream) {
        crate::core::testutil::read_request(c)
    }

    /// A session with a tiny window, so a single stored result is over.
    fn tight_session(seed: Vec<Msg>) -> Session {
        Session {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            compact: CompactConfig {
                trigger_tokens: Some(4_000),
                keep_recent_tokens: 100,
            },
            cache_ttl: None,
            model: Some(crate::providers::ResolvedModel {
                provider_name: "mock".into(),
                kind: "openai-compat".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: None,
                model_id: "m".into(),
                context_window: Some(40_000),
                options: vec![],
            }),
            tools: Vec::new(),
            system: None,
            cwd: std::env::temp_dir(),
            stream: true,
            store: None,
            approval: crate::agent::approval::ApprovalConfig::default(),
            conversation_id: None,
            cache_key: "cache-test".to_string(),
            seed,
            context_marker: None,
            branch_parent: None,
            thinking: None,
            extensions: test_extensions().clone(),
            usage: crate::core::http::Usage::default(),
            last_usage: None,
            json: false,
            unattended_allow: false,
            persist_error: None,
            last_turn: None,
        }
    }

    #[test]
    fn occupancy_does_not_reuse_an_unrelated_billing_report() {
        let mut session = tight_session(vec![Msg::user("hello")]);
        session.system = Some("system instructions".into());
        session.last_usage = Some(crate::core::http::Usage {
            input: 999_999,
            ..Default::default()
        });
        let stats = session.context_json();
        assert_eq!(stats["context"]["source"], "estimated");
        assert_eq!(stats["context_tokens"], stats["context"]["tokens"]);
        assert!(stats["context_tokens"].as_u64().unwrap() < 1000);
        assert_eq!(stats["context"]["window"], 40_000);
        assert_eq!(stats["context"]["compact_at"], 4_000);
    }

    #[test]
    fn rebuilding_tools_invalidates_occupancy_but_preserves_last_usage() {
        let mut session = tight_session(vec![Msg::user("hello")]);
        let usage = crate::core::http::Usage {
            input: 1000,
            output: 20,
            ..Default::default()
        };
        session.last_usage = Some(usage);
        session.context_marker = Some((1, usage));
        assert_eq!(session.context_stats().source, "provider_calibrated");
        session.rebuild_tools();
        assert_eq!(session.context_stats().source, "estimated");
        assert_eq!(session.last_usage, Some(usage));
    }

    #[test]
    fn clearing_a_session_discards_occupancy_calibration() {
        let mut session = tight_session(vec![Msg::user("hello")]);
        session.context_marker = Some((
            1,
            crate::core::http::Usage {
                input: 1000,
                ..Default::default()
            },
        ));
        session.clear();
        assert!(session.context_marker.is_none());
        assert_eq!(session.context_stats().source, "estimated");
        assert_eq!(session.context_stats().tokens, 0);
    }

    #[test]
    fn restoring_a_thread_replaces_branch_state_and_clears_last_usage() {
        let mut session = tight_session(vec![Msg::user("previous")]);
        session.conversation_id = Some("old".into());
        session.system = Some("old system".into());
        session.branch_parent = Some("old branch".into());
        session.context_marker = Some((
            1,
            crate::core::http::Usage {
                input: 999,
                ..Default::default()
            },
        ));
        session.last_usage = Some(crate::core::http::Usage {
            input: 999,
            ..Default::default()
        });
        let turn: StoredTurn = serde_json::from_value(serde_json::json!({
            "id": "root", "ts": "now", "mode": "agent", "model": "mock/m",
            "system": "restored system", "usage": [10, 2, 8, 0],
            "messages": [{"role": "user", "text": "restored"}], "response": "done"
        }))
        .unwrap();
        session.restore_thread("new", &[turn]).unwrap();
        assert_eq!(session.conversation_id.as_deref(), Some("new"));
        assert_eq!(session.system.as_deref(), Some("restored system"));
        assert_eq!(session.seed.len(), 2);
        assert!(matches!(&session.seed[0], Msg::User { text, .. } if text == "restored"));
        assert_eq!(session.usage.input, 10);
        assert_eq!(session.usage.cached, 8);
        assert!(session.branch_parent.is_none());
        assert!(session.last_usage.is_none());
        assert!(session.context_marker.is_none());
        assert_eq!(session.context_stats().source, "estimated");
    }

    #[test]
    fn a_broken_thread_does_not_replace_the_live_session() {
        let mut session = tight_session(vec![Msg::user("previous")]);
        session.conversation_id = Some("old".into());
        let turn: StoredTurn = serde_json::from_value(serde_json::json!({
            "id": "bad", "parent": "missing", "ts": "now", "mode": "agent", "model": "mock/m", "messages": []
        }))
        .unwrap();
        let root: StoredTurn = serde_json::from_value(serde_json::json!({
            "id": "root", "ts": "now", "mode": "agent", "model": "mock/m", "messages": []
        }))
        .unwrap();
        assert!(session.restore_thread("new", &[root, turn]).is_err());
        assert_eq!(session.conversation_id.as_deref(), Some("old"));
        assert!(matches!(&session.seed[0], Msg::User { text, .. } if text == "previous"));
    }

    fn assert_task_surfaces_match(fail: bool) {
        use std::io::Write;
        let mut previous = None;
        for json in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let chunk = serde_json::json!({
                    "choices": [{"delta": {"content": "received answer", "reasoning_content": "plan"}}],
                    "usage": {"prompt_tokens": 40, "completion_tokens": 5,
                        "prompt_tokens_details": {"cached_tokens": 32}}
                });
                let ending = if fail {
                    "data: {\"error\":{\"message\":\"failed\"}}\n\n"
                } else {
                    "data: [DONE]\n\n"
                };
                let body = format!("data: {chunk}\n\n{ending}");
                let (mut connection, _) = listener.accept().unwrap();
                read_request(&mut connection);
                write!(connection, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let dir = crate::core::testutil::scratch_dir("task-surfaces");
            let mut session = tight_session(Vec::new());
            session.cwd = dir.clone();
            session.model.as_mut().unwrap().base_url = format!("http://{address}");
            session.store = Some(threads::Store::open_path(&dir.join("threads")).unwrap());
            session.json = json;
            let result = session.run_task("go", vec![]);
            assert_eq!(result.is_err(), fail);
            server.join().unwrap();
            let turns = session
                .store
                .as_ref()
                .unwrap()
                .read_thread(session.conversation_id.as_deref().unwrap())
                .unwrap();
            assert_eq!(turns.len(), 1, "one persisted round on either surface");
            let rebuilt = rebuild_turns(&turns).unwrap();
            assert_eq!(rebuilt.messages, session.seed);
            assert_eq!(rebuilt.usage, session.usage);
            assert_eq!(
                (
                    session.usage.input,
                    session.usage.output,
                    session.usage.cached
                ),
                (40, 5, 32)
            );
            assert!(
                matches!(session.seed.last(), Some(Msg::Assistant { text, reasoning: Some(reasoning), .. })
                if text == "received answer" && reasoning == "plan")
            );
            let actual = (session.seed, session.usage, session.last_usage);
            if let Some(expected) = previous {
                assert_eq!(actual, expected);
            }
            previous = Some(actual);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn terminal_and_json_tasks_keep_identical_history_and_usage() {
        assert_task_surfaces_match(false);
    }

    #[test]
    fn terminal_and_json_failures_keep_identical_received_state() {
        assert_task_surfaces_match(true);
    }

    /// A session with no model — a bare interactive start on a fresh install —
    /// opens the REPL but cannot run a task: the failure names the commands
    /// that configure one instead of silently doing nothing.
    #[test]
    fn a_task_without_a_model_fails_loudly() {
        let mut session = tight_session(Vec::new());
        session.model = None;
        let err = match session.run_task("hello", Vec::new()) {
            Ok(_) => panic!("no model must refuse the task"),
            Err(e) => e,
        };
        assert!(err.contains("/login"), "the error points at /login: {err}");
    }

    /// A conversation carried into the next task names the cache anchor for
    /// it, so the first request of a REPL turn or a resume reads the history
    /// back instead of writing it again. A session with nothing carried has
    /// no anchor to name, and neither has one that just started over.
    #[test]
    fn a_carried_history_names_the_cache_anchor() {
        assert_eq!(tight_session(Vec::new()).cache_anchor(), None);
        let mut carried = tight_session(vec![Msg::user("hi"), Msg::assistant("ok")]);
        assert_eq!(carried.cache_anchor(), Some(2));
        carried.clear();
        assert_eq!(carried.cache_anchor(), None);
    }

    /// Resuming a thread that no longer fits projects its oversized results
    /// down once, before the first request — the loop must not have to cut
    /// them again on the first turn end (and say so every turn).
    #[test]
    fn a_resumed_seed_over_the_window_is_projected_down_once() {
        let mut session = tight_session(vec![
            Msg::user("read the log"),
            Msg::tool_result("1", "read", "z".repeat(40_000)),
        ]);
        session.prune_seed_to_fit();
        let content = match &session.seed[1] {
            Msg::ToolResult { content, .. } => content.clone(),
            _ => panic!("expected the tool result"),
        };
        assert!(
            content.contains("chars of the middle were cut"),
            "{content}"
        );
        assert!(
            content.starts_with(&"z".repeat(64)),
            "the head of the result is kept in context"
        );
        // already-projected: a second pass changes nothing at all
        let before = format!("{:?}", session.seed);
        session.prune_seed_to_fit();
        assert_eq!(format!("{:?}", session.seed), before);
    }

    /// A thread that fits is left exactly as loaded — the projection is a
    /// pressure measure, not a property of every resume.
    #[test]
    fn a_resumed_seed_under_the_window_is_left_alone() {
        let seed = vec![
            Msg::user("read the log"),
            Msg::tool_result("1", "read", "q".repeat(40_000)),
        ];
        let mut session = tight_session(seed.clone());
        session.compact = CompactConfig {
            trigger_tokens: Some(128_000),
            keep_recent_tokens: 32_000,
        };
        session.prune_seed_to_fit();
        assert_eq!(session.seed, seed);
    }

    /// A tool round followed by a plain answer writes one thread line per
    /// round, and the rebuilt history is the exact wire conversation — the
    /// crash-safety property: every completed round is on disk the moment it
    /// ends, so a kill mid-task loses only the round in flight.
    #[test]
    fn a_multi_round_task_persists_one_line_per_round_and_resumes_whole() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        let server = std::thread::spawn(move || {
            use std::io::Write as _;
            for conn in listener.incoming().flatten() {
                let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut c = conn;
                read_request(&mut c);
                let sse = if n == 0 {
                    // round 1: a tool call
                    let call = serde_json::json!({
                        "choices": [{
                            "index": 0,
                            "delta": {"tool_calls": [{
                                "index": 0,
                                "id": "c1",
                                "function": {"name": "ls", "arguments": "{\"path\": \".\"}"}
                            }]},
                            "finish_reason": null
                        }]
                    });
                    let done = serde_json::json!({
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                    });
                    format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n")
                } else {
                    // round 2: the plain answer ends the task
                    let done = serde_json::json!({
                        "choices": [{
                            "index": 0,
                            "delta": {"content": "all done"},
                            "finish_reason": "stop"
                        }]
                    });
                    format!("data: {done}\n\ndata: [DONE]\n\n")
                };
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{sse}",
                        sse.len()
                    )
                    .as_bytes(),
                );
                if n >= 1 {
                    break;
                }
            }
        });
        let dir = crate::core::testutil::scratch_path("round-persist");
        let store = threads::Store::open_path(&dir).unwrap();
        let mut session = Session {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            compact: CompactConfig::default(),
            cache_ttl: None,
            model: Some(crate::providers::ResolvedModel {
                provider_name: "mock".into(),
                kind: "openai-compat".into(),
                base_url: format!("http://127.0.0.1:{port}/v1"),
                api_key: None,
                model_id: "m".into(),
                context_window: Some(40_000),
                options: vec![],
            }),
            tools: vec![],
            system: None,
            cwd: dir.clone(),
            stream: true,
            store: Some(store),
            approval: crate::agent::approval::ApprovalConfig::default(),
            conversation_id: None,
            context_marker: None,
            cache_key: "round-persist".to_string(),
            seed: Vec::new(),
            branch_parent: None,
            thinking: None,
            extensions: test_extensions().clone(),
            usage: crate::core::http::Usage::default(),
            last_usage: None,
            // the --json driver: identical loop and persistence, without the
            // KeyWatcher (whose blocking stdin read has no terminal here)
            json: true,
            unattended_allow: false,
            persist_error: None,
            last_turn: None,
        };
        let (_outcome, _) = session
            .run_task("list the files", vec![])
            .expect("the task completes");
        server.join().unwrap();

        // one line per round: the tool round and the answer round
        let cid = session.conversation_id.clone().expect("thread created");
        let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
        assert_eq!(turns.len(), 2, "one StoredTurn line per agent round");
        assert_eq!(turns[0].messages.len(), 3, "prompt, tool call, result");
        assert_eq!(turns[0].response, "", "the tool round has no answer");
        assert_eq!(
            turns[1].response, "all done",
            "the answer is the last line's response"
        );
        assert_eq!(
            turns[1].messages.len(),
            0,
            "the plain answer rides the response field"
        );

        // the rebuilt history is the exact wire conversation the seed now holds
        let rebuilt = rebuild_turns(&turns).expect("the chain holds");
        assert_eq!(rebuilt.messages, session.seed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A first task's thread id exists only once its first round persists,
    /// and `agent_end` fires inside the run right after that round: the
    /// round boundary publishes the id to the shared context, so the event
    /// frame a subscriber records carries it instead of the `null` the task
    /// started with.
    #[cfg(unix)]
    #[test]
    fn the_first_persisted_round_publishes_the_thread_before_agent_end() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            use std::io::Write as _;
            let Ok((mut c, _)) = listener.accept() else {
                return;
            };
            read_request(&mut c);
            let done = serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": "all done"},
                    "finish_reason": "stop"
                }]
            });
            let sse = format!("data: {done}\n\ndata: [DONE]\n\n");
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{sse}",
                    sse.len()
                )
                .as_bytes(),
            );
        });
        let dir = crate::core::testutil::scratch_dir("round-context");
        let frame_path = dir.join("agent-end.json");
        let body = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"events":["agent_end"]}}}}\n' "$id"
      ;;
    *agent_end*)
      printf '%s\n' "$line" > "{}"
      ;;
    *)
      printf '{{"id":%s,"result":null}}\n' "$id"
      ;;
  esac
done
"#,
            frame_path.display()
        );
        let context = crate::agent::ext::test_host_context();
        let extensions = crate::agent::ext::Extensions {
            context: std::sync::Arc::clone(&context),
            exts: vec![crate::agent::ext::tests::connect_stub_ctx(
                &crate::agent::ext::tests::write_stub_extension("ctx_watch", &body),
                context,
            )],
            script_tools: Vec::new(),
        };
        let mut session = Session {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            compact: CompactConfig::default(),
            cache_ttl: None,
            model: Some(crate::providers::ResolvedModel {
                provider_name: "mock".into(),
                kind: "openai-compat".into(),
                base_url: format!("http://127.0.0.1:{port}/v1"),
                api_key: None,
                model_id: "m".into(),
                context_window: Some(40_000),
                options: vec![],
            }),
            tools: vec![],
            system: None,
            cwd: dir.clone(),
            stream: true,
            store: Some(threads::Store::open_path(&dir).unwrap()),
            approval: crate::agent::approval::ApprovalConfig::default(),
            conversation_id: None,
            context_marker: None,
            cache_key: "round-context".to_string(),
            seed: Vec::new(),
            branch_parent: None,
            thinking: None,
            extensions,
            usage: crate::core::http::Usage::default(),
            last_usage: None,
            json: true,
            unattended_allow: false,
            persist_error: None,
            last_turn: None,
        };
        session.tools = crate::agent::tools::builtin_tools();
        session
            .run_task("hello", vec![])
            .expect("the task completes");
        server.join().unwrap();
        let cid = session.conversation_id.clone().expect("thread created");
        // `agent_end` is an observational emit: the writer thread reaches the
        // stub after the run returns, so poll for the frame it records
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut recorded = None;
        while std::time::Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&frame_path)
                && let Ok(frame) = serde_json::from_str::<serde_json::Value>(text.trim())
            {
                recorded = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let frame = recorded.expect("the agent_end frame reaches the subscriber");
        assert_eq!(frame["name"], "agent_end", "{frame}");
        assert_eq!(frame["context"]["tools"], 4);
        assert_eq!(frame["context"]["qualified_model"], "mock/m");
        assert_eq!(
            frame["context"]["tool_names"],
            serde_json::json!(["read", "write", "edit", "bash"])
        );
        assert_eq!(
            frame["context"]["thread"],
            serde_json::json!(cid),
            "the first round's id is live before the event: {frame}"
        );
        assert_eq!(
            session
                .store
                .as_ref()
                .unwrap()
                .read_thread(&cid)
                .unwrap()
                .len(),
            1,
            "the id the event carries is the persisted thread"
        );
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A jump arms the branch once: the next persisted round carries the
    /// picked turn's id as its parent, and the round after that is back to
    /// linear — a fork never rides two rounds, so an armed-but-failed
    /// round cannot fork off a turn that never reached the file.
    #[test]
    fn a_branch_parent_is_consumed_once() {
        let dir = crate::core::testutil::scratch_dir("branch-once");
        let store = threads::Store::open_path(&dir).unwrap();
        let turn = |id: &str, prompt: &str| StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: id.into(),
            parent: None,
            ts: "2026-08-23T01:00:00+00:00".into(),
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: None,
            prompt: prompt.into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![Msg::User {
                text: prompt.into(),
                attachments: Vec::new(),
            }],
        };
        let id = store.append_turn(None, &turn("t1", "one")).unwrap();
        // the jump's round: armed with the picked turn's id
        let mut parent = Some("t1".to_string());
        let mut cid = Some(id.clone());
        let mut persist_error = None;
        let model = crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: None,
            model_id: "m".into(),
            context_window: None,
            options: vec![],
        };
        persist_round(
            Some(&store),
            &mut cid,
            &mut parent,
            &mut persist_error,
            &TaskIdentity {
                model: &model,
                cwd: &dir,
                system: None,
            },
            &[Msg::User {
                text: "two".into(),
                attachments: Vec::new(),
            }],
            None,
            "",
            std::time::Instant::now(),
        );
        assert!(parent.is_none(), "the branch edge is spent on the round");
        let turns = store.read_thread(&id).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].parent.as_deref(), Some("t1"));
        // the round after that is a plain continuation: no edge left to spend
        store.append_turn(Some(&id), &turn("t3", "three")).unwrap();
        let turns = store.read_thread(&id).unwrap();
        assert_eq!(turns[2].parent, None, "only the jump's round branches");
        // and the active chain runs through the branch: t1, t2, t3
        let chain = crate::core::threads::chain_indices(&turns, turns.len() - 1).unwrap();
        assert_eq!(chain, vec![0, 1, 2]);
        let rebuilt = rebuild_chain(&turns, &chain).expect("the chain holds");
        assert_eq!(rebuilt.messages.len(), 3, "user, user, user replayed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The recorded effort level survives the store round-trip and the
    /// replay: the Responses wire rebuilds its `configuration_update` items
    /// from exactly this field, so losing it would silently bust the cache.
    #[test]
    fn a_replay_keeps_the_assistant_effort_for_the_cache_items() {
        let dir = crate::core::testutil::scratch_dir("replay-effort");
        let store = threads::Store::open_path(&dir).unwrap();
        let turn = StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: crate::core::db::ulid(),
            parent: None,
            ts: crate::core::db::now_turn_datetime(),
            mode: "agent".into(),
            model: "mock/m".into(),
            cwd: None,
            system: None,
            prompt: "go".into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![
                Msg::user("go"),
                Msg::Assistant {
                    text: String::new(),
                    tool_calls: vec![crate::providers::ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({"path": "x"}),
                    }],
                    reasoning: None,
                    reasoning_meta: None,
                    effort: Some("low".into()),
                },
                Msg::tool_result("c1", "read", "x"),
            ],
        };
        let cid = store.append_turn(None, &turn).unwrap();
        let turns = store.read_thread(&cid).unwrap();
        let rebuilt = rebuild_turns(&turns).unwrap();
        let effort = rebuilt.messages.iter().find_map(|m| match m {
            Msg::Assistant { effort, .. } => effort.clone(),
            _ => None,
        });
        assert_eq!(effort.as_deref(), Some("low"), "effort survives the store");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replaying an explicit chain prefix is what a `/tree` jump seeds the
    /// session with: the abandoned sibling never enters the wire history,
    /// even though it stays in the file.
    #[test]
    fn rebuild_chain_skips_the_abandoned_sibling() {
        let turn = |id: &str, prompt: &str, parent: Option<String>| StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: id.into(),
            parent,
            ts: "2026-08-23T01:00:00+00:00".into(),
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: Some("sys".into()),
            prompt: prompt.into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![Msg::User {
                text: prompt.into(),
                attachments: Vec::new(),
            }],
        };
        // root, abandoned tip, branch off root
        let turns = vec![
            turn("t1", "one", None),
            turn("t2", "two", None),
            turn("t3", "again", Some("t1".into())),
        ];
        let rebuilt = rebuild_chain(&turns, &[0, 2]).expect("the chain holds");
        assert_eq!(rebuilt.system.as_deref(), Some("sys"));
        let texts: Vec<&str> = rebuilt
            .messages
            .iter()
            .map(|m| match m {
                Msg::User { text, .. } => text.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            texts,
            vec!["one", "again"],
            "the sibling stays in the file, off the wire"
        );
        // and the thread's own active branch is the branch, not the sibling
        let rebuilt = rebuild_turns(&turns).expect("the chain holds");
        let texts: Vec<&str> = rebuilt
            .messages
            .iter()
            .map(|m| match m {
                Msg::User { text, .. } => text.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(texts, vec!["one", "again"]);
    }

    /// A turn whose messages open on a `Summary` folds the replay: the
    /// dropped prefix stays archived in its earlier lines, and the context
    /// resumes from the summary plus the tail that turn carries.
    #[test]
    fn a_summary_turn_folds_the_replayed_context() {
        let turn = |id: &str, prompt: &str, messages: Vec<Msg>| StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: id.into(),
            parent: None,
            ts: "2026-08-23T01:00:00+00:00".into(),
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: Some("sys".into()),
            prompt: prompt.into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages,
        };
        let user = |t: &str| Msg::User {
            text: t.into(),
            attachments: Vec::new(),
        };
        // two ordinary rounds, then a manual compaction line whose messages
        // are the summary plus the kept tail, then a round after it
        let turns = vec![
            turn("t1", "one", vec![user("one")]),
            turn("t2", "two", vec![user("two")]),
            turn(
                "t3",
                "",
                vec![
                    Msg::Summary {
                        text: "the fold".into(),
                    },
                    user("two"),
                ],
            ),
            turn("t4", "three", vec![user("three")]),
        ];
        let rebuilt = rebuild_turns(&turns).expect("the chain holds");
        let texts: Vec<&str> = rebuilt
            .messages
            .iter()
            .map(|m| match m {
                Msg::User { text, .. } => text.as_str(),
                Msg::Summary { .. } => "<summary>",
                _ => "",
            })
            .collect();
        assert_eq!(
            texts,
            vec!["<summary>", "two", "three"],
            "the folded prefix dropped off the replay, the tail survived"
        );
        // usage sums along the whole chain: a fold does not retract billing
        // already recorded on the dropped rounds
        assert_eq!(rebuilt.system.as_deref(), Some("sys"));
    }

    /// A round that failed late (stream drop after tool rounds) must still
    /// reach the thread file: `/resume` sees the work either way.
    #[test]
    fn a_failed_round_persists_its_tool_rounds() {
        let dir = crate::core::testutil::scratch_path("persist-fail");
        let store = threads::Store::open_path(&dir).unwrap();
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut session = Session {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            compact: CompactConfig::default(),
            cache_ttl: None,
            model: Some(crate::providers::ResolvedModel {
                provider_name: "mock".into(),
                kind: "openai-compat".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: None,
                model_id: "m".into(),
                context_window: Some(40_000),
                options: vec![],
            }),
            tools: Vec::new(),
            system: None,
            cwd: cwd.clone(),
            stream: true,
            store: Some(store),
            approval: crate::agent::approval::ApprovalConfig::default(),
            conversation_id: None,
            cache_key: "cache-test".to_string(),
            seed: Vec::new(),
            branch_parent: None,
            thinking: None,
            extensions: test_extensions().clone(),
            usage: crate::core::http::Usage::default(),
            last_usage: None,
            json: false,
            unattended_allow: false,
            persist_error: None,
            last_turn: None,
            context_marker: None,
        };
        let history = vec![
            Msg::user("write the docs"),
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![crate::providers::ToolCall {
                    id: "c1".into(),
                    name: "write".into(),
                    arguments: serde_json::json!({"path": "a.md", "content": "x"}),
                }],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::ToolResult {
                call_id: "c1".into(),
                name: "write".into(),
                content: "wrote 1 bytes to a.md".into(),
                error: None,
                attachments: Vec::new(),
            },
        ];
        // the round died here: no final answer, no usage — still persisted
        persist_test_round(&mut session, &history);
        let cid = session.conversation_id.clone().expect("thread created");
        let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].messages.len(), 3, "prompt, tool call, result");
        assert_eq!(turns[0].response, "");

        // an empty round records nothing
        persist_test_round(&mut session, &[]);
        let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
        assert_eq!(turns.len(), 1, "an empty round persists nothing");
        assert!(session.persist_error.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_persist_failure_is_kept_visible() {
        // an unreadable store location: the run continues, but the sticky
        // flag must say the transcript is not being written
        let dir = crate::core::testutil::scratch_path("persist-err");
        let store = threads::Store::open_path(&dir).unwrap();
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut session = Session {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            compact: CompactConfig::default(),
            cache_ttl: None,
            model: Some(crate::providers::ResolvedModel {
                provider_name: "mock".into(),
                kind: "openai-compat".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: None,
                model_id: "m".into(),
                context_window: Some(40_000),
                options: vec![],
            }),
            tools: Vec::new(),
            system: None,
            cwd: cwd.clone(),
            stream: true,
            store: Some(store),
            approval: crate::agent::approval::ApprovalConfig::default(),
            conversation_id: None,
            cache_key: "cache-test".to_string(),
            seed: Vec::new(),
            branch_parent: None,
            thinking: None,
            extensions: test_extensions().clone(),
            usage: crate::core::http::Usage::default(),
            last_usage: None,
            json: false,
            unattended_allow: false,
            persist_error: None,
            last_turn: None,
            context_marker: None,
        };
        // a store whose directory vanishes after opening: append_turn cannot
        // create the thread file (ENOENT), which is exactly the shape of a
        // disk-full / removed-mount failure at write time
        let bad = threads::Store::open_path(&cwd.join("blocked")).unwrap();
        std::fs::remove_dir(cwd.join("blocked")).unwrap();
        session.store = Some(bad);
        let history = vec![Msg::user("task")];
        persist_test_round(&mut session, &history);
        let e = session.persist_error.clone().expect("failure recorded");
        assert!(e.contains("cannot write"), "{e}");
        assert!(session.conversation_id.is_none(), "no thread was created");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attachments_keep_their_provenance_through_a_serde_round_trip() {
        // the stored shape *is* the wire shape: a thread file round-trips an
        // attachment's path/url (never the bare display filename as a path),
        // and the base64 payload rides along so a resume rebuilds the request
        for (path, url) in [
            (Some("/tmp/cam/2026/shot.png"), None),
            (None, Some("https://example.com/shot.png?token=1")),
        ] {
            let msg = crate::providers::Msg::user_with(
                "look",
                vec![crate::providers::Attachment {
                    mime_type: "image/png".into(),
                    base64_data: crate::b64::encode(b"pngbytes"),
                    filename: Some("shot.png".into()),
                    path: path.map(str::to_string),
                    url: url.map(str::to_string),
                }],
            );
            let line = serde_json::to_string(&msg).unwrap();
            let back: Msg = serde_json::from_str(&line).unwrap();
            assert_eq!(back, msg, "{line}");
        }
    }

    /// The stored line keeps the wire `role` tags and omits empty payload
    /// fields, so a thread file stays small and readable.
    #[test]
    fn a_stored_message_omits_empty_attachment_fields() {
        let msg = Msg::user("plain");
        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"role":"user","text":"plain","attachments":[]}"#
        );
        let msg = Msg::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "bytes".into(),
            error: None,
            attachments: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"role":"tool_result","call_id":"c1","name":"read","content":"bytes","error":null,"attachments":[]}"#
        );
    }

    #[test]
    fn a_failure_kind_round_trips_and_the_old_bool_still_reads() {
        let msg = Msg::ToolResult {
            call_id: "c1".into(),
            name: "bash".into(),
            content: "boom".into(),
            error: Some(crate::providers::ToolError::Denied),
            attachments: Vec::new(),
        };
        let line = serde_json::to_string(&msg).unwrap();
        assert!(line.contains(r#""error":"denied""#), "{line}");
        assert_eq!(serde_json::from_str::<Msg>(&line).unwrap(), msg);

        // threads written before the kinds carried a plain bool
        let legacy = r#"{"role":"tool_result","call_id":"c9","name":"bash",
            "content":"boom","is_error":true,"attachments":[]}"#;
        match serde_json::from_str::<Msg>(legacy).unwrap() {
            Msg::ToolResult { error, .. } => {
                assert_eq!(error, Some(crate::providers::ToolError::Failed))
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// A stored turn keeps provenance, not pixels: a thread file would
    /// otherwise hold every attachment of every round again.
    #[test]
    fn a_stored_turn_drops_payloads_and_keeps_their_source() {
        let msg = Msg::user_with(
            "look",
            vec![crate::providers::Attachment {
                mime_type: "image/png".into(),
                base64_data: "aGk=".into(),
                filename: Some("m05.png".into()),
                path: Some("/tmp/mg/m05.png".into()),
                url: None,
            }],
        );
        let line = serde_json::to_string(&stored_messages(&[msg])).unwrap();
        assert!(!line.contains("aGk="), "{line}");
        assert!(line.contains("m05.png"), "{line}");
        assert!(line.contains("/tmp/mg/m05.png"), "{line}");
    }

    /// Resume puts the payloads back from their local files; a source that is
    /// gone stays a record, which the adapters report to the model as a note.
    #[test]
    fn only_the_newest_image_turns_keep_their_pixels() {
        let image_turn = |text: &str| Msg::User {
            text: text.to_string(),
            attachments: vec![crate::core::attachments::from_bytes(
                Some("image/png"),
                vec![1, 2, 3],
            )],
        };
        let mut msgs = vec![
            image_turn("one"),
            Msg::assistant("ok".to_string()),
            image_turn("two"),
            image_turn("three"),
        ];
        budget_images(&mut msgs);
        let dropped = |m: &Msg| match m {
            Msg::User { attachments, .. } => attachments[0].base64_data.is_empty(),
            _ => panic!("not a user turn"),
        };
        assert!(dropped(&msgs[0]), "the oldest image rides as a note");
        assert!(!dropped(&msgs[2]), "the newest two keep their pixels");
        assert!(!dropped(&msgs[3]));
    }

    #[test]
    fn an_old_tool_results_images_are_budgeted_too() {
        let shot = || {
            vec![crate::core::attachments::from_bytes(
                Some("image/png"),
                vec![1, 2, 3],
            )]
        };
        let mut msgs = vec![
            Msg::User {
                text: "old".into(),
                attachments: shot(),
            },
            Msg::ToolResult {
                call_id: "1".into(),
                name: "read".into(),
                content: "shot".into(),
                error: None,
                attachments: shot(),
            },
            Msg::User {
                text: "middle".into(),
                attachments: shot(),
            },
            Msg::User {
                text: "new".into(),
                attachments: shot(),
            },
        ];
        budget_images(&mut msgs);
        let dropped = |m: &Msg| match m {
            Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => {
                attachments[0].base64_data.is_empty()
            }
            _ => panic!("not an image carrier"),
        };
        assert!(dropped(&msgs[0]), "the old turn's screenshot goes");
        assert!(dropped(&msgs[1]), "and the tool result that ran in it");
        assert!(!dropped(&msgs[2]), "the newest two keep their pixels");
        assert!(!dropped(&msgs[3]));
    }

    /// A screenshot that entered as a `read` result (auto-attach missed the
    /// path) must still age out; the window is anchored to user turns, not to
    /// turns that happen to carry an image.
    #[test]
    fn a_lone_tool_result_image_ages_out_with_the_turns() {
        let shot = || {
            vec![crate::core::attachments::from_bytes(
                Some("image/png"),
                vec![1, 2, 3],
            )]
        };
        let mut msgs = vec![
            Msg::User {
                text: "look at this".into(),
                attachments: Vec::new(),
            },
            Msg::assistant("reading".to_string()),
            Msg::ToolResult {
                call_id: "1".into(),
                name: "read".into(),
                content: "shot".into(),
                error: None,
                attachments: shot(),
            },
            Msg::assistant("there".to_string()),
            Msg::User {
                text: "first later turn".into(),
                attachments: Vec::new(),
            },
            Msg::User {
                text: "second later turn".into(),
                attachments: Vec::new(),
            },
        ];
        budget_images(&mut msgs);
        match &msgs[2] {
            Msg::ToolResult { attachments, .. } => assert!(
                attachments[0].base64_data.is_empty(),
                "the old tool-result screenshot goes"
            ),
            _ => panic!("not a tool result"),
        }
    }

    #[test]
    fn a_resume_only_reads_the_images_it_keeps() {
        let dir = crate::core::testutil::scratch_dir("rehydrate-window");
        let turn = |n: usize| {
            let file = dir.join(format!("shot{n}.png"));
            std::fs::write(&file, format!("bytes{n}")).unwrap();
            StoredTurn {
                v: crate::core::threads::THREAD_FORMAT_VERSION,
                id: format!("t{n}"),
                parent: None,
                ts: "2026-08-23T01:00:00+00:00".into(),
                mode: "agent".into(),
                model: "prov/m".into(),
                cwd: None,
                system: None,
                prompt: format!("look {n}"),
                response: String::new(),
                reasoning: None,
                usage: None,
                duration_ms: None,
                options: Vec::new(),
                messages: vec![Msg::user_with(
                    format!("look {n}").as_str(),
                    vec![crate::providers::Attachment {
                        mime_type: "image/png".into(),
                        base64_data: String::new(),
                        filename: None,
                        path: Some(file.display().to_string()),
                        url: None,
                    }],
                )],
            }
        };
        let msgs = rebuild_turns(&[turn(0), turn(1), turn(2)])
            .expect("linear thread")
            .messages;
        let payload = |i: usize| match &msgs[i] {
            Msg::User { attachments, .. } => attachments[0].base64_data.clone(),
            _ => panic!("expected the stored user message"),
        };
        assert!(
            payload(0).is_empty(),
            "the oldest image is not even read off disk"
        );
        assert_eq!(payload(1), crate::b64::encode(b"bytes1"));
        assert_eq!(payload(2), crate::b64::encode(b"bytes2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A resume starts the session's totals where the transcript left off, so
    /// the next `/status` describes the conversation rather than the process
    /// that happened to reopen it. Turns written before the cache split was
    /// kept contribute what they have and leave the cache at zero.
    #[test]
    fn a_replayed_thread_sums_the_usage_it_holds() {
        let turn = |id: &str, usage: Option<crate::core::threads::TurnUsage>| StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: id.into(),
            ts: "2026-08-23T01:00:00+00:00".into(),
            parent: None,
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: Some("sys".into()),
            prompt: "p".into(),
            response: String::new(),
            reasoning: None,
            usage,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![Msg::user("p")],
        };
        let rebuilt = rebuild_turns(&[
            turn(
                "t1",
                Some(crate::core::threads::TurnUsage {
                    input: 100,
                    output: 10,
                    cached: 80,
                    cached_write: 20,
                }),
            ),
            turn(
                "t2",
                Some(crate::core::threads::TurnUsage {
                    input: 50,
                    output: 5,
                    cached: 45,
                    cached_write: 0,
                }),
            ),
            // a turn with no usage report adds nothing at all
            turn("t3", None),
        ])
        .expect("linear");
        assert_eq!(
            rebuilt.usage,
            crate::core::http::Usage {
                input: 150,
                output: 15,
                cached: 125,
                cached_write: 20,
            }
        );
        assert_eq!(rebuilt.usage.cache_percent(), 83);
        assert_eq!(rebuilt.usage.write_percent(), 13);
    }

    #[test]
    fn resume_reloads_payloads_from_their_local_file() {
        let dir = crate::core::testutil::scratch_dir("rehydrate");
        let file = dir.join("m05.png");
        std::fs::write(&file, b"pngbytes").unwrap();
        let record = |path: Option<String>| crate::providers::Attachment {
            mime_type: "image/png".into(),
            base64_data: String::new(),
            filename: Some("m05.png".into()),
            path,
            url: None,
        };
        let turn = StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: "t1".into(),
            ts: "2026-08-23T01:00:00+00:00".into(),
            parent: None,
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: None,
            prompt: "look".into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![Msg::user_with(
                "look",
                vec![
                    record(Some(file.display().to_string())),
                    record(Some(dir.join("gone.png").display().to_string())),
                    record(None),
                ],
            )],
        };
        let msgs = rebuild_turns(&[turn]).expect("linear").messages;
        let Msg::User { attachments, .. } = &msgs[0] else {
            panic!("expected the stored user message")
        };
        assert_eq!(attachments[0].base64_data, crate::b64::encode(b"pngbytes"));
        assert!(attachments[1].base64_data.is_empty());
        assert!(attachments[2].base64_data.is_empty());
    }

    #[test]
    fn rebuild_thread_restores_final_response_and_attachments() {
        let dir = crate::core::testutil::scratch_path("rebuild");
        let store = threads::Store::open_path(&dir).unwrap();

        // user (with attachment) → assistant tool_call → tool result (with
        // attachment) → final plain assistant, stored only as `response`
        let turn = StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: "t1".into(),
            ts: "2026-08-23T01:00:00+00:00".into(),
            parent: None,
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: Some("sys".into()),
            prompt: "look at this".into(),
            response: "it is a cat".into(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![
                Msg::user_with(
                    "look at this",
                    vec![crate::providers::Attachment {
                        mime_type: "image/png".into(),
                        base64_data: "aGk=".into(),
                        filename: None,
                        path: None,
                        url: None,
                    }],
                ),
                Msg::Assistant {
                    text: String::new(),
                    tool_calls: vec![crate::providers::ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({"path": "a.png"}),
                    }],
                    reasoning: None,
                    reasoning_meta: None,
                    effort: None,
                },
                Msg::ToolResult {
                    call_id: "c1".into(),
                    name: "read".into(),
                    content: "bytes".into(),
                    error: None,
                    attachments: vec![crate::providers::Attachment {
                        mime_type: "image/png".into(),
                        base64_data: "aGk=".into(),
                        filename: None,
                        path: Some("a.png".into()),
                        url: None,
                    }],
                },
            ],
        };
        store.append_turn(Some("th1"), &turn).unwrap();

        let turns = store.read_thread("th1").unwrap();
        let rebuilt = rebuild_turns(&turns).expect("linear");
        let (msgs, system) = (rebuilt.messages, rebuilt.system);
        assert_eq!(system.as_deref(), Some("sys"));
        assert_eq!(msgs.len(), 4);
        match &msgs[0] {
            Msg::User { text, attachments } => {
                assert_eq!(text, "look at this");
                assert_eq!(attachments[0].base64_data, "aGk=");
            }
            _ => panic!("expected user"),
        }
        match &msgs[2] {
            Msg::ToolResult {
                call_id,
                attachments,
                ..
            } => {
                assert_eq!(call_id, "c1");
                assert_eq!(attachments[0].base64_data, "aGk=");
            }
            _ => panic!("expected tool result"),
        }
        match &msgs[3] {
            Msg::Assistant {
                text, tool_calls, ..
            } => {
                assert_eq!(text, "it is a cat");
                assert!(tool_calls.is_empty());
            }
            _ => panic!("expected final assistant"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged thread must fail the resume loudly (the caller propagates
    /// `read_thread`'s error) instead of silently rebuilding an empty
    /// history and continuing as if nothing was lost.
    #[test]
    fn a_damaged_thread_fails_the_rebuild_instead_of_emptying_it() {
        let dir = crate::core::testutil::scratch_path("damaged");
        let store = threads::Store::open_path(&dir).unwrap();
        let turn = StoredTurn {
            v: crate::core::threads::THREAD_FORMAT_VERSION,
            id: "t1".into(),
            ts: "2026-08-23T01:00:00+00:00".into(),
            parent: None,
            mode: "agent".into(),
            model: "prov/m".into(),
            cwd: None,
            system: None,
            prompt: "hello".into(),
            response: "hi".into(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![],
        };
        store.append_turn(Some("th1"), &turn).unwrap();
        // corrupt the middle: a non-JSON line with a valid one after it
        // (a lone bad tail is the bounded torn-tail repair, not damage)
        let path = dir.join("th1.jsonl");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("not json at all\n");
        text.push_str(&serde_json::to_string(&turn).unwrap());
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        let err = store.read_thread("th1").unwrap_err();
        assert!(err.contains("corrupt turn"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_event_names_the_thread_and_the_directory() {
        let resumed = session_json(Some("01m5bz"), std::path::Path::new("/p/a"));
        assert_eq!(resumed["type"], "session");
        assert_eq!(resumed["thread"], "01m5bz");
        assert_eq!(resumed["cwd"], "/p/a");
        // a fresh thread has no id yet: the field stays present as null, so
        // a consumer never branches on its absence
        let fresh = session_json(None, std::path::Path::new("/p/a"));
        assert!(fresh["thread"].is_null());
    }

    #[test]
    fn json_events_name_every_update() {
        use serde_json::json;
        let cases: Vec<(AgentUpdate, serde_json::Value)> = vec![
            (
                AgentUpdate::Delta("hi".into()),
                json!({"type": "text", "text": "hi"}),
            ),
            (
                AgentUpdate::ReasoningDelta("why".into()),
                json!({"type": "reasoning", "text": "why"}),
            ),
            (
                AgentUpdate::ToolStart {
                    name: "bash".into(),
                    preview: "$ ls".into(),
                    diff: None,
                },
                json!({"type": "tool_start", "name": "bash", "preview": "$ ls"}),
            ),
            (
                AgentUpdate::ToolStart {
                    name: "edit".into(),
                    preview: "src/x.rs".into(),
                    diff: Some("-a\n+b".into()),
                },
                json!({"type": "tool_start", "name": "edit", "preview": "src/x.rs", "diff": "-a\n+b"}),
            ),
            (
                AgentUpdate::ToolLog("[exit 1]".into()),
                json!({"type": "tool_log", "line": "[exit 1]"}),
            ),
            (
                AgentUpdate::Lane {
                    lane: "1/2 coder".into(),
                    text: "bash: cargo test".into(),
                },
                json!({"type": "lane", "lane": "1/2 coder", "text": "bash: cargo test"}),
            ),
            (
                AgentUpdate::ToolReceiving,
                json!({"type": "tool_receiving"}),
            ),
            (
                AgentUpdate::ToolEnd {
                    summary: "ok".into(),
                    is_error: false,
                    duration: std::time::Duration::from_millis(1500),
                },
                json!({"type": "tool_end", "summary": "ok", "is_error": false, "durationMs": 1500}),
            ),
            (
                AgentUpdate::TurnEnd {
                    usage: Some(crate::core::http::Usage {
                        input: 10,
                        output: 2,
                        cached: 8,
                        cached_write: 1,
                    }),
                },
                json!({"type": "turn_end", "usage":
                    {"input": 10, "output": 2, "cached": 8, "cached_write": 1}}),
            ),
            // a round without a usage report keeps the key, as null
            (
                AgentUpdate::TurnEnd { usage: None },
                json!({"type": "turn_end", "usage": null}),
            ),
            (AgentUpdate::Compacting, json!({"type": "compacting"})),
            (
                AgentUpdate::Compacted { removed: 12 },
                json!({"type": "compacted", "removed": 12}),
            ),
            (
                AgentUpdate::CompactStalled {
                    reason: "the summarizer returned nothing".into(),
                },
                json!({"type": "compact_stalled", "reason": "the summarizer returned nothing"}),
            ),
            (
                AgentUpdate::StreamRecovered {
                    chars: 40,
                    error: "closed".into(),
                },
                json!({"type": "stream_recovered", "chars": 40, "error": "closed"}),
            ),
            (
                AgentUpdate::ToolResultsPruned { count: 2 },
                json!({"type": "tool_results_pruned", "count": 2}),
            ),
        ];
        for (update, want) in cases {
            assert_eq!(event_json(&update), want, "for {want}");
        }
    }

    #[test]
    fn every_event_line_is_one_json_object() {
        // the stream's whole contract: no embedded newlines, so a consumer
        // can split stdout on '\n' and parse each line
        let line = event_json(&AgentUpdate::Delta("a\nb".into())).to_string();
        assert_eq!(line.matches('\n').count(), 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap()["text"],
            "a\nb"
        );
    }
}
