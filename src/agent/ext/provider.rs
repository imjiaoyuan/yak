//! Provider-plugin capability: discovery metadata, request preparation,
//! normalized native-wire streaming and provider lifecycle actions (models,
//! login, logout).

use super::*;
use crate::core::config::Provider;
use crate::core::http::{Event, StopReason, Usage};
use crate::providers::{
    CacheTtl, PreparedResponse, PromptInput, ProviderBackend, ProviderWire, ResolvedModel,
};

const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_TIMEOUT: Duration = Duration::from_secs(1800);

/// Parse and validate the provider declarations in an `initialize` reply.
/// The sidecar's `providers` list is the contract: a reply must advertise
/// exactly those kinds, or the handshake fails loudly.
pub(super) fn parse_provider_meta(
    result: &Value,
    declared: &[String],
) -> Result<Vec<ProviderMeta>, String> {
    let raw = result.get("providers");
    if declared.is_empty() {
        if raw.is_some_and(|value| !value.is_null()) {
            return Err(
                "initialize advertises providers without a sidecar \"providers\" declaration"
                    .to_string(),
            );
        }
        return Ok(Vec::new());
    }
    let list = raw.and_then(Value::as_array).ok_or_else(|| {
        "initialize reply must advertise the sidecar-declared \"providers\"".to_string()
    })?;
    let mut providers: Vec<ProviderMeta> = Vec::with_capacity(list.len());
    for item in list {
        let object = item.as_object().ok_or_else(|| {
            "initialize \"providers\" entries must be objects with a \"kind\"".to_string()
        })?;
        let kind = object
            .get("kind")
            .and_then(Value::as_str)
            .filter(|kind| !kind.trim().is_empty() && *kind == kind.trim())
            .ok_or_else(|| {
                "initialize \"providers\" entries need a nonempty \"kind\" string".to_string()
            })?
            .to_string();
        if providers.iter().any(|meta| meta.kind == kind) {
            return Err(format!(
                "initialize \"providers\" advertises '{kind}' twice"
            ));
        }
        let wire = match object.get("wire") {
            None | Some(Value::Null) => ProviderWire::Native,
            Some(Value::String(wire)) if wire == "native" => ProviderWire::Native,
            Some(Value::String(wire)) if wire == "responses" => ProviderWire::Responses,
            Some(other) => {
                return Err(format!(
                    "provider '{kind}' has invalid \"wire\" {other}; want \"native\" or \"responses\""
                ));
            }
        };
        let auth = match object.get("auth") {
            None | Some(Value::Null) => ProviderAuth::ApiKey,
            Some(Value::String(auth)) if auth == "api_key" => ProviderAuth::ApiKey,
            Some(Value::String(auth)) if auth == "oauth" => ProviderAuth::OAuth,
            Some(other) => {
                return Err(format!(
                    "provider '{kind}' has invalid \"auth\" {other}; want \"api_key\" or \"oauth\""
                ));
            }
        };
        let mut options = Vec::new();
        match object.get("options") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (key, value) in map {
                    if key.trim().is_empty() {
                        return Err(format!(
                            "provider '{kind}' has an empty option name in \"options\""
                        ));
                    }
                    let text = match value {
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => b.to_string(),
                        Value::Number(n) => n.to_string(),
                        other => {
                            return Err(format!(
                                "provider '{kind}' option '{key}' must be a string, number or boolean, got {other}"
                            ));
                        }
                    };
                    options.push((key.clone(), text));
                }
            }
            Some(_) => {
                return Err(format!("provider '{kind}' \"options\" must be an object"));
            }
        }
        providers.push(ProviderMeta {
            kind,
            wire,
            auth,
            options,
        });
    }
    let mut missing: Vec<&str> = declared
        .iter()
        .filter(|kind| !providers.iter().any(|meta| &meta.kind == *kind))
        .map(String::as_str)
        .collect();
    let mut extra: Vec<&str> = providers
        .iter()
        .filter(|meta| !declared.iter().any(|kind| kind == &meta.kind))
        .map(|meta| meta.kind.as_str())
        .collect();
    if !missing.is_empty() || !extra.is_empty() {
        missing.sort_unstable();
        extra.sort_unstable();
        let mut parts = Vec::new();
        if !missing.is_empty() {
            parts.push(format!("missing {}", missing.join(", ")));
        }
        if !extra.is_empty() {
            parts.push(format!("undeclared {}", extra.join(", ")));
        }
        return Err(format!(
            "initialize \"providers\" must match the sidecar declaration: {}",
            parts.join("; ")
        ));
    }
    Ok(providers)
}

