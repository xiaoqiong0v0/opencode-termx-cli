// Start-Process 后台隔离参数矩阵 e2e：对 termx-service + termx-pwsh 验证
// Windows 与 Linux/Unix 两套平台矩阵：
// - Windows：内置别名/直接调用的 relay child 改写、公共参数官方别名、自定义
//   alias/function 不接管、-NoNewWindow:$false、无 -Wait 以 gate 夹具验证后台
//   child 隔离（父先返回且原命令保持、稍后输出留在 child）、动态开关 / 复杂语句
//   显式降级、PassThru 降级、单边重定向与 -WindowStyle 冲突。
// - Unix/Linux：非排除形式（无需 -NoNewWindow）一律改写为 relay child；-Wait 等
//   child 终态、无 -Wait / -Wait:$false 以 gate 夹具走 --background、两路输出
//   重定向不接管、单边重定向仍改写并隔离未重定向流、PassThru 显式降级、WhatIf
//   不接管、-Verb / -WindowStyle 交给 PowerShell 原生报错、自定义 alias/function
//   与 broken alias 不误认、-NoNewWindow:$false 仍按 Unix 继承分支改写。
//
// 注意：marker 放在临时文件内容里而非命令行，避免终端回显/折行造成假阳性。
// 按平台组织用例：非当前平台的用例逐条输出 skip，不打印 ok（不得把未运行的
// 断言显示为通过）；跳过不影响当前平台断言的退出码。
// 用法：node scripts/e2e/start-process-e2e.mjs <config-dir>
// 说明：<config-dir> 为 termx-service 的配置目录（含 port/token），由
// run-termx-e2e.ps1（Windows）或 run-termx-e2e-linux.sh（WSL/Linux）驱动
//（启动 service → 传入 config 目录 → 收集退出码）。
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

import { handleCliCommand } from "../../opencode-plugin/termx/dist/cli.js";
import { createI18n } from "../../opencode-plugin/termx/dist/i18n.js";
import { discoverFrom, getClient } from "../../opencode-plugin/termx/dist/termx-rpc.mjs";

const configDir = process.argv[2];
if (!configDir) {
  console.error("用法: node scripts/e2e/start-process-e2e.mjs <config-dir>");
  process.exit(2);
}
const ctx = { sessionID: `start-process-e2e-${Date.now()}`, ask: async () => {} };
const t = createI18n("en");
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const isWindows = process.platform === "win32";
if (!isWindows && process.platform !== "linux") {
  console.log(
    `skip start-process-e2e: unsupported platform ${process.platform} (Windows/Linux only) / 非 Windows/Linux，未运行断言`,
  );
  process.exit(0);
}
const STATIC_WARNING_ZH = "Start-Process语句无法静态隔离";
const STATIC_WARNING_EN = "Start-Processinvocationcannotbeisolatedstatically";
const SESSION_STATES = new Set(["created", "running", "waiting_input", "exited", "interrupted", "error"]);

/** 把值安全地放进 sh 单引号字面量。 */
function shQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

/** 把值包成 PowerShell 单引号字面量（内部单引号加倍）。 */
function psQuote(value) {
  return `'${String(value).replace(/'/g, "''")}'`;
}

/**
 * 把 shell 命令编码成 Start-Process -ArgumentList 的一个元素：
 * 外层双引号让 .NET 参数解析把整条命令还原为单个 argv，内部双引号转义。
 */
function unixArg(command) {
  return `"${String(command).replace(/"/g, '\\"')}"`;
}

/** 构造 Unix `/bin/sh -c <command>` 的 Start-Process 行（可追加参数）。 */
function unixShCommand(command, extra = "") {
  return `Start-Process /bin/sh -ArgumentList ${psQuote("-c")},${psQuote(unixArg(command))}${extra ? ` ${extra}` : ""}`;
}

/** 构造 Unix `/bin/sh <script>` 的 Start-Process 行（可追加参数）。 */
function unixScriptLine(script, extra = "") {
  return `Start-Process /bin/sh -ArgumentList ${psQuote(unixArg(script))}${extra ? ` ${extra}` : ""}`;
}

/** Unix marker 文件读取命令（marker 只在文件内容里）。 */
function unixCatCommand(file) {
  return `cat "${file}"`;
}

/**
 * 创建 gate 夹具：脚本等待 gate 文件出现后才输出 marker。
 * command 行只包含脚本路径（含唯一 id），marker 只存在脚本内容里。
 * Windows 用 .cmd + ping 轮询；Unix 用 /bin/sh + sleep 轮询。
 */
function gateFixture(label) {
  fixtureSeq += 1;
  const id = `${stamp}-${label}-${fixtureSeq}`;
  const marker = `SP_${label.toUpperCase()}_${stamp}_${fixtureSeq}`;
  const script = path.join(configDir, `gate-${id}${isWindows ? ".cmd" : ".sh"}`);
  const gate = path.join(configDir, `gate-${id}.go`);
  fs.rmSync(gate, { force: true });
  fs.writeFileSync(
    script,
    isWindows
      ? `@echo off\r\n:wait\r\nif exist "${gate}" goto done\r\nping -n 2 127.0.0.1 >nul\r\ngoto wait\r\n:done\r\necho ${marker}\r\n`
      : `#!/bin/sh\nwhile [ ! -f ${shQuote(gate)} ]; do sleep 0.05; done\nprintf '%s\\n' ${shQuote(marker)}\n`,
    "utf8",
  );
  tempFiles.push(script, gate);
  return { id, marker, script, gate };
}

/** 轮询直到判定成立；超时抛出带最后值的错误，不依赖固定 sleep。 */
async function waitUntil(fn, done, label, timeoutMs = 25_000) {
  const deadline = Date.now() + timeoutMs;
  let value;
  while (Date.now() < deadline) {
    value = await fn();
    if (done(value)) return value;
    await sleep(200);
  }
  const last = typeof value === "string" ? value.slice(0, 300) : JSON.stringify(value)?.slice(0, 400);
  throw new Error(`${label} did not settle within ${timeoutMs}ms (last=${last})`);
}

/** 轮询直到文件内容包含指定文本；超时抛出带标签错误。 */
async function waitFileContains(filePath, text, label, timeoutMs = 25_000) {
  await waitUntil(
    () => fs.existsSync(filePath) && fs.readFileSync(filePath, "utf8").includes(text),
    (ok) => ok === true,
    label,
    timeoutMs,
  );
}

/** 等待 termx-pwsh 进入可交互状态（启动约 6-10s）。 */
async function waitInteractive(run, name, limitMs = 30_000) {
  const deadline = Date.now() + limitMs;
  while (Date.now() < deadline) {
    const status = JSON.parse(await run(`status -s ${name}`));
    if (status.state === "waiting_input") return true;
    await sleep(500);
  }
  return false;
}

