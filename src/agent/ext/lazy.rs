//! The lazy catalog: statically declared pure-tool plugins reachable through
//! two generic tools, `extension_search` and `extension_call`.
//!
//! Nothing here starts a process. Discovery already parsed each sidecar
//! `lazy` declaration; this module joins those declarations with the
//! discovered resident or script behind them, answers searches from the
//! static text, and starts exactly the plugin a call names. The target gate
//! runs in the agent loop through [`Tool::delegated_call`], so per-tool
//! approval policies see the real tool name, tier and arguments before any
//! spawn.

use super::manifest::LazyTool;
use super::script::ScriptTool;
use super::*;

/// One statically declared tool and where its call goes.
pub(super) struct LazyEntry {
    /// the plugin's extension identity (directory name or file stem)
    pub plugin: String,
    /// the plugin-level blurb, if the manifest declared one
    pub plugin_description: String,
    pub tool: LazyTool,
    pub source: LazySource,
}

pub(super) enum LazySource {
    /// a resident that stays dormant until the first call
    Resident(Arc<Ext>),
    /// a manifest script tool: its `--- yak-tool:` header is the schema
    Script(Box<ExecToolSpec>),
}

pub(super) type Catalog = Arc<Vec<LazyEntry>>;

/// `(plugin, tool)` pairs a `--tools` selection permits. `None` means the
/// session passed no filter at all (or selected the dispatcher itself): the
/// catalog is unrestricted.
type Allowed = std::collections::HashSet<(String, String)>;

fn target_matches(entry: &LazyEntry, selected: &str) -> bool {
    selected == entry.tool.name
        || selected == entry.plugin
        || selected == format!("{}__{}", entry.plugin, entry.tool.name)
}

/// Derive the permitted target set. `restrict == false` is the explicit
/// catalog grant (`None`); when restricted, an empty set permits nothing —
/// that is the fail-closed shape when a selected target was removed by a
/// rebuild, never an accidental widening back to the whole catalog.
fn selection(catalog: &[LazyEntry], targets: &[String], restrict: bool) -> Option<Allowed> {
    if !restrict {
        return None;
    }
    let mut allowed = Allowed::new();
    for name in targets {
        for entry in catalog {
            if target_matches(entry, name) {
                allowed.insert((entry.plugin.clone(), entry.tool.name.clone()));
            }
        }
    }
    Some(allowed)
}

fn permits(allowed: &Mutex<Option<Allowed>>, entry: &LazyEntry) -> bool {
    match &*crate::core::sync::lock(allowed) {
        None => true,
        Some(set) => set.contains(&(entry.plugin.clone(), entry.tool.name.clone())),
    }
}

/// Per-response budget for search entries. Schemas are returned whole, so
/// the page shrinks instead of the shared text truncation cutting through a
/// JSON value; one entry that cannot fit on its own is a loud error. The
/// pagination footer rides on top (still well under the 50 KB tool cap).
const SEARCH_BUDGET_BYTES: usize = 32 * 1024;
const SEARCH_DEFAULT_LIMIT: usize = 8;
const SEARCH_MAX_LIMIT: usize = 25;

fn string_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(text)) => Ok(text),
        Some(other) => Err(format!(
            "extension_search \"{name}\" must be a string, got {other}"
        )),
    }
}

fn count_arg(args: &Value, name: &str, default: usize) -> Result<usize, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let Some(count) = value.as_u64() else {
                return Err(format!(
                    "extension_search \"{name}\" must be a non-negative integer, got {value}"
                ));
            };
            usize::try_from(count)
                .map_err(|_| format!("extension_search \"{name}\" is too large: {count}"))
        }
    }
}

/// One whole search hit: identity, descriptions and the complete compact
/// schema, never a partial JSON value.
fn render_entry(entry: &LazyEntry) -> String {
    let mut block = format!(
        "{}/{}  [{}]\n",
        entry.plugin,
        entry.tool.name,
        tier_label(entry.tool.tier)
    );
    if !entry.plugin_description.is_empty() {
        block.push_str(&format!("  plugin: {}\n", entry.plugin_description));
    }
    if !entry.tool.description.is_empty() {
        block.push_str(&format!("  {}\n", entry.tool.description));
    }
    let schema = serde_json::to_string(&entry.tool.schema).unwrap_or_else(|_| "{}".to_string());
    block.push_str(&format!("  parameters: {schema}\n"));
    block
}

