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
type Allowed = std::collections::HashMap<String, std::collections::HashSet<String>>;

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
                allowed
                    .entry(entry.plugin.clone())
                    .or_default()
                    .insert(entry.tool.name.clone());
            }
        }
    }
    Some(allowed)
}

fn permits(allowed: &Mutex<Option<Allowed>>, entry: &LazyEntry) -> bool {
    match &*crate::core::sync::lock(allowed) {
        None => true,
        Some(set) => set
            .get(&entry.plugin)
            .is_some_and(|tools| tools.contains(&entry.tool.name)),
    }
}

/// Per-response budget for search entries. Schemas are returned whole, so
/// the page shrinks instead of the shared text truncation cutting through a
/// JSON value; one entry that cannot fit on its own is a loud error. The
/// pagination footer rides on top (still well under the 50 KB tool cap).
const SEARCH_BUDGET_BYTES: usize = 32 * 1024;
const SEARCH_DEFAULT_LIMIT: usize = 8;
const SEARCH_MAX_LIMIT: usize = 25;
/// Names shown in an unknown-target or no-match diagnostic before the total
/// count and a query/pagination hint take over.
const ERROR_SAMPLE_NAMES: usize = 8;

fn sampled_names(names: &[&str]) -> String {
    let shown = &names[..names.len().min(ERROR_SAMPLE_NAMES)];
    let mut out = shown.join(", ");
    let remaining = names.len() - shown.len();
    if remaining > 0 {
        out.push_str(&format!(", and {remaining} more"));
    }
    out
}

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

/// `detail` is an explicit opt-in: absent or `"full"` keeps the historical
/// one-call complete-schema response; `"summary"` returns compact discovery
/// lines that the model can expand by searching the exact identity again.
fn summary_arg(args: &Value) -> Result<bool, String> {
    match args.get("detail") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::String(text)) if text == "full" => Ok(false),
        Some(Value::String(text)) if text == "summary" => Ok(true),
        Some(Value::String(text)) => Err(format!(
            "extension_search \"detail\" must be \"full\" or \"summary\", got {text:?}"
        )),
        Some(other) => Err(format!(
            "extension_search \"detail\" must be a string, got {other}"
        )),
    }
}

fn matches_identity(query_lower: &str, plugin_lower: &str, tool_lower: &str) -> bool {
    query_lower == tool_lower
        || query_lower
            .strip_prefix(plugin_lower)
            .and_then(|rest| rest.strip_prefix('/').or_else(|| rest.strip_prefix("__")))
            == Some(tool_lower)
}

/// Exact tool identity first, then exact plugin name, then everything else;
/// the stable sort keeps declaration order inside each tier.
fn query_rank(entry: &LazyEntry, query_lower: &str) -> u8 {
    if query_lower.is_empty() && !entry.plugin.is_empty() && !entry.tool.name.is_empty() {
        return 2;
    }
    let plugin = entry.plugin.to_lowercase();
    let tool = entry.tool.name.to_lowercase();
    if matches_identity(query_lower, &plugin, &tool) {
        0
    } else if query_lower == plugin {
        1
    } else {
        2
    }
}

/// Count matching terms before weighting their best field. Ties retain
/// catalog order, including empty-query browsing.
fn relevance(entry: &LazyEntry, terms: &[&str]) -> (usize, usize) {
    let name = entry.tool.name.to_lowercase();
    let plugin = entry.plugin.to_lowercase();
    let keywords = entry
        .tool
        .keywords
        .iter()
        .map(|s| s.to_lowercase())
        .collect::<Vec<_>>();
    let description =
        format!("{} {}", entry.tool.description, entry.plugin_description).to_lowercase();
    let identity = format!("{plugin}/{name} {plugin}__{name}");
    let mut matched = 0;
    let mut score = 0;
    for term in terms {
        let weight = if name.contains(term) {
            8
        } else if keywords.iter().any(|keyword| keyword.contains(term)) {
            6
        } else if plugin.contains(term) || identity.contains(term) {
            4
        } else if description.contains(term) {
            1
        } else {
            0
        };
        if weight > 0 {
            matched += 1;
            score += weight;
        }
    }
    (matched, score)
}

