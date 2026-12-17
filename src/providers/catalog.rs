//! Provider preset catalog and data-driven vendor profiles. The data lives in
//! `catalog.json` beside this file: preset ids, endpoints and env vars; retired
//! URL rewrites; model-list URL overrides; generic default options/headers per
//! host/kind/model pattern; and image-capability heuristics. Core only parses
//! and matches the data — no vendor-specific branches live in Rust here.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

/// One catalogued provider.
pub struct Entry {
    pub id: &'static str,
    /// our adapter kind: openai-compat | anthropic | responses | gemini | codex
    pub kind: &'static str,
    /// the endpoint the request paths hang off, any version segment
    /// included: the adapters glue `/chat/completions` or `/v1/messages`
    /// onto it verbatim, they never insert a version themselves
    pub base_url: &'static str,
    /// the conventional env var for the API key
    pub env: &'static str,
}

#[derive(Deserialize)]
struct RawEntry {
    id: String,
    kind: String,
    base_url: String,
    env: String,
}

#[derive(Deserialize)]
struct Rewrite {
    kinds: Vec<String>,
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct ModelsUrlOverride {
    base_urls: Vec<String>,
    url: String,
}

#[derive(Deserialize)]
struct Profile {
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    model_prefix: Option<String>,
    #[serde(default)]
    exclude_models: Vec<String>,
    #[serde(default)]
    options: BTreeMap<String, Value>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ImageHeuristics {
    vision: Vec<String>,
    text_only: Vec<String>,
}

#[derive(Deserialize)]
struct RawCatalog {
    presets: Vec<RawEntry>,
    base_url_rewrites: Vec<Rewrite>,
    models_url_overrides: Vec<ModelsUrlOverride>,
    profiles: Vec<Profile>,
    image_heuristics: ImageHeuristics,
}

struct Catalog {
    presets: Vec<Entry>,
    base_url_rewrites: Vec<Rewrite>,
    models_url_overrides: Vec<ModelsUrlOverride>,
    profiles: Vec<Profile>,
    image_heuristics: ImageHeuristics,
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

impl Catalog {
    fn profile_matches(
        &self,
        profile: &Profile,
        kind: &str,
        base_url: &str,
        model_id: &str,
    ) -> bool {
        if !profile.kinds.is_empty() && !profile.kinds.iter().any(|k| k == kind) {
            return false;
        }
        if !profile.hosts.is_empty()
            && !profile
                .hosts
                .iter()
                .any(|host| super::is_host(base_url, host))
        {
            return false;
        }
        if let Some(prefix) = &profile.model_prefix
            && !model_id.to_ascii_lowercase().starts_with(prefix)
        {
            return false;
        }
        !profile
            .exclude_models
            .iter()
            .any(|excluded| excluded == model_id)
    }

    fn profile_options(&self, kind: &str, base_url: &str, model_id: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for profile in &self.profiles {
            if !self.profile_matches(profile, kind, base_url, model_id) {
                continue;
            }
            for (key, value) in &profile.options {
                out.push((key.clone(), value_text(value)));
            }
            for (name, value) in &profile.headers {
                out.push((format!("header:{name}"), value.clone()));
            }
        }
        out
    }
}

static DATA: LazyLock<Catalog> = LazyLock::new(|| {
    let raw: RawCatalog = serde_json::from_str(include_str!("catalog.json"))
        .expect("provider catalog data is valid JSON");
    let presets = raw
        .presets
        .into_iter()
        .map(|entry| Entry {
            id: Box::leak(entry.id.into_boxed_str()),
            kind: Box::leak(entry.kind.into_boxed_str()),
            base_url: Box::leak(entry.base_url.into_boxed_str()),
            env: Box::leak(entry.env.into_boxed_str()),
        })
        .collect();
    Catalog {
        presets,
        base_url_rewrites: raw.base_url_rewrites,
        models_url_overrides: raw.models_url_overrides,
        profiles: raw.profiles,
        image_heuristics: raw.image_heuristics,
    }
});

/// Every catalogued provider preset.
pub fn all() -> &'static [Entry] {
    &DATA.presets
}

/// Generic default options/headers for a `(kind, base_url, model_id)` from the
/// data profiles: later matching profiles override earlier entries. Header
/// entries carry the internal `header:<name>` option key.
pub fn profile_options(kind: &str, base_url: &str, model_id: &str) -> Vec<(String, String)> {
    DATA.profile_options(kind, base_url, model_id)
}

/// Last matching profile value for one option key.
pub fn profile_option(kind: &str, base_url: &str, model_id: &str, key: &str) -> Option<String> {
    let mut found = None;
    for profile in &DATA.profiles {
        if DATA.profile_matches(profile, kind, base_url, model_id)
            && let Some(value) = profile.options.get(key)
        {
            found = Some(value_text(value));
        }
    }
    found
}

/// Data-driven image-capability heuristic (an explicit `images` option still
/// wins in the provider helper).
pub fn heuristic_supports_image(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    if DATA
        .image_heuristics
        .vision
        .iter()
        .any(|marker| id.contains(marker))
    {
        return true;
    }
    !DATA
        .image_heuristics
        .text_only
        .iter()
        .any(|marker| id.contains(marker))
}

/// Known retired preset URLs, resolved without rewriting user configuration.
/// Match exact vendor paths only: custom gateways and proxies stay literal.
pub(super) fn current_base_url<'a>(kind: &str, base_url: &'a str) -> &'a str {
    let trimmed = base_url.trim_end_matches('/');
    for rewrite in &DATA.base_url_rewrites {
        if rewrite.from == trimmed && rewrite.kinds.iter().any(|k| k == kind) {
            return rewrite.to.as_str();
        }
    }
    base_url
}

