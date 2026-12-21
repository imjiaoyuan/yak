//! Context occupancy, separate from cumulative billing and compaction policy.

use crate::agent::compact::{self, CompactConfig};
use crate::core::http::Usage;
use crate::providers::{Msg, ToolDef};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Breakdown {
    pub system: u64,
    pub tools: u64,
    pub messages: u64,
}

#[derive(Debug, Serialize)]
pub struct ContextStats {
    pub tokens: u64,
    pub window: Option<u64>,
    pub percent: Option<f64>,
    pub remaining: Option<u64>,
    pub compact_at: Option<u64>,
    pub source: &'static str,
    /// Always heuristic, not a decomposition of the provider's usage report.
    pub breakdown: Breakdown,
    /// The heuristic does not price image, document or audio payloads.
    pub unpriced_attachments: usize,
}

pub(crate) fn system_tokens(system: Option<&str>) -> u64 {
    system.map(|s| compact::text_tokens(s) + 16).unwrap_or(0)
}

fn tool_def_tokens(tools: &[ToolDef]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            compact::text_tokens(&tool.name)
                + compact::text_tokens(&tool.description)
                + compact::json_tokens(&tool.parameters)
                + 16
        })
        .sum()
}

/// Heuristic request head cost (system prompt plus tool schemas) for pricing
/// an upcoming request that has no provider usage sample yet.
pub(crate) fn request_overhead(system: Option<&str>, tools: &[ToolDef]) -> u64 {
    system_tokens(system).saturating_add(tool_def_tokens(tools))
}

fn registry_tool_tokens(tools: &[Box<dyn crate::agent::tools::Tool>]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            compact::text_tokens(tool.name())
                + compact::text_tokens(tool.description())
                + compact::json_tokens(&tool.parameters())
                + 16
        })
        .sum()
}

/// The same request-head heuristic over the live tool registry.
pub(crate) fn request_overhead_registry(
    system: Option<&str>,
    tools: &[Box<dyn crate::agent::tools::Tool>],
) -> u64 {
    system_tokens(system).saturating_add(registry_tool_tokens(tools))
}

#[cfg(test)]
pub fn measure(
    system: Option<&str>,
    tools: &[ToolDef],
    history: &[Msg],
    marker: Option<(usize, Usage)>,
    window: Option<u64>,
    config: &CompactConfig,
) -> ContextStats {
    measure_parts(
        system,
        tool_def_tokens(tools),
        history,
        marker,
        window,
        config,
    )
}

/// The same measurement over the live registry, without cloning each tool's
/// name, description and schema into a temporary [`ToolDef`] list.
pub(crate) fn measure_registry(
    system: Option<&str>,
    tools: &[Box<dyn crate::agent::tools::Tool>],
    history: &[Msg],
    marker: Option<(usize, Usage)>,
    window: Option<u64>,
    config: &CompactConfig,
) -> ContextStats {
    let tool_tokens = registry_tool_tokens(tools);
    measure_parts(system, tool_tokens, history, marker, window, config)
}

