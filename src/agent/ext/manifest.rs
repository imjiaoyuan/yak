use super::*;

/// Discovered extension entries, split by form: resident executables
/// (spawned once, speaking the protocol) and manifest script tools (one
/// comment header on any script in any language; the host runs the
/// protocol around each call). Project wins by file stem or directory name
/// across both.
#[derive(Debug)]
pub struct Discovered {
    pub resident: Vec<ResidentFile>,
    pub script_tools: Vec<crate::agent::ext::ExecToolSpec>,
}

/// One resident candidate: its file plus the optional sidecar manifest
/// (`<stem>.yak.json`, or `main.yak.json` for directory entries) that
/// declares version and an environment whitelist.
#[derive(Debug)]
pub struct ResidentFile {
    /// File stem for single-file entries; full directory name otherwise.
    pub name: String,
    /// Directory `main.py` entries run through Python without an exec bit.
    pub python: bool,
    pub path: PathBuf,
    /// the sidecar to fingerprint for `/reload`: the entry's own
    /// `<stem>.yak.json` for single files, the directory's `main.yak.json`
    /// for a directory entry — including one an `entry` declaration
    /// selected, whose sidecar never follows the selected file's stem
    pub sidecar: Option<PathBuf>,
    pub manifest: Option<ExtManifest>,
}

/// The optional sidecar manifest beside an extension file: `<stem>.yak.json`
/// in the same directory. Everything in it is opt-in — a file without one
/// runs exactly as before, inheriting the full environment.
#[derive(Clone, Debug, Default)]
pub struct ExtManifest {
    /// informational; `/status` and the banner show it as `stem@version`
    pub version: Option<String>,
    /// the resident protocol generation this plugin implements. Optional and
    /// opt-in: absent keeps the pre-negotiation behavior (legacy plugins),
    /// while a present value must be a supported positive integer. The same
    /// rule validates an `initialize` reply's `protocol_version`.
    pub protocol_version: Option<u32>,
    /// per-plugin budget for spawn + `initialize` in seconds (sidecar
    /// `initialize_timeout_secs`); absent uses the 10s host default. A slow
    /// cold start (a bridge mounting many servers) can ask for more without
    /// inflating the budget for every resident. Must be 1..=3600.
    pub initialize_timeout: Option<Duration>,
    /// glob patterns (`*` wildcard) naming the environment variables the
    /// extension may see; when present, the child gets a small baseline
    /// (PATH, HOME, TMPDIR, LANG, TERM) plus the matches, and nothing else.
    /// Absent = inherit the full environment, the historical behavior.
    pub env: Option<Vec<String>>,
    /// explicit launch: the program plus fixed arguments; the host appends
    /// the entry file path (and the tool argument in argv mode) itself, no
    /// shell parses anything. Present = this command launches the
    /// extension, overriding the default Python launcher, a script header's
    /// declared interpreter and automatic Rust compilation. Each token
    /// expands `${ENV_VAR}` at parse time.
    pub command: Option<Vec<String>>,
    /// directory-only: the entry file the `main.yak.json` selects, relative
    /// to the extension directory (nonempty, no `..`). Absent = the default
    /// `main.py` / executable `main` / `main.exe` resolution.
    pub entry: Option<String>,
    /// whether the extension may ask the host for a model round
    /// (`model_request`). Defaults to false: a model round costs tokens and
    /// runs the session's billing, so it is a declared capability, not a
    /// given. Script tools have no resident loop and cannot ask at all.
    pub model: bool,
    /// provider kinds this resident implements through `provider` frames.
    /// The declaration is required before the handshake and must match the
    /// kinds the `initialize` reply advertises; a provider plugin cannot
    /// appear without its owner knowing which kinds it claims.
    pub providers: Vec<String>,
    /// The opt-in static contract for a pure-tool plugin. By default it is
    /// discovered through the shared catalog and started on its first call;
    /// resident exposure and startup can be overridden independently.
    pub lazy: Option<LazyDecl>,
}

