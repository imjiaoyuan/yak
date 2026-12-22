use super::*;
use crate::agent::ext::Extensions;
use serde_json::json;

/// A continuation names the anchor for its first request; an anchor the
/// history does not have (a caller that counted the seed before a resume
/// pruned it, or a nonsense 0) is dropped rather than sent as a breakpoint
/// nothing can match.
#[test]
fn a_cache_anchor_is_only_used_when_the_history_has_it() {
    assert_eq!(usable_anchor(None, 10), None);
    assert_eq!(usable_anchor(Some(10), 10), Some(10));
    assert_eq!(usable_anchor(Some(3), 10), Some(3));
    assert_eq!(
        usable_anchor(Some(0), 10),
        None,
        "an empty prefix is no hint"
    );
    assert_eq!(
        usable_anchor(Some(11), 10),
        None,
        "a pruned seed is shorter than the caller counted"
    );
    assert_eq!(usable_anchor(Some(1), 0), None);
}

#[test]
fn summarize_shows_ten_lines_plus_count() {
    assert_eq!(summarize("a\nb\nc\nd\ne\n"), "a\nb\nc\nd\ne");
    assert_eq!(
        summarize("a\n".repeat(12).as_str()),
        "a\na\na\na\na\na\na\na\na\na … +2 lines"
    );
    assert_eq!(summarize("only"), "only");
    assert_eq!(summarize(""), "");
    assert_eq!(summarize("\n\n1\n2\n"), "1\n2");
}

#[test]
fn accumulator_falls_back_on_bad_json() {
    let mut acc = ToolCallAccumulator::default();
    acc.push(0, Some("c1"), Some("ls"), "not json at all");
    let calls = acc.finish();
    assert_eq!(calls[0].id, "c1");
    assert_eq!(calls[0].arguments, json!({}));
}

#[test]
fn accumulator_synthesizes_missing_ids_and_orders_by_index() {
    let mut acc = ToolCallAccumulator::default();
    acc.push(2, None, Some("read"), "{}");
    acc.push(0, None, Some("ls"), "{}");
    let calls = acc.finish();
    assert_eq!(calls[0].name, "ls");
    assert_eq!(calls[0].id, "ls-0");
    assert_eq!(calls[1].id, "read-2");
}

#[test]
fn later_id_and_name_do_not_clobber_earlier() {
    let mut acc = ToolCallAccumulator::default();
    acc.push(0, Some("first"), Some("bash"), "{\"a\"");
    acc.push(0, Some(""), Some(""), ":1}");
    let calls = acc.finish();
    assert_eq!(calls[0].id, "first");
    assert_eq!(calls[0].name, "bash");
    assert_eq!(calls[0].arguments, json!({"a": 1}));
}

/// A mock openai-compat model served on `port`: every test server below
/// speaks its dialect. The window is set: the compaction trigger is
/// window-anchored, and an unknown window would leave nothing to anchor.
fn mock_model(port: u16) -> crate::providers::ResolvedModel {
    crate::providers::ResolvedModel {
        provider_name: "mock".into(),
        kind: "openai-compat".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        api_key: Some("sk-x".into()),
        model_id: "m".into(),
        backend: None,
        context_window: Some(2_000_000),
        options: vec![],
    }
}

/// A compaction that cannot run must be reported, not silently skipped: the
/// session would otherwise keep growing past the window with nobody told, and
/// the notice fires once per run (a summarizer that keeps failing would
/// otherwise repeat itself every round).
#[test]
fn a_stalled_compaction_is_reported_once() {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut c = conn;
            read_request(&mut c);
            // refused outright: a 400 is fatal, so the summarizer call fails at
            // once instead of burning the connection-retry budget
            let _ = c.write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\n\r\n{}");
        }
    });
    let model = mock_model(port);
    let cfg = compact::CompactConfig {
        trigger_tokens: Some(1_000),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    };
    let marker = Some((
        0,
        Usage {
            input: 10_000,
            output: 0,
            cached: 0,
            cached_write: 0,
        },
    ));
    let mut history = vec![Msg::user("the task"), Msg::user("more")];
    let mut warned = CompactRetry::default();
    let mut no_skip = false;
    let mut updates: Vec<AgentUpdate> = Vec::new();
    {
        let mut push = |u: AgentUpdate| updates.push(u);
        let mut sink = StallSink::new(&mut warned, &mut push);
        let mut ch = CompactHooks {
            hooks: empty_extensions(),
            skip_round: &mut no_skip,
            reason: "trigger",
            focus: None,
        };
        let _ = maybe_compact(
            &model,
            &mut history,
            marker,
            Some(&cfg),
            None,
            &mut sink,
            &mut ch,
            &mut None,
        );
    }
    assert_eq!(
        history.len(),
        2,
        "a stalled compaction leaves the seed alone"
    );
    let stalled = |updates: &Vec<AgentUpdate>| {
        updates
            .iter()
            .filter(|u| matches!(u, AgentUpdate::CompactStalled { .. }))
            .count()
    };
    assert_eq!(stalled(&updates), 1);
    // The next pressure check cools down without another model request.
    {
        let mut push = |u: AgentUpdate| updates.push(u);
        let mut sink = StallSink::new(&mut warned, &mut push);
        let mut ch = CompactHooks {
            hooks: empty_extensions(),
            skip_round: &mut no_skip,
            reason: "trigger",
            focus: None,
        };
        let _ = maybe_compact(
            &model,
            &mut history,
            marker,
            Some(&cfg),
            None,
            &mut sink,
            &mut ch,
            &mut None,
        );
    }
    assert_eq!(stalled(&updates), 1);
    assert_eq!(
        updates
            .iter()
            .filter(|u| matches!(u, AgentUpdate::Compacting))
            .count(),
        1
    );
}

#[test]
fn compaction_retry_cooldown_is_bounded_and_success_resets_it() {
    let mut retry = CompactRetry::default();
    assert!(retry.ready());
    for skipped in [1, 2, 4, 8, 8] {
        retry.failed();
        for _ in 0..skipped {
            assert!(!retry.ready());
        }
        assert!(retry.ready());
    }
    retry.failed();
    retry.succeeded();
    assert!(retry.ready());
    retry.failed();
    assert!(!retry.ready());
    assert!(retry.ready());
}

#[cfg(unix)]
#[test]
fn a_capped_keep_window_still_notifies_the_compaction_extension() {
    let hooks = crate::agent::ext::tests::compact_stub_host("preserved verdict");
    let cfg = compact::CompactConfig {
        trigger_tokens: Some(1_000),
        keep_recent_tokens: 10_000,
        buffer: None,
        background: false,
    };
    let mut history = vec![Msg::user("old task"), Msg::user("x".repeat(2_400))];
    assert!(compact::find_cut(&history, cfg.keep_recent_tokens).is_none());
    let mut after = AfterTurn {
        usage_marker: None,
        cache_stable: Some(2),
    };
    let mut skip_round = false;
    compact_now(
        &mock_model(0),
        &mut history,
        &cfg,
        1_000,
        &mut after,
        &mut |_| {},
        &mut CompactHooks {
            hooks: &hooks,
            skip_round: &mut skip_round,
            reason: "trigger",
            focus: None,
        },
        &mut None,
    )
    .unwrap();
    assert!(
        skip_round,
        "the extension replaced compaction without a model request"
    );
    assert!(matches!(&history[0], Msg::Summary { text } if text == "preserved verdict"));
    assert_eq!(history.len(), 2);
    assert!(after.usage_marker.is_none());
    assert!(after.cache_stable.is_none());
}

#[cfg(unix)]
#[test]
fn forced_compaction_bypasses_and_resets_the_automatic_cooldown() {
    let hooks = crate::agent::ext::tests::compact_stub_host("overflow recovered");
    let mut retry = CompactRetry::default();
    retry.failed();
    retry.failed();
    assert!(retry.remaining > 0);
    let mut history = vec![Msg::user("old task"), Msg::user("recent task")];
    let mut marker = None;
    let mut cache = Some(2);
    let mut skip = false;
    let mut update = |_| {};
    assert!(force_compact(
        &mock_model(0),
        &mut history,
        &compact::CompactConfig {
            trigger_tokens: Some(1_000),
            keep_recent_tokens: 0,
            buffer: None,
            background: false,
        },
        &mut marker,
        &mut cache,
        &mut StallSink::new(&mut retry, &mut update),
        &mut CompactHooks {
            hooks: &hooks,
            skip_round: &mut skip,
            reason: "overflow",
            focus: None
        },
        &mut None,
    ));
    assert!(retry.ready());
    assert_eq!(retry.failures, 0);
    assert!(skip);
}

#[cfg(unix)]
#[test]
fn compaction_preservation_observes_the_actual_builtin_cut() {
    use std::io::Write as _;
    let dir = crate::core::testutil::scratch_dir("compact-cut");
    let log = dir.join("events.jsonl");
    let hooks = crate::agent::ext::tests::compact_reply_stub_host(
        &json!({"preserved": [{"label": "task state", "content": "keep this state"}]}),
        &log,
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut c, _) = listener.accept().unwrap();
        read_request(&mut c);
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"model summary\"}}]}\n\ndata: [DONE]\n\n";
        c.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
    });
    let cfg = compact::CompactConfig {
        trigger_tokens: Some(1_000),
        keep_recent_tokens: 10_000,
        buffer: None,
        background: false,
    };
    let mut history = vec![
        Msg::user("old task"),
        Msg::assistant("old response"),
        Msg::tool_result("old-call", "read", "recoverable state"),
        Msg::user("x".repeat(2_400)),
    ];
    let mut after = AfterTurn {
        usage_marker: None,
        cache_stable: None,
    };
    let mut skip = false;
    compact_now(
        &mock_model(port),
        &mut history,
        &cfg,
        1_000,
        &mut after,
        &mut |_| {},
        &mut CompactHooks {
            hooks: &hooks,
            skip_round: &mut skip,
            reason: "trigger",
            focus: None,
        },
        &mut None,
    )
    .unwrap();
    server.join().unwrap();
    let frame: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(&log).unwrap().trim()).unwrap();
    assert_eq!(frame["params"]["keep_recent_tokens"], 500);
    assert_eq!(
        frame["params"]["dropped_tool_results"],
        json!([{
            "call_id": "old-call", "tool": "read", "content": "recoverable state"
        }])
    );
    assert!(
        matches!(&history[0], Msg::Summary { text } if text.contains("model summary") && text.contains("keep this state"))
    );
    assert_eq!(history.len(), 2);
    assert!(
        !skip,
        "preservation does not replace the built-in summarizer"
    );
}

