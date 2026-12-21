//! `extensions.required`: the strict config parse, the readiness rule and
//! the host marks that gate a running session. Every fixture is a scratch
//! stub; no installed plugin is started and the user's config is never read
//! (the config read lives in `set_required`, which these tests bypass).

#[cfg(unix)]
use super::manifest::discover_in;
use super::*;

/// A host over one scratch home, connected through the real discovery and
/// handshake path.
#[cfg(unix)]
fn host_of(dir: &Path) -> Extensions {
    let found = discover_in(std::slice::from_ref(&dir.to_path_buf()), &[], 120).unwrap();
    let mut host = Extensions::empty();
    host.reload_found(found);
    host
}

/// An eager resident stub that records its start and answers `initialize`
/// with `handshake` verbatim.
#[cfg(unix)]
fn resident_stub(dir: &Path, name: &str, handshake: &Value) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let reply = dir.join(format!("{name}.reply.json"));
    std::fs::write(&reply, serde_json::to_string(handshake).unwrap()).unwrap();
    let marker = dir.join(format!("{name}.started"));
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'started\n' >> '{marker}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":%s}}\n' "$id" "$(cat '{reply}')" ;;
  esac
done
"#,
            marker = marker.display(),
            reply = reply.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    marker
}

/// A resident stub that answers `initialize` and then exits on the next
/// frame: the crash lands after `ensure_alive`, which is the window the
/// post-crash respawn-and-retry covers.
#[cfg(unix)]
fn quitting_stub(dir: &Path, name: &str, handshake: &Value) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let reply = dir.join(format!("{name}.reply.json"));
    std::fs::write(&reply, serde_json::to_string(handshake).unwrap()).unwrap();
    let marker = dir.join(format!("{name}.started"));
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'started\n' >> '{marker}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":%s}}\n' "$id" "$(cat '{reply}')" ;;
    *) exit 0 ;;
  esac
done
"#,
            marker = marker.display(),
            reply = reply.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    marker
}

/// How many times a stub process was started (each start appends one line).
#[cfg(unix)]
fn start_lines(marker: &Path) -> usize {
    std::fs::read_to_string(marker)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

/// A resident stub whose process exits before answering, plus its `lazy`
/// sidecar: dormant until the host starts it, and either catalog shape the
/// caller wants to advertise/handshake.
#[cfg(unix)]
fn lazy_stub(dir: &Path, name: &str, handshake: &Value, declaration: &Value) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let reply = dir.join(format!("{name}.reply.json"));
    std::fs::write(&reply, serde_json::to_string(handshake).unwrap()).unwrap();
    let marker = dir.join(format!("{name}.started"));
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'started\n' >> '{marker}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":%s}}\n' "$id" "$(cat '{reply}')" ;;
  esac
done
"#,
            marker = marker.display(),
            reply = reply.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join(format!("{name}.yak.json")),
        json!({ "lazy": declaration }).to_string(),
    )
    .unwrap();
    marker
}

fn names(required: &[&str]) -> Vec<String> {
    required.iter().map(|name| name.to_string()).collect()
}

