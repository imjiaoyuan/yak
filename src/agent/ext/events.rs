//! The extension event contract, in one table.
//!
//! The host asks this table whether an event waits for a reply and how long it
//! may take; `failure` states what a failure means so the policy is written
//! once instead of being implied by the function that fires the event. A name
//! outside the table is a programming error the caller must surface: `spec`
//! returns `None` and the host's fire/emit paths refuse it.

use std::time::Duration;

/// Current deadline for every reply-bearing event. Observational events never
/// use it, because the host does not wait for their replies at all.
pub const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// A `model_request` round may run up to this long; a `model: true` extension's
/// `compact` hook is allowed that budget plus one event-hook headroom so it can
/// answer after its model round finishes.
pub const MODEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
pub const MODEL_COMPACT_TIMEOUT: Duration = Duration::from_secs(125);

/// What a failed or malformed reply means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Observational: a delivery error is noted and the turn continues.
    Ignore,
    /// A reply without a `result` is itself an error (`before_request`).
    FailClosed,
    /// The operation aborts on an error; an absent result alone is not one
    /// (`session_before_tree`).
    Abort,
    /// The built-in behaviour runs instead (the tool result or summarizer).
    FallBack,
    /// `tool_call`: an approval gate denies; a plain subscriber is ignored.
    GateDeny,
}

/// One event hook.
#[derive(Clone, Copy, Debug)]
pub struct EventSpec {
    /// The wire name in the `event` frame.
    pub name: &'static str,
    /// Whether the host waits for a reply and interprets it.
    pub waits: bool,
    /// How long a reply-bearing event may take.
    pub timeout: Duration,
    /// Longer budget for an event whose subscriber may run a host model round
    /// (`compact` for a sidecar declaring `"model": true`).
    pub model_timeout: Option<Duration>,
    /// What an error or a missing/malformed reply means.
    pub failure: Failure,
}

/// Every event hook. Observational events are delivered through `Ext::emit`,
/// reply-bearing ones through `Ext::fire`. Protocol messages (`initialize`,
/// `call_tool`, `run_command`, `shutdown`, `model_request`) and the tool-call
/// timeout are not events and stay out of the table.
pub const EVENTS: &[EventSpec] = &[
    EventSpec {
        name: "agent_start",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "input",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "turn_start",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "before_request",
        waits: true,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::FailClosed,
    },
    EventSpec {
        name: "turn_end",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "tool_call",
        waits: true,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::GateDeny,
    },
    EventSpec {
        name: "tool_result",
        waits: true,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::FallBack,
    },
    EventSpec {
        name: "compact",
        waits: true,
        timeout: EVENT_TIMEOUT,
        model_timeout: Some(MODEL_COMPACT_TIMEOUT),
        failure: Failure::FallBack,
    },
    EventSpec {
        name: "approval",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "approval_granted",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "agent_end",
        waits: false,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Ignore,
    },
    EventSpec {
        name: "session_before_tree",
        waits: true,
        timeout: EVENT_TIMEOUT,
        model_timeout: None,
        failure: Failure::Abort,
    },
];

/// The contract for one event, or `None` for a name that is not a hook.
pub fn spec(name: &str) -> Option<&'static EventSpec> {
    EVENTS.iter().find(|e| e.name == name)
}
