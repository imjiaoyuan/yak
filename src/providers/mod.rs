//! Unified provider adapter layer.

pub mod anthropic;
pub mod catalog;
pub mod message;
pub mod openai_compat;
pub mod responses;
mod schema;

pub use message::{
    Msg, ORPHAN_RESULT, ToolCall, ToolCallAccumulator, ToolDef, ToolError, call_answered,
    last_result_index,
};

// the attachment type lives with its loader in core; re-exported here so
// the adapters' `Attachment` vocabulary keeps working
pub use crate::core::attachments::Attachment;

use serde_json::{Value, json};

use crate::core::config::Provider;
use crate::core::http::{self, Event, HttpRequest, StopReason, Usage};
use crate::core::text::human_bytes;

// the conversation model: unified messages both provider adapters serialize

/// Whether a provider kind is served by a core wire family. Other kinds must
/// be registered by an installed provider plugin.
pub fn is_builtin_provider_kind(kind: &str) -> bool {
    matches!(kind, "openai-compat" | "anthropic" | "responses")
}

/// Auth header pair for a provider kind: `x-api-key` for anthropic,
/// `Authorization: Bearer` for openai-compat.
fn auth_header(kind: &str, key: &str) -> (String, String) {
    if kind == "anthropic" {
        ("x-api-key".to_string(), key.to_string())
    } else {
        ("Authorization".to_string(), format!("Bearer {key}"))
    }
}

/// The full auth header set for a provider kind: anthropic also needs its
/// protocol version header (the /models fetch and the messages API both
/// reject requests without it).
pub fn auth_headers(kind: &str, key: &str) -> Vec<(String, String)> {
    let mut headers = vec![auth_header(kind, key)];
    if kind == "anthropic" {
        headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
    }
    headers
}

/// Expand placeholders in a configured/profile header value. `{{session_id}}`
/// is the one id per process (or `YAK_SESSION_ID`), reused for every request.
pub(crate) fn expand_header_value(value: &str) -> String {
    if value.contains("{{session_id}}") {
        value.replace("{{session_id}}", &session_id())
    } else {
        value.to_string()
    }
}

/// Headers from matching provider profiles (data-driven). `model_id` may be
/// empty for model-discovery requests where only host/kind rules apply.
pub(crate) fn profile_headers(kind: &str, base_url: &str, model_id: &str) -> Vec<(String, String)> {
    catalog::profile_options(kind, base_url, model_id)
        .into_iter()
        .filter_map(|(key, value)| {
            key.strip_prefix("header:")
                .map(|name| (name.to_string(), expand_header_value(&value)))
        })
        .collect()
}

/// Extra headers for one resolved model: profile headers first, then
/// `header:<name>` entries in the model's options (provider-level `headers`
/// and per-model/CLI overrides land there), expanded and sorted by name.
pub fn provider_headers(m: &ResolvedModel) -> Vec<(String, String)> {
    let mut headers = std::collections::BTreeMap::new();
    for (name, value) in profile_headers(m.kind.as_str(), &m.base_url, &m.model_id) {
        headers.insert(name, value);
    }
    for (key, value) in &m.options {
        if let Some(name) = key.strip_prefix("header:") {
            headers.insert(name.to_string(), expand_header_value(value));
        }
    }
    headers.into_iter().collect()
}

/// Headers for provider-plugin model discovery: matching data-profile headers
/// plus the configured provider's `headers`, with env/session placeholders
/// expanded. Plain core discovery keeps its existing `fetch_models_url` path.
pub(crate) fn provider_discovery_headers(
    kind: &str,
    base_url: &str,
    configured: &std::collections::BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut headers = std::collections::BTreeMap::new();
    for (name, value) in profile_headers(kind, base_url, "") {
        headers.insert(name.to_ascii_lowercase(), (name, value));
    }
    for (name, value) in configured {
        let value = expand_header_value(&crate::core::config::expand_env(value));
        headers.insert(name.to_ascii_lowercase(), (name.clone(), value));
    }
    headers.into_values().collect()
}

/// Read a behavior option: last matching client option in `m.options`, else
/// a matching profile default from the data catalog.
fn behavior_option(m: &ResolvedModel, key: &str) -> Option<String> {
    m.options
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .or_else(|| catalog::profile_option(&m.kind, &m.base_url, &m.model_id, key))
}

