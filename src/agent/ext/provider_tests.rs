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
            "kind": "x", "wire": "responses", "auth": "oauth",
            "options": {"strict_null_tools": true, "force_stream": "true"}
        }]}),
        &declared,
    )
    .unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].kind, "x");
    assert_eq!(parsed[0].wire, ProviderWire::Responses);
    assert_eq!(parsed[0].auth, ProviderAuth::OAuth);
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
      printf '{"id":%s,"result":{"providers":[{"kind":"fake","wire":"native","auth":"api_key"}]}}\n' "$id"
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
fn provider_host_parses_models_login_and_logout_actions() {
    let dir = crate::core::testutil::scratch_dir("ext-provider-actions");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"providers":[{"kind":"fake","wire":"responses","auth":"oauth","options":{"strict_null_tools":"true"}}]}}\n' "$id"
      ;;
    *'"action":"models"'*)
      printf '{"id":%s,"result":{"url":"http://127.0.0.1:9/models","models":[{"id":"m1","context_window":111},{"id":"m2"}]}}\n' "$id"
      ;;
    *'"action":"model_info"'*)
      printf '{"id":%s,"result":{"context_window":5000}}\n' "$id"
      ;;
    *'"action":"presets"'*)
      printf '{"id":%s,"result":{"presets":[{"id":"fake","kind":"fake","base_url":"http://localhost","env":"FAKE_KEY"}]}}\n' "$id"
      ;;
    *'"action":"login_start"'*)
      printf '{"id":%s,"result":{"login_id":"L1","url":"http://auth/start","redirect_uri":"http://127.0.0.1:1455/auth/callback","auth_file":"/tmp/auth.json"}}\n' "$id"
      ;;
    *'"action":"login_poll"'*|*'"action":"login_callback"'*)
      printf '{"id":%s,"result":{"status":"done"}}\n' "$id"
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
    let meta = host.provider_meta("fake").unwrap().unwrap();
    assert_eq!(meta.auth, ProviderAuth::OAuth);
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
    let presets = host.provider_presets().unwrap();
    assert_eq!(presets.len(), 1);
    assert_eq!(presets[0].id, "fake");
    assert_eq!(presets[0].env, "FAKE_KEY");
    let mut model = ResolvedModel {
        provider_name: "acct".into(),
        kind: "fake".into(),
        base_url: "http://localhost".into(),
        api_key: Some("key".into()),
        model_id: "m1".into(),
        backend: None,
        context_window: None,
        options: vec![],
    };
    host.attach_model_provider(&mut model).unwrap();
    assert_eq!(model.context_window, Some(5000));
    assert!(
        model
            .options
            .contains(&("strict_null_tools".to_string(), "true".to_string()))
    );
    let login = host
        .provider_login_start("acct", &provider, None)
        .unwrap()
        .unwrap();
    assert_eq!(login.url(), "http://auth/start");
    assert_eq!(
        login.redirect_uri(),
        Some("http://127.0.0.1:1455/auth/callback")
    );
    assert_eq!(login.auth_file(), Some("/tmp/auth.json"));
    assert!(login.poll().unwrap());
    assert!(
        login
            .callback("http://127.0.0.1:1455/auth/callback?code=x")
            .unwrap()
    );
    login.cancel();
    assert!(host.provider_logout("acct", &provider).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}
