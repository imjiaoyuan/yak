import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { RpcClient, RpcError, RpcConnectionError, RpcProtocolError } from "../extensions/rpc_client/client.mjs";

function memory(onWrite) {
  const data = new Set();
  const closed = new Set();
  const writes = [];
  return {
    writes,
    write(line) { const frame = JSON.parse(line); writes.push(frame); return onWrite?.(frame, this); },
    onData(listener) { data.add(listener); return () => data.delete(listener); },
    onClose(listener) { closed.add(listener); return () => closed.delete(listener); },
    feed(chunk) { for (const listener of [...data]) listener(chunk); },
    record(record) { this.feed(JSON.stringify(record) + "\n"); },
    end(reason) { for (const listener of [...closed]) listener(reason); },
    subscribers() { return data.size + closed.size; },
  };
}
function reply(transport, request, data) {
  transport.record({ type: "response", id: request.id, command: request.type, success: true, data });
}
const caps = { protocol: 4, features: ["plugin-interactions"], commands: [], events: [] };

test("responses correlate out of order while events remain live", async () => {
  const transport = memory();
  const client = new RpcClient(transport);
  const events = [];
  client.onEvent((record) => events.push(record));
  const a = client.getState();
  const b = client.getCommands();
  reply(transport, transport.writes[1], { commands: [] });
  const line = JSON.stringify({ type: "text", text: "中文🙂", seq: 1, process_id: "p", created: 1 }) + "\n";
  for (const char of line.split("")) transport.feed(char);
  reply(transport, transport.writes[0], { running: false });
  assert.deepEqual(await b, { commands: [] });
  assert.equal((await a).running, false);
  assert.equal(events[0].text, "中文🙂");
  client.dispose();
});

test("synchronous replies and asynchronous write failures do not leak slots", async () => {
  const transport = memory((request, transport) => reply(transport, request, { ok: true }));
  const client = new RpcClient(transport, { maxPending: 1 });
  assert.deepEqual(await client.request("get_state"), { ok: true });
  assert.deepEqual(await client.request("get_state"), { ok: true });
  client.dispose();
  const broken = new RpcClient(memory(() => Promise.reject(new Error("write failed"))), { maxPending: 1 });
  await assert.rejects(broken.getState(), /write failed/);
  await assert.rejects(broken.getState(), /write failed/);
  broken.dispose();
});

test("typed server errors preserve strings and legacy responses remain readable", async () => {
  const transport = memory();
  const client = new RpcClient(transport);
  const pending = client.reload();
  transport.record({ type: "response", id: transport.writes[0].id, command: "reload", success: false,
    error: "active task", error_code: "busy", retryable: true });
  await assert.rejects(pending, (error) => error instanceof RpcError && error.code === "busy" && error.retryable && error.message === "active task");
  const legacy = client.getState();
  transport.record({ type: "response", id: transport.writes[1].id, command: "get_state", success: false, error: "legacy failure" });
  await assert.rejects(legacy, (error) => error.code === "operation_failed");
  client.dispose();
});

test("local cancellation rejects only its waiter and ignores a late response", async () => {
  const transport = memory();
  const client = new RpcClient(transport, { maxPending: 1 });
  const controller = new AbortController();
  const first = client.getState({ signal: controller.signal });
  controller.abort();
  await assert.rejects(first, { name: "AbortError" });
  const second = client.getState();
  reply(transport, transport.writes[0], { wrong: true });
  reply(transport, transport.writes[1], { correct: true });
  assert.deepEqual(await second, { correct: true });
  assert.equal(transport.writes.length, 2, "aborting a local wait must not send a server interrupt");
  client.dispose();
});

test("timeouts release capacity without automatically retrying side effects", async () => {
  const transport = memory();
  const client = new RpcClient(transport, { maxPending: 1, timeoutMs: 10 });
  const first = client.runCommand("side-effect");
  await assert.rejects(client.getState(), (error) => error.code === "busy");
  await assert.rejects(first, (error) => error.code === "client_timeout" && !error.retryable);
  const next = client.getState();
  reply(transport, transport.writes.at(-1), {});
  await next;
  assert.equal(transport.writes.length, 2);
  client.dispose();
});

test("transport close rejects all waiters and unsubscribes", async () => {
  const transport = memory();
  const client = new RpcClient(transport);
  const a = client.getState();
  const b = client.getSkills();
  transport.end();
  await assert.rejects(a, RpcConnectionError);
  await assert.rejects(b, RpcConnectionError);
  assert.equal(transport.subscribers(), 0);
  await assert.rejects(client.getState(), RpcConnectionError);
});

