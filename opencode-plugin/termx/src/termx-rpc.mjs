// termx 客户端传输层（纯 Node，无 opencode 依赖，便于单独自测）。
//
// 线协议：TCP 127.0.0.1:<port>，每行一个 JSON；首帧 hello{proto:"termx/1",token,client}，
// 之后 request{id,method,params} / response{id,ok,result|error} / event{type,session_id,seq,...}。
//
// 本模块不推导平台默认配置目录：调用方必须显式给出 configDir 或 endpoint/token。

import { existsSync, readFileSync } from "node:fs";
import net from "node:net";
import { join } from "node:path";

/** 主协议标识。 */
export const PROTOCOL = "termx/1";
/** hello 与请求的默认超时（毫秒）。 */
const DEFAULT_TIMEOUT_MS = 10_000;

/**
 * 把 `host:port` 归一为可连接的环回 endpoint。
 *
 * 只接受 `127.0.0.1:<port>` 与 `[::1]:<port>`；不接受 `localhost`（避免 DNS）
 * 或任何外部主机，防止把 token 发往非本机地址。
 *
 * @param {string} endpoint
 * @returns {string} 归一后的 endpoint
 */
export function normalizeEndpoint(endpoint) {
  if (typeof endpoint !== "string" || !endpoint.trim()) {
    throw new Error("termx endpoint 不能为空");
  }
  const text = endpoint.trim();
  let host;
  let portText;
  const bracket = /^\[([^\]]+)\]:(\d+)$/.exec(text);
  if (bracket) {
    host = bracket[1];
    portText = bracket[2];
  } else {
    const index = text.lastIndexOf(":");
    if (index <= 0 || index === text.length - 1) {
      throw new Error(`termx endpoint 必须是 host:port：${endpoint}`);
    }
    host = text.slice(0, index);
    portText = text.slice(index + 1);
    if (host.includes(":")) {
      throw new Error(`IPv6 endpoint 必须加方括号：${endpoint}`);
    }
  }
  if (host !== "127.0.0.1" && host !== "::1") {
    throw new Error(`termx endpoint 必须是环回地址：${endpoint}`);
  }
  const port = Number(portText);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`termx endpoint 端口非法：${endpoint}`);
  }
  return host === "::1" ? `[::1]:${port}` : `127.0.0.1:${port}`;
}

/**
 * 从显式配置目录读取 endpoint/token。
 * token 优先级：TERMX_TOKEN > token 文件。
 *
 * @param {string} configDir token/port 文件所在目录
 * @param {string} [tokenFile] 自定义 token 文件（默认 `<configDir>/token`）
 * @returns {{ endpoint: string, token: string }}
 */
export function discoverFrom(configDir, tokenFile) {
  if (!configDir) throw new Error("termx 配置目录不能为空");
  const portFile = join(configDir, "port");
  if (!existsSync(portFile)) {
    throw new Error(`termx service 未运行：找不到 ${portFile}`);
  }
  const port = Number(readFileSync(portFile, "utf8").trim());
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`termx port 文件非法：${portFile}`);
  }
  const file = tokenFile || join(configDir, "token");
  const token = (process.env.TERMX_TOKEN || "").trim() || readTokenFile(file);
  if (!token) throw new Error(`termx token 缺失：${file}`);
  return { endpoint: `127.0.0.1:${port}`, token };
}

/** 读取 token 文件；不存在或为空返回空串。 */
function readTokenFile(file) {
  if (!existsSync(file)) return "";
  return readFileSync(file, "utf8").trim();
}

/**
 * 用显式 endpoint/token 建立连接（含 hello 握手）。
 *
 * @param {{ endpoint: string, token: string, client?: string, timeoutMs?: number, opencodeSessionId?: string }} options
 * @returns {Promise<TermxClient>}
 */
