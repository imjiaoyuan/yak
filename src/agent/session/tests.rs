//! Session behavior tests: persistence round trips, resume replay,
//! image budgeting and event shapes. `use super::*` reaches the session
//! module with the persistence and images items re-imported.

use super::*;

#[cfg(test)]
fn test_extensions() -> &'static crate::agent::ext::Extensions {
    static E: std::sync::OnceLock<crate::agent::ext::Extensions> = std::sync::OnceLock::new();
    E.get_or_init(crate::agent::ext::Extensions::empty)
}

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
                serde_json::json!({"provider_model":"m", "provider_parts":[{"text":"answer", "opaque":"signature"}]}),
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
        if recover {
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
        &mut |_| crate::agent::SteerResult::Empty,
    );
    // a recoverable stream succeeds whether it was resent (nothing visible)
    // or continued from its partial answer
    assert_eq!(result.is_ok(), recover);
    server.join().unwrap();
    let turns = session
        .store
        .as_ref()
        .unwrap()
        .read_thread(session.conversation_id.as_deref().unwrap())
        .unwrap();
    session.thread_lock = None;
    let _ = std::fs::remove_dir_all(dir);
    (session.usage, turns, events)
}

#[test]
fn failed_round_usage_reaches_the_session_thread_and_json_once() {
    let (usage, turns, events) = failed_usage_fixture(false, true);
    assert_eq!((usage.input, usage.output), (40, 5));
    assert_eq!(rebuild_turns(&turns).unwrap().usage, usage);
    assert!(
        turns
            .iter()
            .all(|turn| turn.options.iter().all(|(key, _)| key != "task_id")),
        "non-RPC rounds must not persist a synthetic task_id: {turns:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "turn_end")
            .count(),
        1
    );
    assert_eq!(events.last().unwrap()["text"], "partial");
}

/// A stream dropped after answer text began is saved as its own round, its
/// reported usage counted once, and the task continues from the partial
/// answer: the `--json` stream carries the continuation and the final text
/// is the whole answer.
#[test]
fn a_dropped_partial_round_is_saved_once_and_the_task_continues() {
    let (usage, turns, events) = failed_usage_fixture(true, true);
    assert_eq!((usage.input, usage.output), (90, 12));
    assert_eq!(turns.len(), 2);
    assert_eq!(rebuild_turns(&turns).unwrap().usage, usage);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "turn_end")
            .count(),
        2
    );
    let continued: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "stream_continued")
        .collect();
    assert_eq!(continued.len(), 1);
    assert_eq!(continued[0]["chars"], 7);
    assert_eq!(events.last().unwrap()["text"], "partialrest");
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
            task_id: None,
            model: session.model.as_ref().expect("test session has a model"),
            cwd: &session.cwd,
            system: session.system.as_deref(),
        },
        None,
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
        max_rounds: None,
        max_tokens: None,
        compact: CompactConfig {
            trigger_tokens: Some(4_000),
            keep_recent_tokens: 100,
            buffer: None,
            background: false,
        },
        cache_ttl: None,
        model: Some(crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            model_id: "m".into(),
            backend: None,
            context_window: Some(40_000),
            options: vec![],
        }),
        tools: Vec::new(),
        tool_filter: None,
        system: None,
        cwd: std::env::temp_dir(),
        stream: true,
        store: None,
        conversation_id: None,
        thread_lock: None,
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
        session.thread_lock = None;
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
    assert!(err.contains("/model"), "the error points at /model: {err}");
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

/// The resumed-seed projection prices the upcoming request head too: a seed
/// below the trigger on its own but over it once the system prompt or the
/// tool schemas are included must still be projected down before the first
/// request.
#[test]
fn a_resumed_seed_prune_accounts_for_request_overhead() {
    let seed = || {
        vec![
            Msg::user("read the log"),
            Msg::tool_result("1", "read", "z".repeat(15_600)),
        ]
    };
    let alone = crate::agent::compact::estimate_tokens(&seed(), None);
    assert!(alone < 4_000, "seed alone fits: {alone}");

    let mut with_system = tight_session(seed());
    with_system.system = Some("system instructions ".repeat(80));
    let system_overhead = crate::agent::context::request_overhead_registry(
        with_system.system.as_deref(),
        &with_system.tools,
    );
    assert!(alone + system_overhead >= 4_000);
    with_system.prune_seed_to_fit();
    assert!(
        matches!(&with_system.seed[1], Msg::ToolResult { content, .. } if content.contains("chars of the middle were cut")),
        "system overhead pushes the seed over the trigger"
    );

    let mut with_tools = tight_session(seed());
    with_tools.tools = crate::agent::tools::builtin_tools();
    let tool_overhead = crate::agent::context::request_overhead_registry(
        with_tools.system.as_deref(),
        &with_tools.tools,
    );
    assert!(alone + tool_overhead >= 4_000);
    with_tools.prune_seed_to_fit();
    assert!(
        matches!(&with_tools.seed[1], Msg::ToolResult { content, .. } if content.contains("chars of the middle were cut")),
        "tool-schema overhead pushes the seed over the trigger"
    );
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
        buffer: None,
        background: false,
    };
    session.prune_seed_to_fit();
    assert_eq!(session.seed, seed);
}

