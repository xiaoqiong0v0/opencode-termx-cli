# 输出精准化

- 状态：P0–P4 分阶段见 §11；`sync`/`sync_ack`（`S`/`K`）与 `pty_window` 来源已实现并写入 `PROTOCOL.md`。
- 依据：`AGENTS.md`（完美优先、禁止猜、降级显式、所有权唯一）
- 关联：[HOST_OUTPUT_EVENTS](HOST_OUTPUT_EVENTS.md)（现有 `C/O/D` 实现）、[MODES](MODES.md)（native/injected 模式契约）、[SESSION_TREE](SESSION_TREE.md)（嵌套与独立会话）、`../specs/PROTOCOL.md` §8.3/§9/§10
- 范围：只约定**命令级输出是否可信、来源如何声明、边界如何同步、降级如何显式**；不引入新 UI 概念，不恢复已撤回的 Raw 区块。

## 0. 一句话

主 PTY 是 OS 提供的多写者字节管道，**能读到字节不等于能证明归属**。因此命令级输出只在「有带外事件证据」或「字节窗口被显式隔离」时才算精确；其余一律标 `incomplete`，不冒充精确。

## 1. 目标与非目标

**目标**

- 命令级输出精准：命令文本、输出归属、退出码、结束边界四者一致，且来源可追溯到明确证据。
- 边界只由带外事件与 OS 事实（进程退出、管道 EOF/close）决定，不用时间窗、字符匹配、prompt 猜测或静默推断作主判据。
- 精确路径不带降级标记；降级路径显式标记，绝不以「看起来正常」通过。
- 后台写者不污染前台 PTY；无法隔离时必须显式声明。

**非目标**

- 不做进程树 UI：左栏永远是**会话树**，父子只表示逻辑归属，不枚举 OS 进程。
- 不恢复 Raw 区块展示：命令输出走 transcript 的 `output`；需要原始字节时用 `session.read`。
- 不按内层 REPL / 嵌套 shell 的内部命令切分：Python REPL 里每条 `print`、嵌套 shell 里每条 `ls` 不再单独成条，整段算一个窗口。
- 不为每个进程单独分配 PTY：独立 PTY 仅供**独立会话**使用，避免破坏 `isatty`/`/dev/tty`/job control。

## 2. 精确性定义

命令记录精确成立，需同时满足三件事：

1. **边界来自 `C`/`D`**：`C` 建立 `command-id` 与代次，`D` 用同一 `command-id` 结束；边界其他来源（超时、静默、屏幕文本）只能产生 infer 结果，不能产生精确记录。
2. **输出按字节游标计量**：输出游标即字节位置（`PROTOCOL.md` §8.4/§12）。命令输出窗口为 `[cursor_after_C_drain, cursor_before_D_drain)`，两侧游标都由 service 在同步屏障排空 PTY 后记录。
3. **`CommandRecord.source` 可追溯到可信来源**：只有下列四类来源允许声明为精确来源：

| 来源 | 判据 | 精确性 |
|---|---|---|
| `O` 事件（宿主带外输出） | 命令处于 active `command-id` 时由受管程序发出 | 精确：文本归属与边界都由事件给出 |
| `pty_window` | 无 `O` 时，`C`/`D` 两侧 drain 圈定的 PTY 字节窗口（可含 `I..C` 精确回显前导及按 clean 并入的迟到 PTY 输出） | 窗口精确、内容为纯前台写者时精确；混合/截断标 `incomplete` |
| `session.run` 的 OS pipe | 一次性 native 执行的 `stdout`/`stderr` 直读 | 精确：字节按 fd 归属，不经 PTY |
| 独立 child session | 后台任务在自属 PTY/pipe 上的字节 | 精确：归属由会话边界决定，不靠事件顺序切分 |

- 来源字面量随协议实现一并确定；现有实现中的 `shell_integration` 对应「事件来源」（`O`/`C`/`D`）。本文件只约定语义与矩阵，不冻结字段名。
- 「精确」不等于「完整」：单条截断（64 KiB 上限）与宿主队列丢弃仍会标 `incomplete`，来源仍精确。畸形 `O` 帧（缺 `data`/非法 base64/非 UTF-8）计入该命令输出事件并置 `incomplete=true`，不退回 `pty_window` 来源。
- 有 `O` 时宿主自己的 console 输出镜像、滞后 prompt 与输入回显属于 host-owned 文本：剥 ANSI/控制字符并忽略空白后做**整体序列精确覆盖**（剩余 PTY 可见文本必须等于 `O` 输出/prompt/精确回显的某个顺序拼接；每个参考最多用一次，不做逐行子串匹配），只有未覆盖的 native 段才标 `incomplete=true`；`pty_truncated`/`pty_invalid` 直接标 `incomplete=true`。不能仅凭 `C..D` 窗口 PTY 非空判定 mixed（ConPTY 输出与带外事件是两条异步通道，镜像/回显/事件到达顺序不保证）。

## 3. 同步协议

