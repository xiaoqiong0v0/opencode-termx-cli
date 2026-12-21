# 项目状态与能力矩阵

- 更新：2026-12-21（协议冻结）
- 用途：一眼看清「什么算完美、哪些已达到、哪些还有问题」，作为逐项分析的基线。

## 1. 完美判定标准（不可含糊）

一条能力算「完美」，必须同时满足：

1. **命令边界**来自 shell/宿主事件或 OS 事实（fork/wait），不是输出文本、提示符或静默推断。
2. **退出码/信号**来自 wait/事件，不伪造；无法确定时必须缺省并显式降级。
3. **输出归属**由边界界定：A→D 之间的全部输出属于该命令，不靠尾段猜测。
4. **降级必须显式**：任何推断/降级路径都要在协议与客户端明示，不能静默伪装成精确（注入失败 = 显式 `injection_*`，或降级 native）。
5. **不修改用户全局配置**（不改 `~/.bashrc`、不抢占 `PROMPT_COMMAND`/`DEBUG` 等 shell 全局变量）。

推论：

- 「用 rc/PROMPT_COMMAND 钩子发事件」只能算受控降级，不算完美（变量会被用户配置/框架覆盖）。
- 「靠静默超时判定完成」不算完美（只在无法拥有 wait 的 raw 路径作为显式降级）。
- 要做到完美，必须由 termx 控制的执行体发事件：源码补丁的受管 shell（如 `termx-pwsh`）或拥有 wait 的自有执行循环。

## 2. 能力矩阵

### 2.1 完美（事件/OS 驱动）

