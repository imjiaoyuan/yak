#!/usr/bin/env node
// websearch-js — the JavaScript web_search: a native-fetch port of the
// Python `websearch` example's static engine chain (the Python one keeps
// its DeepSeek branch; this file shows the language surface, so it sticks
// to engines any node can reach without keys).
//
//   web_search {query, limit?}
//
// Engines, first hit wins: Brave's Search API when BRAVE_API_KEY is set,
// then DuckDuckGo's HTML results, then DuckDuckGo instant answers, then
// Wikipedia (encyclopedia only). A failed engine is named and the chain
// moves on; an all-fail search answers the errors, not an empty success.
//
// Install into ~/.yak/extensions/ or the project's .yak/extensions/,
// /reload. Needs node >= 18 (native fetch).
//
// Tool-name note: the Python `websearch` example mounts `web_search` too.
// Install both and the registry shows the newcomer as
// `websearch-js__web_search` — the documented collision shape, not a bug.

const UA = "yak-websearch-js/1 (https://github.com/imjiaoyuan/yak)";
const FETCH_TIMEOUT_MS = 15000;
const MAX_BODY_BYTES = 2 * 1024 * 1024;

const TOOLS = [
  {
    name: "web_search",
    description:
      "Search the web. Engines tried in order: Brave (when BRAVE_API_KEY is set), " +
      "DuckDuckGo, DuckDuckGo instant answers, Wikipedia (encyclopedia only). " +
      "Returns titled result urls, one per line.",
    parameters: {
      type: "object",
      properties: {
        query: { type: "string", description: "The search query" },
        limit: { type: "integer", description: "Maximum results (default 5)" },
      },
      required: ["query"],
    },
    tier: "exec",
  },
];

async function fetchText(url, headers = {}) {
  const r = await fetch(url, {
    headers: { "User-Agent": UA, ...headers },
    signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
  });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  const reader = r.body.getReader();
  const chunks = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.length;
    if (size > MAX_BODY_BYTES) {
      reader.cancel();
      throw new Error(`body exceeds the ${MAX_BODY_BYTES} byte read cap`);
    }
    chunks.push(value);
  }
  return Buffer.concat(chunks).toString("utf8");
}

async function brave(query, limit) {
  const key = process.env.BRAVE_API_KEY;
  if (!key) throw new Error("BRAVE_API_KEY not set");
  const d = JSON.parse(
    await fetchText(
      `https://api.search.brave.com/res/v1/web/search?q=${encodeURIComponent(query)}&count=${limit}`,
      { "X-Subscription-Token": key, Accept: "application/json" }
    )
  );
  return (d.web && d.web.results || []).slice(0, limit).map((r) => [r.title, r.url, r.description || ""]);
}

/** DuckDuckGo wraps result links as //duckduckgo.com/l/?uddg=<encoded>. */
function ddgUnwrap(href) {
  if (href.includes("uddg=")) {
    href = decodeURIComponent(href.split("uddg=", 2)[1].split("&", 2)[0]);
  }
  return href.startsWith("//") ? "https:" + href : href;
}

const stripTags = (s) => s.replace(/<[^>]+>/g, "");
const unescapeHtml = (s) =>
  s.replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">")
   .replace(/&quot;/g, '"').replace(/&#x27;|&#39;/g, "'");

async function ddgHtml(query, limit) {
  const page = await fetchText("https://html.duckduckgo.com/html/?q=" + encodeURIComponent(query));
  const out = [];
  const re = /class="result__a"[^>]*href="([^"]+)"[^>]*>([\s\S]*?)<\/a>/g;
  let m;
  while ((m = re.exec(page)) && out.length < limit) {
    const title = unescapeHtml(stripTags(m[2])).trim();
    if (title) out.push([title, ddgUnwrap(m[1]), ""]);
  }
  return out;
}

async function ddgInstant(query, limit) {
  const d = JSON.parse(
    await fetchText(
      `https://api.duckduckgo.com/?q=${encodeURIComponent(query)}&format=json&no_html=1&skip_disambig=1`
    )
  );
  const out = [];
  const walk = (topics) => {
    for (const t of topics || []) {
      if (t.FirstURL && out.length < limit) out.push([t.Text || "", t.FirstURL, ""]);
      walk(t.Topics);
    }
  };
  walk(d.RelatedTopics);
  return out;
}

async function wikipedia(query, limit) {
  const d = JSON.parse(
    await fetchText(
      `https://en.wikipedia.org/w/api.php?action=query&list=search&srlimit=${limit}` +
        `&srsearch=${encodeURIComponent(query)}&format=json`
    )
  );
  return (d.query && d.query.search || []).slice(0, limit).map((h) => [
    h.title,
    "https://en.wikipedia.org/wiki/" + h.title.replace(/ /g, "_"),
    "",
  ]);
}

const ENGINES = [
  ["brave", brave],
  ["duckduckgo", ddgHtml],
  ["duckduckgo instant answers", ddgInstant],
  ["wikipedia (encyclopedia only)", wikipedia],
];

async function webSearch(args) {
  const query = (args.query || "").trim();
  if (!query) return "error: empty query";
  const limit = Math.max(1, Math.min(Number(args.limit) > 0 ? Number(args.limit) : 5, 10));
  const errors = [];
  for (const [label, engine] of ENGINES) {
    let results;
    try {
      results = await engine(query, limit);
    } catch (e) {
      errors.push(`${label}: ${e.message}`);
      continue;
    }
    if (results.length) {
      const body = results.map(([t, u, d]) => `${t}\n  ${u}${d ? `\n  ${d}` : ""}`).join("\n");
      return `${body}\n\n[via ${label}]`;
    }
    errors.push(`${label}: no results`);
  }
  return `error: every engine failed — ${errors.join("; ")}`;
}

function reply(obj) {
  process.stdout.write(JSON.stringify(obj) + "\n");
}

function dispatch(line) {
  let req;
  try {
    req = JSON.parse(line);
  } catch {
    return;
  }
  if (req.type === "initialize") {
    reply({
      id: req.id,
      result: {
        tools: TOOLS.map(({ name, description, parameters, tier }) => ({
          name, description, parameters, tier,
        })),
        commands: [],
        events: [],
      },
    });
  } else if (req.type === "call_tool") {
    if (req.name !== "web_search") {
      reply({ id: req.id, error: `unknown tool ${req.name}` });
      return;
    }
    webSearch(req.args || {})
      .then((out) => reply({ id: req.id, result: out }))
      .catch((e) => reply({ id: req.id, error: e.message }));
  } else if (req.type === "shutdown") {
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
