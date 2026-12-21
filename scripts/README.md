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

## scripts/e2e/

service 级 e2e 断言脚本，由 `run-termx-e2e.ps1` 驱动（传 `<config-dir>`），也可单独手动跑（需先起 service）：

| 脚本 | 用途 | 依赖 |
| --- | --- | --- |
| `e2e/payload-e2e.mjs` | exec/send 的 `--base64`/`--file` 载荷来源、冲突与编码错误（`node scripts/e2e/payload-e2e.mjs <config-dir>`） | node、插件 dist（先 `npm run build`） |
| `e2e/read-last-e2e.mjs` | `read --last N` 多命令结果块、泄漏防护、参数校验与 busy 等待上界 | node、插件 dist（先 `npm run build`） |
| `e2e/incomplete-e2e.mjs` | 混合/纯 O/纯 native 输出时 transcript 的 incomplete 标记语义 | node、插件 dist（先 `npm run build`） |
| `e2e/start-process-e2e.mjs` | Start-Process 后台隔离参数矩阵：别名/直接调用改写 child、公共参数官方别名、自定义 alias/function 不接管、`-NoNewWindow:$false`、无 `-Wait`/`-Wait:$false` 以 gate 夹具验证后台 child 及稍后输出（父先 done 且不标 `incomplete`、原命令、不发无 `-Wait` 降级警告、父无 marker、child 无 relay 未配置警告，child 可 terminate 且父可用）、动态开关/复杂语句显式降级、`-PassThru`（含有/无 `-Wait`）降级、单边重定向与 `-WindowStyle` 冲突 | node、插件 dist（先 `npm run build`）、含矩阵改写的 patched `termx-pwsh` runtime catalog |
