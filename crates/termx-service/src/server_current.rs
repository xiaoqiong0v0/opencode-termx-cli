//! M1-S3a 生产路径：TCP + 一行 JSON 帧的 `termx/1` manager。
//!
//! 本模块实现 [`CurrentService`]，依赖 `SessionTree`、`ManagedTranscript`、
//! `native_backend` / `managed_backend` 与 `termx-shell-events`；传输为 TCP，
//! 首帧必须是 `hello`，之后每条请求 / 响应 / 事件都是一行 JSON。
//!
//! 接入原生（native）会话、受管（injected）会话、SSH 受管会话与一次性
//! `session.run`（§8.6）；`web.port > 0` 时由 [`crate::web`] 提供本机 HTTP
//! 面板；docker 直连未实现。`session.exec` / `session.transcript` 只在受管
//! （含 SSH helper）会话可用，原生会话返回 `unsupported_in_native`。

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use subtle::ConstantTimeEq as _;
use termx_core::{
    DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT, ManagedSpawn, ManagedSpawnError,
    native_backend::{ProcHandle, relay_events, spawn_native},
    now_rfc3339,
    session_tree::{CreateOutcome, SessionTree, SessionTreeError, resource_warnings},
    spawn_managed,
};
use termx_proc::{
    BarrierHandle, BarrierReport, DEFAULT_BARRIER_TIMEOUT, OutputStream, ProcError, ProcEvent,
    PtyConfig, resource_snapshot,
};
use termx_protocol::{
    PROTOCOL_VERSION, SshConfig,
    contract::{
        AttachParams, AttachResult, AttachView, ClaimParams, CreateParams, CreateResult,
        DetachParams, ErrorCode, Event, ExecParams, ExecResult, HelloParams, HelloResult, Limits,
        PruneParams, PruneResult, RUN_OUTPUT_LIMIT_BYTES, RUN_TIMEOUT_MAX_MS, ReadParams,
        ReadResult, ReleaseParams, Request, ResizeParams, Resources, ResourcesParams,
        ResourcesResult, Response, RunParams, RunResult, RuntimeInfo, RuntimeListResult,
        RuntimeSource, SendParams, Session, SessionRef, SessionRuntime, SignalParams, SimpleResult,
        StatusParams, TerminateParams, TranscriptParams, TranscriptResult, TreeParams, TreeResult,
    },
    from_json, to_json,
};
use termx_runtime::{ResolvedRuntime, RuntimeCatalog, RuntimeError, current_arch, current_platform};
use termx_shell_events::{ShellEvent, ShellEventAck, ShellEventCancel, ShellEventKind};
use termx_ssh::{SHELL_EVENT_PROGRAMS, SshConnectRequest, SshError, SshSession};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use ulid::Ulid;

use crate::{
    config::{
        RemoteInjectionConfig, ServiceConfig, load_or_create_token, write_port_file,
    },
    lock::{LockError, ServiceLock},
    web::WEB_OWNER,
};

/// 服务端标识，随包版本变化。
const SERVER_ID: &str = concat!("termx-service/", env!("CARGO_PKG_VERSION"));
/// 等待首帧 `hello` 的超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// PTY 缺省列数（与 `termx-proc` 缺省一致）。
const DEFAULT_COLS: u16 = 80;
/// PTY 缺省行数（与 `termx-proc` 缺省一致）。
const DEFAULT_ROWS: u16 = 24;
/// 单个连接默认的待发队列容量下限。
const MIN_OUTBOUND_CAPACITY: usize = 1;
/// `session.run` 超时后再次排空已产生输出的时间上限。
const RUN_TIMEOUT_DRAIN: Duration = Duration::from_millis(500);
/// 进程终态后继续排空尾部 Output 的上限；超时只限制 drain，不改变终态事实。
const TERMINAL_DRAIN: Duration = Duration::from_millis(500);
/// `session.run` 返回输出上限（字节，与协议 `RUN_OUTPUT_LIMIT_BYTES` 一致）。
const RUN_OUTPUT_LIMIT: usize = RUN_OUTPUT_LIMIT_BYTES as usize;
/// `session.exec` 轮询命令记录的间隔。
const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// 命令已结束时等待迟到 PTY 输出归因的上限（失效保护，正常由 prompt 渲染字节触发）。
const EXEC_LATE_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
/// `S` 屏障在 service 侧排空 PTY 的上限；须小于 host 的 ack 超时。
const SHELL_SYNC_BARRIER_TIMEOUT: Duration = Duration::from_millis(1000);
/// `S` 屏障后等待对应 `Output` 已真正应用到 transcript 的上限。
const SHELL_SYNC_APPLIED_TIMEOUT: Duration = Duration::from_millis(500);
/// Web 终端活动窗口：窗口内有 `/api/read` 或 `/api/send` 视为 Web xterm 附着，
/// 由 xterm.js 自行应答 DSR，service 不再代答避免双答。
const WEB_ATTACH_ACTIVE_TTL: Duration = Duration::from_secs(5);
/// 命令记录运行中状态字符串（与 §8.3 的状态字符串一致）。
const STATUS_RUNNING: &str = "running";
/// 受管 spawn 注入的配置目录变量（host 接入 relay 用，service 权威）。
const RELAY_CONFIG_DIR_ENV: &str = "TERMX_CONFIG_DIR";
/// 受管 spawn 注入的会话 id 变量（host 接入 relay 用，service 权威）。
const RELAY_SESSION_ID_ENV: &str = "TERMX_SESSION_ID";
/// 受管 spawn 注入的 relay 可执行文件绝对路径变量（可选）。
const RELAY_PATH_ENV: &str = "TERMX_RELAY_PATH";
/// 受管 spawn 注入的 runtime id；relay 据此让 child 继续走受管 runtime。
const RELAY_RUNTIME_ID_ENV: &str = "TERMX_RUNTIME_ID";
/// 受管 spawn 注入的自定义 token 文件路径（仅 service 用 `--token-file` 时）。
const RELAY_TOKEN_FILE_ENV: &str = "TERMX_TOKEN_FILE";
/// 直接 token 环境变量；自定义 token 文件时从 relay 环境移除，避免优先级冲突。
const RELAY_TOKEN_ENV: &str = "TERMX_TOKEN";

/// 每会话进程句柄（PTY 或 stdio）。
pub(crate) type Handle = Arc<Mutex<ProcHandle>>;

/// `session.run` 并发计数键：`None` 表示根（无父会话）。
type OneshotKey = Option<String>;

/// 受管会话的启动计划：解析后的 runtime 与要写入会话的元数据。
struct ManagedPlan {
    /// 规范化 runtime ID。
    runtime_id: String,
    /// catalog 解析结果。
    resolved: ResolvedRuntime,
    /// catalog 版本。
    version: String,
}

/// 受管（injected）会话的运行时资源。
///
/// `barrier` 供 `session.exec`（S4b）与 `S` 同步屏障排空 PTY 输出；`applied_output`
/// 记录 PTY 泵已真正应用的 `Output` 数（对应 `BarrierReport::Drained.output_seq`
/// 的同一序列）；`ack` 用于把 `S` 的屏障结果回写 host；`cancel` 持有事件通道的
/// 取消/清理句柄，会话终止时显式释放以结束监听与泵线程。
struct ManagedResources {
    /// PTY 输出屏障句柄。
    barrier: BarrierHandle,
    /// 已应用到 transcript 的 `Output` 序号（进程事件通道内的单调序列）。
    applied_output: Arc<AtomicU64>,
    /// `S` 同步 ack 句柄。
    ack: ShellEventAck,
    /// 带外事件通道取消句柄。
    cancel: ShellEventCancel,
}

impl ManagedResources {
    /// 释放通道资源：drop `cancel` 关闭监听端点并让 shell 泵退出。
    fn shutdown(self) {
        drop(self.barrier);
        drop(self.cancel);
    }
}

/// 全部连接共享的状态：会话树、进程句柄与 attach 订阅。
pub(crate) struct Shared {
    /// 纯内存会话树。
    tree: SessionTree,
    /// `session_id` -> 进程句柄。
    handles: HashMap<String, Handle>,
    /// 受管会话的运行时资源（`barrier` / ack / 事件通道取消句柄）。
    managed: HashMap<String, ManagedResources>,
    /// `session_id` -> `connection_id` -> 订阅者。
    subscribers: HashMap<String, HashMap<String, Subscriber>>,
    /// 每个父会话当前在途的并发 `session.run` 数量（`None` 为根）。
    oneshot: HashMap<OneshotKey, u32>,
    /// `session.run` 默认超时（ms）。
    run_timeout: u64,
    /// `session.exec` 默认有界等待超时（ms）。
    exec_timeout: u64,
    /// 每会话已广播到的事件高水位（`session_id -> seq`）；用于增量广播与 attach 去重。
    last_seq: HashMap<String, u64>,
    /// 每会话 DSR 扫描尾缓冲（SSH/本地输出可能跨 chunk 拆分 `ESC[6n`）。
    dsr_tail: HashMap<String, Vec<u8>>,
    /// 每会话 Web 终端最近活动时间（轮询/输入）；用于判断 xterm 是否附着应答 DSR。
    web_activity: HashMap<String, Instant>,
    /// 每会话当前输入 lease owner（服务侧镜像，供 DSR 应答条件判定）。
    lease_owners: HashMap<String, String>,
    /// service 配置目录；受管 spawn 据此注入 `TERMX_CONFIG_DIR`。
    config_dir: PathBuf,
    /// 自定义 token 文件绝对路径；`Some` 时注入 `TERMX_TOKEN_FILE`。
    token_file: Option<PathBuf>,
}

impl Shared {
    /// 新建空共享状态。
    fn new(
        limits: Limits,
        read_buffer_bytes: u64,
        run_timeout: u64,
        exec_timeout: u64,
        config_dir: PathBuf,
        token_file: Option<PathBuf>,
    ) -> Self {
        Self {
            tree: SessionTree::with_read_buffer(limits, read_buffer_bytes),
            handles: HashMap::new(),
            managed: HashMap::new(),
            subscribers: HashMap::new(),
            oneshot: HashMap::new(),
            run_timeout,
            exec_timeout,
            last_seq: HashMap::new(),
            dsr_tail: HashMap::new(),
            web_activity: HashMap::new(),
            lease_owners: HashMap::new(),
            config_dir,
            token_file,
        }
    }
}

/// attach 订阅者：连接发帧队列与断连信号。
#[derive(Clone)]
struct Subscriber {
    /// 连接级待发帧队列；事件帧与响应共用同一队列以保证写序。
    events: mpsc::Sender<String>,
    /// 队列满时置 `true`，读循环据此断开该连接。
    disconnect: watch::Sender<bool>,
}

/// 共享状态句柄。
pub(crate) type SharedState = Arc<Mutex<Shared>>;

/// 新 service 的启动错误。
#[derive(Debug, thiserror::Error)]
pub enum CurrentServiceError {
    /// 端口绑定、token/port 文件读写等 I/O 失败。
    #[error("I/O 失败 / I/O error: {0}")]
    Io(#[from] io::Error),
    /// 已有实例持有单实例锁。
    #[error("已有 termx-service 实例在运行 / another termx-service instance is running")]
    LockContended,
    /// 获取单实例锁时的其它 I/O 失败。
    #[error("获取单实例锁失败 / failed to acquire service lock: {0}")]
    Lock(io::Error),
    /// 请求了远程 Web，但未配置登录密码。
    #[error(
        "远程 Web 需要非空 web_password / remote web requires a non-empty web_password (set TERMX_WEB_PASSWORD)"
    )]
    WebRemotePasswordRequired,
}

/// 已绑定的 Web 面板监听器；仅在 `web_port > 0` 时存在。
struct WebHandle {
    /// HTTP 监听器。
    listener: TcpListener,
    /// 实际监听地址。
    addr: SocketAddr,
    /// 登录鉴权状态。
    auth: crate::web::AuthState,
}

/// 从配置目录加载 runtime catalog。
///
/// 加载失败只记录警告并返回空 catalog：旧 cmd/args 路径与 native 会话不受影响，
/// 也不允许因 manifest 缺失或非法导致 service 启动失败。
fn load_runtime_catalog(config: &ServiceConfig) -> Arc<RuntimeCatalog> {
    let dir = config.runtime_dir();
    let (catalog, error) = RuntimeCatalog::load(&dir);
    if let Some(error) = error {
        tracing::warn!(
            %error,
            dir = %dir.display(),
            "runtime catalog 加载失败，保持空 catalog / failed to load runtime catalog; keeping it empty"
        );
    } else {
        tracing::debug!(
            dir = %dir.display(),
            count = catalog.len(),
            "runtime catalog 已加载"
        );
    }
    Arc::new(catalog)
}

/// 按配置绑定 Web 面板监听器。
///
/// `web_port=0` 返回 `None`。`web_allow_remote=false` 只监听 `127.0.0.1`
/// （本机免登录）；`web_allow_remote=true` 监听 `0.0.0.0`，且必须配置非空
/// `web_password`，否则返回 [`CurrentServiceError::WebRemotePasswordRequired`]。
/// 启动日志只打印地址，不打印密码。
async fn bind_web(config: &ServiceConfig) -> Result<Option<WebHandle>, CurrentServiceError> {
    if config.web_port == 0 {
        return Ok(None);
    }
    let (addrinfo, auth) = if config.web_allow_remote {
        let Some(password) = config
            .web_password
            .as_deref()
            .map(str::trim)
            .filter(|password| !password.is_empty())
        else {
            tracing::warn!(
                "web_allow_remote=true 但未配置 TERMX_WEB_PASSWORD，拒绝启动 / remote web requires a password"
            );
            return Err(CurrentServiceError::WebRemotePasswordRequired);
        };
        (
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.web_port),
            crate::web::AuthState::new(Some(password.to_string())),
        )
    } else {
        (
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.web_port),
            crate::web::AuthState::new(config.web_password.clone()),
        )
    };
    let listener = TcpListener::bind(addrinfo).await?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, remote = config.web_allow_remote, "Web 面板已绑定 / web panel bound");
    Ok(Some(WebHandle {
        listener,
        addr,
        auth,
    }))
}

/// 新 service：绑定环回 TCP，按行 JSON 处理 `termx/1` 请求。
pub struct CurrentService {
    /// 监听器。
    listener: TcpListener,
    /// 共享状态。
    shared: SharedState,
    /// 已知 token。
    token: String,
    /// 实际监听地址。
    local_addr: SocketAddr,
    /// 只读 runtime catalog；加载失败时保持空 catalog。
    runtimes: Arc<RuntimeCatalog>,
    /// SSH known_hosts 文件路径（`ServiceConfig::known_hosts_path`）。
    known_hosts_path: std::path::PathBuf,
    /// 远端注入授权与路径配置；SSH 创建时组装 `SshConfig.injection`。
    remote_injection: RemoteInjectionConfig,
    /// 单帧字节上限。
    max_frame_bytes: usize,
    /// 每连接待发队列容量。
    outbound_capacity: usize,
    /// Web 面板监听器；`web_port=0` 时为 `None`。
    web: Option<WebHandle>,
    /// 单实例锁；持有到 run 结束。
    _lock: ServiceLock,
}