/// The empty extension host every inline-server test runs under; shared as
/// one leaked instance since `AgentOptions` borrows it.
fn empty_extensions() -> &'static crate::agent::ext::Extensions {
    static E: std::sync::OnceLock<crate::agent::ext::Extensions> = std::sync::OnceLock::new();
    E.get_or_init(crate::agent::ext::Extensions::empty)
}

/// The options every inline-server test runs with. The loop runs unbounded
/// (bounded shape, guarded by compaction); every mock server here terminates
/// its own run by answering a plain, tool-free round last.
fn test_opts() -> AgentOptions<'static> {
    AgentOptions {
        max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
        max_rounds: None,
        max_tokens: None,
        system: None,
        cwd: std::env::temp_dir(),
        stream: true,
        compact: None,
        reasoning: None,
        hooks: empty_extensions(),
        cache_key: None,
        cache_anchor: None,
        cache_ttl: None,
    }
}

/// `RunCallbacks` over caller-owned update/deny closures (the two cap tests
/// need no steering).
fn deny_callbacks_with<'a>(
    update: &'a mut dyn FnMut(AgentUpdate),
    deny: &'a mut dyn FnMut(ApprovalRequest<'_>) -> ApprovalResponse,
) -> RunCallbacks<'a> {
    RunCallbacks {
        on_update: update,
        on_round_start: Box::leak(Box::new(|| {})),
        on_round_end: Box::leak(Box::new(|_, _| {})),
        on_approval: deny,
        steer: Box::leak(Box::new(|_| SteerResult::Empty)),
        take_effort: None,
    }
}

/// A read-tier no-op tool: the mock servers below answer every round with a
/// call to it, so the loop keeps requesting rounds until its cap stops it.
struct CapProbeTool;

impl tools::Tool for CapProbeTool {
    fn name(&self) -> &str {
        "noop"
    }
    fn tier(&self) -> super::approval::Tier {
        super::approval::Tier::Read
    }
    fn description(&self) -> &str {
        "no-op"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn preview(&self, _args: &serde_json::Value) -> String {
        "noop".into()
    }
    fn execute(
        &self,
        _args: &serde_json::Value,
        _cwd: &std::path::Path,
        _log: &mut dyn FnMut(tools::ToolProgress),
    ) -> tools::ToolOutput {
        tools::ToolOutput::ok("nothing")
    }
}

/// A mock server that answers every request with a tool call (and, when
/// `usage` is given, a usage report on the finish chunk), serving exactly
/// `rounds` connections and then closing the listener.
fn always_tool_call_server(
    listener: std::net::TcpListener,
    rounds: usize,
    usage: Option<(u64, u64)>,
) {
    use std::io::Write;
    for conn in listener.incoming().flatten().take(rounds) {
        let mut c = conn;
        read_request(&mut c);
        let call = serde_json::json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "c1",
                "function": {"name": "noop", "arguments": "{}"}
            }]}}]
        });
        let finish = match usage {
            Some((input, output)) => serde_json::json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": input, "completion_tokens": output}
            }),
            None => serde_json::json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            }),
        };
        let out = format!("data: {call}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        let _ = c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{out}",
                out.len()
            )
            .as_bytes(),
        );
    }
}

/// Callbacks that stay silent and deny every approval. Each call hands back
/// fresh closures (leaked — the test binary is short-lived), so every test
/// borrows its own.
fn deny_callbacks() -> RunCallbacks<'static> {
    RunCallbacks {
        on_update: Box::leak(Box::new(|_| {})),
        on_round_start: Box::leak(Box::new(|| {})),
        on_round_end: Box::leak(Box::new(|_, _| {})),
        on_approval: Box::leak(Box::new(|_| ApprovalResponse::Deny)),
        steer: Box::leak(Box::new(|_| SteerResult::Empty)),
        take_effort: None,
    }
}

/// Read one mock-server request: past the request head plus its
/// content-length body (shared through `core::testutil`).
fn read_request(c: &mut std::net::TcpStream) {
    crate::core::testutil::read_request(c)
}

/// A stream cut after answer text began keeps the partial as a real
/// assistant message and the run continues from it: the next request ends
/// with that message and a continuation note, and the final text is the
/// whole answer.
#[test]
fn a_cut_after_answer_text_continues_from_the_partial_answer() {
    let first = "data: {\"choices\":[{\"delta\":{\"content\":\"partial ans\",\"reasoning_content\":\"plan before answer\"}}]}\n\n".into();
    let second =
        "data: {\"choices\":[{\"delta\":{\"content\":\"wer rests here\"}}]}\n\ndata: [DONE]\n\n"
            .into();
    let (outcome, requests, _) = stream_recovery_fixture(vec![first, second]);
    let outcome = outcome.expect("a cut after answer text must continue, not fail");
    assert_eq!(requests.len(), 2);
    assert_eq!(outcome.final_text, "partial answer rests here");
    let messages = requests[1]["messages"].as_array().unwrap();
    let (kept, note) = (&messages[messages.len() - 2], messages.last().unwrap());
    assert_eq!(kept["role"], "assistant");
    assert_eq!(kept["content"], "partial ans");
    assert_eq!(note["role"], "user");
    assert!(
        note["content"]
            .as_str()
            .unwrap()
            .contains("Continue exactly where"),
        "{note}"
    );
}

/// Run finite SSE responses and inspect the actual next request, including
/// reasoning replay as required by the DeepSeek thinking wire.
fn stream_recovery_fixture(
    bodies: Vec<String>,
) -> (
    Result<AgentOutcome, AgentFailure>,
    Vec<serde_json::Value>,
    usize,
) {
    stream_recovery_fixture_with_kind("openai-compat", bodies)
}

fn stream_recovery_fixture_with_kind(
    kind: &str,
    bodies: Vec<String>,
) -> (
    Result<AgentOutcome, AgentFailure>,
    Vec<serde_json::Value>,
    usize,
) {
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for body in bodies {
            let (mut connection, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut connection);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut request = vec![0; length.expect("request body length")];
            reader.read_exact(&mut request).unwrap();
            requests.push(serde_json::from_slice(&request).unwrap());
            write!(connection, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
        requests
    });
    let mut model = mock_model(port);
    model.kind = kind.into();
    if kind == "openai-compat" {
        model
            .options
            .push(("replay_reasoning".into(), "true".into()));
    }
    let executed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(ProbeTool(executed.clone()))];
    let opts = test_opts();
    let result = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    );
    let requests = server.join().unwrap();
    let count = executed.lock().unwrap().len();
    (result, requests, count)
}

#[test]
fn thinking_exhausting_the_output_budget_stops_without_another_request() {
    let body = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"still thinking\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":4096}}\n\ndata: [DONE]\n\n";
    let (result, requests, executed) = stream_recovery_fixture(vec![body.into()]);
    let failure = result.err().expect("thinking without an answer must fail");
    assert_eq!(requests.len(), 1);
    assert_eq!(executed, 0);
    assert!(failure.message.contains("output token limit"));
    assert!(
        matches!(&failure.history[1], Msg::Assistant { reasoning: Some(text), .. } if text == "still thinking")
    );
    assert_eq!(failure.round_start, failure.history.len());
    assert!(
        failure.usage.is_none(),
        "completed round usage was already reported"
    );
}

#[test]
fn a_length_stop_with_text_does_not_invent_a_continuation_request() {
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial answer\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
    let (result, requests, _) = stream_recovery_fixture(vec![body.into()]);
    let failure = result.err().expect("truncation must be visible");
    assert!(failure.message.contains("output token limit"));
    assert_eq!(requests.len(), 1);
    assert_eq!(failure.final_text, "partial answer");
}

#[test]
fn a_reasoning_only_drop_is_resent_without_the_partial_thinking() {
    let first =
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"unfinished plan\"}}]}\n\n".into();
    let second = "data: {\"choices\":[{\"delta\":{\"content\":\"fresh answer\"}}]}\n\n\
                        data: [DONE]\n\n"
        .into();
    let (outcome, requests, executed) = stream_recovery_fixture(vec![first, second]);
    let outcome = outcome.expect("a cut during thinking must be resent, not fatal");
    assert_eq!(requests.len(), 2);
    assert_eq!(executed, 0);
    assert_eq!(outcome.final_text, "fresh answer");
    // the discarded thinking is not replayed: the second request is the
    // first one again, exactly as it stood
    assert_eq!(requests[0]["messages"], requests[1]["messages"]);
}

/// The gateway cuts the reasoning stream mid-body (the `stream: Peer
/// disconnected` shape): two resends, then the last thinking is kept and
/// the failure names what to do about it.
#[test]
fn a_reasoning_only_cut_stops_resending_at_two_and_keeps_the_last_thinking() {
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
            // a content-length past what is sent, then the socket closes:
            // the body ends before its framing does
            let body = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":\"plan {n}\"}}}}]}}\n\n"
            );
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                body.len() + 40
            );
            if n == 2 {
                break;
            }
        }
    });
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let opts = test_opts();
    let mut recovered = Vec::new();
    let mut update = |event| {
        if let AgentUpdate::StreamRecovered { chars, .. } = event {
            recovered.push(chars);
        }
    };
    let failure = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut |_: ApprovalRequest<'_>| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .err()
    .expect("two resends, then the cut is surfaced");
    server.join().unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(recovered, vec![6, 6], "each resend discarded its thinking");
    assert!(
        failure.message.starts_with("stream: ")
            && failure
                .message
                .contains("partial output kept; send `continue` to resume"),
        "{}",
        failure.message
    );
    assert!(
        matches!(&failure.history[1], Msg::Assistant { reasoning: Some(text), .. } if text == "plan 2")
    );
}

#[test]
fn tools_from_a_dropped_stream_are_never_executed() {
    // a fatal error inside the same stream keeps the interrupted call as a
    // recorded, never-executed tool result
    let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"pending","function":{"name":"probe","arguments":"{\"unfinished\":"}}]}}]});
    let body =
        format!("data: {chunk}\n\ndata: {{\"error\":{{\"message\":\"provider refused\"}}}}\n\n");
    let (result, requests, executed) = stream_recovery_fixture(vec![body]);
    let outcome = result.err().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(executed, 0);
    assert!(
        matches!(&outcome.history[2], Msg::ToolResult { call_id, error: Some(crate::providers::ToolError::Interrupted), .. } if call_id == "pending")
    );
    assert!(
        matches!(&outcome.history[2], Msg::ToolResult { content, .. } if content.contains("not executed"))
    );
}