/// One whole search hit: identity, descriptions and the complete compact
/// schema, never a partial JSON value.
fn render_entry(entry: &LazyEntry) -> String {
    use std::fmt::Write as _;
    let mut block = format!(
        "{}/{}  [{}]\n",
        entry.plugin,
        entry.tool.name,
        tier_label(entry.tool.tier)
    );
    if !entry.plugin_description.is_empty() {
        let _ = writeln!(block, "  plugin: {}", entry.plugin_description);
    }
    if !entry.tool.description.is_empty() {
        let _ = writeln!(block, "  {}", entry.tool.description);
    }
    let schema = serde_json::to_string(&entry.tool.schema).unwrap_or_else(|_| "{}".to_string());
    let _ = writeln!(block, "  parameters: {schema}");
    block
}

/// Compact discovery line: identity, tier and both descriptions, no schema.
fn render_summary(entry: &LazyEntry) -> String {
    let mut line = format!(
        "{}/{}  [{}]",
        entry.plugin,
        entry.tool.name,
        tier_label(entry.tool.tier)
    );
    if !entry.tool.description.is_empty() {
        line.push_str("  ");
        line.push_str(&entry.tool.description);
    }
    if !entry.plugin_description.is_empty() {
        line.push_str("  — ");
        line.push_str(&entry.plugin_description);
    }
    line.push('\n');
    line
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
        if !decl.uses_discovery() {
            continue;
        }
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
                keywords: Vec::new(),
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
    let mut found_plugin = false;
    for entry in catalog {
        if entry.plugin != plugin {
            continue;
        }
        found_plugin = true;
        if entry.tool.name == tool {
            return Ok(entry);
        }
    }
    if !found_plugin {
        let mut plugins: Vec<&str> = catalog.iter().map(|e| e.plugin.as_str()).collect();
        plugins.sort_unstable();
        plugins.dedup();
        let total = plugins.len();
        let listed = if total == 0 {
            "no lazy plugins available".to_string()
        } else {
            format!(
                "{total} lazy plugin{} available: {}",
                if total == 1 { "" } else { "s" },
                sampled_names(&plugins)
            )
        };
        return Err(format!(
            "unknown lazy plugin '{plugin}' ({listed}); use extension_search with a query to find the plugin, or an empty query with detail \"summary\" and offset/limit to browse"
        ));
    }
    let tools: Vec<&str> = catalog
        .iter()
        .filter(|e| e.plugin == plugin)
        .map(|e| e.tool.name.as_str())
        .collect();
    let total = tools.len();
    Err(format!(
        "lazy plugin '{plugin}' has no tool '{tool}' ({total} tool{} available: {}); use extension_search with query \"{plugin}\" and detail \"summary\" (offset/limit to page) to see its tools",
        if total == 1 { "" } else { "s" },
        sampled_names(&tools)
    ))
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
        "search statically declared extension tools by name, keywords or purpose without starting plugins; returns complete schemas for extension_call by default, or compact lines with detail \"summary\". Use match \"any\" if an all-terms query misses; filter by plugin or target tier. Search an exact plugin/tool identity to expand a summary."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "case-insensitive words matched against plugin/tool names, keywords and descriptions; empty browses the catalog"
                },
                "match": {
                    "type": "string",
                    "enum": ["all", "any"],
                    "description": "all (default) requires every query term; any explicitly allows partial matches, ranked by relevance"
                },
                "plugin": {
                    "type": "string",
                    "description": "exact, case-sensitive plugin identity filter; omit to search all permitted plugins"
                },
                "tier": {
                    "type": "string",
                    "enum": ["read", "write", "exec"],
                    "description": "filter by the target tool's declared permission tier, not the dispatcher's exec tier"
                },
                "limit": {
                    "type": "integer",
                    "description": "page size, 1-25 (default 8)"
                },
                "offset": {
                    "type": "integer",
                    "description": "0-based match offset for paging through results larger than one page (default 0)"
                },
                "detail": {
                    "type": "string",
                    "enum": ["full", "summary"],
                    "description": "full (default) returns complete schemas for one-call use; summary returns compact lines without schemas, expanded by searching a match's exact plugin/tool identity again"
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
        let summary = match summary_arg(args) {
            Ok(summary) => summary,
            Err(e) => return ToolOutput::err(e),
        };
        let any = match args.get("match") {
            None => false,
            Some(Value::String(mode)) if mode == "all" => false,
            Some(Value::String(mode)) if mode == "any" => true,
            _ => return ToolOutput::err("extension_search \"match\" must be \"all\" or \"any\""),
        };
        let plugin = match args.get("plugin") {
            None => "",
            Some(Value::String(plugin)) => plugin.as_str(),
            _ => return ToolOutput::err("extension_search \"plugin\" must be a string"),
        };
        let tier = match args.get("tier") {
            None => None,
            Some(Value::String(value)) if value == "read" => Some(Tier::Read),
            Some(Value::String(value)) if value == "write" => Some(Tier::Write),
            Some(Value::String(value)) if value == "exec" => Some(Tier::Exec),
            _ => {
                return ToolOutput::err(
                    "extension_search \"tier\" must be \"read\", \"write\" or \"exec\"",
                );
            }
        };
        let query_lower = query.to_lowercase();
        let mut terms: Vec<&str> = query_lower.split_whitespace().collect();
        terms.sort_unstable();
        terms.dedup();
        let mut matched: Vec<&LazyEntry> = self
            .catalog
            .iter()
            .filter(|entry| {
                if !permits(&self.allowed, entry)
                    || (!plugin.is_empty() && entry.plugin != plugin)
                    || tier.is_some_and(|tier| entry.tool.tier != tier)
                {
                    return false;
                }
                let (matched, _) = relevance(entry, &terms);
                terms.is_empty()
                    || if any {
                        matched > 0
                    } else {
                        matched == terms.len()
                    }
            })
            .collect();
        matched.sort_by_cached_key(|entry| {
            (
                query_rank(entry, &query_lower),
                std::cmp::Reverse(relevance(entry, &terms)),
            )
        });
        if matched.is_empty() {
            let mut plugins: Vec<&str> = self
                .catalog
                .iter()
                .filter(|entry| permits(&self.allowed, entry))
                .map(|e| e.plugin.as_str())
                .collect();
            plugins.sort_unstable();
            plugins.dedup();
            let total = plugins.len();
            let listed = if total == 0 {
                "0 lazy plugins enabled".to_string()
            } else {
                format!(
                    "{total} lazy plugin{} enabled: {}",
                    if total == 1 { "" } else { "s" },
                    sampled_names(&plugins)
                )
            };
            return ToolOutput::ok(format!(
                "no lazy extension tools match {query:?}\n{listed}\ntry a shorter query or match \"any\" for partial matches; check plugin/tier filters, or use an empty query and detail \"summary\" (pagination via limit/offset) to browse them"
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
            let block = if summary {
                render_summary(matched[index])
            } else {
                render_entry(matched[index])
            };
            if block.len() > SEARCH_BUDGET_BYTES {
                return ToolOutput::err(if summary {
                    format!(
                        "the summary for '{}/{}' is {} bytes and does not fit the {} byte extension_search budget; shorten its manifest description",
                        matched[index].plugin,
                        matched[index].tool.name,
                        block.len(),
                        SEARCH_BUDGET_BYTES
                    )
                } else {
                    format!(
                        "the schema for '{}/{}' is {} bytes and does not fit the {} byte extension_search budget; trim the manifest's \"parameters\"",
                        matched[index].plugin,
                        matched[index].tool.name,
                        block.len(),
                        SEARCH_BUDGET_BYTES
                    )
                });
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
        if summary {
            out.push_str(
                "call extension_search again with a match's \"plugin/tool\" as query for its full schema, then extension_call: {\"plugin\": \"...\", \"tool\": \"...\", \"args\": {...}}",
            );
        } else {
            out.push_str(
                "call with extension_call: {\"plugin\": \"...\", \"tool\": \"...\", \"args\": {...}}",
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        plugin: &str,
        plugin_description: &str,
        name: &str,
        description: &str,
        schema: Value,
    ) -> LazyEntry {
        LazyEntry {
            plugin: plugin.to_string(),
            plugin_description: plugin_description.to_string(),
            tool: LazyTool {
                name: name.to_string(),
                description: description.to_string(),
                keywords: Vec::new(),
                schema: schema.clone(),
                tier: Tier::Read,
                timeout: None,
            },
            source: LazySource::Script(Box::new(ExecToolSpec {
                path: PathBuf::from("/unused"),
                owner: plugin.to_string(),
                name: name.to_string(),
                description: description.to_string(),
                schema,
                arg_mode_argv: false,
                interpreter: None,
                timeout: 120,
                tier: Tier::Read,
                manifest: None,
            })),
        }
    }

    fn search(catalog: Vec<LazyEntry>) -> LazySearchTool {
        LazySearchTool {
            catalog: Arc::new(catalog),
            exposed: "extension_search".to_string(),
            allowed: Mutex::new(None),
        }
    }

    fn run(tool: &LazySearchTool, args: Value) -> ToolOutput {
        let mut log = |_: crate::agent::tools::ToolProgress| {};
        tool.execute(&args, Path::new("."), &mut log)
    }

    #[test]
    fn lazy_search_default_keeps_complete_schemas_and_summary_is_compact() {
        let make = |name: &str| {
            entry(
                "helper",
                "helper plugin",
                name,
                &format!("the {name} capability"),
                json!({
                    "type": "object",
                    "properties": {
                        "payload": {
                            "type": "string",
                            "description": "x".repeat(2000)
                        },
                        "mode": {"type": "string", "enum": ["a", "b"]}
                    },
                    "required": ["payload"]
                }),
            )
        };
        let tool = search(vec![make("alpha"), make("beta"), make("gamma")]);

        let full = run(&tool, json!({}));
        assert!(!full.is_error(), "{}", full.content);
        assert!(full.content.contains("parameters:"), "{}", full.content);
        assert!(full.content.contains(&"x".repeat(2000)));
        let explicit = run(&tool, json!({"detail": "full"}));
        assert_eq!(explicit.content, full.content);

        let summary = run(&tool, json!({"detail": "summary"}));
        assert!(!summary.is_error(), "{}", summary.content);
        assert!(!summary.content.contains("parameters:"));
        assert!(!summary.content.contains(&"x".repeat(100)));
        for name in ["alpha", "beta", "gamma"] {
            assert!(
                summary.content.contains(&format!("helper/{name}")),
                "{}",
                summary.content
            );
        }
        assert!(summary.content.contains("plugin/tool"));
        assert!(
            summary.content.len() * 4 < full.content.len(),
            "summary={} full={}",
            summary.content.len(),
            full.content.len()
        );

        for bad in [json!({"detail": "brief"}), json!({"detail": 3})] {
            let out = run(&tool, bad.clone());
            assert!(out.is_error(), "{bad} must be refused");
            assert!(out.content.contains("\"detail\""), "{}", out.content);
        }
    }

    #[test]
    fn lazy_search_ranks_exact_names_first_and_expands_by_exact_identity() {
        let schema = |name: &str| {
            json!({
                "type": "object",
                "properties": {name: {"type": "string"}}
            })
        };
        let tool = search(vec![
            entry(
                "alpha",
                "alpha plugin",
                "search",
                "mentions echo in prose",
                schema("alpha"),
            ),
            entry("beta", "beta plugin", "echo", "unrelated", schema("beta")),
            entry(
                "gamma",
                "gamma plugin",
                "echo",
                "another echo",
                schema("gamma"),
            ),
            entry("echo", "echo plugin", "other", "x", schema("other")),
        ]);

        let found = run(&tool, json!({"query": "echo"}));
        assert!(!found.is_error(), "{}", found.content);
        let beta = found.content.find("beta/echo").unwrap();
        let gamma = found.content.find("gamma/echo").unwrap();
        let plugin = found.content.find("echo/other").unwrap();
        let alpha = found.content.find("alpha/search").unwrap();
        assert!(beta < gamma, "{}", found.content);
        assert!(gamma < plugin, "{}", found.content);
        assert!(plugin < alpha, "{}", found.content);

        let expanded = run(&tool, json!({"query": "gamma/echo"}));
        assert!(!expanded.is_error(), "{}", expanded.content);
        assert!(
            expanded.content.contains("gamma/echo"),
            "{}",
            expanded.content
        );
        assert!(expanded.content.contains("parameters:"));
        assert!(expanded.content.contains("\"gamma\""));
        assert!(!expanded.content.contains("beta/echo"));
        assert!(!expanded.content.contains("alpha/search"));

        let summary = run(&tool, json!({"query": "echo", "detail": "summary"}));
        assert!(!summary.is_error(), "{}", summary.content);
        assert!(summary.content.contains("gamma/echo"));
        assert!(!summary.content.contains("parameters:"));
        let follow_up = run(&tool, json!({"query": "gamma/echo", "offset": 0}));
        assert!(follow_up.content.contains("gamma/echo"));
        assert!(follow_up.content.contains("parameters:"));
        assert!(!follow_up.content.contains("beta/echo"));
    }

    fn large_catalog(count: usize) -> Vec<LazyEntry> {
        (0..count)
            .map(|i| {
                entry(
                    &format!("plugin-{i:03}"),
                    "large catalog plugin",
                    &format!("tool-{i:03}"),
                    &format!("the tool-{i:03} capability"),
                    json!({"type": "object"}),
                )
            })
            .collect()
    }

    fn call_tool(catalog: Vec<LazyEntry>) -> LazyCallTool {
        LazyCallTool {
            catalog: Arc::new(catalog),
            exposed: "extension_call".to_string(),
            allowed: Mutex::new(None),
        }
    }

    #[test]
    fn lazy_target_errors_bound_large_catalog_lists_with_totals_and_hints() {
        let call = call_tool(large_catalog(100));
        let Err(unknown_plugin) =
            call.delegated_call(&json!({"plugin": "ghost", "tool": "tool-000", "args": {}}))
        else {
            panic!("an unknown plugin must be refused");
        };
        assert!(
            unknown_plugin.contains("unknown lazy plugin 'ghost'"),
            "{unknown_plugin}"
        );
        assert!(
            unknown_plugin.contains("100 lazy plugins available"),
            "{unknown_plugin}"
        );
        assert!(unknown_plugin.contains("plugin-000"), "{unknown_plugin}");
        assert!(!unknown_plugin.contains("plugin-099"), "{unknown_plugin}");
        assert!(
            unknown_plugin.contains("extension_search")
                && unknown_plugin.contains("query")
                && unknown_plugin.contains("offset/limit"),
            "{unknown_plugin}"
        );
        assert!(unknown_plugin.len() < 600, "{}", unknown_plugin.len());

        let many_tools: Vec<LazyEntry> = (0..100)
            .map(|i| {
                entry(
                    "big",
                    "big plugin",
                    &format!("tool-{i:03}"),
                    "capability",
                    json!({"type": "object"}),
                )
            })
            .collect();
        let call = call_tool(many_tools);
        let Err(unknown_tool) =
            call.delegated_call(&json!({"plugin": "big", "tool": "missing", "args": {}}))
        else {
            panic!("an unknown tool must be refused");
        };
        assert!(
            unknown_tool.contains("has no tool 'missing'"),
            "{unknown_tool}"
        );
        assert!(
            unknown_tool.contains("100 tools available"),
            "{unknown_tool}"
        );
        assert!(unknown_tool.contains("tool-000"), "{unknown_tool}");
        assert!(!unknown_tool.contains("tool-099"), "{unknown_tool}");
        assert!(
            unknown_tool.contains("extension_search")
                && unknown_tool.contains("query \"big\"")
                && unknown_tool.contains("offset/limit"),
            "{unknown_tool}"
        );
        assert!(unknown_tool.len() < 600, "{}", unknown_tool.len());
    }

    #[test]
    fn lazy_search_no_match_bounds_large_plugin_list_with_total_and_suggestions() {
        let tool = search(large_catalog(100));
        let out = run(&tool, json!({"query": "zzz"}));
        assert!(!out.is_error(), "{}", out.content);
        assert!(
            out.content
                .contains("no lazy extension tools match \"zzz\""),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("100 lazy plugins enabled"),
            "{}",
            out.content
        );
        assert!(out.content.contains("plugin-000"), "{}", out.content);
        assert!(!out.content.contains("plugin-099"), "{}", out.content);
        assert!(
            out.content.contains("query")
                && out.content.contains("summary")
                && out.content.contains("limit/offset"),
            "{}",
            out.content
        );
        assert!(out.content.len() < 700, "{}", out.content.len());
    }

    #[test]
    fn lazy_search_any_is_explicit_and_prefers_more_matching_terms() {
        let schema = json!({"type": "object"});
        let tool = search(vec![
            entry("helper", "", "alpha", "", schema.clone()),
            entry("helper", "", "combined", "alpha beta", schema),
        ]);
        let strict = run(&tool, json!({"query": "alpha beta missing"}));
        assert!(strict.content.contains("no lazy extension tools match"));
        let partial = run(
            &tool,
            json!({"query": "alpha beta missing", "match": "any"}),
        );
        assert!(!partial.is_error(), "{}", partial.content);
        assert!(
            partial.content.find("helper/combined").unwrap()
                < partial.content.find("helper/alpha").unwrap()
        );
    }

    #[test]
    fn lazy_search_keywords_match_unicode_and_rank_above_descriptions() {
        let schema = json!({"type": "object"});
        let described = entry("helper", "", "described", "记录", schema.clone());
        let mut keyed = entry("helper", "", "keyed", "", schema);
        keyed.tool.keywords = vec!["记录".to_string(), "IDENTIFIER".to_string()];
        let tool = search(vec![described, keyed]);
        let result = run(&tool, json!({"query": "记录"}));
        assert!(
            result.content.find("helper/keyed").unwrap()
                < result.content.find("helper/described").unwrap()
        );
        let result = run(&tool, json!({"query": "identifier"}));
        assert!(result.content.contains("helper/keyed"));
        assert!(!result.content.contains("helper/described"));
    }

    #[test]
    fn lazy_search_filters_plugin_and_target_tier_without_broadening_access() {
        let schema = json!({"type": "object"});
        let read = entry("one", "", "lookup", "", schema.clone());
        let mut write = entry("one", "", "change", "", schema.clone());
        write.tool.tier = Tier::Write;
        let other = entry("two", "", "lookup", "", schema);
        let tool = search(vec![read, write, other]);
        let result = run(&tool, json!({"plugin": "one", "tier": "write"}));
        assert!(result.content.contains("one/change"));
        assert!(!result.content.contains("one/lookup"));
        assert!(!result.content.contains("two/lookup"));
        let result = run(&tool, json!({"plugin": "ONE"}));
        assert!(result.content.contains("no lazy extension tools match"));
        *crate::core::sync::lock(&tool.allowed) =
            selection(&tool.catalog, &["one".to_string()], true);
        let result = run(&tool, json!({"plugin": "two", "match": "any"}));
        assert!(!result.content.contains("two/lookup"));
        assert!(!result.content.contains("two lazy"));
    }

    #[test]
    fn lazy_search_rejects_invalid_match_and_filters() {
        let tool = search(large_catalog(2));
        for args in [
            json!({"match": "fuzzy"}),
            json!({"match": null}),
            json!({"match": true}),
            json!({"plugin": 1}),
            json!({"plugin": null}),
            json!({"tier": "readonly"}),
            json!({"tier": "admin"}),
            json!({"tier": null}),
        ] {
            let result = run(&tool, args.clone());
            assert!(result.is_error(), "{args}: {}", result.content);
        }
    }

    #[test]
    fn lazy_search_no_match_counts_only_permitted_plugins() {
        let tool = search(large_catalog(20));
        let selected = vec!["plugin-003".to_string()];
        *crate::core::sync::lock(&tool.allowed) = selection(&tool.catalog, &selected, true);
        let out = run(&tool, json!({"query": "zzz"}));
        assert!(!out.is_error(), "{}", out.content);
        assert!(
            out.content.contains("1 lazy plugin enabled"),
            "{}",
            out.content
        );
        assert!(out.content.contains("plugin-003"), "{}", out.content);
        assert!(!out.content.contains("plugin-004"), "{}", out.content);
    }

    #[test]
    fn lazy_search_large_catalog_pages_with_total_and_detail_limits() {
        let tool = search(large_catalog(100));
        let full = run(&tool, json!({}));
        assert!(!full.is_error(), "{}", full.content);
        assert!(
            full.content.contains("matches 1-8 of 100"),
            "{}",
            full.content
        );
        assert!(full.content.contains("next_offset: 8"), "{}", full.content);
        assert!(full.content.contains("plugin-000"), "{}", full.content);
        assert!(!full.content.contains("plugin-010"), "{}", full.content);

        let summary = run(&tool, json!({"detail": "summary", "limit": 25}));
        assert!(!summary.is_error(), "{}", summary.content);
        assert!(
            summary.content.contains("matches 1-25 of 100"),
            "{}",
            summary.content
        );
        assert!(
            summary.content.contains("next_offset: 25"),
            "{}",
            summary.content
        );
        assert!(
            !summary.content.contains("parameters:"),
            "{}",
            summary.content
        );
    }
}
