// 插件文案国际化：en/zh 字典 + 占位符替换。
//
// 工具描述只写使用契约；service 返回的原始错误文本不翻译。
// `webLang` 为后续 Web UI 预留，当前只导出解析能力。

import type { Lang } from "./config.js";

/** 英文完整用法（模型自学手册）。 */
const HELP_EN = `termx_cli: single CLI tool for termx sessions.

Usage:
  termx_cli help
  termx_cli local ["<cmd>"] [--name NAME] [--parent <id|path>] [-c cwd] [--env K=V]... [--runtime ID --allow-injection] [--no-tty] [--cols N] [--rows N] [--idle-timeout ms] [--force]
  termx_cli exec "<command>" [-s <id|path>] [--async] [--timeout ms] [--base64 | --file PATH]
  termx_cli run "<cmd>" [--parent <id|path>] [--tty|--no-tty] [-c cwd] [--env K=V]... [--timeout ms] [--keep]
  termx_cli read [-s <id|path>] [-n/--lines N | --diff | --grep PATTERN [--nth N] [--only-matches]] [--delay ms] [--lag ms] [--text]
  termx_cli transcript [-s <id|path>] [--limit N] [--json]
  termx_cli send "<text>" [-s <id|path>] [--enter] [--base64 | --file PATH]
  termx_cli resize [-s <id|path>] --cols N --rows N
  termx_cli signal [-s <id|path>] SIGINT|SIGTERM|SIGKILL
  termx_cli status [-s <id|path>]
  termx_cli list [--states s1,s2]
  termx_cli attach [-s <id|path>] [--view events|screen] [--since-seq N]
  termx_cli detach [-s <id|path> | --all]
  termx_cli claim [-s <id|path>] [--force]
  termx_cli release [-s <id|path>]
  termx_cli terminate [-s <id|path>] [--subtree | --all]
  termx_cli prune [--states s1,s2] [--older-than ms]

Rules:
  - Transport is a loopback TCP line-JSON connection; the first frame is hello with proto "termx/1".
  - Existing sessions are located with -s, --session <id|path> (default "default"; paths like a/b are
    nested). A 26-char ULID is treated as session_id, anything else as path. --name only names the
    new path segment on create; -n is the line count for read.
  - local creates a persistent session. Without <cmd> it starts the platform default shell. --runtime
    creates an injected session and requires --allow-injection (tty must stay on).
  - exec only works on injected sessions and waits up to exec.timeoutMs (--timeout overrides) for the
    command record. Native sessions return unsupported_in_native; use run for one-shot native
    execution. --async submits the command without waiting. Multi-command text is not merged: each
    executed command is a separate record; use transcript to collect them.
  - run is a one-shot native execution: it waits for the OS exit and returns real exit_code/signal,
    stdout/stderr (64 KiB each, truncated=true if longer), and timed_out. timeout defaults to
    120000 ms, must be 1..900000. The session is deleted afterwards unless --keep is set.
  - read modes are mutually exclusive: lines (last N lines, default 100), diff (server cursor per
    connection), or grep (one-shot, --nth/--only-matches). delay/lag are ms (0..900000); text=true
    strips ANSI, otherwise raw bytes are returned. Buffer overrun returns dropped=true with a range.
  - exec/send payload sources: inline text (default), --base64 <b64>, or --file PATH (plugin host,
    leading ~ expanded). Both decode strict UTF-8, reject NUL, strip one BOM, and do not echo content.
    exec normalizes CRLF to LF and trims outer whitespace; send writes the decoded text as-is.
  - send claims the input lease first, then writes. claim/release control the lease; only the lease
    owner may send. attach subscribes this connection to a session's events and returns seq/cursor;
    detach stops the subscription. Events are {session_id, seq, ts, type, ...}.
  - native sessions never produce command-boundary, completion, incomplete or interactive inference;
    only injected sessions provide exec/transcript and those markers.
  - Use -- before a positional that starts with "-".`;

