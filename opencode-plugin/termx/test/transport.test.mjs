// termx 传输层测试：TCP 行 JSON + hello + 事件分发；并可选跑真实 service。
// 运行：npm test（先 build，再 node --test 跑本目录）。

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

import { connectWith, normalizeEndpoint } from "../dist/termx-rpc.mjs";

/** 等待指定毫秒。 */
function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** 启动一个最小行 JSON 服务器，验证 hello/响应/事件三条路径。 */
function startMockServer() {
  return new Promise((resolve) => {
    const sockets = new Set();
    const server = net.createServer((socket) => {
      sockets.add(socket);
      socket.on("close", () => sockets.delete(socket));
      let buffer = "";
      socket.on("data", (chunk) => {
        buffer += chunk;
        for (;;) {
          const index = buffer.indexOf("\n");
          if (index < 0) return;
          const line = buffer.slice(0, index).replace(/\r$/, "");
          buffer = buffer.slice(index + 1);
          if (!line) continue;
          const message = JSON.parse(line);
          if (message.method === "hello") {
            respond(socket, message.id, { proto: "termx/1", server: "mock", capabilities: [] });
          } else if (message.method === "session.tree") {
            const event = { type: "output", session_id: "s1", seq: 1, ts: "t", data: "aGk=" };
            socket.write(`${JSON.stringify(event)}\n`);
            respond(socket, message.id, { sessions: [], limits: {} });
          } else {
            respond(socket, message.id, { ok: true });
          }
        }
      });
    });
    server.listen(0, "127.0.0.1", () => {
      resolve({
        server,
        sockets,
        port: server.address().port,
        close: () =>
          new Promise((done) => {
            for (const socket of sockets) socket.destroy();
            server.close(() => done());
          }),
      });
    });
  });
}

/** 写一条成功响应。 */
function respond(socket, id, result) {
  socket.write(`${JSON.stringify({ id, ok: true, result })}\n`);
}

test("normalizeEndpoint accepts only loopback host:port", () => {
  assert.equal(normalizeEndpoint("127.0.0.1:1234"), "127.0.0.1:1234");
  assert.equal(normalizeEndpoint("[::1]:1234"), "[::1]:1234");
  for (const bad of ["ws://127.0.0.1:1", "localhost:1", "0.0.0.0:1", "127.0.0.1:0"]) {
    assert.throws(() => normalizeEndpoint(bad), undefined, bad);
  }
});

test("TCP line JSON pairs responses and dispatches events", async () => {
  const mock = await startMockServer();
  const client = await connectWith({
    endpoint: `127.0.0.1:${mock.port}`,
    token: "test-token",
    client: "unit-test",
  });
  try {
    const events = [];
    client.onEvent((event) => events.push(event));
    const tree = await client.request("session.tree", {});
    assert.deepEqual(tree.sessions, []);
    await delay(20);
    assert.equal(events.length, 1);
    assert.equal(events[0].session_id, "s1");
    assert.equal(events[0].type, "output");
  } finally {
    client.close();
    await mock.close();
  }
});

/** 依次尝试环境变量与常见构建目录，找到 service 可执行文件。 */
function findServiceBinary() {
  const exe = process.platform === "win32" ? "termx-service.exe" : "termx-service";
  const root = fileURLToPath(new URL("../../../", import.meta.url));
  const candidates = [
    process.env.TERMX_SERVICE_BIN,
    join(root, "target", "debug", exe),
    join(root, "target", "release", exe),
  ].filter(Boolean);
  return candidates.find((path) => existsSync(path)) ?? null;
}

/** 轮询 port 文件直到 service 就绪。 */
async function waitForPort(configDir, child, timeoutMs = 10_000) {
  const started = Date.now();
  const portFile = join(configDir, "port");
  while (Date.now() - started < timeoutMs) {
    if (child.exitCode !== null) {
      throw new Error(`termx-service 提前退出：code=${child.exitCode}`);
    }
    if (existsSync(portFile)) {
      const port = Number(readFileSync(portFile, "utf8").trim());
      if (Number.isInteger(port) && port > 0) return port;
    }
    await delay(50);
  }
  throw new Error("等待 termx-service 端口超时");
}

/** 轮询 read 直到输出包含标记。 */
async function waitForOutput(client, sessionId, needle, timeoutMs = 5_000) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    const result = await client.request("session.read", {
      session_id: sessionId,
      lines: 80,
      text: true,
    });
    if (result.encoding === "utf8" && result.data.includes(needle)) return result;
    await delay(100);
  }
  throw new Error(`等待输出超时：${needle}`);
}

const serviceBin = findServiceBinary();

test(
  "real service: hello/create/tree/read/send/claim/exec/run",
  { skip: serviceBin ? false : "termx-service binary not found", timeout: 45_000 },
  async () => {
    const configDir = await mkdtemp(join(tmpdir(), "termx-plugin-test-"));
    const { spawn } = await import("node:child_process");
    const child = spawn(
      serviceBin,
      ["--config-dir", configDir, "--port", "0", "--log-enabled", "false"],
      { stdio: "ignore", windowsHide: true },
    );
    let client;
    try {
      const port = await waitForPort(configDir, child);
      const token = readFileSync(join(configDir, "token"), "utf8").trim();
      client = await connectWith({
        endpoint: `127.0.0.1:${port}`,
        token,
        client: "node-test",
      });

      const run = await client.request("session.run", {
        cmd: process.execPath,
        args: ["-e", "process.stdout.write('run-ok')"],
        timeout: 15_000,
      });
      assert.equal(Buffer.from(run.stdout, "base64").toString("utf8"), "run-ok");
      assert.equal(run.exit_code, 0);
      assert.equal(run.timed_out, false);

      const created = await client.request("session.create", { tty: true, name: "default" });
      const sessionId = created.session.session_id;
      assert.ok(sessionId, "session_id");
      assert.equal(created.session.path, "default");

      const tree = await client.request("session.tree", {});
      assert.ok(tree.sessions.some((session) => session.session_id === sessionId));

      const claimed = await client.request("session.claim", { session_id: sessionId });
      assert.equal(claimed.ok, true);

      const attached = await client.request("session.attach", {
        session_id: sessionId,
        view: "events",
      });
      assert.equal(typeof attached.cursor, "number");
      assert.equal(typeof attached.seq, "number");

      const marker = "termx_marker_123";
      await client.request("session.send", {
        session_id: sessionId,
        text: `echo ${marker}`,
        enter: true,
      });
      await waitForOutput(client, sessionId, marker);

      await assert.rejects(
        () =>
          client.request("session.exec", {
            session_id: sessionId,
            command: "echo native",
            timeout: 1_000,
          }),
        (error) => error.code === "unsupported_in_native",
      );

      await client.request("session.terminate", { session_id: sessionId, subtree: true });
    } finally {
      client?.close();
      child.kill();
      await delay(100);
      await rm(configDir, { recursive: true, force: true });
    }
  },
);
