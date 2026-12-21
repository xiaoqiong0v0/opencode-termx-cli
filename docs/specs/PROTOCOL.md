# 协议规格：termx protocol

> **协议（设计冻结；M1 已实现 native manager 主体）**
> 自 M0 起本文件为唯一权威；M1 起按本文实现。旧实现的字段/RPC/配置**不留兼容层、不留别名**。

- 状态：**设计冻结**（M0）；破坏式演进。
- 依据：`AGENTS.md`（完美优先、不做兼容、禁止猜、原生模式不判断、会话树、层级/资源可见、多语言）
- 关联设计文档（语义契约以它们为准，本文只定义线协议）：
  - `docs/design/MODES.md`（已确认）——原生 / 注入两种模式与 `session.read` 语义
  - `docs/design/SESSION_TREE.md`（已确认）——会话树、relay、阈值、`Ctrl-Z`
  - 原协议草案（会话树与两种模式）内容已并入本文，草案文件已删除
- 本文件是**术语、状态、事件、RPC、错误码的唯一权威**；`docs/process/REQUIREMENTS.md`、`docs/design/ARCHITECTURE.md` 中出现的状态/事件名以本文为准。

## 0. 与旧实现的破坏式差异

| 旧实现 | 本契约 |
| --- | --- |
| 对外主键（旧 ID 字段） | `session_id`；旧主键名与旧 RPC 前缀全文不再出现 |
| 终端级 RPC 前缀 | 统一 `session.*`（无别名、无兼容层） |
| 定位器（旧形状） | `session_id` 或 `path`（见 §8.2） |
| 无模式概念 | `tty`（I/O 形态）+ `runtime_id`（存在即 injected，见 §7） |
| 命令级能力默认可用 | `session.exec` / `session.transcript` 仅 injected；native 返回 `unsupported_in_native` |
| 无层级/资源护栏 | `depth` / `path` / `resources` / `warnings` + 限额与授权（见 §10） |

主协议标识为 `termx/1`（见 §15）。

## 1. 范围

- 客户端（opencode adapter / Web / CLI）与 `termx-service` 之间的本机通信。
- `termx-service` 与远端 `termx-helper` 的握手与降级（复用同一事件语义）。
- **仅本机**：TCP 绑定环回地址（`127.0.0.1` / `::1`），不监听外部地址、不做跨机访问。
- 会话树（嵌套 session、relay、层级/资源可见，见 §10）与注入产物投递（见 §11）。

## 2. 传输

- 统一使用**本机 TCP**：`127.0.0.1:<port>`（IPv6 为 `[::1]:<port>`）。
- 仅绑定环回地址，拒绝非环回连接；端口默认值由配置提供，避免硬编码。
- 帧：每行承载一个完整 JSON 对象（JSON Lines；容忍空行与行首/行尾空白）。二进制载荷用 base64。
- 单帧上限可配置；超限视为 `bad_request`。
- 不提供 Unix socket / named pipe 客户端传输（后续如需再评估）。

### 2.1 Web 面板

- 当前 `CurrentService` 在 `web.port > 0` 时直接提供本机 HTTP 面板（静态页 + `/api/*` JSON，无 WebSocket/SSE）；浏览器不接触 manager token，只通过 Web 服务端复用同一 `session.*` 语义。
- 默认绑定 `127.0.0.1:web.port`（回环免登录）；`allow_remote=true` 时绑定 `0.0.0.0` 且必须配置 `TERMX_WEB_PASSWORD`，非回环请求需经 `/login` 登录 Cookie 鉴权（详见 `docs/specs/CONFIG.md`）。

## 3. 鉴权

- 服务启动生成随机 token，写入仅当前用户可读的 token 文件（服务启动时显式指定的配置目录下的 `token`；Unix `0600`；Windows protected owner-only DACL——仅当前用户 SID 完全控制、去掉继承，等价 SDDL `O:<sid>D:P(A;;FA;;;<sid>)`；默认路径与 `--token-file` 自定义路径一致，复用已有非空文件时先收紧 ACL 再读取，失败显式报错；仅收紧文件本身，不改父目录 ACL）。
- 服务端 token 优先级：`--token-file` > 非空 `TERMX_TOKEN` > `<config-dir>/token`（缺失时生成）。
- 客户端必须显式提供配置目录（`--config-dir` / 非空 `TERMX_CONFIG_DIR`），不回退平台默认目录；客户端 token 优先级：`--token` > `TERMX_TOKEN` > `TERMX_TOKEN_FILE` 指定的文件 > `<config-dir>/token`。
- token 同目录随机后缀临时文件原子写入：Unix 创建时即 `0600`，Windows 创建时原子应用 owner-only DACL，再在同一句柄写入内容、`sync_all` 并 `rename` 替换；失败清理临时文件（清理失败并入错误）且不破坏已有 token。轮换 = 删除 token 文件或显式轮换（后续），旧 token 即失效；不写日志。
- token 经首帧 `hello.token` 校验；当前 TCP 传输不读取 `Authorization` 头。
- 仅接受环回连接；非环回拒绝。握手失败返回 `auth_failed` 并断开；无匿名访问。

### 3.1 token 作用域（manager 全局）

- token 是 **manager 级凭据**：持有者可对**任意** session 执行只读与附着方法（`tree` / `status` / `resources` / `read` / `attach` / `detach` / `transcript`），不存在按会话划分的连接身份或角色。
- **输入由 lease 控制**：写入（`send`）与输入权变更（`claim` / `release`）必须持 lease，见 §8.2；未持有 → `permission_denied`。
- `hello` 只携带 `{ proto, token, client }`，不携带任何连接级身份；连接建立后该凭据固定，后续帧不可更换。
- 每个 session 有独立事件端点与端点 token（见 §10.1，供 relay/helper 的事件通道使用）；**客户端访问一律使用 manager token**，端点 token 不参与客户端鉴权，也不产生按会话的访问差异。

## 4. 消息框架

三类消息：request / response / event。