/// The `lazy` sidecar declaration: which tools this pure-tool plugin
/// provides, described statically so `extension_search` never needs to
/// start it. For a resident every wire tool is listed; for a script
/// tool the `--- yak-tool:` header already declares its one tool, so only
/// `description` is allowed.
#[derive(Clone, Debug, Default)]
pub struct LazyDecl {
    /// one-line plugin blurb, shown by `extension_search`
    pub description: String,
    /// Absent means discovery exposure; presence is rejected for scripts.
    pub exposure: Option<ToolExposure>,
    /// Absent means on-call startup; presence is rejected for scripts.
    pub startup: Option<PluginStartup>,
    /// the statically declared tools, in declaration order
    pub tools: Vec<LazyTool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolExposure {
    Discovery,
    Direct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginStartup {
    OnCall,
    Eager,
}

impl LazyDecl {
    pub fn uses_discovery(&self) -> bool {
        self.exposure != Some(ToolExposure::Direct)
    }

    pub fn starts_eagerly(&self) -> bool {
        self.startup == Some(PluginStartup::Eager)
    }
}

/// One statically declared tool: the schema the model is shown and the
/// arguments are validated against before the plugin starts, plus the trust
/// tier the delegated gate reports.
#[derive(Clone, Debug)]
pub struct LazyTool {
    pub name: String,
    pub description: String,
    /// Static search metadata, not part of the runtime handshake contract.
    pub keywords: Vec<String>,
    pub schema: Value,
    pub tier: Tier,
    /// per-tool timeout in seconds (`timeout_secs`); `None` follows the
    /// extension or the configured default
    pub timeout: Option<u64>,
}

impl ExtManifest {
    /// Parse a sidecar. Unknown keys are ignored (forward compatibility);
    /// wrong-typed known keys fail loudly — a manifest is a security
    /// declaration, and guessing one into a weaker shape is wrong.
    pub(super) fn parse(text: &str, path: &Path) -> Result<ExtManifest, String> {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| format!("invalid manifest {}: {e}", path.display()))?;
        let mut out = ExtManifest::default();
        if let Some(v) = value.get("version") {
            out.version = Some(
                v.as_str()
                    .ok_or_else(|| {
                        format!("manifest {}: \"version\" must be a string", path.display())
                    })?
                    .to_string(),
            );
        }
        if value.get("protocol_version").is_some() {
            out.protocol_version = super::proto::declared_protocol_version(&value)
                .map_err(|e| format!("manifest {}: {e}", path.display()))?;
        }
        if let Some(v) = value.get("initialize_timeout_secs") {
            let secs = v.as_u64().filter(|secs| *secs > 0).ok_or_else(|| {
                format!(
                    "manifest {}: \"initialize_timeout_secs\" must be a positive integer",
                    path.display()
                )
            })?;
            let timeout = Duration::from_secs(secs);
            if timeout > super::CONNECT_TIMEOUT_MAX {
                return Err(format!(
                    "manifest {}: \"initialize_timeout_secs\" must be at most {} seconds",
                    path.display(),
                    super::CONNECT_TIMEOUT_MAX.as_secs()
                ));
            }
            out.initialize_timeout = Some(timeout);
        }
        if let Some(v) = value.get("env") {
            let list = v.as_array().ok_or_else(|| {
                format!(
                    "manifest {}: \"env\" must be a list of variable-name patterns",
                    path.display()
                )
            })?;
            let mut patterns = Vec::new();
            for item in list {
                patterns.push(
                    item.as_str()
                        .ok_or_else(|| {
                            format!(
                                "manifest {}: \"env\" entries must be strings",
                                path.display()
                            )
                        })?
                        .to_string(),
                );
            }
            out.env = Some(patterns);
        }
        if let Some(v) = value.get("command") {
            let list = v.as_array().ok_or_else(|| {
                format!(
                    "manifest {}: \"command\" must be a list of strings",
                    path.display()
                )
            })?;
            if list.is_empty() {
                return Err(format!(
                    "manifest {}: \"command\" must not be empty",
                    path.display()
                ));
            }
            let mut tokens = Vec::with_capacity(list.len());
            for item in list {
                tokens.push(
                    item.as_str()
                        .ok_or_else(|| {
                            format!(
                                "manifest {}: \"command\" entries must be strings",
                                path.display()
                            )
                        })?
                        .to_string(),
                );
            }
            // program first, expanded: an empty literal or a token that only
            // held an unset variable is a launch that can never work
            tokens[0] = crate::core::config::expand_env(&tokens[0]);
            if tokens[0].trim().is_empty() {
                return Err(format!(
                    "manifest {}: \"command\" program must not be empty",
                    path.display()
                ));
            }
            for token in tokens[1..].iter_mut() {
                *token = crate::core::config::expand_env(token);
            }
            out.command = Some(tokens);
        }
        if let Some(v) = value.get("entry") {
            let s = v.as_str().ok_or_else(|| {
                format!("manifest {}: \"entry\" must be a string", path.display())
            })?;
            if s.is_empty() {
                return Err(format!(
                    "manifest {}: \"entry\" must not be empty",
                    path.display()
                ));
            }
            // lexical validation only: extensions already run with full
            // permissions, the shape just keeps the selection inside the
            // extension's own directory
            let relative = Path::new(s);
            if relative.is_absolute() {
                return Err(format!(
                    "manifest {}: \"entry\" must be relative to the extension directory",
                    path.display()
                ));
            }
            for component in relative.components() {
                match component {
                    std::path::Component::ParentDir => {
                        return Err(format!(
                            "manifest {}: \"entry\" must not contain \"..\" components",
                            path.display()
                        ));
                    }
                    std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                        return Err(format!(
                            "manifest {}: \"entry\" must be relative to the extension directory",
                            path.display()
                        ));
                    }
                    _ => {}
                }
            }
            out.entry = Some(s.to_string());
        }
        if let Some(v) = value.get("model") {
            out.model = v.as_bool().ok_or_else(|| {
                format!("manifest {}: \"model\" must be a boolean", path.display())
            })?;
        }
        if let Some(v) = value.get("providers") {
            let list = v.as_array().ok_or_else(|| {
                format!(
                    "manifest {}: \"providers\" must be a list of provider kinds",
                    path.display()
                )
            })?;
            if list.is_empty() {
                return Err(format!(
                    "manifest {}: \"providers\" must declare at least one provider kind",
                    path.display()
                ));
            }
            for item in list {
                let kind = item
                    .as_str()
                    .filter(|kind| !kind.trim().is_empty() && *kind == kind.trim())
                    .ok_or_else(|| {
                        format!(
                            "manifest {}: \"providers\" entries must be nonempty strings without surrounding whitespace",
                            path.display()
                        )
                    })?;
                if out.providers.iter().any(|seen| seen == kind) {
                    return Err(format!(
                        "manifest {}: \"providers\" declares '{kind}' twice",
                        path.display()
                    ));
                }
                out.providers.push(kind.to_string());
            }
        }
        if let Some(v) = value.get("lazy") {
            out.lazy = Some(parse_lazy(v, path)?);
        }
        if out.lazy.is_some() && !out.providers.is_empty() {
            return Err(format!(
                "manifest {}: \"lazy\" is for pure-tool plugins and cannot be combined with \"providers\"",
                path.display()
            ));
        }
        Ok(out)
    }
}

