# @xiaoqiong0v0/opencode-termx

> 本插件已适配当前 `termx/1` 契约：TCP 按行 JSON + `session.*`；工具参数仍为 `{ args: string }`。Web 网关仍后置。

opencode 插件：通过本机 `termx-service` 提供单个 **`termx_cli`** 终端工具（本地 PTY / stdio；SSH/容器后续），事件与进程状态由 service 负责。参数只有 `{ args: string }`：一条完整命令行，首 token 为子命令。

## 前置与配置

- 默认配置：`~/.config/opencode/termx.jsonc`（首次运行自动生成模板；`TERMX_CONFIG` 可覆盖路径）。
- 插件加载时按配置**后台预热** `termx-service`（不 await、不阻塞 opencode；已有手动实例会被探测复用），
  首次工具调用复用同一启动 Promise 并在失败时重试。启动时显式传 `--config-dir/--port/--token-file/--log-*`；
  配置目录默认在 `~/.opencode/plugins-cache/@xiaoqiong0v0/opencode-termx/termx-service/config`。
- 若设置 `service.endpoint`（环回 `host:port`）则直接连接、不自动启动；`service.autostart=false` 时只复用已运行实例。
- 常用环境覆盖：`TERMX_CONFIG_DIR`、`TERMX_ENDPOINT`、`TERMX_TOKEN`、`TERMX_TOOL_LANG`（en/zh）。
- `exec.timeoutMs`（默认 `5000`）控制 `exec` 默认同步等待上限。
- Web：当前 service 无 Web 网关，`web.*` 配置仅保留占位，后续里程碑实现。
- opencode 会自动安装插件依赖（`.opencode/node_modules`）。

## 工具

只暴露 `termx_cli`，`args` 为完整命令行字符串。执行 `termx_cli help` 获得完整用法（en/zh 跟随 `toolLang`）。

常用子命令：

- `local ["<cmd>"]`：创建常驻终端（`--name` 新建路径段，默认 `default`；`-s/--session` 定位已有会话）。
- `exec "<command>" [--async] [--timeout ms] [--base64 | --file PATH]`：仅 injected（`--runtime` 创建）；有界等待命令记录，native 返回 `unsupported_in_native`（改用 `run`）。
- `run "<cmd>"`：一次性 native 执行；返回真实 `exit_code`/`signal`、stdout/stderr（各 64 KiB，超限 `truncated`）与 `timed_out`。
- `read [-s <id|path>] [-n/--lines N | --diff | --grep PATTERN [--nth N] [--only-matches]] [--delay ms] [--lag ms] [--text]`：默认最后 100 行；`--diff` 用连接级游标；`--grep` 一次性检索。
- `transcript [-s <id|path>] [--limit N] [--json]`：命令记录（仅 injected）。
- `send "<text>" [--enter] [--base64 | --file PATH]` / `status` / `list` / `attach` / `detach` / `claim` / `release` / `terminate` / `prune` / `resize` / `signal`：管理与写入终端。
- `exec`/`transcript` 仅 injected；`native` 明确报错，不静默降级。
- `ssh` / `docker` 当前未实现。

### 载荷来源（exec / send）

三种来源互斥：内联文本（默认）、`--base64 <b64>`、`--file <path>`。

- `--base64` 允许参数里带空白/换行（先压紧再校验），只接受标准字母表且长度是 4 的倍数。
- `--file` 读**插件进程本机**的 UTF-8 文件（不是远端文件）；`~`、`~/`、`~\` 展开为 home，相对路径按插件 cwd 解析。
- 两者都严格解码：剥掉一个前导 UTF-8 BOM；非法 UTF-8 或含 NUL（多为 UTF-16/二进制）直接报错，不静默发送。
- `exec` 对 base64/file 载荷做 CRLF→LF 并去掉外沿空白（内部换行保留）；`send` 按解码后的文本原样写入（不解释转义、不归一换行）。
- 空载荷沿用“缺少命令/文本”错误；回执与错误只给来源/长度/路径，不回显载荷内容。

分词规则与旧 `term_cli` 一致：支持单/双引号与空引号，未闭合引号直接报错。

## 日志

插件使用 `@xiaoqiong0v0/opencode-plugin-logger`；日志开关见 `~/.config/opencode/plugin-logger.jsonc` 的 `enabled`（默认关闭），并透传给 service。

service 文件日志默认写到 `~/.opencode/plugins-cache/@xiaoqiong0v0/opencode-termx/termx-service/service-YYYY-MM-DD.log`，保留天数由配置 `log.maxDays`（默认 7）控制。

## 安全

- 只连接本机 `127.0.0.1` 的 service；token 从配置目录读取，不打印。
- 不记录终端原始输入/输出；错误日志不含密码/口令。
