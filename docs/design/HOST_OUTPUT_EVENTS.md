# 宿主输出事件（O）与模型输出

> **当前实现**：命令级输出精准化契约见 [OUTPUT_PRECISION](OUTPUT_PRECISION.md)。
> `pty_window` 来源标记与双向同步屏障（`S`/`K`，即 `sync`/`sync_ack`）已实现。

## 目标

普通命令的输入/输出必须与 xterm 显示解耦：transcript 不再等待 ConPTY 渲染/PTY 尾段；命令边界/完成判定不使用 OSC、token、sleep 或字符匹配；文本覆盖仅用于排除 host-owned 镜像/回显/prompt 字节。

## 事件顺序

```text
C  -> command-id 建立，绑定 transcript 代次
O  -> 宿主 stdout/stderr 文本（base64 UTF-8），重复多次
D  -> 命令结束，使用 C 的 command-id
```

- `O` 由 `ConsoleHostUserInterface` 的输出路径发出；只在该命令 active id 存在时发送。`O` 缺少 `data`、base64 非法或非 UTF-8 等畸形帧同样计入该命令输出事件并置 `incomplete=true`（不退回 `pty_window` 来源）。
- `A`（PromptStart）携带本次 prompt 文本（`command` 字段；按序列化后的整帧 UTF-8 长度判定，超过 4 KiB 上限时省略，空 prompt 用显式 `command:""` 区分）与 `pty_writers`（写 prompt 前的 OS 探测）。`B`（PromptEnd）的 `command` 字段携带 `A..B` 窗口内 host-owned 写入文本（换行、延后的 prompt 函数写入、feedback、prompt；按整帧 UTF-8 长度判定，超过 4 KiB 省略，空文本用 `command:""` 区分）。旧 host 不上报 `A.command` 时 service 从 `A..B` 窗口捕获 prompt 文本；无 `B.command` 时 `A..B` 不做文本归因。host 在 `A` 之后先经 `sync` 确认 `A` 已应用，再按旧显示顺序（换行 → 延后的 prompt 函数写入 → feedback → prompt）写出；prompt 函数经 host UI 的写入延后并在重放时保留前景/背景色与 `transcribeResult`，避免 host-owned 写入落入 `D..A`。`A.command`/`B.command` 只用于让 service 精确排除 host-owned 字节与归因迟到 PTY 输出；事件仍是唯一语义来源：命令边界、退出码与输出仍只由 `C/O/D`/`pty_writers` 判定。
- 命令外的 prompt、输入回显发生在 `C` 前或 `D` 后，没有 active id，因此不会成为 `O`。
- 命令执行期间的交互输入（如 `Read-Host` 的提示）仍在 active id 内，**会作为 `O` 被记录**：它属于该命令的可见输出，不是独立的 prompt。host 是唯一知道“这是 host 交互 Prompt 写入”的一方：交互 Prompt 作用域内发出的 `O` 帧带 `interactive=true`（精确标记，不是等待输入启发式或文本/prompt 猜测）；提示文本仍保留，不删除、不做文本过滤。普通输入回显走 PTY；`Read-Host -AsSecureString`/`-MaskInput` 与 credential 的掩码 `*` 回显由 host 写入，作为 `interactive=true` 的 `O` 记录（不含明文）；`Read-Host` 返回值的正常输出按普通 `O` 记录；普通命令输出不带该标记。
- `C/O/D` 共用同一条 JSON Lines FIFO；service 按 command-id/代次追加，D 结束命令。
- `O` 不产生 xterm output 事件；xterm 继续消费 PTY 流。
- `D` 可携带 `dropped=true`：宿主事件队列满/关闭导致至少一个 `O` 帧被丢弃，或 helper 侧屏障/等待已转发输出超时（含转发任务已结束）而显式降级。
  service 只在 `D` 与当前 `C`（command-id + 代次）匹配时把它落到该命令上，
  标记 `incomplete=true`；不伪造退出码。