/// A tool round followed by a plain answer writes one thread line per
/// round, and the rebuilt history is the exact wire conversation — the
/// crash-safety property: every completed round is on disk the moment it
/// ends, so a kill mid-task loses only the round in flight.
/// Scripted provider backend for helper-call billing tests: main rounds are
/// identified by the absent helper system prompt, helper calls by the fixed
/// helper system prompt. It emits cumulative usage samples the way real
/// providers do, so a correct accumulator records only the final sample.
#[cfg(unix)]
struct HelperAccountingBackend {
    helper_usage: crate::core::http::Usage,
    helper_fails: bool,
    helper_delay: std::time::Duration,
    main_usage: crate::core::http::Usage,
    main_tool_rounds: usize,
    helper_calls: std::sync::atomic::AtomicUsize,
    main_calls: std::sync::atomic::AtomicUsize,
}

#[cfg(unix)]
impl crate::providers::ProviderBackend for HelperAccountingBackend {
    fn wire(&self) -> crate::providers::ProviderWire {
        crate::providers::ProviderWire::Native
    }
    fn prepare(
        &self,
        _model: &crate::providers::ResolvedModel,
        _input: &crate::providers::PromptInput,
        _stream: bool,
        _extra: &[(String, String)],
        _stale: bool,
    ) -> Result<crate::providers::PreparedResponse, String> {
        Err("unused".into())
    }
    fn stream_native(
        &self,
        _model: &crate::providers::ResolvedModel,
        input: &crate::providers::PromptInput,
        _stream: bool,
        _extra: &[(String, String)],
        on_event: &mut dyn FnMut(crate::core::http::Event),
    ) -> Result<(), String> {
        use crate::core::http::{Event, StopReason, Usage};
        use std::sync::atomic::Ordering;
        if input.system == Some("helper-system") {
            self.helper_calls.fetch_add(1, Ordering::SeqCst);
            if !self.helper_delay.is_zero() {
                std::thread::sleep(self.helper_delay);
            }
            if self.helper_fails {
                on_event(Event::Usage(self.helper_usage));
                return Err("helper provider failed".into());
            }
            // two cumulative samples plus the Done sample: only the final
            // helper_usage may be billed
            on_event(Event::Usage(Usage {
                input: self.helper_usage.input / 2,
                output: 0,
                cached: 0,
                cached_write: 0,
            }));
            on_event(Event::Usage(self.helper_usage));
            on_event(Event::Delta("helper answer".into()));
            on_event(Event::Done {
                usage: Some(self.helper_usage),
                stop: StopReason::Stop,
            });
            return Ok(());
        }
        let round = self.main_calls.fetch_add(1, Ordering::SeqCst);
        if round < self.main_tool_rounds {
            on_event(Event::ToolCallDelta {
                index: 0,
                name: Some("noop".into()),
                id: Some("c1".into()),
                fragment: "{}".into(),
            });
            on_event(Event::Done {
                usage: Some(self.main_usage),
                stop: StopReason::ToolUse,
            });
        } else {
            on_event(Event::Delta("done".into()));
            on_event(Event::Done {
                usage: Some(self.main_usage),
                stop: StopReason::Stop,
            });
        }
        Ok(())
    }
}

/// A resident that asks the host for one helper model round (synchronously
/// from `before_request`, or asynchronously from `agent_end`) and logs every
/// `turn_end` event frame it receives.
#[cfg(unix)]
fn helper_extension_script(
    log: &std::path::Path,
    agent_end: bool,
    marker: Option<&std::path::Path>,
) -> String {
    let helper = if agent_end {
        let marker = marker.expect("agent_end helper needs a marker path");
        r#"
    *agent_end*)
      if [ "$sent" = 0 ]; then
        sent=1
        printf '{"id":"m1","type":"model_request","v":1,"params":{"system":"helper-system","prompt":"helper"}}\n'
        while IFS= read -r inner; do
          case "$inner" in
            *'"id":"m1"'*) break ;;
          esac
        done
        echo done > "__MARK__"
      fi
      ;;
    *'"id":"m1"'*) ;;
"#
        .replace("__MARK__", &marker.display().to_string())
    } else {
        r#"
    *before_request*)
      if [ "$sent" = 0 ]; then
        sent=1
        printf '{"id":"m1","type":"model_request","v":1,"params":{"system":"helper-system","prompt":"helper"}}\n'
        while IFS= read -r inner; do
          case "$inner" in
            *'"id":"m1"'*) break ;;
          esac
        done
      fi
      printf '{"id":%s,"result":{"context":"helper context"}}\n' "$id"
      ;;
"#
        .to_string()
    };
    let events = if agent_end {
        r#"["agent_end","turn_end"]"#
    } else {
        r#"["before_request","turn_end"]"#
    };
    r#"#!/bin/sh
sent=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":__EVENTS__}}\n' "$id" ;;
__HELPER__
    *turn_end*)
      printf '%s\n' "$line" >> "__LOG__"
      printf '{"id":%s,"result":null}\n' "$id"
      ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#
    .replace("__EVENTS__", events)
    .replace("__HELPER__", &helper)
    .replace("__LOG__", &log.display().to_string())
}

