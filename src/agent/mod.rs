//! Agent primitives: the built-in tools, approval, and the agent loop
//! driving `yak agent`. The conversation model it speaks (`Msg`, `ToolDef`,
//! `ToolCall`) lives in `providers` — see `providers/mod.rs`.

pub mod approval;
pub mod compact;
pub mod context;
pub mod ext;
pub mod names;
pub mod repl;
pub mod session;
pub mod settings;
pub mod system_prompt;
pub mod thread_prefs;
pub mod tools;

use crate::agent::ext::Extensions;
use crate::core::http::{StopReason, Usage};
use crate::providers::{Msg, PromptInput, ToolCall, ToolCallAccumulator, ToolDef};
use serde_json::json;

/// Progress events surfaced by the loop; `yak agent` renders these as text
/// or JSONL (with --json) depending on the entry point.
pub enum AgentUpdate {
    Delta(String),
    ReasoningDelta(String),
    ToolStart {
        call_id: String,
        name: String,
        preview: String,
        /// optional change preview (edit/write diffs) printed under the
        /// action line
        diff: Option<String>,
    },
    /// a live output line from the running tool (bash stdout)
    ToolLog(String),
    /// a named one-line status row an extension rewrites as its work moves
    /// (parallel subagents each own one); rendered in place, never persisted
    Lane {
        lane: String,
        text: String,
    },
    /// the model is streaming a tool call's arguments in; the spinner shows
    /// a plain "running" status while it arrives
    ToolReceiving,
    ToolEnd {
        call_id: String,
        summary: String,
        is_error: bool,
        /// measured wall-clock duration of the execution (the `durationMs`):
        /// rendered as a dim `Took 1.2s` line and carried on the `--json`
        /// `tool_end` event
        duration: std::time::Duration,
        /// images the call produced (payload stripped: a supervising process
        /// reads the path), so the `tool_end` event names what the model got
        /// beside a text-only summary
        attachments: Vec<crate::providers::Attachment>,
    },
    TurnEnd {
        usage: Option<Usage>,
    },
    /// history prefix is about to be replaced by a compaction summary: the
    /// summarize call that follows is model work the task waits out, so the
    /// wait surfaces instead of reading as a hung terminal
    Compacting,
    /// history prefix was replaced by a compaction summary; `usage` is the
    /// summarizer's own model call when one ran
    Compacted {
        removed: usize,
        usage: Option<Usage>,
    },
    /// compaction was due and could not be applied: the session keeps growing
    /// over the window, and that must not happen silently
    CompactStalled {
        reason: String,
    },
    /// a dropped stream is resent unchanged: nothing the user acts on was
    /// received. `chars` counts thinking that was received and discarded —
    /// 0 when the cut came before any byte of the answer (bounded per run)
    StreamRecovered {
        chars: usize,
        error: String,
    },
    /// a stream dropped after answer text began: the partial answer is kept
    /// as a real assistant message and the run continues from it with a
    /// continuation turn. `chars` is the kept answer's length (bounded per
    /// run)
    StreamContinued {
        chars: usize,
        error: String,
    },
    /// oversized tool results were replaced by head+marker+tail views to
    /// relieve context pressure (the full text stays in the session log)
    ToolResultsPruned {
        count: usize,
    },
}

/// What the UI answered to an approval request.
#[derive(Debug, PartialEq)]
pub enum ApprovalResponse {
    Allow,
    /// allow this tool for the rest of the session
    AllowSession,
    Deny,
}

/// An approval prompt for one gated tool call.
pub struct ApprovalRequest<'a> {
    /// the model's id for the tool call awaiting approval
    pub call_id: &'a str,
    /// read, write or exec (the tier the call was gated at)
    pub tier: &'a str,
    pub tool: &'a str,
    pub preview: &'a str,
    /// optional change preview (edit/write diffs) shown under the action line
    pub diff: Option<&'a str>,
    pub reason: &'a str,
    /// the gate rule the command matched, when one did — highlighted
    /// in the prompt so the dangerous word is the first thing read
    pub pattern: Option<&'a str>,
}

pub struct AgentOptions<'a> {
    pub system: Option<&'a str>,
    pub cwd: std::path::PathBuf,
    /// ceiling on one serialized request body, in bytes
    /// (`agent.max_request_bytes`); a gateway in front of the model may
    /// refuse far less than the provider itself documents
    pub max_request_bytes: usize,
    /// hard cap on model rounds for this run (`agent.max_rounds` or
    /// `--max-rounds`); None keeps the built-in 500-round cap
    pub max_rounds: Option<usize>,
    /// hard cap on cumulative input+output tokens for this run
    /// (`agent.max_tokens`); None = no token budget
    pub max_tokens: Option<u64>,
    pub stream: bool,
    /// enable compaction with this configuration; None disables it
    pub compact: Option<compact::CompactConfig>,
    /// reasoning effort level; None sends no parameter
    pub reasoning: Option<String>,
    /// the extension host; event hooks fire at turn and tool boundaries.
    /// An empty host (nothing discovered) fires none and mounts nothing.
    pub hooks: &'a crate::agent::ext::Extensions,
    /// opaque id sent with every request so a multi-replica gateway routes
    /// one conversation to the same backend; automatic prefix caching is
    /// per-replica, so without it a round-robin hop re-bills the whole
    /// prompt. None for a one-shot call with no stable conversation.
    pub cache_key: Option<&'a str>,
    /// how much of `seed` the previous request in this conversation already
    /// carried, as a prefix length (see `PromptInput::cache_anchor`). None
    /// opens a conversation. A run seeded from a resumed thread or from the
    /// previous task of a REPL session otherwise carries only the moving-tip
    /// breakpoint on its first request, and a provider that reads its cache
    /// back by prefix finds nothing above it — the whole history is written
    /// at cache-write price at the start of every task instead of read back.
    pub cache_anchor: Option<usize>,
    /// how long the provider should hold its cache entry, for the wires that
    /// take one (`agent.cache_ttl`); None leaves the provider's own default
    pub cache_ttl: Option<crate::providers::CacheTtl>,
}

pub struct AgentOutcome {
    /// full wire-level conversation (user, assistant with tool calls,
    /// results). `Session::run_task` takes this over into its seed — by the
    /// time callers see the outcome it reads empty.
    pub history: Vec<Msg>,
    /// final assistant text ("" if the run ended mid-tools)
    pub final_text: String,
    pub usage: Option<Usage>,
    /// The last valid provider sample and the history prefix it covers.
    pub context_marker: Option<(usize, Usage)>,
    /// the user interrupted the run (ctrl-c); partial history is kept
    pub interrupted: bool,
}

/// A provider-level failure: the error plus everything already sent, so the
/// caller's session survives without having cloned the history up front.
/// `final_text` is the last completed answer (or the partial one a dropped
/// stream left behind), kept for the persisted turn.
#[derive(Debug)]
pub struct AgentFailure {
    pub message: String,
    pub history: Vec<Msg>,
    pub final_text: String,
    /// where the failed round's own messages start: every earlier round was
    /// already persisted at its `on_round_end` callback, so this is the
    /// only slice a failure still has to write
    pub round_start: usize,
    /// Usage already reported for the failed round, if any.
    pub usage: Option<Usage>,
}

/// One run's inputs: the model, the tool set, the prompt and the seed
/// history. Grouped so a call site reads as what the run *is*, and the loop
/// keeps a short signature.
pub struct RunRequest<'a> {
    pub model: &'a crate::providers::ResolvedModel,
    pub tools: &'a [Box<dyn tools::Tool>],
    pub prompt: &'a str,
    pub attachments: Vec<crate::providers::Attachment>,
    pub seed: Vec<Msg>,
    pub opts: &'a AgentOptions<'a>,
}

/// Steering is inspected without consuming it before starting a tool,
/// drained before a request, and atomically closed at an answer boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerPoint {
    Probe,
    Drain,
    Finish,
}

pub type SteeringMessage = (String, Vec<crate::providers::Attachment>);

pub enum SteerResult {
    Empty,
    Pending,
    Messages(Vec<SteeringMessage>),
}

impl SteerResult {
    fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
            || matches!(self, Self::Messages(messages) if !messages.is_empty())
    }
}

/// Keep every received instruction and attachment in submission order in the
/// next user prompt. Any earlier pending input is retained ahead of updates.
fn append_steering(pending: &mut Option<Msg>, result: SteerResult) -> bool {
    let SteerResult::Messages(messages) = result else {
        return false;
    };
    if messages.is_empty() {
        return false;
    }
    for (text, attachments) in messages {
        match pending.as_mut() {
            Some(Msg::User {
                text: previous,
                attachments: existing,
            }) => {
                if !previous.is_empty() {
                    previous.push_str("\n\n");
                }
                previous.push_str(&text);
                existing.extend(attachments);
            }
            _ => *pending = Some(Msg::user_with(text, attachments)),
        }
    }
    true
}

fn notify_input(opts: &AgentOptions<'_>, text: &str, attachments: &[crate::providers::Attachment]) {
    let mut input_payload = json!({
        "text": text,
        "attachments": attachments.iter().map(|a| json!({
            "path": a.path, "url": a.url, "mime_type": a.mime_type,
        })).collect::<Vec<_>>(),
        "cwd": opts.cwd.display().to_string(),
    });
    if crate::term::focus_known() {
        input_payload["focused"] = json!(crate::term::focused());
    }
    opts.hooks.fire("input", &input_payload);
}

/// The two callbacks the loop reports through: chrome updates and approval
/// questions.
pub struct RunCallbacks<'a> {
    pub on_update: &'a mut dyn FnMut(AgentUpdate),
    /// the start of one model round, before its first event: the session
    /// preallocates the turn id this round will persist under, so live
    /// events and the stored transcript share the same stable identifier.
    /// Called once per loop iteration; a round that persists more than once
    /// receives a fresh id on its next iteration.
    pub on_round_start: &'a mut dyn FnMut(),
    /// a round boundary: the history slice this round added and the round's
    /// usage. The session persists here (at each round boundary, not at task
    /// end, so a crash loses only the round in flight). The borrow avoids
    /// the whole-history deep copy the old `RoundEnd` event carried every
    /// round. Internal: nothing renders for it and the `--json` stream does
    /// not emit it.
    pub on_round_end: &'a mut dyn FnMut(&[Msg], Option<Usage>),
    pub on_approval: &'a mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
    /// Read all steering submitted by the user at a safe boundary. `Finish`
    /// closes acceptance only when no messages are available. `Probe` never
    /// consumes a message and lets the loop avoid stale unstarted calls.
    pub steer: &'a mut dyn FnMut(SteerPoint) -> SteerResult,
    /// Optional local control, sampled immediately before a model request.
    pub take_effort: Option<&'a mut dyn FnMut() -> Option<Option<String>>>,
}

/// The cache anchor a run starts its first round from: the caller's, when it
/// names a prefix this history actually has. A caller counts the seed before
/// the loop projects it down (a resume prunes oversized results), so the
/// number it holds can be out of range — dropped rather than trusted, since a
/// marker past the tip would only be a breakpoint nothing can match.
fn usable_anchor(anchor: Option<usize>, history_len: usize) -> Option<usize> {
    anchor.filter(|n| *n > 0 && *n <= history_len)
}