/** 用单行命令预热，失败重试；返回是否成功。 */
async function warmup(run, name, attempts = 4) {
  for (let i = 0; i < attempts; i++) {
    const out = await run(`exec "Write-Output 'warmup-ok'" -s ${name} --timeout 15000`);
    if (out.trim() === "warmup-ok") return true;
    await sleep(2000);
  }
  return false;
}

/**
 * 归一控制台折行/空白：只移除空白与换行，不删除真实重复字符。
 */
function compactTerminalText(text) {
  return String(text).replace(/\s+/g, "");
}

/**
 * 折叠连续重复字符，仅作折行边界字符重复的兜底比较；
 * 精确比较优先，避免把真实重复字符误当一致。
 */
function collapseRepeatedChars(text) {
  return text.replace(/(.)\1+/g, "$1");
}

/** 统计宿主一次性告警前缀出现次数（命令前后对比是否新增宿主降级告警）。 */
function countHostWarnings(text) {
  return (compactTerminalText(text).match(/termx:/g) || []).length;
}

const connection = discoverFrom(configDir);
const client = await getClient({
  ...connection,
  client: "start-process-e2e",
  rootSessionId: ctx.sessionID,
});
const deps = {
  t,
  cursors: new Map(),
  exec: { timeoutMs: 15_000, pollMs: 200 },
  client: async () => client,
};
const run = (line) => handleCliCommand(line, ctx, deps);
const name = `sproc-${Date.now()}`;
const stamp = `${Date.now()}_${Math.random().toString(16).slice(2, 8)}`;
const tempFiles = [];
let fixtureSeq = 0;
let failures = 0;

/** 运行一条断言并记录结果；非当前平台用例明确输出 skip，不打印 ok。 */
async function check(label, fn, { platform = null } = {}) {
  if (platform && process.platform !== platform) {
    console.log(`skip ${label} (${platform === "win32" ? "Windows" : "Linux"} only)`);
    return;
  }
  try {
    await fn();
    console.log(`ok   ${label}`);
  } catch (error) {
    failures += 1;
    console.error(`FAIL ${label}: ${error instanceof Error ? error.message : error}`);
  }
}

/** Windows 专用断言（非 Windows 输出 skip）。 */
const winCheck = (label, fn) => check(label, fn, { platform: "win32" });
/** Linux/Unix 专用断言（非 Linux 输出 skip）。 */
const linuxCheck = (label, fn) => check(label, fn, { platform: "linux" });

/**
 * 创建 marker 夹具：marker 只存在于文件内容，命令行只出现文件路径。
 * 输出的 marker 不会来自命令回显；tag 为唯一文件路径片段，可用于定位记录。
 */
function markerFixture(label) {
  fixtureSeq += 1;
  const id = `${stamp}-${label}-${fixtureSeq}`;
  const marker = `SP_${label.toUpperCase()}_${stamp}_${fixtureSeq}`;
  const file = path.join(configDir, `fixture-${id}.txt`);
  fs.writeFileSync(file, isWindows ? `${marker}\r\n` : `${marker}\n`, "utf8");
  tempFiles.push(file);
  return { id, marker, file };
}

/** 发送一行文本到宿主会话（base64 载荷避免引号/转义歧义）。 */
async function sendLine(hostName, line) {
  const encoded = Buffer.from(line, "utf8").toString("base64");
  const result = await run(`send -s ${hostName} --base64 ${encoded} --enter`);
  assert.equal(result.trim(), "ok", `send failed: ${result}`);
}

/** 读取会话树会话列表。 */
async function getTree() {
  const parsed = JSON.parse(await run("list"));
  return parsed.sessions || [];
}

/** 宿主当前会话 id（按 path 定位创建时的 --name）。 */
async function hostSessionId(hostName) {
  const sessions = await waitUntil(
    () => getTree(),
    (list) => list.some((session) => session.path === hostName),
    "host session in tree",
  );
  return sessions.find((session) => session.path === hostName).session_id;
}

/** 获取宿主当前子会话 id 集合。 */
async function childIds(hostSid) {
  const sessions = await getTree();
  return new Set(sessions.filter((session) => session.parent === hostSid).map((s) => s.session_id));
}

/** 等待宿主下出现不在快照内的新 child 会话。 */
async function waitNewChild(hostSid, beforeIds) {
  const sessions = await waitUntil(
    () => getTree(),
    (list) => list.some((session) => session.parent === hostSid && !beforeIds.has(session.session_id)),
    "new child session",
  );
  return sessions.find((session) => session.parent === hostSid && !beforeIds.has(session.session_id));
}

/** 等待宿主 transcript 中出现匹配文本且已结束、可选满足额外条件的命令记录。 */
async function waitRecord(hostName, matchText, accept = () => true) {
  const matches = (command) =>
    (command.command || "").includes(matchText) &&
    command.status !== "running" &&
    accept(command);
  const commands = await waitUntil(
    () => run(`transcript -s ${hostName} --json`).then((raw) => JSON.parse(raw).commands || []),
    (list) => list.some(matches),
    `transcript record containing ${matchText}`,
  );
  return [...commands].reverse().find(matches);
}

/** 等待会话状态回到 waiting_input，作为发送下一条命令前的同步点。 */
async function waitHostReady(hostName) {
  await waitUntil(
    () => run(`status -s ${hostName}`).then((raw) => JSON.parse(raw).state),
    (state) => state === "waiting_input",
    "host waiting_input",
    15_000,
  );
}

/** 读取会话输出文本。 */
async function readText(sessionId) {
  return run(`read -s ${sessionId} -n 300 --text`);
}

/** 等待某个 child 会话输出含 marker。 */
async function waitChildOutput(sessionId, marker) {
  return waitUntil(
    () => readText(sessionId),
    (text) => typeof text === "string" && text.includes(marker),
    `child output ${marker}`,
  );
}

/** 文本是否包含期望片段（精确空白归一优先，折行重复字符兜底）。 */
function textIncludesPart(text, part) {
  if (typeof text !== "string") return false;
  const expected = compactTerminalText(part);
  const compact = compactTerminalText(text);
  const collapsed = collapseRepeatedChars(compact);
  return compact.includes(expected) || collapsed.includes(collapseRepeatedChars(expected));
}

/** 文本是否包含全部期望片段。 */
function textIncludesParts(text, parts) {
  return parts.every((part) => textIncludesPart(text, part));
}

/** 等待输出出现指定警告（精确空白归一优先，折行重复字符兜底）。 */
async function waitParentWarning(hostName, parts, label) {
  await waitUntil(() => readText(hostName), (text) => textIncludesParts(text, parts), label);
}

