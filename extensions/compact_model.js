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
// `parent` edges from the last line back to the root. Each turn's full
// wire messages render at production fidelity: user text (attachments by
// reference only), assistant text with its tool calls, tool results with
// an error marker, and a previous compaction summary folded in place —
// the whole `messages` shape the model actually saw, under one byte
// ceiling shared proportionally across turns.
//
// Fail-open like every hook: thread missing, unreadable, provider error,
// empty summary — any of it answers `null` and the built-in summarizer
// runs alone. A slow or dead extension costs the host nothing.
//
// Install: copy this file AND `compact_model.yak.json` (the `"model":
// true` declaration is what lets the frame through) into
// ~/.yak/extensions/ or the project's .yak/extensions/, /reload.
// Needs node >= 18.

const MAX_SUMMARY_INPUT_CHARS = 48 * 1024;
const TURN_CHARS = 2400;
const RESULT_CHARS = 400;

let userDir = null;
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

const cut = (text, max) =>
  text.length > max ? text.slice(0, max) + " …[cut]" : text;

/** One wire message in the shape the model saw it. Attachments render as
 * references — their bytes never helped a summary. */
function renderMsg(m) {
  switch (m.role) {
    case "user": {
      const atts = (m.attachments || [])
        .map((a) => `[attachment ${a.mime_type || "?"} ${a.path || a.url || ""}]`)
        .join(" ");
      return `## user\n${cut(m.text || "", TURN_CHARS)}${atts ? `\n${atts}` : ""}`;
    }
    case "assistant": {
      let out = `## assistant\n${cut(m.text || "", TURN_CHARS)}`;
      for (const call of m.tool_calls || []) {
        const args = JSON.stringify(call.arguments ?? {});
        out += `\n[tool call ${call.name} ${cut(args, 300)}]`;
      }
      return out;
    }
    case "tool_result": {
      const first = (m.content || "").split("\n").find((l) => l.trim()) || "(empty)";
      const mark = m.error ? " [error]" : "";
      return `[${m.name}${mark}] ${cut(first, RESULT_CHARS)}`;
    }
    case "summary":
      // a previous compaction's verdict folds in whole: it is already the
      // distilled form
      return `## earlier summary\n${cut(m.text || "", TURN_CHARS)}`;
    default:
      return `[${m.role || "message"}]`;
  }
}

/** The active branch as one bounded transcript: the ceiling is shared
 * across turns newest-weighted — recent turns keep their full shape while
 * the oldest shrink first, because recency is what a resuming model needs. */
function turnsToText(turns) {
  // render newest-first so the budget favors the recent end, then flip
  const rendered = [];
  let used = 0;
  for (const t of [...turns].reverse()) {
    const msgs = Array.isArray(t.messages) ? t.messages : [];
    let body = msgs.map(renderMsg).join("\n\n");
    if (!body.trim()) {
      // a legacy or empty round falls back to its preview pair
      body = `## user\n${cut(t.prompt || "", TURN_CHARS)}\n\n## assistant\n${cut(
        t.response || "",
        TURN_CHARS
      )}`;
    }
    const block = `### turn ${t.id}\n${body}\n`;
    if (used + block.length > MAX_SUMMARY_INPUT_CHARS) {
      const room = Math.max(0, MAX_SUMMARY_INPUT_CHARS - used);
      if (room < 200) {
        rendered.unshift("…[older turns omitted to fit the summary budget]");
        break;
      }
      rendered.unshift(`### turn ${t.id}\n${block.slice(0, room)} …[turn cut]\n`);
      rendered.unshift("…[older turns omitted to fit the summary budget]");
      break;
    }
    used += block.length;
    rendered.unshift(block);
  }
  return rendered.join("\n");
}

const SYSTEM =
  "You are a context summarization assistant. Your task is to read a " +
  "conversation transcript and produce a structured summary that lets its " +
  "participants resume exactly where they left off.";

const SECTIONS =
  "Produce the summary in these sections:\n" +
  "## Goal\nThe user's overall objective, stated in one or two sentences.\n" +
  "## Decisions\nEvery settled choice, with its one-line reason.\n" +
  "## State\nWhat exists now: files touched, commands run and their verdicts, " +
  "the current step.\n" +
  "## Next\nThe immediate next action, concretely.\n" +
  "## Open Questions\nAnything the conversation left unresolved.\n" +
  "Facts only; never invent what the transcript does not show. Preserve " +
  "exact paths, command names and error messages — they are what a resumed " +
  "session needs.";

async function summarize(params, context) {
  const parts = [];
  const thread = context && context.thread;
  if (thread && userDir) {
    const path = `${userDir}/threads/${thread}.jsonl`;
    const lines = require("fs")
      .readFileSync(path, "utf8")
      .split("\n")
      .filter((l) => l.trim());
    // the host's one bounded torn-tail repair: a trailing unparseable line
    // is an interrupted final write — drop it and read the rest; a broken
    // line earlier is a real corruption and fails loudly
    const turns = [];
    for (let i = 0; i < lines.length; i++) {
      try {
        turns.push(JSON.parse(lines[i]));
      } catch {
        if (i === lines.length - 1) {
          process.stderr.write(`compact_model: dropping torn tail line in ${path}\n`);
          break;
        }
        throw new Error(`${path}:${i + 1}: invalid JSON`);
      }
    }
    parts.push(`<conversation>\n${turnsToText(activeChain(turns))}\n</conversation>`);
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
  parts.push("Summarize the transcript above so a participant can resume exactly where it left off.");
  const replyFrame = await askModel(SYSTEM, `${SECTIONS}\n\n${parts.join("\n\n")}`);
  const text = ((replyFrame.result && replyFrame.result.text) || "").trim();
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
    // the script alone is inert: without its sibling manifest's "model":
    // true the host never lets the model_request frame through, so a
    // copy-the-script-only install must be named, not silent
    try {
      require("fs").accessSync(
        require("path").join(__dirname, "compact_model.yak.json")
      );
    } catch {
      process.stderr.write(
        "compact_model: compact_model.yak.json is missing beside this script — " +
          "without its \"model\": true the extension never receives a model round\n"
      );
    }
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
