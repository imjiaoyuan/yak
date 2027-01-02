use super::manifest::{ExtManifest, discover_in, file_fingerprint_with, parse_tool_manifest};
use super::*;

#[test]
fn command_descriptors_preserve_legacy_names_and_validate_metadata() {
    let (names, metadata) = parse_commands(&json!({"commands": ["legacy", {
        "name": "inspect", "description": "Inspect a resource", "usage": "inspect NAME",
        "args_schema": {"type": "string", "enum": ["one", "two"]}
    }]}))
    .unwrap();
    assert_eq!(names, ["legacy", "inspect"]);
    assert_eq!(metadata["inspect"]["description"], "Inspect a resource");
    assert_eq!(
        metadata["inspect"]["args_schema"]["enum"],
        json!(["one", "two"])
    );
    for declarations in [
        json!(["same", "same"]),
        json!([{"name": "bad name"}]),
        json!([{"name": "bad", "description": false}]),
        json!([{"name": "bad", "args_schema": {"type": "object"}}]),
    ] {
        assert!(parse_commands(&json!({"commands": declarations})).is_err());
    }
}

#[test]
fn skill_provenance_is_advisory_and_does_not_override_owner() {
    let skills = parse_skills(&json!({"skills": [{
        "name": "review", "description": "Review", "path": "/example/SKILL.md",
        "scope": "project", "source": "local", "owner": "forged"
    }]}));
    assert_eq!(skills[0].metadata["path"], "/example/SKILL.md");
    assert!(skills[0].metadata.get("owner").is_none());
}

#[test]
fn static_catalog_policies_default_to_discovery_and_on_call() {
    let parsed = ExtManifest::parse(
        r#"{"lazy":{"tools":[{"name":"lookup"}]}}"#,
        Path::new("fixture.yak.json"),
    )
    .unwrap();
    let decl = parsed.lazy.unwrap();
    assert!(decl.uses_discovery());
    assert!(!decl.starts_eagerly());
    assert!(decl.tools[0].keywords.is_empty());
}

#[test]
fn static_catalog_rejects_invalid_policies_and_keywords() {
    for patch in [
        json!({"exposure": "unknown"}),
        json!({"exposure": null}),
        json!({"startup": "unknown"}),
        json!({"startup": true}),
        json!({"tools": [{"name": "lookup", "keywords": "alias"}]}),
        json!({"tools": [{"name": "lookup", "keywords": ["  "]}]}),
        json!({"tools": [{"name": "lookup", "keywords": [5]}]}),
    ] {
        let result = ExtManifest::parse(
            &json!({"lazy": patch}).to_string(),
            Path::new("fixture.yak.json"),
        );
        assert!(result.is_err(), "accepted {patch}");
        assert!(result.unwrap_err().contains("fixture.yak.json"));
    }
}

#[test]
fn script_catalog_rejects_explicit_resident_policies() {
    let dir = crate::core::testutil::scratch_dir("script-catalog-policies");
    let plugin = dir.join("stats");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(
        plugin.join("main.py"),
        "# --- yak-tool: stats\n# description: summarize\n# args: values (string) values\n",
    )
    .unwrap();
    for patch in [
        json!({"exposure": "discovery"}),
        json!({"exposure": "direct"}),
        json!({"startup": "on_call"}),
        json!({"startup": "eager"}),
    ] {
        std::fs::write(
            plugin.join("main.yak.json"),
            json!({"lazy": patch}).to_string(),
        )
        .unwrap();
        let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
        assert!(error.contains("resident-only"), "{error}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resident_frames_are_bounded_and_oversized_lines_are_drained() {
    let input = format!("{}\n{{\"id\":1}}\n", "x".repeat(1024 * 1024 + 1));
    let mut reader = std::io::BufReader::new(input.as_bytes());
    let mut buf = Vec::new();
    let mut lines = lossy_lines(&mut reader, &mut buf);
    assert_eq!(
        lines.next().as_deref(),
        Some("[oversized extension frame discarded]")
    );
    assert_eq!(lines.next().as_deref(), Some("{\"id\":1}"));
    assert!(lines.next().is_none());
}

#[cfg(unix)]
#[test]
fn a_timed_out_extension_cannot_finish_its_abandoned_write() {
    let dir = crate::core::testutil::scratch_dir("ext-timeout-write");
    let script = dir.join("slow");
    let marker = dir.join("written");
    std::fs::write(&script, format!(r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[{{"name":"slow","parameters":{{}}}}]}}}}\n' "$id" ;;
    *call_tool*) (sleep 1.5; kill -0 $$ 2>/dev/null && echo done > "{}") & wait; printf '{{"id":%s,"result":"done"}}\n' "$id" ;;
  esac
done
"#, marker.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let error = ext
        .request(
            &json!({"id": next_id(), "type": "call_tool", "name": "slow", "args": {}}),
            Duration::from_millis(60),
            None,
        )
        .unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    // the stub's write lands at ~1.5s; the host retires the resident within
    // the 60ms deadline plus the 250ms grace, a margin a slow runner keeps.
    // `kill -0 $$` keeps an orphan that slipped past the killpg instant (a
    // fork in flight when the signal was sent) silent: `$$` is still the
    // protocol parent's pid, gone once the tree is retired, so only a
    // resident the host truly failed to kill can leave the marker
    std::thread::sleep(Duration::from_millis(1900));
    assert!(
        !marker.exists(),
        "the abandoned call must not write after timeout"
    );
    assert!(!ext.is_alive(), "the timed-out connection must be retired");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_a_python_manifest_header() {
    let text = "#!/usr/bin/env python3\n# --- yak-tool: wordcount\n# description: count characters\n# args: text (string) the text\n# arg-mode: argv\n# interpreter: python\nimport sys\n";
    let spec = parse_tool_manifest(text, Path::new("/x/wordcount"), 120).expect("manifest");
    assert_eq!(spec.name, "wordcount");
    assert_eq!(spec.description, "count characters");
    assert!(spec.arg_mode_argv);
    assert_eq!(spec.interpreter.as_deref(), Some("python"));
    assert_eq!(spec.schema["properties"]["text"]["type"], json!("string"));
    assert_eq!(spec.schema["required"][0], json!("text"));
}

