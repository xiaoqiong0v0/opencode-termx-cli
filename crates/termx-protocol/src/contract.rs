//! 不版本化的线协议契约类型，严格对齐 `docs/specs/PROTOCOL.md`。
//!
//! 本模块只定义「契约」：常量、对象、事件、请求/响应信封、方法参数与结果，
//! 以及少量纯函数校验；不含 OS 依赖、不承载 service/core/cli 行为。
//! 命名不带版本后缀，使用方以 `contract::Session`、`contract::CreateParams`
//! 等路径引用。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 主协议标识，对应 `hello.proto`。
pub const PROTOCOL_VERSION: &str = "termx/1";

/// helper 协议标识，对应 helper `hello.proto`。
pub const HELPER_PROTOCOL_VERSION: &str = "termx-helper/1";

/// 会话树默认最大深度。
pub const MAX_DEPTH: u32 = 8;

/// manager 默认最大会话数。
pub const MAX_SESSIONS: u32 = 64;

/// 默认最大进程数。
pub const MAX_PROCESSES: u32 = 256;

/// 默认子树 RSS 上限（2 GiB）。
pub const MAX_SUBTREE_RSS_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 默认最大文件描述符数。
pub const MAX_FDS: u32 = 4096;

/// 每个父会话默认并发一次性子会话（`session.run`）上限。
pub const MAX_ONESHOT_CHILDREN: u32 = 3;

/// `session.run` 的 `timeout` 缺省值（ms）。
pub const RUN_TIMEOUT_DEFAULT_MS: u64 = 120_000;

/// `session.run` 的 `timeout` 上限（ms）。
pub const RUN_TIMEOUT_MAX_MS: u64 = 900_000;

/// `session.read` 的 `delay` / `lag` 上限（ms）。
pub const READ_MAX_WAIT_MS: u64 = 900_000;

/// 每会话 raw 环形缓冲默认字节数（4 MiB）。
pub const READ_BUFFER_BYTES: u64 = 4 * 1024 * 1024;

/// `session.read` 的 `lines` 缺省值。
pub const READ_DEFAULT_LINES: u32 = 100;

/// `session.run` 中 `stdout` / `stderr` 各自的输出上限（64 KiB）。
pub const RUN_OUTPUT_LIMIT_BYTES: u64 = 65_536;

/// 会话生命周期状态（`Session.state`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// 已创建、尚未就绪。
    Created,
    /// 运行中。
    Running,
    /// 疑似等待输入（仅 injected）。
    WaitingInput,
    /// 自然退出（终态）。
    Exited,
    /// 被信号/控制中断（终态）。
    Interrupted,
    /// 失败（终态）。
    Error,
}

/// `created` 期间的阶段；就绪后为 `null`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    /// 注入产物投递中。
    Artifact,
    /// 进程启动中。
    Spawn,
}

/// 注入产物来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSource {
    /// 本地目录中已有产物。
    Local,
    /// 经 SSH 上传。
    Upload,
    /// 来自内容寻址缓存。
    Cache,
}

/// 警告级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// 提示。
    Info,
    /// 警告。
    Warn,
    /// 阻断。
    Block,
}

/// 输入 lease 变更动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseAction {
    /// 取得 lease。
    Acquired,
    /// 主动释放。
    Released,
    /// 被抢占/撤销。
    Revoked,
}

/// `session.attach` 的视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachView {
    /// 事件流（模型/CLI）。
    Events,
    /// 屏幕快照（UI）。
    Screen,
}

/// 注入运行时的描述；`id` 非空即 injected。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntime {
    /// 运行时标识；`None` 为 native。
    #[serde(default)]
    pub id: Option<String>,
    /// 产物版本。
    #[serde(default)]
    pub version: Option<String>,
    /// 产物内容哈希。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 产物来源。
    pub source: RuntimeSource,
}

/// 资源计数（子树聚合 + 自身口径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    /// 是否持有 PTY。
    pub pty: bool,
    /// 进程数。
    pub processes: u32,
    /// 常驻内存字节数。
    pub rss_bytes: u64,
    /// 文件描述符数。
    pub fds: u32,
    /// 子会话数。
    pub children: u32,
}

/// 统一警告对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Warning {
    /// 警告码。
    pub code: String,
    /// 级别。
    pub severity: Severity,
    /// 关联会话。
    pub session_id: String,
    /// 会话深度。
    pub depth: u32,
    /// 指标快照。
    #[serde(default)]
    pub metrics: serde_json::Value,
    /// 可读说明。
    pub message: String,
}

