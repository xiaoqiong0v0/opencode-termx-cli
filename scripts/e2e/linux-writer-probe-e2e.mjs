// Linux 写者探测 e2e：对 termx-service + Linux termx-pwsh 验证
// - clean 会话 / 纯 host 命令不误标 incomplete、无写者警告；
// - 命令启动 setsid/无控制终端但保留父 PTY fd 的 daemon 时，D 的 fd 级兜底探测为
//   residual：命令记录 incomplete=true 且会话出现 background_output 警告；
// - daemon 结束后新命令不再误标。
//
// 用法：node scripts/e2e/linux-writer-probe-e2e.mjs <config-dir>
// 说明：<config-dir> 为 termx-service 的配置目录（含 port/token），由
// run-termx-e2e-linux.sh 驱动（启动 service → 传入 config 目录 → 收集退出码）。
import assert from "node:assert/strict";
import fs from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { handleCliCommand } from "../../opencode-plugin/termx/dist/cli.js";
import { createI18n } from "../../opencode-plugin/termx/dist/i18n.js";
import { discoverFrom, getClient } from "../../opencode-plugin/termx/dist/termx-rpc.mjs";

const configDir = process.argv[2];
if (!configDir) {
  console.error("用法: node scripts/e2e/linux-writer-probe-e2e.mjs <config-dir>");
  process.exit(2);
}
if (process.platform !== "linux") {
  console.log(
    "skip linux-writer-probe-e2e: Linux-only suite (setsid/proc fd probe) / 仅支持 Linux，未运行断言",
  );
  process.exit(0);
}
const ctx = { sessionID: `linux-writer-probe-e2e-${Date.now()}`, ask: async () => {} };
const t = createI18n("en");
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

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

/** 读取最后一条 transcript 命令。 */
async function lastCommand(run, name) {
  const result = JSON.parse(await run(`transcript -s ${name} --json`));
  const commands = result.commands || [];
  return commands[commands.length - 1];
}

/** 轮询直到判定成立；超时抛出带最后值的错误，不依赖固定 sleep。 */
async function waitUntil(fn, done, label, timeoutMs = 25_000) {
  const deadline = Date.now() + timeoutMs;
  let value;
  while (Date.now() < deadline) {
    value = await fn();
    if (done(value)) return value;
    await sleep(150);
  }
  const last = typeof value === "string" ? value.slice(0, 300) : JSON.stringify(value)?.slice(0, 400);
  throw new Error(`${label} did not settle within ${timeoutMs}ms (last=${last})`);
}

/** 读取会话状态快照（含 warnings）。 */
async function sessionStatus(run, name) {
  return JSON.parse(await run(`status -s ${name}`));
}

/** 读取会话警告码集合。 */
async function warningCodes(run, name) {
  const status = await sessionStatus(run, name);
  return (status.warnings || []).map((warning) => warning.code);
}

/** 把值安全地放进 sh 单引号字面量。 */
function shellQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

/** 读取 /proc/<pid>/stat 的 state、tty_nr 与 starttime；进程消失返回 null。 */
function readProcStat(pid) {
  try {
    const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
    const close = stat.lastIndexOf(")");
    if (close < 0) return null;
    const fields = stat.slice(close + 1).trim().split(/\s+/);
    return { state: fields[0], ttyNr: Number(fields[4]), startTime: Number(fields[19]) };
  } catch {
    return null;
  }
}

/** 读取 /proc/<pid>/fd 的链接目标列表。 */
function readFdTargets(pid) {
  try {
    return fs
      .readdirSync(`/proc/${pid}/fd`)
      .map((fd) => {
        try {
          return fs.readlinkSync(`/proc/${pid}/fd/${fd}`);
        } catch {
          return "";
        }
      })
      .filter(Boolean);
  } catch {
    return [];
  }
}

/** 进程是否仍在运行（存在且非僵尸/死态）。 */
function isPidAlive(pid) {
  const stat = readProcStat(pid);
  if (!stat) return false;
  return stat.state !== "Z" && stat.state !== "X" && stat.state !== "x";
}