/// Run the agent loop: stream an assistant response, execute its tool calls,
/// feed results back, repeat until the model stops calling tools or the turn
/// budget hits. Tool errors become error results (data, not failure); only
/// provider errors abort with Err, carrying the partial history so the
/// session survives without a defensive clone.
pub fn run_agent(req: RunRequest<'_>, cb: RunCallbacks<'_>) -> Result<AgentOutcome, AgentFailure> {
    let RunRequest {
        model,
        tools,
        prompt,
        attachments,
        seed,
        opts,
    } = req;
    let RunCallbacks {
        on_update,
        on_round_start,
        on_round_end,
        on_approval,
        steer,
        mut take_effort,
    } = cb;
    let mut reasoning = opts.reasoning.clone();
    let mut tool_defs: Vec<ToolDef> = Vec::with_capacity(tools.len());
    tool_defs.extend(
        tools
            .iter()
            .map(|t| ToolDef {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect::<Vec<_>>(),
    );

    let request_overhead = crate::agent::context::request_overhead(opts.system, &tool_defs);
    let mut history: Vec<Msg> = seed;
    // where the round in flight starts: everything from here on is the round
    // the next `on_round_end` reports. Assigned fresh after the loop-top
    // compaction check (a rebuild shifts every index); the recovery and
    // overflow paths keep their pushes inside the round they belong to.
    let mut round_start;
    let mut pending: Option<Msg> = Some(Msg::user_with(prompt, attachments));
    let last_usage = std::cell::Cell::new(None);
    // the usage marker carried across turns: the provider's reported count
    // covers `history[..covered]`, so per-round estimates (the compaction
    // gate) only price the tail instead of rescanning the whole history each
    // round (O(n²) over a long task). Reset to None wherever history is
    // rebuilt (a compaction) so indices stay honest.
    let mut usage_marker: Option<(usize, Usage)> = None;
    // Automatic compaction cooldown and the once-per-run stall notice.
    let mut compact_stalled = CompactRetry::default();
    // background pre-summary started before the trigger is crossed
    let mut background_summary: Option<compact::BackgroundSummary> = None;
    // how many times a refused request was answered with a fresh compaction:
    // bounded, so a provider that refuses everything ends the run
    const MAX_OVERFLOW_COMPACTIONS: usize = 2;
    let mut overflow_compactions = 0usize;
    let mut reuse_request_context = false;
    // set when a replacement compaction (an extension's `compact` reply) ends
    // the task: the loop reports the final round and breaks without a round
    let mut skip_round = false;
    let mut pending_steering = false;
    // a caller continuing a conversation (a resumed thread, the next task of a
    // REPL session) names the seed here, so the first request of the task
    // carries a second breakpoint on a prefix the provider still holds;
    // without it the moving tip alone re-writes the whole history at
    // cache-write price. Set after each completed round (the request's whole
    // conversation is what the next one extends) and cleared wherever history
    // is edited in place, so a provider reading its own cache back never sees
    // a prefix that was rewritten under it.
    let mut cache_stable: Option<usize> = usable_anchor(opts.cache_anchor, history.len());
    let mut final_text = String::new();
    // answer text kept from dropped streams earlier in this run: the final
    // text of a continued task is the whole answer, not its last segment
    let mut continued_prefix = String::new();
    let mut interrupted = false;
    // Stream failures before any output may retry unchanged. Bound these
    // separately from transport retries so an empty stream cannot loop.
    let mut recoveries = 0;
    const MAX_STREAM_RECOVERIES: usize = 5;
    // Thinking alone (no answer text, no tool call) is resent too, but
    // tighter: the reasoning phase is the expensive part to redo, and a
    // gateway that always cuts it would otherwise run to the same cap.
    let mut reasoning_recoveries = 0;
    const MAX_REASONING_RECOVERIES: usize = 2;
    // A cut after answer text began continues from the kept partial answer
    // instead of stopping the task; bounded so a gateway that cuts every
    // few seconds still ends the run with the partial output preserved.
    let mut partial_continues = 0;
    const MAX_PARTIAL_CONTINUES: usize = 2;
    const CONTINUATION_NOTE: &str = "The connection dropped mid-answer. Continue exactly where \
         the previous message stopped; do not repeat what was already written.";

    opts.hooks.fire(
        "agent_start",
        &json!({
            "cwd": opts.cwd.display().to_string(),
            "task": prompt,
            "model": model.qualified_id(),
        }),
    );
    // the hard cap on model rounds: enough for any real task, small enough
    // that a model stuck repeating itself cannot burn tokens forever;
    // `agent.max_rounds` / `--max-rounds` lowers or raises it
    const DEFAULT_MAX_ROUNDS: usize = 500;
    let max_rounds = opts.max_rounds.unwrap_or(DEFAULT_MAX_ROUNDS);
    // cumulative input+output tokens this run has been billed for: the
    // configured `agent.max_tokens` budget stops the loop at the same
    // boundary as the round cap, after the completed round is persisted
    let mut run_tokens: u64 = 0;
    let mut turn = 0;
    // Compaction summarizer calls are model work too: their usage rides the
    // `Compacted` update, and the wrapper below folds it into the budget,
    // last-usage and turn_end hook exactly once per emitted fold.
    let compaction_tokens = std::cell::Cell::new(0u64);
    let current_turn = std::cell::Cell::new(0usize);
    let mut emit = |update: AgentUpdate| {
        if let AgentUpdate::Compacted {
            usage: Some(usage), ..
        } = &update
        {
            compaction_tokens.set(compaction_tokens.get() + usage.input + usage.output);
            last_usage.set(Some(*usage));
            opts.hooks.fire(
                "turn_end",
                &json!({
                    "turn": current_turn.get(),
                    "usage": json!([
                        usage.input,
                        usage.output,
                        usage.cached,
                        usage.cached_write
                    ]),
                }),
            );
        }
        on_update(update);
    };
    let on_update: &mut dyn FnMut(AgentUpdate) = &mut emit;
    loop {
        turn += 1;
        if pending.is_none() {
            pending_steering = false;
        }
        current_turn.set(turn);
        drain_model_request_usage(opts.hooks, on_update, &mut run_tokens, &last_usage, turn);
        if turn > max_rounds {
            // every completed round was already persisted at its round boundary;
            // the empty slice from here persists nothing on top
            drain_background_usage(&mut background_summary, on_update);
            let round_start = history.len();
            if pending_steering && let Some(input) = pending.take() {
                history.push(input);
            }
            return Err(AgentFailure {
                message: format!(
                    "run stopped at the {max_rounds}-round limit without finishing; the model \
                     appears to be looping. Every completed round is saved — resume the \
                     thread with a sharper instruction, or split the task"
                ),
                history,
                final_text,
                round_start,
                usage: None,
            });
        }
        let spent_tokens = run_tokens + compaction_tokens.get();
        if let Some(limit) = opts.max_tokens
            && spent_tokens >= limit
        {
            drain_background_usage(&mut background_summary, on_update);
            let round_start = history.len();
            if pending_steering && let Some(input) = pending.take() {
                history.push(input);
            }
            return Err(AgentFailure {
                message: format!(
                    "run stopped at the {limit}-token budget (agent.max_tokens) after \
                     {spent_tokens} tokens; every completed round is saved — raise the budget \
                     or split the task"
                ),
                history,
                final_text,
                round_start,
                usage: None,
            });
        }
        // Catch messages that arrived after the preceding tool/answer
        // boundary, including those submitted during initial setup.
        if !crate::core::http::interrupted() {
            pending_steering |= append_steering(&mut pending, steer(SteerPoint::Drain));
        }
        // one persisted turn per loop iteration: allocate its id before any
        // round event can stream, so live and stored identities agree
        on_round_start();
        opts.hooks.fire("turn_start", &json!({"turn": turn}));
        if let Some(Msg::User { text, attachments }) = pending.as_ref() {
            notify_input(opts, text, attachments);
        }

        // An overflow retry keeps the pending input, including its collected
        // context. Poll again only after that input has been consumed.
        let context = if std::mem::take(&mut reuse_request_context) {
            Ok(Vec::new())
        } else {
            opts.hooks.before_request(turn)
        };
        match context {
            Ok(blocks) if !blocks.is_empty() => {
                let context = blocks.join("\n\n");
                match pending.as_mut() {
                    Some(Msg::User { text, .. }) => {
                        text.push_str("\n\n");
                        text.push_str(&context);
                    }
                    _ => pending = Some(Msg::user_with(context, Vec::new())),
                }
            }
            Ok(_) => {}
            Err(message) => {
                drain_model_request_usage(
                    opts.hooks,
                    on_update,
                    &mut run_tokens,
                    &last_usage,
                    turn,
                );
                drain_background_usage(&mut background_summary, on_update);
                let round_start = history.len();
                if let Some(input) = pending.take() {
                    history.push(input);
                }
                return Err(AgentFailure {
                    message: format!("before_request hook failed: {message}"),
                    history,
                    final_text,
                    round_start,
                    usage: None,
                });
            }
        }

        drain_model_request_usage(opts.hooks, on_update, &mut run_tokens, &last_usage, turn);
        // Under real pressure rewrite the stale prefix before the compaction
        // check (see `price_and_rewrite`).
        // Every image in the request is billed every round, so only the newest
        // image turns keep their pixels — including anything a tool result
        // added mid-run.
        let images_changed = crate::agent::session::budget_images(&mut history);
        // the trigger is window-anchored, never a running count: it cannot
        // change across the run, so it is resolved fresh at each use from the
        // config and the model's window, with no cache to keep honest
        let cfg_now = opts.compact.clone();
        let rewrite = price_and_rewrite(
            &mut history,
            &mut usage_marker,
            pending.as_ref(),
            request_overhead,
            cfg_now.as_ref(),
            model.context_window,
            on_update,
        );
        note_prefix_changes(
            images_changed,
            &rewrite,
            &mut cache_stable,
            &mut background_summary,
        );
        // the pre-request compaction check: a session
        // that was interrupted — or resumed — over its window is compacted
        // before this request goes out, so ctrl-c cannot skip the gate the way
        // a check that only runs after a completed turn can.
        {
            let mut sink = StallSink::new(&mut compact_stalled, on_update);
            let mut ch = CompactHooks {
                hooks: opts.hooks,
                skip_round: &mut skip_round,
                reason: "trigger",
                focus: None,
            };
            let after = maybe_compact_with_estimate(
                model,
                &mut history,
                usage_marker,
                cfg_now.as_ref(),
                cache_stable,
                rewrite.estimate,
                pending.as_ref(),
                request_overhead,
                &mut sink,
                &mut ch,
                &mut background_summary,
            );
            usage_marker = after.usage_marker;
            cache_stable = after.cache_stable;
        }
        drain_model_request_usage(opts.hooks, on_update, &mut run_tokens, &last_usage, turn);
        // a replacement compaction already ended the task: the summary is the
        // last word, no model call follows it. The rebuilt history — the
        // summary plus the kept tail — is the turn's own content, so it all
        // persists: a resume folds the replay at the summary, and the history
        // the session carries into the next task stays whole.
        if skip_round {
            if let Some(Msg::Summary { text }) = history.first() {
                final_text = text.clone();
            }
            on_round_end(&history, None);
            if !crate::core::http::interrupted()
                && turn < max_rounds
                && (pending_steering || append_steering(&mut pending, steer(SteerPoint::Finish)))
            {
                skip_round = false;
                pending_steering = true;
                continue;
            }
            break;
        }
        // the round boundary: a compaction above may have rebuilt the
        // history, so the slice the next `on_round_end` reports starts here
        round_start = history.len();
        // the system prompt stays byte-identical every round: it is the head
        // of the request, and providers cache by input prefix (DeepSeek
        // context caching, Anthropic prompt caching), so any per-turn suffix
        // here re-bills the whole history at cache-miss price
        if !crate::core::http::interrupted() {
            let incoming = steer(SteerPoint::Drain);
            if let SteerResult::Messages(messages) = &incoming {
                for (text, attachments) in messages {
                    notify_input(opts, text, attachments);
                }
            }
            pending_steering |= append_steering(&mut pending, incoming);
        }
        let (pending_prompt, pending_attachments): (&str, &[crate::providers::Attachment]) =
            match pending.as_ref() {
                Some(Msg::User { text, attachments }) => (text.as_str(), attachments.as_slice()),
                _ => ("", &[]),
            };
        let has_pending = pending.is_some();
        if let Some(level) = take_effort.as_mut().and_then(|take| take()) {
            reasoning = level;
            opts.hooks.set_context_thinking(reasoning.as_deref());
        }
        let input = PromptInput {
            max_request_bytes: opts.max_request_bytes,
            system: opts.system,
            history: &history,
            prompt: pending_prompt,
            attachments: pending_attachments,
            tools: &tool_defs,
            reasoning: reasoning.as_deref(),
            cache_anchor: cache_stable,
            cache_key: opts.cache_key,
            cache_ttl: opts.cache_ttl,
        };

        let mut round = stream_round(model, &input, opts.stream, on_update);
        if let Some(e) = round.error.take() {
            // Count the failed attempt once using only reported values.
            if round.usage.is_some() {
                last_usage.set(round.usage);
                on_update(AgentUpdate::TurnEnd { usage: round.usage });
            }
            if let Some(u) = round.usage {
                run_tokens += u.input + u.output;
            }
            if crate::core::http::interrupted() {
                interrupted = true;
                // keep the interrupted round's own messages: the pending
                // prompt and any partial answer already streamed, so /resume
                // starts from what was actually said instead of a gap the
                // transcript never recorded (the network-drop recovery below
                // keeps partial output the same way).
                if has_pending {
                    history.push(pending.take().expect("checked above"));
                }
                if round.has_output() {
                    final_text = format!("{continued_prefix}{}", round.text);
                    round.keep_partial(&mut history, reasoning.clone());
                }
                on_round_end(&history[round_start..], round.usage);
                break;
            }
            // The provider refusing a prompt that does not fit its window is
            // the one authoritative statement about it there is: compact the
            // history now, whatever the trigger says, and retry the round.
            // Bounded: a provider that refuses everything ends the run
            // instead of looping.
            if !round.has_output()
                && overflow_compactions < MAX_OVERFLOW_COMPACTIONS
                && crate::core::http::context_overflow(&e)
                && let Some(cfg) = cfg_now.as_ref()
            {
                let mut sink = StallSink::new(&mut compact_stalled, on_update);
                let mut ch = CompactHooks {
                    hooks: opts.hooks,
                    skip_round: &mut skip_round,
                    reason: "overflow",
                    focus: None,
                };
                if force_compact(
                    model,
                    &mut history,
                    cfg,
                    &mut usage_marker,
                    &mut cache_stable,
                    &mut sink,
                    &mut ch,
                    &mut background_summary,
                ) {
                    overflow_compactions += 1;
                    reuse_request_context = true;
                    continue;
                }
            }
            let recoverable_stream = crate::providers::is_truncation(&e)
                || e.starts_with("stream: ")
                || e.starts_with("stream idle ");
            // Nothing a replay could duplicate on screen: the cut landed in
            // the reasoning phase or inside a tool call's arguments (a call
            // is only shown once it is complete), so the request can go out
            // again exactly as it stood. A cut after answer text began
            // instead continues from the kept partial answer.
            let no_visible_output = round.text.is_empty();
            let thinking_cut = round.reasoning.is_some() || round.reasoning_meta.is_some();
            let within_budget = if !no_visible_output {
                partial_continues < MAX_PARTIAL_CONTINUES
            } else if thinking_cut {
                reasoning_recoveries < MAX_REASONING_RECOVERIES
            } else {
                recoveries < MAX_STREAM_RECOVERIES
            };
            if !recoverable_stream || !within_budget {
                drain_model_request_usage(
                    opts.hooks,
                    on_update,
                    &mut run_tokens,
                    &last_usage,
                    turn,
                );
                drain_background_usage(&mut background_summary, on_update);
                // Output already received belongs to this failed round. Save
                // it and surface the error; the user decides what follows.
                if has_pending {
                    history.push(pending.take().expect("checked above"));
                }
                let kept = round.has_output();
                if kept {
                    final_text = format!("{continued_prefix}{}", round.text);
                    round.keep_partial(&mut history, reasoning.clone());
                }
                let message = if kept && recoverable_stream {
                    format!("{e} — partial output kept; send `continue` to resume")
                } else {
                    e
                };
                return Err(AgentFailure {
                    message,
                    history,
                    final_text: final_text.clone(),
                    round_start,
                    usage: round.usage,
                });
            }
            if !no_visible_output {
                // Answer text began: keep it as a real assistant message and
                // continue from it. Unfinished tool calls are dropped rather
                // than recorded as not executed: the model re-issues them
                // whole on the continuation round.
                partial_continues += 1;
                if let Some(message) = pending.take() {
                    history.push(message);
                }
                let kept_chars = round.text.chars().count();
                continued_prefix.push_str(&round.text);
                history.push(Msg::Assistant {
                    text: round.text.clone(),
                    tool_calls: Vec::new(),
                    reasoning: round.reasoning.clone(),
                    reasoning_meta: round.reasoning_meta.clone(),
                    effort: reasoning.clone(),
                });
                // a usage report on the cut stream covered the request's
                // prompt; the kept partial is the tail the next estimate
                // prices from its text
                if round.usage.is_some() {
                    usage_marker = round.usage.map(|u| (history.len(), u));
                }
                on_round_end(&history[round_start..], round.usage);
                on_update(AgentUpdate::StreamContinued {
                    chars: kept_chars,
                    error: e,
                });
                pending = Some(Msg::User {
                    text: CONTINUATION_NOTE.to_string(),
                    attachments: Vec::new(),
                });
                continue;
            }
            if thinking_cut {
                reasoning_recoveries += 1;
            } else {
                recoveries += 1;
            }
            // the thinking received so far is discarded, not replayed: the
            // request goes out again exactly as it stood
            let dropped = round.reasoning.as_ref().map_or(0, |r| r.chars().count());
            if let Some(message) = pending.take() {
                history.push(message);
            }
            on_round_end(&history[round_start..], round.usage);
            on_update(AgentUpdate::StreamRecovered {
                chars: dropped,
                error: e,
            });
            continue;
        }

        if has_pending {
            history.push(pending.take().expect("checked above"));
        }
        let text = round.text;
        let tool_calls = round.tool_calls;
        let usage = round.usage;
        let stop = round.stop;
        if let Some(u) = usage {
            run_tokens += u.input + u.output;
        }
        history.push(Msg::Assistant {
            text: text.clone(),
            tool_calls: tool_calls.clone(),
            reasoning: round.reasoning,
            reasoning_meta: round.reasoning_meta,
            effort: reasoning.clone(),
        });
        final_text = format!("{continued_prefix}{text}");
        last_usage.set(usage);
        // u.input covers the request's prompt and u.output the assistant just
        // pushed, so the report covers the whole history: everything the next
        // round appends is the only part left to price at chars/4
        usage_marker = usage.map(|u| (history.len(), u));
        // the round is complete: this request's whole conversation is what
        // the next one will extend, so it is the next request's cache anchor
        cache_stable = Some(history.len());
        on_update(AgentUpdate::TurnEnd { usage });
        opts.hooks.fire(
            "turn_end",
            &json!({
                "turn": turn,
                "usage": usage.map(|u| json!([
                    u.input,
                    u.output,
                    u.cached,
                    u.cached_write
                ])),
            }),
        );

        // A gateway can overflow silently — no 400, just a usage report past
        // the window, or a length stop that consumed the whole window and
        // produced nothing. The window must be known to see it; then it is
        // the same forced-compact-and-retry as an outright refusal, bounded
        // the same way.
        if let (Some(u), Some(w)) = (usage, model.context_window)
            && overflow_compactions < MAX_OVERFLOW_COMPACTIONS
            && let Some(cfg) = cfg_now.as_ref()
        {
            let silent = u.input > w;
            let truncated = stop == StopReason::Length && u.output == 0 && u.input >= w * 99 / 100;
            if silent || truncated {
                // the round's own record is on disk before the rewrite: the
                // transcript keeps what actually happened, compaction only
                // reshapes the in-memory context
                on_round_end(&history[round_start..], usage);
                let mut sink = StallSink::new(&mut compact_stalled, on_update);
                let mut ch = CompactHooks {
                    hooks: opts.hooks,
                    skip_round: &mut skip_round,
                    reason: "overflow",
                    focus: None,
                };
                if force_compact(
                    model,
                    &mut history,
                    cfg,
                    &mut usage_marker,
                    &mut cache_stable,
                    &mut sink,
                    &mut ch,
                    &mut background_summary,
                ) {
                    overflow_compactions += 1;
                    continue;
                }
            }
        }

        if stop == StopReason::Length {
            // truncated output: don't act on possibly-mangled calls, let the
            // model re-issue them. the whole batch fails: streamed
            // arguments are finalized with a salvage parser, so any call in
            // the message may carry silently incomplete arguments.
            for call in &tool_calls {
                history.push(Msg::ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: format!(
                        "Tool call \"{}\" was not executed: the response hit the output token \
                         limit, so its arguments may be truncated. Re-issue the tool call with \
                         complete arguments.",
                        call.name
                    ),
                    error: Some(crate::providers::ToolError::Failed),
                    attachments: Vec::new(),
                });
            }
            on_round_end(&history[round_start..], usage);
            if tool_calls.is_empty() {
                // The completed round was already persisted and its usage
                // counted above. Do not append it again on the failure path.
                drain_model_request_usage(
                    opts.hooks,
                    on_update,
                    &mut run_tokens,
                    &last_usage,
                    turn,
                );
                drain_background_usage(&mut background_summary, on_update);
                let round_start = history.len();
                return Err(AgentFailure {
                    message: "model hit the output token limit; the response is saved. \
                              Adjust the model's output limit or thinking settings, \
                              or continue the task explicitly"
                        .into(),
                    history,
                    final_text,
                    round_start,
                    usage: None,
                });
            }
            continue;
        }
        if stop != StopReason::ToolUse || tool_calls.is_empty() {
            on_round_end(&history[round_start..], usage);
            // A supplement received during the answer belongs to this same
            // running task. Continue at the completed response boundary.
            if !crate::core::http::interrupted()
                && turn < max_rounds
                && opts
                    .max_tokens
                    .is_none_or(|limit| run_tokens + compaction_tokens.get() < limit)
                && append_steering(&mut pending, steer(SteerPoint::Finish))
            {
                pending_steering = true;
                continue;
            }
            break;
        }
        // Read-only calls from one assistant message have no ordering
        // dependency on each other, so they run concurrently; mutating and exec
        // calls stay strictly serial (see `run_tool_calls`).
        interrupted = run_tool_calls(
            tool_calls,
            tools,
            opts,
            CallSinks {
                on_approval: &mut *on_approval,
                on_update: &mut *on_update,
                should_replan: &mut || steer(SteerPoint::Probe).is_pending(),
            },
            &mut history,
        );
        on_round_end(&history[round_start..], usage);
        if interrupted {
            break;
        }
        // a steering message that arrived while the tools ran: it becomes
        // the next round's prompt, delivered after this turn's tool calls
        // and before the next model request — the one injection point where
        // the conversation is at a coherent boundary
        if !crate::core::http::interrupted()
            && turn < max_rounds
            && opts
                .max_tokens
                .is_none_or(|limit| run_tokens + compaction_tokens.get() < limit)
        {
            pending_steering = append_steering(&mut pending, steer(SteerPoint::Drain));
        }
    }

    drain_model_request_usage(opts.hooks, on_update, &mut run_tokens, &last_usage, turn);
    drain_background_usage(&mut background_summary, on_update);
    let mut end_payload = json!({
        "cwd": opts.cwd.display().to_string(),
        "final_text": final_text,
        "interrupted": interrupted,
    });
    if crate::term::focus_known() {
        end_payload["focused"] = json!(crate::term::focused());
    }
    opts.hooks.fire("agent_end", &end_payload);
    Ok(AgentOutcome {
        history,
        final_text,
        usage: last_usage.get(),
        context_marker: usage_marker,
        interrupted,
    })
}

/// Fold usage from extension-initiated `model_request` rounds into the run's
/// normal billing path. `take_model_request_usage` drains the host's
/// incremental accumulator, so cumulative provider samples inside one helper
/// round are already reduced to one final sample and repeated drains cannot
/// double-charge. A completed helper round is a model call of its own, so it
/// rides the existing `TurnEnd` update (session totals, task footer, `--json`
/// and `usage_tracker` via the same `turn_end` hook) and the task token budget.
fn drain_model_request_usage(
    hooks: &Extensions,
    on_update: &mut dyn FnMut(AgentUpdate),
    run_tokens: &mut u64,
    last_usage: &std::cell::Cell<Option<Usage>>,
    turn: usize,
) {
    let usage = hooks.take_model_request_usage();
    if usage == Usage::default() {
        return;
    }
    *run_tokens = run_tokens.saturating_add(usage.input + usage.output);
    last_usage.set(Some(usage));
    hooks.fire(
        "turn_end",
        &json!({
            "turn": turn,
            "usage": json!([
                usage.input,
                usage.output,
                usage.cached,
                usage.cached_write
            ]),
        }),
    );
    on_update(AgentUpdate::TurnEnd { usage: Some(usage) });
}

/// Record a background summary that finished but was never applied. A worker
/// still running when the run ends is lost (its usage is never observed).
fn drain_background_usage(
    background: &mut Option<compact::BackgroundSummary>,
    on_update: &mut dyn FnMut(AgentUpdate),
) {
    let Some(bg) = background.as_mut() else {
        return;
    };
    if let Some(Ok((_summary, Some(usage)))) = bg.try_take() {
        on_update(AgentUpdate::Compacted {
            removed: 0,
            usage: Some(usage),
        });
    }
}

/// One model round: everything that streamed back, plus the transport error if
/// the request broke mid-flight (`text` then holds the partial answer already
/// handed to the screen).
struct Round {
    text: String,
    reasoning: Option<String>,
    reasoning_meta: Option<serde_json::Value>,
    tool_calls: Vec<ToolCall>,
    usage: Option<Usage>,
    stop: StopReason,
    error: Option<String>,
}

impl Round {
    fn has_output(&self) -> bool {
        !self.text.is_empty()
            || self.reasoning.is_some()
            || self.reasoning_meta.is_some()
            || !self.tool_calls.is_empty()
    }

    /// Keep received state together, including native signed tool parts.
    /// Calls from an unfinished response are recorded but never executed.
    fn keep_partial(&self, history: &mut Vec<Msg>, effort: Option<String>) {
        history.push(Msg::Assistant {
            text: self.text.clone(),
            tool_calls: self.tool_calls.clone(),
            reasoning: self.reasoning.clone(),
            reasoning_meta: self.reasoning_meta.clone(),
            effort,
        });
        for call in &self.tool_calls {
            history.push(Msg::ToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                content: "Tool call was not executed: the response was interrupted before \
                          completion, so its arguments may be incomplete. Re-issue the tool \
                          call with complete arguments if still needed."
                    .into(),
                error: Some(crate::providers::ToolError::Interrupted),
                attachments: Vec::new(),
            });
        }
    }
}