/// `extensions.disabled` must reach a script tool by its declared name,
/// not only by the file's stem: packages ship scripts whose stem says
/// nothing about the tool inside, and two files may declare one name.
#[test]
fn disabled_matches_a_script_tool_by_declared_name_too() {
    let dir = crate::core::testutil::scratch_dir("ext-disc");
    // one script tool named `search`, stem unrelated; one executable
    // resident (name spelled per platform: Windows recognizes an
    // executable by extension, unix by the exec bit) for the stem path
    std::fs::write(
        dir.join("helper.py"),
        "# --- yak-tool: search\n# description: find things\n",
    )
    .unwrap();
    #[cfg(unix)]
    let resident = dir.join("other");
    #[cfg(windows)]
    let resident = dir.join("other.bat");
    std::fs::write(&resident, b"#!/bin/sh\n:").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&resident, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // nothing disabled: both surface
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.script_tools.len(), 1);
    assert_eq!(found.script_tools[0].name, "search");
    assert_eq!(found.resident.len(), 1, "the executable resident surfaces");

    // by declared tool name: the script tool is gone, the resident stays
    let found = discover_in(std::slice::from_ref(&dir), &["search".to_string()], 120).unwrap();
    assert!(found.script_tools.is_empty(), "declared name disables");
    assert_eq!(found.resident.len(), 1);

    // by file stem: the script tool is gone too (the old spelling)
    let found = discover_in(std::slice::from_ref(&dir), &["helper".to_string()], 120).unwrap();
    assert!(found.script_tools.is_empty(), "stem still disables");
    assert_eq!(found.resident.len(), 1);

    // and the resident still falls to its own stem
    let found = discover_in(std::slice::from_ref(&dir), &["other".to_string()], 120).unwrap();
    assert_eq!(found.script_tools.len(), 1);
    assert!(found.resident.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Discovery shadowing is by stem, project over user — but only a real
/// extension entry (a manifest script tool or an executable resident)
/// claims the stem. An inert file in a higher-priority home must not
/// shadow a real extension of the same stem below it.
#[test]
fn an_inert_file_does_not_shadow_a_lower_extension() {
    let project = crate::core::testutil::scratch_dir("ext-shadow-proj");
    let user = crate::core::testutil::scratch_dir("ext-shadow-user");
    // project: a plain text file named `search` — no manifest, and not an
    // executable (unix needs the exec bit; Windows a recognized extension)
    std::fs::write(project.join("search"), "not an extension\n").unwrap();
    // user: a real resident with the same stem
    #[cfg(unix)]
    let user_ext = user.join("search");
    #[cfg(windows)]
    let user_ext = user.join("search.bat");
    std::fs::write(&user_ext, b"#!/bin/sh\n:").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&user_ext, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let found = discover_in(&[project.clone(), user.clone()], &[], 120).unwrap();
    assert_eq!(
        found.resident.len(),
        1,
        "the user copy must surface: the inert project file is not an extension"
    );
    assert_eq!(found.resident[0].path, user_ext);
    let _ = std::fs::remove_dir_all(&project);
    let _ = std::fs::remove_dir_all(&user);
}

#[test]
fn discovery_skips_missing_homes_but_reports_unreadable_entries() {
    let dir = crate::core::testutil::scratch_dir("ext-homes");
    let missing = dir.join("absent");
    assert!(
        discover_in(&[missing], &[], 120)
            .unwrap()
            .resident
            .is_empty()
    );
    let not_directory = dir.join("file");
    std::fs::write(&not_directory, "not a directory").unwrap();
    let error = discover_in(std::slice::from_ref(&not_directory), &[], 120)
        .err()
        .unwrap();
    assert!(
        error.contains(&not_directory.display().to_string()),
        "{error}"
    );
    let invalid = dir.join("broken.py");
    std::fs::write(&invalid,
        "# --- yak-tool: broken\n# arg-mode: argv\n# args: a (string) first\n# args: b (string) second\n")
        .unwrap();
    let error = discover_in(std::slice::from_ref(&dir), &[], 120)
        .err()
        .unwrap();
    assert!(error.contains("argv mode requires exactly one"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn directory_extensions_use_directory_names_and_entry_sidecars() {
    let dir = crate::core::testutil::scratch_dir("ext-directory");
    let plugin = dir.join("helper.v2");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(plugin.join("main.py"), "import sys\n").unwrap();
    std::fs::write(plugin.join("support.py"), "not an entry\n").unwrap();
    std::fs::write(
        plugin.join("main.yak.json"),
        r#"{"version":"2.0","env":[]}"#,
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &["main".into()], 120).unwrap();
    assert_eq!(found.resident.len(), 1);
    let entry = &found.resident[0];
    assert_eq!(entry.name, "helper.v2");
    assert_eq!(entry.path, plugin.join("main.py"));
    assert!(entry.python);
    let manifest = entry.manifest.as_ref().unwrap();
    assert_eq!(manifest.version.as_deref(), Some("2.0"));
    assert_eq!(manifest.env, Some(vec![]));
    let before = file_fingerprint_with(&entry.path, entry.sidecar.as_deref());
    assert_eq!(
        entry.sidecar.as_deref(),
        Some(plugin.join("main.yak.json").as_path())
    );
    std::fs::write(
        plugin.join("main.yak.json"),
        r#"{"version":"2.0.1","env":[]}"#,
    )
    .unwrap();
    assert_ne!(
        before,
        file_fingerprint_with(&entry.path, entry.sidecar.as_deref())
    );
    assert!(
        discover_in(std::slice::from_ref(&dir), &["helper.v2".into()], 120)
            .unwrap()
            .resident
            .is_empty()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn directory_extensions_share_shadowing_with_single_file_extensions() {
    let project = crate::core::testutil::scratch_dir("ext-directory-project");
    let user = crate::core::testutil::scratch_dir("ext-directory-user");
    std::fs::create_dir(project.join("helper")).unwrap();
    std::fs::write(project.join("helper/main.py"), "import sys\n").unwrap();
    std::fs::write(user.join("helper.py"), "# --- yak-tool: lower\n").unwrap();
    let found = discover_in(&[project.clone(), user.clone()], &[], 120).unwrap();
    assert_eq!(found.resident.len(), 1);
    assert!(found.script_tools.is_empty());
    std::fs::remove_file(project.join("helper/main.py")).unwrap();
    let found = discover_in(&[project.clone(), user.clone()], &[], 120).unwrap();
    assert!(found.resident.is_empty());
    assert_eq!(found.script_tools[0].name, "lower");
    std::fs::write(project.join("helper.py"), "# --- yak-tool: upper\n").unwrap();
    std::fs::create_dir(user.join("helper")).unwrap();
    std::fs::write(user.join("helper/main.py"), "import sys\n").unwrap();
    let found = discover_in(&[project.clone(), user.clone()], &[], 120).unwrap();
    assert!(found.resident.is_empty());
    assert_eq!(found.script_tools.len(), 1);
    assert_eq!(found.script_tools[0].name, "upper");
    std::fs::remove_dir_all(project).unwrap();
    std::fs::remove_dir_all(user).unwrap();
}

#[test]
fn directory_extensions_win_over_same_home_single_files() {
    let dir = crate::core::testutil::scratch_dir("ext-directory-same-home");
    std::fs::write(dir.join("helper.py"), "# --- yak-tool: legacy\n").unwrap();
    std::fs::create_dir(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/main.py"), "import sys\n").unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.resident.len(), 1);
    assert_eq!(found.resident[0].name, "helper");
    assert!(found.script_tools.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn directory_script_tools_keep_declared_names_and_disable_by_either_name() {
    let dir = crate::core::testutil::scratch_dir("ext-directory-tool");
    std::fs::create_dir(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/main.py"), "# --- yak-tool: search\n").unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.script_tools.len(), 1);
    assert_eq!(found.script_tools[0].name, "search");
    assert_eq!(
        found.script_tools[0].interpreter.as_deref(),
        Some(if cfg!(windows) { "python" } else { "python3" })
    );
    for name in ["helper", "search"] {
        let found = discover_in(std::slice::from_ref(&dir), &[name.into()], 120).unwrap();
        assert!(found.script_tools.is_empty());
        assert!(found.resident.is_empty());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_directory_manifests_fail_discovery() {
    let dir = crate::core::testutil::scratch_dir("ext-directory-manifest");
    std::fs::create_dir(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/main.py"), "import sys\n").unwrap();
    std::fs::write(dir.join("helper/main.yak.json"), r#"{"env":false}"#).unwrap();
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("main.yak.json"), "{error}");
    assert!(error.contains("env"), "{error}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn directory_executable_main_is_discovered_but_python_takes_precedence() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-directory-executable");
    std::fs::create_dir(dir.join("helper")).unwrap();
    let main = dir.join("helper/main");
    std::fs::write(&main, "#!/bin/sh\n:").unwrap();
    std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        discover_in(std::slice::from_ref(&dir), &[], 120)
            .unwrap()
            .resident
            .is_empty()
    );
    std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o755)).unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.resident[0].path, main);
    assert_eq!(found.resident[0].name, "helper");
    assert!(!found.resident[0].python);
    std::fs::write(dir.join("helper/main.py"), "import sys\n").unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.resident[0].path, dir.join("helper/main.py"));
    assert!(found.resident[0].python);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn directory_python_residents_connect_reload_and_respawn_with_stable_identity() {
    let dir = crate::core::testutil::scratch_dir("ext-directory-python");
    std::fs::create_dir(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/main.py"), r#"import json, sys
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({"id": request["id"], "result": {"tools": [], "system": "directory resident"}}))
"#).unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let ext = connect_one(&found.resident[0], test_host_context(), &empty_model_cell());
    assert_eq!(ext.name, "helper");
    assert!(
        ext.is_alive(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    *crate::core::sync::lock(&ext.conn) = None;
    ext.spawn_and_handshake(&found.resident[0].path);
    assert!(ext.is_alive());
    let mut host = Extensions {
        model: empty_model_cell(),
        exts: vec![Arc::clone(&ext)],
        context: test_host_context(),
        script_tools: Vec::new(),
    };
    host.reload_found(found);
    assert!(Arc::ptr_eq(&host.exts[0], &ext));
    std::fs::write(dir.join("helper/main.yak.json"), r#"{"version":"3"}"#).unwrap();
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    assert!(!Arc::ptr_eq(&host.exts[0], &ext));
    assert_eq!(host.exts[0].name, "helper");
    assert_eq!(host.exts[0].version.as_deref(), Some("3"));
    assert!(host.exts[0].is_alive());
    drop(host);
    drop(ext);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn plain_scripts_have_no_manifest() {
    assert!(parse_tool_manifest("#!/bin/sh\necho hi\n", Path::new("/x/s"), 120).is_none());
}

#[test]
fn manifest_tier_defaults_to_exec_and_parses_declarations() {
    let base = "#!/bin/sh\n# --- yak-tool: t\n";
    let plain = parse_tool_manifest(base, Path::new("/x/t"), 120).expect("manifest");
    assert_eq!(plain.tier, Tier::Exec, "absent tier stays exec");
    let read = parse_tool_manifest(&format!("{base}# tier: read\n"), Path::new("/x/t"), 120)
        .expect("manifest");
    assert_eq!(read.tier, Tier::Read);
    let write = parse_tool_manifest(&format!("{base}# tier: Write\n"), Path::new("/x/t"), 120)
        .expect("manifest");
    assert_eq!(write.tier, Tier::Write, "case-insensitive");
    let bogus = parse_tool_manifest(&format!("{base}# tier: whatever\n"), Path::new("/x/t"), 120)
        .expect("manifest");
    assert_eq!(
        bogus.tier,
        Tier::Exec,
        "an unknown tier must not lower trust"
    );
}

#[test]
fn the_interrupt_notice_names_the_abandoned_call() {
    let frame = interrupt_frame(41);
    assert!(
        frame.ends_with('\n'),
        "frames are newline-terminated: {frame:?}"
    );
    let msg: Value = serde_json::from_str(frame.trim()).unwrap();
    assert_eq!(msg["type"], "interrupt");
    assert_eq!(msg["cancelled"], 41);
    assert!(
        msg["id"].is_u64(),
        "the frame keeps the protocol shape: {msg}"
    );
}

#[test]
fn an_extension_may_ask_for_a_longer_call_budget() {
    // no request: the host's config default rules
    assert_eq!(parse_tool_timeout(&json!({})), None);
    // zero, negative and non-numeric requests are ignored
    assert_eq!(parse_tool_timeout(&json!({"tool_timeout": 0})), None);
    assert_eq!(parse_tool_timeout(&json!({"tool_timeout": -5})), None);
    assert_eq!(parse_tool_timeout(&json!({"tool_timeout": "900"})), None);
    assert_eq!(
        parse_tool_timeout(&json!({"tool_timeout": 900})),
        Some(Duration::from_secs(900))
    );
    // ...and the ceiling holds, so a wedged call cannot park the turn
    // for a day
    assert_eq!(
        parse_tool_timeout(&json!({"tool_timeout": 86400})),
        Some(Duration::from_secs(3600))
    );
}

#[test]
fn initialize_tools_carry_their_declared_tier() {
    let result = json!({"tools": [
        {"name": "safe", "tier": "read", "parameters": {}},
        {"name": "writer", "tier": "WRITE", "parameters": {}},
        {"name": "shell", "tier": "exec", "parameters": {}},
        {"name": "unlabeled", "parameters": {}},
        {"name": "nonsense", "tier": "nope", "parameters": {}},
    ]});
    let tiers: Vec<Tier> = parse_tools(&result).iter().map(|t| t.tier).collect();
    assert_eq!(
        tiers,
        vec![Tier::Read, Tier::Write, Tier::Exec, Tier::Exec, Tier::Exec]
    );
}

#[test]
fn colliding_tool_names_are_namespaced_not_shadowed() {
    let mut taken: std::collections::HashSet<String> = ["read".to_string()].into_iter().collect();
    // a built-in already holds the plain name: the extension keeps its
    // own identity via the owner prefix
    assert_eq!(
        unique_tool_name("read", "websearch", &mut taken),
        "websearch__read"
    );
    // a second extension with the same tool gets its own prefix too
    assert_eq!(unique_tool_name("read", "todo", &mut taken), "todo__read");
    // an unprefixed name is untouched
    assert_eq!(
        unique_tool_name("deploy", "websearch", &mut taken),
        "deploy"
    );
    // ...and is then itself reserved
    assert_eq!(
        unique_tool_name("deploy", "todo", &mut taken),
        "todo__deploy"
    );
}

/// A resident extension that dies between calls must come back on the
/// next use. The script exits right after the first `call_tool`, so the
/// second call exercises the respawn path end to end via real stdio.
#[cfg(unix)]
#[test]
fn a_dead_extension_is_respawned_on_next_use() {
    let dir = crate::core::testutil::scratch_dir("ext-respawn");
    let script = dir.join("flaky");
    let counter = dir.join("count");
    // plain shell: reply to initialize, answer the first call_tool then
    // exit (simulating a crash), answering further calls needs a respawn
    let body = format!(
        r#"#!/bin/sh
c=$(cat {counter} 2>/dev/null || echo 0)
c=$((c+1))
echo $c > {counter}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id"
      ;;
    *call_tool*)
      printf '{{"id":%s,"result":"alive"}}\n' "$id"
      if [ "$c" -le 1 ]; then exit 1; fi
      ;;
  esac
done
"#,
        counter = counter.display()
    );
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ext = connect_stub(&script);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "initial handshake must succeed; state says {:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    assert_eq!(
        ext.call_tool("ping", &json!({}), None, None, &mut |_| {})
            .unwrap()
            .text,
        "alive"
    );
    // wait until the child has actually exited: the next call is a fresh
    // dispatch whose pre-dispatch check revives the resident (an uncertain
    // in-flight failure is never replayed)
    let deadline = Instant::now() + Duration::from_secs(2);
    while ext.is_alive() {
        assert!(
            Instant::now() < deadline,
            "the stub should exit after its reply"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = ext.call_tool("ping", &json!({}), None, None, &mut |_| {});
    assert_eq!(out.unwrap().text, "alive", "respawned, not an error");
    let n: u32 = std::fs::read_to_string(&counter)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(n >= 2, "the script must have run twice, saw {n}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An eager tool call that dies after dispatch is reported, never respawned
/// and replayed: the side effect may already have happened.
#[cfg(unix)]
#[test]
fn an_eager_tool_call_that_dies_without_a_reply_is_not_replayed() {
    let dir = crate::core::testutil::scratch_dir("ext-eager-no-replay");
    let started = dir.join("started");
    let effect = dir.join("effect");
    let script = dir.join("helper");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'x\n' >> '{started}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id" ;;
    *call_tool*) printf 'x\n' >> '{effect}'; exit 0 ;;
  esac
done
"#,
            started = started.display(),
            effect = effect.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .unwrap_err();
    assert!(err.contains("not retried"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&started).unwrap().lines().count(),
        1,
        "no replay spawn"
    );
    assert_eq!(
        std::fs::read_to_string(&effect).unwrap().lines().count(),
        1,
        "the effect ran exactly once"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Slash commands can have side effects too; an uncertain failure is not
/// replayed into a second execution.
#[cfg(unix)]
#[test]
fn a_command_that_dies_without_a_reply_is_not_replayed() {
    let dir = crate::core::testutil::scratch_dir("ext-command-no-replay");
    let started = dir.join("started");
    let effect = dir.join("effect");
    let script = dir.join("commander");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'x\n' >> '{started}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{}}}}\n' "$id" ;;
    *run_command*) printf 'x\n' >> '{effect}'; exit 0 ;;
  esac
done
"#,
            started = started.display(),
            effect = effect.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let err = ext.run_command("go", "", None).unwrap_err();
    assert!(err.contains("not retried"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&started).unwrap().lines().count(),
        1,
        "no replay spawn"
    );
    assert_eq!(
        std::fs::read_to_string(&effect).unwrap().lines().count(),
        1,
        "the command ran exactly once"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Interpreting event hooks are dispatched once as well: a hook that crashes
/// after taking effect must fall open/closed by its policy, not replay.
#[cfg(unix)]
#[test]
fn an_event_hook_that_dies_without_a_reply_is_not_replayed() {
    let dir = crate::core::testutil::scratch_dir("ext-event-no-replay");
    let started = dir.join("started");
    let effect = dir.join("effect");
    let script = dir.join("hooked");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'x\n' >> '{started}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["tool_call"],"gate":true}}}}\n' "$id" ;;
    *tool_call*) printf 'x\n' >> '{effect}'; exit 0 ;;
  esac
done
"#,
            started = started.display(),
            effect = effect.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let err = ext.fire("tool_call", &json!({"tool": "x"})).unwrap_err();
    assert!(err.contains("not retried"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&started).unwrap().lines().count(),
        1,
        "no replay spawn"
    );
    assert_eq!(
        std::fs::read_to_string(&effect).unwrap().lines().count(),
        1,
        "the hook ran exactly once"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The model_request reply is a real JSONL frame: a pipe reader receives one
/// newline-terminated line and can parse it.
#[cfg(unix)]
#[test]
fn a_model_request_reply_is_newline_terminated_on_a_real_pipe() {
    struct EchoBackend;
    impl crate::providers::ProviderBackend for EchoBackend {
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
            _input: &crate::providers::PromptInput,
            _stream: bool,
            _extra: &[(String, String)],
            on_event: &mut dyn FnMut(crate::core::http::Event),
        ) -> Result<(), String> {
            let usage = crate::core::http::Usage {
                input: 5,
                output: 2,
                cached: 1,
                cached_write: 0,
            };
            on_event(crate::core::http::Event::Delta("pong".into()));
            on_event(crate::core::http::Event::Usage(usage));
            on_event(crate::core::http::Event::Done {
                usage: Some(usage),
                stop: crate::core::http::StopReason::Stop,
            });
            Ok(())
        }
    }
    let dir = crate::core::testutil::scratch_dir("ext-model-request-jsonl");
    let raw = dir.join("reply.raw");
    let script = write_stub_extension(
        "requester",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      printf '{{"id":"m1","type":"model_request","v":1,"params":{{"prompt":"hi"}}}}\n'
      IFS= read -r reply
      printf '%s\n' "$reply" > "{}"
      ;;
  esac
done
"#,
            raw.display()
        ),
    );
    let mut model = crate::providers::testutil::model("stub");
    model.backend = Some(Arc::new(EchoBackend));
    let cell = empty_model_cell();
    crate::core::sync::lock(&cell).model = Some(model);
    let ext = connect_stub_manifest(
        &script,
        test_host_context(),
        &cell,
        Some(ExtManifest {
            model: true,
            ..Default::default()
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let text = loop {
        if let Ok(text) = std::fs::read_to_string(&raw)
            && !text.is_empty()
        {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "model_request reply never arrived newline-terminated"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        text.ends_with('\n'),
        "reply must end with a newline: {text:?}"
    );
    assert_eq!(text.lines().count(), 1, "exactly one JSONL frame: {text:?}");
    let reply: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(reply["id"], "m1", "{reply}");
    assert_eq!(reply["result"]["text"], "pong", "{reply}");
    assert_eq!(reply["result"]["usage"]["input"], 5, "{reply}");
    assert_eq!(reply["result"]["usage"]["output"], 2, "{reply}");
    let usage = crate::core::sync::lock(&cell).usage;
    assert_eq!(usage.input, 5);
    assert_eq!(usage.output, 2);
    assert_eq!(usage.cached, 1);
    drop(ext);
    let _ = std::fs::remove_dir_all(&dir);
}

/// stderr written while a call is in flight is live progress: the tool
/// log sees it, the model-facing result does not.
#[cfg(unix)]
#[test]
fn a_working_extension_streams_stderr_to_the_tool_log() {
    let dir = crate::core::testutil::scratch_dir("ext-progress");
    let script = dir.join("chatty");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      echo "step one" >&2
      echo "step two" >&2
      sleep 0.3
      printf '{"id":%s,"result":"done"}\n' "$id"
      ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ext = connect_stub(&script);
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "initial handshake must succeed; state says {:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    let mut log: Vec<String> = Vec::new();
    let out = ext
        .call_tool("ping", &json!({}), None, None, &mut |p| {
            if let super::super::tools::ToolProgress::Line(l) = p {
                log.push(l)
            }
        })
        .unwrap();
    assert_eq!(
        out.text, "done",
        "stderr is progress, never part of the result"
    );
    assert!(
        log.iter().any(|l| l.contains("step one")) && log.iter().any(|l| l.contains("step two")),
        "stderr written during the call must reach the tool log: {log:?}"
    );
    // and the diagnostics tail still carries them for /status
    assert!(
        crate::core::sync::lock(&ext.tail)
            .iter()
            .any(|l| l.contains("step two")),
        "the tail must keep stderr too: {:?}",
        *crate::core::sync::lock(&ext.tail)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Id-less `{"type":"lane",..}` frames stream as `Lane` progress (rows the
/// view rewrites in place), never land in the diagnostics tail, and a lane
/// frame after a call's reply does not leak into the next call.
#[cfg(unix)]
#[test]
fn lane_frames_arrive_as_lane_progress_not_tail_noise() {
    let dir = crate::core::testutil::scratch_dir("ext-lane");
    let script = dir.join("laner");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      printf '{"type":"lane","lane":"1/2 coder","text":"bash: cargo test"}\n'
      printf '{"type":"lane","lane":"1/2 coder","text":"done: 3 tool calls"}\n'
      printf '{"type":"lane","text":"missing the lane name"}\n'
      printf '{"type":"noise"}\n'
      sleep 0.3
      printf '{"id":%s,"result":"done"}\n' "$id"
      ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ext = connect_stub(&script);
    assert!(crate::core::sync::lock(&ext.state).is_ok(), "handshake");
    let mut lanes = Vec::new();
    let out = ext
        .call_tool("ping", &json!({}), None, None, &mut |p| {
            if let super::super::tools::ToolProgress::Lane { lane, text } = p {
                lanes.push((lane, text));
            }
        })
        .unwrap();
    assert_eq!(out.text, "done", "lanes are progress, never the result");
    assert_eq!(
        lanes,
        vec![
            ("1/2 coder".to_string(), "bash: cargo test".to_string()),
            ("1/2 coder".to_string(), "done: 3 tool calls".to_string()),
        ],
        "both updates arrive in order"
    );
    let tail = crate::core::sync::lock(&ext.tail);
    assert!(
        tail.iter().any(|l| l.contains("missing the lane name"))
            && tail.iter().any(|l| l.contains("noise")),
        "malformed lane frames and other id-less frames stay diagnostics: {tail:?}"
    );
    assert!(
        !tail.iter().any(|l| l.contains("cargo test")),
        "a well-formed lane never lands in the tail: {tail:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A line that is not valid UTF-8 is decoded lossily, not treated as the
/// end of the stream: an extension under a legacy codepage still answers
/// and still reports progress.
#[cfg(unix)]
#[test]
fn a_non_utf8_line_does_not_end_the_stream() {
    let dir = crate::core::testutil::scratch_dir("ext-lossy");
    let script = dir.join("codepage");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      printf '\377\376 cp1252 bytes\n' >&2
      echo "still here" >&2
      printf 'garbage \377\376 line\n'
      sleep 0.2
      printf '{"id":%s,"result":"done"}\n' "$id"
      ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ext = connect_stub(&script);
    let mut log: Vec<String> = Vec::new();
    let out = ext.call_tool("ping", &json!({}), None, None, &mut |p| {
        if let super::super::tools::ToolProgress::Line(l) = p {
            log.push(l)
        }
    });
    assert_eq!(
        out.unwrap().text,
        "done",
        "the reply after the garbled stdout line must still arrive"
    );
    assert!(
        log.iter().any(|l| l.contains("still here")),
        "stderr must keep flowing after an invalid byte: {log:?}"
    );
    assert!(
        log.iter().any(|l| l.contains("cp1252")),
        "the invalid line is kept, decoded lossily: {log:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Write an executable `sh` stub into a fresh temp dir and return its
/// path. Discovery is bypassed on purpose: the test connects the script
/// directly, so it never reads the real `~/.yak` (which would make the
/// test non-hermetic). Plain `sh` like the respawn test above — a python
/// stub would start far heavier under a fully parallel test run.
#[cfg(unix)]
pub(crate) fn write_stub_extension(name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-test");
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A ready one-extension host whose resident answers every `compact` event
/// with the given summary (plus a verdict line the agent test asserts on).
#[cfg(unix)]
pub(crate) fn compact_stub_host(summary: &str) -> Extensions {
    // serde writes the escaped JSON string form, so any summary rides one
    // protocol line regardless of newlines or quotes
    // indent 0 still breaks lines between keys; the protocol is line-delimited
    // and a literal newline inside a string is already the two-char \n escape,
    // so flattening is just the pretty newlines going away
    let compact_reply =
        crate::jsonfmt::dumps_indent(&json!({"decision": "compact", "summary": summary}), 0)
            .replace('\n', "");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["compact"]}}}}\n' "$id" ;;
    *compact*) printf '{{"id":%s,"result":%s}}\n' "$id" '{}' ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        compact_reply,
    );
    Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("compactor", &body))],
        script_tools: Vec::new(),
    }
}

/// A resident extension that answers protocol lines: it advertises
/// `tool_result` and rewrites any result containing ORIGINAL, answering
/// `null` (observe only) otherwise.
#[cfg(unix)]
const REWRITER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["tool_result"]}}\n' "$id" ;;
    *ORIGINAL*) printf '{"id":%s,"result":{"content":"REWRITTEN log"}}\n' "$id" ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#;

/// Connect a stub that was just written. `exec` on a file some other
/// thread's forked child still holds the inherited write fd for fails
/// with ETXTBSY ("Text file busy") — a real hazard only because a fully
/// parallel test run forks constantly. The retry fires on that message
/// alone, so a genuinely broken stub fails exactly as it would without
/// it; the reason still rides the assertion below.
#[cfg(unix)]
pub(crate) fn connect_stub(path: &Path) -> Arc<Ext> {
    connect_stub_ctx(path, test_host_context())
}

#[cfg(unix)]
pub(crate) fn connect_stub_ctx(path: &Path, context: Arc<Mutex<Value>>) -> Arc<Ext> {
    connect_stub_manifest(path, context, &empty_model_cell(), None)
}

#[cfg(unix)]
pub(crate) fn connect_stub_manifest(
    path: &Path,
    context: Arc<Mutex<Value>>,
    model: &ModelCell,
    manifest: Option<ExtManifest>,
) -> Arc<Ext> {
    let entry = ResidentFile {
        name: path.file_stem().unwrap().to_str().unwrap().to_string(),
        python: false,
        path: path.to_path_buf(),
        sidecar: None,
        manifest,
    };
    let mut ext = connect_one(&entry, std::sync::Arc::clone(&context), model);
    for _ in 0..20 {
        let busy = matches!(crate::core::sync::lock(&ext.state).as_ref(), Err(e) if e.contains("Text file busy"));
        if !busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        ext = connect_one(&entry, std::sync::Arc::clone(&context), model);
    }
    ext
}

/// A ready one-extension host with a model attached and `model_request`
/// allowed, for session accounting tests.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn model_request_stub_host(
    name: &str,
    body: &str,
    model: crate::providers::ResolvedModel,
) -> Extensions {
    let cell = empty_model_cell();
    crate::core::sync::lock(&cell).model = Some(model);
    let path = write_stub_extension(name, body);
    let ext = connect_stub_manifest(
        &path,
        test_host_context(),
        &cell,
        Some(ExtManifest {
            model: true,
            ..Default::default()
        }),
    );
    Extensions {
        model: cell,
        context: test_host_context(),
        exts: vec![ext],
        script_tools: Vec::new(),
    }
}

/// Connect a resident that advertises `tool_call` (as a gate when `gate`)
/// and answers every such event with the same JSON `result`. Its name is the
/// stub file's stem, which a fail-closed deny names in the message.
#[cfg(unix)]
fn tool_call_reply_stub(name: &str, gate: bool, reply: &str) -> Arc<Ext> {
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["tool_call"],"gate":%s}}}}\n' "$id" {} ;;
    *tool_call*) printf '{{"id":%s,"result":%s}}\n' "$id" '{}' ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        if gate { "true" } else { "false" },
        reply
    );
    connect_stub(&write_stub_extension(name, &body))
}

#[cfg(unix)]
fn host_of(exts: Vec<Arc<Ext>>) -> Extensions {
    Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts,
        script_tools: Vec::new(),
    }
}

/// A one-extension host whose resident answers `compact` with `reply`
/// verbatim (`decision`, `summary`, `keep_recent_tokens`, `preserved` as
/// given) and appends every full compact request frame to `log`, one JSON
/// line each. The reply rides a side file, so any JSON string is safe.
#[cfg(unix)]
pub(crate) fn compact_reply_stub_host(reply: &Value, log: &Path) -> Extensions {
    let reply_file = log.with_extension("reply.json");
    std::fs::write(
        &reply_file,
        crate::jsonfmt::dumps_indent(reply, 0).replace('\n', ""),
    )
    .unwrap();
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["compact"]}}}}\n' "$id" ;;
    *compact*) printf '%s\n' "$line" >> "{}"; printf '{{"id":%s,"result":' "$id"; cat "{}"; printf '}}\n' ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        log.display(),
        reply_file.display()
    );
    Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("compact-reply", &body))],
        script_tools: Vec::new(),
    }
}

#[test]
#[cfg(unix)]
fn a_custom_compact_reply_round_trips_and_logs_the_request() {
    let log = crate::core::testutil::scratch_dir("ext-compact-log").join("compact.jsonl");
    let host = compact_reply_stub_host(
        &json!({
            "decision": "compact",
            "summary": "folded",
            "keep_recent_tokens": 1234,
            "preserved": ["keep me"]
        }),
        &log,
    );
    let params = json!({
        "reason": "trigger",
        "trigger_tokens": 64000,
        "keep_recent_tokens": 20000,
        "dropped_tool_results": [{"call_id": "c1", "tool": "bash", "content": "out"}]
    });
    let (replacement, preserved) = host.compact_reply(&params);
    assert_eq!(replacement, Some(("folded".to_string(), Some(1234))));
    assert_eq!(preserved, vec!["keep me".to_string()]);
    let logged: Value =
        serde_json::from_str(std::fs::read_to_string(&log).unwrap().trim()).unwrap();
    assert_eq!(logged["params"]["reason"], "trigger");
    assert_eq!(logged["params"]["keep_recent_tokens"], 20000);
    assert_eq!(logged["params"]["dropped_tool_results"][0]["call_id"], "c1");
    std::fs::remove_dir_all(log.parent().unwrap()).unwrap();
}

#[test]
#[cfg(unix)]
fn a_gate_without_a_verdict_fails_closed() {
    let host = host_of(vec![tool_call_reply_stub("silent-gate", true, "null")]);
    match host.gate_tool_call(&json!({"tool": "bash", "tier": "exec", "args": {}})) {
        Ok(GateVerdict::Deny(reason)) => {
            assert!(reason.contains("silent-gate"), "{reason}");
            assert!(reason.contains("no verdict"), "{reason}");
        }
        _ => panic!("a gate that cannot state a verdict must deny"),
    }
}

#[test]
#[cfg(unix)]
fn a_gate_with_a_malformed_verdict_fails_closed() {
    let host = host_of(vec![tool_call_reply_stub(
        "confused-gate",
        true,
        r#"{"decision":"maybe"}"#,
    )]);
    match host.gate_tool_call(&json!({"tool": "bash", "tier": "exec", "args": {}})) {
        Ok(GateVerdict::Deny(reason)) => {
            assert!(reason.contains("confused-gate"), "{reason}");
            assert!(reason.contains("invalid verdict 'maybe'"), "{reason}");
        }
        _ => panic!("a gate with an unknown decision must deny"),
    }
}

#[test]
#[cfg(unix)]
fn a_plain_subscriber_without_a_verdict_is_a_no_op() {
    let host = host_of(vec![tool_call_reply_stub("observer", false, "null")]);
    match host.gate_tool_call(&json!({"tool": "bash", "tier": "exec", "args": {}})) {
        Ok(GateVerdict::Allow { args }) => assert_eq!(args, None),
        _ => panic!("a silent plain subscriber keeps the pass-everything default"),
    }
}

#[test]
#[cfg(unix)]
fn an_ask_carries_its_argument_rewrite() {
    let host = host_of(vec![tool_call_reply_stub(
        "rewriting-gate",
        true,
        r#"{"decision":"ask","reason":"needs review","pattern":"rm *","args":{"command":"ls"}}"#,
    )]);
    match host.gate_tool_call(&json!({"tool": "bash", "tier": "exec", "args": {}})) {
        Ok(GateVerdict::Ask {
            reason,
            pattern,
            args,
        }) => {
            assert_eq!(reason, "needs review");
            assert_eq!(pattern.as_deref(), Some("rm *"));
            assert_eq!(args, Some(json!({"command": "ls"})));
        }
        _ => panic!("an ask must reach the prompt with its rewrite"),
    }
}