export async function connectWith({
  endpoint,
  token,
  client = "opencode-termx-plugin",
  timeoutMs = DEFAULT_TIMEOUT_MS,
}) {
  if (!endpoint) throw new Error("termx endpoint 不能为空");
  if (!token) throw new Error("termx token 不能为空");
  return TermxClient.connect({ endpoint, token, client, timeoutMs });
}

/** 极简 RPC 客户端：TCP 行 JSON + hello + 请求/响应配对 + 事件回调。 */
export class TermxClient {
  #socket;
  #buffer = "";
  #pending = new Map();
  #handlers = new Set();
  #nextId = 0;
  #closed = false;

  constructor(socket) {
    this.#socket = socket;
    socket.setEncoding("utf8");
    socket.on("data", (chunk) => this.#onData(chunk));
    socket.on("close", () => {
      if (!this.#closed) this.#failAll(makeError("termx 连接已关闭", "service_lost"));
    });
    socket.on("error", (error) => {
      this.#failAll(makeError(`termx 连接错误：${error.message}`, "service_lost"));
    });
  }

  /** 连接并完成 hello 握手。 */
  static async connect({
    endpoint,
    token,
    client = "opencode-termx-plugin",
    timeoutMs = DEFAULT_TIMEOUT_MS,
  }) {
    if (!token) throw new Error("termx token 不能为空");
    const normalized = normalizeEndpoint(endpoint);
    const { host, port } = splitEndpoint(normalized);
    const socket = net.createConnection({ host, port });
    socket.setNoDelay(true);
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        socket.destroy();
        reject(new Error(`连接超时：${normalized}`));
      }, timeoutMs);
      const onConnect = () => {
        clearTimeout(timer);
        socket.off("error", onError);
        resolve();
      };
      const onError = (error) => {
        clearTimeout(timer);
        socket.off("connect", onConnect);
        reject(new Error(`连接失败：${normalized}: ${error.message}`));
      };
      socket.once("connect", onConnect);
      socket.once("error", onError);
    });

    const clientHandle = new TermxClient(socket);
    try {
      await clientHandle.request("hello", { proto: PROTOCOL, token, client }, timeoutMs);
    } catch (error) {
      clientHandle.close();
      throw error;
    }
    return clientHandle;
  }

  /** 连接是否已关闭。 */
  get closed() {
    return this.#closed;
  }

  /**
   * 发起 RPC。
   * @param {string} method
   * @param {any} params
   * @param {number} timeoutMs
   */
  request(method, params, timeoutMs = 30_000) {
    if (this.#closed) return Promise.reject(makeError("termx 连接已关闭", "service_lost"));
    const id = `p-${++this.#nextId}-${Date.now()}`;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new Error(`termx 请求超时：${method}`));
      }, timeoutMs);
      this.#pending.set(id, { resolve, reject, timer });
      try {
        this.#socket.write(`${JSON.stringify({ id, method, params })}\n`);
      } catch (error) {
        clearTimeout(timer);
        this.#pending.delete(id);
        reject(error instanceof Error ? error : new Error(String(error)));
      }
    });
  }

  /** 订阅事件（返回取消函数）。 */
  onEvent(handler) {
    this.#handlers.add(handler);
    return () => this.#handlers.delete(handler);
  }

  /** 等待满足条件的首个事件。 */
  waitEvent(predicate, timeoutMs = 30_000) {
    return new Promise((resolve, reject) => {
      let timer;
      const off = this.onEvent((event) => {
        if (!predicate(event)) return;
        clearTimeout(timer);
        off();
        resolve(event);
      });
      timer = setTimeout(() => {
        off();
        reject(new Error("termx 等待事件超时"));
      }, timeoutMs);
    });
  }

  close() {
    if (this.#closed) return;
    this.#closed = true;
    this.#rejectPending(makeError("termx 连接已关闭", "service_lost"));
    try {
      this.#socket.destroy();
    } catch {
      // 忽略关闭错误。
    }
  }

  /** 追加并切分换行帧。 */
  #onData(chunk) {
    this.#buffer += chunk;
    for (;;) {
      const index = this.#buffer.indexOf("\n");
      if (index < 0) return;
      const line = this.#buffer.slice(0, index).replace(/\r$/, "");
      this.#buffer = this.#buffer.slice(index + 1);
      if (line) this.#dispatch(line);
    }
  }

  /** 单帧分发：有 id 为响应（含 `id:""` 连接级错误），有 type 为事件。 */
  #dispatch(text) {
    let message;
    try {
      message = JSON.parse(text);
    } catch {
      return;
    }
    if (message && typeof message.id === "string") {
      this.#onResponse(message);
      return;
    }
    if (message && typeof message.type === "string") {
      for (const handler of this.#handlers) {
        try {
          handler(message);
        } catch {
          // 单个处理器失败不影响其它。
        }
      }
    }
  }

  /** 响应配对；`id:""` 表示连接级错误，直接关闭。 */
  #onResponse(message) {
    if (message.id === "") {
      this.#failAll(errorFrom(message.error));
      return;
    }
    const pending = this.#pending.get(message.id);
    if (!pending) return;
    this.#pending.delete(message.id);
    clearTimeout(pending.timer);
    if (message.ok) {
      pending.resolve(message.result);
    } else {
      pending.reject(errorFrom(message.error));
    }
  }

  #failAll(error) {
    if (!this.#closed) {
      this.#closed = true;
      this.#rejectPending(error);
      try {
        this.#socket.destroy();
      } catch {
        // 忽略关闭错误。
      }
    }
  }

  #rejectPending(error) {
    for (const [, pending] of this.#pending) {
      clearTimeout(pending.timer);
      pending.reject(error);
    }
    this.#pending.clear();
  }
}