#[cfg(unix)]
fn session_with_helper(body: &str, backend: std::sync::Arc<HelperAccountingBackend>) -> Session {
    let mut session = tight_session(Vec::new());
    let mut model = session.model.clone().expect("test model");
    model.backend = Some(backend);
    let host =
        crate::agent::ext::tests::model_request_stub_host("helper-billing", body, model.clone());
    session.model = Some(model);
    session.extensions = host;
    session
}

#[cfg(unix)]
fn wait_for_turn_end_log(path: &std::path::Path, expected: usize) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            let lines: Vec<serde_json::Value> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            if lines.len() >= expected {
                return lines;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected {expected} turn_end events in {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Helper model rounds are real model calls: their incremental usage enters
/// the task budget, session total, `--json` turn_end stream and `turn_end`
/// hook exactly once, with all four usage slots including cached_write.
#[cfg(unix)]
#[test]
fn helper_usage_is_billed_once_and_enforced_by_max_tokens() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = crate::core::testutil::scratch_dir("helper-billing-max");
    let log = dir.join("turn_end.jsonl");
    let body = helper_extension_script(&log, false, None);
    let helper_usage = crate::core::http::Usage {
        input: 40,
        output: 10,
        cached: 5,
        cached_write: 2,
    };
    let main_usage = crate::core::http::Usage {
        input: 20,
        output: 5,
        cached: 3,
        cached_write: 1,
    };
    let backend = std::sync::Arc::new(HelperAccountingBackend {
        helper_usage,
        helper_fails: false,
        helper_delay: std::time::Duration::ZERO,
        main_usage,
        main_tool_rounds: 1,
        helper_calls: AtomicUsize::new(0),
        main_calls: AtomicUsize::new(0),
    });
    let mut session = session_with_helper(&body, backend.clone());
    session.max_tokens = Some(60);
    let mut events = Vec::new();
    let err = session
        .run_task_streamed_pub(
            "go",
            "helper-billing-max",
            Vec::new(),
            &mut |event| events.push(event.clone()),
            &mut |_| ApprovalResponse::Deny,
            &mut |_| crate::agent::SteerResult::Empty,
        )
        .expect_err("the helper plus main round crosses the token budget");
    assert!(err.contains("60-token budget"), "{err}");
    assert!(err.contains("75 tokens"), "{err}");
    assert_eq!(backend.helper_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.main_calls.load(Ordering::SeqCst),
        1,
        "the budget stops before the next main round"
    );
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached,
            session.usage.cached_write,
        ),
        (60, 15, 8, 3),
        "helper usage is added exactly once alongside the main round"
    );
    let turn_events: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "turn_end")
        .collect();
    assert_eq!(turn_events.len(), 2, "{events:?}");
    for (input, output, cached, cached_write) in [(40, 10, 5, 2), (20, 5, 3, 1)] {
        assert!(
            turn_events.iter().any(|event| {
                event["usage"]["input"] == input
                    && event["usage"]["output"] == output
                    && event["usage"]["cached"] == cached
                    && event["usage"]["cached_write"] == cached_write
            }),
            "missing turn_end usage {input}/{output}/{cached}/{cached_write}: {events:?}"
        );
    }
    let hooks = wait_for_turn_end_log(&log, 2);
    assert_eq!(hooks.len(), 2);
    for event in &hooks {
        assert_eq!(
            event["params"]["usage"].as_array().map(Vec::len),
            Some(4),
            "turn_end hook carries all four usage slots: {event}"
        );
    }
    assert!(
        hooks
            .iter()
            .any(|event| event["params"]["usage"][0] == 40 && event["params"]["usage"][3] == 2),
        "helper cached_write reaches the turn_end hook: {hooks:?}"
    );
    drop(session);
    let _ = std::fs::remove_dir_all(dir);
}

/// A failed helper round that already reported partial provider usage is
/// still billed exactly once alongside the main round.
#[cfg(unix)]
#[test]
fn failed_helper_partial_usage_is_billed_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = crate::core::testutil::scratch_dir("helper-billing-failed");
    let log = dir.join("turn_end.jsonl");
    let body = helper_extension_script(&log, false, None);
    let helper_usage = crate::core::http::Usage {
        input: 15,
        output: 4,
        cached: 2,
        cached_write: 1,
    };
    let main_usage = crate::core::http::Usage {
        input: 20,
        output: 5,
        cached: 3,
        cached_write: 0,
    };
    let backend = std::sync::Arc::new(HelperAccountingBackend {
        helper_usage,
        helper_fails: true,
        helper_delay: std::time::Duration::ZERO,
        main_usage,
        main_tool_rounds: 0,
        helper_calls: AtomicUsize::new(0),
        main_calls: AtomicUsize::new(0),
    });
    let store_dir = crate::core::testutil::scratch_path("helper-billing-failed-store");
    let mut session = session_with_helper(&body, backend.clone());
    session.store = Some(threads::Store::open_path(&store_dir).unwrap());
    let mut events = Vec::new();
    session
        .run_task_streamed_pub(
            "go",
            "helper-billing-failed",
            Vec::new(),
            &mut |event| events.push(event.clone()),
            &mut |_| ApprovalResponse::Deny,
            &mut |_| crate::agent::SteerResult::Empty,
        )
        .expect("the helper failure is reported to the extension, not the task");
    assert_eq!(backend.helper_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.main_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached,
            session.usage.cached_write,
        ),
        (35, 9, 5, 1),
        "partial helper usage plus the main round, each once"
    );
    let turn_events: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "turn_end")
        .collect();
    assert_eq!(turn_events.len(), 2, "{events:?}");
    assert!(turn_events.iter().any(|event| {
        event["usage"]["input"] == 15
            && event["usage"]["output"] == 4
            && event["usage"]["cached_write"] == 1
    }));
    let hooks = wait_for_turn_end_log(&log, 2);
    assert_eq!(hooks.len(), 2);
    assert!(
        hooks
            .iter()
            .any(|event| { event["params"]["usage"][0] == 15 && event["params"]["usage"][3] == 1 })
    );
    let cid = session.conversation_id.clone().expect("persisted thread");
    let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
    assert_eq!(
        rebuild_turns(&turns).unwrap().usage,
        session.usage,
        "the persisted round carries helper and main billing for resume"
    );
    drop(session);
    let mut resumed = tight_session(Vec::new());
    resumed.store = Some(threads::Store::open_path(&store_dir).unwrap());
    resumed.restore_thread(&cid, &turns).unwrap();
    assert_eq!(
        (
            resumed.usage.input,
            resumed.usage.output,
            resumed.usage.cached,
            resumed.usage.cached_write,
        ),
        (35, 9, 5, 1),
        "resume restores helper billing exactly once"
    );
    drop(resumed);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(store_dir);
}

