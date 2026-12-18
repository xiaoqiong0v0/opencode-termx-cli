// 单工具 CLI：分词、参数解析与子命令分发。
//
// 只负责把命令行映射为 termx-service 的 `termx/1` RPC（`session.*`）；
// 不解析终端渲染状态。会话一律用 `-s, --session <id|path>` 定位，默认 default；
// 创建时用 `--name` 给 path 段；`-n` 归行数。

import createLogger from "@xiaoqiong0v0/opencode-plugin-logger";
import { parseCliArgs, splitCliArgs } from "./cli-args.js";
import type { ExecConfig } from "./config.js";
import type { MessageKey, Translator } from "./i18n.js";
import { normalizeExecText, PayloadError, resolvePayload } from "./payload.js";
import type { ResolvedPayload } from "./payload.js";
import { fromB64 } from "./termx-rpc.mjs";
import type { TermxClient } from "./termx-rpc.mjs";

const log = createLogger("opencode-termx");

/** 会话默认路径段。 */
const DEFAULT_SESSION = "default";
/** PTY 默认列数。 */
const DEFAULT_COLS = 120;
/** PTY 默认行数。 */
const DEFAULT_ROWS = 30;
/** exec 首行前缀；状态字段为协议化标识，不翻译。 */
const EXEC_HEADER = "[termx exec]";
/** 允许的信号。 */
const SUPPORTED_SIGNALS = new Set(["SIGINT", "SIGTERM", "SIGKILL"]);
/** 终态集合。 */
const TERMINAL_STATES = new Set(["exited", "interrupted", "error"]);
/** ULID 形状（26 位 Crockford Base32）；用于区分 `-s` 的 id 与 path。 */
const SESSION_ID_RE = /^[0-9A-HJKMNP-TV-Z]{26}$/;
/** 允许的 attach 视图。 */
const ATTACH_VIEWS = new Set(["events", "screen"]);

/** CLI 执行上下文（只依赖需要的字段）。 */
export interface CliContext {
  sessionID: string;
}

/** 插件注入的依赖。 */
export interface CliDeps {
  t: Translator;
  client(ctx: CliContext): Promise<TermxClient>;
  /** exec 默认同步等待；0 = 异步提交。 */
  exec: ExecConfig;
}

/** 可本地化的 CLI 失败。 */
interface CliFailure {
  key: MessageKey;
  vars?: Record<string, string | number>;
}

/** 参数取值类型。 */
type FlagType = "string" | "boolean" | "list";

/** 单个参数定义。 */
interface FlagDef {
  short?: string;
  type: FlagType;
}

/** 子命令参数表。 */
type FlagSpec = Record<string, FlagDef>;

/** 解析后的参数值。 */
type FlagValues = Record<string, string | boolean | string[]>;

/** 参数解析结果。 */
type FlagsResult =
  | { ok: true; values: FlagValues; positionals: string[] }
  | { ok: false; failure: CliFailure };

/** 单个数字参数解析结果。 */
type IntResult =
  | { ok: true; value: number | undefined }
  | { ok: false; failure: CliFailure };

/** 环境变量解析结果。 */
type EnvResult =
  | { ok: true; value: Record<string, string> | undefined }
  | { ok: false; failure: CliFailure };

/** PTY 尺寸解析结果。 */
type SizeResult =
  | { ok: true; cols?: number; rows?: number }
  | { ok: false; text: string };

/** 子命令执行环境。 */
interface CommandEnv {
  client: TermxClient;
  ctx: CliContext;
  t: Translator;
  deps: CliDeps;
}

/** 子命令处理函数。 */
type Handler = (tokens: string[], env: CommandEnv) => Promise<string>;

/** `session.create` 返回的会话对象（只取 CLI 用到的字段）。 */
interface SessionInfo {
  session_id: string;
  path: string;
  state: string;
  depth?: number;
  parent?: string | null;
}

/** `session.create` / `session.attach` / `session.tree` 结果。 */
interface SessionResult {
  session: SessionInfo;
  warnings?: unknown[];
}
interface TreeResult {
  sessions: SessionInfo[];
  limits?: unknown;
}
interface AttachResult {
  session: SessionInfo;
  seq: number;
  cursor: number;
  snapshot?: unknown;
}

