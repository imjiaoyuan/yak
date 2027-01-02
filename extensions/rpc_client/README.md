# RPC client

Dependency-free typed ESM client for `yak --rpc`. This is an optional client library, not a resident plugin: do not install it under yak's user extensions or run `/reload` for it. It supplies JSONL framing and request correlation, not a WebUI, network server or authorization layer.

`client.mjs` works with a transport that delivers decoded UTF-8 chunks. Matching `.d.mts` declarations provide request/result maps and typed event subscriptions for TypeScript consumers; no compilation step or npm install is needed at runtime. `node.mjs` adds the local subprocess adapter. Node 22 or newer is used by the repository's tests.

## Run a local child

```javascript
import { launchYak } from "./node.mjs";

const yak = launchYak({ binary: "/path/to/yak", cwd: "/path/to/project" });
try {
  const capabilities = await yak.client.connect({ interactionMethods: ["confirm", "select", "input"] });
  if (!capabilities.features.includes("command-discovery")) throw new Error("command discovery unavailable");
  const { commands } = await yak.client.getCommands();
  console.log(commands);
  yak.client.on("interaction_request", (request) => {
    // Render escaped text and identify request.owner. A UI must obtain the user's
    // answer before sending interaction_response; this example never auto-approves.
    console.log(request.request, request.owner, request.method, request.params);
  });
  yak.client.on("interaction_closed", ({ request, status }) => console.log("dismiss", request, status));
  yak.client.onClose((error) => console.error("RPC connection ended", error));
  console.log(await yak.client.getState());
} finally {
  // This interrupts the owned child, closes stdin and waits; it is NOT a detach.
  await yak.close();
}
```

This example only queries resources. To start work, send `request("prompt", {message: "..."})` after installing event listeners. Prompt acceptance is not task completion: keep the process alive through the matching `result`/`error` event or an explicit user stop. Across browser refreshes, the bridge retains the child and RPC client; only the browser connection is replaced.

Without `cwd`/`env` overrides, the subprocess uses the caller's working directory and environment, including normal yak configuration and installed plugins. Tests must isolate both. Diagnostics go to `onStderr` (default: parent stderr), never to the JSONL parser. Shutdown deadlines escalate to process-tree termination and reject instead of pretending a forced shutdown was graceful.

## Attach another transport

```javascript
import { RpcClient } from "./client.mjs";

const client = new RpcClient({
  write: (line) => transport.send(line),
  onData: (listener) => transport.subscribeDecodedText(listener),
  onClose: (listener) => transport.subscribeClose(listener),
});
```

Each subscription returns an unsubscribe function. Transport `write` may return a promise for backpressure. A network adapter must enforce authentication, Origin checks and authorization itself; do not expose arbitrary RPC attachment paths or URLs to untrusted clients.

- `connect()` checks protocol 4 and returns capabilities; requested interaction methods are negotiated only when the server supports them. Negotiate optional commands/features before using helpers. Fields are not synthesized for older servers.
- `request(type, payload, {signal, timeoutMs})` correlates by id and resolves only the response's `data`. A failed response rejects with `RpcError` carrying `code`, `retryable` and `command`; the human-readable message remains intact. Missing legacy error codes read as `operation_failed`.
- `onEvent` receives all events, including unknown additive types. `on(type, listener)` gives a typed subscription for known events. Listener exceptions are reported through `onListenerError` without hiding them from the application.
- Local abort/timeout only stops waiting. It does not undo server execution, send an implicit interrupt or retry a request. To stop a task, call `interrupt()` explicitly; use server `message_id` semantics where appropriate. Do not blindly resend `run_command` after a timeout.
- Limits default to 128 outstanding requests, a 30-second local request timeout and 80 MiB per JSONL record (large enough for the current attachment envelope). Configure them for your host; a line exceeding the bound fails explicitly. A malformed record or transport close rejects all outstanding waiters and notifies `onClose`; `failure` retains the cause.
- `dispose()` rejects local waiters and unsubscribes. It does not close the transport or kill a process. `launchYak().close()` owns subprocess shutdown. The `exit` server command has no response; use adapter lifecycle rather than waiting for an exit acknowledgement.

## Protocol reference and tests

The canonical current-writer schema lives at [`src/commands/rpc/schema.json`](../../src/commands/rpc/schema.json) and is returned by `get_schema`; [`docs/usage.md`](../../docs/usage.md#the---rpc-control-mode) owns the full wire contract. Historical journal records can retain older fields. The schema is not a network authentication policy or a complete validator for plugin-provided argument schemas.

From the repository root:

```bash
node --test .github/rpc_client_test.mjs
cargo build
node .github/rpc_client_e2e.mjs target/debug/yak
```

The host smoke uses temporary working/user directories and makes no model requests. The runtime and declaration name maps are tested against the schema; static TypeScript checking additionally needs the consumer's TypeScript compiler and Node typings for the subprocess adapter.
