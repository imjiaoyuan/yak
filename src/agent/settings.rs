//! `[agent]` settings from config.json.

use crate::agent::compact::{CompactBuffer, CompactConfig};
use crate::providers::CacheTtl;

/// `[agent]` settings from config.json — everything optional, defaults live
/// next to their consumers. CLI flags override whatever is set here.
#[derive(Default)]
pub struct AgentSettings {
    /// explicit auto-compaction trigger in tokens; a known window anchors
    /// the trigger at `window - reserve` unless this tightens it
    pub compact_at_tokens: Option<u64>,
    /// reserve below a known window (`agent.compact_buffer`): token count or
    /// percentage string; `None` uses the 15%/16k default
    pub compact_buffer: Option<CompactBuffer>,
    /// precompute automatic compaction summaries in the background
    /// (`agent.background_compaction`, default true)
    pub background_compaction: Option<bool>,
    pub keep_recent_tokens: Option<u64>,
    /// ceiling on one serialized request body, in bytes; a gateway in front of
    /// the model may refuse far less than the provider documents, and the
    /// refusal that comes back names nothing usable
    pub max_request_bytes: Option<usize>,
    /// how long a provider should hold this conversation's prompt-cache
    /// entries, as the file spells it (`5m` or `1h`); `cache_ttl()` is the
    /// typed read and `load` refuses a spelling neither of them knows
    pub cache_ttl: Option<String>,
    /// `models.thinking` off the same bytes: `settings::load` reads this
    /// file once, and the agent entry then never re-reads it for the
    /// stored reasoning level
    pub default_thinking: Option<String>,
    /// hard cap on model rounds per run (`agent.max_rounds`); None keeps the
    /// built-in 500-round cap. The flag `--max-rounds` overrides it
    pub max_rounds: Option<usize>,
    /// hard cap on the cumulative input+output tokens one run may spend
    /// (`agent.max_tokens`); None = no token budget
    pub max_tokens: Option<u64>,
    /// configuration problems collected while parsing, reported by
    /// `validate` so a wrong type or a zero cap fails loudly at load instead
    /// of silently falling back to the default
    problems: Vec<String>,
}

impl AgentSettings {
    /// The configured prompt-cache lifetime. Everything reaching the wire goes
    /// through here, so the one place that knows how the file spells a
    /// lifetime is `CacheTtl::parse` — which `load` already consulted, and
    /// which a caller bypassing `load` cannot turn into a lifetime nobody
    /// asked for.
    pub fn cache_ttl(&self) -> Option<CacheTtl> {
        self.cache_ttl.as_deref().and_then(CacheTtl::parse)
    }

    /// Compaction limits for a run. `compact_at_tokens` (`None` =
    /// unconfigured) is only ever a tightening cap on the window-anchored
    /// `window - reserve` trigger, never a fallback invented when the window
    /// is unknown (the compaction module). `keep_recent_tokens` is the
    /// dropped-prefix floor.
    pub fn compact_config(&self) -> CompactConfig {
        CompactConfig {
            trigger_tokens: self.compact_at_tokens,
            keep_recent_tokens: self.keep_recent_tokens.unwrap_or(20_000),
            buffer: self.compact_buffer,
            background: self.background_compaction.unwrap_or(true),
        }
    }
}

/// Load the `[agent]` section of config.json. A missing file (or a missing
/// `agent` object) yields defaults; an unreadable or unparsable file fails
/// loudly — the same file, the same rules as `core::config::load`.
pub fn load() -> AgentSettings {
    let settings = from_value(&crate::core::config::read_root_or_die());
    if let Err(error) = settings.validate() {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
    settings
}

impl AgentSettings {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if let Some(problem) = self.problems.first() {
            return Err(problem.clone());
        }
        // a lifetime no provider knows is a typo, and the request it shapes looks
        // exactly like one that asked for nothing: refuse it here, where the file
        // is read, rather than quietly caching for five minutes
        if let Some(ttl) = self.cache_ttl.as_deref()
            && CacheTtl::parse(ttl).is_none()
        {
            return Err(format!("agent.cache_ttl is '{ttl}' (5m or 1h)"));
        }
        Ok(())
    }
}

#[cfg(test)]
pub fn parse(raw: &str) -> AgentSettings {
    from_value(&serde_json::from_str(raw).unwrap_or(serde_json::Value::Null))
}

/// A positive integer cap under `agent`; absent stays None, and a wrong
/// type or a zero is a recorded problem (load refuses it out loud).
fn positive_cap(agent: &serde_json::Value, key: &str, problems: &mut Vec<String>) -> Option<u64> {
    match agent.get(key) {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match value.as_u64() {
            Some(n) if n > 0 => Some(n),
            _ => {
                problems.push(format!("agent.{key} must be a positive integer"));
                None
            }
        },
    }
}

pub(crate) fn from_value(value: &serde_json::Value) -> AgentSettings {
    // `models.thinking` lives at the top level, not under `[agent]`: read it
    // before the early return so a config without an `agent` section still
    // keeps its configured default effort.
    let mut s = AgentSettings {
        default_thinking: value
            .get("models")
            .and_then(|m| m.get("thinking"))
            .and_then(|t| t.as_str())
            .map(str::to_string),
        ..AgentSettings::default()
    };
    let Some(agent) = value.get("agent") else {
        return s;
    };
    s.compact_at_tokens = agent.get("compact_at_tokens").and_then(|v| v.as_u64());
    s.keep_recent_tokens = agent.get("keep_recent_tokens").and_then(|v| v.as_u64());
    if let Some(value) = agent.get("compact_buffer")
        && !value.is_null()
    {
        match CompactBuffer::from_value(value) {
            Ok(buffer) => s.compact_buffer = Some(buffer),
            Err(e) => s.problems.push(format!("agent.compact_buffer {e}")),
        }
    }
    if let Some(value) = agent.get("background_compaction")
        && !value.is_null()
    {
        match value.as_bool() {
            Some(enabled) => s.background_compaction = Some(enabled),
            None => s
                .problems
                .push("agent.background_compaction must be a boolean".to_string()),
        }
    }
    s.max_request_bytes = agent
        .get("max_request_bytes")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    s.cache_ttl = agent
        .get("cache_ttl")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    s.max_rounds =
        positive_cap(agent, "max_rounds", &mut s.problems).map(|n| match usize::try_from(n) {
            Ok(n) => n,
            Err(_) => {
                s.problems.push(format!(
                    "agent.max_rounds {n} is too large for this platform"
                ));
                500
            }
        });
    s.max_tokens = positive_cap(agent, "max_tokens", &mut s.problems);
    s
}

