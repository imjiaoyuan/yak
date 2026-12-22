# yak

[![release](https://img.shields.io/github/v/release/imjiaoyuan/yak)](https://github.com/imjiaoyuan/yak/releases/latest)
[![tests](https://img.shields.io/github/actions/workflow/status/imjiaoyuan/yak/ci.yml?label=tests)](https://github.com/imjiaoyuan/yak/actions/workflows/ci.yml)
[![license](https://img.shields.io/github/license/imjiaoyuan/yak)](LICENSE)
[![platform](https://img.shields.io/badge/platform-linux%20%7C%20macOS%20%7C%20Windows-0078d7)](#platform-notes)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-dark.svg">
  <img align="right" src="docs/assets/icon.svg" width="120" alt="yak">
</picture>

A plugin-based harness for LLMs in Rust that lives in your terminal: `yak "fix the failing test"` runs one task with tools (reading, editing, searching, running commands) and bare `yak` opens an interactive session. Sessions are stored as thread files and can be resumed anytime.

The core is only the agent loop, request path, threads, tools and extension protocol. Everything else is an independent plugin; uninstalled means absent, not broken.

One binary, four direct dependencies (`ureq`, `serde`, `serde_json`, `unicode-width`), no async runtime, every other piece handwritten in-tree. Linux, macOS and Windows.

## Install

On Arch Linux, install one of the AUR packages with an AUR helper:

```bash
paru -S rust-yak-bin  # prebuilt binary
# or: paru -S rust-yak  # build from source
```

Both packages install the `yak` command. Update them through your AUR helper (`paru -Syu`); do not use the standalone installer to overwrite a package-managed binary. Installation prints the known breaking version ranges, and upgrades crossing those ranges print a plugin-audit prompt. Neither hook modifies your plugins or user data.

On other Linux distributions and macOS, download the prebuilt binary, verify its sha256 and install it with:

```bash
curl -fsSL https://jiaoyuan.org/yak/install.sh | sh
```

It lands in `~/.local/bin`, no root needed, and adds that directory to your `PATH` when missing. Windows does the same from PowerShell:

```powershell
irm https://jiaoyuan.org/yak/install.ps1 | iex
```

It lands in `%USERPROFILE%\.local\bin`, no admin needed, and appends that directory to the user `Path`. Re-running either line is the updater: it checks the latest GitHub release, prints `updating 0.2.1 -> 0.2.2` when it moves and leaves an unchanged version alone. `YAK_FORCE=1` reinstalls anyway; `YAK_VERSION` pins a release tag, `YAK_REPO` installs from a fork and `YAK_INSTALL_DIR` picks a different directory. `YAK_GH_PROXY=1` routes every download through `https://gh-proxy.com/` for hosts where GitHub is slow or unreachable: any prefix-style proxy URL works as the value too, and behind a proxy the latest-version lookup switches from the releases redirect to the GitHub API, which such proxies pass through. On Linux the static musl build is used, so the same binary runs on any distribution; prebuilt targets today are x86_64 and aarch64 Linux, x86_64 and aarch64 macOS, and x86_64 Windows.

> [!WARNING]
> **`0.5.x → 0.6.x` and `0.6.x → 0.7.x` contain major breaking changes.** Updating the binary alone does not preserve every old feature or update installed plugins.

- **`0.5.x → 0.6.x`:** approval policies and commands such as `/compact` moved to plugins, and plugin-owned data layouts changed. Without the relevant gate plugins, the old built-in approval policy no longer restricts tool execution.
- **`0.6.x → 0.7.x`:** provider login and export moved to plugins; installed provider plugins and RPC clients need compatibility checks. The combined `providers` plugin replaces the former provider plugins; do not enable both old and new owners of the same provider kind.

The standalone installers and AUR upgrade hooks print a check-only audit prompt for these known paths, including a direct `0.5.x → 0.7.x` upgrade. They do not label every patch update or releases after `0.7.x` as breaking; review the relevant release notes for other changes.

Before migrating, back up your state directory (`YAK_USER_PATH` or `~/.yak`). Restart yak with the new binary, paste the audit prompt, and review the proposed updates, migrations and cleanup before approving each plugin or file operation. Missing optional plugins are not installation failures. Neither the installer nor the AUR hooks install plugins or migrate their data.

Building from source works the same everywhere:

```bash
git clone https://github.com/imjiaoyuan/yak
cd yak
cargo build --release
```

You need a Rust toolchain (install one with [rustup](https://rustup.rs)). The binary lands in `target/release/yak` (`target\release\yak.exe` on Windows): put it on your `PATH`. State lives under `~/.yak` (`%USERPROFILE%\.yak` on Windows); set `YAK_USER_PATH` to relocate it. Requests to OpenCode's Go/Zen gateway carry a per-conversation `x-opencode-session` id; set `YAK_SESSION_ID` to pin one id across several `yak` invocations of the same conversation.

### Platform notes

Linux, macOS and Windows all use the native platform implementation for the same terminal experience: raw-mode line editing, arrow-key pickers, and esc/ctrl-c interrupt while an agent task runs. Shell commands use `sh` on Linux/macOS and PowerShell on Windows by default; set `YAK_SHELL` to override the program (for example `cmd`, `powershell`, `pwsh`, `bash`, `zsh`, or any other shell on `PATH`). The interactive features need a real terminal; with piped stdin the CLI reads plain input.

## Usage

The shortest version:

```bash
yak                            # open the interactive session
yak "fix the failing test"      # run one task, then exit
cat error.log | yak "what broke?"   # the prompt can come from stdin
```

Piped output is plain text (no colours, no control codes) so it drops straight into a file or another command.

The first run needs a model. Add a provider block to `~/.yak/config.json` by hand: the key is either the value itself or `${ENV_VAR}`, read from the environment at request time:

```json
{
  "providers": {
    "deepseek": {
      "kind": "openai-compat",
      "base_url": "https://api.deepseek.com",
      "api_key": "${DEEPSEEK_API_KEY}",
      "models": ["deepseek-chat", "deepseek-reasoner"]
    }
  }
}
```

Then `/model` picks the model, fetches the provider's current model list, switches the session and saves the global default. Type `/th`, Tab, Enter to open the active model’s thinking selector, choose with the arrow keys and confirm with Enter. While a task runs, the status bar and input row follow the end of the conversation inline (short conversations keep the blank space below the input, and full ones scroll normally); Enter submits a supplement to the current task, and `/next <task>` explicitly queues a separate task. Each conversation keeps its own thinking effort and restores it on resume. The [provider table](docs/usage.md#providers-and-models) lists shipped providers' `kind`, `base_url` and environment variable. Provider plugins add other kinds. Install the repository's `providers` plugin and run `/reload`; it owns the `codex` and `gemini` kinds and adds `/login` and `/logout`, including an interactive provider chooser for the table above and ChatGPT sign-in:

```bash
mkdir -p ~/.yak/extensions && curl -fsSL https://github.com/imjiaoyuan/yak/archive/refs/heads/main.tar.gz | tar -xz -C ~/.yak/extensions --strip-components=2 "yak-main/extensions/providers"
```

Use a project's `.yak/extensions` for a project-local install (`wget -qO- <url>` works in place of `curl -fsSL <url>`). Use `kind: "responses"` for the API-key Responses API; `kind: "openai-compat"` keeps Chat Completions.

Attachments ride along natively (images, PDFs, audio, text) and in a session ctrl+v pastes the clipboard image straight into the prompt. Install the `memory` example plugin (see [Plugins](docs/usage.md#plugins)) and ask "remember this preference: ...": the `memory` tool files it in `~/.yak/YAK.md`, injected into every future session.

```bash
yak -a shot.png "what is wrong here?"
yak -a https://example.com/page "summarise this"
```

### Going deeper

The front page ends here. Everything else lives in [`docs/usage.md`](docs/usage.md):

- [The interactive session](docs/usage.md#the-interactive-session): slash commands, tab completion, `!cmd`, interrupting a running task; [inspect context occupancy](docs/usage.md#inspect-context-occupancy) with `/status`
- [Approvals and the blacklist](docs/usage.md#approvals-and-the-blacklist): the two gate plugins, their modes and rule files
- [Tools](docs/usage.md#tools): the surviving built-ins and the example-extension tools migrated off the registry
- [Attachments](docs/usage.md#attachments): files, URLs, stdin, clipboard pastes
- [Sessions](docs/usage.md#sessions): resume, fork, export (plugin), `--no-session`
- [Session tree](docs/usage.md#session-tree): `/tree` jumps that branch instead of truncating
- [Skills](docs/usage.md#skills), [automatic learning](docs/usage.md#automatic-learning) and [prompt templates](docs/usage.md#prompt-templates)
- [Providers and models](docs/usage.md#providers-and-models): provider config, provider plugins, aliases
- [Tuning the agent](docs/usage.md#tuning-the-agent): tool policies, request caps, cache TTL, compaction
- [The --json interface](docs/usage.md#the---json-interface): drive `yak` from an editor, CI lane or another agent
- [The --rpc control mode](docs/usage.md#the---rpc-control-mode): a long-lived session steered over JSONL: prompts, steers and approvals from another process
- [Plugins](docs/usage.md#plugins): script tools (Python, Node, R, shell, Rust: `.rs` sources compile on first call by default), explicit runtime selection, resident extensions, subagents, MCP

The plugin wire protocol has its own full reference: [`docs/extensions.md`](docs/extensions.md).

## Extension examples

Plugins and their bundled content live together under `extensions/`; copy only what you need, and nothing mounts unless you install it. Pure-tool plugins with an on-demand manifest stay unstarted and keep their individual tool schemas out of model requests until needed; see [plugin loading](docs/extensions.md#on-demand-pure-tool-plugins).

- [`extensions/`](https://github.com/imjiaoyuan/yak/tree/main/extensions): the six migrated agent surfaces (`ls`, `plan` (the former `update_plan`), `search` (grep+glob), `memory` (the former `remember`), `webfetch`, and `skills` itself (SKILL.md discovery, the `<available_skills>` block and every `/skill:<name>` command)), plus templates, an MCP bridge, a [native bioinformatics plugin](extensions/bioinformatics/README.md), subagents and more
- [`extensions/workflow/graphs/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/workflow/graphs): JSON graphs for the `workflow/main.py` orchestration extension: see [its README](extensions/workflow/README.md)
- [`extensions/skills/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/skills): the plain SKILL.md folders `release-checklist` and `commit-hygiene` that the skills extension mounts
- [`extensions/subagent/agents/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/subagent/agents): subagent definitions
- [`extensions/commands/templates/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/commands/templates): `init`, a prompt template that refreshes a repository's `AGENTS.md` from its current tree

Copy only trusted extensions: they run with your user permissions. See [plugin installation and migration](docs/extensions.md).

## Help

```
A plugin-based harness for LLMs in Rust

Usage:
  yak [flags] [PROMPT]

Bare `yak` opens an interactive session; `yak "task"` runs one
agentic task with tools.

Available commands:
  threads     List recent conversations (--all, --json, -n N)
  -l, --list  That same list without the subcommand

Notable flags:
  --rpc          Long-lived JSONL control mode (commands in, events out)
  --json         One task as a JSON event stream
  -r, --resume   Browse past sessions and continue one
  -S, --session  Continue the session with the given ID

Flags:
  -h, --help      Show this message and exit
  -v, --version   Show the version number
```

```
List recent conversations

Usage: yak threads [OPTIONS] 

Options:
  -h, --help            Show this message and exit
  -a, --all             Every directory, not only this one
      --json            One JSON array of thread objects on stdout
  -n, --limit N         How many rows (default 20)
```

## Development

```bash
cargo build            # debug build
cargo build --release
cargo test             # inline #[cfg(test)] modules across the tree
YAK_USER_PATH=/tmp/x cargo run -- "smoke test prompt"
```

The source is organized by role: `src/commands/` holds one file per subcommand (flags, help, wiring), `src/core/` the shared kernel (config, the thread store, http, rendering), `src/providers/` one adapter per protocol plus the shared message model and the provider catalog, and the domains live top-level as `agent/` and `term/` (line editing, pickers, the spinner, terminal size). Tests are inline per module; run one with `cargo test <name>`.

Contributor rules and the module/storage maps live in [`AGENTS.md`](AGENTS.md). Read [`docs/development.md`](docs/development.md) for hermetic tests, CI and release procedures, or [`docs/architecture.md`](docs/architecture.md) for request-path, agent-loop, storage and rendering internals.