- 同步 ID（`sync`/`sync_ack`）**只走带外事件通道**（受管程序 ↔ service 的 shell 事件通道），**绝不写 stdin**：不污染 history、不污染 Tab 补全、不在终端回显。
- 该通道**双向**：`sync{id}` 由 host 发往 service，`sync_ack{id}` 由 service 返回 host；两侧使用**同源 token**（与会话 token 同一来源），不额外引入独立凭据。
- 帧序约定：host 发出 `sync{id}` 后**必须等到同 id 的 `sync_ack`** 才继续发送该屏障后的 `C`/`D` 或写 prompt；期间别的命令不得穿越该屏障。
- `id` 只需在单会话内唯一；service 对未知/过期 `id` 的 `sync_ack` 不得伪造成功。
- 禁止用 stdin 写入、OSC 序列、文本标记或固定 sleep 代替同步；这些都不是同步。

## 4. `C` / `D` 两侧 drain

- **`C` 前**：host 等输入行被接受、回显完成后发 `sync`；service 在 `sync_ack` 前把 PTY 里已到的 prompt/回显排空（不进命令窗口）。ack 后 host 才发 `C`，service 在 `C` 后记录 `C_cursor`。
- **`D` 前**：子进程退出、输出 flush 后 host 发 `sync`；service 在 `sync_ack` 前排空命令输出（确保「命令输出已全部可读」），记录 `D_cursor`；ack 后 host 发 `D` 并写下一个 prompt。
- **跨通道乱序**：Windows ConPTY 的输出渲染是异步的，`sync` 屏障只能排空已可读的 PTY 字节，不能保证刚刚写入 console 的字节已在管道中；带外事件与 PTY 字节是两个独立通道，service 观察顺序可能早于/晚于 host 写入顺序。PTY 字节按流式 UTF-8 跨 chunk 拼接（合法多字节序列被拆分不置 invalid，真正非法字节/残尾才置 invalid 并按替换符处理）。因此：`C..D` 的 host-owned 字节按 `O`/prompt/精确回显做整体序列覆盖排除；`D..A` 在 `A` 结算（新 host 用 `A.command` prompt 与 `A.pty_writers`；`A.pty_writers=residual` 直接标上一条 `incomplete` + `background_output`；旧 host/超长 prompt 无 `A.command` 时清空不归因）；`A..B` 在 `B` 结算：新 host 用 `B.command` 上报的 `A..B` host-owned 文本精确剥离（超 4 KiB 省略时不做文本归因），`B` clean 时残余为 prompt/host 文本的严格前缀或后缀（保留空白，不接受任意中间子串）也视为 host-owned，额外未覆盖字节在有 `O` 时标 `incomplete`，无 `O` 且 `B.pty_writers=clean` 时并入 `pty_window` 输出；`A..B` 捕获为空但截断/非法（如 limit=0、多字节首字符放不下）仍按未覆盖标上一条 `incomplete`（无 `O` 且 clean 时来源 `pty_window`）；`B..I` 过渡窗在 `I` 清空；无 `I` 的 `B..C` 窗口在 `C` 按同规则结算（仅新 host 上报 prompt 且 `C` clean 时允许无 `O` 并入）；`I..C` 输入阶段用完整窗口缓冲跨 chunk 识别已知 prompt 行：出现 prompt 行时其前可见行按同规则归因（有 `O` 标 `incomplete`；无 `O` 且 `B` clean 并入 `pty_window`），prompt 行之后/无 prompt 行忽略；到 `C` 仍无 prompt 行时用完整窗口 + 新命令精确回显剥离后归因；`C` 时从中精确提取与新命令匹配的输入回显作为新命令 `pty_window` 前导回显（含换行受单条上限约束；有 `O` 时仍被覆盖剥离）。覆盖参考只用事件上报/捕获的 host-owned 文本（`A` prompt、`B` 的 `A..B` 文本、`C` 命令、`O` 输出），不解析屏幕或提示符。不使用 sleep/固定窗口或屏幕文本猜测。
- 两侧 drain 都是**有界**的：drain 期内不得无限等待；超时进入 §9 的降级路径，不得当作已排空。
- 记录语义：`D` 到达时若 `C_cursor`/`D_cursor` 缺失（屏障失败或超时），该命令不得声明 `pty_window` 精确，按 §6 标记。
- 屏障只影响**该会话**的事件顺序与游标记录，不阻塞其他会话。

## 5. 退出完整性

- 进程 `Exited` **不是**终态落点：收到退出先进入 `exit_pending`（保留真实 `exit_code`/`signal`），继续泵输出，直到输出通道 EOF/close 或确认无新字节。
- 之后才 `mark_exited`：落终态、广播 `exited`、封存 transcript 尾部。
- **禁止**在收到 `Exited` 时立即 `break` 泵循环：那会丢掉已产生但未读的尾部 `Output`。终态后不再产生新输出（`SESSION_TREE`/`PROTOCOL.md` §17 的终态后只读规则保留），但终态前已产生的输出必须全部可见。
- 一次性执行（`session.run`）同理：以 OS 进程退出 + 管道读尽为准，不靠时间窗。

## 6. 输出来源矩阵

