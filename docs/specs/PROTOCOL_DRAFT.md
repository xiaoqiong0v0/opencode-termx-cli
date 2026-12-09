# 协议草案：会话树与两种模式

- 状态：**草案**（未实现；实现后并入 `docs/specs/PROTOCOL.md` 并删除本文件）
- 依据：`AGENTS.md`、`docs/design/MODES.md`（v1）、`docs/design/SESSION_TREE.md`
- 原则：无向下兼容包袱；字段可破坏式演进；原生模式不做判断

## 1. 对象

### 1.1 Session

```jsonc
{
  "session_id": "01J...",
  "parent_session_id": null,
  "depth": 0,
  "path": "work",
  "state": "running",            // running | waiting_input | exited | interrupted | error
  "runtime": {
    "mode": "native",            // native | injected
    "id": null,                  // injected 时：termx-bash / termx-pwsh
    "version": null,
    "sha256": null,
    "source": "local"            // local | upload | cache
  },
  "resources": {
    "pty": true,
    "processes": 3,
    "rss_bytes": 12345678,
    "fds": 12,
    "children": 0
  },
  "created_at": "RFC3339",
  "last_activity_at": "RFC3339",
  "warnings": []
}
```

- `terminal_id` 不再作为对外主键；统一用 `session_id`（破坏式变更）
- `path` 由父路径 + 序号生成，人类可读；模型/UI 都可用 `session_id` 或 `path`

### 1.2 Warning

```jsonc
{ "code": "depth_warning", "severity": "warn", "session_id": "...", "depth": 2,
  "metrics": { "rss_bytes": 0 }, "message": "..." }
```

- `severity`: `info | warn | block`
- 所有创建/查询响应必须带 `warnings[]`（模型与 UI 同源）

## 2. RPC

| 方法 | 参数 | 返回 |
|---|---|---|
| `session.create` | `parent_session_id?`, `runtime_mode`, `runtime?{id}`, `cmd?/args?`, `ssh?`, `docker?`, `name?`, `cols?/rows?`, `allow_depth?`, `allow_injection?` | `{ session, warnings }` |
| `session.tree` | — | `{ sessions, limits }` |
| `session.status` | `session_id` | `Session` |
| `session.resources` | `session_id?`, `subtree?` | `{ resources, limits }` |
| `session.attach` / `detach` | `session_id` | `{ ok }` |
| `session.claim` / `release` | `session_id`, `force?` | `{ ok }` |
| `session.send` | `session_id`, `data(base64)?` / `text?`, `enter?` | `{ ok }` |
| `session.read` | `session_id`, `tail?`, `diff?`, `delay?`, `lag?`, `text?` | `{ data, encoding, cursor, changed?, dropped? }` |
| `session.resize` | `session_id`, `cols`, `rows` | `{ ok }` |
| `session.signal` | `session_id`, `signal` | `{ ok }` |
| `session.terminate` | `session_id`, `subtree?` | `{ ok }` |
| `session.inject` | `session_id`, `runtime`, `allow_injection?` | `{ warnings }`（仅允许“新会话注入”，不原地升级） |

### 2.1 `session.read` 语义

- `--tail` 与 `--diff` 互斥；都不给时默认 `--diff`
- `diff`：按客户端游标增量，返回新 `cursor`；`send` 不重置游标
- 新 attach 客户端游标从当前时刻开始
- `delay`/`lag` 单位 ms，范围 0–900000（可配置上限），越界报 `bad_request`
- `lag`：条件满足后再等 L 毫秒返回；条件等待超时返回 `changed=false`
- `text=true` 完全剥离 ANSI；默认 `encoding=base64`（raw）
- 丢弃：`dropped:true` + `dropped_range:{from_cursor,to_cursor}`，不伪装连续

### 2.2 原生模式不支持的方法

`session.exec`、`session.transcript`、`session.read --last`、`session.wait` 等命令级能力 → 错误码 `unsupported_in_native`，不静默降级。

## 3. 事件

```text
session.created   { session }
session.started   { session_id }
output            { session_id, seq, data(base64) }       // 原始字节
exited            { session_id, exit_code }
interrupted       { session_id, signal, source }
error             { session_id, code, message }
waiting_input     { session_id, confidence, reason }      // 仅 injected
interactive_changed { session_id, active, pid, pgid, command } // 仅 injected
depth_warning     { code, severity, session_id, depth, message }
resource_warning  { code, severity, session_id, metrics, message }
session.blocked   { code, reason, limits }
```

- 所有事件带 `session_id`；`seq` 在 session 内单调递增
- 原生模式不产生 `waiting_input` / `interactive_changed` / 任何完成推断事件

## 4. 错误码（新增）

| code | 场景 |
|---|---|
| `unsupported_in_native` | 原生模式调用了命令级能力 |
| `depth_blocked` | 超过深度硬上限且未授权 |
| `resource_blocked` | 超过资源硬上限 |
| `runtime_unavailable` | 注入产物不可用（架构/权限/只读） |
| `injection_denied` | 未授权注入 |
| `injection_failed` | 投递/校验失败 |

## 5. 授权与默认限额

- 注入写目标：`allow_injection` 显式授权；模型发起需审批，UI 展示警告后执行
- 超深度/超资源：`allow_depth` / `allow_resource` 显式授权；默认阻断；仅本次生效
- 默认限额（可配置）：`max_depth=8`、`max_sessions=64`、`max_processes=256`、`max_subtree_rss=2 GiB`、`max_fds=4096`
- 原生模式 raw 环形缓冲默认 4 MiB，覆盖时返回 `dropped:true` + 区间
- `Ctrl-Z`：挂起当前子树（relay 实现；测试锁定）

## 6. 待并入 PROTOCOL.md 的前置条件

- [ ] SESSION_TREE 未决项定稿（relay/Ctrl-Z/阈值）——已定 v1
- [ ] 资源采样口径（按需/周期）与缓冲丢弃策略
- [ ] 实现与 e2e 门禁通过后再合并，避免文档先行造成“已实现”误解
- [ ] **多语言**：新增命令/参数/错误码必须中英成对各一份（`AGENTS.md` 第 13 条）；原生模式与 docker native 的 CLI 帮助/错误文案在实现时同批补齐
- [ ] docker native（`--docker`）按本草案用 `send`/`read` 重做，不复用旧的 `exec` 纯 PTY 实现（旧改动已备份 `.tmp/patches/`）
