import assert from "node:assert/strict";
import { mkdtemp, mkdir, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { launchYak } from "../extensions/rpc_client/node.mjs";

const binary = resolve(process.argv[2]);
const root = await mkdtemp(join(tmpdir(), "yak-rpc-client-"));
const user = join(root, "user");
const work = join(root, "work");
await mkdir(user);
await mkdir(work);
await writeFile(join(user, "config.json"), JSON.stringify({
  providers: { mock: { kind: "openai-compat", base_url: "http://127.0.0.1:9/v1", models: ["m"] } },
  models: { default: "mock/m" },
}));
const env = { ...process.env, YAK_USER_PATH: user };
for (const key of ["YAK_MODEL", "YAK_SESSION_ID", "YAK_SUBAGENT_DEPTH", "YAK_TEAM_BOARD", "YAK_TEAM_NAME", "YAK_TEAM_ROLE"]) delete env[key];
const stderr = [];
let handle;
try {
  handle = launchYak({ binary, cwd: work, env, onStderr: (chunk) => stderr.push(chunk) });
  const { client } = handle;
  const capabilities = await client.connect({ interactionMethods: ["confirm", "input"] });
  assert.equal(capabilities.protocol, 4);
  assert.ok(capabilities.features.includes("live-queries"));
  const [state, commands, skills, plugins, history, events, schema] = await Promise.all([
    client.getState(), client.getCommands(), client.getSkills(), client.getPlugins(),
    client.getMessages(), client.getEvents(), client.getSchema(),
  ]);
  assert.equal(state.busy, false);
  assert.deepEqual(commands.commands, []);
  assert.deepEqual(skills.skills, []);
  assert.deepEqual(plugins.plugins, []);
  assert.deepEqual(history.messages, []);
  assert.deepEqual(events.events, []);
  assert.equal(schema["x-yak-protocol"], capabilities.protocol);
  assert.deepEqual(schema.$defs.request.properties.type.enum.filter((name) => name !== "quit").sort(), capabilities.commands.toSorted());
  await assert.rejects(client.runCommand("missing"), (error) => error.code === "not_found" && !error.retryable);
  await assert.rejects(client.request("not_a_command", {}), (error) => error.code === "invalid_argument");
  assert.equal((await handle.close()).code, 0);
  handle = undefined;

  const missing = launchYak({ binary: join(root, "absent-yak"), cwd: work, env, onStderr: () => {} });
  await assert.rejects(missing.client.connect());
  await assert.rejects(missing.close());
  console.log("rpc client e2e passed (isolated local child, negotiation, schema, concurrent queries, typed errors, shutdown, missing binary)");
} catch (error) {
  error.message += "\nRPC stderr: " + stderr.join("").slice(-4000);
  throw error;
} finally {
  if (handle) await handle.close();
  await rm(root, { recursive: true, force: true });
}