- `A`/`B`/`C`/`D` 携带 `pty_writers`（`clean`/`residual`/`unknown`）：host 在帧前探测当前 console 上除自身外的进程（Windows 为 console 进程列表；Linux 先按 `/proc/<pid>/stat` 控制终端 `tty_nr` 匹配，再对同 uid 进程扫描 `/proc/<pid>/fd/*` 链接目标兜底，覆盖 `setsid`/失去控制终端但保留 tty fd 的写者；`/dev/ptmx` master 不匹配），缺失按 `unknown`。`residual` 表示已探测到污染主 PTY 的后台写者，对应命令（或上一条已结束记录）标 `incomplete=true` 并发 `background_output` 警告；`unknown`（及 `B`/`C`/`D` 缺失，旧 host 的 `A` 缺失不告警）是探测降级，不标 `incomplete`，置 `writer_unverified` 并发 `pty_writers_unknown` 警告（输出精确性未验证）。`D..A` 的 PTY 字节在 `A` 立即结算（新 host 用 `A.command` prompt 与 `A.pty_writers`：有 `O` 未覆盖标 `incomplete`，无 `O` 且 `A.pty_writers=clean` 并入 `pty_window`；旧 host/无 prompt 清空不归因），`A..B` 窗口由 `B` 的探测判定并可按 `B.command` 的 host-owned 文本精确归因，`B..I` 过渡窗与 `I..A` 输入阶段字节在 `I`/`A` 清空输入窗口、不归因上一条命令。字节证据按事件上报/捕获的 host-owned 文本做整体序列精确覆盖排除，不解析屏幕或提示符。
- DSR（`ESC[6n`）代答：SSH 受管会话恒由 service 回 `ESC[1;1R`；本地受管会话在无自行应答的附着终端时由 service 代答（无 attach 的启动/exec 不阻塞）；只有同一连接同时 `session.attach` 订阅 + 持有输入 lease（或 Web owner=`web` 且 `/api/read|send` 活动 <5s）才抑制本地代答，仅观察者或其它连接持有 lease 不抑制。同一 Output chunk/跨 chunk tail 出现多个查询时按次数回写等量 `ESC[1;1R`；判定在 `Shared` 锁内完成，写入句柄在锁外执行。

## transcript 来源