/// Run one model round, reporting the stream as chrome updates.
fn stream_round(
    model: &crate::providers::ResolvedModel,
    input: &PromptInput<'_>,
    stream: bool,
    on_update: &mut dyn FnMut(AgentUpdate),
) -> Round {
    let mut text = String::new();
    let mut reasoning_text = String::new();
    let mut reasoning_meta: Option<serde_json::Value> = None;
    let mut acc = ToolCallAccumulator::default();
    let mut usage = None;
    let mut stop = StopReason::default();
    let error = model
        .stream(input, stream, &mut |event| match event {
            crate::core::http::Event::Delta(t) => {
                text.push_str(&t);
                on_update(AgentUpdate::Delta(t));
            }
            crate::core::http::Event::ReasoningDelta { text: t, meta } => {
                reasoning_text.push_str(&t);
                if let Some(meta) = meta {
                    reasoning_meta = Some(meta);
                }
                on_update(AgentUpdate::ReasoningDelta(t));
            }
            crate::core::http::Event::ToolCallDelta {
                index,
                name,
                id,
                fragment,
            } => {
                acc.push(index, id.as_deref(), name.as_deref(), &fragment);
                // live size of the argument streaming in: a big write looks
                // dead otherwise, then dumps its whole diff at once
                if acc.name(index).is_some() {
                    on_update(AgentUpdate::ToolReceiving);
                }
            }
            crate::core::http::Event::Usage(u) => usage = Some(u),
            crate::core::http::Event::Done { usage: u, stop: s } => {
                usage = u;
                stop = s;
            }
        })
        .err();
    Round {
        text,
        reasoning: (!reasoning_text.is_empty()).then_some(reasoning_text),
        reasoning_meta,
        tool_calls: acc.finish(),
        usage,
        stop,
        error,
    }
}

