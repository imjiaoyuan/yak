# Development

Build, test and release procedures for contributors. Read [AGENTS.md](../AGENTS.md) for mandatory coding/test rules, [architecture](architecture.md) before changing a subsystem, and the [user manual](usage.md) for runtime behavior. This guide is read on demand, not injected into every agent request.

## Build and test

The command checklist lives in [AGENTS.md](../AGENTS.md#commands-and-test-discipline). `cargo test` runs inline `#[cfg(test)]` modules and the `tests/` integration suites (`readme_help.rs`, `cli_shortcuts.rs`); `cargo test <name>` selects a behavior by name. The release profile uses full LTO, stripping and `codegen-units=1`.

### Hermetic smoke tests

Relocate all user state with `YAK_USER_PATH` so a smoke test cannot use real credentials or modify real conversations:

```bash
YAK_USER_PATH=/tmp/x cargo run -- "task" < /dev/null
```

That directory needs a test configuration pointing at a local mock. For a full-path test, use Python's `http.server` on `127.0.0.1` with OpenAI-style SSE, or Anthropic's `event:`-framed SSE for `/v1/messages`, and write the corresponding `config.json` under the isolated user path. Start server and client in the same script: backgrounded servers do not survive between tool calls. Pass `< /dev/null` unless piped stdin is deliberately part of the prompt; the CLI consumes it as prompt text.

The working harness builds its own mock server and temporary configuration. Against a fresh debug build:

```bash
cargo build
python .github/ci_e2e.py target/debug/yak
```

Use a fresh temporary state directory for ad-hoc tests rather than sharing an old `/tmp/x` between unrelated runs. Also run model tasks in an isolated temporary working directory: `YAK_USER_PATH` isolates global state, not project-local extensions or their databases. The [environment reference](usage.md#environment-variables) lists the remaining overrides; model HTTP traffic also honors proxy variables, so keep test endpoints local.

### Short-process latency benchmark

The ignored platform benchmark runs a no-op command and 10 ms / 40 ms sleeps through the normal shell runner, with 60 samples per command. It reports p50/p95 wall time, including process startup and pipe collection, using the platform's default shell rather than `YAK_SHELL`:

```bash
cargo test --release benchmark_short_process_completion_latency -- --ignored --nocapture --test-threads=1
```

Run it without other builds or tests competing for the machine, and compare the same shell, build profile and host. It does not call a model or load extensions. These numbers measure local tool overhead, not end-to-end model latency; do not enforce timing thresholds in CI.

### Startup, request-size and streaming benchmarks

Measure fresh-process startup and request sizes against an in-process local SSE server:

```bash
cargo build --release
python .github/efficiency_bench.py target/release/yak
python .github/efficiency_bench.py target/release/yak --samples 15 --plugins memory kernel bash_bg
```

The harness isolates both user state and cwd. It compares the core alone, selected bundled plugins as shipped, and the same plugins with lazy declarations removed. Every sample starts a new process; filesystem caches are not flushed. It reports median/p95 time to the first mock request, median total process time, and UTF-8 request, system-content and tool-schema byte counts (which must stay identical across samples). Byte counts are not provider token counts or billing estimates; the mock does not measure prompt-cache savings. Use only trusted plugins whose initialization is appropriate for a benchmark. Compare the same build profile and plugin set without competing builds or tests; the eager comparison is a benchmark fixture, not an installation change.

The ignored SSE benchmark separates framing from the read-worker/channel path:

```bash
cargo test --release benchmark_sse_short_frames -- --ignored --nocapture --test-threads=1
```

It uses in-memory events, not network or model generation time. Keep the per-line consumer acknowledgement: it prevents another blocking body read after a terminal or rejected frame. Faster buffered reads must not weaken cancellation, byte-level idle detection or completion handling.

### Compaction cut-search benchmark

Compare the retained-suffix search with the previous full suffix-table algorithm on synthetic 1000-message ASCII and mixed Chinese/ASCII histories, keeping 20k tokens. The benchmark alternates old/new execution order across 30 samples per algorithm and checks identical cuts:

```bash
cargo test --release benchmark_compaction_cut_search -- --ignored --nocapture --test-threads=1
```

This measures the cut search only, not a summarizer request. A window that requires the entire history still needs a full scan; gains come from not pricing the dropped prefix when the recent window fits.

### Context and request-assembly benchmarks

```bash
cargo test --release benchmark_json_token_estimate -- --ignored --nocapture --test-threads=1
cargo test --release benchmark_context_measure -- --ignored --nocapture --test-threads=1
cargo test --release benchmark_background_prefix_recheck -- --ignored --nocapture --test-threads=1
cargo test --release benchmark_request_body_build_and_serialization -- --ignored --nocapture --test-threads=1
```

These isolate local estimation, prefix validation and request assembly; they do not measure provider latency. JSON token estimation must remain equivalent to estimating the compact serialized JSON, including escapes and wide characters. A cached background-prefix match is valid only until a history rewrite invalidates it. Request assembly and final JSON serialization are reported separately so avoiding repeated capability lookups is not confused with eliminating wire serialization.

### Edit-planning benchmark

Measure planning on a synthetic 40,000-line source file with exact-only, mixed exact/fuzzy and all-fuzzy replacement batches:

```bash
cargo test --release benchmark_plan_edits_large_file -- --ignored --nocapture --test-threads=1
```

The benchmark reports minimum and median planning time; file reads, approval, diff rendering and writes are excluded. Use identical fixtures when comparing revisions, and retain the ambiguity and mixed-fuzzy regression tests alongside performance changes.

### CI and platform coverage

[`.github/workflows/ci.yml`](../.github/workflows/ci.yml) is authoritative for the current job list. A lint job runs `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`; the main matrix runs on Ubuntu, macOS and Windows with Python 3.12 and Node 22, installing `extensions/bioinformatics/requirements.txt` for the bioinformatics suites: Rust tests, Python extension tests, a release build, then host/provider/interactive smoke tests.

The scripts below are CI-local harnesses, not shipped runtime code. RPC client suites use the matrix's existing Node 22 setup; the library under `extensions/rpc_client/` has no npm runtime dependencies. Runtime/declaration name parity is tested, but static TypeScript checking requires a TypeScript compiler and Node typings in the consuming application. Pass the newly built binary as their argument (`target/debug/yak` locally; `target/release/yak`, with `.exe` on Windows, in CI). The provider plugin has stdio behavior suites of its own: `.github/chatgpt_plugin_test.py`, `.github/gemini_plugin_test.py` and `.github/provider_login_test.py`, each driving `extensions/providers` with local mocks.

| Harness under `.github/` | Coverage |
|---|---|
| `ci_e2e.py` | full CLI paths, extensions, RPC and local provider mocks |
| `rpc_surfaces_e2e.py` | RPC command/skill/plugin discovery and metadata, schema, command text/task/actions, task-local system restoration, resource invalidation, interaction request/close lifecycle, typed errors and live history/state queries |
| `rpc_client_test.mjs` | dependency-free client framing/correlation, cancellation/deadlines, connection failures, typed errors, event listeners and declaration/schema name parity (`node --test`) |
| `rpc_client_e2e.mjs` | typed client and Node adapter against an isolated real RPC child, with no model requests: negotiation, concurrent reads, schema, errors, shutdown and spawn failure |
| `ci_repl.py` | PTY interaction: multiline keys, kitty CSI-u folding, `!` completion, ctrl+g editor round-trip, and `/tree` branching with real file writes and `workspace_checkpoint.py` restore |
| `provider_e2e.py` | API-key Responses plus plugin-backed Gemini against local mocks |
| `wf_e2e.py` | `extensions/workflow/main.py` through the extension host against SSE mocks: two-model graph, event log, human-gate park/answer cycle (a real pty REPL, Unix only) |
| `wf_protocol_e2e.py` | the same workflow scenarios driven over the extension's own stdio protocol with real `yak --json` agent nodes: no terminal, so it runs on every platform including Windows |
| `bioinformatics_e2e.py` | bioinformatics extension through the host |
| `evolve_e2e.py` | automatic learning through the host |
| `collab_e2e.py` | independent plugin processes sharing a project: request context, file conflict denial, disjoint writes and transcript persistence |

`ci_repl.py` and `wf_e2e.py` use PTYs and skip themselves on Windows. Run them on Unix when changing terminal or workflow behavior; a passing Windows run does not exercise those paths. Other extension behavior and layout checks are listed in the workflow alongside these smoke tests.

## Releases

The remote is `github.com/imjiaoyuan/yak`, with `main` as the release branch. Tagged `v*` releases trigger [`.github/workflows/release.yml`](../.github/workflows/release.yml). The workflow creates a bare release for matrix uploads; it does not generate the release body.

### Assets and installers

The release matrix builds six targets:

| Target | Archive |
|---|---|
| `aarch64-apple-darwin` | `.tar.gz` |
| `x86_64-apple-darwin` | `.tar.gz` |
| `x86_64-pc-windows-msvc` | `.zip` |
| `x86_64-unknown-linux-gnu` | `.tar.gz` |
| `x86_64-unknown-linux-musl` | `.tar.gz` |
| `aarch64-unknown-linux-musl` | `.tar.gz` |

Keep repo-root `install.sh` and `install.ps1` in sync with asset names: `yak-<target>.tar.gz` on Unix and `yak-<target>.zip` on Windows, each accompanied by a `.sha256` checksum. Installation, version comparisons, user-level destinations and the `YAK_FORCE`, `YAK_VERSION`, `YAK_REPO`, `YAK_INSTALL_DIR` and `YAK_GH_PROXY` overrides are documented in [README's Install section](../README.md#install); update that home when their user-facing behavior changes.

Keep the Unix and PowerShell installers' version-scoped notices in sync: the known major breaking paths are `0.5.x → 0.6.x` and `0.6.x → 0.7.x`, including upgrades that skip directly from `0.5.x` to `0.7.x`. Do not classify same-series patch updates or future release series as breaking by default. Add any later migration boundary explicitly when its release is prepared.

The paste-ready audit prompt must request a read-only check first, distinguish absent optional plugins from failures, preserve user data, and require confirmation before updating each plugin or moving/deleting files.

The Arch AUR packages `rust-yak` and `rust-yak-bin` use print-only hooks: installation lists the known breaking ranges, while upgrades compare the old and new versions and show the audit prompt only for those paths. Package changes must include regenerated `.SRCINFO` and a package release bump. The hooks must not run yak as root or modify users' plugins or data. Neither delivery path performs plugin migration automatically.

Users receive the new notice only after the updated installer or package is published; changing local files does not notify existing installations.

For installer maintenance, proxy mode switches latest-tag discovery from the releases redirect to the GitHub API because prefix-style proxies pass the API through. All GitHub traffic must use the selected proxy prefix, not only the final binary download. The Pages site at `https://jiaoyuan.org/yak/` serves only the two installer scripts from the `main` root, never binaries.

### Release notes

The releases page is the changelog; do not add a CHANGELOG file. Write the body by hand in the voice of releases before v0.5.10:

1. `## Bug Fixes`
2. `## Improvements`
3. `## Install`, with the standard Bash line, PowerShell line and updater sentence from [README](../README.md#install).

For a breaking release, put a prominent `> [!WARNING]` block before `## Bug Fixes`. Name the exact affected upgrade range (for example, `0.5.x → 0.6.x` or `0.6.x → 0.7.x`), explain which old behavior disappears, and state that binary updates do not update installed plugins. Include backup, read-only audit and confirmation steps; distinguish optional plugins from required migrations. Keep the warning scoped to that release rather than predicting later releases. Existing `v0.6.0`/`v0.6.1` notes and the next `v0.7.0` notes should identify their own applicable migration paths; prepare edits for review before changing published release bodies.

Use one user-facing sentence per change, not commit subjects or a generated commit list. Publish the prepared body with:

```bash
gh release edit <tag> --notes-file <file>
```
