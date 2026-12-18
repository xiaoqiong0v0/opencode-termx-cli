# 宿主输出事件（O）与模型输出

> **当前实现**：命令级输出精准化契约见 [OUTPUT_PRECISION](OUTPUT_PRECISION.md)。
> `pty_window` 来源标记与双向同步屏障（`S`/`K`，即 `sync`/`sync_ack`）已实现。

## 目标

普通命令的输入/输出必须与 xterm 显示解耦：transcript 不再等待 ConPTY 渲染/PTY 尾段，也不使用 OSC、token、sleep 或字符匹配。

## 事件顺序

```text
C  -> command-id 建立，绑定 transcript 代次
O  -> 宿主 stdout/stderr 文本（base64 UTF-8），重复多次
D  -> 命令结束，使用 C 的 command-id
```

- `O` 由 `ConsoleHostUserInterface` 的输出路径发出；只在该命令 active id 存在时发送。
- 命令外的 prompt、输入回显发生在 `C` 前或 `D` 后，没有 active id，因此不会成为 `O`。
- 命令执行期间的交互输入（如 `Read-Host` 的提示）仍在 active id 内，**会作为 `O` 被记录**：它属于该命令的可见输出，不是独立的 prompt。host 是唯一知道“这是 host 交互 Prompt 写入”的一方：交互 Prompt 作用域内发出的 `O` 帧带 `interactive=true`（精确标记，不是等待输入启发式或文本/prompt 猜测）；提示文本仍保留，不删除、不做文本过滤。普通输入回显走 PTY；`Read-Host -AsSecureString`/`-MaskInput` 与 credential 的掩码 `*` 回显由 host 写入，作为 `interactive=true` 的 `O` 记录（不含明文）；`Read-Host` 返回值的正常输出按普通 `O` 记录；普通命令输出不带该标记。
- `C/O/D` 共用同一条 JSON Lines FIFO；service 按 command-id/代次追加，D 结束命令。
- `O` 不产生 xterm output 事件；xterm 继续消费 PTY 流。
- `D` 可携带 `dropped=true`：宿主事件队列满/关闭导致至少一个 `O` 帧被丢弃，或 helper 侧屏障/等待已转发输出超时（含转发任务已结束）而显式降级。
  service 只在 `D` 与当前 `C`（command-id + 代次）匹配时把它落到该命令上，
  标记 `incomplete=true`；不伪造退出码。
- `B`/`C`/`D` 携带 `pty_writers`（`clean`/`residual`/`unknown`）：host 在帧前探测当前 console 上除自身外的进程，缺失按 `unknown`。`residual` 表示已探测到污染主 PTY 的后台写者，对应命令（或上一条已结束记录）标 `incomplete=true` 并发 `background_output` 警告；`unknown`/缺失是探测降级，不标 `incomplete`，置 `writer_unverified` 并发 `pty_writers_unknown` 警告（输出精确性未验证）。`D..A` 的 PTY 字节在 `A` 立即结算，`A..B` 窗口由 `B` 的探测判定，不解析命令/prompt 文本；`I..A` 输入阶段字节在 `A` 清空输入窗口、不归因上一条命令。

## transcript 来源