fn provider_object(
    model: &ResolvedModel,
    extra_headers: &[(String, String)],
) -> Result<Value, String> {
    let mut headers = serde_json::Map::new();
    for (name, value) in extra_headers {
        headers.insert(name.clone(), json!(value));
    }
    let mut options = serde_json::Map::new();
    for (key, value) in &model.options {
        options.insert(key.clone(), json!(value));
    }
    Ok(json!({
        "name": model.provider_name,
        "kind": model.kind,
        "base_url": model.base_url,
        "api_key": model.api_key,
        "model_id": model.model_id,
        "context_window": model.context_window,
        "supports_images": model.supports_images(),
        "options": Value::Object(options),
        "headers": Value::Object(headers),
    }))
}

fn normalized_request(
    model: &ResolvedModel,
    input: &PromptInput,
    stream: bool,
    extra_headers: &[(String, String)],
) -> Result<Value, String> {
    let history = serde_json::to_value(input.history)
        .map_err(|e| format!("cannot serialize conversation history for provider plugin: {e}"))?;
    let attachments = serde_json::to_value(input.attachments)
        .map_err(|e| format!("cannot serialize attachments for provider plugin: {e}"))?;
    let tools: Vec<Value> = input
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    let cache_ttl = match input.cache_ttl {
        Some(CacheTtl::Default) => json!("5m"),
        Some(CacheTtl::Hour) => json!("1h"),
        None => Value::Null,
    };
    Ok(json!({
        "provider": provider_object(model, extra_headers)?,
        "request": {
            "system": input.system,
            "history": history,
            "prompt": input.prompt,
            "attachments": attachments,
            "tools": tools,
            "reasoning": input.reasoning,
            "cache_anchor": input.cache_anchor,
            "cache_key": input.cache_key,
            "cache_ttl": cache_ttl,
            "max_request_bytes": input.max_request_bytes,
        },
        "stream": stream,
    }))
}

fn parse_usage(value: &Value) -> Result<Usage, String> {
    let number = |field: &str| -> Result<u64, String> {
        match value.get(field) {
            None | Some(Value::Null) => Ok(0),
            Some(v) => v.as_u64().ok_or_else(|| {
                format!("provider usage field '{field}' must be a non-negative integer")
            }),
        }
    };
    Ok(Usage {
        input: number("input")?,
        output: number("output")?,
        cached: number("cached")?,
        cached_write: number("cached_write")?,
    })
}

fn parse_provider_event(value: &Value) -> Result<Event, String> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "provider_event is missing \"type\"".to_string())?;
    match kind {
        "text" => {
            let text = value
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "provider text event is missing \"text\"".to_string())?;
            Ok(Event::Delta(text.to_string()))
        }
        "reasoning" => {
            let text = value
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "provider reasoning event is missing \"text\"".to_string())?;
            let meta = match value.get("meta") {
                None | Some(Value::Null) => None,
                Some(meta) => Some(meta.clone()),
            };
            Ok(Event::ReasoningDelta {
                text: text.to_string(),
                meta,
            })
        }
        "tool_call" => {
            let index = value
                .get("index")
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| {
                    "provider tool_call event needs a non-negative integer \"index\"".to_string()
                })?;
            let name = match value.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                Some(_) => {
                    return Err("provider tool_call \"name\" must be a string or null".to_string());
                }
            };
            let id = match value.get("id") {
                None | Some(Value::Null) => None,
                Some(Value::String(id)) => Some(id.clone()),
                Some(_) => {
                    return Err("provider tool_call \"id\" must be a string or null".to_string());
                }
            };
            let fragment = match value.get("fragment") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(fragment)) => fragment.clone(),
                Some(_) => {
                    return Err("provider tool_call \"fragment\" must be a string".to_string());
                }
            };
            Ok(Event::ToolCallDelta {
                index,
                name,
                id,
                fragment,
            })
        }
        "usage" => {
            let usage = value
                .get("usage")
                .filter(|usage| usage.is_object())
                .unwrap_or(value);
            Ok(Event::Usage(parse_usage(usage)?))
        }
        "done" => {
            let stop = match value.get("stop").and_then(Value::as_str) {
                Some("stop") => StopReason::Stop,
                Some("tool_use") => StopReason::ToolUse,
                Some("length") => StopReason::Length,
                Some(other) => {
                    return Err(format!(
                        "provider done event has invalid stop '{other}' (want stop, tool_use or length)"
                    ));
                }
                None => return Err("provider done event is missing \"stop\"".to_string()),
            };
            let usage = match value.get("usage") {
                None | Some(Value::Null) => None,
                Some(usage) if usage.is_object() => Some(parse_usage(usage)?),
                Some(_) => {
                    return Err("provider done \"usage\" must be an object or null".to_string());
                }
            };
            Ok(Event::Done { usage, stop })
        }
        other => Err(format!("unknown provider event type '{other}'")),
    }
}

