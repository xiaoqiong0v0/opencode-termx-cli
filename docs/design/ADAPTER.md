# opencode adapter 映射（termx_cli 单工具 → RPC）

> 术语按 **本协议** 同步（`docs/specs/PROTOCOL.md`）：RPC 一律 `session.*`、主键 `session_id`、首帧 `proto:"termx/1"`。
> 已定：不提供独立订阅方法（事件依附 `attach`）、不提供会话绑定迁移（换客户端用 `attach` + `claim`）、不提供独立 `list`（用 `session.tree`）、不提供独立 `output`（用 `session.read` 的 `grep`）。`exec` / `transcript` **仅 injected 模式**可用，native 返回 `unsupported_in_native`；`run` 是 native 一次性执行（`session.run`），不受该错误约束。模式由 `tty`（I/O 形态）与 `runtime_id` 是否存在（注入）两个正交字段决定，见 `PROTOCOL.md` §7。

adapter 是**薄层**：只把模型工具调用映射为 `termx-service` 的 RPC，并接收事件做异步通知；**不解析终端渲染状态**，不持有终端对象。插件只暴露一个工具 **`termx_cli`**（参数 `{ args: string }`，完整命令行字符串），避免与旧全局 `term_cli` 重名；子命令解析规则与旧项目一致（单/双引号、空引号、未闭合引号报错）。本仓参考实现位于 `opencode-plugin/termx/src`；本文件定义契约，其他实现可复用 `termx-client`。

## 1. 连接与鉴权
- 发现：读取配置目录下 `port` 与 `token`（`TERMX_CONFIG_DIR` 可覆盖），组装 `127.0.0.1:<port>` 的 TCP 行 JSON 连接。
- token 优先级（service）：`--token-file` > `TERMX_TOKEN` > 默认 token 文件；客户端/relay：`TERMX_TOKEN` > `TERMX_TOKEN_FILE` > 默认 token 文件；显式 `--endpoint` 只替换地址，不改变 token 优先级。
- 首帧必须 `hello{proto:"termx/1", token, client}`；`hello` 不携带连接级身份字段。失败错误：`auth_failed` / `version_mismatch`。
- **访问控制 manager 全局**：持 token 的客户端可对任意 session 执行只读/附着方法（`session.tree` / `session.status` / `session.read` / `session.attach` / `session.transcript`）；**输入**由 lease 控制（`session.claim` → `session.send`）。不存在按 opencode 会话划分的可见性或权限。
- 连接缓存键为 `endpoint + token`；同一 opencode 会话可复用一条连接，也可多会话共用连接，语义无差别。
- Web 网关连接是普通连接（`hello{client:"termx-web"}`），由网关代持 token 并双向转发，浏览器不接触 token。
- 只连环回：客户端在 connect 前校验 endpoint 主机必须是 `127.0.0.1` / `[::1]`，其他主机直接拒绝，绝不发送 token。

## 2. 会话键与寻址
- 定位：`session_id` 或 `path`（见 `docs/specs/PROTOCOL.md` §8.2）。CLI 的 `-s, --session <id|path>` **就是定位**：`-s work`、`-s a/b` 表示嵌套路径，缺省 `default`；不存在独立的 `name` 定位键，`--name` 只是创建时给 path 用的一段；`-n` 归行数（`-n, --lines`），不参与定位。
- **访问控制（已定）**：manager 全局 + 输入 lease（见 §1）；无按会话隔离、无绑定迁移、无全局订阅。
- 同名且无 `force` → `session_exists`（错误里带旧 `session_id`），adapter 应把说明透传给用户/模型。
- `force=true` 覆盖：旧会话落 `interrupted{source:"terminate"}`，再创建新会话。
- 只有 **session 级方法**（`attach`/`detach`/`claim`/`release`/`status`/`read`/`send`/`resize`/`signal`/`terminate`/`transcript`/`exec`）使用定位器；服务级方法（`hello`/`runtime.list`/`ssh.history.*`）不使用。

## 3. 工具映射

工具只有 `termx_cli`，`args` 为一个完整命令行字符串；首 token 为子命令。会话级命令一律用 `-s, --session <id|path>` 定位（默认 `default`；支持 `a/b` 嵌套路径），底层按 `session_id` 或 `path` 解析；创建命令的新会话名用 `--name <path段>`（默认 `default`）；行数用 `-n, --lines`。`help` 输出完整用法（en/zh 跟随 `toolLang`）。

