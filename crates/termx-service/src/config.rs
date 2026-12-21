//! 服务配置、环境调参与 token/port 文件读写。
//!
//! 配置目录必须由调用方显式提供（服务入口来自 `--config-dir` 或非空
//! `TERMX_CONFIG_DIR`），本模块**不做任何平台默认目录推导**。
//! token 写到 `config_dir/token`（可由 `--token-file` 覆盖），端口写到
//! `config_dir/port`；文件日志目录同样由调用方显式提供。

use std::{
    ffi::OsString,
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use termx_protocol::{
    InjectionConsentMode, InjectionPathError, InjectionPlan, SshConfig,
    contract::{
        Limits, READ_BUFFER_BYTES, READ_MAX_WAIT_MS, RUN_TIMEOUT_DEFAULT_MS, RUN_TIMEOUT_MAX_MS,
    },
    validate_path_spec,
};

/// 直接提供 token 的环境变量；优先于默认 token 文件。
const TERMX_TOKEN_ENV: &str = "TERMX_TOKEN";
/// 覆盖空闲检查 ticker 周期的环境变量，单位为毫秒。
const TERMX_IDLE_TICK_MS_ENV: &str = "TERMX_IDLE_TICK_MS";
/// 覆盖运行中终端数量上限的环境变量；缺失或 0 表示不限制。
const TERMX_MAX_TERMINALS_ENV: &str = "TERMX_MAX_TERMINALS";
/// 覆盖 `session.exec` 默认超时的环境变量，单位为毫秒。
const TERMX_EXEC_TIMEOUT_MS_ENV: &str = "TERMX_EXEC_TIMEOUT_MS";
/// 覆盖 stdio 写队列容量的环境变量。
const TERMX_STDIO_WRITE_QUEUE_ENV: &str = "TERMX_STDIO_WRITE_QUEUE";
/// 覆盖 SSH 连接历史条数上限的环境变量；`0` 表示禁用历史。
const TERMX_SSH_HISTORY_LIMIT_ENV: &str = "TERMX_SSH_HISTORY_LIMIT";
/// Web 登录密码；只从环境变量读取，不进入命令行与日志输出。
const TERMX_WEB_PASSWORD_ENV: &str = "TERMX_WEB_PASSWORD";
/// 远端注入授权模式：`ask` / `allow` / `deny`。
const TERMX_REMOTE_INJECTION_CONSENT_ENV: &str = "TERMX_REMOTE_INJECTION_CONSENT";
/// 远端注入根目录（整体覆盖）。
const TERMX_REMOTE_INJECTION_ROOT_ENV: &str = "TERMX_REMOTE_INJECTION_ROOT";
/// 远端 helper 安装路径。
const TERMX_REMOTE_INJECTION_HELPER_ENV: &str = "TERMX_REMOTE_INJECTION_HELPER";
/// 本地 controller 上的 helper 产物路径；为空表示不自动上传。
const TERMX_REMOTE_INJECTION_HELPER_LOCAL_ENV: &str = "TERMX_REMOTE_INJECTION_HELPER_LOCAL";
/// 远端 pwsh runtime 目录。
const TERMX_REMOTE_INJECTION_PWSH_ENV: &str = "TERMX_REMOTE_INJECTION_PWSH";
/// 远端 bash runtime 目录。
const TERMX_REMOTE_INJECTION_BASH_ENV: &str = "TERMX_REMOTE_INJECTION_BASH";
/// 远端 sh runtime 目录。
const TERMX_REMOTE_INJECTION_SH_ENV: &str = "TERMX_REMOTE_INJECTION_SH";

/// 远端注入默认根目录（`~` 表示远端用户 home）。
pub const DEFAULT_REMOTE_INJECTION_ROOT: &str = "~/.termx";

/// token 文件名。
pub const TOKEN_FILE_NAME: &str = "token";
/// 监听端口文件名。
pub const PORT_FILE_NAME: &str = "port";
/// 单实例锁文件名；同一 `config_dir` 只允许一个 service 持有该文件的排他锁。
pub const SERVICE_LOCK_FILE_NAME: &str = "service.lock";

/// 默认监听地址：仅环回，端口由 OS 分配。
pub const DEFAULT_BIND_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// 每个订阅者的有界事件队列默认容量。
pub const DEFAULT_SUBSCRIBER_QUEUE_CAPACITY: usize = 1024;
/// 入站单帧默认上限（1 MiB）。
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1024 * 1024;
/// 空闲检查后台 ticker 的默认周期。
pub const DEFAULT_IDLE_TICK_INTERVAL: Duration = Duration::from_secs(1);
/// stdio stdin 有界写队列默认容量。
pub const DEFAULT_STDIO_WRITE_QUEUE_CAPACITY: usize =
    termx_proc::DEFAULT_STDIO_WRITE_QUEUE_CAPACITY;
/// 文件日志默认保留天数（含当天）。
pub const DEFAULT_LOG_MAX_DAYS: u32 = 7;
/// SSH 连接历史默认条数上限；`0` 表示禁用历史。
pub const DEFAULT_SSH_HISTORY_LIMIT: usize = 64;
/// `session.exec` 默认有界等待超时（ms）。
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 5_000;

/// 远端注入的四个目标路径；缺省由 [`RemoteInjectionConfig::root`] 派生。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInjectionPaths {
    /// helper 安装目标（文件）。
    pub helper: String,
    /// pwsh runtime 版本目录。
    pub pwsh: String,
    /// bash runtime 版本目录。
    pub bash: String,
    /// sh runtime 版本目录。
    pub sh: String,
}

impl RemoteInjectionPaths {
    /// 按根目录派生默认路径。
    ///
    /// - helper: `<root>/bin/termx-helper`
    /// - pwsh/bash/sh: `<root>/runtimes/<name>`
    pub fn from_root(root: &str) -> Self {
        Self {
            helper: join_root(root, "bin/termx-helper"),
            pwsh: join_root(root, "runtimes/pwsh"),
            bash: join_root(root, "runtimes/bash"),
            sh: join_root(root, "runtimes/sh"),
        }
    }
}

/// 远端注入配置：授权模式、根目录与各目标路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInjectionConfig {
    /// 授权模式；缺省 [`InjectionConsentMode::Ask`]。
    pub consent: InjectionConsentMode,
    /// 注入根目录；缺省 [`DEFAULT_REMOTE_INJECTION_ROOT`]。
    pub root: String,
    /// 具体目标路径；缺省按 `root` 派生。
    pub paths: RemoteInjectionPaths,
    /// 本地 controller 上的 helper 产物路径；空串表示不自动上传。
    ///
    /// 这是本机路径，**不**按远端注入路径规则校验（远端可能是 Unix，
    /// 主控端可能运行在 Windows）。
    pub helper_local: String,
}

impl Default for RemoteInjectionConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteInjectionConfig {
    /// 默认配置：`ask` + `~/.termx` + 派生路径。
    pub fn new() -> Self {
        let root = DEFAULT_REMOTE_INJECTION_ROOT.to_string();
        Self {
            consent: InjectionConsentMode::Ask,
            paths: RemoteInjectionPaths::from_root(&root),
            root,
            helper_local: String::new(),
        }
    }

    /// 读取 `TERMX_REMOTE_INJECTION_*` 环境变量。
    ///
    /// 非法值**保留**并记录 warn，交由后续连接前的路径校验给出明确错误；
    /// 只有空值/无法识别的授权模式会回退默认（`ask`）。
    pub fn from_env<F>(env: &F) -> Self
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let mut config = Self::new();
        if let Some(raw) = env_string(env, TERMX_REMOTE_INJECTION_CONSENT_ENV) {
            match InjectionConsentMode::parse(&raw) {
                Some(mode) => config.consent = mode,
                None => {
                    tracing::warn!(
                        value = %raw,
                        "TERMX_REMOTE_INJECTION_CONSENT 非法，保留默认 ask"
                    );
                }
            }
        }
        if let Some(raw) = env_string(env, TERMX_REMOTE_INJECTION_ROOT_ENV) {
            if raw.trim().is_empty() {
                tracing::warn!("TERMX_REMOTE_INJECTION_ROOT 为空，保留默认根目录");
            } else {
                config.set_root(&raw);
            }
        }
        // 本地 helper 路径允许为空（表示不自动上传），因此空值也接受。
        if let Some(raw) = env_string(env, TERMX_REMOTE_INJECTION_HELPER_LOCAL_ENV) {
            config.helper_local = raw.trim().to_string();
        }
        for (name, slot) in [
            (TERMX_REMOTE_INJECTION_HELPER_ENV, &mut config.paths.helper),
            (TERMX_REMOTE_INJECTION_PWSH_ENV, &mut config.paths.pwsh),
            (TERMX_REMOTE_INJECTION_BASH_ENV, &mut config.paths.bash),
            (TERMX_REMOTE_INJECTION_SH_ENV, &mut config.paths.sh),
        ] {
            if let Some(raw) = env_string(env, name) {
                if raw.trim().is_empty() {
                    tracing::warn!(variable = name, "注入路径为空，保留派生值");
                    continue;
                }
                let value = raw.trim().to_string();
                if let Err(error) = validate_path_spec(&value) {
                    tracing::warn!(
                        variable = name,
                        value = %value,
                        reason = error.reason(),
                        "注入路径非法，保留原值等待连接前校验"
                    );
                }
                *slot = value;
            }
        }
        config
    }

    /// 覆盖授权模式。
    #[must_use]
    pub fn with_consent(mut self, consent: InjectionConsentMode) -> Self {
        self.consent = consent;
        self
    }

    /// 覆盖根目录并重新派生全部路径。
    #[must_use]
    pub fn with_root(mut self, root: impl Into<String>) -> Self {
        self.set_root(&root.into());
        self
    }

    /// 覆盖单个 path 字段。
    #[must_use]
    pub fn with_helper_path(mut self, path: impl Into<String>) -> Self {
        self.paths.helper = path.into();
        self
    }

    /// 覆盖本地 controller 上的 helper 产物路径。
    ///
    /// 空串表示不自动上传，改为使用远端预装 helper。
    #[must_use]
    pub fn with_helper_local(mut self, path: impl Into<String>) -> Self {
        self.helper_local = path.into();
        self
    }

    /// 把服务端配置与**本次请求**的授权标记组装成 SSH 注入计划。
    ///
    /// `needs_helper` 由调用方按请求语义给出（例如 SSH + `termx-pwsh`）；
    /// 请求里显式设置了 `upload_helper`/`helper_local_path` 的旧格式仍然生效。
    ///
    /// 约定：
    /// - 需要 helper 且配置了 [`Self::helper_local`]：自动开启上传，并把
    ///   `helper_local` / `paths.helper` 写入 `SshConfig`；客户端不再手填。
    /// - 需要 helper 但 `helper_local` 为空：不自动上传；优先保留请求里的
    ///   `helper_path`，否则使用配置的远端预装路径（`paths.helper`）。
    ///   计划固定为 [`InjectionConsentMode::Deny`]，只做只读预检。
    /// - 不需要 helper：同样只读预检，不覆盖请求里的 helper 字段。
    /// - `consent` 来自服务配置，`allow` 只来自本次请求，**不落任何状态**。
    /// - `~` 不做本地展开（展开需要远端 home，由 `termx-ssh` 在连接后完成）。
    ///
    /// # 错误
    /// 需要写入但 `paths.helper` 不满足注入路径规则时返回
    /// [`InjectionPathError`]；`helper_local` 与 `paths.helper` 都为空时返回
    /// [`InjectionPathError::Empty`]。
    pub fn plan_for_ssh(
        &self,
        ssh: &mut SshConfig,
        allow_injection: bool,
        needs_helper: bool,
    ) -> Result<(), InjectionPathError> {
        let paths = self.plan_paths();
        // 旧格式：请求显式要求上传或携带本地路径，同样视为需要 helper。
        let wants_helper = needs_helper || ssh.upload_helper || ssh.helper_local_path.is_some();
        if !wants_helper {
            ssh.injection = InjectionPlan {
                consent: InjectionConsentMode::Deny,
                allow: false,
                ..paths
            };
            return Ok(());
        }

        let helper_local = self.helper_local.trim();
        let request_local = ssh
            .helper_local_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty());

        // 优先使用配置的本地 helper；旧请求自带的本地路径仅在显式上传时沿用。
        let local: Option<String> = if !helper_local.is_empty() {
            Some(helper_local.to_string())
        } else if ssh.upload_helper {
            request_local.map(str::to_string)
        } else {
            None
        };

        if let Some(local) = local {
            validate_path_spec(&self.paths.helper)?;
            ssh.upload_helper = true;
            ssh.helper_local_path = Some(local);
            // 配置路径是安装目标，优先于请求里可能残留的 helper_path。
            ssh.helper_path = Some(self.paths.helper.clone());
            ssh.injection = InjectionPlan {
                consent: self.consent,
                allow: allow_injection,
                ..paths
            };
            return Ok(());
        }

        // 没有可上传的本地 helper：不自动上传，使用远端预装路径。
        ssh.upload_helper = false;
        if ssh
            .helper_path
            .as_deref()
            .is_none_or(|path| path.trim().is_empty())
        {
            if self.paths.helper.trim().is_empty() {
                return Err(InjectionPathError::Empty);
            }
            ssh.helper_path = Some(self.paths.helper.clone());
        }
        ssh.injection = InjectionPlan {
            consent: InjectionConsentMode::Deny,
            allow: false,
            ..paths
        };
        Ok(())
    }

    /// 计划里的路径字段（原样保留 `~/`，由远端展开）。
    fn plan_paths(&self) -> InjectionPlan {
        InjectionPlan {
            root: Some(self.root.clone()),
            helper: Some(self.paths.helper.clone()),
            pwsh: Some(self.paths.pwsh.clone()),
            bash: Some(self.paths.bash.clone()),
            sh: Some(self.paths.sh.clone()),
            ..InjectionPlan::default()
        }
    }

    /// 设置根目录并重新派生路径；非法值保留并 warn。
    fn set_root(&mut self, root: &str) {
        let root = root.trim();
        if root.is_empty() {
            tracing::warn!("注入根目录为空，保留原值");
            return;
        }
        if let Err(error) = validate_path_spec(root) {
            tracing::warn!(
                value = %root,
                reason = error.reason(),
                "注入根目录非法，保留原值等待连接前校验"
            );
        }
        self.root = root.to_string();
        self.paths = RemoteInjectionPaths::from_root(root);
    }
}