/// A helper round that completes while the session is idle is not lost: the
/// next task boundary drains it once, adds it to session totals and emits
/// its `turn_end` billing without recharging it later.
#[cfg(unix)]
#[test]
fn late_idle_helper_completion_is_billed_once_at_the_next_boundary() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = crate::core::testutil::scratch_dir("helper-billing-late");
    let log = dir.join("turn_end.jsonl");
    let marker = dir.join("helper-done");
    let store_dir = crate::core::testutil::scratch_path("helper-billing-late-store");
    let body = helper_extension_script(&log, true, Some(&marker));
    let helper_usage = crate::core::http::Usage {
        input: 31,
        output: 7,
        cached: 4,
        cached_write: 3,
    };
    let main_usage = crate::core::http::Usage {
        input: 11,
        output: 2,
        cached: 1,
        cached_write: 0,
    };
    let backend = std::sync::Arc::new(HelperAccountingBackend {
        helper_usage,
        helper_fails: false,
        helper_delay: std::time::Duration::from_millis(40),
        main_usage,
        main_tool_rounds: 0,
        helper_calls: AtomicUsize::new(0),
        main_calls: AtomicUsize::new(0),
    });
    let mut session = session_with_helper(&body, backend.clone());
    session.store = Some(threads::Store::open_path(&store_dir).unwrap());
    let mut first_events = Vec::new();
    session
        .run_task_streamed_pub(
            "first",
            "helper-async-first",
            Vec::new(),
            &mut |event| first_events.push(event.clone()),
            &mut |_| ApprovalResponse::Deny,
            &mut |_| crate::agent::SteerResult::Empty,
        )
        .expect("first task");
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached,
            session.usage.cached_write,
        ),
        (11, 2, 1, 0),
        "the agent_end helper is still running past the task boundary"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "late helper never completed"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(backend.helper_calls.load(Ordering::SeqCst), 1);
    // The next task stops at its budget before any main request: the known
    // helper charge must still be appended as a usage-only round.
    session.max_tokens = Some(1);
    let mut second_events = Vec::new();
    let err = session
        .run_task_streamed_pub(
            "second",
            "helper-async-second",
            Vec::new(),
            &mut |event| second_events.push(event.clone()),
            &mut |_| ApprovalResponse::Deny,
            &mut |_| crate::agent::SteerResult::Empty,
        )
        .expect_err("the idle helper already spends past the new task budget");
    assert!(err.contains("1-token budget"), "{err}");
    assert_eq!(backend.helper_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.main_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached,
            session.usage.cached_write,
        ),
        (42, 9, 5, 3),
        "the idle helper is folded once at the next boundary"
    );
    let helper_events = second_events
        .iter()
        .filter(|event| {
            event["type"] == "turn_end"
                && event["usage"]["input"] == 31
                && event["usage"]["output"] == 7
        })
        .count();
    assert_eq!(helper_events, 1, "{second_events:?}");
    let hooks = wait_for_turn_end_log(&log, 2);
    assert_eq!(
        hooks
            .iter()
            .filter(|event| {
                event["params"]["usage"][0] == 31 && event["params"]["usage"][3] == 3
            })
            .count(),
        1,
        "the late helper is billed once in the next boundary's turn_end hook"
    );
    let cid = session.conversation_id.clone().expect("persisted thread");
    let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
    assert_eq!(turns.len(), 2, "one main turn plus one usage-only turn");
    assert!(turns[1].messages.is_empty());
    assert_eq!(
        rebuild_turns(&turns).unwrap().usage,
        session.usage,
        "the usage-only turn preserves the budget-aborted helper charge for resume"
    );
    drop(session);
    let mut resumed = tight_session(Vec::new());
    resumed.store = Some(threads::Store::open_path(&store_dir).unwrap());
    resumed.restore_thread(&cid, &turns).unwrap();
    assert_eq!(
        (
            resumed.usage.input,
            resumed.usage.output,
            resumed.usage.cached,
            resumed.usage.cached_write,
        ),
        (42, 9, 5, 3)
    );
    drop(resumed);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(store_dir);
}

