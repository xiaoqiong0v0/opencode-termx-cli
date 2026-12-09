# 会话树与嵌套终端（契约 v1）

- 状态：**已确认（v1）**；relay、阈值、授权、Ctrl-Z、受管 shell 底座已定
- 依据：`AGENTS.md`（完美优先、不兼容、不猜、唯一 manager、会话树、注入授权）
- 关联：`docs/design/MODES.md`（v1）、`docs/specs/PROTOCOL.md`（v2；本契约已并入其中）、`docs/process/STATUS.md`

## 1. 目标

每个交互终端是一个 **session**；session 可以嵌套，形成会话树。要求：

- 任意层嵌套，每层都是**独立 PTY + 独立事件端点 + 独立 token + `parent`**
- 命令边界/退出码/信号/输出归属来自 OS 或带外事件，不做文本或超时猜测
- **层级与资源始终可见**：模型与 UI 都能看到当前 depth、parent、路径与资源占用
- **每新增一层都产生显式警告**；达到硬上限时显式阻断（需授权才能继续）
- 目标机一个 manager（本地 service / 远端与容器 helper 同角色）

## 2. 非目标

- 不做 in-band OSC/文本标记作为主事件源（仅允许受控降级且显式标注）
- 不做静默超时完成判定
- 不改用户 shell 启动脚本/全局变量
- 不做“尽量兼容旧协议/旧客户端”

## 3. 会话模型

```text
manager（每台目标机一个）
  session A  PTY-A  endpoint-A  token-A  parent=null  depth=0
    session B PTY-B  endpoint-B  token-B  parent=A    depth=1
      session C PTY-C endpoint-C token-C  parent=B    depth=2
```

- 每个 session：独立 PTY、独立事件端点与 token、`parent`、`depth`、`path`（如 `A/B/C`）
- 事件统一带 `session_id`；命令 id 在 session 内唯一；转录按 session 树组织
- token 作用域：每个 session 只能写入自己的事件流；父 token 不能被继承用于写父会话
- 层数不设人为上限，但必须有资源护栏（见 §5.3）

## 4. 嵌套机制

### 4.1 触发

受管 shell 准备执行「受支持的交互程序」时替换为 relay 启动：

- 判定条件：**裸名**（`bash`/`sh`/`pwsh`/`termx-*`）、**无脚本参数**、**stdin 是 TTY**
- 不替换：绝对路径（`/bin/bash`）、脚本（`bash script.sh`）、`-c`、`sudo`/`ssh`/`docker exec` 等间接执行
- 不替换的语义：普通子程序，其全部 I/O 属于外层命令（一条命令一段输出）

### 4.2 relay

```
外层 shell ──fork/exec──▶ termx-relay
                            ├─ 申请新 PTY
                            ├─ spawn 受管程序（token + parent）
                            └─ 双向转发字节 + 转发 SIGWINCH/SIGINT/SIGTERM + 回传 exit code
```

- 外层 shell 看到普通子进程，`wait` 得到真实退出码 → POSIX 语义不破
- 内层程序拥有真 PTY（isatty、`/dev/tty`、job control 正常）
- 字节天然隔离：每个 session 的输出只属于自己，不依赖事件顺序切分同一条 PTY
- 任意层嵌套 = relay 递归
- relay 只做通道：不解析文本、不做完成推断

### 4.3 信号与作业控制

- 输入/`Ctrl-C`/`SIGTERM` 送到**当前 session** 的 PTY 前台进程组
- `SIGWINCH` 沿会话链同步
- `Ctrl-Z`：挂起当前子树（语义需在实现前写测试锁定）
- 退出码原样回传；relay 异常退出时终止子树并显式报错

## 5. 可见性

### 5.1 层级

每个 session 暴露：

| 字段 | 说明 |
|---|---|
| `session_id` | 全局唯一 |
| `parent` | 父会话；入口为 null |
| `depth` | 0 = 入口；每嵌套一层 +1 |
| `path` | 人类可读路径（如 `work/1/2`） |
| `state` | created（phase=artifact\|spawn）/ running / waiting_input（仅 injected） / exited / interrupted / error |
| `tty` | I/O 形态：`true` = PTY（可 resize/TUI），`false` = 管道（无 TTY） |
| `runtime` | 受管程序 id/version/sha256/source（`id` 非空 = injected，缺失 = native） |