impl CurrentService {
    /// 绑定监听地址、获取单实例锁并准备 token / port 文件。
    ///
    /// # 错误
    /// 锁被占用返回 [`CurrentServiceError::LockContended`]；端口绑定、
    /// token/port 文件读写失败返回 [`CurrentServiceError::Io`]。
    pub async fn bind(config: ServiceConfig) -> Result<Self, CurrentServiceError> {
        std::fs::create_dir_all(&config.config_dir)?;
        // relay 从 child cwd 启动；配置目录必须是绝对路径，否则端口/token 会找错。
        let config_dir = std::fs::canonicalize(&config.config_dir).unwrap_or_else(|_| config.config_dir.clone());
        let lock =
            ServiceLock::acquire(&config.service_lock_path()).map_err(|error| match error {
                LockError::Contended => CurrentServiceError::LockContended,
                LockError::Io(error) => CurrentServiceError::Lock(error),
            })?;
        let token = load_or_create_token(&config)?;
        let listener = TcpListener::bind(config.bind_addr).await?;
        let local_addr = listener.local_addr()?;
        write_port_file(&config, local_addr.port())?;
        let web = bind_web(&config).await?;
        let runtimes = load_runtime_catalog(&config);
        let known_hosts_path = config.known_hosts_path();
        let remote_injection = config.remote_injection.clone();
        let max_frame_bytes = config.max_frame_bytes;
        let outbound_capacity = config.subscriber_queue_capacity.max(MIN_OUTBOUND_CAPACITY);
        let limits = config.limits.clone();
        let read_buffer_bytes = config.read_buffer_bytes;
        let run_timeout = config.run_timeout;
        let exec_timeout = config.exec_timeout;
        // relay 从 child cwd 启动，自定义 token 文件路径必须绝对化后再注入。
        let token_file = config.token_file.as_ref().map(|path| {
            let absolute = if path.is_absolute() {
                path.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.clone())
            };
            std::fs::canonicalize(&absolute).unwrap_or(absolute)
        });
        Ok(Self {
            listener,
            shared: Arc::new(Mutex::new(Shared::new(
                limits,
                read_buffer_bytes,
                run_timeout,
                exec_timeout,
                config_dir,
                token_file,
            ))),
            token,
            local_addr,
            runtimes,
            known_hosts_path,
            remote_injection,
            max_frame_bytes,
            outbound_capacity,
            web,
            _lock: lock,
        })
    }

    /// 实际监听地址。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Web 面板实际监听地址；未启用（`web_port=0`）时为 `None`。
    pub fn web_addr(&self) -> Option<SocketAddr> {
        self.web.as_ref().map(|web| web.addr)
    }

    /// 运行 accept 循环直到 `shutdown` 完成，退出前终止全部后端。
    pub async fn run_until<F>(self, shutdown: F) -> Result<(), CurrentServiceError>
    where
        F: Future<Output = ()>,
    {
        let Self {
            listener,
            shared,
            token,
            runtimes,
            known_hosts_path,
            remote_injection,
            max_frame_bytes,
            outbound_capacity,
            web,
            // `local_addr` 只供外部查询，不再参与运行循环。
            local_addr: _,
            // 持有单实例锁直到本函数结束，避免提前释放。
            _lock: _service_lock,
        } = self;
        let (web_stop_tx, web_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let mut web_task = web.map(|web| {
            let router = crate::web::router(
                Arc::clone(&shared),
                Arc::clone(&runtimes),
                known_hosts_path.clone(),
                remote_injection.clone(),
                web.auth,
            );
            tokio::spawn(async move {
                let served = axum::serve(
                    web.listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async {
                    let _ = web_stop_rx.await;
                });
                if let Err(error) = served.await {
                    tracing::warn!(%error, "Web 面板结束 / web panel stopped");
                }
            })
        });
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer)) => {
                            spawn_connection(
                                stream,
                                Some(peer),
                                Arc::clone(&shared),
                                Arc::clone(&runtimes),
                                known_hosts_path.clone(),
                                remote_injection.clone(),
                                token.clone(),
                                max_frame_bytes,
                                outbound_capacity,
                            );
                        }
                        Err(error) => tracing::warn!(%error, "accept 失败"),
                    }
                }
            }
        }
        if let Some(task) = web_task.as_mut() {
            let _ = web_stop_tx.send(());
            // 优雅停等保持有界：长连接不阻止 service 退出。
            if timeout(Duration::from_secs(2), &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        terminate_all(&shared);
        Ok(())
    }
}

/// 为单条连接启动独立任务。
#[allow(clippy::too_many_arguments)]
fn spawn_connection(
    stream: TcpStream,
    peer: Option<SocketAddr>,
    shared: SharedState,
    runtimes: Arc<RuntimeCatalog>,
    known_hosts_path: std::path::PathBuf,
    remote_injection: RemoteInjectionConfig,
    token: String,
    max_frame_bytes: usize,
    outbound_capacity: usize,
) {
    tokio::spawn(async move {
        if let Err(error) = serve(
            stream,
            peer,
            shared,
            runtimes,
            known_hosts_path,
            remote_injection,
            token,
            max_frame_bytes,
            outbound_capacity,
        )
        .await
        {
            tracing::debug!(?peer, %error, "连接处理结束");
        }
    });
}

/// 终止全部后端（service 退出路径）。
fn terminate_all(shared: &SharedState) {
    let handles: Vec<Handle> = {
        let mut state = lock_shared(shared);
        let managed: Vec<ManagedResources> = state.managed.drain().map(|(_, value)| value).collect();
        for resources in managed {
            resources.shutdown();
        }
        state.handles.drain().map(|(_, handle)| handle).collect()
    };
    for handle in handles {
        if let Ok(mut handle) = handle.lock() {
            let _ = handle.terminate();
        }
    }
}

/// 加锁并容忍 poisoning（服务内部不使用 panic 作为控制流）。
fn lock_shared(shared: &SharedState) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 解析 Web API 传入的 `<id|path>`：先按 `session_id`，再按 `path`。
pub(crate) fn resolve_target(
    tree: &SessionTree,
    target: &str,
) -> Result<String, SessionTreeError> {
    let by_id = SessionRef {
        session_id: Some(target.to_string()),
        path: None,
    };
    match tree.resolve(&by_id) {
        Ok(id) => Ok(id),
        Err(SessionTreeError::NotFound) => tree.resolve(&SessionRef {
            session_id: None,
            path: Some(target.to_string()),
        }),
        Err(error) => Err(error),
    }
}

/// Web `GET /api/tree`：采样运行中会话后返回完整树与限额。
pub(crate) fn web_tree(shared: &SharedState) -> TreeResult {
    sample_running(shared);
    let state = lock_shared(shared);
    TreeResult {
        sessions: state.tree.tree(None),
        limits: state.tree.limits().clone(),
    }
}

/// Web `GET /api/status`。
pub(crate) fn web_status(shared: &SharedState, target: &str) -> Result<Session, RpcError> {
    sample_running(shared);
    let state = lock_shared(shared);
    let id = resolve_target(&state.tree, target)?;
    Ok(state.tree.status(&id)?)
}

/// Web `GET /api/resources`：采样运行中会话后返回自身或子树聚合。
pub(crate) fn web_resources(
    shared: &SharedState,
    target: &str,
    subtree: bool,
) -> Result<ResourcesResult, RpcError> {
    sample_running(shared);
    let state = lock_shared(shared);
    let id = resolve_target(&state.tree, target)?;
    Ok(state.tree.resources(&id, subtree)?)
}

/// Web `GET /api/transcript`：仅 injected；native 明确返回 `unsupported_in_native`。
pub(crate) fn web_transcript(
    shared: &SharedState,
    target: &str,
    limit: Option<u32>,
) -> Result<TranscriptResult, RpcError> {
    let state = lock_shared(shared);
    let id = resolve_target(&state.tree, target)?;
    if state.tree.managed_revision(&id).is_none() {
        return Err(unsupported_in_native("session.transcript"));
    }
    Ok(state.tree.managed_read(&id, limit, None)?)
}

/// Web `GET /api/read`；`cursor` 与 `lines`/`diff`/`text` 由调用方构造。
pub(crate) fn web_read(
    shared: &SharedState,
    target: &str,
    cursor: u64,
    params: &ReadParams,
) -> Result<ReadResult, RpcError> {
    let mut state = lock_shared(shared);
    let id = resolve_target(&state.tree, target)?;
    let result = state.tree.read(&id, cursor, params)?;
    state.web_activity.insert(id, Instant::now());
    Ok(result)
}

/// Web `POST /api/claim`：固定 owner，不 force 抢占。
pub(crate) fn web_claim(
    shared: &SharedState,
    target: &str,
    owner: &str,
) -> Result<SimpleResult, RpcError> {
    let mut state = lock_shared(shared);
    let id = resolve_target(&state.tree, target)?;
    let result = state.tree.claim(&id, owner, false)?;
    state.lease_owners.insert(id.clone(), owner.to_string());
    state.web_activity.insert(id.clone(), Instant::now());
    broadcast_pending(&mut state, &id);
    Ok(result)
}

/// Web `POST /api/send`：先校验 lease，再写进程；`enter` 按 tty 追加换行。
pub(crate) fn web_send(
    shared: &SharedState,
    target: &str,
    owner: &str,
    text: &str,
    enter: bool,
) -> Result<SimpleResult, RpcError> {
    let (id, tty) = {
        let mut state = lock_shared(shared);
        let id = resolve_target(&state.tree, target)?;
        state.tree.send(&id, owner, None, Some(text), enter)?;
        let tty = state.tree.status(&id)?.tty;
        state.web_activity.insert(id.clone(), Instant::now());
        (id, tty)
    };
    let mut bytes = text.as_bytes().to_vec();
    if enter {
        bytes.push(if tty { b'\r' } else { b'\n' });
    }
    let handle = {
        let state = lock_shared(shared);
        state.handles.get(&id).cloned()
    };
    let Some(handle) = handle else {
        return Err(RpcError::new(
            ErrorCode::Internal,
            "会话缺少进程句柄 / session has no process handle",
        ));
    };
    let mut handle = handle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    handle.write(&bytes).map_err(RpcError::proc)?;
    Ok(SimpleResult { ok: true })
}

/// Web `POST /api/resize`：先校验并更新会话状态，再在锁外转发后端。
///
/// 与 `session.resize` 一致，不额外要求 lease；缩放只影响后续输出。
pub(crate) fn web_resize(
    shared: &SharedState,
    target: &str,
    cols: u16,
    rows: u16,
) -> Result<SimpleResult, RpcError> {
    let id = {
        let mut state = lock_shared(shared);
        let id = resolve_target(&state.tree, target)?;
        state.tree.resize(&id, cols, rows)?;
        id
    };
    let handle = {
        let state = lock_shared(shared);
        state.handles.get(&id).cloned()
    };
    let Some(handle) = handle else {
        return Err(RpcError::new(
            ErrorCode::Internal,
            "会话缺少进程句柄 / session has no process handle",
        ));
    };
    let mut handle = handle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    handle.resize(cols, rows).map_err(RpcError::proc)?;
    Ok(SimpleResult { ok: true })
}

/// Web `POST /api/create`：构造临时 [`Conn`] 复用 `session.create` 路径。
///
/// 临时连接不发送响应帧，创建完成后随函数作用域释放；`pump` 由
/// [`Conn::create`] 照常启动。SSH 建连与 CLI 一样是同步阻塞调用，Web 请求
/// 会等到连接建立或失败才返回。
pub(crate) fn web_create(
    shared: &SharedState,
    runtimes: Arc<RuntimeCatalog>,
    known_hosts_path: std::path::PathBuf,
    remote_injection: RemoteInjectionConfig,
    params: CreateParams,
) -> Result<CreateResult, RpcError> {
    params
        .validate()
        .map_err(|message| RpcError::new(ErrorCode::BadRequest, message))?;
    // 队列与断连信号的接收端立即丢弃：临时连接不发送帧、不订阅事件。
    let (out_tx, _out_rx) = mpsc::channel(1);
    let (disconnect, _disconnect_rx) = watch::channel(false);
    let mut conn = Conn {
        conn_id: "web".to_string(),
        out_tx,
        disconnect,
        shared: Arc::clone(shared),
        runtimes,
        known_hosts_path,
        remote_injection,
        cursors: HashMap::new(),
    };
    let dispatch = conn.create(params)?;
    serde_json::from_value(dispatch.result).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("创建结果解析失败 / failed to decode create result: {error}"),
        )
    })
}

/// Web `POST /api/terminate`：先杀后端，再置会话终态。
pub(crate) fn web_terminate(
    shared: &SharedState,
    target: &str,
    subtree: bool,
) -> Result<SimpleResult, RpcError> {
    let (id, ids, handles) = {
        let state = lock_shared(shared);
        let id = resolve_target(&state.tree, target)?;
        let session = state.tree.status(&id)?;
        let mut ids = vec![id.clone()];
        if subtree {
            let prefix = format!("{}/", session.path);
            for entry in state.tree.tree(None) {
                if entry.path.starts_with(&prefix) {
                    ids.push(entry.session_id);
                }
            }
        }
        let handles: Vec<Handle> = ids
            .iter()
            .filter_map(|id| state.handles.get(id).cloned())
            .collect();
        (id, ids, handles)
    };
    for handle in &handles {
        if let Ok(mut handle) = handle.lock() {
            let _ = handle.terminate();
        }
    }
    {
        let mut state = lock_shared(shared);
        state.tree.terminate(&id, subtree)?;
        for terminated in &ids {
            state.handles.remove(terminated);
            state.lease_owners.remove(terminated);
            state.web_activity.remove(terminated);
            state.dsr_tail.remove(terminated);
            if let Some(resources) = state.managed.remove(terminated) {
                resources.shutdown();
            }
        }
        for terminated in &ids {
            broadcast_pending(&mut state, terminated);
        }
    }
    Ok(SimpleResult { ok: true })
}

