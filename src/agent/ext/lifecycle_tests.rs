//! Regression tests for the extension-host lifecycle contract: bounded
//! timeout cancellation, per-plugin initialize budgets, optional context
//! projection, and the observational-event reply hint.

use super::manifest::ExtManifest;
#[cfg(unix)]
use super::manifest::discover_in;
#[cfg(unix)]
use super::tests::{connect_stub, connect_stub_ctx, write_stub_extension};
use super::*;
use serde_json::json;

#[test]
fn initialize_timeout_sidecar_defaults_and_validates_range() {
    let parse = |text: &str| ExtManifest::parse(text, Path::new("m.yak.json"));
    assert_eq!(parse("{}").unwrap().initialize_timeout, None);
    assert_eq!(
        parse(r#"{"initialize_timeout_secs":30}"#)
            .unwrap()
            .initialize_timeout,
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        parse(r#"{"initialize_timeout_secs":3600}"#)
            .unwrap()
            .initialize_timeout,
        Some(Duration::from_secs(3600))
    );
    for text in [
        r#"{"initialize_timeout_secs":0}"#,
        r#"{"initialize_timeout_secs":-1}"#,
        r#"{"initialize_timeout_secs":1.5}"#,
        r#"{"initialize_timeout_secs":"30"}"#,
        r#"{"initialize_timeout_secs":true}"#,
        r#"{"initialize_timeout_secs":null}"#,
    ] {
        let err = parse(text).unwrap_err();
        assert!(err.contains("initialize_timeout_secs"), "{text} -> {err}");
    }
    let err = parse(r#"{"initialize_timeout_secs":3601}"#).unwrap_err();
    assert!(err.contains("at most 3600"), "{err}");
}

#[test]
fn context_fields_absent_preserves_legacy_and_lists_validate() {
    assert_eq!(parse_context_fields(&json!({})).unwrap(), None);
    assert_eq!(
        parse_context_fields(&json!({"context_fields": ["thread", "cwd", "thread"]})).unwrap(),
        Some(vec!["thread".to_string(), "cwd".to_string()])
    );
    assert_eq!(
        parse_context_fields(&json!({"context_fields": []})).unwrap(),
        Some(Vec::new())
    );
    for bad in [
        json!("thread"),
        json!([1]),
        json!([""]),
        json!([" thread"]),
        json!(["thread "]),
        json!([null]),
        json!(true),
    ] {
        let err = parse_context_fields(&json!({"context_fields": bad})).unwrap_err();
        assert!(err.contains("context_fields"), "{err}");
    }
    let err = parse_context_fields(&json!({"context_fields": [" thread"]})).unwrap_err();
    assert!(err.contains("whitespace"), "{err}");
}

#[test]
fn context_fields_unknown_names_stay_forward_compatible_and_omit() {
    assert_eq!(
        parse_context_fields(&json!({"context_fields": ["thread", "future_field"]})).unwrap(),
        Some(vec!["thread".to_string(), "future_field".to_string()])
    );
    let line = Ext::frame_line(
        &json!({"id": 1, "type": "call_tool"}),
        Some(&json!({"thread": "T", "cwd": "/p"})),
        Some(&["thread".to_string(), "future_field".to_string()]),
    );
    assert!(line.ends_with('\n'));
    let frame: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(frame["context"], json!({"thread": "T"}), "{frame}");
}

#[cfg(unix)]
fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn initialize_timeout_sidecar_bounds_the_handshake() {
    let dir = crate::core::testutil::scratch_dir("ext-init-budget");
    write_script(
        &dir,
        "slowstart",
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      sleep 2
      printf '{"id":%s,"result":{"tools":[]}}\n' "$id"
      ;;
  esac
done
"#,
    );
    std::fs::write(
        dir.join("slowstart.yak.json"),
        r#"{"initialize_timeout_secs":1}"#,
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let started = Instant::now();
    let ext = connect_one(&found.resident[0], test_host_context(), &empty_model_cell());
    let took = started.elapsed();
    let reason = match &*crate::core::sync::lock(&ext.state) {
        Err(reason) => reason.clone(),
        Ok(_) => panic!("the 1s initialize budget must fail the handshake"),
    };
    assert!(reason.contains("timed out after 1s"), "{reason}");
    assert!(took < Duration::from_secs(4), "bounded: {took:?}");
    assert!(!ext.is_alive());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn ordinary_timeout_sends_interrupt_and_force_retires_after_bounded_grace() {
    let dir = crate::core::testutil::scratch_dir("ext-timeout-interrupt");
    let marker = dir.join("interrupt");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[{{"name":"slow","parameters":{{}}}}]}}}}\n' "$id" ;;
    *call_tool*) ;;
    *interrupt*) printf '%s\n' "$line" > "{}"; sleep 5 ;;
  esac