/// A cut inside a tool call's arguments has shown nothing a replay could
/// duplicate (a call is only displayed once complete): the request is resent
/// unchanged and the fragments never run.
#[test]
fn a_cut_inside_tool_call_arguments_is_resent_without_the_fragments() {
    let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"pending","function":{"name":"probe","arguments":"{\"unfinished\":"}}]}}]});
    let retry =
        "data: {\"choices\":[{\"delta\":{\"content\":\"fresh answer\"}}]}\n\ndata: [DONE]\n\n";
    let (outcome, requests, executed) =
        stream_recovery_fixture(vec![format!("data: {chunk}\n\n"), retry.into()]);
    let outcome = outcome.expect("a cut inside a tool call is resent");
    assert_eq!(executed, 0);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["messages"], requests[1]["messages"]);
    assert_eq!(outcome.final_text, "fresh answer");
}

/// A gateway that keeps cutting after answer text gets two automatic
/// continuations; the third cut surfaces with every kept partial and the
/// whole answer so far as the final text.
#[test]
fn partial_continuations_stop_at_two_and_surface_the_last_cut() {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits2 = hits.clone();
    let server = std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut c = conn;
            read_request(&mut c);
            // the `stream: Peer disconnected` shape: a content-length past
            // what is sent, then the socket closes
            let body =
                format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"part {n} \"}}}}]}}\n\n");
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                body.len() + 40
            );
            if n == 2 {
                break;
            }
        }
    });
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let opts = test_opts();
    let mut continued = Vec::new();
    let mut update = |event| {
        if let AgentUpdate::StreamContinued { chars, .. } = event {
            continued.push(chars);
        }
    };
    let failure = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut |_: ApprovalRequest<'_>| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .err()
    .expect("two continuations, then the cut is surfaced");
    server.join().unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(continued, vec![7, 7], "each continuation kept its partial");
    assert_eq!(failure.final_text, "part 0 part 1 part 2 ");
    assert!(
        failure.message.starts_with("stream: ")
            && failure
                .message
                .contains("partial output kept; send `continue` to resume"),
        "{}",
        failure.message
    );
    assert_eq!(failure.history.len(), 6, "{:?}", failure.history);
    assert!(matches!(
        &failure.history[5],
        Msg::Assistant { text, tool_calls, .. } if text == "part 2 " && tool_calls.is_empty()
    ));
    assert!(matches!(
        &failure.history[4],
        Msg::User { text, .. } if text.contains("Continue exactly where")
    ));
}

#[test]
fn a_fatal_stream_error_keeps_the_partial_text_in_the_failure() {
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\",\"reasoning_content\":\"plan\"}}]}\n\ndata: {\"error\":{\"message\":\"provider refused\"}}\n\n".into();
    let (result, requests, _) = stream_recovery_fixture(vec![body]);
    let failure = result.err().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(failure.message, "provider refused");
    assert_eq!(failure.final_text, "partial");
    assert!(
        matches!(&failure.history[1], Msg::Assistant { reasoning: Some(text), .. } if text == "plan")
    );
}

#[test]
fn a_failure_before_output_still_keeps_the_user_prompt() {
    let body = "data: {\"error\":{\"message\":\"provider refused\"}}\n\n".into();
    let (result, _, _) = stream_recovery_fixture(vec![body]);
    assert_eq!(result.err().unwrap().history, vec![Msg::user("go")]);
}

#[test]
fn a_failed_stream_retains_reported_usage() {
    let chunk = json!({"usage":{"prompt_tokens":40,"completion_tokens":5,"prompt_cache_hit_tokens":6},"choices":[{"delta":{"content":"partial"}}]});
    let body = format!("data: {chunk}\n\ndata: {{\"error\":{{\"message\":\"failed\"}}}}\n\n");
    let (result, _, _) = stream_recovery_fixture(vec![body]);
    let usage = result.err().unwrap().usage.unwrap();
    assert_eq!((usage.input, usage.output, usage.cached), (40, 5, 6));
}

/// A length-stopped response never runs its tool calls: streamed arguments
/// are salvaged JSON that may be silently incomplete, so every call in the
/// message fails with the re-issue message and the model goes another round.
#[test]
fn a_length_stopped_round_fails_its_tool_calls_with_the_reissue_message() {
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
            if n == 0 {
                let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"path\\\":\\\".\\\"}\"}}]}}]}\n\n\
                            data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
                            data: [DONE]\n\n";
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else {
                let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n\
                            data: [DONE]\n\n";
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                break;
            }
        }
    });
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let opts = test_opts();
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the run continues past the truncated round");
    server.join().unwrap();
    assert_eq!(outcome.final_text, "done");
    let (name, content) = outcome
        .history
        .iter()
        .find_map(|m| match m {
            Msg::ToolResult { name, content, .. } => Some((name, content)),
            _ => None,
        })
        .expect("the truncated round must leave an error tool result");
    assert_eq!(name, "ls");
    assert!(content.contains("arguments may be truncated"), "{content}");
    assert!(
        content.contains("Re-issue the tool call with complete arguments"),
        "{content}"
    );
}

/// A provider refusing a prompt for not fitting its window is answered with a
/// forced compaction below the cut and a retry — the run survives the wall it
/// could not see (the window is not known here, so the refusal is the only
/// signal there is).
#[test]
fn a_refused_prompt_forces_a_compaction_and_the_round_is_retried() {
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
            if n == 0 {
                let body =
                    r#"{"error":{"message":"This model's maximum context length is 4096 tokens"}}"#;
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else {
                let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n\
                            data: [DONE]\n\n";
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        }
    });
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let mut opts = test_opts();
    // the window is exactly what is not known here: nothing is configured
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: Some(0),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    });
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("the long task"), Msg::user("more")],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the refusal must be answered with a compaction, not an error");
    // the mock keeps accepting, so the thread is left to the process exit
    drop(server);
    let hits = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        hits >= 3,
        "the refusal, a summary of what it refused, then the retry: {hits} requests"
    );
    assert!(
        matches!(outcome.history.first(), Some(Msg::Summary { .. })),
        "the prefix below the cut became a summary"
    );
    assert_eq!(outcome.final_text, "ok");
}

/// A model whose `context_window` is recorded compacts against the window: a
/// seed over the anchored trigger is summarized *before* the
/// first request of the task goes out, so a resumed over-window thread never
/// sends its raw history once.
#[test]
fn a_known_window_compacts_before_the_first_request() {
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
            // n=0 is the summarizer (forced by the pre-request check), n=1 the
            // first real round
            let content = if n == 0 { "compressed" } else { "ok" };
            let body = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\n\
                 data: [DONE]\n\n"
            );
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    let mut model = mock_model(port);
    model.context_window = Some(5_000);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: Some(64_000),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    });
    // 5k window minus the default 15% reserve anchors the trigger at 4250;
    // a seed of ~5000 tokens is over it, so the first request already sees a
    // summary
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("the task"), Msg::user("x".repeat(20_000))],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the pre-request compaction must succeed");
    drop(server);
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one summary, then the first request"
    );
    assert!(
        matches!(outcome.history.first(), Some(Msg::Summary { .. })),
        "the over-window seed was summarized before the first request"
    );
    assert_eq!(outcome.final_text, "ok");
}

/// Background pre-summary starts before the trigger and is reused at the
/// compaction check, so the next model round does not wait for another
/// summarizer request.
#[test]
fn background_compaction_summary_is_reused_when_due() {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let summaries = std::sync::Arc::new(AtomicUsize::new(0));
    let mains = std::sync::Arc::new(AtomicUsize::new(0));
    let stop2 = stop.clone();
    let summaries2 = summaries.clone();
    let mains2 = mains.clone();
    let summaries_done = std::sync::Arc::new(AtomicUsize::new(0));
    let summaries_done2 = summaries_done.clone();
    let server = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            let (mut c, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let summaries = summaries2.clone();
            let mains = mains2.clone();
            let summaries_done = summaries_done2.clone();
            std::thread::spawn(move || {
                let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = c.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= head_end + 4 + len {
                            break String::from_utf8_lossy(&raw[head_end + 4..head_end + 4 + len])
                                .into_owned();
                        }
                    }
                };
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let messages = parsed["messages"].as_array().cloned().unwrap_or_default();
                let is_summary = messages
                    .first()
                    .and_then(|m| m["content"].as_str())
                    .is_some_and(|c| c.contains("context summarization assistant"));
                let payload = if is_summary {
                    summaries.fetch_add(1, Ordering::SeqCst);
                    let chunk = json!({"choices":[{"index":0,"delta":{"content":"SUMMARY"}}]});
                    let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                    format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                } else {
                    // the first main round must not outrun the background
                    // summarizer on a loaded runner: hold it until the summary
                    // response is on the wire, then give the worker a moment
                    // to hand its result to the loop
                    if mains.load(Ordering::SeqCst) == 0 {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while summaries_done.load(Ordering::SeqCst) == 0
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    let round = mains.fetch_add(1, Ordering::SeqCst);
                    if round == 0 {
                        let call = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                            "index":0,"id":"c1","function":{"name":"noop","arguments":"{}"}
                        }]}}]});
                        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
                        format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                    } else {
                        let chunk = json!({"choices":[{"index":0,"delta":{"content":"ok"}}]});
                        let end =
                            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                    }
                };
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{payload}",
                        payload.len()
                    )
                    .as_bytes(),
                );
                if is_summary {
                    summaries_done.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    let mut model = mock_model(port);
    model.context_window = Some(10_000);
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(CapProbeTool)];
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: None,
        keep_recent_tokens: 0,
        buffer: None,
        background: true,
    });
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("old task"), Msg::user("x".repeat(33_600))],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("background summary should feed the compaction");
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert_eq!(outcome.final_text, "ok");
    assert_eq!(
        summaries.load(Ordering::SeqCst),
        1,
        "the prepared summary is reused instead of synchronously summarizing again"
    );
    assert_eq!(mains.load(Ordering::SeqCst), 2);
    assert!(
        matches!(outcome.history.first(), Some(Msg::Summary { text }) if text == "SUMMARY"),
        "{:?}",
        outcome.history.first()
    );
}