```jsonc
// request
{ "id": "c-001", "method": "session.create", "params": { /* ... */ } }

// response ok
{ "id": "c-001", "ok": true, "result": { /* ... */ } }

// response err
{ "id": "c-001", "ok": false, "error": { "code": "not_found", "message": "...", "retryable": false } }

// event
{ "type": "output", "session_id": "01J...", "seq": 42, "ts": "2026-11-02T09:00:00.000Z", "data": "..." }
```

- `id` 由客户端生成，同一连接内唯一，用于配对请求/响应。
- 事件无 `id`；以 `session_id` + `seq` 定位。
- 时间戳 `ts` 为 RFC3339 UTC。
- **时间单位统一为毫秒（ms），字段/参数名不带毫秒单位后缀**（`timeout`、`older_than`、`delay`、`lag` 等）；文档与帮助中只写“单位 ms”，避免模型误判其它参数为秒。
- 每个 text frame 一个 JSON；不用长连接分帧拼接。
- **连接级错误帧**：无法归属到具体请求时发送 `{ "id": "", "ok": false, "error": {...} }`；客户端以 `id` 是否为空区分「连接级错误」与「请求响应」。事件投递队列溢出复用该形状：先发 `id:""`、`code:"limit_exceeded"`、`retryable:true`，随后关闭连接；客户端视为连接级失败，重连后按游标补齐。未来连接级错误同样 `id` 留空，不引入独立 close reason。

## 5. 对象

### 5.1 Session

```jsonc
{
  "session_id": "01J...",
  "parent": null,
  "depth": 0,
  "path": "work",
  "state": "running",            // created | running | waiting_input | exited | interrupted | error
  "phase": null,                 // created 时：artifact（投递中）| spawn（启动中）；就绪后 null
  "tty": true,                   // true = PTY（可 resize/TUI）；false = 管道（无 TTY）
  "runtime": {
    "id": null,                  // 非空 = injected（如 termx-pwsh / termx-bash）；null = native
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

- `session_id` 是唯一对外主键；旧 ID 字段与旧 RPC 前缀全文不再出现（破坏式变更，无别名）。
- `path` 由父路径 + `name`（或序号）生成（如 `work/1/2`），**全局唯一且不可变**（无 rename）；所有 `session.*` 方法可接受 `session_id` 或 `path` 寻址，两者同时给时 `session_id` 优先。
- `resources` 为**子树聚合 + 自身**口径（见 §10.2）。
- `warnings[]`：创建/查询响应必须带（模型与 UI 同源可见，不能只弹 UI）。

### 5.2 Warning

```jsonc
{ "code": "depth_warning", "severity": "warn", "session_id": "...", "depth": 2,
  "metrics": { "rss_bytes": 0 }, "message": "..." }