done
"#,
        marker.display()
    );
    let ext = connect_stub(&write_stub_extension("slow_interrupt", &body));
    let started = Instant::now();
    let error = ext
        .call_tool(
            "slow",
            &json!({}),
            None,
            Some(Duration::from_millis(60)),
            &mut |_| {},
        )
        .unwrap_err();
    let took = started.elapsed();
    assert!(error.contains("timed out"), "{error}");
    assert!(
        took < Duration::from_secs(2),
        "the cancellation grace must be bounded: {took:?}"
    );
    let line = std::fs::read_to_string(&marker).expect("the interrupt frame must reach the plugin");
    let frame: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(frame["type"], "interrupt", "{frame}");
    assert!(frame["cancelled"].is_u64(), "{frame}");
    assert!(
        !ext.is_alive(),
        "a resident that ignores the interrupt must be retired after the grace"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_late_success_during_timeout_grace_is_never_returned() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"tools":[{"name":"slow","parameters":{}}]}}\n' "$id" ;;
    *call_tool*) ( sleep 0.1; printf '{"id":%s,"result":"late"}\n' "$id" ) & ;;
    *interrupt*) sleep 5 ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("late_success", body));
    let error = ext
        .call_tool(
            "slow",
            &json!({}),
            None,
            Some(Duration::from_millis(40)),
            &mut |_| {},
        )
        .expect_err("a reply after the deadline must not become a successful result");
    assert!(error.contains("timed out"), "{error}");
    assert!(!error.contains("result"), "{error}");
    assert!(!ext.is_alive(), "the timed-out connection must be retired");
}

#[cfg(unix)]
#[test]
fn ordinary_timeout_preserves_a_resident_with_another_pending_request() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-timeout-pending");
    let seen = dir.join("busy_seen");
    let release = dir.join("release_busy");
    let script = dir.join("resident");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[{{"name":"slow","parameters":{{}}}}]}}}}\n' "$id" ;;
    *'"tag":"busy"'*) : > "{}"; while [ ! -f "{}" ]; do sleep 0.01; done; printf '{{"id":%s,"result":{{}}}}\n' "$id" ;;
    *'"tag":"slow"'*) ;;
    *shutdown*) break ;;
  esac
done
"#,
        seen.display(),
        release.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let busy_id = next_id();
    let busy_ext = Arc::clone(&ext);
    let busy = std::thread::spawn(move || {
        busy_ext.request_stream(
            &json!({"id": busy_id, "type": "stream", "tag": "busy"}),
            Duration::from_secs(5),
            &mut |_| Ok(()),
        )
    });
    for _ in 0..200 {
        if seen.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(seen.exists(), "the concurrent request reached the resident");
    let slow_id = next_id();
    let error = ext
        .request(
            &json!({"id": slow_id, "type": "stream", "tag": "slow"}),
            Duration::from_millis(60),
            None,
        )
        .unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    assert!(
        ext.is_alive(),
        "another pending request must keep the resident alive"
    );
    std::fs::write(&release, b"go").unwrap();
    busy.join()
        .unwrap()
        .expect("the pending request still completes");
    assert!(ext.is_alive());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn context_fields_project_frames_to_the_declared_fields() {
    let dir = crate::core::testutil::scratch_dir("ext-context-fields");
    let sink = dir.join("frames");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[{{"name":"ping","parameters":{{}}}}],"events":["tool_call","agent_end"],"context_fields":["thread","cwd"]}}}}\n' "$id" ;;
    *'"type":"event"'*|*'"type":"call_tool"'*|*'"type":"run_command"'*)
      printf '%s\n' "$line" >> "{}"
      printf '{{"id":%s,"result":"ok"}}\n' "$id"
      ;;
    *) printf '{{"id":%s,"result":"ok"}}\n' "$id" ;;
  esac
