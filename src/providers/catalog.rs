//! Data-driven vendor profiles. The data lives in `catalog.json` beside this
//! file: retired URL rewrites; model-list URL overrides; generic default
//! options/headers per host/kind/model pattern; and image-capability
//! heuristics. Core only parses and matches the data — no vendor-specific
//! branches live in Rust here.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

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
    base_url_rewrites: Vec<Rewrite>,
    models_url_overrides: Vec<ModelsUrlOverride>,
    profiles: Vec<Profile>,
    image_heuristics: ImageHeuristics,
}

struct Catalog {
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
    Catalog {
        base_url_rewrites: raw.base_url_rewrites,
        models_url_overrides: raw.models_url_overrides,
        profiles: raw.profiles,
        image_heuristics: raw.image_heuristics,
    }
});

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

/// Console protocol URLs share one plan model list; other providers use the
/// protocol's ordinary `/models` or Anthropic `/v1/models` path.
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

/// Fetch a provider's model list (OpenAI-compatible `/models` endpoint).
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

/// Extract effort capabilities from official model-list metadata.
pub(super) fn model_thinking_levels(page: &Value, id: &str, source: &str) -> Option<Vec<String>> {
    let model = page["data"]
        .as_array()?
        .iter()
        .find(|model| model["id"] == id)?;
    let levels = match source {
        "deepseek" => &model["effort"]["supported_levels"],
        "openrouter" => {
            if model["reasoning"].is_null() {
                return Some(Vec::new());
            }
            let Some(levels) = model["reasoning"].get("supported_efforts") else {
                return Some(Vec::new());
            };
            if levels.is_null() {
                return Some(
                    ["minimal", "low", "medium", "high", "xhigh", "max"]
                        .into_iter()
                        .chain((model["reasoning"]["mandatory"] != true).then_some("none"))
                        .map(str::to_string)
                        .collect(),
                );
            }
            levels
        }
        "opencode" => &model["capabilities"]["reasoning"]["effort"],
        "vercel" => &model["reasoning_options"]
            .as_array()?
            .iter()
            .find(|option| option["type"] == "effort")?["values"],
        _ => return None,
    };
    let mut supported: Vec<String> = levels
        .as_array()?
        .iter()
        .map(|level| level.as_str().map(str::to_string))
        .collect::<Option<_>>()?;
    if source == "deepseek" && !supported.iter().any(|level| level == "none") {
        supported.insert(0, "none".into());
    }
    if source == "openrouter" && model["reasoning"]["mandatory"] == true {
        supported.retain(|level| level != "none");
    }
    Some(supported)
}

pub(super) fn fetch_model_page(url: &str, headers: &[(String, String)]) -> Result<Value, String> {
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
    fetch_model_list(&url, &headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_catalog_reports_distinct_effort_levels() {
        let page = serde_json::json!({"data": [
            {"id": "deepseek-flash", "effort": {"supported_levels": ["low", "high", "max"]}},
            {"id": "google/gemini", "reasoning": {"supported_efforts": ["low", "high"], "mandatory": true}},
            {"id": "claude", "capabilities": {"reasoning": {"effort": ["low", "medium", "high", "xhigh", "max"]}}}
        ]});
        assert_eq!(
            model_thinking_levels(&page, "deepseek-flash", "deepseek").unwrap(),
            ["none", "low", "high", "max"]
        );
        assert_eq!(
            model_thinking_levels(&page, "google/gemini", "openrouter").unwrap(),
            ["low", "high"]
        );
        assert_eq!(
            model_thinking_levels(&page, "claude", "opencode").unwrap(),
            ["low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn console_protocol_urls_share_the_plan_model_list() {
        for (kind, base_url, expected) in [
            (
                "openai-compat",
                "https://opencode.ai/inference/go/openai/v1",
                "https://opencode.ai/inference/go/v1/models",
            ),
            (
                "anthropic",
                "https://opencode.ai/inference/go/anthropic",
                "https://opencode.ai/inference/go/v1/models",
            ),
            (
                "openai-compat",
                "https://opencode.ai/inference/openai/v1",
                "https://opencode.ai/inference/v1/models",
            ),
            (
                "anthropic",
                "https://opencode.ai/inference/anthropic",
                "https://opencode.ai/inference/v1/models",
            ),
        ] {
            assert_eq!(models_url(kind, base_url), expected, "{base_url}");
        }
    }

    #[test]
    fn retired_urls_resolve_to_current_endpoints_without_touching_custom_urls() {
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

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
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
