# AGENTS.md（项目级 v2）

本文件是 `opencode-termx-cli` 的硬约束。与全局 AGENTS.md 冲突时，本文件优先。

## 1. 项目目标

做一个**完美终端**：命令边界、退出码、信号、输出归属都来自 OS 或带外事件；目标是替换现有“能用”的终端，而不是再包一层。

## 2. 设计期铁律（未正式使用前）

1. **完美优先**：按理想架构设计，不因现有实现妥协。现有代码不是约束，也不是“必须复用”的理由。
2. **不做向下兼容**：协议字段、RPC、CLI、配置格式都可以破坏式演进。禁止为旧 JSON/旧客户端留兼容层；禁止改测试迁就旧行为；禁止“旧字段保留但废弃”或别名兼容。
3. **不复用非必需**：复用必须因为它本身正确；不因为“已经有了”而保留错误抽象。允许重写，但禁止无意义重写。
4. **禁止猜**：不用文本标记、静默超时、prompt 字符作为**主判据**。原生模式不做判断；注入模式的事件是唯一语义来源。
5. **不改用户环境**：不写用户 rc、不抢 `PROMPT_COMMAND`/`DEBUG`、不注入 shell 全局变量。注入只写专用缓存目录，且可清理。
6. **所有权唯一**：每台目标机一个 manager（本地 service / 远端 helper 同角色）；会话、PTY、事件、token 都归 manager。

## 3. 会话模型与寻址

1. **主键 `session_id`**；`path` 是全局唯一、不可变的别名（父路径 + 名称/序号）。
2. **CLI 定位用 `-s, --session <id|path>`**：`-s work`、`-s a/b` 表示嵌套路径，缺省 `default`；不存在独立的 `name` 定位。`--name` 只是创建时给 path 用的一个段；`-n` 归行数（`-n, --lines`）。
3. **访问控制 manager 全局**：持 token 的客户端可 list/attach/read 任意会话；**输入**由 lease 控制。禁止引入 `root_session_id`/`admin`/`@web`/`rebind` 之类的隔离模型。
4. **会话不因客户端离开而死**：没有 heartbeat/session_closed/client-idle/TTL；存活到 `terminate`/`prune`/资源上限。`idle_timeout` 按会话配置，默认 0（永不）。

## 4. 两种运行模式

1. **模式判定（两个正交字段）**：`tty` 决定 I/O 形态——`true` 为 PTY（可 `resize`、跑 TUI），`false` 为管道（普通程序，无 TTY）；`runtime_id` 是否存在决定是否注入——无 `runtime_id` 即 native，有 `runtime_id`（如 `termx-bash`）即 injected（需 `allow_injection` 授权，且 `tty` 必须为 true，runtime 目前只支持 PTY）。创建默认：`local`/`ssh`/`docker` 为 `tty=true`，`run` 为 `tty=false`。
2. **native（原生）**：只提供原始输入/输出（`lines`/`diff`/`grep`/`delay`/`lag`）；不做命令边界、完成、交互或缺失判断；**不得产生 `best_effort`/`incomplete`/`interactive`**。
3. **injected（注入）**：受管程序发 `A/B/C/D/O/X` 事件；命令边界、退出码、输出归属精确；提供 `exec`/`transcript`；**精确路径不得带 `best_effort`**。
4. **不存在 `best_effort`**：v2 没有“半精确”状态；注入失败就是 native（附 `injection_*` 错误/警告）。
5. `incomplete` 只属于 injected（文本可能缺失）；native 不产生。

## 5. 嵌套与资源

1. **嵌套 = 独立会话**：relay 为子程序分配独立 PTY + 独立事件端点 + 独立 token + `parent`；任意层，不共享父 PTY 做归属猜测。
2. **层级/资源可见**：每个会话暴露 `depth`/`parent`/`path`/资源（进程、RSS、fd）；`session.tree` 与 UI 同源。
3. **每新增一层必须显式警告**（模型与 UI 都能看到）；超硬上限必须阻断，解除需显式授权（仅本次）。
4. 警告/阻断不得只弹 UI，必须进入模型工具输出。

## 6. 注入