done
"#,
        sink.display()
    );
    let context = test_host_context();
    *crate::core::sync::lock(&context) =
        json!({"thread": "T", "cwd": "/p", "model": "m", "extra": "secret"});
    let ext = connect_stub_ctx(
        &write_stub_extension("context_fields", &body),
        Arc::clone(&context),
    );
    let host = Extensions {
        model: empty_model_cell(),
        context,
        exts: vec![ext],
        script_tools: Vec::new(),
    };
    host.fire("agent_end", &json!({"final_text": "done"}));
    host.exts[0]
        .fire("tool_call", &json!({"tool": "x", "args": {}}))
        .unwrap();
    host.exts[0]
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap();
    host.exts[0]
        .run_command(
            "cmd",
            "arg",
            Some(&json!({"thread": "T", "cwd": "/p", "extra": "x"})),
        )
        .unwrap();
    let frames = std::fs::read_to_string(&sink).expect("frames recorded");
    let frames: Vec<Value> = frames
        .lines()
        .map(|line| serde_json::from_str(line).expect("one frame per line"))
        .collect();
    assert_eq!(
        frames.len(),
        4,
        "agent_end + tool_call + call_tool + run_command"
    );
    for frame in &frames {
        let context = frame["context"]
            .as_object()
            .unwrap_or_else(|| panic!("context object missing: {frame}"));
        let mut keys: Vec<&str> = context.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["cwd", "thread"], "{frame}");
        assert_eq!(context["thread"], "T", "{frame}");
        assert_eq!(context["cwd"], "/p", "{frame}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn empty_context_fields_omits_the_context_field_entirely() {
    let dir = crate::core::testutil::scratch_dir("ext-context-empty");
    let sink = dir.join("frames");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[{{"name":"ping","parameters":{{}}}}],"events":["tool_call"],"context_fields":[]}}}}\n' "$id" ;;
    *'"type":"event"'*|*'"type":"run_command"'*)
      printf '%s\n' "$line" >> "{}"
      printf '{{"id":%s,"result":"ok"}}\n' "$id"
      ;;
    *) printf '{{"id":%s,"result":"ok"}}\n' "$id" ;;
  esac
done
"#,
        sink.display()
    );
    let context = test_host_context();
    *crate::core::sync::lock(&context) = json!({"thread": "T", "cwd": "/p"});
    let ext = connect_stub_ctx(
        &write_stub_extension("context_empty", &body),
        Arc::clone(&context),
    );
    let host = Extensions {
        model: empty_model_cell(),
        context,
        exts: vec![ext],
        script_tools: Vec::new(),
    };
    host.exts[0]
        .fire("tool_call", &json!({"tool": "x", "args": {}}))
        .unwrap();
    host.exts[0]
        .run_command("cmd", "arg", Some(&json!({"thread": "T"})))
        .unwrap();
    let frames = std::fs::read_to_string(&sink).expect("frames recorded");
    let frames: Vec<Value> = frames
        .lines()
        .map(|line| serde_json::from_str(line).expect("one frame per line"))
        .collect();
    assert_eq!(frames.len(), 2, "event + run_command frames: {frames:?}");
    for frame in &frames {
        assert!(
            frame.get("context").is_none(),
            "an empty subscription omits context: {frame}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn malformed_context_fields_fail_the_handshake_loudly() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"context_fields":"thread"}}\n' "$id" ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("bad_context_fields", body));
    let reason = match &*crate::core::sync::lock(&ext.state) {
        Err(reason) => reason.clone(),
        Ok(_) => panic!("a malformed context_fields declaration must fail the handshake"),
    };
    assert!(reason.contains("context_fields"), "{reason}");
}

#[cfg(unix)]
#[test]
fn observational_events_hint_that_no_reply_is_expected() {
    let dir = crate::core::testutil::scratch_dir("ext-reply-hint");
    let sink = dir.join("frames");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["agent_end","tool_call"]}}}}\n' "$id" ;;
    *'"type":"event"'*)
      printf '%s\n' "$line" >> "{}"
      printf '{{"id":%s,"result":null}}\n' "$id"
      ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        sink.display()
    );
    let ext = connect_stub(&write_stub_extension("reply_hint", &body));
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![ext],
        script_tools: Vec::new(),
    };
    host.fire("agent_end", &json!({"final_text": "done"}));
    host.exts[0]
        .fire("tool_call", &json!({"tool": "x", "args": {}}))
        .unwrap();
    assert!(host.exts[0].is_alive(), "legacy replies stay harmless");
    let frames = std::fs::read_to_string(&sink).expect("frames recorded");
    let frames: Vec<Value> = frames
        .lines()
        .map(|line| serde_json::from_str(line).expect("one frame per line"))
        .collect();
    assert_eq!(
        frames.len(),
        2,
        "observational + waiting events: {frames:?}"
    );
    let observational = frames
        .iter()
        .find(|frame| frame["name"] == "agent_end")
        .expect("agent_end frame");
    let waiting = frames
        .iter()
        .find(|frame| frame["name"] == "tool_call")
        .expect("tool_call frame");
    assert_eq!(observational["reply_expected"], false, "{observational}");
    assert!(
        observational["id"].is_u64(),
        "legacy id stays: {observational}"
    );
    assert!(
        waiting.get("reply_expected").is_none(),
        "reply-bearing events keep their legacy shape: {waiting}"
    );
    assert!(waiting["id"].is_u64(), "{waiting}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn stale_timeout_handles_cannot_retire_the_replacement_connection() {
    let dir = crate::core::testutil::scratch_dir("ext-stale-handles");
    let starts = dir.join("starts");
    let script = write_script(
        &dir,
        "resident",
        &format!(
            r#"#!/bin/sh
printf 'start\n' >> "{}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
    *shutdown*) break ;;
    *interrupt*) ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
            starts.display()
        ),
    );
    let ext = connect_stub(&script);
    let old = ext.conn_handles().unwrap();
    ext.retire_matching(&old.dead);
    assert!(!ext.is_alive(), "the first connection must be retired");
    ext.respawn().unwrap();
    assert!(ext.is_alive(), "the replacement connection must be alive");
    let replacement = ext.conn_handles().unwrap();
    assert!(!Arc::ptr_eq(&old.dead, &replacement.dead));
    ext.cancel_timed_out(&old, next_id());
    assert!(
        ext.is_alive(),
        "stale handles must not retire the replacement connection"
    );
    let reply = ext
        .request(
            &json!({"id": next_id(), "type": "event", "name": "agent_start"}),
            Duration::from_secs(2),
            None,
        )
        .expect("the replacement answers after a stale cancellation");
    assert_eq!(reply["result"], Value::Null);
    let starts = std::fs::read_to_string(&starts).unwrap();
    assert_eq!(starts.lines().count(), 2, "one respawn: {starts:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_reply_arriving_after_the_deadline_does_not_win() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"tools":[]}}\n' "$id" ;;
    *call_tool*) sleep 0.02; printf '{"id":%s,"result":"late"}\n' "$id" ;;
    *interrupt*) exit 0 ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("reply_deadline", body));
    let error = ext
        .request(
            &json!({"id": next_id(), "type": "call_tool", "name": "x", "args": {}}),
            Duration::from_millis(5),
            None,
        )
        .expect_err("the reply arrived after the deadline");
    assert!(error.contains("timed out"), "{error}");
    assert!(!error.contains("late"), "{error}");
    assert!(!ext.is_alive());
}