/// Price the rewrite gate and, under real pressure, rewrite the conversation's
/// stale prefix: attachment blocks older than the last few messages become
/// notes, and an oversized tool result far from the tail is projected down
/// rather than waited for until compaction. Rewriting history in the middle
/// invalidates the provider's cached prefix from that point on, so both passes
/// run only past the rewrite gate — below it the tokens they would save cost
/// less than the cache they would break — and stay unconditional when
/// compaction is off, since then nothing else guards the window.
struct PrefixRewrite {
    /// Estimate for the rewritten (or unchanged) history, reusable by the
    /// pressure check.
    estimate: Option<u64>,
    /// Whether any message content changed (the background prefix may be stale).
    changed: bool,
}

fn credit_covered_freed(marker: &mut Option<(usize, Usage)>, freed: u64) {
    if freed == 0 {
        return;
    }
    if let Some((_, usage)) = marker.as_mut() {
        usage.input = usage.input.saturating_sub(freed);
    }
}

fn reprice_after_rewrite(
    history: &[Msg],
    usage_marker: &mut Option<(usize, Usage)>,
    pending: Option<&Msg>,
    request_overhead: u64,
) -> u64 {
    *usage_marker = None;
    compact::estimate_request_tokens(history, None, pending, request_overhead)
}

fn note_prefix_changes(
    images_changed: bool,
    rewrite: &PrefixRewrite,
    cache_stable: &mut Option<usize>,
    background: &mut Option<compact::BackgroundSummary>,
) {
    if images_changed || rewrite.changed {
        *cache_stable = None;
    }
    // BackgroundSummary strips attachments, so image-pixel aging does not
    // stale its fingerprint; only text rewrites do.
    if rewrite.changed
        && let Some(bg) = background.as_mut()
    {
        bg.note_history_changed();
    }
}

fn price_and_rewrite(
    history: &mut [Msg],
    usage_marker: &mut Option<(usize, Usage)>,
    pending: Option<&Msg>,
    request_overhead: u64,
    cfg: Option<&compact::CompactConfig>,
    window: Option<u64>,
    on_update: &mut dyn FnMut(AgentUpdate),
) -> PrefixRewrite {
    let mut used_tokens = cfg.map(|_| {
        compact::estimate_request_tokens(history, *usage_marker, pending, request_overhead)
    });
    let rewrite = match (cfg, used_tokens) {
        (Some(c), Some(used)) => compact::rewrite_prefix(used, c.effective_trigger(window)),
        (None, _) | (Some(_), None) => true,
    };
    let mut changed = false;
    if rewrite {
        let trimmed = compact::trim_old_attachments(history);
        changed |= trimmed;
        let covered = usage_marker.as_ref().map_or(0, |(covered, _)| *covered);
        // the pass is idempotent, so its notice fires at most once per result
        let stale = if covered == 0 {
            compact::prune_stale_tool_results(history)
        } else {
            compact::prune_stale_tool_results_covered(history, covered)
        };
        if stale.count > 0 {
            changed = true;
            // Freed tokens are priced locally: subtract them from the estimate
            // once, and credit only the covered-prefix part to the provider
            // marker so the uncalibrated tail is not credited twice.
            if let Some(estimate) = used_tokens.as_mut() {
                *estimate = estimate.saturating_sub(stale.freed_tokens);
            }
            credit_covered_freed(usage_marker, stale.covered_freed_tokens);
            on_update(AgentUpdate::ToolResultsPruned { count: stale.count });
        }
        if trimmed {
            // Attachment payloads are not priced locally, so the provider
            // count no longer describes the rewritten prefix: drop it and
            // reprice the whole request locally.
            let estimate = reprice_after_rewrite(history, usage_marker, pending, request_overhead);
            if used_tokens.is_some() {
                used_tokens = Some(estimate);
            }
        }
    }
    PrefixRewrite {
        estimate: used_tokens,
        changed,
    }
}

/// What a compaction check reports back: a rebuild moves every index, so the
/// two bookkeeping markers either follow it or are dropped.
struct AfterTurn {
    /// covered prefix of the history, or None after a rebuild
    usage_marker: Option<(usize, Usage)>,
    /// stable cache prefix, or None once the rebuild rewrote below the summary
    cache_stable: Option<usize>,
}