/** `session.read` 结果。 */
interface ReadResult {
  data: string;
  encoding: string;
  cursor: number;
  changed?: boolean;
  dropped?: boolean;
  dropped_range?: { from_cursor: number; to_cursor: number };
}

/** `session.exec` 结果。 */
interface ExecResult {
  command_id: string;
  status: string;
  output: string;
  exit_code?: number | null;
  incomplete?: boolean;
  interactive?: boolean;
  timed_out: boolean;
}

/** `session.transcript` 的单条记录与结果。 */
interface TranscriptCommand {
  command_id: string;
  command: string;
  started_at: string;
  ended_at?: string | null;
  status: string;
  output: string;
  exit_code?: number | null;
  source: string;
  incomplete?: boolean;
  interactive?: boolean;
}
interface TranscriptResult {
  commands: TranscriptCommand[];
}

/** `session.run` 结果。 */
interface RunResult {
  stdout: string;
  stderr: string;
  exit_code?: number | null;
  signal?: string | null;
  timed_out: boolean;
  truncated: boolean;
  session_id?: string;
}

/** 全部子命令名。 */
const COMMANDS = new Set([
  "help",
  "local",
  "exec",
  "run",
  "read",
  "transcript",
  "send",
  "resize",
  "signal",
  "status",
  "list",
  "attach",
  "detach",
  "claim",
  "release",
  "terminate",
  "prune",
]);

/**
 * 解析一条完整命令行并分发子命令。
 *
 * @param raw termx_cli 的 args 字符串
 * @param ctx opencode 工具上下文
 * @param deps 插件依赖（连接、文案、exec 默认值）
 * @returns 面向模型的文本输出
 */
export async function handleCliCommand(
  raw: string,
  ctx: CliContext,
  deps: CliDeps,
): Promise<string> {
  const parsed = parseCliArgs(raw);
  if (parsed.unclosedQuote) return fail(deps.t, { key: "cli.err.unclosedQuote" });

  const [cmd, ...rest] = parsed.tokens;
  if (!cmd || cmd === "help") return deps.t("cli.help");
  if (!COMMANDS.has(cmd)) {
    return fail(deps.t, { key: "cli.err.unknownCommand", vars: { cmd } });
  }

  try {
    const client = await deps.client(ctx);
    const env: CommandEnv = { client, ctx, t: deps.t, deps };
    return await HANDLERS[cmd](rest, env);
  } catch (error) {
    return fmtError(deps.t, error);
  }
}

/** 子命令分发表。 */
const HANDLERS: Record<string, Handler> = {
  local: doLocal,
  exec: doExec,
  run: doRun,
  read: doRead,
  transcript: doTranscript,
  send: doSend,
  resize: doResize,
  signal: doSignal,
  status: doStatus,
  list: doList,
  attach: doAttach,
  detach: doDetach,
  claim: doClaim,
  release: doRelease,
  terminate: doTerminate,
  prune: doPrune,
};

/** 输出本地化失败并附完整用法。 */
function fail(t: Translator, failure: CliFailure): string {
  return `${t(failure.key, failure.vars)}\n\n${t("cli.help")}`;
}

/**
 * 载荷解析错误 → 本地化失败（不回显 base64/文件内容，文件错误只回显用户给的路径）。
 * @param error 载荷解析错误
 * @param file 用户传入的 --file 值
 * @returns 可交给 fail() 的失败描述
 */
function payloadFailure(error: PayloadError, file?: string): CliFailure {
  if (error.code === "conflict") return { key: "cli.err.payloadConflict" };
  if (error.code === "base64") return { key: "cli.err.payloadBadBase64" };
  if (error.code === "decode") return { key: "cli.err.payloadBadEncoding" };
  return { key: "cli.err.payloadFileError", vars: { path: file ?? "" } };
}

/**
 * 按 --base64 / --file 解析载荷；失败时返回已本地化的错误文本。
 * 日志只记错误码与来源，绝不记录载荷内容。
 */
