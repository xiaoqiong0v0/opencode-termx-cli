//! relay 主体：一个已决定的 child 程序 ↔ 一个独立 termx child session。
//!
//! 三条独立连接避免「读事件」与「发请求」互相阻塞：
//! - 控制连接：`session.create`（以及失败/EOF 时的 `session.terminate`）
//! - 事件连接：`session.attach(since_seq = 0)` + 持续读事件
//! - 输入连接：`session.claim` + `session.send` + 初始 `session.resize`
//!
//! detach 模式只保留控制连接与事件连接：不启用 raw mode、不建输入连接、
//! 不 claim、不读 stdin、不把 `Output` 写 stdout；仍等终态事件返回真实退出码。
//!
//! background 模式只保留控制连接：不启用 raw mode，`session.create` 成功并
//! 输出创建警告后立即返回 0；不建事件/输入连接、不 claim、不读 stdin、
//! 不 supervise，child 由 service 独立持有。
//!
//! relay 不解析命令文本、不判断命令边界；非 background 模式生命周期由 child 的
//! 终态事件决定，background 在创建完成即结束。

use std::{
    collections::BTreeMap,
    io::{IsTerminal, Read},
    path::Path,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use termx_client::{
    TERMX_TOKEN_ENV, TERMX_TOKEN_FILE_ENV,
    current::{CurrentClient, CurrentClientConfig, CurrentClientError},
};
use termx_protocol::contract::{
    AttachParams, AttachView, ClaimParams, CreateParams, DetachParams, ErrorCode, EventKind,
    ReleaseParams, ResizeParams, SendParams, SessionRef, TerminateParams, TreeParams, Warning,
};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, timeout},
};

use crate::cli::{CONFIG_DIR_ENV, CliError, RelayArgs, SESSION_ID_ENV};

/// 事件读取等待上限；无事件时循环重试，断线由读取错误立即暴露。
const EVENT_WAIT: Duration = Duration::from_secs(1);
/// 等待后台任务清理（release / detach）的上限。
const TASK_WAIT: Duration = Duration::from_secs(2);
/// stdin EOF 后等待 child 自然退出的宽限；超时即终止 child。
const EOF_GRACE: Duration = Duration::from_secs(2);
/// 终止后等待终态事件的上限。
const TERMINAL_WAIT: Duration = Duration::from_secs(5);
/// 单次 `session.terminate` 请求的等待上限。
const TERMINATE_WAIT: Duration = Duration::from_secs(2);
/// 单次 stdin 读取块大小。
const STDIN_CHUNK: usize = 4096;
/// 拿不到终端尺寸时使用的初始值。
const DEFAULT_COLS: u16 = 80;
/// 拿不到终端尺寸时使用的初始值。
const DEFAULT_ROWS: u16 = 24;
/// 初始 resize 失败不影响主流程。
const RESIZE_WARNING: &str = "termx-relay: 初始 resize 失败 / initial resize failed";
/// 不得传给 child 的敏感环境变量：token 与父会话身份。
///
/// `TERMX_SESSION_ID` 指向父会话，透传会让 child 冒充父身份；
/// `TERMX_EVENT_*` 是注入 runtime 的事件通道凭据，不属于普通 child。
const SENSITIVE_ENV_KEYS: [&str; 5] = [
    TERMX_TOKEN_ENV,
    TERMX_TOKEN_FILE_ENV,
    "TERMX_EVENT_ENDPOINT",
    "TERMX_EVENT_TOKEN",
    SESSION_ID_ENV,
];