/// 把 `root` 与相对尾部拼成注入路径；保留 `~/` 原样。
fn join_root(root: &str, tail: &str) -> String {
    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() {
        format!("/{tail}")
    } else {
        format!("{trimmed}/{tail}")
    }
}

/// 读取非空环境变量（保留原值，由调用方决定 trim/校验）。
fn env_string<F>(env: &F, name: &str) -> Option<String>
where
    F: Fn(&str) -> Option<OsString>,
{
    env(name).and_then(|value| value.into_string().ok())
}

/// 服务配置。
///
/// 自定义 `Debug`：`web_password` 只在输出中标记是否已设置，绝不打印明文。
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceConfig {
    /// token/port 文件所在目录。
    pub config_dir: PathBuf,
    /// runtime catalog 目录；缺省 `<config_dir>/runtimes`。
    pub runtime_dir: Option<PathBuf>,
    /// 监听地址；缺省为 `127.0.0.1:0`。
    pub bind_addr: SocketAddr,
    /// SSH 连接历史条数上限；`0` 表示禁用历史。
    pub ssh_history_limit: usize,
    /// 每个订阅者的有界事件队列容量；缺省 1024。
    pub subscriber_queue_capacity: usize,
    /// 自定义 token 文件路径；`Some` 时优先于 `TERMX_TOKEN` 与默认文件。
    pub token_file: Option<PathBuf>,
    /// 入站单帧字节上限；缺省 [`DEFAULT_MAX_FRAME_BYTES`]。
    pub max_frame_bytes: usize,
    /// 会话树限额（深度/会话/进程/RSS/fd/一次性并发）。
    pub limits: Limits,
    /// `session.run` 默认超时（ms）。
    pub run_timeout: u64,
    /// `session.exec` 默认有界等待超时（ms）；`0` 表示不等待。
    /// 缺省 [`DEFAULT_EXEC_TIMEOUT_MS`]，可被 `TERMX_EXEC_TIMEOUT_MS` 覆盖。
    pub exec_timeout: u64,
    /// `session.read` 条件等待上限（ms）。
    pub read_max_wait: u64,
    /// 每 session 输出环形缓冲上限（字节）。
    pub read_buffer_bytes: u64,
    /// 空闲检查 ticker 周期；缺省 [`DEFAULT_IDLE_TICK_INTERVAL`]。
    pub idle_tick_interval: Duration,
    /// 运行中终端数量上限；`None` 表示不限制。
    pub max_terminals: Option<usize>,
    /// stdio stdin 有界写队列容量；缺省 [`DEFAULT_STDIO_WRITE_QUEUE_CAPACITY`]。
    pub stdio_write_queue_capacity: usize,
    /// 是否写文件日志；缺省 `false`（仅 stderr）。
    pub log_enabled: bool,
    /// 文件日志目录；`log_enabled` 为 `true` 时必须有值。
    pub log_dir: Option<PathBuf>,
    /// 文件日志保留天数（含当天）；缺省 [`DEFAULT_LOG_MAX_DAYS`]。
    pub log_max_days: u32,
    /// Web 服务端口；`0` 表示不启动 Web 服务。
    pub web_port: u16,
    /// 是否允许远程访问；`false` 时 Web 只绑定 `127.0.0.1`。
    pub web_allow_remote: bool,
    /// Web 登录密码；来自 `TERMX_WEB_PASSWORD`，远程访问时必填。
    pub web_password: Option<String>,
    /// 远端注入授权与路径；缺省 `ask` + `~/.termx` 派生路径。
    pub remote_injection: RemoteInjectionConfig,
}

impl fmt::Debug for ServiceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceConfig")
            .field("config_dir", &self.config_dir)
            .field("runtime_dir", &self.runtime_dir)
            .field("bind_addr", &self.bind_addr)
            .field("ssh_history_limit", &self.ssh_history_limit)
            .field("subscriber_queue_capacity", &self.subscriber_queue_capacity)
            .field("token_file", &self.token_file)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("limits", &self.limits)
            .field("run_timeout", &self.run_timeout)
            .field("exec_timeout", &self.exec_timeout)
            .field("read_max_wait", &self.read_max_wait)
            .field("read_buffer_bytes", &self.read_buffer_bytes)
            .field("idle_tick_interval", &self.idle_tick_interval)
            .field("max_terminals", &self.max_terminals)
            .field(
                "stdio_write_queue_capacity",
                &self.stdio_write_queue_capacity,
            )
            .field("log_enabled", &self.log_enabled)
            .field("log_dir", &self.log_dir)
            .field("log_max_days", &self.log_max_days)
            .field("web_port", &self.web_port)
            .field("web_allow_remote", &self.web_allow_remote)
            .field(
                "web_password",
                &self.web_password.as_ref().map(|_| "<redacted>"),
            )
            .field("remote_injection", &self.remote_injection)
            .finish()
    }
}

