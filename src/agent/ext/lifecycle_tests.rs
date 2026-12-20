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