```

- `severity`: `info | warn | block`
- 警告结构统一：`{ code, severity, session_id, depth, metrics, message }`

### 5.3 默认限额（均可配置，见 `docs/specs/CONFIG.md`）

| 项 | 默认 |
| --- | --- |
| `max_depth` | 8 |
| `max_sessions` | 64 |
| `max_processes` | 256 |
| `max_subtree_rss` | 2 GiB |
| `max_fds` | 4096 |
| `maxOneshotChildren`（每父会话并发 `session.run`） | 3 |
| raw 环形缓冲（每 session） | 4 MiB |
| `delay` / `lag` 上限 | 900000 ms（15 分钟） |

超限行为见 §10.3；越界报错见 §8.4。

## 6. 生命周期与状态

### 6.1 三个正交维度

| 维度 | 取值 | 说明 |
| --- | --- | --- |
| 生命周期 | `created` → `running` → `exited` / `interrupted` / `error` | 终态唯一，之后拒绝输入 |
| 交互对象 | `none` / `interactive` | **仅 injected**：前台交互对象的 pid/pgid/command；是否“在等输入”由 `state=waiting_input` 表达 |
| 附着 | `attached` / `detached` | **每客户端**维度，不影响 session 运行 |

- `Session.state` 取值：`created | running | waiting_input | exited | interrupted | error`；`created` 期间 `phase=artifact|spawn`（投递中/启动中），就绪后发 `session.started` 并转 `running`。
- 创建失败（投递/启动）从 `created` 直接进入 `error`，不伪造 `running`。
- 终态集合：`exited`（自然退出，带 `exit_code`）、`interrupted`（信号/控制中断，带 `signal`、`source`）、`error`（失败，带 `code`）。
- 终态事件只发一次；终态后按 §17 契约返回，不再发终态。
- native 的 `state` 只在 `running` 与终态之间变化（不产生 `waiting_input`）。

## 7. 运行模式（`tty` + `runtime_id`）

模式由两个正交字段表达（契约见 `docs/design/MODES.md`）：

- `tty: boolean` 决定 **I/O 形态**：`true` = PTY（可 `resize`、可跑 TUI）；`false` = 管道（普通程序，无 TTY，`resize` 为空操作）。创建默认：`local`/`ssh`/`docker` 为 `true`，`session.run` 为 `false`。
- `runtime_id` 是否存在决定**是否注入**：无 `runtime_id` → native；有 `runtime_id`（如 `termx-pwsh` / `termx-bash`）→ injected（需 `allow_injection` 授权，且 `tty` 必须为 true——runtime 目前只支持 PTY）。native/injected 是推导结果，不作为独立字段传输。

### 7.1 native（原生 / raw）

- 只提供原始输入/输出：`create` / `send` / `read`（lines、diff、grep、delay、lag、text）/ `resize` / `signal` / `terminate` / `status` / `attach` / `detach`。
- **不做任何判断**：无命令边界、无完成判定、无交互识别；不产生 `incomplete` / `interactive` 等推断标记，结果中也不出现这些字段。
- 命令级能力一律拒绝：`session.exec`、`session.transcript` → 错误码 `unsupported_in_native`，**不静默降级**。`session.run`（§8.6）本身就是 native 的一次性执行，不返回该错误。
- 不支持的**等待类** flag（如 `--wait`）传入时忽略、不报错（与上述命令级能力的显式拒绝区分，见 `MODES.md` §1.2–1.3）。
- `status` 只报进程/连接存活与只读进程树信息，不报“命令完成”。

### 7.2 injected（注入 / 受管）

- 事件驱动（`A/B/C/D/O/X` 等带外事件）：命令边界、真实退出码、输出归属由事件与 OS 决定。
- 提供 `session.exec`（有界等待）、`session.transcript`、交互事件（`waiting_input` / `interactive_changed`）、`incomplete` 标记。
- **精确路径不得带降级标记**；注入失败必须显式（报错，或降级为 native 并附 `injection_*` 错误/警告，见 §11.4）。
- 产物（受管 shell 等）按 §11 投递与授权。

### 7.3 模式选择

| 入口 | 行为 |
| --- | --- |
| 模型创建 | 指定 `tty`（I/O 形态）；注入由 `runtime_id` 存在决定，`injected` 需授权（`allow_injection`） |
| UI 创建 | 选择 `tty`；带 `runtime_id` 注入时展示警告（写目标 + 层级/资源提示）后执行 |
| 已存在 session | `tty` 与注入能力固定；切换 = 新会话（不原地升级） |

## 8. RPC

### 8.1 连接级 / 服务级方法

| 方法 | 参数 | 返回 |
| --- | --- | --- |
| `hello` | `{ proto, token, client }` | `{ proto, server, capabilities }` |
| `runtime.list` | `{}` | `{ runtimes: [{ id, name, version, platform, arch, available }] }`（只含当前平台兼容项，不含本机路径） |
| `ssh.history.list` / `ssh.history.remove` / `ssh.history.clear` | `{}`（见下注） | 见下注 |

- `ssh.history.*`：持 manager token 即可调用（manager 全局访问）；去重键 `host + port + user`；字段只含 `host/port/user/auth_type/use_count/last_used`，**不含**密码/口令/私钥路径；存储与锁见 `docs/specs/CONFIG.md` §3.3。
- **已定**：
  - 不提供 opencode 会话列表方法；需要时用 `session.tree`。
  - 不提供独立订阅方法：事件投递只依附 `session.attach`（可对多个 session 分别 attach）。
  - 不提供会话绑定迁移：会话归 manager 所有；换客户端用 `session.attach` + `claim`/`release`。
  - 不提供独立 `list`：由 `session.tree` 承担（见 §8.2）。
  - 不提供独立 `output`：一次性输出/检索并入 `session.read` 的 `grep` 模式（见 §8.4）。
  - 不提供独立等待方法：等待语义由 `session.read --diff --lag`、`session.exec --timeout` 与 `session.run`（一次性等待进程 `exited`）表达。

### 8.2 `session.*` 方法

| 方法 | 参数 | 返回 |
| --- | --- | --- |
| `session.create` | `parent?`（`session_id` 或 `path`，id 优先）, `tty?`（默认 `true`；`session.run` 默认 `false`）, `runtime_id?`（存在即 injected，需 `allow_injection` 且 `tty=true`）, `cmd?/args?`, `cwd?/env?`, `ssh?`, `docker?`, `name?`（创建时给 `path` 用的一段）, `force?`, `idle_timeout?`, `cols?/rows?`, `allow_depth?`, `allow_injection?` | `{ session, warnings }` |
| `session.run` | `parent?`, `tty?`（默认 `false`）, `cmd`, `args?`, `cwd?`, `env?`, `timeout?`（默认 `120000`，禁止 `0`，上限 `900000`）, `keep?`（默认 `false`） | `{ stdout, stderr, exit_code?, signal?, timed_out, truncated, session_id? }`（语义见 §8.6） |
| `session.tree` | `states?` | `{ sessions, limits }` |
| `session.prune` | `states?`, `older_than?` | `{ pruned }`（仅清理终态会话；不影响运行中会话） |
| `session.status` | `session_id` | `Session` |
| `session.resources` | `session_id?`, `subtree?` | `{ resources, limits }` |
| `session.attach` / `session.detach` | `session_id`, `view? ("events"\|"screen")`, `since_seq?` | `{ session, seq, cursor, snapshot? }` |
| `session.claim` / `session.release` | `session_id`, `force?` | `{ ok }` |
| `session.send` | `session_id`, `data(base64)?` / `text?`, `enter?` | `{ ok }` |
| `session.read` | `session_id`, `lines?`（最后 N 行，默认 100）, `diff?`, `grep?`（pattern 字符串）, `nth?`, `only_matches?`, `delay?`, `lag?`, `text?` | `{ data, encoding, cursor, changed?, dropped? }` |
| `session.resize` | `session_id`, `cols`, `rows` | `{ ok }` |
| `session.signal` | `session_id`, `signal` | `{ ok }` |
| `session.terminate` | `session_id`, `subtree?` | `{ ok }` |

约束：

- **寻址**：所有 `session.*` 方法接受 `session_id` 或 `path`；两者同时给时 `session_id` 优先；两者都缺 → `bad_request`；解析不到 → `not_found`。`session.create` 的 `parent` 同样接受 `session_id` 或 `path`（同给以 id 优先）。
- **事件投递**：`session.attach` 后该连接开始接收该 session 的事件；`session.detach` 后停止。同一连接可 attach 多个 session；不存在独立的订阅方法。
- **输入 lease**：`session.claim` 取得输入 lease，同一 session 同时只有一个 owner；`force` 抢占、claim 成功、release 都广播 `lease_changed{session_id, action: acquired|released|revoked, owner, previous_owner}`；未 claim 或非 owner 的 `send` → `permission_denied`。
- `session.send`：`data` 与 `text` 二选一（同传取 `data`）；`text` 按 UTF-8；`enter=true` 追加换行（`tty=true` 用 `\r`、`tty=false` 用 `\n`）；**原样写入**，不归一、不加多余回车。
- `session.create.tty`：`true`（默认，PTY：可 `resize`、可跑 TUI）或 `false`（普通程序管道，无 TTY；`session.resize` 对 `tty=false` 为空操作，`cols/rows` 忽略）。`local`/`ssh`/`docker` 创建默认 `true`，`session.run` 默认 `false`。
- `session.create.idle_timeout`：按会话的空闲超时，单位 ms，**默认 0（永不）**；到时由 idle ticker 终止该会话，与任何客户端存活状态无关。
- 同名冲突：`session.create` 已存在同名且未带 `force` → `session_exists`；`force=true` 先落旧会话 `interrupted{source:"terminate"}` 再新建。
- 注入由 `runtime_id` 是否存在决定：`session.create {runtime_id, allow_injection}`（`runtime_id` 非空即 injected，且 `tty` 必须为 true；无 `runtime_id` 即 native）；已有 session 的 `tty` 与注入能力不被改写，需要注入子会话就带 `parent` 新建；不提供单独的 `session.inject` 方法（预投递留待 M4 的 `runtime.ensure`）。
- `session.resources`：`session_id` 缺省时返回 manager 级汇总；`subtree=true` 返回该 session 子树聚合。

### 8.3 命令级能力（仅 injected）

native 调用一律返回 `unsupported_in_native`，不静默降级（见 §7.1）：

| 方法 | 参数 | 返回 |
| --- | --- | --- |
| `session.exec` | `session_id`, `command`, `timeout?`（0–900000，默认取配置） | `{ command_id, status, output, exit_code?, incomplete?, interactive?, timed_out }` |
| `session.transcript` | `session_id`, `limit?`, `command_id?` | `{ commands: [CommandRecord] }` |

- `session.exec`：服务端完成「发送 + 有界等待 + 返回记录」，边界由事件决定；`status` 与 `CommandRecord.status` 一致（`running` / `done` / `error` / `interrupted`）；`timed_out=true` 时返回 `command_id` 与 `status=running`，客户端可继续用 `transcript`/`read` 查询；**不得伪造 `exit_code`，精确路径不得带降级标记**。
- `session.exec` / `CommandRecord` 的 `interactive`: `true` 表示该命令输出包含 host 标记的交互 Prompt 写入（如 `Read-Host` 提示，及 `-AsSecureString`/`-MaskInput`/credential 的掩码 `*` 回显，不含明文）；精确标记来自 host 的 `O.interactive`，不是文本/静默启发式；提示与掩码回显仍属于该命令可见输出（不删除、不做文本过滤），普通输入回显走 PTY，返回值的正常输出按普通 `O` 记录；未出现时缺省。
- `session.transcript`：按命令读取记录（`command_id` / `command` / `started_at` / `ended_at` / `status` / 清洗后 `output` / `exit_code` / `source` / `incomplete?` / `interactive?`）；`limit` 缺省返回最近 N 条（N 由配置）。

### 8.4 `session.read` 语义

- `lines` / `diff` / `grep` **三种模式互斥**；都不给时默认 `lines`（最后 **100** 行）。
- `lines`：返回最后 N 行（按 `\n`，末尾无换行的部分行算一行）；参数名只有 `lines`（N 缺省 100），不设别名。
- `grep`：一次性检索保留输出（`grep` 为 pattern 字符串，另有 `nth?`、`only_matches?`），**不推进游标**、不改事件投递；无匹配返回空结果而非错误。
- `diff`：按客户端游标增量返回新输出，返回**新游标**；`send` 不重置游标；session 创建后首次读取包含全部未读输出。
- 新 attach 的客户端游标从**当前时刻**开始（attach 后首次 `diff` 未带 cursor 即取该时刻）；不自动回放历史，需要历史用 `lines`。
- `delay` / `lag` 单位 **ms**，范围 **0–900000**（默认上限，可配置）；越界 → `bad_request` 并返回允许区间，**不静默钳制**。
- `delay`：读取**前**等待指定毫秒（模型自己控制节奏）。
- `lag`：**条件满足后**再等 L 毫秒才返回；与 `diff` 组合 = 等到有 diff → 再等 L → 返回累计差异。条件等待超时 → `changed=false` + 当前游标（**不推断命令结束**）；条件等待同样受 0–900000 ms 上限约束。
- `text=true`：**完全剥离 ANSI** 转义后返回文本；默认 `encoding=base64`（raw 字节）。
- 缓冲：每 session raw 环形缓冲默认 **4 MiB**（可配）；被覆盖时返回 `dropped:true` + `dropped_range:{from_cursor,to_cursor}`（闭区间），**不伪装连续**。
- 响应 `cursor`：本次读取后的输出游标（`lines`/`grep` 也返回当前游标）；`changed` 仅在 `lag` 条件等待时出现，其余情况缺省。
- `read` 是只读操作：不注册/修改事件投递、不推进任何消费状态，可重复调用。
- 长轮询不引入额外 flag：长轮询 = `diff` + `lag`。

### 8.5 授权参数

- `allow_injection`：**仅本次请求**授权写入目标；模型发起需审批，UI 发起展示警告后执行；不写会话缓存、不维护主机信任表，下次创建重新判定。
- `allow_depth` / `allow_resource`：解除当次深度/资源硬上限，**仅本次生效**；缺省时超限即阻断（见 §10.3），走授权流程。

### 8.6 `session.run`（一次性 native 执行）

- **语义**：在 `parent` 的目标环境新建 native 会话执行 `cmd`/`args`，**等待进程 `exited`**（OS wait，不做文本/静默推断），返回真实 `exit_code` / `signal`。
- **I/O 形态**：`tty` 默认 `false`（管道）；`tty=true` 时可跑需要 TUI 的程序。不做 PTY 语义猜测，也不是 injected 命令——受管程序的一次性执行用 `session.exec`。
- **正常结束**：默认**自动删除会话**并**自动清理**其资源（进程树、事件端点、token）；`keep=true` 才保留会话并返回 `session_id`。
- **超时**：`timeout` 默认 `120000` ms，禁止 `0`，上限 `900000`（越界 `bad_request`）；超时**杀整个进程树并终止会话**，返回 `timed_out=true` + 已产生的输出，同样默认自动删除会话。
- **输出**：`stdout` / `stderr` 各 **64 KiB** 上限，任一超限 `truncated=true`（保留前段，不伪造其余输出）。
- **并发**：每个父会话默认最多 **3** 个并发 `session.run`（`limits.maxOneshotChildren`，可配置）；超限 → `limit_exceeded`。
- **模式归属**：`session.run` 是 native 方法，**不返回** `unsupported_in_native`（见 §7.1 / §14）。

## 9. 事件

| `type` | 关键字段 | 说明 |
| --- | --- | --- |
| `session.created` | `session` | session 已创建（含 `warnings`） |
| `session.started` | `session_id` | 进程已创建 |
| `output` | `session_id, seq, data(base64)` | 输出增量（原始字节） |
| `exited` | `session_id, exit_code` | **终态** |
| `interrupted` | `session_id, signal, source` | **终态** |
| `error` | `session_id, code, message` | **终态** |
| `waiting_input` | `session_id, confidence, reason` | 疑似等待输入；**仅 injected** |
| `interactive_changed` | `session_id, active, pid, pgid, command` | 交互进入/切换/退出；**仅 injected** |
| `lease_changed` | `session_id, action, owner, previous_owner?` | 输入 lease 获取（acquired）/释放（released）/被抢占（revoked）；广播给已 attach 客户端 |
| `depth_warning` | `code, severity, session_id, depth, message` | 新增层级必发（见 §10.3） |
| `resource_warning` | `code, severity, session_id, metrics, message` | 超软阈值 |
| `session.blocked` | `session_id, code, reason, limits` | 超硬上限被阻断 |
| `output_dropped` | `session_id, from_seq, to_seq, bytes` | 背压丢弃最旧输出；入事件日志，客户端无需靠 seq 缺口推断 |

- 所有事件都带 `session_id`；`seq` 在 session 内**单调递增**。
- **native 不产生** `waiting_input` / `interactive_changed` / 任何完成推断事件，也不产生 `incomplete` / `interactive` 标记。
- `waiting_input` 必须带 `confidence`（`low`/`medium`/`high`）与 `reason`；`interactive_changed.active` 表示前台交互对象进入/退出。`reason` / `source` 未知取值原样透传，客户端不得因未识别值拒绝事件。
- `interrupted.signal` 为信号名字符串；无法识别的信号名映射 `"UNKNOWN"`，不猜测为 `SIGTERM`；`source` 常见取值 `control-c`/`signal`/`timeout`/`terminate`。
- 事件名以本文为准（`docs/design/SESSION_TREE.md` §6 中的简写与本文同义）。

## 10. 会话树与嵌套

### 10.1 结构与 relay

```text
manager（每台目标机一个）
  session A  PTY-A  endpoint-A  token-A  parent=null  depth=0
    session B PTY-B  endpoint-B  token-B  parent=A    depth=1
      session C PTY-C endpoint-C token-C  parent=B    depth=2