/** 中文完整用法。 */
const HELP_ZH = `termx_cli：termx 会话的单工具 CLI。

用法：
  termx_cli help
  termx_cli local ["<cmd>"] [--name NAME] [--parent <id|path>] [-c cwd] [--env K=V]... [--runtime ID --allow-injection] [--no-tty] [--cols N] [--rows N] [--idle-timeout ms] [--force]
  termx_cli exec "<command>" [-s <id|path>] [--async] [--timeout ms] [--base64 | --file PATH]
  termx_cli run "<cmd>" [--parent <id|path>] [--tty|--no-tty] [-c cwd] [--env K=V]... [--timeout ms] [--keep]
  termx_cli read [-s <id|path>] [-n/--lines N | --diff | --grep PATTERN [--nth N] [--only-matches]] [--delay ms] [--lag ms] [--text]
  termx_cli transcript [-s <id|path>] [--limit N] [--json]
  termx_cli send "<text>" [-s <id|path>] [--enter] [--base64 | --file PATH]
  termx_cli resize [-s <id|path>] --cols N --rows N
  termx_cli signal [-s <id|path>] SIGINT|SIGTERM|SIGKILL
  termx_cli status [-s <id|path>]
  termx_cli list [--states s1,s2]
  termx_cli attach [-s <id|path>] [--view events|screen] [--since-seq N]
  termx_cli detach [-s <id|path> | --all]
  termx_cli claim [-s <id|path>] [--force]
  termx_cli release [-s <id|path>]
  termx_cli terminate [-s <id|path>] [--subtree | --all]
  termx_cli prune [--states s1,s2] [--older-than ms]

规则：
  - 传输为环回 TCP 行 JSON；首帧 hello 携带 proto "termx/1"。
  - 已存在会话用 -s, --session <id|path> 定位（默认 "default"；a/b 表示嵌套路径）。
    26 位 ULID 视为 session_id，其余视为 path。--name 只用于创建时给新 path 段命名；
    -n 是 read 的行数。
  - local 创建常驻会话；不带 <cmd> 时启动平台默认 shell。--runtime 创建注入会话，
    必须带 --allow-injection（tty 必须保持开启）。
  - exec 只适用于注入会话，最多等待 exec.timeoutMs（--timeout 覆盖）直到命令记录完成。
    原生会话返回 unsupported_in_native；一次性原生执行请用 run。--async 提交后立即返回。
    多条命令的文本不会合并：每条实际执行的命令是独立记录；用 transcript 收集。
  - run 是一次性原生执行：等待 OS 退出，返回真实 exit_code/signal、stdout/stderr
    （各 64 KiB，超限 truncated=true）与 timed_out。timeout 默认 120000 ms，范围 1..900000；
    结束后默认删除会话，--keep 才保留。
  - read 三种模式互斥：lines（最后 N 行，默认 100）、diff（连接级服务端游标）或
    grep（一次性，--nth/--only-matches）。delay/lag 单位 ms（0..900000）；--text 剥离 ANSI，
    否则返回原始字节。缓冲被覆盖时返回 dropped=true 与区间。
  - exec/send 的载荷来源：内联文本（默认）、--base64 <b64>、--file PATH（插件本机，开头的 ~
    会展开）。两者严格解码 UTF-8、拒绝 NUL、剥一个 BOM，且不回显内容。exec 把 CRLF 归一为
    LF 并去掉外沿空白；send 按解码后的文本原样写入。
  - send 先 claim 输入 lease 再写入；claim/release 控制 lease，只有 owner 能发送。
    attach 让本连接订阅该会话事件并返回 seq/cursor；detach 停止订阅。事件形如
    {session_id, seq, ts, type, ...}。
  - 原生会话不产生命令边界、完成、incomplete 或 interactive 推断；只有注入会话提供
    exec/transcript 与这些标记。
  - 以 - 开头的 positional 请放在 -- 之后。`;

/** 英文文案（键集合的唯一定义源）。 */
const en = {
  "tool.cli.desc":
    "Single CLI tool. Pass one complete command line; run `help` for subcommands and flags.",

  "cli.help": HELP_EN,

  "cli.err.unclosedQuote": "Error: unclosed quote in args",
  "cli.err.unknownCommand": "Error: unknown subcommand: {cmd}",
  "cli.err.missingCommand": "Error: command text is required",
  "cli.err.badRuntimeArgs": "Error: --runtime cannot be combined with a command",
  "cli.err.missingText": "Error: text is required",
  "cli.err.unknownFlag": "Error: unknown option: {flag}",
  "cli.err.missingValue": "Error: option requires a value: {flag}",
  "cli.err.badNumber": "Error: invalid number for {flag}: {value}",
  "cli.err.badEnv": "Error: --env must be K=V: {value}",
  "cli.err.badSignal": "Error: signal must be SIGINT, SIGTERM or SIGKILL",
  "cli.err.missingColsRows": "Error: --cols and --rows are required",
  "cli.err.badView": "Error: --view must be events or screen: {value}",
  "cli.err.allConflict": "Error: --all cannot be combined with -s",
  "cli.err.unsupportedInNative":
    "Error: exec/transcript require an injected session (create with --runtime); use run for one-shot native execution.",
  "cli.err.payloadConflict": "Error: use either --base64 or --file, not both",
  "cli.err.payloadBadBase64":
    "Error: invalid base64 payload (standard alphabet, length must be a multiple of 4)",
  "cli.err.payloadBadEncoding":
    "Error: payload is not valid UTF-8 or contains NUL (likely UTF-16/binary); save it as UTF-8",
  "cli.err.payloadFileError": "Error: cannot read file: {path}",

  "exec.async": "Command submitted in async mode; it is still running. Use read/transcript to check it.",
  "exec.timeout":
    "Command still running after {seconds}s; it was not interrupted. Command id: {command_id}. Use read/transcript to check it.",
  "exec.noOutput": "Command completed with no output.",

  "read.noOutput": "No output yet.",
  "read.dropped": "[output dropped in buffer: cursor {from}..{to}]",

  "cli.ok.detachedAll": "detached={count}",
  "cli.ok.terminatedAll": "terminated={count}",
  "cli.transcript.empty": "(no command records)",

  "err.prefix": "termx error",
  "err.autostartDisabled":
    "termx service is unavailable and service.autostart=false (configDir={dir})",
  "err.tokenMissing":
    "termx token is missing: {path} (you can provide it with TERMX_TOKEN)",
  "err.portInvalid": "termx port file is invalid: {path} ({value})",
  "err.spawnFailed": "failed to start termx-service (bin={bin}): {message}",
  "err.serviceExited":
    "termx-service exited before becoming ready (bin={bin}, {code}); no running instance could be reused",
  "err.startTimeout":
    "timed out waiting for termx-service to start (bin={bin}, configDir={dir}, logDir={log})",
  "err.endpointInvalid":
    "termx endpoint must be a loopback host:port (127.0.0.1:<port> or [::1]:<port>): {endpoint}",
} as const;

