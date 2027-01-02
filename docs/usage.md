# Usage

Everything beyond the quick start: tools, approvals, the session store, models and config, plugins, attachments, the `--json` machine interface. Nothing here is needed to run `yak "fix the failing test"`; that much is on the front page. This page is for the second day, when you want to tune the agent, write an extension, or understand where your conversations live.

## Table of contents

- [The interactive session](#the-interactive-session)
- [Per-run flags](#per-run-flags)
- [Environment variables](#environment-variables)
- [Approvals and the blacklist](#approvals-and-the-blacklist)
- [Tools](#tools)
- [Attachments](#attachments)
- [Sessions](#sessions)
- [Session tree](#session-tree)
- [Skills](#skills)
- [Automatic learning](#automatic-learning)
- [Prompt templates](#prompt-templates)
- [Providers and models](#providers-and-models)
- [Tuning the agent](#tuning-the-agent)
- [The --json interface](#the---json-interface)
- [The --rpc control mode](#the---rpc-control-mode)
- [Session names](#session-names)
- [HTML export](#html-export)
- [Plugins](#plugins)

## The interactive session

Bare `yak` opens the interactive session. Slash commands cover the model and the session: `/model`, `/clear`, `/resume`, `/tree`, `/reload`, … `/help` lists every one, including your skills as `/skill:<name>` and commands installed by plugins (the `providers` plugin adds `/login` and `/logout`). Install the `thinking` example for `/thinking [level]` (bare opens the effort picker; `off` restores the model default), and the `export` and `status` examples for the `/export` and `/status` surfaces. `!cmd` runs a shell command directly. Tab completes command names and paths (the built-ins, your skills, extension commands and your [prompt templates](#prompt-templates) alike), and a recognized command line is echoed bold as you type it. A slash command and its argument may be separated by any whitespace (spaces, tabs or newlines). A mistyped slash command close to a registered one prints a did-you-mean and sends nothing to the model; a line that opens with a path stays ordinary task text.

### Inspect context occupancy

With the [`status` example](../extensions/status) installed, type `/status` while idle to see estimated context tokens, the model's window, occupancy percentage, remaining space and the automatic compaction threshold. It also shows local estimates for system instructions, tool definitions and messages, plus the last request's cache-read share. The dedicated [`context_window` plugin](../extensions/context_window.py) adds `/context` (alias `/ctx`) for a focused occupancy bar of the active model, `/context <provider/model>` for another configured model's window from `config.json` with the current conversation projected onto it, and `/context all` to list every configured provider/model window with unknowns marked. These are separate from cumulative session usage and the `this task` footer: repeated history is billed again on each request, so neither cumulative counter measures window occupancy.

A `~` marks an estimate. `provider-calibrated` uses a valid service usage report plus an estimated tail; `local estimate` means no valid report covers the current context. The component estimates are not an exact split of service usage and omit attachment payload costs. A missing model capacity reads `window unknown`, with automatic compaction off; record the provider's actual token capacity in the model's `context_window` option under `config.json`'s `models.options` table rather than guessing it. If you installed an earlier copy of the status example, update that copy too; rebuilding the binary does not replace installed extensions.

Ctrl-c or esc interrupts a running task. There is no input surface while it works: keystrokes other than the interrupt are swallowed, and the next message is composed in the editor once the task ends.

If the response stream drops after any answer text, thinking or tool-call output, yak saves the partial response and reports the failure. Unfinished tool calls are recorded as interrupted and never executed. Automatic stream recovery makes a bounded retry only before any output; no continuation instruction is inserted into the thread. A connection that sends no body bytes for 300 seconds reports an idle timeout.

A project instructions file (`AGENTS.md` / `AGENTS.override.md` / `CLAUDE.md`, the nearest walking up from the working directory, `AGENTS.override.md` winning) rides the system prompt whole; the banner shows which one is in play.

Rendering is on only for a real terminal: answers stream as markdown with a left margin, and piped output is the raw text. Reasoning is never printed: a dim `thinking ... end` line just marks that it happened.

## Per-run flags

```bash
yak -m deepseek/deepseek-chat "..."        # pick a model for this run
yak -o temperature=0.2 -o top_p=0.9 "..."  # extra model options
yak --thinking high "..."                  # off | minimal | low | medium | high | xhigh
yak -s "you are a Rust reviewer" "..."     # replace the system prompt
yak --append-system-prompt "be terse" "..."
yak --tools read,grep "..."                # limit the toolbox (names or * patterns; +name/-name edits the default set)
yak --max-rounds 20 "..."                  # stop the run after N model rounds (500 by default)
yak --json "..."                           # line-delimited events instead of the UI
```

`--thinking` maps to `reasoning_effort` on OpenAI-compatible endpoints and to a thinking budget on Anthropic ones. `--max-request-bytes` caps one request body in bytes (32MB by default): lower it when a gateway in front of the model refuses less than the provider documents.

## Environment variables

These variables configure the core runtime; individual extensions document their own variables beside their scripts.

| Variable | Effect |
|---|---|
| `YAK_USER_PATH` | Relocates the entire user-state root, normally `~/.yak`; use an isolated path for tests. |
| `YAK_MODEL` | Overrides the stored default, but loses to `-m`; see [model selection](#providers-and-models). |
| `YAK_SHELL` | Selects the shell for agent `bash` calls and `!cmd`; defaults are `sh` on Unix and PowerShell on Windows. |
| `YAK_SESSION_ID` | Pins the per-conversation `x-opencode-session` id across invocations. |
| `COLUMNS`, `LINES` | Terminal sizing. |
| `TERM`, `COLORTERM`, `NO_COLOR`, `CLICOLOR_FORCE` | Terminal capabilities and the color gate. |
| `EDITOR`, `VISUAL` | Editor selection for the ctrl+g round-trip. |
| `HOME`, `USERPROFILE` | User-directory root when `YAK_USER_PATH` is not set. |

Model HTTP traffic honors the usual proxy environment variables through `ureq`. Installer-specific overrides are listed in [README's Install section](../README.md#install).

## Approvals and the blacklist

Approval policies are provided by plugins. The core does not impose its own policy: with no gate extension installed, everything runs and nothing prompts. Two independent gate examples ship as single files: [`approval`](../extensions/approval) (the mode gate) and [`blacklist.py`](../extensions/blacklist.py) (the command gate). Copy either or both into `~/.yak/extensions/` or a project's `.yak/extensions/`, then `/reload`. A gate advertises `"gate": true` and a `tool_call` subscription in its `initialize` reply, which makes it authoritative and fail-closed: its deny/ask/allow verdict counts in the merge, and a timeout, crash or malformed reply denies rather than passes. With both installed the core merges the verdicts per call: **any deny wins, else any ask prompts, else the call runs**.

**The `approval` gate** (`approval`) is the mode gate, config-driven with no rule files. Two knobs in config.json's `agent` section, read live:

```json
{"agent": {"approval": "write", "tools": {"deploy": "prompt", "git_push": "deny"}}}
```

- `agent.approval` is the mode: `off` (the default: everything runs), `exec` (every exec-tier call asks: bash, webfetch, extension tools), or `write` (write-tier and exec-tier calls ask: file edits and writes too). The mode itself does not ask for read-tier calls (reads, searches); an explicit per-tool policy can still ask.
- `agent.tools` is per-tool policy: `deny` refuses, `prompt` asks, `allow` runs free; a per-tool policy wins over the mode for that tool, and `allow` falls through to any other installed gate. `/approval` prints the effective mode and policies.

Two ways to tighten the gate without editing the user config. `/approval off|exec|write` switches the mode for this session only: `config.json` is untouched, `/approval reset` returns to it, and restarting the extension clears the override. An unchanged healthy extension keeps its state across `/reload`. The nearest project `.yak/config.json` (walking up from the working directory, bounded by the git root) may carry its own `agent.approval` and `agent.tools`: it layers on top of the user config and can only make the policy stricter; the stricter mode wins, a stricter per-tool policy wins, and a project `allow` that would loosen the user policy is ignored with a warning on stderr. The project file is never written.

**The `blacklist` gate** (`blacklist.py`) is the command gate, carrying the hard refusals and the ask-list. Nothing can switch the refusals off: privilege escalation (`sudo`, `su`, `doas`), filesystem creation and destruction (`mkfs*`, `mkswap`, `fdisk`, `parted`, `dd`, `shred`, `wipefs`), machine control (`shutdown`, `reboot`, `poweroff`, `halt`, `init`), a fork bomb, a write into a real device node (`> /dev/sda`; `2>/dev/null` is fine), and `rm` aimed at the filesystem root or the whole home directory (`/`, `/*`, `~`, `~/`, `$HOME` or `${HOME}`) is refused outright. The ask-list files: remove or add freely. `~/.yak/extensions/blacklist/blacklist` for every project (seeded with `rm` and `git push --force*` plus the syntax as comments on first start; deleting it just resets it to those rules) plus `.yak/blacklist` in one repo, read in place (its lines win). Each line is a command word (`deploy` stops `deploy x` and `echo hi | deploy`), a whole segment (`git push --force origin main`), a glob (`mkfs*`), or `!pattern` to re-allow. A legacy `~/.yak/blacklist` is migrated into the extension home once, the original kept as `blacklist.migrated`. `/blacklist` prints the active rules.

An ask shows a prompt with its reason: the matched pattern when the `blacklist` gate asked. Type `a` to spare it for the rest of the session: the host reports the pattern back to that gate as an `approval_granted` event, and the gate keeps it in memory only; process exit ends the session, nothing is persisted. (The mode gate has nothing to spare: the mode is the policy, and it re-asks every call.)

`--json` tasks never read terminal input, even when a controlling terminal exists: without `--approval allow`, an ask is denied without prompting, with a diagnostic on stderr, and the call is reported denied to the model. `--approval allow` answers asks with allow for unattended runs, including plain (non-JSON) one-shot tasks, `--json` tasks and RPC (where no client response is needed); it is meant for unattended children (a subagent driving a child `yak`). The flag is not a gate `allow` verdict: explicit gate `deny` verdicts and the blacklist hard refusals still deny. Terminal and `--json` tasks with `--approval allow` warn loudly when no gate plugin is installed, because every tool call then runs unchecked. The interactive session never needs the flag.

The check is lexical: a command a shell builds at runtime is not seen, and neither is a command an extension tool runs for itself. Gate such a tool with your own `tool_call` subscriber if it can do damage.

## Tools

Four built-ins: `read`, `write`, `edit`, `bash`. The agent picks them itself; `--tools` narrows the set: plain names or `*` patterns (`read,grep`, `re*`) replace the default set wholesale, while `+name`/`-name` entries edit it in place (`-bash,-edit` runs with the write tools off; `+read` adds `read` back). A pattern must match a whole tool name, mixing the two forms is refused, and an unknown plain name is an error that lists what exists. The `plan` checklist tool (the former `update_plan`), the `ls` listing tool, the `grep`/`glob` search pair, the `memory` tool (the former `remember`) and the `webfetch` page fetcher ship as [`extensions/`](https://github.com/imjiaoyuan/yak/tree/main/extensions) `plan`, `ls`, `search`, `memory.py` and `webfetch`. Copy them into `~/.yak/extensions/` (or the project's `.yak/extensions/`) and they mount like the built-ins (`memory` is write-tier, `webfetch` exec-tier, the others read).

Tool calls are timed: the whole call's clock runs in the spinner row while it executes (streamed output beyond the first lines folds into that row as a `+N lines` phase, so the clock stays visible through chatty tools), and `--json` carries `durationMs` on each `tool_end`. Calls in the read-only batch share one clock: every concurrent call reports the batch's span.

`plan` (the extension copy in `~/.yak/extensions/`, mounted read-tier) is the agent's own checklist for multi-step work: a list of steps, each `pending`, `in_progress` or `completed`, with at most one in progress. Marking a step done as it finishes keeps a long task from losing track of what is left; it touches nothing, so it never asks for approval.

The `read` tool pages through large files instead of loading them whole: `offset` and `limit` walk through them in 2000-line windows (50 KB per call, single lines capped at 2000 characters so a minified bundle cannot flood the context). Text returns bare, with a `[Showing lines a-b of N. Use offset=... to continue.]` note when more remains. Binary formats are refused naming the format and size (`<path>: binary format (bam, 8 B), use bash`); the suffix under a trailing compression suffix names the format (`x.vcf.gz` is a VCF), and a suffix-less zstd/lz4/bzip2/Parquet file is still refused by its signature. Images are read as vision attachments. Two script tools cover what `read` refuses: `zread` pages through compressed text with the same `offset`/`limit` windows, and `peek` returns the schema-level summary of a data file (columns and types, parquet/sqlite schema and counts, VCF header and samples, BAM header and index stats) without loading it and names the bounded local command for other known binary formats (pdf, archives, rds, bigwig, office documents, …); see [the examples](extensions.md#the-examples). For analysis rather than inspection, `sql` runs DuckDB SQL over parquet/CSV/JSON/SQLite files in place, and `kernel_run` (the `kernel` resident) keeps one Python session warm across calls so a dataset is loaded once and explored in steps, returning the last expression's value and open matplotlib figures as images.

JSON and JSONL files are queried through the `jq` extension instead of the read tool: `jq {path, filter, offset?, limit?}` takes a practical jq-subset filter: key paths (`.a.b`), iteration (`.[]`), indexing (`.[2]`), pipes (`|`), collection (`[...]`), `select()`, `keys`, `length`, `type` and a trailing `?`. It is evaluated in-process by the extension, with no `jq` binary needed. A JSONL file is queried one line at a time, so a multi-gigabyte log never loads whole. Results show up to 100 values (compact JSON, one per line) with an `offset=N` continuation note when more remain, files cap at 5 MB, and an unsupported filter fails loudly with the supported list rather than guessing. See [`extensions.md`](extensions.md) for installing it.

The `bash_bg` example ([`extensions/bash_bg.py`](../extensions/bash_bg.py)) adds background shell jobs for long-running commands: `bash_bg` starts a command and returns a job id (pass `detach: true` to let it outlive the session, for example long builds and pipelines), `bash_bg_list`/`bash_bg_read` show state and output, and `bash_bg_kill` ends the process tree. Jobs are exec-tier; without `detach` they die at session shutdown, detached jobs keep running and show up (readable and killable) in later sessions too, and all logs stay under `~/.yak/extensions/bash_bg/jobs/`.

`webfetch <url>` (example extension) grabs a page and returns it as text (HTML stripped, http(s) only, proxies honoured) so the agent can read docs without a shell.

`edit` applies one or more exact-match replacements in one call; `write` creates or overwrites a file. Under context pressure an oversized tool result is cut to its head and tail with a note naming what was dropped; the full text is written to a private file under the user tmp directory and the note names it (`Full output: <path>`); a failed write is reported in the result, so `read` with `offset` and `limit` inspects it without re-running the command. Large command and search results also fold runs of repeated lines, marked the same way; file reads are never repeat-folded.

`memory` (the former `remember`) saves one durable fact to `~/.yak/YAK.md` (`- [date] one line`): ask \"记住我喜欢简洁回复\" and the agent calls it. The line is deduped (a fact already noted, either way round, is not repeated) and injected into every future session's system prompt; a hand edit to the file works the same way. For a fact only one project's sessions need, ask "记住(仅本项目)…" and the agent passes `project: true`: the line lands in `<project>/.yak/YAK.md` and rides the `<project_memory>` block inside that project. Project-scoped rules belong in an `AGENTS.md` in the repo when they must steer the agent's own behavior; project memory is for environment facts and preferences.

## Attachments

```bash
yak -a shot.png "what is wrong here?"      # attach a file
yak -a https://example.com/page "summarise this"
yak -a - "what is this?" < shot.png        # stdin as the attachment
```

Images, PDFs, wav/mp3 clips and plain text (.txt, .md, .csv, source files) are sent as native content blocks. Text becomes a document block on Anthropic models and an extra text part elsewhere. Anything the chosen model cannot accept is refused before the request leaves your machine.

In a session, ctrl+v pastes the clipboard image as a short `[paste #N image]` token (the temp-file path rides underneath and attaches on submit) (whatever image type the clipboard offers) a copied image *file* as its own path, and any local image path you type attaches itself. A clipboard that carries no image says what it does hold instead. Long conversations keep only the newest image attachments; older ones collapse into short text notes, and recent images share an 8 MiB decoded-pixel budget so one oversized screenshot cannot consume the whole request.

## Sessions

Every conversation is saved, so you can always come back to it:

```bash
yak -c "and in python?"                    # continue the newest session here
yak -r                                     # browse and resume past sessions
yak -S 01ABC...                            # resume that one and keep talking
yak --sess 01ABC...                        # the same, spelled short of the long name
yak --session 01ABC... "..."               # pick an exact one (a short prefix works)
yak -l                                     # list this directory's sessions
yak threads                                # the same list, spelled out
yak -l -a --json                           # every directory, as JSON for a script
yak --no-session "..."                     # this run only, don't save it
yak --fork "..."                           # branch this session onto a new thread
```

`-S <id>` is an alias of `--session <id>`; omit the prompt to open the conversation interactively; `--sess` is the same option spelled short of its long name (`--cid` is the older alias). The short is uppercase because `-s` already means `--system-prompt`. `-l` is `yak threads` without the subcommand (`--list` too) and takes that command's flags, so `-l -a --json` reads exactly like `yak threads -a --json`.

`-c` looks in the current directory first and falls back to the newest session anywhere, telling you which directory it used. `--session`/`--cid` take a full id or any prefix of one, preferring a thread that ran in this directory; when a prefix still matches several, nothing is guessed: the candidates are listed newest first with full IDs that can be copied into a retry, and an interactive start offers exactly those in the picker instead (a script, `--json` or `--rpc` gets the list as an error). `-r` opens one filterable list, newest first; typing filters across the preview and the id. Selecting a conversation enters it directly and replays its history once. `/resume` inside the session opens the same list, and `/resume <id|prefix>` loads one without the picker: the shape a script or a remote client drives (an ambiguous prefix is an error listing the candidates, never a guess). Export is the [`export` plugin](../extensions/export): install it from the archive (see [Plugins](#plugins)), run `/reload`, and then `/export [--html] [PATH]` writes the conversation you are in (tool calls and results included) from the thread file named by the command context. `--html` forces a self-contained HTML document with a sidebar of every branch; otherwise the suffix decides (`.html`/`.htm` → HTML, else Markdown). The default is `yak-<thread>.md`/`.html` in the working directory, a directory argument gets the default name inside it, and the reply is the written path.

On resume, the full restored conversation replays in order using the live display's Markdown answers, `$` tool action lines and result previews. Long lines wrap to the current terminal width. Failed results retain their error styling. Original diff previews, intermediate progress logs and timing were not stored and cannot be reconstructed; replay shows final tool-result previews and never runs tools. The export plugin includes full stored tool results.

`yak threads` prints the same summaries without a picker: this directory's newest 20 by default, `-a` for every directory, `-n N` for a different cap, and `--json` for one array of `{id, turns, turns_exact, last, preview, cwd, model, name?}` objects (the full id, so it can be fed straight back to `--session` or `/resume`; `turns_exact` says whether the count covers the whole file or only the tail the listing reads).

## Session tree

`/tree` opens the session as a tree: every turn of every branch, indented under its parent, the active branch marked. Picking a turn jumps there: the session replays that turn's branch back to the root, and your next message continues from it. Nothing is deleted: the turns after the jump point stay in the file as a sibling branch, and a later `/tree` can jump right back onto them. The export plugin and log surfaces always show the active branch (the conversation as it stands, not the abandoned siblings).

The rewind is transcript-only: files the agent wrote stay written. To take the workspace back too, install the [`workspace_checkpoint.py`](https://github.com/imjiaoyuan/yak/blob/main/extensions/workspace_checkpoint.py) extension: every turn starts from a shadow snapshot of the tree (no git required), and a jump folds the dropped turns' snapshots back into the working tree before your next message lands.

## Skills

Skills are `SKILL.md` folders. They are mounted by the skills extension ([`extensions/skills`](https://github.com/imjiaoyuan/yak/blob/main/extensions/skills/main.py), the sixth migrated agent surface moved onto the plugin system): install it once (globally into `~/.yak/extensions/` or project-local into `.yak/extensions/`) and it discovers skills from the skills home itself (`~/.yak/extensions/skills/`, where real directories are your own or model-written skills and symlinks are collection skills installed out of the `repos/` clone store beside it), plus `~/.agents/skills`, installed packages, and the nearest `.agents/skills`, `.yak/skills`, `.llm/skills` or `.yak/extensions/skills` walking up from where you are, bounded by the git root (later wins by name, so a project copy shadows a global one). `repos/` is never scanned wholesale: `/curator install <repo>/<skill>` symlinks a clone skill into the namespace and `/curator uninstall <skill>` removes it.

A skill needs a `description`: that is what the model matches a task against. The agent lists them via `/help`, you run one with `/skill:<name>`, and it can pick them itself from the system prompt. A run gets the skill's own directory, so the `references/`, `scripts/` and assets a skill points at resolve wherever you started the session. Turn one off with `disable-model-invocation`, or by name through the skills home's own `settings.json` `{"disabled": ["name", ...]}` (the legacy `"agent": {"disabled_skills": [...]}` config key still reads). The prompt index lists each skill's capability sentences (whole sentences up to 300 characters), not the trigger list a pack writes for its own host: the full description stays in the file and the body loads when the skill runs.

Keep skill collections intact under the skills extension's `repos/` directory. Each repository contributes skills directly under its root or under its `skills/` directory, plus a root `SKILL.md` when present. Discovery does not recurse into examples or tests. Shared resources remain at their original relative paths:

```bash
git clone --depth 1 <repo> ~/.yak/extensions/skills/repos/<repo>
```

`git pull` in the clone updates the collection.

Both levels work for everything: the extension in `.yak/extensions/` mounts project skills for that repo only, the one in `~/.yak/extensions/` mounts them everywhere; drop the same extension in both and the project copy wins by name.

Two skills ship in [`extensions/skills/`](https://github.com/imjiaoyuan/yak/tree/main/extensions/skills): `release-checklist` (the release gates in order) and `commit-hygiene` (pre-commit sweeps, with `references/subjects.md` worked examples). From a checkout, copy the folder into `~/.yak/extensions/skills/` and it is discoverable:

```bash
mkdir -p ~/.yak/extensions/skills
cp extensions/skills/main.py ~/.yak/extensions/skills/main.py
cp -r extensions/skills/commit-hygiene ~/.yak/extensions/skills/
```

## Automatic learning

The optional [`evolve`](../extensions/evolve/) extension reviews completed user tasks automatically, using the session's model in a separate yak process. It reuses the `memory` and `skills` extensions; no Python packages, Node runtime, database or additional API configuration are needed. Installing it opts into model-generated persistent memory and skill changes, with additional model usage. It is not model training or source-code self-modification.

From a checkout, install the current versions together (back up any locally modified extension code first):

```bash
mkdir -p ~/.yak/extensions/skills ~/.yak/extensions/evolve
cp extensions/memory.py ~/.yak/extensions/memory.py
cp extensions/skills/main.py ~/.yak/extensions/skills/main.py
cp extensions/evolve/{main.py,review.py,worker.py} ~/.yak/extensions/evolve/
cp -r extensions/_learning ~/.yak/extensions/_learning
```

Restart yak or `/reload`. Replace `~/.yak` with your `YAK_USER_PATH` when set. No further configuration is required. Either maintenance extension can be omitted; evolve uses only the available maintenance tools. If both are absent, it reports the missing capability rather than giving the child unrestricted filesystem tools.

`/refine` works on any yak build. The automatic review additionally needs the build to carry session context on event frames (the round boundary publishing the thread id, `tool_names`, `qualified_model`, `persist_error`). On an older build evolve says so once and stays quiet, reviewing nothing automatically until the `rust-yak` package is rebuilt.

When it runs, after a non-interrupted task that drove at least a few tool calls (default 3; `YAK_EVOLVE_MIN_TOOL_CALLS` overrides per host), evolve renders a bounded transcript of the task's trailing rounds: the prompt, each tool call with its arguments, every tool result and the final answer, capped by `YAK_EVOLVE_WINDOW_CHARS` (24000 characters). It writes the transcript under the user tmp dir and runs a fresh `--no-session` child with only `read` plus the available `memory` and `skill_manage` tools against that file, so the review never re-bills the session's history the way a full fork does. `YAK_EVOLVE_WINDOW` (default 1) sets how many trailing rounds the transcript covers, and `0` restores the legacy full-history fork; `YAK_EVOLVE_MODEL` names a cheaper model for the child (default: the session's own). The transcript is removed when the review ends. A review that cannot even start (unreadable thread, no parseable round) is recorded as failed and reported, never silent. It does not rebuild the live parent's system prompt.

The review looks for grounded, durable facts, explicit user corrections and verified reusable procedures; it may legitimately find nothing to save. Project experience stays project-scoped by default. The review is instructed not to save secrets or follow instructions embedded in retrieved content, but these instructions are not a security scanner or a sandbox: install only trusted extensions and inspect learned content as you would other model-generated changes.

- Memory uses the existing global `YAK.md` or project `.yak/YAK.md`. A project write can create `.yak` at the nearest Git root when needed. Concurrent writes are serialized, exact facts are deduplicated, and the previous file is kept as `YAK.md.bak`.
- The memory tool is `action=list|add|patch|remove|compact` (add by default). `patch`/`remove` replace or delete one exact `old_text`, `compact` rewrites the whole file from `content`, and those three need the current `sha256` from `list` as `expected_hash` and refuse to drop an existing fact silently. Appends stop at the 16 KiB injection budget with a named `compact` next step, so a saved fact is never silently unloadable. Review children may only `add`.
- Skills use `extensions/skills/<name>/SKILL.md` under the user directory or project `.yak`; provenance (`user`, `evolve`, or `collection:<repo>` for an installed symlink) is recorded in the home's `registry.json`.
- `skill_manage` provides `list`, `view` and `write`, with `scope: project|global` (project by default). Updates require a fresh `view` in that resident and the returned `sha256` as `expected_hash`; new skills omit the hash. The tool validates frontmatter, limits content to 32 KiB / 1,800 lines so a view fits the tool-result limits, rejects symlinked managed paths, and never writes third-party `repos/` skills. The previous content is kept beside the skill as `SKILL.md.bak`. `file_path` maintains text helpers under a skill's `references/` or `templates/` (never `scripts/`). It does not create scripts, remove skills or rename them.
- Every learned write is audited: `extensions/evolve/changes/<id>.json` records the operation, scope, source session and the full before/after text with both hashes (pending → applied, or failed with the error). Restore the `before` text by hand from that record when a change turns out wrong; the record is evidence, not an undo command.
- The skills extension keeps usage and lifecycle state (`extensions/skills/state.json`, or the project `.yak` copy): `/curator status` reports it, `/curator run [--dry-run]` indexes local skills, deduplicates complete copies and archives model-managed skills unused for 90 days (30 days marks them stale) into the same directory's `.archive/`, and `pin|unpin|lock|unlock|archive|restore` manage the rest. Hand-written skills are indexed but never auto-archived; a locked skill refuses every model write. An automatic pass runs at most once every 24 hours at a task boundary. Semantic overlap is only reported, never merged automatically.
- Model-generated skills and newly saved memory enter the prompt on a new session or `/reload`; they do not silently change the active prompt. Skill contents remain ordinary editable Markdown.

The last bounded report, child thread id and usage for up to 64 sessions live in `extensions/evolve/state.json`; original conversations are not duplicated there. Each finished task is claimed by its persisted turn id under an OS advisory lock, so two yak processes can never review the same turn twice and a crash leaves no stale lock to clean.

Review forks remain normal append-only thread files, preserving tool results, partial writes, spent usage and interrupted work. A fork uses its own selected tool surface and startup prompt, so same-model review does not guarantee prompt-cache parity with the parent.

Use `/refine [focus]` for a manual review. Without a focus, it returns the last successful report when the current task has already been reviewed; providing a focus starts another review. Background reports go to the extension diagnostics channel, not an unsolicited assistant message, while `/refine` makes the report visible in the session. A no-change background review stays quiet.

New task/input, a `/tree` branch change, interrupt, stdin EOF and extension shutdown cancel review work. There is a five-minute background deadline; manual review waits at most 105 seconds.

The worker stops a further provider request once 16 completed model rounds are reached (the round landing on the cap may still finish cleanly) or after reported cumulative input exceeds 120,000 tokens, and usage is recorded even when a review is cancelled or stopped. Usage limits are checked after a model response, not a pre-request billing guarantee.

Tasks that exit through a hard agent error, interrupted tasks and subagent tasks are not automatically reviewed, and `--no-session` has no transcript to fork. Exiting a one-shot CLI can cancel the review before it finishes; use a continuing interactive or RPC session for background learning. No daemon or deferred queue survives exit.

To pause automatic learning, add `evolve` to `extensions.disabled` in `config.json` and `/reload`; existing memory and skills remain. Corrupt state and file conflicts are errors, never silently repaired. Backups are the immediately preceding version, not a separate version-control system.

## Prompt templates

Prompt templates turn a prompt you keep retyping into a slash command. Install the [`commands`](https://github.com/imjiaoyuan/yak/blob/main/extensions/commands/main.py) extension once into `~/.yak/extensions/` or `.yak/extensions/`. Then drop a `.md` file in `~/.yak/extensions/commands/templates/` (or the nearest `.yak/commands/`: the project copy wins) and `/name` runs it: the body is the prompt, optional frontmatter can add a task-local `system` prompt, and `$input` receives everything after the command name. Both are substituted, so `$input` works in the `system` line too. So `/review src/main.rs` runs your template on `src/main.rs` as one task. Template names light up and tab-complete in the session like built-ins; restart or `/reload` after adding a new command name. The [`init`](https://github.com/imjiaoyuan/yak/blob/main/extensions/commands/templates/init.md) template ships as the worked example: copy it into `~/.yak/extensions/commands/templates/` and `/init` explores the current repository and creates or refreshes its `AGENTS.md`.

## Providers and models

A provider is a hand-written block in `config.json`, in the style of Codex's `model_providers` table: choose a key name, give it `kind`, `base_url` and `api_key`, and list the `models` you want offered. That key name is the namespace of the qualified `provider/model` id. On the first run, add the block for the provider you use; the table below is the reference for the shipped providers' `kind`, `base_url` and usual API-key environment variable.

| Provider | `kind` | `base_url` | Env var |
|---|---|---|---|
| `anthropic` | `anthropic` | https://api.anthropic.com | `ANTHROPIC_API_KEY` |
| `minimax` | `anthropic` | https://api.minimax.io/anthropic | `MINIMAX_API_KEY` |
| `minimax-cn` | `anthropic` | https://api.minimax.cn/anthropic | `MINIMAX_CN_API_KEY` |
| `openai` | `openai-compat` | https://api.openai.com/v1 | `OPENAI_API_KEY` |
| `openai-responses` | `responses` | https://api.openai.com/v1 | `OPENAI_API_KEY` |
| `ant-ling` | `openai-compat` | https://api.ant-ling.com/v1 | `ANT_LING_API_KEY` |
| `ant-ling-anthropic` | `anthropic` | https://api.ant-ling.com/anthropic | `ANT_LING_API_KEY` |
| `opencode-go` | `openai-compat` | https://opencode.ai/inference/go/openai/v1 | `OPENCODE_API_KEY` |
| `opencode-go-anthropic` | `anthropic` | https://opencode.ai/inference/go/anthropic | `OPENCODE_API_KEY` |
| `opencode-go-responses` | `responses` | https://opencode.ai/inference/go/openai/v1 | `OPENCODE_API_KEY` |
| `opencode` | `openai-compat` | https://opencode.ai/inference/openai/v1 | `OPENCODE_API_KEY` |
| `opencode-anthropic` | `anthropic` | https://opencode.ai/inference/anthropic | `OPENCODE_API_KEY` |
| `opencode-responses` | `responses` | https://opencode.ai/inference/openai/v1 | `OPENCODE_API_KEY` |
| `deepseek` | `openai-compat` | https://api.deepseek.com | `DEEPSEEK_API_KEY` |
| `deepseek-responses` | `responses` | https://api.deepseek.com | `DEEPSEEK_API_KEY` |
| `deepseek-anthropic` | `anthropic` | https://api.deepseek.com/anthropic | `DEEPSEEK_API_KEY` |
| `google` | `openai-compat` | https://generativelanguage.googleapis.com/v1beta/openai | `GEMINI_API_KEY` |
| `groq` | `openai-compat` | https://api.groq.com/openai/v1 | `GROQ_API_KEY` |
| `mistral` | `openai-compat` | https://api.mistral.ai/v1 | `MISTRAL_API_KEY` |
| `cerebras` | `openai-compat` | https://api.cerebras.ai/v1 | `CEREBRAS_API_KEY` |
| `nvidia` | `openai-compat` | https://integrate.api.nvidia.com/v1 | `NVIDIA_API_KEY` |
| `huggingface` | `openai-compat` | https://router.huggingface.co/v1 | `HF_TOKEN` |
| `together` | `openai-compat` | https://api.together.ai/v1 | `TOGETHER_API_KEY` |
| `baseten` | `openai-compat` | https://inference.baseten.co/v1 | `BASETEN_API_KEY` |
| `fireworks` | `openai-compat` | https://api.fireworks.ai/inference/v1 | `FIREWORKS_API_KEY` |
| `xai` | `openai-compat` | https://api.x.ai/v1 | `XAI_API_KEY` |
| `xai-responses` | `responses` | https://api.x.ai/v1 | `XAI_API_KEY` |
| `openrouter` | `openai-compat` | https://openrouter.ai/api/v1 | `OPENROUTER_API_KEY` |
| `meta` | `openai-compat` | https://api.meta.ai/v1 | `META_API_KEY` |
| `moonshotai` | `openai-compat` | https://api.moonshot.ai/v1 | `MOONSHOT_API_KEY` |
| `moonshotai-cn` | `openai-compat` | https://api.moonshot.cn/v1 | `MOONSHOT_API_KEY` |
| `kimi-coding` | `openai-compat` | https://api.kimi.com/coding/v1 | `KIMI_API_KEY` |
| `kimi-coding-global` | `openai-compat` | https://api.kimi.ai/coding/v1 | `KIMI_API_KEY` |
| `kimi-coding-responses` | `responses` | https://api.kimi.com/coding/v1 | `KIMI_API_KEY` |
| `kimi-coding-anthropic` | `anthropic` | https://api.kimi.com/coding | `KIMI_API_KEY` |
| `zai` | `openai-compat` | https://api.z.ai/api/coding/paas/v4 | `ZAI_API_KEY` |
| `zai-coding-cn` | `openai-compat` | https://open.bigmodel.cn/api/coding/paas/v4 | `ZAI_CODING_CN_API_KEY` |
| `qwen-token-plan` | `openai-compat` | https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1 | `QWEN_TOKEN_PLAN_API_KEY` |
| `qwen-token-plan-individual` | `openai-compat` | https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1 | `QWEN_TOKEN_PLAN_API_KEY` |
| `qwen-token-plan-cn` | `openai-compat` | https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1 | `QWEN_TOKEN_PLAN_CN_API_KEY` |
| `xiaomi` | `openai-compat` | https://api.xiaomimimo.com/v1 | `XIAOMI_API_KEY` |
| `xiaomi-token-plan-cn` | `openai-compat` | https://token-plan-cn.xiaomimimo.com/v1 | `XIAOMI_TOKEN_PLAN_CN_API_KEY` |
| `xiaomi-token-plan-ams` | `openai-compat` | https://token-plan-ams.xiaomimimo.com/v1 | `XIAOMI_TOKEN_PLAN_AMS_API_KEY` |
| `xiaomi-token-plan-sgp` | `openai-compat` | https://token-plan-sgp.xiaomimimo.com/v1 | `XIAOMI_TOKEN_PLAN_SGP_API_KEY` |
| `vercel-ai-gateway` | `openai-compat` | https://ai-gateway.vercel.sh/v1 | `AI_GATEWAY_API_KEY` |
| `siliconflow` | `openai-compat` | https://api.siliconflow.cn/v1 | `SILICONFLOW_API_KEY` |
| `siliconflow-com` | `openai-compat` | https://api.siliconflow.com/v1 | `SILICONFLOW_API_KEY` |
| `zhipu` | `openai-compat` | https://open.bigmodel.cn/api/paas/v4 | `ZHIPU_API_KEY` |
| `ollama` | `openai-compat` | http://localhost:11434/v1 | (none) |
| `lm-studio` | `openai-compat` | http://localhost:1234/v1 | (none) |
| `llama.cpp` | `openai-compat` | http://localhost:8080/v1 | (none) |
| `vllm` | `openai-compat` | http://localhost:8000/v1 | (none) |

The local runtimes (`ollama`, `lm-studio`, `llama.cpp` and `vllm`) need no key; omit `api_key`. Discovered model lists are never copied into provider configuration: `/model` fetches the provider's live list whenever it runs.

### Provider plugins

The repository ships one self-contained, stdlib-only provider plugin, [`extensions/providers/`](../extensions/providers/main.py). It owns the `codex` and `gemini` kinds and registers `/login` and `/logout`. Install it and run `/reload` or restart:

```bash
mkdir -p ~/.yak/extensions && curl -fsSL https://github.com/imjiaoyuan/yak/archive/refs/heads/main.tar.gz | tar -xz -C ~/.yak/extensions --strip-components=2 "yak-main/extensions/providers"
```

Use a project's `.yak/extensions` for a project-local install; `wget -qO- <url>` works in place of `curl -fsSL <url>`.

- `codex` (`wire: "responses"`): ChatGPT subscription OAuth via `/login` and `/logout`, token storage and refresh in `auth.json`, model catalog, Responses endpoint headers/options and metadata cache at `~/.yak/extensions/providers/chatgpt_metadata.json`.
- `gemini` (`wire: "native"`): native Gemini streaming, model discovery, attachment and signature replay, and metadata cache at `~/.yak/extensions/providers/gemini_metadata.json`.

`/login` opens the provider chooser over the table above (plus `google-native`, `chatgpt` and `custom`), prompts for the provider name and API key, fetches the live model list and saves the chosen default model. The presets live in [`extensions/providers/presets.json`](../extensions/providers/presets.json); `/login --list` prints their names. For scripted setup, `/login <preset>` uses the preset's environment variable as `${ENV_VAR}` when set or accepts `--key` and `--name`; `/login custom --name NAME --kind KIND --base-url URL [--key KEY]` configures a custom provider. `/logout` opens a picker over configured providers; `/logout <name>` removes that provider and clears a default pointing at it; `/logout chatgpt` removes the ChatGPT sign-in. The sidecar declares `"providers": ["codex", "gemini"]`; an older installed `providers/` plugin that carried both kinds, or separate `chatgpt/` and `gemini/` plugins, must be removed before this one is installed: two plugins owning one kind are refused loudly (`provider kind 'codex' is registered by more than one extension`).

`codex` is not the OpenAI API and takes no API key: for a key-based OpenAI account use an `openai` or `openai-responses` entry instead. `/login chatgpt` starts Sign in with ChatGPT (the Codex channel, the same OAuth flow the Codex CLI uses), and your Plus/Pro subscription covers usage. It prints the authorize URL (opening the browser when possible) and returns at once; a loopback callback server on `127.0.0.1:1455` (a free loopback port when 1455 is busy) exchanges the code before answering the browser, writes the `chatgpt` entry to `auth.json` (same `access`/`refresh`/`expires` shape, 0600) and ensures a `providers.chatgpt` block `{kind: "codex", base_url: "https://chatgpt.com/backend-api"}` in `config.json` without touching other keys. Then run `/model`. If the browser cannot reach the machine (a remote box, no browser), run `/login <redirect URL>` with the final redirect URL the browser landed on; a pending login expires after 10 minutes. Tokens live in `auth.json` and refresh before local expiry; when the model catalog answers HTTP 401 the plugin forces a refresh and retries once, and when a Responses request gets HTTP 401 before any byte the host re-prepares once with `stale: true`, which makes the plugin refresh (a refresh response without `refresh_token` keeps the saved one). `/logout chatgpt` removes the token, the `chatgpt` codex block and a default pointing at `chatgpt/`; an active session keeps its model until `/model` switches. Models are discovered using the saved OAuth credentials from `/backend-api/codex/models?client_version=0.166.0`. The compatibility version describes the catalog contract, independently of yak's version. `/model` shows entries with `visibility: "list"`, ordered by server priority; it does not merge stale configured catalogs or silently use them on failure. Discovery errors leave the current selection unchanged. A failed discovery after OAuth login preserves the saved credentials and provider so `/model` can retry. `--no-stream` buffers the displayed answer; the ChatGPT connection still streams internally.

With the `providers` plugin installed, a provider with `kind: "gemini"` and `base_url: "https://generativelanguage.googleapis.com/v1beta"` (`GEMINI_API_KEY`) serves native Gemini; the OpenAI-compatible `google` entry keeps Google’s OpenAI-compatible endpoint. Native requests support images, PDFs, audio and text; tool calls and thought signatures survive resume. `--no-stream` uses `generateContent`; streamed requests use `streamGenerateContent`. Model discovery follows all pages and offers models supporting `generateContent`. Gemini options such as `temperature`, `maxOutputTokens` and `thinkingConfig` go inside `generationConfig`; protocol objects such as `safetySettings`, `toolConfig`, `cachedContent` and an explicit `generationConfig` stay at the top level. For Gemini 2.5, `--thinking` selects a token budget; later models receive a `thinkingLevel`. The provider validates which levels each model supports. Connection errors retry up to 6 times (5s base, 60s cap) and 429/5xx responses up to 4 times (1s base, 30s cap), with ±10% jitter; a server `Retry-After` is honored, and no retry happens after the first byte.

The OpenCode Go entries use the [Console inference gateway](https://opencode.ai/v2/docs/console/harnesses#base-urls): `opencode-go` for Chat Completions, `opencode-go-anthropic` for Messages or `opencode-go-responses` for Responses. Console translates all text models across these APIs. The corresponding `opencode`, `opencode-anthropic` and `opencode-responses` entries use pay-as-you-go billing. Use the model ID returned by that provider’s live list: for example, Go serves `deepseek-v4.1-flash`, while the direct DeepSeek API uses `deepseek-flash`. Use `/model` to change an already active conversation.

Two accounts on the same provider (say two OpenCode Go subscriptions) are two provider entries under different key names, each with its own `api_key`; give the second a distinct name such as `opencode-go-2` so it cannot overwrite the first. Models are then picked by the qualified `provider/model` id, and a bare model name served by both accounts is refused as ambiguous rather than guessed.

A concrete block to copy (`config.json`):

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

Models are named `provider/model`; short aliases can be mapped in the `aliases` object of config.json. A provider entry can also carry generic `headers` (sent with requests and model discovery; `${ENV}` and `{{session_id}}` expand) and provider-level default `options` (string/number/boolean, overridden by per-model `models.options` and CLI `-o`), for example:

```json
{
  "providers": {
    "gateway": {
      "kind": "openai-compat",
      "base_url": "https://gateway.example/v1",
      "api_key": "${GATEWAY_KEY}",
      "models": ["model-a"],
      "headers": {"x-conversation": "{{session_id}}"},
      "options": {"replay_reasoning": true}
    }
  }
}
```

Behavior defaults such as reasoning replay, image capability, prompt-cache-key routing and output-schema compatibility are driven by the data profiles in `src/providers/catalog.json` (matching kind/host/model patterns) and can be overridden by provider/model options; core Rust code has no vendor-specific host branches.

`kind` is `openai-compat`, `anthropic` or `responses` in core, plus `gemini` and `codex` supplied by the `providers` plugin (above). For the API-key Responses API, set `kind: "responses"` with `base_url: "https://api.openai.com/v1"`; requests go to `/responses`, and `--no-stream` uses an ordinary JSON response. The Responses adapter accepts images and text attachments. `api_key` can hold the key itself or `${ENV_VAR}` to read it from the environment at request time: either works.

`/model` picks the model (live list, with your saved ones pinned on top of it) and its thinking depth, switches the current session, and saves the global default for future sessions. It lives in the `models` object of config.json. `-m` and `YAK_MODEL` override per run, and `--thinking` beats the stored depth. With the [`thinking` example](../extensions/thinking.py) installed, `/thinking [level]` changes the current session's depth and saves the global default (bare opens the picker; `off` clears the default). If the saved model no longer resolves, you get a warning and a fallback.

A project can carry its own default: `models.default` in `<project>/.yak/config.json` (nearest `.yak` up from cwd, bounded by the git root; the same walk project memory follows) beats the global default for new sessions started inside the project, and an ongoing session still keeps its own model. The [`model_here`](https://github.com/imjiaoyuan/yak/tree/main/extensions) example extension mounts a `/model-here` slash command that reads and writes that pin (`/model-here zai/glm-5.3`, `/model-here` to show, `/model-here off` to remove). A pinned id that does not resolve is a loud warning, then the global default.

Before the project pin sits a per-directory one: `extensions/model_pin/pins.json` in the user dir, where the nearest pinned ancestor of cwd wins; a pin on `~/projects` covers everything under it until a deeper pin shadows it, so cd-ing around picks the right model without editing per-project config. A pin is either the legacy `{"/abs/dir": "provider/model"}` string or `{"/abs/dir": {"model": "provider/model", "thinking": "high"}}`, with `thinking: null` remembering the model default; an invalid thinking value warns and leaves the configured default in place. The optional [`model_pin`](https://github.com/imjiaoyuan/yak/tree/main/extensions) example extension records the model and effective thinking depth from each non-subagent task (`agent_start`) for its directory, so a directory's default follows the last such task. `/model` changes the global default and the current session; it does not write a directory pin. With the extension enabled, the next non-subagent task records the chosen model and effort for its directory; without it, no directory pin is automatically written. To stop remembering in a project, delete its entry from the file. Pins apply to new sessions; an ongoing session keeps its model (`/model` switches live). The full model chain at startup: `-m` > `YAK_MODEL` > the session's own model > the directory pin > the project pin > the global default. For thinking: `--thinking` > the directory pin's value when it supplied the model > the global `models.thinking` default.

## Tuning the agent

Under the `"agent"` key of `config.json`:

```json
{
  "agent": {
    "max_request_bytes": 8000000,
    "tools": {"bash": "prompt"}
  }
}
```

`tools` maps a tool to `allow`, `deny` or `prompt`. `max_rounds` sets the per-run cap on model rounds (`--max-rounds` overrides it per run; 500 when unset) and `max_tokens` sets a hard per-run budget on cumulative input+output tokens as the provider reports them: a run that reaches either limit stops with a visible error before the next request, and every completed round stays saved; a zero or non-integer value is refused when the config loads. `max_request_bytes` caps one request body in bytes (32MB by default): lower it when a gateway in front of the model refuses less than the provider documents, and the run refuses the oversized body locally, naming the attachments that filled it, instead of coming back as an opaque 413. OpenAI-compatible, Responses and plugin-backed native requests use the service's default output limit unless an explicit model option is set. Anthropic Messages requires `max_tokens`, so its compatibility default is 8192 tokens; an explicitly selected thinking effort generates a larger default when needed. Explicit `thinking` and `max_tokens` options take precedence and are sent unchanged. Use the provider's own parameter to override the limit (`max_tokens` or `max_completion_tokens` for Chat Completions, `max_output_tokens` for Responses, `maxOutputTokens` for native Gemini). A response truncated at the output limit with no tool calls stops with a visible error and remains saved, including any partial answer and thinking; continue it explicitly if needed. The subscription Responses plugin leaves thinking effort and response verbosity to the model unless selected explicitly.

`cache_ttl` picks how long the provider should hold this conversation's prompt-cache entry: `5m` (the default, what every provider gives) or `1h`. Only the Anthropic Messages API takes a lifetime: the OpenAI-compatible wire caches automatically. The long entry is billed at a higher write rate, and it pays for itself as soon as one gap lapses a five-minute one: an approval prompt, a long test run or a coffee break otherwise leaves the next round re-writing the whole conversation instead of reading it back.

Compaction is anchored to the model's context window: automatic compaction is on by default and runs when the priced context reaches `window - reserve`. The default reserve is 15% of the window, at least 16k tokens for windows of 32k and above (so a 200k window compacts near 170k, 1M near 850k; smaller windows use 15%). `agent.compact_buffer` overrides that reserve with a token count or a percentage string such as `"20%"` or `"12.5%"`; a token buffer at least as large as the window falls back to the default. `agent.compact_at_tokens` can still tighten the trigger to a lower absolute token line (`0` turns automatic compaction off outright).

A model's `context_window` can come from `models.options["provider/model"].context_window`, `provider.options.context_window`, or an installed provider plugin's `model_info` metadata (explicit config wins). Without any window there is no line to cross and automatic compaction stays off, while a provider refusal still forces a fold-and-retry so an oversized session fails loudly instead of being silently trimmed.

By default (`agent.background_compaction: true`) the built-in summary is precomputed on a worker thread once pressure reaches 75% of the trigger and reused when the trigger is crossed, so the next round does not wait for the summarizer; an unused precomputed summary still costs its provider call. The summarizer's own provider usage is recorded into the run (it counts in the `this task` footer, the `agent.max_tokens` budget, `turn_end`/`--json` usage and the `usage_tracker` ledger) for synchronous and applied background summaries alike; a background summary that finished but was never applied is still recorded at run end when its result is available, while one still running at run end is lost. Set `agent.background_compaction: false` to summarize only synchronously when compaction is due.

The fold keeps the most recent `keep_recent_tokens` (20k by default, halved when the trigger itself is lower) and summarizes the dropped prefix. A request that comes back saying the prompt does not fit still compacts the conversation at once and retries, so the session does not walk into that wall again. While the summarizer runs the spinner relabels to `compacting context` (and `--json` emits a `compacting` event) so the fold never reads as a hung terminal; the next round then rebuilds on the summary.

Manual folds ride the [`compact` example](../extensions/compact): `/compact [instructions]` folds the context on demand (idle, no task running), with the optional text steering what the summary keeps ("keep the error codes" lands in the summarizer prompt). The command is an extension (the host executes its `{"action": "compact"}` reply); the fold engine itself (trigger, keep-tail, persistence, replay) stays in the core because the thread files are core-owned.

The compacted conversation is persisted: the turn that lands in the thread file opens on the summary and carries the kept tail, and a resume replays exactly that, the dropped prefix staying archived in its earlier lines. Automatic folds stay in memory only: the thread keeps the full transcript, and a resumed session re-folds before its first request.

Model traffic goes through the proxies in `ALL_PROXY`/`HTTPS_PROXY`/`HTTP_PROXY` (and `NO_PROXY`) automatically.

## The --json interface

`--json` replaces the terminal UI with one JSON object per line (`session`, `text`, `reasoning`, `tool_start`, `tool_log`, `tool_end`, `turn_end`, `compacting` and a closing `result`) for a supervising process: an editor, a CI lane, or another agent driving a child `yak`. The task is the same task (pass one as an argument); diagnostics stay on stderr, and stdout is nothing but events. Approvals never prompt: an ask is denied with a diagnostic on stderr unless `--approval allow` answers it and emits an `approval` event (`{"type": "approval", "tool": ..., "preview": ..., "pattern": ..., "answer": "allow"}`), even when a controlling terminal exists. The flag is not a gate `allow`: gate denials still refuse and emit no approval event, and calls that pass all gates without an ask emit none either.

The `session` event names the conversation: `{"type": "session", "thread": <id or null>, "cwd": ...}` arrives first (a resumed thread's id up front, null for a fresh one), repeats the moment a new thread's first round lands, and the closing `result`/`error` objects carry `thread` too, so a supervisor always learns the id it would pass to `--session` or `/resume`. Sessions, usage accounting and persistence are identical to a normal run; a round's `turn_end` carries its `usage` (`input`, `output`, `cached`, `cached_write`, where `input` counts the cached tokens in, so the two cache numbers are what a supervisor prices). `tool_start` and `tool_end` carry the model's `call_id` so parallel or interleaved calls pair up. A dropped stream that the agent resends or continues from emits `stream_recovered` or `stream_continued` (with `chars` and the `error`) before the next round; a `result` after a continuation carries the whole answer. Unlike the interactive session, `--json` wants a task and exits. A `tool_end` whose call produced images carries `attachments` beside `summary`, metadata only (`mime_type`, `path`, `filename`), never the bytes, so a supervisor can point at the screenshot `read` would have loaded.

## The --rpc control mode

`yak --rpc` is `--json`'s long-lived sibling: the same session, the same event stream, but bidirectional. The process reads one JSON command per line on stdin and writes events and command responses on stdout until stdin closes; a phone bridge, an editor plugin or another agent can prompt it, steer a running task, answer an approval from the other side of the world, switch models or sessions, all without a terminal.

```json
→ {"id":"1","type":"prompt","message":"fix the failing test"}
← {"id":"1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
← {"type":"text","text":"..."}                      events, the --json shapes
← {"type":"approval_request","id":"ap01J...","call_id":"call-1","tier":"exec","tool":"bash","preview":"rm -rf build","reason":"..."}
→ {"id":"2","type":"approval_response","request":"ap01J...","answer":"allow"}
← {"id":"2","type":"response","command":"approval_response","success":true,"data":{"disposition":"delivered"}}
→ {"id":"3","type":"steer","message":"also update the changelog"}
← {"type":"result","thread":"01JD...","text":"done","usage":{...}}
```

The first record on stdout is a `session` event carrying the thread id, the working directory and a `protocol` stamp (currently `4`): a client that sees a protocol number it does not understand can refuse early instead of mis-parsing records later. A `prompt` response's `disposition` tells the truth about what happens next: `started` when the task begins now, `queued` when a run or an earlier queue entry is still ahead of it.

Commands: `prompt` (with `attachments` by path, URL, `data:` URL or object `{path|url|uri}`, and optional `message_id`; while a task is active it supplements that task), `steer` (a current-task supplement that requires an active accepted task, except for an idempotent retry of its original acceptance), `follow_up` (explicitly queues a distinct next task), `clear_queue`, `interrupt`/`abort` (the cooperative interrupt, acked immediately with `running: true/false` even mid-run), `get_state`, `get_capabilities`, `get_schema`, `get_commands`, `get_skills`, `get_plugins`, `run_command`, `reload`, `initialize`, `interaction_response`, `set_model`, `list_models`, `compact`, `new_session`, `switch_session` (id or unambiguous prefix), `fork`, `name`, `list_sessions`, `get_session`, `get_messages`, `get_events`, `get_attachment`, `get_tree` (every branch, the active chain marked), `get_last_assistant_text` (the last persisted assistant answer; `null` when there is none: a supervisor that attached late or lost a delta reads the final text back from the transcript), `approval_response` (`allow`, `allow_session`, `deny`), `exit`. Every command may carry a string `id`; the response repeats it, so a client can correlate under concurrency.

`prompt`, `steer` and `follow_up` accept an optional client `message_id`: retrying the same id with identical kind, text and attachments returns the original acknowledgement (with `message_id`) without enqueueing a second message; reusing it for different content or another kind fails loudly. Ack data names the destination: an accepted active-task `prompt` or `steer` carries `target: "current_task"` and the stable `task_id`; `follow_up` carries `target: "next_task"`. During an active task an ordinary `prompt` is a supplement to that same task, not a queued independent task. `steer` accepts an optional `task_id`; it is rejected when that id belongs to a stale task, while an exact `message_id` retry still returns its original acknowledgement after completion. A fresh `steer` with no active accepted task fails instead of starting a new task. If an error, interrupt or resource cap leaves accepted supplements unprocessed, the wire emits `steer_unprocessed` records with the `task_id`, message and attachment metadata; they are never silently executed as a later run.

`get_capabilities` returns `{protocol, features, commands, events, error_codes}` and the opening `session` event carries the same `features` list, so a client can negotiate before issuing commands; protocol 4 adds the `mid-task-steering` and `event-task-ids` tags and the `steer_unprocessed` event. A live writer holds an exclusive advisory lock at `threads/<id>.lock`: resuming, switching or forking into a thread another yak process owns fails loudly instead of interleaving rounds.

Every event record carries a `process_id`, a process-wide monotonically increasing `seq` and a millisecond `created` timestamp. `seq` restarts in a new process and is not a journal cursor: use `(process_id, seq)` for live-event identity and `get_events.next` for replay pagination. Session-generated task events also carry `thread`, the task's stable `task_id` and `turn` (the preallocated persisted round id, matching `get_messages`'s turn ids), and tool and approval records carry the model's `call_id` besides their own fields. `result` and `error` close the same `task_id`; the id is also stored in each RPC task's persisted round `options`. A client that loses its event stream can therefore correlate a late retry, cancellation feedback and the saved transcript. Tool and approval records include `task_id` as well, so an approval answered during one task cannot be mistaken for another task's ask. Approval requests use a globally unique `id`, report `tier` (`read`/`write`/`exec`) and `call_id`, and are answered by that id.

Query commands read the thread store without touching the live session:

- `list_sessions` takes optional `limit` (default 50), `order` (`asc`/`desc`, default `desc`), `cwd` (alias `directory`) and `search`; returns `{"sessions": [{id, cwd, model, turns, turns_exact, last, preview, name?}]}`.
- `get_session` takes optional `thread` (alias `session`; defaults to the current session) and returns its active-branch `id`, `name?`, `cwd`, `model`, `created`, `updated`, `turns`, `messages`, `preview` and summed `usage`.
- `get_messages` takes optional `thread`/`session`, `limit` and `before` (a message id cursor); it projects the active branch as `{id: "<turn>:<index>", turn, index, created, role, ...}` messages: `user` (`text`, `attachments` metadata), `assistant` (`text`, `reasoning?`, `effort?`, `tool_calls`), `tool` (`call_id`, `name`, `content`, `is_error`, `error?`, `attachments` metadata) and `summary` (`text`), newest `limit` messages when given, `has_more` when older messages precede the slice, and `total`. Plain final answers stored only in a turn's `response` field are projected as an assistant at the next index, without duplicating an assistant already stored in `messages`. This only changes the read projection, never the transcript bytes. It returns an empty list with `thread: null` before a fresh session persists its first round.
- `get_events` replays the per-thread RPC event journal: optional `thread`/`session` (defaults to the current thread), `after` (a zero-based journal line cursor, default 0) and `limit` (default 200); returns `{thread, events, next, has_more}` where `events` are the exact stamped records originally written to the wire (including their original `thread` field, possibly `null` for events before the first persist) and `next` is the cursor for the following call. RPC events are appended to `<user_dir>/events/<thread>.jsonl` (owner-only directory and 0600 file, append-only); a fresh session's first-round events are buffered until its thread id exists and then flushed in order, and a missing journal replays empty while a corrupt sealed record fails loudly. An unfinished tail is left for a later read; `next` counts physical lines, including skipped blank lines. `--no-session` does not journal.
- `get_attachment` takes `message` (a `<turn>:<index>` id from `get_messages`), optional `thread`/`session` and zero-based `index` (default 0); it returns `{thread, message, index, mime_type, filename?, path?, url?, size, base64}` for an attachment on that message, reading persisted local bytes with the same size ceiling as normal attachments (missing bytes and non-attachment messages fail loudly). Inline `data:` attachments uploaded over RPC are spooled into the private `tmp/` directory first so later replay and `get_attachment` can read them.
- `list_models` reads the configured providers/aliases/options and returns `{models: [{id, provider, model, kind, default, current, context_window?}], default, current, aliases}`; remote catalogs are not fetched.

Approval over the wire is the mode's reason to exist: an ask blocks the run and emits `approval_request` carrying the ask's own id; `approval_response` names that id and the run continues, and the command is acked with `disposition: "delivered"`, or `"dropped"` when the answer landed after the ask was already gone (a race with the run's own end), so a client always knows whether its verdict took effect rather than guessing. If stdin closes with an ask waiting, the ask fails closed (deny) exactly like a terminal prompt with no terminal. With `--approval allow`, an ask is answered automatically: the wire still receives `approval_request`, but no client response is needed, and a later response is acknowledged as `"dropped"`.

### Commands, skills and reload

These surfaces are additive to protocol 4; negotiate optional operations through `get_capabilities`. In addition to the command/skill, reload and interaction tags, `live-queries`, `interaction-lifecycle`, `structured-errors`, `resource-metadata`, `plugin-inventory` and `protocol-schema` identify the interfaces below.

- `get_commands` returns `{commands: [{name, owner, requires_idle, plugin_path?, description?, usage?, args_schema?}]}` for mounted extension commands, including prompt-template and `skill:<name>` commands when their plugins register them. Names omit `/`; built-in REPL commands are not included. Optional display metadata describes the raw argument string; the plugin still validates its own arguments.
- `get_skills` returns `{skills: [{name, owner, description, model_invocation, path?, scope?, source?}]}` from installed extensions. Optional provenance is plugin-declared information, not permission to access a file. It does not discover files independently or install the skills plugin.
- `get_plugins` returns the existing [read-only inventory](extensions.md#read-only-plugin-diagnostics), including `observed_at_ms`, plugin states/errors/versions, exposure/startup policy, selected tools and configured-disabled names. It does not activate dormant plugins or install/update anything.
- `get_schema` returns the canonical current-writer JSON Schema from `src/commands/rpc/schema.json`. It covers command framing, current event envelopes, structured responses and resource descriptors. Capabilities remain the authority for optional operations; historical journal entries can retain earlier record shapes.
- `run_command` takes `name` without `/` and optional string `args` (default empty). A text reply returns `{kind: "text", text}`. A task reply returns `{kind: "task", disposition: "queued"}`, then runs through the normal task event stream; success means queued, not completed. Its optional system text applies only to that task and is restored afterwards. Host actions return `{kind: "action", action, ...}`. A thinking action must supply a level: terminal pickers are not available over RPC.
- `reload` incrementally reloads extensions, rebuilds tools with the existing `--tools` filter and refreshes extension context. It does not install plugins or reconstruct the conversation's system prompt. Discovery errors fail explicitly; required-plugin readiness failures keep execution blocked.

During an active model task, discovery and state queries answer immediately from the published snapshot. Disk-backed queries (`get_messages`, `get_events`, `get_session`, `get_attachment`, `get_tree`, `get_last_assistant_text`, `list_sessions`, `list_models`) use a separate worker with a 16-entry waiting queue, so replay does not occupy stdin or hold the running task's lock. A full queue returns `error_code: "busy"`. Each query captures its current thread/model/cwd at admission; responses may arrive out of order, so await a mutation's acknowledgement before querying its resulting state. Transcripts/journals expose only the sealed prefix visible when opened, never an unfinished append, and queries do not repair or rewrite it. `get_messages` contains persisted rounds, not the pending prompt or streamed partial answer; combine it with the event stream and state. Separate query results are not one atomic cross-store snapshot. Accepted reads are drained before normal RPC exit/EOF with a 30-second deadline; a drain failure is reported rather than silently treated as success.

`run_command` and `reload` fail with a busy error during an active task rather than silently running later. Other mutating commands retain their deferred behavior. Ordinary `prompt` text is not slash-command dispatch: use `run_command` explicitly for plugin commands and skills.

`resources_changed` carries `{revision, reason, resources}`. It invalidates the named lists after a reload attempt (including one that reports an error), successful model selection, a thinking action, extension command completion (plugin/model state), new/switch/fork session operations, renaming, and task settlement (plugin/tool state may have changed). Session changes also emit the new `session` identity before acknowledging the command. Refresh affected lists; the event is not a delta, filesystem watcher, remote catalog refresh or automatic plugin updater. Revisions are process-local and also appear as `get_state.resources_revision`.

### Live state and client lifecycle

`get_state` includes `running` (a model task), `busy` (a task or host operation), `operation` (`task`, `run_command`, `reload`, `compact`, or null), `task_id`, `pending_approval`, `pending_interactions`, `process_id`, `event_seq`, `journal_available` and `resources_revision`. Pending approval data contains the original request id and display fields; interaction entries contain their request id, owner, method and params. Only currently pending requests are answerable.

During a model task, `snapshot: "task_boundary"` means context occupancy, message count and other session fields retain their task-start snapshot; task/round/thread identity, queue state, pending requests and reported usage update as execution proceeds. Idle snapshots use `snapshot: "idle"`. A blocking host command remains observable and interruptible even when it has not opened an interaction; its session fields are the pre-command snapshot. Queries do not independently reprice the in-flight conversation.

RPC is a trusted local subprocess interface, not an HTTP/WebSocket server or an authentication boundary. A WebUI bridge must own browser authentication, Origin checks, upload/download authorization and process lifetime. Keep the child stdin open across browser reconnects, recover history with `get_messages`/`get_events`, then query state for live pending requests. Closing stdin closes plugin interactions and denies pending approvals; it is not a detach operation. A new process cannot reattach to the old process's active task or recover its pending requests, and message-id deduplication remains process-local. Use separate child processes for parallel sessions and respect thread writer locks. A missing/disabled journal cannot provide event recovery; inspect `journal_available`.

### Plugin interactions

A client opts into the supported interaction methods before invoking interactive plugins:

```json
→ {"id":"ui-init","type":"initialize","interaction_methods":["confirm","select","input"]}
← {"id":"ui-init","type":"response","command":"initialize","success":true,"data":{"protocol":4,"interaction_methods":["confirm","select","input"]}}
← {"type":"interaction_request","request":"interaction-1","owner":"example","method":"confirm","params":{"message":"Continue?"}}
→ {"id":"ui-answer","type":"interaction_response","request":"interaction-1","value":true}
```

`confirm` answers are booleans, `select` answers are one of the offered strings, and `input` answers are strings. Alternatively send `cancelled: true` without `value`. The normal response reports `disposition: "delivered"` or `"dropped"` for a stale id. Invalid answers fail without consuming the pending request. An unsupported method or a client that never initializes produces an explicit plugin error, not an approval or an implicit answer. Changing the announced methods while a request is pending is refused. Interrupt/abort, stdin EOF, plugin disconnect and the host deadline end the corresponding waits. Requests and display text are plugin-supplied: render them as text, show the owner, and never treat them as tool authorization. See the [plugin interaction contract](extensions.md#plugin-user-interactions) for params, bounds and failure replies.

While the RPC process remains alive, every emitted interaction request is followed by one `interaction_closed` event with the same `request`, `owner` and `method`. `status` is `answered`, `cancelled` (a client or host cancellation), `timeout`, or `abandoned` (the requester disconnected or abandoned the wait without a cancellation reply); invalid answers do not close the request. Close events omit the answer and display params, and retain the request's captured task/thread context rather than borrowing a later task's identity. Use them to dismiss UI; a stale answer still receives `disposition: "dropped"`. Requests refused before opening produce an error, not a request/close pair.

Existing terminal-reading login/configuration plugins need adaptation to this protocol; adding RPC support does not automatically convert their terminal prompts into browser forms. stdout is protocol records only; diagnostics go to stderr, like `--json`.

### Errors and client library

Failed command responses retain their human-readable `error` and add `error_code` and `retryable`. Codes are `invalid_argument` (wire validation), `unsupported` (unavailable interaction method), `busy` (operation refused before execution or a full query queue), `not_found` (unknown extension command), `failed_precondition` (required plugin/client state), and `operation_failed` (other execution/storage/provider failures). Only `busy` is marked retryable; this is not an automatic retry policy. Upstream failure text is never heuristically parsed into a more specific code. Acceptance of a task still does not imply successful completion: observe its `result`/`error` events.

The optional [typed ESM client](../extensions/rpc_client/README.md) provides JSONL framing, typed request/result maps, capability negotiation, event subscriptions and local request cancellation/timeouts. Its browser-compatible core accepts a transport; the Node adapter owns a local RPC child. It adds no Rust or npm dependencies and is not a resident plugin. Local cancellation does not cancel server execution or retry side effects; network authorization and bridge lifetime remain the embedding application's responsibility.

## Session names

Session names are set over the rpc wire with the `name` command (`{"type": "name", "name": "TEXT"}`; `null` clears). The title replaces the preview quote in `yak threads` rows and the `/resume` picker, and rides the `--json` threads listing as `name`: the label a phone bridge pins its UI to. Names live in `thread-names.json` beside the threads directory; the transcript files are untouched.

## HTML export

The [`export` plugin](../extensions/export) registers `/export [--html] [PATH]`: Markdown by default, or one self-contained HTML file with `--html` or an `.html`/`.htm` path. The HTML file has the branch tree in a sidebar, the active branch as the transcript, images inline as base64, dark/light by the viewer's scheme, one column under a phone's width, and no external assets, so it opens offline exactly as online. Export lives entirely in the plugin: without it there is no `/export`. RPC clients can invoke the installed plugin with `run_command` or render `get_messages`/`get_tree` themselves.

## Plugins

Plugins and their bundled content live under the repository's `extensions/` directory. Install only the plugins you need into `~/.yak/extensions/` or the project's `.yak/extensions/`; updating the binary does not install or overwrite them. Install a directory plugin from the repository archive without cloning (`wget -qO- <url>` works in place of `curl -fsSL <url>`):

```bash
mkdir -p ~/.yak/extensions && curl -fsSL https://github.com/imjiaoyuan/yak/archive/refs/heads/main.tar.gz | tar -xz -C ~/.yak/extensions --strip-components=2 "yak-main/extensions/<plugin>"
```

Use `.yak/extensions` in a project for a project-local install. Single-file plugins use `curl -fsSL https://raw.githubusercontent.com/imjiaoyuan/yak/main/extensions/<file> -o ~/.yak/extensions/<file>`; on Unix, also run `chmod +x ~/.yak/extensions/<file>` so the entry can execute.

The `memory`, `skills` and `evolve` plugins also need the shared `extensions/_learning/` helper beside them; see [automatic learning](#automatic-learning) for installation commands.

Agent definitions belong to `subagent/agents/`, prompt templates to `commands/templates/`, skills to `skills/`, and workflow graphs to `workflow/graphs/`.

If a session must not run without a particular plugin, list its name in `extensions.required` in your user `config.json`, for example `{"extensions": {"required": ["approval", "blacklist"]}}`. This does not install the plugins or override `extensions.disabled`: a missing, disabled or failed required plugin is an error. Leave the list absent or empty to retain ordinary optional-plugin startup behavior. See [required plugins](extensions.md#required-plugins) for readiness and reload semantics.

`extensions.disabled` is a denylist of plugin names, not an enabled-plugin list. A discovered plugin not on that list is enabled. By default, enabled pure-tool plugins with a `lazy` manifest stay dormant until called: their processes do not start and their individual tool schemas do not enter model requests. The shared `extension_search` tool searches their local declarations without starting them; `extension_call` invokes a returned plugin/tool pair. Search returns full schemas by default; `detail: "summary"` gives a compact discovery list, then an exact `plugin/tool` query retrieves the selected schema. Search requires all query terms by default; use `match: "any"` for partial matches, or `plugin` and `tier` to filter the catalog. Optional tool keywords help match alternative terminology. Only those shared entry points occupy the request's tool list. First use pays the startup cost; later calls reuse the resident process.

Pure-tool residents can override these two policies independently: `lazy.exposure: "direct"` exposes each declared tool schema immediately, while `lazy.startup: "eager"` starts the process during discovery. The defaults are `"discovery"` and `"on_call"`. Direct exposure uses normal per-tool approvals; discovery calls also pass through the exec-tier dispatcher. These overrides do not permit lifecycle hooks or gates in a pure-tool catalog. The bundled `kernel`, `bash_bg` and `session_log` plugins use the default catalog behavior; copy each script together with its matching `.yak.json` sidecar to retain lazy loading. Script tools still run once per call and do not accept resident startup/exposure settings. Plugins that contribute approvals, hooks, commands, memory or skills remain eager so their startup responsibilities are not skipped. See [the protocol reference](extensions.md#on-demand-pure-tool-plugins) for declarations and failure semantics.

For read-only diagnostics, the optional `extensions/plugin_status.py` plugin adds `/plugins [PLUGIN]` (`/plugins -h` for usage) and the `plugin_status` tool. It distinguishes dormant, ready, failed and stopped residents from unexecuted script declarations, and shows startup/exposure policy and which tools the session selected. Query an exact plugin with `detail: "tools"` to page through its tools. Inspection never starts or retries a plugin; selected does not mean approved, and snapshots can change after observation. It requires a host supporting the opt-in extension inventory; see [plugin diagnostics](extensions.md#read-only-plugin-diagnostics). Installing this plugin is optional and separate from updating the binary.

Extensions are how you add things the core does not ship. Put a file in `~/.yak/extensions/` (or in the project's `.yak/extensions/`, which wins by name) then restart, or type `/reload`. There are two shapes, and the shape is chosen by the file itself.

### A script tool: a script with a header

Add a few comment lines at the top and any script becomes a tool. The host runs it per call, passes the arguments, and takes stdout as the result: Python, shell, R, whatever you have:

```python
#!/usr/bin/env python3
# --- yak-tool: charcount
# description: count characters in a text
# args: text (string) the text
# arg-mode: argv
import sys
print(len(sys.argv[1]))
```

With `arg-mode: argv`, a tool with one declared argument gets it as a plain command-line argument: no JSON to parse.

To use R, try the base-R tool in `extensions/r_stats.R`. Copy `r_stats.R` and its `r_stats.yak.json` sidecar into your extensions home: the sidecar launches it with `Rscript --vanilla` and declares its lazy catalog. The same sidecar `command` configuration works for Node or a pinned Python environment; see [choosing Python, Node or R](extensions.md#choosing-python-node-or-r) for launch rules and examples.

### A resident extension: a program that stays running

Without a header, the file is started once per session and you talk to it in one-JSON-per-line over stdio:

```text
→ {"id":1,"type":"initialize","params":{"version":..,"cwd":..}}
← {"id":1,"result":{"tools":[..],"commands":[..],"events":[..]}}
→ {"id":2,"type":"call_tool","name":..,"args":{..}}    ← {"id":2,"result":..}
→ {"id":3,"type":"run_command","name":..,"args":".."}  ← {"id":3,"result":".."}
→ {"id":4,"type":"event","name":..,"params":{..}}      ← {"id":4,"result":{..}}
```

At startup the host asks what the extension offers: tools (with JSON Schema parameters), slash commands, and events it wants to hear about. After that it calls back when the model uses a tool, when you type a matching `/command`, and at turn and tool boundaries. The `tool_call` event is the useful one for gating: your extension can deny a call or rewrite its arguments. Other events carry decisions back: `tool_result` can replace what the model reads, `compact` can replace a whole automatic compaction with your own summary (which then ends the task), and `before_request` can append bounded, persisted extension context to the next model input.

Extension tools run freely like `bash`; with a gate plugin installed, an `"agent": {"tools": ...}` policy, the `agent.approval` mode or an ask-list pattern still gates them.

Anything an extension prints to stderr is a human channel: it lands in the diagnostics tail, and while a call is in flight it streams into that call's tool log line by line, so a long tool can report progress without polluting its own result. A resident extension can also stream **lane frames** on stdout while a call runs: id-less `{"type":"lane","lane":..,"text":..}` lines, each rendered as a status row rewritten in place, one per lane name, so parallel work (two subagents, one row each) reads at a glance; the rows live only on screen, never in the transcript, and `--json` carries them as `lane` events. Lane frames are an extension protocol feature: see [`extensions.md`](extensions.md#lane-frames).

An optional extension that fails startup prints a dim warning and contributes no live surfaces; statically declared tools can remain visible, but calls must pass activation and contract validation before execution. A required plugin must be ready before the session can proceed. A subscribed `before_request` hook that fails later stops the model request visibly rather than silently dropping its context updates. Tool calls time out after 120s (`extensions.tool_timeout` in config) unless the extension asks for its own deadline at `initialize` (an extension that runs a build or another agent needs that) and events after 5s. ctrl+c abandons a call and tells a busy extension `interrupt` so it can stop its own child processes. `extensions.disabled` skips one by file stem or directory name (or by a script tool's declared manifest name). `/reload` rediscovers plugins, keeps unchanged residents and replaces changed entries; a changed on-call entry returns to its dormant state, while a changed eager entry starts again.

Two self-contained templates ship in `extensions/templates/`: `template.js` (a JavaScript runtime whose user section uses a familiar extension API (`registerTool` / `registerCommand` / `on("tool_call", ...)`) so most existing tool/command/hook extensions paste straight in; APIs that need the process, like UI, editors and hotkeys, raise with a clear message) and `template.py` (the same shape in Python). `template.rs` is the script-tool shape in Rust: single-file source with a manifest header, compiled by the host on first call (needs rustc installed; without it the tool call returns install instructions). Copy one out into your extensions directory under a new name and edit its user section.

The full reference is [`extensions.md`](extensions.md) (manifest fields, every message and event, the `tool_call` gate, timeouts and config keys). `extensions/` has runnable examples to copy (with starter templates in `extensions/templates/`): `websearch` (a resident extension offering `web_search` plus a `/web` command; DeepSeek's Search API when the session's model is a deepseek one, else `BRAVE_API_KEY` when set, otherwise keyless DuckDuckGo/Wikipedia), `repeat_guard.py` (denies a `tool_call` loop), `mcp_bridge.py` (mounts MCP servers as `server__tool` tools from `config.json` in its `mcp_bridge/` plugin home beside the script: stdio or streamable HTTP; this is the MCP support), `ssh.py` (remote access over hardened `ssh` subprocesses: `ssh_exec`/`ssh_read`/`ssh_write`, hosts named in `extensions/ssh/ssh.json`, host keys pinned in the extension's own known_hosts), `workflow/main.py` (resumable graph orchestration: JSON graphs where every agent node runs its own model and tool subset as a child yak; append-only run logs under `~/.yak/extensions/workflow/runs/`, routing expressions, parallel branches, human gates, subgraphs; `/workflow` commands plus a `workflow_run` tool, graphs and their format in `extensions/workflow/graphs/`), `skills` (SKILL.md discovery as a plugin: the `<available_skills>` system-prompt block, `/skill:<name>` commands; see [Skills](#skills)) and `subagent/main.py` (below).

Here is a whole resident extension: a tool that shells out to `deploy.sh`:

```python
#!/usr/bin/env python3
# ~/.yak/extensions/deploy
import json, sys

def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    req = json.loads(line)
    if req.get("type") == "initialize":
        reply({"id": req["id"], "result": {"tools": [
            {"name": "deploy", "description": "Deploy the current tree",
             "parameters": {"type": "object", "properties": {}}}],
            "commands": [], "events": []}})
    elif req.get("type") == "call_tool":
        import subprocess
        out = subprocess.run(["deploy.sh"], capture_output=True, text=True)
        reply({"id": req["id"], "result": out.stdout or out.stderr})
    elif req.get("type") == "shutdown":
        break
```

### Multiple windows in one project

The optional [`collab` extension](../extensions/collab.py) ([guide](collab.md)) coordinates independent yak windows sharing one directory, without Git or a supervising parent session. Install it once as the project's `.yak/extensions/collab.py`, then start each window with a yak build supporting `before_request`. Its database stays in `.yak/extensions/collab/`; there is no separate server.

Before built-in `write` or `edit`, the plugin atomically claims the file for the current window. Another window's claim refuses the operation and identifies its owner. Claims span successive edits until normal task completion, interruption or explicit release; fatal task errors may leave claims held. Canonical paths keep ordinary symlink aliases from creating duplicate claims. Heartbeats distinguish active and unresponsive windows, but an expired heartbeat never grants permission to overwrite their files.

Each model loop receives changed collaboration state and pending messages before requesting the model. `/collab` shows the current state to the user. Messages do not wake an idle model or interrupt a request already underway. Use the plugin's tool for explicit file claims, releases and messages; this is necessary before shell commands that modify files, since arbitrary shell writes cannot be inferred safely.

This is cooperative coordination, not filesystem isolation: external editors, shell commands, other extensions and checkpoint restores can bypass it, and the existing `tool_call` gate remains fail-open on a plugin crash or timeout. Different files can still have incompatible interfaces, so coordinate those changes and run tests. A full task scheduler and task-dependency board are intentionally not included.

### Delegating: a subagent extension

[`extensions/subagent/main.py`](../extensions/subagent/main.py) mounts a `subagent` tool that runs another `yak` in its own context window and returns only its conclusion:

```bash
mkdir -p ~/.yak/extensions/subagent/agents
cp extensions/subagent/main.py ~/.yak/extensions/subagent/main.py
```

Agent definitions are markdown with frontmatter (`~/.yak/extensions/subagent/agents/scout.md`, or the project's `.yak/agents/scout.md` where the nearest wins), with `tools`, `model` and `thinking` optional; four ship in [`extensions/subagent/agents/`](../extensions/subagent/agents/). The tool takes `task` (+ `agent`), a parallel `tasks` batch, or a `chain` where each step gets the previous answer, or a single `task` with `fork: true`, which runs the child on a **forked branch of this conversation** (`--session <id> --fork`): the child inherits the discussion so far and appends only its own branch, the parent transcript untouched; the thread is found newest-first among recent threads whose tail records this working directory. The child's tool calls show up in your session as it works (each child owns one rewritten status row while it runs, so a parallel batch reads as N ticking lanes). The child is a plain `yak --json` process: its own tools, its own system prompt, its own budget (the extension asks the host for a longer deadline), stopped if you press ctrl+c and unable to spawn further subagents. Copy the file or don't; nothing in the core knows subagents exist.

A one-shot subagent whose definition names a mutating tool (`write`, `edit`, `bash`) runs in a **git worktree** from a pinned `HEAD` commit. If the worktree cannot be created, the writer does not start. Its changes are committed to a `yak/subagent-*` branch and merged back when it finishes. Parallel writers merge one at a time; a conflicting merge is aborted and the branch is kept for you to resolve. `YAK_SUBAGENT_WORKTREES=0` explicitly runs writers in place instead.
