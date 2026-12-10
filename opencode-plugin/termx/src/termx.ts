// opencode 项目内插件：把 termx-service 的 RPC 暴露为单工具 `termx_cli`。
//
// 工具只接受完整命令行字符串；子命令解析与 RPC 映射见 `cli.ts`。
// 配置在插件初始化时读取（仅本地文件，不阻塞）；service.autostart=true 时
// 后台预热 service（不 await），已有手动启动的 service 会直接复用。

import { tool } from "@opencode-ai/plugin";
import type { Plugin, PluginModule } from "@opencode-ai/plugin";
import createLogger from "@xiaoqiong0v0/opencode-plugin-logger";
import { handleCliCommand } from "./cli.js";
import type { CliDeps } from "./cli.js";
import { loadConfig } from "./config.js";
import type { TermxConfig } from "./config.js";
import { createI18n } from "./i18n.js";
import type { Translator } from "./i18n.js";
import { ensureConnection } from "./service.js";
import type { TermxConnection } from "./service.js";
import { closeAllClients, getClient } from "./termx-rpc.mjs";
import type { TermxClient } from "./termx-rpc.mjs";

const z = tool.schema;
const log = createLogger("opencode-termx");

/** 连接管理器：启动时预热 service，首次工具调用复用同一 Promise。 */
interface ConnectionManager {
  /** 后台预启动/探测 service；不阻塞插件加载。 */
  warmup(): void;
  /** 取指定 opencode 会话的连接（连接只作传输通道，不携带身份）。 */
  client(opencodeSessionId: string): Promise<TermxClient>;
}

/** 创建连接管理器；`warmup` 与首次 `client` 共用同一启动 Promise。 */
function createConnection(config: TermxConfig): ConnectionManager {
  let pending: Promise<TermxConnection> | null = null;

  const resolve = (): Promise<TermxConnection> => {
    if (!pending) {
      pending = ensureConnection(config).catch((error: unknown) => {
        pending = null;
        throw error;
      });
    }
    return pending;
  };

  return {
    warmup(): void {
      // 启动慢/失败都不阻塞插件加载；首次工具调用会重试。
      void resolve().catch((error: unknown) => {
        log.warn(
          "termx-service 后台预热失败（首次工具调用会重试）",
          error instanceof Error ? error.message : String(error),
        );
      });
    },
    async client(opencodeSessionId: string): Promise<TermxClient> {
      const connection = await resolve();
      try {
        return await getClient({ ...connection, opencodeSessionId });
      } catch {
        // 服务可能已重启（端口/token 变化）；重新解析后再试一次。
        pending = null;
        return getClient({ ...(await resolve()), opencodeSessionId });
      }
    },
  };
}

const server: Plugin = async () => {
  log.loaded();
  // 只读本地配置（同步、极小），不在这里连接或启动 service。
  const config = loadConfig();
  const t: Translator = createI18n(config.toolLang);
  const connection = createConnection(config);
  // 插件初始化即后台启动 service，不阻塞 opencode；已有实例会被 probe 复用。
  if (config.service.autostart) connection.warmup();

  const deps: CliDeps = {
    t,
    exec: config.exec,
    async client(ctx): Promise<TermxClient> {
      return connection.client(ctx.sessionID || "default");
    },
  };

  return {
    async dispose() {
      // 连接只是传输通道；关闭不影响终端会话（存活由 service 管理）。
      closeAllClients();
    },
    tool: {
      // 单工具 CLI：`args` 是完整命令行字符串（如 `local "bash" --name dev`）。
      termx_cli: tool({
        description: t("tool.cli.desc"),
        args: {
          args: z.string().optional().describe(t("tool.cli.desc")),
        },
        async execute(args, ctx) {
          return handleCliCommand(args.args ?? "help", ctx, deps);
        },
      }),
    },
  };
};

const plugin: PluginModule = { id: "termx", server };
export default plugin;