/// Join discovery's static declarations into one catalog. Residents are
/// keyed by their `lazy.tools` list; script tools use their own header and
/// contribute a single entry.
pub(super) fn catalog(exts: &[Arc<Ext>], scripts: &[ExecToolSpec]) -> Vec<LazyEntry> {
    let mut out = Vec::new();
    for ext in exts {
        let Some(decl) = &ext.lazy else {
            continue;
        };
        for tool in &decl.tools {
            out.push(LazyEntry {
                plugin: ext.name.clone(),
                plugin_description: decl.description.clone(),
                tool: tool.clone(),
                source: LazySource::Resident(Arc::clone(ext)),
            });
        }
    }
    for spec in scripts {
        let Some(decl) = spec.manifest.as_ref().and_then(|m| m.lazy.as_ref()) else {
            continue;
        };
        out.push(LazyEntry {
            plugin: if spec.owner.is_empty() {
                spec.name.clone()
            } else {
                spec.owner.clone()
            },
            plugin_description: decl.description.clone(),
            tool: LazyTool {
                name: spec.name.clone(),
                description: spec.description.clone(),
                schema: spec.schema.clone(),
                tier: spec.tier,
                // a script's timeout lives in its own sidecar and is applied
                // by `ScriptTool`, which owns the spawn
                timeout: None,
            },
            source: LazySource::Script(Box::new(spec.clone())),
        });
    }
    out
}

/// Resolve the `(plugin, tool)` pair a dispatcher frame names, with an error
/// that tells the model what is available instead of guessing.
fn resolve<'a>(
    catalog: &'a [LazyEntry],
    plugin: &str,
    tool: &str,
) -> Result<&'a LazyEntry, String> {
    if plugin.is_empty() || tool.is_empty() {
        return Err(
            "extension_call needs \"plugin\" and \"tool\" strings; use extension_search to find them"
                .to_string(),
        );
    }
    let plugin_entries: Vec<&LazyEntry> = catalog.iter().filter(|e| e.plugin == plugin).collect();
    if plugin_entries.is_empty() {
        let mut plugins: Vec<&str> = catalog.iter().map(|e| e.plugin.as_str()).collect();
        plugins.sort_unstable();
        plugins.dedup();
        return Err(format!(
            "unknown lazy plugin '{plugin}' (available: {}); use extension_search",
            plugins.join(", ")
        ));
    }
    match plugin_entries.iter().find(|e| e.tool.name == tool) {
        Some(entry) => Ok(entry),
        None => {
            let tools: Vec<&str> = plugin_entries
                .iter()
                .map(|e| e.tool.name.as_str())
                .collect();
            Err(format!(
                "lazy plugin '{plugin}' has no tool '{tool}' (tools: {})",
                tools.join(", ")
            ))
        }
    }
}

/// The catalog's argument object: the dispatch pair plus the target's own
/// arguments, which are validated against the selected static schema.
fn call_arguments(args: &Value) -> Result<(&str, &str, Value), String> {
    let plugin = args
        .get("plugin")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tool = args.get("tool").and_then(Value::as_str).unwrap_or_default();
    let target = args.get("args").cloned().unwrap_or_else(|| json!({}));
    if !target.is_object() {
        return Err("extension_call \"args\" must be an object".to_string());
    }
    Ok((plugin, tool, target))
}

/// Publish target arguments back into the dispatcher frame's `args` slot.
/// The identity lives in `plugin`/`tool` and is never touched, so a gate
/// rewrite cannot redirect the call to a different tool.
fn apply_target(outer: &mut Value, arguments: Value) {
    if let Some(object) = outer.as_object_mut() {
        object.insert("args".to_string(), arguments);
    }
}

pub(super) struct LazySearchTool {
    pub catalog: Catalog,
    pub exposed: String,
    pub allowed: Mutex<Option<Allowed>>,
}