/// relay 错误。
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// 参数解析错误。
    #[error(transparent)]
    Cli(#[from] CliError),
    /// 配置发现失败。
    #[error("配置错误 / configuration error: {0}")]
    Config(String),
    /// 客户端错误（连接 / 握手 / RPC / 传输）。
    #[error("客户端错误 / client error: {0}")]
    Client(#[from] CurrentClientError),
    /// 终端 raw mode 启用失败。
    #[error("启用 raw mode 失败 / failed to enable raw mode: {0}")]
    RawMode(String),
    /// 事件通道错误或等待终态超时。
    #[error("会话错误 / session error: {0}")]
    Session(String),
}

/// 事件连接上报的结果。
#[derive(Debug)]
enum EventOutcome {
    /// 自然退出码。
    Exit(i32),
    /// 被信号 / 控制中断。
    Signal {
        /// 信号名。
        signal: String,
        /// 触发来源。
        source: String,
    },
    /// child 自身错误终态。
    Error {
        /// 协议错误码。
        code: ErrorCode,
        /// 可读说明。
        message: String,
    },
    /// 事件连接异常（含会话被删除 / 连接关闭）。
    Link(String),
}

/// 输入连接上报的状态。
#[derive(Debug)]
enum InputMessage {
    /// stdin 已结束。
    Eof,
    /// 读取 stdin 或发送失败。
    Failed(String),
}

/// 解析后的参数进入 relay 主流程，返回进程退出码。
pub async fn run(args: RelayArgs) -> Result<i32, RelayError> {
    let detach = args.detach;
    let no_terminal = detach || args.background;
    // 非 detach/background 尽早进入 raw mode：避免连接/建会话期间的输入被终端行缓冲与回显；
    // detach/background 不接管终端，即使 stdin 是 TTY 也不启用 raw mode、不读 stdin。
    let raw = if no_terminal {
        RawModeGuard::disabled()
    } else {
        RawModeGuard::enable()?
    };

    let config =
        CurrentClientConfig::discover_from_dir(&args.config_dir, |key| std::env::var_os(key))
            .map_err(|error| RelayError::Config(error.to_string()))?;

    let mut control = CurrentClient::connect(config.clone()).await?;
    let parent_id = resolve_parent(&mut control, &args.parent).await?;
    let (cols, rows) = terminal_size();

    let config_dir = utf8_path("配置目录", "config dir", &args.config_dir)?;
    let cwd = utf8_path("工作目录", "cwd", &args.cwd)?;
    let runtime = args.runtime.filter(|value| !value.trim().is_empty());
    let allow_injection = runtime.is_some().then_some(true);

    let create = CreateParams {
        parent: Some(session_ref(&parent_id)),
        tty: Some(true),
        runtime_id: runtime,
        allow_injection,
        allow_resource: args.allow_resource.then_some(true),
        cmd: Some(args.program),
        args: Some(args.args),
        cwd: Some(cwd),
        env: Some(child_env(
            &config_dir,
            std::env::vars_os().filter_map(|(key, value)| {
                Some((key.to_str()?.to_string(), value.to_str()?.to_string()))
            }),
        )),
        name: args.name,
        cols: Some(cols),
        rows: Some(rows),
        ..Default::default()
    };
    create.validate().map_err(RelayError::Config)?;
    let created = control.create(create).await?;
    report_create_warnings(&created.warnings);
    // background 在 create 同步响应后立即返回：child 由 service 独立持有，
    // 后续 depth/resource 警告事件不转发到父会话。
    if args.background {
        return Ok(0);
    }
    let target = session_ref(&created.session.session_id);

    let mut event_client = match CurrentClient::connect(config.clone()).await {
        Ok(client) => client,
        Err(error) => {
            abort_child(&mut control, &target).await;
            return Err(error.into());
        }
    };
    let attached = AttachParams {
        target: target.clone(),
        view: Some(AttachView::Events),
        since_seq: Some(0),
    };
    if let Err(error) = event_client.attach(attached).await {
        abort_child(&mut control, &target).await;
        return Err(error.into());
    }

    let (event_tx, mut event_rx) = mpsc::channel(16);
    let (input_tx, mut input_rx) = mpsc::channel(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // detach 不建输入连接、不 claim、不读 stdin：`input_tx` 立即关闭且
    // `input_slot` 为 `None`，supervise 不会把通道关闭当成 stdin EOF。
    let input_task = if detach {
        drop(input_tx);
        None
    } else {
        let mut input_client = match CurrentClient::connect(config).await {
            Ok(client) => client,
            Err(error) => {
                abort_child(&mut control, &target).await;
                return Err(error.into());
            }
        };
        let claim = ClaimParams {
            target: target.clone(),
            force: None,
        };
        // child 可能在 create 与 claim 之间快速结束：claim 报 `AlreadyTerminal`
        // 说明它已是终态，跳过输入任务、继续读事件终态即可，不是 relay 失败。
        match input_client.claim(claim).await {
            Ok(_) => {
                let resize = ResizeParams {
                    target: target.clone(),
                    cols,
                    rows,
                };
                if let Err(error) = input_client.resize(resize).await {
                    eprintln!("{RESIZE_WARNING}: {error}");
                }
                Some(tokio::spawn(pump_input(
                    input_client,
                    target.clone(),
                    input_tx,
                    shutdown_rx,
                )))
            }
            Err(CurrentClientError::Rpc {
                code: ErrorCode::AlreadyTerminal,
                message,
                ..
            }) => {
                eprintln!(
                    "termx-relay: 子会话已结束，跳过输入任务 / child already terminal, skipping input: {message}"
                );
                drop(input_tx);
                None
            }
            Err(error) => {
                abort_child(&mut control, &target).await;
                return Err(error.into());
            }
        }
    };

    let event_task = tokio::spawn(pump_events(event_client, target.clone(), !detach, event_tx));
    // 没有输入任务时不给 supervise 输入通道：否则通道立刻关闭会被当成 stdin EOF。
    let input_slot = input_task.as_ref().map(|_| &mut input_rx);
    let result = supervise(&mut control, &target, &mut event_rx, input_slot).await;

    // 先恢复终端，再等后台任务做 release/detach。
    drop(raw);
    let _ = shutdown_tx.send(true);
    let _ = timeout(TASK_WAIT, event_task).await;
    if let Some(task) = input_task {
        let _ = timeout(TASK_WAIT, task).await;
    }
    result
}

/// 主监督循环：等待终态事件，同时在 stdin EOF / 信号 / 连接异常时终止 child。
///
/// `input_rx` 为 `None` 表示本次没有输入任务（claim 撞上已终态的 child），
/// 此时不得把通道关闭当成 stdin EOF 去 terminate。
async fn supervise(
    control: &mut CurrentClient,
    target: &SessionRef,
    event_rx: &mut mpsc::Receiver<EventOutcome>,
    mut input_rx: Option<&mut mpsc::Receiver<InputMessage>>,
) -> Result<i32, RelayError> {
    let mut eof_deadline: Option<Instant> = None;
    let mut terminated = false;
    let mut final_deadline: Option<Instant> = None;
    let mut signal = std::pin::pin!(shutdown_signal());

    loop {
        tokio::select! {
            maybe = event_rx.recv() => {
                match maybe {
                    Some(EventOutcome::Exit(code)) => return Ok(code),
                    Some(EventOutcome::Signal { signal, source }) => {
                        eprintln!(
                            "termx-relay: 子会话被信号中断 / child interrupted by signal {signal} ({source})"
                        );
                        return Ok(signal_exit_code(&signal));
                    }
                    Some(EventOutcome::Error { code, message }) => {
                        return Err(RelayError::Session(format!("{code:?}: {message}")));
                    }
                    Some(EventOutcome::Link(message)) => {
                        abort_child(control, target).await;
                        return Err(RelayError::Session(message));
                    }
                    None => {
                        return Err(RelayError::Session(
                            "事件通道提前关闭 / event channel closed early".to_string(),
                        ));
                    }
                }
            }
            maybe = recv_input(input_rx.as_deref_mut()) => {
                match maybe {
                    Some(InputMessage::Eof) => {
                        if !terminated && final_deadline.is_none() {
                            eof_deadline.get_or_insert_with(|| Instant::now() + EOF_GRACE);
                        }
                    }
                    Some(InputMessage::Failed(message)) => {
                        eprintln!("termx-relay: stdin 失败 / stdin failed: {message}");
                        if !terminated {
                            abort_child(control, target).await;
                            terminated = true;
                            final_deadline = Some(Instant::now() + TERMINAL_WAIT);
                        }
                    }
                    None => {
                        if !terminated && final_deadline.is_none() {
                            eof_deadline.get_or_insert_with(|| Instant::now() + EOF_GRACE);
                        }
                    }
                }
            }
            _ = wait_until(eof_deadline), if !terminated && final_deadline.is_none() => {
                eprintln!(
                    "termx-relay: 标准输入已结束，终止子会话 / stdin closed, terminating child session"
                );
                abort_child(control, target).await;
                terminated = true;
                final_deadline = Some(Instant::now() + TERMINAL_WAIT);
            }
            _ = wait_until(final_deadline), if final_deadline.is_some() => {
                return Err(RelayError::Session(
                    "等待子会话终态超时 / timed out waiting for child session terminal state"
                        .to_string(),
                ));
            }
            // `!terminated` 守卫：已终止后不再重复 terminate / 重置终态等待上限。
            _ = signal.as_mut(), if !terminated => {
                eprintln!(
                    "termx-relay: 收到退出信号，终止子会话 / shutdown signal received, terminating child session"
                );
                abort_child(control, target).await;
                terminated = true;
                final_deadline = Some(Instant::now() + TERMINAL_WAIT);
            }
        }
    }
}

/// 读取输入通道；`None`（本次没有输入任务）时永不完成。
///
/// 这样「无输入任务」不会落进 `recv() -> None` 的 EOF 分支，
/// 避免宽限期到点后误 terminate 已自然结束的 child。
async fn recv_input(input_rx: Option<&mut mpsc::Receiver<InputMessage>>) -> Option<InputMessage> {
    match input_rx {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending::<Option<InputMessage>>().await,
    }
}

/// 事件连接任务：按需把 `Output` 写 stdout，警告写 stderr，终态 / 错误上报给监督循环。
///
/// `forward_output` 为 `false`（detach）时忽略 `Output`：child 输出只留在
/// child session 的 transcript，不写 relay 的 stdout，也不当作错误。
async fn pump_events(
    mut client: CurrentClient,
    target: SessionRef,
    forward_output: bool,
    tx: mpsc::Sender<EventOutcome>,
) {
    let outcome = loop {
        match client.next_event_checked(EVENT_WAIT).await {
            Ok(Some(event)) => match event.kind {
                EventKind::Output { data } => {
                    if forward_output {
                        if let Err(message) = write_output(&data).await {
                            break EventOutcome::Link(message);
                        }
                    }
                }
                EventKind::Exited { exit_code } => break EventOutcome::Exit(exit_code),
                EventKind::Interrupted { signal, source } => {
                    break EventOutcome::Signal { signal, source };
                }
                EventKind::Error { code, message } => {
                    break EventOutcome::Error { code, message };
                }
                // 警告类事件必须可见：写显式 stderr，不静默吞掉。
                EventKind::DepthWarning {
                    code,
                    severity,
                    depth,
                    message,
                } => {
                    eprintln!(
                        "termx-relay: 深度警告 / depth warning [{code}] ({severity:?}, depth {depth}): {message}"
                    );
                }
                EventKind::ResourceWarning {
                    code,
                    severity,
                    message,
                    ..
                } => {
                    eprintln!(
                        "termx-relay: 资源警告 / resource warning [{code}] ({severity:?}): {message}"
                    );
                }
                EventKind::SessionBlocked { code, reason, .. } => {
                    eprintln!("termx-relay: 会话被阻断 / session blocked [{code:?}]: {reason}");
                }
                EventKind::OutputDropped {
                    from_seq,
                    to_seq,
                    bytes,
                } => {
                    eprintln!(
                        "termx-relay: 输出被丢弃 / output dropped seq {from_seq}..={to_seq} ({bytes} bytes)"
                    );
                }
                // relay 不参与的良性事件；穷举列举，新增事件类型时编译期强制复核。
                EventKind::SessionCreated { .. }
                | EventKind::SessionStarted {}
                | EventKind::WaitingInput { .. }
                | EventKind::InteractiveChanged { .. }
                | EventKind::LeaseChanged { .. } => {}
            },
            Ok(None) => continue,
            Err(error) => break EventOutcome::Link(error.to_string()),
        }
    };
    // 先上报终态，避免 detach 等待拖慢主循环退出。
    let _ = tx.send(outcome).await;
    let _ = client.detach(DetachParams { target }).await;
}

/// 把一条 `Output` 事件（base64）解码后写入 stdout 并 flush。
async fn write_output(data: &str) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let bytes = BASE64
        .decode(data)
        .map_err(|error| format!("输出 base64 解码失败 / output base64 decode failed: {error}"))?;
    let mut stdout = tokio::io::stdout();
    stdout
        .write_all(&bytes)
        .await
        .map_err(|error| format!("写 stdout 失败 / failed to write stdout: {error}"))?;
    stdout
        .flush()
        .await
        .map_err(|error| format!("刷新 stdout 失败 / failed to flush stdout: {error}"))
}

/// 输入连接任务：读 stdin → `session.send`，EOF / 错误上报，退出前 release。
async fn pump_input(
    mut client: CurrentClient,
    target: SessionRef,
    tx: mpsc::Sender<InputMessage>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let read = tokio::task::spawn_blocking(read_stdin_chunk);
        tokio::select! {
            _ = shutdown.changed() => break,
            joined = read => {
                let chunk = match joined {
                    Ok(Ok(chunk)) => chunk,
                    Ok(Err(error)) => {
                        let _ = tx.send(InputMessage::Failed(error.to_string())).await;
                        break;
                    }
                    Err(error) => {
                        let _ = tx.send(InputMessage::Failed(error.to_string())).await;
                        break;
                    }
                };
                if chunk.is_empty() {
                    let _ = tx.send(InputMessage::Eof).await;
                    let _ = shutdown.changed().await;
                    break;
                }
                let send = SendParams {
                    target: target.clone(),
                    data: Some(BASE64.encode(chunk)),
                    text: None,
                    enter: None,
                };
                if let Err(error) = client.send(send).await {
                    let _ = tx.send(InputMessage::Failed(error.to_string())).await;
                    break;
                }
            }
        }
    }
    let _ = client
        .release(ReleaseParams {
            target: target.clone(),
        })
        .await;
}