fn merge_headers(
    mut headers: Vec<(String, String)>,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    for (name, value) in extra {
        if let Some(existing) = headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            existing.0 = name.clone();
            existing.1 = value.clone();
        } else {
            headers.push((name.clone(), value.clone()));
        }
    }
    headers
}

fn parse_prepared_response(result: &Value) -> Result<PreparedResponse, String> {
    let object = result
        .as_object()
        .ok_or("provider prepare result must be an object")?;
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .ok_or("provider prepare result needs a nonempty \"url\" string")?
        .to_string();
    let mut headers = Vec::new();
    match object.get("headers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (name, value) in map {
                let value = value
                    .as_str()
                    .ok_or_else(|| format!("provider prepare header '{name}' must be a string"))?;
                headers.push((name.clone(), value.to_string()));
            }
        }
        Some(_) => return Err("provider prepare \"headers\" must be an object".to_string()),
    }
    let force_stream = match object.get("force_stream") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err("provider prepare \"force_stream\" must be a boolean".to_string()),
    };
    Ok(PreparedResponse {
        url,
        headers,
        force_stream,
    })
}

struct ExtProviderBackend {
    ext: Arc<Ext>,
    wire: ProviderWire,
}

impl ProviderBackend for ExtProviderBackend {
    fn wire(&self) -> ProviderWire {
        self.wire
    }

    fn prepare(
        &self,
        model: &ResolvedModel,
        input: &PromptInput,
        stream: bool,
        extra_headers: &[(String, String)],
    ) -> Result<PreparedResponse, String> {
        let params = json!({
            "provider": provider_object(model, extra_headers)?,
            "cache_key": input.cache_key,
            "stream": stream,
        });
        let result = self.ext.provider_call("prepare", params, PREPARE_TIMEOUT)?;
        let mut prepared = parse_prepared_response(&result)?;
        prepared.headers = merge_headers(prepared.headers, extra_headers);
        Ok(prepared)
    }

    fn stream_native(
        &self,
        model: &ResolvedModel,
        input: &PromptInput,
        stream: bool,
        extra_headers: &[(String, String)],
        on_event: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        let params = normalized_request(model, input, stream, extra_headers)?;
        let mut done = false;
        self.ext
            .provider_stream("stream", params, STREAM_TIMEOUT, &mut |value| {
                if done {
                    return Err("provider plugin sent an event after done".to_string());
                }
                let event = parse_provider_event(&value)?;
                if matches!(event, Event::Done { .. }) {
                    done = true;
                }
                on_event(event);
                Ok(())
            })?;
        if !done {
            return Err(format!(
                "provider plugin '{}' native stream ended without a done event",
                self.ext.name
            ));
        }
        Ok(())
    }
}

