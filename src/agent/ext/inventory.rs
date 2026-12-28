//! Read-only extension metadata, generated only for an explicit context subscriber.
use super::*;
use crate::agent::tools::DelegatedSurface;

/// Keep the potentially large inventory out of legacy full-context frames.
/// Borrow each value so the normal frame path never clones a full context.
pub(super) struct LegacyContext<'a>(pub &'a Value);

impl serde::Serialize for LegacyContext<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let Some(object) = self.0.as_object() else {
            return serde::Serialize::serialize(self.0, serializer);
        };
        let count = object.len() - usize::from(object.contains_key("extension_inventory"));
        let mut map = serializer.serialize_map(Some(count))?;
        for (key, value) in object {
            if key != "extension_inventory" {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

impl Extensions {
    pub(crate) fn wants_inventory_context(&self) -> bool {
        self.exts.iter().any(|ext| {
            crate::core::sync::lock(&ext.state)
                .as_ref()
                .is_ok_and(|state| {
                    state.context_fields.as_ref().is_some_and(|fields| {
                        fields.iter().any(|field| field == "extension_inventory")
                    })
                })
        })
    }

    pub(crate) fn inventory_context(
        &self,
        tools: &[Box<dyn Tool>],
        targets: &[String],
        restricted: bool,
        configured_disabled: Vec<String>,
    ) -> Value {
        let direct: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                tool.extension_identity().map(|(plugin, name)| {
                    json!({
                        "plugin": plugin, "tool": name, "exposed": tool.name(),
                    })
                })
            })
            .collect();
        let selection = json!({
            "direct": direct,
            "search": tools.iter().any(|tool| tool.delegated_surface() == Some(DelegatedSurface::Search)),
            "call": tools.iter().any(|tool| tool.delegated_surface() == Some(DelegatedSurface::Call)),
            "restricted": restricted,
            "targets": targets,
        });
        self.inventory_snapshot(selection, json!(configured_disabled))
    }

    fn inventory_snapshot(&self, selection: Value, configured_disabled: Value) -> Value {
        let direct: std::collections::HashMap<(&str, &str), &str> = selection["direct"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| {
                Some((
                    (tool["plugin"].as_str()?, tool["tool"].as_str()?),
                    tool["exposed"].as_str()?,
                ))
            })
            .collect();
        let targets: std::collections::HashSet<&str> = selection["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let access = |plugin: &str, name: &str, discovery: bool| {
            if discovery {
                let permitted = selection["restricted"] != true
                    || targets.contains(format!("{plugin}__{name}").as_str());
                json!({
                    "exposed": null,
                    "discoverable": permitted && selection["search"] == true,
                    "callable": permitted && selection["call"] == true,
                })
            } else {
                let exposed = direct.get(&(plugin, name)).copied();
                json!({"exposed": exposed, "discoverable": false, "callable": exposed.is_some()})
            }
        };
        let mut plugins = Vec::new();
        for ext in &self.exts {
            // Check process state without reviving it. Never hold the state
            // mutex while polling the connection (the reader also uses it).
            let dormant = ext.is_dormant();
            let alive = !dormant && ext.is_alive();
            let state = crate::core::sync::lock(&ext.state);
            let (phase, error) = if dormant {
                ("dormant", None)
            } else {
                match &*state {
                    Err(error) => (
                        "failed",
                        Some(crate::core::text::truncate_chars(error, 1024)),
                    ),
                    Ok(_) if !alive => {
                        ("stopped", Some("resident is no longer running".to_string()))
                    }
                    Ok(_) => ("ready", None),
                }
            };
            let discovery = ext.lazy.as_ref().is_some_and(|decl| decl.uses_discovery());
            let mut tools = Vec::new();
            let mut add_tool = |name: &str, tier: Tier, timeout: Option<u64>| {
                tools.push(json!({
                    "name": name, "tier": tier_label(tier), "timeout_secs": timeout,
                    "selection": access(&ext.name, name, discovery),
                }));
            };
            if let Some(decl) = &ext.lazy {
                for tool in &decl.tools {
                    add_tool(&tool.name, tool.tier, tool.timeout);
                }
            } else if let Ok(state) = &*state {
                for tool in &state.tools {
                    add_tool(
                        &tool.name,
                        tool.tier,
                        tool.timeout.map(|timeout| timeout.as_secs()),
                    );
                }
            }
            plugins.push(json!({
                "name": ext.name, "kind": "resident", "state": phase, "error": error,
                "required": ext.required.load(Ordering::Relaxed),
                "version": ext.version,
                "exposure": if discovery { "discovery" } else { "direct" },
                "startup": if ext.lazy.as_ref().is_some_and(|decl| !decl.starts_eagerly()) { "on_call" } else { "eager" },
                "tools": tools,
                "commands": state.as_ref().ok().map(|state| state.commands.len()).unwrap_or(0),
                "tool_timeout_secs": state.as_ref().ok().map(|state| state.tool_timeout.as_secs()),
            }));
        }
        for spec in &self.script_tools {
            let owner = if spec.owner.is_empty() {
                &spec.name
            } else {
                &spec.owner
            };
            let discovery = spec
                .manifest
                .as_ref()
                .is_some_and(|manifest| manifest.lazy.is_some());
            plugins.push(json!({
                "name": owner, "kind": "script", "state": "declared", "error": null,
                "version": spec.manifest.as_ref().and_then(|manifest| manifest.version.as_ref()),
                "exposure": if discovery { "discovery" } else { "direct" },
                "startup": "per_call", "commands": 0,
                "tools": [{"name": spec.name, "tier": tier_label(spec.tier), "timeout_secs": spec.timeout,
                           "selection": access(owner, &spec.name, discovery)}],
            }));
        }
        json!({
            "observed_at_ms": crate::core::db::now_ms(),
            "plugins": plugins, "selection": selection,
            "configured_disabled": configured_disabled,
        })
    }

    /// Refresh runtime observations at a tool gate, without rereading config
    /// or changing the session's resolved tool selection.
    pub(super) fn refresh_inventory_context(&self) {
        let previous = {
            let context = crate::core::sync::lock(&self.context);
            context.get("extension_inventory").map(|inventory| {
                (
                    inventory["selection"].clone(),
                    inventory["configured_disabled"].clone(),
                )
            })
        };
        let Some((selection, disabled)) = previous else {
            return;
        };
        let snapshot = self.inventory_snapshot(selection, disabled);
        crate::core::sync::lock(&self.context)["extension_inventory"] = snapshot;
    }
}