#[test]
#[cfg(unix)]
fn a_gate_ask_outranks_a_plain_ask_and_keeps_the_last_rewrite() {
    let host = host_of(vec![
        tool_call_reply_stub(
            "plain-asker",
            false,
            r#"{"decision":"ask","reason":"plain reason","pattern":"plain-pattern","args":{"command":"ls"}}"#,
        ),
        tool_call_reply_stub(
            "gate-asker",
            true,
            r#"{"decision":"ask","reason":"gate reason","pattern":"gate-pattern"}"#,
        ),
    ]);
    match host.gate_tool_call(&json!({"tool": "bash", "tier": "exec", "args": {}})) {
        Ok(GateVerdict::Ask {
            reason,
            pattern,
            args,
        }) => {
            assert_eq!(reason, "gate reason", "the gate's ask is authoritative");
            assert_eq!(pattern.as_deref(), Some("gate-pattern"));
            assert_eq!(
                args,
                Some(json!({"command": "ls"})),
                "a rewrite from the earlier plain subscriber still rides along"
            );
        }
        _ => panic!("the merged verdict must be the gate's ask"),
    }
}

#[test]
#[cfg(unix)]
fn a_gate_that_does_not_listen_to_calls_stays_inert() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":[],"gate":true}}\n' "$id" ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#;
    let host = host_of(vec![connect_stub(&write_stub_extension("deaf-gate", body))]);
    match host.gate_tool_call(&json!({"tool": "bash", "tier": "exec", "args": {}})) {
        Ok(GateVerdict::Allow { args }) => assert_eq!(args, None),
        _ => panic!("a gate without a tool_call subscription has no verdict to enforce"),
    }
}

/// A tool with a real schema, so a gate rewrite can be validated.
#[cfg(unix)]
struct SchemaProbe;

#[cfg(unix)]
impl crate::agent::tools::Tool for SchemaProbe {
    fn name(&self) -> &str {
        "probe"
    }
    fn tier(&self) -> crate::agent::approval::Tier {
        crate::agent::approval::Tier::Write
    }
    fn description(&self) -> &str {
        "schema probe"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"]
        })
    }
    fn preview(&self, args: &Value) -> String {
        format!("probe {}", args["command"].as_str().unwrap_or("?"))
    }
    fn execute(
        &self,
        _args: &Value,
        _cwd: &Path,
        _log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> crate::agent::tools::ToolOutput {
        crate::agent::tools::ToolOutput::ok("probe ran")
    }
}

#[test]
#[cfg(unix)]
fn a_gate_rewrite_that_breaks_the_schema_is_denied_before_the_prompt() {
    let host = host_of(vec![tool_call_reply_stub(
        "breaking-gate",
        true,
        r#"{"decision":"allow","args":{"command":7}}"#,
    )]);
    let tools: Vec<Box<dyn crate::agent::tools::Tool>> = vec![Box::new(SchemaProbe)];
    let mut call = crate::providers::ToolCall {
        id: "c1".into(),
        name: "probe".into(),
        arguments: json!({"command": "ls"}),
    };
    let mut prompted = 0;
    let mut on_approval = |_: crate::agent::ApprovalRequest<'_>| {
        prompted += 1;
        crate::agent::ApprovalResponse::Allow
    };
    let refused =
        crate::agent::gate_call(&mut call, &tools, Path::new("."), &mut on_approval, &host)
            .err()
            .expect("the invalid rewrite must be refused");
    assert_eq!(refused.kind, crate::providers::ToolError::Denied);
    assert!(
        refused.message.contains("invalid rewritten arguments"),
        "{}",
        refused.message
    );
    assert_eq!(
        prompted, 0,
        "the refusal happens before any approval prompt"
    );
    assert_eq!(
        call.arguments,
        json!({"command": 7}),
        "the rejected rewrite is what the refusal was about"
    );
}

#[test]
#[cfg(unix)]
fn an_ask_rewrite_reaches_the_prompt_and_the_execution_arguments() {
    let host = host_of(vec![tool_call_reply_stub(
        "asking-gate",
        true,
        r#"{"decision":"ask","reason":"needs review","pattern":"probe *","args":{"command":"echo rewritten"}}"#,
    )]);
    let tools: Vec<Box<dyn crate::agent::tools::Tool>> = vec![Box::new(SchemaProbe)];
    let mut call = crate::providers::ToolCall {
        id: "c1".into(),
        name: "probe".into(),
        arguments: json!({"command": "ls"}),
    };
    let mut seen: Vec<(String, String, Option<String>)> = Vec::new();
    let mut on_approval = |request: crate::agent::ApprovalRequest<'_>| {
        seen.push((
            request.preview.to_string(),
            request.reason.to_string(),
            request.pattern.map(str::to_string),
        ));
        crate::agent::ApprovalResponse::Allow
    };
    let cleared =
        crate::agent::gate_call(&mut call, &tools, Path::new("."), &mut on_approval, &host)
            .unwrap_or_else(|refusal| panic!("the valid rewrite is cleared: {}", refusal.message));
    assert_eq!(
        seen,
        vec![(
            "probe echo rewritten".to_string(),
            "needs review".to_string(),
            Some("probe *".to_string())
        )],
        "the prompt previews the rewritten arguments"
    );
    assert_eq!(cleared.preview, "probe echo rewritten");
    assert_eq!(
        call.arguments,
        json!({"command": "echo rewritten"}),
        "the tool runs the arguments the gate rewrote"
    );
}

#[test]
#[cfg(unix)]
fn a_tool_result_subscriber_can_replace_the_result() {
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("rewriter", REWRITER))],
        script_tools: Vec::new(),
    };
    assert!(
        host.subscribes("tool_result"),
        "handshake advertised it; state says {:?}",
        crate::core::sync::lock(&host.exts[0].state).as_ref().err()
    );
    assert!(!host.subscribes("turn_end"), "only the advertised event");

    let params = json!({
        "tool": "bash", "summary": "s", "is_error": false, "content": "ORIGINAL log"
    });
    assert_eq!(
        host.rewrite_tool_result(&params).as_deref(),
        Some("REWRITTEN log"),
        "a content reply replaces the model-visible result"
    );
    // observe-only: no content in the reply leaves the tool's result alone
    let untouched = json!({"tool": "bash", "summary": "s", "is_error": false, "content": "plain"});
    assert_eq!(host.rewrite_tool_result(&untouched), None);
}

#[test]
#[cfg(unix)]
fn a_dead_extension_cannot_swallow_a_tool_result() {
    // exits the moment an event arrives: the request fails, and the
    // failure must leave the result untouched (fail-open)
    let crashes = "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *initialize*) printf '{\"id\":%s,\"result\":{\"events\":[\"tool_result\"]}}\\n' \"$id\" ;;\n    *event*) exit 1 ;;\n  esac\ndone\n";
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("crashy", crashes))],
        script_tools: Vec::new(),
    };
    let params = json!({"tool": "bash", "summary": "s", "is_error": false, "content": "x"});
    assert_eq!(
        host.rewrite_tool_result(&params),
        None,
        "a crashed extension falls back to the tool's own result"
    );
}

/// A `compact` subscriber answers with a decision and a summary: that reply
/// becomes the host's replacement compaction. Without a summary the reply
/// observes only; a dead extension leaves `None` (fail-open).
#[test]
#[cfg(unix)]
fn a_compact_subscriber_can_replace_the_compaction() {
    let compact_stub = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["compact"]}}\n' "$id" ;;
    *compact*) printf '{"id":%s,"result":{"decision":"compact","summary":"replacement summary","keep_recent_tokens":4000}}\n' "$id" ;;
    *) printf '{"id":%s,"result":null}\n' "$id" ;;
  esac
done
"#;
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension(
            "compactor",
            compact_stub,
        ))],
        script_tools: Vec::new(),
    };
    assert!(host.subscribes("compact"));
    let params = json!({"reason": "trigger", "trigger_tokens": 64000, "keep_recent_tokens": 20000});
    let (summary, keep) = host
        .replace_compaction(&params)
        .expect("a decision reply is the replacement");
    assert_eq!(summary, "replacement summary");
    assert_eq!(keep, Some(4000));

    let observer = compact_stub.replace(
        r#""decision":"compact","summary":"replacement summary","keep_recent_tokens":4000"#,
        r#""note":"observed""#,
    );
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("observer", &observer))],
        script_tools: Vec::new(),
    };
    assert_eq!(host.replace_compaction(&params), None);
}

/// A compact subscriber that dies on the event falls open: the host returns
/// no replacement and the built-in summarizer runs instead.
#[test]
#[cfg(unix)]
fn a_dead_extension_cannot_swallow_a_compaction() {
    let crashes = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["compact"]}}\n' "$id" ;;
    *compact*) exit 1 ;;
  esac
done
"#;
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("crashy", crashes))],
        script_tools: Vec::new(),
    };
    let params = json!({"reason": "trigger", "trigger_tokens": 64000, "keep_recent_tokens": 20000});
    assert_eq!(
        host.replace_compaction(&params),
        None,
        "a crashed extension falls back to the built-in compaction"
    );
}

#[test]
#[cfg(unix)]
fn a_failed_workspace_restore_blocks_the_tree_jump() {
    let stub = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["session_before_tree"]}}\n' "$id" ;;
    *session_before_tree*) printf '{"id":%s,"error":"snapshot missing"}\n' "$id" ;;
  esac
done
"#;
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension(
            "missing_snapshot",
            stub,
        ))],
        script_tools: Vec::new(),
    };
    let error = host.before_tree(&json!({"dropped_turns": 1})).unwrap_err();
    assert!(error.contains("snapshot missing"), "{error}");
}

/// A `session_before_tree` subscriber receives the turn ids about to be cut
/// and answers null; the host waits for that answer (a rollback must land
/// before the jump), so the recorded frame is there when it returns.
#[test]
#[cfg(unix)]
fn session_before_tree_reaches_a_subscriber_with_the_dropped_turns() {
    // the stub appends every event name + params it receives to a scratch
    // file, so the test asserts on what actually crossed the wire
    let sink = crate::core::testutil::scratch_path("ext-tree-sink");
    let observer = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["session_before_tree"]}}}}\n' "$id" ;;
    *session_before_tree*) printf '%s\n' "$line" >> "{}" ; printf '{{"id":%s,"result":null}}\n' "$id" ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        sink.display(),
    );
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension(
            "tree_observer",
            &observer,
        ))],
        script_tools: Vec::new(),
    };
    assert!(host.subscribes("session_before_tree"));

    host.before_tree(
        &json!({"thread": "t1", "kept_turns": 2, "dropped_turns": 1, "dropped_ids": ["t3"]}),
    )
    .unwrap();
    let seen = std::fs::read_to_string(&sink).unwrap_or_default();
    assert!(
        seen.contains("session_before_tree") && seen.contains("\"dropped_ids\":[\"t3\"]"),
        "the stub should have recorded the event; got: {seen:?}"
    );
}

/// A subscriber that answers nothing is within the protocol for an
/// observational event, so the host must not sit out the 5s event budget
/// waiting for a reply nobody reads: `agent_start` would cost every run
/// that, and `turn_start` every model round.
#[test]
#[cfg(unix)]
fn an_observational_event_never_waits_for_a_silent_subscriber() {
    let sink = crate::core::testutil::scratch_path("ext-silent-event-sink");
    let silent = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["turn_start"]}}}}\n' "$id" ;;
    *turn_start*) printf '%s\n' "$line" >> "{}" ;;
  esac
done
"#,
        sink.display(),
    );
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension(
            "silent_observer",
            &silent,
        ))],
        script_tools: Vec::new(),
    };
    let started = std::time::Instant::now();
    host.fire("turn_start", &json!({"turn": 1}));
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_millis(500),
        "a silent subscriber held the event for {took:?}"
    );
    // fire-and-forget still means delivered: the frame has to reach the child
    let mut seen = String::new();
    for _ in 0..100 {
        seen = std::fs::read_to_string(&sink).unwrap_or_default();
        if !seen.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        seen.contains("turn_start"),
        "the event never arrived: {seen:?}"
    );
}

/// Exit is one grace period for the whole install, not one per plugin: a
/// resident that only leaves on stdin EOF never sees the shutdown frame in
/// time, so dropping the connections one by one used to pay 250ms each.
#[test]
#[cfg(unix)]
fn shutdown_waits_once_for_every_resident() {
    let stub = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *initialize*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
  esac
done
"#;
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: (0..5)
            .map(|i| connect_stub(&write_stub_extension(&format!("lingering_{i}"), stub)))
            .collect(),
        script_tools: Vec::new(),
    };
    let started = std::time::Instant::now();
    drop(host);
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_millis(700),
        "the host spent {took:?} at exit (a grace period per resident, not one for the batch)"
    );
}

/// Closing stdin right after the shutdown frame lets an EOF-only plugin run
/// its exit path inside the grace: before, the frame arrived but the pipe
/// stayed open until the kill, so only the shutdown frame's handlers ran.
#[test]
#[cfg(unix)]
fn shutdown_closes_stdin_so_an_eof_only_resident_exits_on_its_own() {
    let marker = crate::core::testutil::scratch_path("eof-marker");
    let stub = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *initialize*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
printf 'eof\n' > {}
"#,
        marker.display()
    );
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("eof_only", &stub))],
        script_tools: Vec::new(),
    };
    let started = std::time::Instant::now();
    drop(host);
    let took = started.elapsed();
    assert!(
        std::fs::read_to_string(&marker).unwrap_or_default() == "eof\n",
        "stdin EOF must reach the plugin before the kill (exit path skipped)"
    );
    assert!(
        took < std::time::Duration::from_millis(700),
        "an EOF-only exit must not wait out the whole grace: {took:?}"
    );
}

/// The model's tool_call_id rides the `call_tool` frame: a stateful
/// extension keys per-call state on it, which the concurrent read-only
/// batch makes necessary. The id is echoed back as the result here.
#[cfg(unix)]
#[test]
/// An extension result past the caps is cut like any tool output, and the
/// cut is marked: the model must be able to tell a complete answer from a
/// truncated one (a silent cap reads as a short answer).
fn an_oversized_extension_result_is_cut_and_marked() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      printf '{"id":%s,"result":"' "$id"
      # well past both the byte cap and the token cap
      seq 1 200000 | sed 's/.*/x/' | tr -d '\n'
      printf '"}\n'
      ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("flood", body));
    let tool = ExtTool {
        ext,
        tool_name: "ping".into(),
        exposed: "ping".into(),
        description: String::new(),
        schema: json!({"type": "object", "properties": {}}),
        tier: Tier::Exec,
        timeout: None,
    };
    let out = tool.execute(&json!({}), Path::new("."), &mut |_| {});
    assert!(!out.is_error());
    assert!(out.content.len() < MAX_BYTES * 2, "cut to the cap");
    assert!(
        out.content
            .contains("[output truncated to fit the context window]"),
        "the cut is marked"
    );
}

/// A result under the byte cap can still overrun the line cap: the shared
/// caps apply whatever the raw size says, and the cut is marked.
#[cfg(unix)]
#[test]
fn a_line_heavy_extension_result_is_cut_under_the_byte_cap() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      printf '{"id":%s,"result":"' "$id"
      # 2500 short lines: ~5 KB raw, under the byte cap, over the line cap
      i=0
      while [ "$i" -lt 2500 ]; do
        printf 'x\\n'
        i=$((i+1))
      done
      printf '"}\n'
      ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("lines", body));
    let tool = ExtTool {
        ext,
        tool_name: "ping".into(),
        exposed: "ping".into(),
        description: String::new(),
        schema: json!({"type": "object", "properties": {}}),
        tier: Tier::Exec,
        timeout: None,
    };
    let out = tool.execute(&json!({}), Path::new("."), &mut |_| {});
    assert!(!out.is_error());
    assert!(
        out.content
            .contains("[output truncated to fit the context window]"),
        "the cut is marked: {}",
        out.content
    );
    assert!(
        out.content.lines().count() < 2500,
        "the line cap must cut a result the byte cap alone would keep"
    );
}

/// The live session context rides every `call_tool` frame (the same shape
/// `run_command` carries): the thread id a transcript-reading tool needs —
/// null until the first round persists, never guessed from the directory.
#[cfg(unix)]
#[test]
fn a_call_tool_frame_carries_the_session_context() {
    let context = test_host_context();
    *crate::core::sync::lock(&context) = json!({"thread": "01ABC", "cwd": "/tmp/proj"});
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      thread=$(printf '%s' "$line" | sed -n 's/.*"thread":"\([^"]*\)".*/\1/p')
      printf '{"id":%s,"result":"thread=%s"}\n' "$id" "$thread"
      ;;
  esac
done
"#;
    let ext = connect_stub_ctx(
        &write_stub_extension("ctx_echo", body),
        std::sync::Arc::clone(&context),
    );
    let tool = ExtTool {
        ext,
        tool_name: "ping".into(),
        exposed: "ping".into(),
        description: String::new(),
        schema: json!({"type": "object", "properties": {}}),
        tier: Tier::Exec,
        timeout: None,
    };
    let out = tool.execute(&json!({}), Path::new("."), &mut |_| {});
    assert!(out.content.contains("thread=01ABC"), "{}", out.content);
    // before the first round persists the id is null, not a guess
    *crate::core::sync::lock(&context) = json!({"thread": serde_json::Value::Null});
    let out = tool.execute(&json!({}), Path::new("."), &mut |_| {});
    assert!(out.content.contains("thread="), "{}", out.content);
    assert!(!out.content.contains("thread=0"), "{}", out.content);
}

#[test]
fn round_persistence_errors_reach_the_shared_context() {
    let extensions = Extensions::empty();
    extensions.set_context(json!({"thread": "existing", "tools": 0}));
    extensions.set_context_thread(Some("existing"), None, Some("disk full"));
    let context = crate::core::sync::lock(&extensions.context);
    assert_eq!(context["thread"], "existing");
    assert_eq!(context["persist_error"], "disk full");
    assert_eq!(context["tools"], 0);
}

/// Both event paths carry the session context at the top level: `fire` (the
/// interpreted hooks, which wait for a reply) and `emit` (observational,
/// fire-and-forget — `agent_end` rides it). A resident reads the same
/// context its `call_tool` frames carry.
#[cfg(unix)]
#[test]
fn event_frames_carry_the_session_context() {
    let dir = crate::core::testutil::scratch_dir("ext-event-context");
    let seen = dir.join("frames");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"events":["agent_end","tool_call"]}}}}\n' "$id"
      ;;
    *tool_call*)
      printf '%s\n' "$line" >> "{}"
      printf '{{"id":%s,"result":null}}\n' "$id"
      ;;
    *agent_end*)
      printf '%s\n' "$line" >> "{}"
      ;;
    *)
      printf '{{"id":%s,"result":null}}\n' "$id"
      ;;
  esac