/** 从协议 error 对象构造 Error（保留 code/retryable/session_id）。 */
function errorFrom(error) {
  const message = error?.message || "termx 错误";
  const result = makeError(message, error?.code);
  result.retryable = error?.retryable;
  if (error?.session_id) result.sessionId = error.session_id;
  return result;
}

/** 构造可携带 code 的 Error。 */
function makeError(message, code) {
  const error = new Error(message);
  if (code) error.code = code;
  return error;
}

/** 拆分归一后的 endpoint。 */
function splitEndpoint(endpoint) {
  const bracket = /^\[([^\]]+)\]:(\d+)$/.exec(endpoint);
  if (bracket) return { host: bracket[1], port: Number(bracket[2]) };
  const index = endpoint.lastIndexOf(":");
  return { host: endpoint.slice(0, index), port: Number(endpoint.slice(index + 1)) };
}

/**
 * 进程内连接缓存：按 endpoint + token + opencode sessionID 复用。
 *
 * 连接是纯传输通道，不携带身份、不参与保活；lease 属于连接，因此按
 * opencode 会话分开能避免多个会话互相抢占输入权。token 只用于键名比较，
 * 不写日志、不外泄。
 *
 * @param {{ endpoint: string, token: string, client?: string, timeoutMs?: number, opencodeSessionId?: string }} connection
 * @returns {Promise<TermxClient>}
 */
const clients = new Map();
export async function getClient(connection) {
  if (!connection?.endpoint || !connection?.token) {
    throw new Error("termx 连接缺少 endpoint/token");
  }
  const endpoint = normalizeEndpoint(connection.endpoint);
  const key = [endpoint, connection.token, connection.opencodeSessionId || ""].join("\n");
  const hit = clients.get(key);
  if (hit && !hit.closed) return hit;

  const created = await connectWith({ ...connection, endpoint });
  clients.set(key, created);
  return created;
}

/** 关闭所有缓存连接（插件 dispose / 测试清理）。 */
export function closeAllClients() {
  for (const client of clients.values()) client.close();
  clients.clear();
}

/** base64 解码为 Buffer。 */
export function fromB64(s) {
  return Buffer.from(s || "", "base64");
}
