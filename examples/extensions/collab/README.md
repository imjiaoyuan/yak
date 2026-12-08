# collab

Coordinate independent yak windows in the same project using Python's standard-library SQLite support. No Git, server, supervising agent or automatic background tasks are required.

## Install

Copy this directory to `<project>/.yak/extensions/collab/`, then restart each participating window with a yak build supporting [`before_request`](../../../docs/extensions.md#request-context). `/reload` installs the plugin into a running compatible build; it cannot upgrade an older binary.

A user-global installation at `~/.yak/extensions/collab/` also works: it uses the nearest `.yak` above the working directory, or the working directory itself when none exists. A project-local installation determines the root from its own installation path, so windows in project subdirectories share the same board.

State lives in `<project>/.yak/extensions/collab/state.sqlite3`, with SQLite WAL sidecars beside it. On POSIX the plugin directory is private (0700), and database files use 0600. Updating the plugin means replacing `main.py`, not its database.

## Tool actions

The `collab` tool is write-tier. `/collab` prints the current status for humans.

| Action | Arguments | Meaning |
|---|---|---|
| `status` | optional `ids` | List windows, claims and messages, or retrieve full archived messages by ID (up to 8 per call) |
| `claim` | `paths`, optional `steal` | Atomically claim exact files; `steal=true` only succeeds against stale or closed holders |
| `release` | optional `paths` | Release matching claims belonging to this window, or all its claims |
| `send` | `message`, optional `target` | Send to `all` (default) or a window UUID/unique prefix |
| `ack` | `ids` | Acknowledge handled messages by their durable integer IDs |

Examples:

```json
{"action":"claim","paths":["src/api.rs","src/client.rs"]}
{"action":"send","target":"all","message":"The response now includes a status field; please update callers."}
{"action":"ack","ids":[12]}
{"action":"release","paths":["src/api.rs"]}
```

Built-in `write` and `edit` automatically claim their target before execution. Claims span successive edits and are released on `agent_end`; the next `agent_start` also releases this window's previous claims, recovering fatal provider paths that skip `agent_end`. Otherwise release explicitly or exit normally. Shutdown releases claims and marks the window closed. Each plugin process has a new UUID, independent of conversation thread IDs.

Before shell commands that modify files, claim each exact file explicitly. Arbitrary shell writes are not inferred, and directory claims are not supported. Existing files are also matched by native file identity, so hardlinks and case-insensitive aliases conflict. Different spellings of a path that does not exist yet may still be separate claims on case-insensitive filesystems until the file is created.

## Context and messages

Before new model input, the plugin contributes a bounded snapshot when peers, claims or the unread inbox change. The first snapshot is explicit, including an empty board; later transitions back to empty are explicit too. The host persists this context normally and reuses it on an overflow retry. It does not interrupt a request already in progress or wake an idle model.

Message snapshots preview long bodies with a visible marker. Use `{"action":"status","ids":[12]}` to read full stored bodies, including acknowledged or older messages; the ordinary status view contains complete unread bodies but only previews of recent history. Inspect messages before acknowledging them. Delivery is not acknowledgement, and messages are never deleted. A new window starts a fresh inbox: old deliveries remain in the database and messages may appear in recent history, but another window's inbox is not silently reassigned.

## Limits

- Context: 16000 UTF-8 bytes per snapshot, below the host's 16 KiB limit.
- Message body: 2000 characters; snapshot preview: 300 characters.
- Task summary: 160 characters, whitespace collapsed.
- One claim or release call: 32 exact files.
- Snapshot: 8 peer windows, 40 peer claims, 8 unread messages.
- Status: 20 windows, 20 peer claims, 20 own claims and 8 unread messages, with byte-bounded output.
- Heartbeat: every 5 seconds, independent of model activity; stale after 30 seconds without one.

Capped lists and clipped text are marked. A stale heartbeat does not release a claim or grant permission to take it; takeover requires an explicit `steal=true` after checking the holder's work.

## Failure boundaries

This is cooperative coordination, not filesystem isolation. Shell commands, external editors, other extensions and checkpoint restores can bypass it. Changes to different files can still be logically incompatible; use messages to coordinate interfaces and run integration tests.

Caught `tool_call` errors return a deny decision, but the host's existing gate remains fail-open if the plugin process crashes or times out. A failed `before_request` hook stops the next model request visibly. Repeated heartbeat failures also block new model input and guarded writes until heartbeat health recovers.

If filesystem permissions prevent checking another claim's native identity, new alias-sensitive claims are conservatively refused rather than silently bypassing that claim. Exact-path release and stale takeover remain available for cleanup.

SQLite uses WAL, `synchronous=FULL`, `BEGIN IMMEDIATE` and a 1-second operation busy timeout. Transactions hold the process lock throughout, preventing heartbeat interleaving on the shared connection; SQLite serializes claims across separate processes. Initialization allows up to 5 seconds for concurrent schema setup.

The plugin's own code and state paths are excluded from automatic claims and cannot be explicitly claimed. This avoids recursive coordination state conflicts; it does not protect those files from direct modification.
