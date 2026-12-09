# opencode-termx-cli

用 Rust 重写终端会话/进程监督层的独立项目，目标是为本地终端与 SSH 终端提供**真实进程状态**、**精确退出/中断**和**交互事件**，而不是依赖输出文本中的完成标记。

> 当前状态：**M0–M6 已完成**（协议、service、本地 PTY/stdio、交互识别、客户端、SSH + helper）；M6 之后已增量落地：exec/read 有界契约、pwsh 宿主输出事件与 `incomplete`/`interactive` 语义、远端 `O` 事件转发、`transcript --limit` 总预算、e2e 固化进 `scripts/`。当前缺口与能力矩阵见 `docs/process/STATUS.md`。

> 架构：**中心化 termx service**。终端归服务所有；opencode 模型/Web/CLI 都是客户端，经**本机 WebSocket（环回）+ token** 访问。opencode 会话重启只 detach，不杀终端。

## 为什么独立
- 与现有 `opencode-ssh-tool`（Node/TypeScript 插件）解耦，避免 npm 插件构建链与 Rust 二进制/跨平台发布互相牵制。
- 终端/PTY/进程树/SSH 属于独立运行时能力；中心 service 常驻，opencode 只做客户端 adapter。
- 不再按当前插件的“Bun/Node 进程内会话”架构实现；Web/模型都改为访问 service。

## 目标能力
- 本地 PTY：启动 shell/程序，保留 cwd/env/交互；进程组、子进程树、exit code、signal 精确可见。
- SSH：PTY 会话；远端允许安装可选 `termx-helper` 时获得与本地同级的进程/命令状态；helper 不可用时回退 shell integration + best-effort。
- 交互识别：普通程序也可能按 stdin/stdout 方式交互；运行中程序可能切换（shell → python → sudo/ssh）。进入/退出交互时产生事件，模型不再同步等待。
- 事件化：`started` / `output` / `output_dropped` / `waiting_input` / `interactive_changed` / `attached` / `detached` / `lease_revoked` / `exited` / `interrupted` / `error`（含 `service_lost`）/ `capabilities`。
- 生命周期：默认 `idle_timeout=0`（永不超时）；opencode 会话重启只 detach，不中断终端；用户可配置超时/显式断开。

## 文档
- `docs/process/STATUS.md`：完美判定标准、能力矩阵（完美/部分/缺口）、`termx-pwsh` 专项分析与后续决策。
- `docs/process/REQUIREMENTS.md`：目标、场景、范围冻结、功能/非功能需求、决策记录（已确认）、可测验收。
- `docs/specs/PROTOCOL.md`：**术语/状态/事件/RPC 的唯一权威**（传输、鉴权、序号/游标、背压、错误码、版本）。
- `docs/process/DEV_PLAN.md`：技术选型、crate 结构、里程碑 M0–M6、门禁、测试策略、风险。
- `docs/design/ARCHITECTURE.md`：分层、事件状态机、依赖与质量门禁。
- `docs/reference/REFERENCE_AND_PITFALLS.md`：旧实现可参考点、已知坑、设计约束。
- `docs/design/ADAPTER.md`：opencode `termx_*` 工具 → RPC 映射与事件通知契约。
- `docs/specs/ASYNC.md`：并发交互点清单（共享状态/保护手段/顺序契约）。
- `docs/design/FRAMEWORK_REDESIGN.md`：Runtime 自带 + 下拉选择、产物分发/缓存、协议 v2 与目标目录的重构方案（设计提案）。

## 实现顺序
见 `docs/process/DEV_PLAN.md` 的里程碑 M0–M6：工程骨架 → service 骨架 → 本地 PTY → stdio/流控 → 交互识别 → CLI/adapter → SSH/helper。