/// A `compact` subscriber's replacement ends the task: the seed is rebuilt
/// around the extension's summary, the flag round never calls the model, and
/// the verdict is the final text.
#[cfg(unix)]
#[test]
fn an_extension_compaction_replaces_the_builtin_and_ends_the_task() {
    // n=0 would be the summarizer; it must never be hit because the
    // extension answers the compact event instead
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        use std::io::Write as _;
        for conn in listener.incoming().flatten() {
            let mut c = conn;
            read_request(&mut c);
            let _ =
                c.write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\n\r\n{}");
        }
    });
    let ext_host =
        crate::agent::ext::tests::compact_stub_host("replacement summary\nverdict: done");
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let mut opts = AgentOptions {
        hooks: &ext_host,
        ..test_opts()
    };
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: Some(1000),
        keep_recent_tokens: 500,
        buffer: None,
        background: false,
    });
    // the ending round boundary is what turn persistence writes, so it must
    // carry the whole rebuilt history (the summary plus the kept tail), not
    // just its last message
    let mut rounds: Vec<Vec<Msg>> = Vec::new();
    let mut on_round_end = |messages: &[Msg], _: Option<Usage>| {
        rounds.push(messages.to_vec());
    };
    let mut on_update = |_| {};
    let outcome = run_agent(
        RunRequest {
            model: &mock_model(port),
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("the task"), Msg::user("x".repeat(20_000))],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut on_update,
            on_round_start: &mut || {},
            on_round_end: &mut on_round_end,
            on_approval: &mut |_| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("the extension compaction must succeed");
    drop(server);
    assert_eq!(
        outcome.final_text, "replacement summary\nverdict: done",
        "the replacement summary is the last word"
    );
    assert!(
        matches!(outcome.history.first(), Some(Msg::Summary { text }) if text.contains("replacement summary"))
    );
    assert_eq!(outcome.history.len(), 2, "the summary plus the kept tail");
    assert!(
        matches!(&outcome.history[1], Msg::User { text, .. } if text.starts_with('x')),
        "the kept tail survives the fold in memory"
    );
    let stored = rounds.last().expect("the ending round boundary");
    assert_eq!(
        stored.len(),
        2,
        "the ending round boundary carries the whole rebuilt history"
    );
    assert!(matches!(stored.first(), Some(Msg::Summary { .. })));
    assert!(!outcome.interrupted);
}

/// A gateway that reports usage past the known window without a 400 (z.ai's
/// silent swallow) is answered with a forced compaction and retry, exactly like
/// an outright refusal — the run must not quietly carry on over its window.
#[test]
fn a_silent_overflow_forces_a_compaction_and_the_round_is_retried() {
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
            if n == 0 {
                // a successful round that still reports 50000 input tokens —
                // past the 20000 window it ran under, with no refusal
                let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n\
                            data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                            data: {\"usage\":{\"prompt_tokens\":50000,\"completion_tokens\":5}}\n\n\
                            data: [DONE]\n\n";
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else {
                // n=1 is the summarizer; n=2 is the retried round
                let content = if n == 1 { "compressed" } else { "ok" };
                let body = format!(
                    "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\n\
                     data: [DONE]\n\n"
                );
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        }
    });
    let mut model = mock_model(port);
    model.context_window = Some(20_000);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: Some(64_000),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    });
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("the task"), Msg::user("more")],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the silent overflow must be answered with a compaction, not a drift");
    drop(server);
    assert!(
        hits.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "the overflow round, a summary of it, then the retry"
    );
    assert!(
        matches!(outcome.history.first(), Some(Msg::Summary { .. })),
        "the prefix below the cut became a summary"
    );
    assert_eq!(outcome.final_text, "ok");
}

/// A mock SSE server that cuts the first connection before any content
/// arrives at all (no [DONE], no delta): the round produced nothing, so a
/// resend cannot duplicate anything on screen and the run must retry instead
/// of dying with the truncation error.
#[test]
fn a_stream_cut_before_any_output_is_resent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits2 = hits.clone();
    let server = std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut c = conn;
            // read past the request head + body (content-length)
            read_request(&mut c);
            use std::io::Write as _;
            if n == 0 {
                // headers, then the connection dies before one data event
                let _ = c.write_all(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n".as_bytes(),
                );
                drop(c);
            } else {
                let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"fresh answer\"}}]}\n\n\
                            data: [DONE]\n\n";
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                break;
            }
        }
    });

    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let opts = test_opts();
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("an empty drop must be resent, not fatal");
    server.join().unwrap();
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "exactly one resend"
    );
    assert_eq!(outcome.final_text, "fresh answer");
    assert_eq!(outcome.history.len(), 2, "prompt, answer — no ghost turns");
}

/// A read-tier probe that records the thread it ran on, so a batched
/// read-only turn can be shown to execute off the calling thread.
struct ProbeTool(std::sync::Arc<std::sync::Mutex<Vec<std::thread::ThreadId>>>);
impl tools::Tool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }
    fn tier(&self) -> super::approval::Tier {
        super::approval::Tier::Read
    }
    fn description(&self) -> &str {
        "probe"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }
    fn preview(&self, _args: &serde_json::Value) -> String {
        "probe".into()
    }
    fn execute(
        &self,
        _args: &serde_json::Value,
        _cwd: &std::path::Path,
        _log: &mut dyn FnMut(tools::ToolProgress),
    ) -> tools::ToolOutput {
        self.0.lock().unwrap().push(std::thread::current().id());
        tools::ToolOutput::ok("probed")
    }
}

/// Two read-only calls in one assistant message run on scope threads
/// (not the caller's) and their results still land in call order.
#[test]
fn batched_readonly_calls_run_off_the_calling_thread_in_order() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for (n, conn) in listener.incoming().flatten().enumerate() {
            let mut c = conn;
            read_request(&mut c);
            let body = if n == 0 {
                let first = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"c1","function":{"name":"probe","arguments":"{}"}},
                    {"index":1,"id":"c2","function":{"name":"probe","arguments":"{}"}}
                ]}}]})
                .to_string();
                format!(
                    "data: {first}\n\n\
                     data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
                     data: [DONE]\n\n"
                )
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n\
                 data: [DONE]\n\n"
                    .to_string()
            };
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            if n >= 1 {
                break;
            }
        }
    });
    use std::io::Write as _;

    let model = mock_model(port);
    let threads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(ProbeTool(threads.clone()))];
    let opts = test_opts();
    let caller = std::thread::current().id();
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("a batched read-only turn is not a failure");
    server.join().unwrap();
    assert_eq!(outcome.final_text, "done");
    // both calls ran, each on its own scope thread — never the caller's
    let ids = threads.lock().unwrap().clone();
    assert_eq!(ids.len(), 2, "both calls executed");
    assert!(
        ids.iter().all(|id| *id != caller),
        "read-only calls must not run on the calling thread"
    );
    assert_ne!(ids[0], ids[1], "the two calls ran concurrently");
    // results stay in call order
    let results: Vec<(&str, &str)> = outcome
        .history
        .iter()
        .filter_map(|m| match m {
            Msg::ToolResult {
                call_id, content, ..
            } => Some((call_id.as_str(), content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(results, [("c1", "probed"), ("c2", "probed")]);
}

/// The marker prices the covered prefix at the provider's reported count and
/// only the tail at the chars/4 estimate: the number the compaction gate acts
/// on must be the reported total, not a chars/4 rescan of history the provider
/// already counted.
#[test]
fn the_usage_marker_total_reaches_the_compaction_gate() {
    let history = vec![Msg::user("hi"), Msg::user("there")];
    let marker = Some((
        history.len(),
        Usage {
            input: 7_000,
            output: 0,
            cached: 0,
            cached_write: 0,
        },
    ));
    let used = compact::estimate_tokens(&history, marker);
    assert_eq!(used, 7_000, "the marker's reported total must survive");
    assert!(compact::should_compact(used, 7_000));
    assert!(!compact::should_compact(used, 7_001));
}

/// The marker must cover the assistant the round just pushed: the provider
/// already billed its output tokens, so pricing the same message again at
/// chars/4 inflates the estimate and folds a session that still fits. The
/// marker is only observable through the gate, so a tool round is the shortest
/// run that reaches a second gate carrying a large assistant message.
#[test]
fn the_usage_marker_does_not_reprice_the_assistant_it_just_counted() {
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
            let body = if n == 0 {
                // one long assistant text plus a read call; the usage report
                // (500 tokens) covers all of it, so the next gate must not
                // add the text back at chars/4
                let text = "a".repeat(3_000);
                format!(
                    "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c1\",\"function\":{{\"name\":\"read\",\"arguments\":\"{{\\\"path\\\":\\\"/nonexistent-yak\\\"}}\"}}}}]}}}}]}}\n\n\
data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
data: {{\"usage\":{{\"prompt_tokens\":400,\"completion_tokens\":100}}}}\n\n\
data: [DONE]\n\n"
                )
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n"
                    .to_string()
            };
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    let model = mock_model(port);
    let tools = tools::builtin_tools();
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: Some(1_000),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    });
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the run completes without a spurious compaction");
    drop(server);
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the tool round then the answer; an off-by-one marker folds in between"
    );
    assert!(
        !matches!(outcome.history.first(), Some(Msg::Summary { .. })),
        "the session still fit its trigger, so nothing folded"
    );
}

/// A resident gate: `"gate": true` in the initialize reply, an `allow` for
/// every tool_call except bash (which asks with a matched pattern), and every
/// observational event logged.
#[cfg(unix)]
fn gate_stub(name: &str, events: &[&str], log: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let advertised = serde_json::to_string(events).unwrap();
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":{advertised},"gate":true}}}}\n' "$id" ;;
    *'"event"'*tool_call*)
      case "$line" in
        *'"bash"'*) printf '{{"id":%s,"result":{{"decision":"ask","reason":"gated","pattern":"rm"}}}}\n' "$id" ;;
        *) printf '{{"id":%s,"result":{{"decision":"allow"}}}}\n' "$id" ;;
      esac ;;
    *'"event"'*) printf '%s\n' "$line" >> '{log}' ; printf '{{"id":%s,"result":null}}\n' "$id" ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        advertised = advertised,
        log = log.display()
    );
    let dir = crate::core::testutil::scratch_dir("approval-event");
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A model that batches one read (auto-allowed) with one bash `rm` call
/// (a gate ask, so a prompt) in round one, then answers "done".
#[cfg(unix)]
fn serve_read_then_rm_then_done(listener: std::net::TcpListener) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::io::Write as _;
        for (n, conn) in listener.incoming().flatten().enumerate() {
            let mut c = conn;
            read_request(&mut c);
            let body = if n == 0 {
                let calls = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\":\"x\"}"}},
                    {"index":1,"id":"c2","function":{"name":"bash","arguments":"{\"command\":\"rm /tmp/nowhere\"}"}}
                ]}}]})
                .to_string();
                format!(
                    "data: {calls}\n\n\
                     data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
                     data: [DONE]\n\n"
                )
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n\
                 data: [DONE]\n\n"
                    .to_string()
            };
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            if n >= 1 {
                break;
            }
        }
    })
}

