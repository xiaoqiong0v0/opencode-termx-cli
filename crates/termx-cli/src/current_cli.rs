//! `termx` CLI：基于 [`CurrentClient`] 的 `termx/1` 命令实现。
//!
//! 命令语义见 `docs/design/ADAPTER.md` §3；本模块只做参数映射、结果格式化与
//! 退出码映射，不解析终端渲染状态。所有会话级命令用 `-s, --session <id|path>`
//! 定位（默认 `default`），创建命令的新会话名用 `--name`，行数用 `-n/--lines`。

use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use termx_client::current::{CurrentClient, CurrentClientConfig, CurrentClientError};
use termx_protocol::contract::{
    AttachParams, AttachView, ClaimParams, CreateParams, ErrorCode, Event, ExecParams, PruneParams,
    ReadParams, ReleaseParams, ResizeParams, RunParams, SendParams, Session, SessionRef,
    SessionState, SignalParams, StatusParams, TerminateParams, TranscriptParams, TreeParams,
};

/// 会话定位缺省值。
const DEFAULT_SESSION: &str = "default";
/// `read` 缺省行数。
const DEFAULT_READ_LINES: u32 = 100;
/// `run` 缺省超时（ms）。
const RUN_TIMEOUT_DEFAULT_MS: u64 = 120_000;
/// `attach --since-seq` 回放事件的等待上限。
const ATTACH_REPLAY_WAIT: Duration = Duration::from_millis(200);

/// 顶层命令行。
#[derive(Debug, Parser)]
#[command(
    name = "termx",
    version,
    about = "termx 客户端 / termx client",
    after_help = USAGE
)]
pub struct Cli {
    /// 全局选项（可放在子命令前或后）。
    #[command(flatten)]
    global: GlobalArgs,
    /// 子命令。
    #[command(subcommand)]
    command: Command,
}

/// 全局选项。
#[derive(Debug, Args)]
struct GlobalArgs {
    /// 配置目录：从中读取 `port` / `token`（也可用非空 `TERMX_CONFIG_DIR`）。
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<PathBuf>,
    /// 显式覆盖 manager 端口。
    #[arg(long, global = true, value_name = "N")]
    port: Option<u16>,
    /// 显式覆盖 manager token。
    #[arg(long, global = true, value_name = "TOKEN")]
    token: Option<String>,
    /// 输出 JSON / emit JSON。
    #[arg(long, global = true)]
    json: bool,
}

/// 子命令。
#[derive(Debug, Subcommand)]
enum Command {
    /// 创建终端会话（默认 tty）。
    Local(LocalArgs),
    /// 一次性 native 执行并等待退出。
    Run(RunArgs),
    /// 读取会话输出。
    Read(ReadArgs),
    /// 写入文本（自动 claim）。
    Send(SendArgs),
    /// 查询会话状态。
    Status(SessionArgs),
    /// 附着会话并可选回放事件。
    Attach(AttachArgs),
    /// 断开本连接订阅。
    Detach(SessionArgs),
    /// 取得输入 lease。
    Claim(ClaimArgs),
    /// 释放输入 lease。
    Release(SessionArgs),
    /// 终止会话。
    Terminate(TerminateArgs),
    /// 清理终态会话。
    Prune(PruneArgs),
    /// 调整 PTY 尺寸。
    Resize(ResizeArgs),
    /// 发送信号。
    Signal(SignalArgs),
    /// 列出会话树。
    List(ListArgs),
    /// 执行命令（仅 injected；native 返回 unsupported_in_native）。
    Exec(ExecArgs),
    /// 读取命令记录（仅 injected；native 返回 unsupported_in_native）。
    Transcript(TranscriptArgs),
    /// 建立 SSH 远端受管会话。
    Ssh(SshArgs),
    /// 容器会话（未实现；请用 `ssh` 连到容器）。
    Docker(TrailingArgs),
}

/// 会话定位参数。
#[derive(Debug, Args)]
struct SessionArgs {
    /// 会话 id 或 path（支持 `a/b` 嵌套），缺省 `default`。
    #[arg(
        short = 's',
        long = "session",
        default_value = DEFAULT_SESSION,
        value_name = "ID|PATH"
    )]
    session: String,
}

/// `local` 参数。
#[derive(Debug, Args)]
struct LocalArgs {
    /// 使用 PTY（缺省）。
    #[arg(long = "tty", action = ArgAction::SetTrue, conflicts_with = "no_tty")]
    tty: bool,
    /// 使用管道（无 TTY）。
    #[arg(long = "no-tty", action = ArgAction::SetTrue)]
    no_tty: bool,
    /// 工作目录。
    #[arg(short = 'c', long = "cwd", value_name = "DIR")]
    cwd: Option<String>,
    /// 环境变量 `K=V`，可多次。
    #[arg(long = "env", value_name = "K=V")]
    env: Vec<String>,
    /// PTY 列数。
    #[arg(long, value_name = "N")]
    cols: Option<u16>,
    /// PTY 行数。
    #[arg(long, value_name = "N")]
    rows: Option<u16>,
    /// 新会话路径段，缺省 `default`。
    #[arg(long, default_value = DEFAULT_SESSION, value_name = "NAME")]
    name: String,
    /// 父会话 id 或 path。
    #[arg(long, value_name = "ID|PATH")]
    parent: Option<String>,
    /// 空闲超时（ms，0 = 永不）。
    #[arg(long, value_name = "MS")]
    idle_timeout: Option<u64>,
    /// 同名冲突时先终止旧会话。
    #[arg(long)]
    force: bool,
    /// 注入运行时 ID（存在即 injected；需 --allow-injection）。
    #[arg(long, value_name = "ID")]
    runtime: Option<String>,
    /// 当次授权注入。
    #[arg(long)]
    allow_injection: bool,
    /// 可执行文件与参数；`--` 后按原样传入。
    #[arg(
        value_name = "CMD",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    cmd: Vec<String>,
}