/// Kill a connected stub and reap it: the state of a crashed resident still
/// reads `Ok` until something asks the OS, which is exactly what the
/// readiness rule must not mistake for serving.
#[cfg(unix)]
fn kill_child(ext: &Arc<Ext>) {
    let mut guard = crate::core::sync::lock(&ext.conn);
    let conn = guard.as_mut().expect("the stub is connected");
    let mut child = crate::core::sync::lock(&conn.child);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn required_config_defaults_to_an_empty_list() {
    for root in [
        json!({}),
        json!({"extensions": {}}),
        json!({"extensions": {"required": []}}),
    ] {
        assert_eq!(
            required_from_root(&root).unwrap(),
            Vec::<String>::new(),
            "{root}"
        );
    }
}

#[test]
fn required_config_keeps_the_declared_names_in_order() {
    let root = json!({"extensions": {"required": ["storage", "approval", "storage"]}});
    assert_eq!(
        required_from_root(&root).unwrap(),
        vec!["storage".to_string(), "approval".to_string()],
        "duplicates are the same declaration, not two plugins"
    );
}

#[test]
fn required_config_rejects_a_non_object_table_or_non_list_value() {
    let err = required_from_root(&json!({"extensions": "plugins"})).unwrap_err();
    assert!(err.contains("\"extensions\" must be an object"), "{err}");
    for root in [
        json!({"extensions": {"required": null}}),
        json!({"extensions": {"required": "websearch"}}),
        json!({"extensions": {"required": {"websearch": true}}}),
    ] {
        let err = required_from_root(&root).unwrap_err();
        assert!(
            err.contains("\"extensions.required\" must be a list"),
            "{root}: {err}"
        );
    }
}

#[test]
fn required_config_rejects_non_string_and_blank_entries() {
    let err = required_from_root(&json!({"extensions": {"required": ["ok", 7]}})).unwrap_err();
    assert!(err.contains("required[1]"), "{err}");
    for entry in [json!(null), json!(""), json!("   ")] {
        let err = required_from_root(&json!({"extensions": {"required": [entry]}})).unwrap_err();
        assert!(
            err.contains("required[0]"),
            "a blank or non-string name is never dropped: {err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_ready_required_plugin_passes_the_gate() {
    let dir = crate::core::testutil::scratch_dir("ext-required-ready");
    resident_stub(&dir, "helper", &json!({"tools": []}));
    let mut host = host_of(&dir);
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    assert!(host.ensure_required().is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_required_plugin_is_refused_and_stays_visible() {
    let mut host = Extensions::empty();
    let err = host.mark_required(&names(&["absent"]), &[]).unwrap_err();
    assert!(
        err.contains("required plugin 'absent' is not ready"),
        "{err}"
    );
    assert!(err.contains("not installed"), "{err}");
    // the placeholder keeps refusing work: the name cannot vanish from the
    // host and silently re-open the gate
    assert!(host.ensure_required().is_err());
    assert!(
        host.plugin_names().iter().any(|row| row.contains("absent")),
        "{:?}",
        host.plugin_names()
    );
}

#[test]
fn a_disabled_required_plugin_is_refused_with_the_disabling_key() {
    let mut host = Extensions::empty();
    let err = host
        .mark_required(&names(&["websearch"]), &names(&["websearch"]))
        .unwrap_err();
    assert!(
        err.contains("disabled by config \"extensions.disabled\""),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn a_required_plugin_whose_initialize_failed_is_refused() {
    let dir = crate::core::testutil::scratch_dir("ext-required-failed-init");
    let script = dir.join("broken");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut host = host_of(&dir);
    let err = host.mark_required(&names(&["broken"]), &[]).unwrap_err();
    assert!(
        err.contains("required plugin 'broken' is not ready"),
        "{err}"
    );
    assert!(host.ensure_required().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn an_optional_plugin_failure_does_not_gate_the_session() {
    let dir = crate::core::testutil::scratch_dir("ext-required-optional");
    let script = dir.join("broken");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut host = host_of(&dir);
    assert!(host.mark_required(&[], &[]).is_ok());
    assert!(
        host.ensure_required().is_ok(),
        "an ordinary plugin keeps its old degrade-alone behaviour"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A required plugin that died is refused, never silently revived: a fresh
/// initialize could advertise another catalog (or no gate) than the one the
/// session approved. `/reload` is the explicit retry, and it re-handshakes
/// the required plugin instead of reusing the stale instance.
#[cfg(unix)]
#[test]
fn a_dead_required_plugin_is_refused_until_a_reload_rehandshakes_it() {
    let dir = crate::core::testutil::scratch_dir("ext-required-dead");
    resident_stub(
        &dir,
        "helper",
        &json!({"gate": true, "events": ["turn_start"], "tools": []}),
    );
    let mut host = host_of(&dir);
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    let crashed = Arc::clone(&host.exts[0]);
    kill_child(&crashed);
    let err = host.ensure_required().unwrap_err();
    assert!(
        err.contains("required plugin 'helper' is not ready"),
        "{err}"
    );
    assert!(err.contains("/reload"), "the fix is named: {err}");
    assert!(!crashed.is_alive(), "the check must not revive it in place");

    // the explicit retry: same file and fingerprint, still re-handshaked
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    assert!(!Arc::ptr_eq(&crashed, &host.exts[0]), "a fresh instance");
    assert!(host.ensure_required().is_ok());
    assert!(host.has_gate(), "the approval gate came back with it");
    assert!(host.subscribes("turn_start"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// An event delivery revives ordinary plugins (`emit` -> `send` ->
/// `ensure_alive`), but a required plugin must not come back that way: the
/// session approved its earlier handshake, and a silent new one could drop
/// the gate. The failure is noted, the process count stays at one.
#[cfg(unix)]
#[test]
fn a_crashed_required_plugin_is_not_revived_by_an_event() {
    let dir = crate::core::testutil::scratch_dir("ext-required-event-revive");
    let marker = resident_stub(
        &dir,
        "helper",
        &json!({"events": ["agent_start"], "tools": []}),
    );
    let mut host = host_of(&dir);
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    let ext = Arc::clone(&host.exts[0]);
    kill_child(&ext);
    let err = ext
        .send(&json!({"id": 1, "type": "event", "name": "agent_start", "params": {}}))
        .unwrap_err();
    assert!(err.contains("run /reload"), "{err}");
    assert_eq!(start_lines(&marker), 1, "no implicit restart");
    // the session-level delivery only notes the failure
    host.fire("agent_start", &json!({}));
    assert_eq!(start_lines(&marker), 1, "still no implicit restart");
    assert!(host.ensure_required().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A crash between the liveness check and the request takes the
/// respawn-and-retry path; for a required plugin that path refuses too,
/// instead of handing it a fresh initialize the session never reviewed.
#[cfg(unix)]
#[test]
fn a_crashed_required_plugin_is_not_revived_by_the_request_retry() {
    let dir = crate::core::testutil::scratch_dir("ext-required-retry-revive");
    let marker = quitting_stub(&dir, "helper", &json!({"tools": []}));
    let mut host = host_of(&dir);
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    let ext = Arc::clone(&host.exts[0]);
    let err = ext
        .request(
            &json!({"id": 4242, "type": "event", "name": "agent_start", "params": {}}),
            Duration::from_secs(2),
            None,
        )
        .unwrap_err();
    assert!(err.contains("run /reload"), "{err}");
    assert_eq!(start_lines(&marker), 1, "the retry must not spawn a child");
    assert!(host.ensure_required().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A reload that rebuilds a required plugin into a broken one must keep the
/// gate closed: the rebuilt instance's handshake failed, so the session has
/// no evidence the plugin can serve.
#[cfg(unix)]
#[test]
fn a_reload_that_breaks_a_required_plugin_keeps_the_gate_closed() {
    let dir = crate::core::testutil::scratch_dir("ext-required-broken-reload");
    resident_stub(&dir, "helper", &json!({ "gate": true, "tools": [] }));
    let mut host = host_of(&dir);
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    // the plugin file changes into one that cannot hand-shake at all
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(dir.join("helper"), "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(dir.join("helper"), std::fs::Permissions::from_mode(0o755)).unwrap();
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    let err = host.mark_required(&names(&["helper"]), &[]).unwrap_err();
    assert!(
        err.contains("required plugin 'helper' is not ready"),
        "{err}"
    );
    assert!(host.ensure_required().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The reserved fault display name is not an identity: a real plugin may
/// carry any name on disk, so the placeholder is told apart by having no
/// path and the real one is not removed by a malformed config read.
#[cfg(unix)]
#[test]
fn a_plugin_named_like_the_config_fault_placeholder_survives_it() {
    let dir = crate::core::testutil::scratch_dir("ext-required-fault-name");
    resident_stub(&dir, REQUIRED_CONFIG_FAULT, &json!({"tools": []}));
    let mut host = host_of(&dir);
    host.apply_required_root(&json!({"extensions": {"required": 5}}), &[])
        .unwrap_err();
    assert!(
        host.exts.iter().any(|ext| ext.path.is_some()),
        "the real plugin is not mistaken for the placeholder"
    );
    assert!(host.ensure_required().is_err(), "the fault still blocks");
    host.apply_required_root(&json!({"extensions": {}}), &[])
        .unwrap();
    assert!(host.ensure_required().is_ok());
    assert!(host.exts.iter().any(|ext| ext.path.is_some()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_required_script_tool_is_ready_from_its_manifest() {
    let dir = crate::core::testutil::scratch_dir("ext-required-script");
    let script = dir.join("stats");
    std::fs::write(
        &script,
        "#!/bin/sh\n# --- yak-tool: stats\n# description: summarize numbers\n# args: values (string) the numbers\necho\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut host = host_of(&dir);
    host.mark_required(&names(&["stats"]), &[]).unwrap();
    assert!(host.ensure_required().is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dropping_a_name_from_the_required_list_reopens_the_gate() {
    let mut host = Extensions::empty();
    assert!(host.mark_required(&names(&["absent"]), &[]).is_err());
    assert!(host.mark_required(&[], &[]).is_ok());
    assert!(host.ensure_required().is_ok());
    assert!(
        host.exts.is_empty(),
        "the placeholder goes with the mark: {:?}",
        host.plugin_names()
    );
}

/// A required lazy plugin is started, not merely declared: "required" means
/// the session depends on it, so the static catalog alone is not evidence
/// that it can serve.
#[cfg(unix)]
#[test]
fn a_required_lazy_plugin_is_started_and_verified() {
    let dir = crate::core::testutil::scratch_dir("ext-required-lazy-start");
    let tool = json!({
        "name": "echo",
        "description": "echo text",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
        "tier": "read"
    });
    let marker = lazy_stub(
        &dir,
        "helper",
        &json!({"tools": [tool]}),
        &json!({"description": "helper plugin", "tools": [tool]}),
    );
    let mut host = host_of(&dir);
    assert!(!marker.exists(), "discovery must not start a lazy plugin");
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    assert!(
        marker.exists(),
        "a required lazy plugin starts instead of waiting for its first call"
    );
    assert!(host.ensure_required().is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_required_lazy_plugin_whose_catalog_drifted_is_refused() {
    let dir = crate::core::testutil::scratch_dir("ext-required-lazy-drift");
    let declared = json!({
        "name": "echo",
        "description": "echo text",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
        "tier": "read"
    });
    let mut advertised = declared.clone();
    advertised["parameters"]["properties"]["text"]["type"] = json!("integer");
    lazy_stub(
        &dir,
        "helper",
        &json!({"tools": [advertised]}),
        &json!({"description": "helper plugin", "tools": [declared]}),
    );
    let mut host = host_of(&dir);
    let err = host.mark_required(&names(&["helper"]), &[]).unwrap_err();
    assert!(
        err.contains("required plugin 'helper' is not ready"),
        "{err}"
    );
    assert!(host.ensure_required().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `/reload` re-reads the config, so a required list it cannot parse must
/// leave the host refusing work — never drop the rebuilt plugins' lack of
/// marks and quietly re-open the gate.
#[test]
fn a_malformed_required_list_after_a_reload_keeps_the_gate_closed() {
    let mut host = Extensions::empty();
    let disabled: Vec<String> = Vec::new();
    host.apply_required_root(&json!({"extensions": {"required": []}}), &disabled)
        .unwrap();
    assert!(host.ensure_required().is_ok());
    let err = host
        .apply_required_root(&json!({"extensions": {"required": 5}}), &disabled)
        .unwrap_err();
    assert!(err.contains("extensions.required"), "{err}");
    let gate = host.ensure_required().unwrap_err();
    assert!(
        gate.contains("config \"extensions.required\" must be a list"),
        "{gate}"
    );
    // a readable list again clears the fault
    host.apply_required_root(&json!({"extensions": {}}), &disabled)
        .unwrap();
    assert!(host.ensure_required().is_ok());
}

/// A `/reload` rebuilds the host, so a required plugin it no longer finds
/// must leave a placeholder behind: the gate stays closed until the plugin
/// is reinstalled, instead of the name vanishing with the old host.
#[cfg(unix)]
#[test]
fn a_removed_required_plugin_leaves_the_session_refusing_work() {
    let dir = crate::core::testutil::scratch_dir("ext-required-reload-removed");
    resident_stub(&dir, "helper", &json!({"tools": []}));
    let mut host = host_of(&dir);
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    std::fs::remove_file(dir.join("helper")).unwrap();
    // the reload path: rebuild from discovery, then re-resolve the list
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    let err = host.mark_required(&names(&["helper"]), &[]).unwrap_err();
    assert!(err.contains("not installed"), "{err}");
    assert!(host.ensure_required().is_err());
    // reinstalling it and reloading restores service
    resident_stub(&dir, "helper", &json!({"tools": []}));
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    host.mark_required(&names(&["helper"]), &[]).unwrap();
    assert!(host.ensure_required().is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}
