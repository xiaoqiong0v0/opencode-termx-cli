# termx 文档索引

## 规格

- [PROTOCOL](specs/PROTOCOL.md)：**协议（设计冻结；M1 已实现 native manager 主体）**——术语、状态、事件、RPC、错误码与协议的权威定义。
- [CONFIG](specs/CONFIG.md)：服务、插件、远端注入与运行时配置。
- [ASYNC](specs/ASYNC.md)：异步/并发交互点与顺序契约清单。

## 设计

- [ARCHITECTURE](design/ARCHITECTURE.md)：分层、状态机、依赖方向与质量门禁。
- [SESSION_TREE](design/SESSION_TREE.md)：会话树、嵌套终端（relay）、层级/资源可见与逐层警告（已确认，已并入 PROTOCOL）。
- [MODES](design/MODES.md)：原生（raw，只输入/读取，不判断）与注入（structured，事件驱动）两种模式契约。
- [FRAMEWORK_REDESIGN](design/FRAMEWORK_REDESIGN.md)：Runtime、分发、协议演进方案。
- [ADAPTER](design/ADAPTER.md)：opencode 工具到 RPC 的映射与事件通知。
- [HOST_OUTPUT_EVENTS](design/HOST_OUTPUT_EVENTS.md)：pwsh 宿主 O 输出事件、PTY 显示分流与模型输出。
- [OUTPUT_PRECISION](design/OUTPUT_PRECISION.md)：命令级输出精准化（设计，待实现）——`O`/`pty_window` 来源与 `source` 可信度、`sync` 双向屏障、`C`/`D` 两侧 drain、退出完整性、后台隔离与降级标记。

## 过程

- [STATUS](process/STATUS.md)：完美判定标准、能力矩阵（完美/部分/缺口）与 `termx-pwsh` 专项分析。
- [REQUIREMENTS](process/REQUIREMENTS.md)：目标、范围、验收标准。
- [DEV_PLAN](process/DEV_PLAN.md)：技术选型、里程碑与测试策略。

## 参考

- [REFERENCE_AND_PITFALLS](reference/REFERENCE_AND_PITFALLS.md)：旧实现参考、已知坑与设计约束。
- [ADR](adr/README.md)：架构决策记录。