fn behavior_bool(m: &ResolvedModel, key: &str) -> Option<bool> {
    behavior_option(m, key).map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(crate) fn behavior_flag(m: &ResolvedModel, key: &str) -> bool {
    behavior_bool(m, key).unwrap_or(false)
}

/// Bare host of a URL: scheme, userinfo, path, query and port stripped.
fn host_of(url: &str) -> &str {
    let authority = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = authority.split(['/', '?', '#']).next().unwrap_or(authority);
    let host = host.rsplit('@').next().unwrap_or(host);
    host.split(':').next().unwrap_or(host)
}

/// A URL on `domain` or one of its subdomains, wherever the host sits.
fn is_host(url: &str, domain: &str) -> bool {
    let host = host_of(url).to_ascii_lowercase();
    let domain = domain.to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Only auto-send the cache key where the endpoint documents it (profile or
/// model option `prompt_cache_key`); explicit wire options still pass through.
fn supports_prompt_cache_key(m: &ResolvedModel) -> bool {
    behavior_flag(m, "auto_prompt_cache_key")
}

/// One session id per process, so every turn and retry of a run shares it.
fn session_id() -> String {
    static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SESSION
        .get_or_init(|| match std::env::var("YAK_SESSION_ID") {
            Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
            _ => crate::core::db::ulid(),
        })
        .clone()
}

/// Prompt-cache hit tokens from an openai-compat usage object, in whatever
/// shape the gateway reports: DeepSeek `prompt_cache_hit_tokens`, OpenAI
/// `prompt_tokens_details.cached_tokens`, OpenRouter top-level `cached_tokens`.
pub(crate) fn cache_hit_tokens(usage: &Value) -> u64 {
    usage["prompt_cache_hit_tokens"]
        .as_u64()
        .or(usage["prompt_tokens_details"]["cached_tokens"].as_u64())
        .or(usage["cached_tokens"].as_u64())
        .unwrap_or(0)
}

/// The shared tail of every model resolution: resolve the query against
/// config, refuse a miss loudly, then attach the api key (the caller's
/// policy: the stored key, or a CLI `--key` beating it) and the saved
/// per-model options (by qualified id, falling back to the bare model id),
/// and lift `context_window` out of them.
fn resolve_model_tail(
    cfg: &crate::core::config::Config,
    query: &str,
    key_of: impl FnOnce(&crate::core::config::Provider) -> Option<String>,
) -> Result<ResolvedModel, String> {
    use crate::core::config;
    let (name, provider, model_id) = match cfg.resolve_model(query) {
        Ok(Some(v)) => v,
        Ok(None) => {
            return Err(format!(
                "Invalid model: {query}. Add it to {} or check spelling.",
                config::config_path().display()
            ));
        }
        Err(e) => return Err(e),
    };
    let mut model = ResolvedModel::from_config(&name, provider, &model_id, key_of(provider));
    let qualified = model.qualified_id();
    // defaults: matching catalog data profiles, then provider-level
    // options/headers, then per-model saved options, then caller CLI -o.
    let mut options: Vec<(String, String)> =
        catalog::profile_options(&model.kind, &model.base_url, &model.model_id);
    for (key, value) in &provider.options {
        set_option(
            &mut options,
            key.clone(),
            match value {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                other => other.to_string(),
            },
        );
    }
    for (name, value) in &provider.headers {
        set_option(
            &mut options,
            format!("header:{name}"),
            crate::core::config::expand_env(value),
        );
    }
    if let Some(saved) = cfg
        .model_options
        .get(&qualified)
        .or_else(|| cfg.model_options.get(&model_id))
    {
        for (key, value) in saved {
            set_option(&mut options, key.clone(), value.clone());
        }
    }
    model.options = options;
    model.context_window = ResolvedModel::take_context_window(&mut model.options)?;
    Ok(model)
}

fn set_option(options: &mut Vec<(String, String)>, key: String, value: String) {
    if let Some(existing) = options.iter_mut().find(|(k, _)| *k == key) {
        existing.1 = value;
    } else {
        options.push((key, value));
    }
}

/// The model a command run resolves to — the one shared chain for every
/// agent entry point: `-m` > `YAK_MODEL` > `context` (the conversation's
/// last model, when one is resumed) > the stored default. A dangling
/// default warns and drops out instead of erroring. Saved per-model
/// options ride under CLI `-o` pairs.
pub fn resolve_model_by_id(query: &str) -> Result<ResolvedModel, String> {
    use crate::core::config;
    let cfg = config::load();
    resolve_model_tail(&cfg, query, |p| cfg.api_key(p))
}

/// One directory pin: the model plus an optional thinking override. The
/// thinking field distinguishes a legacy/omitted record (`None`, keep the
/// configured default) from an explicit model default (`Some(None)`) or a
/// selected level (`Some(Some("high"))`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathPin {
    pub model: String,
    pub thinking: Option<Option<String>>,
}

/// The per-path pin: `~/.yak/extensions/model_pin/pins.json`, with absolute
/// paths as keys and either a legacy `"provider/model"` string or
/// `{"model": "provider/model", "thinking": "high"}`. The longest matching
/// prefix of cwd wins (a pin on `~/work/a` covers `~/work/a/sub`); the model
/// itself must still resolve, and one that does not is dropped with a
/// warning — a stale pin must not dead-end every yak started under its path.
/// Written by the `model_pin` example extension, which records the model and
/// effective thinking depth every task runs on; the core only reads this
/// table.
pub(crate) fn path_pinned(cfg: &crate::core::config::Config) -> Option<PathPin> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    path_pinned_at(cfg, &user_pins_path(), &cwd)
}

fn user_pins_path() -> std::path::PathBuf {
    let root = crate::core::config::user_dir();
    let path = root.join("extensions/model_pin/pins.json");
    if !path.exists() && root.join("model-pins.json").exists() {
        eprintln!(
            "Warning: legacy model-pins.json location; migrate it to extensions/model_pin/pins.json with the model_pin extension"
        );
        return root.join("model-pins.json");
    }
    path
}

/// The testable body: an explicit pins file and cwd instead of the
/// process's. Reads a flat `{dir: model-or-object}` table; a malformed file
/// warns and reads as empty rather than dead-ending every start under it.
fn path_pinned_at(
    cfg: &crate::core::config::Config,
    pins_path: &std::path::Path,
    cwd: &std::path::Path,
) -> Option<PathPin> {
    let text = std::fs::read_to_string(pins_path).ok()?;
    let root: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        eprintln!("Warning: cannot parse {}: {e}", pins_path.display());
        serde_json::Value::Null
    });
    let pins = root.as_object()?;
    // longest matching prefix: the closest pin to cwd wins. Prefix match is
    // by component, so /a/bc never matches a pin on /a/b
    let mut hit: Option<(usize, PathPin)> = None;
    for (dir, value) in pins {
        let Some(pin) = parse_path_pin(value, dir, pins_path) else {
            continue;
        };
        let base = std::path::Path::new(dir);
        if !cwd.starts_with(base) {
            continue;
        }
        let depth = base.components().count();
        if hit.as_ref().is_none_or(|(best, _)| depth > *best) {
            hit = Some((depth, pin));
        }
    }
    let (_, pin) = hit?;
    let resolves = cfg.resolve_model(&pin.model).ok().flatten().is_some();
    if !resolves {
        eprintln!(
            "Warning: pinned model '{}' for {} in {} does not resolve, ignoring it",
            pin.model,
            cwd.display(),
            pins_path.display()
        );
        return None;
    }
    Some(pin)
}

