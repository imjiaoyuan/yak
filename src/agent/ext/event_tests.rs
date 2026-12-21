//! Contract tests for the event table.
//!
//! These pin what the table promises: one unique row per documented event, the
//! wait lane, the deadline and the failure policy — including a behavioural
//! check that each policy describes what the host actually does.

use std::time::Duration;

#[cfg(unix)]
use serde_json::json;

use super::events::{EVENT_TIMEOUT, EVENTS, Failure, MODEL_COMPACT_TIMEOUT, spec};

/// Events whose reply the host interprets: `Ext::fire`. `docs/extensions.md`
/// names these five as the reply-bearing events.
const INTERPRETED: &[&str] = &[
    "before_request",
    "tool_call",
    "tool_result",
    "compact",
    "session_before_tree",
];

/// The event names of the `### Events` table in `docs/extensions.md`.
fn documented_events(doc: &str) -> Vec<&str> {
    let mut lines = doc.lines();
    assert!(
        lines.any(|line| line == "### Events"),
        "docs/extensions.md has an `### Events` section"
    );
    lines
        .take_while(|line| !line.starts_with("### "))
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|row| row.split_once("` |").map(|(name, _)| name))
        .collect()
}

#[test]
fn documented_event_names_do_not_depend_on_checkout_line_endings() {
    let lf = include_str!("../../../docs/extensions.md").replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    assert!(!documented_events(&lf).is_empty());
    assert_eq!(documented_events(&lf), documented_events(&crlf));
}

#[test]
fn event_names_are_unique() {
    let mut names: Vec<&str> = EVENTS.iter().map(|e| e.name).collect();
    let total = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), total, "duplicate event name in the table");
}

#[test]
fn the_table_matches_the_documented_events() {
    let documented = documented_events(include_str!("../../../docs/extensions.md"));
    assert!(
        !documented.is_empty(),
        "the `### Events` table parsed empty"
    );
    let mut actual: Vec<&str> = EVENTS.iter().map(|e| e.name).collect();
    let mut documented = documented;
    actual.sort_unstable();
    documented.sort_unstable();
    assert_eq!(
        actual, documented,
        "the event table and docs/extensions.md drifted"
    );
}

#[test]
fn event_names_are_lowercase_snake_case() {
    for event in EVENTS {
        assert!(
            event
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "'{}' is not a lowercase snake_case wire name",
            event.name
        );
    }
}

#[test]
fn only_the_documented_reply_events_wait() {
    for event in EVENTS {
        assert_eq!(
            event.waits,
            INTERPRETED.contains(&event.name),
            "wait lane for '{}'",
            event.name
        );
    }
}

#[test]
fn every_event_uses_the_shared_deadline() {
    for event in EVENTS {
        assert_eq!(
            event.timeout, EVENT_TIMEOUT,
            "'{}' invented its own deadline",
            event.name
        );
    }
    assert_eq!(
        EVENT_TIMEOUT,
        Duration::from_secs(5),
        "the timeout table in docs/extensions.md documents 5s"
    );
}

#[test]
fn only_the_compact_event_has_a_model_capable_timeout() {
    for event in EVENTS {
        let expected = (event.name == "compact").then_some(MODEL_COMPACT_TIMEOUT);
        assert_eq!(
            event.model_timeout, expected,
            "model timeout for '{}'",
            event.name
        );
        assert_eq!(
            super::event_timeout(event, false),
            EVENT_TIMEOUT,
            "ordinary subscriber budget for '{}'",
            event.name
        );
        assert_eq!(
            super::event_timeout(event, true),
            expected.unwrap_or(event.timeout),
            "model-capable subscriber budget for '{}'",
            event.name
        );
    }
    assert_eq!(MODEL_COMPACT_TIMEOUT, Duration::from_secs(125));
    assert!(MODEL_COMPACT_TIMEOUT > super::events::MODEL_REQUEST_TIMEOUT);
}

#[test]
fn failure_policy_is_explicit_and_stated_once() {
    for event in EVENTS {
        if event.waits {
            assert_ne!(
                event.failure,
                Failure::Ignore,
                "reply-bearing '{}' must state what a failure means",
                event.name
            );
        } else {
            assert_eq!(
                event.failure,
                Failure::Ignore,
                "observational '{}' has no reply to fail",
                event.name
            );
        }
    }
    let expected = [
        ("before_request", Failure::FailClosed),
        ("tool_call", Failure::GateDeny),
        ("tool_result", Failure::FallBack),
        ("compact", Failure::FallBack),
        ("session_before_tree", Failure::Abort),
    ];
    for (name, failure) in expected {
        assert_eq!(spec(name).unwrap().failure, failure, "policy for '{name}'");
    }
}

#[test]
fn protocol_messages_are_not_events() {
    for name in [
        "initialize",
        "call_tool",
        "run_command",
        "shutdown",
        "model_request",
        "tool_timeout",
    ] {
        assert!(
            spec(name).is_none(),
            "{name} is a protocol message, not an event hook"
        );
    }
}

#[test]
fn unknown_events_are_rejected_not_guessed() {
    assert!(spec("tool_end").is_none());
}