| 能力 | 依据 |
|---|---|
| 本地 `termx-pwsh` 命令边界/退出码 | 宿主源码补丁发 `A/B/C/D/O`（`terminals/termx-pwsh`、`ConsoleHostShellEvents.cs`） |
| `O` 权威输出、PTY 仅显示 | `CurrentService` + `ManagedTranscript`；M2 代码路径已接，真实 patched 产物待验 |
| 混合 host+native 的 `incomplete` | 规范化可见序列整体精确覆盖（`A` prompt、`B` 的 `A..B` host-owned 文本、`O` 输出；不做逐行子串匹配）+ 证据保留；host 自身镜像/精确回显不误标；`pty_truncated`/`pty_invalid` 直接标 incomplete |
| 迟到输出归因 | `ManagedTranscript`：`D..A` 在 `A` 结算（新 host 用 `A.command` prompt + `A.pty_writers`，`residual` 直接标上一条 `incomplete`；旧 host/无 prompt 清空不归因）；`A..B` 在 `B` 用 `B.command` 上报的 `A..B` host-owned 文本精确剥离后结算（`B` clean 时接受 prompt/host 文本严格前缀或后缀，无任意中间子串；空捕获截断/非法仍标 incomplete；超 4 KiB 省略时不做文本归因）；未覆盖剩余有 `O` 标 `incomplete`，无 `O` 且对应 `pty_writers=clean` 并入 `pty_window`；`B..I` 过渡窗在 `I` 清空；`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接，出现已知 prompt 行时其前可见行按同规则归因（`C` 仍无 prompt 行时用完整窗口 + 新命令回显剥离；`C` 时精确匹配输入回显作为新命令 `pty_window` 前导保留）；无 `I` 的 `B..C` 在 `C` 按同规则结算（仅新 host 上报 prompt 且 `C` clean 时允许无 `O` 并入）；不设固定宽限窗 |
| 后台写者探测（OS 事实） | `A`/`B`/`C`/`D` 的 `pty_writers`：`residual` 标 `incomplete` + `background_output` 警告；`unknown`/缺失/非法降级为 `unknown`（旧 host `A` 缺失不告警，仅显式 unknown/非法降级告警），不标 `incomplete`，发 `pty_writers_unknown` 警告；`D..A` 在 `A` 结算、`A..B` 在 `B` 结算，`B..I` 不归因上一条、`I..C` 完整窗口出现已知 prompt 行时其前可见行按同规则归因（旧 host 不归因）；无文本猜测 |
| 进程监督（组/前台 pgrp/树/信号/中断/终态） | `termx-proc`，OS 级 |
| 生命周期/attach/detach、事件唯一终态 | `session_tree.rs` / `CurrentService` / `PROTOCOL.md` |
| Windows token 文件 ACL | protected owner-only DACL（仅当前用户 SID 完全控制、去掉继承，等价 SDDL `O:<sid>D:P(A;;FA;;;<sid>)`）；默认与 `--token-file` 自定义路径、新建与复用已有非空文件一致（复用先收紧再读）；Windows 临时文件随机后缀 + `CREATE_NEW`，创建时通过安全描述符原子应用 DACL、同一句柄写入并 sync 后 rename；仅收紧 token 文件本身，不改父目录 ACL，支持长路径/UNC；失败显式且清理结果并入错误、不破坏已有 token、不泄露明文；不额外授予 SYSTEM/Administrators，管理员可经接管/备份恢复 |
| SSH + helper + `termx-pwsh`（M3） | `SshSession` + `/usr/local/bin/termx-helper` + patched pwsh；`exec/transcript` 通过 `ProcEvent::ShellEvent`；DSR 由 service 恒代答（`termx-cli` 远端默认 `-NonInteractive` 规避） |
| exec/read 契约、payload、`transcript --limit` 总预算 | 已提交（`407f56f` 等） |

### 2.2 部分（有真实状态，但边界或语义不完美）

| 能力 | 问题 |
|---|---|
| 本机 Web xterm 面板 | `CurrentService` 在 `web.port>0` 时提供 `127.0.0.1` HTTP 面板：xterm.js + diff 轮询 + send/resize/terminate + 信息 Tab + 新建会话（local/runtime/SSH）+ 远程密码登录；无 WS |
| Windows 受管 `termx-pwsh`（M2） | 代码路径已接：`managed_backend` + `shell_events` + `ManagedTranscript` + service/`CurrentClient`/`termx` CLI 的 `exec/transcript`；真实 patched `termx-pwsh` 已构建并通过 `exec "exit 7"` e2e（`TERMX_TEST_PWSH` 指向 publish/pwsh.exe）；`.tmp` 的原版 7.6.9 不发事件 |
| 普通 `bash/sh`（本地、SSH、容器） | 无事件源 → 只能是 native：无命令边界/退出码，`exec`/`transcript` 不可用 |
| `Start-Process` 后台隔离（P0 部分） | host 按实际绑定参数与官方别名把继承父 console 的形式改写为 `termx-relay` child 会话：Windows 仅 `-NoNewWindow` 真（含 `-nnw`/无歧义前缀/`:$true`）且无 `-WindowStyle`/`-Verb`/`-Credential`/`-RunAs` 时接管；`-RedirectStandardOutput`+`-RedirectStandardError` 同时存在不接管且不标降级，仅单边重定向仍改写；Unix 非排除形式改写（排除同时两路重定向/`-Verb`/`-WindowStyle`/`-Credential`/`-WhatIf` 真；Confirm 真、PassThru 走降级）；带 `-Wait` 用 `--detach` 等 child 终态；未带 `-Wait`（缺省或 `-Wait:$false`）改写为后台 child：父行/history 保持原文本，仅 child 重放行强制 `-Wait:$true`（替换 `-Wait:$false` 或在命令名后插入）并以 `--background` 创建独立 native child 后立即返回 0，父命令不标 `incomplete`、不发无 `-Wait` 降级警告，稍后输出留在 child（内层等待范围：Unix 仅直接进程、任意更长寿后代逃逸；Windows 仅 `AssignProcessToJobObject` 成功时等 Job 树，失败回退仅直接进程）；`-NoNewWindow -PassThru` 保持原命令并标 `incomplete` + 双语警告（优先于 `-Wait` 判定，与无 `-Wait` 并存只发 PassThru 警告）；`-WhatIf` 真不标降级（WhatIf 自身输出可能令 transcript 记录的 `incomplete` 为 true，e2e 不以此字段作 WhatIf 断言）；`-Confirm` 真仅在可能继承时显式降级；有效但无法静态隔离（多语句/`&`/嵌套脚本块/splatting/动态开关值，且确为内置 Start-Process 且可能继承父 console）保持原命令并标 `incomplete` + 双语警告（排除函数/类型定义体，不判断条件真假）；未知/歧义/重复参数与不继承形式不误标；缺 relay/配置/父会话显式降级不静默放行；自定义 alias/function 不接管。残余：父只确认 child 创建成功、不感知目标启动失败；child 为 native（无 `exec`/`transcript`、终态码是内层 host 返回码）；daemon 逃逸；`--background` 返回后异步警告不转发；无自动 TTL/父清理；改写新的 `-NoProfile` host 丢失会话变量/函数/alias/位置/preferences；同一行内定义并调用包装函数、`Invoke-Expression` 字符串与模块限定名（`Microsoft.PowerShell.Management\Start-Process`）静态不识别；e2e：Windows 与 Linux/WSL（`scripts/run-termx-e2e-linux.sh --suite start-process|all`）各自运行 `scripts/e2e/start-process-e2e.mjs`，Unix `-Wait` 仅等直接进程、更长后代逃逸 |
| `waiting_input` 对非受管程序 | 仅 injected：宿主 `B`（PromptEnd）→ `waiting_input{shell_integration}`，`C` 回到 `running`；native 不产生该事件（无启发式推断） |
| `termx-pwsh` 的 `Read-Host` | 提示文本及安全/掩码 `*` 回显作为 `O` 记录，host 精确标 `interactive=true`（不含明文）；普通输入回显在 PTY；不删除提示、不做文本过滤 |
| 写者探测（非 Windows） | Linux 读取 `/proc`：先按各进程 stat 控制终端 `tty_nr` 匹配，再对同 uid 进程扫描 `/proc/<pid>/fd/*` 链接目标兜底；设备路径由 `tty_nr` 推导（devpts major 136..143 → `/dev/pts/N`；major 4 minor 0..63 → `/dev/ttyN`、minor≥64 → `/dev/ttyS{n}`；5:1 → `/dev/console`），`/proc/self/fd/0|1|2` 链接目标仅在与推导路径一致时采用；`/dev/tty` 别名与 `/dev/ptmx` master 不匹配；同 `tty_nr` 或持有同一 tty 设备路径 fd 且非僵尸/死进程为 `residual`，仅 host 自身为 `clean`；不同 uid 进程的 fd 不扫描；启动早于 host 的进程在 status/fd 不可读时跳过（无法继承 host PTY fd，避免系统会话 helper 导致永远 unknown），启动不早于 host 的 stat/status/fd 不可读为 `unknown`；无控制终端、tty_nr 无法映射设备路径、读取/枚举失败或其它 Unix 为 `unknown`（显式 `pty_writers_unknown` 警告、不标 `incomplete`）；`setsid`/失去控制终端但保留 tty fd 的 daemon 由 fd 级兜底覆盖；残余：两次探测之间启动并退出的极短写者、不同 uid 进程 fd、启动早于 host 的进程事后打开 host tty 路径、多 devpts 同名路径误报、别名 fd 漏检；`DECCKM_ON` 在 `A..B` prompt 窗口写出，`DECCKM_OFF` 在 `I..C` 输入阶段写出并被清空；`A..B` 由 `B` 探测并可按 `B.command` host-owned 文本精确归因（`B` clean 接受严格前缀或后缀），`B..I` 过渡窗不归因上一条；`I..C` 完整窗口缓冲出现已知 prompt 行时其前可见行按同规则归因；不解析文本、不猜测；Linux 真机 e2e 入口 `scripts/run-termx-e2e-linux.sh`（默认 TERM、无辅助应答器；`payload`/`read-last`/`incomplete`/`writer-probe`/`start-process`，`writer-probe` 覆盖 clean、setsid daemon residual、daemon 退出后 clean，`start-process` 覆盖 Unix Start-Process 矩阵见 Start-Process 行） |

### 2.3 缺口（不满足完美标准）

| 缺口 | 说明 |
|---|---|
| 受管 Linux shell | `termx-bash` 只有 ID 识别与 runtime catalog 占位，**无实现**；Linux 侧没有事件源 |
| docker exec 直连 | 未实现；当前可 `ssh` 到带 sshd 的容器（`termx-sshd`）复用 SSH+helper 链路 |
| 容器内 helper 注入 | 未实现（helper 的容器内 PTY 重定向内核已具备） |
| 无事件源的 native 路径 | 不提供命令边界/完成判定；`exec`/`transcript` 需 injected（native 返回 `unsupported_in_native`） |
| 受管 shell 的许可/构建/分发方案 | 未决策（bash=GPLv3，需评估 zsh/dash 或自研） |
| `session.run`（新增一次性 native 执行） | **已实现（CurrentService）**：等待 `exited`、stdout/stderr 各 64 KiB `truncated`、结束默认自动删除、`--keep` 保留、超时杀树、并发 3 |

## 3. `termx-pwsh` 专项分析（逐项）

### 3.1 事件链路

- 宿主：`C`（开始）/`O`（host 输出）/`D`（结束+exit code）在同一 `_commandLock` 内入队，`D` 前等 O 队列 drain（2s 上限）；队列满丢弃并置 `dropped`。`A` 携带本次 prompt 文本（`command` 字段，按序列化整帧 UTF-8 长度判定，超过 4 KiB 省略；空 prompt 用 `command:""`；旧 host 不上报时 service 从 `A..B` 窗口捕获）与 `pty_writers`；`B` 的 `command` 字段携带 `A..B` host-owned 写入文本（换行、延后的 prompt 函数写入、feedback、prompt；超 4 KiB 省略；空文本 `command:""`）；host 随后以 `S`/`K` 确认 `A` 已应用再写 prompt/prompt 函数输出；仅用于归属 host 自身字节与迟到 PTY 归因；事件仍是唯一语义来源。host 交互 Prompt 作用域（`Prompt`/`ReadLineAsSecureString`/`PromptForChoice`/`PromptForCredential`）内写入的 `O` 帧带 `interactive=true`（精确标记，线程静态作用域；普通输出不带）。
- service：`apply_event` 按 command-id+代次绑定；`O` 追加输出；`D` 结束并写真实 exit code；`dropped` → 不可逆 `incomplete`。本地 `shell_pump` 与远端 `ProcEvent::ShellEvent` 应用后分别消费 `background_output` / `writer_unverified` 并推送 `background_output` / `pty_writers_unknown` 警告。DSR（`ESC[6n`）代答：SSH 恒代答；本地无自行应答附着终端时代答（无 attach 的启动/exec 不阻塞）；只有同一连接同时 `session.attach` 订阅 + 持有输入 lease，或 Web owner=`web` 且 `/api/read|send` 活动 <5s 时才抑制本地代答，仅观察者/其它连接 lease 不抑制；同一 chunk/跨 chunk tail 多个查询按次数回写等量 `ESC[1;1R`；判定在 `Shared` 锁内、写入句柄在锁外。
- transcript：`O` 为权威，PTY 只做兜底比对；有 `O` 时按 `O`/prompt/`B.command` 做整体序列精确覆盖（不做逐行子串匹配），未覆盖 native 段或 `pty_truncated`/`pty_invalid` → `incomplete`；host 自身镜像/精确回显不误标。写者探测：`residual` 标 `incomplete=true` + `background_output`；`unknown`/缺失不标 `incomplete`，发 `pty_writers_unknown`；`D..A` 在 `A` 结算（新 host 用 `A.command`+`A.pty_writers`；旧 host/无 prompt 清空不归因），`A..B` 在 `B` 用 `B.command` 精确剥离后结算，`B..I` 过渡窗在 `I` 清空，`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接，出现已知 prompt 行时其前可见行按同规则归因（`C` 时精确输入回显作为新命令 `pty_window` 前导保留；无 `I` 的 `B..C` 字节仍在 `C` 按同规则结算）。

### 3.2 已达到完美

- 命令边界与退出码：事件 + wait 语义，不靠文本。
- 输出归属：`O` 文本 + `C..D` PTY 兜底可见内容覆盖比对，无双写（`mixed_o_and_pty_window_is_not_duplicated_but_incomplete`）；纯 host 自身 mirror/回显不标 `incomplete`。
- 迟到事件：`ManagedTranscript` 按窗口结算（`D..A` 在 `A`、`A..B` 在 `B` 按 `B.command` host-owned 文本精确剥离后结算；无 `O` 且 `pty_writers=clean` 的未覆盖迟到字节并入 `pty_window`；`B..I` 不归因上一条、`I..C` 完整窗口出现已知 prompt 行时其前可见行按同规则归因）；`incomplete` 只由未覆盖 native 段、畸形/非法 `O` 帧、`D{dropped:true}`、PTY 缓存/迟到并入截断或非法与 `residual` 写者追加置位，不因迟到事件清除；`D` 后没有运行记录时迟到的 `O` 被忽略；host prompt/回显/输出镜像按整体序列精确覆盖排除，不解析屏幕/prompt 字符。
- 后台写者：`A`/`B`/`C`/`D` 的 OS console 探测 `pty_writers`；`residual` 标 `incomplete` + `background_output`，`unknown`/缺失显式降级为 `pty_writers_unknown` 警告（不标 `incomplete`）；`D..A` 在 `A` 结算，`I..A` 输入窗口在 `A` 清空、不把空回车/Ctrl-C 误归上一条；`A..B` 在 `B` 结算（`B` clean 时接受 prompt/host 文本严格前缀或后缀）；`B..I` 过渡窗不归因上一条；`I..C` 输入阶段用完整窗口缓冲流式 UTF-8 拼接，不整体归因上一条（出现已知 prompt 行时其前可见行按同规则归因，且 `C` 时精确输入回显作为新命令 `pty_window` 前导保留）。滞后 prompt/精确回显/输出镜像按整体序列精确覆盖排除。
- 后台隔离（`Start-Process`）：Windows 仅 `-NoNewWindow` 真且非冲突/非凭据、Unix 非排除形式时改写为 relay child；两路输出均重定向不接管也不标降级，单边重定向仍改写；`-WhatIf` 真不标降级；带 `-Wait` 用 `--detach` 等 child 终态；未带 `-Wait`（缺省或 `-Wait:$false`）改写为后台 child（内层等待范围：Unix 仅直接进程、任意更长寿后代逃逸；Windows 仅 `AssignProcessToJobObject` 成功时等 Job 树，失败回退仅直接进程）：父行/history 保持原文本，仅 child 重放行强制 `-Wait:$true` 并以 `--background` 创建独立 native child 后立即返回 0，父不标 `incomplete`、不发无 `-Wait` 降级警告、不接收 child 输出；`-NoNewWindow -PassThru` 保留原命令并显式 `incomplete` + 双语警告（优先于 `-Wait` 判定）；`-Confirm` 真仅在可能继承时显式 `incomplete` + 独立警告；有效但无法静态隔离（多语句/`&`/嵌套脚本块/splatting/动态开关值且确为内置 Start-Process 且可能继承父 console，排除函数/类型定义体、不判断条件真假；同行定义并调用包装函数/`Invoke-Expression` 字符串/模块限定名不识别）保持原命令并显式 `incomplete` + 双语警告；未知/歧义/重复参数静默跳过，自定义 alias/function 与不继承形式不误标；缺 relay/配置/父会话显式降级；公共参数官方别名完整解析；`--background` 返回后 child 由 service 独立持有，父只确认创建成功、不感知目标启动失败，child 为 native（无 `exec`/`transcript`、终态码为内层 host 返回码），daemon 逃逸与异步警告不转发、无自动 TTL/父清理属残余；改写进入新 `-NoProfile` host 会丢失当前会话状态（Windows 与 Linux/WSL e2e：`scripts/e2e/start-process-e2e.mjs`）。
- 竞态：C# drain 在锁内；prompt 求值期间的 host UI 写入延后到 A 之后（落 A..B）并在 `B.command` 上报（超 4 KiB 省略），`A` prompt 文本按序列化整帧长度截断安全；`ManagedTranscript` 结算保留 PTY 兜底证据，`D..A`/`A..B` 未覆盖 residue 有 `O` 标 `incomplete`、无 `O`+`clean` 并入 `pty_window`，迟到事件不清除已置标记；Windows ConPTY 输出与事件双通道异步，归属用事件上报 host-owned 文本整体精确覆盖而非到达顺序；`I..C` 精确输入回显在 `C` 作为新命令 `pty_window` 前导保留；残余：native 输出若与 host 输出/prompt/命令文本完全重合可能不标 incomplete，旧 host/超长 prompt 无 `A.command` 时 `D..A` 清空不归因且 `A..B` 捕获仅保证非截断/合法 UTF-8（可能只是前缀），旧 host/超长 `B.command` 省略时 `A..B` 不做文本归因，prompt 变化仅在捕获完整合法时更新；无 `I` 或同步失败/字节滞后越过 `I` 时新 prompt 字节可能仍用旧 prompt 并被误判为后台证据；ConPTY 渲染极度滞后时 native 尾部可能晚到 `I..C`：仅当该窗口 chunk 含已知 prompt 行的独立可见行时其前面的可见行才归因上一条，不含已知 prompt 行或位于 prompt 行之后仍不归因；prompt 函数绕过 host UI 的 `[Console]::Write`/`RawUI` 写入、prompt 函数内交互输入提示延后、A 后额外同步延迟/失败为残余；极短后台写者窗口或 `clean` 探测间隙的写者仍可能逃逸/被并入无 `O` 命令输出。

### 3.3 仍不完美

| 项 | 现状 | 影响 |
|---|---|---|
| `Read-Host` 提示/输入回显 | 提示文本与安全/掩码 `*` 回显作为 `O` 记录，带 host 精确 `interactive=true`（不是弱启发式；掩码不含明文）；普通输入回显在 PTY | 输出仍含交互提示文本（模型可识别 `interactive` 但不做文本过滤）；不声称噪声被删除 |
| `pty_writers` 为 `unknown`/缺失 | 不标 `incomplete`，仅 `pty_writers_unknown` 警告（旧 host `A` 字段缺失不告警；`A` 仅显式 `unknown`/非法降级告警） | 输出精确性未验证（方向保守由调用方判断）；Linux 下无控制终端/tty_nr 无法映射设备路径/进程 stat 不可读/启动不早于 host 的进程 status·fd 不可读/非 Linux Unix/探测失败均走此降级（hidepid 导致 stat 不可读即显式 unknown） |
| TUI/脱离 console | 不承诺文本 | 设计边界（`HOST_OUTPUT_EVENTS.md`） |
| 远端 pwsh 的屏障失败 | helper 侧 `D` 前仅 `BarrierTimeout` 或等待已转发输出超时时把该 `D` 置 `dropped=true` 继续转发（保留退出码，service 标 `incomplete`、结束记录，不悬空 `running`），`S` 仍回 `K ok=false`，其它屏障错误记录警告并继续转发 `D`；service 侧失败只记警告并仍应用 `D` | 显式降级，已在 `ASYNC.md #6/#12/#15` 标注 |

### 3.4 结论

`termx-pwsh` 的「边界/退出码/输出归属」达到完美标准；交互提示文本由 host 精确标 `interactive=true`（提示文本仍作为可见输出保留，不做文本过滤）。它的可靠性来自**源码补丁 + 带外事件**，这正是 Linux/容器要达到同级所必须复制的模式（受管 shell），而不是 rc 钩子或 in-band 猜测。

## 4. 下一步（M1）

> **协议已冻结（`docs/specs/PROTOCOL.md`），全部细节已定（无「待实现确认」残留）；M1 已实现 native manager 主体：`contract` / `session_tree` / `native_backend` / `CurrentService` / `session.run` / 当前契约 client 与 `termx` CLI。**

1. ~~两种模式契约~~ **已定稿**：`docs/design/MODES.md`，已并入 `PROTOCOL.md` §7。
2. ~~会话树/嵌套方案~~ **已定稿**：`docs/design/SESSION_TREE.md`，已并入 `PROTOCOL.md` §10。
3. **M1 按本契约实现**：`session` 对象（含 `tty`）与 `session.*` RPC、`tty`/`runtime_id` 决定的 I/O 形态与注入边界、`session.run` 一次性 native 执行、`session.read` 语义、错误码（含 `unsupported_in_native` / `depth_blocked` / `resource_blocked` / `runtime_unavailable` / `injection_denied` / `injection_failed`）。
4. 受管 Linux shell 底座：fork bash（GPLv3）/ fork zsh-dash（许可友好）/ 自研执行循环。
5. 容器：helper（容器内 PTY 重定向）+ 受管 shell 注入；注入默认策略 A（拒绝）/ B（允许）。
6. 容器：按本契约实现，不保留旧原型。