- 本地 `termx-pwsh` 的命令记录由宿主 `O` 事件提供；PTY 输出只用于 xterm 显示，不直接追加 transcript。
- 命令**只由宿主 `D` 结束**：不做静默提前结束或完成推断，避免 `Start-Sleep 3` 这类长时间无输出的命令提前变成 `done` 并返回空输出。
- native/直接 console 命令没有 `O` 时，`ManagedTranscript` 把 `C..D` 的 PTY 输出收进有界兜底缓冲；`D` 时若没有任何 `O`，并入 transcript（`source=pty_window`）。`I..C` 输入阶段字节不整体作为上一条命令证据（新 host 下完整窗口缓冲出现已知 prompt 行时其前可见行按同规则归因；prompt 行之后/无 prompt 行到 C 的输入回显与编辑忽略）；`C` 时从中精确提取与新命令匹配的回显，作为新命令 `pty_window` 的前导回显保留（ConPTY 回显/事件乱序时不丢；有 `O` 时仍按精确覆盖剥离）。出现 `O` 时兜底不并入输出（避免双写），但缓冲保留作覆盖比对证据。
- 混合 host + native 的命令（例如先 `Write-Output` 再调 native 程序）在有 `O` 时进入覆盖比对：剥 ANSI/控制字符并按可见序列忽略空白后，去掉精确 prompt 行与输入行回显（仅接受 prompt 后缀 + 完整命令的精确匹配，或整行精确等于命令；prompt 未知时不接受任意前缀），剩余 PTY 可见序列必须能被 `O`/prompt 的精确顺序拼接完整覆盖；存在未覆盖序列（native 段）即标记 `incomplete=true`。`pty_truncated`/`pty_invalid` 时直接标记 `incomplete=true`。宿主自己的 console 输出镜像、滞后 prompt 与输入回显不构成 mixed 证据；`incomplete` 只是“文本可能不完整”的显式标记，不改变命令状态/退出码。
- `D` 后迟到的 PTY 文本由 `ManagedTranscript` 按窗口归因（不设固定宽限窗）：`D..A` 缺口内字节在 `A` 到达时立即结算：新 host 用 `A.command` 上报 prompt 与 `A.pty_writers`；`A.pty_writers=residual` 直接标上一条 `incomplete` + `background_output`（无论 `D..A` 是否有字节）；精确剥离后剩余未覆盖内容在上一条记录有 `O` 时标 `incomplete` + `background_output`，上一条无 `O` 且 `A.pty_writers=clean` 时视为该命令自身迟到的 `pty_window` 输出并入输出（不标 `incomplete`），其余（旧 host/无 prompt/非 clean/未知）清空或标 `incomplete`。`A..B` 字节在 `B` 到达时归因：新 host 用 `B.command` 上报的 host-owned 文本精确剥离，剩余按同样规则处理（有 `O` 标 `incomplete`；无 `O` 且 `B` clean 并入 `pty_window`）；`B` clean 时 `A..B` 残余保留空白后若为 prompt/`B.command` host-owned 文本的严格前缀或后缀（不接受任意中间子串）也视为 host-owned，额外未覆盖内容仍归因；`A..B` 捕获为空但截断/非法（如 limit=0、多字节首字符放不下）仍按未覆盖标上一条 `incomplete`（无 `O` 且 clean 时来源 `pty_window`）；活跃写者由 `B.pty_writers` 判定；旧 host/超长 `B.command` 省略时不做 `A..B` 文本归因（仅旧 host prompt 捕获与 `B` 探测）。`B..I` 为 prompt/输入过渡窗，字节在 `I` 到达时清空、不归因；无 `I` 的 `B..C` 窗口在 `C` 按同规则结算（仅新 host 上报 prompt 且 `C` clean 时允许无 `O` 并入）；`I..C` 输入阶段字节用完整窗口缓冲按流式 UTF-8 拼接（prompt 行/native 行可跨 chunk 拆分），不整体归因上一条命令：新 host 下若缓冲出现已知 prompt 行的独立可见行，其前面的可见行按同规则结算（有 `O` 标 `incomplete`；无 `O` 且 `B` clean 并入 `pty_window`），prompt 行之后（输入回显/编辑）忽略；到 `C` 仍无 prompt 行时用完整窗口 + 新命令精确回显剥离（prompt+命令回显行即使位于 native 行之后也精确剥离）后归因；`C` 时精确匹配的输入回显作为新命令 `pty_window` 前导回显保留（受 64 KiB 单条上限与换行边界约束）。覆盖只使用事件上报/捕获的 host-owned 文本（`A` prompt、`B` 的 `A..B` 文本、`C` 命令、`O` 输出）做**整体序列精确覆盖**（每个参考最多用一次，不做逐行子串匹配）。PTY 字节跨 chunk UTF-8 流式拼接，合法多字节序列被拆分不置 invalid；真正非法字节/残尾才置 invalid 并按替换符处理。
- 事件通道结束（宿主退出/管道断开）时不再有新的 `O`/`D`；已开始的命令保持 `running`，不伪造完成。
- TUI/全屏程序仍由 PTY 显示；屏幕重绘不是文本，不进入 transcript，也不伪装成文本输出。

## 模型输出

`exec` 默认提交后最多同步等待 `exec.timeout`（默认 5s，可用 `--timeout ms` 覆盖；`--async` 立即返回）。`-w` 已移除。

完成判定：按 `command_id` 读取本命令记录，`status != "running"` 即返回；命令只由宿主 `D` 结算，没有真实 `D` 时保持 `running` 直到超时。若命令已 `done` 且新 host 的下一次 prompt 渲染字节尚未到达（迟到 PTY 输出仍可能归因并入），`exec` 等待该归因窗口结算后再取结果（失效保护上限 150 ms，不改变命令状态/退出码；无下一次 prompt（如 exit/NoPrompt）、旧 host、超长 prompt 未上报 `A` 或超时直接返回当前 done 结果；等待期间新命令 `C`/`X` 立即解除等待，会话 terminate/记录不可读时按既有无结果/超时语义收敛，不阻塞泵锁）。