async function readPayload(
  positionals: string[],
  values: FlagValues,
  t: Translator,
): Promise<{ ok: true; payload: ResolvedPayload } | { ok: false; text: string }> {
  const file = textValue(values, "file");
  try {
    const payload = await resolvePayload(positionals.join(" "), {
      base64: boolValue(values, "base64"),
      file,
    });
    return { ok: true, payload };
  } catch (error) {
    if (error instanceof PayloadError) {
      log.warn("termx 载荷解析失败", error.code);
      return { ok: false, text: fail(t, payloadFailure(error, file)) };
    }
    throw error;
  }
}

/** 统一错误文本（只输出 message/code/session_id，不带原始参数）。 */
function fmtError(t: Translator, error: unknown): string {
  const err = error as { code?: string; message?: string; sessionId?: string } | undefined;
  const message = err?.message || String(error);
  const suffix = err?.sessionId ? ` (session_id=${err.sessionId})` : "";
  log.error("termx cli 错误", message);
  return `${t("err.prefix")}${err?.code ? `[${err.code}]` : ""}: ${message}${suffix}`;
}

/**
 * 解析子命令参数。
 *
 * 支持 `--flag value`、`--flag=value`、`-n value`、`--bool` 与 `--` 终止符；
 * `list` 类型可重复出现并收集为数组。
 */
function parseFlags(tokens: string[], spec: FlagSpec): FlagsResult {
  const shortToLong = new Map<string, string>();
  for (const [long, def] of Object.entries(spec)) {
    if (def.short) shortToLong.set(def.short, long);
  }

  const values: FlagValues = {};
  const positionals: string[] = [];
  let stopped = false;

  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (stopped || token === "-" || !token.startsWith("-")) {
      positionals.push(token);
      continue;
    }
    if (token === "--") {
      stopped = true;
      continue;
    }

    const consumed = consumeFlag(tokens, i, spec, shortToLong, values);
    if (!consumed.ok) return consumed;
    i = consumed.nextIndex;
  }

  return { ok: true, values, positionals };
}

/** 消费一个参数（含其取值）；返回下一个待处理下标。 */
function consumeFlag(
  tokens: string[],
  index: number,
  spec: FlagSpec,
  shortToLong: Map<string, string>,
  values: FlagValues,
): { ok: true; nextIndex: number } | { ok: false; failure: CliFailure } {
  const token = tokens[index];
  const parsed = parseFlagToken(token, shortToLong);
  if (!parsed) {
    return { ok: false, failure: { key: "cli.err.unknownFlag", vars: { flag: token } } };
  }
  const def = spec[parsed.name];
  if (!def) {
    return {
      ok: false,
      failure: { key: "cli.err.unknownFlag", vars: { flag: `--${parsed.name}` } },
    };
  }

  if (def.type === "boolean") {
    values[parsed.name] = parsed.inline === undefined ? true : parsed.inline === "true";
    return { ok: true, nextIndex: index };
  }

  let value = parsed.inline;
  let nextIndex = index;
  if (value === undefined) {
    const next = tokens[index + 1];
    if (next === undefined || (next.startsWith("-") && next !== "-")) {
      return {
        ok: false,
        failure: { key: "cli.err.missingValue", vars: { flag: `--${parsed.name}` } },
      };
    }
    value = next;
    nextIndex = index + 1;
  }

  if (def.type === "list") {
    const current = values[parsed.name];
    values[parsed.name] = Array.isArray(current) ? [...current, value] : [value];
  } else {
    values[parsed.name] = value;
  }
  return { ok: true, nextIndex };
}

/** 拆分一个参数 token；未知短参数返回 null。 */
function parseFlagToken(
  token: string,
  shortToLong: Map<string, string>,
): { name: string; inline?: string } | null {
  if (token.startsWith("--")) {
    const eq = token.indexOf("=");
    return eq >= 0
      ? { name: token.slice(2, eq), inline: token.slice(eq + 1) }
      : { name: token.slice(2) };
  }
  const long = shortToLong.get(token.slice(1));
  return long ? { name: long } : null;
}

