use super::manifest::ExtManifest;
use super::*;
use crate::core::http::{Event, StopReason, Usage};
use crate::providers::{PromptInput, ResolvedModel};
use serde_json::json;
use std::path::Path;

fn parse_manifest(text: &str) -> Result<ExtManifest, String> {
    ExtManifest::parse(text, Path::new("m.yak.json"))
}

#[test]
fn provider_manifest_declaration_rejects_malformed_lists_and_lazy_mix() {
    let ok = parse_manifest(r#"{"providers": ["alpha", "beta"]}"#).unwrap();
    assert_eq!(ok.providers, vec!["alpha".to_string(), "beta".to_string()]);
    for text in [
        r#"{"providers": []}"#,
        r#"{"providers": "alpha"}"#,
        r#"{"providers": [""]}"#,
        r#"{"providers": [" alpha"]}"#,
        r#"{"providers": ["alpha", "alpha"]}"#,
        r#"{"providers": ["alpha"], "lazy": {"tools": []}}"#,
    ] {
        assert!(parse_manifest(text).is_err(), "{text}");
    }
}

#[test]
fn initialize_provider_meta_matches_sidecar_and_validates_fields() {
    let declared = vec!["x".to_string()];
    let parsed = super::provider::parse_provider_meta(
        &json!({"providers": [{
            "kind": "x", "wire": "responses",
            "options": {"strict_null_tools": true, "force_stream": "true"}
        }]}),
        &declared,
    )
    .unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].kind, "x");
    assert_eq!(parsed[0].wire, ProviderWire::Responses);
    assert!(
        parsed[0]
            .options
            .contains(&("strict_null_tools".to_string(), "true".to_string()))
    );
    assert!(
        parsed[0]
            .options
            .contains(&("force_stream".to_string(), "true".to_string()))
    );

    let missing = super::provider::parse_provider_meta(&json!({}), &declared).unwrap_err();
    assert!(missing.contains("must advertise"), "{missing}");
    let undeclared =
        super::provider::parse_provider_meta(&json!({"providers": [{"kind": "x"}]}), &[])
            .unwrap_err();
    assert!(undeclared.contains("without a sidecar"), "{undeclared}");
    let mismatch =
        super::provider::parse_provider_meta(&json!({"providers": [{"kind": "y"}]}), &declared)
            .unwrap_err();
    assert!(mismatch.contains("must match"), "{mismatch}");
    let bad_wire = super::provider::parse_provider_meta(
        &json!({"providers": [{"kind": "x", "wire": "grpc"}]}),
        &declared,
    )
    .unwrap_err();
    assert!(bad_wire.contains("invalid \"wire\""), "{bad_wire}");
    let duplicate = super::provider::parse_provider_meta(
        &json!({"providers": [{"kind": "x"}, {"kind": "x"}]}),
        &declared,
    )
    .unwrap_err();
    assert!(duplicate.contains("twice"), "{duplicate}");
}

#[cfg(unix)]
fn provider_entry(dir: &Path, body: &str, providers: Vec<String>) -> ResidentFile {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake");
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    ResidentFile {
        name: "fake".into(),
        python: false,
        path,
        sidecar: None,
        manifest: Some(ExtManifest {
            providers,
            ..Default::default()
        }),
    }
}