#[cfg(test)]
mod agent_settings_tests {
    use super::*;

    #[test]
    fn a_thinking_default_is_read_without_an_agent_section() {
        let s = parse(r#"{"models": {"default": "a/b", "thinking": "high"}}"#);
        assert_eq!(s.default_thinking.as_deref(), Some("high"));
    }

    /// The ceiling is a gateway property: absent unless configured.
    #[test]
    fn a_request_ceiling_comes_from_the_agent_section() {
        assert_eq!(parse("{}").max_request_bytes, None);
        let s = parse(r#"{"agent": {"max_request_bytes": 8000000}}"#);
        assert_eq!(s.max_request_bytes, Some(8_000_000));
    }

    /// The prompt-cache lifetime is absent unless configured — the provider's
    /// own default is then what applies, and the request says nothing about it.
    #[test]
    fn a_cache_ttl_comes_from_the_agent_section() {
        assert_eq!(parse("{}").cache_ttl(), None);
        assert_eq!(
            parse(r#"{"agent": {"cache_ttl": "1h"}}"#).cache_ttl(),
            Some(CacheTtl::Hour)
        );
        // naming the provider's own five minutes is still saying nothing
        assert_eq!(
            parse(r#"{"agent": {"cache_ttl": "5m"}}"#).cache_ttl(),
            Some(CacheTtl::Default)
        );
        // anything else parses to nothing, which `load` refuses out loud
        assert_eq!(
            parse(r#"{"agent": {"cache_ttl": "60m"}}"#).cache_ttl(),
            None
        );
        // only the long entry reaches the wire as a field
        assert_eq!(CacheTtl::Hour.field(), Some("1h"));
        assert_eq!(CacheTtl::Default.field(), None);
    }

    /// The run caps are opt-in: absent means the built-in 500-round cap and
    /// no token budget; zero or a wrong type is refused at load, never
    /// silently treated as unset.
    #[test]
    fn run_caps_come_from_the_agent_section_and_refuse_zero_or_wrong_types() {
        let s = parse(r#"{"agent": {"max_rounds": 12, "max_tokens": 250000}}"#);
        assert_eq!(s.max_rounds, Some(12));
        assert_eq!(s.max_tokens, Some(250_000));
        assert!(s.validate().is_ok());
        let empty = parse("{}");
        assert_eq!(empty.max_rounds, None);
        assert_eq!(empty.max_tokens, None);
        for raw in [
            r#"{"agent": {"max_rounds": 0}}"#,
            r#"{"agent": {"max_rounds": "12"}}"#,
            r#"{"agent": {"max_rounds": -1}}"#,
            r#"{"agent": {"max_tokens": 0}}"#,
            r#"{"agent": {"max_tokens": 1.5}}"#,
            r#"{"agent": {"max_tokens": "lots"}}"#,
        ] {
            let err = parse(raw).validate().unwrap_err();
            assert!(err.contains("positive integer"), "{raw} -> {err}");
        }
    }

    #[test]
    fn parses_agent_object() {
        let raw = r#"{
  "providers": {
    "mock": {
      "kind": "openai-compat",
      "base_url": "http://x/v1",
      "models": ["m1"]
    }
  },
  "agent": {
    "compact_at_tokens": 250000,
    "keep_recent_tokens": 100,
    "tools": {"bash": "prompt"}
  }
}"#;
        let s = parse(raw);
        assert_eq!(s.compact_at_tokens, Some(250_000));
        assert_eq!(s.keep_recent_tokens, Some(100));
    }

    #[test]
    fn compact_buffer_accepts_tokens_or_percent_and_rejects_bad_values() {
        let tokens = parse(r#"{"agent": {"compact_buffer": 20000}}"#);
        assert_eq!(tokens.compact_buffer, Some(CompactBuffer::Tokens(20_000)));
        let percent = parse(r#"{"agent": {"compact_buffer": "15%"}}"#);
        assert_eq!(percent.compact_buffer, Some(CompactBuffer::Percent(1500)));
        assert!(percent.validate().is_ok());
        assert!(percent.compact_config().background);
        let no_background = parse(r#"{"agent": {"background_compaction": false}}"#);
        assert!(!no_background.compact_config().background);
        assert!(
            parse(r#"{"agent": {"background_compaction": "yes"}}"#)
                .validate()
                .is_err()
        );
        let bad = parse(r#"{"agent": {"compact_buffer": "150%"}}"#);
        assert!(bad.compact_at_tokens.is_none());
        assert!(bad.validate().unwrap_err().contains("compact_buffer"));
    }

    #[test]
    fn missing_or_invalid_returns_defaults() {
        assert!(
            parse(r#"{"providers": {"x": {"kind": "openai-compat"}}}"#)
                .compact_at_tokens
                .is_none()
        );
        assert!(parse("not json {{{").compact_at_tokens.is_none());
    }
}