/// Compact when the estimate says the window is under pressure: prune
/// oversized tool results first (no model call, and it may relieve enough to
/// skip summarizing at all), then summarize at a turn boundary. Runs before a
/// request goes out (the pre-request check), so an interrupted or resumed
/// session cannot skip it. A compaction that cannot run reports why through
/// the sink instead of leaving the session quietly over its window.
#[allow(clippy::too_many_arguments)] // compaction threads model/history/config/sinks
#[cfg(test)]
fn maybe_compact(
    model: &crate::providers::ResolvedModel,
    history: &mut Vec<Msg>,
    usage_marker: Option<(usize, Usage)>,
    cfg: Option<&compact::CompactConfig>,
    cache_stable: Option<usize>,
    sink: &mut StallSink<'_>,
    ch: &mut CompactHooks<'_>,
    background: &mut Option<compact::BackgroundSummary>,
) -> AfterTurn {
    maybe_compact_with_estimate(
        model,
        history,
        usage_marker,
        cfg,
        cache_stable,
        None,
        None,
        0,
        sink,
        ch,
        background,
    )
}

#[allow(clippy::too_many_arguments)]
fn maybe_compact_with_estimate(
    model: &crate::providers::ResolvedModel,
    history: &mut Vec<Msg>,
    usage_marker: Option<(usize, Usage)>,
    cfg: Option<&compact::CompactConfig>,
    cache_stable: Option<usize>,
    estimate: Option<u64>,
    pending: Option<&Msg>,
    request_overhead: u64,
    sink: &mut StallSink<'_>,
    ch: &mut CompactHooks<'_>,
    background: &mut Option<compact::BackgroundSummary>,
) -> AfterTurn {
    let mut after = AfterTurn {
        usage_marker,
        cache_stable,
    };
    let Some(cfg) = cfg else {
        return after;
    };
    let trigger = cfg.effective_trigger(model.context_window);
    // The usage report covered everything except the assistant we just pushed.
    // A round whose counts never arrived is priced from the text instead (the
    // same chars/4 math `prune_seed_to_fit` runs), because a gateway that omits
    // usage must not silently switch the window gate off. The prefix pass
    // already estimated an unchanged history, so reuse it.
    let mut estimate = estimate.unwrap_or_else(|| {
        compact::estimate_request_tokens(history, usage_marker, pending, request_overhead)
    });
    if compact::should_compact(estimate, trigger) {
        // pressure confirmed: prune oversized tool results first — it costs no
        // model call and may relieve enough to skip summarization entirely.
        // The usage marker covers the un-pruned prefix, so re-estimating over
        // it would report the identical number; subtract what the projection
        // frees, crediting only the covered-prefix part to the marker.
        let covered = usage_marker.as_ref().map_or(0, |(covered, _)| *covered);
        let pruned = compact::prune_tool_results_covered(history, covered);
        if pruned.count > 0 {
            estimate = estimate.saturating_sub(pruned.freed_tokens);
            credit_covered_freed(&mut after.usage_marker, pruned.covered_freed_tokens);
            after.cache_stable = None;
            if let Some(bg) = background.as_mut() {
                bg.note_history_changed();
            }
            (sink.on_update)(AgentUpdate::ToolResultsPruned {
                count: pruned.count,
            });
        }
    }
    if compact::should_compact(estimate, trigger) && sink.retry.ready() {
        // the summarize call below replays the whole dropped prefix to the
        // model and is the task's own work (not a provider prefill the next
        // round waits out): say so before it starts, or a long fold reads
        // as a hung terminal
        (sink.on_update)(AgentUpdate::Compacting);
        match compact_now(
            model,
            history,
            cfg,
            trigger,
            &mut after,
            &mut *sink.on_update,
            ch,
            background,
        ) {
            Ok(()) => sink.retry.succeeded(),
            // The history is untouched either way: the run continues, but a
            // session that keeps growing past the trigger has to say why
            Err(reason) => sink.stalled(reason),
        }
    } else if !compact::should_compact(estimate, trigger) {
        if background
            .as_mut()
            .is_some_and(|summary| !summary.matches_cached(history))
        {
            if let Some(bg) = background.as_mut()
                && let Some(Ok((_summary, usage))) = bg.try_take()
            {
                emit_unapplied_usage(usage, &mut *sink.on_update);
            }
            *background = None;
        }
        if cfg.background
            && trigger > 0
            && ch.focus.is_none()
            && !ch.hooks.subscribes("compact")
            && background.is_none()
            && estimate.saturating_mul(4) >= trigger.saturating_mul(3)
        {
            let keep = cfg.effective_keep_recent(trigger);
            if let Some(cut) = compact::find_cut(history, keep) {
                *background = compact::BackgroundSummary::start(model, history, cut);
            }
        }
    }
    after
}

/// Per-run automatic retry budget. Failed folds skip 1, 2, 4, then at most
/// 8 pressure checks; forced overflow recovery never consults this cooldown.
#[derive(Default)]
pub struct CompactRetry {
    warned: bool,
    failures: u8,
    remaining: u8,
}

impl CompactRetry {
    fn ready(&mut self) -> bool {
        if self.remaining == 0 {
            true
        } else {
            self.remaining -= 1;
            false
        }
    }

    fn failed(&mut self) {
        self.remaining = 1 << self.failures.min(3);
        self.failures = self.failures.saturating_add(1);
    }

    fn succeeded(&mut self) {
        self.failures = 0;
        self.remaining = 0;
    }
}

/// A stalled compaction reports once per run, independently of retry cooldown.
pub struct StallSink<'a> {
    retry: &'a mut CompactRetry,
    on_update: &'a mut dyn FnMut(AgentUpdate),
}

impl StallSink<'_> {
    pub fn new<'a>(
        retry: &'a mut CompactRetry,
        on_update: &'a mut dyn FnMut(AgentUpdate),
    ) -> StallSink<'a> {
        StallSink { retry, on_update }
    }

    fn stalled(&mut self, reason: String) {
        // an interrupt killed the summarizer stream: the user stopped the
        // task, not compaction failing — the next round retries on its own,
        // so this is not a stall and must not spend the once-per-run notice
        // (nor print anything next to the task's own "interrupted" line)
        if crate::core::http::interrupted() {
            return;
        }
        self.retry.failed();
        if !self.retry.warned {
            self.retry.warned = true;
            (self.on_update)(AgentUpdate::CompactStalled { reason });
        }
    }
}

/// The per-run compaction handles threaded to the compact paths: the
/// extension host (for the `compact` event), the flag a replacement
/// compaction sets to end the task, and the origin the `compact` event
/// reports — `reason` names why the fold runs ("trigger", "overflow",
/// "manual"), `focus` carries `/compact`'s instructions into the summarizer
/// and the event.
struct CompactHooks<'a> {
    hooks: &'a Extensions,
    skip_round: &'a mut bool,
    reason: &'a str,
    focus: Option<&'a str>,
}

/// Replace the prefix below the cut with a summary of it. `Err` names why the
/// rebuild did not happen — the caller reports it, because a window that
/// silently stays over its limit is the one failure compaction exists to
/// prevent.
#[allow(clippy::too_many_arguments)] // compaction threads model/history/config/sinks
fn compact_now(
    model: &crate::providers::ResolvedModel,
    history: &mut Vec<Msg>,
    cfg: &compact::CompactConfig,
    trigger: u64,
    after: &mut AfterTurn,
    on_update: &mut dyn FnMut(AgentUpdate),
    ch: &mut CompactHooks<'_>,
    background: &mut Option<compact::BackgroundSummary>,
) -> Result<(), String> {
    // an extension that answers the `compact` event with a
    // `{"decision":"compact","summary":..}` reply replaces the built-in
    // summarizer entirely; the whole path is fail-open, so a dead or silent
    // extension falls back to the model call below. The event describes the
    // built-in cut; a replacement may explicitly choose a different window.
    let hooks = ch.hooks;
    let keep = cfg.effective_keep_recent(trigger);
    let cut = compact::find_cut(history, keep);
    let mut preserved = Vec::new();
    if hooks.subscribes("compact")
        && let Some(cut) = cut
    {
        let dropped_tool_results: Vec<_> = history[..cut]
            .iter()
            .filter_map(|message| match message {
                Msg::ToolResult {
                    call_id,
                    name,
                    content,
                    ..
                } => Some(json!({
                    "call_id": call_id,
                    "tool": name,
                    "content": content,
                })),
                _ => None,
            })
            .collect();
        let mut params = json!({
            "reason": ch.reason,
            "trigger_tokens": trigger,
            "keep_recent_tokens": keep,
            "dropped_tool_results": dropped_tool_results,
        });
        if let Some(instructions) = ch.focus {
            params["instructions"] = json!(instructions);
        }
        let (replacement, additions) = hooks.compact_reply(&params);
        preserved = additions;
        if let Some((summary, ext_keep)) = replacement {
            let mut usage = None;
            if let Some(bg) = background.as_mut()
                && let Some(Ok((_summary, bg_usage))) = bg.try_take()
            {
                merge_usage(&mut usage, bg_usage);
            }
            *background = None;
            let cut = ext_keep
                .and_then(|k| compact::find_cut(history, u64::from(k)))
                .unwrap_or(cut);
            let summary = compact::append_preserved(summary, &preserved);
            apply_replacement(
                history,
                cut,
                summary,
                usage,
                after,
                on_update,
                ch.skip_round,
            );
            return Ok(());
        }
    }
    let Some(mut cut) = cut else {
        if let Some(bg) = background.as_mut()
            && let Some(Ok((_summary, usage))) = bg.try_take()
        {
            emit_unapplied_usage(usage, on_update);
        }
        *background = None;
        return Err("no turn boundary can be dropped without orphaning a tool result".to_string());
    };
    let mut summary_usage = None;
    let background_matches = ch.focus.is_none()
        && background
            .as_mut()
            .is_some_and(|bg| bg.matches_cached(history));
    let prepared = if background_matches {
        match background.as_mut() {
            Some(bg) => match bg.try_take() {
                Some(Ok((summary, usage))) if !summary.trim().is_empty() && bg.cut() > 0 => {
                    Some((bg.cut(), summary, usage))
                }
                Some(Ok((_summary, usage))) => {
                    merge_usage(&mut summary_usage, usage);
                    None
                }
                _ => None,
            },
            None => None,
        }
    } else {
        None
    };
    if prepared.is_none()
        && let Some(bg) = background.as_mut()
        && let Some(Ok((_summary, usage))) = bg.try_take()
    {
        merge_usage(&mut summary_usage, usage);
    }
    *background = None;
    let summary = match prepared {
        Some((prepared_cut, summary, usage)) if prepared_cut <= history.len() => {
            cut = prepared_cut;
            merge_usage(&mut summary_usage, usage);
            summary
        }
        _ => match compact::summarize(model, &history[..cut], ch.focus) {
            Ok((summary, usage)) => {
                merge_usage(&mut summary_usage, usage);
                summary
            }
            Err(e) => {
                // a precomputed summary that was spent but unusable is still
                // billed: record it before the fallback's failure surfaces
                emit_unapplied_usage(summary_usage, on_update);
                return Err(e);
            }
        },
    };
    if summary.trim().is_empty() {
        emit_unapplied_usage(summary_usage, on_update);
        return Err("the summarizer returned nothing".to_string());
    }
    let summary = compact::append_preserved(summary, &preserved);
    let tail = history.split_off(cut);
    history.clear();
    history.push(Msg::Summary { text: summary });
    history.extend(tail);
    on_update(AgentUpdate::Compacted {
        removed: cut,
        usage: summary_usage,
    });
    // the rebuild moved every index: the marker's covered length no longer
    // names anything real, so drop it until the next usage report
    // re-establishes one, and treat the prefix below the summary as rewritten
    after.usage_marker = None;
    after.cache_stable = None;
    Ok(())
}