- 正常成功且有输出：只返回输出正文，不带 command/id/cursor；
- 正常成功但输出为空：本地化「命令已完成，没有输出。」；
- `incomplete=true`：正常成功也加首行 `[termx exec] state=done incomplete=true`；与失败同时存在时追加在同一首行（`exit_code=N incomplete=true`），空行后输出；`read` 对应 `incomplete=true` 首行字段与 `[incomplete]` 结果块标记；
- 错误/中断/非零退出：首行 `[termx exec] state=error|interrupted exit_code=N`，空行后输出；
- 超时仍在运行：本地化「运行超过 N 秒，未中断，用 status/read 继续查」；不伪造完成，也不杀进程；
- 无匹配结果 / 等待期间断开：本地化提示。

`exec` 不再返回 JSON 特殊结果，也没有 `output_type` 信封。

`read` 默认只读当前/最后一条命令：

- busy 时先最多等待 `exec.timeout`，完成则直接返回结果；
- 仍 busy 且未显式 `--source`：只返回 `[termx read] ... state=busy` 状态首行，不给 buffer 快照；
- `--source buffer`：显式读取当前命令实时快照；空闲时回退到最后一条已完成命令；
- `--source history`：读最后一条已完成命令；busy 时返回 `source=history state=busy note=completed-only` 首行 + 最后一条已完成命令的输出（没有则本地化「暂时没有输出。」），绝不把运行中命令当结果；
- 正常 idle 结果只返回输出正文，空输出返回本地化「暂时没有输出。」；
- busy/超时/error 才显示 `[termx read] terminal=... source=... state=... note=...` 首行，空行后是输出/快照；失败判定（`error`/`interrupted`/非零退出码）优先。

`read` 不再合并多条历史命令，也不再默认返回 cursor 或浏览器 URL；按命令收集结果用 `transcript --limit N`。

## 一次性 `session.run`

`session.run`（native 一次性执行，`PROTOCOL.md` §8.6）不经 `C/O/D` 事件，也不进 transcript：服务端直接收集 `stdout`/`stderr`，各 **64 KiB** 上限，任一超限 `truncated=true`（保留前段，不伪造其余输出）；等待进程 `exited` 返回真实 `exit_code`/`signal`；`timeout`（默认 120000 ms，禁止 0，上限 900000）到时杀整个进程树并终止会话、返回 `timed_out=true` + 已产生输出。正常/超时结束都默认**自动删除会话**，`keep=true` 才保留并返回 `session_id`。

## 已知限制