impl Ext {
    fn provider_call(
        &self,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let frame = json!({
            "id": next_id(),
            "type": "provider",
            "v": proto::FRAME_VERSION,
            "action": action,
            "params": params,
        });
        let reply = self.request(&frame, timeout, None)?;
        reply.get("result").cloned().ok_or_else(|| {
            format!(
                "extension '{}' provider {action} replied without a result",
                self.name
            )
        })
    }

    fn provider_stream(
        &self,
        action: &str,
        params: Value,
        timeout: Duration,
        on_event: &mut dyn FnMut(Value) -> Result<(), String>,
    ) -> Result<(), String> {
        let frame = json!({
            "id": next_id(),
            "type": "provider",
            "v": proto::FRAME_VERSION,
            "action": action,
            "params": params,
        });
        self.request_stream(&frame, timeout, on_event)
    }
}

fn provider_payload(name: &str, provider: &Provider, api_key: Option<&str>) -> Value {
    let mut headers = serde_json::Map::new();
    for (header, value) in crate::providers::provider_discovery_headers(
        &provider.kind,
        &provider.base_url,
        &provider.headers,
    ) {
        headers.insert(header, json!(value));
    }
    let mut options = serde_json::Map::new();
    for (key, value) in &provider.options {
        options.insert(key.clone(), value.clone());
    }
    json!({
        "name": name,
        "kind": provider.kind,
        "base_url": provider.base_url,
        "api_key": api_key,
        "models": provider.models,
        "headers": Value::Object(headers),
        "options": Value::Object(options),
    })
}

/// One model entry discovered by a provider plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderModel {
    pub id: String,
    pub context_window: Option<u64>,
}

/// One provider model discovery result supplied by a plugin.
pub struct ProviderModels {
    pub url: Option<String>,
    pub models: Vec<ProviderModel>,
}

/// One `/login` preset contributed by a provider plugin.
pub struct ProviderPreset {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    pub env: String,
}

/// One in-progress provider plugin login. Dropping it does not cancel the
/// plugin-side listener; call [`ProviderLogin::cancel`] on every abandoned
/// path so the loopback port is released.
pub struct ProviderLogin {
    ext: Arc<Ext>,
    login_id: String,
    url: String,
    redirect_uri: Option<String>,
    auth_file: Option<String>,
}

fn login_status(value: &Value) -> Result<bool, String> {
    match value.get("status").and_then(Value::as_str) {
        Some("pending") => Ok(false),
        Some("done") => Ok(true),
        Some(other) => Err(format!(
            "provider login status must be \"pending\" or \"done\", got '{other}'"
        )),
        None => Err("provider login reply is missing \"status\"".to_string()),
    }
}

impl ProviderLogin {
    /// The authorization URL the plugin built for this login attempt.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The loopback redirect URI the plugin is listening on, when reported.
    pub fn redirect_uri(&self) -> Option<&str> {
        self.redirect_uri.as_deref()
    }

    /// The credential file the plugin writes, when reported.
    pub fn auth_file(&self) -> Option<&str> {
        self.auth_file.as_deref()
    }

    /// Poll for a browser callback; `Ok(true)` means the token was saved.
    pub fn poll(&self) -> Result<bool, String> {
        let result = self.ext.provider_call(
            "login_poll",
            json!({"login_id": self.login_id}),
            ACTION_TIMEOUT,
        )?;
        login_status(&result)
    }

    /// Complete from a pasted callback URL; `Ok(true)` means the token was saved.
    pub fn callback(&self, url: &str) -> Result<bool, String> {
        let result = self.ext.provider_call(
            "login_callback",
            json!({"login_id": self.login_id, "url": url}),
            ACTION_TIMEOUT,
        )?;
        login_status(&result)
    }

    /// Tell the plugin to close its callback listener and drop login state.
    pub fn cancel(&self) {
        let _ = self.ext.provider_call(
            "login_cancel",
            json!({"login_id": self.login_id}),
            ACTION_TIMEOUT,
        );
    }
}

