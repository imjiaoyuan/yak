import type { ChildProcessWithoutNullStreams } from "node:child_process";
import type { ClientOptions } from "./client.mjs";
import { RpcClient } from "./client.mjs";

export interface LaunchOptions {
  binary?: string;
  cwd?: string;
  env?: Record<string, string | undefined>;
  args?: string[];
  clientOptions?: ClientOptions;
  onStderr?: (decodedChunk: string) => void;
}
export interface ExitResult { code: number | null; signal: string | null; error?: Error; }
export interface YakProcess {
  client: RpcClient;
  process: ChildProcessWithoutNullStreams;
  exit: Promise<ExitResult>;
  /** Interrupt, close stdin and wait. Deadline escalation is reported as an error. */
  close(options?: { timeoutMs?: number }): Promise<ExitResult>;
}
export function launchYak(options?: LaunchOptions): YakProcess;
