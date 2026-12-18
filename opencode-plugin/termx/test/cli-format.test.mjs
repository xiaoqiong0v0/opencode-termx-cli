// CLI 纯文本格式测试：exec/transcript 的 interactive 标记文本。
import assert from "node:assert/strict";
import test from "node:test";

import { handleCliCommand } from "../dist/cli.js";
import { createI18n } from "../dist/i18n.js";

const ctx = { sessionID: "cli-format-test" };
const t = createI18n("en");

/** 构造只返回固定 RPC 结果的 CLI 环境。 */
function depsFor(method, result) {
  return {
    t,
    exec: { timeoutMs: 15_000, pollMs: 200 },
    client: async () => ({
      request: async (actual) => {
        assert.equal(actual, method);
        return result;
      },
    }),
  };
}

test("formatExec adds interactive header only for interactive results", async () => {
  const base = {
    command_id: "cmd-1",
    status: "done",
    output: "Name:GOT=Alice\r\n",
    exit_code: 0,
    incomplete: true,
    timed_out: false,
  };
  const interactive = await handleCliCommand(
    "exec \"$x = Read-Host 'Name'\"",
    ctx,
    depsFor("session.exec", { ...base, interactive: true }),
  );
  assert.match(
    interactive,
    /^\[termx exec\] status=done exit_code=0 incomplete=true interactive=true\n\nName:GOT=Alice$/,
  );

  const plain = await handleCliCommand(
    "exec \"Write-Output 'warm'\"",
    ctx,
    depsFor("session.exec", {
      ...base,
      output: "warm\r\n",
      incomplete: false,
    }),
  );
  assert.equal(plain, "warm");

  const explicitFalse = await handleCliCommand(
    "exec \"Write-Output 'warm'\"",
    ctx,
    depsFor("session.exec", {
      ...base,
      output: "warm\r\n",
      incomplete: false,
      interactive: false,
    }),
  );
  assert.equal(explicitFalse, "warm");
});

test("formatTranscript includes interactive in command flags", async () => {
  const text = await handleCliCommand(
    "transcript -s default",
    ctx,
    depsFor("session.transcript", {
      commands: [
        {
          command_id: "cmd-1",
          command: "$x = Read-Host 'Name'; Write-Output \"GOT=$x\"",
          started_at: "2026-11-02T09:00:00Z",
          ended_at: "2026-11-02T09:00:01Z",
          status: "done",
          output: "Name:GOT=Alice\n",
          exit_code: 0,
          source: "shell_integration",
          incomplete: true,
          interactive: true,
        },
        {
          command_id: "cmd-2",
          command: "Write-Output 'warm'",
          started_at: "2026-11-02T09:00:02Z",
          ended_at: "2026-11-02T09:00:03Z",
          status: "done",
          output: "warm\n",
          exit_code: 0,
          source: "shell_integration",
        },
      ],
    }),
  );
  assert.match(text, /\[done incomplete interactive\]/);
  assert.match(text, /\[done\]\nWrite-Output 'warm'/);
  assert.ok(!text.includes("warm\n\nName:GOT"), "blocks must stay separated");
});