/** 断言父输出没有出现任一指定警告片段（逐片段检查，不要求全部齐全）。 */
async function assertNoParentWarning(hostName, parts, label) {
  const text = await readText(hostName);
  const hit = parts.find((part) => textIncludesPart(text, part));
  assert.ok(
    !hit,
    `${label}: unexpected warning ${JSON.stringify(hit)} in parent output: ${JSON.stringify(String(text).slice(-500))}`,
  );
}

/** 断言 child 输出不含“relay 未配置”警告（内层非交互重放不应进入改写）。 */
function assertChildNoRelayMissingWarning(childText, label) {
  for (const part of ["relay 未配置", "relay is not configured"]) {
    assert.ok(
      !textIncludesPart(childText, part),
      `${label}: unexpected child relay-missing warning ${JSON.stringify(part)}: ${JSON.stringify(String(childText).slice(-500))}`,
    );
  }
}

/** 会话状态是否已终态。 */
function isTerminalState(state) {
  return state === "exited" || state === "interrupted" || state === "error";
}

/** 等待 child 会话进入终态（或已被清理）。 */
async function waitChildTerminal(childId) {
  await waitUntil(
    async () => {
      const list = await getTree();
      const session = list.find((item) => item.session_id === childId);
      return session ? session.state : "gone";
    },
    (state) => state === "gone" || isTerminalState(state),
    `child ${childId} terminal`,
  );
}

/**
 * 无 -Wait 的继承形式：父立即 done 且原命令保持、不标 incomplete、不新增宿主
 * 降级告警、父无 marker；child 已出现且未终态；放行 gate 后 child 输出 marker
 * 并终态，父仍无 marker。
 */
async function assertBackgroundIsolation(
  hostName,
  hostSid,
  line,
  fx,
  label,
  { expectedCommand = isWindows ? "Start-Process cmd" : "Start-Process /bin/sh" } = {},
) {
  const before = await childIds(hostSid);
  const warningsBefore = countHostWarnings(await readText(hostName));
  await sendLine(hostName, line);
  // 记录先于 gate 放行完成（且 child 仍未终态）才能证明走的是 --background
  // 而不是 --detach（后者父要等 child 终态才返回）。
  const record = await waitRecord(hostName, fx.id);
  assert.equal(
    record.incomplete,
    false,
    `${label} record must not be incomplete: ${JSON.stringify(record)}`,
  );
  assert.ok(
    (record.command || "").includes(expectedCommand),
    `history must keep original text (${expectedCommand}): ${record.command}`,
  );
  assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");

  const child = await waitNewChild(hostSid, before);
  const fresh = (await getTree()).find((item) => item.session_id === child.session_id);
  assert.ok(fresh, `${label} child session disappeared before gate release`);
  assert.ok(
    !isTerminalState(fresh.state),
    `${label} child must still be running while parent is done: ${JSON.stringify(fresh)}`,
  );
  const childEarly = await readText(child.session_id);
  assert.ok(
    !childEarly.includes(fx.marker),
    `${label} child must not emit marker before gate release: ${JSON.stringify(childEarly.slice(-300))}`,
  );

  await waitHostReady(hostName);
  const warningsAfter = countHostWarnings(await readText(hostName));
  assert.ok(
    warningsAfter <= warningsBefore,
    `${label} must not add host degradation warning: before=${warningsBefore} after=${warningsAfter}`,
  );
  assert.ok(
    !(record.output || "").includes(fx.marker),
    `${label} marker leaked into parent transcript record: ${JSON.stringify(record.output)}`,
  );
  assert.ok(
    !(await readText(hostName)).includes(fx.marker),
    `${label} marker leaked into parent output before gate release`,
  );

  fs.writeFileSync(fx.gate, "go\r\n", "utf8");
  await waitChildOutput(child.session_id, fx.marker);
  await waitChildTerminal(child.session_id);
  const childFinal = await readText(child.session_id);
  assert.ok(childFinal.includes(fx.marker), `${label} child final output missing marker: ${JSON.stringify(childFinal.slice(-300))}`);
  assertChildNoRelayMissingWarning(childFinal, label);

  const commands = JSON.parse(await run(`transcript -s ${hostName} --json`)).commands || [];
  const finalRecord = [...commands].reverse().find((item) => (item.command || "").includes(fx.id));
  assert.ok(finalRecord, `${label} final transcript record missing`);
  assert.equal(
    finalRecord.incomplete,
    false,
    `${label} final record must not be incomplete: ${JSON.stringify(finalRecord)}`,
  );
  assert.ok(
    !(finalRecord.output || "").includes(fx.marker),
    `${label} marker leaked into parent final record output: ${JSON.stringify(finalRecord.output)}`,
  );
  assert.ok(
    !(await readText(hostName)).includes(fx.marker),
    `${label} marker leaked into parent output after child finished`,
  );
  await waitHostReady(hostName);
}

/** 断言一条命令改写成 child 会话：marker 只在 child，不在 parent 记录输出。 */
async function assertRewrittenChild(hostSid, hostName, line, fixture) {
  const before = await childIds(hostSid);
  await sendLine(hostName, line);
  const child = await waitNewChild(hostSid, before);
  await waitChildOutput(child.session_id, fixture.marker);
  const record = await waitRecord(hostName, fixture.id);
  assert.ok(
    !(record.output || "").includes(fixture.marker),
    `marker leaked into parent transcript output: ${JSON.stringify(record.output)}`,
  );
  await waitHostReady(hostName);
  return child;
}

/**
 * Linux 改写断言：原命令保持、父记录非 incomplete 且无 marker，marker 只在
 * relay child；child 可 read/status。
 */
async function assertLinuxRewrittenChild(
  hostSid,
  hostName,
  line,
  fixture,
  { waitForChildTerminal = false } = {},
) {
  const before = await childIds(hostSid);
  await sendLine(hostName, line);
  const child = await waitNewChild(hostSid, before);
  await waitChildOutput(child.session_id, fixture.marker);
  const childText = await readText(child.session_id);
  assert.ok(
    childText.includes(fixture.marker),
    `child output missing marker: ${JSON.stringify(childText.slice(-300))}`,
  );
  const status = JSON.parse(await run(`status -s ${child.session_id}`));
  assert.ok(
    SESSION_STATES.has(status.state),
    `child status has invalid state: ${JSON.stringify(status)}`,
  );
  const record = await waitRecord(hostName, fixture.id);
  assert.equal(
    record.incomplete,
    false,
    `parent record must not be incomplete: ${JSON.stringify(record)}`,
  );
  assert.ok(
    (record.command || "").includes("Start-Process /bin/sh"),
    `history must keep original text: ${record.command}`,
  );
  assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
  assert.ok(
    !(record.output || "").includes(fixture.marker),
    `marker leaked into parent transcript output: ${JSON.stringify(record.output)}`,
  );
  if (waitForChildTerminal) await waitChildTerminal(child.session_id);
  await waitHostReady(hostName);
  const parentText = await readText(hostName);
  assert.ok(
    !parentText.includes(fixture.marker),
    `marker leaked into parent output: ${JSON.stringify(parentText.slice(-500))}`,
  );
  return child;
}