| 场景 | 采用来源 | 精确标记 |
|---|---|---|
| 有 `O` 事件覆盖命令输出 | `O` | 精确，`incomplete` 仅在截断/丢弃/PTY 缓存截断或非法时置位；PTY 中 host 自身镜像/精确回显/prompt 不计为 mixed |
| 无 `O`、纯前台外部命令 | `pty_window` | 窗口精确（可含 `I..C` 精确回显前导与迟到并入的 PTY 输出）；前后台混写则 `incomplete` |
| 混合 host + native（部分 `O`、部分 PTY） | `O` 为主 + `pty_window` 证据 | 整体序列精确覆盖发现未被 `O`/prompt 覆盖的 native 段才标 `incomplete=true`，不双写 |
| 无法完成 drain / 命令超时仍在运行 | 已产生部分 | 标 `incomplete=true`，不冒充精确 |
| 一次性 native 执行 | `session.run` OS pipe | 精确；超限 `truncated` |
| 后台任务 | 独立 child session | 精确，归属由会话边界决定 |

- 同一命令不得同时把 `O` 与 `pty_window` 都并入 `output`（避免双写）；无 `O` 时才用 `pty_window`。
- 交互式 REPL/嵌套 shell 的整段输出按 `pty_window` 记录，见 §7。

## 7. 交互式语义

- **Python REPL / 嵌套 shell 整段一个窗口**：外层 `C`/`D` 之间所有内部命令与回显算同一条记录的输出；不按内部 `print`/`ls` 切分，也不尝试识别内层提示符。
- `session.exec` 在 5s 内未结束返回 `status=running`（`timed_out=true`），并带回已产生输出；模型用 `read`/`transcript` 继续查询，不伪造完成、不杀进程。
- **受管子 shell 是独立 `session`**：由 relay 起新 PTY + 事件端点 + token，`parent` 指向父会话；子 shell 有独立 transcript。交互式 relay 必须把子 shell 的显示字节转发到父终端（否则用户看不见），因此父 PTY 的 raw/屏幕会看到这些字节；隔离的是会话、事件与 transcript 归属，不是屏幕显示。交互式 `python` 若由 relay/受管子会话承载，则其内部仍按整段窗口处理。P3 已实现：无 `O` 时父命令 transcript 用 `C/D` 窗口内 PTY 字节补齐，`source=pty_window`（含 child 显示与提示回显）。

## 8. 后台隔离

- **这是 P0，不是后置优化**：只要主 PTY 还可能被后台写者写入，`C`/`D` 窗口随时会被污染，退出 drain 与 sync 只能在测试态成立。
- **不以命令文本识别作为主判据**：正则/字符串匹配 `&`、`Start-Job`、`Start-Process` 会漏掉别名、函数、脚本、`Invoke-Expression`、native 程序自行 fork/daemon 的情况。命令文本最多作 UI 提示，不能决定隔离结果。
- 主 PTY **只允许前台写者**：后台任务必须在**启动时**落到独立 PTY/pipe + child session（独立事件端点、token、`parent`、`path`）；启动后无法把已继承主 PTY 的字节流重新分流。
- 实测：PowerShell 的 `&` 与 `Start-Job` 输出进入 job，不直接写父 PTY；`Start-Process` 由 host 按实际绑定参数判定，并把会继承父 console 的形式包进 native `termx-relay` child session（带 `-Wait` 用 `--detach` 等终态返回退出码，无 `-Wait` 用 `--background` 创建后立即返回）：
  - Windows：仅 `-NoNewWindow` 为真（含官方别名 `-nnw`、无歧义前缀与 `:$true`）时继承父 console 并改写；未给出或显式 `:$false` 保持原命令（新 console 语义）。公共参数按官方别名/规范名解析（`vb`/`db`/`ea`/`wa`/`infa`/`proga`/`ev`/`wv`/`iv`/`ov`/`ob`/`pv`/`wi`/`cf`），精确名/别名优先于无歧义前缀。`-WindowStyle`/`-Verb`（与 `-NoNewWindow` 冲突）和 `-Credential`/`-RunAs`（CreateNoWindow 被忽略并新建窗口）不接管，交给 PowerShell 原生报错/行为。
  - 输出流：`-RedirectStandardOutput` 与 `-RedirectStandardError` **同时**存在时直系子进程不写父 console，任何平台都保持原命令且不标降级；在会继承父 console 的分支（Windows `-NoNewWindow` 真 / Unix 继承分支）只重定向其中一路时另一路仍会写父 console，必须改写（`-RedirectStandardInput` 不参与判定）。
  - Unix：真实应用通常继承 stdio（即使没有 `-NoNewWindow`）；当前实现对非排除且未被两路输出重定向同时覆盖的形式一律改写（未区分 FilePath 是否为 URI/非应用），`-Verb`/`-WindowStyle`/`-Credential` 不接管。
  - 内置别名 `start`/`saps` 仅在不被自定义 alias/function 遮蔽且解析到内置 cmdlet 时改写；非 LocalRunspace、脚本/路径名、复杂管线/后台/重定向 AST、`&` 调用、赋值/多语句不强行改写整行。命令确为内置 Start-Process 且按平台/已解析参数会继承父 console，或属于 splatting/动态开关无法排除继承（如 `-NoNewWindow:$x`）时，保持原命令并走 §9 显式降级（`incomplete=true` + 一次性双语警告）；未知/歧义/重复参数由 PowerShell 自身报错不执行，静默跳过不标降级；Windows 未带 `-NoNewWindow` 的 `Start-Process` 不误标。
  - 复杂语句递归扫描嵌套脚本块（`& { ... }`、`ForEach-Object { ... }` 等），但排除只声明不执行的函数/类型定义体；不判断条件真假，`if`/`switch`/`try` 的静态死分支也可能保守降级。
  - `-WhatIf` 真表示不执行：简单/复杂/无法静态判定路径都直接放行，host 不标降级、不告警（WhatIf 自身输出可能使 transcript 记录的 `incomplete` 为 true：Windows 实测 true、Linux 实测 false；e2e 不以该字段作 WhatIf 断言，只验证无宿主降级告警、无 child、history 原命令与父输出无 marker）；`-Confirm` 真表示可能确认后执行：若该形式可能继承父 console，保持原命令并在 §9 显式降级（独立一次性 Confirm 警告）；`WhatIf` 真优先于 `Confirm`；`Confirm:$false` 走正常矩阵；Windows 未带 `-NoNewWindow` 时不误标。
  - 已决定需要隔离但 relay/配置/父会话/host 缺失：不静默放行，保持原命令并标 `incomplete=true` + 独立一次性双语警告（relay 未配置）。
  - `-PassThru` 需要真实 Process 对象：会继承父 console 的形式（且未同时重定向两路输出）保持原命令并在 §9 显式降级（Windows 文案 `-NoNewWindow -PassThru`，Unix 文案 `Start-Process -PassThru`）。该分支优先于 `-Wait` 判定：`-PassThru` 真且未带 `-Wait` 时只发 `-PassThru` 警告。
  - 未带 `-Wait`（缺省或 `-Wait:$false`）：改写为后台 child（不降级）。父显示命令与 history 仍为原始行；只在传给 child 的 `-NoProfile` 重放行强制 `-Wait:$true`（已有 `-Wait:$false` 替换该参数，缺省在命令名后插入），内层 host 等到目标进程结束后才退出，稍后输出完整留在独立 native child 会话；relay 以 `--background` 创建 child 并输出创建警告后立即返回 0。父命令很快 done、不标 `incomplete`、不接收 child 输出、不发无 `-Wait` 降级警告；创建同步失败（父不存在/资源上限/PTY 创建）时 relay 非 0，错误写父 stderr 可见。