/// The one history rewrite all compaction paths share: everything below the
/// cut becomes the summary message, the old prefix is gone. `skip_round` is
/// set only by an extension replacement — the summary there is a verdict, not
/// a recap, so the loop ends without another model round (the built-in
/// summary always continues: its whole job is to keep the task going).
fn apply_replacement(
    history: &mut Vec<Msg>,
    cut: usize,
    summary: String,
    usage: Option<Usage>,
    after: &mut AfterTurn,
    on_update: &mut dyn FnMut(AgentUpdate),
    skip_round: &mut bool,
) {
    let tail = history.split_off(cut);
    history.clear();
    history.push(Msg::Summary { text: summary });
    history.extend(tail);
    *skip_round = true;
    on_update(AgentUpdate::Compacted {
        removed: cut,
        usage,
    });
    after.usage_marker = None;
    after.cache_stable = None;
}

/// Add one usage report onto an optional accumulator.
fn merge_usage(total: &mut Option<Usage>, usage: Option<Usage>) {
    let Some(usage) = usage else {
        return;
    };
    match total {
        Some(existing) => existing.add(usage),
        None => *total = Some(usage),
    }
}

/// Record usage from a finished background summary that was never applied.
fn emit_unapplied_usage(usage: Option<Usage>, on_update: &mut dyn FnMut(AgentUpdate)) {
    if let Some(usage) = usage {
        on_update(AgentUpdate::Compacted {
            removed: 0,
            usage: Some(usage),
        });
    }
}

/// Manual compaction (`/compact [instructions]`): the same cut-and-summarize
/// path the automatic trigger runs, on the user's word instead of the
/// window's. `focus` rides into the summarizer prompt and into the extension
/// `compact` event (as `instructions`), so a replacement compaction sees it
/// too. Returns how many messages the fold removed.
pub fn compact_manual(
    model: &crate::providers::ResolvedModel,
    history: &mut Vec<Msg>,
    cfg: &compact::CompactConfig,
    focus: Option<&str>,
    opts: &AgentOptions<'_>,
    on_update: &mut dyn FnMut(AgentUpdate),
) -> Result<usize, String> {
    let trigger = cfg.effective_trigger(model.context_window);
    let mut skip_round = false;
    let mut ch = CompactHooks {
        hooks: opts.hooks,
        skip_round: &mut skip_round,
        reason: "manual",
        focus,
    };
    let mut after = AfterTurn {
        usage_marker: None,
        cache_stable: None,
    };
    let before = history.len();
    let mut background = None;
    compact_now(
        model,
        history,
        cfg,
        trigger,
        &mut after,
        on_update,
        &mut ch,
        &mut background,
    )?;
    // a replacement ends the task in the run loop; here it is just the
    // verdict the user asked for — the count is what changed either way
    Ok(before - history.len() + 1)
}

/// Force a compaction regardless of the trigger: a provider refused the prompt
/// (400 overflow), or reported usage past the known window without one (silent
/// overflow). The caller retries the round on success, bounded by
/// `MAX_OVERFLOW_COMPACTIONS`. A failure reports through the sink and the run
/// carries on — over its window, but loudly.
#[allow(clippy::too_many_arguments)] // compaction threads model/history/config/sinks
fn force_compact(
    model: &crate::providers::ResolvedModel,
    history: &mut Vec<Msg>,
    cfg: &compact::CompactConfig,
    usage_marker: &mut Option<(usize, Usage)>,
    cache_stable: &mut Option<usize>,
    sink: &mut StallSink<'_>,
    ch: &mut CompactHooks<'_>,
    background: &mut Option<compact::BackgroundSummary>,
) -> bool {
    let mut after = AfterTurn {
        usage_marker: *usage_marker,
        cache_stable: *cache_stable,
    };
    (*sink.on_update)(AgentUpdate::Compacting);
    match compact_now(
        model,
        history,
        cfg,
        cfg.effective_trigger(model.context_window),
        &mut after,
        &mut *sink.on_update,
        ch,
        background,
    ) {
        Ok(()) => {
            sink.retry.succeeded();
            *usage_marker = after.usage_marker;
            *cache_stable = after.cache_stable;
            true
        }
        Err(reason) => {
            sink.stalled(reason);
            false
        }
    }
}

/// The mutable sinks a tool round reports through. Bundled so the call runner
/// takes one context instead of a handful of mutably borrowed arguments.
struct CallSinks<'a> {
    on_approval: &'a mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
    on_update: &'a mut dyn FnMut(AgentUpdate),
    should_replan: &'a mut dyn FnMut() -> bool,
}

/// Record a planned but unstarted call so all provider call/result pairs
/// stay complete even when the user has changed the task direction.
fn defer_planned_call(call: &ToolCall, history: &mut Vec<Msg>) {
    history.push(Msg::ToolResult {
        call_id: call.id.clone(), name: call.name.clone(),
        content: "Tool call skipped before execution because new user instructions arrived. Re-evaluate the current plan using the latest instructions before issuing another tool call.".into(),
        error: Some(crate::providers::ToolError::Denied), attachments: Vec::new(),
    });
}

/// Execute one assistant message's tool calls: gate them first (extension
/// `tool_call` gates, the approval ask UI, ToolStart chrome), run them — a batch
/// of read-only calls concurrently, anything else strictly serially — then
/// finish them in call order so history and tool results stay deterministic. A
/// batched turn therefore emits its `$` action lines before the results; the
/// renderer's per-tool log state is unaffected because no built-in read tool
/// streams. Returns whether the user interrupted mid-batch.
fn run_tool_calls(
    tool_calls: Vec<ToolCall>,
    tools: &[Box<dyn tools::Tool>],
    opts: &AgentOptions<'_>,
    sinks: CallSinks<'_>,
    history: &mut Vec<Msg>,
) -> bool {
    let CallSinks {
        on_approval,
        on_update,
        should_replan,
    } = sinks;
    let mut interrupted = false;
    // a batch of read-only calls runs together; anything that
    // mutates or executes stays serial
    let readonly_batch = tool_calls.len() > 1
        && !crate::core::http::interrupted()
        && tool_calls.iter().all(|c| {
            tools
                .iter()
                .find(|t| t.name() == c.name)
                .is_some_and(|t| t.tier() == approval::Tier::Read)
        });
    let replan = should_replan();
    if replan && !crate::core::http::interrupted() {
        for call in &tool_calls {
            defer_planned_call(call, history);
        }
        return false;
    }
    if readonly_batch && !crate::core::http::interrupted() {
        let mut prepared: Vec<(ToolCall, Result<ClearedCall, CallRefusal>)> = Vec::new();
        for mut call in tool_calls {
            let mut ctx = call_ctx(tools, &opts.cwd, on_approval, on_update, opts.hooks);
            let cleared = prepare_call(&mut call, &mut ctx);
            prepared.push((call, cleared));
        }
        // the batch's wall-clock span: every call in it ran concurrently, so
        // this is both the batch total and each call's observed duration
        let started = std::time::Instant::now();
        let outs: Vec<(tools::ToolOutput, Vec<String>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = prepared
                .iter()
                .map(|(call, cleared)| match cleared {
                    Ok(cleared) => {
                        let tool = cleared.tool;
                        let cwd = opts.cwd.as_path();
                        Some(scope.spawn(move || {
                            // read-only tools do not stream: buffer any lines and
                            // replay them in order below
                            let mut logs: Vec<String> = Vec::new();
                            let out = tool.execute_call(call, cwd, &mut |l| {
                                if let tools::ToolProgress::Line(line) = l {
                                    logs.push(line)
                                }
                            });
                            (out, logs)
                        }))
                    }
                    Err(_) => None,
                })
                .collect();
            handles
                .into_iter()
                .map(|h| match h {
                    Some(h) => h
                        .join()
                        .unwrap_or_else(|_| (tools::ToolOutput::err("tool panicked"), Vec::new())),
                    None => (tools::ToolOutput::err(String::new()), Vec::new()),
                })
                .collect()
        });
        let batch_took = started.elapsed();
        for ((call, cleared), (out, logs)) in prepared.into_iter().zip(outs) {
            for line in &logs {
                on_update(AgentUpdate::ToolLog(crate::core::text::strip_ansi(line)));
            }
            let out = match cleared {
                Err(denied) => denied.into(),
                Ok(_) => out,
            };
            let mut ctx = call_ctx(tools, &opts.cwd, on_approval, on_update, opts.hooks);
            finish_call(&call, out, &mut ctx, history, batch_took);
        }
    } else {
        for mut call in tool_calls {
            let replan = should_replan();
            if crate::core::http::interrupted() {
                interrupted = true;
                history.push(Msg::ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: "interrupted by user".to_string(),
                    error: Some(crate::providers::ToolError::Interrupted),
                    attachments: Vec::new(),
                });
                continue;
            }
            if replan {
                defer_planned_call(&call, history);
                continue;
            }
            // the measured span of this call's execution; a denial measures
            // zero (nothing ran)
            let mut took = None;
            let mut ctx = call_ctx(tools, &opts.cwd, on_approval, on_update, opts.hooks);
            let out = match prepare_call(&mut call, &mut ctx) {
                Err(denied) => denied.into(),
                Ok(cleared) => {
                    let mut log = |p: tools::ToolProgress| match p {
                        tools::ToolProgress::Line(line) => {
                            on_update(AgentUpdate::ToolLog(crate::core::text::strip_ansi(&line)))
                        }
                        tools::ToolProgress::Lane { lane, text } => {
                            on_update(AgentUpdate::Lane { lane, text })
                        }
                    };
                    let started = std::time::Instant::now();
                    let out = cleared.tool.execute_call(&call, &opts.cwd, &mut log);
                    took = Some(started.elapsed());
                    out
                }
            };
            let mut ctx = call_ctx(tools, &opts.cwd, on_approval, on_update, opts.hooks);
            finish_call(
                &call,
                out,
                &mut ctx,
                history,
                took.take().unwrap_or_default(),
            );
        }
    }
    interrupted
}

/// Terminal preview of a tool result: the first ten non-empty lines, each
/// truncated, with a count of the lines that did not fit.
fn summarize(content: &str) -> String {
    /// lines shown in the user-facing tool-result preview (the
    /// collapsed default); the model still receives the full output
    const SHOWN: usize = 10;
    let mut lines: Vec<String> = Vec::new();
    let mut more = 0usize;
    for l in content.lines().filter(|l| !l.trim().is_empty()) {
        if lines.len() < SHOWN {
            let mut s = l.to_string();
            crate::core::text::truncate_ellipsis(&mut s, 200);
            lines.push(s);
        } else {
            more += 1;
        }
    }
    if more > 0
        && let Some(last) = lines.last_mut()
    {
        last.push_str(&format!(" … +{more} lines"));
    }
    lines.join("\n")
}