/// A resident extension subscribed to `approval` hears every ask about to
/// surface — tool, preview, matched pattern — before the prompt blocks (the
/// desktop-notification enabler); the auto-allowed read in the same batch
/// fires nothing.
#[test]
#[cfg(unix)]
fn an_approval_ask_reaches_a_subscribed_extension_and_auto_allows_stay_silent() {
    let dir = crate::core::testutil::scratch_dir("approval-event");
    let log = dir.join("seen.jsonl");
    let host = Extensions {
        model: crate::agent::ext::empty_model_cell(),
        context: crate::agent::ext::test_host_context(),
        exts: vec![crate::agent::ext::tests::connect_stub(&gate_stub(
            "approvals",
            &["approval", "tool_call"],
            &log,
        ))],
        script_tools: Vec::new(),
    };
    assert!(host.subscribes("approval"));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = serve_read_then_rm_then_done(listener);
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = tools::builtin_tools();
    let mut opts = test_opts();
    opts.hooks = &host;
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut |_| {},
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut |_| ApprovalResponse::Allow,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("the ask is answered by the callback");
    server.join().unwrap();
    assert_eq!(outcome.final_text, "done");

    let seen = std::fs::read_to_string(&log).unwrap();
    let events: Vec<serde_json::Value> = seen
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["params"].clone()
        })
        .collect();
    assert_eq!(events.len(), 1, "exactly the bash ask fired: {seen}");
    assert_eq!(events[0]["tool"], "bash");
    assert_eq!(events[0]["pattern"], "rm");
    assert!(
        events[0]["preview"].as_str().unwrap_or("").contains("rm"),
        "the preview names the command"
    );
}

/// A host with no `approval` subscriber sends no frame: `subscribes` gates
/// the payload build, so the quiet path costs nothing.
#[test]
fn an_unsubscribed_host_never_builds_approval_frames() {
    assert!(!empty_extensions().subscribes("approval"));
    assert!(!empty_extensions().subscribes("agent_end"));
}

/// `/compact` folds the seed on demand: the summarizer is called whatever the
/// trigger says, and the instructions ride into its prompt as the focus.
#[test]
fn manual_compaction_folds_the_seed_with_the_focus() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        for conn in listener.incoming().flatten() {
            let mut c = conn;
            let mut reader = BufReader::new(c.try_clone().unwrap());
            let mut head = String::new();
            let mut length = 0usize;
            for _ in 0..16 {
                head.clear();
                if reader.read_line(&mut head).unwrap() == 0 {
                    break;
                }
                if let Some(v) = head
                    .strip_prefix("content-length:")
                    .map(str::trim)
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    length = v;
                }
                if head == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            use std::io::Read as _;
            let _ = reader.read_exact(&mut body);
            seen2
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).to_string());
            let out = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"the summary\"}}]}\n\n\
                       data: [DONE]\n\n";
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{out}",
                    out.len()
                )
                .as_bytes(),
            );
            // the run settles on the second round: stop serving so `join`
            // below can return (the pattern every mock here follows)
            if seen2.lock().unwrap().len() >= 2 {
                break;
            }
        }
    });
    let model = mock_model(port);
    let opts = test_opts();
    let cfg = compact::CompactConfig {
        trigger_tokens: Some(0),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    };
    let mut history = vec![Msg::user("the task"), Msg::user("x".repeat(20))];
    let mut updates = Vec::new();
    {
        let mut push = |u: AgentUpdate| updates.push(u);
        let removed = crate::agent::compact_manual(
            &model,
            &mut history,
            &cfg,
            Some("keep the file names"),
            &opts,
            &mut push,
        )
        .expect("the manual compaction runs");
        assert_eq!(removed, 1, "the prefix folded below the summary");
    }
    assert!(
        matches!(history.first(), Some(Msg::Summary { text }) if text.contains("the summary")),
        "the prefix became the summary"
    );
    assert_eq!(history.len(), 2, "the summary plus the kept tail");
    let bodies = seen.lock().unwrap();
    assert!(
        bodies[0].contains("Additional focus: keep the file names"),
        "the focus rode into the summarizer prompt"
    );
    assert!(
        updates
            .iter()
            .any(|u| matches!(u, AgentUpdate::Compacted { .. })),
        "the fold reported itself"
    );
}

/// A seed that is only a summary is already compacted: a second fold would
/// summarize the summary, so it refuses instead.
#[test]
fn manual_compaction_refuses_an_already_compacted_seed() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut c = conn;
            read_request(&mut c);
            let _ = std::io::Write::write_all(
                &mut c,
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\n\r\n{}",
            );
        }
    });
    let model = mock_model(port);
    let opts = test_opts();
    let cfg = compact::CompactConfig {
        trigger_tokens: None,
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    };
    let mut history = vec![Msg::Summary {
        text: "already folded".to_string(),
    }];
    let err = crate::agent::compact_manual(&model, &mut history, &cfg, None, &opts, &mut |_| {})
        .expect_err("nothing is left to fold");
    assert_eq!(
        err,
        "no turn boundary can be dropped without orphaning a tool result"
    );
}

/// The extension `compact` event carries the manual reason and the
/// instructions, so a replacement compaction covers `/compact` too.
#[cfg(unix)]
#[test]
fn manual_compaction_reaches_the_extension_with_instructions() {
    let ext_host = crate::agent::ext::tests::compact_stub_host("focused replacement");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut c = conn;
            read_request(&mut c);
            let _ = std::io::Write::write_all(
                &mut c,
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\n\r\n{}",
            );
        }
    });
    let model = mock_model(port);
    let mut opts = test_opts();
    opts.hooks = &ext_host;
    let cfg = compact::CompactConfig {
        trigger_tokens: Some(0),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    };
    let mut history = vec![Msg::user("the task"), Msg::user("y".repeat(20))];
    let removed = crate::agent::compact_manual(
        &model,
        &mut history,
        &cfg,
        Some("keep the error codes"),
        &opts,
        &mut |_| {},
    )
    .expect("the extension answered the compact event");
    assert_eq!(removed, 1);
    assert!(
        matches!(history.first(), Some(Msg::Summary { text }) if text == "focused replacement"),
        "the extension's summary replaced the prefix"
    );
}

#[test]
fn an_unknown_provider_fails_without_stream_recovery() {
    let mut model = mock_model(9);
    model.kind = "unknown-wire".into();
    let opts = test_opts();
    let mut recovered = 0;
    let mut update = |event| {
        if matches!(event, AgentUpdate::StreamRecovered { .. }) {
            recovered += 1;
        }
    };
    let mut deny = |_: ApprovalRequest<'_>| ApprovalResponse::Deny;
    let result = run_agent(
        RunRequest {
            model: &model,
            tools: &[],
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    );
    let error = match result {
        Ok(_) => panic!("unknown provider must fail"),
        Err(error) => error,
    };
    assert_eq!(error.message, "Unknown provider kind: unknown-wire");
    assert_eq!(recovered, 0);
}

/// A steering message handed back after a tool round becomes the next
/// round's prompt: the model sees it after its tool calls, before the next
/// request — never spliced into a round in flight. A supplement arriving
/// during a tool-free answer also continues the same run.
#[test]
fn a_steered_message_runs_as_the_next_rounds_prompt() {
    use std::io::{Read, Write};
    // one request per connection, like every mock here: read the head and
    // body, remember the body, answer with the scripted round
    let read_and_body = |c: &mut std::net::TcpStream| -> String {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if c.read(&mut byte).unwrap_or(0) == 0 {
                break;
            }
            buf.push(byte[0]);
            let Some(i) = buf.windows(4).rposition(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if buf.len() - i - 4 >= len {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        text.split("\r\n\r\n").nth(1).unwrap_or("").to_string()
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let server = std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut c = conn;
            let body = read_and_body(&mut c);
            seen2.lock().unwrap().push(body);
            // The first response calls a tool; the next responses answer
            // directly, testing steering at both kinds of round boundary.
            let out = if seen2.lock().unwrap().len() == 1 {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"noop\",\"arguments\":\"{}\"}}]}}]}\n\n\
                 data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
                 data: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"steered done\"}}]}\n\n\
                 data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n"
            };
            let _ = c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{out}",
                    out.len()
                )
                .as_bytes(),
            );
            // The run settles only after both supplements are delivered.
            if seen2.lock().unwrap().len() >= 3 {
                break;
            }
        }
    });
    let model = mock_model(port);
    // the no-op read-tier tool every steered round calls
    struct Noop;
    impl tools::Tool for Noop {
        fn name(&self) -> &str {
            "noop"
        }
        fn tier(&self) -> super::approval::Tier {
            super::approval::Tier::Read
        }
        fn description(&self) -> &str {
            "no-op"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn preview(&self, _args: &serde_json::Value) -> String {
            "noop".into()
        }
        fn execute(
            &self,
            _args: &serde_json::Value,
            _cwd: &std::path::Path,
            _log: &mut dyn FnMut(tools::ToolProgress),
        ) -> tools::ToolOutput {
            tools::ToolOutput::ok("nothing")
        }
    }
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(Noop)];
    let mut opts = test_opts();
    opts.reasoning = Some("high".into());
    let completed = std::cell::Cell::new(0);
    let mut delivered = 0;
    let mut steer = |point| {
        if point == SteerPoint::Probe || completed.get() <= delivered || delivered >= 2 {
            return SteerResult::Empty;
        }
        delivered += 1;
        let text = ["and now this", "one more supplement"][delivered - 1];
        SteerResult::Messages(vec![(text.to_string(), Vec::new())])
    };
    let mut update = |_: AgentUpdate| {};
    let mut deny = |_: ApprovalRequest<'_>| ApprovalResponse::Deny;
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "first",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| completed.set(completed.get() + 1),
            on_approval: &mut deny,
            steer: &mut steer,
            take_effort: Some(&mut || match completed.get() {
                1 => Some(Some("low".into())),
                2 => Some(None),
                _ => None,
            }),
        },
    )
    .expect("the steered run completes");
    let prompts = seen.lock().unwrap().clone();
    assert_eq!(
        prompts.len(),
        3,
        "both supplements must drive requests within the same task: {prompts:?}"
    );
    assert!(prompts[1].contains("and now this"), "{prompts:?}");
    assert!(prompts[2].contains("one more supplement"), "{prompts:?}");
    let bodies: Vec<serde_json::Value> = prompts
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .collect();
    assert_eq!(bodies[0]["reasoning_effort"], "high");
    assert_eq!(bodies[1]["reasoning_effort"], "low");
    assert!(bodies[2].get("reasoning_effort").is_none());
    // all user messages are in the final history, in order
    let texts: Vec<&str> = outcome
        .history
        .iter()
        .filter_map(|m| match m {
            Msg::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["first", "and now this", "one more supplement"]);
    server.join().unwrap();
}