/** 取字符串参数。 */
function textValue(values: FlagValues, key: string): string | undefined {
  const value = values[key];
  return typeof value === "string" ? value : undefined;
}

/** 取布尔参数。 */
function boolValue(values: FlagValues, key: string): boolean {
  return values[key] === true;
}

/** 取可重复参数。 */
function listValue(values: FlagValues, key: string): string[] {
  const value = values[key];
  return Array.isArray(value) ? value : [];
}

/** 读取可选整数参数。 */
function readInt(values: FlagValues, key: string): IntResult {
  const raw = textValue(values, key);
  if (raw === undefined) return { ok: true, value: undefined };
  const value = Number(raw);
  if (!Number.isInteger(value)) {
    return {
      ok: false,
      failure: { key: "cli.err.badNumber", vars: { flag: `--${key}`, value: raw } },
    };
  }
  return { ok: true, value };
}

/** 把 `K=V` 列表转为环境变量 map。 */
function envMap(items: string[]): EnvResult {
  if (!items.length) return { ok: true, value: undefined };
  const out: Record<string, string> = {};
  for (const item of items) {
    const index = item.indexOf("=");
    if (index <= 0) {
      return { ok: false, failure: { key: "cli.err.badEnv", vars: { value: item } } };
    }
    out[item.slice(0, index)] = item.slice(index + 1);
  }
  return { ok: true, value: out };
}

/** 取 `-s/--session` 参数；缺省 default。 */
function sessionOf(values: FlagValues): string {
  return textValue(values, "session") || DEFAULT_SESSION;
}

/**
 * 构造会话定位参数：ULID 形状按 `session_id`，其余按 `path`。
 *
 * 协议按 id 优先且不回退；因此不能同时传两个字段，必须二选一。
 */
function sessionTarget(values: FlagValues): Record<string, string> {
  const raw = sessionOf(values);
  return SESSION_ID_RE.test(raw) ? { session_id: raw } : { path: raw };
}

/** 构造 `parent` 定位参数；未给出返回 undefined。 */
function parentTarget(value: string | undefined): Record<string, string> | undefined {
  if (!value) return undefined;
  return SESSION_ID_RE.test(value) ? { session_id: value } : { path: value };
}

/** 解析命令行词表：单个 positional 视为整条命令字符串再分词。 */
function commandWords(positionals: string[]): { cmd: string; args: string[] } | null {
  if (!positionals.length) return null;
  const words = positionals.length === 1 ? splitCliArgs(positionals[0]) : positionals;
  if (!words.length || !words[0]) return null;
  return { cmd: words[0], args: words.slice(1) };
}

/** 平台默认 shell。 */
function defaultShell(): string {
  if (process.platform === "win32") return process.env.COMSPEC || "cmd.exe";
  return process.env.SHELL || "/bin/sh";
}

/** 解析 PTY 尺寸参数。 */
function resolveSize(values: FlagValues, t: Translator): SizeResult {
  const cols = readInt(values, "cols");
  if (!cols.ok) return { ok: false, text: fail(t, cols.failure) };
  const rows = readInt(values, "rows");
  if (!rows.ok) return { ok: false, text: fail(t, rows.failure) };
  return { ok: true, cols: cols.value, rows: rows.value };
}