## opencode 插件（项目内）
- **包名**：`@xiaoqiong0v0/opencode-termx`（`private: true`，当前为本地插件，不发布）。
- **源码（跟踪）**：`opencode-plugin/termx/`（`src/termx.ts` + `src/termx-rpc.mjs` + `package.json` + `tsconfig.json`）。
- **生成**：`node scripts/build-opencode-plugin.mjs` → 用 esbuild 打包为 `.opencode/plugins/termx.js`，并写 `.opencode/package.json`。
- **全局配置**：`~/.config/opencode/termx.jsonc`（首次生成模板；语言、service autostart/端口/token、web 端口、日志保留、限额）。详见 `docs/specs/CONFIG.md`。
- **自动启动**：service 不可连时插件按配置拉起 `termx-service`，显式传 configDir/port/token/日志目录与开关；日志落 `~/.opencode/plugins-cache/@xiaoqiong0v0/opencode-termx/termx-service/`。
- **类型检查/构建**：`cd opencode-plugin/termx && npm run typecheck`、`npm run build`（产出 `dist/`，`npm pack --dry-run` 校验发布内容）。
- **日志**：使用 `@xiaoqiong0v0/opencode-plugin-logger`；开关见 `~/.config/opencode/plugin-logger.jsonc` 的 `enabled`（默认关）。
- **Web**：默认仅本机 `http://127.0.0.1:<web.port>`（回环免登录）；远程需 `web.allowRemote=true` + `web.password` 并在 `/login` 登录；`web.port=0` 不启动。
- `.opencode/` 由 opencode 管理并已 gitignore（插件产物与 `node_modules` 不入库）；源码改动后需重新生成。
- 加载：opencode 自动发现 `.opencode/plugins/`；本项目**不需要根 `opencode.json`**（`plugin` 数组仅用于 npm/远程 spec，勿登记本地文件）。
- 前置：先显式启动 `termx-service --config-dir <DIR> [--log-dir <DIR> --log-enabled true]`（配置目录不再推导平台默认；`TERMX_CONFIG_DIR` 仅作为显式来源）。
- 工具：`termx_exec` / `termx_local` / `termx_ssh` / `termx_list` / `termx_status` / `termx_read` / `termx_send` / `termx_resize` / `termx_signal` / `termx_terminate` / `termx_prune` / `termx_attach` / `termx_detach` / `termx_claim` / `termx_release`。
- 输出完整性：混合 host+native、宿主事件帧丢弃或 PTY 顺序屏障失败时，命令记录带 `incomplete=true`（`exec`/`read` 首行与 `transcript` 结果块标记 `[incomplete]`）；退出码/状态仍来自真实事件，不伪造。交互标记：命令执行期间观察到等待输入（如 `Read-Host`）时记录带 `interactive=true`（`exec`/`read` 首行写 `interactive=true`、`transcript` 结果块标记写 `[interactive]`、`transcript` 文本首行写在 `[status ...]` 里）——弱语义（来自 PTY 静默启发式，长静默命令也可能命中；仅结构化终端、命令仍 running 期间才可能标记），提示输出里可能含交互提示与输入回显，不做文本过滤。已知限制：Read-Host 等交互提示会作为命令输出记录；单条命令输出上限 64 KiB；`transcript --limit N` 合计输出受总预算 128 KiB（UTF-8 字节，含标记行与块间空行）限制，超预算时从最旧块整体丢弃、最新单块自身超预算则保留末尾并加 `[truncated]`（该分支为防御性逻辑：单条命令输出上限 64 KiB 低于 128 KiB 总预算，当前数据约束下不会触发），被丢弃块数在结果最前加一行说明。
- 加载时机：opencode 启动时加载；修改插件/配置或重新生成后需重启 opencode。
- 自测：`node scripts/termx-plugin-selftest.mjs`（需 service 运行，直接引用跟踪源码）。

## 实现边界：自研终端，不把 PTY 当黑盒
- **不引入 node-pty**；也不把 `portable-pty` 之类的现成封装当终端实现。
- Linux/macOS：直接调用 PTY 系统接口（`/dev/ptmx`、`grantpt/unlockpt`、termios/ioctl）管理主从端。
- Windows：直接绑定 `CreatePseudoConsole` / `ResizePseudoConsole` / `ClosePseudoConsole`，配合 `STARTUPINFOEX` 与 Job Object；ConPTY 只作为字节传输层。
- **自研**：VT/ANSI 解析、屏幕/滚动缓冲、光标/模式、键盘编码、粘贴/焦点、进程组/前台进程、事件状态机。
- 终端核心跑在**独立 daemon 进程**，绝不继承 opencode 的 stdin/stdout/控制终端；CLI/opencode 通过 WebSocket（环回）/JSON 事件通信。
- 如果连 OS PTY/ConPTY 都不允许：只能支持普通程序的 stdin/stdout 管道模式，无法可靠支持 vim/top/ssh 密码提示等全屏交互程序；这是范围裁剪，不是实现细节。

