//! Context compaction: estimate tokens (last usage + chars/4 tail), cut at a
//! turn boundary keeping a recent window, and summarize the dropped prefix
//! with one tool-free LLM call (one strategy, no menu).

use crate::core::http::{Event, Usage};
use crate::providers::Msg;
use crate::providers::PromptInput;

/// Room kept free below a model's window before automatic compaction.
/// `agent.compact_buffer` accepts either an integer token count or a
/// percentage string (`"15%"`, up to two decimals, 1..99%).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactBuffer {
    /// Hundredths of a percent of the window (1500 = 15%).
    Percent(u32),
    Tokens(u64),
}

impl CompactBuffer {
    /// Parse the `agent.compact_buffer` JSON value. Numbers are token counts;
    /// strings are percentages such as `"15%"` or `"12.5%"`.
    pub fn from_value(value: &serde_json::Value) -> Result<CompactBuffer, String> {
        use serde_json::Value;
        match value {
            Value::Number(n) => match n.as_u64() {
                Some(tokens) if tokens > 0 => Ok(CompactBuffer::Tokens(tokens)),
                _ => Err("must be a positive integer token count or a percentage string".into()),
            },
            Value::String(raw) => {
                let text = raw.trim();
                let Some(number) = text.strip_suffix('%').map(str::trim) else {
                    return Err("must be a positive integer token count or a percentage string like \"15%\"".into());
                };
                let (whole, frac) = number.split_once('.').unwrap_or((number, ""));
                if whole.is_empty()
                    || !whole.bytes().all(|b| b.is_ascii_digit())
                    || frac.len() > 2
                    || !frac.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(format!(
                        "invalid percentage '{raw}' (use 1-99%, at most two decimals)"
                    ));
                }
                let whole: u32 = whole
                    .parse()
                    .map_err(|_| format!("invalid percentage '{raw}'"))?;
                let frac: u32 = if frac.is_empty() {
                    0
                } else if frac.len() == 1 {
                    frac.parse::<u32>().unwrap_or(0) * 10
                } else {
                    frac.parse::<u32>().unwrap_or(0)
                };
                let bp = whole
                    .checked_mul(100)
                    .and_then(|v| v.checked_add(frac))
                    .ok_or_else(|| format!("invalid percentage '{raw}'"))?;
                if !(100..=9900).contains(&bp) {
                    return Err(format!(
                        "invalid percentage '{raw}' (use 1-99%, at most two decimals)"
                    ));
                }
                Ok(CompactBuffer::Percent(bp))
            }
            _ => Err("must be a positive integer token count or a percentage string".into()),
        }
    }

    /// Tokens reserved below the window for this configured buffer. A token
    /// count at least as large as the window is ignored (default applies).
    fn reserve(self, window: u64) -> u64 {
        match self {
            CompactBuffer::Percent(bp) => window.saturating_mul(u64::from(bp)) / 10_000,
            CompactBuffer::Tokens(tokens) if tokens < window => tokens,
            CompactBuffer::Tokens(_) => default_reserve(window),
        }
    }
}

/// Default percentage of the window kept as room for the next reply and the
/// summarizer request.
pub const RESERVE_SHARE_PERCENT: u64 = 15;
/// Default minimum reserve for windows at least twice this size.
pub const RESERVE_MIN_WINDOW: u64 = 32_768;
/// Default minimum reserve for larger windows (below 32k the 15% share is
/// used by itself, matching the shared OpenCode/DSH-shaped policy).
pub const RESERVE_TOKENS: u64 = 16_384;

fn default_reserve(window: u64) -> u64 {
    let share = window.saturating_mul(RESERVE_SHARE_PERCENT) / 100;
    if window >= RESERVE_MIN_WINDOW {
        share.max(RESERVE_TOKENS)
    } else {
        share
    }
}

#[derive(Clone)]
pub struct CompactConfig {
    /// The auto-compaction trigger in tokens (`agent.compact_at_tokens`).
    /// `None` leaves it unconfigured — a known window then anchors the
    /// trigger at `window - reserve`, an unknown one turns auto-compaction
    /// off. `Some(0)` switches it off explicitly; `Some(n)` can only tighten
    /// below `window - reserve` (the compaction module).
    /// A provider that refuses a prompt still forces one, so a session that
    /// ran into a wall is not left there.
    pub trigger_tokens: Option<u64>,
    /// The tail compaction keeps (20k by default).
    pub keep_recent_tokens: u64,
    /// `agent.compact_buffer`: percentage or token buffer below the window;
    /// `None` uses the default 15% / 16k policy.
    pub buffer: Option<CompactBuffer>,
    /// Precompute the built-in summary shortly before the trigger while the
    /// main request keeps going (`agent.background_compaction`). Off by
    /// default in direct `CompactConfig::default` (tests); settings default it on.
    pub background: bool,
}

impl Default for CompactConfig {
    fn default() -> CompactConfig {
        CompactConfig {
            trigger_tokens: None,
            keep_recent_tokens: 20_000,
            buffer: None,
            background: false,
        }
    }
}

impl CompactConfig {
    /// The keep-recent window this trigger can honor. A fixed
    /// `keep_recent_tokens` is only meaningful against the trigger it was
    /// chosen for: at a small one a 32k tail is most of the budget, so
    /// `find_cut` finds no boundary that holds it and returns `None` —
    /// compaction then silently never runs and the run dies on the provider's
    /// context error instead. Half the trigger is the ceiling: enough that a
    /// cut can always be found once pressure is real, small enough that the
    /// kept tail does not crowd out the summary that replaces everything before
    /// it.
    pub fn effective_trigger(&self, window: Option<u64>) -> u64 {
        effective_trigger(self.trigger_tokens, self.buffer, window)
    }

    pub fn effective_keep_recent(&self, trigger: u64) -> u64 {
        if trigger == 0 {
            // nothing to scale against: keep what the config asks for
            return self.keep_recent_tokens;
        }
        self.keep_recent_tokens.min(trigger / 2)
    }
}

/// Token cost of text: ASCII ≈ 1 token per 4 chars, CJK/fullwidth ≈ 1 token
/// per char (a space-free Chinese sentence would otherwise be undercounted
/// 3-4x, making `/status` and compaction trigger too late).
pub(crate) fn text_tokens(text: &str) -> u64 {
    // pure-ASCII text is the common case (and the bulk of most histories):
    // every ASCII char is narrow, so skip the per-char width lookup
    if text.is_ascii() {
        return (text.len() as u64).div_ceil(4);
    }
    let mut ascii = 0u64;
    let mut wide = 0u64;
    for ch in text.chars() {
        if crate::core::render_md::char_width(ch) >= 2 {
            wide += 1;
        } else {
            ascii += 1;
        }
    }
    ascii.div_ceil(4) + wide
}

/// Token cost of a compact JSON value without allocating its serialized
/// string: the same ASCII/CJK estimate `text_tokens` gives the serialized
/// form, counted directly from the value (numbers format through a counting
/// `fmt::Write` sink).
pub(crate) fn json_tokens(value: &serde_json::Value) -> u64 {
    let mut counter = JsonTokenCounter::default();
    counter.value(value);
    counter.ascii.div_ceil(4) + counter.wide
}

#[derive(Default)]
struct JsonTokenCounter {
    ascii: u64,
    wide: u64,
}

struct AsciiCounter(u64);

impl std::fmt::Write for AsciiCounter {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0 += text.len() as u64;
        Ok(())
    }
}

impl JsonTokenCounter {
    fn ascii(&mut self, count: u64) {
        self.ascii += count;
    }

    fn ch(&mut self, ch: char) {
        if crate::core::render_md::char_width(ch) >= 2 {
            self.wide += 1;
        } else {
            self.ascii += 1;
        }
    }

    fn string(&mut self, text: &str) {
        self.ascii(2);
        if text.is_ascii() && !text.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20) {
            self.ascii(text.len() as u64);
            return;
        }
        for ch in text.chars() {
            match ch {
                '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => self.ascii(2),
                c if (c as u32) < 0x20 => self.ascii(6),
                c => self.ch(c),
            }
        }
    }

    fn value(&mut self, value: &serde_json::Value) {
        use serde_json::Value;
        match value {
            Value::Null => self.ascii(4),
            Value::Bool(true) => self.ascii(4),
            Value::Bool(false) => self.ascii(5),
            Value::Number(number) => {
                let mut sink = AsciiCounter(0);
                let _ = std::fmt::Write::write_fmt(&mut sink, format_args!("{number}"));
                self.ascii(sink.0);
            }
            Value::String(text) => self.string(text),
            Value::Array(items) => {
                self.ascii(2);
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.ascii(1);
                    }
                    self.value(item);
                }
            }
            Value::Object(map) => {
                self.ascii(2);
                for (i, (key, item)) in map.iter().enumerate() {
                    if i > 0 {
                        self.ascii(1);
                    }
                    self.string(key);
                    self.ascii(1);
                    self.value(item);
                }
            }
        }
    }
}

