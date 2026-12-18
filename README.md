# opencode-termx-cli

用 Rust 重写终端会话/进程监督层的独立项目，目标是为本地终端与 SSH 终端提供**真实进程状态**、**精确退出/中断**和**交互事件**，而不是依赖输出文本中的完成标记。

> 当前状态：**M1 native manager 已实现**（`contract` / `session_tree` / `native_backend` / `CurrentService` / `session.run` / 当前契约 `termx` CLI / 资源采样）。SSH + helper + patched `termx-pwsh` 已接入（容器可 SSH 进入）；relay 嵌套、注入、Web 远程登录属于后续里程碑；opencode 插件已适配当前 TCP/`session.*` 契约。当前缺口与能力矩阵见 `docs/process/STATUS.md`。

> 架构：**中心化 termx service**。终端归服务所有；opencode 模型/Web/CLI 都是客户端，经**本机 TCP 环回 + 按行 JSON + token** 访问。opencode 会话重启只 detach，不杀终端。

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
- `docs/design/FRAMEWORK_REDESIGN.md`：Runtime 自带 + 下拉选择、产物分发/缓存、协议与目标目录的重构方案（设计提案）。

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
- **Web**：`web.port>0` 时本机 `http://127.0.0.1:<web.port>` 提供 xterm 全屏面板（session 树、新建 local/runtime/SSH、diff 轮询、输入/resize/终止、信息 Tab）；远程访问需 `web.allowRemote=true` + `TERMX_WEB_PASSWORD` 登录；远程登录后置；`web.port=0` 不启动。
- `.opencode/` 由 opencode 管理并已 gitignore（插件产物与 `node_modules` 不入库）；源码改动后需重新生成。
- 加载：opencode 自动发现 `.opencode/plugins/`；本项目**不需要根 `opencode.json`**（`plugin` 数组仅用于 npm/远程 spec，勿登记本地文件）。
- 前置：先显式启动 `termx-service --config-dir <DIR> [--log-dir <DIR> --log-enabled true]`（配置目录不再推导平台默认；`TERMX_CONFIG_DIR` 仅作为显式来源）。
- 工具：`termx_exec` / `termx_local` / `termx_ssh` / `termx_list` / `termx_status` / `termx_read` / `termx_send` / `termx_resize` / `termx_signal` / `termx_terminate` / `termx_prune` / `termx_attach` / `termx_detach` / `termx_claim` / `termx_release`。
- 输出完整性：混合 host+native、宿主事件帧丢弃或 PTY 顺序屏障失败时，命令记录带 `incomplete=true`（`exec` 首行写 `incomplete=true`、`transcript` 文本 flags 含 `incomplete`（如 `[done incomplete]`））；退出码/状态仍来自真实事件，不伪造。交互标记：host 交互 Prompt（如 `Read-Host` 提示，及 `-AsSecureString`/`-MaskInput`/credential 的掩码 `*` 回显）写入的 `O` 帧由 host 精确标 `interactive=true`（不是等待输入启发式或文本/prompt 猜测）；对应命令记录/`exec` 带 `interactive=true`（`exec` 首行写 `interactive=true`、`transcript` 文本 flags 含 `interactive`（如 `[done interactive]`））；普通命令输出不带该标记。提示与掩码回显仍属于该命令的可见输出（不删除、不做文本过滤；掩码不含明文），普通输入回显走 PTY，`Read-Host` 返回值的正常输出按普通 `O` 记录。已知限制：Read-Host 等交互提示会作为命令输出记录；单条命令输出上限 64 KiB；`transcript --limit N` 合计输出受总预算 128 KiB（UTF-8 字节，含标记行与块间空行）限制，超预算时从最旧块整体丢弃、最新单块自身超预算则保留末尾并加 `[truncated]`（该分支为防御性逻辑：单条命令输出上限 64 KiB 低于 128 KiB 总预算，当前数据约束下不会触发），被丢弃块数在结果最前加一行说明。
- 加载时机：opencode 启动时加载；修改插件/配置或重新生成后需重启 opencode。
- 自测：`node scripts/termx-plugin-selftest.mjs`（需 service 运行，直接引用跟踪源码）。

