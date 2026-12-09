# opencode adapter 映射（termx_cli 单工具 → RPC）

> 术语按 **协议 v2** 同步（`docs/specs/PROTOCOL.md`）：RPC 一律 `session.*`、主键 `session_id`、首帧 `proto:"termx/2"`。
> v2 RPC 表之外的方法（终端列表 / 清理 / 迁移 / 命令输出类、`subscribe`，以及 v1 的 opencode 会话列表——两者的 `session.list` 同名冲突）名称与去留 **待实现确认**（见 `PROTOCOL.md` §8.1）；`exec` / `transcript` / `read --last` **仅 injected 模式**可用，native 返回 `unsupported_in_native`。

adapter 是**薄层**：只把模型工具调用映射为 `termx-service` 的 RPC，并订阅事件做异步通知；**不解析终端渲染状态**，不持有终端对象。插件只暴露一个工具 **`termx_cli`**（参数 `{ args: string }`，完整命令行字符串），避免与旧全局 `term_cli` 重名；子命令解析规则与旧项目一致（单/双引号、空引号、未闭合引号报错）。本仓参考实现位于 `opencode-plugin/termx/src`；本文件定义契约，其他实现可复用 `termx-client`。

## 1. 连接与鉴权
- 发现：读取配置目录下 `port` 与 `token`（`TERMX_CONFIG_DIR` 可覆盖），组装 `ws://127.0.0.1:<port>`。
- 令牌优先级：`--token-file` > `TERMX_TOKEN` > 默认 token 文件；显式 `--endpoint` 只替换地址，不改变 token 优先级。
- 首帧必须 `hello{proto:"termx/2", token, client, root_session_id}`；普通连接缺 `root_session_id` 会被拒绝（`bad_request`）。失败错误：`auth_failed` / `version_mismatch`。
- **每个 opencode 会话一条独立 WebSocket 连接**：连接级身份在 `hello` 固定为 `root_session_id`，不能在后续请求中切换。插件按 `endpoint + token + rootSessionId(+admin)` 缓存连接，工具调用与心跳必须使用该会话自己的连接。
- Web 代理是管理连接：`hello{admin:true}`（不带 `root_session_id`），可查看/操作全部会话。`admin` 目前是客户端声明、服务端不额外鉴权：持有同一 token 的本机进程都可声明；会话隔离用于防误操作，不构成同用户恶意进程的安全边界。
- 只连环回：客户端在 connect 前校验 endpoint 主机必须是 `127.0.0.1` / `[::1]`，其他主机直接拒绝，绝不发送 token。

## 2. 会话键与隔离
- 定位：主键 `session_id`，亦可用 `path`（v2 寻址见 `docs/specs/PROTOCOL.md` §8.2）；`(root_session_id, name)` 绑定键与 `name` 定位的去留待实现确认（`PROTOCOL.md` §8.1），`-n <name>` 暂按该键解析。
- session 默认**仅同 root 会话可访问**：普通连接按 `session_id` 访问其它会话的 session 返回 `permission_denied`；终端列表 / 清理自动限定本会话；**opencode 会话列表**与 `subscribe(all=true)` 仅管理员可用。
- 每个 opencode 会话独立连接；会话 A 的连接不能代 B 发心跳/关闭通知，也不能把终端迁移到第三会话（`rebind` 目标必须是自身会话或管理员连接）。
- `@web` 是 Web 未绑定终端的保留 `root_session_id`：普通会话不可见/不可访问，也不得把它作为自身 `root_session_id`；该会话终端豁免无会话超时，只能由管理员手动终止或 `rebind` 到真实会话/迁回 `@web`（解绑）。
- 同名且无 `force` → `session_exists`（错误里带旧 `session_id`），adapter 应把说明透传给用户/模型。
- `force=true` 覆盖：旧终端落 `interrupted{source:"terminate"}`，再创建新终端。
- 跨会话迁移（`session.rebind`）：把绑定键改到新的 `(root_session_id, name)`，保留 `session_id`、进程与 lease；目标键冲突且无 `force` → `session_exists`（带目标旧 ID），`force=true` → 先终止目标旧终端；终态终端拒绝。迁移后 clientless 计时清零，由**目标会话**的心跳重新保活。
- 只有**session 级方法**（`attach`/`detach`/`claim`/`release`/`status`/`read`/`send`/`resize`/`signal`/`terminate`）使用定位器：`session_id` 优先，否则 `{root_session_id, name}`；`hello` / 列表类 / `subscribe` 等非 session 级方法不使用定位器。

## 3. 工具映射

