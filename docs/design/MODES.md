# 两种运行模式（契约 v1）

- 状态：**已确认（v1）**；等待上限与 `--diff`/`--lag`/`-n`/`--lines` 语义已定
- 依据：`AGENTS.md`（完美优先、禁止猜、降级显式）
- 关联：`docs/design/SESSION_TREE.md`（会话树/嵌套）、`docs/specs/PROTOCOL.md`（v2；本契约与 SESSION_TREE 已并入其中）、`docs/process/STATUS.md`

## 0. 一句话

- **模式判定（两个正交字段）**：`tty` 决定 I/O 形态——`true` 为 PTY（可 `resize`、跑 TUI），`false` 为管道（普通程序，无 TTY）；`runtime_id` 是否存在决定是否注入——无 `runtime_id` 即原生，有 `runtime_id`（如 `termx-pwsh` / `termx-bash`）即注入（需 `allow_injection`，且 `tty` 必须为 true）。
- **原生模式**：raw 终端。只提供「输入」与「读取」，**不做任何完成/交互判断**；模型自己等待、自己判断。
- **注入模式**：受管终端。事件驱动，边界/退出码/归属精确，提供 `exec`/`transcript` 等命令级能力。

## 1. 原生模式（raw）契约

### 1.1 提供的能力

| 能力 | 说明 |
|---|---|
| `create` | 启动目标机原本的程序（本地/SSH/容器），不注入、不设事件 env；`tty` 决定 PTY 或管道 |
| `send` | 原样写入 stdin（字节） |
| `read` | 读取输出，支持下列模式 |
| `run` | 一次性原生执行（`session.run`）：等待进程 `exited`（OS wait，非文本推断），返回真实退出码/信号；stdout/stderr 各 64 KiB 超限 `truncated`，正常结束默认自动删除会话（见 `PROTOCOL.md` §8.6） |
| `resize` / `signal` / `terminate` / `status` | 机械性生命周期操作 |
| `attach` / `detach` | 客户端行为，不杀终端 |

### 1.2 `read` 的模式

| 参数 | 语义 |
|---|---|
| `-n, --lines <n>` | 返回最后 n 行文本（按 `\n`；末尾无换行的部分行算一行）；**缺省 n = 100，且为默认模式**（行数唯一写法，不设别名） |
| `--diff` | 返回**自上次读取以来的新输出**（按客户端游标增量；返回新游标）；终端创建后首次读取包含全部未读输出；`send` 不重置游标 |
| `--grep PATTERN` | **一次性检索**保留输出（`--only-matches` 只回匹配片段、`--nth N` 只回第 N 处）；不推进游标；无匹配返回空结果而非错误 |
| `--delay <ms>` | **读取前**延迟：先等 D 毫秒再读（模型自己控制节奏） |
| `--lag <ms>` | **后置等待**：条件满足后再等 L 毫秒才读/返回；与 `--diff` 组合 = 等到有 diff，再等 L 毫秒，返回累计差异 |
| `--text` | 清洗后文本：**完全剥离 ANSI 转义**（默认 raw 字节，base64） |

- 三种读取模式（`lines`、`diff`、`grep`）互斥；**都不给时默认 `lines`（最后 100 行）**。

- 所有时间参数单位统一 **ms**，范围 **0–900000（15 分钟，默认上限，可配置）**；超出范围直接报错并给出允许区间（不静默钳制）
- 长轮询不引入 `--delay` / `--wait`；长轮询 = `--diff` + `--lag`
- 不支持的等待 flag（如 `--wait`）传了**忽略**（不报错）
- `--lag` 不是完成判定：只表示“条件满足后再等这么久”，不推断命令是否结束
- 条件等待（`--diff` 等到有 diff）同样受 0–900000 ms 上限约束；超时返回 `changed=false` + 当前游标，不推断命令结束
- `-n/--lines` 与 `--diff` **互斥**（一个绝对、一个增量，混用易误读）