/** 文案键。 */
export type MessageKey = keyof typeof en;

/** 中文文案；必须覆盖英文全部键。 */
const zh: Record<MessageKey, string> = {
  "tool.cli.desc": "单工具 CLI。传入一条完整命令行；执行 `help` 查看子命令与参数。",

  "cli.help": HELP_ZH,

  "cli.err.unclosedQuote": "错误：args 中存在未闭合的引号",
  "cli.err.unknownCommand": "错误：未知子命令：{cmd}",
  "cli.err.missingCommand": "错误：必须提供命令文本",
  "cli.err.badRuntimeArgs": "错误：--runtime 不能与命令/参数同时使用",
  "cli.err.missingText": "错误：必须提供文本",
  "cli.err.unknownFlag": "错误：未知参数：{flag}",
  "cli.err.missingValue": "错误：参数缺少取值：{flag}",
  "cli.err.badNumber": "错误：参数 {flag} 的数字非法：{value}",
  "cli.err.badEnv": "错误：--env 必须为 K=V：{value}",
  "cli.err.badSignal": "错误：signal 只能是 SIGINT、SIGTERM 或 SIGKILL",
  "cli.err.missingColsRows": "错误：必须提供 --cols 与 --rows",
  "cli.err.badView": "错误：--view 只能是 events 或 screen：{value}",
  "cli.err.allConflict": "错误：--all 不能与 -s 同时使用",
  "cli.err.unsupportedInNative":
    "错误：exec/transcript 需要注入会话（用 --runtime 创建）；一次性原生执行请用 run。",
  "cli.err.payloadConflict": "错误：--base64 与 --file 只能二选一",
  "cli.err.payloadBadBase64":
    "错误：base64 载荷不合法（标准字母表，长度须为 4 的倍数）",
  "cli.err.payloadBadEncoding":
    "错误：载荷不是合法 UTF-8 或含 NUL（可能是 UTF-16/二进制）；请保存为 UTF-8",
  "cli.err.payloadFileError": "错误：无法读取文件：{path}",

  "exec.async": "命令已按异步模式提交，仍在运行；用 read/transcript 查看结果。",
  "exec.timeout":
    "命令运行超过 {seconds} 秒仍未结束（未中断）。command_id：{command_id}；用 read/transcript 查看。",
  "exec.noOutput": "命令已完成，没有输出。",

  "read.noOutput": "暂时没有输出。",
  "read.dropped": "[输出在缓冲中被覆盖：cursor {from}..{to}]",

  "cli.ok.detachedAll": "detached={count}",
  "cli.ok.terminatedAll": "terminated={count}",
  "cli.transcript.empty": "（无命令记录）",

  "err.prefix": "termx 错误",
  "err.autostartDisabled":
    "termx service 不可用，且 service.autostart=false（configDir={dir}）",
  "err.tokenMissing": "termx token 缺失：{path}（可通过 TERMX_TOKEN 提供）",
  "err.portInvalid": "termx 端口文件非法：{path}（{value}）",
  "err.spawnFailed": "无法启动 termx-service（bin={bin}）：{message}",
  "err.serviceExited":
    "termx-service 在就绪前退出（bin={bin}，{code}），且未找到可复用的运行中实例",
  "err.startTimeout":
    "等待 termx-service 启动超时（bin={bin}，configDir={dir}，logDir={log}）",
  "err.endpointInvalid":
    "termx endpoint 必须是环回 host:port（127.0.0.1:<port> 或 [::1]:<port>）：{endpoint}",
};

/** 翻译函数。 */
export type Translator = (
  key: MessageKey,
  vars?: Record<string, string | number>,
) => string;

/**
 * 按语言创建翻译函数。
 *
 * 未知键回退英文，再回退键名本身；占位符形式为 `{name}`。
 */
export function createI18n(lang: Lang): Translator {
  const dict = lang === "zh" ? zh : en;
  return (key, vars) => {
    const template = dict[key] ?? en[key] ?? key;
    if (!vars) return template;
    return template.replace(/\{(\w+)\}/g, (match, name: string) =>
      Object.prototype.hasOwnProperty.call(vars, name) ? String(vars[name]) : match,
    );
  };
}

/** 预留：Web UI 语言与工具语言使用同一套语言码。 */
export function resolveWebLang(lang: Lang): Lang {
  return lang === "zh" ? "zh" : "en";
}