/// 阻塞读一块 stdin。
///
/// TTY 时 raw mode 已由 [`RawModeGuard`] 在进程级启用，读取得到原始字节。
fn read_stdin_chunk() -> std::io::Result<Vec<u8>> {
    let mut buffer = [0u8; STDIN_CHUNK];
    let read = std::io::stdin().lock().read(&mut buffer)?;
    Ok(buffer[..read].to_vec())
}

/// 路径转 UTF-8：协议字符串只接受 UTF-8，失败显式报错，不做有损转换。
fn utf8_path(cn_label: &str, en_label: &str, path: &Path) -> Result<String, RelayError> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        RelayError::Config(format!(
            "{cn_label} 必须是合法 UTF-8 / {en_label} must be valid UTF-8: {}",
            path.display()
        ))
    })
}

/// 是否为不得传给 child 的敏感键；Windows 环境变量名不区分大小写，统一忽略大小写比对。
fn is_sensitive_env_key(key: &str) -> bool {
    SENSITIVE_ENV_KEYS
        .iter()
        .any(|sensitive| sensitive.eq_ignore_ascii_case(key))
}

/// 组装 child 的环境：继承 relay 当前环境中 UTF-8 可表示的项，
/// 剔除敏感键，并显式写入 `TERMX_CONFIG_DIR`。
///
/// `vars` 由调用方从 `std::env::vars_os()` 过滤而来（非 UTF-8 项进不了协议）。
fn child_env(
    config_dir: &str,
    vars: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = vars
        .into_iter()
        .filter(|(key, _)| !is_sensitive_env_key(key))
        .collect();
    // 服务进程本身可能带着这些变量；覆盖为空，避免 Unix 的 envs 叠加把
    // service 的 token/父事件凭据泄漏给 child。
    for key in SENSITIVE_ENV_KEYS {
        env.insert(key.to_string(), String::new());
    }
    env.insert(CONFIG_DIR_ENV.to_string(), config_dir.to_string());
    env
}