#[cfg(unix)]
#[test]
fn a_streaming_callback_overrun_cannot_accept_a_later_reply() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"tools":[]}}\n' "$id" ;;
    *'"tag":"stream_run"'*)
      printf '{"type":"provider_event","v":1,"id":%s,"event":{"type":"text","text":"hi"}}\n' "$id"
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
    *interrupt*) exit 0 ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("stream_deadline", body));
    let id = next_id();
    let mut seen = 0;
    let error = ext
        .request_stream(
            &json!({"id": id, "type": "stream", "tag": "stream_run"}),
            Duration::from_millis(50),
            &mut |_| {
                seen += 1;
                std::thread::sleep(Duration::from_millis(80));
                Ok(())
            },
        )
        .expect_err("the callback overran the deadline");
    assert_eq!(seen, 1);
    assert!(error.contains("timed out"), "{error}");
}

/// A local cancellation scope on one native provider stream interrupts only
/// that stream's request id; a concurrent stream on the same resident keeps
/// running and the process-wide interrupt flag stays untouched.
#[cfg(unix)]
#[test]
fn local_cancel_scope_aborts_one_native_provider_stream_only() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = crate::core::testutil::scratch_dir("ext-native-cancel-isolation");
    let seen_a = dir.join("seen_a");
    let seen_b = dir.join("seen_b");
    let release = dir.join("release");
    let interrupts = dir.join("interrupts");
    let script = write_script(
        &dir,
        "resident",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
    *'"tag":"a"'*) : > "{}" ;;
    *'"tag":"b"'*)
      : > "{}"
      while [ ! -f "{}" ]; do sleep 0.01; done
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      ;;
    *interrupt*) printf '%s\n' "$line" >> "{}" ;;
  esac
