//! Shared plugin command and skill surfaces for the REPL, RPC and one-shot
//! hosts: discovery snapshots, command dispatch, reply parsing and reload.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::Session;

/// What one extension command reply asks the host to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    Text(String),
    Task {
        prompt: String,
        system: Option<String>,
    },
    Compact {
        focus: Option<String>,
    },
    Thinking {
        /// `None` opens the host picker; `Some(None)` selects the model
        /// default (`/thinking off`), `Some(Some(level))` an explicit level.
        level: Option<Option<String>>,
    },
}

impl Session {
    pub(super) fn persistent_system(&self) -> Option<&str> {
        self.task_system_base
            .as_ref()
            .unwrap_or(&self.system)
            .as_deref()
    }

    pub(super) fn task_system_text(&self) -> Option<&str> {
        let base = self.task_system_base.as_ref()?;
        let effective = self.system.as_deref()?;
        Some(match base {
            Some(base) => &effective[base.len() + 2..],
            None => effective,
        })
    }

    /// Every command mounted by a ready extension, in registry order.
    pub fn available_commands(&self) -> Value {
        let mut seen = HashSet::new();
        let mut commands = Vec::new();
        for name in self.extensions.command_names() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(owner) = self.extensions.command_owner(&name) else {
                continue;
            };
            commands.push(owner.command_metadata(&name));
        }
        json!({ "commands": commands })
    }

    /// Every skill mounted by a ready extension, in registry order.
    pub fn available_skills(&self) -> Value {
        json!({ "skills": self.extensions.skill_descriptors() })
    }

    pub fn available_plugins(&self) -> Value {
        let (targets, restricted) = self
            .tool_filter
            .as_ref()
            .map(|filter| (filter.lazy_targets.as_slice(), filter.restrict))
            .unwrap_or((&[], false));
        self.extensions.inventory_context(
            &self.tools,
            targets,
            restricted,
            crate::core::config::disabled_extensions(),
        )
    }

    /// Run one extension command with the current session context and parse
    /// its reply into the action the caller should perform.
    pub fn run_extension_command(&self, name: &str, args: &str) -> Result<CommandOutcome, String> {
        validate_command_name(name)?;
        let owner = self
            .extensions
            .command_owner(name)
            .ok_or_else(|| format!("unknown extension command '{name}'"))?;
        // Extension commands execute plugin code: a declared hard dependency
        // that is not ready refuses them, just like a tool call or shell
        // escape. Diagnostics stay available through their own surfaces.
        self.extensions.ensure_required()?;
        self.refresh_extension_context();
        let context = self.context_json();
        let reply = owner.run_command(name, args, Some(&context))?;
        parse_command_reply(&reply)
    }

    /// `/reload`: rebuild the extension host, then remount the tool registry
    /// (reapplying the stored `--tools` filter) and publish fresh context.
    /// The system prompt is intentionally not reconstructed here.
    pub fn reload_extensions(&mut self) -> Result<(), String> {
        self.extensions.reload(&self.cwd)?;
        self.rebuild_tools();
        self.refresh_extension_context();
        Ok(())
    }
}

fn validate_command_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("extension command name must not be empty".to_string());
    }
    if name.starts_with('/') {
        return Err(format!(
            "invalid extension command name '{name}': omit the leading '/'"
        ));
    }
    if name.chars().any(char::is_whitespace) {
        return Err(format!(
            "invalid extension command name '{name}': whitespace is not allowed"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(format!(
            "invalid extension command name '{name}': control characters are not allowed"
        ));
    }
    Ok(())
}

/// The shared reply parser: an `action` handler wins over a task, and a task
/// wins over printable text.
pub(crate) fn parse_command_reply(reply: &Value) -> Result<CommandOutcome, String> {
    match reply.get("action").and_then(Value::as_str) {
        Some("compact") => {
            let focus = reply
                .get("focus")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            Ok(CommandOutcome::Compact { focus })
        }
        Some("thinking") => Ok(CommandOutcome::Thinking {
            level: thinking_action_level(reply)?,
        }),
        _ => {
            if let Some(prompt) = reply
                .get("task")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let system = reply
                    .get("system")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string);
                Ok(CommandOutcome::Task {
                    prompt: prompt.to_string(),
                    system,
                })
            } else {
                Ok(CommandOutcome::Text(command_reply_text(reply)))
            }
        }
    }
}

/// The rows a `/command` reply prints: a string result verbatim, its line
/// breaks and Unicode intact, any other value as its pretty JSON form.
pub(crate) fn command_reply_text(reply: &Value) -> String {
    match reply.as_str() {
        Some(text) => text.to_string(),
        None => crate::jsonfmt::dumps_indent(reply, 2),
    }
}