fn parse_path_pin(
    value: &serde_json::Value,
    dir: &str,
    pins_path: &std::path::Path,
) -> Option<PathPin> {
    match value {
        serde_json::Value::String(model) => Some(PathPin {
            model: model.clone(),
            thinking: None,
        }),
        serde_json::Value::Object(entry) => {
            let Some(model) = entry.get("model").and_then(serde_json::Value::as_str) else {
                eprintln!(
                    "Warning: pin for {dir} in {} has no string model; ignoring it",
                    pins_path.display()
                );
                return None;
            };
            let thinking = match entry.get("thinking") {
                None => None,
                Some(serde_json::Value::Null) => Some(None),
                Some(serde_json::Value::String(raw))
                    if matches!(raw.as_str(), "" | "off" | "default") =>
                {
                    Some(None)
                }
                Some(serde_json::Value::String(raw)) if is_valid_reasoning_level(raw) => {
                    Some(Some(raw.clone()))
                }
                Some(other) => {
                    eprintln!(
                        "Warning: pinned thinking {other} for {dir} in {} is invalid; using the configured default",
                        pins_path.display()
                    );
                    None
                }
            };
            Some(PathPin {
                model: model.to_string(),
                thinking,
            })
        }
        other => {
            eprintln!(
                "Warning: pin for {dir} in {} must be a model string or object, not {other}; ignoring it",
                pins_path.display()
            );
            None
        }
    }
}

/// The resolved startup model plus the directory pin's thinking override
/// when that pin supplied the model (`None` when a flag, environment,
/// session or project/default model won).
pub struct ResolvedRun {
    pub model: ResolvedModel,
    pub pin_thinking: Option<Option<String>>,
}

pub fn resolve_run_model(
    args: &crate::core::args::ParsedArgs,
    context: Option<String>,
    cfg: &crate::core::config::Config,
) -> Result<ResolvedRun, String> {
    let stored_default = cfg.default_model.clone().filter(|m| {
        let resolves = cfg.resolve_model(m).ok().flatten().is_some();
        if !resolves {
            eprintln!("Warning: models.default '{m}' does not resolve, ignoring it");
        }
        resolves
    });
    let mut pin_thinking = None;
    let direct = args
        .opt(&["model"])
        .map(str::to_string)
        .or_else(|| std::env::var("YAK_MODEL").ok())
        .or(context);
    let query = match direct {
        Some(query) => query,
        None => match path_pinned(cfg) {
            Some(pin) => {
                pin_thinking = pin.thinking;
                pin.model
            }
            None => match project_default_model(cfg).or(stored_default) {
                Some(query) => query,
                None => {
                    return Err(
                        "No default model configured. Run `yak` and use /model (or edit config.json), or pass -m."
                            .to_string(),
                    );
                }
            },
        },
    };
    let cli_key = args.opt(&["key"]).map(str::to_string);
    let mut model =
        resolve_model_tail(cfg, &query, |p| cli_key.clone().or_else(|| cfg.api_key(p)))?;
    // CLI `-o` pairs ride on top of whatever config stored, last write wins,
    // and `context_window` is re-read after the merge: a CLI override can
    // anchor compaction the same way a stored one does. A merge with no
    // `context_window` pair keeps what the stored table already lifted —
    // a second take would report the key "absent" only because the first
    // one consumed it
    for (k, v) in crate::core::text::parse_kv(&args.multi(&["option"]))? {
        model.options.retain(|(existing, _)| existing != &k);
        model.options.push((k, v));
    }
    if model.options.iter().any(|(k, _)| k == "context_window") {
        model.context_window = ResolvedModel::take_context_window(&mut model.options)?;
    }
    Ok(ResolvedRun {
        model,
        pin_thinking,
    })
}

/// The project-tier model override: `models.default` off the nearest
/// `<project>/.yak/config.json` walking up from cwd (bounded by the git
/// root, the same walk the approval gate's project rules use). It
/// sits between the session's own model and the user's global default: an
/// ongoing conversation keeps its model, and `-m`/`YAK_MODEL` still beat
/// everything. A file that fails to parse is a loud warning, not a silent
/// skip; a `models.default` that does not resolve warns the same way the
/// stored default does.
fn project_default_model(cfg: &crate::core::config::Config) -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    project_default_model_at(cfg, &cwd)
}