- 判据来自 OS/shell 事实：shell 的 job 生命周期事件、前台进程组（Unix）或 Job Object（Windows）、进程树/句柄事实；命令结束后前台组/Job 仍非空，即存在后台残留写者，必须隔离、终止或显式降级。
- 父 PTY 不接收**后台任务**的字节；后台 relay 两种模式都不接管 stdin、不建输入连接、不转发 `Output`：`--detach` 等 child 终态返回其退出码；`--background` 在 `session.create` 成功并输出创建警告后立即返回 0（不建事件连接、不 claim、不读 stdin、不 supervise），child 由 service 独立持有。模型经 `session.tree` 查看，用 `read`/`status`/`resources`/`terminate` 管理；`--background` 返回后的异步警告事件不转发到父会话（create 同步警告仍写父 stderr）。受管 child 拥有自己的 transcript。交互式子 shell 是例外：relay 会把显示字节转发到父 PTY，但 child 会话/事件/transcript 仍独立。
- 无法在启动时隔离的路径（例如前台命令 fork 出继承 PTY 的 daemon）：**必须显式降级或拒绝**，标记为不精确/可能混写，**不做事后过滤**——共享 PTY 下无法按写者拆分字节。
- 写者检测用 OS 事实而非文本：host 在 `A`/`B`/`C`/`D` 帧前探测当前 console 上除自身外的进程（Windows 为 console 进程列表；Linux 先按 `/proc/<pid>/stat` 控制终端 `tty_nr` 匹配，再对同 uid 进程扫描 `/proc/<pid>/fd/*` 链接目标兜底——设备路径由 `tty_nr` 推导（devpts major 136..143 → `/dev/pts/N`；major 4 minor 0..63 → `/dev/ttyN`、minor≥64 → `/dev/ttyS{n}`；5:1 → `/dev/console`），`/proc/self/fd/0|1|2` 链接目标仅在与推导路径一致时采用；`/dev/tty` 别名与 `/dev/ptmx` master 不匹配；同 `tty_nr` 或持有同一 tty 设备路径 fd 且非僵尸/死进程即 `residual`，仅 host 自身为 `clean`；不同 uid 进程的 fd 不扫描；`unknown` 条件：非 Linux Unix、无控制终端、tty_nr 无法可靠映射设备路径、进程 stat 不可读（权限/hidepid/格式异常且仍存在）、启动不早于 host 的进程 status/fd 不可读、读取/枚举失败或未找到 host 自身；启动早于 host 的进程 status/fd 不可读时跳过；两次探测之间启动并退出的极短写者仍可能漏检），结果经 `pty_writers` 上报；`A..B` 窗口活跃写者由 `B` 的探测判定；`D..A` 在 `A` 到达时结算（新 host 用 `A.command` prompt 与 `A.pty_writers`；旧 host/无 prompt 清空不归因），`A..B` 在 `B` 用 `B.command` 的 `A..B` host-owned 文本精确剥离后结算（超 4 KiB 省略时不做文本归因）；未覆盖剩余在有 `O` 时标 `incomplete`，无 `O` 且对应 `pty_writers=clean` 时并入 `pty_window` 输出；`B..I` 过渡窗在 `I` 清空、`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接后不整体归因上一条（新 host 下出现已知 prompt 行时其前可见行按同规则归因，`C` 时精确输入回显作为新命令 `pty_window` 前导保留）；无 `I` 的 `B..C` 字节在 `C` 按同规则结算（仅新 host 上报 prompt 且 `C` clean 时允许无 `O` 并入；覆盖参考仅事件携带/捕获的 host-owned 文本、精确回显与输出镜像；不做逐行子串匹配）；`residual` 是已发生的后台写者证据（标 `incomplete=true` + `background_output` 警告）；`unknown`/字段缺失是探测降级，不标 `incomplete`，置 `writer_unverified` 并发 `pty_writers_unknown` 警告（旧 host 的 `A` 缺失不告警）。
- 不为隔离引入「每进程一个 PTY」；只按会话边界隔离。

## 9. 失败与降级

| 失败 | 行为 |
|---|---|
| `sync_ack` 超时 | 该命令标 `incomplete=true`，不声明 `pty_window` 精确；不用 stdin/命令注入补救 |
| relay/helper 不可用 | 无屏障则显式标记「degraded/无 barrier」，不声称精确；可退回 `O` 或 `pty_window` 并据实标记 |
| ConPTY / Unix drain 失败或语义差异 | 显式标记失败范围；Windows 与 Unix 的 drain 语义差异不得互相假设 |
| 前台命令 fork daemon 且继承 PTY | 显式标记可能混写或拒绝执行，不静默当成功 |
| `A`/`B`/`C`/`D` 的 `pty_writers` 为 `residual` | 对应命令（`C`/`D`）或上一条已结束记录（`A` 直接、`B`）标 `incomplete=true` 并发 `background_output` 警告；不伪造退出码 |
| `A`/`B`/`C`/`D` 的 `pty_writers` 为 `unknown` 或字段缺失 | 不标 `incomplete`（探测降级不等于已发生文本缺失）；置 `writer_unverified` 并发 `pty_writers_unknown` 警告（输出精确性未验证）；不伪造退出码；`A` 仅显式 `unknown`/非法降级告警，旧 host 缺失 `None` 不告警 |
| `pty_writers` 字段值非法（本地帧 / helper） | 显式降级为 `unknown` 并继续投递事件（不丢帧、不默认 clean），按上一行处理 |
| `Start-Process -NoNewWindow -PassThru`（两路输出未同时重定向） | 保持原命令（history 原文本）；当前命令标 `incomplete=true` 并发一次性双语警告（“无法隔离 / is not isolated”；Unix 不带 `-NoNewWindow`）；不建 child 会话；优先于 `-Wait` 判定（与无 `-Wait` 并存只发 PassThru 警告） |
| `Start-Process` 冲突或不支持的参数（`-NoNewWindow` + `-WindowStyle`/`-Verb`，或 `-Credential`/`-RunAs`） | 不接管、不改写、不标降级；由 PowerShell 原生报错或按新窗口语义执行 |
| `Start-Process` 有效但无法静态隔离（多语句/管线/赋值/`&`/嵌套脚本块、splatting、动态开关值如 `-NoNewWindow:$x`；仅当解析到内置 Start-Process 且会继承父 console 或无法排除继承；函数/类型定义体除外） | 不强行改写整行、不建 child 会话；保持原命令（history 原文本），当前命令标 `incomplete=true` 并发一次性双语警告（“无法静态隔离 / cannot be isolated statically”）；Windows 未带 `-NoNewWindow` 等不继承形式不误标 |
| `Start-Process -Confirm` 真且可能继承父 console | 不拒绝对话、不强行改写；保持原命令并标 `incomplete=true` + 独立一次性双语警告（Confirm 无法静态隔离；确认后可能污染父会话）；`WhatIf` 真优先，直接放行不标降级 |
| `Start-Process -WhatIf` 真 | 不执行：简单/复杂/无法静态判定路径都不改写、host 不标降级、不告警；transcript 记录的 `incomplete` 受 WhatIf 自身输出影响（Windows 实测 true、Linux false），不作断言依据 |
| `Start-Process` 未知/歧义/重复参数 | PowerShell 自身报错、不执行；静默跳过改写，不标降级 |
| 已决定隔离的 `Start-Process` 缺少 relay/配置/父会话 | 保持原命令并标 `incomplete=true` + 独立一次性双语警告（relay 未配置，Start-Process 无法隔离）；不静默放行 |
| `Start-Process` 会继承父 console 的形式未带 `-Wait`（缺省或 `-Wait:$false`） | 不降级：父行与 history 保持原文本，仅 child 重放行强制 `-Wait:$true`（替换 `-Wait:$false` 或在命令名后插入）并以 relay `--background` 创建独立 native child 会话后立即返回 0；父命令不标 `incomplete`、无警告、不接收 child 输出；child 稍后输出保留在 child 会话，可 `tree/read/status/resources/terminate`；创建同步失败时 relay 非 0，错误写父 stderr；两路输出均重定向时不接管也不标降级 |
| 输出截断 / 队列丢弃 | 标 `incomplete=true`；来源仍精确，文本可能不全 |

- `incomplete` 只表示**文本可能缺失**，不改变命令状态与退出码。
- `Start-Process` 的四类一次性警告（`-PassThru`、无法静态隔离、`-Confirm`、relay 未配置）各自每宿主进程只发一次；同一条命令只走优先级最高的一条路径：`WhatIf` 真直接放过，`Confirm` 真先于其他降级，不继承/两路输出重定向原样，`-PassThru` 真优先于 `Wait` 分支，`Wait` 真走 `--detach`，无 `Wait` 走强制 `Wait` + `--background`，复杂语句/动态开关/splatting 走静态降级，缺 relay 仅发生在已决定改写时。
- 通道级降级（如无 helper barrier）另用显式标记表达（字段名随协议实现确定），不与 `incomplete` 混为一谈。
- 任何降级都必须进入模型可见的工具输出与 UI，不得只弹 UI。

## 10. 验收清单

- [ ] 后台不污染主 PTY：`sleep &` / `Start-Job` 的输出只进 job/child；`Start-Process -NoNewWindow` 的输出只进 child session；无法隔离时显式标记。
- [ ] 后台写者不依赖文本/下一命令：`D..A` 在 `A` 结算、`A..B` 在 `B` 按 `B.command` 的 host-owned 文本精确剥离后结算；有 `O` 的未覆盖残留标 `incomplete=true` + `background_output` 告警，无 `O` 且 `pty_writers=clean` 的迟到字节并入 `pty_window`；`I..A` 输入阶段字节在 `A` 清空输入窗口、不归因上一条；旧 host/超长 `B.command` 省略时 `A..B` 不做文本归因，活跃写者由 `B` 的 OS 探测判定；`Start-Job` 不误标；`residual` 标 `incomplete=true` + `background_output` 警告；`unknown`/字段缺失不标 `incomplete`、发 `pty_writers_unknown` 警告而非当成 `clean`（旧 host 的 `A` 缺失不告警）。
- [ ] 子 shell 独立：child 有独立 session/transcript；交互式 relay 允许把显示转发到父终端，但后台任务不转发。
- [ ] `python -c "print('hello')"`：终端与 transcript `output` 均为 `hello`，无 prompt/回显混入。
- [ ] Python REPL：5s 后 `exec` 返回 running，`read` 可查；`exit` 后整段 REPL 归一条命令，内部 `print` 不单独成条。
- [ ] history 不变：多次 `exec` 后宿主 history 条数不变；Tab 补全不受影响。
- [ ] 无同步回显：`sync`/`sync_ack` 不产生可见字节。
- [ ] 退出尾部不丢：大量输出后立即退出的进程，尾部输出完整出现在 transcript。
- [ ] 来源标记：纯 `O` 命令 `incomplete=false`；纯前台外部命令 `source=pty_window` 且窗口正确；混合命令 `incomplete=true`。
- [ ] SSH / ConPTY 路径有 barrier；做不到时显式 degraded，不静默当精确。

## 11. 分阶段

| 阶段 | 内容 |
|---|---|
| P0 后台隔离（部分实现） | 识别 `&`/Start-Job/Start-Process/daemon，起独立 child session；无法隔离显式标记；模型可 tree/read/status/terminate。已实现 `Start-Process -NoNewWindow` 及内置 `start`/`saps` 别名改写；`-NoNewWindow -PassThru` 保留原命令但标 `incomplete` 并警告；host 在 `A`/`B`/`C`/`D` 上报 `pty_writers`（OS console 进程探测：Windows console 进程列表、Linux `/proc` 控制终端 `tty_nr` + 同 uid 进程 fd 链接目标兜底（覆盖 `setsid`/失去控制终端但保留 tty fd 的写者；`/dev/ptmx` master 不匹配），无法确定/不可读/其它 Unix/失败/缺失为 `unknown`），`D..A` 在 `A` 结算（新 host 用 `A.command` 与 `A.pty_writers`，`residual` 直接标上一条 `incomplete`；旧 host/无 prompt 清空不归因）、`A..B` 在 `B` 用 `B.command` 的 host-owned 文本精确剥离后结算（`B` clean 时接受 prompt/host 文本严格前缀或后缀；空捕获截断/非法仍标 incomplete；超 4 KiB 省略时不做文本归因）、`B..I` 过渡窗在 `I` 清空，`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接后不整体归因上一条（新 host 下出现已知 prompt 行时其前可见行按同规则归因；`C` 时精确输入回显作为新命令 `pty_window` 前导保留），无 `I` 的 `B..C` 窗口在 `C` 按整体序列精确覆盖结算；`DECCKM_ON` 在 `A..B` prompt 窗口内写出并在 `B` 前经同步排空，`DECCKM_OFF` 在 `I..C` 写出并被清空；`residual` 标 `incomplete=true` 并发 `background_output` 警告，`unknown`/缺失发 `pty_writers_unknown` 警告但不标 `incomplete`；`Start-Process` 隔离矩阵已按实际绑定参数收口：Windows 仅 `-NoNewWindow` 真（官方别名/无歧义前缀/`:$true`）且无 `-WindowStyle`/`-Verb`/`-Credential`/`-RunAs` 时改写，两路输出均重定向不接管也不标降级，单边重定向仍改写；Unix 非排除形式同样接管（排除见 §12）；未带 `-Wait` 改写为后台 child：父行/history 保持原文本，仅 child 重放行强制 `-Wait:$true` 并以 relay `--background` 创建独立 native child 后立即返回，父不标 `incomplete`、不发无 `-Wait` 降级警告；`-NoNewWindow -PassThru` 保留原命令并标 `incomplete` + 双语警告（优先于 `-Wait` 判定）；有效但无法静态隔离（多语句/`&`/嵌套脚本块/splatting/动态开关值）仅在确为内置 Start-Process 且可能继承父 console 时保持原命令并标 `incomplete` + 双语警告，函数/类型定义体、未知/歧义/重复参数与不继承形式不误标；`-WhatIf` 真不标降级；`-Confirm` 真仅可能继承时显式降级；缺 relay/配置/父会话不静默放行；公共参数官方别名（含 `ea`/`wa`/`wi`/`cf`）完整解析；Windows 与 Linux/WSL e2e `scripts/e2e/start-process-e2e.mjs` 用 gate 夹具覆盖无 `-Wait`/`-Wait:$false` 后台 child 与 PassThru 降级（残余见 §12） |
| P1 输出完整性 | `Exited` → `exit_pending` → drain/EOF/close → `mark_exited`；不再提前 break 丢尾部输出 |
| P2 同步协议（已实现） | 事件通道双向 `sync`/`sync_ack`，token 同源；host 在 C/D 前同步，service 侧 barrier + 等待 Output 已应用；超时由 D 的 `dropped` 显式降级。当前 `pty_window` 以同步后的 C/D 窗口文本记录，C/D 字节 cursor 尚未单独暴露到 `CommandRecord` |
| P3 `pty_window`（已实现） | 无 `O` 时按 `[C_cursor, D_cursor)` 收 PTY 输出并标 `source=pty_window`（`C` 时保留精确匹配的输入回显前导）；有 `O` 时忽略避免双写；混合/截断标 `incomplete` |
| P4 Web 会话树（已实现） | 左栏按 `parent` 组嵌套树并支持折叠/展开；点击切换 session；后台 child 作为子节点；Info 的 Transcript 显示命令输出，不恢复 Raw；native/child 无 transcript 时明确提示 |