/// Parse the `lazy` object. Every malformed field fails loudly: this
/// declaration is what discovery routes and what `extension_call` validates
/// against, so a half-read catalog would either hide a tool or send it
/// arguments it never agreed to.
fn parse_lazy(value: &Value, path: &Path) -> Result<LazyDecl, String> {
    let object = value.as_object().ok_or_else(|| {
        format!(
            "manifest {}: \"lazy\" must be an object with optional \"description\" and a \"tools\" list",
            path.display()
        )
    })?;
    let mut decl = LazyDecl::default();
    if let Some(v) = object.get("description") {
        decl.description = v
            .as_str()
            .ok_or_else(|| {
                format!(
                    "manifest {}: \"lazy.description\" must be a string",
                    path.display()
                )
            })?
            .to_string();
    }
    if let Some(v) = object.get("exposure") {
        decl.exposure = Some(match v.as_str() {
            Some("discovery") => ToolExposure::Discovery,
            Some("direct") => ToolExposure::Direct,
            _ => {
                return Err(format!(
                    "manifest {}: \"lazy.exposure\" must be \"discovery\" or \"direct\"",
                    path.display()
                ));
            }
        });
    }
    if let Some(v) = object.get("startup") {
        decl.startup = Some(match v.as_str() {
            Some("on_call") => PluginStartup::OnCall,
            Some("eager") => PluginStartup::Eager,
            _ => {
                return Err(format!(
                    "manifest {}: \"lazy.startup\" must be \"on_call\" or \"eager\"",
                    path.display()
                ));
            }
        });
    }
    if let Some(v) = object.get("tools") {
        let tools = v
            .as_array()
            .ok_or_else(|| format!("manifest {}: \"lazy.tools\" must be a list", path.display()))?;
        for tool in tools {
            let tool = parse_lazy_tool(tool, path)?;
            if decl.tools.iter().any(|t| t.name == tool.name) {
                return Err(format!(
                    "manifest {}: \"lazy.tools\" declares '{}' twice",
                    path.display(),
                    tool.name
                ));
            }
            decl.tools.push(tool);
        }
    }
    Ok(decl)
}