done
"#,
            seen_a.display(),
            seen_b.display(),
            release.display(),
            interrupts.display()
        ),
    );
    let ext = connect_stub(&script);
    let global_before = crate::platform::interrupt::checked();
    let id_a = next_id();
    let token_a = Arc::new(AtomicBool::new(false));
    let (tx_a, rx_a) = std::sync::mpsc::channel();
    let ask_a = {
        let ext = Arc::clone(&ext);
        let token = Arc::clone(&token_a);
        std::thread::spawn(move || {
            let _scope = crate::core::http::cancel_scope(token);
            let result = ext.request_stream(
                &json!({"id": id_a, "type": "provider", "tag": "a"}),
                Duration::from_secs(5),
                &mut |_| Ok(()),
            );
            let _ = tx_a.send(result);
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !seen_a.exists() {
        assert!(Instant::now() < deadline, "stream a reached the resident");
        std::thread::sleep(Duration::from_millis(10));
    }
    let id_b = next_id();
    let (tx_b, rx_b) = std::sync::mpsc::channel();
    let ask_b = {
        let ext = Arc::clone(&ext);
        std::thread::spawn(move || {
            let result = ext.request_stream(
                &json!({"id": id_b, "type": "provider", "tag": "b"}),
                Duration::from_secs(5),
                &mut |_| Ok(()),
            );
            let _ = tx_b.send(result);
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !seen_b.exists() {
        assert!(Instant::now() < deadline, "stream b reached the resident");
        std::thread::sleep(Duration::from_millis(10));
    }
    token_a.store(true, Ordering::SeqCst);
    let error_a = rx_a
        .recv_timeout(Duration::from_secs(1))
        .expect("the cancelled stream returns promptly")
        .unwrap_err();
    assert!(error_a.contains("interrupted"), "{error_a}");
    assert!(
        rx_b.try_recv().is_err(),
        "the concurrent stream must keep waiting"
    );
    std::fs::write(&release, b"go").unwrap();
    rx_b.recv_timeout(Duration::from_secs(2))
        .expect("the untouched stream completes")
        .unwrap();
    ask_a.join().unwrap();
    ask_b.join().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let frames: Vec<Value> = loop {
        let text = std::fs::read_to_string(&interrupts).unwrap_or_default();
        if !text.trim().is_empty() {
            break text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        }
        assert!(Instant::now() < deadline, "the interrupt frame arrives");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(frames.iter().any(|frame| frame["cancelled"] == json!(id_a)));
    assert!(!frames.iter().any(|frame| frame["cancelled"] == json!(id_b)));
    assert_eq!(crate::platform::interrupt::checked(), global_before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fatal writer failure wakes an in-flight waiter loudly instead of letting
/// it sit until its timeout.
#[cfg(unix)]
#[test]
fn a_fatal_writer_failure_wakes_a_waiting_request_loudly() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("writer_fatal", body));
    let (tx, rx) = std::sync::mpsc::channel();
    let asking = {
        let ext = Arc::clone(&ext);
        std::thread::spawn(move || {
            let result = ext.request(
                &json!({"id": next_id(), "type": "event", "name": "agent_start"}),
                Duration::from_secs(5),
                None,
            );
            let _ = tx.send(result);
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let handles = loop {
        let handles = ext.conn_handles().unwrap();
        if !crate::core::sync::lock(&handles.pending).is_empty() {
            break handles;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the request registers a waiter"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    handles.writer.fail("writer broke".to_string());
    let error = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("the waiter wakes on fatal writer failure")
        .unwrap_err();
    assert!(error.contains("writer broke"), "{error}");
    asking.join().unwrap();
}

/// Saturated outbound control queue: shutdown frames cannot queue, but
/// dropping the connection still records the failure, clears the queue and
/// releases the writer instead of leaving it parked forever.
#[cfg(unix)]
#[test]
fn dropping_a_resident_with_a_saturated_control_queue_releases_its_writer() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{}}\n' "$id"; sleep 30 ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("saturated_drop", body));
    let handles = ext.conn_handles().unwrap();
    let writer = handles.writer.clone();
    let payload = format!("{}\n", "x".repeat(100 * 1024));
    let mut saw_full = false;
    for _ in 0..200 {
        match writer.push_control(payload.clone()) {
            Ok(()) => {}
            Err(error) => {
                assert!(error.contains("queue exceeded"), "{error}");
                saw_full = true;
                break;
            }
        }
    }
    assert!(saw_full, "the control queue must saturate");
    let started = std::time::Instant::now();
    drop(ext);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "drop stays bounded: {:?}",
        started.elapsed()
    );
    assert!(
        writer.fatal().is_some(),
        "a dropped shutdown frame must be loud"
    );
    assert!(writer.pop().is_none(), "the closed writer wakes and exits");
}