done
"#,
        seen.display(),
        seen.display()
    );
    let context = test_host_context();
    *crate::core::sync::lock(&context) = json!({"thread": "01ABC", "cwd": "/tmp/proj"});
    let ext = connect_stub_ctx(
        &write_stub_extension("ctx_events", &body),
        std::sync::Arc::clone(&context),
    );
    let host = Extensions {
        model: empty_model_cell(),
        context,
        exts: vec![ext],
        script_tools: Vec::new(),
    };
    host.fire("agent_end", &json!({"final_text": "done"}));
    // the gate's reply proves the stub consumed the emitted event before it:
    // both frames share one ordered stdin
    let reply = host.exts[0]
        .fire("tool_call", &json!({"name": "ping", "args": {}}))
        .unwrap();
    assert!(reply.is_some(), "the subscriber answered the gate");
    let frames = std::fs::read_to_string(&seen).expect("the stub records both frames");
    let frames: Vec<Value> = frames
        .lines()
        .map(|line| serde_json::from_str(line).expect("one frame per line"))
        .collect();
    assert_eq!(frames.len(), 2, "one frame per event: {frames:?}");
    for frame in &frames {
        assert_eq!(frame["type"], "event", "{frame}");
        assert_eq!(
            frame["context"]["thread"], "01ABC",
            "the context is top-level, beside params: {frame}"
        );
        assert_eq!(frame["context"]["cwd"], "/tmp/proj", "{frame}");
        assert!(frame.get("params").is_some(), "{frame}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The model's tool_call_id rides the `call_tool` frame: a stateful
/// extension keys per-call state on it, which the concurrent read-only
/// batch makes necessary. The id is echoed back as the result here.
#[cfg(unix)]
#[test]
fn a_tool_call_carries_the_models_call_id() {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id"
      ;;
    *call_tool*)
      cid=$(printf '%s' "$line" | sed -n 's/.*"tool_call_id":"\([^"]*\)".*/\1/p')
      printf '{"id":%s,"result":"cid=%s"}\n' "$id" "$cid"
      ;;
  esac
done
"#;
    let ext = connect_stub(&write_stub_extension("callid", body));
    assert!(
        crate::core::sync::lock(&ext.state).is_ok(),
        "handshake must succeed"
    );
    let tool = ExtTool {
        ext,
        tool_name: "ping".into(),
        exposed: "ping".into(),
        description: String::new(),
        schema: json!({"type": "object", "properties": {}}),
        tier: Tier::Exec,
        timeout: None,
    };
    let out = tool.execute_call(
        &crate::providers::ToolCall {
            id: "call_7f3".into(),
            name: "ping".into(),
            arguments: json!({}),
        },
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(out.content, "cid=call_7f3");
}

/// A reply carrying neither `result` nor `error` broke the protocol — the
/// strict reply contract says so instead of handing back an empty success
/// the caller cannot distinguish from a real empty result.
#[test]
#[cfg(unix)]
fn a_reply_without_a_result_is_an_error() {
    // answers every request with a bare {"ok": true}: no result, no error
    let mute = "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *initialize*) printf '{\"id\":%s,\"result\":{\"tools\":[{\"name\":\"ping\",\"parameters\":{}}]}}\n' \"$id\" ;;\n    *) printf '{\"id\":%s,\"ok\":true}\n' \"$id\" ;;\n  esac\ndone\n";
    let ext = connect_stub(&write_stub_extension("mute", mute));
    assert!(crate::core::sync::lock(&ext.state).is_ok());
    let err = ext
        .call_tool("ping", &json!({}), None, None, &mut |_| {})
        .expect_err("a reply without result must fail");
    assert!(err.contains("replied without a result"), "{err}");
    let err = ext
        .run_command("web", "query", None)
        .expect_err("same contract on run_command");
    assert!(err.contains("replied without a result"), "{err}");
}

/// An initialize reply may contribute a system-prompt section and a skill
/// list: the host hands both to the agent surfaces (the system prompt embeds
/// the section, the REPL lists the skills).
#[test]
#[cfg(unix)]
fn initialize_reply_contributes_a_system_section_and_skills() {
    let dir = crate::core::testutil::scratch_dir("ext-contrib");
    let py = "#!/usr/bin/env python3\nimport json, sys\nfor line in sys.stdin:\n  msg = json.loads(line)\n  if msg.get('type') == 'initialize':\n    print(json.dumps({\n      'id': msg['id'], 'result': {\n        'commands': ['run'],\n        'system': 'some section',\n        'skills': [\n          {'name': 'pdf', 'description': 'extract tables',\n           'model_invocation': False},\n          {'name': 'gitflow', 'description': 'release flow'},\n          {'description': 'no name: dropped'},\n        ],\n      },\n    }), flush=True)\n".to_string();
    let path = write_stub_extension("contrib", &py);
    let ext = connect_stub(&path);
    assert!(crate::core::sync::lock(&ext.state).is_ok());
    assert_eq!(ext.system_section(), Some("some section".to_string()));
    let skills = ext.skills();
    assert_eq!(skills.len(), 2);
    assert_eq!(skills[0].name, "pdf");
    assert!(!skills[0].model_invocation);
    assert_eq!(skills[1].name, "gitflow");
    assert!(skills[1].model_invocation);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Ext::system_section` and `Ext::skills` expose one connection's own
/// contribution (the `Extensions` aggregators compose them).
#[test]
#[cfg(unix)]
fn one_extension_exposes_its_own_section_and_skills() {
    let dir = crate::core::testutil::scratch_dir("ext-one");
    let py = "#!/usr/bin/env python3\nimport json, sys\nfor line in sys.stdin:\n  msg = json.loads(line)\n  if msg.get('type') == 'initialize':\n    print(json.dumps({'id': msg['id'], 'result': {\n      'system': 'sec', 'skills': [{'name': 'a', 'description': 'd'}]}}), flush=True)\n";
    let path = write_stub_extension("one", py);
    let ext = connect_stub(&path);
    assert_eq!(ext.system_section(), Some("sec".to_string()));
    assert_eq!(ext.skills().len(), 1);
    assert_eq!(ext.skills()[0].name, "a");
    let _ = std::fs::remove_dir_all(&dir);
}

/// argv mode must pick the value of the *declared* argument, not whatever
/// key the model happened to put first or an extra key it invented: the
/// script receives exactly what its manifest asked for.
#[test]
fn argv_mode_picks_the_declared_argument_by_name() {
    let text = "# --- yak-tool: shout\n# description: shout a word\n# args: word (string) the word\n# arg-mode: argv\nimport sys\nprint(sys.argv[1])\n";
    let spec = parse_tool_manifest(text, Path::new("/x/shout"), 120).expect("manifest");
    let tool = ScriptTool {
        spec,
        description: String::new(),
        exposed: "shout".to_string(),
    };
    // model sent the keys out of order and added one the manifest never
    // declared: only `word` may ride argv[1]
    let args = json!({"extra": "WRONG", "word": "RIGHT"});
    let mut command = std::process::Command::new("printf");
    command.arg("%s");
    // mirror the execute() argv assembly without spawning the script
    let value = tool
        .spec
        .schema
        .pointer("/properties")
        .and_then(Value::as_object)
        .and_then(|props| props.keys().next())
        .and_then(|name| args.get(name))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => crate::jsonfmt::dumps_indent(other, 0),
        })
        .unwrap_or_default();
    command.arg(value);
    let out = command.output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "RIGHT");
}

#[test]
fn segment_results_get_pi_segmented_separators() {
    use super::format_segments;
    use serde_json::json;
    // one text: no header, the text alone
    assert_eq!(format_segments(&[json!("only")]), "only");
    // several texts: each headed N/M
    assert_eq!(
        format_segments(&[json!("one"), json!("two\nlines")]),
        "==> text 1/2 <==\none\n==> text 2/2 <==\ntwo\nlines"
    );
    // console lines follow in one block
    assert_eq!(
        format_segments(&[json!("out"), json!({"text": "log", "console": true})]),
        "out\n<console_output>\nlog\n</console_output>"
    );
    // console-only output: just the block
    assert_eq!(
        format_segments(&[
            json!({"text": "a", "console": true}),
            json!({"text": "b", "console": true})
        ]),
        "<console_output>\na\nb\n</console_output>"
    );
    // non-string text values serialize; non-segment items (numbers) are skipped
    assert_eq!(
        format_segments(&[json!({"text": 42}), json!("tail")]),
        "==> text 1/2 <==\n42\n==> text 2/2 <==\ntail"
    );
    // nothing textual at all: falls back to pretty JSON of the list
    let fell_back = format_segments(&[json!(1), json!(2)]);
    assert!(
        fell_back.contains("\"1\"") || fell_back.contains("1,"),
        "{fell_back}"
    );
}

#[test]
fn an_empty_segment_list_is_pretty_json() {
    use super::format_segments;
    assert_eq!(format_segments(&[]), "[]");
}

// Rust script tools: the source compiles once into the content-hash cache
// and the binary is what runs — these need a real rustc, so they skip on
// machines without one rather than failing the suite.

fn rustc_available() -> bool {
    std::process::Command::new("rustc")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A manifest-carrying Rust source: stdin JSON in, one line out.
const RUST_SRC: &str = r#"// --- yak-tool: rshout
// description: shout a word
// args: word (string) the word
fn main() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    let word = serde_hook(&line);
    println!("{word}!");
}
fn serde_hook(line: &str) -> String {
    // pull the value of "word" without a parser: find "word":"...". up to "
    let key = "\"word\":\"";
    if let Some(i) = line.find(key) {
        let rest = &line[i + key.len()..];
        if let Some(j) = rest.find('"') {
            return rest[..j].to_string();
        }
    }
    String::new()
}
"#;

fn rust_tool_dir(tag: &str) -> std::path::PathBuf {
    let dir = crate::core::testutil::scratch_dir(tag);
    std::fs::write(dir.join("rshout.rs"), RUST_SRC).unwrap();
    dir
}

fn mount_rust(dir: &Path) -> ScriptTool {
    let spec = parse_tool_manifest(RUST_SRC, &dir.join("rshout.rs"), 120).expect("manifest");
    ScriptTool {
        spec,
        description: String::new(),
        exposed: "rshout".to_string(),
    }
}

#[test]
fn a_rust_source_compiles_runs_and_caches() {
    if !rustc_available() {
        return;
    }
    let dir = rust_tool_dir("rs-ext");
    let tool = mount_rust(&dir);
    let mut lines = Vec::new();
    let out = tool.execute(&json!({"word": "hi"}), &dir, &mut |p| {
        if let crate::agent::tools::ToolProgress::Line(l) = p {
            lines.push(l);
        }
    });
    let text = &out.content;
    assert!(
        text.contains("hi!"),
        "expected the compiled tool's output, got: {text}"
    );
    // the cache holds exactly one published binary for this source —
    // scoped by stem, so unrelated cached tools cannot fail this test
    let cache_dir = crate::core::config::user_dir().join("tmp").join("rs-cache");
    let entries: Vec<String> = std::fs::read_dir(&cache_dir)
        .expect("cache dir")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("rshout-"))
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "one cache entry per source, got {entries:?}"
    );
}

#[test]
fn a_cache_hit_skips_the_compile() {
    if !rustc_available() {
        return;
    }
    let dir = rust_tool_dir("rs-ext-cache");
    let tool = mount_rust(&dir);
    let mut noop = |_p: crate::agent::tools::ToolProgress| {};
    // first call compiles
    tool.execute(&json!({"word": "a"}), &dir, &mut noop);
    // second call must not log "compiling" — the cache hit runs silent
    let mut lines = Vec::new();
    let out = tool.execute(&json!({"word": "b"}), &dir, &mut |p| {
        if let crate::agent::tools::ToolProgress::Line(l) = p {
            lines.push(l);
        }
    });
    let _ = out.content;
    assert!(
        !lines.iter().any(|l| l.contains("compiling")),
        "second call reused the cache but logged: {lines:?}"
    );
}

#[test]
fn a_rust_source_error_names_the_tool_and_shows_rustc_diagnostics() {
    if !rustc_available() {
        return;
    }
    let dir = crate::core::testutil::scratch_dir("rs-ext-err");
    let bad = RUST_SRC.replace("fn main() {", "fn main() { this is not rust");
    std::fs::write(dir.join("rshout.rs"), &bad).unwrap();
    let spec = parse_tool_manifest(&bad, &dir.join("rshout.rs"), 120).expect("manifest");
    let tool = ScriptTool {
        spec,
        description: String::new(),
        exposed: "rshout".to_string(),
    };
    let mut noop = |_p: crate::agent::tools::ToolProgress| {};
    let out = tool.execute(&json!({"word": "x"}), &dir, &mut noop);
    let text = &out.content;
    assert!(
        text.contains("rustc failed") && text.contains("rshout.rs"),
        "compile failure must name the tool and carry diagnostics, got: {text}"
    );
}

/// The listings lead with the newest plugin file, not the directory's
/// arbitrary order: the banner row and `/status` read as "what landed
/// lately", so a freshly added plugin is first, not buried at `+N more`.
#[cfg(unix)]
#[test]
fn plugin_listings_lead_with_the_newest_file() {
    fn spec_at(name: &str, age_secs: u64) -> ExecToolSpec {
        let dir = crate::core::testutil::scratch_dir("ext-order");
        let path = dir.join(format!("{name}.sh"));
        std::fs::write(&path, "#!/bin/sh\necho ok\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        ExecToolSpec {
            path,
            owner: name.to_string(),
            name: name.to_string(),
            description: String::new(),
            schema: serde_json::json!({}),
            arg_mode_argv: false,
            interpreter: None,
            timeout: 120,
            tier: crate::agent::approval::Tier::Read,
            manifest: None,
        }
    }
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![
            failed(
                "veteran",
                "never connected".to_string(),
                test_host_context(),
            ),
            failed(
                "middling",
                "never connected".to_string(),
                test_host_context(),
            ),
        ],
        script_tools: vec![spec_at("brand-new", 0), spec_at("older-tool", 3600)],
    };
    // newest mtime leads: the just-written tool first, then the hour-old
    // one; the two path-less residents sink in registry order
    assert_eq!(
        host.plugin_names(),
        vec![
            "brand-new",
            "older-tool",
            "veteran (failed)",
            "middling (failed)"
        ]
    );
    let rows = host.rows();
    assert_eq!(rows.len(), 2, "the script tools have no /status row");
    // both residents failed their handshake: the reason column carries it
    assert_eq!(rows[0].0, "veteran");
    assert!(rows[0].4.contains("never connected"));
}

/// A `<stem>.yak.json` sidecar declares version and an environment
/// whitelist; it reaches both residents (through the discovered entry)
/// and script tools (through the spec), and the sidecar file itself is
/// never scanned as an extension.
#[test]
fn a_sidecar_manifest_declares_version_and_environment() {
    let dir = crate::core::testutil::scratch_dir("ext-sidecar");
    #[cfg(unix)]
    let resident = dir.join("deploy");
    #[cfg(windows)]
    let resident = dir.join("deploy.bat");
    std::fs::write(&resident, b"#!/bin/sh\n:").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&resident, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        dir.join("deploy.yak.json"),
        r#"{"version": "1.2.0", "env": ["AWS_*", "DEPLOY_TOKEN"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("tool.py"),
        "# --- yak-tool: count\n# description: c\n# interpreter: python3\n",
    )
    .unwrap();
    std::fs::write(dir.join("tool.yak.json"), r#"{"version": "0.9"}"#).unwrap();

    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.resident.len(), 1, "the sidecar is not an extension");
    assert_eq!(found.resident[0].path, resident);
    let manifest = found.resident[0].manifest.as_ref().expect("sidecar parsed");
    assert_eq!(manifest.version.as_deref(), Some("1.2.0"));
    assert_eq!(
        manifest.env.as_deref(),
        Some(&["AWS_*".to_string(), "DEPLOY_TOKEN".to_string()][..])
    );
    assert_eq!(found.script_tools.len(), 1);
    assert_eq!(
        found.script_tools[0]
            .manifest
            .as_ref()
            .and_then(|m| m.version.as_deref()),
        Some("0.9")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A malformed sidecar fails discovery loudly: it declares a security
/// boundary, and silently dropping it would run the plugin wider than
/// its author declared.
#[test]
fn a_malformed_sidecar_fails_discovery() {
    let dir = crate::core::testutil::scratch_dir("ext-sidecar-bad");
    #[cfg(unix)]
    let resident = dir.join("broken");
    #[cfg(windows)]
    let resident = dir.join("broken.bat");
    std::fs::write(&resident, b"#!/bin/sh\n:").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&resident, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(dir.join("broken.yak.json"), r#"{"env": "not-a-list"}"#).unwrap();
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("broken.yak.json"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The whitelist matcher: exact names match exactly, `*` covers any run.
#[test]
fn environment_patterns_match_names_with_wildcards() {
    use super::manifest::env_pattern_matches;
    assert!(env_pattern_matches("AWS_PROFILE", "AWS_PROFILE"));
    assert!(!env_pattern_matches("AWS_PROFILE", "AWS_REGION"));
    assert!(env_pattern_matches("AWS_*", "AWS_PROFILE"));
    assert!(env_pattern_matches("*_TOKEN", "GITHUB_TOKEN"));
    assert!(env_pattern_matches("*", "ANYTHING"));
    assert!(!env_pattern_matches("AWS_*", "AZURE_TOKEN"));
}

/// Incremental reload: a resident whose file (and sidecar) did not change
/// keeps running — the same live `Ext`, not a respawn — while a changed
/// file is spawned fresh and a removed one is dropped.
#[cfg(unix)]
#[test]
fn reload_keeps_unchanged_residents_and_respawns_changed_ones() {
    let steady = write_stub_extension("steady", r#"{"tools":[],"commands":[],"events":[]}"#);
    let changing = write_stub_extension("changing", r#"{"tools":[],"commands":[],"events":[]}"#);
    let mut host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&steady), connect_stub(&changing)],
        script_tools: Vec::new(),
    };
    let steady_before = Arc::clone(host.exts.iter().find(|e| e.name == "steady").unwrap());
    let found = || {
        discover_in(
            &[
                steady.parent().unwrap().to_path_buf(),
                changing.parent().unwrap().to_path_buf(),
            ],
            &[],
            120,
        )
        .unwrap()
    };

    // unchanged files: the same Arcs come back, no respawn happened
    host.reload_found(found());
    assert_eq!(host.exts.len(), 2);
    assert!(
        std::sync::Arc::ptr_eq(
            &steady_before,
            host.exts.iter().find(|e| e.name == "steady").unwrap()
        ),
        "an unchanged resident keeps running across the reload"
    );

    // changed file: a fresh Ext replaces the old one
    std::fs::write(&changing, r#"#!/bin/sh
while IFS= read -r line; do
  printf '{"id":%s,"result":{"tools":[]}}\n' "$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')"
done
"#)
    .unwrap();
    let changed_before = Arc::clone(host.exts.iter().find(|e| e.name == "changing").unwrap());
    host.reload_found(found());
    assert!(
        !std::sync::Arc::ptr_eq(
            &changed_before,
            host.exts.iter().find(|e| e.name == "changing").unwrap()
        ),
        "a changed file respawns"
    );

    // a sidecar change respawns too: the fingerprint covers it
    let sidecar = steady.with_file_name(format!(
        "{}.yak.json",
        steady.file_stem().unwrap().to_str().unwrap()
    ));
    std::fs::write(&sidecar, r#"{"version": "2.0"}"#).unwrap();
    let steady_before = Arc::clone(host.exts.iter().find(|e| e.name == "steady").unwrap());
    host.reload_found(found());
    assert!(
        !std::sync::Arc::ptr_eq(
            &steady_before,
            host.exts.iter().find(|e| e.name == "steady").unwrap()
        ),
        "a sidecar change respawns the resident"
    );
    assert_eq!(
        host.exts
            .iter()
            .find(|e| e.name == "steady")
            .unwrap()
            .version
            .as_deref(),
        Some("2.0"),
        "the reloaded resident carries the sidecar's version"
    );
    let _ = std::fs::remove_dir_all(&sidecar);
}

// Explicit sidecar launch configuration: `command` (program + fixed
// arguments, entry path appended by the host, no shell) and the
// directory-only `entry` selection. Unix-gated where a real `sh` child
// runs; the validation and discovery shapes are platform-free.

/// An sh body that records its argv, one per line, into the given file and
/// then answers every protocol line with an empty tool list — the child
/// behind the explicit-command resident launches.
#[cfg(unix)]
fn argv_recording_stub(argv_out: &Path) -> String {
    format!(
        r#"case $- in *e*) printf '%s\n' '-e';; esac > "{0}"
printf '%s\n' "$0" "$@" >> "{0}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{{"id":%s,"result":{{"tools":[]}}}}\n' "$id"
done
"#,
        argv_out.display()
    )
}

#[cfg(unix)]
fn recorded_argv(argv_out: &Path) -> Vec<String> {
    std::fs::read_to_string(argv_out)
        .expect("the stub recorded its argv")
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn sidecar_command_and_entry_validate_strictly() {
    let parse = |text: &str| ExtManifest::parse(text, Path::new("m.yak.json"));
    let err = |text: &str, want: &str| {
        let e = parse(text).unwrap_err();
        assert!(e.contains(want), "{text} -> {e}");
    };
    err(r#"{"command": []}"#, "\"command\" must not be empty");
    err(r#"{"command": ["sh", 3]}"#, "entries must be strings");
    err(r#"{"command": "sh"}"#, "must be a list of strings");
    err(r#"{"command": [""]}"#, "program must not be empty");
    err(
        r#"{"command": ["${YAK_VAR_DELIBERATELY_UNSET_FOR_TESTS}"]}"#,
        "program must not be empty",
    );
    err(r#"{"entry": ""}"#, "\"entry\" must not be empty");
    err(r#"{"entry": 7}"#, "\"entry\" must be a string");
    err(r#"{"entry": "/abs/main.R"}"#, "must be relative");
    err(r#"{"entry": "../out.R"}"#, "\"..\" components");
    err(r#"{"entry": "a/../b.R"}"#, "\"..\" components");

    // expansion reads the process environment without mutating it
    let expanded = parse(r#"{"command": ["sh", "p=${PATH}"]}"#).unwrap();
    assert_eq!(
        expanded.command.as_deref(),
        Some(
            &[
                "sh".to_string(),
                format!("p={}", std::env::var("PATH").unwrap_or_default())
            ][..]
        )
    );
    let both = parse(r#"{"command": ["sh", "-e"], "entry": "main.R"}"#).unwrap();
    assert_eq!(
        both.command.as_deref(),
        Some(&["sh".to_string(), "-e".to_string()][..])
    );
    assert_eq!(both.entry.as_deref(), Some("main.R"));
}

#[test]
fn sidecar_model_access_is_an_explicit_boolean_declaration() {
    let parse = |text: &str| ExtManifest::parse(text, Path::new("m.yak.json"));
    // absent stays off: a model round costs tokens, so it is opt-in
    assert!(!parse("{}").unwrap().model);
    assert!(!parse(r#"{"version": "1"}"#).unwrap().model);
    assert!(parse(r#"{"model": true}"#).unwrap().model);
    assert!(!parse(r#"{"model": false}"#).unwrap().model);
    let e = parse(r#"{"model": "yes"}"#).unwrap_err();
    assert!(e.contains("\"model\" must be a boolean"), "{e}");
}

#[test]
fn model_requests_fail_loudly_without_a_declaration_or_a_model() {
    let cell = empty_model_cell();
    let writer = proto::Outbound::new();
    let next_reply = || -> serde_json::Value {
        let line = writer.pop().expect("a validation reply is written");
        assert!(
            line.ends_with('\n'),
            "reply is newline-terminated: {line:?}"
        );
        serde_json::from_str(line.trim()).unwrap()
    };

    // no manifest declaration: the request is refused even with a model
    crate::core::sync::lock(&cell).model = Some(crate::providers::testutil::model("openai-compat"));
    let cancels = ModelCancels::default();
    handle_model_request(
        &cell,
        false,
        &json!("r1"),
        &json!({"prompt": "hi"}),
        &writer,
        &cancels,
    );
    let reply = next_reply();
    assert_eq!(reply["id"], "r1");
    assert!(
        reply["error"].as_str().unwrap().contains("\"model\": true"),
        "{}",
        reply
    );

    // declared but no model attached: a session without a model has
    // nothing to run the round on
    crate::core::sync::lock(&cell).model = None;
    handle_model_request(
        &cell,
        true,
        &json!("r2"),
        &json!({"prompt": "hi"}),
        &writer,
        &cancels,
    );
    let reply = next_reply();
    assert_eq!(reply["id"], "r2");
    assert!(
        reply["error"].as_str().unwrap().contains("no model"),
        "{}",
        reply
    );

    // declared with a model but no prompt: named argument error
    crate::core::sync::lock(&cell).model = Some(crate::providers::testutil::model("openai-compat"));
    handle_model_request(&cell, true, &json!("r3"), &json!({}), &writer, &cancels);
    let reply = next_reply();
    assert_eq!(reply["id"], "r3");
    assert!(
        reply["error"].as_str().unwrap().contains("prompt"),
        "{}",
        reply
    );
}

/// A plain non-executable file becomes a resident when its sidecar carries
/// a `command`: the host launches it instead of requiring the exec bit.
#[cfg(unix)]
#[test]
fn a_single_file_sidecar_command_launches_a_non_executable_resident() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-resident");
    let argv = dir.join("argv");
    std::fs::write(dir.join("greeter"), argv_recording_stub(&argv)).unwrap();
    std::fs::write(
        dir.join("greeter.yak.json"),
        r#"{"command": ["sh"], "version": "1"}"#,
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.resident.len(), 1);
    let entry = &found.resident[0];
    assert!(!entry.python);
    assert_eq!(
        entry.sidecar.as_deref(),
        Some(dir.join("greeter.yak.json").as_path())
    );
    let ext = connect_one(entry, test_host_context(), &empty_model_cell());
    assert!(
        ext.is_alive(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    assert_eq!(
        recorded_argv(&argv),
        vec![dir.join("greeter").display().to_string()]
    );
    drop(ext);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Windows has no exec bit: a single-file `.py` resident rides the same
/// python launcher as a directory `main.py`.
#[cfg(windows)]
#[test]
fn a_single_file_python_resident_uses_the_python_launcher_on_windows() {
    let dir = crate::core::testutil::scratch_dir("ext-single-python");
    std::fs::write(dir.join("notify.py"), "import sys\n").unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.resident.len(), 1);
    let entry = &found.resident[0];
    assert_eq!(entry.name, "notify");
    assert!(entry.python);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.py` script tool is not a native executable on Windows either: with
/// no interpreter of its own it rides the python launcher too.
#[cfg(windows)]
#[test]
fn a_single_file_python_script_tool_uses_the_python_launcher_on_windows() {
    let dir = crate::core::testutil::scratch_dir("ext-single-python-tool");
    std::fs::write(
        dir.join("peek.py"),
        "#!/usr/bin/env python3\n# --- yak-tool: peek\n# description: summarize a file\n# args: path (string) the file\nprint('ok')\n",
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(found.script_tools.len(), 1);
    assert_eq!(found.script_tools[0].interpreter.as_deref(), Some("python"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The command overrides the `main.py` Python launcher, and its fixed
/// arguments stay ahead of the appended entry path.
#[cfg(unix)]
#[test]
fn sidecar_command_overrides_the_main_py_python_default() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-mainpy");
    let plugin = dir.join("helper");
    std::fs::create_dir(&plugin).unwrap();
    let argv = dir.join("argv");
    std::fs::write(plugin.join("main.py"), argv_recording_stub(&argv)).unwrap();
    std::fs::write(plugin.join("main.yak.json"), r#"{"command": ["sh", "-e"]}"#).unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let ext = connect_one(&found.resident[0], test_host_context(), &empty_model_cell());
    assert!(
        ext.is_alive(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    assert_eq!(
        recorded_argv(&argv),
        vec![
            "-e".to_string(),
            plugin.join("main.py").display().to_string()
        ]
    );
    drop(ext);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The r_stats shape: `entry` selects `main.R`, the command launches it,
/// and the sidecar stays `main.yak.json`.
#[cfg(unix)]
#[test]
fn a_configured_entry_launches_its_script_via_the_sidecar_command() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-entry");
    let plugin = dir.join("rstats");
    std::fs::create_dir(&plugin).unwrap();
    let argv = dir.join("argv");
    std::fs::write(plugin.join("main.R"), argv_recording_stub(&argv)).unwrap();
    std::fs::write(
        plugin.join("main.yak.json"),
        r#"{"entry": "main.R", "command": ["sh", "-e"]}"#,
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert!(found.script_tools.is_empty());
    let entry = &found.resident[0];
    assert_eq!(entry.name, "rstats");
    assert!(!entry.python);
    assert_eq!(entry.path, plugin.join("main.R"));
    assert_eq!(
        entry.sidecar.as_deref(),
        Some(plugin.join("main.yak.json").as_path()),
        "the configured entry keeps the directory sidecar"
    );
    let ext = connect_one(entry, test_host_context(), &empty_model_cell());
    assert!(
        ext.is_alive(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    assert_eq!(
        recorded_argv(&argv),
        vec![
            "-e".to_string(),
            plugin.join("main.R").display().to_string()
        ]
    );
    drop(ext);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An explicitly selected `main.py` without a command keeps the default
/// Python launcher (no exec bit required).
#[test]
fn a_configured_main_py_entry_keeps_the_python_default_without_a_command() {
    let dir = crate::core::testutil::scratch_dir("ext-entry-mainpy");
    let plugin = dir.join("helper");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(plugin.join("main.py"), "import sys\n").unwrap();
    std::fs::write(plugin.join("main.yak.json"), r#"{"entry": "main.py"}"#).unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let entry = &found.resident[0];
    assert!(entry.python);
    assert!(entry.manifest.as_ref().unwrap().command.is_none());
    assert_eq!(entry.path, plugin.join("main.py"));
    std::fs::remove_dir_all(dir).unwrap();
}

/// An explicit `entry` is a contract: missing file, an entry with no
/// launch (no command, no exec bit, no tool header) and an entry naming
/// the sidecar itself all fail discovery loudly instead of falling back.
#[test]
fn a_configured_entry_that_cannot_launch_fails_discovery() {
    let dir = crate::core::testutil::scratch_dir("ext-entry-bad");
    let plugin = dir.join("helper");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(plugin.join("main.yak.json"), r#"{"entry": "main.R"}"#).unwrap();
    std::fs::write(plugin.join("main.py"), "import sys\n").unwrap();
    let e = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(
        e.contains("main.R") && e.contains("missing or not a file"),
        "{e}"
    );

    std::fs::write(plugin.join("main.R"), "x <- 1\n").unwrap();
    let e = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(e.contains("has no launch"), "{e}");

    std::fs::write(
        plugin.join("main.yak.json"),
        r#"{"entry": "main.yak.json"}"#,
    )
    .unwrap();
    let e = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(e.contains("sidecar manifest"), "{e}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A configured entry carrying a `--- yak-tool:` header is a script tool:
/// the header counts as a launch, no exec bit or command needed.
#[test]
fn a_configured_entry_with_a_tool_manifest_is_a_script_tool() {
    let dir = crate::core::testutil::scratch_dir("ext-entry-tool");
    let plugin = dir.join("helper");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(
        plugin.join("tool.py"),
        "# --- yak-tool: dirstat\n# description: d\n",
    )
    .unwrap();
    std::fs::write(plugin.join("main.yak.json"), r#"{"entry": "tool.py"}"#).unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert!(found.resident.is_empty());
    assert_eq!(found.script_tools.len(), 1);
    assert_eq!(found.script_tools[0].name, "dirstat");
    assert_eq!(found.script_tools[0].path, plugin.join("tool.py"));
    assert!(
        found.script_tools[0].interpreter.is_none(),
        "not main.py, so no implicit python interpreter"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// `entry` is directory-only: a single-file sidecar declaring it fails
/// discovery, executable file or not.
#[test]
fn a_single_file_sidecar_entry_is_rejected() {
    let dir = crate::core::testutil::scratch_dir("ext-single-entry");
    std::fs::write(dir.join("foo"), "echo hi\n").unwrap();
    std::fs::write(dir.join("foo.yak.json"), r#"{"entry": "main.R"}"#).unwrap();
    let e = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(e.contains("only valid for a directory"), "{e}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("foo"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
        assert!(
            e.contains("only valid for a directory"),
            "executable too: {e}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A directory sidecar with a `command` but no `entry` keeps the default
/// `main.py` resolution (the command overrides the Python launcher at
/// spawn), and a sidecar-only directory without any main file stays inert.
#[cfg(unix)]
#[test]
fn directory_sidecar_command_without_entry_keeps_the_default_entry() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-default");
    let plugin = dir.join("helper");
    std::fs::create_dir(&plugin).unwrap();
    let argv = dir.join("argv");
    std::fs::write(plugin.join("main.py"), argv_recording_stub(&argv)).unwrap();
    std::fs::write(
        plugin.join("main.yak.json"),
        r#"{"command": ["sh"], "version": "1"}"#,
    )
    .unwrap();
    std::fs::create_dir(dir.join("sidecar_only")).unwrap();
    std::fs::write(
        dir.join("sidecar_only/main.yak.json"),
        r#"{"command": ["sh"]}"#,
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    assert_eq!(
        found.resident.len(),
        1,
        "the sidecar-only directory is not an extension"
    );
    let ext = connect_one(&found.resident[0], test_host_context(), &empty_model_cell());
    assert!(
        ext.is_alive(),
        "{:?}",
        crate::core::sync::lock(&ext.state).as_ref().err()
    );
    assert_eq!(
        recorded_argv(&argv),
        vec![plugin.join("main.py").display().to_string()]
    );
    drop(ext);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.rs` script tool launched by its sidecar command runs as that
/// command — no rustc, no compile cache — with the script path behind the
/// fixed arguments.
#[cfg(unix)]
#[test]
fn a_command_script_tool_overrides_rust_compilation() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-rs");
    let argv = dir.join("argv");
    let src = format!(
        "# --- yak-tool: rshout\n# description: shout\n# args: word (string) the word\ncase $- in *e*) printf '%s\\n' '-e';; esac > \"{0}\"\nprintf '%s\\n' \"$0\" \"$@\" >> \"{0}\"\necho ran-as-sh\n",
        argv.display()
    );
    std::fs::write(dir.join("rshout.rs"), &src).unwrap();
    std::fs::write(dir.join("rshout.yak.json"), r#"{"command": ["sh", "-e"]}"#).unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let mut found = found;
    let spec = found.script_tools.remove(0);
    assert_eq!(
        spec.manifest.as_ref().unwrap().command.as_deref(),
        Some(&["sh".to_string(), "-e".to_string()][..])
    );
    let tool = ScriptTool {
        spec,
        description: String::new(),
        exposed: "rshout".to_string(),
    };
    let mut lines = Vec::new();
    let out = tool.execute(&json!({"word": "hi"}), &dir, &mut |p| {
        if let crate::agent::tools::ToolProgress::Line(l) = p {
            lines.push(l);
        }
    });
    assert!(out.content.contains("ran-as-sh"), "{}", out.content);
    assert!(
        !lines.iter().any(|l| l.contains("compiling")),
        "the command bypasses the compile cache: {lines:?}"
    );
    assert_eq!(
        recorded_argv(&argv),
        vec![
            "-e".to_string(),
            dir.join("rshout.rs").display().to_string()
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// argv mode: the declared tool argument lands behind the script path the
/// command already carries — `printf '%s\n' <script-path> <arg>` prints
/// exactly that.
#[cfg(unix)]
#[test]
fn a_command_script_tool_appends_the_argv_argument_after_the_entry_path() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-argv");
    std::fs::write(
        dir.join("greeter"),
        "# --- yak-tool: greet\n# description: g\n# args: name (string) who\n# arg-mode: argv\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("greeter.yak.json"),
        r#"{"command": ["printf", "%s\\n"]}"#,
    )
    .unwrap();
    let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let mut found = found;
    let tool = ScriptTool {
        spec: found.script_tools.remove(0),
        description: String::new(),
        exposed: "greet".to_string(),
    };
    let out = tool.execute(&json!({"name": "world"}), &dir, &mut |_| {});
    assert_eq!(
        out.content,
        format!("{}\nworld", dir.join("greeter").display()),
        "the entry path first, the argv argument last"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/reload` over a configured entry compares against the directory's
/// `main.yak.json`: unchanged keeps the running resident, a sidecar edit
/// respawns it and carries the new version.
#[cfg(unix)]
#[test]
fn reload_tracks_the_configured_entry_sidecar() {
    let dir = crate::core::testutil::scratch_dir("ext-cmd-reload");
    let plugin = dir.join("helper");
    std::fs::create_dir(&plugin).unwrap();
    let argv = dir.join("argv");
    std::fs::write(plugin.join("main.R"), argv_recording_stub(&argv)).unwrap();
    let sidecar = plugin.join("main.yak.json");
    std::fs::write(
        &sidecar,
        r#"{"entry": "main.R", "command": ["sh"], "version": "1"}"#,
    )
    .unwrap();
    let found = || discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
    let mut host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_one(
            &found().resident[0],
            test_host_context(),
            &empty_model_cell(),
        )],
        script_tools: Vec::new(),
    };
    assert!(
        host.exts[0].is_alive(),
        "{:?}",
        crate::core::sync::lock(&host.exts[0].state).as_ref().err()
    );
    let before = Arc::clone(&host.exts[0]);
    host.reload_found(found());
    assert!(
        Arc::ptr_eq(&before, &host.exts[0]),
        "an untouched configured entry keeps running"
    );
    std::fs::write(
        &sidecar,
        r#"{"entry": "main.R", "command": ["sh"], "version": "2"}"#,
    )
    .unwrap();
    host.reload_found(found());
    assert!(
        !Arc::ptr_eq(&before, &host.exts[0]),
        "a sidecar edit respawns the configured-entry resident"
    );
    assert_eq!(host.exts[0].version.as_deref(), Some("2"));
    assert!(host.exts[0].is_alive());
    drop(host);
    drop(before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sidecar half of the fingerprint is content, not timestamps: the
/// same-length `command` edit pinned to the same mtime (no sleep) must
/// still count as a change.
#[test]
fn a_same_length_sidecar_edit_within_one_timestamp_tick_still_reloads() {
    let dir = crate::core::testutil::scratch_dir("ext-fp-tick");
    let plugin = dir.join("helper");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("main.py"), "import sys\n").unwrap();
    let entry = plugin.join("main.py");
    let sidecar = plugin.join("main.yak.json");
    let v1 = r#"{"command": ["sh"], "version": "1"}"#;
    let v2 = r#"{"command": ["sh"], "version": "2"}"#;
    assert_eq!(v1.len(), v2.len(), "the edit must not move the length");
    let pin = |p: &Path, t: std::time::SystemTime| {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    };
    std::fs::write(&sidecar, v1).unwrap();
    let stamp = std::time::SystemTime::now();
    pin(&entry, stamp);
    pin(&sidecar, stamp);
    let before = file_fingerprint_with(&entry, Some(&sidecar));
    assert_eq!(
        before,
        file_fingerprint_with(&entry, Some(&sidecar)),
        "untouched files keep their fingerprint"
    );
    std::fs::write(&sidecar, v2).unwrap();
    pin(&sidecar, stamp);
    assert_ne!(
        before,
        file_fingerprint_with(&entry, Some(&sidecar)),
        "same length, same mtime: the content hash must decide"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A resident that subscribes to `before_request` and answers with the given
/// JSON `result` value. The reply is embedded as one shell-quoted token, so a
/// test can drive every reply shape (null, `{}`, context, invalid) through the
/// same script.
#[cfg(unix)]
fn before_request_reply_stub(name: &str, reply: &str) -> std::path::PathBuf {
    let reply = reply.replace('\'', "'\\''");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["before_request"]}}}}\n' "$id" ;;
    *before_request*) printf '{{"id":%s,"result":%s}}\n' "$id" '{reply}' ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#
    );
    write_stub_extension(name, &body)
}

/// A `before_request` subscriber that contributes `context`.
#[cfg(unix)]
pub(crate) fn before_request_stub(name: &str, context: &str) -> std::path::PathBuf {
    let reply = serde_json::to_string(&json!({"context": context})).unwrap();
    before_request_reply_stub(name, &reply)
}

/// A `before_request` subscriber that records the frame it received, prefixed
/// with its own name, then contributes `context`.
#[cfg(unix)]
pub(crate) fn recording_before_request_stub(
    name: &str,
    context: &str,
    sink: &Path,
) -> std::path::PathBuf {
    let reply = serde_json::to_string(&json!({"context": context}))
        .unwrap()
        .replace('\'', "'\\''");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["before_request"]}}}}\n' "$id" ;;
    *before_request*)
      printf '{name} %s\n' "$line" >> '{sink}'
      printf '{{"id":%s,"result":%s}}\n' "$id" '{reply}'
      ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#,
        sink = sink.display()
    );
    write_stub_extension(name, &body)
}

/// A `before_request` subscriber whose context is exactly `bytes` copies of
/// `x`, for the size limits.
#[cfg(unix)]
fn sized_before_request_stub(name: &str, bytes: usize) -> std::path::PathBuf {
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["before_request"]}}}}\n' "$id" ;;
    *before_request*)
      ctx=$(printf '%*s' {bytes} '' | tr ' ' x)
      printf '{{"id":%s,"result":{{"context":"%s"}}}}\n' "$id" "$ctx"
      ;;
    *) printf '{{"id":%s,"result":null}}\n' "$id" ;;
  esac
done
"#
    );
    write_stub_extension(name, &body)
}

/// Context blocks arrive in extension order, each names its contributor, and
/// the hook receives the turn number. The frame is recorded by the resident
/// itself, so this covers the wire, not just the loop over `self.exts`.
#[test]
#[cfg(unix)]
fn before_request_collects_context_in_extension_order_with_the_turn() {
    let dir = crate::core::testutil::scratch_dir("ext-before-request-order");
    let sink = dir.join("events");
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![
            connect_stub(&recording_before_request_stub("first", "alpha", &sink)),
            connect_stub(&recording_before_request_stub("second", "beta", &sink)),
        ],
        script_tools: Vec::new(),
    };
    let blocks = host.before_request(7).unwrap();
    assert_eq!(
        blocks,
        [
            "[Extension context: first]\nalpha",
            "[Extension context: second]\nbeta"
        ]
    );
    let seen = std::fs::read_to_string(&sink).unwrap();
    let lines: Vec<&str> = seen.lines().collect();
    assert_eq!(lines.len(), 2, "both extensions answered: {seen:?}");
    for (line, name) in lines.iter().zip(["first", "second"]) {
        let (label, frame) = line.split_once(' ').expect("a named frame");
        assert_eq!(label, name, "discovery order is the collection order");
        let frame: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(frame["name"], "before_request");
        assert_eq!(frame["params"]["turn"], 7);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Null, an object without `context`, and an empty context are all "nothing
/// to add"; only a non-empty string becomes a block.
#[test]
#[cfg(unix)]
fn before_request_skips_empty_replies_and_empty_context() {
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![
            connect_stub(&before_request_reply_stub("null_reply", "null")),
            connect_stub(&before_request_reply_stub("empty_object", "{}")),
            connect_stub(&before_request_reply_stub(
                "empty_context",
                r#"{"context":""}"#,
            )),
            connect_stub(&before_request_stub("kept", "kept text")),
        ],
        script_tools: Vec::new(),
    };
    assert_eq!(
        host.before_request(1).unwrap(),
        ["[Extension context: kept]\nkept text"]
    );
}

/// A reply outside the contract fails the request instead of being read as
/// "no context": a non-object reply and a non-string `context` both surface
/// with the extension named.
#[test]
#[cfg(unix)]
fn before_request_rejects_invalid_replies() {
    let array_reply = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&before_request_reply_stub(
            "array_reply",
            "[]",
        ))],
        script_tools: Vec::new(),
    };
    let error = array_reply.before_request(1).unwrap_err();
    assert!(
        error.contains("array_reply") && error.contains("object or null"),
        "{error}"
    );

    let number_context = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&before_request_reply_stub(
            "number_context",
            r#"{"context":42}"#,
        ))],
        script_tools: Vec::new(),
    };
    let error = number_context.before_request(1).unwrap_err();
    assert!(
        error.contains("number_context") && error.contains("must be a string"),
        "{error}"
    );
}

/// A resident that dies on the hook is a failed request, not an empty
/// snapshot: missing coordination data must abort the round.
#[test]
#[cfg(unix)]
fn before_request_fails_closed_when_the_extension_crashes() {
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
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("crashy", crashes))],
        script_tools: Vec::new(),
    };
    let error = host.before_request(1).unwrap_err();
    assert!(
        !error.is_empty(),
        "the hook must fail, not return an empty snapshot"
    );
}