/// 把 `session.create` 返回的警告逐条写 stderr（只含码 / 级别 / 深度 / 说明，不含凭据）。
fn report_create_warnings(warnings: &[Warning]) {
    for warning in warnings {
        eprintln!(
            "termx-relay: 创建警告 / create warning [{code}] ({severity:?}, depth {depth}): {message}",
            code = warning.code,
            severity = warning.severity,
            depth = warning.depth,
            message = warning.message,
        );
    }
}

/// 在会话树中按 id 或 path 解析父会话，避免把 path 误当 id 发给 service。
async fn resolve_parent(control: &mut CurrentClient, raw: &str) -> Result<String, RelayError> {
    let tree = control.tree(TreeParams::default()).await?;
    tree.sessions
        .iter()
        .find(|session| session.session_id == raw || session.path == raw)
        .map(|session| session.session_id.clone())
        .ok_or_else(|| {
            RelayError::Session(format!("父会话不存在 / parent session not found: {raw}"))
        })
}

/// 构造只带 `session_id` 的定位器。
fn session_ref(session_id: &str) -> SessionRef {
    SessionRef {
        session_id: Some(session_id.to_string()),
        path: None,
    }
}

/// 尽力终止 child；失败不改变 relay 主结果。
async fn abort_child(control: &mut CurrentClient, target: &SessionRef) {
    let params = TerminateParams {
        target: target.clone(),
        subtree: Some(true),
    };
    let _ = timeout(TERMINATE_WAIT, control.terminate(params)).await;
}

