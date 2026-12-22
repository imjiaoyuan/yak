//! OpenAI-compatible chat/completions adapter (OpenAI, DeepSeek, Ollama,
//! OpenRouter and other compatible endpoints).

use serde_json::{Value, json};

use super::{Attachment, Msg, PromptInput, ResolvedModel};
use crate::core::attachments::{Kind, kind_of};
use crate::core::http::{Event, HttpRequest, StopReason, Usage};

/// One content-part block for an attachment, by mime: images ride
/// `image_url` data URIs, PDFs `file` blocks, wav/mp3 `input_audio`.
fn attachment_block(a: &Attachment) -> Result<Value, String> {
    if a.base64_data.is_empty() {
        // a resumed thread stores provenance, not pixels: bytes that could not
        // be reloaded are reported as a note, never sent as an empty block
        return Ok(json!({
            "type": "text",
            "text": format!(
                "[{}: attached earlier in this conversation, bytes not available]",
                super::reference(a)
            )
        }));
    }
    let mime = a.mime_type.as_str();
    match kind_of(mime) {
        Some(Kind::Image) => Ok(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:{mime};base64,{}", a.base64_data)}
        })),
        Some(Kind::Pdf) => {
            let mut file = json!({
                "file_data": format!("data:application/pdf;base64,{}", a.base64_data)
            });
            if let Some(name) = &a.filename {
                file["filename"] = json!(name);
            }
            Ok(json!({"type": "file", "file": file}))
        }
        // no file block for plain text on this wire form: the decoded body
        // rides as an extra text part, headed by its file name
        Some(Kind::Text) => {
            let text = super::decoded_text(a)?;
            let header = match &a.filename {
                Some(name) => format!("{name}\n"),
                None => String::new(),
            };
            Ok(json!({"type": "text", "text": format!("{header}{text}")}))
        }
        Some(Kind::Audio(format)) => Ok(json!({
            "type": "input_audio",
            "input_audio": {"data": a.base64_data, "format": format}
        })),
        None => Err(format!(
            "openai-compat models take image, PDF, text and wav/mp3 attachments, not '{mime}'"
        )),
    }
}