/// The testable body: an explicit cwd instead of the process's.
fn project_default_model_at(
    cfg: &crate::core::config::Config,
    cwd: &std::path::Path,
) -> Option<String> {
    let dir = crate::core::paths::nearest_dir_up(cwd, ".yak", true)?;
    let path = dir.join("config.json");
    if !path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let root: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        eprintln!("Warning: cannot parse {}: {e}", path.display());
        serde_json::Value::Null
    });
    let model = root.get("models")?.get("default")?.as_str()?;
    let resolves = cfg.resolve_model(model).ok().flatten().is_some();
    if !resolves {
        eprintln!(
            "Warning: models.default '{model}' in {} does not resolve, ignoring it",
            path.display()
        );
        return None;
    }
    Some(model.to_string())
}

/// A user message body: plain text, or content parts when attachments
/// ride and the model can see them — a text-only model gets the text with
/// an omission note instead (its API rejects non-text parts wholesale).
pub(crate) fn user_content(
    supports_images: bool,
    text: &str,
    attachments: &[Attachment],
    attachment_block: fn(&Attachment) -> Result<Value, String>,
) -> Result<Value, String> {
    if attachments.is_empty() {
        return Ok(json!(text));
    }
    if !supports_images {
        let names: Vec<&str> = attachments
            .iter()
            .map(|a| a.filename.as_deref().unwrap_or("(image)"))
            .collect();
        return Ok(json!(format!(
            "{text}\n[image omitted: current model does not support images: {}]",
            names.join(", ")
        )));
    }
    let mut content = vec![json!({"type": "text", "text": text})];
    for a in attachments {
        content.push(attachment_block(a)?);
    }
    Ok(Value::Array(content))
}

/// Tool-result content: always a plain string on the wire — the images
/// ride a follow-up user message instead (`tool_result_images`). Gateways
/// fronting OpenAI-shaped APIs (opencode Console Go) reject non-text parts
/// inside a `tool` message, so the tool content stays text-only even for
/// vision models; the text notes that the image was withheld when the model
/// cannot see it at all.
pub(crate) fn tool_result_content(
    supports_images: bool,
    content: &str,
    attachments: &[Attachment],
) -> Result<Value, String> {
    if attachments.is_empty() {
        return Ok(json!(content));
    }
    if supports_images {
        // images follow in their own user message; keep any text here
        Ok(json!(content))
    } else {
        Ok(json!(format!(
            "{content}\n[image omitted: current model does not support images]"
        )))
    }
}

/// The parts of a tool result's images (no leading label): the caller
/// batches them into a follow-up user message after the run of tool
/// results. Empty — `None` — when nothing rides (no attachments, or the
/// model would reject them).
pub(crate) fn tool_result_images(
    supports_images: bool,
    attachments: &[Attachment],
    attachment_block: fn(&Attachment) -> Result<Value, String>,
) -> Result<Option<Vec<Value>>, String> {
    if attachments.is_empty() || !supports_images {
        return Ok(None);
    }
    let mut parts = Vec::with_capacity(attachments.len());
    for a in attachments {
        parts.push(attachment_block(a)?);
    }
    Ok(Some(parts))
}

/// Options yak itself reads instead of forwarding: `context_window` is
/// lifted off the list at resolution and `replay_reasoning` is consumed by the
/// openai-compat adapter. A provider never documented either key, so neither
/// may reach its body even when the user wrote it into the options table.
const CLIENT_ONLY_OPTIONS: &[&str] = &[
    "context_window",
    "replay_reasoning",
    "mid_convo_effort",
    "images",
    "auto_prompt_cache_key",
    "force_stream",
    "strict_null_tools",
    "disable_mid_convo_effort",
];

fn is_client_option(key: &str) -> bool {
    CLIENT_ONLY_OPTIONS.contains(&key) || key.starts_with("header:") || key.starts_with("schema.")
}

/// `true` when the model's options table asks for mid-conversation effort:
/// the Responses wire keeps `reasoning.effort` fixed and carries the thinking
/// level as `configuration_update` input items instead, so a `/thinking`
/// change keeps the provider's prompt cache. A provider plugin disables the
/// items when its route rejects them.
pub(crate) fn mid_convo_effort(m: &ResolvedModel) -> bool {
    m.options
        .iter()
        .find(|(k, _)| k == "mid_convo_effort")
        .is_some_and(|(_, v)| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Merge `-o KEY=VALUE` options into a request body: JSON values pass
/// through, others ride as strings. The client-side knobs above stay home.
pub(crate) fn apply_options(body: &mut Value, options: &[(String, String)]) {
    for (k, v) in options {
        if is_client_option(k) {
            continue;
        }
        let parsed: Value = serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.clone()));
        body[k] = parsed;
    }
}

/// Whether assistant `reasoning_content` must be replayed on later turns.
/// Model option/profile `replay_reasoning` decides; `-o replay_reasoning=...`
/// overrides any default. The data catalog carries the per-host defaults.
pub(crate) fn replay_reasoning(m: &ResolvedModel) -> bool {
    behavior_flag(m, "replay_reasoning")
}