/** local：创建常驻本地会话（PTY 或管道；带 runtime 即 injected）。 */
async function doLocal(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    name: { type: "string" },
    parent: { type: "string" },
    cwd: { short: "c", type: "string" },
    env: { type: "list" },
    runtime: { type: "string" },
    cols: { type: "string" },
    rows: { type: "string" },
    tty: { type: "boolean" },
    "no-tty": { type: "boolean" },
    force: { type: "boolean" },
    "idle-timeout": { type: "string" },
    "allow-injection": { type: "boolean" },
    "allow-depth": { type: "boolean" },
    "allow-resource": { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const runtimeId = textValue(parsed.values, "runtime");
  const size = resolveSize(parsed.values, env.t);
  if (!size.ok) return size.text;
  const environment = envMap(listValue(parsed.values, "env"));
  if (!environment.ok) return fail(env.t, environment.failure);
  const idle = readInt(parsed.values, "idle-timeout");
  if (!idle.ok) return fail(env.t, idle.failure);

  const words = commandWords(parsed.positionals);
  if (runtimeId && words) return fail(env.t, { key: "cli.err.badRuntimeArgs" });
  const tty = !boolValue(parsed.values, "no-tty");

  const created = await env.client.request<SessionResult>("session.create", {
    parent: parentTarget(textValue(parsed.values, "parent")),
    tty,
    runtime_id: runtimeId || undefined,
    cmd: runtimeId ? undefined : words?.cmd ?? defaultShell(),
    args: runtimeId ? undefined : words?.args ?? [],
    cwd: textValue(parsed.values, "cwd"),
    env: environment.value,
    cols: tty ? size.cols ?? DEFAULT_COLS : undefined,
    rows: tty ? size.rows ?? DEFAULT_ROWS : undefined,
    name: textValue(parsed.values, "name"),
    force: boolValue(parsed.values, "force") || undefined,
    idle_timeout: idle.value,
    allow_injection: boolValue(parsed.values, "allow-injection") || undefined,
    allow_depth: boolValue(parsed.values, "allow-depth") || undefined,
    allow_resource: boolValue(parsed.values, "allow-resource") || undefined,
  });
  return createSummary(created.session);
}

/** 创建结果摘要。 */
function createSummary(session: SessionInfo): string {
  return `session_id=${session.session_id} path=${session.path} state=${session.state}`;
}

/** 判断错误是否为 native 不支持命令级能力。 */
function unsupportedHint(t: Translator, error: unknown): string | null {
  const code = (error as { code?: string } | undefined)?.code;
  return code === "unsupported_in_native" ? t("cli.err.unsupportedInNative") : null;
}

/** exec：向已存在 injected 会话发送命令；未注入会话提示改用 run。 */
async function doExec(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    async: { type: "boolean" },
    timeout: { type: "string" },
    base64: { type: "boolean" },
    file: { type: "string" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const payload = await readPayload(parsed.positionals, parsed.values, env.t);
  if (!payload.ok) return payload.text;
  const command =
    payload.payload.source === "text"
      ? parsed.positionals.join(" ").trim()
      : normalizeExecText(payload.payload.text);
  if (!command) return fail(env.t, { key: "cli.err.missingCommand" });

  const timeout = readInt(parsed.values, "timeout");
  if (!timeout.ok) return fail(env.t, timeout.failure);
  const timeoutMs = timeout.value ?? env.deps.exec.timeoutMs;
  const target = sessionTarget(parsed.values);

  if (boolValue(parsed.values, "async") || timeoutMs <= 0) {
    await claimQuietly(env.client, target);
    await env.client.request("session.send", { ...target, text: command, enter: true });
    return env.t("exec.async");
  }

  try {
    const result = await env.client.request<ExecResult>("session.exec", {
      ...target,
      command,
      timeout: timeoutMs,
    });
    return formatExec(env.t, result, timeoutMs);
  } catch (error) {
    const hint = unsupportedHint(env.t, error);
    if (hint) return hint;
    throw error;
  }
}

/** exec 结果：超时给继续查询提示；失败附状态首行；正常只给输出。 */
function formatExec(t: Translator, result: ExecResult, timeoutMs: number): string {
  if (result.timed_out) {
    return t("exec.timeout", {
      seconds: Math.max(1, Math.round(timeoutMs / 1000)),
      command_id: result.command_id,
    });
  }
  const output = stripTrailingNewline(result.output ?? "");
  const body = output || t("exec.noOutput");
  const hasHeader =
    result.status === "error" || result.status === "interrupted" || Boolean(result.interactive);
  if (!hasHeader) return body;
  const incomplete = result.incomplete ? " incomplete=true" : "";
  const interactive = result.interactive ? " interactive=true" : "";
  return `${EXEC_HEADER} status=${result.status} exit_code=${result.exit_code ?? "unknown"}${incomplete}${interactive}\n\n${body}`;
}

/** run：一次性 native 执行，等待 OS 退出码。 */
async function doRun(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    parent: { type: "string" },
    tty: { type: "boolean" },
    "no-tty": { type: "boolean" },
    cwd: { short: "c", type: "string" },
    env: { type: "list" },
    timeout: { type: "string" },
    keep: { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const words = commandWords(parsed.positionals);
  if (!words) return fail(env.t, { key: "cli.err.missingCommand" });
  const timeout = readInt(parsed.values, "timeout");
  if (!timeout.ok) return fail(env.t, timeout.failure);
  const environment = envMap(listValue(parsed.values, "env"));
  if (!environment.ok) return fail(env.t, environment.failure);

  const tty = boolValue(parsed.values, "tty")
    ? true
    : boolValue(parsed.values, "no-tty")
      ? false
      : undefined;
  const result = await env.client.request<RunResult>("session.run", {
    parent: parentTarget(textValue(parsed.values, "parent")),
    tty,
    cmd: words.cmd,
    args: words.args,
    cwd: textValue(parsed.values, "cwd"),
    env: environment.value,
    timeout: timeout.value,
    keep: boolValue(parsed.values, "keep") || undefined,
  });
  return formatRun(env.t, result);
}

/** run 输出：成功只给 stdout；失败/信号/截断/超时给结构化 JSON。 */
function formatRun(t: Translator, result: RunResult): string {
  const stdout = fromB64(result.stdout).toString("utf8");
  const stderr = fromB64(result.stderr).toString("utf8");
  const ok = !result.timed_out && !result.truncated && !result.signal && (result.exit_code ?? 0) === 0;
  if (ok && !stderr.trim()) return stripTrailingNewline(stdout) || t("exec.noOutput");
  return JSON.stringify({
    stdout: stripTrailingNewline(stdout),
    stderr: stripTrailingNewline(stderr),
    exit_code: result.exit_code ?? null,
    signal: result.signal ?? null,
    timed_out: result.timed_out,
    truncated: result.truncated,
    session_id: result.session_id ?? null,
  });
}

/** read：按 lines / diff / grep 读取输出。 */
async function doRead(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    lines: { short: "n", type: "string" },
    diff: { type: "boolean" },
    grep: { type: "string" },
    nth: { type: "string" },
    "only-matches": { type: "boolean" },
    delay: { type: "string" },
    lag: { type: "string" },
    text: { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const lines = readInt(parsed.values, "lines");
  if (!lines.ok) return fail(env.t, lines.failure);
  const nth = readInt(parsed.values, "nth");
  if (!nth.ok) return fail(env.t, nth.failure);
  const delay = readInt(parsed.values, "delay");
  if (!delay.ok) return fail(env.t, delay.failure);
  const lag = readInt(parsed.values, "lag");
  if (!lag.ok) return fail(env.t, lag.failure);

  const params: Record<string, unknown> = { ...sessionTarget(parsed.values) };
  if (lines.value !== undefined) params.lines = lines.value;
  if (boolValue(parsed.values, "diff")) params.diff = true;
  const grep = textValue(parsed.values, "grep");
  if (grep !== undefined) params.grep = grep;
  if (nth.value !== undefined) params.nth = nth.value;
  if (boolValue(parsed.values, "only-matches")) params.only_matches = true;
  if (delay.value !== undefined) params.delay = delay.value;
  if (lag.value !== undefined) params.lag = lag.value;
  if (boolValue(parsed.values, "text")) params.text = true;

  const result = await env.client.request<ReadResult>("session.read", params);
  return formatRead(env.t, result);
}

/** read 响应转文本；base64 默认按原始字节解码，text 模式已是 utf8。 */
function formatRead(t: Translator, result: ReadResult): string {
  const text =
    result.encoding === "base64" ? fromB64(result.data).toString("utf8") : result.data ?? "";
  const body = stripTrailingNewline(text);
  const dropped = result.dropped
    ? `${t("read.dropped", {
        from: result.dropped_range?.from_cursor ?? "?",
        to: result.dropped_range?.to_cursor ?? "?",
      })}\n`
    : "";
  const output = `${dropped}${body}`;
  return output || t("read.noOutput");
}

/** transcript：读取 injected 会话的命令记录。 */
async function doTranscript(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    limit: { type: "string" },
    json: { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const limit = readInt(parsed.values, "limit");
  if (!limit.ok) return fail(env.t, limit.failure);

  try {
    const result = await env.client.request<TranscriptResult>("session.transcript", {
      ...sessionTarget(parsed.values),
      limit: limit.value,
    });
    if (boolValue(parsed.values, "json")) return JSON.stringify(result);
    return formatTranscript(env.t, result);
  } catch (error) {
    const hint = unsupportedHint(env.t, error);
    if (hint) return hint;
    throw error;
  }
}

/** transcript 文本布局。 */
function formatTranscript(t: Translator, result: TranscriptResult): string {
  const commands = result.commands || [];
  if (!commands.length) return t("cli.transcript.empty");
  return commands
    .map((command) => {
      const started = clockOf(command.started_at);
      const ended = command.ended_at ? clockOf(command.ended_at) : "…";
      const flags = [
        command.status || "unknown",
        command.incomplete ? "incomplete" : "",
        command.interactive ? "interactive" : "",
      ]
        .filter(Boolean)
        .join(" ");
      const output = command.output ? `\n${command.output}` : "";
      return `${started} → ${ended} [${flags}]\n${command.command}${output}`;
    })
    .join("\n\n");
}

/** send：先 claim，再写入文本。 */
async function doSend(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    enter: { type: "boolean" },
    base64: { type: "boolean" },
    file: { type: "string" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const payload = await readPayload(parsed.positionals, parsed.values, env.t);
  if (!payload.ok) return payload.text;
  if (!payload.payload.text) return fail(env.t, { key: "cli.err.missingText" });

  const target = sessionTarget(parsed.values);
  await claimQuietly(env.client, target);
  await env.client.request("session.send", {
    ...target,
    text: payload.payload.text,
    enter: boolValue(parsed.values, "enter"),
  });
  return "ok";
}

/** resize：调整 PTY 尺寸。 */
async function doResize(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    cols: { type: "string" },
    rows: { type: "string" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const cols = readInt(parsed.values, "cols");
  if (!cols.ok) return fail(env.t, cols.failure);
  const rows = readInt(parsed.values, "rows");
  if (!rows.ok) return fail(env.t, rows.failure);
  if (cols.value === undefined || rows.value === undefined) {
    return fail(env.t, { key: "cli.err.missingColsRows" });
  }
  return JSON.stringify(
    await env.client.request("session.resize", {
      ...sessionTarget(parsed.values),
      cols: cols.value,
      rows: rows.value,
    }),
  );
}

/** signal：发送信号。 */
async function doSignal(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, { session: { short: "s", type: "string" } });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const signal = parsed.positionals[0];
  if (!signal || !SUPPORTED_SIGNALS.has(signal)) {
    return fail(env.t, { key: "cli.err.badSignal" });
  }
  return JSON.stringify(
    await env.client.request("session.signal", { ...sessionTarget(parsed.values), signal }),
  );
}

/** status：会话状态快照。 */
async function doStatus(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, { session: { short: "s", type: "string" } });
  if (!parsed.ok) return fail(env.t, parsed.failure);
  return JSON.stringify(
    await env.client.request("session.status", sessionTarget(parsed.values)),
  );
}

/** list：会话树摘要（无独立 list RPC）。 */
async function doList(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, { states: { type: "string" } });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const states = splitCsv(textValue(parsed.values, "states"));
  return JSON.stringify(
    await env.client.request<TreeResult>("session.tree", {
      states: states.length ? states : undefined,
    }),
  );
}

/** attach：附着并返回快照/游标。 */
async function doAttach(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    view: { type: "string" },
    "since-seq": { type: "string" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const view = textValue(parsed.values, "view");
  if (view !== undefined && !ATTACH_VIEWS.has(view)) {
    return fail(env.t, { key: "cli.err.badView", vars: { value: view } });
  }
  const since = readInt(parsed.values, "since-seq");
  if (!since.ok) return fail(env.t, since.failure);

  return JSON.stringify(
    await env.client.request<AttachResult>("session.attach", {
      ...sessionTarget(parsed.values),
      view,
      since_seq: since.value,
    }),
  );
}

/** detach：断开本连接对该会话的订阅；`--all` 遍历会话树。 */
async function doDetach(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    all: { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  if (!boolValue(parsed.values, "all")) {
    return JSON.stringify(
      await env.client.request("session.detach", sessionTarget(parsed.values)),
    );
  }
  if (textValue(parsed.values, "session") !== undefined) {
    return fail(env.t, { key: "cli.err.allConflict" });
  }
  const tree = await env.client.request<TreeResult>("session.tree", {});
  for (const session of tree.sessions || []) {
    await env.client.request("session.detach", { session_id: session.session_id });
  }
  return env.t("cli.ok.detachedAll", { count: (tree.sessions || []).length });
}

/** claim：取得输入 lease。 */
async function doClaim(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    force: { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);
  return JSON.stringify(
    await env.client.request("session.claim", {
      ...sessionTarget(parsed.values),
      force: boolValue(parsed.values, "force") || undefined,
    }),
  );
}

/** release：释放输入 lease。 */
async function doRelease(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, { session: { short: "s", type: "string" } });
  if (!parsed.ok) return fail(env.t, parsed.failure);
  return JSON.stringify(
    await env.client.request("session.release", sessionTarget(parsed.values)),
  );
}

/** terminate：终止会话；`--all` 终止全部非终态会话。 */
async function doTerminate(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    session: { short: "s", type: "string" },
    subtree: { type: "boolean" },
    all: { type: "boolean" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const subtree = boolValue(parsed.values, "subtree") || undefined;
  if (!boolValue(parsed.values, "all")) {
    return JSON.stringify(
      await env.client.request("session.terminate", {
        ...sessionTarget(parsed.values),
        subtree,
      }),
    );
  }
  if (textValue(parsed.values, "session") !== undefined) {
    return fail(env.t, { key: "cli.err.allConflict" });
  }
  const tree = await env.client.request<TreeResult>("session.tree", {});
  const alive = (tree.sessions || []).filter((session) => !TERMINAL_STATES.has(session.state));
  for (const session of alive) {
    await env.client.request("session.terminate", {
      session_id: session.session_id,
      subtree,
    });
  }
  return env.t("cli.ok.terminatedAll", { count: alive.length });
}

/** prune：清理终态会话。 */
async function doPrune(tokens: string[], env: CommandEnv): Promise<string> {
  const parsed = parseFlags(tokens, {
    states: { type: "string" },
    "older-than": { type: "string" },
  });
  if (!parsed.ok) return fail(env.t, parsed.failure);

  const olderThan = readInt(parsed.values, "older-than");
  if (!olderThan.ok) return fail(env.t, olderThan.failure);
  const states = splitCsv(textValue(parsed.values, "states"));
  return JSON.stringify(
    await env.client.request("session.prune", {
      states: states.length ? states : undefined,
      older_than: olderThan.value,
    }),
  );
}

/** 逗号分隔值转数组（去空、去重）。 */
function splitCsv(value: string | undefined): string[] {
  if (!value) return [];
  return [...new Set(value.split(",").map((part) => part.trim()).filter(Boolean))];
}

/** claim 失败不阻断后续调用（可能已持有 lease 或交由 RPC 报明确错误）。 */
async function claimQuietly(
  client: TermxClient,
  target: Record<string, string>,
): Promise<void> {
  try {
    await client.request("session.claim", { ...target, force: false });
  } catch {
    // 已在其它 owner 或会话已终态时，交给 send 返回明确错误。
  }
}

/** 从 RFC3339 时间取 `HH:MM:SS`；格式异常时原样返回。 */
function clockOf(timestamp: string): string {
  const match = /T(\d\d:\d\d:\d\d)/.exec(timestamp || "");
  return match ? match[1] : timestamp || "";
}

/** 去掉末尾一个换行（兼容 CRLF），避免结果前出现空行。 */
function stripTrailingNewline(text: string): string {
  if (text.endsWith("\r\n")) return text.slice(0, -2);
  if (text.endsWith("\n")) return text.slice(0, -1);
  return text;
}