- 本地 `termx-pwsh` 的命令记录由宿主 `O` 事件提供；PTY 输出只用于 xterm 显示，不直接追加 transcript。
- 命令**只由宿主 `D` 结束**：不做静默提前结束或完成推断，避免 `Start-Sleep 3` 这类长时间无输出的命令提前变成 `done` 并返回空输出。
- native/直接 console 命令没有 `O` 时，`ManagedTranscript` 把 `C..D` 的 PTY 输出收进有界兜底缓冲；`D` 时若没有任何 `O`，并入 transcript（`source=pty_window`）。出现 `O` 时兜底不并入输出（避免双写），但缓冲保留作覆盖比对证据。
- 混合 host + native 的命令（例如先 `Write-Output` 再调 native 程序）一旦同时出现 `O` 与 PTY 兜底，兜底不并入输出，但该命令会标记 `incomplete=true`：native 段文本可能缺失。`incomplete` 只是“文本可能不完整”的显式标记，不改变命令状态/退出码。
- `D` 后迟到的 PTY 文本由 `ManagedTranscript` 按窗口归因：`D..A` 缺口内字节在 `A` 到达时立即结算为上一条命令的后台证据（不等下一条 `C`）；`A..B` prompt 窗口字节属于 prompt；`B..I` 窗口（`I` 到达前）字节在 `I` 到达时结算为后台证据，无 `I` 的 `B..C` 窗口在 `C` 结算；`I` 之后到 `C` 之间的 PTY 字节（回显/编辑/补全/终端渲染）在 `C` 一律清空、不结算后台证据，不按文本比较；含空回车/Ctrl-C 的 `I..A` 字节在 `A` 清空输入窗口、不归因上一条命令。不设固定宽限窗。
- 事件通道结束（宿主退出/管道断开）时不再有新的 `O`/`D`；已开始的命令保持 `running`，不伪造完成。
- TUI/全屏程序仍由 PTY 显示；屏幕重绘不是文本，不进入 transcript，也不伪装成文本输出。

## 模型输出

`exec` 默认提交后最多同步等待 `exec.timeout`（默认 5s，可用 `--timeout ms` 覆盖；`--async` 立即返回）。`-w` 已移除。

完成判定：按 `command_id` 读取本命令记录，`status != "running"` 即返回；命令只由宿主 `D` 结算，没有真实 `D` 时保持 `running` 直到超时。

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
- service 侧 PTY 顺序屏障失败/超时只记录警告并仍然应用 `D`：命令边界与退出码不丢，不因此伪造状态；`incomplete` 只来自混合 `O`+PTY、`D{dropped:true}`、PTY 缓存截断/非法与 `residual` 写者，且只追加置位、不因迟到事件清除。helper 侧 `D` 前仅屏障返回 `BarrierTimeout` 或等待已转发输出超时（`wait_forwarded`，含转发任务已结束）时把该 `D` 标为 `dropped=true` 后继续转发（保留原 `code`/`id`/`ended_at`，service 据此结束记录、标 `incomplete` 并保留退出码）；`S` 屏障失败仍回 `K ok=false`；其它屏障错误记录警告并继续转发 `D`。
- 命令执行中的交互 Prompt 写入（如 `Read-Host` 提示）与安全/掩码输入（`-AsSecureString`/`-MaskInput`/credential）的 `*` 回显由 host 写入，会作为 `O` 记录并带 host 精确标记 `interactive=true`；提示与掩码回显仍属于该命令的可见输出（不含明文），不删除、不做文本过滤。普通输入回显走 PTY，`Read-Host` 返回值的正常输出按普通 `O` 记录；普通命令输出不带该标记。
- 远端 helper 事件通道已转发 `O` 的 `data`：远端结构化终端与本地同口径，`O` 为主、PTY 兜底（结束时有 `O` 不并入输出但保留比对证据、无 `O` 并入、必要时标 `incomplete`）。
- 单条命令 transcript 输出上限 64 KiB；超限时保留前段并追加 `[output truncated]`，`incomplete` 不会因此自动置位（截断标记自身即证据）。
- 写者探测按 OS 事实：Windows 为 console 进程列表；Linux 读取 `/proc` 各进程的控制终端 `tty_nr`（与 host 控制终端相同且非僵尸/死进程即 `residual`，仅 host 自身为 `clean`，无控制终端、读取/枚举失败或其它 Unix 为 `unknown`）；`unknown` 显式发 `pty_writers_unknown` 警告、不标 `incomplete`。Linux 仅按控制终端 `tty_nr` 匹配，`setsid` 或失去控制终端但保留 tty fd 的 daemon 可能逃逸，不解析文本、不猜测。`DECCKM_ON` 在 `A..B` prompt 窗口内写出并随 `B` 前的同步排空；`DECCKM_OFF` 在 `I..C` 输入阶段写出并在 `C` 清空；`B..I` 字节在 `I` 到达时结算为后台证据，`I..C` 输入阶段字节一律清空、不参与后台判定。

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