/// 一行 JSON 帧的写任务；`recv` 关闭后结束。
async fn write_loop(mut writer: OwnedWriteHalf, mut rx: mpsc::Receiver<String>) {
    while let Some(line) = rx.recv().await {
        if writer.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if writer.write_all(b"\n").await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

/// 处理单条连接：握手、请求循环、退出清理。
#[allow(clippy::too_many_arguments)]
async fn serve(
    stream: TcpStream,
    peer: Option<SocketAddr>,
    shared: SharedState,
    runtimes: Arc<RuntimeCatalog>,
    known_hosts_path: std::path::PathBuf,
    remote_injection: RemoteInjectionConfig,
    token: String,
    max_frame_bytes: usize,
    outbound_capacity: usize,
) -> Result<(), CurrentServiceError> {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let (out_tx, out_rx) = mpsc::channel::<String>(outbound_capacity);
    let writer = tokio::spawn(write_loop(write_half, out_rx));
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);

    if !handshake(&mut reader, &out_tx, &token, max_frame_bytes).await {
        drop(out_tx);
        drop(disconnect_tx);
        let _ = writer.await;
        return Ok(());
    }

    let mut conn = Conn {
        conn_id: Ulid::generate().to_string(),
        out_tx: out_tx.clone(),
        disconnect: disconnect_tx.clone(),
        shared,
        runtimes,
        known_hosts_path,
        remote_injection,
        cursors: HashMap::new(),
    };
    drop(out_tx);
    drop(disconnect_tx);

    loop {
        let mut line = String::new();
        tokio::select! {
            changed = disconnect_rx.changed() => {
                if changed.is_ok() && *disconnect_rx.borrow() {
                    let _ = conn
                        .send_error(
                            "",
                            ErrorCode::LimitExceeded,
                            "订阅事件队列已满，连接将断开 / subscription queue full; closing connection",
                        )
                        .await;
                }
                break;
            }
            read = reader.read_line(&mut line) => {
                match read {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) => {
                        tracing::debug!(?peer, %error, "读取请求失败");
                        break;
                    }
                }
            }
        }

        let text = line.trim_end_matches(['\r', '\n']);
        if text.len() > max_frame_bytes {
            let _ = conn
                .send_error(
                    "",
                    ErrorCode::BadRequest,
                    "帧超过上限 / frame exceeds limit",
                )
                .await;
            break;
        }
        let request: Request = match from_json::<Request>(text) {
            Ok(request) => request,
            Err(error) => {
                let _ = conn
                    .send_error(
                        "",
                        ErrorCode::BadRequest,
                        &format!("帧 JSON 非法 / invalid frame JSON: {error}"),
                    )
                    .await;
                continue;
            }
        };
        let (response, followups) = conn.handle_request(request).await;
        if conn.send_response(response).await.is_err() {
            break;
        }
        for followup in followups {
            if conn.send_line(followup).await.is_err() {
                break;
            }
        }
    }

    conn.cleanup();
    drop(conn);
    let _ = writer.await;
    Ok(())
}

/// 首帧握手：校验 `hello` 的 proto 与 token；成功时写回 `hello` 结果。
async fn handshake(
    reader: &mut BufReader<OwnedReadHalf>,
    out_tx: &mpsc::Sender<String>,
    token: &str,
    max_frame_bytes: usize,
) -> bool {
    let mut line = String::new();
    let read = timeout(HANDSHAKE_TIMEOUT, reader.read_line(&mut line)).await;
    let Ok(Ok(n)) = read else {
        tracing::debug!("等待 hello 超时或读失败");
        return false;
    };
    if n == 0 {
        tracing::debug!("客户端在 hello 前断开");
        return false;
    }
    let text = line.trim_end_matches(['\r', '\n']);
    if text.len() > max_frame_bytes {
        send_error_line(
            out_tx,
            "",
            ErrorCode::BadRequest,
            "帧超过上限 / frame exceeds limit",
        )
        .await;
        return false;
    }
    let request: Request = match from_json::<Request>(text) {
        Ok(request) => request,
        Err(error) => {
            send_error_line(
                out_tx,
                "",
                ErrorCode::BadRequest,
                &format!("帧 JSON 非法 / invalid frame JSON: {error}"),
            )
            .await;
            return false;
        }
    };
    if request.method != "hello" {
        send_error_line(
            out_tx,
            &request.id,
            ErrorCode::BadRequest,
            "首帧必须为 hello / first frame must be hello",
        )
        .await;
        return false;
    }
    let params: HelloParams = match serde_json::from_value(request.params) {
        Ok(params) => params,
        Err(error) => {
            send_error_line(
                out_tx,
                &request.id,
                ErrorCode::BadRequest,
                &format!("hello 参数非法 / invalid hello params: {error}"),
            )
            .await;
            return false;
        }
    };
    if params.proto != PROTOCOL_VERSION {
        send_error_line(
            out_tx,
            &request.id,
            ErrorCode::VersionMismatch,
            "协议版本不匹配 / protocol version mismatch",
        )
        .await;
        return false;
    }
    if !token_matches(token, &params.token) {
        send_error_line(
            out_tx,
            &request.id,
            ErrorCode::AuthFailed,
            "token 无效 / invalid token",
        )
        .await;
        return false;
    }

    let result = HelloResult {
        proto: PROTOCOL_VERSION.to_string(),
        server: SERVER_ID.to_string(),
        capabilities: Vec::new(),
    };
    let response = Response {
        id: request.id,
        ok: true,
        result: serde_json::to_value(result).ok(),
        error: None,
    };
    write_value(out_tx, &response).await;
    true
}

/// 常量时间比较 token；长度不同直接失败。
fn token_matches(expected: &str, provided: &str) -> bool {
    let expected = expected.as_bytes();
    let provided = provided.as_bytes();
    expected.len() == provided.len() && bool::from(expected.ct_eq(provided))
}

/// 序列化并写入一个帧；失败静默（由读循环统一收尾）。
async fn write_value<T: Serialize>(out_tx: &mpsc::Sender<String>, value: &T) {
    if let Ok(line) = to_json(value) {
        let _ = out_tx.send(line).await;
    }
}

/// 握手阶段的错误响应。
async fn send_error_line(out_tx: &mpsc::Sender<String>, id: &str, code: ErrorCode, message: &str) {
    let response = error_response(id.to_string(), code, message.to_string());
    write_value(out_tx, &response).await;
}

/// 构造错误响应。
fn error_response(id: String, code: ErrorCode, message: String) -> Response {
    Response {
        id,
        ok: false,
        result: None,
        error: Some(termx_protocol::contract::ProtocolError {
            code,
            message,
            retryable: code.is_retryable(),
            session_id: None,
            injection: None,
            host_key: None,
        }),
    }
}

/// 命令级能力用于非 injected 会话时的错误（§8.3）。
fn unsupported_in_native(method: &str) -> RpcError {
    RpcError::new(
        ErrorCode::UnsupportedInNative,
        format!(
            "{method} 仅 injected 会话支持 / {method} is only supported for injected sessions"
        ),
    )
}

/// 构造 `session.exec` 超时结果：保留当前记录的已产生输出与标记，不伪造退出码。
fn exec_timeout_result(command_id: String, current: Option<ExecResult>) -> ExecResult {
    let (output, incomplete, interactive) = match current {
        Some(result) => (result.output, result.incomplete, result.interactive),
        None => (String::new(), None, None),
    };
    ExecResult {
        command_id,
        status: STATUS_RUNNING.to_string(),
        output,
        exit_code: None,
        incomplete,
        interactive,
        timed_out: true,
    }
}

/// 单条已鉴权连接的可变状态。
struct Conn {
    /// 连接级唯一 id；同时作为输入 lease owner。
    conn_id: String,
    /// 待发帧队列。
    out_tx: mpsc::Sender<String>,
    /// 队列满断连信号。
    disconnect: watch::Sender<bool>,
    /// 共享状态。
    shared: SharedState,
    /// 只读 runtime catalog。
    runtimes: Arc<RuntimeCatalog>,
    /// SSH known_hosts 文件路径；连接前注入 `SshConfig`。
    known_hosts_path: std::path::PathBuf,
    /// 远端注入授权与路径配置。
    remote_injection: RemoteInjectionConfig,
    /// 连接级 `read` 游标（`session_id -> cursor`）。
    cursors: HashMap<String, u64>,
}

impl Conn {
    /// 发出一个响应帧。
    async fn send_response(&self, response: Response) -> Result<(), ()> {
        let line = to_json(&response).map_err(|_| ())?;
        self.send_line(line).await
    }

    /// 发出一条错误响应帧。
    async fn send_error(&self, id: &str, code: ErrorCode, message: &str) -> Result<(), ()> {
        self.send_response(error_response(id.to_string(), code, message.to_string()))
            .await
    }

    /// 发出一行已序列化的帧。
    async fn send_line(&self, line: String) -> Result<(), ()> {
        self.out_tx.send(line).await.map_err(|_| ())
    }

    /// 处理一个请求，返回响应与需在响应后追加的帧（attach 回放事件）。
    async fn handle_request(&mut self, request: Request) -> (Response, Vec<String>) {
        let id = request.id.clone();
        match self.dispatch(&request).await {
            Ok(dispatch) => (
                Response {
                    id,
                    ok: true,
                    result: Some(dispatch.result),
                    error: None,
                },
                dispatch.followups,
            ),
            Err(error) => (error_response(id, error.code, error.message), Vec::new()),
        }
    }

    /// 按方法分派。
    async fn dispatch(&mut self, request: &Request) -> Result<Dispatch, RpcError> {
        match request.method.as_str() {
            "hello" => self.hello(),
            "session.create" => self.create(parse_params(request)?),
            "session.tree" => self.tree(parse_params(request)?),
            "session.status" => self.status(parse_params(request)?),
            "session.resources" => self.resources(parse_params(request)?),
            "session.attach" => self.attach(parse_params(request)?),
            "session.detach" => self.detach(parse_params(request)?),
            "session.claim" => self.claim(parse_params(request)?),
            "session.release" => self.release(parse_params(request)?),
            "session.send" => self.send(parse_params(request)?),
            "session.read" => self.read(parse_params(request)?),
            "session.resize" => self.resize(parse_params(request)?),
            "session.signal" => self.signal(parse_params(request)?),
            "session.terminate" => self.terminate(parse_params(request)?),
            "session.prune" => self.prune(parse_params(request)?),
            "session.exec" => self.exec(parse_params(request)?).await,
            "session.transcript" => self.transcript(parse_params(request)?),
            "session.run" => self.run(parse_params(request)?).await,
            "runtime.list" => self.runtime_list(),
            other => Err(RpcError::new(
                ErrorCode::BadRequest,
                format!("未知方法 / unknown method: {other}"),
            )),
        }
    }

    /// 重复 `hello`：返回与首帧一致的握手结果。
    fn hello(&self) -> Result<Dispatch, RpcError> {
        ok(HelloResult {
            proto: PROTOCOL_VERSION.to_string(),
            server: SERVER_ID.to_string(),
            capabilities: Vec::new(),
        })
    }

    /// `runtime.list`：只返回当前平台/架构兼容的 catalog 条目。
    fn runtime_list(&self) -> Result<Dispatch, RpcError> {
        let runtimes = self
            .runtimes
            .list(&current_platform(), &current_arch())
            .into_iter()
            .map(|summary| RuntimeInfo {
                id: summary.id,
                name: summary.name,
                version: summary.version,
                platform: summary.platform,
                arch: summary.arch,
                available: summary.available,
            })
            .collect();
        ok(RuntimeListResult { runtimes })
    }

    /// `session.create`：建树 -> spawn -> mark_started -> 保存句柄 -> 起事件泵。
    ///
    /// `ssh` 非空时走远端 SSH 路径，此时 `runtime_id` 只作为远端 runtime
    /// 元数据，不解析本地 catalog，也不要求本地 `allow_injection`。
    fn create(&mut self, params: CreateParams) -> Result<Dispatch, RpcError> {
        reject_unimplemented(&params)?;
        let ssh_config = self.plan_ssh(&params)?;
        let managed_runtime = match ssh_config {
            Some(_) => None,
            None => managed_runtime_id(&params)?,
        };
        // 先解析 runtime 再建会话：未知/不可用 ID 不得留下空的 Created 会话。
        let managed = match managed_runtime.as_deref() {
            Some(runtime_id) => Some(self.resolve_runtime(runtime_id)?),
            None => None,
        };
        sample_running(&self.shared);
        if !params.allow_resource.unwrap_or(false) {
            let exceeded = {
                let state = lock_shared(&self.shared);
                let result = manager_resources(&state.tree);
                limit_exceeded(&result.resources, &result.limits)
            };
            if let Some(metric) = exceeded {
                return Err(RpcError::new(
                    ErrorCode::ResourceBlocked,
                    format!(
                        "资源达到硬上限（{metric}），未带 allow_resource / resource hard limit reached ({metric}) without allow_resource"
                    ),
                ));
            }
        }
        let id = Ulid::generate().to_string();
        let now = now_rfc3339();
        let outcome = {
            let mut state = lock_shared(&self.shared);
            state
                .tree
                .create_with_id(id.clone(), params.clone(), &now)?
        };

        match (ssh_config, managed_runtime, managed) {
            (Some(ssh), _, _) => self.create_ssh(params, id, ssh, outcome),
            (None, Some(runtime_id), Some((resolved, version))) => self.create_managed(
                params,
                id,
                now,
                ManagedPlan {
                    runtime_id,
                    resolved,
                    version,
                },
                outcome,
            ),
            _ => self.create_native(params, id, outcome),
        }
    }

    /// 解析 `CreateParams.ssh` 并注入 known_hosts 路径与远端注入计划。
    ///
    /// 返回 `None` 表示该创建请求不是 SSH 会话。反序列化或注入路径非法时
    /// 直接返回 `bad_request`，不留下空会话。
    fn plan_ssh(&self, params: &CreateParams) -> Result<Option<SshConfig>, RpcError> {
        let Some(value) = params.ssh.as_ref().filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let mut config: SshConfig = serde_json::from_value(value.clone()).map_err(|error| {
            RpcError::new(
                ErrorCode::BadRequest,
                format!("ssh 参数非法 / invalid ssh params: {error}"),
            )
        })?;
        // `known_hosts_path` 是 service 内部字段；`accept_any_host_key=true` 时
        // `termx-ssh` 不读取它。
        config.known_hosts_path = Some(self.known_hosts_path.clone());
        let needs_helper = ssh_needs_helper(params, &config);
        self.remote_injection
            .plan_for_ssh(
                &mut config,
                params.allow_injection == Some(true),
                needs_helper,
            )
            .map_err(|error| {
                RpcError::new(
                    ErrorCode::BadRequest,
                    format!(
                        "ssh 注入路径非法 / invalid ssh injection path: {}",
                        error.reason()
                    ),
                )
            })?;
        Ok(Some(config))
    }