#[cfg(unix)]
fn connect_entry(entry: &ResidentFile) -> Arc<Ext> {
    let mut ext = connect_one(entry, test_host_context(), &empty_model_cell());
    for _ in 0..20 {
        let busy = matches!(
            crate::core::sync::lock(&ext.state).as_ref(),
            Err(e) if e.contains("Text file busy")
        );
        if !busy {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        ext = connect_one(entry, test_host_context(), &empty_model_cell());
    }
    ext
}

#[cfg(unix)]
#[test]
fn provider_handshake_mismatch_fails_the_extension_loudly() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-mismatch");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"providers":[{"kind":"other"}]}}\n' "$id" ;;
    *shutdown*) break ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#;
    let entry = provider_entry(&dir, body, vec!["fake".to_string()]);
    let ext = connect_entry(&entry);
    let state = crate::core::sync::lock(&ext.state);
    let Err(reason) = &*state else {
        panic!("mismatched providers must refuse the handshake");
    };
    assert!(reason.contains("must match"), "{reason}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn native_provider_plugin_streams_normalized_events_into_the_model() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-stream");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"providers":[{"kind":"fake","wire":"native"}]}}\n' "$id"
      ;;
    *'"action":"stream"'*)
      printf '{"type":"provider_event","v":1,"id":%s,"event":{"type":"text","text":"hello"}}\n' "$id"
      printf '{"type":"provider_event","v":1,"id":%s,"event":{"type":"reasoning","text":"think"}}\n' "$id"
      printf '{"type":"provider_event","v":1,"id":%s,"event":{"type":"usage","usage":{"input":10,"output":2,"cached":3}}}\n' "$id"
      printf '{"type":"provider_event","v":1,"id":%s,"event":{"type":"done","stop":"stop","usage":{"input":10,"output":2,"cached":3}}}\n' "$id"
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
    *model_info*) printf '{"id":%s,"result":{"context_window":null}}\n' "$id" ;;
    *shutdown*) break ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#;
    let entry = provider_entry(&dir, body, vec!["fake".to_string()]);
    let ext = connect_entry(&entry);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![ext],
        script_tools: Vec::new(),
    };
    let mut model = ResolvedModel {
        provider_name: "p".into(),
        kind: "fake".into(),
        base_url: "http://localhost".into(),
        api_key: Some("key".into()),
        model_id: "m".into(),
        backend: None,
        context_window: None,
        options: vec![],
    };
    host.attach_model_provider(&mut model).unwrap();
    assert!(model.backend.is_some());
    let input = PromptInput {
        system: Some("sys"),
        history: &[],
        prompt: "go",
        attachments: &[],
        tools: &[],
        reasoning: None,
        cache_anchor: None,
        cache_key: Some("cache"),
        cache_ttl: None,
        max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
    };
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut usage = None;
    let mut done = None;
    model
        .stream(&input, true, &mut |event| match event {
            Event::Delta(delta) => text.push_str(&delta),
            Event::ReasoningDelta { text: delta, .. } => reasoning.push_str(&delta),
            Event::Usage(u) => usage = Some(u),
            Event::Done { usage: u, stop } => done = Some((u, stop)),
            _ => {}
        })
        .unwrap();
    assert_eq!(text, "hello");
    assert_eq!(reasoning, "think");
    assert_eq!(
        usage,
        Some(Usage {
            input: 10,
            output: 2,
            cached: 3,
            cached_write: 0
        })
    );
    assert_eq!(
        done,
        Some((
            Some(Usage {
                input: 10,
                output: 2,
                cached: 3,
                cached_write: 0
            }),
            StopReason::Stop
        ))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn provider_host_parses_models_action() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-actions");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"providers":[{"kind":"fake","wire":"native"}]}}\n' "$id"
      ;;
    *'"action":"models"'*)
      printf '{"id":%s,"result":{"url":"http://127.0.0.1:9/models","models":[{"id":"m1","context_window":111},{"id":"m2"}]}}\n' "$id"
      ;;
    *shutdown*) break ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#;
    let entry = provider_entry(&dir, body, vec!["fake".to_string()]);
    let ext = connect_entry(&entry);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![ext],
        script_tools: Vec::new(),
    };
    let provider = crate::core::config::Provider {
        kind: "fake".into(),
        base_url: "http://localhost".into(),
        api_key: Some("key".into()),
        models: vec!["m1".into()],
        ..Default::default()
    };
    let found = host
        .provider_models("acct", &provider, Some("key"))
        .unwrap()
        .unwrap();
    assert_eq!(found.url.as_deref(), Some("http://127.0.0.1:9/models"));
    assert_eq!(
        found
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["m1", "m2"]
    );
    assert_eq!(found.models[0].context_window, Some(111));
    assert_eq!(found.models[1].context_window, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn responses_provider_host(dir: &Path, port: u16, log: &Path) -> Extensions {
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"providers":[{{"kind":"fake","wire":"responses"}}]}}}}\n' "$id"
      ;;
    *'"action":"prepare"'*)
      printf '%s\n' "$line" >> "{}"
      printf '{{"id":%s,"result":{{"url":"http://127.0.0.1:{}/responses","headers":{{"authorization":"Bearer test"}}}}}}\n' "$id"
      ;;
    *model_info*) printf '{{"id":%s,"result":{{"context_window":null}}}}\n' "$id" ;;
    *shutdown*) break ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        log.display(),
        port
    );
    let entry = provider_entry(dir, &body, vec!["fake".to_string()]);
    let ext = connect_entry(&entry);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "provider plugin failed to initialize: {:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![ext],
        script_tools: Vec::new(),
    }
}

#[cfg(unix)]
fn responses_provider_model(host: &Extensions) -> ResolvedModel {
    let mut model = ResolvedModel {
        provider_name: "p".into(),
        kind: "fake".into(),
        base_url: "http://localhost".into(),
        api_key: Some("key".into()),
        model_id: "m".into(),
        backend: None,
        context_window: Some(1000),
        options: vec![],
    };
    host.attach_model_provider(&mut model).unwrap();
    assert!(model.backend.is_some());
    model
}