```

- 每个 session：**独立 PTY + 独立事件端点 + 独立 token** + `parent` + `depth` + `path`；程序是 session 的子进程。
- 嵌套 = **relay**：外层 shell fork/exec `termx-relay` → 申请新 PTY → spawn 受管程序（token + `parent`）→ 双向转发字节 + 转发 `SIGWINCH`/`SIGINT`/`SIGTERM` + 回传 exit code。
- relay 只做通道：不解析文本、不做完成推断；外层 `wait` 得到真实退出码（POSIX 语义不破）；内层程序拥有真 PTY（isatty、`/dev/tty`、job control 正常）。
- 嵌套交互程序**不得**共享父 PTY；字节归属由会话边界决定，不依赖事件顺序切分。
- 层数不设人为上限，但必须有资源护栏（§10.3）。

### 10.2 可见性

- **层级**：`depth` / `parent` / `path` / `state` / `runtime` 暴露于 `session.tree` / `session.status`、UI 面包屑与树视图、模型工具输出。
- **资源**：每 session 暴露 `resources{pty, processes, rss_bytes, fds, children}`（子树聚合 + 自身）与 `created_at` / `last_activity_at`；manager 级汇总 `total_sessions` / `total_pty` / `total_processes` / `total_rss_bytes` 与限额配置。
- **采样**：默认按需查询（`session.resources`）；UI 附着时按固定周期采样；阈值跨越时发事件。**采样不得阻塞终端 I/O**。

### 10.3 警告与阻断

| 事件 / 错误码 | 触发 | 行为 |
| --- | --- | --- |
| `depth_warning` | 新建 session 使 `depth >= 1`（每多一层必发） | 模型工具输出 + UI 同时可见 |
| `resource_warning` | 任一指标超过软阈值 | 模型 + UI 同时可见 |
| `depth_blocked` / `resource_blocked` | 超过硬上限且未授权 | **默认阻断**：拒绝创建，附原因与解除方式 |

- 默认限额见 §5.3（均可配置）。
- 解除：`allow_depth` / `allow_resource` 显式授权，**仅本次生效**，走授权流程（模型审批 / UI 警告后执行）。
- 阻断只拒新会话/新层，**不杀已有会话**。
- `Ctrl-Z`：挂起**当前子树**（relay 实现；跨层语义实现前先写测试锁定）。

### 10.4 信号与作业控制

- 输入 / `Ctrl-C` / `SIGTERM` 送到**当前 session** 的 PTY 前台进程组；`SIGWINCH` 沿会话链同步。
- 退出码逐层原样回传；relay 异常退出 → 终止子树并显式发 `error` / `interrupted` 终态，清理 token 与端点。

## 11. 注入与产物

### 11.1 artifact manifest

```jsonc
{ "id": "termx-bash", "version": "0.1.0", "platform": "linux", "arch": "x86_64",
  "sha256": "…", "protocol_version": "termx/1", "bin": "bin/termx-bash", "args": [] }