    /// SSH 会话路径：阻塞建立远端会话 -> 登记句柄 -> 起统一事件泵。
    ///
    /// `SshSession::connect` 是阻塞调用，但已有 30 秒建连上限；本方法不在
    /// 持有 `Shared` 锁期间调用它。helper 生效且带外事件可用时，按受管会话
    /// 启用命令记录，`session.exec` / `session.transcript` 即可用。
    fn create_ssh(
        &self,
        params: CreateParams,
        id: String,
        config: SshConfig,
        outcome: CreateOutcome,
    ) -> Result<Dispatch, RpcError> {
        let cols = params.cols.unwrap_or(DEFAULT_COLS);
        let rows = params.rows.unwrap_or(DEFAULT_ROWS);
        let cmd = params.cmd.as_deref().unwrap_or("shell");
        let args = params.args.clone().unwrap_or_default();
        let request = SshConnectRequest::from_create(cmd, &args, cols, rows)
            .with_working_dir(params.cwd.clone(), params.env.clone());
        let (session, events) = SshSession::connect(&config, request).map_err(|error| {
            let mut state = lock_shared(&self.shared);
            let _ = state.tree.mark_error(
                &id,
                ssh_error_code(&error),
                &error.to_string(),
                &now_rfc3339(),
            );
            ssh_rpc_error(error)
        })?;

        let shell_events = session.shell_events();
        let runtime_id = ssh_runtime_id(&params, shell_events);
        let events = match relay_events(events) {
            Ok(events) => events,
            Err(error) => {
                session.terminate();
                let mut state = lock_shared(&self.shared);
                let _ = state.tree.mark_error(
                    &id,
                    ErrorCode::Internal,
                    &error.to_string(),
                    &now_rfc3339(),
                );
                return Err(RpcError::new(ErrorCode::Internal, error.to_string()));
            }
        };
        let handle: Handle = Arc::new(Mutex::new(ProcHandle::Ssh(session)));

        let mut state = lock_shared(&self.shared);
        let started = state
            .tree
            .mark_started(&id, &now_rfc3339())
            .and_then(|()| {
                if shell_events {
                    state.tree.enable_managed(
                        &id,
                        DEFAULT_MANAGED_CAPACITY,
                        DEFAULT_PER_COMMAND_LIMIT,
                    )
                } else {
                    Ok(())
                }
            })
            .and_then(|()| {
                state.tree.set_runtime(
                    &id,
                    SessionRuntime {
                        id: runtime_id,
                        version: None,
                        sha256: None,
                        source: RuntimeSource::Local,
                    },
                )
            });
        if let Err(error) = started {
            drop(state);
            if let Ok(mut handle) = handle.lock() {
                let _ = handle.terminate();
            }
            return Err(error.into());
        }
        let session = state
            .tree
            .status(&id)
            .unwrap_or_else(|_| outcome.session.clone());
        state.handles.insert(id.clone(), handle);
        broadcast_pending(&mut state, &id);
        drop(state);

        spawn_pump(Arc::clone(&self.shared), id, events);
        ok(CreateResult {
            session,
            warnings: outcome.warnings,
        })
    }

    /// 原生会话路径：按 `tty` 选择 PTY / 管道并启动事件泵。
    fn create_native(
        &self,
        params: CreateParams,
        id: String,
        outcome: CreateOutcome,
    ) -> Result<Dispatch, RpcError> {
        let tty = params.effective_tty();
        let config = pty_config(&params);
        let spawned = match spawn_native(tty, config) {
            Ok(spawned) => spawned,
            Err(error) => {
                let mut state = lock_shared(&self.shared);
                let _ = state.tree.mark_error(
                    &id,
                    spawn_error_code(&error),
                    &error.to_string(),
                    &now_rfc3339(),
                );
                return Err(RpcError::proc(error));
            }
        };

        let (handle, events, _pid, _pgid) = spawned.into_parts();
        let handle: Handle = Arc::new(Mutex::new(handle));
        {
            let mut state = lock_shared(&self.shared);
            state.tree.mark_started(&id, &now_rfc3339())?;
            state.handles.insert(id.clone(), handle);
            // 无 attach 时只推进高水位；泵随后只广播更新的事件。
            broadcast_pending(&mut state, &id);
        }
        spawn_pump(Arc::clone(&self.shared), id.clone(), events);

        ok(CreateResult {
            session: outcome.session,
            warnings: outcome.warnings,
        })
    }

    /// 受管（injected）会话路径：spawn PTY -> 登记 runtime 元数据与 managed
    /// 资源 -> 起进程事件泵与 shell 事件泵。
    ///
    /// `resolved` / `version` 已在建会话前解析，避免未知 runtime 留下空会话。
    fn create_managed(
        &self,
        params: CreateParams,
        id: String,
        now: String,
        plan: ManagedPlan,
        outcome: CreateOutcome,
    ) -> Result<Dispatch, RpcError> {
        let ManagedPlan {
            runtime_id,
            resolved,
            version,
        } = plan;
        // host 接入 relay 的环境变量由 service 权威注入（覆盖同名值）。
        let (config_dir, token_file) = {
            let state = lock_shared(&self.shared);
            (state.config_dir.clone(), state.token_file.clone())
        };
        let mut config = pty_config(&params);
        if let Err(error) = relay_env(
            &mut config.env,
            &config_dir,
            &id,
            relay_binary_path(),
            token_file.as_deref(),
        ) {
            let mut state = lock_shared(&self.shared);
            let _ = state.tree.mark_error(&id, ErrorCode::Internal, &error, &now);
            return Err(RpcError::new(ErrorCode::Internal, error));
        }
        if let Some(env) = config.env.as_mut() {
            env.insert(RELAY_RUNTIME_ID_ENV.to_string(), runtime_id.clone());
        }
        let spawn = match spawn_managed(&resolved, config) {
            Ok(spawn) => spawn,
            Err(error) => {
                let code = managed_spawn_error_code(&error);
                let mut state = lock_shared(&self.shared);
                let _ = state.tree.mark_error(&id, code, &error.to_string(), &now_rfc3339());
                return Err(RpcError::new(code, error.to_string()));
            }
        };

        let ManagedSpawn {
            handle,
            proc_events,
            shell_events,
            cancel,
            ack,
            pid: _,
            pgid: _,
            barrier,
        } = spawn;
        let handle: Handle = Arc::new(Mutex::new(handle));
        let mut state = lock_shared(&self.shared);
        let started = state
            .tree
            .mark_started(&id, &now)
            .and_then(|()| {
                state.tree.enable_managed(
                    &id,
                    DEFAULT_MANAGED_CAPACITY,
                    DEFAULT_PER_COMMAND_LIMIT,
                )
            })
            .and_then(|()| {
                state.tree.set_runtime(
                    &id,
                    SessionRuntime {
                        id: Some(runtime_id),
                        version: Some(version),
                        sha256: None,
                        source: RuntimeSource::Local,
                    },
                )
            });
        if let Err(error) = started {
            drop(state);
            if let Ok(mut handle) = handle.lock() {
                let _ = handle.terminate();
            }
            return Err(error.into());
        }
        let session = state
            .tree
            .status(&id)
            .unwrap_or_else(|_| outcome.session.clone());
        state.handles.insert(id.clone(), handle);
        state.managed.insert(
            id.clone(),
            ManagedResources {
                barrier,
                applied_output: Arc::new(AtomicU64::new(0)),
                ack,
                cancel,
            },
        );
        broadcast_pending(&mut state, &id);
        drop(state);

        spawn_pump(Arc::clone(&self.shared), id.clone(), proc_events);
        spawn_shell_pump(Arc::clone(&self.shared), id.clone(), shell_events);

        ok(CreateResult {
            session,
            warnings: outcome.warnings,
        })
    }

    /// 解析 runtime ID 并返回其版本。
    ///
    /// 未知 ID 为 `not_found`，其余失败（`termx-bash` 未实现、平台不兼容、
    /// bin 缺失/不安全）统一为 `runtime_unavailable`。
    fn resolve_runtime(&self, runtime_id: &str) -> Result<(ResolvedRuntime, String), RpcError> {
        if runtime_id == "termx-bash" {
            return Err(RpcError::new(
                ErrorCode::RuntimeUnavailable,
                "termx-bash 暂未实现 / termx-bash is not implemented",
            ));
        }
        let resolved = self.runtimes.resolve(runtime_id).map_err(|error| match error {
            RuntimeError::NotFound(_) => RpcError::new(ErrorCode::NotFound, error.to_string()),
            other => RpcError::new(ErrorCode::RuntimeUnavailable, other.to_string()),
        })?;
        let version = self
            .runtimes
            .get(runtime_id)
            .map(|entry| entry.version.clone())
            .unwrap_or_default();
        Ok((resolved, version))
    }

    /// `session.run`：建一次性 native 会话，等 OS `exited`，返回真实退出码（§8.6）。
    ///
    /// 在父会话目标环境新建 native 会话执行一次性命令；等待与输出采集放到
    /// `spawn_blocking`，不阻塞 tokio 调度。超时杀整棵进程树并终止会话；默认
    /// 自动删除会话，`keep=true` 时保留并返回 `session_id`。
    async fn run(&mut self, params: RunParams) -> Result<Dispatch, RpcError> {
        params
            .validate()
            .map_err(|message| RpcError::new(ErrorCode::BadRequest, message))?;
        let parent_key = match &params.parent {
            Some(reference) => {
                let state = lock_shared(&self.shared);
                Some(state.tree.resolve(reference)?)
            }
            None => None,
        };
        // 守卫持有到本请求结束：覆盖创建失败、spawn 失败与正常完成。
        let _guard = begin_oneshot(&self.shared, parent_key)?;

        let tty = params.tty.unwrap_or(false);
        let timeout_ms = params.timeout.unwrap_or_else(|| {
            let state = lock_shared(&self.shared);
            state.run_timeout
        });
        if timeout_ms == 0 || timeout_ms > RUN_TIMEOUT_MAX_MS {
            return Err(RpcError::new(
                ErrorCode::BadRequest,
                "timeout 必须在 1..=900000 ms / timeout must be in 1..=900000 ms",
            ));
        }
        let keep = params.keep.unwrap_or(false);
        let id = Ulid::generate().to_string();
        let create_params = CreateParams {
            parent: params.parent.clone(),
            tty: Some(tty),
            cmd: Some(params.cmd.clone()),
            args: params.args.clone(),
            cwd: params.cwd.clone(),
            env: params.env.clone(),
            // 一次性会话不占用 root 的 `default`；并发/已有 default 时路径必须唯一。
            name: Some(format!("run-{id}")),
            ..CreateParams::default()
        };
        {
            let mut state = lock_shared(&self.shared);
            state
                .tree
                .create_with_id(id.clone(), create_params.clone(), &now_rfc3339())?;
        }

        let spawned = match spawn_native(tty, pty_config(&create_params)) {
            Ok(spawned) => spawned,
            Err(error) => {
                let mut state = lock_shared(&self.shared);
                let _ = state.tree.mark_error(
                    &id,
                    spawn_error_code(&error),
                    &error.to_string(),
                    &now_rfc3339(),
                );
                state.tree.remove(&id);
                state.subscribers.remove(&id);
                state.lease_owners.remove(&id);
                state.web_activity.remove(&id);
                state.dsr_tail.remove(&id);
                return Err(RpcError::proc(error));
            }
        };

        let (handle, events, _pid, _pgid) = spawned.into_parts();
        let handle: Handle = Arc::new(Mutex::new(handle));
        {
            let mut state = lock_shared(&self.shared);
            state.tree.mark_started(&id, &now_rfc3339())?;
            state.handles.insert(id.clone(), Arc::clone(&handle));
        }

        let shared = Arc::clone(&self.shared);
        let outcome =
            tokio::task::spawn_blocking(move || {
                wait_run(shared, id, handle, events, timeout_ms, keep)
            })
            .await
            .map_err(|error| {
                RpcError::new(
                    ErrorCode::Internal,
                    format!("session.run 等待任务失败 / session.run wait task failed: {error}"),
                )
            })?;

        ok(RunResult {
            stdout: BASE64.encode(outcome.stdout),
            stderr: BASE64.encode(outcome.stderr),
            exit_code: outcome.exit_code,
            signal: outcome.signal,
            timed_out: outcome.timed_out,
            truncated: outcome.truncated,
            session_id: outcome.session_id,
        })
    }

    /// `session.tree`。
    fn tree(&mut self, params: TreeParams) -> Result<Dispatch, RpcError> {
        // 尽量用最新采样值返回；采样失败保留旧值、不影响查询。
        sample_running(&self.shared);
        let (sessions, limits) = {
            let state = lock_shared(&self.shared);
            (
                state.tree.tree(params.states.as_deref()),
                state.tree.limits().clone(),
            )
        };
        ok(TreeResult { sessions, limits })
    }

    /// `session.status`。
    fn status(&mut self, params: StatusParams) -> Result<Dispatch, RpcError> {
        sample_running(&self.shared);
        let session = {
            let state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            state.tree.status(&id)?
        };
        ok(session)
    }

    /// `session.resources`；空定位返回 manager 级汇总。
    ///
    /// 先对有进程句柄的运行中会话按需采样并写回 [`SessionTree`]（失败保留旧值），
    /// 再返回自身或子树聚合（`subtree=true` 聚合各会话的采样值）。
    fn resources(&mut self, params: ResourcesParams) -> Result<Dispatch, RpcError> {
        sample_running(&self.shared);
        let result = {
            let state = lock_shared(&self.shared);
            if params.target.is_empty() {
                manager_resources(&state.tree)
            } else {
                let id = state.tree.resolve(&params.target)?;
                state.tree.resources(&id, params.subtree.unwrap_or(false))?
            }
        };
        ok(result)
    }

    /// `session.attach`：返回快照并登记订阅；`since_seq` 事件作为后续帧回放。
    fn attach(&mut self, params: AttachParams) -> Result<Dispatch, RpcError> {
        let view = params.view.unwrap_or(AttachView::Events);
        let (result, replay) = {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            let snapshot = state.tree.attach_snapshot(&id, params.since_seq, view)?;
            let replay = match params.since_seq {
                Some(since) => state.tree.events_since(&id, since)?,
                None => Vec::new(),
            };
            // 已回放（或明确不回放）到当前最后序号：订阅后不再重复收到旧事件。
            let high = replay.last().map_or(snapshot.seq, |event| event.seq);
            state.last_seq.insert(id.clone(), high);
            state.subscribers.entry(id.clone()).or_default().insert(
                self.conn_id.clone(),
                Subscriber {
                    events: self.out_tx.clone(),
                    disconnect: self.disconnect.clone(),
                },
            );
            let result = AttachResult {
                session: snapshot.session,
                seq: snapshot.seq,
                cursor: snapshot.cursor,
                snapshot: snapshot.snapshot,
            };
            (result, replay)
        };
        let mut dispatch = ok(result)?;
        dispatch.followups = replay
            .iter()
            .filter_map(|event| to_json(event).ok())
            .collect();
        Ok(dispatch)
    }

    /// `session.detach`：仅移除本连接的订阅。
    fn detach(&mut self, params: DetachParams) -> Result<Dispatch, RpcError> {
        {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            if let Some(subscribers) = state.subscribers.get_mut(&id) {
                subscribers.remove(&self.conn_id);
            }
        }
        ok(SimpleResult { ok: true })
    }

    /// `session.claim`：owner 为连接级 id。
    fn claim(&mut self, params: ClaimParams) -> Result<Dispatch, RpcError> {
        let result = {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            let result = state
                .tree
                .claim(&id, &self.conn_id, params.force.unwrap_or(false))?;
            state.lease_owners.insert(id.clone(), self.conn_id.clone());
            broadcast_pending(&mut state, &id);
            result
        };
        ok(result)
    }

    /// `session.release`。
    fn release(&mut self, params: ReleaseParams) -> Result<Dispatch, RpcError> {
        let result = {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            let result = state.tree.release(&id, &self.conn_id)?;
            if state.lease_owners.get(&id).is_some_and(|owner| owner == &self.conn_id) {
                state.lease_owners.remove(&id);
            }
            broadcast_pending(&mut state, &id);
            result
        };
        ok(result)
    }

