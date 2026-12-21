# 配置：opencode-termx 插件与 termx-service

## 1. 全局配置（插件读取）
- 路径：`~/.config/opencode/termx.jsonc`（JSONC；首次运行由插件生成模板）。
- 测试/覆盖：环境变量 `TERMX_CONFIG` 指向自定义配置文件。
- 插件是**唯一读取方**；service/CLI 只接受插件/用户显式传入的参数。

### 字段
| 字段 | 默认 | 说明 |
| --- | --- | --- |
| `toolLang` | `"en"` | 工具描述/错误文案语言：`en`/`zh`；`TERMX_TOOL_LANG` 覆盖 |
| `webLang` | `"en"` | Web UI 语言预留；`TERMX_WEB_LANG` 覆盖 |
| `service.autostart` | `true` | service 不可连时是否由插件自动拉起；插件加载时后台预热（不阻塞 opencode），首次工具调用复用/重试 |
| `service.bin` | `"termx-service"` | service 可执行文件（命令名或绝对路径） |
| `service.configDir` | 空 | token/port 目录；空 = `<插件缓存>/config` |
| `service.port` | `0` | 监听端口；0 = OS 分配 |
| `service.tokenFile` | 空 | token 文件；空 = `<configDir>/token` |
| `service.endpoint` | 空 | 显式环回 `host:port`（如 `127.0.0.1:7878` / `[::1]:7878`）；非空时优先且不自动启动；只接受环回主机，拒绝 `ws://` 等非 `host:port` 形式 |
| `web.port` | `0` | Web 服务端口；`0` = 不启动 |
| `web.allowRemote` | `false` | 是否允许远程访问；`false` 只绑定 `127.0.0.1`（回环免登录） |
| `web.password` | 空 | Web 登录密码；启动方通过环境变量 `TERMX_WEB_PASSWORD` 传给 service，不进命令行/日志 |
| `exec.timeout` | `5000` | `exec` 默认同步等待 / `read` busy 等待上限（毫秒）；`0` = 立即异步/不等待；`--timeout ms` 可按调用覆盖 |
| `log.maxDays` | `7` | service 文件日志保留天数 |
| `limits.maxTerminals` | `16` | 同时运行终端上限（传给 service env） |
| `limits.sshHistoryLimit` | `64` | SSH 连接历史条数上限；`0` 关闭（传给 `TERMX_SSH_HISTORY_LIMIT`） |
| `idle_timeout` | `0` | 会话空闲超时（ms），按会话配置（`session.create.idle_timeout`）；`0` = 永不；到期由 service 终止该会话 |
| `run.timeout` | `120000` | `session.run` 默认超时（ms）；禁止 `0`，上限 `900000`；CLI `--timeout` 可按调用覆盖 |
| `limits.maxOneshotChildren` | `3` | 每个父会话并发 `session.run` 上限；超限 `limit_exceeded` |
| `limits.maxDepth` | `8` | 会话树深度硬上限 `max_depth`（超限 `depth_blocked`，`allow_depth` 仅本次解除） |
| `limits.maxSessions` | `64` | 同时存在的 session 总数上限 `max_sessions` |
| `limits.maxProcesses` | `256` | 子树进程数上限 `max_processes` |
| `limits.maxSubtreeRssBytes` | `2147483648` | 子树 RSS 上限 `max_subtree_rss`（2 GiB） |
| `limits.maxFds` | `4096` | 打开文件描述符上限 `max_fds` |
| `read.maxWait` | `900000` | `session.read` 的 `delay` / `lag` 上限（ms，15 分钟）；越界 `bad_request`，不静默钳制 |
| `read.bufferBytes` | `4194304` | 每 session raw 环形缓冲（4 MiB）；被覆盖时 `session.read` 返回 `dropped:true` + 区间 |
| `injection.cacheDir` | 空 | 注入产物内容寻址缓存目录；空 = `<config-dir>/artifacts`（见 §3.4） |
| `injection.consent` | `"ask"` | 本地/远端共同默认授权：`ask`（缺 `allow_injection=true` 时返回 `consent_required`）/ `allow` / `deny` |
| `injection.root` | `"~/.cache/termx"` | 默认注入根目录；本地展开本机 home，远端展开远端 home |
| `injection.helperLocal` | 空 | 本地 controller 上的 helper 产物路径；空表示不自动上传，使用远端预装 helper |
| `injection.paths.helper` | `<root>/bin/termx-helper` | 远端 helper 安装/预装目标 |
| `injection.paths.pwsh` | `<root>/runtimes/pwsh` | pwsh runtime 目录（本轮预留） |
| `injection.paths.bash` | `<root>/runtimes/bash` | bash runtime 目录（本轮预留） |
| `injection.paths.sh` | `<root>/runtimes/sh` | sh runtime 目录（本轮预留） |
| `local.injection` / `remote.injection` | 继承 `injection` | 可选覆盖；字段级合并，`paths` 按 key 覆盖。旧的 `remote.injection` 仍兼容 |

