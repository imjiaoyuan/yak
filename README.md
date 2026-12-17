# yak

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-dark.svg">
  <img align="right" src="docs/assets/icon.svg" width="120" alt="yak">
</picture>

A plugin-based harness for LLMs in Rust that lives in your terminal: `yak "fix the failing test"` runs one task with tools (reading, editing, searching, running commands) and bare `yak` opens an interactive session. Sessions are stored as thread files and can be resumed anytime.

One binary, four direct dependencies (`ureq`, `serde`, `serde_json`, `unicode-width`), no async runtime, every other piece handwritten in-tree. Linux, macOS and Windows.

## Install

Linux and macOS download the prebuilt binary, verify its sha256 and install it with:

```bash
curl -fsSL https://jiaoyuan.org/yak/install.sh | sh
```

It lands in `~/.local/bin`, no root needed, and adds that directory to your `PATH` when missing. Windows does the same from PowerShell:

```powershell
irm https://jiaoyuan.org/yak/install.ps1 | iex
```

It lands in `%USERPROFILE%\.local\bin`, no admin needed, and appends that directory to the user `Path`. Re-running either line is the updater: it checks the latest GitHub release, prints `updating 0.2.1 -> 0.2.2` when it moves and leaves an unchanged version alone. `YAK_FORCE=1` reinstalls anyway; `YAK_VERSION` pins a release tag, `YAK_REPO` installs from a fork and `YAK_INSTALL_DIR` picks a different directory. `YAK_GH_PROXY=1` routes every download through `https://gh-proxy.com/` for hosts where GitHub is slow or unreachable — any prefix-style proxy URL works as the value too, and behind a proxy the latest-version lookup switches from the releases redirect to the GitHub API, which such proxies pass through. On Linux the static musl build is used, so the same binary runs on any distribution; prebuilt targets today are x86_64 and aarch64 Linux, x86_64 and aarch64 macOS, and x86_64 Windows.

When an installed binary changes version, the installer prints a check-only prompt for auditing plugins and legacy files. It does not install plugins or migrate their data.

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

The first run needs a model. Add a provider block to `~/.yak/config.json` by hand — the key is either the value itself or `${ENV_VAR}`, read from the environment at request time:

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

Then `/model` picks the model and saves it as the default. The [provider table](docs/usage.md#providers-and-models) lists every known provider's `kind`, `base_url` and environment variable. Two families are plugins rather than core kinds: copy `extensions/chatgpt` or `extensions/gemini` from the repository into `~/.yak/extensions/` (or a project's `.yak/extensions/`), run `/reload`, and for ChatGPT `/login` in the browser before `/model`.

`/model` fetches the selected provider's current model list (including ChatGPT subscriptions), switches the current session and saves the global default without copying the discovered catalog into config. Optional directory memory is handled by the `model_pin` extension when a task starts; existing directory pins still take precedence over the global default for new sessions.

Use `kind: "responses"` with `base_url: "https://api.openai.com/v1"` for the API-key Responses API; `kind: "openai-compat"` keeps Chat Completions. Custom providers can select `responses` too. Native Gemini (including signed tool history) comes from the `gemini` plugin's `kind: "gemini"`; the `google` entry keeps Google’s OpenAI-compatible endpoint.

Attachments ride along natively (images, PDFs, audio, text) and in a session ctrl+v pastes the clipboard image straight into the prompt. Ask "remember this preference: ..." and the `memory` tool files it in `~/.yak/YAK.md`, injected into every future session.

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
- [Providers and models](docs/usage.md#providers-and-models): hand-edited provider config, the `chatgpt` and `gemini` plugins, aliases
- [Tuning the agent](docs/usage.md#tuning-the-agent): tool policies, request caps, cache TTL, compaction
- [The --json interface](docs/usage.md#the---json-interface): drive `yak` from an editor, CI lane or another agent
- [The --rpc control mode](docs/usage.md#the---rpc-control-mode): a long-lived session steered over JSONL — prompts, steers and approvals from another process
- [Plugins](docs/usage.md#plugins): script tools (Python, Node, R, shell, Rust — `.rs` sources compile on first call by default), explicit runtime selection, resident extensions, subagents, MCP

The plugin wire protocol has its own full reference: [`docs/extensions.md`](docs/extensions.md).

## Extension examples

Plugins and their bundled content live together under `extensions/` — copy only what you need; nothing mounts unless you install it. Pure-tool plugins with an on-demand manifest stay unstarted and keep their individual tool schemas out of model requests until needed; see [plugin loading](docs/extensions.md#on-demand-pure-tool-plugins).

- [`extensions/`](https://github.com/imjiaoyuan/yak/tree/main/extensions): the six migrated agent surfaces — `ls`, `plan` (the former `update_plan`), `search` (grep+glob), `memory` (the former `remember`), `webfetch`, and `skills` itself (SKILL.md discovery, the `<available_skills>` block and every `/skill:<name>` command) — plus templates, an MCP bridge, a [native bioinformatics plugin](extensions/bioinformatics/README.md), subagents and more
- [`extensions/workflow/graphs/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/workflow/graphs): JSON graphs for the `workflow/main.py` orchestration extension — see [its README](extensions/workflow/README.md)
- [`extensions/skills/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/skills): `release-checklist` and `commit-hygiene` — plain SKILL.md folders the skills extension mounts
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