/// The shared request dispatch: stream events through `feed`, or complete
/// once and emit through `complete`. Every adapter's `run` is url, headers,
/// body and this.
pub(crate) fn dispatch(
    req: HttpRequest,
    stream: bool,
    feed: impl FnMut(
        &str,
        &Value,
        &mut Option<Usage>,
        &mut StopReason,
        &mut dyn FnMut(Event),
    ) -> Result<(), String>,
    complete: impl Fn(&Value, &mut dyn FnMut(Event)),
    on_event: &mut dyn FnMut(Event),
) -> Result<(), String> {
    dispatch_with_terminal(&req, stream, &|_, _| false, feed, complete, on_event)
}

/// [`dispatch`] with a protocol-specific completion marker: a chunk for which
/// `terminal` returns true means the answer is complete even if the
/// connection then drops before `[DONE]`.
pub(crate) fn dispatch_with_terminal(
    req: &HttpRequest,
    stream: bool,
    terminal: &dyn Fn(&str, &Value) -> bool,
    mut feed: impl FnMut(
        &str,
        &Value,
        &mut Option<Usage>,
        &mut StopReason,
        &mut dyn FnMut(Event),
    ) -> Result<(), String>,
    complete: impl Fn(&Value, &mut dyn FnMut(Event)),
    on_event: &mut dyn FnMut(Event),
) -> Result<(), String> {
    if stream {
        let mut usage: Option<Usage> = None;
        let mut stop = StopReason::default();
        stream_events_with_terminal(req, terminal, |event_type, chunk| {
            let result = feed(event_type, chunk, &mut usage, &mut stop, on_event);
            if let Some(usage) = usage {
                on_event(Event::Usage(usage));
            }
            result
        })?;
        on_event(Event::Done { usage, stop });
        Ok(())
    } else {
        let value = complete_json(req)?;
        complete(&value, on_event);
        Ok(())
    }
}

/// How full the request ceiling already is, when the attachments the user
/// just asked for are heavy enough to be worth saying out loud: the
/// pre-flight will refuse an oversized body, so the one moment the fix is
/// cheap is here (the ceiling itself is a property of the gateway, not of
/// any one provider, and `agent.max_request_bytes` tightens it). Fires past
/// a fifth of the limit (the conversation adds more on top) and names the
/// numbers either way.
pub fn attachment_weight(attachments: &[Attachment], limit: usize) -> Option<String> {
    let bytes: usize = attachments.iter().map(|a| a.base64_data.len()).sum();
    if bytes * 5 < limit {
        return None;
    }
    let count = attachments.len();
    let total = crate::core::text::human_bytes(bytes as u64);
    let cap = crate::core::text::human_bytes(limit as u64);
    Some(if bytes > limit {
        format!(
            "{count} attachment(s) carry {total}, over the {cap} request limit: this request \
             would be refused before it is sent — drop an attachment or lower its size"
        )
    } else {
        format!(
            "{count} attachment(s) carry {total}, most of the {cap} request limit; a few more \
             images in this conversation will push a request past it"
        )
    })
}

/// Pre-flight budget on the serialized request body. Providers answer an
/// oversized body with a 413 whose text names nothing useful — a gateway in
/// front of the model wraps it beyond recognition — and by then the bytes are
/// already on the wire. Refusing the same body locally costs nothing and can
/// still say which attachments filled it. Attachment bytes are never
/// reclaimed: compaction prunes tool results, not attachment payloads, and a
/// resumed thread reloads every attachment it stored, so the remedy is a
/// smaller file or a fresh conversation.
pub(crate) fn check_request_body(body: &str, input: &PromptInput<'_>) -> Result<(), String> {
    if body.len() <= input.max_request_bytes {
        return Ok(());
    }
    let carried: Vec<&Attachment> = input
        .attachments
        .iter()
        .chain(input.history.iter().flat_map(message_attachments))
        .filter(|a| !a.base64_data.is_empty())
        .collect();
    let total = human_bytes(body.len() as u64);
    let limit = human_bytes(input.max_request_bytes as u64);
    if carried.is_empty() {
        return Err(format!(
            "request body is {total} (over the {limit} limit) and no attachment explains it: \
             the conversation itself is that large — start a new one"
        ));
    }
    let mut biggest: Vec<(&Attachment, usize)> =
        carried.iter().map(|a| (*a, a.base64_data.len())).collect();
    biggest.sort_by_key(|x| std::cmp::Reverse(x.1));
    // three names are enough to recognize the set; the count carries the rest
    let named = biggest
        .iter()
        .take(3)
        .map(|(a, n)| format!("{} ({})", reference(a), human_bytes(*n as u64)))
        .collect::<Vec<_>>()
        .join(", ");
    let rest = if biggest.len() > 3 { ", …" } else { "" };
    let bytes: usize = carried.iter().map(|a| a.base64_data.len()).sum();
    Err(format!(
        "request body is {total} (over the {limit} limit): {} attachment(s) carry {}\n  \
         largest first: {named}{rest}\n  \
         shrink them (resize or re-encode images) or start a new conversation — a resumed \
         thread reloads every attachment it stored",
        carried.len(),
        human_bytes(bytes as u64),
    ))
}

/// The attachments riding one message: user input and whatever images a tool
/// result carried. Assistant turns and summaries have none.
fn message_attachments(m: &Msg) -> &[Attachment] {
    match m {
        Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => attachments,
        Msg::Assistant { .. } | Msg::Summary { .. } => &[],
    }
}

/// How an attachment is named in a report: its display name, else where it
/// came from, else its mime type.
fn reference(a: &Attachment) -> &str {
    a.filename
        .as_deref()
        .or(a.path.as_deref())
        .or(a.url.as_deref())
        .unwrap_or(&a.mime_type)
}

