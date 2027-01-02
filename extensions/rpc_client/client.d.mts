export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
export type JsonObject = { [key: string]: Json };
export type ErrorCode = "invalid_argument" | "unsupported" | "busy" | "not_found" | "failed_precondition" | "operation_failed";
export type InteractionMethod = "confirm" | "select" | "input";
export interface RequestOptions { signal?: AbortSignal; timeoutMs?: number; }
export interface RpcTransport {
  write(line: string): void | Promise<void>;
  onData(listener: (decodedChunk: string) => void): () => void;
  onClose(listener: (reason?: Error | string) => void): () => void;
}
export interface ClientOptions {
  timeoutMs?: number;
  maxPending?: number;
  maxLineBytes?: number;
  onListenerError?: (error: unknown) => void;
}
export interface Capabilities {
  protocol: number; features: string[]; commands: string[]; events: string[]; error_codes?: ErrorCode[];
}
export interface Usage { input: number; output: number; cached: number; cached_write: number; }
export interface CommandDescriptor {
  name: string; owner: string; requires_idle: true;
  description?: string; usage?: string; args_schema?: JsonObject; plugin_path?: string;
}
export interface SkillDescriptor {
  name: string; owner: string; description: string; model_invocation: boolean;
  path?: string; scope?: string; source?: string;
}
export interface Interaction {
  request: string; owner: string; method: InteractionMethod; params: JsonObject;
}
export interface Approval {
  id: string; tool: string; tier: "read" | "write" | "exec";
  call_id?: string | null; task_id?: string; preview: string; reason: string; pattern?: string; diff?: string;
}
export interface State {
  running: boolean; busy: boolean; operation: string | null; task_id: string | null;
  thread: string | null; cwd: string; model: string | null; thinking: string | null;
  pending_approval: Approval | null; pending_interactions: Interaction[];
  process_id: string; event_seq: number; journal_available: boolean; resources_revision: number;
  snapshot: "idle" | "task_boundary"; usage: Usage; queued: number; tools: string[];
  context_tokens: number; context: JsonObject; messages: number; steering_queued?: number;
}
export interface RpcEvent {
  type: string; process_id: string; seq: number; created: number;
  thread?: string | null; task_id?: string; turn?: string | null;
  [key: string]: unknown;
}
export interface EventMap {
  session: RpcEvent & { type: "session"; thread: string | null; cwd: string; protocol?: number; features?: string[] };
  resources_changed: RpcEvent & { type: "resources_changed"; revision: number; reason: string; resources: string[] };
  interaction_request: RpcEvent & Interaction & { type: "interaction_request" };
  interaction_closed: RpcEvent & { type: "interaction_closed"; request: string; owner: string; method: InteractionMethod; status: "answered" | "cancelled" | "timeout" | "abandoned" };
  approval_request: RpcEvent & Approval & { type: "approval_request" };
  text: RpcEvent & { type: "text"; text: string };
  reasoning: RpcEvent & { type: "reasoning"; text: string };
  tool_start: RpcEvent & { type: "tool_start"; name: string; call_id: string; preview: string };
  tool_log: RpcEvent & { type: "tool_log"; line: string };
  lane: RpcEvent & { type: "lane"; lane: string; text: string };
  tool_receiving: RpcEvent & { type: "tool_receiving" };
  tool_end: RpcEvent & { type: "tool_end"; call_id: string; summary: string; is_error: boolean; durationMs: number };
  turn_end: RpcEvent & { type: "turn_end"; usage: Usage | null };
  compacted: RpcEvent & { type: "compacted"; removed: number; usage: Usage | null };
  compacting: RpcEvent & { type: "compacting" };
  compact_stalled: RpcEvent & { type: "compact_stalled"; reason: string };
  stream_recovered: RpcEvent & { type: "stream_recovered"; chars: number; error: string };
  stream_continued: RpcEvent & { type: "stream_continued"; chars: number; error: string };
  tool_results_pruned: RpcEvent & { type: "tool_results_pruned"; count: number };
  steer_unprocessed: RpcEvent & { type: "steer_unprocessed"; message: string };
  result: RpcEvent & { type: "result"; text: string; usage: Usage | null; interrupted: boolean };
  error: RpcEvent & { type: "error"; message: string };
}
export type AttachmentReference = string | { path?: string; url?: string; uri?: string };
export interface PromptInput { message: string; attachments?: AttachmentReference[]; message_id?: string; }
export interface ThreadQuery { thread?: string; session?: string; }
export interface MessageQuery extends ThreadQuery { limit?: number; before?: string; }
export interface EventQuery extends ThreadQuery { after?: number; limit?: number; }
export interface RequestMap {
  initialize: { interaction_methods?: InteractionMethod[] };
  interaction_response: { request: string } & ({ value: Json; cancelled?: false } | { cancelled: true; value?: never });
  prompt: PromptInput;
  steer: PromptInput & { task_id?: string };
  follow_up: PromptInput;
  clear_queue: {};
  abort: {};
  interrupt: {};
  get_state: {};
  get_capabilities: {};
  get_schema: {};
  get_commands: {};
  get_skills: {};
  get_plugins: {};
  run_command: { name: string; args?: string };
  reload: {};
  set_model: { model: string };
  list_models: {};
  compact: { focus?: string; instructions?: string };
  new_session: {};
  switch_session: { thread: string };
  fork: {};
  name: { name?: string | null };
  list_sessions: { limit?: number; order?: "asc" | "desc"; cwd?: string; directory?: string; search?: string };
  get_session: ThreadQuery;
  get_messages: MessageQuery;
  get_events: EventQuery;
  get_attachment: ThreadQuery & { message: string; index?: number };
  get_tree: {};
  get_last_assistant_text: {};
  approval_response: { request: string; answer?: "allow" | "allow_session" | "always" | "deny" };
  exit: {};
}
export interface ResultMap {
  initialize: { protocol: number; interaction_methods: InteractionMethod[] };
  interaction_response: { disposition: "delivered" | "dropped" };
  prompt: { disposition: "started" | "queued"; target?: "current_task"; task_id?: string; message_id?: string };
  steer: { disposition: "queued"; target: "current_task"; task_id: string; message_id?: string };
  follow_up: { disposition: "queued"; target?: "next_task"; message_id?: string };
  clear_queue: { cleared: string[] };
  abort: { running: boolean; busy?: boolean; operation?: string };
  interrupt: { running: boolean; busy?: boolean; operation?: string };
  get_state: State;
  get_capabilities: Capabilities;
  get_schema: JsonObject;
  get_commands: { commands: CommandDescriptor[] };
  get_skills: { skills: SkillDescriptor[] };
  get_plugins: { observed_at_ms: number; plugins: JsonObject[]; selection: JsonObject; configured_disabled: string[] };
  run_command: { kind: "text"; text: string } | { kind: "task"; disposition: "queued" } | { kind: "action"; action: string; done?: boolean; thinking?: string | null };
  reload: { done: true; resources_revision: number };
  set_model: { model: string | null };
  list_models: { models: JsonObject[]; default: string | null; current: string | null; aliases: JsonObject };
  compact: { done: true };
  new_session: { thread: null };
  switch_session: { thread: string };
  fork: { thread: string };
  name: { name: string | null };
  list_sessions: { sessions: JsonObject[] };
  get_session: JsonObject;
  get_messages: { thread: string | null; messages: JsonObject[]; total: number; has_more: boolean };
  get_events: { thread: string | null; events: RpcEvent[]; next: number; has_more: boolean };
  get_attachment: { thread: string; message: string; index: number; mime_type: string; size: number; base64: string; filename?: string; path?: string; url?: string };
  get_tree: { turns: JsonObject[]; active: number[] };
  get_last_assistant_text: { text: string | null };
  approval_response: { disposition: "delivered" | "dropped" };
  exit: never;
}
export class RpcError extends Error {
  constructor(message: string, code?: ErrorCode | "client_timeout", retryable?: boolean, command?: string);
  code: ErrorCode | "client_timeout"; retryable: boolean; command?: string;
}
export class RpcConnectionError extends Error {}
export class RpcProtocolError extends Error {}
export class RpcClient {
  static validateOptions(options?: ClientOptions): void;
  constructor(transport: RpcTransport, options?: ClientOptions);
  readonly closed: boolean;
  readonly session: EventMap["session"] | undefined;
  readonly failure: Error | undefined;
  onClose(listener: (error: Error) => void): () => void;
  onEvent(listener: (event: RpcEvent) => void): () => void;
  on<K extends keyof EventMap>(type: K, listener: (event: EventMap[K]) => void): () => void;
  connect(options?: RequestOptions & { interactionMethods?: InteractionMethod[] }): Promise<Capabilities>;
  request<K extends keyof RequestMap>(type: K, payload: RequestMap[K], options?: RequestOptions): Promise<ResultMap[K]>;
  getState(options?: RequestOptions): Promise<State>;
  getSchema(options?: RequestOptions): Promise<JsonObject>;
  getCommands(options?: RequestOptions): Promise<ResultMap["get_commands"]>;
  getSkills(options?: RequestOptions): Promise<ResultMap["get_skills"]>;
  getPlugins(options?: RequestOptions): Promise<ResultMap["get_plugins"]>;
  getMessages(payload?: MessageQuery, options?: RequestOptions): Promise<ResultMap["get_messages"]>;
  getEvents(payload?: EventQuery, options?: RequestOptions): Promise<ResultMap["get_events"]>;
  runCommand(name: string, args?: string, options?: RequestOptions): Promise<ResultMap["run_command"]>;
  reload(options?: RequestOptions): Promise<ResultMap["reload"]>;
  interrupt(options?: RequestOptions): Promise<ResultMap["interrupt"]>;
  dispose(): void;
}