/// Console protocol presets share one plan model list; other providers use
/// the protocol's ordinary `/models` or Anthropic `/v1/models` path.
pub fn models_url(kind: &str, base_url: &str) -> String {
    let base_url = current_base_url(kind, base_url).trim_end_matches('/');
    for entry in &DATA.models_url_overrides {
        if entry.base_urls.iter().any(|url| url == base_url) {
            return entry.url.clone();
        }
    }
    if kind == "anthropic" {
        format!("{base_url}/v1/models")
    } else {
        format!("{base_url}/models")
    }
}

/// The models endpoint plus its auth and profile headers (an empty key sends
/// no credentials — local runtimes accept that).
pub fn fetch_models_url(
    kind: &str,
    base_url: &str,
    api_key: &str,
) -> (String, Vec<(String, String)>) {
    let url = models_url(kind, base_url);
    let mut headers = if api_key.is_empty() {
        Vec::new()
    } else {
        super::auth_headers(kind, api_key)
    };
    headers.extend(crate::core::http::identity_headers());
    headers.extend(super::profile_headers(kind, base_url, ""));
    (url, headers)
}

/// Fetch a provider's model list (OpenAI-compatible `/models` endpoint); the
/// wizard offers what the endpoint actually serves.
pub(crate) fn fetch_model_list(
    url: &str,
    headers: &[(String, String)],
) -> Result<Vec<String>, String> {
    let value = fetch_model_page(url, headers)?;
    let array = value["data"]
        .as_array()
        .or_else(|| value["models"].as_array())
        .ok_or("no model list in response")?;
    Ok(array
        .iter()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect())
}

fn fetch_model_page(url: &str, headers: &[(String, String)]) -> Result<Value, String> {
    let agent = crate::core::http::short_agent();
    let mut request = agent.get(url);
    for (k, v) in headers {
        request = request.header(k, v);
    }
    let resp = request.call().map_err(|e| e.to_string())?;
    if resp.status().as_u16() >= 400 {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut resp.into_body().into_reader(), &mut buf)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&buf).map_err(|e| e.to_string())
}