/// A text attachment's decoded body. Attachments carry base64; text blocks
/// need the plaintext, and anything not valid UTF-8 is refused loudly.
pub(crate) fn decoded_text(a: &Attachment) -> Result<String, String> {
    let name = a.filename.as_deref().unwrap_or("?");
    let bytes = crate::b64::decode(&a.base64_data)
        .ok_or_else(|| format!("attachment {name} is not valid base64"))?;
    String::from_utf8(bytes).map_err(|_| format!("text attachment {name} must be valid UTF-8"))
}

/// The error a stream that closes without its completion marker produces:
/// the answer half-arrived, so the round is not a clean turn, but the link
/// did not fail either. Callers that show it mark it as a warning (`!`) about
/// the answer, not as a broken run.
pub const TRUNCATED_STREAM: &str = "stream ended without a completion marker ([DONE] / message_stop / response.done / response.completed / response.incomplete / native finishReason) — the answer may be truncated";

/// Whether a stream error is that truncation rather than a wire failure.
pub fn is_truncation(error: &str) -> bool {
    error == TRUNCATED_STREAM
}

/// Run an SSE request, parsing each event's data as JSON and handing
/// (event_type, value) to `on_value`. An `error` event aborts with its
/// message (parsed when possible, raw otherwise). A stream that closes
/// without its completion marker — `[DONE]` for openai-compat,
/// `message_stop` for anthropic, or a terminal Responses event —
/// is a truncation, not a success: the
/// answer half-arrived and must surface as an error instead of being
/// logged as a finished turn. Adapters go through `dispatch_with_terminal`
/// with their own completion marker; this marker-less form serves tests.
#[cfg(test)]
pub fn stream_events(
    req: &HttpRequest,
    on_value: impl FnMut(&str, &Value) -> Result<(), String>,
) -> Result<(), String> {
    stream_events_with_terminal(req, |_, _| false, on_value)
}

/// Native protocols may terminate inside a JSON frame rather than with a
/// named SSE event. Error handling remains shared with the other adapters.
pub(crate) fn stream_events_with_terminal(
    req: &HttpRequest,
    terminal: impl Fn(&str, &Value) -> bool,
    mut on_value: impl FnMut(&str, &Value) -> Result<(), String>,
) -> Result<(), String> {
    let mut stream_error: Option<String> = None;
    let mut saw_done = false;
    let result = http::post_sse(req, |event_type, data| {
        if stream_error.is_some() {
            return true;
        }
        if event_type == "error" {
            let msg = serde_json::from_str::<Value>(data)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or_else(|| data.to_string());
            stream_error = Some(msg);
            return true;
        }
        // OpenAI-compatible streams end with a literal `data: [DONE]`
        // sentinel, not JSON — swallow it instead of warning on every turn.
        if data.trim() == "[DONE]" || event_type == "message_stop" {
            saw_done = true;
            return true;
        }
        let mut stop_reading = false;
        match serde_json::from_str::<Value>(data) {
            Ok(chunk) => {
                if let Some(error) = chunk.get("error").filter(|v| !v.is_null()) {
                    stream_error = Some(
                        error["message"]
                            .as_str()
                            .or_else(|| error.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| error.to_string()),
                    );
                    return true;
                }
                let kind = chunk["type"].as_str().unwrap_or(event_type);
                match kind {
                    "response.done" | "response.completed" | "response.incomplete" => {
                        saw_done = true;
                        stop_reading = true;
                    }
                    "response.failed" | "error" => {
                        stream_error = Some(
                            chunk["response"]["error"]["message"]
                                .as_str()
                                .or_else(|| chunk["error"]["message"].as_str())
                                .or_else(|| chunk["message"].as_str())
                                .map(String::from)
                                .unwrap_or_else(|| chunk.to_string()),
                        );
                        return true;
                    }
                    _ => {}
                }
                saw_done |= terminal(event_type, &chunk);
                if let Err(error) = on_value(event_type, &chunk) {
                    stream_error = Some(error);
                }
            }
            Err(e) => stream_error = Some(format!("invalid SSE JSON: {e}")),
        }
        // A native candidate finishReason validates completion at EOF, but
        // is not an SSE end marker: trailing usage must still be consumed.
        stop_reading || stream_error.is_some()
    });
    match result {
        Ok(()) => {}
        // The provider already said the answer is complete (a finish marker
        // or [DONE]): a connection dropped after that cost only trailing
        // usage or keepalive bytes, not the answer, so it is not a failure.
        Err(e) if saw_done && e.status == 0 && e.message.starts_with("stream") => {}
        Err(e) => return Err(e.to_string()),
    }
    match stream_error {
        Some(err) => Err(err),
        None if !saw_done => Err(TRUNCATED_STREAM.to_string()),
        None => Ok(()),
    }
}

/// POST for a single JSON response, failing on the wire error shape.
pub fn complete_json(req: &HttpRequest) -> Result<Value, String> {
    let body = http::post_json(req).map_err(|e| e.to_string())?;
    let value: Value =
        serde_json::from_str(&body).map_err(|e| format!("invalid response JSON: {e}"))?;
    if let Some(err) = value["error"]["message"].as_str() {
        return Err(err.to_string());
    }
    Ok(value)
}