/// A compact-event resident that asks the host for one helper model round,
/// then either claims the fold with a replacement summary or returns null so
/// the built-in summarizer fallback runs.
#[cfg(unix)]
fn compact_helper_script(log: &std::path::Path, replacement: bool) -> String {
    let reply = if replacement {
        r#"{"decision":"compact","summary":"folded"}"#
    } else {
        "null"
    };
    r#"#!/bin/sh
sent=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["compact","turn_end"]}}\n' "$id" ;;
    *compact*)
      if [ "$sent" = 0 ]; then
        sent=1
        printf '{"id":"m1","type":"model_request","v":1,"params":{"system":"helper-system","prompt":"helper"}}\n'
        while IFS= read -r inner; do
          case "$inner" in
            *'"id":"m1"'*) break ;;
          esac
        done
      fi
      printf '{"id":%s,"result":%s}\n' "$id" '__REPLY__'
      ;;
    *turn_end*)
      printf '%s\n' "$line" >> "__LOG__"
      printf '{"id":%s,"result":null}\n' "$id"
      ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#
    .replace("__LOG__", &log.display().to_string())
    .replace("__REPLY__", reply)
}

/// Sequencing a manual `/compact` through the helper extension bills only
/// the helper model request (not a fictional built-in summary call), persists
/// it on the folded turn, and survives resume exactly once.
#[cfg(unix)]
#[test]
fn manual_compaction_helper_usage_is_billed_persisted_and_resumed_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = crate::core::testutil::scratch_dir("manual-helper-billing");
    let log = dir.join("turn_end.jsonl");
    let store_dir = crate::core::testutil::scratch_path("manual-helper-billing-store");
    let body = compact_helper_script(&log, true);
    let helper_usage = crate::core::http::Usage {
        input: 18,
        output: 6,
        cached: 4,
        cached_write: 2,
    };
    let main_usage = crate::core::http::Usage {
        input: 99,
        output: 99,
        cached: 0,
        cached_write: 0,
    };
    let backend = std::sync::Arc::new(HelperAccountingBackend {
        helper_usage,
        helper_fails: false,
        helper_delay: std::time::Duration::ZERO,
        main_usage,
        main_tool_rounds: 0,
        helper_calls: AtomicUsize::new(0),
        main_calls: AtomicUsize::new(0),
    });
    let mut session = session_with_helper(&body, backend.clone());
    session.store = Some(threads::Store::open_path(&store_dir).unwrap());
    session.seed = vec![Msg::user("old task"), Msg::user("x".repeat(800))];
    session
        .compact_manual(Some("focus"))
        .expect("replacement fold");
    assert_eq!(backend.helper_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.main_calls.load(Ordering::SeqCst),
        0,
        "no built-in summary call"
    );
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached,
            session.usage.cached_write,
        ),
        (18, 6, 4, 2),
        "only the helper request is billed"
    );
    assert!(matches!(&session.seed[0], Msg::Summary { text } if text == "folded"));
    let hooks = wait_for_turn_end_log(&log, 1);
    assert_eq!(hooks.len(), 1);
    assert_eq!(
        (
            hooks[0]["params"]["usage"][0].as_u64(),
            hooks[0]["params"]["usage"][1].as_u64(),
            hooks[0]["params"]["usage"][2].as_u64(),
            hooks[0]["params"]["usage"][3].as_u64(),
        ),
        (Some(18), Some(6), Some(4), Some(2))
    );
    let cid = session.conversation_id.clone().expect("persisted thread");
    let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
    assert_eq!(rebuild_turns(&turns).unwrap().usage, session.usage);
    drop(session);
    let mut resumed = tight_session(Vec::new());
    resumed.store = Some(threads::Store::open_path(&store_dir).unwrap());
    resumed.restore_thread(&cid, &turns).unwrap();
    assert_eq!(
        (
            resumed.usage.input,
            resumed.usage.output,
            resumed.usage.cached,
            resumed.usage.cached_write,
        ),
        (18, 6, 4, 2),
        "resume restores manual helper billing once"
    );
    drop(resumed);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(store_dir);
}