/// `run` 参数。
#[derive(Debug, Args)]
struct RunArgs {
    /// 命令文本，按空白拆分为 program + args。
    #[arg(value_name = "CMD")]
    command: String,
    /// 父会话 id 或 path。
    #[arg(long, value_name = "ID|PATH")]
    parent: Option<String>,
    /// 使用 PTY（缺省 false，即管道）。
    #[arg(long = "tty", action = ArgAction::SetTrue, conflicts_with = "no_tty")]
    tty: bool,
    /// 使用管道（缺省）。
    #[arg(long = "no-tty", action = ArgAction::SetTrue)]
    no_tty: bool,
    /// 超时（ms，禁止 0，上限 900000）。
    #[arg(long, default_value_t = RUN_TIMEOUT_DEFAULT_MS, value_name = "MS")]
    timeout: u64,
    /// 工作目录。
    #[arg(short = 'c', long = "cwd", value_name = "DIR")]
    cwd: Option<String>,
    /// 环境变量 `K=V`，可多次。
    #[arg(long = "env", value_name = "K=V")]
    env: Vec<String>,
    /// 结束后保留会话。
    #[arg(long)]
    keep: bool,
}

/// `read` 参数。
#[derive(Debug, Args)]
struct ReadArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 最后 N 行。
    #[arg(
        short = 'n',
        long = "lines",
        value_name = "N",
        conflicts_with_all = ["diff", "grep"]
    )]
    lines: Option<u32>,
    /// 按客户端游标增量读取。
    #[arg(long, conflicts_with = "grep")]
    diff: bool,
    /// 一次性检索保留输出。
    #[arg(long, value_name = "PATTERN")]
    grep: Option<String>,
    /// 取第 N 个匹配（配合 `--grep`）。
    #[arg(long, value_name = "N", requires = "grep")]
    nth: Option<i64>,
    /// 仅返回匹配行（配合 `--grep`）。
    #[arg(long, requires = "grep")]
    only_matches: bool,
    /// 读取前等待（ms）。
    #[arg(long, value_name = "MS")]
    delay: Option<u64>,
    /// 条件满足后再等待（ms）。
    #[arg(long, value_name = "MS")]
    lag: Option<u64>,
    /// 剥离 ANSI 后返回文本。
    #[arg(long)]
    text: bool,
    /// 数据源；当前只支持 `buffer`。
    #[arg(long, value_enum, default_value = "buffer")]
    source: ReadSource,
}

/// `read --source` 取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReadSource {
    /// 当前输出缓冲。
    Buffer,
    /// 已完成的命令记录（仅 injected）。
    History,
}

/// `send` 参数。
#[derive(Debug, Args)]
struct SendArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 要写入的文本。
    #[arg(value_name = "TEXT")]
    text: String,
    /// 追加换行。
    #[arg(long)]
    enter: bool,
}

/// `attach` 参数。
#[derive(Debug, Args)]
struct AttachArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 视图。
    #[arg(long, value_enum, default_value = "events")]
    view: ViewArg,
    /// 回放起点事件序号。
    #[arg(long, value_name = "N")]
    since_seq: Option<u64>,
}

/// `attach --view` 取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ViewArg {
    /// 事件流。
    Events,
    /// 屏幕快照。
    Screen,
}

impl From<ViewArg> for AttachView {
    fn from(value: ViewArg) -> Self {
        match value {
            ViewArg::Events => AttachView::Events,
            ViewArg::Screen => AttachView::Screen,
        }
    }
}

/// `claim` 参数。
#[derive(Debug, Args)]
struct ClaimArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 抢占已有 lease。
    #[arg(long)]
    force: bool,
}

/// `terminate` 参数。
#[derive(Debug, Args)]
struct TerminateArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 同时终止整棵子树。
    #[arg(long)]
    subtree: bool,
}

/// `prune` 参数。
#[derive(Debug, Args)]
struct PruneArgs {
    /// 按状态过滤，逗号分隔。
    #[arg(long, value_name = "S1,S2")]
    states: Option<String>,
    /// 仅清理不活跃超过该毫秒数的会话。
    #[arg(long, value_name = "MS")]
    older_than: Option<u64>,
}

/// `resize` 参数。
#[derive(Debug, Args)]
struct ResizeArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 列数。
    #[arg(long, value_name = "N")]
    cols: u16,
    /// 行数。
    #[arg(long, value_name = "N")]
    rows: u16,
}

/// `signal` 参数。
#[derive(Debug, Args)]
struct SignalArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 信号名。
    #[arg(value_name = "SIGINT|SIGTERM|SIGKILL", value_enum)]
    signal: SignalArg,
}