### 环境变量覆盖
- `TERMX_CONFIG`：配置文件路径。
- `TERMX_CONFIG_DIR`：覆盖 `service.configDir`。
- `TERMX_ENDPOINT`：覆盖 `service.endpoint`。
- `TERMX_TOKEN`：覆盖 token 文件。
- `TERMX_TOOL_LANG` / `TERMX_WEB_LANG`：语言。
- `TERMX_WEB_PASSWORD`：覆盖 `web.password`（测试/临时用；插件仅在非空时转传给 service）。
- 其余 service 调参（`TERMX_MAX_TERMINALS`、`TERMX_SSH_HISTORY_LIMIT`）由插件按配置转成 env 传给子进程。
- `TERMX_SSH_HISTORY_LIMIT`：SSH 连接历史条数上限，默认 `64`；`0` 表示禁用历史记录与列表。
- 插件先合并顶层 `injection` 与 `local.injection` / `remote.injection`，再把远端生效值转成下面的 env。
- `TERMX_REMOTE_INJECTION_CONSENT`：`ask`/`allow`/`deny`，默认 `ask`；非法值保留默认并 warn。
- `TERMX_REMOTE_INJECTION_ROOT`：注入根目录，默认 `~/.cache/termx`；设置后按 `<root>/bin/termx-helper` 与 `<root>/runtimes/{pwsh,bash,sh}` 重新派生路径。
- `TERMX_REMOTE_INJECTION_{HELPER,PWSH,BASH,SH}`：单独覆盖对应路径；非法路径保留原值并 warn，在连接前由路径校验给出明确错误。
- `TERMX_REMOTE_INJECTION_HELPER_LOCAL`：本地 controller 上的 helper 产物路径；空表示不自动上传。
- 远端路径规则：只允许绝对路径或 `~/...`；拒绝空值、空白/控制字符、`..` 组件与相对路径。`helperLocal` 是本机路径，不走该规则。

## 2. 插件缓存与日志
- 缓存/日志根：`~/.opencode/plugins-cache/@xiaoqiong0v0/opencode-termx/termx-service/`。
- service 文件日志：`<该目录>/service-YYYY-MM-DD.log`（UTC）。
- 保留：启动时删除超过 `log.maxDays` 的 `service-*.log`。
- 开关：读取 `~/.config/opencode/plugin-logger.jsonc` 的 `enabled`（默认 false），由插件传给 service 的 `--log-enabled`。
- 插件自身日志使用 `@xiaoqiong0v0/opencode-plugin-logger`。

