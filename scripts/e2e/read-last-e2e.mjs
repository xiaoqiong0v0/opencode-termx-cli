// read/transcript e2e：对 termx-service 验证最新命令记录、read 行数/检索与
// transcript limit/运行中状态。只使用 termx-pwsh 终端。
//
// 用法：node scripts/e2e/read-last-e2e.mjs <config-dir>
// 说明：<config-dir> 为 termx-service 的配置目录（含 port/token），由
// run-termx-e2e.ps1 驱动（启动 service → 传入 config 目录 → 收集退出码）。
import assert from "node:assert/strict";

import { handleCliCommand } from "../../opencode-plugin/termx/dist/cli.js";
import { createI18n } from "../../opencode-plugin/termx/dist/i18n.js";
import { discoverFrom, getClient } from "../../opencode-plugin/termx/dist/termx-rpc.mjs";

const configDir = process.argv[2];
if (!configDir) {
  console.error("用法: node scripts/e2e/read-last-e2e.mjs <config-dir>");
  process.exit(2);
}
const ctx = { sessionID: `read-last-e2e-${Date.now()}`, ask: async () => {} };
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

const connection = discoverFrom(configDir);
const client = await getClient({
  ...connection,
  client: "read-last-e2e",
  rootSessionId: ctx.sessionID,
});
const deps = {
  t,
  cursors: new Map(),
  exec: { timeoutMs: 15_000, pollMs: 200 },
  client: async () => client,
};
const run = (line) => handleCliCommand(line, ctx, deps);
const name = `readlast-${Date.now()}`;
const token = `CMDTOKEN_${Date.now()}_${Math.random().toString(16).slice(2)}`;
const outputs = ["alpha-read-last-1", "beta-read-last-2", "gamma-read-last-3"];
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
  const created = await run(`local --runtime termx-pwsh --allow-injection --name ${name}`);
  assert.match(created, /^session_id=/, `local failed: ${created}`);
  assert.ok(await waitInteractive(run, name), "termx-pwsh did not reach waiting_input");
  assert.ok(await warmup(run, name), "termx-pwsh warmup exec failed");

  for (let i = 0; i < outputs.length; i += 1) {
    const out = await run(
      `exec "Write-Output '${outputs[i]}' # ${token}-${i + 1}" -s ${name} --timeout 15000`,
    );
    assert.equal(out.trim(), outputs[i], `exec ${i + 1} output mismatch: ${out}`);
    assert.ok(!out.includes(token), "exec echoed command text");
  }

  await check("transcript --limit 2 returns the latest two commands", async () => {
    const result = JSON.parse(await run(`transcript -s ${name} --limit 2 --json`));
    const commands = result.commands || [];
    assert.equal(commands.length, 2);
    assert.equal(commands[0].output.trim(), outputs[1]);
    assert.equal(commands[1].output.trim(), outputs[2]);
    assert.ok(!commands.some((command) => command.output.includes(token)), "command text leaked");
  });

  await check("read -n returns recent output including all completed results", async () => {
    // Linux PSReadLine 逐字符重绘会占用较多行，取足够行数覆盖最近三条命令输出。
    const text = await run(`read -s ${name} -n 500 --text`);
    for (const out of outputs) assert.ok(text.includes(out), `missing ${out}: ${text}`);
  });

  await check("read --grep filters the retained output", async () => {
    const text = await run(`read -s ${name} --grep beta-read-last-2 --text`);
    assert.ok(text.includes(outputs[1]), `grep missed expected line: ${text}`);
    assert.ok(!text.includes(outputs[0]), `grep returned unrelated line: ${text}`);
  });

  await check("running exec is visible in transcript before completion", async () => {
    await run(`exec "Start-Sleep -Seconds 6" -s ${name} --async`);
    let running = false;
    for (let i = 0; i < 25; i += 1) {
      const result = JSON.parse(await run(`transcript -s ${name} --limit 1 --json`));
      const commands = result.commands || [];
      running = commands[commands.length - 1]?.status === "running";
      if (running) break;
      await sleep(150);
    }
    assert.ok(running, "sleep command did not become running");
  });
} finally {
  try {
    await run(`terminate -s ${name}`);
  } catch {
    // 终端可能已不存在
  }
  client.close();
}

if (failures > 0) {
  console.error(`FAILED: ${failures} check(s)`);
  process.exitCode = 1;
} else {
  console.log("ALL OK");
}