/// When a helper's compact attempt fails open, both its already-reported
/// partial usage and the built-in fallback's usage are persisted once on the
/// folded turn.
#[cfg(unix)]
#[test]
fn manual_compaction_failed_helper_and_fallback_usage_are_both_billed_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = crate::core::testutil::scratch_dir("manual-helper-fallback");
    let log = dir.join("turn_end.jsonl");
    let store_dir = crate::core::testutil::scratch_path("manual-helper-fallback-store");
    let body = compact_helper_script(&log, false);
    let helper_usage = crate::core::http::Usage {
        input: 14,
        output: 3,
        cached: 2,
        cached_write: 1,
    };
    let main_usage = crate::core::http::Usage {
        input: 20,
        output: 5,
        cached: 3,
        cached_write: 0,
    };
    let backend = std::sync::Arc::new(HelperAccountingBackend {
        helper_usage,
        helper_fails: true,
        helper_delay: std::time::Duration::ZERO,
        main_usage,
        main_tool_rounds: 0,
        helper_calls: AtomicUsize::new(0),
        main_calls: AtomicUsize::new(0),
    });
    let mut session = session_with_helper(&body, backend.clone());
    session.store = Some(threads::Store::open_path(&store_dir).unwrap());
    session.seed = vec![Msg::user("old task"), Msg::user("x".repeat(800))];
    session.compact_manual(None).expect("fallback fold");
    assert_eq!(backend.helper_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.main_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached,
            session.usage.cached_write,
        ),
        (34, 8, 5, 1),
        "partial helper usage plus the fallback summary, each once"
    );
    let hooks = wait_for_turn_end_log(&log, 1);
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["params"]["usage"][0], 34);
    assert_eq!(hooks[0]["params"]["usage"][3], 1);
    let cid = session.conversation_id.clone().expect("persisted thread");
    let turns = session.store.as_ref().unwrap().read_thread(&cid).unwrap();
    assert_eq!(rebuild_turns(&turns).unwrap().usage, session.usage);
    drop(session);
    let mut resumed = tight_session(Vec::new());
    resumed.store = Some(threads::Store::open_path(&store_dir).unwrap());
    resumed.restore_thread(&cid, &turns).unwrap();
    assert_eq!(resumed.usage.input, 34);
    assert_eq!(resumed.usage.output, 8);
    drop(resumed);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(store_dir);
}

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
        max_rounds: None,
        max_tokens: None,
        compact: CompactConfig::default(),
        cache_ttl: None,
        model: Some(crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: None,
            model_id: "m".into(),
            backend: None,
            context_window: Some(40_000),
            options: vec![],
        }),
        tools: vec![],
        tool_filter: None,
        system: None,
        cwd: dir.clone(),
        stream: true,
        store: Some(store),
        conversation_id: None,
        thread_lock: None,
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
    session.thread_lock = None;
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
        model: crate::agent::ext::empty_model_cell(),
        context: std::sync::Arc::clone(&context),
        exts: vec![crate::agent::ext::tests::connect_stub_ctx(
            &crate::agent::ext::tests::write_stub_extension("ctx_watch", &body),
            context,
        )],
        script_tools: Vec::new(),
    };
    let mut session = Session {
        max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
        max_rounds: None,
        max_tokens: None,
        compact: CompactConfig::default(),
        cache_ttl: None,
        model: Some(crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: None,
            model_id: "m".into(),
            backend: None,
            context_window: Some(40_000),
            options: vec![],
        }),
        tools: vec![],
        tool_filter: None,
        system: None,
        cwd: dir.clone(),
        stream: true,
        store: Some(threads::Store::open_path(&dir).unwrap()),
        conversation_id: None,
        thread_lock: None,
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
        backend: None,
        context_window: None,
        options: vec![],
    };
    persist_round(
        Some(&store),
        &mut cid,
        &mut parent,
        &mut persist_error,
        &TaskIdentity {
            task_id: None,
            model: &model,
            cwd: &dir,
            system: None,
        },
        None,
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

#[test]
fn persisted_rounds_keep_the_rpc_task_identity() {
    let dir = crate::core::testutil::scratch_dir("task-id-round");
    let store = threads::Store::open_path(&dir).unwrap();
    let first = StoredTurn {
        v: crate::core::threads::THREAD_FORMAT_VERSION,
        id: "t1".into(),
        parent: None,
        ts: "2026-08-23T01:00:00+00:00".into(),
        mode: "agent".into(),
        model: "prov/m".into(),
        cwd: None,
        system: None,
        prompt: "one".into(),
        response: String::new(),
        reasoning: None,
        usage: None,
        duration_ms: None,
        options: Vec::new(),
        messages: vec![Msg::user("one")],
    };
    let id = store.append_turn(None, &first).unwrap();
    let mut cid = Some(id.clone());
    let mut parent = None;
    let mut persist_error = None;
    let model = crate::providers::ResolvedModel {
        provider_name: "mock".into(),
        kind: "openai-compat".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: None,
        model_id: "m".into(),
        backend: None,
        context_window: None,
        options: vec![],
    };
    persist_round(
        Some(&store),
        &mut cid,
        &mut parent,
        &mut persist_error,
        &TaskIdentity {
            task_id: Some("task-abc"),
            model: &model,
            cwd: &dir,
            system: None,
        },
        None,
        &[Msg::user("two")],
        None,
        "",
        std::time::Instant::now(),
    );
    let turns = store.read_thread(&id).unwrap();
    assert_eq!(turns.len(), 2);
    assert!(
        turns[1]
            .options
            .iter()
            .any(|(key, value)| key == "task_id" && value == "task-abc"),
        "the RPC task identity must survive in the persisted round: {:?}",
        turns[1].options
    );
    let rebuilt = rebuild_turns(&turns).expect("task metadata does not disturb replay");
    assert_eq!(rebuilt.messages.len(), 2);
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
        max_rounds: None,
        max_tokens: None,
        compact: CompactConfig::default(),
        cache_ttl: None,
        model: Some(crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            model_id: "m".into(),
            backend: None,
            context_window: Some(40_000),
            options: vec![],
        }),
        tools: Vec::new(),
        tool_filter: None,
        system: None,
        cwd: cwd.clone(),
        stream: true,
        store: Some(store),
        conversation_id: None,
        thread_lock: None,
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
        max_rounds: None,
        max_tokens: None,
        compact: CompactConfig::default(),
        cache_ttl: None,
        model: Some(crate::providers::ResolvedModel {
            provider_name: "mock".into(),
            kind: "openai-compat".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            model_id: "m".into(),
            backend: None,
            context_window: Some(40_000),
            options: vec![],
        }),
        tools: Vec::new(),
        tool_filter: None,
        system: None,
        cwd: cwd.clone(),
        stream: true,
        store: Some(store),
        conversation_id: None,
        thread_lock: None,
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
                call_id: "call-1".into(),
                name: "bash".into(),
                preview: "$ ls".into(),
                diff: None,
            },
            json!({"type": "tool_start", "call_id": "call-1", "name": "bash", "preview": "$ ls"}),
        ),
        (
            AgentUpdate::ToolStart {
                call_id: "call-2".into(),
                name: "edit".into(),
                preview: "src/x.rs".into(),
                diff: Some("-a\n+b".into()),
            },
            json!({"type": "tool_start", "call_id": "call-2", "name": "edit", "preview": "src/x.rs", "diff": "-a\n+b"}),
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
                call_id: "call-3".into(),
                summary: "ok".into(),
                is_error: false,
                duration: std::time::Duration::from_millis(1500),
                attachments: Vec::new(),
            },
            json!({"type": "tool_end", "call_id": "call-3", "summary": "ok", "is_error": false, "durationMs": 1500}),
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
            AgentUpdate::Compacted {
                removed: 12,
                usage: None,
            },
            json!({"type": "compacted", "removed": 12, "usage": null}),
        ),
        (
            AgentUpdate::Compacted {
                removed: 3,
                usage: Some(crate::core::http::Usage {
                    input: 10,
                    output: 2,
                    cached: 8,
                    cached_write: 1,
                }),
            },
            json!({"type": "compacted", "removed": 3, "usage":
                    {"input": 10, "output": 2, "cached": 8, "cached_write": 1}}),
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

/// A registry rebuild (`/reload`, a model switch) reapplies the stored
/// `--tools` selection instead of mounting the full default set. The lazy
/// side is resolved across aliases before it is stored, so a plugin that
/// disappears leaves the generic surfaces restricted to nothing rather than
/// silently reopening the catalog.
#[cfg(unix)]
#[test]
fn rebuild_reapplies_the_tools_filter_and_fails_closed_on_a_removed_lazy_target() {
    let mut session = tight_session(Vec::new());
    session.extensions = crate::agent::ext::tests::dormant_catalog_host(&["alpha", "beta"]);
    // the resolved shape of `--tools -alpha`: the target is excluded, while
    // the raw name list still carries its other aliases
    let (lazy_targets, restrict) = session
        .extensions
        .resolve_lazy_selection(&["-alpha".to_string()], true);
    let keep = vec![
        "extension_search".to_string(),
        "extension_call".to_string(),
        "alpha".to_string(),
        "catalog__alpha".to_string(),
    ];
    session.tool_filter = Some(ToolFilter {
        keep,
        lazy_targets,
        restrict,
    });
    session.rebuild_tools();

    let names: Vec<&str> = session.tools.iter().map(|t| t.name()).collect();
    assert!(names.contains(&"extension_call"));
    assert!(names.contains(&"extension_search"));
    assert!(
        !names.contains(&"read") && !names.contains(&"bash"),
        "the rebuild does not remount the filtered default set"
    );
    let call = session
        .tools
        .iter()
        .find(|t| t.name() == "extension_call")
        .unwrap();
    let excluded = call.delegated_call(&serde_json::json!({
        "plugin": "catalog", "tool": "alpha", "args": {}
    }));
    let message = excluded.err().expect("the excluded target stays excluded");
    assert!(message.contains("not enabled by --tools"), "{message}");
    assert!(
        call.delegated_call(&serde_json::json!({
            "plugin": "catalog", "tool": "beta", "args": {}
        }))
        .unwrap()
        .is_some(),
        "the permitted target survives the rebuild"
    );

    // the selected plugin is gone after a rebuild: fail closed, never fall
    // back to the whole catalog because the generic surface remounted
    session.extensions = crate::agent::ext::tests::dormant_catalog_host(&["gamma"]);
    session.rebuild_tools();
    let call = session
        .tools
        .iter()
        .find(|t| t.name() == "extension_call")
        .unwrap();
    let vanished = call
        .delegated_call(&serde_json::json!({
            "plugin": "catalog", "tool": "gamma", "args": {}
        }))
        .err()
        .expect("a removed selected target leaves the catalog closed");
    assert!(vanished.contains("not enabled by --tools"), "{vanished}");
    let search = session
        .tools
        .iter()
        .find(|t| t.name() == "extension_search")
        .unwrap();
    let mut log = |_: crate::agent::tools::ToolProgress| {};
    let out = search.execute(&serde_json::json!({"query": ""}), &session.cwd, &mut log);
    assert!(
        out.content.contains("no lazy extension tools match"),
        "{}",
        out.content
    );
}

/// A tool that produces images asks the session first: a text-only model
/// turns a screenshot into an "image omitted" note, so the capability has to
/// be visible to the plugin before it captures anything.
#[test]
fn extension_context_reports_whether_the_model_takes_images() {
    let mut session = tight_session(vec![Msg::user("hello")]);
    let model = |provider: &str, model_id: &str| crate::providers::ResolvedModel {
        provider_name: provider.to_string(),
        kind: "openai".to_string(),
        base_url: String::new(),
        api_key: None,
        model_id: model_id.to_string(),
        backend: None,
        context_window: None,
        options: Vec::new(),
    };
    session.model = Some(model("deepseek", "deepseek-v4-pro"));
    assert_eq!(session.context_json()["images"], false);
    session.model = Some(model("anthropic", "claude-sonnet-4-5"));
    assert_eq!(session.context_json()["images"], true);
}

/// The `--json` tool_end event names the images a call produced — metadata
/// only, since a supervising process reads the path, not a base64 payload.
#[test]
fn tool_end_json_names_attachments_without_their_bytes() {
    let event = crate::agent::session::persistence::event_json(&AgentUpdate::ToolEnd {
        call_id: "call-shot".into(),
        summary: "shot".into(),
        is_error: false,
        duration: std::time::Duration::from_millis(10),
        attachments: vec![crate::providers::Attachment {
            mime_type: "image/png".into(),
            base64_data: "AAAA".into(),
            filename: Some("shot.png".into()),
            path: Some("/tmp/shot.png".into()),
            url: None,
        }],
    });
    assert_eq!(event["type"], "tool_end");
    assert_eq!(event["attachments"][0]["mime_type"], "image/png");
    assert_eq!(event["attachments"][0]["path"], "/tmp/shot.png");
    assert!(
        event["attachments"][0].get("base64_data").is_none(),
        "payloads never ride the event stream: {event}"
    );
}

#[test]
fn the_agent_options_carry_the_configured_run_caps() {
    let compact = CompactConfig {
        trigger_tokens: None,
        keep_recent_tokens: 20_000,
        buffer: None,
        background: false,
    };
    let opts = agent_opts(
        1024,
        Some(7),
        Some(9_000),
        None,
        std::path::Path::new("."),
        true,
        &compact,
        None,
        test_extensions(),
        "cache-key",
        None,
        None,
    );
    assert_eq!(opts.max_rounds, Some(7));
    assert_eq!(opts.max_tokens, Some(9_000));
}

#[test]
fn synchronous_compaction_usage_reaches_the_session_total_once() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits2 = hits.clone();
    let server = std::thread::spawn(move || {
        for conn in listener.incoming().flatten().take(2) {
            let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut connection = conn;
            read_request(&mut connection);
            let (content, input, output) = if n == 0 {
                ("compressed", 111, 22)
            } else {
                ("ok", 10, 2)
            };
            let chunk = serde_json::json!({"choices":[{"index":0,"delta":{"content":content}}]});
            let finish = serde_json::json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":input,"completion_tokens":output}
            });
            let body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let mut session = tight_session(vec![Msg::user("old task"), Msg::user("x".repeat(4_000))]);
    session.model.as_mut().unwrap().base_url = format!("http://{address}");
    session.compact = CompactConfig {
        trigger_tokens: Some(1_000),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    };
    let mut events = Vec::new();
    session
        .run_task_streamed(
            "go",
            vec![],
            &mut |event| events.push(event.clone()),
            &mut |_| ApprovalResponse::Deny,
            &mut |_| crate::agent::SteerResult::Empty,
        )
        .expect("the compacted task completes");
    server.join().unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        (
            session.usage.input,
            session.usage.output,
            session.usage.cached
        ),
        (121, 24, 0)
    );
    let compacted: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "compacted")
        .collect();
    assert_eq!(compacted.len(), 1, "one fold reported: {events:?}");
    assert_eq!(compacted[0]["usage"]["input"], 111);
    assert_eq!(compacted[0]["usage"]["output"], 22);
}