/** 断言一条会继承父 console 但保持原命令的显式降级。 */
async function assertStaticDegradation(
  hostSid,
  hostName,
  line,
  fixture,
  warningLabel,
  expectWarning,
  matchText = fixture.id,
) {
  const before = await childIds(hostSid);
  await sendLine(hostName, line);
  const record = await waitRecord(hostName, matchText);
  assert.equal(record.incomplete, true, `${warningLabel} record must be incomplete: ${JSON.stringify(record)}`);
  assert.ok((record.command || "").includes("Start-Process"), `history must keep original text: ${record.command}`);
  assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
  if (expectWarning) {
    // static 警告每宿主只发一次：只在首个 static 用例断言，后续用例不依赖残留缓冲。
    await waitParentWarning(hostName, [STATIC_WARNING_ZH, STATIC_WARNING_EN], `${warningLabel} warning`);
  }
  const after = await childIds(hostSid);
  assert.equal(after.size, before.size, `${warningLabel} must not create a child session`);
  await waitHostReady(hostName);
}

try {
  const created = await run(`local --runtime termx-pwsh --allow-injection --name ${name}`);
  assert.match(created, /^session_id=/, `local failed: ${created}`);
  assert.ok(await waitInteractive(run, name), "termx-pwsh did not reach waiting_input");
  assert.ok(await warmup(run, name), "termx-pwsh warmup exec failed");
  const hostSid = await hostSessionId(name);

  await winCheck("saps alias rewrites to relay child and isolates marker", async () => {
    const fx = markerFixture("saps");
    await assertRewrittenChild(
      hostSid,
      name,
      `saps cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait`,
      fx,
    );
  });

  await winCheck("start alias rewrites to relay child and isolates marker", async () => {
    const fx = markerFixture("start");
    await assertRewrittenChild(
      hostSid,
      name,
      `start cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait`,
      fx,
    );
  });

  await winCheck("Direct Start-Process -NoNewWindow rewrites to relay child", async () => {
    const fx = markerFixture("direct");
    await assertRewrittenChild(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait`,
      fx,
    );
  });

  await winCheck("-nnw alias rewrites to relay child (prefix/alias parsing)", async () => {
    const fx = markerFixture("nnw");
    await assertRewrittenChild(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -nnw -Wait`,
      fx,
    );
  });

  await winCheck("common alias -ea resolves to ErrorAction without blocking rewrite", async () => {
    const fx = markerFixture("ea");
    await assertRewrittenChild(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait -ea SilentlyContinue`,
      fx,
    );
  });

  await winCheck("common alias -wa resolves to WarningAction without blocking rewrite", async () => {
    const fx = markerFixture("wa");
    await assertRewrittenChild(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait -wa SilentlyContinue`,
      fx,
    );
  });

  await winCheck("common alias -wi:$false is WhatIf false, not WindowStyle", async () => {
    const fx = markerFixture("wi");
    await assertRewrittenChild(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait -wi:$false`,
      fx,
    );
  });

  await winCheck("common alias -cf:$false is Confirm false and still rewrites", async () => {
    const fx = markerFixture("cf");
    await assertRewrittenChild(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait -cf:$false`,
      fx,
    );
  });

  await winCheck("-NoNewWindow:$false does not create a child session", async () => {
    const fx = markerFixture("false");
    const dstFile = path.join(configDir, `false-out-${stamp}.txt`);
    tempFiles.push(dstFile);
    fs.rmSync(dstFile, { force: true });
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}" > "${dstFile}"' -NoNewWindow:$false -Wait`,
    );
    await waitFileContains(dstFile, fx.marker, "false-output file");
    const record = await waitRecord(name, fx.id);
    assert.ok((record.command || "").includes("Start-Process cmd"), `history must keep original text: ${record.command}`);
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "explicit -NoNewWindow:$false must not create a child session");
    await waitHostReady(name);
  });

  await winCheck("-WhatIf true does not degrade, warn or create child", async () => {
    // 实测：Windows WhatIf 记录 incomplete=true（WhatIf 自身输出影响），Linux 为 false；
    // 该字段不作为 WhatIf 断言，只验证宿主不降级/不告警、无 child、原命令与无 marker 泄漏。
    for (const label of ["whatif-simple", "whatif-complex"]) {
      const fx = markerFixture(label);
      const before = await childIds(hostSid);
      const line =
        label === "whatif-simple"
          ? `Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait -WhatIf`
          : `Write-Output 'before'; Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait -WhatIf`;
      await sendLine(name, line);
      const record = await waitRecord(name, fx.id);
      assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
      assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
      const after = await childIds(hostSid);
      assert.equal(after.size, before.size, `${label} must not create a child session`);
      await waitHostReady(name);
      const parentText = await readText(name);
      assert.ok(
        !parentText.includes(fx.marker),
        `${label} marker must not appear in parent output: ${JSON.stringify(parentText.slice(-500))}`,
      );
    }
    // 至此尚未触发任何 Start-Process 降级警告；WhatIf 真不应产生宿主降级警告。
    const parentText = await readText(name);
    assert.ok(
      !parentText.includes("termx: "),
      `WhatIf must not emit host degradation warning: ${JSON.stringify(parentText.slice(-500))}`,
    );
  });

  await winCheck("-NoNewWindow -PassThru without -Wait degrades with PassThru warning only (no child)", async () => {
    const fx = markerFixture("passthru-nowait");
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -PassThru`,
    );
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, true, `parent record must be marked incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), `history must keep original text: ${record.command}`);
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    await waitParentWarning(
      name,
      ["-NoNewWindow -PassThru 无法隔离", "is not isolated"],
      "PassThru bilingual warning",
    );
    await assertNoParentWarning(
      name,
      [STATIC_WARNING_ZH, STATIC_WARNING_EN],
      "PassThru without -Wait must only emit PassThru warning",
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "PassThru degradation must not create a child session");
    await waitHostReady(name);
  });

  await winCheck("-NoNewWindow -PassThru keeps in-place explicit degradation", async () => {
    const fx = markerFixture("passthru");
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -PassThru -Wait`,
    );
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, true, `parent record must be marked incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), `history must keep original text: ${record.command}`);
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    await waitParentWarning(
      name,
      ["-NoNewWindow -PassThru 无法隔离", "is not isolated"],
      "PassThru bilingual warning",
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "PassThru degradation must not create a child session");
    await waitHostReady(name);
  });

  await winCheck("Start-Process without -Wait runs isolated background child and keeps later output", async () => {
    const fx = gateFixture("nowait");
    await assertBackgroundIsolation(
      name,
      hostSid,
      `Start-Process cmd -ArgumentList '/c "${fx.script}"' -NoNewWindow`,
      fx,
      "no-Wait",
    );
  });

  await winCheck("splatting degrades explicitly (no child)", async () => {
    await sendLine(name, "$x = $false");
    await waitRecord(name, "$x = $false");
    await waitHostReady(name);
    const fx = markerFixture("splat");
    await sendLine(name, `$optsA = @{ ArgumentList = '/c rem "${fx.file}"' }`);
    await waitRecord(name, "$optsA =");
    await waitHostReady(name);
    await assertStaticDegradation(
      hostSid,
      name,
      "Start-Process cmd @optsA -NoNewWindow -Wait",
      fx,
      "splatting",
      true,
      "@optsA",
    );
  });

  await winCheck("dynamic switch -NoNewWindow:$x degrades explicitly (no child)", async () => {
    const fx = markerFixture("dynamic");
    await assertStaticDegradation(
      hostSid,
      name,
      `Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow:$x -Wait`,
      fx,
      "dynamic switch",
      false,
    );
  });

  await winCheck("multi-statement line degrades explicitly (no child)", async () => {
    const fx = markerFixture("multi");
    await assertStaticDegradation(
      hostSid,
      name,
      `Write-Output 'before'; Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait`,
      fx,
      "multi-statement",
      false,
    );
  });

  await winCheck("call operator & Start-Process degrades explicitly (no child)", async () => {
    const fx = markerFixture("amp");
    await assertStaticDegradation(
      hostSid,
      name,
      `& Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait`,
      fx,
      "call operator",
      false,
    );
  });

  await winCheck("nested script block Start-Process degrades explicitly (no child)", async () => {
    const fx = markerFixture("block");
    await assertStaticDegradation(
      hostSid,
      name,
      `& { Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait }`,
      fx,
      "nested script block",
      false,
    );
  });

  await winCheck("function definition body is not marked (not executed)", async () => {
    const fx = markerFixture("defonly");
    const before = await childIds(hostSid);
    await sendLine(name, `function Test-SpDefOnly { Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait }`);
    const record = await waitRecord(name, "function Test-SpDefOnly");
    assert.equal(record.incomplete, false, "definition must not be marked");
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "function definition must not create a child");
    await waitHostReady(name);
  });

  await winCheck("-Wait:$false runs isolated background child with forced Wait replay", async () => {
    const fx = gateFixture("waitfalse");
    await assertBackgroundIsolation(
      name,
      hostSid,
      `Start-Process cmd -ArgumentList '/c "${fx.script}"' -NoNewWindow -Wait:$false`,
      fx,
      "-Wait:$false",
    );
  });

  await winCheck("terminating background child leaves parent usable", async () => {
    const fx = gateFixture("bgterm");
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c "${fx.script}"' -NoNewWindow`,
    );
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, false, `record must not be incomplete: ${JSON.stringify(record)}`);
    const child = await waitNewChild(hostSid, before);
    await waitHostReady(name);
    const terminated = await run(`terminate -s ${child.session_id} --subtree`);
    const termResult = JSON.parse(terminated);
    assert.equal(termResult.ok, true, `terminate must succeed: ${terminated}`);
    await waitChildTerminal(child.session_id);
    await waitHostReady(name);
    const marker = `SP_AFTER_TERM_${stamp}`;
    await sendLine(name, `Write-Output '${marker}'`);
    await waitRecord(name, marker);
    await waitHostReady(name);
  });

  await winCheck("both output redirects stay in place without degradation or child", async () => {
    const outFx = markerFixture("bothout");
    const errFx = markerFixture("botherr");
    const outFile = path.join(configDir, `both-out-${stamp}.txt`);
    const errFile = path.join(configDir, `both-err-${stamp}.txt`);
    tempFiles.push(outFile, errFile);
    fs.rmSync(outFile, { force: true });
    fs.rmSync(errFile, { force: true });
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c type "${outFx.file}" & type "${errFx.file}" 1>&2' -NoNewWindow -RedirectStandardOutput '${outFile}' -RedirectStandardError '${errFile}' -Wait`,
    );
    const record = await waitRecord(name, outFx.id);
    assert.equal(record.incomplete, false, `both-redirect record must not be incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
    await waitFileContains(outFile, outFx.marker, "both-redirect stdout file");
    await waitFileContains(errFile, errFx.marker, "both-redirect stderr file");
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "both output redirects must not create a child session");
    await waitHostReady(name);
  });

  await winCheck("single-stream redirect (-RedirectStandardOutput) isolates unredirected stderr", async () => {
    const outFx = markerFixture("rsoout");
    const errFx = markerFixture("rseerr");
    const rsoFile = path.join(configDir, `rso-${stamp}.txt`);
    tempFiles.push(rsoFile);
    fs.rmSync(rsoFile, { force: true });
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c type "${outFx.file}" & type "${errFx.file}" 1>&2' -NoNewWindow -RedirectStandardOutput '${rsoFile}' -Wait`,
    );
    const child = await waitNewChild(hostSid, before);
    await waitChildOutput(child.session_id, errFx.marker);
    const record = await waitRecord(name, errFx.id);
    assert.ok(
      !(record.output || "").includes(errFx.marker),
      `stderr marker leaked into parent transcript output: ${JSON.stringify(record.output)}`,
    );
    await waitFileContains(rsoFile, outFx.marker, "redirected stdout file");
    await waitHostReady(name);
  });

  await winCheck("-NoNewWindow -WindowStyle conflict stays with PowerShell (no child)", async () => {
    const fx = markerFixture("winst");
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -WindowStyle Hidden -Wait`,
    );
    const record = await waitRecord(name, fx.id, (command) =>
      /-NoNewWindow|-WindowStyle/.test(command.output || ""),
    );
    assert.match(
      record.output || "",
      /-NoNewWindow|-WindowStyle/,
      `PowerShell conflict error should surface in place: ${JSON.stringify(record)}`,
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "conflicting parameters must not be rewritten into a child");
    await waitHostReady(name);
  });

  await winCheck("custom alias is not rewritten and runs in place", async () => {
    await sendLine(name, "Set-Alias p0cspx Start-Process");
    await waitRecord(name, "Set-Alias p0cspx");
    await waitHostReady(name);
    const fx = markerFixture("alias");
    const before = await childIds(hostSid);
    await sendLine(name, `p0cspx cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait`);
    await waitRecord(name, fx.id, (command) => (command.output || "").includes(fx.marker));
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "custom alias must not create a child session");
    await waitHostReady(name);
  });

  await winCheck("broken alias target is not treated as built-in", async () => {
    // 用 Start-Process 同名 alias（Alias 优先于 Cmdlet）指向不存在命令：
    // 必须按解析失败处理，不能仅凭内置命令名字回退接管。
    await sendLine(name, "Set-Alias Start-Process NoSuchCmdTermx");
    await waitRecord(name, "Set-Alias Start-Process NoSuchCmdTermx");
    await waitHostReady(name);
    const fx = markerFixture("badalias");
    const before = await childIds(hostSid);
    await sendLine(name, `Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait`);
    const record = await waitRecord(name, fx.id);
    assert.ok((record.command || "").includes("Start-Process cmd"), "history must keep original text");
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "broken alias must not create a child session");
    await waitHostReady(name);
    await sendLine(name, "Remove-Item alias:Start-Process -Force");
    await waitRecord(name, "Remove-Item alias:Start-Process");
    await waitHostReady(name);
  });

  await winCheck("function shadowing Start-Process cmdlet is not rewritten", async () => {
    const funcMarker = `SP_FUNC_${stamp}`;
    const fx = markerFixture("func");
    // PowerShell 优先级 Alias > Function > Cmdlet：必须遮蔽 cmdlet 名本身，
    // 才能让命令发现落到 FunctionInfo 上（start 别名仍解析到内置 cmdlet）。
    await sendLine(name, `function Start-Process { Write-Output '${funcMarker}' }`);
    await waitRecord(name, "function Start-Process");
    await waitHostReady(name);
    const before = await childIds(hostSid);
    await sendLine(name, `Start-Process cmd -ArgumentList '/c type "${fx.file}"' -NoNewWindow -Wait`);
    await waitRecord(name, fx.id, (command) => (command.output || "").includes(funcMarker));
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "shadowing function must not create a child session");
    await waitHostReady(name);
    // 恢复内置 cmdlet 解析，供最后的缺失 relay 用例调用 Start-Process。
    await sendLine(name, "Remove-Item function:Start-Process -Force");
    await waitRecord(name, "Remove-Item function:Start-Process");
    await waitHostReady(name);
  });

  // 必须放在所有依赖 relay 改写的用例之后：本用例会清空宿主 TERMX_RELAY_PATH 且不再恢复。
  await winCheck("missing relay degrades eligible Start-Process explicitly (no child)", async () => {
    await sendLine(name, "$env:TERMX_RELAY_PATH = ''");
    await waitRecord(name, "$env:TERMX_RELAY_PATH = ''");
    await waitHostReady(name);
    const fx = markerFixture("norelay");
    const before = await childIds(hostSid);
    await sendLine(
      name,
      `Start-Process cmd -ArgumentList '/c rem "${fx.file}"' -NoNewWindow -Wait`,
    );
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, true, `missing-relay record must be incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    await waitParentWarning(
      name,
      [
        "relay 未配置，Start-Process 无法隔离",
        "relay is not configured; Start-Process cannot be isolated",
      ],
      "missing-relay bilingual warning",
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "missing relay must not create a child session");
    await waitHostReady(name);
  });

  // ---- Linux / Unix 矩阵（Windows 逐条 skip） ----

  await linuxCheck(
    "Unix: direct Start-Process /bin/sh (no -NoNewWindow) rewrites to relay child and isolates marker",
    async () => {
      const fx = markerFixture("lin-direct");
      const line = unixShCommand(unixCatCommand(fx.file));
      await assertLinuxRewrittenChild(hostSid, name, line, fx, { waitForChildTerminal: true });
      await assertNoParentWarning(
        name,
        ["termx:"],
        "Unix direct rewrite must not emit host degradation warning",
      );
    },
  );

  await linuxCheck("Unix -Wait waits for child terminal and keeps marker out of parent", async () => {
    const fx = gateFixture("lin-wait");
    const before = await childIds(hostSid);
    await sendLine(name, unixScriptLine(fx.script, "-Wait"));
    const child = await waitNewChild(hostSid, before);
    const pending = await waitUntil(
      () => run(`transcript -s ${name} --json`).then((raw) => JSON.parse(raw).commands || []),
      (commands) =>
        commands.some(
          (commandItem) => (commandItem.command || "").includes(fx.id) && commandItem.status === "running",
        ),
      "Unix -Wait parent record running",
    );
    const running = pending.find(
      (commandItem) => (commandItem.command || "").includes(fx.id) && commandItem.status === "running",
    );
    assert.ok(running, "Unix -Wait parent record must be running before gate release");
    const childEarly = await readText(child.session_id);
    assert.ok(
      !childEarly.includes(fx.marker),
      `Unix -Wait child must not emit marker before gate release: ${JSON.stringify(childEarly.slice(-300))}`,
    );
    fs.writeFileSync(fx.gate, "go\n", "utf8");
    await waitChildOutput(child.session_id, fx.marker);
    await waitChildTerminal(child.session_id);
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, false, `Unix -Wait record must not be incomplete: ${JSON.stringify(record)}`);
    assert.ok(
      (record.command || "").includes("Start-Process /bin/sh"),
      `history must keep original text: ${record.command}`,
    );
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    assert.ok(
      !(record.output || "").includes(fx.marker),
      `marker leaked into parent transcript output: ${JSON.stringify(record.output)}`,
    );
    await waitHostReady(name);
    const parentText = await readText(name);
    assert.ok(
      !parentText.includes(fx.marker),
      `marker leaked into parent output: ${JSON.stringify(parentText.slice(-500))}`,
    );
    const childFinal = await readText(child.session_id);
    assert.ok(childFinal.includes(fx.marker), "Unix -Wait child final output missing marker");
    await assertNoParentWarning(
      name,
      ["termx:"],
      "Unix -Wait must not emit host degradation warning",
    );
  });

  await linuxCheck("Unix without -Wait runs isolated background child and keeps later output", async () => {
    const fx = gateFixture("lin-nowait");
    await assertBackgroundIsolation(
      name,
      hostSid,
      unixScriptLine(fx.script),
      fx,
      "Unix no-Wait",
      { expectedCommand: "Start-Process /bin/sh" },
    );
  });

  await linuxCheck("Unix -Wait:$false runs isolated background child (--background)", async () => {
    const fx = gateFixture("lin-waitfalse");
    await assertBackgroundIsolation(
      name,
      hostSid,
      unixScriptLine(fx.script, "-Wait:$false"),
      fx,
      "Unix -Wait:$false",
      { expectedCommand: "Start-Process /bin/sh" },
    );
  });

  await linuxCheck("Unix both output redirects stay in place without degradation or child", async () => {
    const outFx = markerFixture("lin-bothout");
    const errFx = markerFixture("lin-botherr");
    const outFile = path.join(configDir, `lin-both-out-${stamp}.txt`);
    const errFile = path.join(configDir, `lin-both-err-${stamp}.txt`);
    tempFiles.push(outFile, errFile);
    fs.rmSync(outFile, { force: true });
    fs.rmSync(errFile, { force: true });
    const before = await childIds(hostSid);
    const command = `cat "${outFx.file}"; cat "${errFx.file}" 1>&2`;
    const line = unixShCommand(
      command,
      `-RedirectStandardOutput ${psQuote(outFile)} -RedirectStandardError ${psQuote(errFile)} -Wait`,
    );
    await sendLine(name, line);
    const record = await waitRecord(name, outFx.id);
    assert.equal(record.incomplete, false, `both-redirect record must not be incomplete: ${JSON.stringify(record)}`);
    assert.ok(
      (record.command || "").includes("Start-Process /bin/sh"),
      `history must keep original text: ${record.command}`,
    );
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    await waitFileContains(outFile, outFx.marker, "Unix both-redirect stdout file");
    await waitFileContains(errFile, errFx.marker, "Unix both-redirect stderr file");
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "both output redirects must not create a child session");
    await waitHostReady(name);
  });

  await linuxCheck(
    "Unix single-stream redirect (-RedirectStandardOutput) rewrites and isolates stderr in child",
    async () => {
      const outFx = markerFixture("lin-rsoout");
      const errFx = markerFixture("lin-rseerr");
      const rsoFile = path.join(configDir, `lin-rso-${stamp}.txt`);
      tempFiles.push(rsoFile);
      fs.rmSync(rsoFile, { force: true });
      const before = await childIds(hostSid);
      const command = `cat "${outFx.file}"; cat "${errFx.file}" 1>&2`;
      const line = unixShCommand(command, `-RedirectStandardOutput ${psQuote(rsoFile)} -Wait`);
      await sendLine(name, line);
      const child = await waitNewChild(hostSid, before);
      await waitChildOutput(child.session_id, errFx.marker);
      const record = await waitRecord(name, errFx.id);
      assert.equal(
        record.incomplete,
        false,
        `single-stream redirect record must not be incomplete: ${JSON.stringify(record)}`,
      );
      assert.ok(
        !(record.output || "").includes(errFx.marker),
        `stderr marker leaked into parent transcript output: ${JSON.stringify(record.output)}`,
      );
      await waitFileContains(rsoFile, outFx.marker, "Unix redirected stdout file");
      await waitChildTerminal(child.session_id);
      await waitHostReady(name);
      const parentText = await readText(name);
      assert.ok(
        !parentText.includes(errFx.marker),
        `stderr marker leaked into parent output: ${JSON.stringify(parentText.slice(-500))}`,
      );
      assertChildNoRelayMissingWarning(await readText(child.session_id), "Unix single-stream child");
    },
  );

  await linuxCheck("Unix -WhatIf true does not degrade, warn or create child", async () => {
    // 实测：Linux WhatIf 记录 incomplete=false，Windows 为 true（WhatIf 自身输出影响）；
    // 该字段不作为 WhatIf 断言，只验证宿主不降级/不告警、无 child、原命令与无 marker 泄漏。
    for (const label of ["lin-whatif-simple", "lin-whatif-complex"]) {
      const fx = markerFixture(label);
      const before = await childIds(hostSid);
      const base = unixShCommand(unixCatCommand(fx.file), "-Wait -WhatIf");
      const line = label === "lin-whatif-simple" ? base : `Write-Output 'before'; ${base}`;
      await sendLine(name, line);
      const record = await waitRecord(name, fx.id);
      assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
      assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
      const after = await childIds(hostSid);
      assert.equal(after.size, before.size, `${label} must not create a child session`);
      await waitHostReady(name);
      const parentText = await readText(name);
      assert.ok(
        !parentText.includes(fx.marker),
        `${label} marker must not appear in parent output: ${JSON.stringify(parentText.slice(-500))}`,
      );
    }
    // 至此 Linux 侧尚未触发任何 Start-Process 降级/告警；WhatIf 真不应产生宿主警告。
    const parentText = await readText(name);
    assert.ok(
      !parentText.includes("termx: "),
      `WhatIf must not emit host degradation warning: ${JSON.stringify(parentText.slice(-500))}`,
    );
  });

  await linuxCheck("Unix -Verb / -WindowStyle stay with PowerShell native error (no child)", async () => {
    for (const [label, flag, pattern] of [
      ["verb", "-Verb RunAs", /-Verb/],
      ["windowstyle", "-WindowStyle Hidden", /-WindowStyle/],
    ]) {
      const fx = markerFixture(`lin-${label}`);
      const before = await childIds(hostSid);
      const line = unixShCommand(unixCatCommand(fx.file), `${flag} -Wait`);
      await sendLine(name, line);
      const record = await waitRecord(name, fx.id, (commandItem) =>
        pattern.test(commandItem.output || ""),
      );
      assert.match(
        record.output || "",
        pattern,
        `PowerShell native error should surface for ${flag}: ${JSON.stringify(record)}`,
      );
      assert.ok(
        !(record.output || "").includes("termx:"),
        `${flag} must not emit host degradation warning: ${JSON.stringify(record.output)}`,
      );
      const after = await childIds(hostSid);
      assert.equal(after.size, before.size, `${flag} must not create a child session`);
      await waitHostReady(name);
    }
  });

  await linuxCheck("Unix -PassThru -Wait degrades explicitly with bilingual warning (no child)", async () => {
    const fx = markerFixture("lin-passthru-wait");
    const before = await childIds(hostSid);
    await sendLine(name, unixShCommand(unixCatCommand(fx.file), "-PassThru -Wait"));
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, true, `Unix PassThru record must be incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    await waitParentWarning(
      name,
      ["Start-Process -PassThru 无法隔离", "Start-Process -PassThru is not isolated"],
      "Unix PassThru bilingual warning",
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "Unix PassThru degradation must not create a child session");
    await waitHostReady(name);
  });

  await linuxCheck("Unix -PassThru without -Wait degrades with PassThru warning only (no child)", async () => {
    const fx = markerFixture("lin-passthru-nowait");
    const before = await childIds(hostSid);
    await sendLine(name, unixShCommand(unixCatCommand(fx.file), "-PassThru"));
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, true, `Unix PassThru record must be incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    const parentText = await readText(name);
    assert.ok(
      textIncludesParts(parentText, [
        "Start-Process -PassThru 无法隔离",
        "Start-Process -PassThru is not isolated",
      ]),
      `PassThru warning missing: ${JSON.stringify(parentText.slice(-500))}`,
    );
    await assertNoParentWarning(
      name,
      [STATIC_WARNING_ZH, STATIC_WARNING_EN],
      "Unix PassThru without -Wait must only emit PassThru warning",
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "Unix PassThru degradation must not create a child session");
    await waitHostReady(name);
  });

  await linuxCheck("Unix multi-statement Start-Process degrades explicitly (no child)", async () => {
    const fx = markerFixture("lin-multi");
    const line = `Write-Output 'before'; ${unixShCommand(`: # ${fx.id}`, "-Wait")}`;
    await assertStaticDegradation(hostSid, name, line, fx, "Unix multi-statement", true);
  });

  await linuxCheck("Unix dynamic switch -NoNewWindow:$x degrades explicitly (no child)", async () => {
    await sendLine(name, "$x = $false");
    await waitRecord(name, "$x = $false");
    await waitHostReady(name);
    const fx = markerFixture("lin-dynamic");
    const line = unixShCommand(`: # ${fx.id}`, "-NoNewWindow:$x -Wait");
    await assertStaticDegradation(hostSid, name, line, fx, "Unix dynamic switch", false);
  });

  await linuxCheck("Unix terminating background child leaves parent usable", async () => {
    const fx = gateFixture("lin-bgterm");
    const before = await childIds(hostSid);
    await sendLine(name, unixScriptLine(fx.script));
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, false, `record must not be incomplete: ${JSON.stringify(record)}`);
    const child = await waitNewChild(hostSid, before);
    const status = JSON.parse(await run(`status -s ${child.session_id}`));
    assert.ok(
      SESSION_STATES.has(status.state),
      `child status has invalid state: ${JSON.stringify(status)}`,
    );
    assert.ok(
      !isTerminalState(status.state),
      `background child must still be running before terminate: ${JSON.stringify(status)}`,
    );
    await waitHostReady(name);
    const terminated = await run(`terminate -s ${child.session_id} --subtree`);
    const termResult = JSON.parse(terminated);
    assert.equal(termResult.ok, true, `terminate must succeed: ${terminated}`);
    await waitChildTerminal(child.session_id);
    await waitHostReady(name);
    const marker = `SP_LIN_AFTER_TERM_${stamp}`;
    await sendLine(name, `Write-Output '${marker}'`);
    await waitRecord(name, marker);
    await waitHostReady(name);
  });

  await linuxCheck("Unix custom alias is not rewritten and runs in place", async () => {
    await sendLine(name, "Set-Alias p0cspx Start-Process");
    await waitRecord(name, "Set-Alias p0cspx");
    await waitHostReady(name);
    const fx = markerFixture("lin-alias");
    const before = await childIds(hostSid);
    const line = `p0cspx /bin/sh -ArgumentList ${psQuote("-c")},${psQuote(
      unixArg(unixCatCommand(fx.file)),
    )} -Wait`;
    await sendLine(name, line);
    await waitRecord(name, fx.id, (commandItem) => (commandItem.output || "").includes(fx.marker));
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "custom alias must not create a child session");
    await waitHostReady(name);
  });

  await linuxCheck("Unix broken alias target is not treated as built-in", async () => {
    await sendLine(name, "Set-Alias Start-Process NoSuchCmdTermx");
    await waitRecord(name, "Set-Alias Start-Process NoSuchCmdTermx");
    await waitHostReady(name);
    const fx = markerFixture("lin-badalias");
    const before = await childIds(hostSid);
    await sendLine(name, unixShCommand(unixCatCommand(fx.file), "-Wait"));
    const record = await waitRecord(name, fx.id);
    assert.ok((record.command || "").includes("Start-Process /bin/sh"), "history must keep original text");
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "broken alias must not create a child session");
    await waitHostReady(name);
    await sendLine(name, "Remove-Item alias:Start-Process -Force");
    await waitRecord(name, "Remove-Item alias:Start-Process");
    await waitHostReady(name);
  });

  await linuxCheck("Unix function shadowing Start-Process cmdlet is not rewritten", async () => {
    const funcMarker = `SP_LIN_FUNC_${stamp}`;
    const fx = markerFixture("lin-func");
    await sendLine(name, `function Start-Process { Write-Output '${funcMarker}' }`);
    await waitRecord(name, "function Start-Process");
    await waitHostReady(name);
    const before = await childIds(hostSid);
    await sendLine(name, unixShCommand(unixCatCommand(fx.file), "-Wait"));
    await waitRecord(name, fx.id, (commandItem) => (commandItem.output || "").includes(funcMarker));
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "shadowing function must not create a child session");
    await waitHostReady(name);
    await sendLine(name, "Remove-Item function:Start-Process -Force");
    await waitRecord(name, "Remove-Item function:Start-Process");
    await waitHostReady(name);
  });

  await linuxCheck("Unix -NoNewWindow:$false still rewrites via inheritance branch", async () => {
    // 与 Windows 语义不同：Unix 继承父 console 不依赖 -NoNewWindow，因此
    // -NoNewWindow:$false 仍走 Unix 继承分支改写为 relay child。
    const fx = markerFixture("lin-nnwfalse");
    const line = unixShCommand(unixCatCommand(fx.file), "-NoNewWindow:$false -Wait");
    await assertLinuxRewrittenChild(hostSid, name, line, fx, { waitForChildTerminal: true });
  });

  // 必须放在所有依赖 relay 改写的 Unix 用例之后：清空宿主 TERMX_RELAY_PATH 且不恢复。
  await linuxCheck("Unix missing relay degrades eligible Start-Process explicitly (no child)", async () => {
    await sendLine(name, "$env:TERMX_RELAY_PATH = ''");
    await waitRecord(name, "$env:TERMX_RELAY_PATH = ''");
    await waitHostReady(name);
    const fx = markerFixture("lin-norelay");
    const before = await childIds(hostSid);
    await sendLine(name, unixShCommand(unixCatCommand(fx.file), "-Wait"));
    const record = await waitRecord(name, fx.id);
    assert.equal(record.incomplete, true, `Unix missing-relay record must be incomplete: ${JSON.stringify(record)}`);
    assert.ok((record.command || "").includes("Start-Process"), "history must keep original text");
    assert.ok(!(record.command || "").includes("termx-relay"), "history must not contain relay command");
    await waitParentWarning(
      name,
      [
        "relay 未配置，Start-Process 无法隔离",
        "relay is not configured; Start-Process cannot be isolated",
      ],
      "Unix missing-relay bilingual warning",
    );
    const after = await childIds(hostSid);
    assert.equal(after.size, before.size, "missing relay must not create a child session");
    await waitHostReady(name);
  });
} finally {
  try {
    await run(`terminate -s ${name} --subtree`);
  } catch {
    // 终端可能已不存在
  }
  for (const file of tempFiles) {
    try {
      fs.rmSync(file, { force: true });
    } catch {
      // 临时文件清理失败不影响断言结果
    }
  }
  client.close();
}

if (failures > 0) {
  console.error(`FAILED: ${failures} check(s)`);
  process.exitCode = 1;
} else {
  console.log("ALL OK");
}