/// How long a provider should keep this conversation's prompt-cache entry
/// (`agent.cache_ttl`). Only Anthropic's Messages API takes a lifetime: its
/// own default is five minutes, which is what `Default` names, so a config
/// that says `5m` leaves the request byte-identical to one that says nothing.
/// The hour exists for the gaps interactive work makes — an approval prompt,
/// a long test run — after which a lapsed entry would be re-written whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheTtl {
    /// what the provider gives on its own (Anthropic: five minutes)
    Default,
    /// the long-lived entry, billed at a higher write rate
    Hour,
}

impl CacheTtl {
    /// The config spellings, `5m` and `1h`; None for anything else, so the
    /// caller that read the file can refuse it loudly.
    pub fn parse(raw: &str) -> Option<CacheTtl> {
        match raw {
            "5m" => Some(CacheTtl::Default),
            "1h" => Some(CacheTtl::Hour),
            _ => None,
        }
    }

    /// The `cache_control.ttl` the wire carries, or None for the provider's
    /// own lifetime — the field is then absent, never `"5m"`.
    pub fn field(self) -> Option<&'static str> {
        match self {
            CacheTtl::Default => None,
            CacheTtl::Hour => Some("1h"),
        }
    }
}

/// Wire family a provider plugin delegates to the core or implements itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderWire {
    /// the plugin builds and sends the request and emits normalized events
    Native,
    /// the core Responses codec builds/sends/decodes; the plugin supplies
    /// authentication, endpoint and headers
    Responses,
}

/// Endpoint a provider plugin prepared for a core-owned wire codec.
pub struct PreparedResponse {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// Force SSE on the wire even when presentation buffering was requested.
    pub force_stream: Option<bool>,
}

/// Plugin-provided provider backend attached to a resolved model. The
/// extension host implements this; the provider layer never knows which
/// extension or process serves the kind.
pub trait ProviderBackend: Send + Sync {
    fn wire(&self) -> ProviderWire;

    /// Prepare URL and headers for a core-owned wire codec. `stale` asks the
    /// plugin to refresh credentials after the previous attempt was refused
    /// with HTTP 401.
    fn prepare(
        &self,
        model: &ResolvedModel,
        input: &PromptInput,
        stream: bool,
        extra_headers: &[(String, String)],
        stale: bool,
    ) -> Result<PreparedResponse, String>;

    /// Run a native-wire request and forward normalized events.
    fn stream_native(
        &self,
        model: &ResolvedModel,
        input: &PromptInput,
        stream: bool,
        extra_headers: &[(String, String)],
        on_event: &mut dyn FnMut(Event),
    ) -> Result<(), String>;
}

/// A model resolved from config, ready to execute a prompt.
#[derive(Clone)]
pub struct ResolvedModel {
    pub provider_name: String,
    pub kind: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model_id: String,
    /// provider plugin backend when one is installed for this kind
    #[doc(hidden)]
    pub backend: Option<std::sync::Arc<dyn ProviderBackend>>,
    /// the model's context window in tokens, when the user has recorded one
    /// (per-model option `context_window`). The agent loop anchors compaction
    /// to it (`compact::effective_trigger`); a gateway that never publishes
    /// its window stays None and the loop falls back to `agent.compact_at_tokens`
    /// plus the provider's own overflow refusal.
    pub context_window: Option<u64>,
    /// -o key=value options (temperature, max_tokens, top_p, ...)
    pub options: Vec<(String, String)>,
}

/// Borrowed request inputs: history and tools stay owned by the caller so a
/// multi-turn agent loop never clones the whole conversation per turn.
pub struct PromptInput<'a> {
    pub system: Option<&'a str>,
    /// conversation history, oldest first
    pub history: &'a [Msg],
    pub prompt: &'a str,
    pub attachments: &'a [Attachment],
    /// tools offered to the model (agent mode); empty for plain prompts
    pub tools: &'a [ToolDef],
    /// reasoning effort level (minimal..xhigh); None sends no parameter
    pub reasoning: Option<&'a str>,
    /// how much of `history` the previous request in this conversation
    /// already carried, as a prefix length (None on the first request).
    /// Cache breakpoints are placed from it: the prefix is stable, the tail
    /// is not, and a provider that caches by input prefix (Anthropic
    /// explicit markers, OpenAI-compatible automatic caching) reads the
    /// stable part back instead of rewriting the whole prompt every round.
    pub cache_anchor: Option<usize>,
    /// opaque conversation id for providers that route by it (OpenAI-style
    /// `prompt_cache_key`): keeps one conversation on one cache replica
    pub cache_key: Option<&'a str>,
    /// how long the provider should hold this prompt's cache entry, for the
    /// wires that take one (`agent.cache_ttl`). None means "no opinion" and
    /// leaves the request to the provider's own lifetime.
    pub cache_ttl: Option<CacheTtl>,
    /// the largest body this request may serialize to; refusing an oversized
    /// body locally beats paying for the upload only to read a gateway's
    /// opaque 413 back (`agent.max_request_bytes`)
    pub max_request_bytes: usize,
}

/// The reasoning-effort levels accepted by --thinking / /thinking.
pub const REASONING_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];

/// One --thinking value: "off" (like absence) maps to None, a valid level
/// to itself, anything else to the shared error.
pub fn parse_thinking_level(raw: &str) -> Result<Option<String>, String> {
    if raw == "off" {
        return Ok(None);
    }
    if is_valid_reasoning_level(raw) {
        Ok(Some(raw.to_string()))
    } else {
        Err(format!(
            "invalid --thinking '{raw}' (off, minimal, low, medium, high, xhigh)"
        ))
    }
}