    /// `session.send`：先校验 lease，再写进程；`enter` 按 tty 追加换行。
    fn send(&mut self, params: SendParams) -> Result<Dispatch, RpcError> {
        let enter = params.enter.unwrap_or(false);
        let (id, tty) = {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            state.tree.send(
                &id,
                &self.conn_id,
                params.data.as_deref(),
                params.text.as_deref(),
                enter,
            )?;
            let tty = state.tree.status(&id)?.tty;
            (id, tty)
        };

        let mut bytes = match (&params.data, &params.text) {
            (Some(data), _) => BASE64.decode(data).map_err(|error| {
                RpcError::new(
                    ErrorCode::BadRequest,
                    format!("data 不是合法 base64 / invalid base64 data: {error}"),
                )
            })?,
            (None, Some(text)) => text.as_bytes().to_vec(),
            (None, None) => {
                return Err(RpcError::new(
                    ErrorCode::BadRequest,
                    "send 需要 data 或 text / send requires data or text",
                ));
            }
        };
        if enter {
            bytes.push(if tty { b'\r' } else { b'\n' });
        }

        let handle = {
            let state = lock_shared(&self.shared);
            state.handles.get(&id).cloned()
        };
        match handle {
            Some(handle) => {
                let mut handle = handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                handle.write(&bytes).map_err(RpcError::proc)?;
            }
            None => {
                return Err(RpcError::new(
                    ErrorCode::Internal,
                    "会话缺少进程句柄 / session has no process handle",
                ));
            }
        }
        ok(SimpleResult { ok: true })
    }

    /// `session.exec`：仅 injected；发送命令并在有界时间内轮询记录（§8.3）。
    ///
    /// 命令边界由带外事件决定；超时时返回 `status=running`、`timed_out=true`，
    /// 不杀进程、不伪造退出码，客户端可继续用 `transcript` 查询。`timeout`
    /// 缺省取 [`Shared::exec_timeout`]，`0` 表示写入后立即返回。
    async fn exec(&mut self, params: ExecParams) -> Result<Dispatch, RpcError> {
        let (id, timeout_ms) = {
            let state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            if state.tree.managed_revision(&id).is_none() {
                return Err(unsupported_in_native("session.exec"));
            }
            (id, params.timeout.unwrap_or(state.exec_timeout))
        };
        if timeout_ms > RUN_TIMEOUT_MAX_MS {
            return Err(RpcError::new(
                ErrorCode::BadRequest,
                format!(
                    "timeout 必须在 0..={RUN_TIMEOUT_MAX_MS} ms / \
                     timeout must be in 0..={RUN_TIMEOUT_MAX_MS} ms"
                ),
            ));
        }

        let command_id = {
            let mut state = lock_shared(&self.shared);
            state
                .tree
                .managed_begin(&id, &params.command, unix_ms() as i64)?
        };
        let handle = {
            let state = lock_shared(&self.shared);
            state.handles.get(&id).cloned()
        };
        let Some(handle) = handle else {
            return Err(RpcError::new(
                ErrorCode::Internal,
                "会话缺少进程句柄 / session has no process handle",
            ));
        };

        // 受管会话恒为 PTY：命令文本后追加回车触发执行。
        let mut bytes = params.command.into_bytes();
        bytes.push(b'\r');
        let written = {
            let mut handle = handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // SSH PTY 的 patched pwsh 在 Linux 上按 `\n` 提交；本地 PTY 用 `\r`。
            if handle.is_ssh() {
                if let Some(last) = bytes.last_mut() {
                    *last = b'\n';
                }
            }
            handle.write(&bytes)
        };
        if let Err(error) = written {
            let mut state = lock_shared(&self.shared);
            let _ = state.tree.managed_cancel(&id);
            return Err(RpcError::proc(error));
        }

        // 每次短暂持锁读取结果，锁外 sleep；记录可能仍是 pending（`None`）。
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut late_settle_since: Option<Instant> = None;
        loop {
            let (current, prompt_pending) = {
                let state = lock_shared(&self.shared);
                (
                    state.tree.managed_exec(&id, &command_id),
                    state.tree.managed_prompt_pending(&id).unwrap_or(false),
                )
            };
            if let Some(result) = &current {
                if result.status != STATUS_RUNNING {
                    if !prompt_pending {
                        return ok(current.expect("checked Some"));
                    }
                    let since = *late_settle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= EXEC_LATE_SETTLE_TIMEOUT
                        || Instant::now() >= deadline
                    {
                        return ok(current.expect("checked Some"));
                    }
                } else {
                    late_settle_since = None;
                }
            } else {
                late_settle_since = None;
            }
            if Instant::now() >= deadline {
                return ok(exec_timeout_result(command_id, current));
            }
            sleep(EXEC_POLL_INTERVAL).await;
        }
    }

    /// `session.transcript`：仅 injected；按命令读取记录（§8.3）。
    ///
    /// `limit` 缺省由记录层取 20；`command_id` 优先过滤。
    fn transcript(&self, params: TranscriptParams) -> Result<Dispatch, RpcError> {
        let result = {
            let state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            if state.tree.managed_revision(&id).is_none() {
                return Err(unsupported_in_native("session.transcript"));
            }
            state
                .tree
                .managed_read(&id, params.limit, params.command_id.as_deref())?
        };
        ok(result)
    }

    /// `session.read`：`diff` 使用并推进连接级游标；`lines` / `grep` 不推进。
    fn read(&mut self, params: ReadParams) -> Result<Dispatch, RpcError> {
        let id = {
            let state = lock_shared(&self.shared);
            state.tree.resolve(&params.target)?
        };
        let diff = params.diff == Some(true);
        let cursor = if diff {
            self.cursors.get(&id).copied().unwrap_or(0)
        } else {
            0
        };
        let result = {
            let state = lock_shared(&self.shared);
            state.tree.read(&id, cursor, &params)?
        };
        if diff {
            self.cursors.insert(id, result.cursor);
        }
        ok(result)
    }

    /// `session.resize`：先校验再转发后端。
    fn resize(&mut self, params: ResizeParams) -> Result<Dispatch, RpcError> {
        let id = {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            state.tree.resize(&id, params.cols, params.rows)?;
            id
        };
        self.with_handle(&id, |handle| handle.resize(params.cols, params.rows))?;
        ok(SimpleResult { ok: true })
    }

    /// `session.signal`：先校验再转发后端。
    fn signal(&mut self, params: SignalParams) -> Result<Dispatch, RpcError> {
        let id = {
            let mut state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            state.tree.signal(&id, &params.signal)?;
            id
        };
        self.with_handle(&id, |handle| handle.signal(&params.signal))?;
        ok(SimpleResult { ok: true })
    }

    /// `session.terminate`：先杀后端，再置会话终态。
    fn terminate(&mut self, params: TerminateParams) -> Result<Dispatch, RpcError> {
        let subtree = params.subtree.unwrap_or(false);
        let (id, ids, handles) = {
            let state = lock_shared(&self.shared);
            let id = state.tree.resolve(&params.target)?;
            let session = state.tree.status(&id)?;
            let mut ids = vec![id.clone()];
            if subtree {
                let prefix = format!("{}/", session.path);
                for entry in state.tree.tree(None) {
                    if entry.path.starts_with(&prefix) {
                        ids.push(entry.session_id);
                    }
                }
            }
            let handles: Vec<Handle> = ids
                .iter()
                .filter_map(|id| state.handles.get(id).cloned())
                .collect();
            (id, ids, handles)
        };
        for handle in &handles {
            if let Ok(mut handle) = handle.lock() {
                let _ = handle.terminate();
            }
        }
        {
            let mut state = lock_shared(&self.shared);
            state.tree.terminate(&id, subtree)?;
            for terminated in &ids {
                state.handles.remove(terminated);
                state.lease_owners.remove(terminated);
                state.web_activity.remove(terminated);
                state.dsr_tail.remove(terminated);
                if let Some(resources) = state.managed.remove(terminated) {
                    resources.shutdown();
                }
            }
            for terminated in &ids {
                broadcast_pending(&mut state, terminated);
            }
        }
        ok(SimpleResult { ok: true })
    }

    /// `session.prune`。
    fn prune(&mut self, params: PruneParams) -> Result<Dispatch, RpcError> {
        let pruned = {
            let mut state = lock_shared(&self.shared);
            let pruned = state
                .tree
                .prune(params.states.as_deref(), params.older_than, unix_ms());
            if pruned > 0 {
                // 会话移除后清掉高水位与受管资源，避免状态随会话轮换无限增长。
                let Shared {
                    tree,
                    last_seq,
                    managed,
                    lease_owners,
                    web_activity,
                    dsr_tail,
                    ..
                } = &mut *state;
                last_seq.retain(|id, _| tree.status(id).is_ok());
                lease_owners.retain(|id, _| tree.status(id).is_ok());
                web_activity.retain(|id, _| tree.status(id).is_ok());
                dsr_tail.retain(|id, _| tree.status(id).is_ok());
                let stale: Vec<String> = managed
                    .keys()
                    .filter(|id| tree.status(id).is_err())
                    .cloned()
                    .collect();
                for id in stale {
                    if let Some(resources) = managed.remove(&id) {
                        resources.shutdown();
                    }
                }
            }
            pruned
        };
        ok(PruneResult { pruned })
    }

    /// 取句柄并在独立锁内执行操作，避免与共享状态锁交叉。
    fn with_handle<F>(&self, id: &str, operation: F) -> Result<(), RpcError>
    where
        F: FnOnce(&mut ProcHandle) -> Result<(), ProcError>,
    {
        let handle = {
            let state = lock_shared(&self.shared);
            state.handles.get(id).cloned()
        };
        match handle {
            Some(handle) => {
                let mut handle = handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                operation(&mut handle).map_err(RpcError::proc)
            }
            None => Err(RpcError::new(
                ErrorCode::Internal,
                "会话缺少进程句柄 / session has no process handle",
            )),
        }
    }

    /// 连接断开：移除本连接的全部订阅并释放其持有的 lease，不杀会话。
    fn cleanup(&self) {
        let mut state = lock_shared(&self.shared);
        for subscribers in state.subscribers.values_mut() {
            subscribers.remove(&self.conn_id);
        }
        let ids: Vec<String> = state
            .tree
            .tree(None)
            .iter()
            .map(|session| session.session_id.clone())
            .collect();
        for id in ids {
            if state.tree.release(&id, &self.conn_id).is_ok() {
                if state.lease_owners.get(&id).is_some_and(|owner| owner == &self.conn_id) {
                    state.lease_owners.remove(&id);
                }
                broadcast_pending(&mut state, &id);
            }
        }
    }
}

/// 分派结果：响应载荷与需追加的事件帧。
struct Dispatch {
    /// 响应 `result`。
    result: Value,
    /// 响应之后追加的事件帧（attach 回放）。
    followups: Vec<String>,
}

/// 构造只含结果的 [`Dispatch`]。
fn ok<T: Serialize>(value: T) -> Result<Dispatch, RpcError> {
    Ok(Dispatch {
        result: serde_json::to_value(value).map_err(internal_error)?,
        followups: Vec::new(),
    })
}

/// 解析请求参数。
fn parse_params<T: DeserializeOwned>(request: &Request) -> Result<T, RpcError> {
    serde_json::from_value(request.params.clone()).map_err(|error| {
        RpcError::new(
            ErrorCode::BadRequest,
            format!("参数非法 / invalid params: {error}"),
        )
    })
}

/// serde_json 序列化失败统一为 `internal`。
fn internal_error(error: serde_json::Error) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

/// 对所有持有进程句柄（运行中）的会话采样资源并写回会话树。
///
/// 采样分三步，避免持锁做系统调用（`PROTOCOL.md` §10.2：采样不得阻塞终端 I/O）：
/// 1. 持共享锁快速取出各会话根 pid（只读）；
/// 2. 锁外调用 `termx_proc::resource_snapshot`；
/// 3. 重新持锁写回。采样期间会话可能结束：`status` 失败就跳过、保留旧值。
///
/// 无进程句柄（已终态 / 未启动）的会话不采样；单会话采样失败不向上报错，
/// 资源查询只是可见性增强。
fn sample_running(shared: &SharedState) {
    let targets: Vec<(String, u32)> = {
        let state = lock_shared(shared);
        state
            .handles
            .iter()
            .map(|(id, handle)| {
                let pid = handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pid();
                (id.clone(), pid)
            })
            .collect()
    };

    let samples: Vec<(String, u32, u64, u32)> = targets
        .into_iter()
        .filter_map(|(id, pid)| {
            resource_snapshot(pid)
                .ok()
                .map(|snapshot| (id, snapshot.processes, snapshot.rss_bytes, snapshot.fds))
        })
        .collect();

    let mut state = lock_shared(shared);
    for (id, processes, rss_bytes, fds) in samples {
        let Ok(session) = state.tree.status(&id) else {
            continue;
        };
        let children = state
            .tree
            .resources(&id, false)
            .map(|result| result.resources.children)
            .unwrap_or(0);
        let resources = Resources {
            pty: session.tty,
            processes,
            rss_bytes,
            fds,
            children,
        };
        let _ = state.tree.update_resources(&id, resources.clone());
        let limits = state.tree.limits().clone();
        for warning in resource_warnings(&resources, &limits) {
            let _ = state
                .tree
                .push_resource_warning(&id, &warning, &now_rfc3339());
        }
        broadcast_pending(&mut state, &id);
    }
}

/// manager 级资源汇总（空定位时使用）。
fn manager_resources(tree: &SessionTree) -> ResourcesResult {
    let mut resources = Resources {
        pty: false,
        processes: 0,
        rss_bytes: 0,
        fds: 0,
        children: 0,
    };
    for session in tree.tree(None) {
        let own = &session.resources;
        resources.pty |= own.pty;
        resources.processes = resources.processes.saturating_add(own.processes);
        resources.rss_bytes = resources.rss_bytes.saturating_add(own.rss_bytes);
        resources.fds = resources.fds.saturating_add(own.fds);
    }
    ResourcesResult {
        resources,
        limits: tree.limits().clone(),
    }
}

/// 返回已达硬上限的指标名；限额为 0 视为不设限。
fn limit_exceeded(resources: &Resources, limits: &Limits) -> Option<&'static str> {
    if limits.max_processes > 0 && resources.processes >= limits.max_processes {
        return Some("processes");
    }
    if limits.max_subtree_rss_bytes > 0 && resources.rss_bytes >= limits.max_subtree_rss_bytes {
        return Some("rss_bytes");
    }
    if limits.max_fds > 0 && resources.fds >= limits.max_fds {
        return Some("fds");
    }
    None
}

/// 拒绝尚未实现的容器直连创建参数（中英成对）。
///
/// SSH 已由 [`Conn::create_ssh`] 处理；容器直连未实现，需用 `ssh` 连到容器。
fn reject_unimplemented(params: &CreateParams) -> Result<(), RpcError> {
    if params.docker.as_ref().is_some_and(|value| !value.is_null()) {
        return Err(RpcError::new(
            ErrorCode::RuntimeUnavailable,
            "docker 直连未实现，请用 SSH 连接到容器 / \
             direct docker sessions are not implemented; use SSH into the container",
        ));
    }
    Ok(())
}