#[cfg(unix)]
fn http_reply(status: &str, content_type: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n{body}",
        body.len()
    )
}

#[cfg(unix)]
fn serve_http(
    listener: std::net::TcpListener,
    replies: Vec<String>,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<usize>,
) {
    use std::io::Write;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut served = 0usize;
        while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
            let (mut conn, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let _ = conn.set_nonblocking(false);
            crate::core::testutil::read_request(&mut conn);
            let reply = replies.get(served).cloned().unwrap_or_else(|| {
                http_reply(
                    "500 Internal Server Error",
                    "application/json",
                    "retry-after: 0\r\n",
                    "{}",
                )
            });
            let _ = conn.write_all(reply.as_bytes());
            served += 1;
        }
        served
    });
    (stop, handle)
}

#[cfg(unix)]
fn prepare_frames(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[cfg(unix)]
fn responses_prompt_input() -> PromptInput<'static> {
    PromptInput {
        system: None,
        history: &[],
        prompt: "go",
        attachments: &[],
        tools: &[],
        reasoning: None,
        cache_anchor: None,
        cache_key: None,
        cache_ttl: None,
        max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
    }
}

#[cfg(unix)]
#[test]
fn responses_provider_401_reprepares_with_stale_and_streams_the_retry() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-401-retry");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sse = "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello\"}\n\n\
               data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\"}]}]}}\n\n";
    let (stop, server) = serve_http(
        listener,
        vec![
            http_reply(
                "401 Unauthorized",
                "application/json",
                "",
                r#"{"error":{"message":"expired token"}}"#,
            ),
            http_reply("200 OK", "text/event-stream", "", sse),
        ],
    );
    let log = dir.join("prepare.log");
    let host = responses_provider_host(&dir, port, &log);
    let model = responses_provider_model(&host);
    let input = responses_prompt_input();
    let mut text = String::new();
    model
        .stream(&input, true, &mut |event| {
            if let Event::Delta(delta) = event {
                text.push_str(&delta);
            }
        })
        .expect("the refreshed request must succeed");
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let served = server.join().unwrap();
    assert_eq!(served, 2, "a 401 then the retried 200");
    assert_eq!(text, "hello");
    let frames = prepare_frames(&log);
    assert_eq!(frames.len(), 2, "one prepare before and one after the 401");
    assert!(
        frames[0]["params"].get("stale").is_none(),
        "the first prepare is not stale: {}",
        frames[0]
    );
    assert_eq!(frames[1]["params"]["stale"], json!(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn responses_provider_500_is_not_reprepared() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-500");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, server) = serve_http(listener, Vec::new());
    let log = dir.join("prepare.log");
    let host = responses_provider_host(&dir, port, &log);
    let model = responses_provider_model(&host);
    let input = responses_prompt_input();
    let error = model.stream(&input, true, &mut |_| {}).unwrap_err();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let served = server.join().unwrap();
    assert!(served >= 1, "the request reached the server");
    assert!(error.starts_with("HTTP 500:"), "{error}");
    let frames = prepare_frames(&log);
    assert_eq!(frames.len(), 1, "a 500 must not re-prepare");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn responses_provider_401_twice_surfaces_after_two_prepares() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-401-twice");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, server) = serve_http(
        listener,
        vec![
            http_reply(
                "401 Unauthorized",
                "application/json",
                "",
                r#"{"error":{"message":"first refusal"}}"#,
            ),
            http_reply(
                "401 Unauthorized",
                "application/json",
                "",
                r#"{"error":{"message":"second refusal"}}"#,
            ),
        ],
    );
    let log = dir.join("prepare.log");
    let host = responses_provider_host(&dir, port, &log);
    let model = responses_provider_model(&host);
    let input = responses_prompt_input();
    let error = model.stream(&input, true, &mut |_| {}).unwrap_err();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let served = server.join().unwrap();
    assert_eq!(served, 2, "the retry happens once, then stops");
    assert!(error.starts_with("HTTP 401:"), "{error}");
    assert!(error.contains("second refusal"), "{error}");
    let frames = prepare_frames(&log);
    assert_eq!(frames.len(), 2, "exactly two prepares");
    assert!(frames[0]["params"].get("stale").is_none());
    assert_eq!(frames[1]["params"]["stale"], json!(true));
    let _ = std::fs::remove_dir_all(&dir);
}