/// Serve each body in order on its own connection and return every request
/// body the running agent sent, parsed as JSON. The test settles the run by
/// scripting a tool-free final round, as the other inline mocks do.
#[cfg(unix)]
fn capture_sse_bodies(
    bodies: Vec<String>,
) -> (u16, std::thread::JoinHandle<Vec<serde_json::Value>>) {
    use std::io::{BufRead, Read, Write};
    use std::time::{Duration, Instant};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        for body in bodies {
            let (mut connection, _) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "the agent never sent the expected request"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("mock server accept failed: {e}"),
                }
            };
            connection.set_nonblocking(false).unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&mut connection);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut request = vec![0; length.expect("request body length")];
            reader.read_exact(&mut request).unwrap();
            requests.push(serde_json::from_slice(&request).unwrap());
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    (port, server)
}

/// The user-role texts in an openai-compat request body, in order.
#[cfg(unix)]
fn request_user_texts(body: &serde_json::Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|m| m["role"] == "user")
                .filter_map(|m| m["content"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A host whose only resident contributes `context` on `before_request`.
#[cfg(unix)]
fn context_host(name: &str, context: &str) -> Extensions {
    Extensions {
        model: crate::agent::ext::empty_model_cell(),
        context: crate::agent::ext::test_host_context(),
        exts: vec![crate::agent::ext::tests::connect_stub(
            &crate::agent::ext::tests::before_request_stub(name, context),
        )],
        script_tools: Vec::new(),
    }
}

/// The first request carries the extension block appended to the user's text,
/// and that combined text is what the round boundary persists.
#[test]
#[cfg(unix)]
fn before_request_context_rides_the_first_request_and_persisted_history() {
    let context = "remember the failing gate";
    let host = context_host("ctx", context);
    let expected = format!("go\n\n[Extension context: ctx]\n{context}");
    let (port, server) = capture_sse_bodies(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n\
         data: [DONE]\n\n"
            .to_string(),
    ]);
    let model = mock_model(port);
    let opts = AgentOptions {
        hooks: &host,
        ..test_opts()
    };
    let mut rounds: Vec<Vec<Msg>> = Vec::new();
    let mut on_round_end = |messages: &[Msg], _: Option<Usage>| {
        rounds.push(messages.to_vec());
    };
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &[],
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut |_| {},
            on_round_start: &mut || {},
            on_round_end: &mut on_round_end,
            on_approval: &mut |_| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("the run completes");
    let requests = server.join().unwrap();

    assert_eq!(
        request_user_texts(&requests[0]),
        [expected.as_str()],
        "the outgoing prompt carries the block exactly once"
    );
    assert_eq!(rounds.len(), 1);
    assert_eq!(
        rounds[0], outcome.history,
        "the persisted round is the same combined conversation"
    );
    assert_eq!(
        outcome.history.first(),
        Some(&Msg::user(expected)),
        "the combined user text is what the outcome carries"
    );
}

/// A tool continuation has no pending user message, so the block becomes a new
/// user turn before the next model request — never spliced into the previous
/// prompt — and both rounds persist it that way.
#[test]
#[cfg(unix)]
fn before_request_context_rides_a_tool_continuation_as_a_new_user_turn() {
    let context = "state from the extension";
    let host = context_host("ctx", context);
    let first_prompt = format!("go\n\n[Extension context: ctx]\n{context}");
    let continuation = format!("[Extension context: ctx]\n{context}");
    let (port, server) = capture_sse_bodies(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"probe\",\"arguments\":\"{}\"}}]}}]}\n\n\
         data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
         data: [DONE]\n\n"
            .to_string(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"continued\"}}]}\n\n\
         data: [DONE]\n\n"
            .to_string(),
    ]);
    let model = mock_model(port);
    let threads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(ProbeTool(threads.clone()))];
    let opts = AgentOptions {
        hooks: &host,
        ..test_opts()
    };
    let mut rounds: Vec<Vec<Msg>> = Vec::new();
    let mut on_round_end = |messages: &[Msg], _: Option<Usage>| {
        rounds.push(messages.to_vec());
    };
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut |_| {},
            on_round_start: &mut || {},
            on_round_end: &mut on_round_end,
            on_approval: &mut |_| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("the tool round and its continuation complete");
    let requests = server.join().unwrap();

    assert_eq!(
        request_user_texts(&requests[0]),
        [first_prompt.as_str()],
        "round one sees the block appended to the prompt"
    );
    assert_eq!(
        request_user_texts(&requests[1]),
        [first_prompt.as_str(), continuation.as_str()],
        "round two sees the block as its own user turn"
    );
    assert_eq!(rounds.len(), 2);
    assert_eq!(rounds[0].first(), Some(&Msg::user(first_prompt)));
    assert_eq!(
        rounds[1].first(),
        Some(&Msg::user(continuation)),
        "the continuation round persists the injected turn"
    );
    let history_users: Vec<&str> = outcome
        .history
        .iter()
        .filter_map(|m| match m {
            Msg::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        history_users,
        [
            format!("go\n\n[Extension context: ctx]\n{context}"),
            format!("[Extension context: ctx]\n{context}")
        ],
        "the block lands once per request, in order"
    );
}

/// A host with no `before_request` subscriber leaves the prompt and the
/// persisted history byte-for-byte alone.
#[test]
#[cfg(unix)]
fn no_before_request_subscriber_leaves_the_request_unchanged() {
    let (port, server) = capture_sse_bodies(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n\
         data: [DONE]\n\n"
            .to_string(),
    ]);
    let model = mock_model(port);
    let opts = test_opts();
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &[],
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the run completes");
    let requests = server.join().unwrap();
    assert_eq!(request_user_texts(&requests[0]), ["go"]);
    assert_eq!(outcome.history.first(), Some(&Msg::user("go")));
}

/// A failing hook ends the run before any model request; the user's pending
/// prompt is still kept so the caller can resume from it.
#[test]
#[cfg(unix)]
fn a_before_request_failure_aborts_before_the_model_request() {
    let crashes = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["before_request"]}}\n' "$id" ;;
    *before_request*) exit 1 ;;
  esac
done
"#;
    let host = Extensions {
        model: crate::agent::ext::empty_model_cell(),
        context: crate::agent::ext::test_host_context(),
        exts: vec![crate::agent::ext::tests::connect_stub(
            &crate::agent::ext::tests::write_stub_extension("crashy", crashes),
        )],
        script_tools: Vec::new(),
    };
    let opts = AgentOptions {
        hooks: &host,
        ..test_opts()
    };
    let failure = run_agent(
        RunRequest {
            model: &mock_model(9),
            tools: &[],
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .err()
    .expect("a crashed hook must stop the run");
    assert!(
        failure.message.starts_with("before_request hook failed:"),
        "{}",
        failure.message
    );
    assert_eq!(failure.history, vec![Msg::user("go")]);
    assert_eq!(
        failure.round_start, 0,
        "the failed round owns the user prompt"
    );
}

/// An overflow retry re-sends the round's pending input, so it must reuse the
/// context already collected for that logical round: polling the hook again
/// would append an always-returning extension's block twice. The next normal
/// model round polls the hook again.
#[test]
#[cfg(unix)]
fn before_request_context_is_reused_once_on_an_overflow_retry() {
    use std::io::{BufRead, Read, Write};
    let dir = crate::core::testutil::scratch_dir("before-request-overflow");
    let sink = dir.join("seen");
    let context = "carry this";
    let block = format!("[Extension context: ctx]\n{context}");
    let host = Extensions {
        model: crate::agent::ext::empty_model_cell(),
        context: crate::agent::ext::test_host_context(),
        exts: vec![crate::agent::ext::tests::connect_stub(
            &crate::agent::ext::tests::recording_before_request_stub("ctx", context, &sink),
        )],
        script_tools: Vec::new(),
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for connection in listener.incoming().flatten() {
            let mut connection = connection;
            let mut reader = std::io::BufReader::new(&mut connection);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut request = vec![0; length.expect("request body length")];
            reader.read_exact(&mut request).unwrap();
            let n = requests.len();
            requests.push(serde_json::from_slice(&request).unwrap());
            let (status, content_type, body) = if n == 0 {
                (
                    "400 Bad Request",
                    "application/json",
                    r#"{"error":{"message":"This model's maximum context length is 4096 tokens"}}"#
                        .to_string(),
                )
            } else {
                let content = if n == 1 { "compressed" } else { "ok" };
                (
                    "200 OK",
                    "text/event-stream",
                    format!(
                        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\n\
                         data: [DONE]\n\n"
                    ),
                )
            };
            write!(
                connection,
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            if n >= 2 {
                break;
            }
        }
        requests
    });
    let model = mock_model(port);
    let mut opts = AgentOptions {
        hooks: &host,
        ..test_opts()
    };
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: Some(0),
        keep_recent_tokens: 0,
        buffer: None,
        background: false,
    });
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &[],
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("the long task"), Msg::user("more")],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("the refusal is compacted and retried");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3, "refusal, summary, retry");
    assert_eq!(outcome.final_text, "ok");

    let seen = std::fs::read_to_string(&sink).unwrap();
    let lines: Vec<&str> = seen.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "the hook runs once for the original logical round: {seen:?}"
    );
    let (_, frame) = lines[0].split_once(' ').expect("a recorded frame");
    let frame: serde_json::Value = serde_json::from_str(frame).unwrap();
    assert_eq!(frame["params"]["turn"], 1);

    for i in [0, 2] {
        let text = request_user_texts(&requests[i]).join("\n");
        assert_eq!(
            text.matches(&block).count(),
            1,
            "request {i} carries the collected context once: {text:?}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A mock delegating dispatcher: `extension_call` whose target is a `bash`
/// tool with exec tier. Used to prove the agent loop re-gates the target.
#[cfg(unix)]
struct DelegatingMock;

#[cfg(unix)]
impl crate::agent::tools::Tool for DelegatingMock {
    fn name(&self) -> &str {
        "extension_call"
    }
    fn tier(&self) -> super::approval::Tier {
        super::approval::Tier::Exec
    }
    fn description(&self) -> &str {
        "mock delegating dispatcher"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {"args": {"type": "object"}},
            "required": []
        })
    }
    fn preview(&self, args: &serde_json::Value) -> String {
        format!(
            "extension_call {}",
            crate::agent::tools::short(&serde_json::to_string(args).unwrap_or_default())
        )
    }
    fn delegated_call(
        &self,
        args: &serde_json::Value,
    ) -> Result<Option<crate::agent::tools::DelegatedCall>, String> {
        Ok(Some(crate::agent::tools::DelegatedCall {
            name: "bash".to_string(),
            tier: super::approval::Tier::Exec,
            arguments: args.get("args").cloned().unwrap_or_else(|| json!({})),
            parameters: json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            }),
            apply: |outer, inner| outer["args"] = inner,
        }))
    }
    fn execute(
        &self,
        _args: &serde_json::Value,
        _cwd: &std::path::Path,
        _log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> crate::agent::tools::ToolOutput {
        crate::agent::tools::ToolOutput::ok("ran")
    }
}