/// 会话对象（唯一对外主键为 `session_id`；`path` 为不可变别名）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// 会话主键。
    pub session_id: String,
    /// 父会话 id；根会话为 `None`。
    #[serde(default)]
    pub parent: Option<String>,
    /// 树深度，根为 0。
    pub depth: u32,
    /// 全局唯一且不可变的路径别名。
    pub path: String,
    /// 生命周期状态。
    pub state: SessionState,
    /// 创建阶段；就绪后为 `None`。
    #[serde(default)]
    pub phase: Option<SessionPhase>,
    /// `true` = PTY；`false` = 管道。
    pub tty: bool,
    /// 运行时信息。
    pub runtime: SessionRuntime,
    /// 资源计数。
    pub resources: Resources,
    /// 创建时间（RFC3339 UTC）。
    pub created_at: String,
    /// 最近活动时间（RFC3339 UTC）。
    pub last_activity_at: String,
    /// 创建/查询响应必带的警告列表。
    #[serde(default)]
    pub warnings: Vec<Warning>,
}

/// 限额配置（字段名与 `PROTOCOL.md` §5.3 一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// 最大深度。
    pub max_depth: u32,
    /// 最大会话数。
    pub max_sessions: u32,
    /// 最大进程数。
    pub max_processes: u32,
    /// 最大子树 RSS 字节数（wire 名为 `max_subtree_rss`）。
    #[serde(rename = "max_subtree_rss")]
    pub max_subtree_rss_bytes: u64,
    /// 最大文件描述符数。
    pub max_fds: u32,
    /// 每个父会话的并发一次性子会话上限（wire 名为 `maxOneshotChildren`）。
    #[serde(rename = "maxOneshotChildren")]
    pub max_oneshot_children: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: MAX_DEPTH,
            max_sessions: MAX_SESSIONS,
            max_processes: MAX_PROCESSES,
            max_subtree_rss_bytes: MAX_SUBTREE_RSS_BYTES,
            max_fds: MAX_FDS,
            max_oneshot_children: MAX_ONESHOT_CHILDREN,
        }
    }
}

/// 会话定位器：`session_id` 或 `path`，同给时 id 优先。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRef {
    /// 会话主键。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// 路径别名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl SessionRef {
    /// 两个字段都缺省时返回 `true`。
    pub fn is_empty(&self) -> bool {
        self.session_id.is_none() && self.path.is_none()
    }

    /// 按 id 优先返回定位串；不做存在性解析，也不做 trim。
    pub fn id_first(&self) -> Option<&str> {
        self.session_id.as_deref().or(self.path.as_deref())
    }
}

/// 屏幕快照（M1 占位：`content` 可空）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// 列数。
    pub cols: u16,
    /// 行数。
    pub rows: u16,
    /// 快照对应的事件位置。
    pub seq: u64,
    /// 快照内容；M1 可为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// 请求信封。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// 客户端生成、同连接内唯一。
    pub id: String,
    /// RPC 方法名。
    pub method: String,
    /// 方法参数；形状由方法决定。
    #[serde(default)]
    pub params: serde_json::Value,
}

/// 响应信封。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// 与请求 `id` 配对；连接级错误为空串。
    pub id: String,
    /// 是否成功。
    pub ok: bool,
    /// 成功结果。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// 失败错误。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProtocolError>,
}

/// 协议错误对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProtocolError {
    /// 错误码。
    pub code: ErrorCode,
    /// 可读说明。
    pub message: String,
    /// 是否可重试（与 `PROTOCOL.md` §14 一致）。
    pub retryable: bool,
    /// 关联会话（如可归属）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// `consent_required` 等场景的注入清单。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injection: Option<Box<serde_json::Value>>,
    /// `host_key_*` 场景的主机密钥信息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<Box<serde_json::Value>>,
}

/// 全量错误码，严格对齐 `PROTOCOL.md` §14。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// token 错误。
    AuthFailed,
    /// 协议/产物版本不匹配。
    VersionMismatch,
    /// 参数/帧非法（含 delay/lag 越界）。
    BadRequest,
    /// 会话不存在/已清理。
    NotFound,
    /// 对终态会话做写操作。
    AlreadyTerminal,
    /// 同名已存在且未带 `force`。
    SessionExists,
    /// 非 lease owner / 权限不足。
    PermissionDenied,
    /// 超过会话/缓冲/队列上限。
    LimitExceeded,
    /// 进程创建失败。
    SpawnFailed,
    /// PTY / ConPTY 创建失败。
    PtyFailed,
    /// SSH 连接失败。
    SshConnectFailed,
    /// 未知主机密钥。
    HostKeyUnknown,
    /// 主机密钥与 known_hosts 不一致。
    HostKeyChanged,
    /// helper 握手/启动失败。
    HelperFailed,
    /// 帧/状态机违例。
    ProtocolError,
    /// 注入需要用户授权。
    ConsentRequired,
    /// 服务崩溃/重启（客户端合成）。
    ServiceLost,
    /// 未分类。
    Internal,
    /// 原生模式调用命令级能力。
    UnsupportedInNative,
    /// 超过深度硬上限且未授权。
    DepthBlocked,
    /// 超过资源硬上限。
    ResourceBlocked,
    /// 注入产物不可用（架构/权限/只读）。
    RuntimeUnavailable,
    /// 用户/策略明确拒绝注入（终态）。
    InjectionDenied,
    /// 投递/校验失败。
    InjectionFailed,
}