```

- 字段：`id` / `version` / `platform` / `arch` / `sha256` / `protocol_version` / `bin` / `args`。
- 受管 shell 是独立产物；runner 与 factory 只依赖协议与 manifest，不依赖具体实现（替换底座不改协议）。

### 11.2 投递方式

- **本地 catalog**：`<config-dir>/runtimes/index.json`（只读本地，不下载、不远程传输）。
- **SSH 上传**：写前只读预检 → 私有临时目录（700）→ 写入 → `sha256` 校验 → 原子替换；绝不覆盖/删除用户配置的既有文件。
- **docker 投递**：`docker exec -i <container> sh -c 'cat > <tmp>'` 流式写入 → 容器内 `sha256sum` 校验 → `chmod +x` → 原子 rename 到 `/tmp/termx/<runtime-id>/<version>/<sha256>/<bin>`；不依赖 `docker cp`（不需要宿主机临时文件）。只读根/`noexec`/校验失败 → `runtime_unavailable`；是否降级 native 由调用方显式选择，降级必须附 `injection_*` 错误/警告。

### 11.3 缓存与清理

- 产物按 `id + version + sha256` **内容寻址**缓存（路径与配置见 `docs/specs/CONFIG.md`）。
- 提供清理入口（CLI/UI）；清理**不触碰运行中的会话**。

### 11.4 授权与失败

- 往目标写文件必须显式授权：模型发起需审批（`allow_injection=true` 或返回 `consent_required` 并附 `error.injection` 清单），UI 发起展示警告后执行。
- 注入失败必须显式：`runtime_unavailable`（架构/权限/只读）、`injection_denied`（未授权）、`injection_failed`（投递/校验失败）；可选降级为 native 并附 `injection_*` 错误/警告，**不得伪装成功**。

## 12. 序号、游标与重连

- **服务端**维护每 session 事件日志与单调 `seq`（从 1 开始），事件日志是权威记录（`output` 字节、`resize`、状态、警告、终态均入日志）。
- **客户端**只在本地记录「最后已处理 seq」作为 `cursor`，重连时上报；不依赖客户端重建状态。
- `session.read --diff` 携带 cursor：返回增量与**新 cursor**（语义见 §8.4）；`send` 不重置游标。
- `session.attach` 默认**不回放**：只投递新事件；`view="events"` 供模型/CLI，`view="screen"` 供 UI（返回 `snapshot` + `seq` 基线）。
- `since_seq` 显式要求回放：事件日志覆盖该点 → 只补发之后的增量事件；已被覆盖 → 返回 `resync:{snapshot}`，客户端整体替换本地状态。
- 不可回放（缓冲被覆盖）：`dropped:true` + 区间，明确告知不可连续；**禁止用「data 为空」推断 session 不存在**（空基线合法）。
- 周期性生成 **keyframe 快照**（VT 屏幕 + `seq`），用于快速 attach/重连，避免从头重放事件日志。
- 终态事件（`exited` / `interrupted` / `error`）对同一在线连接只推送一次。

### 12.1 `resize` 语义（只影响后续）

- `resize` 作为独立事件写入事件日志（带 `seq`），**不是字节流的一部分**；回放时按 `seq` 在同一位置应用。
- **只影响后续输出**：已渲染内容不重排（不 reflow）、不从 scrollback 回拉；后续输出使用新尺寸。
- 主屏缩小：超出新高度/宽度的单元格被裁掉（顶部行按终端语义进入 scrollback）；主屏放大：新区域留空。
- alt-screen：缩小裁掉的部分丢弃、放大补空白，不产生 scrollback。
- 光标位置超出新范围时钳制到边界。
- 该语义是确定性的：给定「keyframe + 有序事件」，任意客户端重放结果一致。

## 13. 背压与流控

- 有界输出缓冲（每 session 默认 4 MiB，可配）；慢消费时丢弃**最旧 output**：`session.read` 返回 `dropped:true` + 区间；同时广播 `output_dropped{session_id, from_seq, to_seq, bytes}`（入事件日志），客户端/模型不靠 seq 缺口自行推断。
- 状态/终态/警告事件**永不因背压丢弃**。
- 每客户端独立发送队列与上限；**任何**事件投递队满 → 立即移除该接收者、发送连接级 `error{code:"limit_exceeded",retryable:true}`（`id:""`）后断开；`seq` 不回退、不补发合成事件；客户端重连后按游标补齐。
- 读写解耦：PTY 与管道（`tty=false`）的写入不被慢读者阻塞；管道写走有界队列 + 专用 writer，队满时 `session.send` 返回 `limit_exceeded`。

## 14. 错误码

| code | 场景 | retryable |
| --- | --- | --- |
| `auth_failed` | token 错误 | false |
| `version_mismatch` | 协议 / 产物版本不匹配 | false |
| `bad_request` | 参数 / 帧非法（含 `delay`/`lag` 越界） | false |
| `not_found` | session 不存在 / 已清理 | false |
| `already_terminal` | 对终态 session 做写操作 | false |
| `session_exists` | 同名已存在且未带 `force` | false |
| `permission_denied` | 非 lease owner / 跨 session / 权限不足 | false |
| `limit_exceeded` | 超过会话 / 缓冲 / 队列上限 | true |
| `spawn_failed` | 进程创建失败 | false |
| `pty_failed` | PTY / ConPTY 创建失败 | false |
| `ssh_connect_failed` | SSH 连接失败 | true |
| `host_key_unknown` | 未知主机密钥；`error.host_key` 带算法/指纹 | false（确认后重试） |
| `host_key_changed` | 主机密钥与 known_hosts 不一致，疑似中间人 | false |
| `helper_failed` | helper 握手 / 启动失败 | true |
| `protocol_error` | 帧 / 状态机违例 | false |
| `consent_required` | 注入需要用户授权；`error.injection` 描述将写入的文件 | true（补 `allow_injection` 后重试） |
| `service_lost` | 服务崩溃 / 重启（客户端合成） | true（重建） |
| `internal` | 未分类 | true |
| **新增** | | |
| `unsupported_in_native` | 原生模式调用命令级能力（exec / transcript）；`session.run` 属 native，不报此错 | false |
| `depth_blocked` | 超过深度硬上限且未授权 | false |
| `resource_blocked` | 超过资源硬上限 | false |
| `runtime_unavailable` | 注入产物不可用（架构 / 权限 / 只读） | false |
| `injection_denied` | 用户/策略明确拒绝注入（终态，不重试） | false |
| `injection_failed` | 投递 / 校验失败 | false |

- **保留**：旧错误码均属传输 / 进程 / 授权层，不绑定旧 RPC 名，故全数保留。
- **删除**：仅服务于旧 RPC 命名的码——当前无（实现中若出现，直接删除，不留别名）。
- `consent_required` 与 `injection_denied` 边界：前者是「尚未授权、可走审批后带 `allow_injection` 重试」；后者是「用户或策略明确拒绝，终态不可重试」。实现必须有测试锁定两者，禁止混用。
- `injection_failed` / `runtime_unavailable` 不自动重试；客户端可选择显式降级为 native（结果必须附 `injection_*` 错误/警告）。
- 错误码文案必须中英成对（`AGENTS.md` 第 13 条），新增/修改时同批补齐。

## 15. 协议标识校验

- 主协议 `proto: "termx/1"`；不匹配 → `version_mismatch` 并断开。
- helper 协议 `termx-helper/1`（与主协议标识独立校验）：帧带 `session_id`，支持**多会话** `spawn/input/resize/signal/terminate` 与 **per-session token**；每台目标机一个 helper 作为 manager。
- helper 本地 stdio 传输：stdin/stdout 各一行一个 UTF-8 JSON 对象（JSON Lines）；**stdout 只承载协议帧**，日志一律 stderr；首帧必须是 `hello` 且 `proto` 匹配，否则回 `error` 后退出；字段 snake_case；`input`/`resize`/`signal`/`terminate` 成功不回 ack、失败才回 `error`；终态由 `exited` / `signaled` 唯一表达；同一 session 同一时刻只允许一个 PTY 会话，活动会话未结束时同 `session_id` 再 `spawn` → `bad_request`；stdin EOF / helper 退出 → 终止该 manager 的全部会话与进程树并释放 PTY，不留孤儿；`error.code` 复用 §14 错误码表，避免两套词表漂移。
- **能力协商**（不改协议标识）：`hello_ok.capabilities` 含 `shell_events` 表示支持带外事件通道；通道建立失败只降级（`started.events=false`）不阻塞 `spawn`，降级必须显式可见。
- 事件格式：子进程按 JSON Lines 发 `A/B/C/D/O/X`（`O` 携带 base64 UTF-8 输出、`I` 标记输入行开始）；通道端点经 `TERMX_EVENT_ENDPOINT` / `TERMX_EVENT_TOKEN` 注入——只写专用缓存目录，**不写用户 rc、不抢 `PROMPT_COMMAND`/`DEBUG`、不注入 shell 全局变量**。通道可双向：host 在 C/D 前发 `S{id}`，service 排空 PTY 并确认 Output 已应用后回 `K{id,code}`；`S/K` 只走该通道，不写 stdin、不产生可见字节。终端 DSR（`ESC[6n`）代答：SSH 受管会话恒由 service 回 `ESC[1;1R`；本地受管会话在无自行应答的附着终端时由 service 代答（无 attach 的启动/exec 不阻塞）；只有同一连接同时 `session.attach` 订阅 + 持有输入 lease（或 Web owner=`web` 且 `/api/read|send` 活动 <5s）才抑制本地代答，仅观察者或其它连接持有 lease 不抑制；同一 chunk/跨 chunk tail 多个查询按次数回写等量 `ESC[1;1R`。`command` 字段按事件类型解释：`A` 为 prompt 文本（按序列化后的整帧 UTF-8 长度判定，超过 4 KiB 不携带；空 prompt 用显式 `command:""` 区分），`B` 为 `A..B` 窗口内 host-owned 写入文本（换行、延后的 prompt 函数写入、feedback、prompt；按整帧 UTF-8 长度判定，超过 4 KiB 不携带；空文本用 `command:""` 区分），`C` 为实际执行命令文本；旧 host 不上报 `A` prompt 时 service 从 `A..B` 窗口捕获，无 `B.command` 时 `A..B` 不做文本归因。host 在 `A` 后以 `S`/`K` 确认 `A` 已应用再写 prompt/prompt 函数输出。这些字段只用于归属/排除 host 自身字节与迟到 PTY 归因，不改变事件为唯一语义来源。`D..A` 在 `A` 结算（新 host 用 `A.command` prompt 与 `A.pty_writers`；旧 host/无 prompt 清空不归因）；`A..B` 在 `B` 用 `B.command` 的 host-owned 文本精确剥离后结算（`B` clean 接受 prompt/host 文本严格前缀或后缀（保留空白，不做任意中间子串匹配）；活跃写者仍由 `B` 的 `pty_writers` 判定）；`B..I` 过渡窗在 `I` 清空、不归因上一条命令；无 `I` 的 `B..C` 窗口字节在 `C` 按同规则结算（仅新 host 上报 prompt 且 `C` clean 时允许无 `O` 并入）；`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接后不整体归因上一条命令（不按文本比较）：新 host 下出现已知 prompt 行时其前可见行按同规则结算，prompt 行之后忽略；到 `C` 仍无 prompt 行时用完整窗口 + 新命令回显剥离；`C` 时仅将其中与新命令精确匹配的输入回显作为新命令 `pty_window` 前导回显保留（有 `O` 时仍被覆盖剥离）。`A.pty_writers=residual` 直接标上一条 `incomplete` + `background_output`。未覆盖迟到字节在上一条有 `O` 时标 `incomplete` + `background_output`；上一条无 `O` 且对应 `pty_writers=clean` 时视为该命令自身迟到的 `pty_window` 输出并入输出。覆盖只使用事件上报/捕获的 host-owned 文本（`A` prompt、`B` 的 `A..B` 文本、`C` 命令、`O` 输出）、精确回显与输出镜像做**整体序列精确覆盖**（不做逐行子串匹配；回显仅接受 prompt 后缀 + 完整命令的精确匹配或整行精确等于命令，prompt 未知时不接受任意前缀）；`C..D` 有 `O` 时按 `O`/prompt 整体精确覆盖比对，仅未覆盖的可见序列（native 段）或 `pty_truncated`/`pty_invalid` 标 `incomplete`。
- **交互 Prompt 标记**：`O` 可携带 `interactive=true`（缺省 false）：仅 host 在交互 Prompt 作用域（如 `Read-Host` 的 `Prompt`/`ReadLineAsSecureString`、`PromptForChoice`、`PromptForCredential`）写入提示或安全/掩码 `*` 回显时标注；提示与掩码回显仍属于该命令的可见输出（不含明文），不删除、不做文本过滤；普通输入回显走 PTY，`Read-Host` 返回值的正常输出按普通 `O` 记录；其他事件不带该标记，普通命令输出不标注。`session.exec` / `CommandRecord` 的 `interactive=true` 由该标记聚合而来（仅 injected）；helper 的 `shell_event` 转发保留该字段。
- **写者探测字段**：`A`/`B`/`C`/`D` 携带 `pty_writers`，取值为 `clean`（console 上除 host 自身外无其它进程）、`residual`（存在其它进程）或 `unknown`（无法探测/平台不支持）；字段缺失按 `unknown` 处理，消费方不得视为 `clean`（旧 host 的 `A` 字段缺失不触发告警，`A` 仅显式 `unknown`/非法降级告警；`B`/`C`/`D` 缺失按 `unknown` 处理）。该值来自 host 的 OS/平台探测（Windows 为 console 进程列表；Linux 读取 `/proc`：先按各进程 stat 的控制终端 `tty_nr` 匹配，再对同 uid 进程扫描 `/proc/<pid>/fd/*` 链接目标兜底——设备路径由 `tty_nr` 推导（devpts major 136..143 → `/dev/pts/N`；major 4 minor 0..63 → `/dev/ttyN`、minor≥64 → `/dev/ttyS{n}`；5:1 → `/dev/console`），`/proc/self/fd/0|1|2` 链接目标仅在与推导路径一致时采用；同 `tty_nr` 或持有同一 tty 设备路径 fd 且非僵尸/死进程即 `residual`，仅 host 自身为 `clean`；`/dev/tty` 别名、`/dev/ptmx` master 不匹配；不同 uid 进程的 fd 不扫描；启动早于 host 的进程 status/fd 不可读时跳过，启动不早于 host 的 stat/status/fd 不可读为 `unknown`；无控制终端、tty_nr 无法可靠映射设备路径、读取/枚举失败或其它 Unix 为 `unknown`；两次探测之间启动并退出的极短写者仍可能漏检；多 devpts 同名路径可能误报、别名 fd 可能漏检），不是文本/prompt 推断；其他事件不带该字段。`residual` 是已发生的后台写者证据：对应命令（`C` 新建记录、`D` 当前记录）或上一条已结束记录（`A` 直接、`B` 到达时）标 `incomplete=true` 并发 `background_output` 警告；`unknown`/缺失是探测降级：不标 `incomplete`，置 `writer_unverified` 并发 `pty_writers_unknown` 警告（旧 host 的 `A` 缺失不告警，`A` 仅显式 `unknown`/非法降级告警）；`clean` 仅在对应窗口允许把未覆盖迟到字节并入无 `O` 命令的 `pty_window`。本地事件帧字段值非法时显式降级为 `unknown` 并继续投递（不丢帧、不默认 `clean`）；helper 的 `shell_event` 帧转发 `pty_writers`（非法字符串记 warn 并按 `unknown` 转发）。`D..A` 缺口在 `A` 结算（新 host 用 `A.command` prompt 与 `A.pty_writers`；旧 host/无 prompt 清空不归因）；`A..B` 窗口在 `B` 用 `B.command` 的 host-owned 文本精确剥离后结算（`B` clean 接受严格前缀或后缀；超 4 KiB 省略时不做文本归因；活跃写者仍由 `B` 的探测判定）；`B..I` 过渡窗与 `I..A` 输入阶段字节在 `I`/`A` 清空、不归因上一条命令；`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接后不整体参与上一条命令判定（新 host 下出现已知 prompt 行时其前可见行按同规则归因；`C` 时仅精确匹配的输入回显作为新命令 `pty_window` 前导保留）；host 的 `DECCKM_ON` 在 `A..B` prompt 窗口内写出并在 `B` 前经同步排空，`DECCKM_OFF` 在 `I..C` 输入阶段写出并在 `C` 清空；不解析屏幕或 prompt 字符；覆盖比较只用事件上报/捕获的 host-owned 文本（`A` prompt、`B` 的 `A..B` 文本、`C` 命令、`O` 输出）做整体序列精确覆盖。
- in-band OSC / 文本 marker 只能作为**受控降级**且必须显式标注，不得作为主事件源；静默超时不得作为完成判定主路径。
- 同一标识内新增字段向后兼容；破坏式变更直接改契约，不为旧实现留兼容字段。

## 16. 安全

- 不记录原始输入 / 输出与密钥；事件日志只留元数据与 seq；service 不落盘原始输入输出。
- Web 登录密码只从 `TERMX_WEB_PASSWORD` 读取，常量时间比较；登录会话只存内存，不落盘。
- base64 仅用于传输，不做加密；传输安全性依赖环回 socket 权限 + token。
- 注入写目标需授权（§11.4）；产物必须 sha256 校验；缓存按版本 + sha256 内容寻址并提供清理入口；**绝不覆盖或删除用户配置的既有文件**，清理不触碰运行中的会话。
- 不改用户环境：不写用户 rc、不抢 `PROMPT_COMMAND` / `DEBUG`、不注入 shell 全局变量。
- SSH 密码 / 私钥口令只经 `session.create` 参数传输且仅存进程内存；`Debug` 输出遮蔽凭据；不写文件、不进日志、不进命令行；不使用系统 `ssh` / `scp`。
- helper 分发只写本次连接创建的私有临时目录（`mktemp -d` + `chmod 700`），`set -C`（noclobber）+ `umask 077` 拒绝复用/覆盖，随后 sha256 校验；任一步失败 / 取消 / 断连都清理该目录。

## 17. 终态后操作契约（固定，避免歧义）

| 操作 | 未知 `session_id` | 已知且已终态 |
| --- | --- | --- |
| `attach` / `status` / `read` / `tree` / `resources` | `not_found` | 允许只读，返回快照 / 剩余 output |
| `send` / `resize` / `signal` / `claim` / `release` | `not_found` | `already_terminal` |
| `terminate` | `not_found` | `ok:true`（幂等） |

- 终态后不再产生新事件（含 `output`）；已记录的终态事件仍可按 §12 回放。
- `session.tree` / `session.status` 对终态 session 照常返回（只读）。