/// A typo in a host call site must be a refused event, not a panic that takes
/// the whole session down with it.
#[test]
#[cfg(unix)]
fn unknown_event_names_are_refused_without_killing_the_host() {
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;
    let ext = super::tests::connect_stub(&super::tests::write_stub_extension("no_events", script));
    for error in [
        ext.fire("tool_end", &json!({})).unwrap_err(),
        ext.emit("tool_end", &json!({})).unwrap_err(),
    ] {
        assert!(error.contains("unknown extension event"), "{error}");
    }
    assert!(ext.is_alive(), "refusing a name must not retire the child");
}

/// One stub that advertises `event` (as a gate when asked) and dies on it.
#[cfg(unix)]
fn failing_stub(event: &str, gate: bool) -> std::sync::Arc<super::Ext> {
    let advertised = if gate {
        json!({"events": [event], "gate": true})
    } else {
        json!({"events": [event]})
    };
    let script = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":%s}}\n' "$id" '{advertised}' ;;
    *'"type":"event"'*) exit 1 ;;
  esac
done
"#
    );
    super::tests::connect_stub(&super::tests::write_stub_extension(
        "event_failure",
        &script,
    ))
}

/// What the host did with a subscriber that failed.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Observed {
    /// The operation reported an error to its caller.
    Error,
    /// The built-in result survived the failure.
    FallBack,
    /// The approval gate refused.
    Deny,
}

#[cfg(unix)]
fn observed_failure(name: &str) -> Observed {
    let host = super::Extensions {
        model: super::empty_model_cell(),
        context: super::test_host_context(),
        exts: vec![failing_stub(name, name == "tool_call")],
        script_tools: Vec::new(),
    };
    match name {
        "before_request" => match host.before_request(1) {
            Err(_) => Observed::Error,
            Ok(_) => Observed::FallBack,
        },
        "tool_call" => {
            match host.gate_tool_call(&json!({"tool": "probe", "tier": "exec", "args": {}})) {
                Ok(super::GateVerdict::Deny(_)) => Observed::Deny,
                _ => Observed::FallBack,
            }
        }
        "tool_result" => {
            let params = json!({
                "tool": "bash", "args": {}, "tool_call_id": "c1",
                "summary": "s", "is_error": false, "content": "x"
            });
            match host.rewrite_tool_result(&params) {
                None => Observed::FallBack,
                Some(_) => Observed::Error,
            }
        }
        "compact" => {
            let params = json!({"reason": "trigger", "trigger_tokens": 1, "keep_recent_tokens": 1});
            match host.compact_reply(&params) {
                (None, preserved) if preserved.is_empty() => Observed::FallBack,
                _ => Observed::Error,
            }
        }
        "session_before_tree" => match host.before_tree(&json!({"dropped_turns": 1})) {
            Err(_) => Observed::Error,
            Ok(()) => Observed::FallBack,
        },
        other => panic!("unhandled interpreted event '{other}'"),
    }
}

/// The failure column must describe the host, not just itself: kill a
/// subscriber on each interpreted event and compare what happened with the
/// policy the table states.
#[test]
#[cfg(unix)]
fn failure_policy_matches_host_behaviour_for_every_interpreted_event() {
    for name in INTERPRETED {
        let failure = spec(name).unwrap().failure;
        let expected = match failure {
            Failure::FailClosed | Failure::Abort => Observed::Error,
            Failure::FallBack => Observed::FallBack,
            Failure::GateDeny => Observed::Deny,
            Failure::Ignore => panic!("interpreted event '{name}' has no failure policy"),
        };
        assert_eq!(
            observed_failure(name),
            expected,
            "policy for '{name}' is {failure:?}"
        );
    }
}

/// Every row reaches a subscriber on the lane it declares: a stub advertising
/// the whole table accepts all names, and a lane swap fails here.
#[test]
#[cfg(unix)]
fn every_table_event_reaches_a_subscriber_on_its_declared_lane() {
    let sink = crate::core::testutil::scratch_path("ext-event-table-sink");
    let advertised = EVENTS
        .iter()
        .map(|e| format!("\"{}\"", e.name))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":[{advertised}]}}}}\n' "$id" ;;
    *'"type":"event"'*) printf '%s\n' "$line" >> "{}" ; printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        sink.display()
    );
    let ext =
        super::tests::connect_stub(&super::tests::write_stub_extension("event_lanes", &script));

    for event in EVENTS {
        if event.waits {
            assert!(
                ext.fire(event.name, &json!({})).is_ok(),
                "'{}' failed on the waiting lane",
                event.name
            );
        } else {
            ext.emit(event.name, &json!({}))
                .unwrap_or_else(|e| panic!("'{}' failed on the emit lane: {e}", event.name));
        }
    }

    let mut seen = String::new();
    for _ in 0..100 {
        seen = std::fs::read_to_string(&sink).unwrap_or_default();
        if EVENTS
            .iter()
            .all(|e| seen.contains(&format!("\"name\":\"{}\"", e.name)))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for event in EVENTS {
        assert!(
            seen.contains(&format!("\"name\":\"{}\"", event.name)),
            "'{}' never reached the subscriber: {seen}",
            event.name
        );
    }
}