/// Rough token cost of one message (text estimate plus a per-message overhead).
pub(crate) fn msg_tokens(msg: &Msg) -> u64 {
    let text: &str = match msg {
        Msg::User { text, .. } | Msg::Summary { text } => text,
        Msg::Assistant {
            text,
            tool_calls,
            reasoning,
            ..
        } => {
            let calls: u64 = tool_calls
                .iter()
                .map(|c| text_tokens(&c.name) + json_tokens(&c.arguments) + 8) // tool-call overhead
                .sum();
            // a replayed thinking trace rides the wire (and the context
            // window) like any other content; pricing it keeps the
            // compaction trigger from lagging the real prompt size on
            // hosts that require the trace back
            let trace = reasoning.as_deref().map(text_tokens).unwrap_or(0);
            return text_tokens(text) + calls + trace + 16;
        }
        Msg::ToolResult { content, .. } => content,
    };
    text_tokens(text) + 16
}

/// Estimate the context size: the last reported usage covers the first
/// `covered` messages; everything after is estimated at chars/4.
pub fn estimate_tokens(history: &[Msg], usage_marker: Option<(usize, Usage)>) -> u64 {
    match usage_marker {
        Some((covered, u)) => {
            let trailing: u64 = history[covered.min(history.len())..]
                .iter()
                .map(msg_tokens)
                .sum();
            u.input.saturating_add(u.output).saturating_add(trailing)
        }
        None => history.iter().map(msg_tokens).sum(),
    }
}

/// Estimate the occupancy of the next request: the pending prompt (with any
/// extension context appended to it) is never covered by a provider sample,
/// so it is always added. Without a sample the heuristic request overhead
/// (system prompt and tool schemas) is added too; with one it is already part
/// of the reported input and must not be counted twice.
pub(crate) fn estimate_request_tokens(
    history: &[Msg],
    usage_marker: Option<(usize, Usage)>,
    pending: Option<&Msg>,
    request_overhead: u64,
) -> u64 {
    let base = if usage_marker.is_some() {
        estimate_tokens(history, usage_marker)
    } else {
        estimate_tokens(history, None).saturating_add(request_overhead)
    };
    base.saturating_add(pending.map(msg_tokens).unwrap_or(0))
}

/// Does this much context cross the trigger? `0` means automatic compaction is
/// off — there is no line to cross, and this side does not invent one; a
/// provider that refuses a prompt is what still stops a run that went too far.
pub fn should_compact(estimate: u64, trigger: u64) -> bool {
    trigger > 0 && estimate >= trigger
}

/// The auto-compaction trigger. Unconfigured (`None`) with a known window
/// means `window - reserve` — auto-compaction is on by default, anchored to
/// the window, never to a running count. The default reserve is 15% of the
/// window, at least 16k for windows >= 32k; `agent.compact_buffer` overrides
/// it with a token count or percentage. An unknown window (or one whose
/// reserve leaves no room) turns it off: no invented fallback threshold. An
/// explicit `Some(0)` also turns it off. A configured trigger can only
/// tighten below the ceiling.
pub fn effective_trigger(
    configured: Option<u64>,
    buffer: Option<CompactBuffer>,
    window: Option<u64>,
) -> u64 {
    let Some(window) = window else {
        return 0;
    };
    let reserve = match buffer {
        Some(buffer) => buffer.reserve(window),
        None => default_reserve(window),
    };
    let ceiling = window.saturating_sub(reserve);
    if ceiling == 0 {
        return 0;
    }
    match configured {
        Some(0) => 0,
        Some(n) => n.min(ceiling),
        None => ceiling,
    }
}

/// Fingerprint of the summarizer-visible prefix, used to verify a
/// background summary still describes the untouched history prefix.
pub(crate) fn prefix_fingerprint(prefix: &[Msg]) -> [u8; 32] {
    match prefix.first() {
        Some(Msg::Summary { text }) => {
            let conversation = serialize_prefix(&prefix[1..]);
            summary_fingerprint(Some(text), &conversation)
        }
        _ => {
            let conversation = serialize_prefix(prefix);
            summary_fingerprint(None, &conversation)
        }
    }
}

fn summary_fingerprint(previous: Option<&str>, conversation: &str) -> [u8; 32] {
    match previous {
        // incremental summaries show the full previous summary, not just the
        // truncated copy in `serialize_prefix`: hash the full text so editing
        // it beyond the entry cap invalidates a prepared summary
        Some(previous) => {
            // length-framed fields: a delimiter inside either text could
            // otherwise make two different prefixes hash alike
            let mut payload = Vec::with_capacity(previous.len() + conversation.len() + 16);
            payload.extend_from_slice(&(previous.len() as u64).to_le_bytes());
            payload.extend_from_slice(previous.as_bytes());
            payload.extend_from_slice(&(conversation.len() as u64).to_le_bytes());
            payload.extend_from_slice(conversation.as_bytes());
            crate::core::sha256::digest(&payload)
        }
        None => crate::core::sha256::digest(conversation.as_bytes()),
    }
}

/// A summary computed on a worker thread before the trigger is crossed. The
/// live loop keeps working while the summarizer streams; when compaction is
/// due and the history prefix still matches, the prepared summary is applied
/// instead of blocking the next round. A finished result that was never
/// applied still carries its provider usage to the run for accounting.
pub struct BackgroundSummary {
    cut: usize,
    fingerprint: [u8; 32],
    /// The prefix matched at start or on the last recheck; the loop clears
    /// this whenever a rewrite pass may have touched history, so waiting
    /// rounds do not reserialize and rehash an unchanged prefix.
    verified: bool,
    receiver: std::sync::mpsc::Receiver<Result<(String, Option<Usage>), String>>,
}

impl BackgroundSummary {
    pub fn start(
        model: &crate::providers::ResolvedModel,
        history: &[Msg],
        cut: usize,
    ) -> Option<Self> {
        if cut == 0 || cut > history.len() {
            return None;
        }
        let input = SummaryInput::from_prefix(&history[..cut]);
        let fingerprint = summary_input_fingerprint(&input);
        let model = model.clone();
        let (tx, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = summarize_prepared(&model, input, None);
            let _ = tx.send(result);
        });
        Some(BackgroundSummary {
            cut,
            fingerprint,
            verified: true,
            receiver,
        })
    }

    /// Report that a rewrite pass may have changed the history prefix.
    pub fn note_history_changed(&mut self) {
        self.verified = false;
    }

    /// Whether the current history still begins with the summarized prefix.
    pub fn matches(&self, history: &[Msg]) -> bool {
        self.cut <= history.len() && prefix_fingerprint(&history[..self.cut]) == self.fingerprint
    }

    /// Check the prefix, reusing the last successful check while no caller
    /// has reported a rewrite. A shorter history invalidates the cache so a
    /// later growth must rehash instead of reusing the old verification.
    pub fn matches_cached(&mut self, history: &[Msg]) -> bool {
        if history.len() < self.cut {
            self.verified = false;
            return false;
        }
        if self.verified {
            return true;
        }
        self.verified = self.matches(history);
        self.verified
    }

    /// Non-blocking result poll; `None` means the worker is still running.
    pub fn try_take(&mut self) -> Option<Result<(String, Option<Usage>), String>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(
                "background summarizer exited without a result".to_string(),
            )),
        }
    }

    pub fn cut(&self) -> usize {
        self.cut
    }
}

/// Should this round rewrite the conversation prefix (trim old attachments,
/// project stale tool results)? Those passes save input tokens on every
/// later request, but a mid-history edit invalidates the provider's cached
/// prefix from the change point on: below real pressure the cache they break
/// is worth more than the tokens they would save, so they wait. The gate is
/// half the trigger — comfortably before compaction (`should_compact`), so
/// there is room to relieve pressure without ever calling the summarizer. With
/// automatic compaction off nothing else guards the request, so the passes run
/// every round.
pub fn rewrite_prefix(estimate: u64, trigger: u64) -> bool {
    trigger == 0 || estimate >= trigger / 2
}

/// Find the cut point: the latest turn boundary whose kept tail still holds
/// at least `keep_recent_tokens` (the minimal cut preserving the window).
/// Boundaries are User, Summary and Assistant messages — an assistant stays
/// glued to the tool results that follow it, and a cut never lands ON a
/// ToolResult (that would orphan it from its assistant). Returns None when
/// nothing can be dropped.
pub fn find_cut(history: &[Msg], keep_recent: u64) -> Option<usize> {
    let mut kept = 0u64;
    for i in (1..history.len()).rev() {
        kept += msg_tokens(&history[i]);
        let boundary = matches!(
            history[i],
            Msg::User { .. } | Msg::Summary { .. } | Msg::Assistant { .. }
        );
        if boundary && kept >= keep_recent {
            return Some(i);
        }
    }
    None
}