impl Extensions {
    fn provider_entry(&self, kind: &str) -> Result<Option<(Arc<Ext>, ProviderMeta)>, String> {
        let mut found: Option<(Arc<Ext>, ProviderMeta)> = None;
        for ext in &self.exts {
            let state = crate::core::sync::lock(&ext.state);
            let state = match &*state {
                Ok(state) => state,
                Err(reason) => {
                    if ext
                        .declared_providers
                        .iter()
                        .any(|declared| declared == kind)
                    {
                        return Err(format!(
                            "provider plugin '{}' for kind '{kind}' is not ready: {reason}",
                            ext.name
                        ));
                    }
                    continue;
                }
            };
            let Some(meta) = state.providers.iter().find(|meta| meta.kind == kind) else {
                continue;
            };
            if let Some((existing, _)) = &found {
                return Err(format!(
                    "provider kind '{kind}' is registered by both extension '{}' and extension '{}'",
                    existing.name, ext.name
                ));
            }
            found = Some((Arc::clone(ext), meta.clone()));
        }
        Ok(found)
    }

    /// Provider metadata for a configured kind, if an installed plugin owns it.
    pub fn provider_meta(&self, kind: &str) -> Result<Option<ProviderMeta>, String> {
        Ok(self.provider_entry(kind)?.map(|(_, meta)| meta))
    }

    /// All advertised provider kinds and their auth mode, sorted by kind.
    pub fn provider_kinds(&self) -> Result<Vec<(String, ProviderAuth)>, String> {
        let mut out: Vec<(String, ProviderAuth)> = Vec::new();
        for ext in &self.exts {
            let state = crate::core::sync::lock(&ext.state);
            let Ok(state) = &*state else {
                continue;
            };
            for meta in &state.providers {
                if out.iter().any(|(kind, _)| kind == &meta.kind) {
                    return Err(format!(
                        "provider kind '{}' is registered by more than one extension",
                        meta.kind
                    ));
                }
                out.push((meta.kind.clone(), meta.auth));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Attach the matching provider plugin backend to a resolved model,
    /// merge its default options and fill an unknown context window from
    /// `model_info`. A kind with neither a plugin nor a built-in core wire is
    /// refused loudly.
    pub fn attach_model_provider(&self, model: &mut ResolvedModel) -> Result<(), String> {
        let Some((ext, meta)) = self.provider_entry(&model.kind)? else {
            if matches!(
                model.kind.as_str(),
                "openai-compat" | "anthropic" | "responses"
            ) {
                return Ok(());
            }
            return Err(format!(
                "unknown provider kind '{}' (no installed provider plugin owns it)",
                model.kind
            ));
        };
        for (key, value) in &meta.options {
            if !model.options.iter().any(|(existing, _)| existing == key) {
                model.options.push((key.clone(), value.clone()));
            }
        }
        if model.context_window.is_none() {
            let params = json!({
                "provider": provider_object(model, &crate::providers::provider_headers(model))?,
            });
            let result = ext.provider_call("model_info", params, ACTION_TIMEOUT)?;
            if let Some(value) = result.get("context_window")
                && !value.is_null()
            {
                let window = value.as_u64().filter(|window| *window > 0).ok_or_else(|| {
                    format!(
                        "provider plugin '{}' model_info \"context_window\" must be a positive integer or null",
                        ext.name
                    )
                })?;
                model.context_window = Some(window);
            }
        }
        model.backend = Some(Arc::new(ExtProviderBackend {
            ext,
            wire: meta.wire,
        }));
        Ok(())
    }

    /// Provider presets contributed by installed provider plugins.
    pub fn provider_presets(&self) -> Result<Vec<ProviderPreset>, String> {
        let mut out = Vec::new();
        for ext in &self.exts {
            let has_providers = {
                let state = crate::core::sync::lock(&ext.state);
                state
                    .as_ref()
                    .ok()
                    .is_some_and(|state| !state.providers.is_empty())
            };
            if !has_providers {
                continue;
            }
            let result = ext.provider_call("presets", json!({}), ACTION_TIMEOUT)?;
            let list = result
                .get("presets")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    format!(
                        "provider plugin '{}' presets result needs a \"presets\" list",
                        ext.name
                    )
                })?;
            for item in list {
                let object = item.as_object().ok_or_else(|| {
                    format!(
                        "provider plugin '{}' preset entries must be objects",
                        ext.name
                    )
                })?;
                let text = |field: &str| -> Result<String, String> {
                    object
                        .get(field)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_string)
                        .ok_or_else(|| {
                            format!(
                                "provider plugin '{}' preset needs a nonempty \"{field}\" string",
                                ext.name
                            )
                        })
                };
                out.push(ProviderPreset {
                    id: text("id")?,
                    kind: text("kind")?,
                    base_url: text("base_url")?,
                    env: object
                        .get("env")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                });
            }
        }
        Ok(out)
    }