## 3. termx-service 显式参数
```
termx-service --config-dir <DIR> [--port <u16>] [--token-file <FILE>]
              [--log-dir <DIR>] [--log-enabled true|false] [--log-max-days <N>]
              [--web-port <u16>] [--web-allow-remote true|false]
```
- `--config-dir` 必填（或显式 `TERMX_CONFIG_DIR`）；**无平台默认目录**。
- token 缺省 `<config-dir>/token`；port 文件 `<config-dir>/port`；runtime catalog 缺省 `<config-dir>/runtimes/index.json`。
- **token 文件权限**：默认路径与 `--token-file` 自定义路径一致，父目录不存在时创建；仅收紧 token 文件本身，不修改父目录 ACL。新建与复用已有非空 token 文件都会收紧为仅当前用户可访问——Unix `0600`；Windows 使用 protected owner-only DACL（仅当前用户 SID 的完全控制 ACE，等价 SDDL `O:<sid>D:P(A;;FA;;;<sid>)`；不额外授予 SYSTEM/Administrators，具备接管/备份权限的管理员仍可恢复访问）。Windows 在创建同目录随机后缀临时文件时通过创建安全描述符原子应用该 DACL（`CREATE_NEW`、仅写访问、创建到关闭不共享），并在同一句柄写入 token、`sync_all` 后关闭再 `rename` 替换；复用已有非空文件时先收紧 ACL 再读取，内容不变。长路径/UNC 与非 ASCII 路径按 verbatim UTF-16 处理。ACL 收紧/创建/写入/替换任一步失败均显式报错，清理临时文件失败并入错误，不破坏已有 token，不改变 token 解析优先级；错误信息与日志不包含 token 明文。
- `--log-enabled true` 时必须给 `--log-dir`；`--log-max-days` 默认 7。
- `--web-port` 缺省 `0`（不启动 Web）；`--web-allow-remote` 缺省 `false`。
- Web 登录密码**只**从环境变量 `TERMX_WEB_PASSWORD` 读取，不进命令行与日志。
- 插件自动启动时按上述参数显式传入（bin 来自 `service.bin`）。

### Web 绑定与鉴权
- `web.port = 0`：不启动 Web 服务（默认）。
- `web-allow-remote=false`（默认）：绑定 `127.0.0.1:<web-port>`，回环请求免登录。
- `web-allow-remote=true`：绑定 `0.0.0.0:<web-port>`，且必须配置非空 `TERMX_WEB_PASSWORD`（否则启动返回 `WebRemotePasswordRequired`）；非回环请求必须登录。
- 访问方式：本机 `http://127.0.0.1:<web.port>`；开启远程后从其他机器访问 `http://<主机>:<web.port>`，未登录页面请求重定向 `/login`，未登录 `/api/*` 返回 JSON 401（`auth_failed`）。
- 登录：`GET /login` 登录页；`POST /login`（form `password`）成功后写入 Cookie `termx_web=<随机>; HttpOnly; SameSite=Strict; Path=/`；`GET|POST /logout` 删除会话并清 Cookie；登录会话仅存内存 12 小时，惰性清理过期项；密码常量时间比较，不写日志。
- 未配置 `TERMX_WEB_PASSWORD`（即 `web.password` 为空）时，仅本机回环可访问；远程登录必失败并给出明确错误。
- 远程 Web 为明文 HTTP，仅建议在可信内网使用，或置于 HTTPS 反代之后。
- 插件连接前校验 endpoint 主机必须是 `127.0.0.1` 或 `[::1]`；外部地址直接拒绝，避免 token 发往非环回主机。
- 路由（HTTP，无 WebSocket/SSE，无外部 CDN）：
  - 页面：`GET /`（首页）、`GET /login`、`POST /login`、`GET|POST /logout`、`GET /app.js`、`GET /style.css`、`GET /xterm.js`、`GET /xterm.css`、`GET /favicon.ico`。
  - JSON API：`GET /api/tree`、`GET /api/status?session=`、`GET /api/read?session=&diff=1&cursor=`（或 `lines=&text=1`）、`GET /api/resources?session=&subtree=1`、`GET /api/transcript?session=&limit=`、`POST /api/create`、`POST /api/claim`、`POST /api/send`、`POST /api/resize`、`POST /api/terminate`。
  - 浏览器不接触 manager token；Web 服务端直接读取共享状态并复用同一 `session.*` 语义。