展示位置：`session.tree` / `session.status` RPC、UI 面包屑与树视图、模型工具输出。

### 5.2 资源

每 session 暴露（子树聚合 + 自身）：

| 指标 | 说明 |
|---|---|
| `pty` | 是否持有 PTY |
| `processes` | 进程数（自身子树） |
| `rss_bytes` | 常驻内存（子树聚合） |
| `fds` | 打开文件描述符数 |
| `children` | 直接子会话数 |
| `created_at` / `last_activity_at` | 时间 |

manager 级汇总：`total_sessions` / `total_pty` / `total_processes` / `total_rss_bytes` / 上限配置。

采样策略：默认按需查询（`session.resources`）；UI 附着时按固定周期采样；阈值跨越时发事件。采样不得阻塞终端 I/O。

### 5.3 警告与阻断

| 事件 | 触发 | 可见性 |
|---|---|---|
| `depth_warning` | 新建 session 使 `depth >= 1`（每多一层必发） | 模型工具输出 + UI |
| `resource_warning` | 任一指标超过软阈值 | 模型 + UI |
| `depth_blocked` / `resource_blocked` | 超过硬上限 | 拒绝创建，附原因与解除方式 |

- 警告结构统一：`{ code, severity: info|warn|block, session_id, depth, metrics, message }`
- 模型侧：创建/查询结果里必须带 `warnings[]`，不能只弹 UI
- UI 侧：树视图标出 depth 与资源，超阈值高亮；创建子会话前展示警告描述
- 超限默认阻断；解除需显式参数（如 `allow_depth=true`）且走授权流程
- 阈值可配置（`max_depth` / `max_sessions` / `max_subtree_rss` / `max_processes`），默认值在实现前定稿

## 6. 协议要点（已并入 `PROTOCOL.md` v2，以该文件为准）

```text
session.create(parent?, tty?, runtime_id?, allow_depth?, ...) -> { session, warnings[] }
session.run(parent?, tty?, cmd, args?, cwd?, env?, timeout?, keep?) -> { stdout, stderr, exit_code?, signal?, timed_out, truncated, session_id? }
session.tree() -> { sessions: [SessionInfo], limits }
session.status(session_id) -> SessionInfo
session.resources(session_id? | subtree=true) -> ResourceSnapshot
session.attach(session_id) / session.terminate(session_id, subtree?)
```

```text
SessionInfo {
  session_id, parent?, depth, path, state, tty,
  runtime { id, version, sha256, source },
  resources { pty, processes, rss_bytes, fds, children },
  warnings[]
}

事件：session.created / session.exited / session.depth_warning /
      session.resource_warning / session.blocked
```

- 所有事件带 `session_id`；命令事件带 `session_id + command_id`
- 寻址：必须显式给出 `session_id` 或 `path`（无隐式焦点）；`exec`/`read`/`send` 作用于指定 session；`read` 默认最后 100 行（`-n/--lines`），另有 `--diff`/`--grep`/`--delay`/`--lag`/`--text`/`--source buffer|history`

## 7. 注入与授权

- 模式判定：`tty` 决定 I/O 形态（`true` = PTY / `false` = 管道）；`runtime_id` 是否存在决定是否注入（无 → native；有 → injected，需 `allow_injection` 且 `tty` 为 true）（见 `docs/process/STATUS.md`）
- 创建入口（CLI）：`local [<cmd>...]` / `ssh <user@host[:port]>` / `docker <container> [--shell sh]`（均 `--tty/--no-tty`、`--runtime ID` + `--allow-injection`）/ `run "<cmd>" [--parent <id|path>] [--tty|--no-tty] [--timeout 120000] [-c/--cwd] [--env K=V] [--keep]`（一次性 native，默认管道、结束默认自动删除会话）；新会话名一律 `--name <path段>`（默认 `default`），已有会话一律 `-s, --session <id|path>` 定位
- 注入写目标（本地/SSH/容器）必须显式授权：模型发起需审批，UI 发起展示警告后执行
- 产物按 `id + version + sha256` 内容寻址缓存；提供清理入口；清理不触碰运行中会话
- 注入失败必须显式：报错，或降级为 `native` 并附 `injection_*` 错误/警告，不得伪装