fn parse_lazy_tool(value: &Value, path: &Path) -> Result<LazyTool, String> {
    let object = value.as_object().ok_or_else(|| {
        format!(
            "manifest {}: every \"lazy.tools\" entry must be an object",
            path.display()
        )
    })?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "manifest {}: \"lazy.tools\" entries need a nonempty \"name\" string",
                path.display()
            )
        })?
        .to_string();
    let description = match object.get("description") {
        None => String::new(),
        Some(v) => v
            .as_str()
            .ok_or_else(|| {
                format!(
                    "manifest {}: lazy tool '{name}' \"description\" must be a string",
                    path.display()
                )
            })?
            .to_string(),
    };
    let schema = match object.get("parameters") {
        None | Some(Value::Null) => json!({"type": "object", "properties": {}}),
        Some(v) => {
            validate_object_schema(v, path, &name)?;
            v.clone()
        }
    };
    let tier = match object.get("tier") {
        None => Tier::Exec,
        Some(v) => {
            let text = v.as_str().ok_or_else(|| {
                format!(
                    "manifest {}: lazy tool '{name}' \"tier\" must be a string",
                    path.display()
                )
            })?;
            // an unknown tier stays exec, the safe default
            Tier::parse(text).unwrap_or(Tier::Exec)
        }
    };
    // a GUI surface legitimately waits longer than a shell command; the
    // value is a comfort knob, so a wrong type is ignored rather than
    // failing discovery, and zero means "no override"
    let timeout = match object.get("timeout_secs") {
        None | Some(Value::Null) => None,
        Some(v) => v.as_u64().filter(|secs| *secs > 0),
    };
    let mut keywords = Vec::new();
    if let Some(value) = object.get("keywords") {
        let values = value.as_array().ok_or_else(|| {
            format!(
                "manifest {}: lazy tool '{name}' \"keywords\" must be a list of nonblank strings",
                path.display()
            )
        })?;
        for value in values {
            let keyword = value.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| format!(
                "manifest {}: lazy tool '{name}' \"keywords\" must be a list of nonblank strings",
                path.display()
            ))?;
            keywords.push(keyword.trim().to_string());
        }
    }
    Ok(LazyTool {
        name,
        description,
        keywords,
        schema,
        tier,
        timeout,
    })
}