fn measure_parts(
    system: Option<&str>,
    tool_tokens: u64,
    history: &[Msg],
    marker: Option<(usize, Usage)>,
    window: Option<u64>,
    config: &CompactConfig,
) -> ContextStats {
    let covered = marker.map(|(covered, _)| covered.min(history.len()));
    let mut messages = 0u64;
    let mut trailing = 0u64;
    let mut unpriced_attachments = 0usize;
    for (i, msg) in history.iter().enumerate() {
        let cost = compact::msg_tokens(msg);
        messages += cost;
        if covered.is_some_and(|covered| i >= covered) {
            trailing += cost;
        }
        unpriced_attachments += match msg {
            Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => attachments
                .iter()
                .filter(|a| !a.base64_data.is_empty())
                .count(),
            _ => 0,
        };
    }
    let breakdown = Breakdown {
        system: system_tokens(system),
        tools: tool_tokens,
        messages,
    };
    let tokens = match marker {
        Some((_, usage)) => usage
            .input
            .saturating_add(usage.output)
            .saturating_add(trailing),
        None => breakdown.system + breakdown.tools + breakdown.messages,
    };
    let trigger = config.effective_trigger(window);
    ContextStats {
        tokens,
        window,
        percent: window
            .filter(|w| *w > 0)
            .map(|w| tokens as f64 / w as f64 * 100.0),
        remaining: window.map(|w| w.saturating_sub(tokens)),
        compact_at: (trigger > 0).then_some(trigger),
        source: if marker.is_some() {
            "provider_calibrated"
        } else {
            "estimated"
        },
        breakdown,
        unpriced_attachments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_overhead_matches_the_estimated_breakdown() {
        let tools = [crate::providers::testutil::tool_def()];
        let stats = measure(
            Some("system"),
            &tools,
            &[],
            None,
            None,
            &CompactConfig::default(),
        );
        assert_eq!(
            request_overhead(Some("system"), &tools),
            stats.breakdown.system + stats.breakdown.tools
        );
    }

    #[test]
    fn cold_estimate_includes_system_and_tool_schemas() {
        let stats = measure(
            Some("system"),
            &[crate::providers::testutil::tool_def()],
            &[Msg::user("hello")],
            None,
            Some(100_000),
            &CompactConfig::default(),
        );
        assert!(stats.breakdown.system > 0);
        assert!(stats.breakdown.tools > 0);
        assert_eq!(
            stats.tokens,
            stats.breakdown.system + stats.breakdown.tools + stats.breakdown.messages
        );
        assert_eq!(stats.compact_at, Some(100_000 - compact::RESERVE_TOKENS));
        assert_eq!(stats.remaining, Some(100_000 - stats.tokens));
        assert_eq!(stats.source, "estimated");
    }

    #[test]
    fn calibrated_estimate_counts_usage_once_and_prices_only_the_tail() {
        let usage = Usage {
            input: 1000,
            output: 30,
            cached: 900,
            cached_write: 80,
        };
        let history = [Msg::user("covered"), Msg::user("new tool result")];
        let stats = measure(
            Some("system"),
            &[],
            &history,
            Some((1, usage)),
            Some(1000),
            &CompactConfig::default(),
        );
        assert_eq!(
            stats.tokens,
            1030 + compact::estimate_tokens(&history[1..], None)
        );
        assert_eq!(
            stats.breakdown.messages,
            compact::estimate_tokens(&history, None)
        );
        assert_eq!(stats.source, "provider_calibrated");
        assert!(stats.percent.unwrap() > 100.0);
        assert_eq!(stats.remaining, Some(0));
    }

    #[test]
    fn heuristic_reports_payloads_it_cannot_price() {
        let history = [serde_json::from_value(serde_json::json!({
            "role": "user", "text": "image", "attachments": [
                {"mime_type": "image/png", "base64_data": "AAAA"},
                {"mime_type": "image/png", "path": "old.png"}
            ]
        }))
        .unwrap()];
        let stats = measure(None, &[], &history, None, None, &CompactConfig::default());
        assert_eq!(stats.unpriced_attachments, 1);
    }

    #[test]
    fn unknown_window_never_invents_a_capacity_or_trigger() {
        let stats = measure(None, &[], &[], None, None, &CompactConfig::default());
        assert_eq!(stats.window, None);
        assert_eq!(stats.percent, None);
        assert_eq!(stats.remaining, None);
        assert_eq!(stats.compact_at, None);
    }

    #[test]
    fn disabled_compaction_keeps_the_window_visible() {
        let stats = measure(
            None,
            &[],
            &[],
            None,
            Some(100_000),
            &CompactConfig {
                trigger_tokens: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(stats.window, Some(100_000));
        assert_eq!(stats.compact_at, None);
    }

    #[test]
    #[ignore = "manual context-measure benchmark"]
    fn benchmark_context_measure() {
        use std::hint::black_box;
        use std::time::Instant;
        let tools: Vec<ToolDef> = (0..80)
            .map(|i| ToolDef {
                name: format!("tool_{i}"),
                description: "A tool with a moderately sized description for context accounting".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Path to read"},
                        "offset": {"type": "integer", "description": "Line number to start reading from"},
                        "limit": {"type": "integer", "description": "Maximum number of lines to read"},
                        "options": {"type": "object", "properties": {
                            "recursive": {"type": "boolean"},
                            "pattern": {"type": "string"}
                        }}
                    },
                    "required": ["path"]
                }),
            })
            .collect();
        let history: Vec<_> = (0..1_200)
            .map(|i| Msg::user(format!("turn {i} {}", "x".repeat(400))))
            .collect();
        let marker = Some((
            1_200,
            Usage {
                input: 300_000,
                output: 0,
                cached: 0,
                cached_write: 0,
            },
        ));
        let mut samples = Vec::new();
        for _ in 0..30 {
            let started = Instant::now();
            black_box(measure(
                Some("system prompt"),
                black_box(&tools),
                black_box(&history),
                marker,
                Some(400_000),
                &CompactConfig::default(),
            ));
            samples.push(started.elapsed());
        }
        samples.sort_unstable();
        println!("context measure, 80 tools/1200 msgs: p50={:?}", samples[15]);
    }
}