| 子命令 | RPC | 关键参数 | 返回/行为 |
| --- | --- | --- | --- |
| `help` | — | — | 完整用法 |
| `local [<cmd>...]` | `session.create` | `tty`（`--tty`/`--no-tty`，默认 tty）, `cmd`（缺省平台 shell）, `-c/--cwd`, `--env K=V`, `--cols N` / `--rows N`, `--name NAME`, `--parent <id\|path>`, `--idle-timeout ms`, `--force`, `--runtime ID`（存在即注入）, `--allow-injection` | `session_id` + 初始 `cursor`；终端常驻 |
| `ssh <user@host[:port]>` | `session.create`（`ssh`） | `--password` / `--key`+`--passphrase`, `--any-host-key`, `--helper` 或 `--upload-helper --helper-local`, `--helper-sha`, `--tty`/`--no-tty`（默认 tty）, `--runtime ID`（存在即注入）, `--allow-injection`, `--cols N` / `--rows N`, `--name NAME`, `--parent <id\|path>`, `--idle-timeout ms`, `--force` | `session_id` + 初始 `cursor`；`cmd` 固定 `"shell"`。`--password`/`--passphrase` 会进入工具参数并可能被会话历史记录，优先用私钥/agent |
| `docker <container>` | `session.create`（`docker`） | `--shell sh`, `--tty`/`--no-tty`（默认 tty）, `--runtime ID`（存在即注入）, `--allow-injection`, `--name NAME`, `--parent <id\|path>`, `--idle-timeout ms`, `--force`, `--cols N` / `--rows N` | 独立创建子命令（不是 `local` 的开关）；容器内执行，`cmd` 由 `--shell` 指定（缺省 `sh`） |
| `exec "<command>"` | `session.exec`（`--async` 时改用 `session.claim` → `session.send`，不等待） | `-s <path>`, `--async`, `--timeout ms`, `--base64` \| `--file PATH` | **仅 injected**（native → `unsupported_in_native`）。`session.exec` 返回 `command_id/status/output/exit_code/incomplete/timed_out`；`--timeout` 覆盖默认 `exec.timeout`，超时返回 `timed_out=true` 与 `command_id`（可续查）；正常成功只返回输出正文，空输出/error/interrupted/超时用本地化提示或 `[termx exec] ...` 首行（incomplete 追加 `incomplete=true`；native 模式不产生这些标记）。`--async` 立即返回；不杀进程。多行/多条命令不会被合并成一条命令：每条实际执行的命令是独立 transcript 记录，`exec` 只匹配其中一条，收集结果用 `transcript --limit N`。`--base64`/`--file` 为 raw 来源：严格 UTF-8（剥一个 BOM、拒绝非法 UTF-8/NUL），CRLF→LF 并去外沿空白 |
| `run "<cmd>"` | `session.run` | `<cmd>`, `--parent <id\|path>`, `--tty`/`--no-tty`（默认 false=管道）, `--timeout ms`（默认 120000，禁止 0，上限 900000）, `-c/--cwd`, `--env K=V`, `--keep` | **native 一次性执行**（不是 injected 命令；受管一次性用 `exec`）：等待进程 `exited`，返回 `stdout`/`stderr`（各 64 KiB，超限 `truncated=true`）与真实 `exit_code`/`signal`；正常结束**默认自动删除会话**，`--keep` 才保留并返回 `session_id`；超时杀整个进程树并终止会话、返回 `timed_out=true` + 已产生输出（同样默认自动删除）；每父会话默认最多 3 个并发 run（`limits.maxOneshotChildren`）。`<cmd>` 按词表拆分 |
| `read` | `session.read`（`--source buffer`）/ `session.transcript`（`--source history`，injected） | `-s <path>`, `-n N` \| `--lines N` \| `--diff`, `--grep PATTERN`（`--only-matches` / `--nth`）, `--delay ms`, `--lag ms`, `--text`, `--source buffer\|history` | **默认 `-n/--lines`（最后 100 行）**；`-n`/`--lines` 与 `--diff` 互斥；`--diff` 按客户端游标增量、返回新游标，`send` 不重置游标；新 attach 游标从当前时刻起。`--grep` 一次性检索保留输出（`--only-matches`/`--nth`），不推进游标，无匹配返回空结果。`--delay`（读取前等待）/`--lag`（条件满足后再等待）单位 ms、范围 0–900000（可配，越界 `bad_request`，不静默钳制）；`--text` 完全剥离 ANSI，默认 base64 raw；缓冲覆盖（默认 4 MiB）返回 `dropped:true` + 区间，不伪装连续。数据源 `--source buffer\|history`（`-s` 归 session，不再挪作数据源）：`buffer` 读当前命令实时快照，`history` 读最后一条已完成命令（busy/完成语义见 `HOST_OUTPUT_EVENTS.md`）；按命令读取用 `transcript --limit` |
| `transcript` | `session.transcript` | `-s <path>`, `--limit N`, `--json` | **仅 injected**（native → `unsupported_in_native`）；命令记录（`started_at`/`ended_at`/`status`/清洗后 `output`/`incomplete`），精确路径不带降级标记；`--limit N` 取最后 N 条；默认文本，`--json` 返回 `{commands}`（`seq` 为当前事件位置） |
| `send "<text>"` | `session.claim` → `session.send` | `-s <path>`, `--enter`, `--base64` \| `--file PATH` | 写入文本；默认自动 claim（失败不阻断 send）。`--base64`/`--file` 按解码后的文本原样写入（不解释转义、不归一换行） |
| `resize` | `session.resize` | `-s <path>`, `--cols`, `--rows` | `tty=true` 生效；`tty=false` 空操作 |
| `signal` | `session.signal` | `-s <path>`, `SIGINT\|SIGTERM\|SIGKILL` | 发送信号 |
| `status` | `session.status` | `-s <path>` | `snapshot` |
| `list` | `session.tree` | `--tree`, `--states s1,s2` | 会话树摘要（无独立 `list` RPC）；不带会话定位参数 |
| `attach` | `session.attach` | `-s <path>`, `--view events\|screen`, `--since-seq N` | `cursor` + `snapshot`（screen 视图） |
| `detach` | `session.detach` | `-s <path>` | 只断客户端 |
| `claim` / `release` | `session.claim` / `release` | `-s <path>`, `--force`（仅 claim） | 输入 lease |
| `terminate` | `session.terminate` | `-s <path>`, `--subtree` | 杀进程树、落终态；`--subtree` 处理整个子树 |
| `prune` | `session.prune` | `--states s1,s2`, `--older-than`（ms） | 清理终态会话，返回 `pruned`；不触碰运行中会话 |