/// Reject a static schema the host could not validate against. The catalog
/// is the only surface the model sees for a dormant plugin, so a schema that
/// is not an object schema (or names required arguments that do not exist)
/// must fail discovery instead of producing wrong calls later.
fn validate_object_schema(schema: &Value, path: &Path, tool: &str) -> Result<(), String> {
    let object = schema.as_object().ok_or_else(|| {
        format!(
            "manifest {}: lazy tool '{tool}' \"parameters\" must be a JSON Schema object",
            path.display()
        )
    })?;
    if let Some(kind) = object.get("type")
        && kind != "object"
    {
        return Err(format!(
            "manifest {}: lazy tool '{tool}' \"parameters.type\" must be \"object\" (tool arguments are always an object)",
            path.display()
        ));
    }
    let properties = match object.get("properties") {
        None => None,
        Some(v) => Some(v.as_object().ok_or_else(|| {
            format!(
                "manifest {}: lazy tool '{tool}' \"parameters.properties\" must be an object",
                path.display()
            )
        })?),
    };
    if let Some(properties) = properties
        && let Some((name, _)) = properties.iter().find(|(_, spec)| !spec.is_object())
    {
        return Err(format!(
            "manifest {}: lazy tool '{tool}' property '{name}' must be a schema object",
            path.display()
        ));
    }
    if let Some(required) = object.get("required") {
        let list = required.as_array().ok_or_else(|| {
            format!(
                "manifest {}: lazy tool '{tool}' \"parameters.required\" must be a list",
                path.display()
            )
        })?;
        for name in list {
            let name = name.as_str().filter(|name| !name.trim().is_empty()).ok_or_else(|| {
                format!(
                    "manifest {}: lazy tool '{tool}' \"parameters.required\" entries must be nonempty strings",
                    path.display()
                )
            })?;
            if properties.is_some_and(|properties| !properties.contains_key(name)) {
                return Err(format!(
                    "manifest {}: lazy tool '{tool}' requires '{name}', which it does not declare in \"parameters.properties\"",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// The sidecar manifest path for an extension file: `<stem>.yak.json`
/// beside it. None when the stem is not representable (never in practice).
pub(super) fn sidecar_path(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    Some(path.with_file_name(format!("{stem}.yak.json")))
}

/// Read and parse a manifest at an explicit path. `Ok(None)` when absent;
/// a malformed manifest fails loudly: it declares a security boundary, and
/// half-applying one is worse than refusing the plugin.
pub(super) fn read_manifest(path: &Path) -> Result<Option<ExtManifest>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read manifest {}: {e}", path.display())),
    };
    ExtManifest::parse(&text, path).map(Some)
}

/// Read and parse the sidecar manifest, if one sits beside the file.
pub(super) fn sidecar_manifest(path: &Path) -> Result<Option<ExtManifest>, String> {
    let Some(sidecar) = sidecar_path(path) else {
        return Ok(None);
    };
    read_manifest(&sidecar)
}

/// A file's identity for incremental reload: (mtime secs, byte length) of
/// the source plus (byte length, content hash) of its sidecar (zeros when
/// absent). Equal fingerprints mean `/reload` keeps the running resident
/// instead of respawning it. The sidecar is identified by content, not
/// mtime: a same-length `command` edit within one timestamp tick must
/// still reload, so the hash decides. The sidecar is explicit: a directory
/// entry an `entry` declaration selected keeps the directory's
/// `main.yak.json`, not a sidecar derived from the selected file's stem.
pub(super) fn file_fingerprint_with(path: &Path, sidecar: Option<&Path>) -> (u64, u64, u64, u64) {
    fn stat(p: &Path) -> (u64, u64) {
        match std::fs::metadata(p) {
            Ok(m) => (
                m.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                m.len(),
            ),
            Err(_) => (0, 0),
        }
    }
    // the sidecar is a small JSON file, so hashing it per reload is cheap;
    // the source stays on stat alone (it can be arbitrarily large and its
    // edits move its mtime)
    fn content_hash(p: &Path) -> u64 {
        match std::fs::read(p) {
            Ok(bytes) => u64::from_le_bytes(
                crate::core::sha256::digest(&bytes)[..8]
                    .try_into()
                    .expect("sha256 digest is 32 bytes"),
            ),
            Err(_) => 0,
        }
    }
    let source = stat(path);
    let sidecar = match sidecar {
        Some(p) => match std::fs::metadata(p) {
            Ok(m) => (m.len(), content_hash(p)),
            Err(_) => (0, 0),
        },
        None => (0, 0),
    };
    (source.0, source.1, sidecar.0, sidecar.1)
}

/// Environment variables every extension sees even under a whitelist: a
/// child that cannot find `PATH` or learn the terminal shape is broken,
/// not contained.
const ENV_BASELINE: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "TERM"];

/// `true` when `name` matches `pattern` (`*` matches any run of characters).
pub(super) fn env_pattern_matches(pattern: &str, name: &str) -> bool {
    fn inner(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => inner(&p[1..], s) || (!s.is_empty() && inner(p, &s[1..])),
            (Some(&c), Some(&d)) if c == d => inner(&p[1..], &s[1..]),
            _ => false,
        }
    }
    inner(pattern.as_bytes(), name.as_bytes())
}

/// Apply the manifest's environment declaration to a child process. `None`
/// (no declaration) inherits everything; `Some(patterns)` narrows the child
/// to the baseline plus the variables the patterns name.
pub(super) fn apply_env_filter(command: &mut std::process::Command, env: Option<&[String]>) {
    let Some(patterns) = env else {
        return;
    };
    command.env_clear();
    for key in ENV_BASELINE {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, value) in std::env::vars_os() {
        let Some(key) = key.to_str() else { continue };
        if patterns.iter().any(|p| env_pattern_matches(p, key)) {
            command.env(key, value);
        }
    }
}

/// The launch an explicit sidecar `command` builds: the declared program
/// and its fixed arguments, with the entry file path appended — absolute
/// (a relative discovered path resolves against the agent's working
/// directory), so the argument survives whatever the launched program does
/// with its cwd. The script argv argument, when there is one, is appended
/// after this by the caller. No shell: every token reaches the child as
/// argv; a bare program name resolves through the inherited `PATH`, a
/// relative program path through the agent's working directory.
pub(super) fn explicit_launch(command: &[String], entry: &Path) -> Result<Command, String> {
    let (program, fixed) = command.split_first().expect("validated nonempty");
    let entry = if entry.is_absolute() {
        entry.to_path_buf()
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| format!("cannot resolve the working directory: {e}"))?;
        cwd.join(entry)
    };
    let mut launch = Command::new(program);
    launch.args(fixed);
    launch.arg(entry);
    Ok(launch)
}

/// Scan the home directories for extension files. `extensions.disabled`
/// matches a file's stem and a script tool's declared name alike: a
/// package file whose stem says nothing about its tools (or two scripts
/// declaring the same name) can be disabled by either spelling. The
/// config-derived inputs (`disabled` names, the fallback tool timeout)
/// read once here, not once per candidate script.
pub fn discover(cwd: &Path) -> Result<Discovered, String> {
    discover_in(
        &discover_dirs(cwd)?,
        &crate::core::config::disabled_extensions(),
        crate::core::config::extension_tool_timeout().as_secs(),
    )
}

/// The scan itself over explicit homes, so a test points it at a scratch
/// directory instead of the real `~/.yak` (the same seam `http.rs` gives
/// its interrupt flag); `cwd` only picks the homes, it plays no part in
/// matching.
pub(super) fn discover_in(
    dirs: &[PathBuf],
    disabled: &[String],
    default_timeout: u64,
) -> Result<Discovered, String> {
    let is_disabled = |name: &str| disabled.iter().any(|d| d == name);
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Discovered {
        resident: Vec::new(),
        script_tools: Vec::new(),
    };
    for dir in dirs {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "cannot read extension directory {}: {e}",
                    dir.display()
                ));
            }
        };
        let mut entries = rd
            .map(|entry| {
                entry
                    .map(|e| e.path())
                    .map_err(|e| format!("cannot read entry in {}: {e}", dir.display()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|path| (!path.is_dir(), path.clone()));
        for mut path in entries {
            let directory = path.is_dir();
            let name = if directory {
                path.file_name()
            } else {
                path.file_stem()
            }
            .and_then(|s| s.to_str())
            .map(str::to_string);
            let Some(name) = name else { continue };
            if is_disabled(&name) || seen.contains(&name) {
                continue;
            }
            // the sidecar manifests themselves are not extensions: they
            // declare one, and must not claim the stem or shadow anything
            if !directory
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".yak.json"))
            {
                continue;
            }
            let mut python = false;
            // the entry's own sidecar: `<stem>.yak.json` beside a single
            // file, `main.yak.json` for a directory entry — including one an
            // `entry` declaration selected
            let manifest: Option<ExtManifest>;
            let sidecar: Option<PathBuf>;
            let mut configured: Option<ExecToolSpec> = None;
            if directory {
                let dir_sidecar = path.join("main.yak.json");
                let declared = read_manifest(&dir_sidecar)?;
                match declared.as_ref().and_then(|m| m.entry.as_deref()) {
                    Some(entry) => {
                        let entry_path = path.join(entry);
                        if entry_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.ends_with(".yak.json"))
                        {
                            return Err(format!(
                                "extension {}: \"entry\" must not select the sidecar manifest {}",
                                name,
                                dir_sidecar.display()
                            ));
                        }
                        if !entry_path.is_file() {
                            return Err(format!(
                                "extension {}: declared entry {entry:?} is missing or not a file",
                                name
                            ));
                        }
                        let commanded =
                            declared.as_ref().and_then(|m| m.command.as_ref()).is_some();
                        // an explicitly selected `main.py` keeps the default
                        // Python launcher when no command overrides it
                        python = !commanded && entry_path == path.join("main.py");
                        let spec = exec_tool_manifest(&entry_path, default_timeout)?;
                        if spec.is_none() && !commanded && !python && !is_executable(&entry_path) {
                            return Err(format!(
                                "extension {}: declared entry {entry:?} has no launch: no sidecar command, no tool manifest and not executable",
                                name
                            ));
                        }
                        configured = spec;
                        path = entry_path;
                    }
                    None => {
                        let source = path.join("main.py");
                        let executable = path.join("main");
                        if source.is_file() {
                            path = source;
                            python = true;
                        } else if executable.is_file() && is_executable(&executable) {
                            path = executable;
                        } else {
                            #[cfg(windows)]
                            {
                                let executable = path.join("main.exe");
                                if !executable.is_file() {
                                    continue;
                                }
                                path = executable;
                            }
                            #[cfg(not(windows))]
                            continue;
                        }
                    }
                }
                manifest = declared;
                sidecar = Some(dir_sidecar);
            } else if !path.is_file() {
                continue;
            } else {
                // read before the inert check: the command decides whether a
                // non-executable file is still an extension, and `entry` is
                // rejected outright — the key is directory-only
                let declared = sidecar_manifest(&path)?;
                if declared.as_ref().is_some_and(|m| m.entry.is_some()) {
                    let sidecar = sidecar_path(&path).expect("stem representable");
                    return Err(format!(
                        "manifest {}: \"entry\" is only valid for a directory extension",
                        sidecar.display()
                    ));
                }
                manifest = declared;
                sidecar = sidecar_path(&path);
            }
            // a `--- yak-tool:` manifest header makes any script a tool —
            // no exec bit needed (the host runs it through the declared
            // interpreter), which also makes the form work on Windows
            let spec = match configured {
                Some(spec) => Some(spec),
                None => exec_tool_manifest(&path, default_timeout)?,
            };
            #[cfg(windows)]
            if !directory
                && !python
                && manifest.as_ref().and_then(|m| m.command.as_ref()).is_none()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("py"))
            {
                // Windows has no exec bit and .py is not a native executable
                // suffix: single-file Python — a resident or a script tool
                // without an interpreter of its own — runs through the same
                // launcher as a directory main.py.
                python = true;
            }
            if spec.is_none()
                && !python
                && !is_executable(&path)
                && manifest.as_ref().and_then(|m| m.command.as_ref()).is_none()
            {
                // not an extension, so it must not claim the stem and
                // shadow a real one in a lower-priority home
                continue;
            }
            seen.insert(name.clone());
            if let Some(mut spec) = spec {
                if manifest.as_ref().is_some_and(|m| !m.providers.is_empty()) {
                    return Err(format!(
                        "extension {name}: script tools cannot declare \"providers\"; provider plugins are residents"
                    ));
                }
                if python && spec.interpreter.is_none() {
                    spec.interpreter =
                        Some(if cfg!(windows) { "python" } else { "python3" }.into());
                }
                if spec.manifest.is_none() {
                    spec.manifest = manifest;
                }
                // a script tool's own header already declares the one tool;
                // a lazy list there would be a second, divergent source of
                // truth for the same schema
                if let Some(lazy) = spec.manifest.as_ref().and_then(|m| m.lazy.as_ref())
                    && (!lazy.tools.is_empty() || lazy.exposure.is_some() || lazy.startup.is_some())
                {
                    return Err(format!(
                        "extension {name}: a script tool's --- yak-tool: header already declares its tool; \"lazy\" takes only \"description\" (\"exposure\" and \"startup\" are resident-only)"
                    ));
                }
                spec.owner = name.clone();
                if !is_disabled(&spec.name) {
                    out.script_tools.push(spec);
                }
            } else {
                // a resident can only be dormant if its tools are described
                // statically: discovery has no other way to route a call
                if let Some(lazy) = manifest.as_ref().and_then(|m| m.lazy.as_ref())
                    && lazy.tools.is_empty()
                {
                    return Err(format!(
                        "extension {name}: \"lazy\" must declare at least one tool, or the plugin could never be discovered or called"
                    ));
                }
                out.resident.push(ResidentFile {
                    name,
                    python,
                    path,
                    sidecar,
                    manifest,
                });
            }
        }
    }
    Ok(out)
}