/// Fetch the model list; the reason a provider served none is returned, not
/// swallowed — a rejected key and a provider that publishes no list look
/// identical once the error is gone, and "no models available" hides which
/// one it was.
pub fn fetch_models(kind: &str, base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let (url, headers) = fetch_models_url(kind, base_url, api_key);
    if kind != "gemini" {
        return fetch_model_list(&url, &headers);
    }
    let mut page = url.clone();
    let mut tokens = std::collections::BTreeSet::new();
    let mut ids = Vec::new();
    loop {
        let value = fetch_model_page(&page, &headers)?;
        let models = value["models"]
            .as_array()
            .ok_or("no Gemini model list in response")?;
        for model in models {
            if !model["supportedGenerationMethods"]
                .as_array()
                .is_some_and(|methods| methods.iter().any(|m| m == "generateContent"))
            {
                continue;
            }
            let name = model["name"].as_str().ok_or("Gemini model has no name")?;
            let id = name.strip_prefix("models/").unwrap_or(name).to_string();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let Some(token) = value["nextPageToken"].as_str().filter(|t| !t.is_empty()) else {
            break;
        };
        if !tokens.insert(token.to_string()) {
            return Err("Gemini repeated a model-list page token".into());
        }
        let encoded: String = token
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        page = format!("{url}?pageToken={encoded}");
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_protocol_presets_share_the_plan_model_list() {
        for entry in all().iter().filter(|e| e.id.starts_with("opencode")) {
            let expected = if entry.id.starts_with("opencode-go") {
                "https://opencode.ai/inference/go/v1/models"
            } else {
                "https://opencode.ai/inference/v1/models"
            };
            assert_eq!(
                models_url(entry.kind, entry.base_url),
                expected,
                "{}",
                entry.id
            );
        }
    }

    #[test]
    fn retired_presets_resolve_to_current_endpoints_without_touching_custom_urls() {
        for (kind, old, current) in [
            (
                "openai-compat",
                "https://opencode.ai/zen/go/v1/",
                "https://opencode.ai/inference/go/openai/v1",
            ),
            (
                "responses",
                "https://opencode.ai/zen/v1",
                "https://opencode.ai/inference/openai/v1",
            ),
            (
                "anthropic",
                "https://opencode.ai/zen/go",
                "https://opencode.ai/inference/go/anthropic",
            ),
            (
                "anthropic",
                "https://opencode.ai/zen",
                "https://opencode.ai/inference/anthropic",
            ),
            (
                "anthropic",
                "https://api.minimaxi.com/anthropic",
                "https://api.minimax.cn/anthropic",
            ),
        ] {
            let provider = crate::core::config::Provider {
                kind: kind.into(),
                base_url: old.into(),
                api_key: None,
                models: vec![],
                ..Default::default()
            };
            let resolved =
                super::super::ResolvedModel::from_config("account-2", &provider, "model", None);
            assert_eq!(resolved.base_url, current);
            assert_eq!(resolved.model_id, "model");
            assert_eq!(provider.base_url, old);
        }
        for url in [
            "https://proxy.example/zen/go/v1",
            "https://opencode.ai/zen/go/v1/custom",
            "https://opencode.ai.example/zen/go/v1",
            "http://localhost:8080/v1/",
        ] {
            assert_eq!(current_base_url("openai-compat", url), url);
        }
    }

    #[test]
    fn native_gemini_models_follow_pages_and_exclude_embedding_models() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for (path, body) in [
                (
                    "/v1beta/models",
                    serde_json::json!({"models":[{"name":"models/gemini-a", "supportedGenerationMethods":["generateContent"]}, {"name":"models/embed", "supportedGenerationMethods":["embedContent"]}], "nextPageToken":"a+/="}),
                ),
                (
                    "/v1beta/models?pageToken=a%2B%2F%3D",
                    serde_json::json!({"models":[{"name":"models/gemini-b", "supportedGenerationMethods":["generateContent"]}]}),
                ),
            ] {
                let (mut connection, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut connection);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET {path} HTTP/1.1")), "{line}");
                let mut headers = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line.to_lowercase());
                }
                assert!(headers.contains("x-goog-api-key: local-key"));
                assert!(!headers.contains("authorization:"));
                let body = body.to_string();
                write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let models =
            fetch_models("gemini", &format!("http://{address}/v1beta"), "local-key").unwrap();
        server.join().unwrap();
        assert_eq!(models, vec!["gemini-a", "gemini-b"]);
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn every_catalogued_base_url_is_requestable() {
        // a URL with a space reaches ureq as "http: invalid uri character",
        // which the wizard only reports as a failed model fetch — every row
        // must be a URL the /models request can actually be built from
        for entry in all() {
            assert!(
                entry.base_url.starts_with("http://") || entry.base_url.starts_with("https://"),
                "{}: not an http(s) url: {}",
                entry.id,
                entry.base_url
            );
            assert!(
                !entry.base_url.contains(char::is_whitespace),
                "{}: base url contains whitespace: {}",
                entry.id,
                entry.base_url
            );
            let url = models_url(entry.kind, entry.base_url);
            assert!(
                !url.contains(char::is_whitespace),
                "{}: models url contains whitespace: {}",
                entry.id,
                url
            );
        }
    }

    #[test]
    fn the_zai_family_points_at_the_coding_endpoints() {
        let url_of = |id: &str| {
            all()
                .iter()
                .find(|e| e.id == id)
                .unwrap_or_else(|| panic!("missing catalog entry {id}"))
                .base_url
        };
        assert_eq!(url_of("zai"), "https://api.z.ai/api/coding/paas/v4");
        assert_eq!(
            url_of("zai-coding-cn"),
            "https://open.bigmodel.cn/api/coding/paas/v4"
        );
        assert_eq!(url_of("zhipu"), "https://open.bigmodel.cn/api/paas/v4");
    }

    #[test]
    fn a_row_whose_endpoint_is_versioned_carries_the_version() {
        // the adapters glue "/models" and "/chat/completions" onto base_url,
        // so a row whose endpoint lives under a version segment must carry
        // it: without it the wizard's probe answers 404, which is how
        // mistral, fireworks, kimi-coding and vercel-ai-gateway shipped
        let models = |id: &str| {
            let entry = all()
                .iter()
                .find(|e| e.id == id)
                .unwrap_or_else(|| panic!("missing catalog entry {id}"));
            models_url(entry.kind, entry.base_url)
        };
        for (id, expected) in [
            ("ant-ling", "https://api.ant-ling.com/v1/models"),
            ("mistral", "https://api.mistral.ai/v1/models"),
            ("fireworks", "https://api.fireworks.ai/inference/v1/models"),
            ("kimi-coding", "https://api.kimi.com/coding/v1/models"),
            (
                "vercel-ai-gateway",
                "https://ai-gateway.vercel.sh/v1/models",
            ),
            ("meta", "https://api.meta.ai/v1/models"),
            ("siliconflow-com", "https://api.siliconflow.com/v1/models"),
            ("opencode", "https://opencode.ai/inference/v1/models"),
            (
                "opencode-anthropic",
                "https://opencode.ai/inference/v1/models",
            ),
        ] {
            assert_eq!(models(id), expected, "{id}");
        }
    }

    #[test]
    fn an_anthropic_row_does_not_repeat_the_version_segment() {
        // models_url appends /v1/models for the anthropic kind, and the
        // messages adapter appends /v1/messages the same way, so a row that
        // already ends in /v1 would be requested at .../v1/v1/...
        for entry in all().iter().filter(|e| e.kind == "anthropic") {
            assert!(
                !entry.base_url.trim_end_matches('/').ends_with("/v1"),
                "{}: anthropic base url already carries the version: {}",
                entry.id,
                entry.base_url
            );
        }
    }

    #[test]
    fn the_models_request_carries_the_gateway_identity_headers() {
        // opencode.ai refuses /models with 403 unless the session header is
        // there — a bare "Bearer + user-agent" request cannot list them
        let (url, headers) =
            fetch_models_url("openai-compat", "https://opencode.ai/zen/go/v1", "sk-test");
        assert_eq!(url, "https://opencode.ai/inference/go/v1/models");
        assert!(header(&headers, "x-opencode-session").is_some());
        assert!(header(&headers, "user-agent").is_some());
        assert_eq!(header(&headers, "authorization"), Some("Bearer sk-test"));

        // ...and ordinary hosts get no session header
        let (url, headers) =
            fetch_models_url("openai-compat", "https://api.deepseek.com", "sk-test");
        assert_eq!(url, "https://api.deepseek.com/models");
        assert!(header(&headers, "x-opencode-session").is_none());
        assert_eq!(header(&headers, "authorization"), Some("Bearer sk-test"));

        // anthropic hangs its list off /v1 and keeps its version header
        let (url, headers) = fetch_models_url("anthropic", "https://api.anthropic.com", "k");
        assert_eq!(url, "https://api.anthropic.com/v1/models");
        assert_eq!(header(&headers, "anthropic-version"), Some("2023-06-01"));

        // no key at all (ollama): no credentials, still identified
        let (_, headers) = fetch_models_url("openai-compat", "http://localhost:11434/v1", "");
        assert!(header(&headers, "authorization").is_none());
        assert!(header(&headers, "user-agent").is_some());
    }
}