/// `signal` 取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SignalArg {
    /// SIGINT。
    #[value(name = "SIGINT")]
    Sigint,
    /// SIGTERM。
    #[value(name = "SIGTERM")]
    Sigterm,
    /// SIGKILL。
    #[value(name = "SIGKILL")]
    Sigkill,
}

impl SignalArg {
    /// 协议信号名。
    fn as_str(self) -> &'static str {
        match self {
            Self::Sigint => "SIGINT",
            Self::Sigterm => "SIGTERM",
            Self::Sigkill => "SIGKILL",
        }
    }
}

/// `list` 参数。
#[derive(Debug, Args)]
struct ListArgs {
    /// 按深度缩进展示。
    #[arg(long)]
    tree: bool,
    /// 按状态过滤，逗号分隔。
    #[arg(long, value_name = "S1,S2")]
    states: Option<String>,
}

/// `exec` 参数（仅 injected）。
#[derive(Debug, Args)]
struct ExecArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 命令文本。
    #[arg(value_name = "COMMAND")]
    command: String,
    /// 有界等待超时（ms）。
    #[arg(long, value_name = "MS")]
    timeout: Option<u64>,
}

/// `transcript` 参数（仅 injected）。
#[derive(Debug, Args)]
struct TranscriptArgs {
    /// 会话定位。
    #[command(flatten)]
    session: SessionArgs,
    /// 最近 N 条记录。
    #[arg(long, value_name = "N")]
    limit: Option<u32>,
}

/// `ssh` 参数。
#[derive(Debug, Args)]
struct SshArgs {
    /// 目标：`user@host[:port]`。
    #[arg(value_name = "USER@HOST[:PORT]")]
    target: String,
    /// 密码认证（与 `--key` 互斥）。
    #[arg(long, value_name = "PASSWORD", conflicts_with = "key")]
    password: Option<String>,
    /// 私钥认证（与 `--password` 互斥）。
    #[arg(long, value_name = "PATH")]
    key: Option<PathBuf>,
    /// 私钥口令（仅配合 `--key`）。
    #[arg(long, value_name = "PASSPHRASE", requires = "key")]
    passphrase: Option<String>,
    /// 接受任意主机密钥（仅测试/显式信任时使用）。
    #[arg(long)]
    any_host_key: bool,
    /// 远端 helper 路径。
    #[arg(
        long,
        value_name = "PATH",
        default_value = "/usr/local/bin/termx-helper"
    )]
    helper: String,
    /// 远端受管 shell 路径。
    #[arg(
        long,
        value_name = "PATH",
        default_value = "/usr/local/bin/termx-pwsh"
    )]
    cmd: String,
    /// 远端命令参数，可多次（如 `--arg -NoLogo`）。
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    cmd_args: Vec<String>,
    /// 远端 runtime ID（作为会话元数据上报）。
    #[arg(long, value_name = "ID")]
    runtime: Option<String>,
    /// 当次授权远端注入。
    #[arg(long)]
    allow_injection: bool,
    /// 新会话路径段，缺省 `default`。
    #[arg(long, default_value = DEFAULT_SESSION, value_name = "NAME")]
    name: String,
    /// 父会话 id 或 path。
    #[arg(long, value_name = "ID|PATH")]
    parent: Option<String>,
    /// PTY 列数。
    #[arg(long, value_name = "N")]
    cols: Option<u16>,
    /// PTY 行数。
    #[arg(long, value_name = "N")]
    rows: Option<u16>,
}

/// 未实现命令的占位参数。
#[derive(Debug, Args)]
struct TrailingArgs {
    /// 原样接受但忽略的尾部参数。
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    rest: Vec<String>,
}

/// 命令实现错误。
#[derive(Debug)]
pub enum CliError {
    /// 用法错误（退出码 2）。
    Usage(String),
    /// 当前不支持的能力（退出码 2）。
    Unsupported(String),
    /// 本地 I/O 失败（退出码 1）。
    Io(io::Error),
    /// 编解码失败（退出码 1）。
    Decode(String),
    /// 客户端连接 / 协议错误。
    Client(CurrentClientError),
}