## 实现边界：自研终端，不把 PTY 当黑盒
- **不引入 node-pty**；也不把 `portable-pty` 之类的现成封装当终端实现。
- Linux/macOS：直接调用 PTY 系统接口（`/dev/ptmx`、`grantpt/unlockpt`、termios/ioctl）管理主从端。
- Windows：直接绑定 `CreatePseudoConsole` / `ResizePseudoConsole` / `ClosePseudoConsole`，配合 `STARTUPINFOEX` 与 Job Object；ConPTY 只作为字节传输层。
- **终端渲染**：daemon 只维护 PTY 字节通道与会话/事件状态；Web 面板使用 `crates/termx-service/web_assets/xterm.js` 渲染（不再有 `termx-terminal` crate）。
- 终端核心跑在**独立 daemon 进程**，绝不继承 opencode 的 stdin/stdout/控制终端；CLI/opencode 通过环回 TCP 的按行 JSON + `session.*` 通信。
- 如果连 OS PTY/ConPTY 都不允许：只能支持普通程序的 stdin/stdout 管道模式，无法可靠支持 vim/top/ssh 密码提示等全屏交互程序；这是范围裁剪，不是实现细节。

## CLI 用法
`termx` 通过环回 TCP 连接当前 `CurrentService`（`termx/1`）。默认从非空 `TERMX_CONFIG_DIR` 或 `--config-dir <DIR>` 读取 `port`/`token`；也可用 `--port <N>` + `--token <TOKEN>` 显式覆盖。token 优先级：`--token` > `TERMX_TOKEN` > `TERMX_TOKEN_FILE` 指定的文件 > `<config-dir>/token`。

定位与命名：**已有会话一律 `-s, --session <id|path>`**（支持 `a/b` 嵌套路径，默认 `default`）；**创建命令的新会话名用 `--name <path段>`**（默认 `default`）；行数用 `-n, --lines <N>`（默认 100）。不设任何别名。

```sh
# 创建命名 PTY（默认 %COMSPEC% / $SHELL）；新会话名走 --name
termx --config-dir .tmp/termx local --name build
termx --config-dir .tmp/termx local -c D:/work --env NODE_ENV=development --cols 120 --rows 30 --name build
termx --config-dir .tmp/termx run "echo hi" --timeout 120000
termx --config-dir .tmp/termx run "make build" --parent build --keep

# 读取（-s 定位；行数 -n/--lines；--diff 使用本地 cursor 文件）
termx --config-dir .tmp/termx read -s build -n 100
termx --config-dir .tmp/termx read -s build --diff
termx --config-dir .tmp/termx read -s build --grep "ERROR" --only-matches

# 终端操作：一律 -s/--session 定位（id 或 path，默认 default）
termx --config-dir .tmp/termx list --tree
termx --config-dir .tmp/termx status -s build
termx --config-dir .tmp/termx send "make test" -s build --enter   # 同一连接内自动 claim
termx --config-dir .tmp/termx resize -s build --cols 120 --rows 30
termx --config-dir .tmp/termx signal -s build SIGINT
termx --config-dir .tmp/termx terminate -s build --subtree

# prune 必须显式给过滤；不隐式清空
termx --config-dir .tmp/termx prune --states exited
termx --config-dir .tmp/termx prune --states exited --older-than 3600000

# 机器可读：结果为 JSON
termx --config-dir .tmp/termx list --tree --json
```

CLI 是「一次调用一条连接」：`send` 会在同一连接内先自动 `claim` 再发送；`--force` 可抢占他人持有的 lease。`exec`/`transcript` 仅 injected（M1 native 返回 `unsupported_in_native`）；`ssh` 已接 SSH+helper；`docker` 直连未实现，请 SSH 到容器。`run "<cmd>"` 是**一次性 native 执行**（`session.run`）：默认管道、`--timeout` 默认 120000 ms（禁止 0，上限 900000），等待进程退出返回真实退出码/信号，`stdout`/`stderr` 各 64 KiB 超限 `truncated`；正常结束默认**自动删除会话**并自动清理其资源，`--keep` 才保留并返回 `session_id`，超时杀整个进程树并终止会话（`timed_out=true`），每个父会话默认最多 3 个并发 run（`limits.maxOneshotChildren`）。

## 构建与测试
要求 stable Rust ≥ 1.85（edition 2024）。仓库提交 `Cargo.lock`，本机与 CI 门禁统一使用 `--locked`：
```sh
cargo test --workspace --locked
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```

Windows 本机可用 `scripts/ci.ps1` 一次跑完上述三项门禁；当前契约 native e2e 用 `pwsh scripts/run-termx-native-e2e.ps1`。