impl Tool for LazySearchTool {
    fn name(&self) -> &str {
        &self.exposed
    }
    fn tier(&self) -> Tier {
        Tier::Read
    }
    fn delegated_surface(&self) -> Option<crate::agent::tools::DelegatedSurface> {
        Some(crate::agent::tools::DelegatedSurface::Search)
    }
    fn select_delegated(&self, targets: &[String], restrict: bool) {
        *crate::core::sync::lock(&self.allowed) = selection(&self.catalog, targets, restrict);
    }
    fn description(&self) -> &str {
        "search statically declared lazy extension tools by name or purpose, without starting their plugins; returns each match's schema for extension_call"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "case-insensitive words matched against plugin name, tool name and descriptions; empty matches the whole catalog"
                },
                "limit": {
                    "type": "integer",
                    "description": "page size, 1-25 (default 8)"
                },
                "offset": {
                    "type": "integer",
                    "description": "0-based match offset for paging through results larger than one page (default 0)"
                }
            },
            "required": []
        })
    }
    fn preview(&self, args: &Value) -> String {
        crate::agent::tools::args_preview(&self.exposed, args)
    }
    fn execute(
        &self,
        args: &Value,
        _cwd: &Path,
        _log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        let query = match string_arg(args, "query") {
            Ok(query) => query.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let limit = match count_arg(args, "limit", SEARCH_DEFAULT_LIMIT) {
            Ok(limit) => limit,
            Err(e) => return ToolOutput::err(e),
        };
        if !(1..=SEARCH_MAX_LIMIT).contains(&limit) {
            return ToolOutput::err(format!(
                "extension_search \"limit\" must be between 1 and {SEARCH_MAX_LIMIT}, got {limit}"
            ));
        }
        let offset = match count_arg(args, "offset", 0) {
            Ok(offset) => offset,
            Err(e) => return ToolOutput::err(e),
        };
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        let matched: Vec<&LazyEntry> = self
            .catalog
            .iter()
            .filter(|entry| {
                if !permits(&self.allowed, entry) {
                    return false;
                }
                let haystack = format!(
                    "{} {} {} {}",
                    entry.plugin, entry.tool.name, entry.tool.description, entry.plugin_description
                )
                .to_lowercase();
                terms.iter().all(|term| haystack.contains(term))
            })
            .collect();
        if matched.is_empty() {
            let mut plugins: Vec<&str> = self
                .catalog
                .iter()
                .filter(|entry| permits(&self.allowed, entry))
                .map(|e| e.plugin.as_str())
                .collect();
            plugins.sort_unstable();
            plugins.dedup();
            return ToolOutput::ok(format!(
                "no lazy extension tools match {query:?}\nlazy plugins: {}",
                plugins.join(", ")
            ));
        }
        let total = matched.len();
        if offset >= total {
            return ToolOutput::ok(format!(
                "offset {offset} is past the {total} matching lazy extension tools; start again at offset 0 or refine the query"
            ));
        }
        let mut out = String::new();
        let mut index = offset;
        while index < total && index - offset < limit {
            let block = render_entry(matched[index]);
            if block.len() > SEARCH_BUDGET_BYTES {
                return ToolOutput::err(format!(
                    "the schema for '{}/{}' is {} bytes and does not fit the {} byte extension_search budget; trim the manifest's \"parameters\"",
                    matched[index].plugin,
                    matched[index].tool.name,
                    block.len(),
                    SEARCH_BUDGET_BYTES
                ));
            }
            let separator = usize::from(!out.is_empty());
            if out.len() + separator + block.len() > SEARCH_BUDGET_BYTES {
                break;
            }
            if separator == 1 {
                out.push('\n');
            }
            out.push_str(&block);
            index += 1;
        }
        if index < total {
            out.push_str(&format!(
                "\n[matches {}-{} of {total}; next_offset: {index}]\n",
                offset + 1,
                index
            ));
        } else {
            out.push_str(&format!(
                "\n[matches {}-{} of {total}; end of results]\n",
                offset + 1,
                index
            ));
        }
        out.push_str(
            "call with extension_call: {\"plugin\": \"...\", \"tool\": \"...\", \"args\": {...}}",
        );
        ToolOutput::ok(out)
    }
}

pub(super) struct LazyCallTool {
    pub catalog: Catalog,
    pub exposed: String,
    pub allowed: Mutex<Option<Allowed>>,
}