    /// Discover models through a plugin provider. `Ok(None)` means no plugin
    /// owns the kind and the caller should use the core discovery path.
    pub fn provider_models(
        &self,
        name: &str,
        provider: &Provider,
        api_key: Option<&str>,
    ) -> Result<Option<ProviderModels>, String> {
        let Some((ext, _)) = self.provider_entry(&provider.kind)? else {
            return Ok(None);
        };
        let result = ext.provider_call(
            "models",
            json!({"provider": provider_payload(name, provider, api_key)}),
            ACTION_TIMEOUT,
        )?;
        let object = result
            .as_object()
            .ok_or("provider models result must be an object")?;
        let models = object
            .get("models")
            .and_then(Value::as_array)
            .ok_or("provider models result is missing a \"models\" list")?
            .iter()
            .map(|item| match item {
                Value::String(id) if !id.is_empty() => Ok(ProviderModel {
                    id: id.clone(),
                    context_window: None,
                }),
                Value::Object(entry) => {
                    let id = entry
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .ok_or("provider model entries need a nonempty \"id\" string")?;
                    let context_window = match entry.get("context_window") {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(v.as_u64().filter(|n| *n > 0).ok_or(
                            "provider model \"context_window\" must be a positive integer",
                        )?),
                    };
                    Ok(ProviderModel {
                        id: id.to_string(),
                        context_window,
                    })
                }
                _ => Err(
                    "provider models entries must be model ids or {id, context_window?} objects"
                        .to_string(),
                ),
            })
            .collect::<Result<Vec<_>, String>>()?;
        let url = match object.get("url") {
            None | Some(Value::Null) => None,
            Some(Value::String(url)) => Some(url.clone()),
            Some(_) => return Err("provider models \"url\" must be a string".to_string()),
        };
        Ok(Some(ProviderModels { url, models }))
    }

    /// Begin an interactive OAuth provider login through its plugin.
    /// `Ok(None)` means no plugin owns the kind.
    pub fn provider_login_start(
        &self,
        name: &str,
        provider: &Provider,
        api_key: Option<&str>,
    ) -> Result<Option<ProviderLogin>, String> {
        let Some((ext, _)) = self.provider_entry(&provider.kind)? else {
            return Ok(None);
        };
        let result = ext.provider_call(
            "login_start",
            json!({"provider": provider_payload(name, provider, api_key)}),
            ACTION_TIMEOUT,
        )?;
        let object = result
            .as_object()
            .ok_or("provider login_start result must be an object")?;
        let login_id = object
            .get("login_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("provider login_start result needs a nonempty \"login_id\"")?
            .to_string();
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .ok_or("provider login_start result needs a nonempty \"url\"")?
            .to_string();
        let redirect_uri = match object.get("redirect_uri") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            Some(_) => {
                return Err(
                    "provider login_start \"redirect_uri\" must be a nonempty string".to_string(),
                );
            }
        };
        let auth_file = match object.get("auth_file") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            Some(_) => {
                return Err(
                    "provider login_start \"auth_file\" must be a nonempty string".to_string(),
                );
            }
        };
        Ok(Some(ProviderLogin {
            ext,
            login_id,
            url,
            redirect_uri,
            auth_file,
        }))
    }

    /// Remove credentials owned by the provider plugin for `name`.
    /// `Ok(false)` means no plugin owns the kind.
    pub fn provider_logout(&self, name: &str, provider: &Provider) -> Result<bool, String> {
        let Some((ext, _)) = self.provider_entry(&provider.kind)? else {
            return Ok(false);
        };
        let _ = ext.provider_call(
            "logout",
            json!({"provider": provider_payload(name, provider, None)}),
            ACTION_TIMEOUT,
        )?;
        Ok(true)
    }
}