impl ServiceConfig {
    /// 用给定配置目录构造配置，监听地址取 [`DEFAULT_BIND_ADDR`]。
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            runtime_dir: None,
            bind_addr: DEFAULT_BIND_ADDR,
            ssh_history_limit: DEFAULT_SSH_HISTORY_LIMIT,
            subscriber_queue_capacity: DEFAULT_SUBSCRIBER_QUEUE_CAPACITY,
            token_file: None,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            limits: Limits::default(),
            run_timeout: RUN_TIMEOUT_DEFAULT_MS,
            exec_timeout: DEFAULT_EXEC_TIMEOUT_MS,
            read_max_wait: READ_MAX_WAIT_MS,
            read_buffer_bytes: READ_BUFFER_BYTES,
            idle_tick_interval: DEFAULT_IDLE_TICK_INTERVAL,
            max_terminals: None,
            stdio_write_queue_capacity: DEFAULT_STDIO_WRITE_QUEUE_CAPACITY,
            log_enabled: false,
            log_dir: None,
            log_max_days: DEFAULT_LOG_MAX_DAYS,
            web_port: 0,
            web_allow_remote: false,
            web_password: None,
            remote_injection: RemoteInjectionConfig::new(),
        }
    }

    /// 覆盖 runtime catalog 目录；缺省为 `<config_dir>/runtimes`。
    #[must_use]
    pub fn with_runtime_dir(mut self, runtime_dir: PathBuf) -> Self {
        self.runtime_dir = Some(runtime_dir);
        self
    }

    /// runtime catalog 目录；未显式覆盖时取 `<config_dir>/runtimes`。
    pub fn runtime_dir(&self) -> PathBuf {
        self.runtime_dir
            .clone()
            .unwrap_or_else(|| self.config_dir.join("runtimes"))
    }

    /// SSH known_hosts 文件路径：固定放在 service 配置目录下。
    pub fn known_hosts_path(&self) -> PathBuf {
        self.config_dir.join("known_hosts")
    }

    /// 覆盖监听地址（便于测试或后续配置项扩展）。
    #[must_use]
    pub fn with_bind_addr(mut self, bind_addr: SocketAddr) -> Self {
        self.bind_addr = bind_addr;
        self
    }

    /// 覆盖 SSH 连接历史条数上限；`0` 表示禁用历史。
    #[must_use]
    pub fn with_ssh_history_limit(mut self, ssh_history_limit: usize) -> Self {
        self.ssh_history_limit = ssh_history_limit;
        self
    }

    /// 覆盖每个订阅者的有界事件队列容量；0 会抬到 1。
    #[must_use]
    pub fn with_subscriber_queue_capacity(mut self, subscriber_queue_capacity: usize) -> Self {
        self.subscriber_queue_capacity = subscriber_queue_capacity.max(1);
        self
    }

    /// 覆盖 token 文件路径（对应 `--token-file`）。
    #[must_use]
    pub fn with_token_file(mut self, token_file: PathBuf) -> Self {
        self.token_file = Some(token_file);
        self
    }

    /// 覆盖入站单帧字节上限。
    #[must_use]
    pub fn with_max_frame_bytes(mut self, max_frame_bytes: usize) -> Self {
        self.max_frame_bytes = max_frame_bytes.max(1);
        self
    }

    /// 覆盖空闲检查 ticker 周期；0 会抬到 1ms，避免 `tokio::time::interval` panic。
    #[must_use]
    pub fn with_idle_tick_interval(mut self, idle_tick_interval: Duration) -> Self {
        self.idle_tick_interval = clamp_non_zero(idle_tick_interval);
        self
    }

    /// 覆盖运行中终端数量上限；`None` 表示不限制。
    #[must_use]
    pub fn with_max_terminals(mut self, max_terminals: Option<usize>) -> Self {
        self.max_terminals = max_terminals;
        self
    }

    /// 覆盖 stdio stdin 写队列容量；0 会抬到 1。
    #[must_use]
    pub fn with_stdio_write_queue_capacity(mut self, capacity: usize) -> Self {
        self.stdio_write_queue_capacity = capacity.max(1);
        self
    }

    /// 覆盖 Web 服务端口；`0` 表示不启动 Web 服务。
    #[must_use]
    pub fn with_web_port(mut self, web_port: u16) -> Self {
        self.web_port = web_port;
        self
    }

    /// 是否允许 Web 远程访问；默认 `false`（只绑定回环）。
    #[must_use]
    pub fn with_web_allow_remote(mut self, allow_remote: bool) -> Self {
        self.web_allow_remote = allow_remote;
        self
    }

    /// 覆盖 Web 登录密码；传 `None` 表示未配置。
    #[must_use]
    pub fn with_web_password(mut self, password: Option<String>) -> Self {
        self.web_password = password;
        self
    }

    /// 覆盖远端注入配置。
    #[must_use]
    pub fn with_remote_injection(mut self, remote_injection: RemoteInjectionConfig) -> Self {
        self.remote_injection = remote_injection;
        self
    }

    /// 用显式配置目录构造配置，并读取环境调参。
    /// 配置目录**只**来自参数，不会从 `TERMX_CONFIG_DIR`、`XDG_CONFIG_HOME`、
    /// `APPDATA` 或 `HOME` 推导；调用方（命令行入口）负责解析与校验。
    ///
    /// 空闲检查周期可由 `TERMX_IDLE_TICK_MS`（毫秒）覆盖；缺省为
    /// [`DEFAULT_IDLE_TICK_INTERVAL`]，非法或 0 值回退默认。
    /// `TERMX_MAX_TERMINALS`（0 或缺失 = 不限制）与
    /// `TERMX_STDIO_WRITE_QUEUE`（0 或缺失 = 默认容量）同理。
    /// `TERMX_EXEC_TIMEOUT_MS` 覆盖 `session.exec` 默认超时（毫秒，`0` 有效，
    /// 上限 [`RUN_TIMEOUT_MAX_MS`]）。
    #[must_use]
    pub fn from_env(config_dir: PathBuf) -> Self {
        Self::from_env_with(config_dir, |key: &str| std::env::var_os(key))
    }

    /// 带可注入环境的 [`ServiceConfig::from_env`]，便于单测。
    fn from_env_with<F>(config_dir: PathBuf, env: F) -> Self
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let mut config = Self::new(config_dir);
        config.idle_tick_interval = idle_tick_interval_from_env(&env);
        config.max_terminals = positive_usize_from_env(TERMX_MAX_TERMINALS_ENV, &env);
        config.exec_timeout = u64_from_env(TERMX_EXEC_TIMEOUT_MS_ENV, &env)
            .map_or(DEFAULT_EXEC_TIMEOUT_MS, |ms| ms.min(RUN_TIMEOUT_MAX_MS));
        config.ssh_history_limit =
            usize_from_env(TERMX_SSH_HISTORY_LIMIT_ENV, &env).unwrap_or(DEFAULT_SSH_HISTORY_LIMIT);
        config.stdio_write_queue_capacity =
            positive_usize_from_env(TERMX_STDIO_WRITE_QUEUE_ENV, &env)
                .unwrap_or(DEFAULT_STDIO_WRITE_QUEUE_CAPACITY);
        config.web_password = web_password_from_env(&env);
        config.remote_injection = RemoteInjectionConfig::from_env(&env);
        config
    }

    /// token 文件路径；存在 `--token-file` 覆盖时使用覆盖值。
    pub fn token_path(&self) -> PathBuf {
        self.token_file
            .clone()
            .unwrap_or_else(|| self.config_dir.join(TOKEN_FILE_NAME))
    }

    /// 端口文件路径。
    pub fn port_path(&self) -> PathBuf {
        self.config_dir.join(PORT_FILE_NAME)
    }

    /// 单实例锁文件路径。
    pub fn service_lock_path(&self) -> PathBuf {
        self.config_dir.join(SERVICE_LOCK_FILE_NAME)
    }
}

/// 从环境读取空闲检查 ticker 周期。
///
/// `TERMX_IDLE_TICK_MS` 为毫秒整数；缺失、非法或 0 时回退
/// [`DEFAULT_IDLE_TICK_INTERVAL`]，避免 `tokio::time::interval` 收到 0 周期。
fn idle_tick_interval_from_env<F>(env: F) -> Duration
where
    F: Fn(&str) -> Option<OsString>,
{
    duration_from_ms_env(TERMX_IDLE_TICK_MS_ENV, DEFAULT_IDLE_TICK_INTERVAL, env)
}

/// 从环境读取毫秒周期；缺失、非法或 0 时回退默认值。
fn duration_from_ms_env<F>(name: &str, default: Duration, env: F) -> Duration
where
    F: Fn(&str) -> Option<OsString>,
{
    let parsed = env(name)
        .and_then(|value| value.into_string().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0);
    parsed.map_or(default, Duration::from_millis)
}

/// 把 0 周期抬到 1ms，避免 `tokio::time::interval` panic。
fn clamp_non_zero(interval: Duration) -> Duration {
    if interval.is_zero() {
        Duration::from_millis(1)
    } else {
        interval
    }
}

/// 读取非负整数的环境变量；缺失或非法返回 `None`（`0` 有效）。
fn usize_from_env<F>(name: &str, env: F) -> Option<usize>
where
    F: Fn(&str) -> Option<OsString>,
{
    env(name)
        .and_then(|value| value.into_string().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
}

/// 读取非负整数的环境变量；缺失或非法返回 `None`（`0` 有效）。
fn u64_from_env<F>(name: &str, env: F) -> Option<u64>
where
    F: Fn(&str) -> Option<OsString>,
{
    env(name)
        .and_then(|value| value.into_string().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// 读取正整数值的环境变量；缺失、非法或 0 返回 `None`。
fn positive_usize_from_env<F>(name: &str, env: F) -> Option<usize>
where
    F: Fn(&str) -> Option<OsString>,
{
    env(name)
        .and_then(|value| value.into_string().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
}

/// 从环境读取 Web 登录密码；缺失、空串或无法解码时返回 `None`。
fn web_password_from_env<F>(env: F) -> Option<String>
where
    F: Fn(&str) -> Option<OsString>,
{
    env(TERMX_WEB_PASSWORD_ENV)
        .and_then(|value| value.into_string().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 读取已有 token；不存在或为空时生成新 token 并写盘。
///
/// 发现优先级：`--token-file` 覆盖 > `TERMX_TOKEN` 环境变量 > 默认 token 文件。
/// 新建与复用已有非空 token 文件都会收紧文件权限：Unix 收紧到 `0600`；
/// Windows 设置 protected owner-only DACL（仅当前用户 SID，去掉继承）。
/// 权限收紧失败显式返回错误。
pub(crate) fn load_or_create_token(config: &ServiceConfig) -> std::io::Result<String> {
    load_token_with_env(config, |key| std::env::var_os(key))
}

/// 带可注入环境的 token 解析实现，便于单测优先级。
fn load_token_with_env<F>(config: &ServiceConfig, env: F) -> std::io::Result<String>
where
    F: Fn(&str) -> Option<OsString>,
{
    // 1) --token-file 显式指定文件时，文件内容优先于环境变量。
    if config.token_file.is_some() {
        return load_or_create_token_at(&config.token_path());
    }

    // 2) TERMX_TOKEN 直接提供 token，不落盘。
    if let Some(token) = env(TERMX_TOKEN_ENV)
        .and_then(|value| value.into_string().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        tracing::debug!("使用 TERMX_TOKEN 提供的 token");
        return Ok(token);
    }

    // 3) 默认 token 文件。
    load_or_create_token_at(&config.token_path())
}

/// 从指定路径读取 token；不存在或为空时生成并原子写入。
///
/// 已存在的普通文件先收紧权限再读取（复用宽 ACL 存量文件时避免先读后收紧）；
/// 非普通文件不预先改权限，交由读取返回原有错误。
fn load_or_create_token_at(path: &Path) -> std::io::Result<String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }

    #[cfg(any(unix, windows))]
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        tighten_token_permissions(path)?;
    }

    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let token = contents.trim();
            if !token.is_empty() {
                tracing::debug!(path = %path.display(), "复用已有 token");
                return Ok(token.to_string());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let token = generate_token();
    write_token_file(path, &token)?;
    tracing::info!(path = %path.display(), "已生成新的鉴权 token");
    Ok(token)
}

/// 原子化写出实际监听端口。
///
/// 先写同目录临时文件再 `rename` 覆盖：任一步失败只清理临时文件，不会留下
/// 半写的 port 文件，也不会破坏上一次成功写入的有效内容。
pub(crate) fn write_port_file(config: &ServiceConfig, port: u16) -> std::io::Result<()> {
    let path = config.port_path();
    let temp_path = temp_file_path(&path);
    let result = std::fs::write(&temp_path, port.to_string())
        .and_then(|()| std::fs::rename(&temp_path, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// 生成 32 字节随机 token 的十六进制表示（64 个字符）。
pub(crate) fn generate_token() -> String {
    use rand::Rng as _;
    use std::fmt::Write as _;

    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);

    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut token, "{byte:02x}").expect("写入 String 不会失败");
    }
    token
}

/// 原子化写入 token 文件：先写同目录临时文件再 `rename` 覆盖。
///
/// 临时文件在写入 token 内容前已具备最终权限（Unix `0600` / Windows
/// 创建时原子应用 protected owner-only DACL）；任一步失败清理临时文件并
/// 返回显式错误（含清理结果），不破坏已有 token，也不在错误信息中包含 token 明文。
#[cfg(not(windows))]
fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    let temp_path = temp_file_path(path);
    if let Err(error) = write_temp_token_file(&temp_path, token) {
        return Err(temp_write_error(&temp_path, error));
    }
    finish_token_rename(&temp_path, path)
}

/// 原子化写入 token 文件（Windows：创建临时文件时原子应用 owner-only DACL）。
#[cfg(windows)]
fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    let temp_path = token_acl::write_new_temp_token_file(path, token)?;
    finish_token_rename(&temp_path, path)
}

/// 关闭临时文件后原子替换目标；失败时清理临时文件并把清理结果并入错误。
fn finish_token_rename(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    match std::fs::rename(temp_path, path) {
        Ok(()) => Ok(()),
        Err(error) => Err(with_cleanup_error(
            error,
            format!(
                "替换 token 文件失败（{} -> {}）",
                temp_path.display(),
                path.display()
            ),
            cleanup_temp_file(temp_path),
        )),
    }
}

/// 写入临时文件失败时清理并组合错误（不包含 token 明文）。
#[cfg(not(windows))]
fn temp_write_error(temp_path: &Path, error: std::io::Error) -> std::io::Error {
    with_cleanup_error(
        error,
        format!("写入临时 token 文件失败（{}）", temp_path.display()),
        cleanup_temp_file(temp_path),
    )
}

/// 组合主错误与临时文件清理结果；清理失败不静默吞掉。
fn with_cleanup_error(
    error: std::io::Error,
    context: String,
    cleanup: std::io::Result<()>,
) -> std::io::Error {
    let cleanup_detail = match cleanup {
        Ok(()) => "临时文件无残留".to_string(),
        Err(cleanup_error) => format!("清理临时文件失败：{cleanup_error}"),
    };
    std::io::Error::new(
        error.kind(),
        format!("{context}：{error}；{cleanup_detail}"),
    )
}

/// 删除临时文件；文件本就不存在（未创建或已清理）视为成功。
fn cleanup_temp_file(temp_path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(temp_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// 同目录临时文件名（PID + 随机 u64）；避免可预测路径被预置/替换，且避免跨设备 rename。
fn temp_file_path(path: &Path) -> PathBuf {
    use rand::RngExt as _;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(TOKEN_FILE_NAME);
    let nonce: u64 = rand::rng().random();
    path.with_file_name(format!(
        ".{file_name}.{}.{nonce:016x}.tmp",
        std::process::id()
    ))
}

/// 写入临时 token 文件（Unix：创建时即 `0600`）。
#[cfg(unix)]
fn write_temp_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()
}

/// 写入临时 token 文件（其它目标保持原有写入行为，不定义额外权限模型）。
#[cfg(not(any(unix, windows)))]
fn write_temp_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()
}

/// 收紧 token 文件权限并把失败原因带上路径（不打印 token 内容）。
#[cfg(any(unix, windows))]
fn tighten_token_permissions(path: &Path) -> std::io::Result<()> {
    set_token_permissions(path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("收紧 token 文件权限失败（{}）：{error}", path.display()),
        )
    })
}