/// 初始终端尺寸；拿不到时回退到 80x24。
fn terminal_size() -> (u16, u16) {
    match crossterm::terminal::size() {
        Ok((cols, rows)) if cols > 0 && rows > 0 => (cols, rows),
        _ => (DEFAULT_COLS, DEFAULT_ROWS),
    }
}

/// 信号名映射为 POSIX 习惯的 128+signal；未知信号返回 1。
fn signal_exit_code(signal: &str) -> i32 {
    let name = signal.trim().to_ascii_uppercase();
    match name.as_str() {
        "SIGHUP" => 129,
        "SIGINT" => 130,
        "SIGQUIT" => 131,
        "SIGKILL" => 137,
        "SIGTERM" => 143,
        _ => 1,
    }
}

/// 等待一个可选截止时间；`None` 永不完成。
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

/// raw mode 守卫：启用成功后在 Drop 时恢复。
#[cfg(not(windows))]
struct RawModeGuard {
    /// 是否真正启用过。
    enabled: bool,
}

#[cfg(not(windows))]
impl RawModeGuard {
    /// 不启用 raw mode 的守卫（detach 模式下使用）。
    fn disabled() -> Self {
        Self { enabled: false }
    }

    /// TTY 时启用 raw mode；非 TTY 直接返回未启用守卫。
    fn enable() -> Result<Self, RelayError> {
        if !std::io::stdin().is_terminal() {
            return Ok(Self { enabled: false });
        }
        crossterm::terminal::enable_raw_mode()
            .map_err(|error| RelayError::RawMode(error.to_string()))?;
        Ok(Self { enabled: true })
    }
}