## 12. 风险

- **ConPTY / Unix drain 语义不同**：Windows ConPTY 的关闭与刷新时机、Unix `read` 返回 EOF 的时机不一致；屏障与终态判定需按平台分别取证，不能互相假设。Windows ConPTY 输出渲染异步，`sync` 只能排空已可读字节；事件与 PTY 双通道可能出现 prompt/回显/镜像先于或晚于事件到达，归属依赖 host 上报/捕获文本（`A` prompt、`B` 的 `A..B` host-owned 文本、`C` 命令、`O` 输出）做整体序列精确覆盖，不依赖到达顺序。
- **整体序列精确覆盖的边界**：覆盖比较只使用 host 通过事件上报/捕获的文本（`A` prompt、`B` 的 `A..B` host-owned 文本、`C` 命令、`O` 输出），剥 ANSI/控制字符、忽略空白后的整体序列精确拼接/相等，不解析屏幕或提示符；native 输出若与 host 输出/prompt/命令文本完全重合可能不被标 `incomplete`（例如 native 仅输出 host 已打印的文本；`B` clean 的部分覆盖还会接受 prompt/host 文本的严格前缀或后缀，同前缀/后缀 native 输出可能被吞）。旧 host/超长 prompt 无 `A.command` 时 `D..A` 迟到字节清空不归因（短命写者或滞后 native 可能漏检），`A..B` 捕获只保证非截断且合法 UTF-8、异步下可能仅为 prompt 前缀，prompt 变化仅在本次 `A..B` 捕获完整合法文本时更新，新 prompt 字节滞后到 `B..C` 时仍用旧 prompt、可能被误判为后台证据；旧 host/超长 `B.command` 省略时 `A..B` 不做文本归因，`B..I` 过渡窗不归因。ConPTY 渲染线程异步时 native 输出仍可能晚到 `I..C`（越过 `B`）：新 host 下完整窗口缓冲出现已知 prompt 行的独立可见行时，其前面的可见行才归因上一条；到 `C` 仍无 prompt 行时用完整窗口 + 新命令回显剥离；仍无法覆盖的尾部 native 文本可能缺失（输入回显/编辑不参与归因）；`A`/`B` 的 `clean` 探测只说明探测时刻无其它 console 写者，短命写者或迟到字节可能在 `clean` 下并入无 `O` 命令的 `pty_window`。prompt 函数绕过 `ConsoleHostUserInterface.WriteToConsole`（如 `[Console]::Write`/`RawUI`）的写入不被延后缓存，仍可能落入 `D..A`；prompt 函数内交互输入（`Read-Host`/`$Host.UI.Prompt`）提示延后到返回后才显示；A 后额外 `S`/`K` 增加一次同步延迟，失败沿用现有降级。
- **前台命令 fork daemon 并继承 PTY**：窗口会被后台写入污染；无法事后拆分。当前用 `A`/`B`/`C`/`D` 的 OS 写者探测、`D..A` 在 `A` 结算、`A..B` 在 `B` 用 `B.command` 的 host-owned 文本精确剥离后结算、无 `I` 的 `B..C` 窗口在 `C` 结算，未覆盖字节证据：有 `O` 标上一条命令 `incomplete` 并发 `background_output` 警告，无 `O` 且 `pty_writers=clean` 时并入 `pty_window`；`B..I` 不参与上一条命令归因；`I..C` 用完整窗口缓冲流式 UTF-8 拼接后不整体归因上一条（新 host 下出现已知 prompt 行时其前可见行按同规则归因，`C` 时精确输入回显保留给新命令）。残余限制：若写者在两次 OS 探测之间启动并在下一次探测前退出（例如 `A..B`、`B..I` 或输入阶段短命 daemon），OS 快照无法看到；无 `O` 且探测为 `clean` 时这类迟到字节可能与命令自身迟到输出一样并入 `pty_window`；Linux `setsid`/失去控制终端但保留 tty fd 的 daemon 已由同 uid fd 级兜底覆盖，但不同 uid 进程的 fd 不扫描、fd 按设备路径字符串匹配（多 devpts 实例同名路径可能误报、`/dev/tty` 等别名 fd 可能漏检）、启动早于 host 的进程事后主动打开 host tty 路径可能漏检，且 tty_nr 无法映射设备路径或启动不早于 host 的进程 stat/status/fd 不可读时返回 `unknown`（启动早于 host 的进程不可读跳过）；其它 Unix 或探测失败为 `unknown`，按显式降级（`pty_writers_unknown` 警告，不标 `incomplete`）处理；Linux 真机 e2e 入口 `scripts/run-termx-e2e-linux.sh`（默认 TERM、无辅助应答器；`writer-probe` 套件覆盖 clean、setsid daemon residual + `background_output`、daemon 退出后新命令 clean）；`A`/`B`/`C`/`D` 的 OS 探测仍是判据；`DECCKM_ON` 在 `A..B` prompt 窗口内写出并在 `B` 前经同步排空，`DECCKM_OFF` 在 `I..C` 输入阶段写出并在 `C` 清空。
- **同步阻塞影响交互延迟**：`sync` 往返是有延迟的；drain 必须有限界，超时只能显式降级，不能阻塞整个会话。
- **无 `-Wait` 后台 child 的残余限制**：父只确认 child 会话创建成功，不同步感知目标进程启动失败（错误留在 child 输出/日志）；child 为 native 会话，无 `exec`/`transcript`，只有 raw `read`，child 终态码是内层 host 返回码而非目标进程退出码；内层等待范围：Unix `Start-Process -Wait` 仅等待直接进程，任意更长寿的后代都会逃逸（不限 `setsid`/失去控制终端）；Windows 仅 `AssignProcessToJobObject` 成功时等待 Job 树，失败回退只等直接进程（事实见 `Process.cs:2103-2105,2154-2168`）；逃逸后代在内层 host 退出后 child 即终态，迟到输出不保证保留；relay 返回后的异步 warning/事件不转发到父会话（`depth_warning` 等 create 同步警告仍写父 stderr）；无自动 TTL/父清理，默认 `idle_timeout=0`，child 需自然退出或显式 `terminate`/父 `terminate --subtree`/manager 停机，relay 或父 shell 退出不会自动杀 child。
- **Unix `Start-Process` 矩阵**：Unix 分支对非排除形式一律接管（排除同时两路输出重定向、`-Verb`/`-WindowStyle`/`-Credential`、`-WhatIf` 真；`-Confirm` 真、`-PassThru` 走显式降级；无 `-Wait` 改写内层 `-Wait:$true` 并用 `--background`），未区分 FilePath 是 URI/非应用还是可执行文件，可能对少数新窗口语义路径多做改写；Unix `-Wait` 只等直接进程，更长后代逃逸为残余（见「无 `-Wait` 后台 child 的残余限制」）。e2e：Windows 与 Linux/WSL（`scripts/run-termx-e2e-linux.sh --suite start-process|all`）各自运行 `scripts/e2e/start-process-e2e.mjs`，Unix 覆盖直接 `/bin/sh` 改写、`-Wait` / 无 `-Wait` / `-Wait:$false`（gate 夹具验证后台 child 与父先返回）、两路与单边重定向、`-WhatIf`、`-Verb`/`-WindowStyle` 交给 PowerShell 原生报错、`-PassThru`（带/不带 `-Wait`）显式降级、多语句/动态开关静态降级、自定义 alias/broken alias/函数遮蔽、`-NoNewWindow:$false` 仍走 Unix 继承分支、缺 relay 显式降级；非当前平台用例明确 skip。
- **复杂语句内 Start-Process 的静态识别范围**：递归扫描嵌套脚本块（含 `& { ... }`/`ForEach-Object { ... }`），但排除函数/类型定义体；不判断条件真假，控制流静态死分支也可能保守降级；同一输入行内定义并调用包装函数（`function f { Start-Process ... }; f`）不会进入扫描，`Invoke-Expression` 字符串不可识别，模块限定名 `Microsoft.PowerShell.Management\Start-Process` 当前未识别；这些情况仍由写者探测/迟到字节规则兜底，不引入文本猜测，列为残余限制。
- **改写重放语义**：改写把原行送进全新 `-NoProfile` host 执行，当前会话的变量、函数、alias、当前位置与偏好变量（如 `$WhatIfPreference`/`$ConfirmPreference`）不会带过去；依赖会话状态的合法 Start-Process 行改写后语义可能变化，属当前合约的残余限制。
- **进程级 PTY 破坏 job control**：为「精确」给每个进程单独 PTY 会破坏 `isatty`、`/dev/tty`、前后台切换；不做，只按会话边界隔离。