/** 结束进程（忽略已退出）；提供 startTime 时仅当 PID 仍属同一进程才结束。 */
function killPid(pid, expectedStartTime) {
  if (!pid) return;
  if (expectedStartTime) {
    const stat = readProcStat(pid);
    if (!stat || stat.startTime !== expectedStartTime) return;
  }
  try {
    process.kill(pid, "SIGKILL");
  } catch {
    // 已退出
  }
}

const connection = discoverFrom(configDir);
const client = await getClient({
  ...connection,
  client: "linux-writer-probe-e2e",
  rootSessionId: ctx.sessionID,
});
const deps = {
  t,
  cursors: new Map(),
  exec: { timeoutMs: 15_000, pollMs: 200 },
  client: async () => client,
};
const run = (line) => handleCliCommand(line, ctx, deps);
const name = `writerprobe-${Date.now()}`;
const stamp = `${Date.now()}_${Math.random().toString(16).slice(2, 8)}`;
let workDir;
let daemonPid;
let daemonStartTime;
let daemonPidFile;
let failures = 0;

/** 运行一条断言并记录结果。 */
async function check(label, fn) {
  try {
    await fn();
    console.log(`ok   ${label}`);
  } catch (error) {
    failures += 1;
    console.error(`FAIL ${label}: ${error instanceof Error ? error.message : error}`);
  }
}