impl CliError {
    /// 构造用法错误。
    fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    /// 返回进程退出码。
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) | Self::Unsupported(_) => 2,
            Self::Client(error) => match error {
                CurrentClientError::Unsupported(_) => 2,
                CurrentClientError::Rpc { code, .. }
                    if matches!(
                        *code,
                        ErrorCode::UnsupportedInNative | ErrorCode::RuntimeUnavailable
                    ) =>
                {
                    2
                }
                _ => 1,
            },
            Self::Io(_) | Self::Decode(_) => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Unsupported(message) | Self::Decode(message) => {
                formatter.write_str(message)
            }
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Client(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for CliError {}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<CurrentClientError> for CliError {
    fn from(error: CurrentClientError) -> Self {
        Self::Client(error)
    }
}

/// 执行命令并返回进程退出码。
pub async fn run(cli: Cli) -> Result<i32, CliError> {
    let Cli { global, command } = cli;
    let json = global.json;
    match command {
        Command::Local(args) => run_local(&global, args, json).await,
        Command::Run(args) => run_run(&global, args, json).await,
        Command::Read(args) => run_read(&global, args, json).await,
        Command::Send(args) => run_send(&global, args, json).await,
        Command::Status(args) => run_status(&global, args, json).await,
        Command::Attach(args) => run_attach(&global, args, json).await,
        Command::Detach(args) => run_detach(&global, args, json).await,
        Command::Claim(args) => run_claim(&global, args, json).await,
        Command::Release(args) => run_release(&global, args, json).await,
        Command::Terminate(args) => run_terminate(&global, args, json).await,
        Command::Prune(args) => run_prune(&global, args, json).await,
        Command::Resize(args) => run_resize(&global, args, json).await,
        Command::Signal(args) => run_signal(&global, args, json).await,
        Command::List(args) => run_list(&global, args, json).await,
        Command::Exec(args) => run_exec(&global, args, json).await,
        Command::Transcript(args) => run_transcript(&global, args, json).await,
        Command::Ssh(args) => run_ssh(&global, args, json).await,
        Command::Docker(args) => {
            let _ = args.rest;
            Err(CliError::Unsupported(
                "docker 直连未实现，请用 ssh 连到容器 / direct docker sessions are not implemented; use ssh into the container"
                    .to_string(),
            ))
        }
    }
}

/// 构造客户端配置：优先按 `--config-dir` 发现，显式 `--port` / `--token` 覆盖。
fn build_config(global: &GlobalArgs) -> Result<CurrentClientConfig, CliError> {
    let env = |key: &str| std::env::var_os(key);
    if let Some(dir) = &global.config_dir {
        match CurrentClientConfig::discover_from_dir(dir, env) {
            Ok(mut config) => {
                apply_overrides(&mut config, global);
                return Ok(config);
            }
            Err(error) => {
                if global.port.is_none() || global.token.is_none() {
                    return Err(CliError::Client(error));
                }
            }
        }
    }
    if let (Some(port), Some(token)) = (global.port, global.token.as_ref()) {
        return Ok(CurrentClientConfig::new(port, token.clone()));
    }
    let mut config = CurrentClientConfig::discover().map_err(CliError::Client)?;
    apply_overrides(&mut config, global);
    Ok(config)
}

/// 应用显式端口 / token 覆盖。
fn apply_overrides(config: &mut CurrentClientConfig, global: &GlobalArgs) {
    if let Some(port) = global.port {
        config.port = port;
    }
    if let Some(token) = &global.token {
        config.token = token.clone();
    }
}

/// 连接当前 service。
async fn connect(global: &GlobalArgs) -> Result<CurrentClient, CliError> {
    let config = build_config(global)?;
    CurrentClient::connect(config)
        .await
        .map_err(CliError::Client)
}

/// 把 `id|path` 定位解析为服务端可直接使用的 [`SessionRef`]。
///
/// 优先用 `session.tree` 找到实际 `session_id`；找不到时保留为用户输入的 path，
/// 由服务端返回 `not_found`（保留原始错误语义）。
async fn resolve_locator(
    client: &mut CurrentClient,
    locator: &str,
) -> Result<SessionRef, CliError> {
    let tree = client.tree(TreeParams::default()).await?;
    if let Some(session) = tree
        .sessions
        .iter()
        .find(|session| session.session_id == locator || session.path == locator)
    {
        return Ok(SessionRef {
            session_id: Some(session.session_id.clone()),
            path: None,
        });
    }
    Ok(SessionRef {
        session_id: None,
        path: Some(locator.to_string()),
    })
}

/// `local`：`session.create`。
async fn run_local(global: &GlobalArgs, args: LocalArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let parent = match &args.parent {
        Some(locator) => Some(resolve_locator(&mut client, locator).await?),
        None => None,
    };
    let params = build_create_params(&args, parent)?;
    let result = client.create(params).await?;
    if json {
        print_json(&result)?;
    } else {
        println!("session_id: {}", result.session.session_id);
        println!("path: {}", result.session.path);
        println!("state: {}", state_label(result.session.state));
        println!("tty: {}", result.session.tty);
        for warning in &result.warnings {
            println!("warning: {}: {}", warning.code, warning.message);
        }
    }
    Ok(0)
}

/// `ssh`：构造 `session.create` 的 SSH 参数并建立远端受管会话。
async fn run_ssh(global: &GlobalArgs, args: SshArgs, json: bool) -> Result<i32, CliError> {
    let (user, host, port) = parse_ssh_target(&args.target)?;
    let auth = match (&args.password, &args.key) {
        (Some(password), None) => json!({ "type": "password", "password": password }),
        (None, Some(key)) => json!({
            "type": "key",
            "path": key.to_string_lossy(),
            "passphrase": args.passphrase,
        }),
        _ => {
            return Err(CliError::usage(
                "ssh 需要且仅需要 --password 或 --key / ssh requires exactly one of --password or --key",
            ));
        }
    };
    let ssh = json!({
        "host": host,
        "port": port,
        "user": user,
        "auth": auth,
        "helper_path": args.helper,
        "accept_any_host_key": args.any_host_key,
    });

    let mut client = connect(global).await?;
    let parent = match &args.parent {
        Some(locator) => Some(resolve_locator(&mut client, locator).await?),
        None => None,
    };
    let mut cmd_args = args.cmd_args.clone();
    let cmd_name = args.cmd.rsplit(['/', '\\']).next().unwrap_or_default();
    if cmd_args.is_empty() && cmd_name == "termx-pwsh" {
        // 服务端 exec 没有终端客户端应答 DSR；默认非交互模式，避免 Linux pwsh 卡住。
        cmd_args = vec![
            "-NoLogo".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
        ];
    }
    let params = CreateParams {
        parent,
        tty: Some(true),
        runtime_id: args.runtime.clone(),
        cmd: Some(args.cmd.clone()),
        args: (!cmd_args.is_empty()).then_some(cmd_args),
        cwd: None,
        env: None,
        ssh: Some(ssh),
        docker: None,
        name: Some(args.name.clone()),
        force: None,
        idle_timeout: None,
        cols: args.cols,
        rows: args.rows,
        allow_depth: None,
        allow_resource: None,
        allow_injection: args.allow_injection.then_some(true),
    };
    params.validate().map_err(CliError::Usage)?;

    let result = client.create(params).await?;
    if json {
        print_json(&result)?;
    } else {
        println!("session_id: {}", result.session.session_id);
        println!("path: {}", result.session.path);
        println!("state: {}", state_label(result.session.state));
        println!("tty: {}", result.session.tty);
        for warning in &result.warnings {
            println!("warning: {}: {}", warning.code, warning.message);
        }
    }
    Ok(0)
}

/// 解析 `user@host[:port]`；端口缺省 22。
fn parse_ssh_target(raw: &str) -> Result<(String, String, u16), CliError> {
    let (user, rest) = raw.rsplit_once('@').ok_or_else(|| {
        CliError::usage("ssh 目标必须是 user@host[:port] / ssh target must be user@host[:port]")
    })?;
    let user = user.trim();
    if user.is_empty() || rest.trim().is_empty() {
        return Err(CliError::usage(
            "ssh 目标必须是 user@host[:port] / ssh target must be user@host[:port]",
        ));
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && !port.is_empty() => {
            let port = port.parse::<u16>().map_err(|_| {
                CliError::usage(format!(
                    "ssh 端口非法 / invalid ssh port: {port}"
                ))
            })?;
            if port == 0 {
                return Err(CliError::usage(
                    "ssh 端口不能为 0 / ssh port must not be 0",
                ));
            }
            (host.to_string(), port)
        }
        _ => (rest.to_string(), 22),
    };
    Ok((user.to_string(), host, port))
}

/// 由 `local` 参数构造并校验 `session.create` 参数。
fn build_create_params(
    args: &LocalArgs,
    parent: Option<SessionRef>,
) -> Result<CreateParams, CliError> {
    let (cmd, cmd_args) = match args.cmd.split_first() {
        Some((program, rest)) => (
            Some(program.clone()),
            (!rest.is_empty()).then(|| rest.to_vec()),
        ),
        None => (None, None),
    };
    let params = CreateParams {
        parent,
        tty: Some(args.tty || !args.no_tty),
        runtime_id: args.runtime.clone(),
        cmd,
        args: cmd_args,
        cwd: args.cwd.clone(),
        env: parse_env(&args.env)?,
        ssh: None,
        docker: None,
        name: Some(args.name.clone()),
        force: args.force.then_some(true),
        idle_timeout: args.idle_timeout,
        cols: args.cols,
        rows: args.rows,
        allow_depth: None,
        allow_resource: None,
        allow_injection: args.allow_injection.then_some(true),
    };
    params.validate().map_err(CliError::Usage)?;
    Ok(params)
}

/// `run`：`session.run`。
async fn run_run(global: &GlobalArgs, args: RunArgs, json: bool) -> Result<i32, CliError> {
    let (cmd, cmd_args) = split_command(&args.command)?;
    let mut params = RunParams {
        parent: None,
        tty: Some(args.tty && !args.no_tty),
        cmd,
        args: cmd_args,
        cwd: args.cwd.clone(),
        env: parse_env(&args.env)?,
        timeout: Some(args.timeout),
        keep: args.keep.then_some(true),
    };
    params.validate().map_err(CliError::Usage)?;

    let mut client = connect(global).await?;
    if let Some(locator) = &args.parent {
        params.parent = Some(resolve_locator(&mut client, locator).await?);
    }
    let result = client.run(params).await?;

    let stdout = decode_run_stream(&result.stdout)?;
    let stderr = decode_run_stream(&result.stderr)?;
    if json {
        let value = json!({
            "stdout": String::from_utf8_lossy(&stdout),
            "stderr": String::from_utf8_lossy(&stderr),
            "exit_code": result.exit_code,
            "signal": result.signal,
            "timed_out": result.timed_out,
            "truncated": result.truncated,
            "session_id": result.session_id,
        });
        print_json(&value)?;
        return Ok(0);
    }

    io::stdout().write_all(&stdout)?;
    io::stderr().write_all(&stderr)?;
    if result.timed_out {
        eprintln!("termx: run 超时 / run timed out");
        return Ok(1);
    }
    if result.signal.is_some() {
        return Ok(130);
    }
    Ok(normalize_exit(result.exit_code))
}

/// 把用户命令按空白拆成 program + args。
fn split_command(command: &str) -> Result<(String, Option<Vec<String>>), CliError> {
    let mut parts = command.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| CliError::usage("run 需要非空命令 / run requires a non-empty command"))?;
    let args: Vec<String> = parts.map(str::to_string).collect();
    Ok((program.to_string(), (!args.is_empty()).then_some(args)))
}