/// A `--- yak-tool:` manifest parsed from a script's leading comment block.
#[derive(Clone, Debug)]
pub struct ExecToolSpec {
    pub path: PathBuf,
    /// the extension home identity: the file stem or directory name, which
    /// names the plugin in the lazy catalog (the tool name may differ)
    pub owner: String,
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// single-argument form: the one declared argument arrives as argv[1]
    /// (plain text, no JSON) — shell scripts never need to parse stdin
    pub arg_mode_argv: bool,
    /// explicit interpreter (`# interpreter: python`); None = the file runs
    /// itself (shebang / exec bit / Windows association)
    pub interpreter: Option<String>,
    pub timeout: u64,
    /// declared trust tier (`# tier: write`); defaults to exec
    pub tier: Tier,
    /// the sidecar manifest (`<stem>.yak.json`), when one sits beside the
    /// script: version display, the environment whitelist, and the explicit
    /// `command` — which overrides `interpreter` and Rust compilation
    pub manifest: Option<ExtManifest>,
}

/// Parse the manifest header off a script. A manifest starts at a comment
/// line carrying `--- yak-tool: <name>` (`#` or `//` prefix) and extends
/// over the following comment lines; the first non-comment line ends it.
/// Fields: `description:`, `args: name (type) desc` (repeatable),
/// `arg-mode: argv`, `interpreter: <prog>`, `timeout: <secs>`,
/// `tier: read|write|exec`.
pub fn parse_tool_manifest(text: &str, path: &Path, default_timeout: u64) -> Option<ExecToolSpec> {
    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut properties = serde_json::Map::new();
    let mut required: Vec<Value> = Vec::new();
    let mut arg_mode_argv = false;
    let mut interpreter: Option<String> = None;
    let mut timeout: Option<u64> = None;
    let mut tier = Tier::Exec;
    let mut in_header = false;
    for line in text.lines() {
        let trimmed = line.trim_end();
        let comment = trimmed
            .strip_prefix('#')
            .or_else(|| trimmed.strip_prefix("//"))
            .map(str::trim);
        let Some(comment) = comment else {
            if in_header {
                break; // first non-comment line ends the header
            }
            continue;
        };
        if !in_header {
            // lines before the marker (shebang, license header) are skipped,
            // not fatal — only a non-comment line ends the scan
            let Some(rest) = comment.strip_prefix("--- yak-tool:") else {
                continue;
            };
            name = Some(rest.trim().to_string());
            in_header = true;
            continue;
        }
        if let Some(rest) = comment.strip_prefix("description:") {
            description = rest.trim().to_string();
        } else if let Some(rest) = comment.strip_prefix("args:") {
            parse_arg_field(rest, &mut properties, &mut required);
        } else if matches!(comment.strip_prefix("arg-mode:"), Some(v) if v.trim() == "argv") {
            arg_mode_argv = true;
        } else if let Some(rest) = comment.strip_prefix("interpreter:") {
            let prog = rest.trim();
            if !prog.is_empty() {
                interpreter = Some(crate::core::config::expand_env(prog));
            }
        } else if let Some(rest) = comment.strip_prefix("timeout:") {
            timeout = rest.trim().parse::<u64>().ok().filter(|t| *t > 0);
        } else if let Some(rest) = comment.strip_prefix("tier:") {
            // an unknown tier stays exec (the safe default)
            tier = Tier::parse(rest).unwrap_or(Tier::Exec);
        }
    }
    if arg_mode_argv && properties.len() != 1 {
        return None;
    }
    Some(ExecToolSpec {
        path: path.to_path_buf(),
        owner: String::new(),
        name: name?,
        description,
        schema: json!({
            "type": "object",
            "properties": Value::Object(properties),
            "required": required,
        }),
        arg_mode_argv,
        interpreter,
        timeout: timeout.unwrap_or(default_timeout),
        tier,
        manifest: None, // the sidecar is attached by the discovery scan
    })
}