const SUMMARIZER_SYSTEM: &str = "You are a context summarization assistant. Your task is to read a \
                                 conversation between a user and an AI assistant, then produce a \
                                 structured summary following the exact format specified. Do NOT \
                                 continue the conversation. Do NOT respond to any questions in the \
                                 conversation. ONLY output the structured summary.";

const SECTIONS: &str = "## Goal\n\
                         [What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]\n\
                         \n\
                         ## Constraints & Preferences\n\
                         - [Any constraints, preferences, or requirements mentioned by user]\n\
                         - [Or \"(none)\" if none were mentioned]\n\
                         \n\
                         ## Progress\n\
                         ### Done\n\
                         - [x] [Completed tasks/changes]\n\
                         \n\
                         ### In Progress\n\
                         - [ ] [Current work]\n\
                         \n\
                         ### Blocked\n\
                         - [Issues preventing progress, if any]\n\
                         \n\
                         ## Key Decisions\n\
                         - **[Decision]**: [Brief rationale]\n\
                         \n\
                         ## Next Steps\n\
                         1. [Ordered list of what should happen next]\n\
                         \n\
                         ## Critical Context\n\
                         - [Any data, examples, or references needed to continue]\n\
                         - [Or \"(none)\" if not applicable]\n\
                         \n\
                         Keep each section concise. Preserve exact file paths, function names, and \
                         error messages.";

const TEMPLATE: &str = "The messages above are a conversation to summarize. Create a structured \
                        context checkpoint summary that another LLM will use to continue the work.\n\
                        \n\
                        Use this EXACT format:\n\
                        \n";

const UPDATE_TEMPLATE: &str = "The messages above are NEW conversation messages to incorporate into \
                              the existing summary provided in <previous-summary> tags.\n\
                              \n\
                              Update the existing structured summary with new information. RULES:\n\
                              - PRESERVE all existing information from the previous summary\n\
                              - ADD new progress, decisions, and context from the new messages\n\
                              - UPDATE the Progress section: move items from \"In Progress\" to \"Done\" when completed\n\
                              - UPDATE \"Next Steps\" based on what was accomplished\n\
                              - PRESERVE exact file paths, function names, and error messages\n\
                              - If something is no longer relevant, you may remove it\n\
                              \n\
                              Use this EXACT format:\n\
                              \n";

/// Keep the summarizer's own request bounded: per-message truncation alone
/// still lets a long prefix overflow the context window.
const MAX_SUMMARY_INPUT_CHARS: usize = 48 * 1024;

const PREFIX_ENTRY_MAX_BYTES: usize = 2000;

/// Builds one bounded prefix entry without first formatting the whole message:
/// an oversized tool result or message text would otherwise allocate its full
/// contents only to be cut back to the same 2000-byte cap.
struct BoundedEntry {
    text: String,
    limit: usize,
    truncated: bool,
}

impl BoundedEntry {
    fn new(limit: usize) -> Self {
        BoundedEntry {
            text: String::with_capacity(64),
            limit,
            truncated: false,
        }
    }

    fn push_str(&mut self, text: &str) {
        if self.truncated || text.is_empty() {
            return;
        }
        let remaining = self.limit.saturating_sub(self.text.len());
        if text.len() <= remaining {
            self.text.push_str(text);
        } else {
            let keep = crate::core::text::floor_boundary(text, remaining);
            self.text.push_str(&text[..keep]);
            self.truncated = true;
        }
    }

    fn finish(mut self) -> String {
        if self.truncated {
            self.text.push('…');
        }
        self.text
    }
}

impl std::fmt::Write for BoundedEntry {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.push_str(text);
        Ok(())
    }
}

/// Serialize a message prefix for the summarizer, truncating each entry and
/// then applying a total budget while preserving the first and newest entries.
pub(crate) fn serialize_prefix(prefix: &[Msg]) -> String {
    use std::fmt::Write as _;
    let mut entries = Vec::with_capacity(prefix.len());
    for msg in prefix {
        let mut entry = BoundedEntry::new(PREFIX_ENTRY_MAX_BYTES);
        match msg {
            Msg::User { text, .. } => {
                let _ = write!(&mut entry, "user: {text}");
            }
            Msg::Summary { text } => {
                let _ = write!(&mut entry, "prior summary: {text}");
            }
            Msg::Assistant {
                text, tool_calls, ..
            } => {
                let _ = write!(&mut entry, "assistant: {text}");
                if !tool_calls.is_empty() {
                    entry.push_str("\n  tool calls: ");
                    for (index, call) in tool_calls.iter().enumerate() {
                        if entry.truncated {
                            break;
                        }
                        if index > 0 {
                            entry.push_str("; ");
                        }
                        let _ = write!(&mut entry, "{}({})", call.name, call.arguments);
                    }
                }
            }
            Msg::ToolResult {
                name,
                content,
                error,
                ..
            } => {
                let flag = if error.is_some() { " (error)" } else { "" };
                let _ = write!(&mut entry, "tool result {name}{flag}: {content}");
            }
        }
        entries.push(entry.finish());
    }
    let total: usize = entries.iter().map(|entry| entry.len() + 2).sum();
    if total <= MAX_SUMMARY_INPUT_CHARS {
        return entries.join("\n\n") + if entries.is_empty() { "" } else { "\n\n" };
    }
    let mut out = String::new();
    if let Some(first) = entries.first() {
        out.push_str(first);
        out.push_str("\n\n[older messages omitted from summarizer input]\n\n");
    }
    let mut tail = String::new();
    for entry in entries.iter().skip(1).rev() {
        let addition = if tail.is_empty() {
            entry.len()
        } else {
            entry.len() + 2
        };
        if out.len() + tail.len() + addition > MAX_SUMMARY_INPUT_CHARS {
            break;
        }
        if !tail.is_empty() {
            tail.insert_str(0, "\n\n");
        }
        tail.insert_str(0, entry);
    }
    out.push_str(&tail);
    out.push_str("\n\n");
    out
}

/// What one summarizer call needs after its bounded serialization has been
/// computed: an incremental update carries the full previous summary and only
/// the new conversation, while a fresh summary carries the whole prefix.
struct SummaryInput {
    previous_summary: Option<String>,
    conversation: String,
}

impl SummaryInput {
    fn from_prefix(prefix: &[Msg]) -> Self {
        match prefix.first() {
            Some(Msg::Summary { text }) => SummaryInput {
                previous_summary: Some(text.clone()),
                conversation: serialize_prefix(&prefix[1..]),
            },
            _ => SummaryInput {
                previous_summary: None,
                conversation: serialize_prefix(prefix),
            },
        }
    }
}

fn summary_input_fingerprint(input: &SummaryInput) -> [u8; 32] {
    summary_fingerprint(input.previous_summary.as_deref(), &input.conversation)
}

fn summarize_prompt(input: &SummaryInput, focus: Option<&str>) -> String {
    let template = if input.previous_summary.is_some() {
        UPDATE_TEMPLATE
    } else {
        TEMPLATE
    };
    let mut prompt = String::with_capacity(
        template.len()
            + SECTIONS.len()
            + input.conversation.len()
            + input.previous_summary.as_ref().map_or(0, String::len)
            + focus.map_or(0, str::len)
            + 128,
    );
    prompt.push_str(template);
    if let Some(focus) = focus.filter(|focus| !focus.trim().is_empty()) {
        prompt.push_str("\n\nAdditional focus: ");
        prompt.push_str(focus);
    }
    prompt.push('\n');
    prompt.push_str(SECTIONS);
    prompt.push_str("\n\n");
    if let Some(previous) = input.previous_summary.as_deref() {
        prompt.push_str("<previous-summary>\n");
        prompt.push_str(previous);
        prompt.push_str("\n</previous-summary>\n\n<conversation>\n");
    } else {
        prompt.push_str("<conversation>\n");
    }
    prompt.push_str(&input.conversation);
    prompt.push_str("</conversation>");
    prompt
}

/// Append extension-owned context that must survive the summary. The core
/// deliberately treats each item as opaque text and does not know which tool
/// or extension produced it.
pub(crate) fn append_preserved(mut summary: String, items: &[String]) -> String {
    for item in items {
        if !item.trim().is_empty() {
            summary.push_str("\n\n");
            summary.push_str(item);
        }
    }
    summary
}