## 4. 事件 → 模型
- **`attach` 后消费事件**：`CurrentClient` 把事件放入队列，adapter 用 `next_event` 拉取；不要假设事件会自动回放给未 attach 的连接。
- 处理 `attach` 回放，按 `seq` 去重；事件环已丢弃时由服务端返回 `resync` 快照，客户端整体替换后继续。
- `waiting_input{confidence,reason}`、`interactive_changed{active,...}`：**仅 injected**，异步通知模型，不阻塞等待命令结束；native 模式不产生这两类事件，也不产生任何完成推断标记。
- `lease_changed{action: acquired|released|revoked}`：输入 lease 变更广播，模型据此知道谁持有输入权。
- `output`：增量；缓冲覆盖经 `session.read` 返回 `dropped:true` + 区间，同时广播 `output_dropped` 事件；状态/终态/警告事件不可丢。
- `exited{exit_code}` / `interrupted{signal,source}` / `error{code}`：终态唯一。
- `depth_warning` / `resource_warning` / `session.blocked`：层级与资源警告/阻断，模型工具输出与 UI 同源可见（见 `PROTOCOL.md` §9–§10）。
- 断线重连带 `since_seq`；服务端可返回 `resync`（快照整体替换后继续）。
- **当前实现 xterm 全屏面板**：session 树 + xterm diff 轮询 + 输入/resize/终止；信息 Tab、新建 local/runtime/SSH、远程密码登录已接。
- Web 默认「信息」Tab 展示 service 记录的命令（轮询 `session.transcript`）：每条命令与输出为一组，命令行左侧显示开始时间，输出末行左侧显示 `+耗时` 与退出状态；有 `exit_code` 显示 `✓ 0`/`✗ N`，无退出码的静默降级显示 `~`；无输出时补一行空白行承载状态。不显示提示符/回显。「原始控制台」Tab 保留 xterm/ANSI；两视图共用同一终端与输入 lease。
- Web 所有状态/错误消息使用底部状态栏，跨「信息/原始控制台」常驻，四色区分，点击关闭；同一消息关闭后重复上报不再自动弹回，重连成功清除。**不使用 toast**；不再写入标题栏右侧状态位。
- Web header 用 **`session.tree` 树视图**选择会话（按 `depth`/`path` 分层展示，无两级绑定选择）；信息页顶部展示 `state`/`pid`/`tty`/启动命令/`cwd`（来自 `session.status` 快照）。
- Web「新建终端」提交 `session.create`（`tty:true`，local 或 ssh；`name` 只作为 path 的一段；注入由 `runtime_id` 存在决定并带 `allow_injection`）。成功后在树视图中选中新会话，失败在弹窗内提示；密码只随请求发送，不落页面/日志/localStorage。

## 5. 会话生命周期
- 插件可为每个 opencode 会话保持独立连接（缓存键 `endpoint + token`）；连接只是传输通道，不携带身份、不参与保活。
- opencode 会话关闭/重启只 `detach`；**终端继续运行**，存活到 `terminate` / `prune` / `idle_timeout` / 资源上限。之后按 `session_id` 或 `path` 重新 `attach`（访问控制见 §1）。
- 默认 `idle_timeout=0` 永不超时；配置正数时到期由 service 终止该会话，客户端也可显式 `detach` 或 `terminate`。
- service 重启后连接关闭：客户端会看到事件通道 `Closed`、pending 请求返回 `Closed`；adapter 应将其视为 `service_lost` 并重建连接（不发送合成的 `error{service_lost}` 事件）。

## 6. 安全与兼容
- 不记录/打印 token、原始输入输出、密钥。
- 旧全局 `term_cli` **不复用**；本插件只提供 `termx_cli` 单工具（子命令语义按本文件），避免工具重名。
- 不把文本完成标记当主判据；以进程状态/终态事件为准。