- 页面默认「信息」Tab（显示命令、`status`/`exit_code`/`incomplete` 与清洗后输出，2s 轮询 `/api/resources` 与 `/api/transcript`；native 会话显示无命令记录提示）。「原始控制台」Tab 使用 xterm.js，150ms 轮询 `/api/read?diff=1` 绘制字节；切换只切可见性、不销毁终端。
- 所有状态/错误消息写入**底部状态栏**，在「信息」和「原始控制台」两个 Tab 下都可见；`info`/`success`/`warning`/`error` 四色，点击关闭，同一消息关闭后重复上报不再自动弹回。**不使用 toast**；高频进度/等待态不刷屏；标题栏不显示状态文本。
- **树视图选择**：header 用 `session.tree`（见 `docs/specs/PROTOCOL.md` §8.2）展示全部会话，按 `depth`/`path` 分层，显示名称/状态/pid；刷新与新建后自动刷新并保留/选中当前会话。无按客户端的两级绑定选择。
- **信息页顶部**：显示当前 session 的 `state`、`pid`、`tty`、启动命令（`command` + `args`）与 `cwd`（来自 `session.status` 快照）。
- **新建终端**：header「新建终端」打开表单，名称（默认 `default`，作为 `path` 的一段）、类型 `local` / `runtime` / `ssh`。
  - `local`：程序、参数（空格分隔，支持单/双引号）、cwd、环境变量（每行 `KEY=VALUE`）、cols/rows。
  - `runtime`：`runtime_id`（如 `termx-pwsh`）与 `allow_injection` 勾选；由 service 按 runtime catalog 启动受管会话。
  - `ssh`：host/port/user、密码或私钥路径/口令、helper 路径、固定结构化程序 `termx-pwsh` 或 `termx-bash`、`accept_any_host_key` 与本次注入授权、cols/rows；helper 上传/摘要由 service 按注入配置自动处理。主机密钥默认 `ask`：未知主机弹出指纹确认，匹配 known_hosts 直接连接，指纹变化硬失败；`accept_any` 仅在高级/不安全选项中显式开启，且不写 known_hosts。回环地址不再默认静默接受。
  - `local` 自定义 cmd/args 不接入 shell 事件：只显示原始控制台，不生成信息页/transcript；模型用 `read`（默认最后 100 行（`-n, --lines N`），或 `--diff` / `--grep`，见 `docs/specs/PROTOCOL.md` §8.4）获取输出。
  - 提交 `session.create`（`tty:true`，`name` 只作为 `path` 一段；注入由 `runtime_id` 是否存在决定并带 `allow_injection`）。成功后刷新树视图并选中新会话，失败在弹窗内显示错误。
  - **密码/口令只随本次创建请求发送**（内存表单 → HTTP `POST /api/create`），不写页面文本、日志或 localStorage；关闭弹窗时清空。
- **生命周期**：所有会话一视同仁——存活到 `terminate` / `prune` / `idle_timeout` / 资源上限，不因客户端离开而终止，不因来源不同而有可见性差异。

## 3.1 单实例锁与 port/token 一致性
- 每个 `config_dir` 只允许一个 termx-service：启动时先对 `<config-dir>/service.lock` 取**排他文件锁**，再读/建 token、绑定主监听、原子写 `port`、最后绑定 Web（若启用）。
- 锁被占用时启动失败（`LockContended`），**不覆盖**已有 `port`/`token`；锁由进程持有的文件句柄维持，进程退出（含崩溃）由操作系统自动释放，无需手工清理。
- `port` 使用“同目录临时文件 + rename”原子替换：绑定中途失败不会留下半写文件，也不会破坏上一次成功写入的内容。
- 插件 autostart 的并发容错：子进程若因单实例锁立即退出，插件会在宽限期内重新读取 `port`/`token` 并握手一次；成功则复用已运行实例，不再报“connection refused”。