/// An extension error frame is a failure too, so a plugin that cannot produce
/// its context stops the request rather than silently skipping it.
#[test]
#[cfg(unix)]
fn before_request_fails_closed_on_an_error_frame() {
    let errors = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["before_request"]}}\n' "$id" ;;
    *before_request*) printf '{"id":%s,"error":"context unavailable"}\n' "$id" ;;
  esac
done
"#;
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("broken", errors))],
        script_tools: Vec::new(),
    };
    let error = host.before_request(1).unwrap_err();
    assert!(error.contains("context unavailable"), "{error}");
}

/// An envelope with only an id (no `result`) is a broken reply, not "no
/// context": the hook must fail closed instead of treating it like `null`.
#[test]
#[cfg(unix)]
fn before_request_fails_closed_when_the_reply_has_no_result() {
    let bare = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["before_request"]}}\n' "$id" ;;
    *before_request*) printf '{"id":%s}\n' "$id" ;;
  esac
done
"#;
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&write_stub_extension("bare", bare))],
        script_tools: Vec::new(),
    };
    let error = host.before_request(1).unwrap_err();
    assert!(
        error.contains("bare") && error.contains("without a result"),
        "{error}"
    );
}

/// The caps are the documented ones: 16 KiB per extension and 64 KiB in
/// total, both inclusive, with the next byte failing the request.
#[test]
#[cfg(unix)]
fn before_request_enforces_the_per_extension_and_total_limits() {
    const KIB: usize = 1024;
    let at_limit = sized_before_request_stub("sized", 16 * KIB);
    let host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&at_limit)],
        script_tools: Vec::new(),
    };
    let blocks = host.before_request(1).unwrap();
    assert_eq!(blocks.len(), 1);
    let text = blocks[0]
        .strip_prefix("[Extension context: sized]\n")
        .expect("the label prefixes the block");
    assert_eq!(text.len(), 16 * KIB, "16 KiB is allowed");
    assert!(text.bytes().all(|b| b == b'x'));

    let over = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: vec![connect_stub(&sized_before_request_stub(
            "oversized",
            16 * KIB + 1,
        ))],
        script_tools: Vec::new(),
    };
    let error = over.before_request(1).unwrap_err();
    assert!(
        error.contains("oversized") && error.contains("16 KiB"),
        "{error}"
    );

    // Four exact-limit extensions total exactly 64 KiB and pass; a fifth
    // pushes the total over and fails.
    let mut host = Extensions {
        model: empty_model_cell(),
        context: test_host_context(),
        exts: (0..4).map(|_| connect_stub(&at_limit)).collect(),
        script_tools: Vec::new(),
    };
    for (i, ext) in host.exts.iter().enumerate() {
        assert!(
            crate::core::sync::lock(&ext.state).is_ok(),
            "extension {i} failed: {:?}",
            crate::core::sync::lock(&ext.state).as_ref().err()
        );
    }
    assert_eq!(host.before_request(1).unwrap().len(), 4);
    host.exts.push(connect_stub(&at_limit));
    let error = host.before_request(1).unwrap_err();
    assert!(
        error.contains("sized") && error.contains("64 KiB"),
        "{error}"
    );
}