impl ErrorCode {
    /// 返回该错误码是否可重试，取值与 `PROTOCOL.md` §14 表一致。
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::LimitExceeded
                | Self::SshConnectFailed
                | Self::HelperFailed
                | Self::ConsentRequired
                | Self::ServiceLost
                | Self::Internal
        )
    }
}

/// 通用事件信封；`type` 与载荷由 [`EventKind`] 扁平展开。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// 事件所属会话。
    pub session_id: String,
    /// 会话内单调递增序号。
    pub seq: u64,
    /// RFC3339 UTC 时间戳。
    pub ts: String,
    /// 事件类型与载荷（`type` 标签）。
    #[serde(flatten)]
    pub kind: EventKind,
}

/// 事件类型与载荷，`type` 取值与 `PROTOCOL.md` §9 一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    /// session 已创建（含 warnings）。
    #[serde(rename = "session.created")]
    SessionCreated {
        /// 新建会话对象。
        session: Session,
    },
    /// 进程已创建；M1 不强制 `pid`。
    #[serde(rename = "session.started")]
    SessionStarted {},
    /// 输出增量（base64 原始字节）。
    Output {
        /// base64 编码的输出字节。
        data: String,
    },
    /// 自然退出（终态）。
    Exited {
        /// 真实退出码。
        exit_code: i32,
    },
    /// 被信号/控制中断（终态）。
    Interrupted {
        /// 信号名；未知映射 `"UNKNOWN"`。
        signal: String,
        /// 来源，如 `control-c` / `signal` / `timeout` / `terminate`。
        source: String,
    },
    /// 失败终态。
    Error {
        /// 错误码。
        code: ErrorCode,
        /// 可读说明。
        message: String,
    },
    /// 疑似等待输入（仅 injected；类型层保留）。
    WaitingInput {
        /// 置信度（`low` / `medium` / `high`）。
        confidence: String,
        /// 判定依据，原样透传。
        reason: String,
    },
    /// 前台交互对象进入/切换/退出（仅 injected）。
    InteractiveChanged {
        /// 是否进入交互。
        active: bool,
        /// 交互对象 pid。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        /// 交互对象进程组。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pgid: Option<u32>,
        /// 交互对象命令。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
    },
    /// 输入 lease 变更。
    LeaseChanged {
        /// 变更动作。
        action: LeaseAction,
        /// 新 owner。
        owner: String,
        /// 原 owner。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_owner: Option<String>,
    },
    /// 新增层级警告（每多一层必发）。
    DepthWarning {
        /// 警告码。
        code: String,
        /// 级别。
        severity: Severity,
        /// 会话深度。
        depth: u32,
        /// 可读说明。
        message: String,
    },
    /// 资源软阈值警告。
    ResourceWarning {
        /// 警告码。
        code: String,
        /// 级别。
        severity: Severity,
        /// 指标快照。
        #[serde(default)]
        metrics: serde_json::Value,
        /// 可读说明。
        message: String,
    },
    /// 超硬上限被阻断。
    #[serde(rename = "session.blocked")]
    SessionBlocked {
        /// 阻断错误码（`depth_blocked` / `resource_blocked`）。
        code: ErrorCode,
        /// 阻断原因。
        reason: String,
        /// 当前限额。
        limits: Limits,
    },
    /// 背压丢弃最旧输出。
    OutputDropped {
        /// 起始序号。
        from_seq: u64,
        /// 结束序号。
        to_seq: u64,
        /// 丢弃字节数。
        bytes: u64,
    },
}

/// `hello` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    /// 主协议标识，须为 [`PROTOCOL_VERSION`]。
    pub proto: String,
    /// manager token。
    pub token: String,
    /// 客户端名称。
    pub client: String,
}

/// `hello` 结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    /// 服务端协议标识。
    pub proto: String,
    /// 服务端版本信息。
    pub server: String,
    /// 能力列表（如 `shell_events`）。
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// `session.create` 参数。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateParams {
    /// 父会话定位；`None` 为根会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionRef>,
    /// I/O 形态；缺省为 `true`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<bool>,
    /// 非空即 injected（需授权且 `tty=true`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    /// 可执行文件；缺省走平台默认 shell。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    /// 参数列表。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// 工作目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 环境变量。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    /// SSH 连接参数（类型层占位）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<serde_json::Value>,
    /// docker 连接参数（类型层占位）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<serde_json::Value>,
    /// 新会话路径段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 同名冲突时先终止旧会话再新建。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    /// 空闲超时（ms），缺省 0（永不）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<u64>,
    /// PTY 列数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    /// PTY 行数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    /// 解除当次深度硬上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_depth: Option<bool>,
    /// 解除当次资源硬上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_resource: Option<bool>,
    /// 当次授权写入注入目标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_injection: Option<bool>,
}