pub fn is_valid_reasoning_level(s: &str) -> bool {
    REASONING_LEVELS.contains(&s)
}

/// Anthropic thinking budget for an effort level (tokens). Unlike OpenAI's
/// named effort, thinking is enabled with an explicit token budget, and
/// max_tokens must exceed it.
pub fn thinking_budget(level: &str) -> Option<u64> {
    match level {
        "minimal" => Some(1024),
        "low" => Some(4096),
        "medium" => Some(16_384),
        "high" => Some(32_768),
        "xhigh" => Some(65_536),
        _ => None,
    }
}

impl ResolvedModel {
    pub fn from_config(
        provider_name: &str,
        p: &Provider,
        model_id: &str,
        api_key: Option<String>,
    ) -> ResolvedModel {
        ResolvedModel {
            provider_name: provider_name.to_string(),
            kind: p.kind.clone(),
            base_url: catalog::current_base_url(&p.kind, &p.base_url).to_string(),
            api_key,
            model_id: model_id.to_string(),
            backend: None,
            context_window: None,
            options: Vec::new(),
        }
    }

    /// Pull `context_window` out of the merged option list and into the model.
    /// It is metadata, not a wire option: sending it would be a request body
    /// the provider did not document. An unparseable value fails loudly — the
    /// window is the one number the compaction gate trusts, so a typo must not
    /// silently switch the gate off.
    pub(crate) fn take_context_window(
        options: &mut Vec<(String, String)>,
    ) -> Result<Option<u64>, String> {
        let Some(index) = options.iter().position(|(k, _)| k == "context_window") else {
            return Ok(None);
        };
        let (_, raw) = options.remove(index);
        let raw = raw.trim();
        let n = raw
            .parse::<u64>()
            .map_err(|_| format!("invalid context_window '{raw}' (a token count)"))?;
        if n == 0 {
            return Err("context_window must be a positive token count".to_string());
        }
        Ok(Some(n))
    }

    /// Model display id: provider/model.
    pub fn qualified_id(&self) -> String {
        format!("{}/{}", self.provider_name, self.model_id)
    }

    /// Whether this model is likely to accept image input. We have no
    /// per-model capability registry, so this is a heuristic: broad
    /// vision-capable families are recognized, unknown models default to
    /// accepting images, and a short curated text-only list is excluded so
    /// the provider is not given an image it will reject.
    pub fn supports_images(&self) -> bool {
        if let Some(explicit) = behavior_bool(self, "images") {
            return explicit;
        }
        let id = format!("{} {}", self.provider_name, self.model_id);
        catalog::heuristic_supports_image(&id)
    }

    /// Stream a prompt, feeding events to `on_event`. Returns when done.
    pub fn stream(
        &self,
        input: &PromptInput,
        stream: bool,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        if let Some(backend) = &self.backend {
            let extra = provider_headers(self);
            return match backend.wire() {
                ProviderWire::Native => {
                    backend.stream_native(self, input, stream, &extra, on_event)
                }
                ProviderWire::Responses => {
                    let prepared = backend.prepare(self, input, stream, &extra, false)?;
                    let (result, delivered) = {
                        let mut delivered = false;
                        let result = {
                            let mut forward = |event| {
                                delivered = true;
                                on_event(event);
                            };
                            responses::run_prepared(self, input, stream, prepared, &mut forward)
                        };
                        (result, delivered)
                    };
                    match result {
                        Ok(()) => Ok(()),
                        // The plugin may hold refreshed credentials but the
                        // prepared header was already stale. A 401 before any
                        // event is safe to replay once; a second refusal
                        // (or any error after output started) surfaces as-is.
                        Err(error) if !delivered && error.starts_with("HTTP 401:") => {
                            let prepared = backend.prepare(self, input, stream, &extra, true)?;
                            responses::run_prepared(self, input, stream, prepared, on_event)
                        }
                        Err(error) => Err(error),
                    }
                }
            };
        }
        match self.kind.as_str() {
            "openai-compat" => openai_compat::run(self, input, stream, on_event),
            "anthropic" => anthropic::run(self, input, stream, on_event),
            "responses" => responses::run(self, input, stream, on_event),
            other => Err(format!("Unknown provider kind: {other}")),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    pub(crate) fn model(kind: &str) -> ResolvedModel {
        ResolvedModel {
            provider_name: "test".into(),
            kind: kind.into(),
            base_url: "http://localhost".into(),
            api_key: None,
            model_id: "m1".into(),
            backend: None,
            context_window: None,
            options: Vec::new(),
        }
    }

    pub(crate) fn input<'a>(history: &'a [Msg], tools: &'a [ToolDef]) -> PromptInput<'a> {
        PromptInput {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            system: None,
            history,
            prompt: "go",
            attachments: &[],
            tools,
            reasoning: None,
            cache_anchor: None,
            cache_key: None,
            cache_ttl: None,
        }
    }

    pub(crate) fn tool_def() -> ToolDef {
        ToolDef {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        }
    }

    pub(crate) fn att(mime: &str, name: Option<&str>) -> Attachment {
        Attachment {
            mime_type: mime.into(),
            base64_data: "AAAA".into(),
            filename: name.map(String::from),
            path: None,
            url: None,
        }
    }
}