test("partial JSON at EOF and malformed records are explicit protocol failures", async () => {
  for (const chunk of ["not-json\n", "[]\n", "{\"type\":42}\n", "{\"type\":\"response\""]) {
    const transport = memory();
    const client = new RpcClient(transport);
    const pending = client.getState();
    transport.feed(chunk);
    transport.end();
    await assert.rejects(pending, RpcProtocolError);
    assert.equal(client.closed, true);
  }
});

test("framing bounds cover terminated and unterminated records", async () => {
  for (const suffix of ["", "\n"]) {
    const transport = memory();
    const client = new RpcClient(transport, { maxLineBytes: 100 });
    const pending = client.getState();
    transport.feed("x".repeat(101) + suffix);
    await assert.rejects(pending, RpcProtocolError);
  }
  const client = new RpcClient(memory(), { maxLineBytes: 100 });
  await assert.rejects(client.runCommand("command", "x".repeat(200)), RpcProtocolError);
  client.dispose();
});

test("listener failures do not prevent other event listeners", () => {
  const transport = memory();
  const errors = [];
  const client = new RpcClient(transport, { onListenerError: (error) => errors.push(error) });
  client.onEvent(() => { throw new Error("bad widget"); });
  const events = [];
  const remove = client.on("interaction_closed", (event) => events.push(event));
  transport.record({ type: "interaction_closed", request: "i1", status: "cancelled" });
  remove();
  transport.record({ type: "interaction_closed", request: "i2", status: "timeout" });
  assert.equal(events.length, 1);
  assert.equal(errors.length, 2);
  client.dispose();
});

test("connect negotiates optional interactions and rejects unsupported protocols", async () => {
  const transport = memory((request, transport) => reply(transport, request,
    request.type === "get_capabilities" ? caps : { protocol: 4, interaction_methods: request.interaction_methods }));
  const client = new RpcClient(transport);
  assert.equal((await client.connect({ interactionMethods: ["confirm"] })).protocol, 4);
  assert.deepEqual(transport.writes.map((request) => request.type), ["get_capabilities", "initialize"]);
  client.dispose();
  for (const malformed of [{ protocol: 99 }, { protocol: 4 }, null]) {
    const bad = new RpcClient(memory((request, transport) => reply(transport, request, malformed)));
    await assert.rejects(bad.connect(), RpcProtocolError);
    assert.equal(bad.closed, true);
  }
});

test("response command mismatches fail the connection rather than resolving the wrong operation", async () => {
  const transport = memory();
  const client = new RpcClient(transport);
  const pending = client.getState();
  transport.record({ type: "response", id: transport.writes[0].id, command: "reload", success: true, data: {} });
  await assert.rejects(pending, RpcProtocolError);
});

test("idle protocol failures notify close observers and retain their cause", async () => {
  const transport = memory();
  const client = new RpcClient(transport);
  const closed = [];
  client.onClose((error) => closed.push(error));
  transport.feed("invalid\n");
  assert.ok(closed[0] instanceof RpcProtocolError);
  assert.equal(client.failure, closed[0]);
  client.onClose((error) => closed.push(error));
  await Promise.resolve();
  assert.equal(closed[1], closed[0]);
});

test("an eager transport cannot leave subscriptions behind on startup failure", () => {
  let count = 0;
  const transport = {
    write() {},
    onClose() { count++; return () => count--; },
    onData(listener) { count++; listener("bad-json\n"); return () => count--; },
  };
  const client = new RpcClient(transport);
  assert.ok(client.failure instanceof RpcProtocolError);
  assert.equal(count, 0);
});

test("structured error fields are validated instead of pretending malformed codes are typed", async () => {
  const transport = memory();
  const client = new RpcClient(transport);
  const pending = client.getState();
  transport.record({ type: "response", id: transport.writes[0].id, command: "get_state", success: false, error: "bad", error_code: 42 });
  await assert.rejects(pending, RpcProtocolError);
});

test("typed declarations cover every canonical request and current event", async () => {
  const schema = JSON.parse(await readFile(new URL("../src/commands/rpc/schema.json", import.meta.url), "utf8"));
  const declaration = await readFile(new URL("../extensions/rpc_client/client.d.mts", import.meta.url), "utf8");
  const keys = (name) => [...declaration.match(new RegExp(`export interface ${name} \\{([\\s\\S]*?)\\n\\}`))[1]
    .matchAll(/^  ([a-z_]+):/gm)].map((match) => match[1]).sort();
  assert.deepEqual(keys("RequestMap"), schema.$defs.request.properties.type.enum.filter((name) => name !== "quit").sort());
  assert.deepEqual(keys("ResultMap"), keys("RequestMap"));
  assert.deepEqual(keys("EventMap"), schema.$defs.event.properties.type.enum.toSorted());
});