/// SSH 请求是否需要 helper：结构化 shell 或显式要求上传/已有本地 helper。
fn ssh_needs_helper(params: &CreateParams, config: &SshConfig) -> bool {
    config.upload_helper
        || config.helper_local_path.is_some()
        || params
            .cmd
            .as_deref()
            .is_some_and(is_shell_event_program)
}

/// `cmd` 的 basename 是否属于需要带外 shell 事件的受管程序。
fn is_shell_event_program(cmd: &str) -> bool {
    cmd.trim()
        .rsplit(['/', '\\'])
        .next()
        .is_some_and(|name| SHELL_EVENT_PROGRAMS.contains(&name))
}

/// 计算 SSH 会话对外报告的 runtime id。
///
/// 显式 `runtime_id` 优先；否则 helper 事件生效时取受管程序 basename
/// （如 `termx-pwsh`），未生效的 fallback 为 `None`。
fn ssh_runtime_id(params: &CreateParams, shell_events: bool) -> Option<String> {
    if let Some(id) = params
        .runtime_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(id.to_string());
    }
    if !shell_events {
        return None;
    }
    let name = params
        .cmd
        .as_deref()
        .map(str::trim)
        .and_then(|cmd| cmd.rsplit(['/', '\\']).next())?;
    SHELL_EVENT_PROGRAMS.contains(&name).then(|| name.to_string())
}

/// 把建立 SSH 会话的错误映射为协议错误码。
fn ssh_error_code(error: &SshError) -> ErrorCode {
    match error {
        SshError::BadRequest(_) | SshError::UnsupportedSignal(_) => ErrorCode::BadRequest,
        SshError::HostKeyUnknown { .. } => ErrorCode::HostKeyUnknown,
        SshError::HostKeyChanged { .. } => ErrorCode::HostKeyChanged,
        SshError::ConsentRequired(_) => ErrorCode::ConsentRequired,
        SshError::InjectionFailed { .. } => ErrorCode::InjectionFailed,
        SshError::Runtime(_)
        | SshError::Connect { .. }
        | SshError::AuthFailed
        | SshError::HostKeyRejected { .. }
        | SshError::Closed => ErrorCode::SshConnectFailed,
    }
}

/// 建立 SSH 会话失败时返回的 RPC 错误（消息不含凭据）。
fn ssh_rpc_error(error: SshError) -> RpcError {
    RpcError::new(ssh_error_code(&error), error.to_string())
}

/// 校验 injected 创建参数并返回规范化 runtime ID。
///
/// 非空 `runtime_id` 要求显式授权注入且 `tty` 不得为 `false`；返回 `None`
/// 表示 native 会话。
fn managed_runtime_id(params: &CreateParams) -> Result<Option<String>, RpcError> {
    let Some(runtime_id) = params
        .runtime_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    if params.tty == Some(false) {
        return Err(RpcError::new(
            ErrorCode::BadRequest,
            "runtime_id 存在时 tty 不能为 false（runtime 仅支持 PTY） / \
             tty must not be false when runtime_id is set (runtime is PTY-only)",
        ));
    }
    if params.allow_injection != Some(true) {
        return Err(RpcError::new(
            ErrorCode::InjectionDenied,
            "未授权注入 runtime / injection is not authorized for the runtime",
        ));
    }
    Ok(Some(runtime_id.to_string()))
}

/// 由创建参数构造 `PtyConfig`；缺省命令走平台 shell。
fn pty_config(params: &CreateParams) -> PtyConfig {
    PtyConfig {
        program: params
            .cmd
            .clone()
            .filter(|cmd| !cmd.is_empty())
            .unwrap_or_else(default_program),
        args: params.args.clone().unwrap_or_default(),
        cwd: params.cwd.clone(),
        env: params.env.clone(),
        cols: params.cols.unwrap_or(DEFAULT_COLS),
        rows: params.rows.unwrap_or(DEFAULT_ROWS),
    }
}

/// 把 host 接入 relay 所需变量写入受管 spawn 的 env 覆盖表。
///
/// 写入的键（service 权威，一律覆盖调用方 `params.env` 中的同名值，其它键
/// 原样保留）：
/// - `TERMX_CONFIG_DIR`：service 配置目录；
/// - `TERMX_SESSION_ID`：本次新建的会话 id；
/// - `TERMX_RELAY_PATH`：`relay` 为 `Some` 时写该绝对路径，否则不写；
/// - `TERMX_TOKEN_FILE`：`token_file` 为 `Some` 时写该绝对路径，并空串覆盖
///   `TERMX_TOKEN`，避免 relay 读到与 service 不同的 token。
///
/// `env` 为 `None` 时先建表（底层以父环境为基线再覆盖）。
///
/// # 错误
/// `config_dir` / `token_file` 非法 UTF-8 时返回中英成对的原因说明；调用方必须
/// 把它当作创建失败上报，不得静默丢弃该变量。
fn relay_env(
    env: &mut Option<BTreeMap<String, String>>,
    config_dir: &Path,
    session_id: &str,
    relay: Option<PathBuf>,
    token_file: Option<&Path>,
) -> Result<(), String> {
    let config_dir = config_dir.to_str().ok_or_else(|| {
        format!(
            "配置目录不是合法 UTF-8，无法注入 {RELAY_CONFIG_DIR_ENV} / \
             config dir is not valid UTF-8, cannot inject {RELAY_CONFIG_DIR_ENV}: {}",
            config_dir.display()
        )
    })?;
    let token_file = token_file
        .map(|path| {
            path.to_str().map(str::to_string).ok_or_else(|| {
                format!(
                    "token 文件路径不是合法 UTF-8，无法注入 {RELAY_TOKEN_FILE_ENV} / \
                     token file path is not valid UTF-8, cannot inject {RELAY_TOKEN_FILE_ENV}: {}",
                    path.display()
                )
            })
        })
        .transpose()?;
    let map = env.get_or_insert_with(BTreeMap::new);
    map.insert(RELAY_CONFIG_DIR_ENV.to_string(), config_dir.to_string());
    map.insert(RELAY_SESSION_ID_ENV.to_string(), session_id.to_string());
    // 用空串覆盖父环境同名键：PtyConfig.env 是覆盖表，单纯 remove 不会
    // 阻止子进程继承 service 进程里的旧值（client 对空串视为未设置）。
    map.insert(RELAY_TOKEN_FILE_ENV.to_string(), String::new());
    if let Some(path) = token_file {
        map.insert(RELAY_TOKEN_FILE_ENV.to_string(), path);
        map.insert(RELAY_TOKEN_ENV.to_string(), String::new());
    }
    if let Some(path) = relay {
        match path.to_str() {
            Some(utf8) => {
                map.insert(RELAY_PATH_ENV.to_string(), utf8.to_string());
            }
            None => tracing::warn!(
                path = %path.display(),
                "relay 路径非 UTF-8，跳过 {RELAY_PATH_ENV} / relay path is not UTF-8, skipping {RELAY_PATH_ENV}"
            ),
        }
    }
    Ok(())
}

/// `current_exe()` 同目录下的 `termx-relay`（Windows 为 `termx-relay.exe`）
/// 绝对路径；当前 exe 路径取不到或文件不存在时返回 `None`（不写该变量）。
fn relay_binary_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let file_name = if cfg!(windows) {
        "termx-relay.exe"
    } else {
        "termx-relay"
    };
    let candidate = dir.join(file_name);
    candidate.is_file().then_some(candidate)
}

/// 平台缺省 shell：Windows `COMSPEC`（缺省 `cmd.exe`），其它 `SHELL`（缺省 `/bin/sh`）。
fn default_program() -> String {
    #[cfg(windows)]
    const ENV_KEY: &str = "COMSPEC";
    #[cfg(not(windows))]
    const ENV_KEY: &str = "SHELL";
    #[cfg(windows)]
    const FALLBACK: &str = "cmd.exe";
    #[cfg(not(windows))]
    const FALLBACK: &str = "/bin/sh";

    std::env::var(ENV_KEY)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| FALLBACK.to_string())
}

/// spawn 失败时写入会话的错误码。
fn spawn_error_code(error: &ProcError) -> ErrorCode {
    match error {
        ProcError::PtyFailed { .. } => ErrorCode::PtyFailed,
        _ => ErrorCode::SpawnFailed,
    }
}

/// 受管 spawn 失败时写入会话的错误码。
///
/// 事件通道打开失败属于 runtime 不可用；PTY 启动失败沿用原生错误码。
fn managed_spawn_error_code(error: &ManagedSpawnError) -> ErrorCode {
    match error {
        ManagedSpawnError::Io(_) => ErrorCode::RuntimeUnavailable,
        ManagedSpawnError::Proc(error) => spawn_error_code(error),
    }
}

/// `session.run` 并发守卫：持有期间占用一个父会话配额，Drop 时归还。
struct OneshotGuard {
    /// 共享状态。
    shared: SharedState,
    /// 计数键。
    key: OneshotKey,
}

impl Drop for OneshotGuard {
    fn drop(&mut self) {
        let mut state = lock_shared(&self.shared);
        let exhausted = match state.oneshot.get_mut(&self.key) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if exhausted {
            state.oneshot.remove(&self.key);
        }
    }
}

/// 检查并占用一个并发 `session.run` 配额；超限返回 `limit_exceeded`。
///
/// `key` 为解析后的父会话 id，根会话用 `None`；上限取自 `limits.max_oneshot_children`。
fn begin_oneshot(shared: &SharedState, key: OneshotKey) -> Result<OneshotGuard, RpcError> {
    let mut state = lock_shared(shared);
    let max = state.tree.limits().max_oneshot_children;
    let current = state.oneshot.get(&key).copied().unwrap_or(0);
    if current >= max {
        return Err(RpcError::new(
            ErrorCode::LimitExceeded,
            format!(
                "同一父会话并发 session.run 超过上限 {max} / concurrent session.run exceeds limit {max}"
            ),
        ));
    }
    *state.oneshot.entry(key.clone()).or_insert(0) = current + 1;
    Ok(OneshotGuard {
        shared: Arc::clone(shared),
        key,
    })
}

/// `session.run` 的 stdout/stderr 采集与截断状态（各保留前 64 KiB）。
struct RunCapture {
    /// 标准输出（PTY 输出也并入此处）。
    stdout: Vec<u8>,
    /// 标准错误（仅 stdio）。
    stderr: Vec<u8>,
    /// 任一输出超限。
    truncated: bool,
}

impl RunCapture {
    /// 空采集器。
    fn new() -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
        }
    }

    /// 按流追加一段输出；超过 64 KiB 只保留前段并置 `truncated`。
    ///
    /// PTY 合并流与 stdout 都进 `stdout`；stdio 的 stderr 进 `stderr`。
    fn push(&mut self, stream: OutputStream, data: &[u8]) {
        let target = match stream {
            OutputStream::Stderr => &mut self.stderr,
            OutputStream::Pty | OutputStream::Stdout => &mut self.stdout,
        };
        let room = RUN_OUTPUT_LIMIT.saturating_sub(target.len());
        if data.len() > room {
            target.extend_from_slice(&data[..room]);
            self.truncated = true;
        } else {
            target.extend_from_slice(data);
        }
    }
}

/// `session.run` 的终态归类。
enum RunTerminal {
    /// 正常退出码。
    Exited(i32),
    /// 中断：信号名与来源（`signal` / `timeout`）。
    Interrupted(String, String),
}

/// `session.run` 等待线程的结果。
struct RunOutcome {
    /// 标准输出。
    stdout: Vec<u8>,
    /// 标准错误。
    stderr: Vec<u8>,
    /// 输出是否被截断。
    truncated: bool,
    /// 真实退出码。
    exit_code: Option<i32>,
    /// 终止信号名。
    signal: Option<String>,
    /// 是否超时。
    timed_out: bool,
    /// `keep=true` 时保留的会话 id。
    session_id: Option<String>,
}

/// 在阻塞线程内等待进程 `exited` / `signaled`，按 `timeout` 超时杀进程树。
fn wait_run(
    shared: SharedState,
    id: String,
    handle: Handle,
    events: Receiver<ProcEvent>,
    timeout_ms: u64,
    keep: bool,
) -> RunOutcome {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut capture = RunCapture::new();
    let mut exit_code = None;
    let mut signal = None;
    let mut timed_out = false;
    let mut pending_terminal: Option<RunTerminal> = None;
    let mut drain_deadline: Option<Instant> = None;

    loop {
        let now = Instant::now();
        let wait_until = drain_deadline.unwrap_or(deadline);
        let remaining = wait_until.saturating_duration_since(now);
        match events.recv_timeout(remaining) {
            Ok(ProcEvent::Output { data, stream }) => {
                collect_run_output(&shared, &id, stream, &data, &mut capture);
            }
            Ok(ProcEvent::Exited(code)) => {
                exit_code = Some(code);
                pending_terminal = Some(RunTerminal::Exited(code));
                drain_deadline = Some(now + TERMINAL_DRAIN);
            }
            Ok(ProcEvent::Signaled(signo)) => {
                let name = signal_name(signo).to_string();
                signal = Some(name.clone());
                pending_terminal =
                    Some(RunTerminal::Interrupted(name, "signal".to_string()));
                drain_deadline = Some(now + TERMINAL_DRAIN);
            }
            // 本地原生后端不产生带外事件；忽略。
            Ok(ProcEvent::ShellEvent(_)) => {}
            Err(RecvTimeoutError::Timeout) => {
                if pending_terminal.is_some() {
                    break;
                }
                timed_out = true;
                if let Ok(mut handle) = handle.lock() {
                    let _ = handle.terminate();
                }
                mark_run_terminal(
                    &shared,
                    &id,
                    RunTerminal::Interrupted("SIGKILL".to_string(), "timeout".to_string()),
                );
                drain_run_output(&shared, &id, &events, &mut capture);
                break;
            }
            Err(RecvTimeoutError::Disconnected) => {
                if pending_terminal.is_none() {
                    // 通道在终态前关闭：按中断终态收敛，不伪造退出码。
                    mark_run_terminal(
                        &shared,
                        &id,
                        RunTerminal::Interrupted("UNKNOWN".to_string(), "signal".to_string()),
                    );
                }
                break;
            }
        }
    }

    if let Some(terminal) = pending_terminal {
        mark_run_terminal(&shared, &id, terminal);
    }

    let session_id = {
        let mut state = lock_shared(&shared);
        state.handles.remove(&id);
        if keep {
            Some(id.clone())
        } else {
            state.tree.remove(&id);
            state.subscribers.remove(&id);
            state.lease_owners.remove(&id);
            state.web_activity.remove(&id);
            state.dsr_tail.remove(&id);
            None
        }
    };

    RunOutcome {
        stdout: capture.stdout,
        stderr: capture.stderr,
        truncated: capture.truncated,
        exit_code,
        signal,
        timed_out,
        session_id,
    }
}

/// 把一段运行输出写入会话树（供 `keep` 后 `read`）并采集到结果缓冲。
fn collect_run_output(
    shared: &SharedState,
    id: &str,
    stream: OutputStream,
    data: &[u8],
    capture: &mut RunCapture,
) {
    {
        let mut state = lock_shared(shared);
        let _ = state.tree.append_output(id, data, &now_rfc3339());
    }
    capture.push(stream, data);
}