/// 收紧 token 文件权限到 `0600`。
#[cfg(unix)]
fn set_token_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// 收紧 token 文件 ACL 为仅当前用户可访问（protected owner-only DACL）。
#[cfg(windows)]
fn set_token_permissions(path: &Path) -> std::io::Result<()> {
    token_acl::tighten_file_acl(path)
}

/// Windows token 文件 ACL：owner-only 且去掉继承。
///
/// - 新建临时文件：`CreateFileW` + `SECURITY_ATTRIBUTES` 在创建时原子应用等价
///   SDDL `O:<sid>D:P(A;;FA;;;<sid>)`（当前用户 SID、owner-only、protected）
///   的安全描述符，随后在同一句柄写入 token 并 `sync_all`。
/// - 复用已有 token 文件：经 `SetSecurityInfo` 重新设置 DACL。
/// - 临时文件使用随机后缀 + `CREATE_NEW`、仅写访问、独占共享模式，避免可预测
///   路径被预置/在创建与收紧 ACL 之间被其它进程打开。
/// - 仅收紧 token 文件本身，不修改父目录 ACL；长路径/UNC 使用 `\\?\` verbatim
///   宽字符路径。不额外授予 SYSTEM/Administrators；具备接管/备份权限的管理员
///   仍可按 Windows 安全模型恢复访问。
///
/// 错误信息只包含操作名、路径与 Win32 错误码，不包含 token 明文。
#[cfg(windows)]
mod token_acl {
    use std::{
        ffi::c_void,
        io::{self, Write as _},
        mem::size_of,
        os::windows::ffi::OsStrExt as _,
        os::windows::io::FromRawHandle as _,
        path::{Path, PathBuf},
    };

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_SUCCESS, GENERIC_WRITE, HANDLE,
        HLOCAL, LocalFree, WIN32_ERROR,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
    };
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetLengthSid, GetSecurityDescriptorDacl,
        GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_MODE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::{BOOL, Error as WinError, PCWSTR, PWSTR};

    #[cfg(test)]
    use std::os::windows::io::OwnedHandle;

    #[cfg(test)]
    use windows::Win32::Foundation::GENERIC_READ;
    #[cfg(test)]
    use windows::Win32::Security::Authorization::{
        ConvertStringSidToSidW, EXPLICIT_ACCESS_W, GetExplicitEntriesFromAclW, GetSecurityInfo,
        SET_ACCESS, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
    };
    #[cfg(test)]
    use windows::Win32::Security::{
        GetSecurityDescriptorControl, NO_INHERITANCE, OWNER_SECURITY_INFORMATION,
        SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    #[cfg(test)]
    use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    use super::{cleanup_temp_file, with_cleanup_error};

    /// Windows SDK 没有命名常量；0 表示创建到关闭期间不共享给其它打开者。
    const FILE_SHARE_EXCLUSIVE: FILE_SHARE_MODE = FILE_SHARE_MODE(0);
    /// 创建独占临时文件名冲突时的最大重试次数（随机后缀碰撞概率极低）。
    const MAX_TEMP_NAME_ATTEMPTS: usize = 16;

    /// 以 `CREATE_NEW` 创建带 owner-only DACL 的临时 token 文件，并在同一句柄写入 token。
    pub(super) fn write_new_temp_token_file(target: &Path, token: &str) -> io::Result<PathBuf> {
        let sd = owner_only_security_descriptor()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL::from(false),
        };
        let (temp_path, handle) = create_exclusive_temp_file(target, &sa)?;
        // SAFETY: CreateFileW 成功返回唯一所有权的有效句柄，转交 File 管理并随 drop 关闭。
        let mut file = unsafe { std::fs::File::from_raw_handle(handle.0) };
        if let Err(error) = write_token_and_sync(&mut file, token) {
            drop(file);
            return Err(with_cleanup_error(
                error,
                format!("写入临时 token 文件失败（{}）", temp_path.display()),
                cleanup_temp_file(&temp_path),
            ));
        }
        drop(file);
        Ok(temp_path)
    }

    /// 用 `CREATE_NEW` 重试直到创建唯一随机名临时文件（带创建时安全描述符）。
    fn create_exclusive_temp_file(
        target: &Path,
        sa: &SECURITY_ATTRIBUTES,
    ) -> io::Result<(PathBuf, HANDLE)> {
        let mut last_error = None;
        for _ in 0..MAX_TEMP_NAME_ATTEMPTS {
            let temp_path = super::temp_file_path(target);
            let wide = wide_win32_path(&temp_path)?;
            // SAFETY: wide 以 NUL 结尾；sa 在调用期间有效；CREATE_NEW + 独占共享创建新文件。
            match unsafe {
                CreateFileW(
                    PCWSTR::from_raw(wide.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_EXCLUSIVE,
                    Some(sa),
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(handle) => return Ok((temp_path, handle)),
                Err(error) if is_create_collision(&error) => last_error = Some(error),
                Err(error) => return Err(api_error_at("CreateFileW", &temp_path, error)),
            }
        }
        let detail = last_error.map_or_else(|| "未知错误".to_string(), |error| error.to_string());
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("创建临时 token 文件失败（{MAX_TEMP_NAME_ATTEMPTS} 次随机名均冲突）：{detail}"),
        ))
    }

    /// 在同一文件句柄上写入 token 并刷盘。
    fn write_token_and_sync(file: &mut std::fs::File, token: &str) -> io::Result<()> {
        file.write_all(token.as_bytes())?;
        file.sync_all()
    }

    /// 判断 `CreateFileW` 的失败是否仅为临时文件名已存在（`CREATE_NEW` 冲突）。
    fn is_create_collision(error: &WinError) -> bool {
        let code = error.code().0 as u32 & 0xFFFF;
        code == ERROR_FILE_EXISTS.0 || code == ERROR_ALREADY_EXISTS.0
    }

    /// 把已有 token 文件的 DACL 设为 protected 且只允许当前用户完全控制。
    pub(super) fn tighten_file_acl(path: &Path) -> io::Result<()> {
        let sd = owner_only_security_descriptor()?;
        let dacl = extract_dacl(&sd)?;
        let wide = wide_win32_path(path)?;
        let handle = open_existing_file_for_acl(&wide, path)?;
        // SAFETY: handle 具备 WRITE_DAC；dacl 在 sd guard 生命周期内有效。
        let code = unsafe {
            SetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            )
        };
        if code != ERROR_SUCCESS {
            return Err(win32_code_error("SetSecurityInfo", code));
        }
        Ok(())
    }

    /// 构造等价 SDDL `O:<sid>D:P(A;;FA;;;<sid>)` 的自相对安全描述符（当前用户 owner-only）。
    fn owner_only_security_descriptor() -> io::Result<LocalMemGuard> {
        let sid = current_user_sid()?;
        let sid_psid = PSID(sid.as_ptr().cast_mut().cast::<c_void>());
        let sid_text = sid_to_string(sid_psid)?;
        let sddl = format!("O:{sid_text}D:P(A;;FA;;;{sid_text})");
        let wide = wide_str(&sddl);
        let mut sd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
        // SAFETY: SDDL 以 UTF-16 NUL 结尾；成功时 sd 由 LocalAlloc 分配，由 LocalMemGuard 释放。
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR::from_raw(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|error| {
            api_error(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW",
                error,
            )
        })?;
        if sd.0.is_null() {
            return Err(io::Error::other(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW 返回空安全描述符",
            ));
        }
        Ok(LocalMemGuard(sd.0))
    }

    /// 把当前用户 SID 转成字符串（`S-1-5-...`）；不记录日志。
    fn sid_to_string(sid: PSID) -> io::Result<String> {
        let mut raw = PWSTR::null();
        // SAFETY: sid 在调用期间有效；成功后 raw 指向 LocalAlloc 字符串，由 guard 释放。
        unsafe { ConvertSidToStringSidW(sid, &mut raw) }
            .map_err(|error| api_error("ConvertSidToStringSidW", error))?;
        if raw.is_null() {
            return Err(io::Error::other("ConvertSidToStringSidW 返回空字符串"));
        }
        let _guard = LocalMemGuard(raw.0.cast::<c_void>());
        // SAFETY: raw 为系统返回的以 NUL 结尾 UTF-16 字符串。
        Ok(unsafe { raw.display().to_string() })
    }

    /// 从安全描述符中提取 DACL 引用；调用方必须保证安全描述符在引用使用期间存活。
    fn extract_dacl(sd: &LocalMemGuard) -> io::Result<&ACL> {
        let mut present = BOOL::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut defaulted = BOOL::default();
        // SAFETY: sd 持有有效自相对安全描述符；输出指针指向其内部内存。
        unsafe {
            GetSecurityDescriptorDacl(
                PSECURITY_DESCRIPTOR(sd.0),
                &mut present,
                &mut dacl,
                &mut defaulted,
            )
        }
        .map_err(|error| api_error("GetSecurityDescriptorDacl", error))?;
        if !present.as_bool() || dacl.is_null() {
            return Err(io::Error::other("owner-only 安全描述符缺少 DACL"));
        }
        // SAFETY: 上方已确认 dacl 非空且属于 sd 的内存。
        Ok(unsafe { &*dacl })
    }

    /// 打开已有文件以重设 DACL：需要 READ_CONTROL + WRITE_DAC。
    fn open_existing_file_for_acl(wide: &[u16], display_path: &Path) -> io::Result<HandleGuard> {
        open_existing_file(
            wide,
            display_path,
            READ_CONTROL.0 | WRITE_DAC.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        )
    }

    /// 以 `OPEN_EXISTING` 打开已有文件并返回自动关闭的句柄守卫。
    fn open_existing_file(
        wide: &[u16],
        display_path: &Path,
        access: u32,
        share_mode: FILE_SHARE_MODE,
    ) -> io::Result<HandleGuard> {
        // SAFETY: wide 以 NUL 结尾有效；调用方按所需访问与共享模式打开已有文件。
        let handle = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                access,
                share_mode,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|error| api_error_at("CreateFileW", display_path, error))?;
        Ok(HandleGuard(handle))
    }

    /// 查询当前进程 token 的用户 SID，复制到按 `u32` 对齐的缓冲中。
    fn current_user_sid() -> io::Result<Vec<u32>> {
        let mut token = HANDLE::default();
        // SAFETY: GetCurrentProcess 返回伪句柄；OpenProcessToken 输出有效 token 句柄。
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|error| api_error("OpenProcessToken", error))?;
        let token = HandleGuard(token);
        let buffer = token_user_buffer(&token)?;
        // SAFETY: buffer 按 usize 对齐且容量满足 TOKEN_USER；SID 指向其内部。
        let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        copy_sid_to_words(token_user.User.Sid)
    }

    /// 读取当前进程 token 的 `TokenUser` 信息到对齐缓冲区。
    fn token_user_buffer(token: &HandleGuard) -> io::Result<Vec<usize>> {
        // 先查询所需缓冲区长度；缓冲区不足时 API 返回错误并写入长度。
        let mut needed = 0u32;
        // SAFETY: 空缓冲区探测长度，系统写入 needed 并返回缓冲区不足。
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::other("GetTokenInformation 未返回所需缓冲区长度"));
        }
        let mut buffer = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        // SAFETY: buffer 至少 needed 字节且按 usize 对齐；token 句柄有效。
        unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            )
        }
        .map_err(|error| api_error("GetTokenInformation", error))?;
        Ok(buffer)
    }

    /// 把 token 用户 SID 复制到按 `u32` 对齐的独立缓冲（脱离 token 缓冲区生命周期）。
    fn copy_sid_to_words(sid: PSID) -> io::Result<Vec<u32>> {
        if sid.is_invalid() {
            return Err(io::Error::other("当前进程 token 未包含有效用户 SID"));
        }
        // SAFETY: sid 为有效 SID 指针，GetLengthSid 返回其字节长度。
        let len = unsafe { GetLengthSid(sid) } as usize;
        if len == 0 {
            return Err(io::Error::other("当前用户 SID 长度为 0"));
        }
        // SAFETY: sid 由调用方保证在调用期间有效，len 由系统返回。
        let bytes = unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), len) };
        let mut owned = vec![0u32; len.div_ceil(size_of::<u32>())];
        // SAFETY: owned 按 u32 对齐且向上取整后至少容纳 len 字节。
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), owned.as_mut_ptr().cast::<u8>(), len);
        }
        Ok(owned)
    }

    /// 把路径转成以 NUL 结尾的 Win32 verbatim 宽字符路径（支持 >260 / UNC / 非 ASCII）。
    fn wide_win32_path(path: &Path) -> io::Result<Vec<u16>> {
        let absolute = std::path::absolute(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("解析 token 文件绝对路径失败（{}）：{error}", path.display()),
            )
        })?;
        let units: Vec<u16> = absolute.as_os_str().encode_wide().collect();
        let verbatim_prefix: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        let unc_prefix: [u16; 8] = [
            b'\\' as u16,
            b'\\' as u16,
            b'?' as u16,
            b'\\' as u16,
            b'U' as u16,
            b'N' as u16,
            b'C' as u16,
            b'\\' as u16,
        ];
        let mut wide = Vec::with_capacity(units.len() + unc_prefix.len());
        if units.starts_with(&verbatim_prefix) {
            wide.extend_from_slice(&units);
        } else if units.starts_with(&verbatim_prefix[..2]) {
            // UNC `\\server\share\...` -> `\\?\UNC\server\share\...`。
            wide.extend_from_slice(&unc_prefix);
            wide.extend_from_slice(&units[2..]);
        } else {
            // 绝对盘符路径 `C:\...` -> `\\?\C:\...`。
            wide.extend_from_slice(&verbatim_prefix);
            wide.extend_from_slice(&units);
        }
        wide.push(0);
        Ok(wide)
    }

    /// 把文本编码为以 NUL 结尾的 UTF-16（SDDL / 字符串 SID）。
    fn wide_str(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 把 `windows` 返回的错误转换为 `io::Error`（保留 Win32 错误文本）。
    fn api_error(operation: &str, error: WinError) -> io::Error {
        io::Error::other(format!("{operation} 失败: {error}"))
    }

    /// 把 `windows` 返回的错误带路径转换为 `io::Error`（保留 Win32 错误文本）。
    fn api_error_at(operation: &str, path: &Path, error: WinError) -> io::Error {
        io::Error::other(format!("{operation} 失败（{}）：{error}", path.display()))
    }

    /// 把直接返回 `WIN32_ERROR` 的 API 错误转换为 `io::Error`。
    fn win32_code_error(operation: &str, code: WIN32_ERROR) -> io::Error {
        io::Error::other(format!("{operation} 失败（Win32 错误 {}）", code.0))
    }

    /// 进程 token 句柄守卫：离开作用域时 `CloseHandle`。
    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 句柄由本 guard 独占拥有且只关闭一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// `LocalAlloc` 内存守卫（ACL / 安全描述符 / 显式条目）：离开作用域时 `LocalFree`。
    struct LocalMemGuard(*mut c_void);

    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 指针由本 guard 独占拥有且只释放一次。
                let _ = unsafe { LocalFree(Some(HLOCAL(self.0))) };
            }
        }
    }

    /// 测试读取到的文件 ACL 摘要。
    #[cfg(test)]
    pub(super) struct FileAcl {
        /// 文件 owner 的二进制 SID。
        pub owner: Vec<u8>,
        /// 是否存在 DACL（`NULL` DACL 不算）。
        pub dacl_present: bool,
        /// 是否设置 `SE_DACL_PROTECTED`（去掉继承；测试主断言）。
        pub protected: bool,
        /// DACL 条目（来自 `GetExplicitEntriesFromAclW`）。
        pub entries: Vec<AclEntry>,
    }

    /// 测试读取到的单个 ACL 条目摘要。
    #[cfg(test)]
    pub(super) struct AclEntry {
        /// trustee 的二进制 SID。
        pub sid: Vec<u8>,
        /// `ACCESS_MODE` 原始值。
        pub access_mode: i32,
        /// 访问掩码。
        pub access_permissions: u32,
        /// ACE 对子对象的继承标志原始值（`grfInheritance`，非 ACE 来源标记）。
        pub inheritance: u32,
    }

    /// 当前用户 SID 的二进制字节（测试比对用）。
    #[cfg(test)]
    pub(super) fn current_user_sid_bytes() -> io::Result<Vec<u8>> {
        let words = current_user_sid()?;
        Ok(words.into_iter().flat_map(u32::to_le_bytes).collect())
    }

    /// 读取文件 DACL 的 protected 标志与全部条目（测试用，经句柄读取以支持长路径）。
    #[cfg(test)]
    pub(super) fn inspect_file_acl(path: &Path) -> io::Result<FileAcl> {
        let wide = wide_win32_path(path)?;
        let handle = open_existing_file(
            &wide,
            path,
            READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        )?;
        query_file_acl(handle.0)
    }

    /// 通过具备 READ_CONTROL 的句柄查询 owner、DACL protected 标志与条目。
    #[cfg(test)]
    fn query_file_acl(handle: HANDLE) -> io::Result<FileAcl> {
        let mut sd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut owner = PSID(std::ptr::null_mut());
        // SAFETY: handle 具备 READ_CONTROL；成功时 sd 由 LocalMemGuard 释放。
        let code = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut dacl),
                None,
                Some(&mut sd),
            )
        };
        if code != ERROR_SUCCESS {
            return Err(win32_code_error("GetSecurityInfo", code));
        }
        let _sd_guard = LocalMemGuard(sd.0);
        let owner = sid_bytes(owner)?;
        let protected = dacl_is_protected(sd)?;
        let entries = if dacl.is_null() {
            Vec::new()
        } else {
            read_explicit_entries(dacl)?
        };
        Ok(FileAcl {
            owner,
            dacl_present: !dacl.is_null(),
            protected,
            entries,
        })
    }

    /// 复制有效 SID 的二进制字节。
    #[cfg(test)]
    fn sid_bytes(sid: PSID) -> io::Result<Vec<u8>> {
        if sid.is_invalid() {
            return Err(io::Error::other("SID 指针为空"));
        }
        // SAFETY: sid 为有效 SID 指针，GetLengthSid 返回合法长度。
        let len = unsafe { GetLengthSid(sid) } as usize;
        if len == 0 {
            return Err(io::Error::other("SID 长度为 0"));
        }
        // SAFETY: sid 由调用方保证有效，len 由系统返回。
        Ok(unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), len) }.to_vec())
    }

    /// 读取安全描述符的 `SE_DACL_PROTECTED` 标志。
    #[cfg(test)]
    fn dacl_is_protected(sd: PSECURITY_DESCRIPTOR) -> io::Result<bool> {
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: sd 为有效安全描述符。
        unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }
            .map_err(|error| api_error("GetSecurityDescriptorControl", error))?;
        Ok((control & SE_DACL_PROTECTED.0) != 0)
    }

    /// 读取 DACL 中的全部显式/继承条目。
    #[cfg(test)]
    fn read_explicit_entries(dacl: *const ACL) -> io::Result<Vec<AclEntry>> {
        let mut count = 0u32;
        let mut raw_entries: *mut EXPLICIT_ACCESS_W = std::ptr::null_mut();
        // SAFETY: dacl 为有效 DACL；成功时 raw_entries 由 LocalMemGuard 释放。
        let code = unsafe { GetExplicitEntriesFromAclW(dacl, &mut count, &mut raw_entries) };
        if code != ERROR_SUCCESS {
            return Err(win32_code_error("GetExplicitEntriesFromAclW", code));
        }
        let _entries_guard = LocalMemGuard(raw_entries.cast::<c_void>());
        let mut entries = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            // SAFETY: 系统返回连续 count 个 EXPLICIT_ACCESS_W 条目。
            let entry = unsafe { &*raw_entries.add(index) };
            entries.push(acl_entry_summary(entry)?);
        }
        Ok(entries)
    }

    /// 把单个 `EXPLICIT_ACCESS_W` 映射为测试摘要。
    #[cfg(test)]
    fn acl_entry_summary(entry: &EXPLICIT_ACCESS_W) -> io::Result<AclEntry> {
        let sid = PSID(entry.Trustee.ptstrName.0.cast::<c_void>());
        Ok(AclEntry {
            sid: sid_bytes(sid)?,
            access_mode: entry.grfAccessMode.0,
            access_permissions: entry.grfAccessPermissions,
            inheritance: entry.grfInheritance.0,
        })
    }

    /// 持有目标文件的只读句柄但不共享 DELETE，用于测试 rename 替换失败路径。
    #[cfg(test)]
    pub(super) fn lock_file_without_delete_share(path: &Path) -> io::Result<OwnedHandle> {
        let wide = wide_win32_path(path)?;
        // SAFETY: wide 有效；不共享 DELETE，使后续 rename 替换目标失败。
        let handle = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|error| api_error_at("CreateFileW", path, error))?;
        // SAFETY: CreateFileW 返回唯一所有权的有效句柄，交给 OwnedHandle 关闭。
        Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    /// 给测试文件构造一个宽 ACL：未受保护且含 Everyone 完全控制 ACE（测试前置条件）。
    #[cfg(test)]
    pub(super) fn set_weak_everyone_acl(path: &Path) -> io::Result<Vec<u8>> {
        let (new_dacl, sid_bytes) = weak_everyone_dacl()?;
        let wide = wide_win32_path(path)?;
        let handle = open_existing_file_for_acl(&wide, path)?;
        // SAFETY: handle 具备 WRITE_DAC；new_dacl 在 guard 生命周期内有效。
        let code = unsafe {
            SetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_dacl.0.cast::<ACL>()),
                None,
            )
        };
        if code != ERROR_SUCCESS {
            return Err(win32_code_error("SetSecurityInfo", code));
        }
        Ok(sid_bytes)
    }

    /// 构造只含 Everyone 完全控制 ACE 的宽 DACL 与 Everyone SID 字节。
    #[cfg(test)]
    fn weak_everyone_dacl() -> io::Result<(LocalMemGuard, Vec<u8>)> {
        let (_sid_guard, sid_bytes, entry) = everyone_explicit_entry()?;
        let mut new_dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: 单条显式条目合法；成功时 new_dacl 由 LocalMemGuard 释放。
        let code =
            unsafe { SetEntriesInAclW(Some(std::slice::from_ref(&entry)), None, &mut new_dacl) };
        if code != ERROR_SUCCESS {
            return Err(win32_code_error("SetEntriesInAclW", code));
        }
        if new_dacl.is_null() {
            return Err(io::Error::other("SetEntriesInAclW 返回空 DACL"));
        }
        Ok((LocalMemGuard(new_dacl.cast::<c_void>()), sid_bytes))
    }

    /// 构造 Everyone SID 句柄守卫、SID 字节与完全控制显式条目。
    #[cfg(test)]
    fn everyone_explicit_entry() -> io::Result<(LocalMemGuard, Vec<u8>, EXPLICIT_ACCESS_W)> {
        let everyone_text = wide_str("S-1-1-0");
        let mut everyone_sid = PSID(std::ptr::null_mut());
        // SAFETY: 字符串以 NUL 结尾；成功时 everyone_sid 由 LocalMemGuard 释放。
        unsafe {
            ConvertStringSidToSidW(PCWSTR::from_raw(everyone_text.as_ptr()), &mut everyone_sid)
        }
        .map_err(|error| api_error("ConvertStringSidToSidW", error))?;
        let sid_guard = LocalMemGuard(everyone_sid.0);
        let sid = PSID(sid_guard.0);
        let sid_bytes = sid_bytes(sid)?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: PWSTR::from_raw(sid.0.cast::<u16>()),
                ..TRUSTEE_W::default()
            },
        };
        Ok((sid_guard, sid_bytes, entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_env_keeps_explicit_config_dir_and_never_derives_one() {
        // 即使环境里存在 TERMX_CONFIG_DIR / HOME / APPDATA 等变量，
        // 显式传入的目录也不会被覆盖，更不会回退到平台默认目录。
        let config = ServiceConfig::from_env_with(PathBuf::from("/explicit/termx"), |key| {
            matches!(
                key,
                "TERMX_CONFIG_DIR" | "HOME" | "APPDATA" | "XDG_CONFIG_HOME"
            )
            .then(|| OsString::from("/should/not/be/used"))
        });
        assert_eq!(config.config_dir, PathBuf::from("/explicit/termx"));

        // 空环境同样不会改变显式目录。
        let empty_env = ServiceConfig::from_env_with(PathBuf::from("/only/source"), |_| None);
        assert_eq!(empty_env.config_dir, PathBuf::from("/only/source"));
    }

    #[test]
    fn idle_tick_interval_reads_env_with_default_fallback() {
        let default = idle_tick_interval_from_env(|_| None);
        assert_eq!(default, DEFAULT_IDLE_TICK_INTERVAL);

        let custom = idle_tick_interval_from_env(|key| {
            (key == TERMX_IDLE_TICK_MS_ENV).then(|| OsString::from("25"))
        });
        assert_eq!(custom, Duration::from_millis(25));

        // 0 / 非法值 / 空白一律回退默认，避免 0 周期让 interval panic。
        for invalid in ["0", "abc", "  "] {
            let fallback = idle_tick_interval_from_env(|key| {
                (key == TERMX_IDLE_TICK_MS_ENV).then(|| OsString::from(invalid))
            });
            assert_eq!(fallback, DEFAULT_IDLE_TICK_INTERVAL, "非法值 {invalid:?}");
        }
    }

    #[test]
    fn ssh_history_limit_reads_env_and_allows_zero() {
        let default = ServiceConfig::new(PathBuf::from("/tmp/termx"));
        assert_eq!(default.ssh_history_limit, 64);

        let custom = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
            (key == TERMX_SSH_HISTORY_LIMIT_ENV).then(|| OsString::from("4"))
        });
        assert_eq!(custom.ssh_history_limit, 4);

        let disabled = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
            (key == TERMX_SSH_HISTORY_LIMIT_ENV).then(|| OsString::from("0"))
        });
        assert_eq!(disabled.ssh_history_limit, 0, "0 表示禁用历史");

        for invalid in ["abc", "-1", "  "] {
            let fallback = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
                (key == TERMX_SSH_HISTORY_LIMIT_ENV).then(|| OsString::from(invalid))
            });
            assert_eq!(fallback.ssh_history_limit, 64, "非法值 {invalid:?}");
        }
    }

    #[test]
    fn exec_timeout_reads_env_with_default_and_cap() {
        let default = ServiceConfig::new(PathBuf::from("/tmp/termx"));
        assert_eq!(default.exec_timeout, DEFAULT_EXEC_TIMEOUT_MS);
        assert_eq!(default.exec_timeout, 5_000);

        let custom = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
            (key == TERMX_EXEC_TIMEOUT_MS_ENV).then(|| OsString::from("250"))
        });
        assert_eq!(custom.exec_timeout, 250);

        // 0 表示不等待，必须保留而不是回退默认。
        let zero = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
            (key == TERMX_EXEC_TIMEOUT_MS_ENV).then(|| OsString::from("0"))
        });
        assert_eq!(zero.exec_timeout, 0);

        // 超过协议上限时钳到上限。
        let capped = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
            (key == TERMX_EXEC_TIMEOUT_MS_ENV).then(|| OsString::from("900001"))
        });
        assert_eq!(capped.exec_timeout, RUN_TIMEOUT_MAX_MS);

        for invalid in ["abc", "-1", "  "] {
            let fallback = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
                (key == TERMX_EXEC_TIMEOUT_MS_ENV).then(|| OsString::from(invalid))
            });
            assert_eq!(
                fallback.exec_timeout, DEFAULT_EXEC_TIMEOUT_MS,
                "非法值 {invalid:?}"
            );
        }
    }

    #[test]
    fn default_config_uses_ephemeral_loopback_address() {
        let config = ServiceConfig::new(PathBuf::from("/tmp/termx"));
        assert_eq!(config.bind_addr, DEFAULT_BIND_ADDR);
        assert!(config.bind_addr.ip().is_loopback());
        assert_eq!(config.bind_addr.port(), 0);
        assert_eq!(
            config.token_path(),
            PathBuf::from("/tmp/termx").join(TOKEN_FILE_NAME)
        );
        assert_eq!(
            config.port_path(),
            PathBuf::from("/tmp/termx").join(PORT_FILE_NAME)
        );
        assert_eq!(config.ssh_history_limit, DEFAULT_SSH_HISTORY_LIMIT);
        assert_eq!(config.ssh_history_limit, 64);
        assert_eq!(
            config.clone().with_ssh_history_limit(4).ssh_history_limit,
            4
        );
        assert_eq!(
            config.subscriber_queue_capacity,
            DEFAULT_SUBSCRIBER_QUEUE_CAPACITY
        );
        assert_eq!(
            config
                .clone()
                .with_subscriber_queue_capacity(2)
                .subscriber_queue_capacity,
            2
        );
        assert_eq!(
            config
                .clone()
                .with_subscriber_queue_capacity(0)
                .subscriber_queue_capacity,
            1,
            "订阅队列容量至少为 1"
        );
        assert!(config.token_file.is_none());
        assert!(!config.log_enabled);
        assert!(config.log_dir.is_none());
        assert_eq!(config.log_max_days, DEFAULT_LOG_MAX_DAYS);
        assert_eq!(config.web_port, 0, "默认不启动 Web 服务");
        assert!(!config.web_allow_remote, "默认仅回环");
        assert!(config.web_password.is_none());
        assert_eq!(config.max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
        assert_eq!(
            config.clone().with_max_frame_bytes(0).max_frame_bytes,
            1,
            "帧上限至少为 1"
        );
        assert_eq!(config.idle_tick_interval, DEFAULT_IDLE_TICK_INTERVAL);
        assert_eq!(
            config
                .clone()
                .with_idle_tick_interval(Duration::from_millis(50))
                .idle_tick_interval,
            Duration::from_millis(50)
        );
        assert_eq!(
            config
                .clone()
                .with_idle_tick_interval(Duration::ZERO)
                .idle_tick_interval,
            Duration::from_millis(1),
            "0 周期应抬到 1ms"
        );

        let custom = PathBuf::from("/tmp/custom-token");
        let with_file = config.with_token_file(custom.clone());
        assert_eq!(with_file.token_path(), custom);
    }

    #[test]
    fn token_resolution_priority_is_file_then_env_then_default() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");

        // TERMX_TOKEN 优先于默认 token 文件，且不落盘。
        let env_config = ServiceConfig::new(dir.path().join("env"));
        let token = load_token_with_env(&env_config, |key| {
            (key == TERMX_TOKEN_ENV).then(|| OsString::from("env-token"))
        })
        .expect("应使用环境变量 token");
        assert_eq!(token, "env-token");
        assert!(!env_config.token_path().exists(), "环境变量 token 不应落盘");

        // --token-file 覆盖优先于 TERMX_TOKEN。
        let file_path = dir.path().join("custom-token");
        std::fs::write(&file_path, "file-token").expect("写入测试 token 失败");
        let file_config = ServiceConfig::new(dir.path().join("file")).with_token_file(file_path);
        let token = load_token_with_env(&file_config, |key| {
            (key == TERMX_TOKEN_ENV).then(|| OsString::from("env-token"))
        })
        .expect("应使用文件 token");
        assert_eq!(token, "file-token");

        // 都没有时生成默认文件并复用，临时文件不残留。
        let default_config = ServiceConfig::new(dir.path().join("default"));
        let first = load_token_with_env(&default_config, |_| None).expect("应生成 token");
        let second = load_token_with_env(&default_config, |_| None).expect("应复用 token");
        assert_eq!(first, second);
        assert!(default_config.token_path().exists());
        let leftovers: Vec<String> = std::fs::read_dir(&default_config.config_dir)
            .expect("读取配置目录失败")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    /// 断言 token 文件 ACL 为 protected 且仅含当前用户一个完全控制 ACE。
    #[cfg(windows)]
    fn assert_owner_only_token_file(path: &Path) {
        // GetExplicitEntriesFromAclW 把 ACCESS_ALLOWED ACE 映射为 GRANT_ACCESS。
        use windows::Win32::Security::Authorization::GRANT_ACCESS;
        use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

        let acl = token_acl::inspect_file_acl(path).expect("读取 token 文件 ACL 失败");
        assert!(acl.dacl_present, "token 文件必须存在非 NULL DACL");
        assert!(
            acl.protected,
            "主断言：token 文件 DACL 必须为 protected（无继承 ACE）"
        );
        let expected_sid = token_acl::current_user_sid_bytes().expect("读取当前用户 SID 失败");
        assert_eq!(acl.owner, expected_sid, "文件 owner 必须为当前用户 SID");
        assert_eq!(
            acl.entries.len(),
            1,
            "token 文件 DACL 只应包含当前用户一个 ACE，实际 {} 个",
            acl.entries.len()
        );
        let entry = &acl.entries[0];
        assert_eq!(entry.sid, expected_sid, "ACE 必须属于当前用户 SID");
        assert_eq!(
            entry.access_mode, GRANT_ACCESS.0,
            "ACE 应为 allow（ACCESS_ALLOWED）"
        );
        assert_eq!(
            entry.access_permissions, FILE_ALL_ACCESS.0,
            "当前用户 ACE 应为完全控制"
        );
        // grfInheritance 是 ACE 对子对象的继承标志（NO_INHERITANCE=0），
        // 不是 ACE 来源；是否含继承 ACE 由 protected + entries.len() 断言覆盖。
        assert_eq!(
            entry.inheritance, 0,
            "ACE 的 grfInheritance 应为 NO_INHERITANCE（不向子对象继承）"
        );
    }

    /// 列出目录下文件名以 `.tmp` 结尾的残留项。
    #[cfg(windows)]
    fn tmp_file_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("读取目录失败")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn windows_default_token_file_gets_owner_only_acl() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let config = ServiceConfig::new(dir.path().to_path_buf());
        let token = load_token_with_env(&config, |_| None).expect("应生成默认 token");
        let path = config.token_path();

        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("读取 token 文件失败")
                .trim(),
            token
        );
        assert_owner_only_token_file(&path);
        let leftovers = tmp_file_leftovers(&config.config_dir);
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_custom_token_file_with_unicode_path_gets_owner_only_acl() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        // 不存在的父目录（含非 ASCII 名称）应自动创建，路径按 UTF-16 传给 Win32。
        let token_file = dir.path().join("自定义目录").join("令牌-token");
        assert!(!token_file.parent().expect("应有父目录").exists());
        let config =
            ServiceConfig::new(dir.path().join("config")).with_token_file(token_file.clone());

        let token =
            load_token_with_env(&config, |_| None).expect("应生成 --token-file 自定义路径 token");
        assert_eq!(
            std::fs::read_to_string(&token_file)
                .expect("读取 token 文件失败")
                .trim(),
            token
        );
        assert_owner_only_token_file(&token_file);

        // 复用已有文件时保持内容不变且仍为 owner-only ACL；--token-file 优先于 TERMX_TOKEN。
        let reused = load_token_with_env(&config, |key| {
            (key == TERMX_TOKEN_ENV).then(|| OsString::from("env-token"))
        })
        .expect("应复用文件 token");
        assert_eq!(reused, token);
        assert_owner_only_token_file(&token_file);
        let leftovers = tmp_file_leftovers(token_file.parent().expect("应有父目录"));
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_reuse_existing_token_retightens_acl_without_changing_content() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("token");
        std::fs::write(&path, "existing-token\n").expect("写入测试 token 失败");
        let everyone_sid = token_acl::set_weak_everyone_acl(&path).expect("构造宽 ACL 失败");
        let before = token_acl::inspect_file_acl(&path).expect("读取宽 ACL 失败");
        assert!(
            before.entries.iter().any(|entry| entry.sid == everyone_sid),
            "前置条件：测试文件 ACL 应包含 Everyone"
        );

        let config = ServiceConfig::new(dir.path().to_path_buf());
        let token = load_token_with_env(&config, |_| None).expect("应复用已有 token");
        assert_eq!(token, "existing-token", "复用不得改变 token 内容");
        assert_eq!(
            std::fs::read_to_string(&path).expect("读取 token 文件失败"),
            "existing-token\n",
            "复用路径不得重写已有 token 文件内容"
        );
        assert_owner_only_token_file(&path);
    }

    #[cfg(windows)]
    #[test]
    fn windows_empty_existing_token_file_is_replaced_with_owner_only_acl() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("token");
        std::fs::write(&path, "").expect("写入空 token 文件失败");
        let everyone_sid = token_acl::set_weak_everyone_acl(&path).expect("构造宽 ACL 失败");
        let before = token_acl::inspect_file_acl(&path).expect("读取宽 ACL 失败");
        assert!(
            before.entries.iter().any(|entry| entry.sid == everyone_sid),
            "前置条件：空文件 ACL 应包含 Everyone"
        );

        let config = ServiceConfig::new(dir.path().to_path_buf());
        let token = load_token_with_env(&config, |_| None).expect("空 token 文件应重新生成");
        assert_eq!(token.len(), 64);
        assert_eq!(
            std::fs::read_to_string(&path).expect("读取 token 文件失败"),
            token
        );
        assert_owner_only_token_file(&path);
        let leftovers = tmp_file_leftovers(&config.config_dir);
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_long_path_token_file_gets_owner_only_acl() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let mut long_dir = dir.path().to_path_buf();
        for index in 0..6 {
            long_dir.push(format!("long-token-dir-{index}-{}", "a".repeat(30)));
        }
        let token_file = long_dir.join("token");
        assert!(
            token_file.as_os_str().len() > 260,
            "测试路径应超过 MAX_PATH"
        );
        let config =
            ServiceConfig::new(dir.path().join("config")).with_token_file(token_file.clone());

        let token = load_token_with_env(&config, |_| None).expect("长路径应能创建 token");
        assert_eq!(
            std::fs::read_to_string(&token_file)
                .expect("读取长路径 token 文件失败")
                .trim(),
            token
        );
        assert_owner_only_token_file(&token_file);

        let reused = load_token_with_env(&config, |_| None).expect("长路径应能复用 token");
        assert_eq!(reused, token);
        assert_owner_only_token_file(&token_file);
        let leftovers = tmp_file_leftovers(&long_dir);
        assert!(
            leftovers.is_empty(),
            "长路径不应残留临时文件: {leftovers:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_failed_rename_keeps_existing_token_intact_and_cleans_temp() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("token");
        std::fs::write(&path, "existing-token").expect("写入测试 token 失败");

        // 目标被不共享 DELETE 的句柄占用：临时文件会按 owner-only ACL 写入，但 rename 替换失败。
        let lock = token_acl::lock_file_without_delete_share(&path).expect("占用目标 token 失败");
        let error = write_token_file(&path, "new-secret-token").expect_err("应返回替换失败错误");
        let message = error.to_string();
        assert!(
            !message.contains("new-secret-token"),
            "错误信息不得泄露 token 明文: {message}"
        );
        assert!(
            message.contains("临时文件无残留") || message.contains("清理临时文件失败"),
            "错误信息应说明临时文件清理结果: {message}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("读取已有 token 失败"),
            "existing-token",
            "替换失败不得破坏已有 token 文件"
        );
        drop(lock);
        let leftovers = tmp_file_leftovers(dir.path());
        assert!(
            leftovers.is_empty(),
            "失败路径不应残留临时文件: {leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_new_and_reused_token_files_are_0600_without_leftovers() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let config = ServiceConfig::new(dir.path().to_path_buf());
        let token = load_token_with_env(&config, |_| None).expect("应生成默认 token");
        let default_path = config.token_path();
        assert_eq!(
            std::fs::metadata(&default_path)
                .expect("读取权限失败")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(&default_path)
                .expect("读取 token 文件失败")
                .trim(),
            token
        );

        // 复用已有 0644 非空 token 文件：内容不变，权限收紧到 0600。
        let custom_path = dir.path().join("custom-token");
        std::fs::write(&custom_path, "existing-unix-token\n").expect("写入测试 token 失败");
        std::fs::set_permissions(&custom_path, std::fs::Permissions::from_mode(0o644))
            .expect("设置 0644 失败");
        let custom_config =
            ServiceConfig::new(dir.path().join("cfg")).with_token_file(custom_path.clone());
        let reused = load_token_with_env(&custom_config, |_| None).expect("应复用已有 token");
        assert_eq!(reused, "existing-unix-token");
        assert_eq!(
            std::fs::read_to_string(&custom_path).expect("读取 token 文件失败"),
            "existing-unix-token\n",
            "复用路径不得重写已有 token 内容"
        );
        assert_eq!(
            std::fs::metadata(&custom_path)
                .expect("读取权限失败")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .expect("读取临时目录失败")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    }

    #[test]
    fn generated_token_is_hex_and_long_enough() {
        let token = generate_token();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn web_password_comes_from_env_and_is_masked_in_debug() {
        let secret = "s3cret-value";
        let config = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
            (key == TERMX_WEB_PASSWORD_ENV).then(|| OsString::from(secret))
        });
        assert_eq!(config.web_password.as_deref(), Some(secret));

        let debug = format!("{config:?}");
        assert!(debug.contains("<redacted>"), "Debug 应标记已遮蔽");
        assert!(!debug.contains(secret), "Debug 不得输出密码明文");

        // 空串与空白视为未配置。
        for empty in ["", "   "] {
            let config = ServiceConfig::from_env_with(PathBuf::from("/tmp/termx"), |key| {
                (key == TERMX_WEB_PASSWORD_ENV).then(|| OsString::from(empty))
            });
            assert!(config.web_password.is_none(), "空值 {empty:?} 不应视为密码");
        }

        let configured = ServiceConfig::new(PathBuf::from("/tmp/termx"))
            .with_web_port(8138)
            .with_web_allow_remote(true)
            .with_web_password(Some("pw".to_string()));
        assert_eq!(configured.web_port, 8138);
        assert!(configured.web_allow_remote);
        assert_eq!(configured.web_password.as_deref(), Some("pw"));
    }

    #[test]
    fn remote_injection_defaults_match_requirement() {
        let config = RemoteInjectionConfig::default();
        assert_eq!(config.consent, InjectionConsentMode::Ask);
        assert_eq!(config.root, "~/.termx");
        assert_eq!(config.paths.helper, "~/.termx/bin/termx-helper");
        assert_eq!(config.paths.pwsh, "~/.termx/runtimes/pwsh");
        assert_eq!(config.paths.bash, "~/.termx/runtimes/bash");
        assert_eq!(config.paths.sh, "~/.termx/runtimes/sh");
        assert_eq!(config.helper_local, "", "默认不自动上传本地 helper");

        let service = ServiceConfig::new(PathBuf::from("/tmp/termx"));
        assert_eq!(service.remote_injection, config);
    }

    #[test]
    fn remote_injection_reads_env_and_derives_paths() {
        let table = [
            (TERMX_REMOTE_INJECTION_CONSENT_ENV, "allow"),
            (TERMX_REMOTE_INJECTION_ROOT_ENV, "/opt/termx"),
        ];
        let config = RemoteInjectionConfig::from_env(&|key: &str| {
            table
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(*value))
        });
        assert_eq!(config.consent, InjectionConsentMode::Allow);
        assert_eq!(config.root, "/opt/termx");
        assert_eq!(config.paths.helper, "/opt/termx/bin/termx-helper");
        assert_eq!(config.paths.pwsh, "/opt/termx/runtimes/pwsh");

        // 单路径覆盖优先于 root 派生；本地 helper 路径单独读取。
        let table = [
            (TERMX_REMOTE_INJECTION_ROOT_ENV, "~/.termx"),
            (
                TERMX_REMOTE_INJECTION_HELPER_ENV,
                "~/.local/bin/termx-helper",
            ),
            (TERMX_REMOTE_INJECTION_SH_ENV, "/opt/sh"),
            (
                TERMX_REMOTE_INJECTION_HELPER_LOCAL_ENV,
                "  /opt/termx/helper  ",
            ),
        ];
        let config = RemoteInjectionConfig::from_env(&|key: &str| {
            table
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(*value))
        });
        assert_eq!(config.paths.helper, "~/.local/bin/termx-helper");
        assert_eq!(config.paths.sh, "/opt/sh");
        assert_eq!(config.paths.pwsh, "~/.termx/runtimes/pwsh");
        assert_eq!(config.helper_local, "/opt/termx/helper");
    }

    #[test]
    fn remote_injection_keeps_invalid_values_and_falls_back_on_empty() {
        let config = RemoteInjectionConfig::from_env(&|key: &str| match key {
            TERMX_REMOTE_INJECTION_CONSENT_ENV => Some(OsString::from("bogus")),
            TERMX_REMOTE_INJECTION_ROOT_ENV => Some(OsString::from("   ")),
            TERMX_REMOTE_INJECTION_HELPER_ENV => Some(OsString::from("relative/helper")),
            _ => None,
        });
        assert_eq!(
            config.consent,
            InjectionConsentMode::Ask,
            "非法模式回退 ask"
        );
        assert_eq!(config.root, "~/.termx", "空 root 保留默认");
        assert_eq!(
            config.paths.helper, "relative/helper",
            "非法路径保留原值，等待连接前校验"
        );

        let configured = RemoteInjectionConfig::new()
            .with_consent(InjectionConsentMode::Deny)
            .with_root("/srv/termx")
            .with_helper_path("/srv/termx/helper");
        assert_eq!(configured.consent, InjectionConsentMode::Deny);
        assert_eq!(configured.root, "/srv/termx");
        assert_eq!(configured.paths.helper, "/srv/termx/helper");
        assert_eq!(configured.paths.bash, "/srv/termx/runtimes/bash");
    }

    /// 构造 SSH 参数；`helper_path` 留空，由计划覆盖或请求自行提供。
    fn ssh_config(upload_helper: bool) -> SshConfig {
        SshConfig {
            host: "example.com".to_string(),
            port: 22,
            user: "alice".to_string(),
            auth: termx_protocol::SshAuth::Password {
                password: "secret".to_string(),
            },
            helper_path: None,
            helper_local_path: upload_helper.then(|| "./termx-helper".to_string()),
            helper_sha256: None,
            upload_helper,
            accept_any_host_key: false,
            host_key_policy: None,
            trusted_host_key: None,
            known_hosts_path: None,
            injection: InjectionPlan::default(),
        }
    }

    #[test]
    fn plan_for_ssh_auto_upload_uses_configured_helper_local() {
        let config = RemoteInjectionConfig::new().with_helper_local("./termx-helper");
        let mut ssh = ssh_config(false);

        config
            .plan_for_ssh(&mut ssh, false, true)
            .expect("默认路径应合法");
        assert!(ssh.upload_helper, "有本地 helper 时应自动开启上传");
        assert_eq!(
            ssh.helper_local_path.as_deref(),
            Some("./termx-helper"),
            "客户端不再手填本地 helper"
        );
        assert_eq!(
            ssh.helper_path.as_deref(),
            Some("~/.termx/bin/termx-helper")
        );
        assert_eq!(ssh.injection.consent, InjectionConsentMode::Ask);
        assert!(!ssh.injection.allow, "未确认的请求不得自动授权");
        assert_eq!(
            ssh.injection.pwsh.as_deref(),
            Some("~/.termx/runtimes/pwsh")
        );

        let mut confirmed = ssh_config(false);
        config
            .plan_for_ssh(&mut confirmed, true, true)
            .expect("默认路径应合法");
        assert_eq!(confirmed.injection.consent, InjectionConsentMode::Ask);
        assert!(confirmed.injection.allow, "allow 只来自本次请求");
    }

    #[test]
    fn plan_for_ssh_legacy_upload_keeps_request_local_path() {
        let config = RemoteInjectionConfig::new();
        let mut ssh = ssh_config(true);

        config
            .plan_for_ssh(&mut ssh, false, false)
            .expect("旧格式应继续可用");
        assert!(ssh.upload_helper, "旧格式显式上传仍然生效");
        assert_eq!(ssh.helper_local_path.as_deref(), Some("./termx-helper"));
        assert_eq!(
            ssh.helper_path.as_deref(),
            Some("~/.termx/bin/termx-helper")
        );
        assert_eq!(ssh.injection.consent, InjectionConsentMode::Ask);
    }

    #[test]
    fn plan_for_ssh_read_only_mode_forces_deny_without_overriding_path() {
        let config = RemoteInjectionConfig::new().with_consent(InjectionConsentMode::Allow);
        let mut ssh = ssh_config(false);
        ssh.helper_path = Some("/opt/preinstalled/termx-helper".to_string());

        config
            .plan_for_ssh(&mut ssh, true, false)
            .expect("只读模式不校验写入路径");
        assert_eq!(ssh.injection.consent, InjectionConsentMode::Deny);
        assert!(!ssh.injection.allow, "只读模式必须保持未授权");
        assert_eq!(
            ssh.helper_path.as_deref(),
            Some("/opt/preinstalled/termx-helper"),
            "只读模式不得覆盖请求里的已有 helper 路径"
        );
    }

    #[test]
    fn plan_for_ssh_without_helper_local_uses_preinstalled_path() {
        let config = RemoteInjectionConfig::new();
        let mut ssh = ssh_config(false);

        config
            .plan_for_ssh(&mut ssh, true, true)
            .expect("预装路径应合法");
        assert!(!ssh.upload_helper, "没有本地 helper 时不得自动上传");
        assert!(ssh.helper_local_path.is_none());
        assert_eq!(
            ssh.helper_path.as_deref(),
            Some("~/.termx/bin/termx-helper"),
            "回退到配置的远端预装路径"
        );
        assert_eq!(ssh.injection.consent, InjectionConsentMode::Deny);
        assert!(!ssh.injection.allow);
    }

    #[test]
    fn plan_for_ssh_overrides_helper_path_with_configured_value() {
        let config = RemoteInjectionConfig::new()
            .with_helper_path("/srv/termx/bin/helper")
            .with_helper_local("/local/termx-helper");
        let mut ssh = ssh_config(false);
        ssh.helper_path = Some("/request/ignored".to_string());

        config
            .plan_for_ssh(&mut ssh, false, true)
            .expect("自定义路径应合法");
        assert_eq!(ssh.helper_path.as_deref(), Some("/srv/termx/bin/helper"));
        assert_eq!(
            ssh.injection.helper.as_deref(),
            Some("/srv/termx/bin/helper")
        );
    }

    #[test]
    fn plan_for_ssh_rejects_invalid_helper_path() {
        for path in ["relative/helper", "~/../escape", "/srv/../helper", " "] {
            let config = RemoteInjectionConfig::new()
                .with_helper_path(path)
                .with_helper_local("./termx-helper");
            let mut ssh = ssh_config(false);
            assert!(
                config.plan_for_ssh(&mut ssh, true, true).is_err(),
                "路径 {path:?} 应被拒绝"
            );
            assert_eq!(ssh.helper_path, None, "非法路径不得覆盖安装目标: {path:?}");
            assert_eq!(ssh.injection, InjectionPlan::default());
        }
    }

    #[test]
    fn plan_for_ssh_requires_remote_helper_path_when_local_missing() {
        let config = RemoteInjectionConfig::new().with_helper_path("");
        let mut ssh = ssh_config(false);
        assert_eq!(
            config.plan_for_ssh(&mut ssh, true, true),
            Err(InjectionPathError::Empty),
            "本地与远端 helper 都为空时应明确报错"
        );
    }
}