/// 解码 `run` 输出（base64）；非法输入视为协议错误。
fn decode_run_stream(data: &str) -> Result<Vec<u8>, CliError> {
    BASE64.decode(data).map_err(|error| {
        CliError::Decode(format!(
            "run 输出不是合法 base64 / run output is not valid base64: {error}"
        ))
    })
}

/// 把真实退出码收敛到 0..=255；非该范围的非零码按 1 处理。
fn normalize_exit(exit_code: Option<i32>) -> i32 {
    match exit_code {
        Some(code) if (0..=255).contains(&code) => code,
        Some(_) | None => 1,
    }
}

/// `read`：`session.read`，`--diff` 使用 config_dir 下持久化游标。
async fn run_read(global: &GlobalArgs, args: ReadArgs, json: bool) -> Result<i32, CliError> {
    if args.source == ReadSource::History {
        return Err(CliError::Unsupported(
            "read --source history 仅 injected 会话支持 / read --source history requires an injected session"
                .to_string(),
        ));
    }

    let mut params = ReadParams::default();
    if args.diff {
        params.diff = Some(true);
    } else if let Some(pattern) = &args.grep {
        params.grep = Some(pattern.clone());
        params.nth = args.nth;
        params.only_matches = args.only_matches.then_some(true);
    } else {
        params.lines = Some(args.lines.unwrap_or(DEFAULT_READ_LINES));
    }
    params.delay = args.delay;
    params.lag = args.lag;
    params.text = args.text.then_some(true);
    params.validate().map_err(CliError::Usage)?;

    let cursor_path = args
        .diff
        .then(|| cursor_path(global, &args.session.session))
        .transpose()?;
    let saved = cursor_path.as_deref().map(read_cursor).transpose()?;

    let mut client = connect(global).await?;
    params.target = resolve_locator(&mut client, &args.session.session).await?;
    let mut result = client.read(params).await?;

    if let (Some(saved), Some(path)) = (saved, cursor_path.as_deref()) {
        apply_saved_cursor(&mut result, saved);
        write_cursor(path, result.cursor)?;
    }

    if json {
        print_json(&result)?;
    } else {
        print_read(&result)?;
    }
    Ok(0)
}