/// 仅在超时被杀后短暂排空已产生输出；忽略终态，不改变 `timed_out`。
fn drain_run_output(
    shared: &SharedState,
    id: &str,
    events: &Receiver<ProcEvent>,
    capture: &mut RunCapture,
) {
    let deadline = Instant::now() + RUN_TIMEOUT_DRAIN;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(remaining) {
            Ok(ProcEvent::Output { data, stream }) => {
                collect_run_output(shared, id, stream, &data, capture);
            }
            Ok(ProcEvent::Exited(_)) | Ok(ProcEvent::Signaled(_)) => break,
            Ok(ProcEvent::ShellEvent(_)) => {}
            Err(_) => break,
        }
    }
}

/// 把 `session.run` 的终态写入会话树；已终态（如被外部 terminate）时静默忽略。
fn mark_run_terminal(shared: &SharedState, id: &str, terminal: RunTerminal) {
    let mut state = lock_shared(shared);
    let ts = now_rfc3339();
    let _ = match terminal {
        RunTerminal::Exited(code) => state.tree.mark_exited(id, code, &ts),
        RunTerminal::Interrupted(signal, source) => {
            state.tree.mark_interrupted(id, &signal, &source, &ts)
        }
    };
}

/// 为会话启动事件泵线程。
fn spawn_pump(shared: SharedState, id: String, events: std::sync::mpsc::Receiver<ProcEvent>) {
    let thread_name = format!("termx-pump-{}", &id[..id.len().min(8)]);
    let _ = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || pump(shared, id, events));
}

/// 事件泵：读 `ProcEvent`，更新会话树并广播新事件。
///
/// 终态事件不立即应用：`Exited` / `Signaled` 只标记 pending，继续排空同一
/// 进程事件通道；通道关闭（读/等线程都已退出）后才落终态。这样不会因为
/// 终态先于尾部 Output 到达而让 `append_output` 拒绝输出。
fn pump(shared: SharedState, id: String, events: std::sync::mpsc::Receiver<ProcEvent>) {
    let mut pending_terminal = None;
    let mut drain_deadline: Option<Instant> = None;

    loop {
        let event = if let Some(deadline) = drain_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match events.recv_timeout(remaining) {
                Ok(event) => event,
                Err(_) => break,
            }
        } else {
            match events.recv() {
                Ok(event) => event,
                Err(_) => break,
            }
        };

        match event {
            ProcEvent::Exited(_) | ProcEvent::Signaled(_) => {
                pending_terminal.get_or_insert(event);
                drain_deadline = Some(Instant::now() + TERMINAL_DRAIN);
            }
            other => {
                let _ = apply_event(&shared, &id, other);
            }
        }
    }

    if let Some(event) = pending_terminal {
        let _ = apply_event(&shared, &id, event);
    }
}

/// 为受管会话启动 shell 事件泵线程。
///
/// 泵在阻塞线程中 `blocking_recv`，不与 tokio 调度器共享线程；通道结束或会话
/// 进入终态时退出。
fn spawn_shell_pump(shared: SharedState, id: String, events: mpsc::Receiver<ShellEvent>) {
    let thread_name = format!("termx-shell-{}", &id[..id.len().min(8)]);
    let _ = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || shell_pump(shared, id, events));
}

/// shell 事件泵：`D` 前先排空 PTY 输出；`S` 先屏障、再等对应输出已应用，然后回 ack。
///
/// 屏障等待有上限，超时只记录，不阻塞泵；会话终态或通道结束时退出。`S`
/// 只用于同步，不写入 transcript，也不广播为会话事件。
fn shell_pump(shared: SharedState, id: String, mut events: mpsc::Receiver<ShellEvent>) {
    while let Some(event) = events.blocking_recv() {
        match event.kind {
            ShellEventKind::Sync => {
                handle_sync(&shared, &id, &event);
                continue;
            }
            ShellEventKind::CommandEnd => {
                let barrier = {
                    let state = lock_shared(&shared);
                    state
                        .managed
                        .get(&id)
                        .map(|resources| resources.barrier.clone())
                };
                if let Some(barrier) = barrier {
                    if let Err(error) = barrier.barrier(DEFAULT_BARRIER_TIMEOUT) {
                        tracing::debug!(
                            %error,
                            session = %id,
                            "shell 事件屏障未在时限内排空 / shell event barrier timed out"
                        );
                    }
                }
            }
            _ => {}
        }
        let now = now_rfc3339();
        let mut state = lock_shared(&shared);
        match state.tree.managed_apply(&id, &event, &now) {
            Ok(_) => {
                if state.tree.managed_take_background_output(&id) {
                    let _ = state
                        .tree
                        .push_background_output_warning(&id, &now);
                }
                if state.tree.managed_take_writer_unverified(&id) {
                    let _ = state
                        .tree
                        .push_writer_unverified_warning(&id, &now);
                }
                broadcast_pending(&mut state, &id);
            }
            Err(SessionTreeError::AlreadyTerminal) | Err(SessionTreeError::NotFound) => break,
            Err(error) => {
                tracing::warn!(
                    %error,
                    session = %id,
                    "应用 shell 事件失败 / failed to apply shell event"
                );
            }
        }
    }
}

/// 处理带外 `S`：克隆屏障与已应用计数后立即释放 `Shared` 锁，再阻塞等待。
///
/// 成功或失败都回 `K`；会话资源已释放时不伪造 ack，由 host 侧超时降级。
fn handle_sync(shared: &SharedState, id: &str, event: &ShellEvent) {
    let resources = {
        let state = lock_shared(shared);
        state.managed.get(id).map(|resources| {
            (
                resources.barrier.clone(),
                Arc::clone(&resources.applied_output),
                resources.ack.clone(),
            )
        })
    };
    let Some((barrier, applied, ack)) = resources else {
        tracing::debug!(session = %id, "sync 到达时会话资源已释放 / sync for released session");
        return;
    };
    let ok = sync_barrier(&barrier, &applied, id);
    if !ack.ack(event.id.as_deref().unwrap_or_default(), ok) {
        tracing::debug!(session = %id, "sync ack 未投递 / sync ack not delivered");
    }
}

