use super::*;

#[test]
fn inventory_requires_explicit_context_projection_without_changing_legacy_fields() {
    let context = json!({"thread": "t", "extension_inventory": {"plugins": []}, "cwd": "."});
    let legacy: Value = serde_json::from_str(&Ext::frame_line(
        &json!({"type": "call_tool"}),
        Some(&context),
        None,
    ))
    .unwrap();
    assert_eq!(legacy["context"], json!({"thread": "t", "cwd": "."}));
    let fields = vec!["extension_inventory".to_string()];
    let projected: Value = serde_json::from_str(&Ext::frame_line(
        &json!({"type": "call_tool"}),
        Some(&context),
        Some(&fields),
    ))
    .unwrap();
    assert_eq!(
        projected["context"],
        json!({"extension_inventory": {"plugins": []}})
    );
    let scalar: Value = serde_json::from_str(&Ext::frame_line(
        &json!({"type": "probe"}),
        Some(&json!(42)),
        None,
    ))
    .unwrap();
    assert_eq!(scalar["context"], 42);
}

#[test]
fn inventory_is_not_requested_by_an_empty_host() {
    let host = Extensions::empty();
    assert!(!host.wants_inventory_context());
    host.set_context(json!({"tool_names": []}));
    host.gate_tool_call(&json!({"tool": "probe", "tier": "read", "args": {}}))
        .unwrap();
    assert!(
        crate::core::sync::lock(&host.context)
            .get("extension_inventory")
            .is_none()
    );
}

#[test]
fn inventory_reports_scripts_as_declared_without_executing_them() {
    let dir = crate::core::testutil::scratch_dir("inventory-script");
    let entry = dir.join("stats");
    std::fs::create_dir(&entry).unwrap();
    std::fs::write(entry.join("main.py"), "# --- yak-tool: calculate\n# description: summarize\n# args: values (string) values\nraise RuntimeError('must not run')\n").unwrap();
    let found = manifest::discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let mut host = Extensions::empty();
    host.reload_found(found);
    let mut tools = Vec::new();
    host.mount_tools(&mut tools);
    let snapshot = host.inventory_context(&tools, &[], false, Vec::new());
    let plugin = &snapshot["plugins"][0];
    assert_eq!(plugin["name"], "stats");
    assert_eq!(plugin["state"], "declared");
    assert_eq!(plugin["startup"], "per_call");
    assert_eq!(plugin["tools"][0]["selection"]["exposed"], "calculate");
    drop(tools);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inventory_bounds_host_failure_reasons() {
    let mut host = Extensions::empty();
    host.exts.push(failed(
        "broken",
        "错".repeat(2000),
        Arc::clone(&host.context),
    ));
    let snapshot = host.inventory_context(&[], &[], false, Vec::new());
    let plugin = &snapshot["plugins"][0];
    assert_eq!(plugin["state"], "failed");
    let error = plugin["error"].as_str().unwrap();
    assert_eq!(error.chars().count(), 1025);
    assert!(error.ends_with('…'));
}

#[cfg(unix)]
#[test]
fn inventory_observes_dormant_tools_without_starting_them() {
    let host = tests::dormant_catalog_host(&["alpha", "beta"]);
    let mut tools = crate::agent::tools::builtin_tools();
    host.mount_tools(&mut tools);
    let snapshot = host.inventory_context(
        &tools,
        &["catalog__alpha".to_string()],
        true,
        vec!["disabled".to_string()],
    );
    let plugin = &snapshot["plugins"][0];
    assert_eq!(plugin["state"], "dormant");
    assert_eq!(plugin["exposure"], "discovery");
    assert_eq!(plugin["startup"], "on_call");
    assert_eq!(plugin["tools"][0]["selection"]["callable"], true);
    assert_eq!(plugin["tools"][1]["selection"]["callable"], false);
    assert_eq!(snapshot["configured_disabled"], json!(["disabled"]));
    assert!(host.exts[0].is_dormant());
    assert!(crate::core::sync::lock(&host.exts[0].conn).is_none());
    assert!(!snapshot.to_string().contains("parameters"));
    assert!(!snapshot.to_string().contains("command\""));
}

#[cfg(unix)]
#[test]
fn inventory_separates_search_access_from_call_access() {
    let host = tests::dormant_catalog_host(&["alpha"]);
    let mut tools = Vec::new();
    host.mount_tools(&mut tools);
    tools.retain(|tool| {
        tool.delegated_surface() != Some(crate::agent::tools::DelegatedSurface::Call)
    });
    let snapshot = host.inventory_context(&tools, &[], false, Vec::new());
    let selection = &snapshot["plugins"][0]["tools"][0]["selection"];
    assert_eq!(selection["discoverable"], true);
    assert_eq!(selection["callable"], false);
}

#[cfg(unix)]
fn diagnostic_host() -> Extensions {
    let mut host = Extensions::empty();
    let script = tests::write_stub_extension(
        "inventory",
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"context_fields":["extension_inventory"],"tools":[{"name":"read","tier":"read","parameters":{"type":"object","properties":{}}}]}}\n' "$id" ;;
  esac
done
"#,
    );
    host.exts
        .push(tests::connect_stub_ctx(&script, Arc::clone(&host.context)));
    host
}

#[cfg(unix)]
#[test]
fn inventory_tracks_collision_renaming_and_detects_stopped_residents() {
    let host = diagnostic_host();
    assert!(host.wants_inventory_context());
    let mut tools = crate::agent::tools::builtin_tools();
    host.mount_tools(&mut tools);
    let snapshot = host.inventory_context(&tools, &[], false, Vec::new());
    let plugin = &snapshot["plugins"][0];
    assert_eq!(plugin["state"], "ready");
    assert_eq!(
        plugin["tools"][0]["selection"]["exposed"],
        "inventory__read"
    );
    assert_eq!(plugin["tools"][0]["selection"]["callable"], true);
    host.set_context(json!({"extension_inventory": snapshot}));
    crate::core::sync::lock(&host.exts[0].conn)
        .as_ref()
        .unwrap()
        .dead
        .store(true, Ordering::Relaxed);
    host.gate_tool_call(&json!({"tool": "probe", "tier": "read", "args": {}}))
        .unwrap();
    assert_eq!(
        crate::core::sync::lock(&host.context)["extension_inventory"]["plugins"][0]["state"],
        "stopped"
    );
}

#[cfg(unix)]
#[test]
fn inventory_preserves_selection_and_omits_private_launch_metadata() {
    let host = diagnostic_host();
    let snapshot = host.inventory_context(&[], &[], true, Vec::new());
    let selection = snapshot["selection"].clone();
    host.set_context(json!({"extension_inventory": snapshot}));
    host.gate_tool_call(&json!({"tool": "probe", "tier": "read", "args": {}}))
        .unwrap();
    let context = crate::core::sync::lock(&host.context);
    let inventory = &context["extension_inventory"];
    assert_eq!(inventory["selection"], selection);
    assert_eq!(
        inventory["plugins"][0]["tools"][0]["selection"]["callable"],
        false
    );
    let plugin = &inventory["plugins"][0];
    for key in [
        "path", "target", "command", "env", "tail", "system", "schema",
    ] {
        assert!(plugin.get(key).is_none(), "unexpected private field {key}");
    }
}