/// An extension command's `action: "thinking"` reply. `Ok(None)` asks the
/// host to open its picker; `Ok(Some(level))` carries an explicit level
/// (`None` inside means the model default from `/thinking off`).
pub(crate) fn thinking_action_level(reply: &Value) -> Result<Option<Option<String>>, String> {
    match reply.get("level") {
        None => Ok(None),
        Some(Value::String(raw)) => crate::providers::parse_thinking_level(raw).map(Some),
        Some(other) => Err(format!(
            "extension thinking action level must be a string, not {other}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::compact::CompactConfig;
    use crate::providers::{Msg, ResolvedModel};

    fn test_session(extensions: crate::agent::ext::Extensions) -> Session {
        Session {
            max_request_bytes: crate::core::http::MAX_REQUEST_BYTES,
            max_rounds: None,
            max_tokens: None,
            compact: CompactConfig {
                trigger_tokens: Some(4_000),
                keep_recent_tokens: 100,
                buffer: None,
                background: false,
            },
            cache_ttl: None,
            model: Some(ResolvedModel {
                provider_name: "mock".into(),
                kind: "openai-compat".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: None,
                model_id: "m".into(),
                backend: None,
                context_window: Some(40_000),
                options: vec![],
            }),
            tools: Vec::new(),
            tool_filter: None,
            task_system_base: None,
            system: None,
            cwd: std::env::temp_dir(),
            stream: true,
            store: None,
            conversation_id: None,
            thread_lock: None,
            cache_key: "cache-test".to_string(),
            seed: Vec::<Msg>::new(),
            context_marker: None,
            branch_parent: None,
            thinking: None,
            extensions,
            usage: crate::core::http::Usage::default(),
            last_usage: None,
            json: false,
            unattended_allow: false,
            persist_error: None,
            last_turn: None,
        }
    }

    #[cfg(unix)]
    fn host_with_initialize(name: &str, result: &str) -> crate::agent::ext::Extensions {
        let body = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":%s}}\n' "$id" '{result}' ;;
  esac
done
"#
        );
        let ext = crate::agent::ext::tests::connect_stub(
            &crate::agent::ext::tests::write_stub_extension(name, &body),
        );
        let mut host = crate::agent::ext::Extensions::empty();
        host.exts.push(ext);
        host
    }

    #[cfg(unix)]
    fn host_with_command_reply(
        name: &str,
        command: &str,
        reply: &str,
    ) -> crate::agent::ext::Extensions {
        let body = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"commands":["{command}"]}}}}\n' "$id" ;;
    *run_command*) printf '{{"id":%s,"result":%s}}\n' "$id" '{reply}' ;;
  esac