### 1.3 明确不做（不支持即报错，不静默降级）

- **不做命令记录 / transcript**：没有“一条命令”的概念
- **不做 `exec` 等待**：没有完成判定，`exec` 在原生模式不可用
- **不做按命令读取**：native 只有按行/按游标的读；按命令的读取属于 injected 的 `transcript --limit`
- **不做交互识别**：没有 `waiting_input` / `interactive` / `interactive_changed`
- **不做缺失/降级标记**：没有任何“完成/缺失”推断，因此不存在 `incomplete` 等标记
- 不解析提示符、不做文本猜测、不做静默超时判定
- `session.run`（`PROTOCOL.md` §8.6）的「等待」是 OS `wait`（等进程 `exited`），不是完成判定推断，因此属于原生能力，不报 `unsupported_in_native`

### 1.4 数据诚实性（仍是硬要求）

- 输出缓冲有界：若模型落后导致旧数据被丢弃，返回 `dropped=true` 与丢弃区间；**不能假装连续**
- 游标是字节序号，跨丢弃区间时明确告知不可连续
- `status` 只报进程/连接存活，不报“命令完成”

## 2. 注入模式（structured）契约

- 目标机 manager 投递受管程序（`termx-bash`/`termx-pwsh` 等），启动时设事件端点与 token
- 事件：`A/B/C/D/O/X`，命令边界、真实 exit code、输出归属由事件与 OS 决定
- 提供：`exec`（有界等待）、`read`（`-n/--lines` / `--diff` / `--grep`，数据源 `--source buffer|history`）、`transcript`（`--limit`）、交互事件、`incomplete` 标记
- 精确路径不带降级标记（注入失败显式报错，或降级为 native 并附 `injection_*` 错误/警告）
- 嵌套按 `SESSION_TREE.md`：独立会话 + relay + 层级/资源可见 + 逐层警告

## 3. 模式选择

| 入口 | 行为 |
|---|---|
| 模型创建 | 指定 `tty`（I/O 形态）；注入由 `runtime_id` 是否存在决定，注入需授权（`allow_injection`） |
| UI 创建 | 选择 `tty`；带 `runtime_id` 的注入展示警告（写入目标 + 层级/资源提示）后执行 |
| 已存在终端 | `tty` 与注入能力固定；切换 = 新会话（不原地改） |

## 4. 验收标准

1. 原生模式下调用 `exec` / `transcript` 返回明确“不支持”错误，不静默降级。
2. 原生模式结果中**不出现** `incomplete` / `interactive` 字段或标记，也不产生任何完成推断。
3. `read --diff` 连续两次读取能正确拼接出完整输出；丢弃时返回 `dropped=true` 与区间。
4. `--delay` 只延迟、不改变数据；`--lag` 在无新数据时按上限超时返回 `changed=false`。
5. `send` 原样写入，不做 CRLF 归一、不加回车。
6. 注入模式：`exit 7` 得到 `exit_code=7` 且无降级标记；`transcript` 精确记录；嵌套层可见。

## 5. 已确认（v1）与剩余未决

### 5.1 已确认

- `--diff` = 按客户端游标的增量：自上次读取之后的新输出；返回新游标；`send` 不重置游标
- 新 attach 客户端的游标从「当前时刻」开始（不自动回放历史；需要历史用 `-n/--lines`）
- `-n/--lines` 与 `--diff` 互斥
- `--text` 完全剥离 ANSI 转义
- 所有时间参数 0–900000 ms（15 分钟，默认上限、可配置）；越界报错
- 条件等待超时返回 `changed=false` + 当前游标

### 5.2 剩余未决（默认值已定，可调）

- 输出缓冲：每 session raw 环形缓冲默认 **4 MiB**（可配）；被覆盖时返回 `dropped:true` + 区间
- 原生模式 `status`：保留**只读**进程树信息（不做判断）