#[cfg(not(windows))]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.enabled {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

/// Windows raw mode：除清掉行输入/回显/处理 Ctrl-C 外，还必须开启
/// `ENABLE_VIRTUAL_TERMINAL_INPUT`，否则方向键/功能键以扫描码而不是 VT
/// 序列写入 stdin，父端会转发错字节给 child。
#[cfg(windows)]
struct RawModeGuard {
    /// 启用前的 `GetConsoleMode` 原型；`None` 表示未接管。
    original_mode: Option<u32>,
}

#[cfg(windows)]
impl RawModeGuard {
    /// 不启用 raw mode 的守卫（detach 模式下使用）。
    fn disabled() -> Self {
        Self { original_mode: None }
    }

    /// TTY 时启用带 VT input 的 raw mode；非 TTY 直接返回未接管守卫。
    fn enable() -> Result<Self, RelayError> {
        use windows::Win32::System::Console::{
            CONSOLE_MODE, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };

        if !std::io::stdin().is_terminal() {
            return Ok(Self {
                original_mode: None,
            });
        }
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) }
            .map_err(|error| RelayError::RawMode(error.to_string()))?;
        let mut current = CONSOLE_MODE(0);
        unsafe { GetConsoleMode(handle, &mut current) }
            .map_err(|error| RelayError::RawMode(error.to_string()))?;
        let next = CONSOLE_MODE(windows_vt_raw_mode(current.0));
        unsafe { SetConsoleMode(handle, next) }
            .map_err(|error| RelayError::RawMode(error.to_string()))?;
        Ok(Self {
            original_mode: Some(current.0),
        })
    }
}