done
"#
        );
        let ext = crate::agent::ext::tests::connect_stub(
            &crate::agent::ext::tests::write_stub_extension(name, &body),
        );
        let mut host = crate::agent::ext::Extensions::empty();
        host.exts.push(ext);
        host
    }

    #[cfg(unix)]
    #[test]
    fn available_commands_lists_names_and_owning_extension() {
        let host = host_with_initialize("surfaces", r#"{"commands":["alpha","beta"]}"#);
        let session = test_session(host);
        let rows = session.available_commands();
        assert_eq!(rows["commands"].as_array().unwrap().len(), 2);
        for (index, name) in ["alpha", "beta"].iter().enumerate() {
            let row = &rows["commands"][index];
            assert_eq!(row["name"], *name);
            assert_eq!(row["owner"], "surfaces");
            assert_eq!(row["requires_idle"], true);
            assert!(row["plugin_path"].is_string());
        }
    }

    #[cfg(unix)]
    #[test]
    fn available_skills_preserve_descriptions_and_model_invocation() {
        let host = host_with_initialize(
            "skills-host",
            r#"{"skills":[{"name":"review","description":"review code"},{"name":"hidden","description":"secret","model_invocation":false}]}"#,
        );
        let session = test_session(host);
        assert_eq!(
            session.available_skills(),
            json!({"skills":[
                {"name":"review","owner":"skills-host","description":"review code","model_invocation":true},
                {"name":"hidden","owner":"skills-host","description":"secret","model_invocation":false}
            ]})
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_extension_command_passes_args_and_refreshes_context() {
        let dir = crate::core::testutil::scratch_dir("session-command-log");
        let log = dir.join("run.jsonl");
        let body = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"id":%s,"result":{{"commands":["echo"]}}}}\n' "$id" ;;
    *run_command*) printf '%s\n' "$line" >> '{}' ; printf '{{"id":%s,"result":"hello"}}\n' "$id" ;;
  esac
done
"#,
            log.display()
        );
        let ext = crate::agent::ext::tests::connect_stub(
            &crate::agent::ext::tests::write_stub_extension("echo-command", &body),
        );
        let mut host = crate::agent::ext::Extensions::empty();
        host.exts.push(ext);
        let mut session = test_session(host);
        session.conversation_id = Some("thread-1".into());
        session.thinking = Some("high".into());
        assert_eq!(
            session.run_extension_command("echo", "hello world"),
            Ok(CommandOutcome::Text("hello".into()))
        );
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(logged.contains(r#""name":"echo""#), "{logged}");
        assert!(logged.contains(r#""args":"hello world""#), "{logged}");
        assert!(logged.contains(r#""thread":"thread-1""#), "{logged}");
        assert!(logged.contains(r#""thinking":"high""#), "{logged}");
        let shared = crate::core::sync::lock(&session.extensions.context);
        assert_eq!(shared["thread"], json!("thread-1"));
        assert_eq!(shared["thinking"], json!("high"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_extension_command_parses_task_with_task_local_system() {
        let host = host_with_command_reply(
            "task-command",
            "task",
            r#"{"task":"do it","system":"task rules"}"#,
        );
        let session = test_session(host);
        assert_eq!(
            session.run_extension_command("task", ""),
            Ok(CommandOutcome::Task {
                prompt: "do it".into(),
                system: Some("task rules".into()),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_extension_command_action_wins_over_task() {
        let host = host_with_command_reply(
            "compact-command",
            "compact",
            r#"{"action":"compact","focus":"keep api","task":"ignored"}"#,
        );
        let session = test_session(host);
        assert_eq!(
            session.run_extension_command("compact", ""),
            Ok(CommandOutcome::Compact {
                focus: Some("keep api".into()),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_extension_command_parses_thinking_level() {
        let host = host_with_command_reply(
            "thinking-command",
            "thinking",
            r#"{"action":"thinking","level":"high"}"#,
        );
        let session = test_session(host);
        assert_eq!(
            session.run_extension_command("thinking", ""),
            Ok(CommandOutcome::Thinking {
                level: Some(Some("high".into())),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_extension_command_rejects_invalid_and_unknown_names() {
        let session = test_session(crate::agent::ext::Extensions::empty());
        assert!(
            session
                .run_extension_command("", "")
                .unwrap_err()
                .contains("must not be empty")
        );
        assert!(
            session
                .run_extension_command("/echo", "")
                .unwrap_err()
                .contains("leading '/'")
        );
        assert!(
            session
                .run_extension_command("has space", "")
                .unwrap_err()
                .contains("whitespace")
        );
        assert!(
            session
                .run_extension_command("missing", "")
                .unwrap_err()
                .contains("unknown extension command")
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_extension_command_is_blocked_by_an_unsatisfied_required_plugin() {
        let host = host_with_command_reply("echo-command", "echo", r#""ok""#);
        let mut session = test_session(host);
        let _ = session
            .extensions
            .mark_required(&["missing-required".to_string()], &[]);
        let err = session.run_extension_command("echo", "").unwrap_err();
        assert!(err.contains("missing-required"), "{err}");
        assert!(err.contains("not ready"), "{err}");
    }

    #[test]
    fn command_reply_text_keeps_strings_verbatim_and_pretty_prints_json() {
        let text = command_reply_text(&json!("model   m · 12 tokens\nsession 01"));
        assert_eq!(text, "model   m · 12 tokens\nsession 01");
        assert!(!text.contains("\\n"));
        assert_eq!(command_reply_text(&json!({"a": 1})), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn thinking_action_level_accepts_levels_and_requests_the_picker() {
        assert_eq!(
            thinking_action_level(&json!({"action":"thinking"})),
            Ok(None)
        );
        assert_eq!(
            thinking_action_level(&json!({"action":"thinking","level":"high"})),
            Ok(Some(Some("high".into())))
        );
        assert_eq!(
            thinking_action_level(&json!({"action":"thinking","level":"off"})),
            Ok(Some(None))
        );
        assert!(thinking_action_level(&json!({"action":"thinking","level":"extreme"})).is_err());
        assert!(thinking_action_level(&json!({"action":"thinking","level":3})).is_err());
    }

    #[test]
    fn parse_command_reply_filters_blank_task_system_and_compact_focus() {
        assert_eq!(
            parse_command_reply(&json!({"action":"compact","focus":"  "})),
            Ok(CommandOutcome::Compact { focus: None })
        );
        assert_eq!(
            parse_command_reply(&json!({"task":"do it","system":"  "})),
            Ok(CommandOutcome::Task {
                prompt: "do it".into(),
                system: None,
            })
        );
        assert_eq!(
            parse_command_reply(&json!({"task":"  ","system":"ignored"})),
            Ok(CommandOutcome::Text(
                "{\n  \"task\": \"  \",\n  \"system\": \"ignored\"\n}".into()
            ))
        );
    }
}