impl CreateParams {
    /// 校验值域：`runtime_id` 存在时 `tty` 不得显式为 `false`。
    ///
    /// 授权与产物存在性由 service 判定，不在此处。
    pub fn validate(&self) -> Result<(), String> {
        let injected = self
            .runtime_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        if injected && self.tty == Some(false) {
            return Err(
                "runtime_id 存在时 tty 不能为 false（runtime 仅支持 PTY） / \
                 tty must not be false when runtime_id is set (runtime is PTY-only)"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// `tty` 实际生效值（缺省 `true`）。
    pub fn effective_tty(&self) -> bool {
        self.tty.unwrap_or(true)
    }
}

/// `session.create` 结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateResult {
    /// 新建会话。
    pub session: Session,
    /// 创建过程中的警告。
    #[serde(default)]
    pub warnings: Vec<Warning>,
}

/// `session.run` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunParams {
    /// 父会话定位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionRef>,
    /// I/O 形态；缺省为 `false`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<bool>,
    /// 要执行的程序。
    pub cmd: String,
    /// 程序参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// 工作目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 环境变量。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    /// 超时（ms）；缺省 [`RUN_TIMEOUT_DEFAULT_MS`]，禁止 0。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// 结束后保留会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<bool>,
}

impl RunParams {
    /// 校验 `timeout`：缺省合法；禁止 `0`；上限 [`RUN_TIMEOUT_MAX_MS`]。
    pub fn validate(&self) -> Result<(), String> {
        match self.timeout {
            Some(0) => {
                Err("timeout 不能为 0（单位 ms） / timeout must not be 0 (unit ms)".to_string())
            }
            Some(ms) if ms > RUN_TIMEOUT_MAX_MS => Err(format!(
                "timeout 超出上限 {RUN_TIMEOUT_MAX_MS} ms: {ms} / \
                 timeout exceeds limit {RUN_TIMEOUT_MAX_MS} ms: {ms}"
            )),
            _ => Ok(()),
        }
    }

    /// `timeout` 实际生效值（缺省 [`RUN_TIMEOUT_DEFAULT_MS`]）。
    pub fn effective_timeout(&self) -> u64 {
        self.timeout.unwrap_or(RUN_TIMEOUT_DEFAULT_MS)
    }
}

/// `session.run` 结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    /// 标准输出（base64）。
    pub stdout: String,
    /// 标准错误（base64）。
    pub stderr: String,
    /// 真实退出码；被信号终止时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 终止信号名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    /// 是否超时。
    pub timed_out: bool,
    /// 输出是否被截断（保留前段）。
    pub truncated: bool,
    /// `keep=true` 时保留的会话 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// `session.tree` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeParams {
    /// 按状态过滤；缺省为全部。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub states: Option<Vec<SessionState>>,
}

/// `session.tree` 结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeResult {
    /// 会话列表。
    pub sessions: Vec<Session>,
    /// 当前限额。
    pub limits: Limits,
}

/// `session.prune` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneParams {
    /// 按状态过滤；缺省为终态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub states: Option<Vec<SessionState>>,
    /// 仅清理不活跃超过该毫秒数的会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_than: Option<u64>,
}

/// `session.prune` 结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneResult {
    /// 清理数量。
    pub pruned: u64,
}

/// `session.status` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
}

/// `session.resources` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcesParams {
    /// 目标会话；缺省为 manager 级汇总。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 是否返回子树聚合。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtree: Option<bool>,
}

/// `session.resources` 结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcesResult {
    /// 资源计数。
    pub resources: Resources,
    /// 当前限额。
    pub limits: Limits,
}

/// `session.attach` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 视图；缺省由客户端语义决定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<AttachView>,
    /// 要求回放的起点；缺省不回放。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
}

/// `session.attach` 结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachResult {
    /// 会话对象。
    pub session: Session,
    /// 当前事件基线。
    pub seq: u64,
    /// 当前输出游标。
    pub cursor: u64,
    /// 屏幕快照（`view="screen"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
}

/// `session.detach` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
}

/// `session.claim` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 抢占已有 lease。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

/// `session.release` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
}

/// 仅返回 `{ ok }` 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleResult {
    /// 操作是否成功。
    pub ok: bool,
}

/// `session.send` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// base64 原始字节；与 `text` 二选一，同传取 `data`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// UTF-8 文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 追加换行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enter: Option<bool>,
}

/// `session.read` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 最后 N 行；缺省 [`READ_DEFAULT_LINES`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
    /// 按游标增量读取。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<bool>,
    /// 一次性检索保留输出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grep: Option<String>,
    /// 取第 N 个匹配（配合 `grep`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<i64>,
    /// 仅返回匹配行（配合 `grep`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_matches: Option<bool>,
    /// 读取前等待（ms），范围 `0..=READ_MAX_WAIT_MS`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<u64>,
    /// 条件满足后再等待（ms），范围 `0..=READ_MAX_WAIT_MS`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lag: Option<u64>,
    /// 剥离 ANSI 后返回文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<bool>,
}