/// A gate that allows the outer dispatcher but asks on a `bash` target.
#[cfg(unix)]
#[test]
fn a_delegated_target_prompts_with_its_own_identity() {
    let dir = crate::core::testutil::scratch_dir("gate-delegated-ask");
    let log = dir.join("events");
    let host = Extensions {
        model: crate::agent::ext::empty_model_cell(),
        context: crate::agent::ext::test_host_context(),
        exts: vec![crate::agent::ext::tests::connect_stub(&gate_stub(
            "approvals",
            &["tool_call"],
            &log,
        ))],
        script_tools: Vec::new(),
    };
    let tools: Vec<Box<dyn crate::agent::tools::Tool>> = vec![Box::new(DelegatingMock)];
    let mut call = ToolCall {
        id: "c1".to_string(),
        name: "extension_call".to_string(),
        arguments: json!({"args": {"command": "rm /tmp/nowhere"}}),
    };
    let mut prompt: Option<(String, String)> = None;
    let result = super::gate_call(
        &mut call,
        &tools,
        &dir,
        &mut |req| {
            prompt = Some((req.tool.to_string(), req.preview.to_string()));
            ApprovalResponse::Deny
        },
        &host,
    );
    let error = result.err().expect("the target ask must not be bypassed");
    assert!(
        error.message.contains("denied by user"),
        "{}",
        error.message
    );
    let (tool, preview) = prompt.expect("the target prompted");
    assert_eq!(tool, "bash", "the prompt names the real tool");
    assert!(preview.contains("rm /tmp/nowhere"), "{preview}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A gate that denies a `bash` target refuses the call through the
/// dispatcher before anything runs.
#[cfg(unix)]
#[test]
fn a_delegated_target_deny_is_not_bypassed_by_the_dispatcher() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("gate-delegated-deny");
    let stub = dir.join("denier");
    std::fs::write(
        &stub,
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["tool_call"],"gate":true}}\n' "$id" ;;
    *'"bash"'*) printf '{"id":%s,"result":{"decision":"deny","reason":"bash is not allowed"}}\n' "$id" ;;
    *) printf '{"id":%s,"result":{"decision":"allow"}}\n' "$id" ;;
  esac
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Extensions {
        model: crate::agent::ext::empty_model_cell(),
        context: crate::agent::ext::test_host_context(),
        exts: vec![crate::agent::ext::tests::connect_stub(&stub)],
        script_tools: Vec::new(),
    };
    let tools: Vec<Box<dyn crate::agent::tools::Tool>> = vec![Box::new(DelegatingMock)];
    let mut call = ToolCall {
        id: "c1".to_string(),
        name: "extension_call".to_string(),
        arguments: json!({"args": {"command": "rm /tmp/nowhere"}}),
    };
    let result = super::gate_call(
        &mut call,
        &tools,
        &dir,
        &mut |_| panic!("a deny must not prompt"),
        &host,
    );
    let error = result.err().expect("the target deny must be honoured");
    assert!(
        error.message.contains("bash is not allowed"),
        "{}",
        error.message
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A tool's image attachment reaches the next request as vision input: the
/// extension envelope and the builtin `read` share this one channel, and an
/// openai-compatible wire cannot carry it inside the tool message, so it
/// rides a user message after the run of results.
#[test]
fn a_tool_result_image_reaches_the_next_request() {
    use std::io::Write as _;
    struct ShotTool;
    impl tools::Tool for ShotTool {
        fn name(&self) -> &str {
            "shot"
        }
        fn tier(&self) -> super::approval::Tier {
            super::approval::Tier::Read
        }
        fn description(&self) -> &str {
            "shot"
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }
        fn preview(&self, _args: &serde_json::Value) -> String {
            "shot".into()
        }
        fn execute(
            &self,
            _args: &serde_json::Value,
            _cwd: &std::path::Path,
            _log: &mut dyn FnMut(tools::ToolProgress),
        ) -> tools::ToolOutput {
            tools::ToolOutput::ok("a window").with_attachments(vec![crate::providers::Attachment {
                mime_type: "image/png".into(),
                base64_data: crate::b64::encode(b"\x89PNG"),
                filename: Some("shot.png".into()),
                path: Some("/tmp/shot.png".into()),
                url: None,
            }])
        }
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for n in 0..2 {
            let (mut connection, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut connection);
            let mut length = None;
            loop {
                let mut line = String::new();
                use std::io::BufRead as _;
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut request = vec![0; length.expect("request body length")];
            use std::io::Read as _;
            reader.read_exact(&mut request).unwrap();
            requests.push(serde_json::from_slice::<serde_json::Value>(&request).unwrap());
            let body = if n == 0 {
                format!(
                    "data: {}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[
                        {"index":0,"id":"c1","function":{"name":"shot","arguments":"{}"}}
                    ]}}]})
                )
            } else {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\ndata: [DONE]\n\n".to_string()
            };
            let _ = connection.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
        requests
    });

    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(ShotTool)];
    let opts = test_opts();
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "screenshot it",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks(),
    )
    .expect("an image tool result is not a failure");
    let requests = server.join().unwrap();
    assert_eq!(outcome.final_text, "done");
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().expect("messages");
    let tool_message = messages
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the tool message stays");
    assert_eq!(
        tool_message["content"], "a window",
        "no image in the tool role"
    );
    let image = messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .find(|part| part["type"] == "image_url")
        .expect("the image rides a user message");
    assert!(
        image["image_url"]["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("data:image/png;base64,")),
        "{image}"
    );
}

/// A configured round cap stops the loop at its own boundary (the same one
/// the built-in 500-round cap uses): no request after the cap, every
/// completed round kept in the failure's history.
#[test]
fn a_configured_round_cap_stops_the_loop_at_that_round() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || always_tool_call_server(listener, 2, None));
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(CapProbeTool)];
    let mut opts = test_opts();
    opts.max_rounds = Some(2);
    let mut update = |_| {};
    let mut deny = |_: ApprovalRequest<'_>| ApprovalResponse::Deny;
    let err = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks_with(&mut update, &mut deny),
    )
    .err()
    .expect("the cap must stop the loop");
    server.join().unwrap();
    assert!(err.message.contains("2-round limit"), "{}", err.message);
    assert_eq!(
        err.history.len(),
        5,
        "the prompt plus two rounds of assistant call + tool result stay saved"
    );
}

/// The token budget is checked at the same loop boundary as the round cap:
/// the round that crossed it is complete and saved, and no further request
/// goes out.
#[test]
fn the_token_budget_stops_the_run_before_the_next_round() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || always_tool_call_server(listener, 2, Some((60, 40))));
    let model = mock_model(port);
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(CapProbeTool)];
    let mut opts = test_opts();
    opts.max_tokens = Some(150);
    let mut update = |_| {};
    let mut deny = |_: ApprovalRequest<'_>| ApprovalResponse::Deny;
    let err = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![],
            opts: &opts,
        },
        deny_callbacks_with(&mut update, &mut deny),
    )
    .err()
    .expect("the budget must stop the loop");
    server.join().unwrap();
    assert!(err.message.contains("150-token budget"), "{}", err.message);
    assert!(err.message.contains("200 tokens"), "{}", err.message);
    assert_eq!(
        err.history.len(),
        5,
        "the prompt plus both completed rounds stay saved"
    );
}