- 宿主事件队列是有界的（`BlockingCollection` 容量 1024）。队列满时 `TryAdd` 失败并丢弃该帧（含 O 文本），不阻塞提示符、也不无限增长；宿主在下一条 `D` 上带 `dropped=true`，service 把该命令标记为 `incomplete=true`。极端突发输出仍可能缺少尾部文本，可通过 `session.read` 的 PTY raw 流补看。事件管道断开后 `_pendingOutput` 在 `Run()` 退出时清零并唤醒 drain 等待者，后续命令不再空等满 2s。
- `D` 的 O 队列 drain 最多等 2s，并且与入队 `D` 一起在 `_commandLock` 内完成：其他线程不能在 drain 后、D 前再入队 O；超时只影响顺序保证，D 仍会入队，个别 O 帧可能晚于 D 到达。没有运行中记录时迟到的 `O` 被 `ManagedTranscript` 忽略，不写入已结束的命令，也不重估已置的 `incomplete`；下一条 `C`/`X` 后归因边界按当前运行记录确定。
- service 侧 PTY 顺序屏障失败/超时只记录警告并仍然应用 `D`：命令边界与退出码不丢，不因此伪造状态；`incomplete` 只来自混合 `O`+PTY、畸形/非法 `O` 帧、`D{dropped:true}`、PTY 缓存截断/非法、迟到并入超限截断与 `residual` 写者，且只追加置位、不因迟到事件清除。helper 侧 `D` 前仅屏障返回 `BarrierTimeout` 或等待已转发输出超时（`wait_forwarded`，含转发任务已结束）时把该 `D` 标为 `dropped=true` 后继续转发（保留原 `code`/`id`/`ended_at`，service 据此结束记录、标 `incomplete` 并保留退出码）；`S` 屏障失败仍回 `K ok=false`；其它屏障错误记录警告并继续转发 `D`。
- 命令执行中的交互 Prompt 写入（如 `Read-Host` 提示）与安全/掩码输入（`-AsSecureString`/`-MaskInput`/credential）的 `*` 回显由 host 写入，会作为 `O` 记录并带 host 精确标记 `interactive=true`；提示与掩码回显仍属于该命令的可见输出（不含明文），不删除、不做文本过滤。普通输入回显走 PTY，`Read-Host` 返回值的正常输出按普通 `O` 记录；普通命令输出不带该标记。
- 覆盖比较的边界：`C..D` 混合判定与迟到窗口排除只使用 host 通过事件上报/捕获的文本（`A` prompt、`B` 的 `A..B` host-owned 文本、`C` 命令、`O` 输出）做规范化可见序列的**整体精确覆盖**，不解析屏幕或 prompt 字符；因此 native 输出若与 host 输出/prompt/命令文本完全重合可能不被标 `incomplete`。旧 host/超长 prompt 无 `A.command` 时：`D..A` 迟到字节不再按旧 prompt 归因（清空该窗口，短命后台写者或滞后 native 在此窗口可能漏检）；`A..B` 捕获只保证非截断且合法 UTF-8（`prompt_capture_valid`），异步渲染下可能只捕获到 prompt 前缀而不保证完整，后续 prompt 片段可能不匹配；prompt `Set-Location` 变化仅在本次 `A..B` 捕获到完整合法 prompt 时更新，新 prompt 字节滞后到 `B..C` 时仍用旧 prompt，可能被误判为后台证据；旧 host/超长 `B.command` 省略时 `A..B` 不做文本归因，`B..I` 过渡窗不归因（极短写者/滞后 native 可能漏检）。`B` clean 的部分 host-owned 覆盖会接受 prompt/`B.command` 文本的严格前缀或后缀（保留空白），因此与该前缀/后缀完全同文本的 native 短输出（如 prompt `PS> ` 下的 `PS`、`> `）可能被当作 host-owned（残余）；中间片段（如 `S>`）与 `A..B` 中除该片段外还有未覆盖内容时仍判 mixed。ConPTY 渲染线程异步时，native 输出仍可能晚到 `I..C`（越过 `B`）：新 host 下完整窗口缓冲出现已知 prompt 行的独立可见行时，其前面的可见行才归因上一条；到 `C` 仍无 prompt 行时用完整窗口 + 新命令回显剥离；仍无法覆盖的尾部 native 文本可能缺失（输入回显/编辑不参与归因）；`A`/`B` 的 `clean` 探测只能说明探测时刻无其它 console 写者，短命写者或迟到字节在 `clean` 下可能被并入无 `O` 命令的 `pty_window`。prompt 函数通过 `[Console]::Write`/`RawUI` 等绕过 `ConsoleHostUserInterface.WriteToConsole` 直接写 console 的输出不会被延后缓存，仍可能落入 `D..A`；prompt 函数内 `Read-Host`/`$Host.UI.Prompt` 等交互输入发生在 A 发送前，其提示延后到 prompt 返回后才显示（未完全支持交互式 prompt 函数）；A 后额外 `S`/`K` 增加一次同步往返延迟，失败时沿用现有降级（不阻断 prompt，但 A 可能未先应用）。写者在两次 OS 探测之间启动并退出仍属残余限制（Linux `setsid`/失去控制终端但保留 tty fd 的写者由 fd 级兜底覆盖）。
- 远端 helper 事件通道已转发 `O` 的 `data`：远端结构化终端与本地同口径，`O` 为主、PTY 兜底（结束时有 `O` 不并入输出但保留比对证据、无 `O` 并入、必要时标 `incomplete`）。
- 单条命令 transcript 输出上限 64 KiB（`pty_window` 赋值、迟到并入、输入回显前导与换行均受同一上限约束，超限按 UTF-8 字符边界截断并置 `incomplete`）；`[output truncated]` 展示标记自身不代表额外置位，`incomplete` 不会仅在读取截断时自动置位。
- 写者探测按 OS 事实：Windows 为 console 进程列表；Linux 读取 `/proc`：先按各进程 stat 的控制终端 `tty_nr` 匹配，再对同 uid 进程扫描 `/proc/<pid>/fd/*` 链接目标兜底。host 控制终端设备路径由 `tty_nr` 推导（devpts major 136..143 → `/dev/pts/N`；major 4 minor 0..63 → `/dev/ttyN`、minor≥64 → `/dev/ttyS{n}`；5:1 → `/dev/console`），`/proc/self/fd/0|1|2` 链接目标仅在与推导路径一致时采用；`/dev/tty` 别名、`/dev/ptmx`/`/dev/pts/ptmx` master 不匹配。同 `tty_nr` 或持有同一 tty 设备路径 fd 且非僵尸/死进程即 `residual`，仅 host 自身为 `clean`。`unknown` 条件：非 Linux Unix、host 无控制终端、tty_nr 无法可靠映射设备路径、host 自身 stat/status 不可读、进程 stat 不可读（权限/hidepid 或格式异常且仍存在）、启动不早于 host 的进程 status/fd 不可读、`/proc` 枚举/读取失败或未找到 host 自身；`unknown` 显式发 `pty_writers_unknown` 警告、不标 `incomplete`。安全策略：不同 uid 进程不读 fd（仅 `tty_nr` 匹配覆盖）；`/proc` 进程退出竞态（ENOENT/ESRCH）按跳过处理；启动早于 host 的进程（无法继承 host 的 PTY fd）在 status/fd 不可读时跳过（避免系统会话 helper 导致永远 `unknown`）；启动不早于 host 的 fd 不可读不视为 clean。残余：两次探测之间启动并退出的极短写者、不同 uid 进程的 fd 不扫描、启动早于 host 的进程事后主动打开 host tty 路径、fd 按设备路径字符串匹配（多 devpts 实例同名路径可能误报，`/dev/tty` 等别名 fd 可能漏检）。Linux 真机 e2e 入口 `scripts/run-termx-e2e-linux.sh`（默认 TERM、无辅助应答器；覆盖 `payload`/`read-last`/`incomplete`/`writer-probe`，后者验证 clean、setsid daemon residual + `background_output`、daemon 退出后新命令 clean）。`DECCKM_ON` 在 `A..B` prompt 窗口内写出并随 `B` 前的同步排空；`DECCKM_OFF` 在 `I..C` 输入阶段写出并在 `C` 清空；`A..B` 由 `B` 探测判定写者并可按 `B.command` 的 host-owned 文本精确归因；`B..I` 过渡窗不归因上一条命令；`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接后，仅在出现已知 prompt 行时归因其前可见行（`C` 时精确输入回显作为新命令 `pty_window` 前导保留）。

## 已知残余风险（不伪造状态）

- 混合 host + native、宿主队列丢弃、屏障失败/超时都会把命令标记为 `incomplete=true`，表示 transcript 文本**可能不完整**；不伪造退出码，命令状态仍来自真实 `D`。
- 需要完整文本时以 PTY raw 流（`session.read`）为准，它保留 xterm 实际收到的字节。

## 范围

- 覆盖：PowerShell host 输出（`Write-Output`/`Write-Host`/错误流）、可捕获的 native 文本（PTY 兜底）。
- 不覆盖：TUI 全屏重绘作为文本、主动脱离当前 console/新 pty、其他句柄。
- 不向 stdout/OSC 注入任何 marker；不使用 sleep/固定窗口。

## 验证

- 无 sleep 矩阵 10/10，`exitCode=0`，尾标记完整。
- 自定义 prompt 不进 transcript。
- native `cmd /c echo native-hello` transcript 有文本。
- 混合 `Write-Output host; cmd /c echo native`：`incomplete=true`，且 host/native 文本不重复。
- 纯 `Write-Output` 与纯 native 命令均 `incomplete=false`。
- 10 KiB 输出完整。
- `cargo test`、C# Release、插件 typecheck。
- Linux 真机：`bash scripts/run-termx-e2e-linux.sh`（`payload`/`read-last`/`incomplete`/`writer-probe`；默认 TERM，无 e2e 辅助应答器，DSR 由 service 产品代答）。
