#!/usr/bin/env node
// compact_model — a full-replacement compaction plugin, in JavaScript.
//
// Subscribes to the `compact` event and claims it with
// `{"decision": "compact", "summary": ...}`: the built-in
// summarize-the-prefix step never runs, this extension's summary becomes
// the context prefix. The model round it needs rides the host's
// `model_request` frame (the sidecar declares `"model": true`), so this
// is a side-model call without shelling out to another yak process.
//
// Where the conversation comes from: the `compact` event carries the
// dropped tool results but never the whole history, so this reads the
// thread file the host names in the frame's `context` (`user_dir` came
// with `initialize`) and walks the active branch the way `/tree` does —
// `parent` edges from the last line back to the root. Turns render as
// user/assistant pairs cut to a byte ceiling; a round's full wire shape
// is deliberately not reconstructed (this is an example, not a
// replacement-grade distiller).
//
// Fail-open like every hook: thread missing, unreadable, provider error,
// empty summary — any of it answers `null` and the built-in summarizer
// runs alone. A slow or dead extension costs the host nothing.
//
// Install: copy this file AND `compact_model.yak.json` (the `"model":
// true` declaration is what lets the frame through) into
// ~/.yak/extensions/ or the project's .yak/extensions/, /reload.
// Needs node >= 18 (native fetch is not used here, async/await is).

const MAX_SUMMARY_INPUT_CHARS = 48 * 1024;
const TURN_CHARS = 1200;

let userDir = null;
let modelBusy = false; // one model_request at a time
let nextAskId = 1;
const pendingAsk = new Map(); // id -> resolve

function reply(obj) {
  process.stdout.write(JSON.stringify(obj) + "\n");
}

function lane(text) {
  reply({ type: "lane", v: 1, lane: "compact", text });
}

/** Send a model_request and resolve with its reply frame. */
function askModel(system, prompt) {
  return new Promise((resolve, reject) => {
    const id = `m${nextAskId++}`;
    pendingAsk.set(id, { resolve, reject });
    reply({ id, type: "model_request", v: 1, params: { system, prompt } });
    setTimeout(() => {
      if (pendingAsk.delete(id)) reject(new Error("model round timed out (120s)"));
    }, 120_000).unref();
  });
}

/** The thread's active branch: parent edges walked from the last line. */
function activeChain(turns) {
  const byId = new Map(turns.map((t) => [t.id, t]));
  const chain = [];
  let cur = turns[turns.length - 1];
  const seen = new Set();
  while (cur && !seen.has(cur.id)) {
    seen.add(cur.id);
    chain.push(cur);
    cur = cur.parent ? byId.get(cur.parent) : null;
  }
  return chain.reverse();
}

function turnsToText(turns) {
  let out = "";
  for (const t of turns) {
    for (const [role, body] of [["user", t.prompt || ""], ["assistant", t.response || ""]]) {
      const text = (body || "").trim();
      if (!text) continue;
      const cut = text.length > TURN_CHARS ? text.slice(0, TURN_CHARS) + " …[cut]" : text;
      out += `\n## ${role}\n${cut}\n`;
      if (out.length > MAX_SUMMARY_INPUT_CHARS) return out;
    }
  }
  return out;
}

const SYSTEM =
  "You are a context summarization assistant. Your task is to read a " +
  "conversation and produce a structured summary that lets its participants " +
  "resume exactly where they left off.";

const SECTIONS =
  "Produce the summary in these sections:\n" +
  "## Goal\nThe user's overall objective, stated in one or two sentences.\n" +
  "## Decisions\nEvery settled choice, with its one-line reason.\n" +
  "## State\nWhat exists now: files, commands, the current step.\n" +
  "## Next\nThe immediate next action, concretely.\n" +
  "## Open Questions\nAnything the conversation left unresolved.\n" +
  "Facts only; never invent what the conversation does not show.";

async function summarize(params, context) {
  const parts = [];
  const thread = context && context.thread;
  if (thread && userDir) {
    const path = `${userDir}/threads/${thread}.jsonl`;
    const lines = require("fs").readFileSync(path, "utf8").split("\n").filter((l) => l.trim());
    const turns = lines.map((l) => JSON.parse(l));
    parts.push(`<conversation>${turnsToText(activeChain(turns))}\n</conversation>`);
  }
  const dropped = params.dropped_tool_results || [];
  if (dropped.length) {
    const digest = dropped
      .map((d) => {
        const first = (d.summary || d.content || "").split("\n").find((l) => l.trim());
        return `- ${d.tool || "tool"}: ${(first || "(empty)").slice(0, 120)}`;
      })
      .join("\n");
    parts.push(`<dropped-tool-results>\n${digest}\n</dropped-tool-results>`);
  }
  if (params.instructions) {
    parts.push(`Additional focus from the user: ${params.instructions}`);
  }
  if (!parts.length) throw new Error("nothing to summarize (no thread and no dropped results)");
  parts.push("Summarize the material above so a participant can resume exactly where it left off.");
  const replyFrame = await askModel(SYSTEM, `${SECTIONS}\n\n${parts.join("\n\n")}`);
  const text = (replyFrame.result && replyFrame.result.text || "").trim();
  if (!text) throw new Error("model round produced no text");
  return text;
}

async function onCompact(params, context) {
  lane(`compacting (${params.reason || "trigger"}): summarizing via the session model`);
  try {
    const summary = await summarize(params, context);
    lane("compaction summary ready");
    // keep_recent_tokens omitted: the configured cut stands
    return { decision: "compact", summary };
  } catch (e) {
    // fail-open: the built-in summarizer runs alone
    process.stderr.write(`compact_model: ${e.message}\n`);
    return null;
  }
}

function dispatch(line) {
  let frame;
  try {
    frame = JSON.parse(line);
  } catch {
    return;
  }
  if (frame.type === "model_request") return; // the host never echoes these back
  if (!frame.type && frame.id !== undefined && frame.id !== null && pendingAsk.has(String(frame.id))) {
    const waiter = pendingAsk.get(String(frame.id));
    pendingAsk.delete(String(frame.id));
    if (frame.error) waiter.reject(new Error(frame.error));
    else waiter.resolve(frame);
    return;
  }
  if (frame.type === "initialize") {
    userDir = (frame.params || {}).user_dir || null;
    reply({ id: frame.id, result: { tools: [], commands: [], events: ["compact"] } });
  } else if (frame.type === "event" && frame.name === "compact") {
    onCompact(frame.params || {}, frame.context || {}).then((r) =>
      reply({ id: frame.id, result: r ?? null })
    );
  } else if (frame.type === "shutdown") {
    setTimeout(() => process.exit(0), 100);
  }
}

let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let idx;
  while ((idx = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, idx).trim();
    buffer = buffer.slice(idx + 1);
    if (line) dispatch(line);
  }
});