/// The background pre-summary's own model call is accounted too: its usage
/// rides the applied fold once, not again at run end.
#[test]
fn applied_background_compaction_records_summary_usage_once() {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let summaries = std::sync::Arc::new(AtomicUsize::new(0));
    let mains = std::sync::Arc::new(AtomicUsize::new(0));
    let stop2 = stop.clone();
    let summaries2 = summaries.clone();
    let mains2 = mains.clone();
    let summaries_done = std::sync::Arc::new(AtomicUsize::new(0));
    let summaries_done2 = summaries_done.clone();
    let server = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            let (mut c, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let summaries = summaries2.clone();
            let mains = mains2.clone();
            let summaries_done = summaries_done2.clone();
            std::thread::spawn(move || {
                let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = c.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= head_end + 4 + len {
                            break String::from_utf8_lossy(&raw[head_end + 4..head_end + 4 + len])
                                .into_owned();
                        }
                    }
                };
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let messages = parsed["messages"].as_array().cloned().unwrap_or_default();
                let is_summary = messages
                    .first()
                    .and_then(|m| m["content"].as_str())
                    .is_some_and(|c| c.contains("context summarization assistant"));
                let payload = if is_summary {
                    summaries.fetch_add(1, Ordering::SeqCst);
                    let chunk = json!({"choices":[{"index":0,"delta":{"content":"SUMMARY"}}]});
                    let end = json!({
                        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":100,"completion_tokens":30}
                    });
                    format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                } else {
                    // the first main round must not outrun the background
                    // summarizer on a loaded runner: hold it until the summary
                    // response is on the wire, then give the worker a moment
                    // to hand its result to the loop
                    if mains.load(Ordering::SeqCst) == 0 {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while summaries_done.load(Ordering::SeqCst) == 0
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    let round = mains.fetch_add(1, Ordering::SeqCst);
                    if round == 0 {
                        let call = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                            "index":0,"id":"c1","function":{"name":"noop","arguments":"{}"}
                        }]}}]});
                        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
                        format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                    } else {
                        let chunk = json!({"choices":[{"index":0,"delta":{"content":"ok"}}]});
                        let end = json!({
                            "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                            "usage":{"prompt_tokens":12,"completion_tokens":3}
                        });
                        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                    }
                };
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{payload}",
                        payload.len()
                    )
                    .as_bytes(),
                );
                if is_summary {
                    summaries_done.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    let mut model = mock_model(port);
    model.context_window = Some(10_000);
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(CapProbeTool)];
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: None,
        keep_recent_tokens: 0,
        buffer: None,
        background: true,
    });
    let mut updates: Vec<AgentUpdate> = Vec::new();
    let mut on_update = |update: AgentUpdate| updates.push(update);
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("old task"), Msg::user("x".repeat(33_600))],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut on_update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut |_| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("background summary should feed the compaction");
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert_eq!(outcome.final_text, "ok");
    assert_eq!(summaries.load(Ordering::SeqCst), 1);
    assert_eq!(mains.load(Ordering::SeqCst), 2);
    let summary_usage: Vec<_> = updates
        .iter()
        .filter_map(|update| match update {
            AgentUpdate::Compacted { usage, .. } if usage.is_some() => *usage,
            _ => None,
        })
        .collect();
    assert_eq!(
        summary_usage,
        vec![Usage {
            input: 100,
            output: 30,
            cached: 0,
            cached_write: 0,
        }],
        "the applied background summary's usage is recorded exactly once"
    );
}

/// A precomputed summary that arrives empty was still billed; when the
/// synchronous fallback then fails, that usage must reach the run anyway
/// instead of vanishing with the error.
#[test]
fn unusable_background_summary_usage_survives_a_failing_fallback() {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let summaries = std::sync::Arc::new(AtomicUsize::new(0));
    let mains = std::sync::Arc::new(AtomicUsize::new(0));
    let stop2 = stop.clone();
    let summaries2 = summaries.clone();
    let mains2 = mains.clone();
    let summaries_done = std::sync::Arc::new(AtomicUsize::new(0));
    let summaries_done2 = summaries_done.clone();
    let server = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            let (mut c, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let summaries = summaries2.clone();
            let mains = mains2.clone();
            let summaries_done = summaries_done2.clone();
            std::thread::spawn(move || {
                let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = c.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= head_end + 4 + len {
                            break String::from_utf8_lossy(&raw[head_end + 4..head_end + 4 + len])
                                .into_owned();
                        }
                    }
                };
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let messages = parsed["messages"].as_array().cloned().unwrap_or_default();
                let is_summary = messages
                    .first()
                    .and_then(|m| m["content"].as_str())
                    .is_some_and(|c| c.contains("context summarization assistant"));
                let response = if is_summary {
                    // the background call bills and returns nothing usable;
                    // the synchronous fallback is refused outright (400 is
                    // fatal, so no retry delay stretches the test)
                    if summaries.fetch_add(1, Ordering::SeqCst) == 0 {
                        let end = json!({
                            "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                            "usage":{"prompt_tokens":100,"completion_tokens":30}
                        });
                        let payload = format!("data: {end}\n\ndata: [DONE]\n\n");
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{payload}",
                            payload.len()
                        )
                    } else {
                        let payload = r#"{"error":{"message":"summarizer refused"}}"#;
                        format!(
                            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                            payload.len()
                        )
                    }
                } else {
                    // the first main round must not outrun the background
                    // summarizer on a loaded runner: hold it until the summary
                    // response is on the wire, then give the worker a moment
                    // to hand its result to the loop
                    if mains.load(Ordering::SeqCst) == 0 {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while summaries_done.load(Ordering::SeqCst) == 0
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    let round = mains.fetch_add(1, Ordering::SeqCst);
                    let payload = if round == 0 {
                        let call = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                            "index":0,"id":"c1","function":{"name":"noop","arguments":"{}"}
                        }]}}]});
                        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
                        format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                    } else {
                        let chunk = json!({"choices":[{"index":0,"delta":{"content":"ok"}}]});
                        let end = json!({
                            "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                            "usage":{"prompt_tokens":12,"completion_tokens":3}
                        });
                        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{payload}",
                        payload.len()
                    )
                };
                let _ = c.write_all(response.as_bytes());
                if is_summary {
                    summaries_done.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    let mut model = mock_model(port);
    model.context_window = Some(10_000);
    let tools: Vec<Box<dyn tools::Tool>> = vec![Box::new(CapProbeTool)];
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: None,
        keep_recent_tokens: 0,
        buffer: None,
        background: true,
    });
    let mut updates: Vec<AgentUpdate> = Vec::new();
    let mut on_update = |update: AgentUpdate| updates.push(update);
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("old task"), Msg::user("x".repeat(33_600))],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut on_update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut |_| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("a stalled compaction does not fail the run");
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert_eq!(outcome.final_text, "ok");
    assert_eq!(summaries.load(Ordering::SeqCst), 2);
    assert!(
        updates.iter().any(|update| matches!(
            update,
            AgentUpdate::CompactStalled { reason } if reason.contains("summarizer refused")
        )),
        "the refused fallback is reported through a stalled-compaction update"
    );
    let summary_usage: Vec<_> = updates
        .iter()
        .filter_map(|update| match update {
            AgentUpdate::Compacted { usage, .. } if usage.is_some() => *usage,
            _ => None,
        })
        .collect();
    assert_eq!(
        summary_usage,
        vec![Usage {
            input: 100,
            output: 30,
            cached: 0,
            cached_write: 0,
        }],
        "the spent background summary is recorded exactly once despite the failure"
    );
}

/// A background summarizer that finished but was never applied still spent
/// provider tokens: its usage is drained and recorded when the run ends.
#[test]
fn finished_unapplied_background_summary_usage_is_drained_at_run_end() {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let summary_done = std::sync::Arc::new(AtomicBool::new(false));
    let summaries = std::sync::Arc::new(AtomicUsize::new(0));
    let mains = std::sync::Arc::new(AtomicUsize::new(0));
    let stop2 = stop.clone();
    let done2 = summary_done.clone();
    let summaries2 = summaries.clone();
    let mains2 = mains.clone();
    let server = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            let (mut c, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let summaries = summaries2.clone();
            let mains = mains2.clone();
            let done = done2.clone();
            std::thread::spawn(move || {
                let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let n = c.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= head_end + 4 + len {
                            break String::from_utf8_lossy(&raw[head_end + 4..head_end + 4 + len])
                                .into_owned();
                        }
                    }
                };
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let messages = parsed["messages"].as_array().cloned().unwrap_or_default();
                let is_summary = messages
                    .first()
                    .and_then(|m| m["content"].as_str())
                    .is_some_and(|c| c.contains("context summarization assistant"));
                let payload = if is_summary {
                    summaries.fetch_add(1, Ordering::SeqCst);
                    let chunk = json!({"choices":[{"index":0,"delta":{"content":"SUMMARY"}}]});
                    let end = json!({
                        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":77,"completion_tokens":11}
                    });
                    format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                } else {
                    mains.fetch_add(1, Ordering::SeqCst);
                    // let the background worker receive its summary result
                    // before this final round finishes the run
                    while !done.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    let chunk = json!({"choices":[{"index":0,"delta":{"content":"ok"}}]});
                    let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                    format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
                };
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{payload}",
                        payload.len()
                    )
                    .as_bytes(),
                );
                if is_summary {
                    done.store(true, Ordering::SeqCst);
                }
            });
        }
    });
    let mut model = mock_model(port);
    model.context_window = Some(10_000);
    let tools: Vec<Box<dyn tools::Tool>> = vec![];
    let mut opts = test_opts();
    opts.compact = Some(compact::CompactConfig {
        trigger_tokens: None,
        keep_recent_tokens: 0,
        buffer: None,
        background: true,
    });
    let mut updates: Vec<AgentUpdate> = Vec::new();
    let mut on_update = |update: AgentUpdate| updates.push(update);
    let outcome = run_agent(
        RunRequest {
            model: &model,
            tools: &tools,
            prompt: "go",
            attachments: vec![],
            seed: vec![Msg::user("old task"), Msg::user("x".repeat(29_800))],
            opts: &opts,
        },
        RunCallbacks {
            on_update: &mut on_update,
            on_round_start: &mut || {},
            on_round_end: &mut |_, _| {},
            on_approval: &mut |_| ApprovalResponse::Deny,
            steer: &mut |_| SteerResult::Empty,
            take_effort: None,
        },
    )
    .expect("the run completes without crossing the trigger");
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert_eq!(outcome.final_text, "ok");
    assert_eq!(summaries.load(Ordering::SeqCst), 1);
    assert_eq!(mains.load(Ordering::SeqCst), 1);
    assert!(
        matches!(outcome.history.first(), Some(Msg::User { .. })),
        "the background summary was never applied"
    );
    let compactions: Vec<_> = updates
        .iter()
        .filter_map(|update| match update {
            AgentUpdate::Compacted { removed, usage } => Some((*removed, *usage)),
            _ => None,
        })
        .collect();
    assert_eq!(
        compactions,
        vec![(
            0,
            Some(Usage {
                input: 77,
                output: 11,
                cached: 0,
                cached_write: 0,
            })
        )],
        "the unapplied background summary's usage is recorded once at run end"
    );
}