#[cfg(windows)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Console::{CONSOLE_MODE, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode};

        if let Some(original) = self.original_mode {
            if let Ok(handle) = unsafe { GetStdHandle(STD_INPUT_HANDLE) } {
                let _ = unsafe { SetConsoleMode(handle, CONSOLE_MODE(original)) };
            }
        }
    }
}

/// 由原控制台输入模式计算带 VT input 的 raw mode。
#[cfg(windows)]
fn windows_vt_raw_mode(mode: u32) -> u32 {
    use windows::Win32::System::Console::{
        ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    };

    let clear = ENABLE_LINE_INPUT.0 | ENABLE_ECHO_INPUT.0 | ENABLE_PROCESSED_INPUT.0;
    (mode & !clear) | ENABLE_VIRTUAL_TERMINAL_INPUT.0
}

/// 平台退出信号；Unix 同时监听 SIGTERM，其余平台只监听 Ctrl-C。
#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// Windows 只监听 Ctrl-C（raw mode 下它通常是普通字节，由 child 处理）。
#[cfg(windows)]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

/// 其它平台没有可移植信号源；永不完成。
#[cfg(not(any(unix, windows)))]
async fn shutdown_signal() {
    std::future::pending::<()>().await;
}

/// 便于单元测试：父会话解析与信号映射不依赖网络。
#[cfg(test)]
mod tests {
    use super::*;

    /// 常见信号映射到 128+signal。
    #[test]
    fn signal_exit_codes_follow_posix() {
        assert_eq!(signal_exit_code("SIGINT"), 130);
        assert_eq!(signal_exit_code("sigterm"), 143);
        assert_eq!(signal_exit_code("UNKNOWN"), 1);
    }

    /// 定位器只带 session_id。
    #[test]
    fn session_ref_uses_id_only() {
        let reference = session_ref("abc");
        assert_eq!(reference.session_id.as_deref(), Some("abc"));
        assert!(reference.path.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_raw_mode_enables_vt_input() {
        use windows::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
            ENABLE_VIRTUAL_TERMINAL_INPUT,
        };

        let extra = 0x80;
        let original = ENABLE_LINE_INPUT.0
            | ENABLE_ECHO_INPUT.0
            | ENABLE_PROCESSED_INPUT.0
            | extra;
        let mode = windows_vt_raw_mode(original);
        assert_eq!(
            mode & (ENABLE_LINE_INPUT.0 | ENABLE_ECHO_INPUT.0 | ENABLE_PROCESSED_INPUT.0),
            0
        );
        assert_ne!(mode & ENABLE_VIRTUAL_TERMINAL_INPUT.0, 0);
        assert_ne!(mode & extra, 0, "无关控制台标志必须保留");
    }
}