1. 写目标必须显式授权：模型发起需审批，UI 发起展示警告后执行。
2. 产物按 `runtime_id + version + sha256` 内容寻址；协议版本校验；不覆盖用户既有文件；提供清理入口。
3. 投递：本地 catalog / SSH 上传（SFTP）/ 容器 `exec -i` + `cat`；失败显式（`runtime_unavailable`/`injection_*`），不得伪装。

## 7. 协议与参数约定

1. 主协议 `termx/2`，helper `termx-helper/2`；不保留 v1 字段/方法/名称。
2. **时间单位统一 ms，名称不加后缀**（`timeout`/`older_than`/`delay`/`lag`），文档与帮助只写“单位 ms”。
3. 参数按常规习惯（CLI 契约，不设任何别名）：
   - **定位**：所有已存在会话的命令用 `-s, --session <id|path>`（支持 `a/b` 嵌套），默认 `default`；创建命令的新会话名用 `--name <path段>`（默认 `default`）；不存在按 name 定位的写法。
   - `session.create`：`parent`（id 或 path）、`tty`（默认 true；`session.run` 默认 false）、`runtime_id?`（存在即 injected，需 `allow_injection` 且 `tty` 为 true）、`cmd/args`、`cwd/env`、`name`、`force`、`idle_timeout`、`cols/rows`、`allow_depth`、`allow_injection`、`ssh`、`docker`。
   - `session.read`：`-n, --lines <N>`（默认 100，行数唯一写法）；`--diff` 增量；`--grep PATTERN`（`--nth`/`--only-matches`）；`--delay`/`--lag`；`--text`；数据源 `--source buffer|history`；不提供按命令读取（按命令用 `transcript --limit`）。
   - `session.exec`：`command` + `timeout`；`session.transcript`：`limit`/`command_id`（CLI：`transcript -s <path> [--limit N] [--json]`）。
   - `session.run`：`parent?`、`tty?`（默认 false）、`cmd`、`args?`、`cwd?`、`env?`、`timeout?`（默认 120000，禁止 0，上限 900000）、`keep?`（默认 false）；一次性 native，等待进程 `exited` 返回真实退出码/信号，`stdout`/`stderr` 各 64 KiB 超限 `truncated`；正常结束默认**自动删除会话**（`keep=true` 才保留并返回 `session_id`），超时杀整个进程树并终止会话；每个父会话默认最多 3 个并发 run（`limits.maxOneshotChildren`）。
   - 创建子命令：`local [<cmd>...]` / `ssh <user@host[:port]>` / `docker <container> [--shell sh]` 用 `--tty/--no-tty`（默认 tty）与 `--runtime ID`（存在即注入）+ `--allow-injection`；`run "<cmd>" [--parent <id|path>] [--tty|--no-tty] [--timeout 120000] [-c/--cwd] [--env K=V] [--keep]`；新会话名一律 `--name`（容器是独立子命令，不在 `local` 上挂开关）。
   - 不提供 `session.wait`（一次性等待进程退出用 `session.run`）；不提供 `subscribe`/`rebind`/独立 `list`/独立 `output`。
4. 游标/序号：`cursor` = 输出字节位置；`seq` = 事件位置；不引入 `revision`。
5. `resize` 只影响后续输出：不重排、不回拉 scrollback、光标钳制；作为事件入日志。

## 8. 多语言与文档

1. 所有模型/用户可见文案必须中英成对（i18n key 成对）；新增命令/错误码同批补齐。
2. 协议/状态/能力矩阵（`PROTOCOL.md`、`ASYNC.md`、`STATUS.md`）与实现同批更新。
3. 文档只写契约，不写实现细节与历史沿革；过时概念直接删除，不保留“旧模型说明”。

## 9. 每次改动自检

- [ ] 是否引入了猜测、静默完成或文本标记作为主判据？
- [ ] 是否留了兼容层、旧字段、别名或旧测试妥协？（应删除）
- [ ] 是否使用了 `root_session_id`/`admin`/`@web`/`rebind`/`heartbeat`/`best_effort`/`revision` 等 v1 概念？（应删除）
- [ ] `-s` 是否按 `session_id`/`path` 定位、`-n` 是否为行数、创建名是否走 `--name`？时间参数是否 ms 且无后缀？
- [ ] 模态（native/injected）边界是否清晰：native 无推断标记，injected 无 `best_effort`？
- [ ] 协议/状态/能力矩阵是否同批更新？
- [ ] 中英文案是否成对？