/// `args: name (type) the description` → one schema property + required.
pub(super) fn parse_arg_field(
    rest: &str,
    properties: &mut serde_json::Map<String, Value>,
    required: &mut Vec<Value>,
) {
    let Some((name, rest)) = rest.trim().split_once(char::is_whitespace) else {
        return;
    };
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let (type_, description) = match rest.trim().split_once(char::is_whitespace) {
        Some((t, d)) if t.starts_with('(') && t.ends_with(')') => {
            (&t[1..t.len() - 1], d.trim().to_string())
        }
        _ => ("string", rest.trim().to_string()),
    };
    let type_ = match type_ {
        "int" | "integer" => "integer",
        "number" | "float" => "number",
        "bool" | "boolean" => "boolean",
        "list" | "array" => "array",
        _ => "string",
    };
    let mut prop = serde_json::Map::new();
    prop.insert("type".to_string(), json!(type_));
    if !description.is_empty() {
        prop.insert("description".to_string(), json!(description));
    }
    properties.insert(name.to_string(), Value::Object(prop));
    required.push(json!(name));
}

/// Read a file's head and parse its manifest, if it carries one.
pub(super) fn exec_tool_manifest(
    path: &Path,
    default_timeout: u64,
) -> Result<Option<ExecToolSpec>, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)
        .map_err(|e| format!("cannot read extension {}: {e}", path.display()))?;
    let mut head = vec![0u8; 4096];
    let n = f
        .read(&mut head)
        .map_err(|e| format!("cannot read extension {}: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&head[..n]);
    let spec = parse_tool_manifest(&text, path, default_timeout).filter(|s| !s.name.is_empty());
    if spec.is_none() && text.contains("--- yak-tool:") {
        return Err(format!(
            "invalid tool manifest in {} (argv mode requires exactly one declared argument)",
            path.display()
        ));
    }
    Ok(spec)
}

#[cfg(unix)]
pub(super) fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub(super) fn is_executable(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("exe") | Some("bat") | Some("cmd") | Some("ps1")
    )
}