## 3.2 Runtime catalog（P1）

- 目录：`<config_dir>/runtimes/`（service 也可用 `ServiceConfig::with_runtime_dir` 覆盖；无新增必填 CLI 参数）。
- 索引：`<config_dir>/runtimes/index.json`；service 启动时读取一次，缺失/非法只记录警告并保持空 catalog，不影响旧 `cmd/args` 创建。
- P1 **不下载、不远程传输**；只使用本机已存在的文件。

```json
{
  "runtimes": [
    {
      "id": "termx-pwsh",
      "name": "termx-pwsh",
      "version": "0.1.0",
      "platform": "windows",
      "arch": "x86_64",
      "bin": "bin/termx-pwsh.exe",
      "args": []
    },
    {
      "id": "termx-bash",
      "name": "termx-bash",
      "version": "0.1.0",
      "platform": "linux",
      "arch": "x86_64",
      "bin": "bin/termx-bash",
      "args": ["--noprofile"]
    }
  ]
}
```

> 上面是 catalog 形状示例：`termx-pwsh` 为已实现产物；`termx-bash` 条目是预留 ID，当前没有对应二进制，配置后也等同 raw-only。

- 结构化事件 runtime ID：`termx-pwsh` 已实现（源码补丁发带外事件）；`termx-bash` 为**预留 ID**（catalog 可识别，但没有对应实现，使用它等同 raw-only）。直接启动的 `bash`/`sh`/`pwsh` 仍是 raw-only。
- `bin` 必须是 `runtimes/` 下的相对路径；拒绝绝对路径、`..`、盘符前缀与 symlink 越界。
- 启动前检查文件存在且可执行；Windows 按 `.exe/.cmd/.bat/.com`，Unix 检查执行位。
- `platform` / `arch` 与 `std::env::consts` 对齐：`windows|linux|macos`、`x86_64|aarch64`。
- `runtime.list` 只返回当前平台兼容项；`available` 表示 bin 存在且可执行（不暴露绝对路径）。
- 本契约中 `session.create` 用扁平 `runtime_id` 表达注入：`runtime_id` 非空即 injected（需 `allow_injection`，且 `tty` 必须为 true），缺失即 native；`tty` 决定 I/O 形态（默认 `true`，`session.run` 默认 `false`）。`runtime_id` 与自定义 `cmd/args` 互斥，服务端用 manifest 的 `bin`/`args` 覆盖。未知 ID → `not_found`；平台不兼容、路径越界、文件缺失/不可执行 → `bad_request`（见 `docs/specs/PROTOCOL.md` §8.2）。

## 3.3 SSH 连接历史

- 路径：`<config_dir>/ssh_history.json`；锁文件 `<config_dir>/ssh_history.json.lock`。
- 上限：`ssh_history_limit` / `TERMX_SSH_HISTORY_LIMIT`，默认 `64`；`0` 禁用。
- 权限：Unix `0600`；Windows 继承目录 ACL（不额外夸大已收紧）。
- 写入：同目录临时文件 + `rename` 原子替换；同进程互斥 + 跨进程排他文件锁串行化读-改-写。
- 损坏：JSON 解析失败按空历史处理并记录警告，不阻断 `session.create`；下一次成功记录会覆盖为合法文件。
- 记录字段：`host`、`port`、`user`、`auth_type`（`password` / `key`）、`use_count`、`last_used`（RFC3339 UTC）。
- **不保存**密码、私钥口令、私钥内容或私钥路径。
- 行为：仅 SSH `session.create` 成功后记录；失败、取消、`consent_required`、主机密钥未知/变化等路径不记录。
- 去重键：`host + port + user`；重复成功连接只 `use_count += 1` 并刷新 `last_used`。
- 淘汰：超限先淘汰 `use_count` 最小者；相同 `use_count` 淘汰 `last_used` 最旧者。
- 列表：`ssh.history.list` 持 manager token 即可调用（manager 全局访问），按 `last_used` 降序；可选用 `ssh.history.remove` / `ssh.history.clear`。