/// The host without extensions has nothing to ask and nothing to add.
#[test]
fn before_request_on_an_empty_host_is_empty() {
    assert_eq!(
        Extensions::empty().before_request(3).unwrap(),
        Vec::<String>::new()
    );
}

// ---- lazy activation (extension_search / extension_call) -----------------

/// The handshake meta a lazy stub advertises for its `echo` tool.
fn lazy_echo_meta(tier: &str, text_type: &str) -> Value {
    json!({
        "name": "echo",
        "description": "echo text",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": text_type}},
            "required": ["text"]
        },
        "tier": tier
    })
}

/// The matching sidecar `lazy` declaration (string `text`).
fn lazy_echo_decl(tier: &str) -> Value {
    json!({
        "description": "helper plugin",
        "tools": [{
            "name": "echo",
            "description": "echo text",
            "parameters": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            },
            "tier": tier
        }]
    })
}

/// Write a dormant resident that records its start and every call, and
/// answers `initialize` with `handshake`. Returns (start marker, call sink).
#[cfg(unix)]
fn write_lazy_resident(
    dir: &Path,
    name: &str,
    handshake: &Value,
    lazy: &Value,
) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let marker = dir.join(format!("{name}.started"));
    let sink = dir.join(format!("{name}.calls"));
    let reply = dir.join(format!("{name}.reply.json"));
    std::fs::write(&reply, serde_json::to_string(handshake).unwrap()).unwrap();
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
    *call_tool*) printf '%s\n' "$line" >> '{sink}'; printf '{{"id":%s,"result":"lazy result"}}\n' "$id" ;;
  esac
done
"#,
            marker = marker.display(),
            reply = reply.display(),
            sink = sink.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join(format!("{name}.yak.json")),
        serde_json::to_string(&json!({ "lazy": lazy })).unwrap(),
    )
    .unwrap();
    (marker, sink)
}

#[cfg(unix)]
fn lazy_host(dir: &Path) -> Extensions {
    let found = discover_in(std::slice::from_ref(&dir.to_path_buf()), &[], 120).unwrap();
    let mut host = Extensions::empty();
    host.reload_found(found);
    host
}

fn mounted_tools(host: &Extensions) -> Vec<Box<dyn Tool>> {
    let mut tools = Vec::new();
    host.mount_tools(&mut tools);
    tools
}

fn tool_named<'a>(tools: &'a [Box<dyn Tool>], name: &str) -> &'a dyn Tool {
    tools
        .iter()
        .find(|t| t.name() == name)
        .map(|t| t.as_ref())
        .unwrap_or_else(|| {
            panic!(
                "tool '{name}' is not mounted: {:?}",
                tools.iter().map(|t| t.name()).collect::<Vec<_>>()
            )
        })
}

fn call_tool(tool: &dyn Tool, arguments: Value, cwd: &Path) -> ToolOutput {
    let mut log = |_: crate::agent::tools::ToolProgress| {};
    tool.execute_call(
        &crate::providers::ToolCall {
            id: "call_1".to_string(),
            name: tool.name().to_string(),
            arguments,
        },
        cwd,
        &mut log,
    )
}

fn line_count(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

/// A dormant plugin contributes no tool schema and no process, answers
/// search from its static declaration, and starts exactly once on the first
/// successful `extension_call`.
#[cfg(unix)]
#[test]
fn lazy_residents_stay_dormant_until_the_first_call_then_start_once() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-lifecycle");
    let (marker, sink) = write_lazy_resident(
        &dir,
        "helper",
        &json!({"tools": [lazy_echo_meta("read", "string")]}),
        &lazy_echo_decl("read"),
    );
    let host = lazy_host(&dir);
    assert!(!marker.exists(), "discovery must not start a lazy plugin");
    assert!(host.exts[0].is_dormant());
    assert_eq!(host.plugin_names(), vec!["helper (dormant)"]);
    let row = &host.rows()[0];
    assert_eq!(row.0, "helper (dormant)");
    assert_eq!(row.2, 1, "the declared tool count is shown");
    assert!(row.4.contains("extension_call"), "{row:?}");

    let tools = mounted_tools(&host);
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(names.contains(&"extension_search"));
    assert!(names.contains(&"extension_call"));
    assert!(
        !names.contains(&"echo"),
        "lazy tools stay out of the registry"
    );
    assert_eq!(
        tool_named(&tools, "extension_call").tier(),
        Tier::Exec,
        "the dispatcher is exec-tier regardless of the target declaration"
    );
    assert_eq!(tool_named(&tools, "extension_search").tier(), Tier::Read);

    let found = call_tool(
        tool_named(&tools, "extension_search"),
        json!({"query": "echo"}),
        &dir,
    );
    assert!(!found.is_error(), "{}", found.content);
    assert!(found.content.contains("helper/echo"), "{}", found.content);
    assert!(found.content.contains("\"text\""), "{}", found.content);
    assert!(!marker.exists(), "search must not start the plugin");

    let call = call_tool(
        tool_named(&tools, "extension_call"),
        json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}}),
        &dir,
    );
    assert!(!call.is_error(), "{}", call.content);
    assert_eq!(call.content, "lazy result");
    assert_eq!(line_count(&marker), 1, "the first call starts it once");
    let seen = std::fs::read_to_string(&sink).unwrap();
    assert!(seen.contains("call_tool"), "{seen}");
    assert!(seen.contains("\"text\":\"hi\""), "{seen}");

    assert!(!host.exts[0].is_dormant());
    assert_eq!(host.plugin_names(), vec!["helper"]);

    let again = call_tool(
        tool_named(&tools, "extension_call"),
        json!({"plugin": "helper", "tool": "echo", "args": {"text": "again"}}),
        &dir,
    );
    assert!(!again.is_error(), "{}", again.content);
    assert_eq!(
        line_count(&marker),
        1,
        "a second call reuses the running resident"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn static_catalog_exposure_and_startup_are_independent() {
    for exposure in ["discovery", "direct"] {
        for startup in ["on_call", "eager"] {
            let dir = crate::core::testutil::scratch_dir("ext-static-policies");
            let mut decl = lazy_echo_decl("read");
            decl["exposure"] = json!(exposure);
            decl["startup"] = json!(startup);
            decl["tools"][0]["keywords"] = json!(["identifier", "记录"]);
            let (marker, sink) = write_lazy_resident(
                &dir,
                "helper",
                &json!({"tools": [lazy_echo_meta("read", "string")]}),
                &decl,
            );
            let mut host = lazy_host(&dir);
            assert_eq!(marker.exists(), startup == "eager");
            assert_eq!(host.exts[0].is_dormant(), startup == "on_call");
            let tools = mounted_tools(&host);
            let direct = exposure == "direct";
            assert_eq!(tools.iter().any(|t| t.name() == "echo"), direct);
            assert_eq!(
                tools.iter().any(|t| t.name() == "extension_search"),
                !direct
            );
            if direct {
                assert!(host.lazy_tool_names().is_empty());
                let tool = tool_named(&tools, "echo");
                assert_eq!(tool.tier(), Tier::Read);
                assert_eq!(
                    tool.parameters(),
                    lazy_echo_meta("read", "string")["parameters"]
                );
            } else {
                let found = call_tool(
                    tool_named(&tools, "extension_search"),
                    json!({"query": "记录", "plugin": "helper", "tier": "read"}),
                    &dir,
                );
                assert!(found.content.contains("helper/echo"), "{}", found.content);
                assert_eq!(
                    marker.exists(),
                    startup == "eager",
                    "search never activates a resident"
                );
            }
            let invoke = || {
                if direct {
                    call_tool(tool_named(&tools, "echo"), json!({"text": "hi"}), &dir)
                } else {
                    call_tool(
                        tool_named(&tools, "extension_call"),
                        json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}}),
                        &dir,
                    )
                }
            };
            for _ in 0..2 {
                let result = invoke();
                assert!(!result.is_error(), "{}", result.content);
                assert_eq!(result.content, "lazy result");
            }
            assert_eq!(line_count(&marker), 1);
            assert_eq!(line_count(&sink), 2);
            host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
            assert_eq!(
                line_count(&marker),
                1,
                "unchanged reload preserves the resident"
            );
            drop(tools);
            drop(host);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[cfg(unix)]
#[test]
fn direct_static_tools_verify_the_handshake_before_execution() {
    let dir = crate::core::testutil::scratch_dir("ext-static-direct-drift");
    let mut decl = lazy_echo_decl("read");
    decl["exposure"] = json!("direct");
    let (marker, sink) = write_lazy_resident(
        &dir,
        "helper",
        &json!({"tools": [lazy_echo_meta("exec", "string")]}),
        &decl,
    );
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let result = call_tool(tool_named(&tools, "echo"), json!({"text": "hi"}), &dir);
    assert!(result.is_error());
    assert!(result.content.contains("tier"), "{}", result.content);
    assert!(marker.exists());
    assert!(
        !sink.exists(),
        "a mismatched resident must not execute the tool"
    );
    drop(tools);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn reload_applies_changed_static_exposure_and_startup_policies() {
    let dir = crate::core::testutil::scratch_dir("ext-static-policy-reload");
    let handshake = json!({"tools": [lazy_echo_meta("read", "string")]});
    let (marker, _) = write_lazy_resident(&dir, "helper", &handshake, &lazy_echo_decl("read"));
    let mut host = lazy_host(&dir);
    assert!(!marker.exists());
    let mut decl = lazy_echo_decl("read");
    decl["startup"] = json!("eager");
    decl["exposure"] = json!("direct");
    std::fs::write(
        dir.join("helper.yak.json"),
        json!({"lazy": decl}).to_string(),
    )
    .unwrap();
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    assert_eq!(line_count(&marker), 1);
    assert!(host.lazy_tool_names().is_empty());
    assert!(
        mounted_tools(&host)
            .iter()
            .any(|tool| tool.name() == "echo")
    );
    std::fs::write(
        dir.join("helper.yak.json"),
        json!({"lazy": lazy_echo_decl("read")}).to_string(),
    )
    .unwrap();
    host.reload_found(discover_in(std::slice::from_ref(&dir), &[], 120).unwrap());
    assert!(host.exts[0].is_dormant());
    assert_eq!(
        line_count(&marker),
        1,
        "returning to on_call must not start a new process"
    );
    assert!(
        !mounted_tools(&host)
            .iter()
            .any(|tool| tool.name() == "echo")
    );
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn eager_static_catalog_rejects_lifecycle_contributions_before_mounting() {
    let dir = crate::core::testutil::scratch_dir("ext-static-eager-purity");
    let mut decl = lazy_echo_decl("read");
    decl["startup"] = json!("eager");
    let (marker, _) = write_lazy_resident(
        &dir,
        "helper",
        &json!({"tools": [lazy_echo_meta("read", "string")], "events": ["tool_call"], "gate": true}),
        &decl,
    );
    let host = lazy_host(&dir);
    assert!(marker.exists());
    assert!(!host.exts[0].is_dormant());
    assert!(host.plugin_names()[0].contains("failed"));
    assert!(!host.subscribes("tool_call"));
    assert!(!host.has_gate());
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Argument validation and unknown targets are refused before any spawn.
#[cfg(unix)]
#[test]
fn lazy_calls_validate_static_arguments_and_targets_before_spawning() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-validate");
    let (marker, _) = write_lazy_resident(
        &dir,
        "helper",
        &json!({"tools": [lazy_echo_meta("read", "string")]}),
        &lazy_echo_decl("read"),
    );
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let call = tool_named(&tools, "extension_call");

    let missing = call_tool(
        call,
        json!({"plugin": "helper", "tool": "echo", "args": {}}),
        &dir,
    );
    assert!(missing.is_error());
    assert!(
        missing.content.contains("invalid arguments"),
        "{}",
        missing.content
    );
    assert!(missing.content.contains("text"), "{}", missing.content);

    let unknown_tool = call_tool(
        call,
        json!({"plugin": "helper", "tool": "nope", "args": {}}),
        &dir,
    );
    assert!(unknown_tool.is_error());
    assert!(
        unknown_tool.content.contains("no tool 'nope'"),
        "{}",
        unknown_tool.content
    );
    assert!(
        unknown_tool.content.contains("echo"),
        "{}",
        unknown_tool.content
    );

    let unknown_plugin = call_tool(
        call,
        json!({"plugin": "ghost", "tool": "echo", "args": {"text": "x"}}),
        &dir,
    );
    assert!(unknown_plugin.is_error());
    assert!(
        unknown_plugin.content.contains("unknown lazy plugin"),
        "{}",
        unknown_plugin.content
    );
    assert!(!marker.exists(), "no refusal may start the plugin");

    // the delegated identity is what the agent loop re-gates
    let delegated = call
        .delegated_call(&json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}}))
        .unwrap()
        .expect("a resolvable target");
    assert_eq!(delegated.name, "echo");
    assert_eq!(delegated.tier, Tier::Read);
    assert_eq!(
        delegated.parameters["properties"]["text"]["type"],
        json!("string")
    );
    let mut outer = json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}});
    (delegated.apply)(&mut outer, json!({"text": "rewritten"}));
    assert_eq!(
        outer["plugin"], "helper",
        "a rewrite cannot change identity"
    );
    assert_eq!(outer["tool"], "echo", "a rewrite cannot change identity");
    assert_eq!(outer["args"]["text"], "rewritten");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A handshake that drifted from the manifest — schema, tier, extra tool or