## CLI 用法
`termx-cli` 必须显式给出 `--config-dir <DIR>` 或 `--endpoint <URL>` 之一（也可用非空 `TERMX_CONFIG_DIR`），**不再推导平台默认配置目录**。只给 `--config-dir` 时读取其中的 `port` 与 `token` 自动连接；只给 `--endpoint` 时必须提供 `--token` 或非空 `TERMX_TOKEN`（或同时给 `--config-dir` 读取 token 文件）。token 优先级：`--token` > `TERMX_TOKEN` > `<config-dir>/token`；endpoint 必须是 `ws://127.0.0.1:<port>` 或 `ws://[::1]:<port>`。

定位与命名：**已有会话一律 `-s, --session <id|path>`**（支持 `a/b` 嵌套路径，默认 `default`）；**创建命令的新会话名用 `--name <path段>`**（默认 `default`）；行数用 `-n, --lines <N>`（默认 100）。不设任何别名。

```sh
# 创建命名 PTY（默认 %COMSPEC% / $SHELL）；新会话名走 --name
termx-cli local --name build
termx-cli local -c D:/work --env NODE_ENV=development --cols 120 --rows 30 --name build
termx-cli ssh user@host:22 --name remote
termx-cli docker my-container --shell sh --name cont
termx-cli run "echo hi" --timeout 120000
termx-cli run "make build" --parent build --keep

# 命令与读取（-s 定位；行数 -n/--lines；按命令收集用 transcript --limit）
termx-cli exec "make test" -s build --timeout 5000
termx-cli read -s build -n 100
termx-cli read -s build --diff
termx-cli read -s build --grep "ERROR" --only-matches
termx-cli read -s build --source history
termx-cli transcript -s build --limit 10 --json

# 终端操作：一律 -s/--session 定位（id 或 path，默认 default）
termx-cli list --tree
termx-cli status -s build
termx-cli send "make test" -s build --enter   # 同一连接内自动 claim
termx-cli resize -s build --cols 120 --rows 30
termx-cli signal -s build SIGINT
termx-cli terminate -s build --subtree
termx-cli detach --all

# prune 必须显式给过滤；不隐式清空
termx-cli prune --states exited
termx-cli prune --states exited --older-than 3600000

# 机器可读：事件/结果为单行 JSON（output 以 base64 承载）
termx-cli --json list
```

CLI 是「一次调用一条连接」：`send` 会在同一连接内先自动 `claim` 再发送；`--force` 可抢占他人持有的 lease。会话级子命令必须给 `-s, --session`（创建命令用 `--name` 命名新会话）；`terminate` 显式 `--subtree` 才处理子树，`prune` 必须显式给 `--states`/`--older-than`。创建子命令为 `local` / `ssh` / `docker <container>` / `run`（容器是独立子命令，不在 `local` 上挂开关）。`local`/`ssh`/`docker` 用 `--tty`/`--no-tty`（默认 tty；`tty` 决定 PTY 还是管道）与 `--runtime ID`（给出即注入，需 `--allow-injection`）。`run "<cmd>"` 是**一次性 native 执行**（`session.run`）：默认管道（`--no-tty`）、`--timeout` 默认 120000 ms（禁止 0，上限 900000），等待进程退出返回真实退出码/信号，`stdout`/`stderr` 各 64 KiB 超限 `truncated`；正常结束默认**自动删除会话**并自动清理其资源，`--keep` 才保留并返回 `session_id`，超时杀整个进程树并终止会话（`timed_out=true`），每个父会话默认最多 3 个并发 run（`limits.maxOneshotChildren`）。

## 构建与测试
要求 stable Rust ≥ 1.85（edition 2024）。仓库提交 `Cargo.lock`，本机与 CI 门禁统一使用 `--locked`：
```sh
cargo test --workspace --locked
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```

Windows 本机可用 `scripts/ci.ps1` 一次跑完上述三项门禁。