/// 本地游标文件路径：`<config_dir>/cursors/<sanitized-session>.cursor`。
fn cursor_path(global: &GlobalArgs, locator: &str) -> Result<PathBuf, CliError> {
    let dir = global
        .config_dir
        .clone()
        .or_else(|| std::env::var_os(termx_client::TERMX_CONFIG_DIR_ENV).map(PathBuf::from))
        .ok_or_else(|| {
            CliError::usage(
                "--diff 需要 --config-dir（或非空 TERMX_CONFIG_DIR） / \
                 --diff requires --config-dir (or non-empty TERMX_CONFIG_DIR)",
            )
        })?;
    Ok(dir
        .join("cursors")
        .join(format!("{}.cursor", sanitize_segment(locator))))
}

/// 把定位串收敛为安全文件名片段。
fn sanitize_segment(locator: &str) -> String {
    let mut name = String::with_capacity(locator.len());
    for character in locator.chars() {
        if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
            name.push(character);
        } else {
            name.push('_');
        }
    }
    if name.is_empty() {
        DEFAULT_SESSION.to_string()
    } else {
        name
    }
}

/// 读取持久化游标；缺失或非法按 0。
fn read_cursor(path: &Path) -> Result<u64, CliError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.trim().parse::<u64>().unwrap_or(0)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(CliError::Io(error)),
    }
}

/// 写入新游标；目录不存在时创建。
fn write_cursor(path: &Path, cursor: u64) -> Result<(), CliError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, cursor.to_string())?;
    Ok(())
}

/// 按本地持久化游标裁剪服务端 `diff` 返回的原始字节。
///
/// 当前 service 的 `diff` 游标是连接级的（每次 CLI 调用都从 0 开始），因此
/// 在客户端用持久化游标裁掉已读部分；`--text` 因 ANSI 剥离无法做字节映射，
/// 保持服务端返回结果。
fn apply_saved_cursor(result: &mut termx_protocol::contract::ReadResult, saved: u64) {
    if result.encoding != "base64" {
        return;
    }
    let Ok(bytes) = BASE64.decode(&result.data) else {
        return;
    };
    let base = if result.dropped == Some(true) {
        result
            .dropped_range
            .as_ref()
            .map_or(0, |range| range.to_cursor.saturating_add(1))
    } else {
        0
    };
    if saved < base {
        return;
    }
    if saved > base {
        let offset = (saved - base) as usize;
        let sliced = if offset >= bytes.len() {
            &[][..]
        } else {
            &bytes[offset..]
        };
        result.data = BASE64.encode(sliced);
    }
    result.dropped = None;
    result.dropped_range = None;
}

/// 输出 `read` 结果：默认把 base64 解码为文本，`--text` 直接输出文本。
fn print_read(result: &termx_protocol::contract::ReadResult) -> Result<(), CliError> {
    if result.encoding != "base64" {
        io::stdout().write_all(result.data.as_bytes())?;
        return Ok(());
    }
    match BASE64.decode(&result.data) {
        Ok(bytes) => match std::str::from_utf8(&bytes) {
            Ok(_) => io::stdout().write_all(&bytes)?,
            Err(_) => {
                eprintln!(
                    "termx: 输出不是 UTF-8，按 base64 原样输出 / output is not UTF-8; emitting base64 raw"
                );
                io::stdout().write_all(result.data.as_bytes())?;
            }
        },
        Err(_) => {
            eprintln!(
                "termx: data 不是合法 base64，原样输出 / data is not valid base64; emitting raw"
            );
            io::stdout().write_all(result.data.as_bytes())?;
        }
    }
    Ok(())
}