工具只有 `termx_cli`，`args` 为一个完整命令行字符串；首 token 为子命令。所有终端级命令用 `-n <name>` 定位（默认 `default`），定位键为 `(root_session_id=当前 opencode sessionID, name)`。`help` 输出完整用法（en/zh 跟随 `toolLang`）。

| 子命令 | RPC | 关键参数 | 返回/行为 |
| --- | --- | --- | --- |
| `help` | — | — | 完整用法 |
| `local ["<cmd>"]` | `session.create` | `mode:"pty"`, `cmd`（缺省平台 shell）, `-c cwd`, `--env K=V`, `--cols/--rows`, `-n name`, `--force` | `session_id` + 初始 `cursor`；终端常驻 |
| `ssh <user@host[:port]>` | `session.create`（`ssh`） | `--password` / `--key`+`--passphrase`, `--any-host-key`, `--helper` 或 `--upload-helper --helper-local`, `--helper-sha`, `--cols/--rows`, `-n name`, `--force` | `session_id` + 初始 `cursor`；`cmd` 固定 `"shell"`。`--password`/`--passphrase` 会进入工具参数并可能被会话历史记录，优先用私钥/agent |
| `exec "<command>"` | `session.transcript` → `session.claim` → `session.send` → 轮询 `session.transcript` | `-n name`, `--async`, `--timeout ms`, `--base64` \| `--file PATH` | **仅 injected**（native → `unsupported_in_native`）。默认最多等待 `exec.timeoutMs`（`--timeout` 覆盖）直到本次命令 transcript 结束；正常成功只返回输出正文，空输出/error/interrupted/超时用本地化提示或 `[termx exec] ...` 首行（incomplete 追加 `incomplete=true`；native 模式不产生这些标记）。`--async` 立即返回；不杀进程，`-w` 已移除。多行/多条命令不会被合并成一条命令：每条实际执行的命令是独立 transcript 记录，`exec` 只匹配其中一条，收集结果用 `read --last N`。`--base64`/`--file` 为 raw 来源：严格 UTF-8（剥一个 BOM、拒绝非法 UTF-8/NUL），CRLF→LF 并去外沿空白 |
| `run "<cmd>"` | `session.create` → `subscribe` → 等终态 | `--pty`（缺省 stdio）, `--cwd`, `--env`, `--timeout ms`, `-n name`（缺省 `run-<ts>`）, `--force` | 返回合并 output 与 `[exit=N]`/`[signal=...]`；`<cmd>` 按词表拆分后直接执行 |
| `read` | `session.read`（native）/ `session.transcript` 轮询 + `session.read --last`（injected） | `-n name`, `--tail N` \| `--diff`, `--delay ms`, `--lag ms`, `--text`, `--timeout ms`；injected 另有 `--last N`（`-l`） | 默认 `diff`：按客户端游标增量、返回新游标，`send` 不重置游标；新 attach 游标从当前时刻起；`--tail` 与 `--diff` 互斥。`--delay`（读取前等待）/`--lag`（条件满足后再等待）单位 ms、范围 0–900000（可配，越界 `bad_request`，不静默钳制）；`--text` 完全剥离 ANSI，默认 base64 raw；缓冲覆盖（默认 4 MiB）返回 `dropped:true` + 区间，不伪装连续。`--last N` 仅 injected，native 返回 `unsupported_in_native`；injected 下 busy 先等待，仍 busy 返回状态首行，合计输出受 128 KiB 预算限制（超预算从最旧块丢弃并加本地化说明），输出已知不完整时首行带 `incomplete=true` |
| `transcript` | `session.transcript` | `-n name`, `--json` | **仅 injected**（native → `unsupported_in_native`）；命令记录（`started_at`/`ended_at`/`status`/清洗后 `output`/`incomplete`），精确路径不带 `best_effort`；默认文本，`--json` 返回 `{commands, revision}` |
| `send "<text>"` | `session.claim` → `session.send` | `-n name`, `--enter`, `--base64` \| `--file PATH` | 写入文本；默认自动 claim（失败不阻断 send）。`--base64`/`--file` 按解码后的文本原样写入（不解释转义、不归一换行） |
| `resize` | `session.resize` | `-n name`, `--cols`, `--rows` | pty 生效；stdio 空操作 |
| `signal` | `session.signal` | `-n name`, `SIGINT|SIGTERM|SIGKILL` | 发送信号 |
| `status` | `session.status` | `-n name` | `snapshot` |
| `list` | `session.list` | `--limit N`, `--states s1,s2` | 终端摘要 |
| `attach` | `session.attach` | `-n name`, `--cursor N` | `cursor` + `snapshot` |
| `detach` | `session.detach` | `-n name`, `--all` | 只断客户端；`--all` 与 `-n` 互斥 |
| `claim` / `release` | `session.claim` / `release` | `-n name`, `--force`（仅 claim） | 输入 lease |
| `terminate` | `session.terminate` | `-n name`, `--all`, `--force` | 杀进程树、落终态；`--all` 只处理非终态 |
| `prune` | `session.prune` | `--all` 或 `--states` / `--older-than`（秒）, `--basis` | 删除终态，返回 `removed`；必须显式指定过滤 |
| `rebind` | `session.list` → `session.rebind` | `-n name`（先解析 session_id）, `--target-root`, `--new-name`, `--force` | 迁移绑定键；**必须先 `ctx.ask`（permission `termx_rebind`）由用户批准**，拒绝/异常返回“已取消迁移” |