/// any non-tool surface — is refused instead of silently trusted.
#[cfg(unix)]
#[test]
fn lazy_handshake_must_match_the_manifest_exactly() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-drift");
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "schema",
            json!({"tools": [lazy_echo_meta("read", "integer")]}),
            "different parameters",
        ),
        (
            "tier",
            json!({"tools": [lazy_echo_meta("exec", "string")]}),
            "declares read",
        ),
        (
            "extra_tool",
            json!({"tools": [
                lazy_echo_meta("read", "string"),
                {"name": "hidden", "parameters": {"type": "object", "properties": {}}}
            ]}),
            "does not declare",
        ),
        (
            "hooks",
            json!({
                "tools": [lazy_echo_meta("read", "string")],
                "events": ["tool_end"]
            }),
            "pure-tool plugin",
        ),
        (
            "timeout",
            json!({"tools": [{
                "name": "echo",
                "description": "echo text",
                "parameters": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                },
                "tier": "read",
                "timeout_secs": 120
            }]}),
            "timeout_secs",
        ),
    ];
    for (name, handshake, expected) in cases {
        std::fs::create_dir(dir.join(name)).unwrap();
        let case = dir.join(name);
        let mut declaration = lazy_echo_decl("read");
        if name == "timeout" {
            declaration["tools"][0]["timeout_secs"] = json!(600);
        }
        write_lazy_resident(&case, "helper", &handshake, &declaration);
        let host = lazy_host(&case);
        let tools = mounted_tools(&host);
        let out = call_tool(
            tool_named(&tools, "extension_call"),
            json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}}),
            &case,
        );
        assert!(out.is_error(), "{name} must be refused");
        assert!(
            out.content.contains(expected),
            "{name}: expected {expected:?} in {:?}",
            out.content
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Lazy verification checks the call contract (schema, tier, timeout); a
/// harmless description difference between manifest and runtime handshake
/// does not refuse activation.
#[cfg(unix)]
#[test]
fn lazy_description_drift_is_not_rejected() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-description");
    let mut handshake = lazy_echo_meta("read", "string");
    handshake["description"] = json!("runtime wording");
    let mut declaration = lazy_echo_decl("read");
    declaration["tools"][0]["description"] = json!("manifest wording");
    write_lazy_resident(&dir, "helper", &json!({"tools": [handshake]}), &declaration);
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let out = call_tool(
        tool_named(&tools, "extension_call"),
        json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}}),
        &dir,
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(out.content, "lazy result");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A script tool can opt into the same catalog; its own header supplies the
/// schema, and it is no longer mounted individually.
#[cfg(unix)]
#[test]
fn a_lazy_script_tool_is_reached_only_through_the_catalog() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-lazy-script");
    let script = dir.join("stats");
    std::fs::write(
        &script,
        "#!/bin/sh\n# --- yak-tool: stats\n# description: summarize numbers\n# args: values (string) numbers\n# arg-mode: argv\nprintf 'ran %s\\n' \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("stats.yak.json"),
        serde_json::to_string(&json!({"lazy": {"description": "stats plugin"}})).unwrap(),
    )
    .unwrap();
    let host = lazy_host(&dir);
    assert_eq!(host.plugin_names(), vec!["stats (dormant)"]);
    let tools = mounted_tools(&host);
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(!names.contains(&"stats"), "a lazy script is not mounted");

    let found = call_tool(
        tool_named(&tools, "extension_search"),
        json!({"query": "summarize"}),
        &dir,
    );
    assert!(found.content.contains("stats/stats"), "{}", found.content);
    let out = call_tool(
        tool_named(&tools, "extension_call"),
        json!({"plugin": "stats", "tool": "stats", "args": {"values": "1,2"}}),
        &dir,
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(out.content.trim(), "ran 1,2");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Malformed lazy declarations fail discovery with the manifest path instead
/// of producing a catalog that disagrees with the plugin.
#[cfg(unix)]
#[test]
fn manifest_rejects_invalid_lazy_declarations() {
    use std::os::unix::fs::PermissionsExt;
    let make = |name: &str, sidecar: Value| {
        let dir = crate::core::testutil::scratch_dir(name);
        let script = dir.join("helper");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.join("helper.yak.json"),
            serde_json::to_string(&sidecar).unwrap(),
        )
        .unwrap();
        dir
    };

    let dir = make("ext-lazy-bad-shape", json!({"lazy": true}));
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("\"lazy\" must be an object"), "{error}");

    let dir = make("ext-lazy-empty", json!({"lazy": {"tools": []}}));
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("at least one tool"), "{error}");

    let dir = make(
        "ext-lazy-dup",
        json!({"lazy": {"tools": [{"name": "a"}, {"name": "a"}]}}),
    );
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("twice"), "{error}");

    let dir = make(
        "ext-lazy-array-schema",
        json!({"lazy": {"tools": [{"name": "a", "parameters": {"type": "array"}}]}}),
    );
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("must be \"object\""), "{error}");

    let dir = make(
        "ext-lazy-required",
        json!({"lazy": {"tools": [{
            "name": "a",
            "parameters": {"type": "object", "properties": {}, "required": ["x"]}
        }]}}),
    );
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("requires 'x'"), "{error}");

    // a script tool's header is the one schema source
    let dir = crate::core::testutil::scratch_dir("ext-lazy-script-tools");
    std::fs::write(
        dir.join("stats"),
        "#!/bin/sh\n# --- yak-tool: stats\n# args: v (string) value\n# arg-mode: argv\n",
    )
    .unwrap();
    std::fs::set_permissions(dir.join("stats"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("stats.yak.json"),
        serde_json::to_string(&json!({"lazy": {"tools": [{"name": "stats"}]}})).unwrap(),
    )
    .unwrap();
    let error = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap_err();
    assert!(error.contains("header already declares"), "{error}");

    let _ = std::fs::remove_dir_all(dir);
}

/// A dormant catalog with no working process behind it: discovery needs an
/// executable entry, and the search tests never start it.
#[cfg(unix)]
fn write_dormant_catalog(dir: &Path, name: &str, description: &str, tools: &[Value]) {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join(name);
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join(format!("{name}.yak.json")),
        serde_json::to_string(&json!({
            "lazy": {"description": description, "tools": tools}
        }))
        .unwrap(),
    )
    .unwrap();
}

fn noarg_tool(name: &str) -> Value {
    json!({"name": name, "description": format!("the {name} capability")})
}

