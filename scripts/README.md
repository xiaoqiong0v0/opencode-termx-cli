# scripts 工具索引

> 当前契约 native e2e 用 `run-termx-native-e2e.ps1`；旧 `run-termx-e2e.ps1` / `scripts/e2e/*` 仍按旧 CLI/`terminal.*` 编写，S8 删除旧路径时同步改造。CLI 契约为 `-s/--session` 定位、`-n/--lines` 行数、`transcript --limit`（见 `docs/specs/PROTOCOL.md`）。

| 工具 | 用途 | 用法 | 依赖 |
| --- | --- | --- | --- |
| `build-opencode-plugin.mjs` | 把插件源码构建到 opencode 自动发现目录（`.opencode/plugins`） | `node scripts/build-opencode-plugin.mjs` | node（依赖插件目录内 esbuild） |
| `ci.ps1` | 本机 CI 门禁（fmt/clippy/test，与 `.github/workflows/ci.yml` 一致） | `pwsh scripts/ci.ps1` | cargo |
| `termx-plugin-selftest.mjs` | 插件传输层自测：连 service 跑 list/exec/status/terminate | `node scripts/termx-plugin-selftest.mjs <config-dir>`（或 `TERMX_CONFIG_DIR` / `TERMX_ENDPOINT`） | node |
| `run-termx-native-e2e.ps1` | 当前契约 native e2e：构建 service/`termx` CLI，跑 session/run/resources/client/CLI 套件 | `pwsh scripts/run-termx-native-e2e.ps1 [-SkipBuild] [-TargetDir <dir>]` | cargo |
| `run-termx-managed-e2e.ps1` | 受管 shell e2e：patched `termx-pwsh` + 真实 `A/B/C/D/O`，验证 `exec "exit 7"`/transcript | `pwsh scripts/run-termx-managed-e2e.ps1 [-PwshPath <pwsh.exe>] [-SkipBuild]` | cargo；patched termx-pwsh 产物 |
| `run-termx-e2e.ps1` | service e2e 统一入口：构建 service/relay → 逐套件启动 termx-service 跑 e2e → 按套件隔离 config 并收尾 | `pwsh scripts/run-termx-e2e.ps1 [-Suite payload\|read-last\|incomplete\|start-process\|all] [-Port 8170] [-TargetDir <dir>] [-RuntimeSource <dir>] [-SkipBuild]`（`all` 默认只跑 payload/read-last/incomplete；`start-process` 须显式指定并传含矩阵改写的独立 runtime 部署） | cargo、node、npm；另需一份 runtime catalog 部署（`.tmp/termx-e2e-runtime`，含 `index.json` + `termx-pwsh/`，首次使用放置或用 `-RuntimeSource` 指向已有部署；`start-process` 套件需传独立部署如 `.tmp/termx-pwsh-int`） |
| `run-termx-e2e-linux.sh` | Linux/WSL service e2e 入口：按需构建 service/relay（WSL 原生 cargo target 后复制二进制）→ 逐套件启动独立 termx-service → 跑 node e2e → 只停本入口启动的 service | `bash scripts/run-termx-e2e-linux.sh [--suite payload\|read-last\|incomplete\|writer-probe\|start-process\|all] [--port 0] [--target-dir <dir>] [--runtime-source <dir>] [--cargo-target-dir <dir>] [--skip-build]`（缺省 `all` 跑全部套件含 `start-process`、port=0 由系统分配、cargo target `~/.cache/termx-target-linux` 后拷到 `.tmp/target-linux/debug/`、每套件 config/log 在 `.tmp/scratch/termx-e2e-linux/run-<pid>/<suite>/`；默认 TERM，DSR 由 service 产品代答；`--skip-build` 仍要求 service 与 relay 可执行文件就位） | bash、cargo、node；Linux runtime catalog 必须来自 Linux publish（缺省 `.tmp/termx-pwsh-linux-int`，含 `index.json` + `termx-pwsh/`，`platform=linux`、`bin=termx-pwsh/pwsh`，host 含 Start-Process 矩阵改写；不能混入 Windows 交叉构建的 `Microsoft.PowerShell.Commands.Management.dll`，否则 Start-Process 报 `LoadUserProfile`/平台不支持）与插件 dist（先 `npm run build`） |

## scripts/e2e/

service 级 e2e 断言脚本，由 `run-termx-e2e.ps1` 驱动（传 `<config-dir>`），也可单独手动跑（需先起 service）：

| 脚本 | 用途 | 依赖 |
| --- | --- | --- |
| `e2e/payload-e2e.mjs` | exec/send 的 `--base64`/`--file` 载荷来源、冲突与编码错误（`node scripts/e2e/payload-e2e.mjs <config-dir>`） | node、插件 dist（先 `npm run build`） |
| `e2e/read-last-e2e.mjs` | `read --last N` 多命令结果块、泄漏防护、参数校验与 busy 等待上界 | node、插件 dist（先 `npm run build`） |
| `e2e/incomplete-e2e.mjs` | 混合/纯 O/纯 native 输出时 transcript 的 incomplete 标记语义（Windows 用 `cmd /c echo`，Linux 用 `/bin/echo`） | node、插件 dist（先 `npm run build`） |
| `e2e/linux-writer-probe-e2e.mjs` | Linux 写者探测：clean 会话/纯 host 命令不误标、setsid 且无控制终端但保留父 PTY fd 的 daemon 被 fd 级兜底探测为 `residual`（记录 `incomplete=true` + `background_output` 警告）、daemon 退出后新命令恢复 clean（非 Linux 明确 skip） | node、插件 dist（先 `npm run build`）；Linux `/proc` |
| `e2e/start-process-e2e.mjs` | Start-Process 后台隔离参数矩阵（按平台组织、非当前平台逐条 skip）：Windows 用 cmd 夹具与 `-NoNewWindow` 矩阵（别名/直接调用改写 child、公共参数官方别名、自定义 alias/function 不接管、`-NoNewWindow:$false`、无 `-Wait`/`-Wait:$false` gate 夹具验证后台 child 及稍后输出、动态开关/复杂语句显式降级、`-PassThru`（含有/无 `-Wait`）降级、单边/两路重定向与 `-WindowStyle` 冲突）；Linux/WSL 用 `/bin/sh` + gate 夹具（无需 `-NoNewWindow` 的改写 child、`-Wait` 等 child 终态、无 `-Wait`/`-Wait:$false` 走 `--background`、`-PassThru` 显式降级、`-WhatIf` 不接管、`-Verb`/`-WindowStyle` 交给 PowerShell 原生报错、自定义/broken alias 与函数遮蔽不误认、`-NoNewWindow:$false` 仍走继承分支、单边重定向隔离未重定向流、缺 relay 降级） | node、插件 dist（先 `npm run build`）、含矩阵改写的 patched `termx-pwsh` runtime catalog（Linux/WSL 需来自 Linux publish 的 `platform=linux` catalog，不可混入 Windows 交叉构建的 `Microsoft.PowerShell.Commands.Management.dll`） |
