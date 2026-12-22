//! Session persistence: the round appender and the resume replay.
//! Split out of the session loop; the wire shapes live here.

use crate::agent::AgentUpdate;
use crate::core::threads::StoredTurn;
use crate::providers::Msg;

pub(super) struct TaskFailure {
    pub(super) message: String,
    pub(super) text: String,
}

/// The per-task facts every round line carries.
pub(super) struct TaskIdentity<'a> {
    pub(super) task_id: Option<&'a str>,
    pub(super) model: &'a crate::providers::ResolvedModel,
    pub(super) cwd: &'a std::path::Path,
    /// the assembled system prompt — stamped on the thread's first line only
    pub(super) system: Option<&'a str>,
    /// effective thinking effort for the round; stored on the turn so a
    /// resumed conversation restores its own level
    pub(super) thinking: Option<&'a str>,
}

/// Append one agent round to the thread file. A round is the slice of
/// history one model call produced: the pending prompt, the assistant
/// message, its tool results. The trailing no-tool assistant doubles as the
/// line's `response`, exactly as the task-level turn did — a thread file is
/// still one `StoredTurn` JSON object per line, just at round granularity.
#[allow(clippy::too_many_arguments)]
pub(super) fn persist_round(
    store: Option<&crate::core::threads::Store>,
    conversation_id: &mut Option<String>,
    branch_parent: &mut Option<String>,
    persist_error: &mut Option<String>,
    identity: &TaskIdentity<'_>,
    // preallocated turn id from `on_round_start`; None generates one here
    turn_id: Option<&str>,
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
    turn_options.push((
        "thinking".to_string(),
        identity.thinking.unwrap_or("default").to_string(),
    ));
    if let Some(task_id) = identity.task_id {
        turn_options.push(("task_id".into(), task_id.into()));
    }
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
        id: turn_id
            .map(str::to_string)
            .unwrap_or_else(crate::core::db::ulid),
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
            call_id,
            name,
            preview,
            diff,
        } => {
            let mut v = serde_json::json!({
                "type": "tool_start",
                "call_id": call_id,
                "name": name,
                "preview": preview
            });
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
            call_id,
            summary,
            is_error,
            duration,
            attachments,
        } => {
            let mut event = serde_json::json!({
                "type": "tool_end",
                "call_id": call_id,
                "summary": summary,
                "is_error": is_error,
                "durationMs": duration.as_millis() as u64
            });
            // metadata only, and only when something rode: a supervising
            // process learns the image path without a base64 payload it
            // would never use
            if !attachments.is_empty() {
                let metadata: Vec<_> = attachments
                    .iter()
                    .map(|attachment| attachment.without_payload())
                    .collect();
                event["attachments"] = serde_json::json!(metadata);
            }
            event
        }
        AgentUpdate::TurnEnd { usage } => {
            serde_json::json!({"type": "turn_end", "usage": usage_json(usage.as_ref())})
        }
        AgentUpdate::Compacted { removed, usage } => {
            serde_json::json!({
                "type": "compacted",
                "removed": removed,
                "usage": usage_json(usage.as_ref())
            })
        }
        AgentUpdate::Compacting => serde_json::json!({"type": "compacting"}),
        AgentUpdate::CompactStalled { reason } => {
            serde_json::json!({"type": "compact_stalled", "reason": reason})
        }
        AgentUpdate::StreamRecovered { chars, error } => {
            serde_json::json!({"type": "stream_recovered", "chars": chars, "error": error})
        }
        AgentUpdate::StreamContinued { chars, error } => {
            serde_json::json!({"type": "stream_continued", "chars": chars, "error": error})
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
pub(super) fn usage_json(usage: Option<&crate::core::http::Usage>) -> serde_json::Value {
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
pub(super) fn session_json(thread: Option<&str>, cwd: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "type": "session",
        "thread": thread,
        "cwd": cwd.display().to_string(),
    })
}

/// Write one event line and flush: consumers read the stream live, so a
/// buffered event would stall their progress display.
pub(super) fn emit_event(event: &serde_json::Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

/// Stored turns keep provenance, not pixels: `threads/<id>.jsonl` would
/// otherwise hold every attachment of every round again — a handful of
/// screenshots grows a thread file into tens of MB — and `rehydrated` puts the
/// bytes back from their sources on resume.
pub(super) fn stored_messages(msgs: &[Msg]) -> Vec<Msg> {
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
pub(super) fn rehydrated(m: &Msg) -> Msg {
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
    /// the last recorded thinking effort on the active branch (`Some(None)`
    /// means the round ran on model default)
    pub thinking: Option<Option<String>>,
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
    let mut thinking: Option<Option<String>> = None;
    for turn in chain.iter().map(|&i| &turns[i]) {
        if system.is_none() {
            system = turn.system.clone();
        }
        if let Some((_, value)) = turn.options.iter().find(|(key, _)| key == "thinking") {
            thinking = Some(if value.is_empty() || value == "default" {
                None
            } else {
                Some(value.clone())
            });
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
    let start = super::images::image_window_start(&msgs).unwrap_or(0);
    for m in &mut msgs[start..] {
        let restored = rehydrated(m);
        *m = restored;
    }
    Ok(Rebuilt {
        messages: msgs,
        system,
        usage,
        thinking,
    })
}
