# Extension API

Extensions are the plugin system: anything the core skips, you build yourself as an executable dropped into `~/.yak/extensions/` or the project's `.yak/extensions/`; drop a file in, restart or `/reload`. This page is the full reference; runnable examples live in [`extensions/`](../extensions/), one row each in the table below. Copy what you need; nothing mounts unless you install it.

Extensions run with your full user permissions and inherit your environment. Resident extensions also receive `YAK_BIN` pointing to the running yak executable, so child agents use the same build even when PATH contains an older installation; an explicit `YAK_BIN` override is preserved. Only install or write code you would run yourself.

## The examples

Every runnable example in [`extensions/`](../extensions/), one row each. The six tools migrated off the built-in registry (`ls`, `plan` (the former `update_plan`), `grep`+`glob` riding the one `search` extension, `memory` (the former `remember`), `webfetch`) are byte-compatible with their built-in former selves.

| Example | Kind | What it does |
|---|---|---|
| `ls` | resident (lazy catalog) | directory listing; the reference tool the host used to carry built in, kept byte-compatible |
| `plan` | resident | the checklist (renamed from `update_plan`): a `{step, status}` list with at most one `in_progress`; the plan lives in the model's own tool call, so no harness-side state |
| `search` | resident (lazy catalog) | the `grep`/`glob` pair over ripgrep, read-only over the tree; read-tier, never prompts |
| `zread.py` | script tool, Python stdlib | pages through compressed text (`.gz`/`.bgz`/`.bz2`/`.xz`/`.zst`/`.lz4`, chosen by magic bytes) by line windows like `read`, with the same `[Showing lines a-b …]` continuation note and a 2000-char line cap; zstd and lz4 use `zstd -dc`/`lz4 -dc` (`zstdcat`/`lz4cat` fallback; Python 3.14+ reads zstd natively); anything uncompressed is refused with the tool that does read it |
| `peek.py` | script tool | read-only schema-level summary of a data file, named by the suffix under any compression suffix: columns, types and head rows for delimited text, schema and row counts for parquet/sqlite/duckdb, VCF header and samples, BAM/CRAM header and index stats, HDF5/h5ad groups and shapes, npy/npz arrays: each names the backend it used (pyarrow or duckdb, samtools, h5py) and fails when none is installed; also names the bounded local command for other known binary formats (pdf, archives, rds, bigwig, office documents, …) |
| `sql.py` | script tool | DuckDB SQL over files in place, `read_parquet`, `read_csv`, `read_json`, `sqlite_scan` or `FROM 'file'`, through the duckdb CLI (read-only, dot commands included) or the duckdb Python package; a bare `SELECT`/`WITH` is fetched with `LIMIT 201` and shown as an aligned table of at most 200 rows |
| `kernel.py` | resident (lazy catalog), Python stdlib | a Python session that stays warm across calls: `kernel_run` executes a cell in a child interpreter (`python -u -c`, the one yak launched the extension with), so loaded data and imports survive between calls; the last expression's value returns as its repr, stdout is captured, open matplotlib figures return as image attachments under `~/.yak/tmp`; an interrupt or a crash kills the child and the next call starts empty and says so; `kernel_reset` drops the state on purpose |
| `jq` | resident | JSON/JSONL queries: one read-tier `jq` tool taking `path` and a jq-subset `filter` (key paths, `.[]`, `.[N]`, pipes, `[collect]`, `select()`, `keys`, `length`, `type`, trailing `?`), 100 results with an `offset` continuation note, 5 MB file cap; the JSON query path the host used to carry inside its read tool, moved onto the extension surface |
| `memory.py` | resident | memory (renamed from `remember`): injects global and project memory sections and maintains `~/.yak/YAK.md` / project `.yak/YAK.md` (`action=list|add|patch|remove|compact`, one dated deduped line per add, hash-guarded maintenance, 16 KiB injection budget); write-tier |
| `commands` | resident | Markdown prompt-template commands from project and user directories; frontmatter `system` becomes task-local system text |
| `export/main.py` | resident, Python stdlib | `/export [--html] [PATH]` exports the current session's active branch from the thread file named by the context's `thread` id; `--html` forces HTML, otherwise the suffix decides (`.html`/`.htm` → HTML with a sidebar of every branch, else Markdown); the default is `yak-<thread>.md`/`.html` in the context `cwd`, a directory argument gets the default name inside it, and the reply is the written path |
| `status` | resident | `/status` command rendering the live session context supplied to `run_command` |
| `plugin_status.py` | resident, read-only | `plugin_status` tool and `/plugins [PLUGIN]` command: inspect the host's opt-in extension inventory, runtime state, startup/exposure policy and resolved tool selection without activating or retrying plugins |
| `context_window.py` | resident, Python stdlib | `/context [provider/model]` (alias `/ctx`) prints a context-window occupancy bar for the active model and configured window, with near/at auto-compaction warning; `/context all` lists every configured provider/model window from `config.json` (`models.options["provider/model"].context_window` or provider options); another configured model projects the current conversation estimate onto its window and notes which model the session is actually using |
| `providers/main.py` | resident, Python stdlib | provider plugin owning `codex` (`wire: "responses"`) and `gemini` (`wire: "native"`): registers `/login` and `/logout` for ChatGPT OAuth (`auth.json`, PKCE loopback callback on `127.0.0.1:1455` and headless `/login <redirect URL>`, model catalog and cache at `extensions/providers/chatgpt_metadata.json`), API-key provider presets from `presets.json` (`/login <preset>`, `/login custom`, `/logout <name>`), and native Gemini streaming with signed thought replay and metadata cache at `extensions/providers/gemini_metadata.json`; helper backends live in `chatgpt.py` and `gemini.py`; see [provider plugins](#provider-plugins) |
| `compact` | resident | `/compact [focus]` command; its `{"action": "compact", "focus": ...}` reply asks the host to fold the context now: the fold engine stays core, only the command surface is the extension |
| `thinking.py` | resident | `/thinking [level]` command; `{"action": "thinking", "level": ...}` sets the session's effort and saves the global `models.thinking` default, bare `/thinking` opens the host effort picker, and `off`/`default` restores the model default: the core owns the request wire, the command surface is the extension |
| `webfetch` | resident | the page fetcher; the one way off the machine; exec-tier. On a deepseek-model session a failed or JS-hollow direct GET retries via DeepSeek's Fetch API (server-rendered Markdown, `markdown: true` forces it; key from `DEEPSEEK_API_KEY` or the deepseek provider in config.json) |
| `templates/` (`template.py` / `template.rs` / `template.js`) | templates | starter templates in the three languages, kept outside plugin discovery; copy one into `~/.yak/extensions/<name>` or `.yak/extensions/<name>` and edit its USER SECTION. `template.js` runs as-is under node >= 23.6 (native type stripping), bun and deno work too; `template.rs` is compiled by the host with rustc, content-hash cached |
| `r_stats.R` (+ `r_stats.yak.json`) | script tool, R | base-R numeric summary; its sidecar launches it with `Rscript --vanilla` and declares the lazy catalog, no R packages required |
| `bioinformatics/` | resident, Python | native search-and-call access to 74 bioinformatics providers (357 capabilities), paginated discovery and provider constraints; no MCP backend; [installation, dependencies and constraints](../extensions/bioinformatics/README.md) |
| `mcp_bridge.py` | resident | mounts an MCP server (stdio or streamable HTTP) as one `<server>__<tool>` per MCP tool; config in `mcp_bridge/config.json`; a server declaring the `resources` capability also mounts `<server>__resources` + `<server>__resource`; `defer: true` mounts `<server>__search` + `<server>__call` instead of the server's whole list: the model searches the cached tools/list by name/purpose and calls through the bridge |
| `subagent/main.py` | resident | runs another `yak` in its own context window against an agent definition from `~/.yak/extensions/subagent/agents/` or `.yak/agents/`; `fork: true` runs the child on a forked branch of this conversation instead (`--session <id> --fork`, the parent thread id taken from the call frame's `context`) |
| `evolve/` | resident, Python stdlib | automatic task-end memory/skill review in a restricted child yak; reuses `memory` and `skills`, with `/refine [focus]` for manual review; see [automatic learning](usage.md#automatic-learning) |
| `session_log.py` | resident (lazy catalog) | the `session_log` tool: a bounded read over this conversation's persisted thread file, `list` gives one row per round (positions), `show` replays full rounds from/to, so rounds and tool results the context projection dropped (compaction, output caps) can be recovered instead of lost; reads `context.thread` off the frame, never guesses it |
| `skills` | resident | SKILL.md discovery as a plugin: the `<available_skills>` system-prompt section, the banner/`/help` skill list and every `/skill:<name>` command: the user namespace (`~/.yak/extensions/skills/`: real dirs are self-owned skills, symlinks are collection installs out of the unscanned `repos/` store, provenance in `registry.json`), `~/.agents/skills`, and project-level (nearest `.yak/skills`/`.agents/skills`/`.llm/skills`/`.yak/extensions/skills`; bounded by the git root) homes, project shadowing user by name; `skill_manage` maintains real-directory skills through guarded reads/writes (`references/` and `templates/` helpers included) and `/curator` indexes, dedupes, archives, installs and uninstalls them; see [automatic learning](usage.md#automatic-learning) |
| `repeat_guard.py` | resident | a `tool_call` deny gate for stuck loops |
| `approval` | resident | the mode gate: config-driven asking with no rule files: per-tool `agent.tools` policies (`deny`/`prompt`/`allow`) and the optional `agent.approval` mode (`off` / `exec` / `write`, applied to the call frame's `tier`), behind `gate: true`; `/approval` prints the effective mode and policies, `/approval off|exec|write` overrides the mode for the session and `/approval reset` returns to config; the nearest project `.yak/config.json` layers on top of the user config and can only tighten it (a project `allow` that would loosen the user policy is ignored with a warning); `--approval allow` is a CLI flag, not a gate `allow`, and never bypasses a gate `deny` |
| `blacklist.py` | resident | the command gate: hard refusals (sudo, `mkfs*`, `dd`, fork bombs, device writes, whole-filesystem `rm`) and the ask-list (`~/.yak/extensions/blacklist/blacklist` + the nearest project `.yak/blacklist`, `!` re-allows, `#` comments), behind `gate: true`; `/blacklist` prints the rules summary; `approval_granted` spares a matched pattern for the session. Independent of `approval`: both may be installed, and the core merges their verdicts |
| `permissions.py` | resident | the argument-pattern gate: `deny`/`ask`/`allow` rules on a call's arguments: `path` for `write`/`edit`/`read` (resolved against cwd, `..` folded, glob), `command` for `bash` (whitespace-collapsed glob over the whole string and each segment; lexical, not shell parsing) and `domain` for `webfetch`: in `~/.yak/extensions/permissions/rules.json` plus the nearest project `.yak/permissions.json` (project rules only tighten; its `allow` rules are ignored with a warning), behind `gate: true`; the strictest matching decision wins, a malformed rules file denies every call, `/permissions` prints the rules |
| `hooks.py` | resident | declarative shell hooks: `hooks.json` in `~/.yak/extensions/hooks/` plus the nearest project `.yak/hooks.json` (runs first) maps events to shell commands: the event frame arrives as JSON on stdin with `YAK_EVENT`/`YAK_CWD`/`YAK_TOOL` set; `tool_call` hooks are a gate (`deny`/`ask`/`allow`, optional `args` rewrite, fail-closed by default), `tool_result` hooks may replace or append to the result (`{"content"|"append": ..}`), other events run for side effects, and the host `shutdown` frame runs `session_end` hooks; malformed files/entries are named on stderr and skipped; `/hooks` prints the configuration |
| `bash_bg.py` | resident (lazy catalog) | session-scoped background shell jobs: `bash_bg` starts a command in the background (`detach: true` lets it outlive the session), `bash_bg_list`/`bash_bg_read` inspect it and `bash_bg_kill` terminates its process tree; the shell matches the core `bash` tool (`YAK_SHELL` or the platform default), output and the exit status land under `extensions/bash_bg/jobs/` (0600), jobs still running at shutdown are terminated unless detached, earlier sessions' jobs are still listed, readable and killable from their recorded metadata (the pid probe is best-effort: `.exit` is authoritative, else `kill(pid, 0)` plus a `/proc` cmdline identity check on Linux), and the blacklist gate inspects `bash_bg` commands like `bash` (exec-tier) |
| `collab.py` | resident, Python stdlib | project-local independent-window coordination: atomic file claims, window presence and durable messages, delivered through `before_request`; no Git or automatic task execution |
| `team_board.py` | resident | the shared task board for `subagent` `mode: "team"` teammates: `team_task_create`/`team_task_get`/`team_task_list`/`team_task_update` (compare-and-set revisions, dependency DAG, advisory write-scope overlap warnings) and `/team`; state under `<user_dir>/teams/` |
| `session_search.py` | resident, Python | the `session_search` tool over a disposable SQLite FTS5 index of the persisted transcripts (`search`, `read`, `reindex`); active branch by default, thread/turn/role provenance on every hit, transcripts never modified |
| `vector_search.py` | resident, Python | the `vector_search` tool: explicit `add`/`search`/`delete`/`list` over SQLite-stored embeddings with an exact cosine rank, no vector database; `vector_search/config.json` names the OpenAI-compatible embeddings endpoint, key (`${ENV}`) and model, and a collection is pinned to that identity |
| `workspace_checkpoint.py` | resident | workspace snapshots, no git required: a `turn_start` full mirror + `session_before_tree` roll-back that `/tree` rides, plus a `tool_call` observer that snapshots the files `write`/`edit` are about to touch (`YAK_CHECKPOINT_BASH=1` mirrors the whole tree before `bash` too) and an `/undo [N]` command that walks those pre-tool snapshots back (consumed as it goes; files the rolled-back call created are removed again) |
| `notify.py` | resident | an `approval`/`agent_end` subscriber that raises a desktop notification; approval prompts and finished answers reach you outside the terminal; in Konsole a native bell notification returns to its originating tab when clicked |
| `model_here` | resident | the project-model pin: `/model-here` reads and writes `models.default` in `<project>/.yak/config.json`, honored inside the project |
| `model_pin.py` | resident | the per-directory model and thinking pin, kept automatically: an `agent_start` subscriber that writes `{"<cwd>": {"model": "<model>", "thinking": "<level-or-null>"}}` (legacy string entries still read as model-only) into `<user_dir>/extensions/model_pin/pins.json` for non-subagent tasks, so a child model or effort cannot change the next session’s default |
| `websearch` | resident | a `/web` command plus `web_search` tool; DeepSeek's Search API (model-facing summaries, query operators like `site:`/`lang:`/`after:` pass through) when the session's model is a deepseek one, key from `DEEPSEEK_API_KEY` or the deepseek provider in config.json, then Brave's Search API when `BRAVE_API_KEY` is set, else a keyless DuckDuckGo→Wikipedia chain |
| `ssh.py` | resident | remote access over plain `ssh` subprocesses with hardened arguments (BatchMode, no forwarding, host keys pinned in the extension's own known_hosts); `ssh_exec`/`ssh_read`/`ssh_write` and a `/ssh` status command; hosts in `extensions/ssh/ssh.json` |
| `workflow/main.py` | resident | resumable graph orchestration: JSON graphs of agent/tool/router/parallel/human/subgraph nodes, each agent node its own model and tool subset run as a `yak --json` child; append-only event logs under `~/.yak/extensions/workflow/runs/`, replay-based resume, `/workflow` commands and a `workflow_run` tool; graphs live in `extensions/workflow/graphs/`; their format is documented in [the workflow README](../extensions/workflow/README.md) |
| `compact_summary` | resident | the Python full-replacement shape of the `compact` seam: its sidecar declares `"model": true`, and a `compact` event's `dropped_prefix` (the bounded serialization the built-in summarizer would see) is sent to one `model_request` round with this plugin's own summary format, answered as `{"decision": "compact", "summary": ..}`; the dropped tool results always ride along as a `preserved` digest block. Anything failing (no prefix, model error or empty text, a 110s in-plugin deadline) falls back to the digest-only reply and the built-in summarizer. No node needed |
| `compact_model.js` | resident, JavaScript | the same seam's JavaScript shape, predating `dropped_prefix`: its sidecar declares `"model": true`, the handler reads the thread file named in the frame context, walks the active branch, sends one `model_request` and answers `{"decision": "compact", "summary": ..}` — full wire-fidelity turns under its own byte ceiling where the bounded prefix would lose too much; failing open to the built-in summarizer on anything going wrong. Needs node >= 18 |
| `history_search.py` | resident (lazy catalog) | the `history_search` tool: bounded read-only search over the user's persisted line-editing history (`history.jsonl`), case-insensitive AND terms over input text and timestamps, newest first, paginated; never writes history — `session_search` is the conversation-transcript counterpart |
| `websearch-js.js` | resident, JavaScript | `web_search` in native-fetch JavaScript: Brave (when `BRAVE_API_KEY` is set) → DuckDuckGo → instant answers → Wikipedia. The Python `websearch` keeps the DeepSeek branch; this one shows the language surface. Install both and the registry shows the newcomer as `websearch-js__web_search`: the documented collision shape |
| `scheduler` | resident | entries in `~/.yak/extensions/scheduler/schedules.json` (`at "HH:MM"` or `every_minutes`) fire standalone `yak -p` runs in the background, transcripts under `~/.yak/extensions/scheduler/logs/`; `/schedule` lists, pauses and fires by hand; a malformed entry is named once and skipped instead of blocking the schedules after it |
| `review_gate` | resident | `/review [focus]` spawns a read-only `yak --json` child (its own model, or `$YAK_REVIEW_MODEL`) over the uncommitted diff and returns the reviewer's verdict |
| `todo_board` | resident | `todo_read`/`todo_write` tools keep a persisted {step, status} board per working directory (at most one `in_progress`) in `~/.yak/extensions/todo_board/todos.json`, rendered live as a lane row while a write runs; `/todos` shows what was left open |
| `autolint.py` | resident | a `tool_result` observer that runs the written/edited file's formatter or linter and appends its diagnostics to what the model reads next: the cheapest moment to fix style; check-only by default (`AUTO_FIX = True` runs the formatter's write mode first), and the thread file keeps the tool's own result |
| `session_context.py` | resident | a `system` section computed at session start, project, git branch/state, last commit and optional `.yak/rules/*.md` rule text, so the model starts knowing where it stands (the startup snapshot, not a live feed) |
| `stop_guard.py` | resident | `/goal <text>` records a task's success condition (`~/.yak/extensions/stop_guard/goals.json`) and `/go [note]` submits it back as one continuation round, goal, previous answer and "keep working or declare DONE:", advancing a long objective one deliberate round at a time; deliberately a command, not an automatic stop hook |
| `usage_tracker.py` | resident | a `turn_end` ledger (`~/.yak/extensions/usage_tracker/usage.jsonl`) plus `/usage [today\|month\|all]` totaling tokens by model, with an estimated cost when a `prices.json` beside the script maps model names to USD per million tokens (unmatched models report tokens only); subagent children are flagged `subagent: true` |

## Discovery

| Home | Notes |
|---|---|
| `.yak/extensions/` (nearest walking up from cwd) | project copy, wins by name |
| `~/.yak/extensions/` | user-global |

Each home supports single-file extensions and directory extensions. A directory `<name>/` has one entry: `main.yak.json` can select it with `entry`; otherwise discovery uses `main.py` (run with Python, no executable bit required), executable `main`, or `main.exe` on Windows, in that priority order. Its identity is the complete directory name; directory entries win over same-name files within one home. Discovery never recursively executes helper files. Optional directory manifests live at `<name>/main.yak.json`. Configuration, caches and user content can live alongside the entry without becoming extensions. Project extensions take precedence over user extensions. An absent home is ignored; an unreadable home or invalid manifest fails discovery with its path. A file is either a **script tool** (it carries a manifest header, see below) or a **resident extension** (anything else, with either a sidecar `command` or an executable entry: the exec bit on unix; on Windows one of `.exe`/`.bat`/`.cmd`/`.ps1`, or a `.py` file launched with `python -u`). Config keys:

```json
{
  "extensions": {
    "disabled": ["websearch"],
    "tool_timeout": 120
  }
}
```

`disabled` matches a single file's stem, a directory extension's directory name, or a script tool's declared manifest name. Disabling keeps installed code and data intact so it can be enabled again without reinstalling.

### Plugin-owned files

Keep each plugin's code and data together: single-file plugins stay single files (`<name>.py` or the shipped executable name), with their owned data directory, when needed, beside them as `<name>/`. Use a directory extension `<name>/main.py` only when it ships helper modules or bundled content. Repository plugins and their bundled content use the same ownership layout under the root `extensions/`; starter templates live under `extensions/templates/` (skipped by discovery), and there is no separate `examples/` tree.

- `extensions/skills/` holds installed skills (a pre-registry `local/` subdir is migrated into the namespace on first start) and `extensions/skills/repos/<repo>/` keeps intact collection clones. `extensions/memory/` holds the global memory snapshot and lock; `extensions/commands/templates/` prompt templates; `extensions/subagent/agents/` agent definitions; `extensions/model_pin/pins.json` directory pins; and `extensions/workflow/graphs/` plus `extensions/workflow/runs/` workflow definitions and append-only logs.
- `extensions/mcp_bridge/config.json` and `cache.json` hold MCP configuration and discovery cache. `extensions/todo_board/todos.json`, `extensions/stop_guard/goals.json`, `extensions/usage_tracker/usage.jsonl`, `extensions/scheduler/schedules.json` plus `logs/`, `extensions/ssh/ssh.json` plus `known_hosts` and `ctl/`, and `extensions/hooks/hooks.json` hold the todo board, goals, usage ledger, schedules and run transcripts, SSH hosts/pinned keys/control sockets, and the user-level hook list. `extensions/permissions/rules.json` holds the argument rules (a project `.yak/permissions.json` is read in place); `extensions/bash_bg/jobs/<id>.{log,exit,json}` holds each background job's output, exit status and metadata; `extensions/providers/chatgpt_metadata.json` and `gemini_metadata.json` cache discovered provider model metadata (context windows, output limits) for the provider plugin. A project `.yak/hooks.json` is read in place.
- Legacy workflow graphs and logs under `workflows/` remain readable; existing runs resume in their original files rather than silently relocating history. A pre-layout root file (`todos.json`, `goals.json`, `usage.jsonl`, `schedules.json`/`scheduler-logs/`, `ssh.json`/`ssh_known_hosts`, `blacklist`) is migrated into its plugin home once on first start, never overwriting an existing destination.

Updating the yak binary does not rewrite user-installed plugin scripts or move user data. To migrate an existing single-file plugin, stop its process, keep the script under its single-file name, install the matching updated example, and move its owned files together into `<name>/`.

- Move root `skills-src/` clones to `extensions/skills/repos/` before removing obsolete skill symlinks; a leftover `extensions/skills/local/` is migrated into the namespace automatically on the next start.
- Move root `commands/`, user-level `agents/*.md` (to `extensions/subagent/agents/`; a project `.yak/agents/` is still read, losing to the plugin home) and `model-pins.json` to the plugin-owned locations above.
- Move MCP's old `mcp.json` and `mcp_cache.json` to `config.json` and `cache.json` in the `mcp_bridge/` plugin home (a `config.json` directly beside `mcp_bridge.py` is still read as the legacy layout, with a warning in the extension log).
- The former `pkg/` directory is no longer scanned. Copy any extensions, skills or prompt templates you still use into the homes above.

Preserve credentials and repository contents; do not overwrite existing destinations or delete plugin-owned user files during an update. Restart or `/reload` after migration. The core still reads the legacy root pin table, with a warning, until that migration is complete.

The memory plugin migrates a legacy `<user_dir>/LLM.md` to `<user_dir>/YAK.md` before injecting or accessing global memory. The core's historical `~/.llm` → `~/.yak` directory move preserves filenames and leaves this plugin-owned rename to memory.

Migration uses an atomic hard link followed by removing the legacy filename, so even a concurrently created `YAK.md` cannot be overwritten. If the filesystem does not support hard links, migration fails explicitly and retains `LLM.md`; it does not fall back to an overwriting rename.

If both memory files exist, or migration fails, the plugin reports an explicit error rather than overwriting a file or silently omitting memory; during `initialize` this is a protocol `error` reply, so the host reports the failure instead of seeing closed stdout. Resolve a conflict by reviewing and merging the files manually.

### The sidecar manifest: `<stem>.yak.json`

An extension file may declare its identity, environment and launch command in an optional sidecar, `<stem>.yak.json` beside it (for both residents and script tools). Directory extensions always use `main.yak.json`, including when `entry` selects a different filename:

```json
{
  "version": "1.2.0",
  "env": ["AWS_*", "DEPLOY_TOKEN"]
}
```

- `version` is informational: `/status` and the banner show the plugin as `stem@version`.
- `protocol_version` optionally declares the extension protocol generation. This yak supports the positive integer `1`; an unsupported version or a non-integer value is an error before the extension starts. Omitting the field preserves compatibility with existing plugins. This is independent of the informational plugin `version` and the yak binary version. Resident initialization can also declare `protocol_version`; see [protocol compatibility](#protocol-compatibility).
- `env` narrows every spawn of the extension to a small baseline (`PATH`, `HOME`, `TMPDIR`, `LANG`, `TERM`) plus the variables matching the patterns (`*` wildcard, exact otherwise). Absent, or no sidecar at all, inherits the full environment, as always. Declare only what the extension genuinely reads: a whitelist is a trust statement, and a sidecar without the extension file itself stays inert.
- `initialize_timeout_secs` optionally sets the resident's total spawn-and-initialize budget (positive integer seconds, at most 3600; default 10). Malformed values fail discovery. Use a per-plugin budget for genuinely slow initialization rather than raising deadlines for every resident; script tools have no initialize handshake.
- `command` is an optional nonempty array of strings: program first, then fixed arguments. The host appends the entry file path, then the tool argument in `arg-mode: argv`. This overrides the script header's `interpreter`, the default Python launcher and automatic Rust compilation. Tokens support `${ENV_VAR}` expansion. No shell parses them: paths with spaces stay one token, and shell operators have no special meaning. A bare program name resolves through the inherited `PATH`; use an absolute program path to pin a runtime. Relative program paths resolve from the agent's working directory, not the plugin directory.
- `entry` is directory-only: a nonempty relative file path inside the extension directory, without `..` components. The selected file must exist. It can be non-executable when `command` is provided or when it is a manifest script tool; otherwise normal executable requirements apply. For an explicitly selected `main.py`, the existing Python default still applies. Single-file sidecars cannot declare `entry`.
- `model` (boolean, default false) declares that this resident may send `model_request` frames. See [`model_request` under Messages](#messages). Script tools have no resident loop and cannot ask, whatever their sidecar says.
- `providers` (list of nonempty kind strings, default none) declares the provider kinds a resident plugin owns. See [Provider plugins](#provider-plugins). The `initialize` reply must advertise exactly these kinds. It cannot be combined with `lazy` or a script tool; provider plugins are eager residents.
- Unknown keys are ignored; a malformed sidecar fails discovery loudly (it declares a security boundary: half-applying one is worse than refusing the plugin). The sidecar file is never scanned as an extension and does not claim the stem.

`/reload` re-discovers and respawns everything, incrementally: an unchanged healthy resident keeps running untouched (its child process, tool state and live progress survive the reload). New and changed entries start, removed entries stop; a failed protocol handshake or a dead/failed required resident is also retried on explicit reload. An optional resident whose startup handshake fails or times out degrades alone: it warns dimly and contributes no live surfaces (statically declared tools may remain visible but must pass activation validation); `/status` shows the failure reason. Discovery errors, including malformed or incompatible sidecars, abort discovery rather than partially applying configuration. Extension stderr is kept in a 20-line diagnostics tail: stray stdout that is not valid protocol lands there too.

### Required plugins

Use `extensions.required` in the user `config.json` when a plugin must be available for a session, for example an approval policy:

```json
{
  "extensions": {
    "required": ["approval", "blacklist"]
  }
}
```

Names identify resident file stems, directory names or script-tool owners, not display versions. A script tool can also be required by its declared tool name. The list must contain nonblank strings; a malformed list is an error, never silently filtered. It does not install or enable anything: a required plugin that is missing, disabled or failed prevents session startup. Ordinary optional residents retain their independent startup degradation.

Requiring a lazy resident opts into starting and validating its handshake at startup rather than deferring it until first use. Required script tools must be discovered, but their interpreters and results cannot be verified without executing the tool: required status does not run a script-tool call as a probe.

Startup and `/reload` read the requirement list. Task and tool boundaries check the loaded requirement without rereading configuration; shell escapes and extension commands also refuse execution while it is unsatisfied. A required resident that dies is not silently restarted at those boundaries: fix the plugin and `/reload` to perform a fresh handshake. A reload that rebuilds the host but cannot satisfy the new requirement leaves execution blocked; diagnostic commands and another `/reload` remain available. This includes a valid JSON configuration with a malformed `extensions.required` value. A discovery failure leaves the previously loaded host unchanged. Invalid JSON or a non-object configuration root retains the existing fatal configuration-error behavior.

This requirement belongs to user configuration, not to a plugin's own manifest. It is a readiness requirement, not a sandbox, a guarantee about advertised policy behavior or a claim that installed plugin code is safe.

### On-demand pure-tool plugins

A pure-tool resident can declare its complete static tool catalog with a `lazy` object in its sidecar. By default, this defers startup and exposes tools only through discovery. Tool exposure and process startup can also be selected independently:

```json
{
  "lazy": {
    "description": "Query a specialist database",
    "tools": [{
      "name": "lookup",
      "description": "Look up a record by its identifier",
      "keywords": ["record", "identifier", "记录"],
      "tier": "read",
      "timeout_secs": 600,
      "parameters": {
        "type": "object",
        "properties": {"id": {"type": "string"}},
        "required": ["id"]
      }
    }]
  }
}
```

The resident-only `lazy.exposure` and `lazy.startup` fields select independent policies:

| Field | Value | Behavior |
|---|---|---|
| `exposure` | `"discovery"` (default) | Keep individual schemas out of model requests; expose tools through the shared catalog. |
| `exposure` | `"direct"` | Mount each statically declared tool directly, without requiring a catalog search. |
| `startup` | `"on_call"` (default) | Start and validate the resident on its first call. |
| `startup` | `"eager"` | Start and validate the resident during discovery. |

For example, adding `"exposure": "direct", "startup": "on_call"` inside `lazy` exposes full tool schemas without starting the resident until a tool is used. `"exposure": "discovery", "startup": "eager"` prewarms a resident while keeping individual schemas out of requests. Existing declarations without these fields retain their behavior. A required resident is still started and checked before model traffic, regardless of its startup policy.

Discovery reads the static declaration rather than probing for tools. A declaration carries the same per-tool knobs a live handshake does (`tier` and `timeout_secs`), because the call it enables is not necessarily quick (a GUI wait, a remote build). Optional per-tool `keywords` are a list of nonblank strings used for search; they need not appear in the runtime handshake. With discovery exposure, the host mounts two shared tools instead of individual tool schemas:

- `extension_search` searches the static catalog by plugin/tool name, keywords and descriptions and returns whole argument schemas by default (`detail: "full"`). Matching is case-insensitive: `match: "all"` (default) requires every whitespace-separated query term, while `match: "any"` explicitly allows partial matches. `plugin` and `tier` filter by exact plugin identity and permission tier. Exact tool/identity matches rank before exact plugin matches; remaining results rank by relevance, favoring tool names and keywords over descriptions, with stable ordering for ties. `detail: "summary"` returns compact identity/tier/description lines without schemas; search a selected `plugin/tool` (or `plugin__tool`) identity with full detail to obtain its schema. `limit` (1–25, default 8) and 0-based `offset` page results with a `[matches a–b of N; next_offset: k]` footer; each page stays within a 32 KiB budget, schemas are never cut mid-JSON, and one entry that cannot fit alone is a loud error naming the tool. Unknown-target and no-match diagnostics list at most eight sampled names plus the total and suggest query changes or pagination. Searching does not start plugins, silently relax matching, or add an extra round trip to the default full-detail path.
- `extension_call` accepts `plugin`, `tool` and an `args` object. It validates the selected arguments, starts only that plugin, performs the normal `initialize` handshake, then forwards the call and session context. Subsequent calls reuse the process. A dispatched lazy call is never automatically replayed after a lost reply: its effect may already have happened. A later, separate call may restart the failed process.

Directly exposed tools follow normal per-tool approval policies; discovery calls retain the dispatcher and target approval checks described below. Both exposure modes validate the static contract before executing a tool and never automatically replay a dispatched call after an uncertain failure.

The declaration is a contract, not a cached guess. A resident's initialization must agree with the declared tool names, parameter schemas, tiers and effective per-tool timeouts (positive `timeout_secs` values are compared after clamping to one hour; zero or absent means no override); a description difference is accepted. It may not contribute commands, event subscriptions, system sections, skills or an approval gate. Such surfaces must start eagerly; a mismatch is an explicit activation error. Keep declarations in sync with implementation; the shipped catalogs have a dependency-free parity check in `.github/lazy_manifest_test.py`.

A manifest script tool can use `"lazy": {"description": "..."}` without `tools`: its script header remains the single source of its name, schema and tier. Its schema is discoverable through the shared catalog, while execution still starts a fresh process per call. Resident-only `exposure` and `startup` settings are not accepted for script tools.

The shared dispatcher is exec-tier. Its outer call and the resolved target both pass through normal approval gates, so a target's existing deny/prompt policy still applies; a declared read tier cannot downgrade the outer dispatcher. `--tools` also controls access: selecting a lazy target by tool name, plugin name or `plugin__tool` retains the shared entry points but restricts their catalog to selected targets. For example, `--tools webfetch` enables only that target through the dispatcher. Selecting only the generic entry points, without naming targets, grants catalog-wide access; mixing an entry point with target names stays restricted to those targets; `-extension_call` removes execution access even if a target was selected. `-webfetch` excludes that target in modifier mode. The resolved selection is retained across model switches and `/reload`, so rebuilding the registry cannot silently broaden access. Tools with discovery exposure are not individually exposed in the model tool list; tools with direct exposure use normal tool selection and are not part of the shared catalog. `extensions.disabled` prevents catalog discovery and execution altogether.

An enabled plugin waiting for its first call is shown as `(dormant)`, not `(failed)`. Changed on-call entries become dormant again on `/reload`; changed eager entries start again, and unchanged residents retain their state. Missing runtimes and startup failures surface on use for on-call residents, or at startup for eager residents, not as silent empty results. Deferring startup moves unused-plugin process cost off the session's hot path; discovery exposure also avoids individual schema cost, though the shared discovery tools still have a small token cost.

### Read-only plugin diagnostics

The optional `plugin_status.py` resident provides the read-tier `plugin_status` tool and `/plugins [PLUGIN]` command (`/plugins -h` shows usage). Install it only when wanted; it is not a built-in tool. It has no event hooks or approval gate, does not read plugin files or configuration, and never starts, restarts or calls the plugins it inspects.

The tool lists plugin summaries by default. Use an exact identity and `detail: "tools"` to inspect tool tiers, timeout overrides and selection:

```json
{"plugin": "kernel", "detail": "tools", "limit": 10, "offset": 0}
```

`limit` is 1–50 (default 10), `offset` is zero-based, and `next_offset` indicates another page. Summary pagination counts plugins; tool-detail pagination counts the specified plugin's tools. Identities are case-sensitive. Unknown identities are reported as `not_discovered`; names on the observed configuration's denylist are reported as `configured_disabled`, not presumed installed. Disabled plugin files are not scanned, and configuration changes still need `/reload`.

The host generates `extension_inventory` only when an initialized resident explicitly subscribes with `"context_fields": ["extension_inventory"]`. Unlike legacy context fields, this inventory is omitted from unprojected full-context frames. It contains:

- `observed_at_ms`: host observation time in Unix milliseconds; observations across plugins are not atomic.
- `plugins`: plain identities and versions, resident/script kind, startup/exposure policy, declared or advertised tool names, tiers, timeout overrides, command counts and bounded host failure reasons. It does not include launch commands, environment variables, paths, schemas or stderr tails. A plugin-generated failure reason may itself contain sensitive text; do not put secrets in errors.
- `selection`: the session's selected direct tools with their actual collision-renamed names, selected discovery/call surfaces and resolved lazy-target restriction. Each tool also has `selection.callable`, `selection.discoverable` and its direct `selection.exposed` name. These describe tool selection, **not approval authorization** or runtime readiness.
- `configured_disabled`: configured disabled names observed at a session-context boundary, not a fresh disk scan on every call.

Resident states are `dormant` (not started), `ready` (running at observation), `failed` (a recorded host/handshake failure) or `stopped` (a previously initialized resident is no longer running). Scripts use `declared`: runtime dependencies have not been checked and execution would start a fresh process. Unspecified timeout overrides remain null, rather than guessing a dormant resident's eventual handshake defaults.

The inventory is rebuilt at session-context boundaries and its runtime observations are refreshed at tool approval gates, so a later diagnosis can see a plugin activated earlier in the same task. `/plugins` receives a newly built command context. Concurrent changes can still occur after observation. No health-check request, initialization or tool replay is issued. Normal tool selection, approvals and required-plugin readiness still apply to the diagnostic tool and extension command; built-in diagnostic surfaces remain available if a broken required plugin blocks plugin execution. An older host without the inventory produces an explicit error, never an empty healthy report.

### Choosing Python, Node or R

For a directory extension, select any language explicitly in `main.yak.json`:

```json
{
  "entry": "main.R",
  "command": ["Rscript", "--vanilla"]
}
```

This launches `Rscript --vanilla <entry-path>`. For Node use `"entry": "main.js"` and `"command": ["node"]`; for a specific Python environment use `"entry": "main.py"` and `"command": ["/absolute/path/to/.venv/bin/python", "-u"]`. A single-file `stats.R` can instead have a `stats.yak.json` containing only `"command": ["Rscript", "--vanilla"]`.

Without an explicit command, directory `main.py` uses `python3 -u` on Unix and `python -u` on Windows; a single-file `.py` resident or script tool on Windows uses the same `python -u` launcher (a script tool keeps its declared `interpreter` when it names one), while on Unix its shebang and exec bit apply. Other executable entries run directly (on Unix the shebang chooses their interpreter); script tools can declare `interpreter` as below. yak does not activate `.venv`, inspect `.python-version` or `.nvmrc`, install runtimes, or choose a different interpreter after a launch failure. Activate your environment before starting yak, use a version manager already on `PATH`, or pin an absolute interpreter path in `command`. Missing runtimes surface as extension/tool errors.

To try the base-R example, copy the complete directory (including its manifest), then restart or `/reload`:

```sh
mkdir -p ~/.yak/extensions
cp extensions/r_stats.R extensions/r_stats.yak.json ~/.yak/extensions/
Rscript --vanilla ~/.yak/extensions/r_stats.R '1,2,3,4'
```

The script prints count, mean, median, minimum and maximum; it rejects empty or non-finite inputs. As a yak tool it exposes `r_stats` with a `values` string argument. No R packages are needed. An R resident extension uses the same entry configuration, but implements the [resident protocol](#resident-extensions); JSON handling typically uses `jsonlite`, protocol replies must be flushed, and stdout is reserved for protocol messages.

## Script tools

A comment header on any script makes it a tool. The host spawns it **per call**, feeds the arguments, collects stdout as the result and owns timeout and size caps. No exec bit needed: declare an interpreter and the host runs the script through it (this is what makes the form work on Windows too).

```python
#!/usr/bin/env python3
# --- yak-tool: charcount
# description: count characters, words and lines of a text
# args: text (string) the text to measure
# arg-mode: argv
# interpreter: python3
# timeout: 10
import sys
text = sys.argv[1] if len(sys.argv) > 1 else ""
print(f"{len(text)} chars · {len(text.split())} words")
```

Manifest fields (lines of `#` or `//` comments after the `--- yak-tool:` marker, until the first non-comment line):

| Field | Meaning |
|---|---|
| `--- yak-tool: <name>` | the marker + tool name (required) |
| `description: <text>` | shown to the model in the tool list |
| `args: <name> (<type>) <desc>` | one schema property; repeatable. Types: `string`, `int`/`integer`, `number`/`float`, `bool`/`boolean`, `list`/`array`. Every declared arg is required |
| `arg-mode: argv` | exactly one declared argument (required); its value arrives as plain `argv[1]` instead of stdin JSON |
| `interpreter: <prog>` | run the file through this program (`${ENV}` expanded); without it the file runs itself |
| `timeout: <secs>` | per-call timeout; default `extensions.tool_timeout` (120s) |
| `tier: read\|write\|exec` | trust tier the read-only parallel batch groups by; default `exec` |

Invocation contract:

- default mode: the arguments object arrives as **one JSON line on stdin** (`{"text": "..."}`)
- `arg-mode: argv`: requires exactly one declared argument, delivered as `argv[1]` as plain text; an absent value fails the call rather than being replaced with an empty string
- stdout is the tool result (stderr is appended when non-empty; both are capped)
- exit code `0` → normal result, anything else → error result (the exit code is appended)
- timeout → the call is interrupted and returned as an error result
- cwd is the agent's working directory
- script tools are exec-tier unless the manifest declares otherwise: a gate plugin sees them like any other call (see below)

### Rust script tools

A `.rs` file with the same header is a script tool too. Rust has no interpreter, so the host compiles it instead: the first call runs `rustc --edition 2021 -O` and caches the binary under `~/.yak/tmp/rs-cache/<stem>-<content-hash>` (rebuilt only when the source changes; the cache rides the weekly tmp sweep). The compile shares the tool's timeout and rustc's stderr reaches the tool log, so a broken tool fails with its diagnostics.

```rust
// --- yak-tool: rustgreet
// description: greet a name
// args: name (string) the name to greet
// arg-mode: argv
fn main() {
    let name = std::env::args().nth(1).unwrap_or_default();
    println!("hello, {name}");
}
```

The stdlib is what a bare `rustc` gives you: no crates, no Cargo project, single-file sources only (the manifest header lines are comments, so they compile as-is). Crates need a real build; for that build a binary the normal way (`cargo build --release`) and drop the executable in as a resident extension instead. A missing rustc is an error with install instructions (rustup or a system package), never a silent fallback.

## Resident extensions

For hooks, commands and multi-call tools: the process is spawned **once** per session and speaks one JSON message per line over stdio. stdout carries only the protocol: anything else goes to the diagnostics tail. stderr is the human channel, and while a call is in flight it is also **live progress**: every line the extension prints is shown in the session's tool log for that call (dim, same as a tool's own output) and none of it reaches the model: the tool result stays exactly the string your reply carries. Use it for "found 3 of 50 files" reporting from a long tool; the buffer is bounded (the last 64 lines per call) and drained when the next call starts, so stderr is progress, never a result channel.

### Lifecycle

1. Host spawns the file (cwd = agent working directory): at session startup for eager residents, or on the first delegated call for a resident with a `lazy` catalog.
2. Host sends `initialize`; the total spawn-and-initialize budget is **10s**, or the sidecar's explicit `initialize_timeout_secs`.
3. Requests flow: `call_tool`, `run_command` and reply-bearing `event` hooks are dispatched once and answered by id.
4. On exit or `/reload`: host sends `shutdown` and closes stdin (EOF), giving all residents one shared 1s grace to exit cleanly before killing remaining process trees. A dead or dormant resident (eager or lazy) may be revived or started before a later dispatched request (tool call, command or reply-bearing hook), never by replaying a request whose frame was already written: after a broken pipe, timeout or other uncertain transport failure the host reports that the effect may already have happened. `/reload` still re-reads the discovery dirs.

Observational events are not dispatched requests: the host emits them only to a live connection (`reply_expected: false`); if the resident is dead or delivery fails, the failure is recorded in the extension diagnostics without respawning it.

### Protocol compatibility

The supported protocol generation is `1`. A resident may declare it in the `initialize` result:

```json
{"id": 1, "result": {"protocol_version": 1, "tools": [], "events": []}}
```

The optional sidecar declaration and the optional initialization declaration are checked independently. Omitting either is allowed for legacy plugins; explicitly supplying an unsupported generation, `null`, a string, a boolean or a non-positive/non-integer number is an error, not a request to use a default. The host validates the handshake before mounting any tools, commands, hooks or prompt sections. This check also applies to lazy activation and a resident's restart handshake. Correct an incompatible plugin and `/reload` before trying it again; the host never replays a dispatched tool call to negotiate compatibility.

The outer request field `"v": 1` describes the message envelope. Existing replies may omit `v`; if a reply supplies it, it must match the supported envelope version. It is not the informational plugin `version` string or the host binary version sent in `initialize.params.version`. Every host-built frame is serialized through the shared JSONL serializer as one newline-terminated JSON object.

Outbound transport limits are bounded without blocking the reader or a request waiter: a single frame may be at most 32 MiB, ordinary traffic may queue up to 56 frames / 63 MiB, and the hard ceiling is 64 frames / 64 MiB with 8 frames / 1 MiB reserved for control and host replies (such as `interrupt`, `shutdown` and `model_request` replies). An oversized frame or full queue returns a loud error to the producer instead of dropping silently or blocking. A fatal writer failure (for example a broken child stdin write or a critical control/reply frame that cannot be queued, including a `shutdown` frame or its EOF close marker) records the writer error, clears queued frames so none dispatch, releases the writer, and makes all in-flight waiters fail loudly with that writer error without retrying. Inbound extension stdout is capped at 1 MiB per line; the oversized-frame sentinel fires immediately when the cap is reached without waiting for a newline, the child is killed and reaped, and waiters fail with the size error. The stderr line reader uses the same cap: an oversized stderr line is reported once and skipped through its newline, keeping the next diagnostic intact.

### Messages

Every request carries `id` (and `"v": 1`), every reply echoes it. Requests you do not understand may be ignored silently: the host times them out.

**`initialize`**: advertise what you provide:

```json
→ {"id": 1, "type": "initialize", "v": 1, "params": {"version": "0.1.9", "cwd": "/home/me/proj", "user_dir": "/home/me/.yak"}}
← {"id": 1, "result": {
     "tools":    [{"name": "deploy", "description": "Deploy the current tree",
                    "parameters": {"type": "object", "properties": {}, "required": []}}],
     "commands": ["guard"],
     "events":   ["tool_call", "turn_end"],
     "system":   "a section appended to the agent system prompt",
     "skills":   [{"name": "pdf", "description": "extract tables", "model_invocation": true}],
     "tool_timeout": 900
   }}
```

`commands` accepts legacy name strings or descriptors such as `{"name":"inspect","description":"Inspect a resource","usage":"inspect NAME","args_schema":{"type":"string"}}`. Descriptors supply optional UI metadata; names must be nonempty, omit a leading `/`, contain no whitespace/control characters, and be unique within the plugin. `description`/`usage` are strings; `args_schema` describes the existing raw `args` string, not a new structured-argument transport. The plugin still validates those arguments; the host does not interpret an arbitrary JSON Schema as authorization. Invalid declarations fail initialization. Older hosts may ignore descriptor objects, so retain string declarations when those hosts must remain supported.

`parameters` is JSON Schema for the model. The host checks required fields and declared top-level property types, with limited scalar coercion; it is not a complete JSON Schema validator. Plugins must validate nested values and constraints such as enums, ranges and patterns before performing work. `commands` and `events` may be empty lists or omitted. Each tool may carry an optional `"tier": "read" | "write" | "exec"` (default `exec`) and an optional `"timeout_secs"` override for its own `call_tool` deadline (clamped to one hour; zero or a wrong type means "use the extension/default timeout").

`params.user_dir` is the resolved yak user directory (honors `YAK_USER_PATH`), so an extension can find its global homes without guessing at `~`.

An optional `context_fields` list in the initialize result selects top-level session-context fields for subsequent calls, commands and events, for example `"context_fields": ["thread", "cwd"]`. Omit it for the full legacy snapshot; `[]` omits the frame's `context` field entirely. Missing or unknown selected fields are omitted from the projected `context` rather than failing initialization, so a plugin may name fields added by newer hosts; nested field selection is not supported, and malformed lists fail initialization. This reduces IPC payloads, not model tokens or plugin permissions. The optional [`extension_inventory`](#read-only-plugin-diagnostics) field is special: it is generated for explicit subscribers only and omitted from legacy unprojected contexts. The bundled `kernel`, `bash_bg` and `session_log` subscribe only to the fields they use; `usage_tracker` subscribes to `["qualified_model", "cwd"]` and prefers the `turn_end` frame's context over its `agent_start` snapshot.

Three more reply keys mount surfaces beyond tools and commands:

- **`system`** (string): appended to the agent system prompt for the session: the seam a skill index, a project glossary or house rules ride on (the `skills` example builds its `<available_skills>` block here). Continuations keep the stored prompt verbatim, sections included.
- **`skills`** (list of `{name, description, model_invocation?, path?, scope?, source?}`; optional provenance fields are strings): the skills your extension mounts; the banner, `/help` and `/skill:` completion list them. `model_invocation` defaults true (listed to the model in whatever `system` section you contribute). RPC adds the owning plugin name; optional provenance is advisory and never grants filesystem access.
- **`task`** in a `run_command` reply (see below).

`tool_timeout` (seconds, optional) is your own deadline for `call_tool`: ask for it when your tool legitimately runs for minutes (spawning a build, running another agent). It replaces the config default for this extension and is clamped to one hour; omit it and `extensions.tool_timeout` applies. The wait stays interruptible either way.

Tool names are registry-wide: a name that collides with a built-in or another extension is exposed as `<extension-stem>__<name>` (the wire protocol keeps the original name).

**`call_tool`**: the model invoked one of your tools (deadline: the `tool_timeout` you asked for at `initialize`, else `extensions.tool_timeout`, 120s default):

```json
→ {"id": 2, "type": "call_tool", "v": 1, "name": "deploy", "args": {}, "tool_call_id": "call_7f3"}
← {"id": 2, "result": "deployed 3 services"}
← {"id": 2, "error": "deploy script not found"}        // error tool result
```

`tool_call_id` is the model's own id for this call: key per-call state on it when several calls of your tool can be in flight (the read-only batch runs them concurrently). A script tool (`# --- yak-tool:`) does not see it: the host feeds those the arguments only.

Unless projected or omitted by `context_fields`, every `call_tool` frame also carries the live session `context`, the same shape a `run_command` frame has: `thread` (the conversation's thread id, null until the first round persists, and always null under `--no-session`), `cwd`, `model` (bare id), `qualified_model` (`provider/model`), `images` (whether the selected model accepts image input; a tool that captures screenshots reads this before it spends the capture), `context_tokens` (the same value as `context.tokens`), `context` (occupancy projection, below), `messages`, `turn` (the last persisted round's turn id; fresh on the round boundary, null otherwise), `usage`, `last_usage`, `tools` (count), `tool_names` (the selected tool names), `thinking`, `persist_error` (a transcript write failure, otherwise null) and `plugins`. Extensions that need the session read it here and never guess it: the thread store is not scanned by name or directory. The host refreshes the shared value at session build and task boundaries, `/clear` and `/resume`; each round also publishes the current turn id, thread id and any persistence error immediately, before subsequent tool calls or `agent_end`. The remaining fields are task-boundary snapshots, not a live model trace.

The nested `context` object is also returned by RPC `get_state`: `tokens` (estimated current occupancy), `window` (model capacity or null), `percent` (unclamped occupancy percentage or null), `remaining` (capacity minus occupancy, floored at zero, or null), `compact_at` (effective automatic compaction threshold or null when off), `source` (`provider_calibrated` or `estimated`), `breakdown` (`system`, `tools`, `messages`, each a local token estimate) and `unpriced_attachments` (number of nonempty attachment payloads omitted from the local heuristic). Provider calibration includes cached input once, not as extra occupancy. The breakdown is independently estimated and need not sum to the calibrated total. All totals remain projections, not exact next-request counts; older hosts omit `context` entirely.

The reply's `result` should be a string; a list lays out as **segments**: strings are text items, `{"text": .., "console": true}` items are console lines, with more than one text item each headed `==> text N/M <==` and console lines following in one `<console_output>` block. Any other JSON value is serialized as its pretty form. A string over the shared caps (2000 lines / 50 KB / a 12k-token estimate) is cut to the tail and the cut **marked in the text** (`[output truncated to fit the context window]`), exactly as the builtin tools mark theirs: the model must be able to tell a complete answer from a truncated one.

A tool that produces pictures (a screenshot, a rendered chart) returns the **image envelope** instead:

```json
← {"id": 2, "result": {"text": "KWin: 2 windows, Konsole focused",
                        "attachments": ["/home/me/.yak/tmp/shot-01H.png"]}}
```

`attachments` is a list of **absolute image paths**, at most 4 per result and 8 MiB each: on Windows that means drive-qualified (`C:\…`) or UNC (`\\host\share\…`), since a rooted-but-driveless path is not absolute there. They ride the same channel the builtin `read` tool uses: the host loads the bytes, sniffs the mime from them (never from the name), and the next request carries them as vision input: anthropic inside the tool result, openai-compatible in a user message after the run of results, and a text-only model as an `[image omitted …]` note. A relative path, a missing file, a non-image, an oversized image or a fifth attachment **fails the call loudly**; a tool result never resolves a path against a directory it did not name, and never drops an image silently. An envelope with `text` empty and images present still gets one line of text, because the model reads the result before it sees the pixels. An object with extra keys beside `text` is not an envelope: it is the tool's own structured answer and is shown whole.

Screenshots belong in `~/.yak/tmp` (`context` names the user dir at `initialize`): the thread file stores an attachment's path as provenance, never its bytes, so a resumed thread reloads the image from that path. The directory is swept weekly, which is exactly how long a resumed screenshot stays readable: write a fresh file name per capture and never delete or reuse the path yourself.

**`run_command`**: the user typed your `/command` (deadline 120s):

```json
→ {"id": 3, "type": "run_command", "v": 1, "name": "web", "args": "rust ureq", "context": {"thread": "01H…", "cwd": "/home/me/proj", "model": "provider/model", "context_tokens": 12000}}
← {"id": 3, "result": "via duckduckgo\n1. ureq - docs.rs\n   https://docs.rs/ureq …"}
```

The host unwraps the envelope's `result` once. A string result prints as text, line breaks and Unicode intact; any other value prints as its pretty JSON form unless it selects the task behavior below.

`args` is everything after the command name, as one string. `context` carries the live session's thread id, cwd, model, usage, context estimate, tool count and mounted plugin rows; extensions that do not need it may ignore it. The reply prints dim in the session. A command whose answer is *work for the model* replies with a task instead of text, `{"result": {"task": "…", "system": "…"}}`, and the session submits that string as one agent task (the `/skill:<name>` shape: the `skills` example reads the SKILL.md off disk and hands back a `<skill name dir>` prompt). The optional `system` is appended only for this task and is restored afterwards. A command may also ask the host to act: `{"result": {"action": "compact", "focus": "…"}}` folds the context now (the `compact` example's shape; the optional `focus` steers the summarizer), and `{"result": {"action": "thinking", "level": "high"}}` sets the session effort (`off` clears it; omit `level` to open the host picker) and saves the global default (the `thinking.py` example's shape); an `action` wins over `task` and a printed `result`.

**`event`**: see the table below. Only `before_request`, `tool_call`, `tool_result`, `compact` and `session_before_tree` replies are interpreted, and only those five wait for one (deadline 5s; a `compact` subscriber whose sidecar declares `model: true` gets 125s so it can finish a host `model_request` round before answering). A waiting hook may revive its resident before dispatch but is never replayed after an uncertain failure, the same one-shot rule as tool calls and commands. Every other event is fire-and-forget: the host delivers it only to a live connection with `reply_expected: false` and moves on, never respawning a dead resident. Aware subscribers should not reply. Numeric ids remain for compatibility with legacy subscribers; their replies are ignored, and a slow/no answer costs the session no reply-wait time.

```json
→ {"id": 4, "type": "event", "v": 1, "name": "tool_call",
    "params": {"tool": "bash", "args": {"command": "rm -rf build"}}}
← {"id": 4, "result": {"decision": "deny", "reason": "build dir is mounted"}}
```

**`interrupt`**: the user pressed ctrl+c or the request deadline expired, so the host has abandoned the named request:

```json
→ {"id": 6, "type": "interrupt", "v": 1, "cancelled": 5}
```

No reply is expected (the request is already abandoned; a late success cannot turn a timeout into success). On deadline expiry the host allows up to 250 ms (the timeout-cancellation grace, separate from the shared 1s shutdown grace) for the resident to exit before force-retiring it; if another request is pending, the resident stays alive and only the timed-out request is interrupted. User ctrl+c keeps its existing immediate-return behavior. It exists for tools that own work of their own: stop child processes, release locks, then return early. An extension that only learns about it from its main loop hears it late, because that loop is blocked inside the call; `subagent/main.py` reads stdin on a second thread for exactly this reason.

**`shutdown`**: `{"type": "shutdown"}` with no id; clean up and exit.

**`model_request`** (extension → host; the one direction the child may start): with the sidecar's `"model": true` declared, you may ask the host for one model round on the session's own model:

```json
← {"id": "m1", "type": "model_request", "v": 1, "params": {"system": "...", "prompt": "..."}}
→ {"id": "m1", "result": {"text": "...", "usage": {"input": 10, "output": 2, "cached": 0, "cached_write": 0}}}
→ {"id": "m1", "error": "model round failed: ..."}
```

`id` may be any JSON value: string ids keep it distinct from the host's own numeric request ids. `prompt` is required, `system` optional; the round is a plain completion (no tools, no history, no transcript entry). When the provider reports token usage, `result.usage` is an optional object `{input, output, cached, cached_write}` for that round; the host accumulates reported model-request usage in a session-level accumulator. This is the seam a compaction replacement (`compact` event), a distiller or an MCP-sampling bridge plugs into: a side-model call without shelling out to another `yak` process. A session allows at most four model requests in flight at once; a fifth answers `error` loudly. Each round runs on a bounded worker so your extension's reader stays responsive to other host frames. A round that exceeds 120s is cancelled and answers an error; a cancelled round records no usage. Collected response text is capped at `(32 MiB − 4 KiB) / 6` bytes (`5,591,722` UTF-8 bytes, about 5.59 MB / 5.33 MiB) so worst-case JSON escaping stays under the 32 MiB outbound frame; exceeding it cancels the round with a loud error. Failures are loud: an undeclared extension, an empty model cell (the session has no model yet), a missing `prompt` or a provider error all answer `error`, never an empty success.

Each model round runs under its own thread-local cancel scope on an agent of its own: cancelling one round flips only its token, never the process-wide interrupt flag, and concurrent provider streams are unaffected. Attempt waits poll cancellation in ~100 ms slices, and once the cancelled round has returned the worker shuts its own agent down, which closes that round's sockets (a blocked connect, handshake, send or body read) at once instead of leaving a transport thread to the network timeouts; a name resolution already in progress is the one step that runs to its own 5 s bound. The round pays its own TLS handshake, which is why only these extension-initiated rounds work this way; the main loop keeps the shared connection pool. A provider-plugin backend keeps its own transport and is cancelled cooperatively.

Extension-initiated `model_request` usage is billed through the same `turn_end` hook via the existing `TurnEnd` update as ordinary model calls: it counts toward the task's `max_tokens` budget, `--json` output, footer totals and `usage_tracker`, without touching the context calibration marker. Idle `/compact` helper usage is billed the same way. Known usage with no messages persists as an existing usage-only turn (append-only; replay counts it once).

### Plugin user interactions

Resident plugins can request transport-neutral user input without reading a terminal. This is separate from the `tool_call` approval gate: an interaction answer never authorizes a tool. The RPC host installs a broker; clients opt into methods using [RPC initialize](usage.md#plugin-interactions). Hosts without a broker, unsupported methods and uninitialized clients return explicit errors. Existing plugins that read a terminal must migrate their own prompts; the host does not intercept stdin or translate TUI components.

```json
← {"id":"ui-1","type":"interaction_request","v":1,"method":"confirm","params":{"message":"Continue?"}}
→ {"id":"ui-1","result":true}
```

The plugin chooses `id` (any JSON value); the host echoes it unchanged. The client sees a separate broker request id and the host-supplied owning plugin name, not a plugin-claimed origin. A reply is either `result` with the validated answer or `error` naming unsupported interaction, validation failure, cancellation, timeout or disconnect. Plugin reader loops must continue handling host frames while waiting for an interaction reply, just as for `model_request`.

| Method | Params | Result |
|---|---|---|
| `confirm` | At least one nonempty string `title`, `message` or `prompt` | boolean |
| `select` | Nonempty unique string `options`; optional `title`, `message`, `prompt`, and `default` matching an option | one offered string |
| `input` | At least one nonempty string `title`, `message` or `prompt`; optional string `default` and `placeholder` | string |

Unknown fields and non-string display fields fail before an event is emitted. Params are limited to 32 KiB serialized JSON; each display/default string to 8192 UTF-8 bytes; selects to 128 options of at most 1024 UTF-8 bytes each; input answers to 32 KiB. The broker admits at most 64 interaction workers before spawning threads, allows at most 64 pending requests and waits at most 300 seconds per request, independently of the shorter deadline of any enclosing command/tool. Interrupt/abort, client EOF and plugin disconnect cancel waits. Client cancellation returns an error to the plugin; invalid answers leave the request pending so the client can correct them. Renegotiating client methods with pending requests is refused. Each emitted request is followed, while the host remains alive, by one `interaction_closed` event on RPC (`answered`, `cancelled`, `timeout` or `abandoned`); this is transport UI lifecycle, not an extra reply to the plugin's id. The close event omits the answer. RPC settles admitted workers with a bounded wait on normal exit; abrupt process failure is a disconnect, not a promised close event. This protocol carries text and choices only, never executable UI code or arbitrary HTML.

### Provider plugins

A resident with a sidecar `"providers": ["kind", ...]` declaration can own provider kinds. Its `initialize` reply advertises the same set as objects:

```json
→ {"id": 1, "type": "initialize", "v": 1, "params": {"version": "0.7.2", "cwd": "/home/me/proj", "user_dir": "/home/me/.yak"}}
← {"id": 1, "result": {"providers": [
     {"kind": "gemini", "wire": "native"},
     {"kind": "codex", "wire": "responses",
      "options": {"force_stream": "true", "strict_null_tools": "true",
                  "disable_mid_convo_effort": "true", "auto_prompt_cache_key": "true"}}
   ]}}
```

`wire` defaults to `"native"`: the plugin builds and sends its own wire request and streams normalized events. `wire: "responses"` lets the core OpenAI Responses codec build, send and decode the body while the plugin supplies authentication, URL and headers through `prepare`. Handshake entries carry `{kind, wire, options?}`: there is no `auth` field; the plugin owns its own authentication. `options` supplies plugin default request options at lower precedence than configured provider/model/CLI options (the codex entries above replace the core behavior profile that used to live in `catalog.json`). Any mismatch between the sidecar kinds and the initialize list, an invalid field, a duplicate kind across plugins or a plugin that failed its handshake while a config kind depends on it is a loud error. Kinds outside the built-in `openai-compat`/`anthropic`/`responses` families need their provider plugin installed; the core no longer carries fallback adapters for them. The host may have more than one stream request in flight at once (the live model round and a background compaction summary), so stream events must stay correlated by request id and native network work belongs on a worker thread; the interrupt frame names the specific cancelled request.

The host sends `{"type":"provider","v":1,"id":N,"action":"…","params":{…}}` and expects one `{id, result}` or `{id, error}` reply. A `stream` action may first send correlated event frames on stdout:

```json
→ {"id": 7, "type": "provider", "v": 1, "action": "stream", "params": {…}}
← {"type":"provider_event","v":1,"id":7,"event":{"type":"text","text":"hello"}}
← {"type":"provider_event","v":1,"id":7,"event":{"type":"reasoning","text":"think","meta":null}}
← {"type":"provider_event","v":1,"id":7,"event":{"type":"tool_call","index":0,"name":"read","id":"call_1","fragment":"{\"path\":\"a\"}"}}
← {"type":"provider_event","v":1,"id":7,"event":{"type":"usage","usage":{"input":10,"output":2,"cached":3,"cached_write":0}}}
← {"type":"provider_event","v":1,"id":7,"event":{"type":"done","stop":"tool_use","usage":{...}}}
← {"id": 7, "result": {}}
```

Event types are `text`, `reasoning`, `tool_call`, `usage` and `done`; `done.stop` is `stop`, `tool_use` or `length`, and a native stream that ends without a `done` event or sends an event after it fails loudly. Each in-flight stream request has its own bounded provider-event queue of 128 frames; overflow fails that request loudly and sends an `interrupt` frame for its id only, while other concurrent requests on the same resident continue. The host cancels a running stream with the ordinary `interrupt` frame (`cancelled` is the request id), so a plugin that does network work should run it on a worker thread while its main loop keeps reading frames. Provider actions have bounded waits (prepare 60s, other unary actions 30s, streaming 1800s); plugin errors are passed through as the model/API error. A provider stream that hits its 1800s deadline gets an `interrupt` frame for its own id and the resident is retired only when no other request is pending: with another request still outstanding the resident stays. When a `Responses`-wire stream is refused with HTTP 401 before any byte, the host calls `prepare` again once with `stale: true` so the plugin can refresh its credentials and the request is retried once.

Actions and their `params`/results:

| Action | `params` | `result` |
|---|---|---|
| `prepare` | `{provider, cache_key, stream, stale?}` | `{url, headers?: {name: value}, force_stream?: bool}` for `wire: "responses"`; `stale: true` asks the plugin to refresh credentials after an HTTP 401 |
| `stream` | normalized request: `{provider, request, stream}` | event frames above, then `{}` |
| `models` | `{provider}` | `{models: ["id" | {id, context_window?}, ...], url?: "…"}` |
| `model_info` | `{provider}` (with `model_id`) | `{context_window?: positive token count or null}`; fills an unresolved model window when config has none, and the core auto-compaction threshold uses it |

A provider object carries `{name, kind, base_url, api_key, models?, headers, options, model_id?, context_window?, supports_images?}` (`headers` already contains matching profile headers plus the provider's configured headers with env/session placeholders expanded). The normalized request is `{system, history, prompt, attachments, tools, reasoning, cache_anchor, cache_key, cache_ttl, max_request_bytes}` with the same message JSON shapes stored in thread files and `tools` as `{name, description, parameters}`. `provider.headers` on a native request is the extra header map to apply over the plugin's auth headers. The plugin owns its credential storage: the shipped `extensions/providers/` plugin keeps the `auth.json` entry format and provider-name key (`access`, `refresh`, `expires`, 0600) and caches discovered metadata under `~/.yak/extensions/providers/chatgpt_metadata.json` and `~/.yak/extensions/providers/gemini_metadata.json`.

### Lane frames

While a call is in flight an extension may stream **lane frames** on stdout: id-less lines the terminal renders as one status row per lane, rewritten in place as work moves (stderr stays the fire-and-forget diagnostics channel):

```json
→ {"type": "lane", "v": 1, "lane": "1/2 coder", "text": "bash: cargo test"}
```

- one lane name = one row on screen; an update with a known name rewrites that row, an unknown name appends a row below the block
- `text` is one line (overlong rows wrap to the terminal); the whole block retracts before any other output prints and repaints below it, so rows never interleave with streamed tool output
- scoped to the running call: the block is gone at the next `tool_start`, and lanes never enter the transcript: the tool result is the report
- `--json` surfaces each frame as a `{"type": "lane", "lane": .., "text": ..}` event, so a wrapper can mirror the parallel view
- a lane frame missing `lane` or `text` is not an error: it lands in the diagnostics tail like any other id-less line

`subagent/main.py` drives its whole live view this way: every child's tool activity, worktree verdict and final state update that child's row, so two parallel writers read as two rows each ticking on their own.

### Events

Every event frame also carries a top-level `context` with the same shape as `call_tool` and `run_command`. In particular, the first task's persisted thread id is already available to `agent_end`; under `--no-session` it stays null. Observational events do not wait for a reply and are delivered only to a live connection, never respawning a dead optional resident: start long background work on a worker thread and keep reading shutdown/interrupt frames.

| Event | Fired | `params` |
|---|---|---|
| `agent_start` | once per task, before the first model call | `{cwd, task, model}`: `model` is the task's resolved `provider/model` |
| `input` | the pending user message, before each model call | `{text, attachments: [{path, url, mime_type}], cwd, focused?}`: same `cwd`/`focused` semantics as `agent_end` |
| `turn_start` | each agent loop turn | `{turn}` |
| `before_request` | before context pressure checks and a new model input; overflow retries reuse collected context | `{turn}`: reply `null`, `{}`, or `{"context": "..."}`; see request context below |
| `turn_end` | each completed model call | `{turn, usage: [in, out, cached, cached_write] or null}`; older consumers read the first three slots |
| `tool_call` | **before** each tool runs: see gate semantics | `{tool, tier, args}`: `tier` is `read`, `write` or `exec`: the call's approval tier, so a mode gate (the `approval` example's `agent.approval`) can ask by tier without inspecting arguments |
| `tool_result` | after each tool call (once), before it enters the transcript | `{tool, args, tool_call_id, summary, is_error, error, content}`: reply `{"content": ..}` to replace it; see below |
| `compact` | a compaction is due, the pre-request check, an overflow refusal, a silent overflow, or the manual `/compact`, before the built-in summarizer runs | `{reason: "trigger"\|"overflow"\|"stalled"\|"manual", trigger_tokens, keep_recent_tokens, instructions?, dropped_tool_results, dropped_prefix}`: `instructions` rides only a manual `/compact [text]`; `dropped_tool_results` lets an extension recover state after resume; `dropped_prefix` is the same bounded serialization the built-in summarizer would see (newest and oldest entries kept under one byte cap), so a replacement never invents context it never saw; reply `{"decision": "compact", "summary": .., "keep_recent_tokens": n}` to replace it; see below |
| `approval` | a gate requested approval, before the host resolves the ask | `{cwd, tool, preview, pattern, focused?}`: `pattern` is the matched ask-list line for a bash ask, else null: the desktop-notification seam (see `notify.py`); fire-and-forget. Calls that pass all gates without an ask never fire it. The event still fires when the host answers automatically: `--approval allow` accepts the ask, while a `--json` task without that flag denies it without prompting |
| `approval_granted` | the user answered "always" at an approval prompt | `{tool, pattern}`: `pattern` is the matched rule the gate reported with its `ask`, else null: null means the whole tool is spared. The pattern spare belongs to the `blacklist` gate: it keeps the pattern in memory for the session (nothing is persisted) so the spared pattern runs free until the process exits. The `approval` mode gate does not subscribe: the mode is the policy, so a whole-tool spare changes nothing there |
| `agent_end` | task finished or interrupted | `{cwd, final_text, interrupted, focused?}`: `cwd` (on both events, and on `agent_start`) is the session's working directory: with more than one yak running it is what tells the notifications apart. `focused` (on both events) is present only when the terminal reports focus (`ESC[I`/`ESC[O`, the focus-report mode held while yak reads input): true means the window is focused, so the user is already looking and a notification is noise: `notify.py` stays quiet then (its `NOTIFY_WHEN = "always"` opts out); absent means focus is unknown, and a gate must not guess |
| `session_before_tree` | `/tree` picked a turn, before the session moves to it | `{thread, kept_turns, dropped_turns, dropped_ids}`: the ids leaving the active branch (the active chain minus the chain the jump lands on; the turns stay in the file as a sibling branch, nothing is deleted), restore the workspace here (see the checkpoint example); a hook error or timeout aborts the jump before the transcript moves |

For "run a command when this happens" without writing a resident extension, the `hooks` example ([`extensions/hooks.py`](../extensions/hooks.py)) maps these events to shell commands in `hooks.json`; `tool_call` entries answer as gate verdicts and `tool_result` entries can replace or append to the result (see the table row for the exact config shape). The host's `shutdown` frame triggers its `session_end` hooks.

The `notify.py` example uses native bell notifications on Linux/Konsole when the host has a real terminal and `tput` is available. Konsole owns the notification text (its tab title), the click action and Wayland activation, so no window-search helper or click-listener process is needed. Enable Konsole's popup for “Bell in Non-Visible Session” if it is disabled. The extension writes through the host's terminal stderr, never either process's JSON stdout. Runs without a terminal and other platforms retain desktop-notifier delivery with the answer's first line and working directory; those generic notifications do not promise click-to-terminal activation. Focus suppression, interrupted-task suppression, subagent suppression and the approval cooldown apply to both paths.

### Request context

`before_request` is a synchronous context hook for extension-owned updates such as cross-window coordination. Return `null` or `{}` when nothing changed, or `{"context": "..."}` to add text. The host labels each nonempty block with the extension name and appends it to the pending user message; tool continuations without pending input get a new user message. Blocks follow extension order. They are ordinary request content, not privileged system instructions, and persist through the normal round/transcript path, including partial-failure recovery. Provider usage includes them normally; like pending user input, they enter history-based occupancy estimates once persisted. The system prompt stays unchanged. Continuations do not rerun `initialize.system`.

Each block is limited to 16 KiB of UTF-8 text, with 64 KiB total per iteration; oversized content is rejected, never silently truncated. Extensions should send bounded snapshots or changes, not repeatedly append full histories. Delivery is not an exactly-once transaction with transcript persistence: keep durable messages and use explicit acknowledgement if application-level confirmation matters.

Unlike observational and tool-result hooks, a timeout, crash, invalid reply or exceeded size limit **stops the model request with a visible error**. A missing coordination update must not look like an empty inbox. The reply must be an object or null; a present `context` must be a string. The event cannot interrupt a request already in progress or start work in an idle REPL. An overflow/compaction retry that retains the same pending input reuses its collected context instead of appending it again; a recovered stream that persisted that input starts a new round and polls again. With no subscriber it performs no extension I/O.

### The `tool_call` gate

A `tool_call` reply may do nothing, deny, ask, rewrite, or allow:

| Reply `result` | Effect |
|---|---|
| `null` / no reply | ordinary subscribers: no opinion; a later subscriber decides, and with no verdict the call runs. An authoritative gate must return a verdict |
| `{"decision": "deny", "reason": ".."}` | the call does not run; the model receives the reason as an error result |
| `{"decision": "ask", "reason": "..", "pattern": ".."}` | the approval prompt surfaces with your reason; `pattern` (optional) names the matched rule: it is shown in the prompt, and when the user answers "always" the host reports it back as an [`approval_granted`](#events) event so the gate can spare it for the session |
| `{"args": {..}}` | the call runs with your rewritten arguments |
| `{"decision": "allow"}` | no objection from this subscriber; another subscriber may still ask or deny |

Multiple subscribed extensions fire in discovery order until the first deny: **any deny wins, else any ask prompts, else the call runs**. Each subscriber receives the original arguments; the last supplied rewrite wins, including an `args` field alongside `ask`. Rewritten arguments are normalized and validated again before approval preview or execution. Gates are independent layers: an allow cannot cancel another subscriber's ask or deny.

An extension whose `initialize` reply carries `"gate": true` and subscribes to `tool_call` is an **approval gate**: it is authoritative and fail-closed. Authoritative means its verdict always counts in the merge: its `deny` refuses even when a plain subscriber allowed, its `ask` prompts even then, and it survives later subscribers; a gate's `allow` lets the other gates decide rather than overriding them. Fail-closed means the gate's timeout, crash or missing/malformed verdict is a deny (the model reads `approval gate '<name>' unavailable: ..`), never a silent pass. A gate must return an object with `decision` set to `allow`, `ask` or `deny`; a missing result, `null`, an unknown decision or an args-only reply is not a verdict. The first authoritative gate's ask supplies the prompt metadata in preference to ordinary subscribers. Plain (non-gate) subscribers keep the observational semantics above: a deny wins, an `ask` is remembered until the walk ends, and a missing or broken reply costs nothing. No subscriber at all runs the call: the pass-everything default. The shipped gate examples are independent layers you can mix: [`approval`](../extensions/approval) asks by config-driven mode and per-tool policy, [`blacklist`](../extensions/blacklist.py) refuses the never-allowed and asks on ask-list patterns; installing both merges deny over ask over allow per call.

### Replacing a tool result

A `tool_result` subscriber is handed the tool's **full content** and may rewrite what the model reads: the seam a log-reducer or redactor plugs into. Subscribing is the opt-in, because the payload is the whole result:

```json
→ {"id": 5, "type": "event", "v": 1, "name": "tool_result",
    "params": {"tool": "bash", "args": {"command": "cargo test"}, "tool_call_id": "c1",
               "summary": "…", "is_error": false, "error": null, "content": "<the full result text>"}}
← {"id": 5, "result": {"content": "<what the model should read instead>"}}
```

`error` is the refusal class when the call did not run as an ordinary failing tool: `"failed"` (ran and failed), `"denied"` (approval, a gate, or bad arguments), `"unknown_tool"`, `"interrupted"`: `null` on success, and always consistent with `is_error`.

Reply without a `content` field (or `null`) to observe only. The replacement is re-capped like any tool output (2000 lines / 50 KB), the last rewrite wins when several extensions reply, and the whole path is **fail-open**: a timeout, a crash or a malformed reply leaves the tool's own result exactly as produced. The thread file still keeps the original, so a bad rewrite cannot erase evidence from the session log: the model can re-run the command or re-read the file.

### Replacing a compaction

A `compact` subscriber sees that a compaction is due and may replace the built-in summarize-the-prefix step with its own summary: the seam a privacy filter, a domain-specific distiller or a side-model call plugs into. It may also return `{"preserved": [{"label": "...", "content": "..."}]}`; those opaque text blocks are appended to the built-in or replacement summary. This is the generic seam for extension-owned state that must survive compaction; the host does not know which tool produced it. The event tells you why it fired: `trigger` (the token estimate crossed the trigger), `overflow` (the provider refused the prompt as too large), `stalled` (a previous attempt failed; this is the retry), `manual` (the user ran `/compact`; `instructions` carries its optional focus text):

```json
→ {"id": 7, "type": "event", "v": 1, "name": "compact",
    "params": {"reason": "trigger", "trigger_tokens": 64000, "keep_recent_tokens": 20000}}
← {"id": 7, "result": {"decision": "compact", "summary": "<the new context prefix>", "keep_recent_tokens": 8000}}
```

An extension that only wants to preserve text may reply with `{"preserved": [{"label": "active task list", "content": "..."}]}` and let the built-in summarizer run.

`trigger_tokens` is the resolved trigger (0 when automatic compaction is off: a `manual` event can still arrive then, because `/compact` is never gated on it). The event's `keep_recent_tokens` is the effective built-in window (capped at half a nonzero trigger), and `dropped_tool_results` describes that cut; `dropped_prefix` is the exact bounded text the built-in summarizer would be prompted with, so a replacement subscriber can summarize without reading the thread store. The event and built-in fallback share one computed cut, so preservation hooks still run when the configured window is too large to fit.

A reply carrying `decision: "compact"` and a non-empty `summary` replaces the whole compaction: your summary becomes the context prefix (a `Summary` message the model reads as ``<summary>``-wrapped history). During a task the replacement **ends** the task: the summary is a verdict, not a recap, so no model round follows it and the summary text is the task's final answer; a manual `/compact` folds the idle session and returns to the prompt instead. `keep_recent_tokens` is optional: it re-derives how much recent history stays readable beside the summary (omit it to keep the event's effective cut; an explicit value is not capped). Replying anything else observes only, and the built-in summarizer runs. This hook is **fail-open**: a timeout, a crash or a malformed reply falls back to the built-in compaction, never to a dropped compaction. With no subscriber at all the event costs nothing.

## Approval, tiers and policies

Approval is a plugin surface: the core never gates a call itself, so with no gate extension installed every call runs. The shipped gate examples are independent layers: [`approval`](../extensions/approval) is the mode gate, stateless and config-driven, with per-tool policies and the `agent.approval` mode (`off`/`exec`/`write`) applied to the frame's `tier`, `/approval` prints the effective settings. [`blacklist`](../extensions/blacklist.py) is the command gate: hard refusals (privilege escalation, filesystem or machine destruction, a fork bomb, a write into a device node, an `rm` whose target word is the whole filesystem is refused, never promptable) and the ask-list. Its rules files live beside it: `~/.yak/extensions/blacklist/blacklist` (seeded with `rm` and `git push --force*` on first start; a legacy `~/.yak/blacklist` is migrated there once, original kept as `blacklist.migrated`) plus the nearest project `.yak/blacklist`, read in place, project lines winning by last match. Word patterns hit a command position anywhere in the line, segment patterns match the whole segment, globs (`*`, `?`, `[...]`) work within a word, `!` re-allows, `#` comments. A hit is an `ask` with the matched pattern in the reply, so the prompt highlights it and an "always" answer returns it via `approval_granted`: the gate spares the pattern for the session, in memory only. `/blacklist` prints the active rules. Both gates may be installed at once; the core merges their verdicts (deny over ask over allow). `--approval allow` is a CLI flag, not a gate `allow`: it answers asks only after gating and never overrides a gate `deny` or the hard refusals.

Every extension tool is **exec-tier** by default and runs free like `bash`. A tool may declare a lower tier (`# tier: write` in a script manifest, or `"tier": "read"` on a tool in the `initialize` reply) which groups it into the read-only parallel batch. Per-tool policies in config.json are read by the gate plugin:

```json
{"agent": {"tools": {"deploy": "allow", "git_push": "deny"}}}
```

`deny` refuses and `prompt` asks; `allow` answers allow, which in the merge means fall through to the other gates: the `blacklist` gate still asks on a pattern, which is its point. `--tools name1,name2` selects a subset of the mounted registry at startup. For project-specific guardrails regardless of mode, write your own `tool_call` gate with `"gate": true`.

## Timeouts and limits

| Phase | Limit | Override |
|---|---|---|
| spawn + initialize | 10s | the sidecar's `initialize_timeout_secs` (positive integer, ≤ 3600) |
| tool call (resident) | 120s | the extension's `tool_timeout` in its `initialize` reply (≤ 1h), else `extensions.tool_timeout`; timeout kills the resident process before another call may respawn it |
| script-tool call | `timeout:` manifest field | defaults to the same config value |
| event hook | 5s (125s for `compact` on a `model: true` sidecar) | none |
| `model_request` | 120s; at most 4 in flight per session | none |
| outbound host frames | 32 MiB per frame; normal queue 56 frames / 63 MiB, hard 64 frames / 64 MiB with 8 frames / 1 MiB reserved for control/reply | none |
| provider-event queue | 128 frames per in-flight request; overflow fails only that request | none |
| extension stdout frame | 1 MiB per newline-delimited line; an oversized line kills and reaps the child promptly and fails pending waiters with the size error | none |
| tool output | capped like the bash tool (lines + 50KB + a 12k-token estimate), the cut marked in the text | none |

## Host API compatibility

`extensions/templates/template.js` embeds a shim that accepts the host API surface (`host.registerTool`, `host.registerCommand`, `host.on(...)`) and maps it onto this stdio protocol, so most tool/command/hook extensions written against the shim paste straight in. APIs that need the host process (UI, editors, hotkeys) raise with a clear message instead of silently no-oping.

`extensions/websearch` is trimmed to `web_search` + `/web`, since page fetching is `extensions/webfetch`. Extension *logic* is portable; extension *chrome* belongs to whichever host renders it, and a capability the host already offers belongs in the host.

## Mounting MCP servers: the `mcp_bridge.py` example

The MCP support lives here rather than in the binary: `extensions/mcp_bridge.py` is a resident extension that starts every server in its `config.json` (the plugin home `mcp_bridge/config.json` beside the script, or a legacy `config.json` directly beside the script, still read and named in the extension log) and mounts each of their tools as `<server>__<tool>`, exec-tier, so the approval gate sees them as usual. Entries pick their transport (`command` (stdio, `args`/`env`) or `url` (streamable HTTP, `headers`)) and `${VAR}` in any string value expands from the environment, so a token never has to sit in the file:

```json
{
  "cloudflare": {
    "type": "streamable-http",
    "url": "https://mcp.cloudflare.com/mcp",
    "headers": { "Authorization": "Bearer ${CLOUDFLARE_MCP_TOKEN}" }
  },
  "fetch": { "command": "uvx", "args": ["mcp-server-fetch"] }
}
```

Install `mcp_bridge.py` together with its `mcp_bridge.yak.json` sidecar. Cold non-deferred servers initialize concurrently, preserving each entry's `init_timeout`; warm caches and deferred mounts still avoid startup connections. The shipped sidecar gives the bridge an explicit shared `startup_budget` of 20 seconds and the host an `initialize_timeout_secs` budget of 30 seconds. `startup_budget` is read by the bridge, not the host; `YAK_MCP_STARTUP_BUDGET` overrides it. A shared-budget expiry cancels startup, performs bounded cleanup and returns an initialize error without mounting a partial catalog or committing cache updates. An individual server's own handshake failure retains the existing skip-and-report behavior.

When increasing per-server deadlines or allowing slow paginated discovery, adjust both startup budgets with room for cleanup; a larger `init_timeout` alone does not extend the host deadline. An explicit shared budget is checked against the declared host timeout (or its 10-second default), including elapsed startup work and cleanup/reply headroom; an impossible budget is rejected rather than silently shortening server deadlines. Without the sidecar or environment override there is no bridge-side shared cap, and the host keeps its default budget. This explicit budget is not an automatic conversion to deferred tool names.

The HTTP transport is streamable HTTP: one POST per JSON-RPC message, a JSON body or an SSE stream back, and the server's `Mcp-Session-Id` echoed once it hands one out (DELETE ends the session). Requests carry a real `User-Agent` (CDN firewalls drop the python-urllib default: Cloudflare's own edge answers it with error 1010). `tools/list` follows the server's `nextCursor` pagination, so a server with more tools than fit one page still mounts them all. A server's tool listing is cached in `mcp_bridge/cache.json` beside the script (beside the script itself in the legacy layout), keyed by its configuration and referenced environment values, together with whether the handshake declared the `resources` capability: a warm cache mounts those tools without spawning the server (the child starts on its first call). A changed identity invalidates the listing, including for deferred servers; a fresh handshake updates both tools and resource capability. Cache updates merge changed entries under a cross-process lock and use unique same-directory temporary files, so concurrent yak sessions do not overwrite unrelated updates. An entry may carry a `"tools": {"only": [...], "except": [...]}` filter (fnmatch against the MCP-side names) that cuts tools at the mount: schemas ride every request, so a tool the session never wants costs tokens whether or not it is called. Servers that only do the older two-endpoint SSE dance, or OAuth without a static token, are out of scope: a server that fails its handshake is skipped with a dim warning on stderr and the rest stay up.

A `defer: true` server mounts `<server>__search` and `<server>__call` instead of its whole list. Search runs off the cached `tools/list` without starting the server (a cold mount starts it on first use and fills the cache), matches query terms case-insensitively across tool names, descriptions and identities, and ranks exact `tool`, `server/tool` or `server__tool` identities first, then exact server, then relevance. It returns each match's whole `inputSchema` by default (`detail: "full"`) under the `server/tool` identity; `detail: "summary"` returns compact identity/tier/description lines without schemas. `limit` (1–25, default 8) and 0-based `offset` page the matches with a `[matches a–b of N; next_offset: k]` footer, and each page stays within a 32 KiB budget: schemas are whole or the single oversized entry is a loud error naming the tool, never partial JSON. Malformed search arguments fail loudly rather than falling back. Call accepts `name` as a bare MCP tool name, a returned `server/tool` identity or the legacy `server__tool` form; a real tool name takes precedence over prefix interpretation, so names containing `/` remain unambiguous. It minimally validates the selected tool's required fields and basic JSON types recursively (an integer accepts finite integral numbers including `2.0`; no local coercion) before forwarding, while complex constraints (enums, patterns, `oneOf`/`allOf`, additional properties, formats and the like) stay authoritative on the MCP server. Missing required fields or wrong basic types fail loudly without calling the server; a missing `arguments` defaults to `{}` and a non-object errors. Deferred calls share the mounted tools' no-replay rule after a transport failure.

Resilience: the bridge offers protocol 2025-06-18 and accepts the versions it knows (2025-03-26, 2024-11-05); a server answering an unknown version fails its handshake with the reason on stderr instead of running half-translated, and the negotiated version rides the `MCP-Protocol-Version` header on HTTP. A dead stdio child or expired HTTP session is re-initialized before a subsequent call. An already attempted `tools/call` is never automatically replayed: a lost reply can mean the operation executed, and its error warns about that uncertainty rather than risking duplicate side effects. A `notifications/tools/list_changed` from any live server re-reads its listing and catches the cache up between calls, and a stdio server's stderr is drained into the extension log, so a crash says why. `isError` tool results keep their content, the content is the failure the server wanted the model to see, and `structuredContent` rides after the content blocks. An image content block does not stay behind as a marker: the bridge writes the bytes to `<user_dir>/tmp/` under a fresh owner-only name (`mcp-<server>-<random>.<ext>`) and returns the result envelope `{"text": …, "attachments": [path]}`, so a screenshot from an MCP server reaches the model as vision input. The call frame's `context.images` is read first: a session whose model takes no image input gets an `[image … omitted: the current model does not support images]` note and no bytes are written (no orphan file under `tmp/`). At most 4 images ride one result and each is capped at 8 MiB, exactly the host's limits; an oversized image, a fifth one, a non-base64 block or a type the model APIs refuse (anything but png/jpeg/webp/gif) is named in the text instead of failing the call, so the model learns the picture exists and why it cannot see it. Audio still comes back as a typed marker. A server-initiated request (MCP `elicitation/create`, `roots/list`, `ping`) is answered rather than dropped: an unanswered one hangs the tool call. `roots/list` gets `{"roots": []}` and `ping` gets `{}`; elicitation is a consent form the host cannot render (yak's prompt surface is the tool-approval gate), so consent is per entry: `"elicitation": "accept"` answers it with the requested schema's defaults, and the default `"decline"` refuses it and appends a note to the tool result telling the model consent was asked and declined, naming the setting. A value that is neither is a config error that skips the server loudly. Over HTTP the bridge reads only its own reply off the SSE stream, so such a request is logged and left unanswered. An entry may tune the deadlines in seconds: `"init_timeout"` (the handshake and listing round trips, default 10) and `"call_timeout"` (one tools/call or resources read, default 30); the config `extensions.tool_timeout` (120s default) still bounds every call from outside. Tool schemas pass through whatever JSON Schema shape the server ships: only a missing or non-object `inputSchema` becomes a no-argument tool.
Tool results are bounded before they reach the host: regular text and `structuredContent` share a 48,000-byte UTF-8 cap, safely below the host's 1 MiB frame limit. An oversized result keeps its leading portion and appends a truncation marker reporting shown/total bytes and the spill path; the complete output is written to `<user_dir>/tmp/mcp-<server>-<tool>-<random>.log` under a fresh owner-only name (filename components are capped, while the marker keeps the full original server/tool provenance). If the spill cannot be written, the call fails loudly instead of returning a successful truncated result. The bridge's initialize reply declares `context_fields: ["images"]`, so call frames carry only that session-context field; the image handler reads it to decide whether to save bytes.
Each MCP server has one serialized call queue; different servers can make progress independently. A host `interrupt` cancels the matching queued or active call without waiting for its normal deadline, suppresses its abandoned reply, and sends a best-effort MCP `notifications/cancelled` for an in-flight request. Cancellation does not undo server-side effects, and a server may ignore the notification. HTTP requests run in bounded helper processes using Python's standard HTTP/proxy/TLS handling; cancellation or the wall-clock deadline kills and reaps the helper, including during DNS, connection, response-header or SSE waits. This adds a Python process startup per HTTP message rather than leaving blocked network threads behind. The per-server queue is bounded; overflow returns an explicit error.

The MCP behavior suites are `python .github/mcp_resource_test.py` (stdio, deferred schema/validation, output bounding, cancellation, retry safety, resources and cache concurrency) and `python .github/mcp_http_test.py` (local HTTP mocks, authentication headers, sessions, JSON/SSE, output bounding, deadlines and cancellation). Both run in the [CI matrix](../.github/workflows/ci.yml); host integration is covered by the [hermetic smoke suite](development.md#hermetic-smoke-tests).

The token-cost shape of a server is the server's own choice. Cloudflare's API server (2,500+ endpoints behind OAuth) exposes two tools, `search` and `execute` (the search-and-execute Code Mode pattern, ~1k tokens where full schemas would cost ~1.17M), and its docs server at `https://docs.mcp.cloudflare.com/mcp` needs no auth at all, two tools, under 1k tokens of schema. Pick servers that respect the injection; disable the rest per session with `extensions.disabled`.

## MCP resources

A server that declares `resources` in its initialize capabilities mounts two more tools beside its tools. `<server>__resources` lists the server's resources and its resource templates, following `nextCursor` on both, so a template is visible before anything is read from it. `<server>__resource` reads one by `uri`; a template uri is filled in by the caller. Text contents come back as they are, a blob is rendered as its type and size with the bytes left on the server, and a read over 48 KB is cut with the cut marked. Both are exec-tier. The capability rides the listing cache, so the mounted set is the same on a cold and a warm start; a cold `defer` server has not done its handshake yet, so its resource tools mount prospectively and decide at call time (the bridge retains that prospective pair rather than hiding resources until the first handshake). A server that stops declaring the capability answers the next listing with an error rather than an empty list. Prompts and sampling are not bridged.

## Running another yak: the `subagent/main.py` example

The one example that exercises every part of this page at once: `subagent/main.py` mounts a `subagent` tool that spawns a real `yak` child in its own context window and hands the conclusion back as a tool result.

```bash
yak --json --no-session --tools read,grep \
    -m <model> --thinking <level> --append-system-prompt "<agent body>" "Task: ..."
```

- `fork: true` starts the child on a branch of the parent's conversation rather than in a blank window; the child still has its own context and tool subset.
- `mode: "team"` starts a resident `yak --rpc` teammate addressed through `send_message` and `wait_agent`. A teammate's first message is a `prompt`; while it is running, later messages are `steer` supplements to that same task. The extension waits for each RPC acknowledgement and updates its busy/expected-result counters from the acknowledged `started`/`queued` disposition, so a message racing task completion is neither silently lost nor counted twice. Teammates share one checkout and the `team_board.py` task board: compare-and-set ownership, a dependency DAG and advisory write-scope overlap warnings. The members registry locks the complete read-modify-replace transaction across threads and processes so concurrent registrations cannot erase one another. This coordination is an extension concern, not a second core agent loop.
- The child's *agent definition* is markdown with frontmatter, from `~/.yak/extensions/subagent/agents/<name>.md` or the project's `.yak/agents/<name>.md` (nearest wins): `name`, `description`, `tools`, `model`, `thinking`, and the body becomes the appended system prompt. Discovery, parsing and the depth guard live in the extension: the core knows nothing about agents.
- `--json` is what makes the child observable: one JSON object per line (`text`, `reasoning`, `tool_start`, `tool_log`, `tool_end`, `turn_end`, `result`). The extension turns those into the parent's live tool log and reads the final answer off the `result` object, which is why it needs no parsing of human-facing text.
- The child is stopped on the host's `interrupt` and on its own deadline, `YAK_SUBAGENT_DEPTH` refuses nesting, and the `--tools` whitelist keeps it from calling `subagent` at all. The env var doubles as a child marker for user extensions: a subagent child inherits `~/.yak/extensions/`, so `notify.py` reads `YAK_SUBAGENT_DEPTH` and stays silent inside one (a child's `agent_end` is subagent machinery, not work you submitted: without the gate every child in a `$TMPDIR` worktree would raise its own notification).
- The `subagent` call runs free like any exec tool (there is no ask mode); the definition's `tools:` line is what bounds the child.
- **Worktree isolation**: when the child is a *writer* (its definition's `tools:` line names a mutating tool `write`, `edit` or `bash`), it does not run in place by default. The extension pins the current `HEAD` commit and forks a fresh `git worktree` (`$TMPDIR/yak-wt-<pid>/wt-<n>`, branch `yak/subagent-<pid>-<n>`), runs the child there, commits the diff, and merges the branch back into the parent repo under a lock (parallel writers merge serially; their runs stay parallel). The verdict rides the tool result: `merge merged: <git line>`, a `merge conflict: <CONFLICT line>` message naming the kept branch and the `git merge <name>` resolution, or `merge none: no changes`. A conflict is aborted (`merge --abort`) so the parent tree is never left mid-merge; the branch and its worktree are **kept** for the human, as is anything from a failed run (“kept for inspection”). Nothing a writer did is ever silently dropped. If the worktree cannot be created, the writer does not start. Set `YAK_SUBAGENT_WORKTREES=0` to explicitly run writers in place; readers run in place either way.

`extensions/subagent/agents/` ships four definitions to copy: `scout` and `reviewer` (read-only), `planner` (think-only) and `worker` (can edit and run commands).

## Debugging checklist

- `/status` lists every extension with state, tool/command counts or the failure reason
- `/reload` respawns everything after edits
- print to **stderr** for humans: it lands in the diagnostics tail, and during a call it streams into that call's tool log line by line
- a reply that never comes is a timeout: check you `flush()` stdout
- name the file without an extension for a clean tool/command stem
