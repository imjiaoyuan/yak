//! Protocol version negotiation: the optional `protocol_version` declaration
//! shared by the sidecar and the `initialize` reply, kept separate from the
//! transport frame envelope's constant `v`, plus the eager/lazy/restart paths
//! that must reject an explicitly unsupported generation without replaying
//! plugin side effects.

use super::manifest::ExtManifest;
#[cfg(unix)]
use super::manifest::discover_in;
use super::*;
use serde_json::json;
use std::path::Path;

fn parse_manifest(text: &str) -> Result<ExtManifest, String> {
    ExtManifest::parse(text, Path::new("m.yak.json"))
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn count_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[test]
fn legacy_sidecar_without_a_protocol_version_stays_accepted() {
    let manifest = parse_manifest("{}").expect("no declaration is the legacy shape");
    assert_eq!(manifest.protocol_version, None);
}

#[test]
fn sidecar_protocol_version_accepts_a_supported_positive_integer() {
    let manifest = parse_manifest(r#"{"protocol_version": 1}"#).expect("supported generation");
    assert_eq!(manifest.protocol_version, Some(1));
}

#[test]
fn sidecar_protocol_version_rejects_an_unknown_generation_loudly() {
    let err = parse_manifest(r#"{"protocol_version": 2}"#).unwrap_err();
    assert!(
        err.contains("unsupported protocol_version 2"),
        "an explicit unknown version must never be defaulted to 1: {err}"
    );
    assert!(err.contains("supports 1"), "{err}");
}

#[test]
fn sidecar_protocol_version_rejects_non_positive_and_wrong_types() {
    for text in [
        r#"{"protocol_version": 0}"#,
        r#"{"protocol_version": -1}"#,
        r#"{"protocol_version": 1.0}"#,
        r#"{"protocol_version": "1"}"#,
        r#"{"protocol_version": true}"#,
        r#"{"protocol_version": null}"#,
    ] {
        let err = parse_manifest(text).unwrap_err();
        assert!(
            err.contains("must be a positive integer"),
            "{text} -> {err}"
        );
    }
}

#[test]
fn initialize_reply_without_a_protocol_version_stays_accepted() {
    assert_eq!(
        super::proto::validate_initialize_protocol(&json!({})).unwrap(),
        None
    );
}

#[test]
fn initialize_reply_protocol_version_uses_the_sidecar_rule() {
    assert_eq!(
        super::proto::validate_initialize_protocol(&json!({"protocol_version": 1})).unwrap(),
        Some(1)
    );
    let unknown =
        super::proto::validate_initialize_protocol(&json!({"protocol_version": 2})).unwrap_err();
    assert!(
        unknown.contains("unsupported protocol_version 2"),
        "{unknown}"
    );
    let wrong =
        super::proto::validate_initialize_protocol(&json!({"protocol_version": "1"})).unwrap_err();
    assert!(
        super::proto::is_terminal_protocol_error(&wrong),
        "handshake errors carry the terminal marker: {wrong}"
    );
}

#[test]
fn frame_envelope_v_is_not_a_protocol_declaration() {
    let frame = json!({"v": 1, "result": {"protocol_version": 2}});
    assert!(
        super::proto::frame_version_ok(&frame),
        "the envelope revision stays valid even when the declaration does not"
    );
    let err = super::proto::validate_initialize_protocol(&frame["result"]).unwrap_err();
    assert!(
        err.contains("unsupported protocol_version 2"),
        "protocol negotiation must read the declaration, not the frame v: {err}"
    );
    assert!(
        super::proto::frame_version_ok(&json!({})),
        "legacy replies and frames without v stay accepted"
    );
    assert!(super::proto::frame_version_ok(&json!({"v": 1})));
    assert!(!super::proto::frame_version_ok(&json!({"v": 2})));
    assert!(!super::proto::frame_version_ok(&json!({"v": "1"})));
}

#[cfg(unix)]
#[test]
fn discovery_keeps_a_plugin_declaring_a_supported_protocol_version() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-supported");
    let script = dir.join("supported");
    let marker = dir.join("spawned");
    write_executable(
        &script,
        &format!("#!/bin/sh\nprintf ran > \"{}\"\nexit 0\n", marker.display()),
    );
    std::fs::write(dir.join("supported.yak.json"), r#"{"protocol_version": 1}"#).unwrap();

    let discovered = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(discovered.resident.len(), 1);
    assert_eq!(
        discovered.resident[0]
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.protocol_version),
        Some(1)
    );
    assert!(
        !marker.exists(),
        "discovery must not spawn the plugin it declares"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn discovery_rejects_an_unsupported_sidecar_protocol_version() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-discovery");
    let script = dir.join("future");
    let marker = dir.join("spawned");
    write_executable(
        &script,
        &format!("#!/bin/sh\nprintf ran > \"{}\"\nexit 0\n", marker.display()),
    );
    std::fs::write(dir.join("future.yak.json"), r#"{"protocol_version": 2}"#).unwrap();

    let err = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(err.contains("unsupported protocol_version 2"), "{err}");
    assert!(err.contains("future.yak.json"), "{err}");
    assert!(
        !marker.exists(),
        "an unsupported declaration must fail discovery before any spawn"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An eager resident whose initialize reply explicitly declares an
/// unsupported generation must fail the handshake, and a later use must
/// surface the same terminal error instead of replaying its initialize.
#[cfg(unix)]
#[test]
fn eager_handshake_rejects_an_unsupported_initialize_protocol_version() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-eager");
    let script = dir.join("future");
    let inits = dir.join("inits");
    let calls = dir.join("calls");
    write_executable(
        &script,
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf 'init\n' >> "{inits}"
      printf '{{"id":%s,"result":{{"protocol_version":2,"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id"
      ;;
    *call_tool*)
      printf 'call\n' >> "{calls}"
      printf '{{"id":%s,"result":"ran"}}\n' "$id"
      ;;
  esac
done
"#,
            inits = inits.display(),
            calls = calls.display()
        ),
    );

    let ext = super::tests::connect_stub(&script);
    let err = match &*crate::core::sync::lock(&ext.state) {
        Err(reason) => reason.clone(),
        Ok(_) => panic!("an unsupported initialize protocol version must fail the handshake"),
    };
    assert!(err.contains("unsupported protocol_version 2"), "{err}");
    assert_eq!(count_lines(&inits), 1);

    let host = Extensions {
        context: test_host_context(),
        model: empty_model_cell(),
        exts: vec![Arc::clone(&ext)],
        script_tools: Vec::new(),
    };
    let mut mounted = Vec::new();
    host.mount_tools(&mut mounted);
    assert!(
        mounted.iter().all(|tool| tool.name() != "ping"),
        "a refused handshake must mount none of the advertised tools"
    );

    let call_err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(
        call_err.contains("extension 'future'"),
        "a user-visible protocol failure must name the plugin: {call_err}"
    );
    assert!(
        call_err.contains("unsupported protocol_version 2"),
        "{call_err}"
    );
    assert_eq!(
        count_lines(&inits),
        1,
        "a terminal protocol failure must not replay initialize"
    );
    assert!(
        !calls.exists(),
        "the tool call must never reach the refused plugin"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A dormant plugin is validated when its first delegated call spawns it:
/// the unsupported handshake fails before any `call_tool` frame, and a
/// second call does not respawn to replay the initialize.
#[cfg(unix)]
#[test]
fn lazy_handshake_rejects_an_unsupported_initialize_protocol_version() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-lazy");
    let script = dir.join("future");
    let inits = dir.join("inits");
    let calls = dir.join("calls");
    write_executable(
        &script,
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf 'init\n' >> "{inits}"
      printf '{{"id":%s,"result":{{"protocol_version":2,"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id"
      ;;
    *call_tool*)
      printf 'call\n' >> "{calls}"
      printf '{{"id":%s,"result":"ran"}}\n' "$id"
      ;;
  esac
done
"#,
            inits = inits.display(),
            calls = calls.display()
        ),
    );
    let sidecar = json!({
        "lazy": {
            "description": "a future-only plugin",
            "tools": [{
                "name": "ping",
                "parameters": {"type": "object", "properties": {}}
            }]
        }
    });
    std::fs::write(
        dir.join("future.yak.json"),
        serde_json::to_string(&sidecar).unwrap(),
    )
    .unwrap();

    let discovered = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(discovered.resident.len(), 1);
    let ext = super::connect_one(
        &discovered.resident[0],
        super::test_host_context(),
        &super::empty_model_cell(),
    );
    assert!(ext.is_dormant(), "the lazy plugin must not start eagerly");

    let err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(err.contains("unsupported protocol_version 2"), "{err}");
    assert!(
        err.contains("extension 'future'"),
        "a user-visible protocol failure must name the plugin: {err}"
    );
    assert_eq!(count_lines(&inits), 1);
    assert_eq!(count_lines(&calls), 0, "the refused call never ran");

    let err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(err.contains("unsupported protocol_version 2"), "{err}");
    assert!(
        err.contains("extension 'future'"),
        "the terminal error must keep naming the plugin: {err}"
    );
    assert_eq!(
        count_lines(&inits),
        1,
        "a second delegated call must not respawn the refused plugin"
    );
    assert_eq!(count_lines(&calls), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A crash-triggered respawn reruns the handshake, so a plugin that starts
/// advertising an unsupported generation only after a restart is refused
/// before the replayed call can reach it.
#[cfg(unix)]
#[test]
fn restart_revalidates_the_initialize_protocol_version_before_a_replay() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-restart");
    let script = dir.join("future");
    let count = dir.join("count");
    let calls = dir.join("calls");
    write_executable(
        &script,
        &format!(
            r#"#!/bin/sh
n=0
if [ -f "{count}" ]; then n=$(wc -l < "{count}"); fi
n=$((n+1))
printf 'spawn\n' >> "{count}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      if [ "$n" -eq 1 ]; then v=1; else v=2; fi
      printf '{{"id":%s,"result":{{"protocol_version":%s,"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id" "$v"
      ;;
    *call_tool*)
      printf 'call\n' >> "{calls}"
      printf '{{"id":%s,"result":"ran"}}\n' "$id"
      exit 0
      ;;
  esac
done
"#,
            count = count.display(),
            calls = calls.display()
        ),
    );

    let ext = super::tests::connect_stub(&script);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "the first supported handshake must succeed"
    );
    assert_eq!(
        ext.call_tool("ping", &json!({}), None, None, &mut |_| {})
            .unwrap()
            .text,
        "ran"
    );
    assert_eq!(count_lines(&calls), 1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while ext.is_alive() {
        assert!(
            Instant::now() < deadline,
            "the stub should exit after its reply"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(err.contains("unsupported protocol_version 2"), "{err}");
    assert_eq!(
        count_lines(&calls),
        1,
        "the restarted plugin must be refused before dispatch"
    );
    assert_eq!(
        count_lines(&count),
        2,
        "the pre-dispatch restart reran initialize"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Replies may omit the envelope `v` (legacy) or echo the host's revision,
/// but a different revision is a frame-shape failure — checked separately
/// from the plugin's protocol declaration.
#[cfg(unix)]
#[test]
fn a_reply_frame_version_is_checked_separately_from_protocol_version() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-frame");
    let script = dir.join("frame");
    write_executable(
        &script,
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      printf '{"id":%s,"v":2,"result":"ran"}\n' "$id"
      ;;
  esac
done
"#,
    );

    let ext = super::tests::connect_stub(&script);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "an absent protocol_version is the accepted legacy shape"
    );
    let err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(err.contains("frame version"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A model_request with an unsupported envelope `v` has a requester waiting:
/// the host must answer it with an explicit error instead of tailing the
/// frame and leaving that lane parked. An id-less frame has no waiter to
/// answer and keeps the ordinary diagnostics-tail noise semantics.
#[cfg(unix)]
#[test]
fn an_invalid_model_request_frame_gets_an_explicit_error_not_a_hang() {
    let dir = crate::core::testutil::scratch_dir("ext-proto-model-request");
    let script = dir.join("requester");
    let reply_file = dir.join("reply");
    write_executable(
        &script,
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"tools":[]}}}}\n' "$id"
      printf '{{"id":"m1","type":"model_request","v":2,"params":{{"prompt":"hi"}}}}\n'
      IFS= read -r reply
      printf '%s\n' "$reply" > "{reply_file}.tmp"
      mv "{reply_file}.tmp" "{reply_file}"
      ;;
  esac
done
"#,
            reply_file = reply_file.display()
        ),
    );

    let ext = super::tests::connect_stub(&script);
    assert!(crate::core::sync::lock(&ext.state).is_ok(), "handshake");
    let deadline = Instant::now() + Duration::from_secs(2);
    let reply = loop {
        if let Ok(reply) = std::fs::read_to_string(&reply_file) {
            break reply;
        }
        assert!(
            Instant::now() < deadline,
            "the model_request lane must not wait forever for a reply"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let reply: Value = serde_json::from_str(reply.trim()).unwrap();
    assert_eq!(reply["id"], "m1", "{reply}");
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("unsupported model_request frame version"),
        "the requester must receive the version error: {reply}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/reload` is the explicit retry for a terminal protocol refusal: even
/// when the entry and sidecar bytes (the reload fingerprint) stay unchanged,
/// the refused instance must be replaced by a fresh handshake. The plugin's
/// runtime answer lives outside the extension home with a non-extension
/// suffix, so discovery never reads it and only the runtime declaration
/// changes 2 -> 1 between the two handshakes.
#[cfg(unix)]
#[test]
fn reload_rehandshakes_a_terminal_protocol_error_even_with_an_unchanged_fingerprint() {
    let plugin_dir = crate::core::testutil::scratch_dir("ext-proto-reload");
    let state_dir = crate::core::testutil::scratch_dir("ext-proto-reload-state");
    let script = plugin_dir.join("future");
    let inits = state_dir.join("inits.log");
    let calls = state_dir.join("calls.log");
    let runtime = state_dir.join("version.reply");
    std::fs::write(&runtime, "2\n").unwrap();
    write_executable(
        &script,
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf 'init\n' >> "{inits}"
      v=$(cat "{runtime}")
      printf '{{"id":%s,"result":{{"protocol_version":%s,"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id" "$v"
      ;;
    *call_tool*)
      printf 'call\n' >> "{calls}"
      printf '{{"id":%s,"result":"ran"}}\n' "$id"
      ;;
  esac
done
"#,
            inits = inits.display(),
            calls = calls.display(),
            runtime = runtime.display()
        ),
    );

    let entry = discover_in(std::slice::from_ref(&plugin_dir), &[], 120)
        .unwrap()
        .resident
        .remove(0);
    let ext = super::connect_one(
        &entry,
        super::test_host_context(),
        &super::empty_model_cell(),
    );
    let err = match &*crate::core::sync::lock(&ext.state) {
        Err(reason) => reason.clone(),
        Ok(_) => panic!("the version 2 handshake must be refused"),
    };
    assert!(err.contains("unsupported protocol_version 2"), "{err}");
    let call_err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(
        call_err.contains("unsupported protocol_version 2")
            && call_err.contains("extension 'future'"),
        "an ordinary call repeats the terminal error without naming or retrying: {call_err}"
    );
    assert_eq!(count_lines(&inits), 1, "no automatic re-handshake");
    assert_eq!(count_lines(&calls), 0, "the refused call never ran");

    // Same entry bytes and no sidecar: the reload fingerprint cannot see
    // this runtime answer, so only the terminal refusal itself can make the
    // explicit reload re-handshake the plugin.
    std::fs::write(state_dir.join("version.reply.tmp"), "1\n").unwrap();
    std::fs::rename(state_dir.join("version.reply.tmp"), &runtime).unwrap();
    let mut host = Extensions {
        context: super::test_host_context(),
        model: super::empty_model_cell(),
        exts: vec![Arc::clone(&ext)],
        script_tools: Vec::new(),
    };
    host.reload_found(discover_in(std::slice::from_ref(&plugin_dir), &[], 120).unwrap());
    assert_eq!(host.exts.len(), 1);
    assert!(
        !Arc::ptr_eq(&ext, &host.exts[0]),
        "an explicit reload must build a fresh instance, not reuse the refused one"
    );
    assert!(
        crate::core::sync::lock(&host.exts[0].state).is_ok(),
        "the fresh handshake must recover with the runtime answer at 1"
    );
    assert_eq!(
        count_lines(&inits),
        2,
        "the reload performed one new handshake"
    );
    assert_eq!(
        host.exts[0]
            .call_tool("ping", &json!({}), None, None, &mut |_| {})
            .unwrap()
            .text,
        "ran"
    );
    assert_eq!(count_lines(&calls), 1);
    let _ = std::fs::remove_dir_all(&plugin_dir);
    let _ = std::fs::remove_dir_all(&state_dir);
}
