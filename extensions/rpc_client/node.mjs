import { spawn } from "node:child_process";
import { RpcClient, RpcConnectionError } from "./client.mjs";

/** Start a local RPC child. Network transports and browser authentication are not provided. */
export function launchYak({ binary = "yak", cwd, env = process.env, args = [], clientOptions, onStderr } = {}) {
  RpcClient.validateOptions(clientOptions);
  if (onStderr !== undefined && typeof onStderr !== "function") throw new TypeError("onStderr must be a function");
  const child = spawn(binary, ["--rpc", ...args], {
    cwd, env, stdio: ["pipe", "pipe", "pipe"],
    detached: process.platform !== "win32", windowsHide: true,
  });
  child.stdout.setEncoding("utf8");
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", onStderr ?? ((chunk) => process.stderr.write(chunk)));
  let result;
  let startupError;
  const exit = new Promise((resolve) => {
    child.once("error", (error) => { startupError = error; });
    child.once("close", (code, signal) => {
      result = { code, signal, error: startupError };
      resolve(result);
    });
  });
  const transport = {
    write(line) {
      return new Promise((resolve, reject) => {
        if (child.stdin.destroyed || child.stdin.writableEnded) {
          reject(new RpcConnectionError("yak stdin is closed"));
          return;
        }
        child.stdin.write(line, "utf8", (error) => error ? reject(error) : resolve());
      });
    },
    onData(listener) {
      child.stdout.on("data", listener);
      return () => child.stdout.off("data", listener);
    },
    onClose(listener) {
      const ended = () => listener(new RpcConnectionError("yak stdout closed"));
      child.on("error", listener);
      child.stdin.on("error", listener);
      child.stdout.on("end", ended);
      return () => { child.off("error", listener); child.stdin.off("error", listener); child.stdout.off("end", ended); };
    },
  };
  // Prevent an EPIPE during shutdown from becoming an unhandled stream event.
  // The write callback and transport close path reject the affected requests.
  child.stdin.on("error", () => {});
  const client = new RpcClient(transport, clientOptions);

  async function close({ timeoutMs = 5000 } = {}) {
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) throw new TypeError("timeoutMs must be positive");
    if (result) {
      client.dispose();
      if (result.error) throw result.error;
      return result;
    }
    let interruptError;
    if (!client.closed) {
      try { await client.interrupt({ timeoutMs: Math.min(timeoutMs, 1000) }); }
      catch (error) { interruptError = error; }
    }
    child.stdin.end();
    let timer;
    try {
      const outcome = await Promise.race([
        exit,
        new Promise((_, reject) => { timer = setTimeout(() => reject(new RpcConnectionError("yak shutdown deadline exceeded")), timeoutMs); }),
      ]);
      if (outcome.error) throw outcome.error;
      return outcome;
    } catch (error) {
      if (child.pid && !result) {
        if (process.platform === "win32") {
          await new Promise((resolve, reject) => {
            const killer = spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], { windowsHide: true, timeout: Math.min(timeoutMs, 5000), killSignal: "SIGKILL" });
            killer.once("error", reject);
            killer.once("close", (code) => code === 0 || result ? resolve() : reject(new RpcConnectionError(`taskkill failed (${code})`)));
          });
        } else {
          try { process.kill(-child.pid, "SIGKILL"); }
          catch (killError) { if (killError.code !== "ESRCH") throw killError; }
        }
      }
      if (interruptError) error.cause = interruptError;
      throw error;
    } finally {
      clearTimeout(timer);
      client.dispose();
    }
  }
  return { client, process: child, exit, close };
}