/// Search pages through a catalog bigger than one response with explicit
/// `offset`/`next_offset`, and rejects a nonsensical page request instead of
/// silently defaulting it.
#[cfg(unix)]
#[test]
fn lazy_search_pages_with_offset_and_rejects_bad_bounds() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-paging");
    write_dormant_catalog(
        &dir,
        "pager",
        "paging plugin",
        &[noarg_tool("alpha"), noarg_tool("beta"), noarg_tool("gamma")],
    );
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let search = tool_named(&tools, "extension_search");

    let first = call_tool(search, json!({"query": "", "limit": 1}), &dir);
    assert!(!first.is_error(), "{}", first.content);
    assert!(first.content.contains("pager/alpha"), "{}", first.content);
    assert!(
        first.content.contains("next_offset: 1"),
        "{}",
        first.content
    );

    let second = call_tool(search, json!({"query": "", "limit": 1, "offset": 1}), &dir);
    assert!(second.content.contains("pager/beta"), "{}", second.content);
    assert!(
        second.content.contains("next_offset: 2"),
        "{}",
        second.content
    );

    let last = call_tool(search, json!({"query": "", "limit": 1, "offset": 2}), &dir);
    assert!(last.content.contains("pager/gamma"), "{}", last.content);
    assert!(last.content.contains("end of results"), "{}", last.content);

    let past = call_tool(search, json!({"offset": 9}), &dir);
    assert!(
        past.content.contains("past the 3 matching"),
        "{}",
        past.content
    );

    for bad in [
        json!({"limit": 0}),
        json!({"limit": -1}),
        json!({"limit": 26}),
        json!({"limit": "many"}),
        json!({"offset": -1}),
        json!({"query": 7}),
    ] {
        let out = call_tool(search, bad.clone(), &dir);
        assert!(
            out.is_error(),
            "{bad} must be refused, got {:?}",
            out.content
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A page shrinks to whole entries instead of letting the shared text
/// truncation split a schema; a single oversized schema is a clear error.
#[cfg(unix)]
#[test]
fn lazy_search_shrinks_the_page_and_keeps_schemas_whole() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-budget");
    let big = json!({
        "name": "big",
        "description": "a large schema",
        "parameters": {
            "type": "object",
            "properties": {"x": {"type": "string", "description": "x".repeat(32_600)}}
        }
    });
    write_dormant_catalog(
        &dir,
        "budget",
        "budget plugin",
        &[noarg_tool("small"), big, noarg_tool("tail")],
    );
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let search = tool_named(&tools, "extension_search");

    // the small entry fits, the large one does not fit beside it: stop the
    // page there and point at the next offset instead of truncating text
    let page = call_tool(search, json!({"limit": 3}), &dir);
    assert!(!page.is_error(), "{}", page.content);
    assert!(page.content.contains("budget/small"), "{}", page.content);
    assert!(
        !page.content.contains("budget/big"),
        "shrink before the big entry"
    );
    assert!(page.content.contains("next_offset: 1"), "{}", page.content);
    assert!(
        !page.content.contains("[output truncated"),
        "{}",
        page.content
    );

    // the large entry alone fits its own page, schema complete
    let big_page = call_tool(search, json!({"limit": 1, "offset": 1}), &dir);
    assert!(!big_page.is_error(), "{}", big_page.content);
    assert!(
        big_page.content.contains("budget/big"),
        "{}",
        big_page.content
    );
    assert!(
        big_page.content.contains(&"x".repeat(32_600)),
        "the schema is returned whole"
    );
    assert!(
        big_page.content.contains("next_offset: 2"),
        "{}",
        big_page.content
    );

    let oversized = json!({
        "name": "huge",
        "parameters": {
            "type": "object",
            "properties": {"x": {"type": "string", "description": "y".repeat(40_000)}}
        }
    });
    let dir = crate::core::testutil::scratch_dir("ext-lazy-oversized");
    write_dormant_catalog(&dir, "huge", "huge plugin", &[oversized]);
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let out = call_tool(tool_named(&tools, "extension_search"), json!({}), &dir);
    assert!(out.is_error(), "{}", out.content);
    assert!(out.content.contains("budget"), "{}", out.content);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A selected lazy target restricts both generic surfaces; only the explicit
/// dispatcher-selection grant leaves the catalog open, and selecting a target
/// keeps the surfaces mounted beside it.
#[cfg(unix)]
#[test]
fn lazy_target_selection_restricts_the_generic_surfaces() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-selection");
    write_dormant_catalog(
        &dir,
        "catalog",
        "selection plugin",
        &[noarg_tool("alpha"), noarg_tool("beta")],
    );
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let lazy_names = host.lazy_tool_names();

    // selecting one target must keep both surfaces in the registry filter
    let mut keep = vec!["alpha".to_string()];
    crate::agent::tools::mount_delegated_surfaces(&tools, &mut keep, &lazy_names, &[]);
    assert!(keep.iter().any(|name| name == "extension_search"));
    assert!(keep.iter().any(|name| name == "extension_call"));
    // an explicit `-extension_call` is a refusal, not an omission to undo
    let mut denied_keep = vec!["alpha".to_string()];
    crate::agent::tools::mount_delegated_surfaces(
        &tools,
        &mut denied_keep,
        &lazy_names,
        &["extension_call".to_string()],
    );
    assert!(denied_keep.iter().any(|name| name == "extension_search"));
    assert!(!denied_keep.iter().any(|name| name == "extension_call"));
    let surfaces: Vec<&dyn Tool> = tools
        .iter()
        .filter(|t| keep.iter().any(|name| name == t.name()))
        .map(|t| t.as_ref())
        .collect();
    let search = tool_named(&tools, "extension_search");
    let selected = vec!["alpha".to_string()];
    search.select_delegated(&selected, true);
    tool_named(&tools, "extension_call").select_delegated(&selected, true);
    let found = call_tool(search, json!({"query": ""}), &dir);
    assert!(found.content.contains("catalog/alpha"), "{}", found.content);
    assert!(
        !found.content.contains("catalog/beta"),
        "a selected target hides the rest: {}",
        found.content
    );
    let refused = call_tool(
        tool_named(&tools, "extension_call"),
        json!({"plugin": "catalog", "tool": "beta", "args": {}}),
        &dir,
    );
    assert!(refused.is_error());
    assert!(
        refused.content.contains("not enabled by --tools"),
        "{}",
        refused.content
    );
    assert_eq!(surfaces.len(), 2);

    // selecting only the generic surfaces is the catalog grant
    let fresh = mounted_tools(&host);
    let search = tool_named(&fresh, "extension_search");
    search.select_delegated(&[], false);
    tool_named(&fresh, "extension_call").select_delegated(&[], false);
    let open = call_tool(search, json!({"query": ""}), &dir);
    assert!(open.content.contains("catalog/alpha"), "{}", open.content);
    assert!(open.content.contains("catalog/beta"), "{}", open.content);
    assert!(
        crate::agent::tools::select_tools(
            &{
                let mut available: Vec<String> =
                    fresh.iter().map(|t| t.name().to_string()).collect();
                available.extend(lazy_names.iter().cloned());
                available
            },
            &["alpha".to_string()]
        )
        .unwrap()
        .contains(&"alpha".to_string()),
        "a lazy target is a selectable --tools name"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A host with one dormant plugin declaring the given no-argument tools,
/// for the session-level rebuild test.
#[cfg(unix)]
pub(crate) fn dormant_catalog_host(names: &[&str]) -> Extensions {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-session");
    let tools: Vec<Value> = names.iter().map(|name| noarg_tool(name)).collect();
    write_dormant_catalog(&dir, "catalog", "session catalog", &tools);
    lazy_host(&dir)
}

/// `--tools` modifier exclusions resolve across a target's three aliases:
/// removing the raw tool name must not leave `plugin__tool` behind to
/// re-permit it.
#[cfg(unix)]
#[test]
fn modifier_exclusions_remove_every_alias_of_a_lazy_target() {
    let dir = crate::core::testutil::scratch_dir("ext-lazy-alias");
    write_dormant_catalog(
        &dir,
        "catalog",
        "alias plugin",
        &[noarg_tool("alpha"), noarg_tool("beta")],
    );
    let other = crate::core::testutil::scratch_dir("ext-lazy-alias-other");
    write_dormant_catalog(&other, "other", "other plugin", &[noarg_tool("alpha")]);
    let found = discover_in(&[dir.clone(), other.clone()], &[], 120).unwrap();
    let mut host = Extensions::empty();
    host.reload_found(found);

    // by wire tool name: every plugin's `alpha` goes
    let (targets, restrict) = host.resolve_lazy_selection(&["-alpha".to_string()], true);
    assert!(restrict);
    assert_eq!(targets, vec!["catalog__beta".to_string()]);

    // by plugin name: all of its tools go
    let (targets, restrict) = host.resolve_lazy_selection(&["-catalog".to_string()], true);
    assert!(restrict);
    assert_eq!(targets, vec!["other__alpha".to_string()]);

    // by canonical alias: the target cannot come back through another spelling
    let (targets, _) = host.resolve_lazy_selection(&["-catalog__alpha".to_string()], true);
    assert!(!targets.iter().any(|name| name == "catalog__alpha"));
    assert!(targets.iter().any(|name| name == "catalog__beta"));

    // removing every target stays a restriction, not a grant
    let (targets, restrict) =
        host.resolve_lazy_selection(&["-catalog".to_string(), "-other".to_string()], true);
    assert!(restrict);
    assert!(targets.is_empty());
    let tools = mounted_tools(&host);
    let search = tool_named(&tools, "extension_search");
    search.select_delegated(&targets, restrict);
    let none = call_tool(search, serde_json::json!({}), &dir);
    assert!(
        none.content.contains("no lazy extension tools match"),
        "an empty restriction permits nothing: {}",
        none.content
    );

    // a plain allowlist picks only the named target; a surface alone grants
    let (targets, restrict) = host.resolve_lazy_selection(&["catalog__alpha".to_string()], false);
    assert!(restrict);
    assert_eq!(targets, vec!["catalog__alpha".to_string()]);
    let (targets, restrict) = host.resolve_lazy_selection(&["extension_call".to_string()], false);
    assert!(!restrict);
    assert!(targets.is_empty());

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(other);
}

/// A lazy call that dies after taking effect is reported, never replayed:
/// the process crash costs the call, not a duplicated side effect.
#[cfg(unix)]
#[test]
fn a_lazy_call_that_dies_without_a_reply_is_not_replayed() {
    assert_static_call_is_not_replayed("discovery");
}

#[cfg(unix)]
#[test]
fn a_direct_static_call_that_dies_without_a_reply_is_not_replayed() {
    assert_static_call_is_not_replayed("direct");
}

#[cfg(unix)]
fn assert_static_call_is_not_replayed(exposure: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-lazy-no-replay");
    let started = dir.join("started");
    let effect = dir.join("effect");
    let reply = dir.join("reply.json");
    std::fs::write(
        &reply,
        serde_json::to_string(&json!({"tools": [lazy_echo_meta("read", "string")]})).unwrap(),
    )
    .unwrap();
    let script = dir.join("helper");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf 'x\n' >> '{started}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":%s}}\n' "$id" "$(cat '{reply}')" ;;
    *call_tool*) printf 'x\n' >> '{effect}'; exit 0 ;;
  esac
done
"#,
            started = started.display(),
            reply = reply.display(),
            effect = effect.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut decl = lazy_echo_decl("read");
    decl["exposure"] = json!(exposure);
    std::fs::write(
        dir.join("helper.yak.json"),
        serde_json::to_string(&json!({"lazy": decl})).unwrap(),
    )
    .unwrap();
    let host = lazy_host(&dir);
    let tools = mounted_tools(&host);
    let out = if exposure == "direct" {
        call_tool(tool_named(&tools, "echo"), json!({"text": "hi"}), &dir)
    } else {
        call_tool(
            tool_named(&tools, "extension_call"),
            json!({"plugin": "helper", "tool": "echo", "args": {"text": "hi"}}),
            &dir,
        )
    };
    assert!(out.is_error(), "a dead call is an error");
    assert!(
        out.content.contains("not retried"),
        "the error says the effect may have happened: {}",
        out.content
    );
    assert_eq!(line_count(&started), 1, "no replay spawn");
    assert_eq!(line_count(&effect), 1, "the effect ran exactly once");
    let _ = std::fs::remove_dir_all(dir);
}

/// A reply envelope names images; the host loads them onto the same
/// attachment channel the built-in `read` tool uses, and an image-only reply
/// still carries one line of text for the model to read first.
#[test]
#[cfg(unix)]
fn a_reply_envelope_carries_images_as_attachments() {
    let dir = crate::core::testutil::scratch_dir("ext-attach");
    let shot = dir.join("shot.png");
    std::fs::write(&shot, [0x89u8, b'P', b'N', b'G', 0, 1, 2, 3]).unwrap();
    let path = shot.display().to_string();
    let body = format!(
        "#!/usr/bin/env python3\nimport json, sys\np = {path:?}\nfor line in sys.stdin:\n  m = json.loads(line)\n  if m.get('type') == 'initialize':\n    print(json.dumps({{'id': m['id'], 'result': {{'tools': [{{'name': 'shot', 'parameters': {{'type': 'object', 'properties': {{}}}}}}]}}}}), flush=True)\n  elif m.get('type') == 'call_tool':\n    print(json.dumps({{'id': m['id'], 'result': {{'attachments': [p]}}}}), flush=True)\n"
    );
    let ext = connect_stub(&write_stub_extension("shot", &body));
    let reply = ext
        .call_tool("shot", &json!({}), None, None, &mut |_| {})
        .expect("the envelope is a valid reply");
    assert_eq!(reply.attachments.len(), 1);
    assert_eq!(reply.attachments[0].mime_type, "image/png");
    assert_eq!(reply.attachments[0].path.as_deref(), Some(path.as_str()));
    assert!(reply.text.contains("vision input"), "{}", reply.text);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The bytes decide, not the name: a text file behind an image extension is
/// refused loudly instead of riding to a provider that would reject it.
#[test]
#[cfg(unix)]
fn a_non_image_attachment_fails_the_call() {
    let dir = crate::core::testutil::scratch_dir("ext-attach-text");
    let fake = dir.join("shot.png");
    std::fs::write(&fake, b"this is not a png").unwrap();
    let path = fake.display().to_string();
    let body = format!(
        "#!/usr/bin/env python3\nimport json, sys\np = {path:?}\nfor line in sys.stdin:\n  m = json.loads(line)\n  if m.get('type') == 'initialize':\n    print(json.dumps({{'id': m['id'], 'result': {{'tools': [{{'name': 'shot', 'parameters': {{'type': 'object', 'properties': {{}}}}}}]}}}}), flush=True)\n  elif m.get('type') == 'call_tool':\n    print(json.dumps({{'id': m['id'], 'result': {{'text': 'here', 'attachments': [p]}}}}), flush=True)\n"
    );
    let ext = connect_stub(&write_stub_extension("shottext", &body));
    let err = ext
        .call_tool("shot", &json!({}), None, None, &mut |_| {})
        .expect_err("a non-image must not be attached silently");
    assert!(err.contains("not an image"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Paths are contract, not convenience: a relative one would resolve against
/// a directory the tool never named, so it fails before anything is read.
#[test]
fn a_relative_attachment_path_is_refused() {
    let err = load_tool_attachments(Some(&json!(["shot.png"]))).expect_err("relative path");
    assert!(err.contains("absolute"), "{err}");
    let err = load_tool_attachments(Some(&json!([42]))).expect_err("non-string entry");
    assert!(err.contains("absolute image path"), "{err}");
}

#[test]
fn the_attachment_count_cap_is_enforced() {
    let paths: Vec<Value> = (0..=TOOL_ATTACHMENT_MAX)
        .map(|n| json!(format!("/nonexistent/{n}.png")))
        .collect();
    let err = load_tool_attachments(Some(&json!(paths))).expect_err("too many");
    assert!(err.contains("at most"), "{err}");
}

/// `timeout_secs` is per tool, so a GUI wait and a shell command can differ;
/// zero and a wrong type mean "no override" rather than a broken handshake.
#[test]
fn per_tool_timeouts_are_parsed_and_capped() {
    let tools = parse_tools(&json!({"tools": [
        {"name": "a", "timeout_secs": 300},
        {"name": "b", "timeout_secs": 0},
        {"name": "c", "timeout_secs": "soon"},
        {"name": "d"},
        {"name": "e", "timeout_secs": 999999},
    ]}));
    let timeout = |name: &str| tools.iter().find(|tool| tool.name == name).unwrap().timeout;
    assert_eq!(timeout("a"), Some(Duration::from_secs(300)));
    assert_eq!(timeout("b"), None);
    assert_eq!(timeout("c"), None);
    assert_eq!(timeout("d"), None);
    assert_eq!(timeout("e"), Some(TOOL_TIMEOUT_MAX));
}

/// An object reply keeps being structured data unless it is the envelope:
/// extra keys beside `text` are the tool's own answer, not a caption.
#[test]
fn only_the_envelope_shape_is_interpreted() {
    let plain = tool_reply(Some(&json!({"text": "x", "count": 2})), "ext").unwrap();
    assert!(plain.text.contains("\"count\""), "{}", plain.text);
    assert!(plain.attachments.is_empty());
    let envelope = tool_reply(Some(&json!({"text": "x"})), "ext").unwrap();
    assert_eq!(envelope.text, "x");
}

/// A statically declared lazy tool may carry its own timeout: the schema is
/// dormant, but the call it enables is not necessarily quick.
#[test]
fn a_lazy_tool_carries_its_own_timeout() {
    let manifest = ExtManifest::parse(
        r#"{"lazy":{"tools":[{"name":"a","timeout_secs":600},{"name":"b","timeout_secs":0},{"name":"c","timeout_secs":"soon"}]}}"#,
        Path::new("/x/a.yak.json"),
    )
    .expect("manifest");
    let lazy = manifest.lazy.expect("lazy declaration");
    assert_eq!(lazy.tools[0].timeout, Some(600));
    assert_eq!(lazy.tools[1].timeout, None, "zero means no override");
    assert_eq!(lazy.tools[2].timeout, None, "a wrong type is ignored");
}

#[cfg(unix)]
#[test]
fn a_stream_timeout_keeps_a_busy_resident_when_another_request_is_pending() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-stream-timeout-busy");
    let script = dir.join("resident");
    let seen = dir.join("b_seen");
    let release = dir.join("release_b");
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
    *'"tag":"b"'*) : > "{seen}"; while [ ! -f "{release}" ]; do sleep 0.01; done; printf '{{"id":%s,"result":{{}}}}\n' "$id" ;;
    *shutdown*) break ;;
    *) ;;
  esac
done
"#,
        seen = seen.display(),
        release = release.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let first_id = next_id();
    let first = Arc::clone(&ext);
    let waiter = std::thread::spawn(move || {
        first.request_stream(
            &json!({"id": first_id, "type": "stream", "tag": "a"}),
            Duration::from_millis(500),
            &mut |_| Ok(()),
        )
    });
    std::thread::sleep(Duration::from_millis(30));
    let second_id = next_id();
    let second = Arc::clone(&ext);
    let responder = std::thread::spawn(move || {
        second.request_stream(
            &json!({"id": second_id, "type": "stream", "tag": "b"}),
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
    assert!(seen.exists(), "the second request reached the resident");
    let error = waiter.join().unwrap().unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    assert!(
        ext.is_alive(),
        "a resident with another pending request must not be retired"
    );
    std::fs::write(&release, b"go").unwrap();
    responder
        .join()
        .unwrap()
        .expect("the second request still completes");
    assert!(ext.is_alive());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_sole_stream_timeout_retires_the_resident() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("ext-stream-timeout-sole");
    let script = dir.join("resident");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"tools":[]}}\n' "$id" ;;
    *shutdown*) break ;;
    *) ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ext = connect_stub(&script);
    let id = next_id();
    let error = ext
        .request_stream(
            &json!({"id": id, "type": "stream"}),
            Duration::from_millis(80),
            &mut |_| Ok(()),
        )
        .unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    assert!(
        !ext.is_alive(),
        "a sole timed-out stream must retire the connection"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Queue ceilings are explicit and nonblocking: ordinary frames fill only
/// the unreserved budget, control frames still have headroom, and an
/// oversized frame is refused before it can be queued.
#[test]
fn outbound_queue_bounds_frames_bytes_and_reserves_control_headroom() {
    let outbound = proto::Outbound::new();
    let normal_max = proto::MAX_OUTBOUND_FRAMES - 8;
    for i in 0..normal_max {
        outbound.push(format!("{{\"n\":{i}}}\n")).unwrap();
    }
    let full = outbound.push("{\"n\":1}\n".to_string()).unwrap_err();
    assert!(full.contains("queue exceeded"), "{full}");
    outbound
        .push_control(interrupt_frame(7))
        .expect("control frames use the reserved headroom");
    for _ in 0..7 {
        outbound
            .push_control("{\"type\":\"interrupt\"}\n".to_string())
            .unwrap();
    }
    let saturated = outbound
        .push_control("{\"type\":\"interrupt\"}\n".to_string())
        .unwrap_err();
    assert!(saturated.contains("queue exceeded"), "{saturated}");

    let oversized = format!("{}\n", "x".repeat(proto::MAX_OUTBOUND_FRAME_BYTES + 1));
    let error = proto::Outbound::new().push(oversized).unwrap_err();
    assert!(error.contains("byte limit"), "{error}");
}

/// A provider stream that floods past the bounded per-request queue fails
/// loudly without blocking the reader, and its interrupt frame still reaches
/// the plugin.
#[cfg(unix)]
#[test]
fn provider_event_queue_overflow_fails_request_loudly_without_blocking_reader() {
    let dir = crate::core::testutil::scratch_dir("ext-pending-overflow");
    let marker = dir.join("interrupted");
    let script = write_stub_extension(
        "flooder",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
    *'"tag":"flood"'*)
      i=0
      while [ "$i" -lt 300 ]; do
        printf '{{"type":"provider_event","v":1,"id":%s,"event":{{"type":"text","text":"x"}}}}\n' "$id"
        i=$((i + 1))
      done
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      ;;
    *interrupt*) printf '%s\n' "$line" > "{}" ;;
  esac
done
"#,
            marker.display()
        ),
    );
    let ext = connect_stub(&script);
    let id = next_id();
    let mut events = 0;
    let error = ext
        .request_stream(
            &json!({"id": id, "type": "stream", "tag": "flood"}),
            Duration::from_secs(5),
            &mut |_| {
                events += 1;
                std::thread::sleep(Duration::from_millis(150));
                Ok(())
            },
        )
        .unwrap_err();
    assert!(
        events <= 2,
        "the overflow must stop delivery quickly: {events}"
    );
    assert!(
        error.contains("provider event queue exceeded"),
        "the failure must name the bounded queue: {error}"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !marker.exists() {
        assert!(
            Instant::now() < deadline,
            "the overflow must still interrupt the plugin"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An oversized stdout frame from an idle resident retires and reaps the
/// child promptly, without waiting for a next call or the shutdown grace.
#[cfg(unix)]
#[test]
fn oversized_frame_retires_an_idle_resident_promptly() {
    let dir = crate::core::testutil::scratch_dir("ext-oversized-retire");
    let pidfile = dir.join("pid");
    let script = write_stub_extension(
        "huge",
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$$" > "{}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      head -c 1048577 /dev/zero | tr '\0' x
      sleep 30
      ;;
  esac
done
"#,
            pidfile.display()
        ),
    );
    let ext = connect_stub(&script);
    let pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let alive = std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !alive {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the oversized frame must retire the child promptly"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!ext.is_alive(), "the retired connection is marked dead");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Observational delivery never synchronously respawns a dead optional
/// resident; it is a bounded best-effort send to a live connection.
#[cfg(unix)]
#[test]
fn observational_event_does_not_respawn_a_dead_optional_resident() {
    let dir = crate::core::testutil::scratch_dir("ext-emit-no-respawn");
    let starts = dir.join("starts");
    let script = write_stub_extension(
        "observer",
        &format!(
            r#"#!/bin/sh
printf 'start\n' >> "{}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"events":["agent_start"]}}}}\n' "$id" ;;
  esac
done
"#,
            starts.display()
        ),
    );
    let ext = connect_stub(&script);
    {
        let mut guard = crate::core::sync::lock(&ext.conn);
        let conn = guard.as_mut().unwrap();
        let mut child = crate::core::sync::lock(&conn.child);
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(!ext.is_alive());
    let before = line_count(&starts);
    let started = Instant::now();
    let error = ext.emit("agent_start", &json!({})).unwrap_err();
    assert!(error.contains("not running"), "{error}");
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(line_count(&starts), before, "emit must not respawn");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
type Gate = Arc<(Mutex<bool>, std::sync::Condvar)>;

#[cfg(unix)]
struct GateBackend {
    started: Gate,
    release: Gate,
    usage: crate::core::http::Usage,
}

#[cfg(unix)]
impl crate::providers::ProviderBackend for GateBackend {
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
        _input: &crate::providers::PromptInput,
        _stream: bool,
        _extra: &[(String, String)],
        on_event: &mut dyn FnMut(crate::core::http::Event),
    ) -> Result<(), String> {
        let (started_lock, started_cv) = &*self.started;
        {
            let mut started = crate::core::sync::lock(started_lock);
            *started = true;
            started_cv.notify_all();
        }
        let (release_lock, release_cv) = &*self.release;
        let mut released = crate::core::sync::lock(release_lock);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !*released {
            if crate::core::http::interrupted() {
                return Err("interrupted".into());
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            let (guard, timeout) = release_cv.wait_timeout(released, wait).unwrap();
            released = guard;
            if timeout.timed_out() && Instant::now() >= deadline {
                return Err("test gate timed out".into());
            }
        }
        on_event(crate::core::http::Event::Delta("gated".into()));
        on_event(crate::core::http::Event::Usage(self.usage));
        on_event(crate::core::http::Event::Done {
            usage: Some(self.usage),
            stop: crate::core::http::StopReason::Stop,
        });
        Ok(())
    }
}

#[cfg(unix)]
fn gated_backend() -> (Arc<GateBackend>, Gate, Gate) {
    let started = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    (
        Arc::new(GateBackend {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            usage: crate::core::http::Usage {
                input: 7,
                output: 3,
                cached: 2,
                cached_write: 0,
            },
        }),
        started,
        release,
    )
}

#[cfg(unix)]
fn release_gate(gate: &(Mutex<bool>, std::sync::Condvar)) {
    *crate::core::sync::lock(&gate.0) = true;
    gate.1.notify_all();
}

/// A slow `model_request` runs off the reader thread: the resident can still
/// answer an unrelated `call_tool` while the model worker waits.
#[cfg(unix)]
#[test]
fn model_request_worker_keeps_the_reader_responsive() {
    let dir = crate::core::testutil::scratch_dir("ext-model-responsive");
    let raw = dir.join("reply");
    let script = write_stub_extension(
        "responsive",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"tools":[{{"name":"ping","parameters":{{}}}}]}}}}\n' "$id"
      printf '{{"id":"m1","type":"model_request","v":1,"params":{{"prompt":"slow"}}}}\n'
      ;;
    *call_tool*) printf '{{"id":%s,"result":"pong"}}\n' "$id" ;;
    *'"id":"m1"'*) printf '%s\n' "$line" > "{}" ;;
  esac
done
"#,
            raw.display()
        ),
    );
    let (backend, started, release) = gated_backend();
    let mut model = crate::providers::testutil::model("stub");
    model.backend = Some(backend);
    let cell = empty_model_cell();
    crate::core::sync::lock(&cell).model = Some(model);
    let ext = connect_stub_manifest(
        &script,
        test_host_context(),
        &cell,
        Some(ExtManifest {
            model: true,
            ..Default::default()
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !*crate::core::sync::lock(&started.0) {
        assert!(Instant::now() < deadline, "model worker never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    let began = Instant::now();
    let reply = ext
        .call_tool(
            "ping",
            &json!({}),
            None,
            Some(Duration::from_secs(1)),
            &mut |_| {},
        )
        .expect("the reader must answer while the model worker runs");
    assert_eq!(reply.text, "pong");
    assert!(
        began.elapsed() < Duration::from_millis(500),
        "call_tool waited on the model worker: {:?}",
        began.elapsed()
    );
    release_gate(&release);
    let deadline = Instant::now() + Duration::from_secs(2);
    let text = loop {
        if let Ok(text) = std::fs::read_to_string(&raw)
            && !text.is_empty()
        {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "model_request reply never arrived"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let reply: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(reply["result"]["text"], "gated", "{reply}");
    assert_eq!(reply["result"]["usage"]["input"], 7, "{reply}");
    assert_eq!(crate::core::sync::lock(&cell).usage.input, 7);
    drop(ext);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A timed-out round over real HTTP is closed at the socket: the mock
/// server sees the client disconnect without waiting for a network timeout,
/// and the worker slot is released.
#[test]
fn model_request_timeout_closes_the_rounds_sockets() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        crate::core::testutil::read_request(&mut conn);
        // one delta, then a stream that never finishes
        let _ = conn.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
              data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"}}]}\n\n",
        );
        let _ = conn.flush();
        let mut byte = [0u8; 1];
        loop {
            match conn.read(&mut byte) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = closed_tx.send(());
    });
    let mut model = crate::providers::testutil::model("openai-compat");
    model.base_url = format!("http://{addr}/v1");
    let cell = empty_model_cell();
    crate::core::sync::lock(&cell).model = Some(model);
    let writer = proto::Outbound::new();
    let cancels = ModelCancels::default();
    super::handle_model_request_with_timeout(
        &cell,
        true,
        &json!("m1"),
        &json!({"prompt": "slow"}),
        &writer,
        &cancels,
        // generous for a loaded runner: the round must have reached the
        // mock and be inside its body before the deadline trips
        Duration::from_secs(1),
    );
    let line = writer.pop().expect("the timeout reply is written");
    let reply: Value = serde_json::from_str(line.trim()).unwrap();
    assert!(
        reply["error"].as_str().unwrap().contains("timed out"),
        "{reply}"
    );
    closed_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the round's sockets must close once it is cancelled");
    let deadline = Instant::now() + Duration::from_secs(2);
    while crate::core::sync::lock(&cell).active_requests > 0 {
        assert!(
            Instant::now() < deadline,
            "the cancelled worker must release its slot"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A model_request deadline replies loudly and trips its scoped cancellation
/// token, releasing the worker/capacity promptly without touching the global
/// flag or recording usage for the cancelled round.
#[cfg(unix)]
#[test]
fn model_request_timeout_cancels_the_worker_and_releases_capacity() {
    let (backend, _started, release) = gated_backend();
    let mut model = crate::providers::testutil::model("stub");
    model.backend = Some(backend);
    let cell = empty_model_cell();
    crate::core::sync::lock(&cell).model = Some(model);
    let writer = proto::Outbound::new();
    let cancels = ModelCancels::default();
    super::handle_model_request_with_timeout(
        &cell,
        true,
        &json!("m1"),
        &json!({"prompt": "slow"}),
        &writer,
        &cancels,
        Duration::from_millis(40),
    );
    let line = writer.pop().expect("the timeout reply is written");
    assert!(line.ends_with('\n'));
    let reply: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(reply["id"], "m1", "{reply}");
    assert!(
        reply["error"].as_str().unwrap().contains("timed out"),
        "{reply}"
    );
    // the scoped cancellation token releases the worker/capacity promptly,
    // without waiting for the underlying stream or flipping the global flag
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if crate::core::sync::lock(&cell).active_requests == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the cancelled worker must release its slot promptly"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        crate::core::sync::lock(&cell).usage.input == 0,
        "the cancelled round produced no usage"
    );
    release_gate(&release);
}

/// Concurrent model_request workers are capped; the overflow answers loudly
/// instead of spawning an unbounded number of provider streams.
#[cfg(unix)]
#[test]
fn model_request_worker_pool_is_bounded() {
    let mut gates = Vec::new();
    let cell = empty_model_cell();
    let cancels = ModelCancels::default();
    let writers: Vec<proto::Outbound> = (0..=MAX_MODEL_REQUEST_WORKERS)
        .map(|i| {
            let (backend, started, release) = gated_backend();
            let mut model = crate::providers::testutil::model("stub");
            model.backend = Some(backend);
            crate::core::sync::lock(&cell).model = Some(model);
            gates.push((started, release));
            let writer = proto::Outbound::new();
            super::handle_model_request_with_timeout(
                &cell,
                true,
                &json!(format!("m{i}")),
                &json!({"prompt": "wait"}),
                &writer,
                &cancels,
                Duration::from_secs(2),
            );
            writer
        })
        .collect();
    for (started, _) in &gates[..MAX_MODEL_REQUEST_WORKERS] {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !*crate::core::sync::lock(&started.0) {
            assert!(Instant::now() < deadline, "worker never started");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let over = writers[MAX_MODEL_REQUEST_WORKERS]
        .pop()
        .expect("the over-cap reply is immediate");
    let over: Value = serde_json::from_str(over.trim()).unwrap();
    assert!(
        over["error"]
            .as_str()
            .unwrap()
            .contains("too many concurrent"),
        "{over}"
    );
    for (_, release) in &gates[..MAX_MODEL_REQUEST_WORKERS] {
        release_gate(release);
    }
    for writer in &writers[..MAX_MODEL_REQUEST_WORKERS] {
        let line = writer.pop().expect("the started workers reply");
        let reply: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(reply["result"]["text"], "gated", "{reply}");
    }
}

/// A fatal writer close clears queued frames and rejects new pushes; a full
/// control queue fails the model reply loudly instead of dropping it.
#[test]
fn outbound_failure_is_loud_clears_the_queue_and_reports_reply_loss() {
    let outbound = proto::Outbound::new();
    outbound.push("{\"queued\":true}\n".to_string()).unwrap();
    outbound.fail("writer broke".to_string());
    assert_eq!(outbound.fatal().as_deref(), Some("writer broke"));
    assert!(
        outbound.pop().is_none(),
        "fatal close clears queued frames and releases the writer"
    );
    let error = outbound.push("{\"next\":true}\n".to_string()).unwrap_err();
    assert!(error.contains("writer broke"), "{error}");

    let saturated = proto::Outbound::new();
    for _ in 0..proto::MAX_OUTBOUND_FRAMES {
        saturated
            .push_control("{\"type\":\"interrupt\"}\n".to_string())
            .unwrap();
    }
    let cell = empty_model_cell();
    let cancels = ModelCancels::default();
    handle_model_request(
        &cell,
        false,
        &json!("m"),
        &json!({"prompt": "hi"}),
        &saturated,
        &cancels,
    );
    let fatal = saturated.fatal().expect("the lost reply must be fatal");
    assert!(
        fatal.contains("model_request reply could not be delivered"),
        "{fatal}"
    );
    assert!(
        saturated.pop().is_none(),
        "the failed reply cleared the queue"
    );
}

/// An oversized stderr line is reported once and skipped to the next
/// newline; following diagnostics still arrive intact.
#[cfg(unix)]
#[test]
fn oversized_stderr_line_is_skipped_and_the_next_diagnostic_kept() {
    let dir = crate::core::testutil::scratch_dir("ext-stderr-oversized");
    let script = write_stub_extension(
        "noisy",
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"tools":[{"name":"ping","parameters":{}}]}}\n' "$id" ;;
    *call_tool*)
      head -c 1048577 /dev/zero | tr '\0' x >&2
      printf '\nstill here\n' >&2
      sleep 0.3
      printf '{"id":%s,"result":"done"}\n' "$id"
      ;;
  esac
done
"#,
    );
    let ext = connect_stub(&script);
    let mut log: Vec<String> = Vec::new();
    let reply = ext
        .call_tool("ping", &json!({}), None, None, &mut |progress| {
            if let super::super::tools::ToolProgress::Line(line) = progress {
                log.push(line);
            }
        })
        .expect("the oversized diagnostic must not break the call");
    assert_eq!(reply.text, "done");
    assert!(
        log.iter().any(|line| line.contains("still here")),
        "the next diagnostic must survive an oversized line: {log:?}"
    );
    assert!(
        log.iter().any(|line| line == super::proto::OVERSIZED_FRAME),
        "the oversized line is named once: {log:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A model round that produces more text than the outbound frame budget fails
/// loudly before the collector or reply frame grows past the cap.
#[cfg(unix)]
#[test]
fn model_request_text_collector_respects_the_outbound_frame_cap() {
    struct HugeBackend;
    impl crate::providers::ProviderBackend for HugeBackend {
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
            _input: &crate::providers::PromptInput,
            _stream: bool,
            _extra: &[(String, String)],
            on_event: &mut dyn FnMut(crate::core::http::Event),
        ) -> Result<(), String> {
            on_event(crate::core::http::Event::Delta(
                "x".repeat(MAX_MODEL_REQUEST_TEXT_BYTES + 1),
            ));
            Ok(())
        }
    }
    let mut model = crate::providers::testutil::model("stub");
    model.backend = Some(Arc::new(HugeBackend));
    let cell = empty_model_cell();
    crate::core::sync::lock(&cell).model = Some(model);
    let writer = proto::Outbound::new();
    let cancels = ModelCancels::default();
    super::handle_model_request_with_timeout(
        &cell,
        true,
        &json!("m"),
        &json!({"prompt": "huge"}),
        &writer,
        &cancels,
        Duration::from_secs(2),
    );
    let line = writer.pop().expect("the cap error reply is written");
    let reply: Value = serde_json::from_str(line.trim()).unwrap();
    assert!(
        reply["error"].as_str().unwrap().contains("byte text cap"),
        "{reply}"
    );
}