try {
  workDir = await mkdtemp(join(tmpdir(), "termx-linux-writer-"));
  const created = await run(`local --runtime termx-pwsh --allow-injection --name ${name}`);
  assert.match(created, /^session_id=/, `local failed: ${created}`);
  assert.ok(await waitInteractive(run, name), "termx-pwsh did not reach waiting_input");
  assert.ok(await warmup(run, name), "termx-pwsh warmup exec failed");

  await check("clean session and pure host command are not marked", async () => {
    const token = `clean-host-${stamp}`;
    const text = await run(`exec "Write-Output '${token}'" -s ${name} --timeout 15000`);
    assert.equal(text.trim(), token, `unexpected output: ${text}`);
    const record = await waitUntil(
      () => lastCommand(run, name),
      (command) => command && command.status !== "running" && (command.command || "").includes(token),
      "clean host record",
    );
    assert.notEqual(record.incomplete, true, `clean record must not be incomplete: ${JSON.stringify(record)}`);
    const codes = await warningCodes(run, name);
    assert.ok(!codes.includes("background_output"), `clean session must not warn background_output: ${codes}`);
    assert.ok(!codes.includes("pty_writers_unknown"), `Linux probe must be clean, not unknown: ${codes}`);
  });

  await check("setsid daemon retaining PTY fd is detected as residual", async () => {
    const marker = `DAEMON_MARKER_${stamp}`;
    const pidFile = join(workDir, "daemon.pid");
    const gateFile = join(workDir, "daemon.go");
    const script = join(workDir, "daemon.sh");
    // gate 未放行前 daemon 一直存活，避免固定 sleep 在慢机/快机上的时序 flake。
    const scriptBody = [
      "#!/bin/sh",
      `PIDFILE=${shellQuote(pidFile)}`,
      `GATE=${shellQuote(gateFile)}`,
      `MARKER=${shellQuote(marker)}`,
      "setsid sh -c 'echo $$ > \"$0\"; while [ ! -f \"$1\" ]; do sleep 0.05; done; printf \"%s\\n\" \"$2\"' \"$PIDFILE\" \"$GATE\" \"$MARKER\" &",
      "",
    ].join("\n");
    await writeFile(script, scriptBody, "utf8");

    const text = await run(`exec "sh ${script}" -s ${name} --timeout 15000`);
    // exec 返回后立即读取/登记 daemon pid 与 starttime，保证后续任一断言失败时
    // finally 也能按同一进程身份清理 daemon（不依赖后续 record/warning 检查）。
    daemonPidFile = pidFile;
    await waitUntil(
      () => {
        try {
          return fs.readFileSync(pidFile, "utf8").trim();
        } catch {
          return "";
        }
      },
      (value) => /^\d+$/.test(value),
      "daemon pid file",
    );
    daemonPid = Number(fs.readFileSync(pidFile, "utf8").trim());
    const earlyStat = readProcStat(daemonPid);
    if (earlyStat) daemonStartTime = earlyStat.startTime;
    assert.ok(!text.includes(marker), `marker must not appear in exec output yet: ${text}`);

    const record = await waitUntil(
      () => lastCommand(run, name),
      (command) =>
        command &&
        command.status !== "running" &&
        (command.command || "").includes("daemon.sh"),
      "daemon spawn record",
    );
    assert.equal(record.incomplete, true, `spawn record must be incomplete: ${JSON.stringify(record)}`);
    assert.equal(record.exit_code, 0, `spawn command should exit 0: ${JSON.stringify(record)}`);

    const codes = await waitUntil(
      () => warningCodes(run, name),
      (list) => list.includes("background_output"),
      "background_output warning",
    );
    assert.ok(codes.includes("background_output"), `missing background_output warning: ${codes}`);

    const stat = readProcStat(daemonPid);
    assert.ok(stat, `daemon pid ${daemonPid} must be alive`);
    daemonStartTime = stat.startTime;
    assert.equal(stat.ttyNr, 0, `setsid daemon must have no controlling tty: ${JSON.stringify(stat)}`);
    const targets = readFdTargets(daemonPid);
    assert.ok(
      targets.some((target) => target.startsWith("/dev/pts/")),
      `setsid daemon must retain a PTY fd: ${targets.join(", ")}`,
    );

    await writeFile(gateFile, "go\n", "utf8");
    await waitUntil(
      () => run(`read -s ${name} -n 200 --text`),
      (output) => typeof output === "string" && output.includes(marker),
      "daemon marker on host PTY",
      15_000,
    );
    await waitUntil(
      () => !isPidAlive(daemonPid),
      (gone) => gone === true,
      "daemon exit",
      15_000,
    );
  });

  await check("new command after daemon exit is clean again", async () => {
    const token = `clean-after-${stamp}`;
    const text = await run(`exec "Write-Output '${token}'" -s ${name} --timeout 15000`);
    assert.equal(text.trim(), token, `unexpected output: ${text}`);
    const record = await waitUntil(
      () => lastCommand(run, name),
      (command) => command && command.status !== "running" && (command.command || "").includes(token),
      "post-daemon clean record",
    );
    assert.notEqual(
      record.incomplete,
      true,
      `record after daemon exit must not be incomplete: ${JSON.stringify(record)}`,
    );
  });
} finally {
  let cleanupPid = daemonPid;
  let cleanupStartTime = daemonStartTime;
  if (!cleanupPid && daemonPidFile) {
    // 兜底：exec 后立即断言失败/未走到登记时，仍从 pid 文件读取并校验后清理。
    try {
      const raw = fs.readFileSync(daemonPidFile, "utf8").trim();
      if (/^\d+$/.test(raw)) {
        cleanupPid = Number(raw);
        const stat = readProcStat(cleanupPid);
        if (stat) cleanupStartTime = stat.startTime;
      }
    } catch {
      // pid 文件不存在或不可读：无 daemon 可清理
    }
  } else if (cleanupPid && !cleanupStartTime) {
    const stat = readProcStat(cleanupPid);
    if (stat) cleanupStartTime = stat.startTime;
  }
  killPid(cleanupPid, cleanupStartTime);
  try {
    await run(`terminate -s ${name}`);
  } catch {
    // 终端可能已不存在
  }
  client.close();
  if (workDir) await rm(workDir, { recursive: true, force: true });
}

if (failures > 0) {
  console.error(`FAILED: ${failures} check(s)`);
  process.exitCode = 1;
} else {
  console.log("ALL OK");
}