/// `send`：先 claim（失败不阻断），再 send。
async fn run_send(global: &GlobalArgs, args: SendArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let _ = client
        .claim(ClaimParams {
            target: target.clone(),
            force: None,
        })
        .await;
    let result = client
        .send(SendParams {
            target,
            data: None,
            text: Some(args.text),
            enter: Some(args.enter),
        })
        .await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `status`：`session.status`。
async fn run_status(global: &GlobalArgs, args: SessionArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session).await?;
    let session = client.status(StatusParams { target }).await?;
    if json {
        print_json(&session)?;
    } else {
        print_session(&session);
    }
    Ok(0)
}

/// `attach`：`session.attach`，`--since-seq` 时短暂收取回放事件。
async fn run_attach(global: &GlobalArgs, args: AttachArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .attach(AttachParams {
            target,
            view: Some(args.view.into()),
            since_seq: args.since_seq,
        })
        .await?;

    let mut events: Vec<Event> = Vec::new();
    if args.since_seq.is_some() {
        while let Some(event) = client.next_event(ATTACH_REPLAY_WAIT).await {
            events.push(event);
        }
    }

    if json {
        print_json(&json!({ "attach": result, "events": events }))?;
    } else {
        println!("path: {}", result.session.path);
        println!("seq: {}", result.seq);
        println!("cursor: {}", result.cursor);
        if let Some(snapshot) = &result.snapshot {
            println!(
                "snapshot: {}x{} (seq {})",
                snapshot.cols, snapshot.rows, snapshot.seq
            );
            if let Some(content) = &snapshot.content {
                print!("{content}");
            }
        }
        for event in &events {
            println!("{}", serde_json::to_string(event).map_err(decode_error)?);
        }
    }
    Ok(0)
}

/// `detach`：`session.detach`。
async fn run_detach(global: &GlobalArgs, args: SessionArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session).await?;
    let result = client
        .detach(termx_protocol::contract::DetachParams { target })
        .await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `claim`：`session.claim`。
async fn run_claim(global: &GlobalArgs, args: ClaimArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .claim(ClaimParams {
            target,
            force: args.force.then_some(true),
        })
        .await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `release`：`session.release`。
async fn run_release(global: &GlobalArgs, args: SessionArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session).await?;
    let result = client.release(ReleaseParams { target }).await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `terminate`：`session.terminate`。
async fn run_terminate(
    global: &GlobalArgs,
    args: TerminateArgs,
    json: bool,
) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .terminate(TerminateParams {
            target,
            subtree: args.subtree.then_some(true),
        })
        .await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `prune`：`session.prune`。
async fn run_prune(global: &GlobalArgs, args: PruneArgs, json: bool) -> Result<i32, CliError> {
    let states = args.states.as_deref().map(parse_states).transpose()?;
    let mut client = connect(global).await?;
    let result = client
        .prune(PruneParams {
            states,
            older_than: args.older_than,
        })
        .await?;
    if json {
        print_json(&result)?;
    } else {
        println!("pruned: {}", result.pruned);
    }
    Ok(0)
}

/// `resize`：`session.resize`。
async fn run_resize(global: &GlobalArgs, args: ResizeArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .resize(ResizeParams {
            target,
            cols: args.cols,
            rows: args.rows,
        })
        .await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `signal`：`session.signal`。
async fn run_signal(global: &GlobalArgs, args: SignalArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .signal(SignalParams {
            target,
            signal: args.signal.as_str().to_string(),
        })
        .await?;
    print_simple(&result, json)?;
    Ok(0)
}

/// `list`：`session.tree`。
async fn run_list(global: &GlobalArgs, args: ListArgs, json: bool) -> Result<i32, CliError> {
    let states = args.states.as_deref().map(parse_states).transpose()?;
    let mut client = connect(global).await?;
    let result = client.tree(TreeParams { states }).await?;
    if json {
        print_json(&result)?;
    } else {
        for session in &result.sessions {
            let indent = if args.tree {
                "  ".repeat(session.depth as usize)
            } else {
                String::new()
            };
            println!(
                "{indent}{}\t{}\t{}",
                session.path,
                state_label(session.state),
                if session.tty { "tty" } else { "pipe" }
            );
        }
    }
    Ok(0)
}

/// `exec`：`session.exec`（仅 injected；native 由 service 返回 unsupported）。
async fn run_exec(global: &GlobalArgs, args: ExecArgs, json: bool) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .exec(ExecParams {
            target,
            command: args.command,
            timeout: args.timeout,
        })
        .await?;
    if json {
        print_json(&result)?;
    } else {
        println!("command_id: {}", result.command_id);
        println!("status: {}", result.status);
        if let Some(code) = result.exit_code {
            println!("exit_code: {code}");
        }
        if result.timed_out {
            println!("timed_out: true");
        }
        if result.incomplete.unwrap_or(false) {
            println!("incomplete: true");
        }
        if result.interactive.unwrap_or(false) {
            println!("interactive: true");
        }
        print!("{}", result.output);
    }
    Ok(result.exit_code.unwrap_or(0).clamp(0, 255))
}

/// `transcript`：`session.transcript`（仅 injected；native 由 service 返回 unsupported）。
async fn run_transcript(
    global: &GlobalArgs,
    args: TranscriptArgs,
    json: bool,
) -> Result<i32, CliError> {
    let mut client = connect(global).await?;
    let target = resolve_locator(&mut client, &args.session.session).await?;
    let result = client
        .transcript(TranscriptParams {
            target,
            limit: args.limit,
            command_id: None,
        })
        .await?;
    if json {
        print_json(&result)?;
    } else {
        for command in &result.commands {
            let mut flags = vec![command.status.as_str()];
            if command.incomplete.unwrap_or(false) {
                flags.push("incomplete");
            }
            if command.interactive.unwrap_or(false) {
                flags.push("interactive");
            }
            println!(
                "{} {} [{}]",
                command.started_at,
                command.command,
                flags.join(" ")
            );
        }
    }
    Ok(0)
}

/// 解析 `--env K=V` 列表。
fn parse_env(values: &[String]) -> Result<Option<BTreeMap<String, String>>, CliError> {
    if values.is_empty() {
        return Ok(None);
    }
    let mut map = BTreeMap::new();
    for value in values {
        let (key, val) = value.split_once('=').ok_or_else(|| {
            CliError::usage(format!("--env 需要 K=V 形式 / --env requires K=V: {value}"))
        })?;
        if key.is_empty() {
            return Err(CliError::usage(format!(
                "--env 的变量名不能为空 / --env key must not be empty: {value}"
            )));
        }
        map.insert(key.to_string(), val.to_string());
    }
    Ok(Some(map))
}

/// 解析逗号分隔的状态列表。
fn parse_states(value: &str) -> Result<Vec<SessionState>, CliError> {
    let mut states = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        states.push(match part {
            "created" => SessionState::Created,
            "running" => SessionState::Running,
            "waiting_input" => SessionState::WaitingInput,
            "exited" => SessionState::Exited,
            "interrupted" => SessionState::Interrupted,
            "error" => SessionState::Error,
            other => {
                return Err(CliError::usage(format!(
                    "未知会话状态 / unknown session state: {other}"
                )));
            }
        });
    }
    Ok(states)
}