impl ReadParams {
    /// 校验互斥与值域：
    ///
    /// - `lines` / `diff` / `grep` 三种模式互斥（`diff=false` 不算选择 diff）；
    /// - `delay` / `lag` 必须在 `0..=READ_MAX_WAIT_MS`；
    /// - `nth` / `only_matches` 只能与 `grep` 同时使用。
    pub fn validate(&self) -> Result<(), String> {
        let modes = [
            self.lines.is_some(),
            self.diff == Some(true),
            self.grep.is_some(),
        ]
        .into_iter()
        .filter(|selected| *selected)
        .count();
        if modes > 1 {
            return Err("lines/diff/grep 互斥：只能指定一种读取模式 / \
                 lines/diff/grep are mutually exclusive: pick one read mode"
                .to_string());
        }
        for (name, value) in [("delay", self.delay), ("lag", self.lag)] {
            if let Some(ms) = value {
                if ms > READ_MAX_WAIT_MS {
                    return Err(format!(
                        "{name} 超出范围 0..={READ_MAX_WAIT_MS} ms: {ms} / \
                         {name} out of range 0..={READ_MAX_WAIT_MS} ms: {ms}"
                    ));
                }
            }
        }
        if self.grep.is_none() {
            if self.nth.is_some() {
                return Err("nth 只能与 grep 同时使用 / nth can only be used with grep".to_string());
            }
            if self.only_matches.is_some() {
                return Err(
                    "only_matches 只能与 grep 同时使用 / only_matches can only be used with grep"
                        .to_string(),
                );
            }
        }
        Ok(())
    }

    /// `lines` 实际生效值（缺省 [`READ_DEFAULT_LINES`]）。
    pub fn effective_lines(&self) -> u32 {
        self.lines.unwrap_or(READ_DEFAULT_LINES)
    }
}

/// `session.read` 结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    /// 输出内容；默认 base64。
    pub data: String,
    /// 编码标识。
    pub encoding: String,
    /// 本次读取后的输出游标。
    pub cursor: u64,
    /// `lag` 条件等待结果；其余情况缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    /// 是否发生缓冲覆盖。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<bool>,
    /// 被覆盖的游标区间（闭区间）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_range: Option<DroppedRange>,
}

/// 被覆盖的游标闭区间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedRange {
    /// 起始游标。
    pub from_cursor: u64,
    /// 结束游标。
    pub to_cursor: u64,
}

/// `session.resize` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizeParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 列数。
    pub cols: u16,
    /// 行数。
    pub rows: u16,
}

/// `session.signal` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 信号名。
    pub signal: String,
}

/// `session.terminate` 参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminateParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 同时终止子树。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtree: Option<bool>,
}

/// `session.exec` 参数（仅 injected）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 要执行的命令文本。
    pub command: String,
    /// 有界等待超时（ms）；`0..=900000`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

/// `session.exec` 结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    /// 命令记录 id。
    pub command_id: String,
    /// `running` / `done` / `error` / `interrupted`。
    pub status: String,
    /// 清洗后的输出。
    pub output: String,
    /// 真实退出码；不得伪造。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 记录是否可能缺失。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<bool>,
    /// 命令输出是否包含 host 交互 Prompt 标记（`O` 帧 `interactive=true`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
    /// 是否等待超时（此时 `status=running`）。
    pub timed_out: bool,
}

/// `session.transcript` 参数（仅 injected）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptParams {
    /// 目标会话。
    #[serde(flatten)]
    pub target: SessionRef,
    /// 最近 N 条记录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// 只取指定命令记录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
}

/// 单条命令记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRecord {
    /// 记录 id。
    pub command_id: String,
    /// 命令文本。
    pub command: String,
    /// 开始时间（RFC3339 UTC）。
    pub started_at: String,
    /// 结束时间；仍在运行时缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// `running` / `done` / `error` / `interrupted`。
    pub status: String,
    /// 清洗后的输出。
    pub output: String,
    /// 真实退出码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 事件来源。
    pub source: String,
    /// 记录是否可能缺失。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<bool>,
    /// host 交互 Prompt 写入过输出时为 `true`；未出现时缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
}

/// `session.transcript` 结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptResult {
    /// 命令记录列表。
    #[serde(default)]
    pub commands: Vec<CommandRecord>,
}

/// `runtime.list` 的单项。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    /// 运行时标识。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 版本。
    pub version: String,
    /// 平台。
    pub platform: String,
    /// 架构。
    pub arch: String,
    /// 当前是否可用。
    pub available: bool,
}

