export class RpcError extends Error {
  constructor(message, code = "operation_failed", retryable = false, command) {
    super(message);
    this.name = "RpcError";
    this.code = code;
    this.retryable = retryable;
    this.command = command;
  }
}

export class RpcConnectionError extends Error {
  constructor(message) { super(message); this.name = "RpcConnectionError"; }
}

export class RpcProtocolError extends Error {
  constructor(message) { super(message); this.name = "RpcProtocolError"; }
}

const SERVER_ERROR_CODES = new Set([
  "invalid_argument", "unsupported", "busy", "not_found", "failed_precondition", "operation_failed",
]);

/** Transport-neutral JSONL client. No subprocess or browser authority lives here. */
export class RpcClient {
  #transport;
  #pending = new Map();
  #listeners = new Set();
  #closeListeners = new Set();
  #failure;
  #buffer = "";
  #bufferBytes = 0;
  #lastCodeUnit = 0;
  #next = 1;
  #closed = false;
  #subscriptions = [];
  #options;
  #session;
  #encoder = new TextEncoder();

  constructor(transport, options = {}) {
    this.#transport = transport;
    RpcClient.validateOptions(options);
    this.#options = {
      timeoutMs: options.timeoutMs ?? 30000,
      maxPending: options.maxPending ?? 128,
      maxLineBytes: options.maxLineBytes ?? 80 * 1024 * 1024,
      onListenerError: options.onListenerError ?? ((error) => console.error("yak RPC event listener failed:", error)),
    };
    const removeClose = transport.onClose((reason) => this.#fail(
      reason instanceof Error ? reason : new RpcConnectionError(reason || "RPC transport closed"), true,
    ));
    if (this.#closed) { removeClose(); return; }
    this.#subscriptions.push(removeClose);
    const removeData = transport.onData((chunk) => this.#receive(chunk));
    if (this.#closed) removeData(); else this.#subscriptions.push(removeData);
  }

  static validateOptions(options = {}) {
    for (const key of ["timeoutMs", "maxPending", "maxLineBytes"]) {
      if (options[key] !== undefined && (!Number.isSafeInteger(options[key]) || options[key] <= 0)) {
        throw new TypeError(`${key} must be a positive safe integer`);
      }
    }
    if (options.onListenerError !== undefined && typeof options.onListenerError !== "function") {
      throw new TypeError("onListenerError must be a function");
    }
  }

  get closed() { return this.#closed; }
  get session() { return this.#session; }
  get failure() { return this.#failure; }

  onClose(listener) {
    if (this.#closed) {
      let cancelled = false;
      queueMicrotask(() => { if (!cancelled) listener(this.#failure); });
      return () => { cancelled = true; };
    }
    this.#closeListeners.add(listener);
    return () => this.#closeListeners.delete(listener);
  }

  onEvent(listener) {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  on(type, listener) {
    return this.onEvent((event) => { if (event.type === type) listener(event); });
  }

  async connect({ interactionMethods = [], signal, timeoutMs } = {}) {
    const options = { signal, timeoutMs };
    const capabilities = await this.request("get_capabilities", {}, options);
    if (!capabilities || capabilities.protocol !== 4 || !Array.isArray(capabilities.features)
        || !Array.isArray(capabilities.commands) || !Array.isArray(capabilities.events)) {
      const error = new RpcProtocolError(`unsupported or malformed yak RPC capabilities (protocol ${capabilities?.protocol})`);
      this.#fail(error);
      throw error;
    }
    if (interactionMethods.length) {
      if (!capabilities.features.includes("plugin-interactions")) {
        throw new RpcError("server does not support plugin interactions", "unsupported");
      }
      await this.request("initialize", { interaction_methods: interactionMethods }, options);
    }
    return capabilities;
  }

  request(type, payload = {}, options = {}) {
    if (this.#closed) return Promise.reject(new RpcConnectionError("RPC client is closed"));
    if (this.#pending.size >= this.#options.maxPending) {
      return Promise.reject(new RpcError("client pending request limit reached", "busy", true, type));
    }
    if (!payload || typeof payload !== "object" || Array.isArray(payload)
        || "id" in payload || "type" in payload) {
      return Promise.reject(new TypeError("payload must be an object without id/type"));
    }
    const timeoutMs = options.timeoutMs ?? this.#options.timeoutMs;
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) {
      return Promise.reject(new TypeError("timeoutMs must be a positive safe integer"));
    }
    if (options.signal?.aborted) return Promise.reject(this.#aborted(options.signal));
    const id = `rpc-${this.#next++}`;
    let line;
    try {
      line = JSON.stringify({ ...payload, id, type }) + "\n";
      if (this.#encoder.encode(line).length > this.#options.maxLineBytes) {
        throw new RpcProtocolError("outbound RPC record exceeds maxLineBytes");
      }
    } catch (error) { return Promise.reject(error); }
    return new Promise((resolve, reject) => {
      const finish = (error, data) => {
        const entry = this.#pending.get(id);
        if (!entry) return;
        this.#pending.delete(id);
        clearTimeout(entry.timer);
        options.signal?.removeEventListener("abort", entry.abort);
        if (error) reject(error); else resolve(data);
      };
      const abort = () => finish(this.#aborted(options.signal));
      const timer = setTimeout(() => finish(new RpcError(
        `RPC ${type} timed out locally; server execution may still be active`, "client_timeout", false, type,
      )), timeoutMs);
      this.#pending.set(id, { type, finish, timer, abort });
      options.signal?.addEventListener("abort", abort, { once: true });
      // The pending slot exists before write: an in-process test transport may reply synchronously.
      try {
        Promise.resolve(this.#transport.write(line)).catch((error) => finish(error));
      } catch (error) { finish(error); }
    });
  }

  getState(options) { return this.request("get_state", {}, options); }
  getSchema(options) { return this.request("get_schema", {}, options); }
  getCommands(options) { return this.request("get_commands", {}, options); }
  getSkills(options) { return this.request("get_skills", {}, options); }
  getPlugins(options) { return this.request("get_plugins", {}, options); }
  getMessages(payload = {}, options) { return this.request("get_messages", payload, options); }
  getEvents(payload = {}, options) { return this.request("get_events", payload, options); }
  runCommand(name, args = "", options) { return this.request("run_command", { name, args }, options); }
  reload(options) { return this.request("reload", {}, options); }
  interrupt(options) { return this.request("interrupt", {}, options); }

  /** Reject local waiters. This neither cancels a server task nor closes the transport. */
  dispose() { this.#fail(new RpcConnectionError("RPC client disposed")); }

  #aborted(signal) {
    if (signal?.reason instanceof Error) return signal.reason;
    const error = new Error("RPC request aborted locally; server execution may still be active");
    error.name = "AbortError";
    return error;
  }

  #receive(chunk) {
    if (this.#closed) return;
    if (typeof chunk !== "string") {
      this.#fail(new RpcProtocolError("transport must deliver decoded UTF-8 strings"));
      return;
    }
    let searchFrom = this.#buffer.length;
    this.#bufferBytes += this.#encoder.encode(chunk).length;
    const first = chunk.charCodeAt(0);
    if (searchFrom && this.#lastCodeUnit >= 0xD800 && this.#lastCodeUnit <= 0xDBFF
        && first >= 0xDC00 && first <= 0xDFFF) {
      this.#bufferBytes -= 2; // TextEncoder counts a split surrogate pair as two replacements.
    }
    if (chunk.length) this.#lastCodeUnit = chunk.charCodeAt(chunk.length - 1);
    this.#buffer += chunk;
    for (;;) {
      const end = this.#buffer.indexOf("\n", searchFrom);
      if (end < 0) break;
      const line = this.#buffer.slice(0, end);
      this.#buffer = this.#buffer.slice(end + 1);
      searchFrom = 0;
      const lineBytes = this.#encoder.encode(line).length;
      this.#bufferBytes -= lineBytes + 1;
      if (lineBytes > this.#options.maxLineBytes) {
        this.#fail(new RpcProtocolError("inbound RPC record exceeds maxLineBytes"));
        return;
      }
      if (!line.trim()) continue;
      let record;
      try { record = JSON.parse(line); }
      catch { this.#fail(new RpcProtocolError("invalid JSON on RPC stdout")); return; }
      if (!record || typeof record !== "object" || Array.isArray(record) || typeof record.type !== "string") {
        this.#fail(new RpcProtocolError("RPC record needs an object with a type")); return;
      }
      if (record.type === "response") {
        const pending = this.#pending.get(record.id);
        if (!pending) continue; // Late replies to locally cancelled/timed-out requests are not replayed.
        if (record.command !== pending.type && record.command !== "parse") {
          this.#fail(new RpcProtocolError("RPC response command does not match request id")); return;
        }
        if (record.success === true && Object.hasOwn(record, "data")) {
          pending.finish(undefined, record.data);
        } else if (record.success === false && typeof record.error === "string") {
          if ((Object.hasOwn(record, "error_code")
                && (typeof record.error_code !== "string" || !SERVER_ERROR_CODES.has(record.error_code)))
              || (Object.hasOwn(record, "retryable") && typeof record.retryable !== "boolean")) {
            this.#fail(new RpcProtocolError("malformed structured RPC error")); return;
          }
          pending.finish(new RpcError(record.error, record.error_code, record.retryable === true, pending.type));
        } else {
          this.#fail(new RpcProtocolError("malformed RPC response")); return;
        }
      } else {
        if (record.type === "session") this.#session = record;
        for (const listener of [...this.#listeners]) {
          try { listener(record); }
          catch (error) { this.#options.onListenerError(error); }
        }
      }
    }
    if (this.#bufferBytes > this.#options.maxLineBytes) {
      this.#fail(new RpcProtocolError("unterminated RPC record exceeds maxLineBytes"));
    }
  }

  #fail(error, transportClosed = false) {
    if (this.#closed) return;
    this.#closed = true;
    if (this.#buffer.trim() && transportClosed) {
      error = new RpcProtocolError("RPC transport closed with an incomplete JSONL record");
    }
    this.#failure = error;
    this.#buffer = "";
    this.#bufferBytes = 0;
    for (const pending of [...this.#pending.values()]) pending.finish(error);
    for (const unsubscribe of this.#subscriptions.splice(0)) unsubscribe();
    this.#listeners.clear();
    for (const listener of [...this.#closeListeners]) {
      try { listener(error); }
      catch (listenerError) { this.#options.onListenerError(listenerError); }
    }
    this.#closeListeners.clear();
  }
}