/// 会话状态的可读名。
fn state_label(state: SessionState) -> &'static str {
    match state {
        SessionState::Created => "created",
        SessionState::Running => "running",
        SessionState::WaitingInput => "waiting_input",
        SessionState::Exited => "exited",
        SessionState::Interrupted => "interrupted",
        SessionState::Error => "error",
    }
}

/// 人类可读地打印会话。
fn print_session(session: &Session) {
    println!("session_id: {}", session.session_id);
    println!("path: {}", session.path);
    println!("state: {}", state_label(session.state));
    println!("depth: {}", session.depth);
    println!("parent: {}", session.parent.as_deref().unwrap_or("-"));
    println!("tty: {}", session.tty);
    println!(
        "runtime: {}",
        session.runtime.id.as_deref().unwrap_or("native")
    );
    println!("created_at: {}", session.created_at);
    println!("last_activity_at: {}", session.last_activity_at);
}

/// 输出 `{ ok }` 结果。
fn print_simple(
    result: &termx_protocol::contract::SimpleResult,
    json: bool,
) -> Result<(), CliError> {
    if json {
        print_json(result)
    } else {
        println!("ok: {}", result.ok);
        Ok(())
    }
}

/// 输出单行 JSON。
fn print_json<T: Serialize>(value: &T) -> Result<(), CliError> {
    let text = serde_json::to_string(value).map_err(decode_error)?;
    println!("{text}");
    Ok(())
}

/// serde 错误转 CLI 解码错误。
fn decode_error(error: serde_json::Error) -> CliError {
    CliError::Decode(error.to_string())
}

/// 用法说明（中英）。
const USAGE: &str = "\
命令 / Commands:
  local [<cmd>...]   创建会话（默认 tty）/ create a session (tty by default)
  run \"<cmd>\"        一次性 native 执行 / one-shot native run
  read               读取输出（-n/--lines、--diff、--grep）/ read output
  send \"<text>\"      写入文本（自动 claim）/ write text (auto claim)
  status | attach | detach | claim | release | terminate | prune | resize | signal
  list               会话树 / session tree
  exec | transcript  仅 injected / injected only
  ssh <user@host[:port]>  SSH 远端受管会话 / remote managed session
  docker             未实现，请用 ssh 连到容器 / unavailable; use ssh

定位 / Addressing:
  -s, --session <id|path>   会话 id 或 path（a/b 嵌套），缺省 default
  --name <NAME>             创建时的新路径段（不是定位）

全局 / Global:
  --config-dir <DIR>  读取 port/token（也可用 TERMX_CONFIG_DIR）
  --port <N>          显式覆盖端口
  --token <TOKEN>     显式覆盖 token
  --json              输出 JSON

退出码 / Exit codes:
  0 成功；1 连接/协议错误；2 用法错误或不支持；run 透传子进程退出码
";