/// `S` 屏障：先排空 PTY，再等对应 `Output` 真正应用到 transcript。
///
/// 返回 `false` 表示屏障失败/超时或平台不支持，调用方不得声称精确。
fn sync_barrier(barrier: &BarrierHandle, applied: &AtomicU64, id: &str) -> bool {
    let output_seq = match barrier.barrier(SHELL_SYNC_BARRIER_TIMEOUT) {
        Ok(BarrierReport::Drained { output_seq }) => output_seq,
        Ok(BarrierReport::Unsupported) => {
            tracing::debug!(session = %id, "PTY 后端不支持屏障 / PTY backend has no barrier");
            return false;
        }
        Err(error) => {
            tracing::debug!(
                %error,
                session = %id,
                "sync 屏障失败 / sync barrier failed"
            );
            return false;
        }
    };
    let deadline = Instant::now() + SHELL_SYNC_APPLIED_TIMEOUT;
    loop {
        let applied_now = applied.load(AtomicOrdering::Acquire);
        if applied_now >= output_seq {
            return true;
        }
        if Instant::now() >= deadline {
            tracing::debug!(
                session = %id,
                output_seq,
                applied = applied_now,
                "等待已应用输出超时 / waiting for applied output timed out"
            );
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// 应用单个进程事件并广播产生的会话事件；返回是否已进入终态。
fn apply_event(shared: &SharedState, id: &str, event: ProcEvent) -> bool {
    let now = now_rfc3339();
    let terminal = matches!(event, ProcEvent::Exited(_) | ProcEvent::Signaled(_));
    let mut state = lock_shared(shared);
    let mut dsr_count = 0usize;
    let applied = match event {
        ProcEvent::Output { data, .. } => {
            // Linux patched pwsh 会发 DSR（ESC[6n）并等终端应答；序列可能跨
            // Output chunk，保留最近 3 字节 tail，统计本次新出现的查询次数。
            let mut tail = state.dsr_tail.remove(id).unwrap_or_default();
            dsr_count = count_dsr_queries(&mut tail, &data);
            state.dsr_tail.insert(id.to_string(), tail);
            // 只有真正写入 transcript 的 `Output` 才计入已应用序号；`S`
            // 屏障据此判定对应输出已 apply，而不只是进了 ProcEvent 队列。
            if state.tree.managed_append_pty(id, &data).is_ok() {
                if let Some(resources) = state.managed.get(id) {
                    resources
                        .applied_output
                        .fetch_add(1, AtomicOrdering::Release);
                }
            }
            state.tree.append_output(id, &data, &now)
        }
        ProcEvent::Exited(code) => state.tree.mark_exited(id, code, &now),
        ProcEvent::Signaled(signal) => {
            state
                .tree
                .mark_interrupted(id, signal_name(signal), "signal", &now)
        }
        // 本地受管会话走独立 shell 泵；SSH helper 的 `ProcEvent::ShellEvent`
        // 与输出共用同一事件流，在这里按受管事件应用，并同样发出后台写者警告。
        ProcEvent::ShellEvent(event) => {
            let result = state.tree.managed_apply(id, &event, &now);
            if result.is_ok() {
                if state.tree.managed_take_background_output(id) {
                    let _ = state.tree.push_background_output_warning(id, &now);
                }
                if state.tree.managed_take_writer_unverified(id) {
                    let _ = state.tree.push_writer_unverified_warning(id, &now);
                }
            }
            result.map(|_| ())
        }
    };
    if applied.is_ok() {
        broadcast_pending(&mut state, id);
    }
    let dsr_flags = (dsr_count > 0).then(|| {
        let lease_owner = state.lease_owners.get(id).cloned();
        let attached_owner = lease_owner.clone().filter(|owner| {
            state
                .subscribers
                .get(id)
                .is_some_and(|subscribers| subscribers.contains_key(owner))
        });
        let web_attached = lease_owner.as_deref() == Some(WEB_OWNER)
            && state
                .web_activity
                .get(id)
                .is_some_and(|active_at| active_at.elapsed() < WEB_ATTACH_ACTIVE_TTL);
        (lease_owner, attached_owner, web_attached)
    });
    let dsr_handle = (dsr_count > 0)
        .then(|| state.handles.get(id).map(Arc::clone))
        .flatten();
    if terminal {
        state.handles.remove(id);
        if let Some(resources) = state.managed.remove(id) {
            resources.shutdown();
        }
    }
    drop(state);
    if let Some(handle) = dsr_handle {
        let mut handle = handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let reply = dsr_flags.is_some_and(|(lease_owner, attached_owner, web_attached)| {
            should_reply_dsr(
                handle.is_ssh(),
                lease_owner.as_deref(),
                |owner| attached_owner.as_deref() == Some(owner),
                web_attached,
            )
        });
        if reply {
            for _ in 0..dsr_count {
                let _ = handle.write(b"\x1b[1;1R");
            }
        }
    }
    terminal
}

/// 统计本次 Output chunk 新出现的 DSR 查询次数（跨 chunk tail 不重复计数）。
///
/// `tail` 保留最近 3 字节（`ESC[6n` 长度 4 减 1），仅保留跨 chunk 的前缀；
/// 返回 `tail + data` 中完整匹配数，并把 `tail` 更新为拼接后的最后 3 字节。
fn count_dsr_queries(tail: &mut Vec<u8>, data: &[u8]) -> usize {
    let keep = tail.len().saturating_sub(3);
    if keep > 0 {
        tail.drain(..keep);
    }
    tail.extend_from_slice(data);
    let count = tail
        .windows(4)
        .filter(|window| *window == b"\x1b[6n")
        .count();
    let tail_start = tail.len().saturating_sub(3);
    if tail_start > 0 {
        tail.drain(..tail_start);
    }
    count
}

/// 判断 service 是否应代答终端 DSR（`ESC[6n` → `ESC[1;1R`）。
///
/// - SSH 会话恒代答（保持既有行为；helper 侧无本地终端应答方）。
/// - 本地会话：Web xterm 近期有轮询/输入活动且 lease owner 为 `web` 时不代答
///   （xterm.js 自行应答）；只有 `lease_owner` 本身同时订阅了 `session.attach`
///   （同一连接既订阅又持 lease）才视为可应答附着终端并抑制代答；仅观察者或
///   其它连接持有 lease 均不抑制。
fn should_reply_dsr<F>(
    is_ssh: bool,
    lease_owner: Option<&str>,
    is_subscribed: F,
    web_attached: bool,
) -> bool
where
    F: Fn(&str) -> bool,
{
    if is_ssh {
        return true;
    }
    if web_attached {
        return false;
    }
    let attached_responder = lease_owner.is_some_and(is_subscribed);
    !attached_responder
}

/// 广播该会话自上次高水位以来的全部事件，并把高水位推进到最后一条。
///
/// 无新事件或没有订阅者时都不报错；调用方必须已持有 `Shared` 锁，且不得在
/// 持锁期间 `await`（`broadcast` 只做非阻塞 `try_send`）。
fn broadcast_pending(state: &mut Shared, id: &str) {
    let since = state.last_seq.get(id).copied().unwrap_or(0);
    let Ok(events) = state.tree.events_since(id, since) else {
        return;
    };
    if let Some(last) = events.last() {
        state.last_seq.insert(id.to_string(), last.seq);
    }
    broadcast(state, id, &events);
}

/// 把事件投递给该会话的全部订阅者；队满则标记对应连接断连。
fn broadcast(state: &mut Shared, id: &str, events: &[Event]) {
    if events.is_empty() {
        return;
    }
    let Some(subscribers) = state.subscribers.get_mut(id) else {
        return;
    };
    let mut broken = Vec::new();
    for (conn_id, subscriber) in subscribers.iter() {
        let mut failed = false;
        for event in events {
            let Ok(line) = to_json(event) else {
                continue;
            };
            if subscriber.events.try_send(line).is_err() {
                let _ = subscriber.disconnect.send(true);
                failed = true;
                break;
            }
        }
        if failed {
            broken.push(conn_id.clone());
        }
    }
    for conn_id in broken {
        subscribers.remove(&conn_id);
    }
}

/// 信号编号映射为协议信号名；未知映射 `"UNKNOWN"`。
fn signal_name(signo: i32) -> &'static str {
    match signo {
        2 => "SIGINT",
        9 => "SIGKILL",
        15 => "SIGTERM",
        _ => "UNKNOWN",
    }
}

/// 当前 Unix 毫秒。
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// 内部 RPC 错误；映射为协议错误码与说明。
pub(crate) struct RpcError {
    /// 协议错误码。
    pub(crate) code: ErrorCode,
    /// 可读说明（中英成对）。
    pub(crate) message: String,
}

impl RpcError {
    /// 构造错误。
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 由 [`ProcError`] 映射。
    fn proc(error: ProcError) -> Self {
        let code = match error {
            ProcError::WriteQueueFull => ErrorCode::LimitExceeded,
            ProcError::UnsupportedSignal(_) => ErrorCode::BadRequest,
            ProcError::SpawnFailed { .. } => ErrorCode::SpawnFailed,
            ProcError::PtyFailed { .. } => ErrorCode::PtyFailed,
            _ => ErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<SessionTreeError> for RpcError {
    fn from(error: SessionTreeError) -> Self {
        let code = match error {
            SessionTreeError::BadRequest(_) => ErrorCode::BadRequest,
            SessionTreeError::NotFound => ErrorCode::NotFound,
            SessionTreeError::SessionExists => ErrorCode::SessionExists,
            SessionTreeError::AlreadyTerminal => ErrorCode::AlreadyTerminal,
            SessionTreeError::PermissionDenied => ErrorCode::PermissionDenied,
            SessionTreeError::LimitExceeded => ErrorCode::LimitExceeded,
            SessionTreeError::DepthBlocked => ErrorCode::DepthBlocked,
            SessionTreeError::ResourceBlocked => ErrorCode::ResourceBlocked,
        };
        Self::new(code, error.to_string())
    }
}

#[cfg(test)]
mod remote_shell_event_tests {
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use super::{Shared, apply_event, count_dsr_queries, exec_timeout_result, should_reply_dsr};
    use termx_core::now_rfc3339;
    use termx_proc::ProcEvent;
    use termx_protocol::{
        contract::{CreateParams, ExecResult, Limits},
        shell_events::{PtyWriters, ShellEvent, ShellEventKind},
    };

    /// 构造一个启用受管记录的会话，返回共享状态与会话 id。
    fn shared_with_managed() -> (Arc<Mutex<Shared>>, String) {
        let mut shared = Shared::new(
            Limits::default(),
            4096,
            120_000,
            120_000,
            PathBuf::from("cfg"),
            None,
        );
        let now = now_rfc3339();
        let id = "root".to_string();
        shared
            .tree
            .create_with_id(id.clone(), CreateParams::default(), &now)
            .expect("根会话应创建成功");
        shared.tree.mark_started(&id, &now).expect("started");
        shared
            .tree
            .enable_managed(&id, 8, 1024)
            .expect("enable managed");
        (Arc::new(Mutex::new(shared)), id)
    }

    /// 超时结果保留当前记录的 interactive/incomplete/output，不伪造退出码。
    #[test]
    fn exec_timeout_result_preserves_current_record_marks() {
        let current = ExecResult {
            command_id: "cmd-1".to_string(),
            status: "running".to_string(),
            output: "Name:".to_string(),
            exit_code: None,
            incomplete: Some(false),
            interactive: Some(true),
            timed_out: false,
        };
        let timed = exec_timeout_result("cmd-1".to_string(), Some(current));
        assert_eq!(timed.command_id, "cmd-1");
        assert_eq!(timed.status, "running");
        assert_eq!(timed.output, "Name:");
        assert_eq!(timed.exit_code, None);
        assert_eq!(timed.incomplete, Some(false));
        assert_eq!(timed.interactive, Some(true));
        assert!(timed.timed_out);

        let pending = exec_timeout_result("cmd-2".to_string(), None);
        assert_eq!(pending.status, "running");
        assert_eq!(pending.output, "");
        assert_eq!(pending.incomplete, None);
        assert_eq!(pending.interactive, None);
        assert!(pending.timed_out);
    }

    /// DSR 代答策略：SSH 恒代答；本地只有同一连接同时 attach 订阅 + 持有 lease，
    /// 或 Web owner=web 且活动 <5s 时才抑制代答；仅观察者/其它连接 lease 不抑制。
    #[test]
    fn dsr_reply_policy_covers_owner_identity_web_and_ssh() {
        let subscribers = ["conn-a"];
        let is_subscribed = |owner: &str| subscribers.contains(&owner);

        assert!(should_reply_dsr(true, Some("conn-a"), is_subscribed, true));
        assert!(should_reply_dsr(true, None, is_subscribed, false));
        assert!(
            should_reply_dsr(false, None, is_subscribed, false),
            "本地无 lease 时应代答"
        );
        assert!(
            !should_reply_dsr(false, Some("conn-a"), is_subscribed, false),
            "同一连接 conn-a 既订阅又持 lease 时应抑制代答"
        );
        assert!(
            should_reply_dsr(false, Some("conn-b"), is_subscribed, false),
            "仅 conn-a 订阅、conn-b 持 lease 时不得抑制代答"
        );
        let other_observer = |owner: &str| owner == "conn-a";
        assert!(
            should_reply_dsr(false, Some("conn-b"), other_observer, false),
            "订阅者与 lease owner 不同连接时不得抑制代答"
        );
        assert!(
            should_reply_dsr(false, Some("conn-b"), |_| false, false),
            "无订阅的输入方不得抑制代答"
        );
        assert!(
            !should_reply_dsr(false, Some("web"), |_| false, true),
            "Web owner=web 且活动时应避免双答"
        );
    }

    /// DSR 计数：单 chunk 多个查询、跨 chunk tail 拼接均不重复计数。
    #[test]
    fn dsr_query_count_handles_multiple_and_split_chunks() {
        let mut tail = Vec::new();
        assert_eq!(count_dsr_queries(&mut tail, b"\x1b[6n"), 1);
        assert_eq!(tail, b"\x1b[6n"[1..]);
        assert_eq!(count_dsr_queries(&mut tail, b""), 0);

        let mut tail = Vec::new();
        assert_eq!(count_dsr_queries(&mut tail, b"pre\x1b[6"), 0);
        assert_eq!(tail, b"\x1b[6");
        assert_eq!(count_dsr_queries(&mut tail, b"npost"), 1);
        assert_eq!(count_dsr_queries(&mut tail, b""), 0);

        let mut tail = Vec::new();
        assert_eq!(
            count_dsr_queries(&mut tail, b"\x1b[6n-a-\x1b[6n-b-\x1b[6"),
            2
        );
        assert_eq!(count_dsr_queries(&mut tail, b"n"), 1);

        let mut tail = Vec::new();
        assert_eq!(count_dsr_queries(&mut tail, b"\x1b[6n\x1b[6n"), 2);
        assert_eq!(count_dsr_queries(&mut tail, b""), 0);
    }

    /// 远端 `ProcEvent::ShellEvent` 路径同样按写者状态标 incomplete 并发警告。
    #[test]
    fn remote_shell_event_residual_writer_marks_incomplete_and_warns() {
        let (shared, id) = shared_with_managed();
        let command_id = {
            let mut state = shared.lock().expect("lock");
            state
                .tree
                .managed_begin(&id, "daemon\n", 1_000)
                .expect("begin pending")
        };

        let start = ShellEvent {
            kind: ShellEventKind::CommandStart,
            pty_writers: Some(PtyWriters::Clean),
            code: None,
            id: None,
            command: Some("daemon".to_string()),
            started_at_ms: Some(1_000),
            ended_at_ms: None,
            data: None,
            dropped: false,
            interactive: false,
        };
        assert!(!apply_event(&shared, &id, ProcEvent::ShellEvent(start)));

        let end = ShellEvent {
            kind: ShellEventKind::CommandEnd,
            pty_writers: Some(PtyWriters::Residual),
            code: Some(0),
            id: None,
            command: None,
            started_at_ms: None,
            ended_at_ms: Some(1_100),
            data: None,
            dropped: false,
            interactive: false,
        };
        assert!(!apply_event(&shared, &id, ProcEvent::ShellEvent(end)));

        let state = shared.lock().expect("lock");
        let executed = state
            .tree
            .managed_exec(&id, &command_id)
            .expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(executed.exit_code, Some(0));
        let session = state.tree.status(&id).expect("status");
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.code == "background_output"),
            "应写入 background_output 警告: {:?}",
            session.warnings
        );
        assert!(
            session
                .warnings
                .iter()
                .all(|warning| warning.code != "pty_writers_unknown"),
            "Residual 不应写 pty_writers_unknown: {:?}",
            session.warnings
        );
    }

    /// 远端 `ProcEvent::ShellEvent` 的 D 为 Unknown：不标 incomplete，只发
    /// `pty_writers_unknown` 警告并消费降级标志。
    #[test]
    fn remote_shell_event_unknown_writer_warns_without_incomplete() {
        let (shared, id) = shared_with_managed();
        let command_id = {
            let mut state = shared.lock().expect("lock");
            state
                .tree
                .managed_begin(&id, "probe\n", 2_000)
                .expect("begin pending")
        };

        let start = ShellEvent {
            kind: ShellEventKind::CommandStart,
            pty_writers: Some(PtyWriters::Clean),
            code: None,
            id: None,
            command: Some("probe".to_string()),
            started_at_ms: Some(2_000),
            ended_at_ms: None,
            data: None,
            dropped: false,
            interactive: false,
        };
        assert!(!apply_event(&shared, &id, ProcEvent::ShellEvent(start)));

        let end = ShellEvent {
            kind: ShellEventKind::CommandEnd,
            pty_writers: Some(PtyWriters::Unknown),
            code: Some(0),
            id: None,
            command: None,
            started_at_ms: None,
            ended_at_ms: Some(2_100),
            data: None,
            dropped: false,
            interactive: false,
        };
        assert!(!apply_event(&shared, &id, ProcEvent::ShellEvent(end)));

        let mut state = shared.lock().expect("lock");
        let executed = state
            .tree
            .managed_exec(&id, &command_id)
            .expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.exit_code, Some(0));
        assert!(
            !state.tree.managed_take_writer_unverified(&id),
            "service 应用后应已消费 writer_unverified"
        );
        let session = state.tree.status(&id).expect("status");
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.code == "pty_writers_unknown"),
            "应写入 pty_writers_unknown 警告: {:?}",
            session.warnings
        );
        assert!(
            session
                .warnings
                .iter()
                .all(|warning| warning.code != "background_output"),
            "Unknown 不应写 background_output: {:?}",
            session.warnings
        );
    }
}

#[cfg(test)]
mod relay_env_tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::{
        RELAY_CONFIG_DIR_ENV, RELAY_PATH_ENV, RELAY_SESSION_ID_ENV, RELAY_TOKEN_ENV,
        RELAY_TOKEN_FILE_ENV, relay_env,
    };

    /// 一个与 service 无关的普通 env 键，注入后必须原样保留。
    const OTHER_KEY: &str = "OTHER_ENV";

    /// 权威键覆盖同名旧值，其它键保留，relay 路径按传入值写入。
    #[test]
    fn relay_env_overwrites_authoritative_keys_and_keeps_others() {
        let mut env = Some(BTreeMap::from([
            (RELAY_CONFIG_DIR_ENV.to_string(), "user-value".to_string()),
            (OTHER_KEY.to_string(), "keep".to_string()),
        ]));
        let relay = PathBuf::from("/opt/termx/termx-relay");
        relay_env(&mut env, Path::new("/cfg/termx"), "01TEST", Some(relay.clone()), None)
            .expect("合法 UTF-8 目录应注入成功");

        let env = env.expect("注入后 env 表应存在");
        assert_eq!(
            env.get(RELAY_CONFIG_DIR_ENV).map(String::as_str),
            Some("/cfg/termx"),
            "配置目录应被 service 覆盖"
        );
        assert_eq!(
            env.get(RELAY_SESSION_ID_ENV).map(String::as_str),
            Some("01TEST"),
            "会话 id 应为本次新建 id"
        );
        assert_eq!(
            env.get(RELAY_PATH_ENV).map(String::as_str),
            relay.to_str(),
            "relay 路径应写入传入的绝对路径"
        );
        assert_eq!(
            env.get(OTHER_KEY).map(String::as_str),
            Some("keep"),
            "非权威键必须保留"
        );
    }

    /// 自定义 token 文件路径进入 relay 环境，并移除可能冲突的直接 token。
    #[test]
    fn relay_env_injects_custom_token_file_and_removes_token_env() {
        let mut env = Some(BTreeMap::from([(
            RELAY_TOKEN_ENV.to_string(),
            "inherited-token".to_string(),
        )]));
        relay_env(
            &mut env,
            Path::new("/cfg/termx"),
            "01TEST",
            None,
            Some(Path::new("/secret/custom-token")),
        )
        .expect("合法 UTF-8 token 路径应注入成功");

        let env = env.expect("注入后 env 表应存在");
        assert_eq!(
            env.get(RELAY_TOKEN_FILE_ENV).map(String::as_str),
            Some("/secret/custom-token")
        );
        assert_eq!(
            env.get(RELAY_TOKEN_ENV).map(String::as_str),
            Some(""),
            "冲突的 TERMX_TOKEN 必须被空串覆盖"
        );
    }

    /// 无自定义 token 文件时清理继承的 `TERMX_TOKEN_FILE`，保留直接 token。
    #[test]
    fn relay_env_without_custom_token_file_clears_inherited_path() {
        let mut env = Some(BTreeMap::from([
            (RELAY_TOKEN_ENV.to_string(), "keep-token".to_string()),
            (RELAY_TOKEN_FILE_ENV.to_string(), "/stale/token".to_string()),
        ]));
        relay_env(&mut env, Path::new("/cfg/termx"), "01TEST", None, None)
            .expect("应注入成功");

        let env = env.expect("注入后 env 表应存在");
        assert_eq!(
            env.get(RELAY_TOKEN_ENV).map(String::as_str),
            Some("keep-token")
        );
        assert_eq!(
            env.get(RELAY_TOKEN_FILE_ENV).map(String::as_str),
            Some(""),
            "继承的 TERMX_TOKEN_FILE 必须被空串覆盖"
        );
    }

    /// 无 relay 二进制时不写 `TERMX_RELAY_PATH`，且从 `None` 建表。
    #[test]
    fn relay_env_omits_relay_path_when_binary_absent() {
        let mut env = None;
        relay_env(&mut env, Path::new("/cfg/termx"), "01TEST", None, None)
            .expect("合法 UTF-8 目录应注入成功");

        let env = env.expect("注入后 env 表应存在");
        assert!(
            !env.contains_key(RELAY_PATH_ENV),
            "缺少 relay 二进制时不得写 {RELAY_PATH_ENV}: {env:?}"
        );
        assert_eq!(
            env.get(RELAY_SESSION_ID_ENV).map(String::as_str),
            Some("01TEST")
        );
    }

    /// 配置目录非 UTF-8 时报错而非静默丢弃。
    #[test]
    fn relay_env_rejects_non_utf8_config_dir() {
        let mut env = None;
        let error = relay_env(&mut env, &non_utf8_path(), "01TEST", None, None)
            .expect_err("非 UTF-8 配置目录必须报错");
        assert!(
            error.contains(RELAY_CONFIG_DIR_ENV) && error.contains("UTF-8"),
            "错误说明应点名变量与原因: {error}"
        );
    }

    /// 非法 UTF-8 路径：Windows 用未配对代理项，Unix 用非法字节。
    fn non_utf8_path() -> PathBuf {
        #[cfg(windows)]
        let raw: OsString = {
            use std::os::windows::ffi::OsStringExt as _;
            OsString::from_wide(&[0xD800])
        };
        #[cfg(unix)]
        let raw: OsString = {
            use std::os::unix::ffi::OsStringExt as _;
            OsString::from_vec(vec![0xFF])
        };
        PathBuf::from(raw)
    }
}