/// Run the summarization call: streaming, no tools. A prefix that already
/// starts with a summary is an incremental update (the
/// `UPDATE_SUMMARIZATION_PROMPT`), not a from-scratch re-summary.
pub fn summarize(
    model: &crate::providers::ResolvedModel,
    prefix: &[Msg],
    focus: Option<&str>,
) -> Result<(String, Option<Usage>), String> {
    summarize_prepared(model, SummaryInput::from_prefix(prefix), focus)
}

fn summarize_prepared(
    model: &crate::providers::ResolvedModel,
    input: SummaryInput,
    focus: Option<&str>,
) -> Result<(String, Option<Usage>), String> {
    // a manual compaction can carry user instructions for what the summary
    // must keep; they extend the template before the section list so the
    // summarizer reads them as emphasis, not as part of the conversation
    let prompt = summarize_prompt(&input, focus);
    let request = PromptInput {
        max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
        system: Some(SUMMARIZER_SYSTEM),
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
    let mut usage = None;
    model.stream(&request, true, &mut |event| match event {
        Event::Delta(t) => text.push_str(&t),
        Event::Usage(u) => usage = Some(u),
        Event::Done { usage: u, .. } if u.is_some() => usage = u,
        _ => {}
    })?;
    Ok((text.trim().to_string(), usage))
}

/// How many of the most recent attachment-bearing messages keep their
/// images/documents. Multimodal blocks are the most expensive context
/// there is and the worst-cached; old screenshots rarely matter to the
/// current work, so everything older than the last few becomes a note.
/// The parallel per-request cap on billing is
/// `session::IMAGE_TURNS_KEPT` (per user turn, pixels only) — a separate
/// budget; the two stay in step only by deliberate change.
pub const KEEP_ATTACHMENT_MESSAGES: usize = 2;

/// Replace attachments older than the last [`KEEP_ATTACHMENT_MESSAGES`]
/// attachment-bearing messages with a textual note (name + mime). The
/// saved input tokens apply to every subsequent request; the one-time
/// prefix shift costs a single cache miss. Idempotent: trimmed messages
/// carry no attachments, so a second pass changes nothing.
pub fn trim_old_attachments(history: &mut [Msg]) -> bool {
    let mut keep_left = KEEP_ATTACHMENT_MESSAGES;
    let mut changed = false;
    for msg in history.iter_mut().rev() {
        let (text, attachments): (&mut String, &mut Vec<crate::providers::Attachment>) = match msg {
            Msg::User { text, attachments } => (text, attachments),
            Msg::ToolResult {
                content,
                attachments,
                ..
            } => (content, attachments),
            _ => continue,
        };
        if attachments.is_empty() {
            continue;
        }
        if keep_left > 0 {
            keep_left -= 1;
            continue;
        }
        let names: Vec<String> = attachments
            .iter()
            .map(|a| {
                let name = a
                    .filename
                    .clone()
                    .or_else(|| a.path.clone())
                    .or_else(|| a.url.clone())
                    .unwrap_or_else(|| "unnamed".to_string());
                format!("{name} ({})", a.mime_type)
            })
            .collect();
        attachments.clear();
        text.push_str(&format!(
            "\n\n[earlier attachments dropped from context: {}]",
            names.join(", ")
        ));
        changed = true;
    }
    changed
}

/// Pruning sizes (the compaction-tool-result-pruner defaults, in chars
/// not bytes): a tool result over the threshold becomes its head, a marker
/// naming what was cut, and its tail. Head + tail stay under the threshold,
/// so a pruned result never re-qualifies and a second pass is a no-op. The
/// cut middle is dropped — compaction is lossy, and the untouched
/// original still lives in the thread file and the session log.
pub const PRUNE_THRESHOLD_CHARS: usize = 8192;
pub const PRUNE_HEAD_CHARS: usize = 4096;
pub const PRUNE_TAIL_CHARS: usize = 1024;

/// The stale-prefix pass only touches outright dumps: 32k chars is ~8k
/// tokens of ASCII (more of CJK) — a result that big re-sent every round is
/// the single most expensive thing a session can carry, while results below
/// it may still be read verbatim by the model and are left alone until
/// compaction pressure lowers the bar to [`PRUNE_THRESHOLD_CHARS`].
pub const STALE_PRUNE_THRESHOLD_CHARS: usize = 32_768;
/// How many trailing messages count as fresh (never stale-pruned): the
/// current task's recent tool results, which the model is most likely to
/// still need verbatim.
pub const KEEP_FRESH_MESSAGES: usize = 6;

/// Project one over-budget tool result down to head + marker + tail. `None`
/// when the result fits. Returns the projected text and the tokens it keeps
/// out of the next request.
fn prune_one(content: &str, threshold: usize) -> Option<(String, u64)> {
    // bytes are an upper bound on chars: skip the full scan for the common
    // result that cannot possibly cross the char threshold
    if content.len() <= threshold {
        return None;
    }
    let total = content.chars().count();
    if total <= threshold {
        return None;
    }
    // char-indexed cuts: byte offsets would split CJK text mid-codepoint
    let head_end = content
        .char_indices()
        .nth(PRUNE_HEAD_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    let tail_start = content
        .char_indices()
        .nth_back(PRUNE_TAIL_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let head = &content[..head_end];
    let tail = &content[tail_start..];
    let dropped = total - PRUNE_HEAD_CHARS - PRUNE_TAIL_CHARS;
    let projected = format!(
        "{head}\n[... {dropped} chars of the middle were cut to fit the context window; \
         re-run the command or re-read the file if you need them ...]\n{tail}"
    );
    let freed = text_tokens(content).saturating_sub(text_tokens(&projected));
    Some((projected, freed))
}

/// What one pruning pass did: how many results were projected down, and the
/// tokens that frees in the next request (the provider usage figure the
/// estimate rests on still covers the un-pruned prefix).
#[derive(Debug, PartialEq, Eq)]
pub struct PrunedResults {
    pub count: usize,
    pub freed_tokens: u64,
    /// The part of `freed_tokens` located inside the provider-covered prefix;
    /// only that part may be credited against the calibrated usage marker, as
    /// trailing messages were already priced locally.
    pub covered_freed_tokens: u64,
}

/// Replace over-budget tool-result text with head + marker + tail. Runs only
/// once compaction pressure is confirmed, before the summarizer picks its
/// cut — it costs no model call and may relieve enough to skip
/// summarization entirely (the caller subtracts `freed_tokens` to see that).
pub fn prune_tool_results(history: &mut [Msg]) -> PrunedResults {
    let len = history.len();
    prune_matching(history, PRUNE_THRESHOLD_CHARS, len, 0)
}

/// The every-round pass, run before each request regardless of compaction
/// pressure: results over [`STALE_PRUNE_THRESHOLD_CHARS`] in the stale
/// prefix (everything before the last [`KEEP_FRESH_MESSAGES`] messages) are
/// projected down too. Recent results stay verbatim — the model usually
/// needs those — while a huge one from earlier in the task stops being
/// re-sent every round.
pub fn prune_stale_tool_results(history: &mut [Msg]) -> PrunedResults {
    let stale_up_to = history.len().saturating_sub(KEEP_FRESH_MESSAGES);
    prune_matching(history, STALE_PRUNE_THRESHOLD_CHARS, stale_up_to, 0)
}

pub(crate) fn prune_tool_results_covered(history: &mut [Msg], covered: usize) -> PrunedResults {
    let len = history.len();
    prune_matching(history, PRUNE_THRESHOLD_CHARS, len, covered)
}

pub(crate) fn prune_stale_tool_results_covered(
    history: &mut [Msg],
    covered: usize,
) -> PrunedResults {
    let stale_up_to = history.len().saturating_sub(KEEP_FRESH_MESSAGES);
    prune_matching(history, STALE_PRUNE_THRESHOLD_CHARS, stale_up_to, covered)
}

fn prune_matching(
    history: &mut [Msg],
    threshold: usize,
    up_to: usize,
    covered: usize,
) -> PrunedResults {
    let mut out = PrunedResults {
        count: 0,
        freed_tokens: 0,
        covered_freed_tokens: 0,
    };
    for (index, msg) in history[..up_to].iter_mut().enumerate() {
        let Msg::ToolResult { content, .. } = msg else {
            continue;
        };
        let Some((projected, freed)) = prune_one(content, threshold) else {
            continue;
        };
        *content = projected;
        out.count += 1;
        out.freed_tokens += freed;
        if index < covered {
            out.covered_freed_tokens += freed;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(s: &str) -> Msg {
        Msg::user(s)
    }

    /// The prefix-rewrite gate must sit strictly below the compaction gate:
    /// otherwise history gets rewritten every round for nothing (breaking
    /// the cache), or pressure only appears once summarization is already
    /// the only option left.
    #[test]
    fn rewrite_gate_fires_before_compaction() {
        let cfg = CompactConfig {
            trigger_tokens: Some(100_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        };
        let trigger = cfg.trigger_tokens.unwrap_or(0);
        assert!(
            !rewrite_prefix(49_999, trigger),
            "just under half: no rewrite"
        );
        assert!(rewrite_prefix(50_000, trigger), "at half: rewrite");
        assert!(rewrite_prefix(60_000, trigger));
        // and it must have fired well before the summarizer is due
        assert!(
            !should_compact(50_000, trigger),
            "at the rewrite gate compaction must still have room"
        );
        assert!(should_compact(100_000, trigger), "at the trigger: compact");
        // with compaction off there is no gate to sit under: nothing else
        // guards the request, so the cheap passes run every round
        assert!(rewrite_prefix(0, 0));
        assert!(!should_compact(u64::MAX, 0));
    }

    #[test]
    fn cjk_text_is_not_undercounted() {
        // 16 ASCII -> ~4 tokens; 16 Chinese chars -> ~16 tokens (not ~4),
        // so a Chinese-heavy conversation triggers compaction at the right time
        let ascii = text_tokens(&"a".repeat(16));
        let cjk = text_tokens(&"中".repeat(16));
        assert_eq!(ascii, 4);
        assert_eq!(cjk, 16, "CJK must count ~1 token/char, not chars/4");
        assert!(cjk >= ascii * 3, "CJK must not be undercounted 3-4x");
    }

    #[test]
    fn cut_lands_on_a_boundary_never_a_tool_result() {
        let call = |id: &str| super::super::ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
        };
        // a single-task history: [user, asst+call, result, user, asst]
        let history = vec![
            user(&"x".repeat(400)),
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![call("1")],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("1", "bash", "a\nb\nc"),
            user(&"y".repeat(400)),
            Msg::assistant("z".repeat(400)),
        ];
        let cut = find_cut(&history, 1).unwrap();
        // minimal cut keeps the tail from the last assistant (index 4)
        assert_eq!(cut, 4);

        // keep window forces the cut before an assistant whose big result
        // must travel with it: cutting at the ToolResult is forbidden
        let history = vec![
            user(&"x".repeat(400)),
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![call("1")],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("1", "bash", "r".repeat(4000)),
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![call("2")],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("2", "bash", "r".repeat(4000)),
        ];
        // keep everything from the second assistant onward (~1100 tokens)
        let cut = find_cut(&history, 1000).unwrap();
        assert_eq!(cut, 3);
        assert!(matches!(history[cut], Msg::Assistant { .. }));
        // its result at index 4 stays in the kept tail
        assert!(matches!(history[cut + 1], Msg::ToolResult { .. }));
    }

    fn suffix_reference_cut(history: &[Msg], keep_recent: u64) -> Option<usize> {
        let mut suffix = vec![0u64; history.len() + 1];
        for i in (0..history.len()).rev() {
            suffix[i] = suffix[i + 1] + msg_tokens(&history[i]);
        }
        (1..history.len())
            .rev()
            .find(|&i| !matches!(history[i], Msg::ToolResult { .. }) && suffix[i] >= keep_recent)
    }

    #[test]
    fn reverse_cut_matches_the_suffix_reference_at_every_token_boundary() {
        let variants = [
            Msg::user("a user turn"),
            Msg::assistant("回复与 reasoning boundary"),
            Msg::tool_result("call", "read", "tool output"),
            Msg::Summary {
                text: "summary".into(),
            },
        ];
        assert_eq!(find_cut(&[], 0), None);
        for len in 1..=5 {
            for mut shape in 0..4usize.pow(len) {
                let history: Vec<_> = (0..len)
                    .map(|_| {
                        let msg = variants[shape % 4].clone();
                        shape /= 4;
                        msg
                    })
                    .collect();
                let mut keeps = vec![0, 1, u64::MAX];
                let mut tokens = 0u64;
                for msg in history.iter().rev() {
                    tokens += msg_tokens(msg);
                    keeps.extend([tokens - 1, tokens, tokens + 1]);
                }
                for keep in keeps {
                    assert_eq!(
                        find_cut(&history, keep),
                        suffix_reference_cut(&history, keep),
                        "length={len}, keep={keep}, history={history:?}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "manual history-cut benchmark"]
    fn benchmark_compaction_cut_search() {
        use std::hint::black_box;
        use std::time::Instant;
        for (label, text) in [
            ("ascii", "x".repeat(4096)),
            ("mixed", "source line 中\n".repeat(256)),
        ] {
            let history: Vec<_> = (0..1000).map(|_| Msg::user(text.clone())).collect();
            let keep = 20_000;
            assert_eq!(
                find_cut(&history, keep),
                suffix_reference_cut(&history, keep)
            );
            let mut old = Vec::new();
            let mut new = Vec::new();
            for sample in 0..30 {
                let mut measure = |reference| {
                    let started = Instant::now();
                    let cut = if reference {
                        suffix_reference_cut(black_box(&history), black_box(keep))
                    } else {
                        find_cut(black_box(&history), black_box(keep))
                    };
                    black_box(cut);
                    let elapsed = started.elapsed();
                    if reference {
                        old.push(elapsed);
                    } else {
                        new.push(elapsed);
                    }
                };
                measure(sample % 2 == 0);
                measure(sample % 2 != 0);
            }
            old.sort_unstable();
            new.sort_unstable();
            println!(
                "{label}, 1000 messages, keep 20k: suffix p50={:?} p95={:?}; reverse p50={:?} p95={:?}",
                old[15], old[28], new[15], new[28]
            );
        }
    }

    #[test]
    fn cut_returns_none_without_a_droppable_prefix() {
        // only boundary is index 0 — nothing to cut
        assert_eq!(find_cut(&[user("hi")], 1), None);
        // an assistant is a boundary, so cutting to it is valid
        let history = vec![user("hi"), Msg::assistant("ho")];
        assert_eq!(find_cut(&history, 1), Some(1));
    }

    #[test]
    fn estimate_prices_a_replayed_thinking_trace() {
        let plain = user("hi");
        let trace = Msg::Assistant {
            text: "hi".into(),
            tool_calls: vec![],
            reasoning: Some("thinking the answer through at length".into()),
            reasoning_meta: None,
            effort: None,
        };
        // the trace rides the wire on replay hosts, so it must ride the
        // estimate too, or compaction lags the real prompt size
        assert!(msg_tokens(&trace) > msg_tokens(&plain));
        let without = Msg::Assistant {
            text: "hi".into(),
            tool_calls: vec![],
            reasoning: None,
            reasoning_meta: None,
            effort: None,
        };
        assert!(msg_tokens(&trace) > msg_tokens(&without));
    }

    #[test]
    fn estimate_uses_marker_plus_tail() {
        let history = vec![user(&"a".repeat(4000)), user(&"b".repeat(400))];
        // marker covers 1 message with 100+50 tokens
        let est = estimate_tokens(
            &history,
            Some((
                1,
                Usage {
                    input: 100,
                    output: 50,
                    cached: 0,
                    cached_write: 0,
                },
            )),
        );
        assert!(est >= 150);
        let all = estimate_tokens(&history, None);
        assert!(all > est);
    }

    #[test]
    fn request_estimate_prices_pending_and_schema_without_double_counting() {
        let history = vec![user(&"a".repeat(400))];
        let pending = user(&"b".repeat(80));
        let marker = Some((
            history.len(),
            Usage {
                input: 300,
                output: 20,
                cached: 0,
                cached_write: 0,
            },
        ));
        assert_eq!(
            estimate_request_tokens(&history, marker, Some(&pending), 900),
            320 + msg_tokens(&pending),
            "a provider sample already includes system and tool schemas"
        );
        assert_eq!(
            estimate_request_tokens(&history, None, Some(&pending), 900),
            900 + msg_tokens(&history[0]) + msg_tokens(&pending),
            "without a sample the request head and pending prompt are added once"
        );
        assert_eq!(
            estimate_request_tokens(&history, marker, None, 900),
            320,
            "no pending prompt leaves only the covered sample"
        );
    }

    #[test]
    fn keep_recent_never_outgrows_the_trigger_it_guards() {
        // the default trigger honors the full configured tail (the 20k)
        let big = CompactConfig::default();
        assert_eq!(
            big.effective_keep_recent(big.trigger_tokens.unwrap_or(0)),
            20_000
        );
        // a small trigger clamps it to half, so a cut always exists once
        // compaction is due (before the clamp, find_cut returned None forever
        // and the run died on a provider context error)
        let small = CompactConfig {
            trigger_tokens: Some(12_000),
            keep_recent_tokens: 32_000,
            buffer: None,
            background: false,
        };
        assert_eq!(small.effective_keep_recent(12_000), 6_000);
        // a small configured value is left alone
        let tiny = CompactConfig {
            trigger_tokens: Some(16_000),
            keep_recent_tokens: 1_000,
            buffer: None,
            background: false,
        };
        assert_eq!(tiny.effective_keep_recent(16_000), 1_000);
        // OFF keeps what the config asks for: there is no trigger to scale to
        assert_eq!(small.effective_keep_recent(0), 32_000);
        // the clamped value really does let find_cut succeed: the kept tail
        // must itself hold the window, so the last message is the big one
        let history = vec![Msg::user("x".repeat(4_000)), Msg::user("y".repeat(28_000))];
        assert!(find_cut(&history, small.effective_keep_recent(12_000)).is_some());
        // and the unclamped 32k would not have found that cut
        assert_eq!(find_cut(&history, 32_000), None);
    }

    #[test]
    fn background_summary_matches_only_an_unchanged_prefix() {
        let history = vec![Msg::user("hello"), Msg::assistant("world")];
        let (_tx, receiver) = std::sync::mpsc::channel();
        let mut bg = BackgroundSummary {
            cut: 1,
            fingerprint: prefix_fingerprint(&history[..1]),
            verified: true,
            receiver,
        };
        assert_eq!(bg.cut(), 1);
        assert!(bg.matches(&history));
        assert!(bg.try_take().is_none());
        let mut changed = history.clone();
        if let Msg::User { text, .. } = &mut changed[0] {
            *text = "changed".into();
        }
        assert!(!bg.matches(&changed));
        let mut extended = history.clone();
        extended.push(Msg::assistant("more"));
        assert!(bg.matches(&extended));
        drop(history);
    }

    #[test]
    fn cached_background_check_rechecks_after_a_reported_change_and_keeps_usage() {
        let usage = Usage {
            input: 12,
            output: 3,
            cached: 0,
            cached_write: 0,
        };
        let history = vec![Msg::user("hello"), Msg::assistant("world")];
        let (tx, receiver) = std::sync::mpsc::channel();
        let mut bg = BackgroundSummary {
            cut: 1,
            fingerprint: prefix_fingerprint(&history[..1]),
            verified: true,
            receiver,
        };
        assert!(bg.matches_cached(&history));
        tx.send(Ok(("summary".into(), Some(usage)))).unwrap();
        let mut changed = history.clone();
        if let Msg::User { text, .. } = &mut changed[0] {
            *text = "changed".into();
        }
        bg.note_history_changed();
        assert!(
            !bg.matches_cached(&changed),
            "a reported rewrite must invalidate the cached match"
        );
        assert_eq!(
            bg.try_take(),
            Some(Ok(("summary".into(), Some(usage)))),
            "a stale summary's usage stays available to the caller"
        );
        let mut extended = history.clone();
        extended.push(Msg::assistant("more"));
        let mut bg = BackgroundSummary {
            cut: 1,
            fingerprint: prefix_fingerprint(&history[..1]),
            verified: true,
            receiver: std::sync::mpsc::channel().1,
        };
        bg.note_history_changed();
        assert!(bg.matches_cached(&extended));
        assert!(bg.matches_cached(&extended));
    }

    #[test]
    fn cached_background_check_resets_when_history_shrinks() {
        let history = vec![Msg::user("hello"), Msg::assistant("world")];
        let (_tx, receiver) = std::sync::mpsc::channel();
        let mut bg = BackgroundSummary {
            cut: 2,
            fingerprint: prefix_fingerprint(&history),
            verified: true,
            receiver,
        };
        assert!(!bg.matches_cached(&history[..1]));
        let mut regrown = history.clone();
        if let Msg::Assistant { text, .. } = &mut regrown[1] {
            *text = "changed".into();
        }
        assert!(
            !bg.matches_cached(&regrown),
            "a later growth must rehash after the shortened history"
        );
    }

    #[test]
    fn json_tokens_matches_serializing_the_value() {
        let controls: String = (0u8..=0x1f).map(char::from).collect();
        let values = vec![
            json!(null),
            json!(true),
            json!(false),
            json!(0),
            json!(-12.5),
            json!("plain"),
            json!("quote \" slash \\ newline \n tab \t nul \u{0000}"),
            json!(controls),
            json!("\u{7f}"),
            json!("中文 é narrow"),
            json!("👩‍👩‍👧‍👦 e\u{301} 中文"),
            json!(u64::MAX),
            json!(i64::MIN),
            serde_json::from_str::<serde_json::Value>("1e300").unwrap(),
            serde_json::from_str::<serde_json::Value>("-1.5e-300").unwrap(),
            json!({"a": [1, 2, {"b": "x"}], "empty": []}),
        ];
        for value in values {
            assert_eq!(
                json_tokens(&value),
                text_tokens(&value.to_string()),
                "{value}"
            );
        }
    }

    #[test]
    fn should_compact_uses_the_configured_trigger() {
        assert!(!should_compact(63_999, 64_000));
        assert!(should_compact(64_000, 64_000));
        // off: there is no line to cross
        assert!(!should_compact(u64::MAX, 0));
    }

    /// A known window anchors the trigger at `window - reserve`; an unknown
    /// one leaves nothing to anchor to, so auto-compaction is off unless the
    /// config says otherwise. A configured value can only tighten.
    #[test]
    fn a_known_window_anchors_the_trigger() {
        // unconfigured + known window: default 15% reserve, at least 16k
        let w = Some(200_000u64);
        assert_eq!(effective_trigger(None, None, w), 200_000 - 30_000);
        assert_eq!(effective_trigger(None, None, Some(1_000_000)), 850_000);
        // under 32k the 15% share applies without the 16k floor
        assert_eq!(effective_trigger(None, None, Some(8_000)), 6_800);
        // explicit compact_buffer overrides the default reserve
        assert_eq!(
            effective_trigger(None, Some(CompactBuffer::Percent(2_000)), w),
            160_000
        );
        assert_eq!(
            effective_trigger(None, Some(CompactBuffer::Tokens(20_000)), w),
            180_000
        );
        // a token buffer at least as large as the window falls back to default
        assert_eq!(
            effective_trigger(None, Some(CompactBuffer::Tokens(300_000)), w),
            170_000
        );
        // unconfigured + unknown window: never auto-compact — no invented
        // fallback threshold
        assert_eq!(effective_trigger(None, None, None), 0);
        // explicit off stays off even with a known window
        assert_eq!(effective_trigger(Some(0), None, w), 0);
        assert_eq!(effective_trigger(Some(0), None, None), 0);
        // a configured value can only tighten below `window - reserve`
        assert_eq!(effective_trigger(Some(150_000), None, w), 150_000);
        assert_eq!(effective_trigger(Some(20_000), None, w), 20_000);
        assert_eq!(effective_trigger(Some(250_000), None, w), 170_000);
        // configured + unknown window: nothing anchors the number to, off
        assert_eq!(effective_trigger(Some(64_000), None, None), 0);
        // a configured trigger stays a tightening cap under a tiny window
        assert_eq!(effective_trigger(Some(4_000), None, Some(8_000)), 4_000);
    }

    #[test]
    fn compact_buffer_parses_tokens_and_percentages() {
        use serde_json::json;
        assert_eq!(
            CompactBuffer::from_value(&json!(20000)).unwrap(),
            CompactBuffer::Tokens(20_000)
        );
        assert_eq!(
            CompactBuffer::from_value(&json!("15%")).unwrap(),
            CompactBuffer::Percent(1500)
        );
        assert_eq!(
            CompactBuffer::from_value(&json!(" 12.5% ")).unwrap(),
            CompactBuffer::Percent(1250)
        );
        for bad in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!("0%"),
            json!("100%"),
            json!("15"),
            json!("12.345%"),
            json!(true),
        ] {
            assert!(
                CompactBuffer::from_value(&bad).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn old_attachments_become_notes_and_it_stays_done() {
        let att = || crate::providers::Attachment {
            mime_type: "image/png".to_string(),
            base64_data: String::new(),
            filename: Some("shot.png".to_string()),
            path: None,
            url: None,
        };
        let mut history = vec![
            Msg::user_with("first", vec![att()]),
            Msg::assistant("a"),
            Msg::user_with("second", vec![att()]),
            Msg::assistant("b"),
            Msg::user_with("third", vec![att()]),
            Msg::user_with("fourth", vec![att()]),
        ];
        assert!(trim_old_attachments(&mut history));
        let count = |h: &[Msg]| {
            h.iter()
                .filter(|m| match m {
                    Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => {
                        !attachments.is_empty()
                    }
                    _ => false,
                })
                .count()
        };
        assert_eq!(
            count(&history),
            KEEP_ATTACHMENT_MESSAGES,
            "only the tail keeps images"
        );
        match &history[0] {
            Msg::User { text, attachments } => {
                assert!(attachments.is_empty());
                assert!(
                    text.contains("shot.png (image/png)"),
                    "the note names what was dropped"
                );
            }
            _ => panic!("expected a user message"),
        }
        // idempotent: a second pass changes nothing (the note is not doubled)
        let before = format!("{:?}", history);
        assert!(!trim_old_attachments(&mut history));
        assert_eq!(before, format!("{:?}", history));
    }

    #[test]
    fn old_attachments_trim_across_user_and_tool_results_in_reverse() {
        let att = |name: &str| crate::providers::Attachment {
            mime_type: "image/png".to_string(),
            base64_data: "AAAA".to_string(),
            filename: Some(name.to_string()),
            path: None,
            url: None,
        };
        let mut history = vec![
            Msg::user_with("first", vec![att("a.png"), att("b.png")]),
            Msg::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "old tool".into(),
                error: None,
                attachments: vec![att("tool.png")],
            },
            Msg::assistant("between"),
            Msg::ToolResult {
                call_id: "c2".into(),
                name: "read".into(),
                content: "kept tool".into(),
                error: None,
                attachments: vec![att("kept.png")],
            },
            Msg::user_with("kept user", vec![att("newer.png")]),
        ];
        assert!(trim_old_attachments(&mut history));
        match &history[0] {
            Msg::User { text, attachments } => {
                assert!(attachments.is_empty());
                assert!(text.contains("a.png (image/png), b.png (image/png)"));
            }
            _ => unreachable!(),
        }
        match &history[1] {
            Msg::ToolResult {
                content,
                attachments,
                ..
            } => {
                assert!(attachments.is_empty());
                assert!(content.contains("tool.png (image/png)"));
            }
            _ => unreachable!(),
        }
        match &history[3] {
            Msg::ToolResult { attachments, .. } => assert_eq!(attachments.len(), 1),
            _ => unreachable!(),
        }
        match &history[4] {
            Msg::User { attachments, .. } => assert_eq!(attachments.len(), 1),
            _ => unreachable!(),
        }
        assert!(!trim_old_attachments(&mut history), "idempotent");

        let mut few = vec![Msg::user_with("only", vec![att("one.png")])];
        assert!(!trim_old_attachments(&mut few));
        match &few[0] {
            Msg::User { attachments, .. } => assert_eq!(attachments.len(), 1),
            _ => unreachable!(),
        }
    }

    fn legacy_serialize_prefix(prefix: &[Msg]) -> String {
        let mut entries = Vec::with_capacity(prefix.len());
        for msg in prefix {
            let mut entry = match msg {
                Msg::User { text, .. } => format!("user: {text}"),
                Msg::Summary { text } => format!("prior summary: {text}"),
                Msg::Assistant {
                    text, tool_calls, ..
                } => {
                    let calls: Vec<String> = tool_calls
                        .iter()
                        .map(|c| format!("{}({})", c.name, c.arguments))
                        .collect();
                    let mut s = format!("assistant: {text}");
                    if !calls.is_empty() {
                        s.push_str(&format!("\n  tool calls: {}", calls.join("; ")));
                    }
                    s
                }
                Msg::ToolResult {
                    name,
                    content,
                    error,
                    ..
                } => {
                    let flag = if error.is_some() { " (error)" } else { "" };
                    format!("tool result {name}{flag}: {content}")
                }
            };
            crate::core::text::truncate_ellipsis(&mut entry, 2000);
            entries.push(entry);
        }
        let total: usize = entries.iter().map(|entry| entry.len() + 2).sum();
        if total <= MAX_SUMMARY_INPUT_CHARS {
            return entries.join("\n\n") + if entries.is_empty() { "" } else { "\n\n" };
        }
        let mut out = String::new();
        if let Some(first) = entries.first() {
            out.push_str(first);
            out.push_str("\n\n[older messages omitted from summarizer input]\n\n");
        }
        let mut tail = String::new();
        for entry in entries.iter().skip(1).rev() {
            let addition = if tail.is_empty() {
                entry.len()
            } else {
                entry.len() + 2
            };
            if out.len() + tail.len() + addition > MAX_SUMMARY_INPUT_CHARS {
                break;
            }
            if !tail.is_empty() {
                tail.insert_str(0, "\n\n");
            }
            tail.insert_str(0, entry);
        }
        out.push_str(&tail);
        out.push_str("\n\n");
        out
    }

    #[test]
    fn bounded_serialization_matches_the_full_format_reference() {
        let call = |id: &str, args: serde_json::Value| super::super::ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: args,
        };
        let samples = vec![
            vec![],
            vec![user("hello")],
            vec![
                user(&"中".repeat(1000)),
                Msg::Summary {
                    text: format!("old summary {}", "s".repeat(2500)),
                },
                Msg::Assistant {
                    text: "answer".into(),
                    tool_calls: vec![
                        call("c1", json!({"path": "a", "body": "x".repeat(3000)})),
                        call("c2", json!({"n": 2})),
                    ],
                    reasoning: None,
                    reasoning_meta: None,
                    effort: None,
                },
                Msg::ToolResult {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    content: "e".repeat(5000),
                    error: Some(crate::providers::ToolError::Failed),
                    attachments: Vec::new(),
                },
            ],
            (0..40)
                .map(|i| user(&format!("turn {i} {}", "x".repeat(2000))))
                .collect(),
        ];
        for prefix in samples {
            assert_eq!(
                serialize_prefix(&prefix),
                legacy_serialize_prefix(&prefix),
                "bounded entry building must match the full-format truncation"
            );
        }
    }

    #[test]
    fn fingerprint_fields_cannot_be_forged_by_a_delimiter_inside_the_text() {
        let left = vec![
            Msg::Summary { text: "A".into() },
            user("\0conversation\0user: Z"),
        ];
        let right = vec![
            Msg::Summary {
                text: "A\0conversation\0user: ".into(),
            },
            user("Z"),
        ];
        assert_ne!(
            prefix_fingerprint(&left),
            prefix_fingerprint(&right),
            "equal lengths and delimiters must not make different prefixes collide"
        );
    }

    #[test]
    fn incremental_summary_uses_full_previous_text_and_fingerprints_it() {
        let previous = format!("header {} tail", "h".repeat(2500));
        let changed = format!("header {} tail", "h".repeat(2500) + "x");
        let first = vec![
            Msg::Summary {
                text: previous.clone(),
            },
            user("new turn"),
        ];
        let second = vec![
            Msg::Summary {
                text: changed.clone(),
            },
            user("new turn"),
        ];
        assert_eq!(
            serialize_prefix(&first),
            serialize_prefix(&second),
            "the bounded entry hides the edit past 2000 bytes"
        );
        assert_ne!(
            prefix_fingerprint(&first),
            prefix_fingerprint(&second),
            "fingerprint must include the full previous summary the summarizer sees"
        );
        let input = SummaryInput::from_prefix(&first);
        assert_eq!(
            summary_input_fingerprint(&input),
            prefix_fingerprint(&first)
        );
        assert_eq!(input.previous_summary.as_deref(), Some(previous.as_str()));
        let prompt = summarize_prompt(&input, None);
        assert!(prompt.contains(&format!(
            "<previous-summary>\n{previous}\n</previous-summary>"
        )));
        assert!(prompt.contains("<conversation>\nuser: new turn\n\n</conversation>"));
        assert!(!prompt.contains("prior summary:"));
    }

    #[test]
    fn serialization_truncates_and_marks_errors() {
        let prefix = vec![
            user("hello"),
            Msg::ToolResult {
                call_id: "9".into(),
                name: "bash".into(),
                content: "e".repeat(3000),
                error: Some(crate::providers::ToolError::Failed),
                attachments: Vec::new(),
            },
        ];
        let s = serialize_prefix(&prefix);
        assert!(s.contains("user: hello"));
        assert!(s.contains("tool result bash (error):"));
        assert!(s.contains('…'));
        assert!(s.len() < 6000);
    }

    #[test]
    fn serialization_has_a_total_budget_for_long_prefixes() {
        let prefix: Vec<_> = (0..40).map(|_| user(&"x".repeat(2000))).collect();
        let s = serialize_prefix(&prefix);
        assert!(s.len() <= MAX_SUMMARY_INPUT_CHARS + 2000);
        assert!(s.contains("older messages omitted"));
    }

    #[test]
    fn oversized_tool_results_prune_to_head_marker_tail() {
        let mut history = vec![
            Msg::ToolResult {
                call_id: "1".into(),
                name: "bash".into(),
                content: "x".repeat(20_000),
                error: None,
                attachments: Vec::new(),
            },
            Msg::tool_result("2", "bash", "small"),
        ];
        let before = estimate_tokens(&history, None);
        let pruned = prune_tool_results(&mut history);
        assert_eq!(pruned.count, 1);
        let content = match &history[0] {
            Msg::ToolResult { content, .. } => content,
            _ => unreachable!(),
        };
        assert!(content.starts_with("xxxx"), "the head survives");
        assert!(content.ends_with("xxxx"), "the tail survives");
        assert!(
            content.contains("chars of the middle were cut"),
            "{content}"
        );
        assert!(
            content.len() < PRUNE_HEAD_CHARS + PRUNE_TAIL_CHARS + 300,
            "pruned content is bounded"
        );
        // pruning tells the caller what it frees, so a pressure check that
        // rests on the provider's usage figure (which still covers the
        // un-pruned prefix) can see the relief
        let after = estimate_tokens(&history, None);
        assert_eq!(before - after, pruned.freed_tokens);
        assert!(pruned.freed_tokens > 3_000, "{}", pruned.freed_tokens);
        // a pruned result is under threshold: the second pass is a no-op
        let again = prune_tool_results(&mut history);
        assert_eq!((again.count, again.freed_tokens), (0, 0));
        // small results are untouched
        match &history[1] {
            Msg::ToolResult { content, .. } => assert_eq!(content, "small"),
            _ => unreachable!(),
        }
    }

    /// The stale pass is the pressure-independent one: a big dump older
    /// than the fresh window is projected down even when nothing is close
    /// to compacting, while a same-size result inside the window (and a
    /// small old one) survives verbatim.
    #[test]
    fn stale_pruning_takes_only_old_dumps() {
        let big = || Msg::tool_result("1", "bash", "x".repeat(40_000));
        let small = Msg::tool_result("2", "bash", "tiny");
        let filler = |n: usize| {
            (0..n)
                .map(|i| Msg::assistant(format!("step {i}")))
                .collect::<Vec<_>>()
        };
        // the dump sits well before the fresh window
        let mut history = vec![small.clone(), big()];
        history.extend(filler(KEEP_FRESH_MESSAGES + 2));
        let pruned = prune_stale_tool_results(&mut history);
        assert_eq!(pruned.count, 1, "only the old dump");
        assert!(pruned.freed_tokens > 8_000);
        match (&history[0], &history[1]) {
            (Msg::ToolResult { content: a, .. }, Msg::ToolResult { content: b, .. }) => {
                assert_eq!(a, "tiny", "a small old result is not worth cutting");
                assert!(b.contains("chars of the middle were cut"), "{b}");
            }
            _ => unreachable!(),
        }
        // idempotent: the next round changes nothing and reports nothing
        let again = prune_stale_tool_results(&mut history);
        assert_eq!((again.count, again.freed_tokens), (0, 0));

        // a result of the same size inside the fresh window stays whole
        let mut fresh = filler(1);
        fresh.push(big());
        let untouched = prune_stale_tool_results(&mut fresh);
        assert_eq!(untouched.count, 0, "recent results stay verbatim");
    }

    #[test]
    fn prune_skips_multibyte_content_under_the_char_threshold() {
        // 5 chars = 15 bytes: the byte fast path must not mistake bytes for
        // chars and prune a result that already fits
        assert!(prune_one(&"中".repeat(5), 10).is_none());
        assert!(prune_one(&"x".repeat(10), 10).is_none());
    }

    #[test]
    fn prune_reports_covered_versus_trailing_freed_tokens() {
        let big = |c: char| Msg::tool_result("c", "read", c.to_string().repeat(40_000));
        let make = || vec![big('x'), big('y'), Msg::user("tail")];
        let mut plain_history = make();
        let plain = prune_tool_results(&mut plain_history);
        let mut covered_history = make();
        let covered = prune_tool_results_covered(&mut covered_history, 1);
        assert_eq!(covered.freed_tokens, plain.freed_tokens);
        assert!(covered.covered_freed_tokens > 0);
        assert!(covered.covered_freed_tokens < covered.freed_tokens);
        let mut none_history = make();
        let none = prune_tool_results_covered(&mut none_history, 0);
        assert_eq!(none.covered_freed_tokens, 0);
        assert_eq!(none.freed_tokens, covered.freed_tokens);
    }

    #[test]
    fn pruning_cuts_on_codepoint_boundaries() {
        // byte-indexed slicing would split a CJK char mid-codepoint
        let mut history = vec![Msg::tool_result("1", "read", "中".repeat(10_000))];
        assert_eq!(prune_tool_results(&mut history).count, 1);
        let content = match &history[0] {
            Msg::ToolResult { content, .. } => content,
            _ => unreachable!(),
        };
        assert!(content.starts_with("中中中"));
        assert!(content.ends_with("中中中"));
        assert!(
            content.chars().count() < PRUNE_HEAD_CHARS + PRUNE_TAIL_CHARS + 300,
            "char-count bounded: {}",
            content.chars().count()
        );
    }

    #[test]
    fn preserved_context_is_appended_without_tool_knowledge() {
        let summary = append_preserved(
            "summary".to_string(),
            &["[active task list]\n[>] edit the file".to_string()],
        );
        assert_eq!(summary, "summary\n\n[active task list]\n[>] edit the file");
        assert_eq!(append_preserved("summary".to_string(), &[]), "summary");
    }

    #[test]
    #[ignore = "manual background-prefix fingerprint benchmark"]
    fn benchmark_background_prefix_recheck() {
        use std::hint::black_box;
        use std::time::Instant;
        let prefix: Vec<_> = (0..800)
            .map(|i| user(&format!("turn {i} {}", "x".repeat(1_000))))
            .collect();
        let mut full = Vec::new();
        let mut cached = Vec::new();
        for sample in 0..30 {
            let (_tx, receiver) = std::sync::mpsc::channel();
            let mut bg = BackgroundSummary {
                cut: prefix.len(),
                fingerprint: prefix_fingerprint(&prefix),
                verified: true,
                receiver,
            };
            let started = Instant::now();
            if sample % 2 == 0 {
                black_box(prefix_fingerprint(black_box(&prefix)));
                full.push(started.elapsed());
            } else {
                black_box(bg.matches_cached(black_box(&prefix)));
                cached.push(started.elapsed());
            }
        }
        full.sort_unstable();
        cached.sort_unstable();
        println!(
            "prefix fingerprint, 800 msgs (~800KB): full p50={:?}; cached p50={:?}",
            full[7], cached[7]
        );

        let oversized: Vec<_> = (0..4)
            .map(|i| Msg::tool_result(i.to_string(), "read", "x".repeat(200_000)))
            .collect();
        assert_eq!(
            legacy_serialize_prefix(&oversized),
            serialize_prefix(&oversized)
        );
        let mut full_format = Vec::new();
        let mut bounded = Vec::new();
        for sample in 0..30 {
            if sample % 2 == 0 {
                let started = Instant::now();
                black_box(legacy_serialize_prefix(black_box(&oversized)));
                full_format.push(started.elapsed());
            } else {
                let started = Instant::now();
                black_box(serialize_prefix(black_box(&oversized)));
                bounded.push(started.elapsed());
            }
        }
        full_format.sort_unstable();
        bounded.sort_unstable();
        println!(
            "summarizer serialization, 4x200KB tool results: full-format p50={:?}; bounded p50={:?}",
            full_format[7], bounded[7]
        );
    }

    #[test]
    #[ignore = "manual JSON token-estimate benchmark"]
    fn benchmark_json_token_estimate() {
        use std::hint::black_box;
        use std::time::Instant;
        let value = json!({
            "type": "object",
            "properties": (0..40).map(|i| (format!("key_{i}"), json!({
                "type": "string",
                "description": "A moderately sized schema description with some 中文 text",
                "enum": ["one", "two", "three"]
            }))).collect::<serde_json::Map<_, _>>(),
            "required": ["key_0", "key_1"]
        });
        let mut serialized = Vec::new();
        let mut direct = Vec::new();
        for sample in 0..30 {
            if sample % 2 == 0 {
                let started = Instant::now();
                black_box(text_tokens(&black_box(&value).to_string()));
                serialized.push(started.elapsed());
            } else {
                let started = Instant::now();
                black_box(json_tokens(black_box(&value)));
                direct.push(started.elapsed());
            }
        }
        serialized.sort_unstable();
        direct.sort_unstable();
        assert_eq!(json_tokens(&value), text_tokens(&value.to_string()));
        println!(
            "json tokens: serialize+scan p50={:?}; direct p50={:?}",
            serialized[7], direct[7]
        );
    }
}