/// `runtime.list` 结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeListResult {
    /// 当前平台兼容的运行时。
    #[serde(default)]
    pub runtimes: Vec<RuntimeInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_session() -> Session {
        Session {
            session_id: "01J00000000000000000000000".to_string(),
            parent: None,
            depth: 0,
            path: "work".to_string(),
            state: SessionState::Running,
            phase: None,
            tty: true,
            runtime: SessionRuntime {
                id: None,
                version: None,
                sha256: None,
                source: RuntimeSource::Local,
            },
            resources: Resources {
                pty: true,
                processes: 3,
                rss_bytes: 12_345_678,
                fds: 12,
                children: 0,
            },
            created_at: "2026-11-02T09:00:00.000Z".to_string(),
            last_activity_at: "2026-11-02T09:00:01.000Z".to_string(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn session_roundtrip_keeps_null_fields() {
        let session = sample_session();
        let text = serde_json::to_string(&session).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("parent").is_some());
        assert!(value["parent"].is_null());
        assert!(value["phase"].is_null());
        assert!(value["runtime"]["id"].is_null());
        assert_eq!(value["state"], json!("running"));
        let back: Session = serde_json::from_str(&text).unwrap();
        assert_eq!(back, session);
    }

    #[test]
    fn warning_roundtrip() {
        let warning = Warning {
            code: "depth_warning".to_string(),
            severity: Severity::Warn,
            session_id: "01J1".to_string(),
            depth: 2,
            metrics: json!({ "rss_bytes": 0 }),
            message: "depth 2".to_string(),
        };
        let text = serde_json::to_string(&warning).unwrap();
        let back: Warning = serde_json::from_str(&text).unwrap();
        assert_eq!(back, warning);
        assert_eq!(
            serde_json::to_value(&warning).unwrap()["severity"],
            json!("warn")
        );
    }

    #[test]
    fn event_json_has_type_tag_and_envelope_session_id() {
        let event = Event {
            session_id: "01J1".to_string(),
            seq: 42,
            ts: "2026-11-02T09:00:00.000Z".to_string(),
            kind: EventKind::Output {
                data: "aGVsbG8=".to_string(),
            },
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], json!("output"));
        assert_eq!(value["session_id"], json!("01J1"));
        assert_eq!(value["seq"], json!(42));
        assert_eq!(value["data"], json!("aGVsbG8="));
        assert!(value.get("kind").is_none());
    }

    #[test]
    fn event_roundtrip() {
        let event = Event {
            session_id: "01J1".to_string(),
            seq: 7,
            ts: "2026-11-02T09:00:00.000Z".to_string(),
            kind: EventKind::Exited { exit_code: 1 },
        };
        let text = serde_json::to_string(&event).unwrap();
        let back: Event = serde_json::from_str(&text).unwrap();
        assert_eq!(back, event);
    }

    #[test]
    fn dotted_event_types_match_spec() {
        let created = Event {
            session_id: "01J1".to_string(),
            seq: 1,
            ts: "t".to_string(),
            kind: EventKind::SessionCreated {
                session: sample_session(),
            },
        };
        let value = serde_json::to_value(&created).unwrap();
        assert_eq!(value["type"], json!("session.created"));
        assert_eq!(
            value["session"]["session_id"],
            json!("01J00000000000000000000000")
        );

        let started = Event {
            session_id: "01J1".to_string(),
            seq: 2,
            ts: "t".to_string(),
            kind: EventKind::SessionStarted {},
        };
        assert_eq!(
            serde_json::to_value(&started).unwrap()["type"],
            json!("session.started")
        );

        let blocked = Event {
            session_id: "01J1".to_string(),
            seq: 3,
            ts: "t".to_string(),
            kind: EventKind::SessionBlocked {
                code: ErrorCode::DepthBlocked,
                reason: "too deep".to_string(),
                limits: Limits::default(),
            },
        };
        let value = serde_json::to_value(&blocked).unwrap();
        assert_eq!(value["type"], json!("session.blocked"));
        assert_eq!(value["code"], json!("depth_blocked"));
        assert_eq!(value["limits"]["maxOneshotChildren"], json!(3));
    }

    #[test]
    fn session_ref_prefers_id_and_reports_empty() {
        let both = SessionRef {
            session_id: Some("01J1".to_string()),
            path: Some("work".to_string()),
        };
        assert_eq!(both.id_first(), Some("01J1"));
        assert!(!both.is_empty());

        let path_only = SessionRef {
            session_id: None,
            path: Some("work".to_string()),
        };
        assert_eq!(path_only.id_first(), Some("work"));

        let empty = SessionRef::default();
        assert!(empty.is_empty());
        assert_eq!(empty.id_first(), None);
    }

    #[test]
    fn error_code_retryable_table_and_wire_names() {
        let retryable = [
            ErrorCode::LimitExceeded,
            ErrorCode::SshConnectFailed,
            ErrorCode::HelperFailed,
            ErrorCode::ConsentRequired,
            ErrorCode::ServiceLost,
            ErrorCode::Internal,
        ];
        let non_retryable = [
            ErrorCode::AuthFailed,
            ErrorCode::VersionMismatch,
            ErrorCode::BadRequest,
            ErrorCode::NotFound,
            ErrorCode::AlreadyTerminal,
            ErrorCode::SessionExists,
            ErrorCode::PermissionDenied,
            ErrorCode::SpawnFailed,
            ErrorCode::PtyFailed,
            ErrorCode::HostKeyUnknown,
            ErrorCode::HostKeyChanged,
            ErrorCode::ProtocolError,
            ErrorCode::UnsupportedInNative,
            ErrorCode::DepthBlocked,
            ErrorCode::ResourceBlocked,
            ErrorCode::RuntimeUnavailable,
            ErrorCode::InjectionDenied,
            ErrorCode::InjectionFailed,
        ];
        for code in retryable {
            assert!(code.is_retryable(), "{code:?} 应为可重试");
        }
        for code in non_retryable {
            assert!(!code.is_retryable(), "{code:?} 应为不可重试");
        }
        assert_eq!(
            serde_json::to_value(ErrorCode::UnsupportedInNative).unwrap(),
            json!("unsupported_in_native")
        );
        assert_eq!(
            serde_json::to_value(ErrorCode::InjectionDenied).unwrap(),
            json!("injection_denied")
        );
    }

    #[test]
    fn read_params_validate_modes_and_ranges() {
        let empty = ReadParams::default();
        assert!(empty.validate().is_ok());
        assert_eq!(empty.effective_lines(), 100);

        let both_lines_and_diff = ReadParams {
            lines: Some(10),
            diff: Some(true),
            ..ReadParams::default()
        };
        assert!(both_lines_and_diff.validate().is_err());

        let lines_and_grep = ReadParams {
            lines: Some(10),
            grep: Some("ERROR".to_string()),
            ..ReadParams::default()
        };
        assert!(lines_and_grep.validate().is_err());

        let diff_false_is_not_a_mode = ReadParams {
            lines: Some(10),
            diff: Some(false),
            ..ReadParams::default()
        };
        assert!(diff_false_is_not_a_mode.validate().is_ok());

        let delay_max = ReadParams {
            delay: Some(READ_MAX_WAIT_MS),
            ..ReadParams::default()
        };
        assert!(delay_max.validate().is_ok());

        let delay_over = ReadParams {
            delay: Some(READ_MAX_WAIT_MS + 1),
            ..ReadParams::default()
        };
        assert!(delay_over.validate().is_err());

        let lag_over = ReadParams {
            lag: Some(READ_MAX_WAIT_MS + 1),
            ..ReadParams::default()
        };
        assert!(lag_over.validate().is_err());

        let nth_without_grep = ReadParams {
            nth: Some(1),
            ..ReadParams::default()
        };
        assert!(nth_without_grep.validate().is_err());

        let only_matches_without_grep = ReadParams {
            only_matches: Some(true),
            ..ReadParams::default()
        };
        assert!(only_matches_without_grep.validate().is_err());

        let grep_with_nth = ReadParams {
            grep: Some("ERROR".to_string()),
            nth: Some(-1),
            only_matches: Some(true),
            ..ReadParams::default()
        };
        assert!(grep_with_nth.validate().is_ok());
    }

    #[test]
    fn read_params_roundtrip() {
        let params = ReadParams {
            target: SessionRef {
                session_id: None,
                path: Some("work".to_string()),
            },
            grep: Some("ERROR".to_string()),
            nth: Some(2),
            only_matches: Some(true),
            lag: Some(0),
            ..ReadParams::default()
        };
        let text = serde_json::to_string(&params).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["path"], json!("work"));
        assert!(value.get("session_id").is_none());
        assert!(value.get("lines").is_none());
        let back: ReadParams = serde_json::from_str(&text).unwrap();
        assert_eq!(back, params);
    }

    #[test]
    fn run_params_validate_timeout() {
        let default = RunParams {
            cmd: "echo".to_string(),
            ..RunParams::default()
        };
        assert!(default.validate().is_ok());
        assert_eq!(default.effective_timeout(), RUN_TIMEOUT_DEFAULT_MS);

        let zero = RunParams {
            timeout: Some(0),
            ..default.clone()
        };
        assert!(zero.validate().is_err());

        let upper = RunParams {
            timeout: Some(RUN_TIMEOUT_MAX_MS),
            ..default.clone()
        };
        assert!(upper.validate().is_ok());

        let over = RunParams {
            timeout: Some(RUN_TIMEOUT_MAX_MS + 1),
            ..default
        };
        assert!(over.validate().is_err());
    }

    #[test]
    fn run_params_roundtrip() {
        let params = RunParams {
            parent: Some(SessionRef {
                session_id: Some("01J1".to_string()),
                path: None,
            }),
            tty: Some(false),
            cmd: "git".to_string(),
            args: Some(vec!["status".to_string()]),
            env: Some(BTreeMap::from([("LANG".to_string(), "C".to_string())])),
            timeout: Some(30_000),
            keep: Some(true),
            ..RunParams::default()
        };
        let text = serde_json::to_string(&params).unwrap();
        let back: RunParams = serde_json::from_str(&text).unwrap();
        assert_eq!(back, params);
    }

    #[test]
    fn create_params_validate_runtime_requires_tty() {
        let injected_pipe = CreateParams {
            runtime_id: Some("termx-bash".to_string()),
            tty: Some(false),
            ..CreateParams::default()
        };
        assert!(injected_pipe.validate().is_err());

        let injected_default_tty = CreateParams {
            runtime_id: Some("termx-bash".to_string()),
            ..CreateParams::default()
        };
        assert!(injected_default_tty.validate().is_ok());
        assert!(injected_default_tty.effective_tty());

        let injected_tty = CreateParams {
            runtime_id: Some("termx-bash".to_string()),
            tty: Some(true),
            ..CreateParams::default()
        };
        assert!(injected_tty.validate().is_ok());

        let native_pipe = CreateParams {
            tty: Some(false),
            ..CreateParams::default()
        };
        assert!(native_pipe.validate().is_ok());
        assert!(!native_pipe.effective_tty());
    }

    #[test]
    fn limits_default_and_wire_name() {
        let limits = Limits::default();
        assert_eq!(limits.max_depth, MAX_DEPTH);
        assert_eq!(limits.max_sessions, MAX_SESSIONS);
        assert_eq!(limits.max_processes, MAX_PROCESSES);
        assert_eq!(limits.max_subtree_rss_bytes, MAX_SUBTREE_RSS_BYTES);
        assert_eq!(limits.max_fds, MAX_FDS);
        assert_eq!(limits.max_oneshot_children, MAX_ONESHOT_CHILDREN);
        assert_eq!(limits.max_depth, 8);
        assert_eq!(limits.max_sessions, 64);
        assert_eq!(limits.max_processes, 256);
        assert_eq!(limits.max_subtree_rss_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(limits.max_fds, 4096);
        assert_eq!(limits.max_oneshot_children, 3);

        let value = serde_json::to_value(&limits).unwrap();
        assert_eq!(value["maxOneshotChildren"], json!(3));
        assert!(value.get("max_oneshot_children").is_none());
        assert_eq!(value["max_subtree_rss"], json!(2_147_483_648u64));
        assert!(value.get("max_subtree_rss_bytes").is_none());
        assert_eq!(value["max_fds"], json!(4096));
    }

    #[test]
    fn exec_result_and_command_record_interactive_serialization() {
        let exec = |interactive| ExecResult {
            command_id: "cmd-1".to_string(),
            status: "done".to_string(),
            output: "Name:GOT=Alice\n".to_string(),
            exit_code: Some(0),
            incomplete: Some(false),
            interactive,
            timed_out: false,
        };
        let absent = serde_json::to_value(exec(None)).unwrap();
        assert!(absent.get("interactive").is_none(), "缺省不应出现 interactive");
        assert_eq!(absent["exit_code"], json!(0));
        let false_value = serde_json::to_value(exec(Some(false))).unwrap();
        assert_eq!(false_value["interactive"], json!(false));
        let true_value = serde_json::to_value(exec(Some(true))).unwrap();
        assert_eq!(true_value["interactive"], json!(true));
        let roundtrip: ExecResult = serde_json::from_value(true_value).unwrap();
        assert_eq!(roundtrip.interactive, Some(true));

        let record = |interactive| CommandRecord {
            command_id: "cmd-1".to_string(),
            command: "Read-Host 'Name'".to_string(),
            started_at: "2026-11-02T09:00:00Z".to_string(),
            ended_at: Some("2026-11-02T09:00:01Z".to_string()),
            status: "done".to_string(),
            output: "Name:GOT=Alice\n".to_string(),
            exit_code: Some(0),
            source: "shell_integration".to_string(),
            incomplete: Some(false),
            interactive,
        };
        let absent = serde_json::to_value(record(None)).unwrap();
        assert!(absent.get("interactive").is_none(), "缺省不应出现 interactive");
        let false_value = serde_json::to_value(record(Some(false))).unwrap();
        assert_eq!(false_value["interactive"], json!(false));
        let true_value = serde_json::to_value(record(Some(true))).unwrap();
        assert_eq!(true_value["interactive"], json!(true));
        let roundtrip: CommandRecord = serde_json::from_value(true_value).unwrap();
        assert_eq!(roundtrip.interactive, Some(true));
    }

    #[test]
    fn constants_have_spec_values() {
        assert_eq!(PROTOCOL_VERSION, "termx/1");
        assert_eq!(HELPER_PROTOCOL_VERSION, "termx-helper/1");
        assert_eq!(MAX_FDS, 4096);
        assert_eq!(RUN_TIMEOUT_DEFAULT_MS, 120_000);
        assert_eq!(RUN_TIMEOUT_MAX_MS, 900_000);
        assert_eq!(READ_MAX_WAIT_MS, 900_000);
        assert_eq!(READ_BUFFER_BYTES, 4 * 1024 * 1024);
        assert_eq!(READ_DEFAULT_LINES, 100);
        assert_eq!(RUN_OUTPUT_LIMIT_BYTES, 65_536);
    }
}