## 8. 失败与降级

| 场景 | 要求 |
|---|---|
| relay 崩溃/异常退出 | 终止子树、发 `error`/`interrupted` 终态、清理 token/端点 |
| manager 断线/重启 | 客户端明确收到状态；不静默悬挂 |
| 注入失败（只读/noexec/架构不符） | 显式错误 + 可选降级 native（附 `injection_*`） |
| 资源超限 | 阻断新会话/新层，显式原因；不杀已有会话 |

## 9. 验收标准（确认后作为实现门禁）

1. `session.tree` 返回每层 `depth/parent/path/resources`；创建第 2 层返回 `depth_warning`，第 3 层同样必发警告。
2. 超软阈值发 `resource_warning`（模型工具输出可见）；超硬上限返回 `blocked` 并给出解除方式。
3. relay：3 层嵌套下 `exit 7` 逐层回传 7；`Ctrl-C` 只影响当前 session；`resize` 沿链传播；`vim`/`python` REPL 正常。
4. 断线/崩溃后无孤儿进程与残留端点；token 不可跨会话写。
5. 注入失败时错误明确且不静默降级；降级为 native 必须显式（`injection_*` 在模型与 UI 可见）。
6. 原生模式（不注入）：`send + read`（默认最后 100 行（`-n/--lines`），或 `--diff`/`--grep`）可用，不产生任何推断标记；不连事件通道。

## 10. 风险与未决

1. relay 等价于小型终端复用器：raw/回显、流控、半关闭、信号、窗口，需要真机矩阵测试
2. `Ctrl-Z`/作业控制的跨层语义需先写测试再实现
3. token 作用域与防伪造（子会话不能写父事件流）
4. 资源采样成本（按需 + 附着时周期采样的折中）
5. 模型语义变化：嵌套后「一个命令一个输出」按 session 计；工具需要会话路径
6. 阈值默认值与阻断策略需用户确认
7. 受管 shell 的许可/构建/分发（如 bash GPLv3）需决策

## 11. 落地阶段（确认后）

1. 协议定稿：session 树、事件带 session_id、寻址、token 作用域、warnings
2. relay 最小实现（Linux PTY）：嵌套、exit code、信号、resize、EOF
3. 受管 shell 替换规则接入 relay
4. manager：session 树、资源采集、警告/阻断、清理
5. 注入：产物投递（本地/SSH/容器）+ 授权 + 缓存清理
6. e2e：3 层嵌套、信号、resize、资源警告、断线清理、注入失败

## 12. 已确认决策（v1）

| 项 | 决策 |
|---|---|
| 嵌套路由 | **relay**：独立 PTY + 字节转发 + 信号/窗口转发 + exit code 回传 |
| 深度 | depth ≥ 1 起**每层必发警告**；默认硬上限 **8**（`max_depth` 可配） |
| 资源默认阈值 | sessions 64 / processes 256 / subtree RSS 2 GiB / fd 4096（均可配） |
| 超限 | 默认**阻断**；`allow_depth`/`allow_resource` 显式授权可解除，仅本次生效 |
| `Ctrl-Z` | 挂起**当前子树**（实现前先写测试锁定） |
| 受管 shell 底座 | **fork bash（termx-bash）**：兼容优先、独立源码仓、GPLv3（源码随产物公开）；协议与 runtime 解耦，后续可换自研实现 |

### 12.1 版本与替换约束

- 受管 shell 是独立产物（类似 `termx-pwsh`），由 runtime manifest 声明 `id/version/platform/arch/sha256/protocol_version`
- runner 与 factory 只依赖协议，不依赖具体 shell 实现；替换底座不改协议
