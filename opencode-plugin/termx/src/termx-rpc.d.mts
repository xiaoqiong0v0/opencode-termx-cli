// `termx-rpc.mjs` 的类型声明（供 TypeScript 插件源码使用）。
export type TermxEvent = {
  type: string;
  session_id: string;
  seq: number;
  ts: string;
  [key: string]: unknown;
};

export type TermxConnection = {
  /** 环回 endpoint，形如 `127.0.0.1:<port>` 或 `[::1]:<port>`。 */
  endpoint: string;
  token: string;
};

export type TermxClientOptions = {
  endpoint: string;
  token: string;
  client?: string;
  timeoutMs?: number;
};

export type TermxConnectionOptions = TermxClientOptions & {
  /** 仅用于连接缓存键：同一 opencode 会话复用一条连接。 */
  opencodeSessionId?: string;
};

/** 归一并校验环回 endpoint；非法时抛错。 */
export function normalizeEndpoint(endpoint: string): string;

/** 从显式配置目录读取 endpoint/token（token 可由 TERMX_TOKEN 覆盖）。 */
export function discoverFrom(configDir: string, tokenFile?: string): TermxConnection;

/** 用显式 endpoint/token 建立连接并完成 hello。 */
export function connectWith(options: TermxConnectionOptions): Promise<TermxClient>;

/** TCP 行 JSON RPC 客户端。 */
export class TermxClient {
  constructor(socket: unknown);
  static connect(options: TermxClientOptions): Promise<TermxClient>;
  readonly closed: boolean;
  request<T = unknown>(method: string, params?: unknown, timeoutMs?: number): Promise<T>;
  onEvent(handler: (event: TermxEvent) => void): () => void;
  waitEvent(predicate: (event: TermxEvent) => boolean, timeoutMs?: number): Promise<TermxEvent>;
  close(): void;
}

/** 按 endpoint + token + opencode sessionID 复用进程内连接。 */
export function getClient(connection: TermxConnectionOptions): Promise<TermxClient>;
/** 关闭所有缓存连接。 */
export function closeAllClients(): void;
export function fromB64(data?: string): Buffer;

export const PROTOCOL: string;