/// Let a `tool_result` subscriber replace the model-visible tool result
/// before it enters the transcript. The event carries the full content (the
/// opt-in), the replacement is re-capped like any tool output so a bad
/// extension cannot flood the context, and every failure mode — no reply,
/// timeout, a dead process — leaves the tool's own result untouched.
fn rewrite_tool_result(
    mut out: tools::ToolOutput,
    hooks: &crate::agent::ext::Extensions,
    call: &ToolCall,
) -> tools::ToolOutput {
    if !hooks.subscribes("tool_result") {
        return out;
    }
    let summary = summarize(&out.content);
    let params = json!({
        "tool": call.name,
        "args": call.arguments.clone(),
        "tool_call_id": call.id,
        "summary": summary,
        "is_error": out.is_error(),
        // the refusal class, for an extension that wants more than the bool
        "error": out.error.map(|e| json!(e)),
        "content": out.content.clone(),
    });
    if let Some(replacement) = hooks.rewrite_tool_result(&params) {
        out.content = tools::truncate_marked(&replacement, tools::MAX_LINES, tools::MAX_BYTES);
    }
    out
}

/// A cleared tool call: the tool plus the preview and diff already computed
/// for the approval prompt, so the ToolStart chrome does not re-run them
/// (an edit's read+diff is real work).
struct ClearedCall<'a> {
    tool: &'a dyn tools::Tool,
    preview: String,
    diff: Option<String>,
}

/// A call refused before it ran; `kind` is the `UnknownTool`/`Denied`
/// distinction the transcript keeps and `message` is what the model reads.
struct CallRefusal {
    kind: crate::providers::ToolError,
    message: String,
}

impl From<CallRefusal> for tools::ToolOutput {
    fn from(r: CallRefusal) -> tools::ToolOutput {
        tools::ToolOutput::err_kind(r.kind, r.message)
    }
}

fn tier_name(tier: crate::agent::approval::Tier) -> &'static str {
    match tier {
        crate::agent::approval::Tier::Read => "read",
        crate::agent::approval::Tier::Write => "write",
        crate::agent::approval::Tier::Exec => "exec",
    }
}

/// Validate arguments and clear the approval gate. Ok(ClearedCall) means
/// cleared for execution; Err carries the refusal that is fed back to the
/// model as an error result.
fn gate_call<'a>(
    call: &mut ToolCall,
    tools: &'a [Box<dyn tools::Tool>],
    cwd: &std::path::Path,
    on_approval: &mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
    hooks: &crate::agent::ext::Extensions,
) -> Result<ClearedCall<'a>, CallRefusal> {
    let denial = |message: String| CallRefusal {
        kind: crate::providers::ToolError::Denied,
        message,
    };
    let Some(tool) = tools.iter().find(|t| t.name() == call.name) else {
        return Err(CallRefusal {
            kind: crate::providers::ToolError::UnknownTool,
            message: format!("tool '{}' not found", call.name),
        });
    };
    if let Err(e) = tools::validate(&tool.parameters(), &mut call.arguments) {
        return Err(denial(format!("invalid arguments: {e}")));
    }

    // the approval gate: an extension (the `approval` example) may deny,
    // ask, or allow; with no gate subscriber every call just runs. A gate
    // extension is authoritative and fail-closed — its timeout, crash or
    // malformed reply denies rather than passes.
    let verdict = hooks
        .gate_tool_call(&json!({
            "tool": call.name,
            "tier": tier_name(tool.tier()),
            "args": call.arguments
        }))
        .map_err(denial)?;
    let (outer_ask, rewritten) = match verdict {
        crate::agent::ext::GateVerdict::Deny(reason) => {
            return Err(denial(format!("denied: {reason}")));
        }
        crate::agent::ext::GateVerdict::Allow { args } => (None, args),
        crate::agent::ext::GateVerdict::Ask {
            reason,
            pattern,
            args,
        } => (Some((reason, pattern)), args),
    };
    if let Some(rewritten) = rewritten {
        call.arguments = tool.prepare_arguments(&rewritten);
        if let Err(e) = tools::validate(&tool.parameters(), &mut call.arguments) {
            return Err(denial(format!("invalid rewritten arguments: {e}")));
        }
    }
    // A delegating tool (`extension_call`) names the tool it is really about
    // to run. Gate that target too, with its own name, tier and arguments, so
    // a per-tool deny/prompt policy and its prompt label survive the generic
    // route. The target resolves *after* the outer rewrite; its own gate
    // rewrite may only change the target arguments, never the identity.
    let delegated = tool.delegated_call(&call.arguments).map_err(denial)?;
    let mut target_ask: Option<(String, Option<String>, String, String, approval::Tier)> = None;
    if let Some(delegated) = delegated {
        let mut arguments = delegated.arguments.clone();
        if let Err(e) = tools::validate(&delegated.parameters, &mut arguments) {
            return Err(denial(format!(
                "invalid arguments for '{}': {e}",
                delegated.name
            )));
        }
        let verdict = hooks
            .gate_tool_call(&json!({
                "tool": delegated.name,
                "tier": tier_name(delegated.tier),
                "args": arguments,
                "via": call.name,
            }))
            .map_err(denial)?;
        let (ask, rewritten) = match verdict {
            crate::agent::ext::GateVerdict::Deny(reason) => {
                return Err(denial(format!("denied: {reason}")));
            }
            crate::agent::ext::GateVerdict::Allow { args } => (None, args),
            crate::agent::ext::GateVerdict::Ask {
                reason,
                pattern,
                args,
            } => (Some((reason, pattern)), args),
        };
        if let Some(rewritten) = rewritten {
            arguments = rewritten;
            if let Err(e) = tools::validate(&delegated.parameters, &mut arguments) {
                return Err(denial(format!(
                    "invalid rewritten arguments for '{}': {e}",
                    delegated.name
                )));
            }
        }
        let preview = tools::args_preview(&delegated.name, &arguments);
        let target_tier = delegated.tier;
        (delegated.apply)(&mut call.arguments, arguments);
        if let Some((reason, pattern)) = ask {
            target_ask = Some((reason, pattern, delegated.name, preview, target_tier));
        }
    }
    let preview = tool.preview(&call.arguments);
    let diff = tool.diff(&call.arguments, cwd).filter(|d| !d.is_empty());
    // One prompt, merged: a target ask wins because it names the tool the
    // user is really allowing; otherwise the outer ask surfaces as usual.
    let ask = target_ask.or_else(|| {
        outer_ask.map(|(reason, pattern)| {
            (
                reason,
                pattern,
                tool.name().to_string(),
                preview.clone(),
                tool.tier(),
            )
        })
    });
    if let Some((reason, pattern, ask_tool, ask_preview, ask_tier)) = ask {
        let ask_diff = if ask_tool == tool.name() {
            diff.as_deref()
        } else {
            None
        };
        // the ask is about to surface to the user: name it for extensions
        // (the desktop-notification enabler — see extensions/notify.py)
        if hooks.subscribes("approval") {
            let mut payload = json!({
                "cwd": cwd.display().to_string(),
                "tool": ask_tool,
                "preview": ask_preview,
                "pattern": pattern,
            });
            if crate::term::focus_known() {
                payload["focused"] = json!(crate::term::focused());
            }
            hooks.fire("approval", &payload);
        }
        let answer = on_approval(ApprovalRequest {
            call_id: &call.id,
            tier: tier_name(ask_tier),
            tool: &ask_tool,
            preview: &ask_preview,
            diff: ask_diff,
            reason: &reason,
            pattern: pattern.as_deref(),
        });
        match answer {
            ApprovalResponse::Allow => {}
            ApprovalResponse::AllowSession => {
                // "always" is the gate's state to keep: it hears what the
                // user spared and persists it however it owns state
                hooks.fire(
                    "approval_granted",
                    &json!({
                        "tool": ask_tool,
                        "pattern": pattern,
                    }),
                );
            }
            ApprovalResponse::Deny => {
                return Err(denial(format!("denied by user: {ask_preview}")));
            }
        }
    }
    Ok(ClearedCall {
        tool: tool.as_ref(),
        preview,
        diff,
    })
}

/// The per-round context both call helpers thread through: the tool set and
/// cwd they gate against, the live approval state, and the callbacks the loop
/// reports through. One carrier instead of six parameters each.
struct CallCtx<'a, 'b> {
    tools: &'a [Box<dyn tools::Tool>],
    cwd: &'b std::path::Path,
    on_approval: &'b mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
    on_update: &'b mut dyn FnMut(AgentUpdate),
    hooks: &'b crate::agent::ext::Extensions,
}

/// Borrow one round's helpers as a carrier. `tools` keeps its own lifetime so
/// a `ClearedCall` may outlive the borrow of the mutable helpers.
fn call_ctx<'a, 'b>(
    tools: &'a [Box<dyn tools::Tool>],
    cwd: &'b std::path::Path,
    on_approval: &'b mut dyn FnMut(ApprovalRequest) -> ApprovalResponse,
    on_update: &'b mut dyn FnMut(AgentUpdate),
    hooks: &'b crate::agent::ext::Extensions,
) -> CallCtx<'a, 'b> {
    CallCtx {
        tools,
        cwd,
        on_approval,
        on_update,
        hooks,
    }
}

/// Gate one call before execution: fire the extension `tool_call` hook (it
/// may deny or rewrite the arguments), run the approval ask UI, and emit the
/// ToolStart chrome. `Err` carries the denial/validation text that becomes
/// an error tool result. Shared by the serial path and the read-only parallel
/// batch so both gate identically.
fn prepare_call<'a>(
    call: &mut ToolCall,
    ctx: &mut CallCtx<'a, '_>,
) -> Result<ClearedCall<'a>, CallRefusal> {
    let tools = ctx.tools;
    let cwd = ctx.cwd;
    let hooks = ctx.hooks;
    let on_approval = &mut *ctx.on_approval;
    let on_update = &mut *ctx.on_update;
    // the tool may salvage the shape it was sent, which runs ahead of
    // validation: the edit tool parses a stringified `edits` array and the
    // legacy flat single-edit shape
    if let Some(tool) = tools.iter().find(|t| t.name() == call.name) {
        call.arguments = tool.prepare_arguments(&call.arguments);
    }
    let cleared = gate_call(call, tools, cwd, on_approval, hooks)?;
    on_update(AgentUpdate::ToolStart {
        call_id: call.id.clone(),
        name: call.name.clone(),
        preview: cleared.preview.clone(),
        diff: cleared.diff.clone(),
    });
    Ok(cleared)
}

/// Finish one call after execution: let extensions rewrite the model-visible
/// result, emit ToolEnd, and push the result onto the history. Shared by both
/// paths so ordering is identical.
fn finish_call(
    call: &ToolCall,
    out: tools::ToolOutput,
    ctx: &mut CallCtx<'_, '_>,
    history: &mut Vec<Msg>,
    duration: std::time::Duration,
) {
    let hooks = ctx.hooks;
    let on_update = &mut *ctx.on_update;
    // extensions may replace the model-visible result (the enabler for
    // log-reducer/redactor plugins — see `docs/extensions.md`); the rewrite is
    // re-capped and fail-open, so a broken plugin costs its own rewrite and
    // never the tool's result
    let out = rewrite_tool_result(out, hooks, call);
    on_update(AgentUpdate::ToolEnd {
        call_id: call.id.clone(),
        summary: summarize(&out.content),
        is_error: out.is_error(),
        duration,
        attachments: out
            .attachments
            .iter()
            .map(|attachment| attachment.without_payload())
            .collect(),
    });
    history.push(Msg::ToolResult {
        call_id: call.id.clone(),
        name: call.name.clone(),
        content: out.content,
        error: out.error,
        attachments: out.attachments,
    });
}