## 3.4 会话树限额、等待上限与注入产物缓存

- **状态**：协议已冻结（`docs/specs/PROTOCOL.md`），M1 已实现 `limits.*` / `run.timeout` / `read.maxWait` / `read.bufferBytes` 的服务端字段（`ServiceConfig`，`CurrentService` 已消费）；无消费者的旧配置（缓冲容量/记录容量等）已从 `ServiceConfig`、插件配置与模板删除。
- **限额**：`limits.maxDepth` / `limits.maxSessions` / `limits.maxProcesses` / `limits.maxSubtreeRssBytes` / `limits.maxFds`（默认见 §1，与 `PROTOCOL.md` §5.3 一致）。超软阈值发 `resource_warning`；超硬上限 `depth_blocked` / `resource_blocked` **默认阻断**，`allow_depth` / `allow_resource` 显式授权且仅本次解除。
- **等待上限**：`read.maxWait`（默认 900000 ms）约束 `session.read` 的 `delay` / `lag` 与条件等待时长；越界返回 `bad_request` 并给出允许区间。
- **输出缓冲**：`read.bufferBytes`（默认 4 MiB）为每 session raw 环形缓冲；覆盖时 `session.read` 返回 `dropped:true` + 区间，不伪装连续。
- **一次性 `session.run`**：`run.timeout`（默认 120000 ms，禁止 `0`，上限 900000）与 `limits.maxOneshotChildren`（默认 3，每父会话并发上限）约束 `session.run`（见 `PROTOCOL.md` §8.6）。
- **注入产物缓存**：
  - 路径：`injection.cacheDir`（空 = `<config-dir>/artifacts`）；按 `id + version + sha256` **内容寻址**布局。
  - manifest 字段：`id` / `version` / `platform` / `arch` / `sha256` / `protocol_version` / `bin` / `args`（见 `PROTOCOL.md` §11.1）。
  - 清理：提供 CLI/UI 清理入口；**清理不触碰运行中的会话**。
  - 写目标需授权：模型发起需审批（`allow_injection=true` 或 `consent_required`），UI 发起展示警告后执行（见 `PROTOCOL.md` §11.4）。

## 4. termx-cli / termx-client
- 必须显式 `--config-dir`（或非空 `TERMX_CONFIG_DIR`）；无平台默认。
- token 优先级：`--token` > `TERMX_TOKEN` > `TERMX_TOKEN_FILE` 指定的文件 > `<config-dir>/token`。
- 端口读 `<config-dir>/port`。
- **访问控制（已定）**：manager 全局——持 token 即可对任意会话 list/attach/read；**输入**由 lease 控制（`claim`/`release`）。CLI 不提供任何身份/作用域参数；`hello` 只带 `{ proto, token, client }`。
- **内置 runtime**：注入只由 `runtime_id` 是否存在决定（`PROTOCOL.md` §7/§8.2）——CLI 对应 `--runtime <ID>`（给出即注入）+ `--allow-injection`，I/O 形态用 `--tty`/`--no-tty`（默认 tty）。`--runtime` 与自定义 `cmd/args` 互斥。`termx-cli runtime list` 暂未实现（可通过 Web/协议 `runtime.list` 查询）。
- 插件按 `endpoint + token` 建立/复用连接；连接只是传输通道，不携带身份、不需要任何保活消息。opencode 会话关闭/重启只 `detach`，终端继续运行；Web 网关连接不经插件。

### 会话存活
- 会话**不因客户端离开而死**：存活到 `terminate` / `prune` / `idle_timeout` / 资源上限。
- `idle_timeout`（默认 `0` = 永不）按会话配置，到期由 service 终止该会话；不依据客户端存活状态判定。

## 5. 语言
- `toolLang`：插件工具描述与错误文案（en/zh）。
- `webLang`：Web UI 预留。
- service/CLI 运行日志语言当前固定（中文/英文混合）；后续可扩展。
