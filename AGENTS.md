# AGENTS.md

Contributor rules and navigation for `yak`, a single-binary, plugin-based LLM harness in Rust: one synchronous agent loop, four built-in tools, an interactive REPL, append-only thread files and out-of-process extensions. Optional surfaces ship in `extensions/`; the core knows their protocol, not their implementation.

## Read on demand

Read the relevant home before changing a subsystem. Keep implementation detail there, not in this always-injected guide; state each fact once.

| Task | Home |
|---|---|
| request path, retries, timeouts, dropped streams | [request path](docs/architecture.md#request-path), [stream failure policy](docs/architecture.md#stream-failure-policy) |
| model resolution chain, directory pins, provider discovery | [model resolution](docs/architecture.md#model-resolution-and-discovery) |
| provider adapters, unified message model, wire attachments, catalog, prompt caching | [provider adapters](docs/architecture.md#provider-adapters) |
| agent loop, built-in tools, result caps | [the agent loop](docs/architecture.md#the-agent-loop), [tools](docs/architecture.md#tools) |
| approval tiers, gate verdicts, ask UI | [approval and the gate](docs/architecture.md#approval-and-the-gate) |
| compaction, context accounting and projection | [architecture](docs/architecture.md#compaction-and-context-projection) |
| system prompt, memory and skills | [architecture](docs/architecture.md#memory-skills-and-the-system-prompt) |
| extension host, discovery, lazy catalog, event hooks, lanes | [the extension host](docs/architecture.md#the-extension-host) |
| deferred plugin startup, static catalogs, schema parity and tool selection | [on-demand pure-tool plugins](docs/extensions.md#on-demand-pure-tool-plugins) |
| plugin readiness, compatibility, launch commands and reload | [required plugins](docs/extensions.md#required-plugins), [sidecar manifests](docs/extensions.md#the-sidecar-manifest-stemyakjson), [protocol compatibility](docs/extensions.md#protocol-compatibility) |
| REPL, slash commands, provider/model lifecycle, line editing, banner | [REPL and session surfaces](docs/architecture.md#repl-and-session-surfaces) |
| thread files, replay, writer locks, session tree | [the threads store](docs/architecture.md#threads-store) |
| terminal output, wrapping, Markdown streaming | [the terminal rendering contract](docs/architecture.md#the-terminal-rendering-contract) |
| shell execution, interrupts, process-tree cleanup | [platform command execution](docs/architecture.md#platform-command-execution) |
| storage formats, permissions, config, history, attachments | [storage internals](docs/architecture.md#storage-ownership) |
| plugin wire protocol, manifests, plugin-owned files | [extensions](docs/extensions.md) |
| request-time extension context and its failure semantics | [request context](docs/extensions.md#request-context) |
| independent-window coordination, file claims and messages | [collab](docs/collab.md) |
| testing, local mocks, CI, release and installer maintenance | [development](docs/development.md) |
| startup, request-size, streaming and local algorithm benchmarks | [development benchmarks](docs/development.md#short-process-latency-benchmark) |
| flags and verbatim help output | [README](README.md) |
| user-facing behavior and environment variables | [usage](docs/usage.md) |

## Commands and test discipline

```bash
cargo build
cargo build --release
cargo test
cargo test <name>
cargo fmt
cargo fmt --check
cargo clippy --all-targets -- -D warnings
python .github/extension_layout_test.py
python .github/lazy_manifest_test.py   # one extension behavior suite; select others from ci.yml
python .github/ci_e2e.py target/debug/yak
# Only with an isolated cwd and local-mock configuration; see below.
YAK_USER_PATH=/tmp/x cargo run -- "task" < /dev/null
```

- One behavior per test, under a descriptive name (`boundaries_clamp_to_char_edges`, not `test_foo`).
- Scratch trees come from `core/testutil`: `scratch_dir` creates an empty directory; `scratch_path` returns an absent path. Never hand-roll `env::temp_dir().join(...)` or key names on `process::id()`; parallel test threads share a PID.
- Smoke tests must isolate both `YAK_USER_PATH` (configured for a local mock) and the working directory before running a task: relocating user state does not disable project-local extensions or isolate their databases. Never let a test touch real user or project state. Run server and client in one script and pass `< /dev/null` when stdin is not the prompt; see [local mocks and CI](docs/development.md#hermetic-smoke-tests).
- Extension changes also need the matching Python behavior and host smoke suites; `cargo test` does not run them. Select scripts from [CI and platform coverage](docs/development.md#ci-and-platform-coverage) and [the CI workflow](.github/workflows/ci.yml), which owns the full matrix and dependency setup.
- `README.md` embeds every command's full `-h` output. Flag/help changes must refresh its matching block byte-for-byte; `tests/readme_help.rs` enforces this.

## Hard constraints

- **Core mechanisms, plugin surfaces.** Keep optional features in `extensions/`, not in the core registry or loop. Core owns shared execution, persistence and protocol mechanisms; installed plugin code/data are not rewritten by a binary update. Follow [plugin installation and migration](docs/extensions.md#plugin-owned-files) and ask before installing each migrated feature or changing installed user plugins.
- **Minimal dependencies.** Use only the existing dependency families: `ureq` (sync HTTP/TLS), `serde`/`serde_json` (`preserve_order` is required for JSON output parity), and `unicode-width` (terminal cell widths). Extend the handwritten helpers below instead of adding crates. A genuinely justified dependency needs its correctness/efficiency rationale recorded here and in the commit; handwritten reference-compatible behavior is intentional, not tech debt.
- **Sync throughout.** No async runtime or `block_on`. Blocking work uses a worker thread polled through `platform::interrupt`, following `core/http.rs`, never a second executor. Take every mutex through `core::sync::lock` so a poisoned guard cannot cascade failures.
- **Escapes belong in `theme.rs`.** Never hand-write color or cursor escape sequences elsewhere, including color-off paths; parser code may inspect existing sequences, but all styling comes from `theme.rs`.
- **Append-only, lossless transcripts.** Append turns; archive anything compaction removes. Never silently drop transcript data or repair corruption by guesswork. The one bounded torn-tail repair is documented in [the threads store](docs/architecture.md#threads-store).
- **Fail loudly.** An unresolvable model, corrupt file or refused action must surface. Avoid default-on-failure and silent fallbacks that hide real problems.
- **`--json` is a contract.** One-shot stdout contains only line-delimited events, with normal usage accounting and persistence. Approvals and diagnostics go to stderr; interactive sessions reject the flag.

## Source map

All paths below are relative to `src/`. `core/` takes only what two or more commands or domains share; single-domain code lives in its own top-level module, and `core/render_md` is the one documented exception (`src/core/mod.rs`).

| Path | Role |
|---|---|
| `main.rs` | console initialization, broken-pipe hook, `dispatch(argv)` |
| `providers/` | generic Anthropic/OpenAI Chat/Responses adapters, data catalog, unified `Msg`/`ToolDef`/`ToolCall` |
| `core/http.rs` | sync HTTP/SSE, retries and error taxonomy |
| `core/` | config, threads, event journals, attachments, text, Markdown, paths, private files, tmp |
| `agent/` | loop, REPL, approval ask UI, compaction, context, names, settings, system prompt |
| `agent/session/` | shared task execution across terminal/JSON/RPC, round persistence, replay, attachment budgets and session state |
| `agent/ext/` | extension discovery, manifests, script tools, resident lifecycle/protocol, required-plugin readiness, the lazy catalog behind `extension_search`/`extension_call`, event hooks, request context, model requests and provider plugins |
| `agent/tools/` | built-in `read`/`write`/`edit`/`bash`, registry and shared execution helpers |
| `term/` | line editor, picker, TaskView/rendering, ticker |
| `platform/` | terminal, shell, editor, pager, clipboard, cooperative interrupt; one complete implementation per platform and no weakening fallback |
| `read/` | streaming text-file reads |
| `commands/` | agent, threads, RPC; the `/model` cascade picker (model → thinking depth; library code, no CLI) |
| `commands/session.rs` | shared startup: config/model resolution, attachments, resume/fork, approvals, system prompt and tool selection |

Outside `src/`:

| Path | Role |
|---|---|
| `tests/` | integration suites that run the built binary: `readme_help.rs` (the README rule above) and `cli_shortcuts.rs` (the `-l`, `-S`/`--sess` and `-s` shortcuts behave like their long forms) |
| `extensions/` | every plugin example with its bundled content, plus the starter `templates/` that discovery skips; one row each in [the examples](docs/extensions.md#the-examples) |
| `.github/` | `workflows/ci.yml` (the authoritative job list), `workflows/release.yml`, and the CI-local Python `*_test.py` / `*_e2e.py` harnesses, which are never shipped |
| `install.sh`, `install.ps1` | the standalone installers, kept in sync with release asset names and with each other's breaking-range notices ([assets and installers](docs/development.md#assets-and-installers)) |

Reuse these handwritten helpers:

| Path | Purpose |
|---|---|
| `core/args.rs` | argument parsing and reference-shaped help |
| `b64.rs`, `core/sha256.rs` | base64 for wire/attachments; SHA-256 for fingerprints, cache keys and RPC message ids |
| `core/db.rs`, `jsonfmt.rs` | monotonic ULIDs/turn timestamps, reference-style JSON |
| `core/fsx.rs` | atomic same-directory replace and 0600 private writes for state, config and transcripts |
| `core/sync.rs` | the one mutex poisoning policy, `lock`, used across the tree |
| `core/text.rs`, `core/paths.rs` | character boundaries, truncation, ANSI stripping; `ancestors`/`nearest_dir_up` walks shared by discovery |
| `core/render_md/` | streaming/replay Markdown with CJK widths and setext lookahead |
| `term/render.rs`, `term/lineedit.rs` | shared TaskView/chrome wrapping, raw-mode editor and pickers |
| `theme.rs` | ANSI rendering, cursor controls and cached per-stream palettes |

## Storage layout

The state root is `user_dir()` (`~/.yak` on every platform), relocated by `YAK_USER_PATH`. Privacy enforcement, schemas, replay and migration rules live in [storage internals](docs/architecture.md#storage-ownership).

| Relative path | Owner / purpose |
|---|---|
| `threads/<ulid>.jsonl` | conversation transcript |
| `threads/<ulid>.lock` | live writer lock (empty advisory sidecar) |
| `threads/thread-names.json` | session display names |
| `events/<ulid>.jsonl` | RPC event journal for replay |
| `config.json`, `auth.json` | settings and OAuth credentials |
| `history.jsonl` | REPL history |
| `extensions/blacklist/blacklist` | command ask-list data owned by `blacklist.py` (a legacy root `blacklist` is migrated there; a project `.yak/blacklist` is read in place) |
| `YAK.md` | global memory, injected by the memory extension |
| `extensions/` | installed plugins and their owned content |
| `extensions/model_pin/pins.json` | directory pins, written by the extension and read by core |
| `extensions/{mcp_bridge,todo_board,stop_guard,usage_tracker,scheduler,ssh,permissions,bash_bg,hooks,evolve,session_search,vector_search,providers,memory,skills,commands,subagent,workflow}/` | per-plugin state, config and bundled content (MCP config/cache, todo board, goals, usage ledger, schedules/logs, ssh hosts/known_hosts/ctl, permission rules, background job logs, hook config, reflection state and change records, session index, vector store, provider model metadata caches, the global memory lock and backup, installed skills and collection clones, prompt templates, agent definitions, workflow graphs/runs); pre-layout root files migrate there once |
| `teams/` | team task board and member registry shared by `team_board.py` and `subagent` teammates |
| `tmp/` | pasted images, editor buffers, spilled output, Rust script cache |

Project-local configuration, memory, the ask-list and extensions live under `.yak/`; independent-window coordination stores its board at `<project>/.yak/extensions/collab/state.sqlite3` (see [collab](docs/collab.md)). Content layouts and legacy migrations are in [plugin-owned files](docs/extensions.md#plugin-owned-files). The advanced examples' homes are `extensions/subagent/main.py`/`extensions/team_board.py` (children and resident teammates), `workspace_checkpoint.py` (`/tree` restore and `/undo`) and `session_log.py` (bounded transcript recovery).

## Workflow

- Change only the authorized scope; leave unrelated working-tree edits intact. Do not commit, push or rewrite history without explicit permission. Deletion and migration must stay within the exact approved scope, including user files and stored history.
- Commits: imperative, lowercase, no prefix, subject only; one focused change each (for example, `add interactive agent repl with slash commands`).
- PRs target `main`. Before release work, read [the release procedure](docs/development.md#releases); release bodies are handwritten, never generated commit lists.
- Run `cargo fmt` before committing and keep `cargo clippy --all-targets -- -D warnings` clean.
- Flag, help or behavior changes must update the relevant README/help block and `docs/` home. New implementation detail belongs in that home; keep this file to navigation, mandatory constraints, maps and workflow rules.