## 4. 事件 → 模型
- **先 `events()` 再 `subscribe` / `attach`**：`termx-client` 把回放事件写入广播通道，没有接收者时会被直接丢弃；adapter 必须先注册接收者。
- 订阅 `subscribe` / `attach` 回放，按 `seq` 去重；收到广播 `Lagged` 时按最后已处理 `cursor` 重新 `attach` 补齐。
- `waiting_input{confidence,reason}`、`interactive_changed{active,...}`：**仅 injected**，异步通知模型，不阻塞等待命令结束；native 模式不产生这两类事件，也不产生任何完成推断标记。
- `output`：增量；缓冲覆盖经 `session.read` 返回 `dropped:true` + 区间（事件流缺口按 `seq` 检测）；状态/终态/警告事件不可丢。
- `exited{exit_code}` / `interrupted{signal,source}` / `error{code}`：终态唯一。
- `depth_warning` / `resource_warning` / `session.blocked`：层级与资源警告/阻断，模型工具输出与 UI 同源可见（见 `PROTOCOL.md` §9–§10）。
- 断线重连带最后已处理 `cursor`；服务端可返回 `reset`（清本地视图后继续）。
- `rebound{old_root_session_id,new_root_session_id,old_name,new_name}`（绑定键迁移事件，**随 `session.rebind` 去留待实现确认**，见 `PROTOCOL.md` §8.1）：本地若缓存旧键应更新，`session_id` 不变。
- Web 默认「信息」Tab 展示 service 记录的命令（轮询 `session.transcript`）：每条命令与输出为一组，命令行左侧显示开始时间，输出末行左侧显示 `+耗时` 与退出状态；有 `exit_code` 显示 `✓ 0`/`✗ N`，无退出码的静默降级显示 `~`；无输出时补一行空白行承载状态。不显示提示符/回显。「原始控制台」Tab 保留 xterm/ANSI；两视图共用同一终端与输入 lease。
- Web 所有状态/错误消息使用底部状态栏，跨「信息/原始控制台」常驻，四色区分，点击关闭；同一消息关闭后重复上报不再自动弹回，重连成功清除。**不使用 toast**；不再写入标题栏右侧状态位。
- Web header 采用两级选择（`session.list` 会话 + `@web` 其他/未绑定，再按 `root_session_id` 过滤 `session.list`）；信息页顶部展示 `state`/`pid`/`mode`/启动命令/`cwd`。
- Web「新建终端」提交 `session.create`（`mode:"pty"`，local 或 ssh）；绑定「其他/未绑定」时 `root_session_id` 为 `@web`。成功刷新两级选择并选中新终端，失败在弹窗内提示；密码只随请求发送，不落页面/日志/localStorage。

## 5. 会话生命周期
- 插件为每个活跃 opencode 会话保持独立连接并每 30s 发 `heartbeat {root_session_id}`；`session.deleted` 时用该会话自己的连接发 `session_closed` 后关闭连接。
- opencode 会话关闭/重启只 `detach`；终端继续运行，但无存活会话心跳时按 `no_children`（默认 5 分钟）终止；`never`/`any` 可配，`@web` 未绑定终端豁免。之后按 `(root_session_id,name)` 或 `session_id` re-attach（跨会话需 `rebind` 或管理员连接）。
- 默认 `idle_timeout=0` 永不超时；配置正数时明确 `detach` 或 `terminate`。
- service 重启后连接关闭：客户端会看到事件通道 `Closed`、pending 请求返回 `Closed`；adapter 应将其视为 `service_lost` 并重建连接（v1 不发送合成的 `error{service_lost}` 事件）。

## 6. 安全与兼容
- 不记录/打印 token、原始输入输出、密钥。
- 旧全局 `term_cli` **不复用**；本插件只提供 `termx_cli` 单工具（子命令语义按本文件），避免工具重名。
- 不把文本完成标记当主判据；以进程状态/终态事件为准。
