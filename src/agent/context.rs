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

pub fn measure(
    system: Option<&str>,
    tools: &[ToolDef],
    history: &[Msg],
    marker: Option<(usize, Usage)>,
    window: Option<u64>,
    config: &CompactConfig,
) -> ContextStats {
    let breakdown = Breakdown {
        system: system.map(|s| compact::text_tokens(s) + 16).unwrap_or(0),
        tools: tools
            .iter()
            .map(|tool| {
                compact::text_tokens(&tool.name)
                    + compact::text_tokens(&tool.description)
                    + compact::text_tokens(&tool.parameters.to_string())
                    + 16
            })
            .sum(),
        messages: compact::estimate_tokens(history, None),
    };
    // one full history scan builds the breakdown; the calibrated total needs
    // only the tail the provider's report did not cover, priced from the same
    // history without a second pass over the covered prefix
    let tokens = match marker {
        Some((covered, usage)) => {
            let covered = covered.min(history.len());
            usage
                .input
                .saturating_add(usage.output)
                .saturating_add(compact::estimate_tokens(&history[covered..], None))
        }
        None => breakdown.system + breakdown.tools + breakdown.messages,
    };
    let trigger = compact::effective_trigger(config.trigger_tokens, window);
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
        unpriced_attachments: history
            .iter()
            .map(|msg| match msg {
                Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => attachments
                    .iter()
                    .filter(|a| !a.base64_data.is_empty())
                    .count(),
                _ => 0,
            })
            .sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