#[cfg(test)]
mod efficiency_tests {
    use super::*;

    fn mock_model(window: Option<u64>) -> crate::providers::ResolvedModel {
        crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            model_id: "m".into(),
            backend: None,
            context_window: window,
            options: Vec::new(),
        }
    }

    #[test]
    fn price_and_rewrite_reuses_estimate_when_history_is_unchanged() {
        let cfg = compact::CompactConfig {
            trigger_tokens: Some(1_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let mut history = vec![Msg::user("small")];
        let mut marker = None;
        let outcome = price_and_rewrite(
            &mut history,
            &mut marker,
            None,
            0,
            Some(&cfg),
            None,
            &mut |_| {},
        );
        assert!(!outcome.changed);
        assert_eq!(
            outcome.estimate,
            Some(compact::estimate_tokens(&history, None))
        );

        let mut history = vec![
            Msg::user_with(
                "old",
                vec![crate::providers::Attachment {
                    mime_type: "image/png".into(),
                    base64_data: String::new(),
                    filename: Some("old.png".into()),
                    path: None,
                    url: None,
                }],
            ),
            Msg::user_with(
                "mid",
                vec![crate::providers::Attachment {
                    mime_type: "image/png".into(),
                    base64_data: String::new(),
                    filename: Some("mid.png".into()),
                    path: None,
                    url: None,
                }],
            ),
            Msg::user_with(
                "new",
                vec![crate::providers::Attachment {
                    mime_type: "image/png".into(),
                    base64_data: String::new(),
                    filename: Some("new.png".into()),
                    path: None,
                    url: None,
                }],
            ),
            Msg::user("x".repeat(4_000)),
        ];
        let mut marker = None;
        let outcome = price_and_rewrite(
            &mut history,
            &mut marker,
            None,
            0,
            Some(&cfg),
            None,
            &mut |_| {},
        );
        assert!(outcome.changed);
        assert_eq!(
            outcome.estimate,
            Some(compact::estimate_tokens(&history, None)),
            "a rewrite is repriced from its surviving history"
        );
        assert!(matches!(&history[0], Msg::User { attachments, .. } if attachments.is_empty()));
    }

    #[test]
    fn pending_prompt_and_request_overhead_enter_the_gate_without_double_counting() {
        let cfg = compact::CompactConfig {
            trigger_tokens: Some(10_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let history = vec![Msg::user("short")];
        let pending = Msg::user("go\n\n[Extension context: ctx]\nextra state");
        let overhead = 700;
        let pending_tokens = compact::msg_tokens(&pending);

        let mut marker = Some((
            history.len(),
            Usage {
                input: 1_000,
                output: 50,
                cached: 0,
                cached_write: 0,
            },
        ));
        let outcome = price_and_rewrite(
            &mut history.clone(),
            &mut marker,
            Some(&pending),
            overhead,
            Some(&cfg),
            None,
            &mut |_| {},
        );
        assert_eq!(
            outcome.estimate,
            Some(1_050 + pending_tokens),
            "the provider sample already covers system and tools; only pending is new"
        );

        let mut marker = None;
        let outcome = price_and_rewrite(
            &mut history.clone(),
            &mut marker,
            Some(&pending),
            overhead,
            Some(&cfg),
            None,
            &mut |_| {},
        );
        assert_eq!(
            outcome.estimate,
            Some(compact::msg_tokens(&history[0]) + overhead + pending_tokens),
            "without a sample the schema overhead and pending prompt are both priced"
        );
    }

    #[test]
    fn prefix_prune_credits_only_covered_freed_tokens() {
        let cfg = compact::CompactConfig {
            trigger_tokens: Some(25_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let mut history: Vec<Msg> = vec![
            Msg::tool_result("c1", "read", "x".repeat(40_000)),
            Msg::tool_result("c2", "read", "y".repeat(40_000)),
        ];
        history.extend((0..compact::KEEP_FRESH_MESSAGES).map(|i| Msg::assistant(format!("f{i}"))));
        let mut marker = Some((
            1,
            Usage {
                input: 20_000,
                output: 0,
                cached: 0,
                cached_write: 0,
            },
        ));
        let before = compact::estimate_request_tokens(&history, marker, None, 0);
        assert!(before >= 25_000);
        let outcome = price_and_rewrite(
            &mut history,
            &mut marker,
            None,
            0,
            Some(&cfg),
            None,
            &mut |_| {},
        );
        assert!(outcome.changed);
        let (covered, usage) = marker.expect("pruning text keeps calibration");
        assert_eq!(covered, 1);
        assert!(
            usage.input > 5_000 && usage.input < 20_000,
            "only the covered result's freed tokens reduce the marker: {}",
            usage.input
        );
        let after = compact::estimate_request_tokens(&history, marker, None, 0);
        assert_eq!(outcome.estimate, Some(after));
        assert!(after < before, "freed tokens are actually credited once");
    }

    #[test]
    fn pressure_prune_credits_mixed_covered_and_trailing_results_consistently() {
        let model = mock_model(Some(200_000));
        let cfg = compact::CompactConfig {
            trigger_tokens: Some(25_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let mut history = vec![
            Msg::tool_result("c1", "read", "x".repeat(40_000)),
            Msg::tool_result("c2", "read", "y".repeat(40_000)),
            Msg::user("tail"),
        ];
        let marker = Some((
            1,
            Usage {
                input: 20_000,
                output: 0,
                cached: 0,
                cached_write: 0,
            },
        ));
        let before = compact::estimate_request_tokens(&history, marker, None, 0);
        let mut skip_round = false;
        let hooks = crate::agent::ext::Extensions::empty();
        let mut ch = CompactHooks {
            hooks: &hooks,
            skip_round: &mut skip_round,
            reason: "trigger",
            focus: None,
        };
        let mut retry = CompactRetry::default();
        let mut updates = Vec::new();
        let mut push = |u: AgentUpdate| updates.push(u);
        let mut sink = StallSink::new(&mut retry, &mut push);
        let mut background = None;
        let after = maybe_compact_with_estimate(
            &model,
            &mut history,
            marker,
            Some(&cfg),
            Some(2),
            None,
            None,
            0,
            &mut sink,
            &mut ch,
            &mut background,
        );
        assert_eq!(after.usage_marker.map(|(covered, _)| covered), Some(1));
        assert_eq!(after.cache_stable, None);
        let after_estimate =
            compact::estimate_request_tokens(&history, after.usage_marker, None, 0);
        assert!(before - after_estimate > 10_000);
        assert!(
            !updates.iter().any(|u| matches!(
                u,
                AgentUpdate::Compacting | AgentUpdate::CompactStalled { .. }
            )),
            "pruning relieved the pressure before any summarizer ran"
        );
        assert!(
            matches!(&history[0], Msg::ToolResult { content, .. } if content.contains("chars of the middle were cut"))
        );
        assert!(
            matches!(&history[1], Msg::ToolResult { content, .. } if content.contains("chars of the middle were cut"))
        );
    }

    #[test]
    #[cfg(unix)]
    fn pending_prompt_triggers_compaction_and_resets_post_summary_state() {
        let model = mock_model(Some(200_000));
        let cfg = compact::CompactConfig {
            trigger_tokens: Some(500),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let hooks = crate::agent::ext::tests::compact_stub_host("folded");
        let mut history = vec![Msg::user("a".repeat(800)), Msg::user("two")];
        let pending = Msg::user(format!(
            "go\n\n[Extension context: ctx]\n{}",
            "z".repeat(900)
        ));
        let overhead = 100;
        let pre = compact::estimate_request_tokens(&history, None, Some(&pending), overhead);
        assert!(pre >= 500, "pending context crosses the trigger: {pre}");
        assert!(
            compact::estimate_request_tokens(&history, None, None, overhead) < 500,
            "history plus schema alone fits"
        );
        let mut skip_round = false;
        let mut ch = CompactHooks {
            hooks: &hooks,
            skip_round: &mut skip_round,
            reason: "trigger",
            focus: None,
        };
        let mut retry = CompactRetry::default();
        retry.failed();
        assert!(!retry.ready(), "drain the one cooldown check");
        let mut updates = Vec::new();
        let mut push = |u: AgentUpdate| updates.push(u);
        let mut sink = StallSink::new(&mut retry, &mut push);
        let mut background = None;
        let after = maybe_compact_with_estimate(
            &model,
            &mut history,
            None,
            Some(&cfg),
            Some(2),
            Some(pre),
            Some(&pending),
            overhead,
            &mut sink,
            &mut ch,
            &mut background,
        );
        assert!(skip_round);
        assert!(matches!(&history[0], Msg::Summary { text } if text == "folded"));
        assert!(
            after.usage_marker.is_none(),
            "the rebuilt history needs a fresh sample"
        );
        assert!(after.cache_stable.is_none());
        assert_eq!(
            (retry.failures, retry.remaining),
            (0, 0),
            "a successful fold resets the retry budget"
        );
        assert!(updates.iter().any(|u| matches!(u, AgentUpdate::Compacting)));
        let post = compact::estimate_request_tokens(
            &history,
            after.usage_marker,
            Some(&pending),
            overhead,
        );
        assert!(
            post < pre,
            "the post-summary estimate uses the rebuilt history"
        );
        assert!(
            post < 500,
            "the rebuilt history is under the trigger: {post}"
        );
    }

    #[test]
    fn cache_anchor_clears_on_image_or_text_rewrite() {
        let unchanged = PrefixRewrite {
            estimate: Some(10),
            changed: false,
        };
        let mut cache_stable = Some(4);
        note_prefix_changes(false, &unchanged, &mut cache_stable, &mut None);
        assert_eq!(cache_stable, Some(4));
        note_prefix_changes(true, &unchanged, &mut cache_stable, &mut None);
        assert_eq!(cache_stable, None);

        let mut cache_stable = Some(4);
        let changed = PrefixRewrite {
            estimate: None,
            changed: true,
        };
        note_prefix_changes(false, &changed, &mut cache_stable, &mut None);
        assert_eq!(cache_stable, None);
    }

    #[test]
    fn pressure_prune_clears_the_cache_anchor() {
        let model = mock_model(Some(100_000));
        let cfg = compact::CompactConfig {
            trigger_tokens: Some(2_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let mut history = vec![
            Msg::user("task"),
            Msg::tool_result("call", "read", "x".repeat(40_000)),
        ];
        let mut skip_round = false;
        let hooks = crate::agent::ext::Extensions::empty();
        let mut ch = CompactHooks {
            hooks: &hooks,
            skip_round: &mut skip_round,
            reason: "trigger",
            focus: None,
        };
        let mut retry = CompactRetry::default();
        let mut ignore = |_| {};
        let mut sink = StallSink::new(&mut retry, &mut ignore);
        let mut background = None;
        let after = maybe_compact_with_estimate(
            &model,
            &mut history,
            None,
            Some(&cfg),
            Some(2),
            None,
            None,
            0,
            &mut sink,
            &mut ch,
            &mut background,
        );
        assert_eq!(after.cache_stable, None);
        assert!(
            matches!(&history[1], Msg::ToolResult { content, .. } if content.contains("chars of the middle were cut"))
        );
    }
}

#[cfg(test)]
mod tests;