#[test]
fn live_composer_shows_compacting_during_a_real_fold_and_recovers_its_phase() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for conn in listener.incoming().flatten().take(2) {
            let mut connection = conn;
            read_request(&mut connection);
            let chunk = serde_json::json!({
                "choices":[{"index":0,"delta":{"content":"ok"}}]
            });
            let finish = serde_json::json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2}
            });
            let body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let mut session = tight_session(vec![Msg::user("old task"), Msg::user("x".repeat(4_000))]);
    session.model.as_mut().unwrap().base_url = format!("http://{address}");
    session.compact = CompactConfig {
        trigger_tokens: Some(1_000),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    };
    let input = crate::term::lineedit::LiveInput::default();
    input.begin_task();
    session
        .run_task_live("go", vec![], &input)
        .expect("the compacted task completes");
    server.join().unwrap();
    use crate::term::lineedit::TaskPhase;
    let phases = input.task_phases();
    let compact_at = phases
        .iter()
        .position(|phase| *phase == TaskPhase::Compacting)
        .unwrap_or_else(|| panic!("the live composer never showed Compacting: {phases:?}"));
    assert!(
        phases[compact_at + 1..]
            .iter()
            .any(|phase| matches!(phase, TaskPhase::Running | TaskPhase::Waiting)),
        "the task phase must leave Compacting after the fold: {phases:?}"
    );
    assert_ne!(
        input.task_phase(),
        TaskPhase::Compacting,
        "the composer must not remain purple after compaction completes"
    );
    input.end_task(TaskPhase::Ready);
    assert_eq!(input.take_idle_phase(), TaskPhase::Ready);
}