pub fn build_body(
    m: &ResolvedModel,
    input: &PromptInput<'_>,
    stream: bool,
) -> Result<Value, String> {
    // orphan pairing resolved from the borrowed history: no Vec<Msg> copy
    // of the whole conversation per round
    let last_result = super::last_result_index(input.history);
    let supports_images = m.supports_images();
    let mut messages: Vec<Value> = Vec::with_capacity(input.history.len() + 2);
    // images from a run of consecutive tool results, flushed as ONE user
    // message after the run: interleaving a user message between parallel
    // tool results would break the OpenAI protocol shape
    let mut pending_images: Vec<Value> = Vec::new();
    // flush at the end of a run of tool results — before the next user or
    // assistant message — never at the tail of the whole conversation: an
    // image user-message appended after the last tool result reads to the
    // model as a fresh screenshot every round, and it re-acknowledges it
    // forever (the "image received" loop)
    let flush_images = |messages: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if pending.is_empty() {
            return;
        }
        let mut parts = vec![json!({
            "type": "text",
            "text": "Attached image(s) from tool result:"
        })];
        parts.append(pending);
        messages.push(json!({"role": "user", "content": parts}));
    };
    if let Some(system) = input.system {
        messages.push(json!({"role": "system", "content": system}));
    }
    // when the host requires reasoning replay the field is always present:
    // an empty string is the accepted stand-in for a round that streamed none
    // (a thinking round can return an empty one and still demand it back)
    let replay_reasoning = super::replay_reasoning(m);
    for (i, msg) in input.history.iter().enumerate() {
        match msg {
            Msg::User { text, attachments } => {
                flush_images(&mut messages, &mut pending_images);
                messages.push(json!({"role": "user", "content": super::user_content(supports_images, text, attachments, attachment_block)?}));
            }
            Msg::Assistant {
                text,
                tool_calls,
                reasoning,
                reasoning_meta: _,
                effort: _,
            } => {
                flush_images(&mut messages, &mut pending_images);
                if tool_calls.is_empty() {
                    let mut msg = json!({"role": "assistant", "content": text});
                    if replay_reasoning {
                        msg["reasoning_content"] = json!(reasoning.as_deref().unwrap_or(""));
                    }
                    messages.push(msg);
                } else {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {"name": c.name, "arguments": c.arguments.to_string()}
                            })
                        })
                        .collect();
                    let content = if text.is_empty() {
                        Value::Null
                    } else {
                        json!(text)
                    };
                    let mut msg =
                        json!({"role": "assistant", "content": content, "tool_calls": calls});
                    if replay_reasoning {
                        msg["reasoning_content"] = json!(reasoning.as_deref().unwrap_or(""));
                    }
                    messages.push(msg);
                }
                for call in tool_calls {
                    if !super::call_answered(&last_result, &call.id, i) {
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": super::ORPHAN_RESULT,
                        }));
                    }
                }
            }
            Msg::ToolResult {
                call_id,
                content,
                attachments,
                ..
            } => {
                // a text-only model never sees an image it would reject
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": super::tool_result_content(
                        supports_images,
                        content,
                        attachments,
                    )?
                }));
                // gateways (opencode Console Go) reject image parts inside a
                // tool message, so vision input rides a user message that
                // follows the whole run of tool results
                if let Some(parts) =
                    super::tool_result_images(supports_images, attachments, attachment_block)?
                {
                    pending_images.extend(parts);
                }
            }
            Msg::Summary { text } => {
                flush_images(&mut messages, &mut pending_images);
                messages.push(
                    json!({"role": "user", "content": format!("<summary>\n{text}\n</summary>")}),
                );
            }
        }
    }
    // an empty prompt with no attachments means "continue after tool results";
    // don't append an empty user message
    flush_images(&mut messages, &mut pending_images);
    if !input.prompt.is_empty() || !input.attachments.is_empty() {
        messages.push(json!({
            "role": "user",
            "content": super::user_content(supports_images, input.prompt, input.attachments, attachment_block)?
        }));
    }

    let mut body = json!({
        "model": m.model_id,
        "messages": messages,
        "stream": stream,
    });
    if stream {
        body["stream_options"] = json!({"include_usage": true});
    }
    if !input.tools.is_empty() {
        body["tools"] = Value::Array(
            input.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {"name": t.name, "description": t.description, "parameters": t.parameters}
                    })
                })
                .collect(),
        );
    } else if messages.iter().any(|m| m["role"] == "tool") {
        // proxies fronting Anthropic reject tool-result history without the
        // key — checked on the serialized messages so a synthetic orphan
        // result counts too
        body["tools"] = json!([]);
    }
    // reasoning effort: set before the -o loop so an explicit
    // -o reasoning_effort=... still overrides it
    if let Some(effort) = input.reasoning {
        match super::behavior_option(m, "thinking_style").as_deref() {
            Some("deepseek" | "toggle") => {
                body["thinking"] =
                    json!({"type": if effort == "none" { "disabled" } else { "enabled" }});
                if effort != "none" && effort != "enabled" {
                    body["reasoning_effort"] = json!(effort);
                }
            }
            Some("adaptive_toggle") => {
                body["thinking"] =
                    json!({"type": if effort == "none" { "disabled" } else { "adaptive" }});
            }
            Some("enable_thinking") => body["enable_thinking"] = json!(effort != "none"),
            Some("openrouter") => body["reasoning"] = json!({"effort": effort}),
            _ => body["reasoning_effort"] = json!(effort),
        }
    }
    // Cache routing is a vendor capability, not part of Chat Completions.
    if let Some(key) = input
        .cache_key
        .filter(|_| super::supports_prompt_cache_key(m))
    {
        body["prompt_cache_key"] = json!(key);
    }
    // apply -o options; json values pass through, others are sent as strings
    // (OpenAI accepts numbers-as-numbers; we try numeric parsing first)
    super::apply_options(&mut body, &m.options);
    super::schema::normalize_tools(m, &mut body);
    Ok(body)
}

fn map_stop(reason: &str) -> StopReason {
    match reason {
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::Length,
        _ => StopReason::Stop,
    }
}

/// A reasoning delta that opens a bolded heading can arrive glued to the
/// previous one — `…done**Analyzing**` — because some gateways (seen on Nous
/// Portal `openai/gpt-5.6-sol`) emit consecutive reasoning blocks without the
/// separator the model wrote. The delta itself starts with a closed bold
/// pair, and the text before it did not end its line: re-insert the paragraph
/// break the model intended, so headings render as headings instead of
/// colliding with the sentence above.
pub(crate) fn split_glued_reasoning(previous: &str, delta: &str) -> bool {
    if delta.len() < 4 {
        return false;
    }
    let bytes = delta.as_bytes();
    if !delta.starts_with("**") || !bytes[2..].contains(&b'*') {
        return false;
    }
    previous
        .chars()
        .last()
        .is_some_and(|last| !last.is_whitespace())
}

/// The openai-compat usage object as a [`Usage`]: `prompt_tokens`/`
/// completion_tokens` with the cache split. Reads arrive in three shapes
/// (DeepSeek `prompt_cache_hit_tokens`, OpenAI
/// `prompt_tokens_details.cached_tokens`, Kimi top-level `cached_tokens`);
/// writes ride `prompt_tokens_details.cache_write_tokens` on
/// OpenRouter-compatible gateways (OpenAI never sends it). `None` when the
/// object carries no complete usage — a delta chunk.
pub(crate) fn wire_usage(u: &Value) -> Option<Usage> {
    Some(Usage {
        input: u["prompt_tokens"].as_u64()?,
        output: u["completion_tokens"].as_u64()?,
        cached: super::cache_hit_tokens(u),
        cached_write: u["prompt_tokens_details"]["cache_write_tokens"]
            .as_u64()
            .unwrap_or(0),
    })
}