impl Tool for LazyCallTool {
    fn name(&self) -> &str {
        &self.exposed
    }
    /// Always exec: the dispatcher runs a process-shaped call. A target's
    /// declared lower tier cannot lower this one, so an approval mode that
    /// asks on exec asks here too.
    fn tier(&self) -> Tier {
        Tier::Exec
    }
    fn delegated_surface(&self) -> Option<crate::agent::tools::DelegatedSurface> {
        Some(crate::agent::tools::DelegatedSurface::Call)
    }
    fn select_delegated(&self, targets: &[String], restrict: bool) {
        *crate::core::sync::lock(&self.allowed) = selection(&self.catalog, targets, restrict);
    }
    fn description(&self) -> &str {
        "call a statically declared lazy extension tool; starts its plugin on first use (exec-tier)"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plugin": {
                    "type": "string",
                    "description": "the lazy plugin's extension name, as extension_search reports it"
                },
                "tool": {
                    "type": "string",
                    "description": "the target tool's wire name"
                },
                "args": {
                    "type": "object",
                    "description": "the target tool's arguments, validated against the schema extension_search returns"
                }
            },
            "required": ["plugin", "tool"]
        })
    }
    fn preview(&self, args: &Value) -> String {
        crate::agent::tools::args_preview(&self.exposed, args)
    }
    /// The agent loop re-gates the real target with these fields before
    /// spawning anything.
    fn delegated_call(
        &self,
        args: &Value,
    ) -> Result<Option<crate::agent::tools::DelegatedCall>, String> {
        let (plugin, tool, arguments) = call_arguments(args)?;
        // an unknown target is not a policy decision: no approval gate can
        // inspect a tool that does not exist
        let entry = resolve(&self.catalog, plugin, tool)?;
        if !permits(&self.allowed, entry) {
            return Err(format!(
                "'{}/{}' is not enabled by --tools",
                entry.plugin, entry.tool.name
            ));
        }
        Ok(Some(crate::agent::tools::DelegatedCall {
            name: entry.tool.name.clone(),
            tier: entry.tool.tier,
            arguments,
            parameters: entry.tool.schema.clone(),
            apply: apply_target,
        }))
    }
    fn execute(
        &self,
        args: &Value,
        cwd: &Path,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        self.run(args, None, cwd, log)
    }
    fn execute_call(
        &self,
        call: &crate::providers::ToolCall,
        cwd: &Path,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        self.run(&call.arguments, Some(call.id.as_str()), cwd, log)
    }
}

impl LazyCallTool {
    fn run(
        &self,
        args: &Value,
        call_id: Option<&str>,
        cwd: &Path,
        log: &mut dyn FnMut(crate::agent::tools::ToolProgress),
    ) -> ToolOutput {
        let (plugin, tool, mut arguments) = match call_arguments(args) {
            Ok(parts) => parts,
            Err(e) => return ToolOutput::err_kind(crate::providers::ToolError::Denied, e),
        };
        let entry = match resolve(&self.catalog, plugin, tool) {
            Ok(entry) => entry,
            Err(e) => return ToolOutput::err_kind(crate::providers::ToolError::Denied, e),
        };
        if !permits(&self.allowed, entry) {
            return ToolOutput::err_kind(
                crate::providers::ToolError::Denied,
                format!(
                    "'{}/{}' is not enabled by --tools",
                    entry.plugin, entry.tool.name
                ),
            );
        }
        // validate before a spawn: a malformed call must cost nothing but
        // the error, and the static schema is the contract the plugin was
        // declared with
        if let Err(e) = crate::agent::tools::validate(&entry.tool.schema, &mut arguments) {
            return ToolOutput::err_kind(
                crate::providers::ToolError::Denied,
                format!(
                    "invalid arguments for '{}/{}': {e}",
                    entry.plugin, entry.tool.name
                ),
            );
        }
        match &entry.source {
            LazySource::Resident(ext) => {
                let timeout = entry.tool.timeout.map(std::time::Duration::from_secs);
                match ext.call_tool(&entry.tool.name, &arguments, call_id, timeout, log) {
                    Ok(reply) => ToolOutput::ok(crate::agent::tools::extension_output(
                        &reply.text,
                        &entry.tool.name,
                    ))
                    .with_attachments(reply.attachments),
                    Err(e) => ToolOutput::err_kind(crate::providers::ToolError::Failed, e),
                }
            }
            LazySource::Script(spec) => {
                let script = ScriptTool {
                    spec: (**spec).clone(),
                    description: spec.description.clone(),
                    exposed: spec.name.clone(),
                };
                script.execute(&arguments, cwd, log)
            }
        }
    }
}