/// Feed one streaming data-chunk (already parsed) through the request state.
pub(crate) fn feed_chunk(
    chunk: &Value,
    usage: &mut Option<Usage>,
    stop: &mut StopReason,
    on_event: &mut dyn FnMut(Event),
) {
    // usage rides chunk.usage (OpenAI, DeepSeek) or, on some gateways
    // (Moonshot), the choice itself; the latest complete usage wins either
    // way, so a gateway repeating it chunk after chunk stays cumulative
    let choice = chunk["choices"].get(0);
    let usage_object = if chunk["usage"].is_object() {
        Some(&chunk["usage"])
    } else {
        choice.map(|c| &c["usage"]).filter(|u| u.is_object())
    };
    if let Some(u) = usage_object.and_then(wire_usage) {
        *usage = Some(u);
    }
    let Some(choice) = choice else {
        return;
    };
    if let Some(reason) = choice["finish_reason"].as_str() {
        *stop = map_stop(reason);
    }
    let delta = &choice["delta"];
    if let Some(text) = delta["content"].as_str()
        && !text.is_empty()
    {
        on_event(Event::Delta(text.to_string()));
    }
    // DeepSeek reasoner / OpenRouter style reasoning
    let reasoning = delta["reasoning_content"]
        .as_str()
        .or_else(|| delta["reasoning"].as_str());
    if let Some(text) = reasoning
        && !text.is_empty()
    {
        on_event(Event::ReasoningDelta {
            text: text.to_string(),
            meta: None,
        });
    }
    if let Some(calls) = delta["tool_calls"].as_array() {
        for (i, call) in calls.iter().enumerate() {
            on_event(Event::ToolCallDelta {
                index: call["index"].as_u64().unwrap_or(i as u64) as usize,
                id: call["id"].as_str().map(str::to_string),
                name: call["function"]["name"].as_str().map(str::to_string),
                fragment: call["function"]["arguments"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
}

/// Emit events for a complete (non-streaming) response. Returns usage.
pub(crate) fn feed_complete(value: &Value, on_event: &mut dyn FnMut(Event)) -> Option<Usage> {
    let usage = wire_usage(&value["usage"]);
    let message = value["choices"].get(0).cloned().unwrap_or(Value::Null);
    if let Some(text) = message["message"]["content"].as_str() {
        on_event(Event::Delta(text.to_string()));
    }
    if let Some(text) = message["message"]["reasoning_content"].as_str() {
        on_event(Event::ReasoningDelta {
            text: text.to_string(),
            meta: None,
        });
    }
    if let Some(calls) = message["message"]["tool_calls"].as_array() {
        for (i, call) in calls.iter().enumerate() {
            if call["function"]["name"].as_str().is_some() {
                on_event(Event::ToolCallDelta {
                    index: i,
                    id: call["id"].as_str().map(str::to_string),
                    name: call["function"]["name"].as_str().map(str::to_string),
                    fragment: call["function"]["arguments"]
                        .as_str()
                        .unwrap_or("{}")
                        .to_string(),
                });
            }
        }
    }
    let stop = message["finish_reason"]
        .as_str()
        .map(map_stop)
        .unwrap_or_default();
    on_event(Event::Done { usage, stop });
    usage
}

pub fn run(
    m: &ResolvedModel,
    input: &PromptInput,
    stream: bool,
    on_event: &mut dyn FnMut(Event),
) -> Result<(), String> {
    let url = format!("{}/chat/completions", m.base_url.trim_end_matches('/'));
    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    if let Some(key) = &m.api_key {
        headers.extend(super::auth_headers(&m.kind, key));
    }
    headers.extend(super::provider_headers(m));
    let body = build_body(m, input, stream)?.to_string();
    super::check_request_body(&body, input)?;
    // reasoning streams as a sequence of ReasoningDelta events; the glued-
    // heading repair needs the accumulated trace so far, which the stateless
    // feed_chunk cannot see, so the sink here tracks it and prepends the
    // paragraph break the gateway dropped
    let mut reasoning_so_far = String::new();
    let mut sink = |e: Event| match e {
        Event::ReasoningDelta { text, meta } => {
            if split_glued_reasoning(&reasoning_so_far, &text) {
                reasoning_so_far.push_str("\n\n");
            }
            reasoning_so_far.push_str(&text);
            on_event(Event::ReasoningDelta { text, meta });
        }
        other => on_event(other),
    };
    // A gateway that closes the connection right after the finish_reason
    // chunk (no [DONE], no clean framing) has still delivered the whole
    // answer: the finish marker counts as completion, and only trailing
    // usage is lost to the drop.
    super::dispatch_with_terminal(
        &HttpRequest {
            url,
            headers,
            body: std::sync::Arc::new(body),
        },
        stream,
        &|_, chunk| chunk["choices"][0]["finish_reason"].is_string(),
        |_event_type, chunk, usage, stop, on_event| {
            feed_chunk(chunk, usage, stop, on_event);
            Ok(())
        },
        |value, on_event| {
            feed_complete(value, on_event);
        },
        &mut sink,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::testutil::{att, input, tool_def};
    use crate::providers::{ToolCall, ToolCallAccumulator};

    fn model(kind: &str) -> ResolvedModel {
        crate::providers::testutil::model(kind)
    }
    use serde_json::json;

    #[test]
    fn official_glm_and_kimi_replay_original_thinking_with_tools() {
        let history = [
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "noop".into(),
                    arguments: json!({}),
                }],
                reasoning: Some("original\n\nthinking".into()),
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("c1", "noop", "ok"),
        ];
        for url in [
            "https://api.z.ai/api/coding/paas/v4",
            "https://api.z.ai/api/paas/v4",
            "https://open.bigmodel.cn/api/paas/v4",
            "https://open.bigmodel.cn/api/coding/paas/v4",
            "https://api.moonshot.ai/v1",
            "https://api.moonshot.cn/v1",
            "https://api.kimi.com/coding/v1",
            "https://api.kimi.ai/coding/v1",
        ] {
            let mut m = model("openai-compat");
            m.model_id = if url.contains("bigmodel") || url.contains("z.ai") {
                "glm-5.3-flash"
            } else {
                "kimi-k2.6"
            }
            .into();
            m.base_url = url.into();
            let body = build_body(&m, &input(&history, &[]), true).unwrap();
            assert_eq!(
                body["messages"][0]["reasoning_content"],
                "original\n\nthinking"
            );
            m.options = vec![
                ("max_tokens".into(), "64000".into()),
                ("replay_reasoning".into(), "false".into()),
            ];
            let body = build_body(&m, &input(&history, &[]), true).unwrap();
            assert_eq!(body["max_tokens"], 64000);
            assert!(body["messages"][0].get("reasoning_content").is_none());
            m.base_url = "https://custom.example/v1".into();
            m.options.clear();
            let body = build_body(&m, &input(&history, &[]), true).unwrap();
            assert!(body["messages"][0].get("reasoning_content").is_none());
        }
    }

    #[test]
    fn compatible_providers_leave_output_limits_to_the_server() {
        for url in [
            "https://api.openai.com/v1",
            "https://api.z.ai/api/coding/paas/v4",
            "https://api.moonshot.ai/v1",
            "https://api.kimi.com/coding/v1",
            "https://api.deepseek.com",
            "https://api.x.ai/v1",
            "https://opencode.ai/inference/openai/v1",
            "https://custom.example/v1",
        ] {
            let mut m = model("openai-compat");
            m.base_url = url.into();
            let body = build_body(&m, &input(&[], &[]), true).unwrap();
            assert!(body.get("max_tokens").is_none(), "{url}: {body}");
            assert!(body.get("max_completion_tokens").is_none(), "{url}: {body}");
            assert!(body.get("thinking").is_none(), "{url}: {body}");
            assert!(body.get("reasoning_effort").is_none(), "{url}: {body}");
        }
    }

    #[test]
    fn explicit_output_limit_uses_the_callers_parameter_name() {
        for key in ["max_tokens", "max_completion_tokens"] {
            let mut m = model("openai-compat");
            m.options.push((key.into(), "64000".into()));
            let body = build_body(&m, &input(&[], &[]), true).unwrap();
            assert_eq!(body[key], 64000);
            let other = if key == "max_tokens" {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            assert!(body.get(other).is_none());
        }
    }

    #[test]
    fn tools_leave_parallel_call_policy_to_the_provider() {
        let tools = [tool_def()];
        let body = build_body(&model("openai-compat"), &input(&[], &tools), false).unwrap();
        assert!(body.get("parallel_tool_calls").is_none());
        let body = build_body(&model("openai-compat"), &input(&[], &[]), false).unwrap();
        assert!(body.get("parallel_tool_calls").is_none(), "{body}");
    }

    #[test]
    fn pdf_attachment_rides_a_file_block() {
        let mut i = input(&[], &[]);
        let atts = [att("application/pdf", Some("doc.pdf"))];
        i.attachments = &atts;
        let body = build_body(&model("openai-compat"), &i, false).unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], "file");
        assert_eq!(content[1]["file"]["filename"], "doc.pdf");
        assert_eq!(
            content[1]["file"]["file_data"],
            "data:application/pdf;base64,AAAA"
        );
    }

    #[test]
    fn audio_attachment_rides_input_audio() {
        let mut i = input(&[], &[]);
        let atts = [att("audio/mpeg", None)];
        i.attachments = &atts;
        let body = build_body(&model("openai-compat"), &i, false).unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], "input_audio");
        assert_eq!(content[1]["input_audio"]["format"], "mp3");
    }

    #[test]
    fn history_attachments_reserialize() {
        let history = vec![Msg::user_with(
            "look",
            vec![att("image/png", Some("shot.png"))],
        )];
        let body = build_body(&model("openai-compat"), &input(&history, &[]), false).unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn tool_result_image_rides_a_followup_user_message() {
        let history = vec![
            Msg::assistant("read the image"),
            Msg::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "Read image file [image/png]".into(),
                error: None,
                attachments: vec![att("image/png", Some("shot.png"))],
            },
        ];
        let body = build_body(&model("openai-compat"), &input(&history, &[]), false).unwrap();
        let msgs = body["messages"].as_array().unwrap();
        // the tool message keeps a plain-string content — gateways fronting
        // OpenAI-shaped APIs (opencode Console Go) reject image parts there
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["content"], "Read image file [image/png]");
        // the image follows in its own user message
        assert_eq!(msgs[2]["role"], "user");
        let parts = msgs[2]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert!(
            parts[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
    }

    #[test]
    fn parallel_tool_results_flush_images_after_the_whole_run() {
        // one assistant turn, two calls: the first result carries an image.
        // The image user message must come after BOTH tool messages —
        // interleaving it between them breaks the protocol shape.
        let history = vec![
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: json!({"path": "plot.png"}),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "ls"}),
                    },
                ],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "Read image file [image/png]".into(),
                error: None,
                attachments: vec![att("image/png", Some("plot.png"))],
            },
            Msg::ToolResult {
                call_id: "c2".into(),
                name: "bash".into(),
                content: "a.txt b.txt".into(),
                error: None,
                attachments: Vec::new(),
            },
        ];
        let body = build_body(&model("openai-compat"), &input(&history, &[]), false).unwrap();
        let msgs = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user", "user"]);
        // the first user message batches label + one image; the second is
        // the next-round prompt
        let parts = msgs[3]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn user_pasted_image_on_text_model_degrades_to_a_note() {
        // the user -a/ctrl+v path rides the prompt's attachments; a
        // text-only model must get a plain string, not image parts
        let mut m = model("openai-compat");
        m.model_id = "glm-5.2".into();
        m.provider_name = "zai".into();
        let i = input(&[], &[]);
        let atts = [att("image/png", Some("plot.png"))];
        let inp = crate::providers::PromptInput {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            attachments: &atts,
            ..i
        };
        let body = build_body(&m, &inp, false).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            "go\n[image omitted: current model does not support images: plot.png]"
        );
    }

    #[test]
    fn text_only_model_omits_image_and_notes_it() {
        let mut m = model("openai-compat");
        m.model_id = "deepseek-chat".into();
        let history = vec![Msg::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "Read image file".into(),
            error: None,
            attachments: vec![att("image/png", Some("shot.png"))],
        }];
        let body = build_body(&m, &input(&history, &[]), false).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            "Read image file\n[image omitted: current model does not support images]"
        );
    }

    #[test]
    fn unsupported_attachment_mime_errors() {
        let mut i = input(&[], &[]);
        let atts = [att("application/zip", None)];
        i.attachments = &atts;
        let err = build_body(&model("openai-compat"), &i, false).unwrap_err();
        assert!(err.contains("application/zip"), "{err}");
        assert!(err.contains("image, PDF, text and wav/mp3"), "{err}");
    }

    #[test]
    fn a_stored_attachment_without_bytes_rides_as_a_note() {
        // a resumed thread stores provenance, not pixels: an empty payload must
        // never reach the wire as an empty data URI
        let mut i = input(&[], &[]);
        let atts = [Attachment {
            mime_type: "image/png".into(),
            base64_data: String::new(),
            filename: Some("m05.png".into()),
            path: Some("/tmp/mg/m05.png".into()),
            url: None,
        }];
        i.attachments = &atts;
        let body = build_body(&model("openai-compat"), &i, false).unwrap();
        let content = body["messages"][0]["content"].to_string();
        assert!(content.contains("m05.png"), "{content}");
        assert!(!content.contains("base64"), "{content}");
    }

    #[test]
    fn text_attachment_rides_an_extra_text_part() {
        let mut i = input(&[], &[]);
        let atts = [Attachment {
            mime_type: "text/plain".into(),
            base64_data: crate::b64::encode(b"see inside"),
            filename: Some("notes.md".into()),
            path: None,
            url: None,
        }];
        i.attachments = &atts;
        let body = build_body(&model("openai-compat"), &i, false).unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "go");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "notes.md\nsee inside");
    }

    #[test]
    fn plain_history_serializes_as_before() {
        let body = build_body(
            &model("openai-compat"),
            &input(&[Msg::user("hi"), Msg::assistant("ho")], &[]),
            true,
        )
        .unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0], json!({"role":"user","content":"hi"}));
        assert_eq!(msgs[1], json!({"role":"assistant","content":"ho"}));
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn reasoning_replays_only_when_the_host_requires_it() {
        let history = [Msg::Assistant {
            text: "answer".into(),
            tool_calls: Vec::new(),
            reasoning: Some("chain of thought".into()),
            reasoning_meta: None,
            effort: None,
        }];
        // plain host: reasoning is dropped (the legacy DeepSeek ids and other
        // non-thinking hosts reject it back)
        let body = build_body(&model("openai-compat"), &input(&history, &[]), false).unwrap();
        assert_eq!(body["messages"][0]["content"], json!("answer"));
        assert!(body["messages"][0].get("reasoning_content").is_none());

        // opencode.ai gateway: replayed verbatim
        let mut gw = model("openai-compat");
        gw.base_url = "https://opencode.ai/aopencode/openai".into();
        let body = build_body(&gw, &input(&history, &[]), false).unwrap();
        assert_eq!(
            body["messages"][0]["reasoning_content"],
            json!("chain of thought")
        );

        // DeepSeek V4 thinking models demand it back too
        let mut ds = model("openai-compat");
        ds.base_url = "https://api.deepseek.com".into();
        ds.model_id = "deepseek-flash".into();
        let body = build_body(&ds, &input(&history, &[]), false).unwrap();
        assert_eq!(
            body["messages"][0]["reasoning_content"],
            json!("chain of thought")
        );

        // ... including an empty one, and a round that streamed none at all
        let empty = [Msg::Assistant {
            text: "answer".into(),
            tool_calls: Vec::new(),
            reasoning: Some(String::new()),
            reasoning_meta: None,
            effort: None,
        }];
        let body = build_body(&ds, &input(&empty, &[]), false).unwrap();
        assert_eq!(body["messages"][0]["reasoning_content"], json!(""));
        let body = build_body(
            &ds,
            &input(&[Msg::user("hi"), Msg::assistant("ho")], &[]),
            false,
        )
        .unwrap();
        assert_eq!(body["messages"][1]["reasoning_content"], json!(""));

        // the shape the API actually rejects: a tool round whose request ends
        // with the tool results (the agent loop's next request), so the
        // assistant message before them has to carry the field
        let tool_tail = [
            Msg::user("go"),
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "noop".into(),
                    arguments: json!({}),
                }],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("call_1", "noop", "ok"),
        ];
        let body = build_body(&ds, &input(&tool_tail, &[]), false).unwrap();
        assert_eq!(body["messages"][1]["reasoning_content"], json!(""));
        assert_eq!(body["messages"][2]["role"], json!("tool"));

        // the retired ids keep the old drop
        let mut legacy = ds;
        legacy.model_id = "deepseek-reasoner".into();
        let body = build_body(&legacy, &input(&history, &[]), false).unwrap();
        assert!(body["messages"][0].get("reasoning_content").is_none());

        // explicit -o override flips either default
        let mut opt = model("openai-compat");
        opt.options = vec![("replay_reasoning".into(), "true".into())];
        let body = build_body(&opt, &input(&history, &[]), false).unwrap();
        assert_eq!(
            body["messages"][0]["reasoning_content"],
            json!("chain of thought")
        );
        // the knob is ours: it is read, never forwarded to the provider
        assert!(body.get("replay_reasoning").is_none(), "{body}");
    }

    #[test]
    fn tool_history_and_tools_wire_shapes() {
        let history = vec![
            Msg::user("list files"),
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "ls".into(),
                    arguments: json!({"path": "."}),
                }],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("call_1", "ls", "a\nb"),
        ];
        let body = build_body(
            &model("openai-compat"),
            &input(&history, &[tool_def()]),
            false,
        )
        .unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"], Value::Null);
        assert_eq!(msgs[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs[1]["tool_calls"][0]["function"]["name"], "ls");
        assert_eq!(
            msgs[1]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"."}"#
        );
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "call_1");
        assert_eq!(msgs[2]["content"], "a\nb");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "read");
    }

    #[test]
    fn deepseek_and_openai_expose_different_effort_levels_and_fields() {
        let mut m = model("openai-compat");
        m.base_url = "https://api.deepseek.com".into();
        m.model_id = "deepseek-flash".into();
        assert_eq!(m.thinking_levels(), ["none", "low", "high", "max"]);
        assert!(m.parse_thinking("medium").is_err());
        let mut i = input(&[], &[]);
        i.reasoning = Some("max");
        let body = build_body(&m, &i, true).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "max");
        i.reasoning = Some("none");
        let body = build_body(&m, &i, true).unwrap();
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body.get("reasoning_effort").is_none());
        m.base_url = "https://api.openai.com/v1".into();
        m.model_id = "gpt-5.5".into();
        assert_eq!(
            m.thinking_levels(),
            ["none", "low", "medium", "high", "xhigh"]
        );
        i.reasoning = Some("xhigh");
        let body = build_body(&m, &i, true).unwrap();
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn reasoning_effort_sent_when_set() {
        let mut i = input(&[], &[]);
        i.reasoning = Some("high");
        let body = build_body(&model("openai-compat"), &i, true).unwrap();
        assert_eq!(body["reasoning_effort"], json!("high"));
        // unset → the parameter is absent, byte-compatible with before
        let body = build_body(&model("openai-compat"), &input(&[], &[]), true).unwrap();
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn automatic_cache_key_is_limited_to_documented_chat_endpoints() {
        let mut i = input(&[], &[]);
        i.cache_key = Some("01HZ-conversation");
        let mut m = model("openai-compat");
        for (url, keyed) in [
            ("https://api.openai.com/v1", true),
            ("https://api.deepseek.com", false),
            ("https://api.z.ai/api/coding/paas/v4", false),
            ("https://api.moonshot.ai/v1", false),
            ("https://api.kimi.com/coding/v1", false),
            ("https://api.x.ai/v1", false),
            ("https://opencode.ai/inference/openai/v1", false),
        ] {
            m.base_url = url.into();
            let body = build_body(&m, &i, true).unwrap();
            if keyed {
                assert_eq!(body["prompt_cache_key"], "01HZ-conversation");
            } else {
                assert!(body.get("prompt_cache_key").is_none(), "{url}: {body}");
            }
        }
        m.base_url = "https://api.openai.com/v1".into();
        let body = build_body(&m, &input(&[], &[]), true).unwrap();
        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn custom_gateways_can_explicitly_select_cache_and_tool_policy() {
        let mut m = model("openai-compat");
        m.options = vec![
            ("prompt_cache_key".into(), "custom-key".into()),
            ("parallel_tool_calls".into(), "false".into()),
            ("tool_choice".into(), "auto".into()),
        ];
        let body = build_body(&m, &input(&[], &[tool_def()]), true).unwrap();
        assert_eq!(body["prompt_cache_key"], "custom-key");
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["tool_choice"], "auto");
    }

    #[test]
    fn empty_tools_array_when_history_has_calls() {
        let history = vec![Msg::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c".into(),
                name: "ls".into(),
                arguments: json!({}),
            }],
            reasoning: None,
            reasoning_meta: None,
            effort: None,
        }];
        let body = build_body(&model("openai-compat"), &input(&history, &[]), true).unwrap();
        assert_eq!(body["tools"], json!([]));
    }

    #[test]
    fn orphaned_call_gets_a_synthetic_tool_result() {
        // an unpaired call gains a synthetic error result right after its
        // assistant message; a paired one gains nothing
        let orphan = vec![Msg::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "ls".into(),
                arguments: json!({}),
            }],
            reasoning: None,
            reasoning_meta: None,
            effort: None,
        }];
        let body = build_body(
            &model("openai-compat"),
            &input(&orphan, &[tool_def()]),
            false,
        )
        .unwrap();
        let msgs = body["messages"].as_array().unwrap();
        // assistant, its synthetic result, then the "go" prompt
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["tool_call_id"], "c1");
        assert_eq!(msgs[1]["content"], "No result provided");

        let paired = vec![
            Msg::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "ls".into(),
                    arguments: json!({}),
                }],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::tool_result("c1", "ls", "a\nb"),
        ];
        let body = build_body(
            &model("openai-compat"),
            &input(&paired, &[tool_def()]),
            false,
        )
        .unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "no synthetic injected for a paired call");
        assert_eq!(msgs[1]["content"], "a\nb");
    }

    #[test]
    fn feed_chunk_accumulates_tool_call_fragments() {
        let mut usage = None;
        let mut stop = StopReason::default();
        let mut acc = ToolCallAccumulator::default();
        let mut text = String::new();
        let mut feed = |chunk: &Value| {
            feed_chunk(chunk, &mut usage, &mut stop, &mut |e| match e {
                Event::Delta(t) => text.push_str(&t),
                Event::ToolCallDelta {
                    index,
                    name,
                    id,
                    fragment,
                } => acc.push(index, id.as_deref(), name.as_deref(), &fragment),
                _ => {}
            });
        };
        feed(&json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"call_9","function":{"name":"read","arguments":"{\"pa"}}
        ]}}]}));
        feed(&json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"th\":\"x\"}"}}
        ]}}]}));
        feed(
            &json!({"choices":[{"finish_reason":"tool_calls","delta":{}}],
                     "usage":{"prompt_tokens":10,"completion_tokens":5}}),
        );

        assert_eq!(text, "");
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(
            usage,
            Some(Usage {
                input: 10,
                output: 5,
                cached: 0,
                cached_write: 0,
            })
        );
        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_9");
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments, json!({"path":"x"}));
    }

    #[test]
    fn feed_complete_emits_full_tool_calls() {
        let value = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {"content": null, "tool_calls": [
                    {"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}
                ]}
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}
        });
        let mut acc = ToolCallAccumulator::default();
        let mut stop_seen = None;
        let usage = feed_complete(&value, &mut |e| match e {
            Event::ToolCallDelta {
                index,
                name,
                id,
                fragment,
            } => acc.push(index, id.as_deref(), name.as_deref(), &fragment),
            Event::Done { stop, .. } => stop_seen = Some(stop),
            _ => {}
        });
        assert_eq!(
            usage,
            Some(Usage {
                input: 3,
                output: 4,
                cached: 0,
                cached_write: 0,
            })
        );
        assert_eq!(stop_seen, Some(StopReason::ToolUse));
        let calls = acc.finish();
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].arguments, json!({"command":"ls"}));
    }

    #[test]
    fn cache_hit_tokens_parse_from_deepseek_and_openai_shapes() {
        // DeepSeek reports the cache hit at the top level of usage
        let mut usage = None;
        feed_chunk(
            &json!({"usage": {"prompt_tokens": 100, "completion_tokens": 5,
                              "prompt_cache_hit_tokens": 90, "prompt_cache_miss_tokens": 10}}),
            &mut usage,
            &mut StopReason::default(),
            &mut |_| {},
        );
        assert_eq!(usage.unwrap().cached, 90);
        // OpenAI nests it under prompt_tokens_details
        let mut usage = None;
        feed_chunk(
            &json!({"usage": {"prompt_tokens": 100, "completion_tokens": 5,
                              "prompt_tokens_details": {"cached_tokens": 40}}}),
            &mut usage,
            &mut StopReason::default(),
            &mut |_| {},
        );
        assert_eq!(usage.unwrap().cached, 40);
        // OpenRouter reports it as a bare top-level cached_tokens
        let mut usage = None;
        feed_chunk(
            &json!({"usage": {"prompt_tokens": 100, "completion_tokens": 5,
                              "cached_tokens": 60}}),
            &mut usage,
            &mut StopReason::default(),
            &mut |_| {},
        );
        assert_eq!(usage.unwrap().cached, 60);
    }

    #[test]
    fn cache_write_tokens_surface_from_openrouter_gateways() {
        // prompt_tokens_details.cache_write_tokens is the OpenRouter-compatible
        // write count; it stays apart from the read count, both subsets of input
        let mut usage = None;
        feed_chunk(
            &json!({"usage": {"prompt_tokens": 200, "completion_tokens": 10,
                              "prompt_tokens_details": {"cached_tokens": 40,
                                                        "cache_write_tokens": 60}}}),
            &mut usage,
            &mut StopReason::default(),
            &mut |_| {},
        );
        assert_eq!(
            usage.unwrap(),
            Usage {
                input: 200,
                output: 10,
                cached: 40,
                cached_write: 60
            }
        );
        // the non-streaming path reads the same field
        let usage = feed_complete(
            &json!({"choices": [{"message": {"content": "hi"}}],
                    "usage": {"prompt_tokens": 200, "completion_tokens": 10,
                              "prompt_tokens_details": {"cached_tokens": 40,
                                                        "cache_write_tokens": 60}}}),
            &mut |_| {},
        );
        assert_eq!(usage.map(|u| (u.cached, u.cached_write)), Some((40, 60)));
    }

    #[test]
    fn usage_on_the_choice_falls_back_when_chunk_usage_is_absent() {
        // some gateways (Moonshot) attach usage to choices[0] instead of the
        // chunk; the round must not lose its counts to the placement
        let mut usage = None;
        feed_chunk(
            &json!({"choices": [{"index": 0, "delta": {},
                                 "usage": {"prompt_tokens": 80, "completion_tokens": 20,
                                           "prompt_cache_hit_tokens": 70}}]}),
            &mut usage,
            &mut StopReason::default(),
            &mut |_| {},
        );
        assert_eq!(
            usage.unwrap(),
            Usage {
                input: 80,
                output: 20,
                cached: 70,
                cached_write: 0
            }
        );
        // a chunk carrying no usage at all leaves the previous counts alone
        feed_chunk(
            &json!({"choices": [{"index": 0, "delta": {"content": "x"}}]}),
            &mut usage,
            &mut StopReason::default(),
            &mut |_| {},
        );
        assert_eq!(usage.unwrap().input, 80);
    }

    #[test]
    fn usage_cache_percent_is_safe_at_zero() {
        assert_eq!(Usage::default().cache_percent(), 0);
        assert_eq!(
            Usage {
                input: 200,
                output: 0,
                cached: 150,
                cached_write: 50,
            }
            .cache_percent(),
            75
        );
    }

    #[test]
    fn glued_heading_delta_opens_a_paragraph() {
        // the shape seen live: a reasoning block ends mid-sentence, the next
        // opens a bolded heading without the separator the model wrote
        assert!(split_glued_reasoning(
            "Examining the file, it looks fine",
            "**Next step**\nread it again"
        ));
        // previous ended its line: the heading renders fine as-is
        assert!(!split_glued_reasoning("Examining:\n", "**Next step** more"));
        assert!(!split_glued_reasoning("", "**Next step** more"));
        // not a closed bold pair: an inline emphasis or a bare asterisk pair
        assert!(!split_glued_reasoning("mid-sentence", "**"));
        assert!(!split_glued_reasoning("mid-sentence", "**unclosed"));
        assert!(!split_glued_reasoning("mid-sentence", "plain continuation"));
        // more bold later in the delta still counts: the heading is at the head
        assert!(split_glued_reasoning("mid-sentence", "**Bold**x**Bold**"));
    }

    #[test]
    #[ignore = "manual request-body build/serialization benchmark"]
    fn benchmark_request_body_build_and_serialization() {
        use std::hint::black_box;
        use std::time::Instant;
        let m = model("openai-compat");
        let history: Vec<_> = (0..1_000)
            .map(|i| Msg::user(format!("turn {i} {}", "x".repeat(200))))
            .collect();
        let tools = [tool_def()];
        let request = input(&history, &tools);
        let mut build = Vec::new();
        let mut serialize = Vec::new();
        for _ in 0..30 {
            let started = Instant::now();
            let body = build_body(black_box(&m), black_box(&request), true).unwrap();
            build.push(started.elapsed());
            let started = Instant::now();
            black_box(serde_json::to_vec(&body).unwrap());
            serialize.push(started.elapsed());
        }
        build.sort_unstable();
        serialize.sort_unstable();
        println!(
            "openai body, 1000 messages: build p50={:?}; serialize p50={:?}",
            build[15], serialize[15]
        );
    }
}
