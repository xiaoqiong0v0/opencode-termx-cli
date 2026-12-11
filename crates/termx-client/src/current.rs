//! 当前契约客户端：连接 `termx/1` `CurrentService`（TCP + 一行 JSON 帧）。
//!
//! 传输形态：环回 TCP，首帧必须是 `hello`，之后每条请求 / 响应 / 事件都是
//! 一行 JSON。客户端按 `id` 配对响应；读循环遇到 [`Event`] 时入队，供
//! [`CurrentClient::next_event`] 拉取（`attach` 后 CLI 轮询）。

use std::{
    collections::VecDeque,
    ffi::OsString,
    fmt,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Serialize, de::DeserializeOwned};
use termx_protocol::contract::{
    AttachParams, AttachResult, ClaimParams, CreateParams, CreateResult, DetachParams, ErrorCode,
    Event, ExecParams, ExecResult, HelloParams, HelloResult, PruneParams, PruneResult, ReadParams,
    ReadResult, ReleaseParams, Request, ResizeParams, ResourcesParams, ResourcesResult, Response,
    RunParams, RunResult, RuntimeListResult, SendParams, Session, SignalParams, SimpleResult,
    StatusParams, TerminateParams, TranscriptParams, TranscriptResult, TreeParams,
    TreeResult, PROTOCOL_VERSION,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    time::{Instant, timeout},
};

use crate::ClientError;

/// `hello.client` 的默认标签。
pub const DEFAULT_CLIENT_NAME: &str = "termx-current-client";
/// 连接 / 读 / 写默认超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// `session.run` 在协议超时之外额外等待的余量。
pub const RUN_TIMEOUT_MARGIN: Duration = Duration::from_secs(5);

/// 当前契约客户端配置。
///
/// `Debug` 手写实现：token 只显示是否已设置，绝不写入日志。
#[derive(Clone, PartialEq, Eq)]
pub struct CurrentClientConfig {
    /// 本机 manager TCP 端口（只连 `127.0.0.1`）。
    pub port: u16,
    /// `hello.token` 使用的 manager token。
    pub token: String,
    /// `hello.client` 标签。
    pub client: String,
    /// 建立 TCP 连接的超时。
    pub connect_timeout: Duration,
    /// 单次读 / 写与等待响应的超时。
    pub request_timeout: Duration,
}

impl fmt::Debug for CurrentClientConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token = if self.token.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        formatter
            .debug_struct("CurrentClientConfig")
            .field("port", &self.port)
            .field("token", &token)
            .field("client", &self.client)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl CurrentClientConfig {
    /// 用显式端口与 token 构造配置。
    pub fn new(port: u16, token: impl Into<String>) -> Self {
        Self {
            port,
            token: token.into(),
            client: DEFAULT_CLIENT_NAME.to_string(),
            connect_timeout: DEFAULT_TIMEOUT,
            request_timeout: DEFAULT_TIMEOUT,
        }
    }

    /// 覆盖 `hello.client` 标签。
    pub fn with_client(mut self, client: impl Into<String>) -> Self {
        self.client = client.into();
        self
    }

    /// 覆盖连接超时。
    pub fn with_connect_timeout(mut self, connect_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self
    }

    /// 覆盖读 / 写与等待响应的超时。
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// 按当前进程环境发现配置（非空 `TERMX_CONFIG_DIR`）。
    pub fn discover() -> Result<Self, CurrentClientError> {
        Self::discover_with(|key| std::env::var_os(key))
    }

    /// 使用可注入环境源发现配置；配置目录只来自非空
    /// `TERMX_CONFIG_DIR`，token 允许被非空 `TERMX_TOKEN` 覆盖。
    pub fn discover_with<F>(env: F) -> Result<Self, CurrentClientError>
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let config_dir = env(crate::config::TERMX_CONFIG_DIR_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                CurrentClientError::Connect(format!(
                    "未提供配置目录：请显式设置非空 {}，或直接传入配置目录",
                    crate::config::TERMX_CONFIG_DIR_ENV
                ))
            })?;
        Self::discover_from_dir(config_dir, env)
    }

    /// 从调用方显式给出的配置目录读取 `port` 与 `token`。
    pub fn discover_from_dir<D, F>(config_dir: D, env: F) -> Result<Self, CurrentClientError>
    where
        D: AsRef<Path>,
        F: Fn(&str) -> Option<OsString>,
    {
        let dir = config_dir.as_ref();
        let port = crate::config::read_port(dir).map_err(client_error_to_current)?;
        let token = crate::config::read_token(dir, &env).map_err(client_error_to_current)?;
        Ok(Self::new(port, token))
    }
}

/// 复用旧配置读取错误，只保留可读信息。
fn client_error_to_current(error: ClientError) -> CurrentClientError {
    CurrentClientError::Connect(error.to_string())
}

/// 当前契约客户端错误。
#[derive(Debug, thiserror::Error)]
pub enum CurrentClientError {
    /// 建立 TCP 连接或配置发现失败。
    #[error("连接失败: {0}")]
    Connect(String),
    /// 握手被拒（`auth_failed` / `version_mismatch` / `bad_request` 等）。
    #[error("握手失败 [{code:?}]: {message}")]
    Handshake {
        /// 服务端错误码。
        code: ErrorCode,
        /// 可读说明。
        message: String,
    },
    /// RPC 返回失败。
    #[error("RPC 失败 [{code:?}]: {message}")]
    Rpc {
        /// 服务端错误码。
        code: ErrorCode,
        /// 可读说明。
        message: String,
        /// 是否可重试。
        retryable: bool,
    },
    /// 传输读写失败。
    #[error("传输失败: {0}")]
    Transport(String),
    /// 帧解码 / 结果反序列化失败。
    #[error("解码失败: {0}")]
    Decode(String),
    /// 连接已关闭。
    #[error("连接已关闭")]
    Closed,
    /// 等待超时。
    #[error("操作超时")]
    Timeout,
    /// 当前 service 未提供该能力（如 injected 专属的 exec/transcript）。
    #[error("不支持: {0}")]
    Unsupported(String),
}

impl CurrentClientError {
    /// 返回协议错误码（仅握手 / RPC 错误有）。
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Handshake { code, .. } | Self::Rpc { code, .. } => Some(*code),
            _ => None,
        }
    }
}

/// 一帧已解码的入站消息。
enum Frame {
    /// RPC 响应。
    Response(Response),
    /// 服务端事件。
    Event(Event),
}

impl Frame {
    /// 按是否存在 `id` 字段区分响应与事件。
    fn decode(value: serde_json::Value) -> Result<Self, CurrentClientError> {
        if value.get("id").is_some() {
            serde_json::from_value(value)
                .map(Self::Response)
                .map_err(|error| CurrentClientError::Decode(error.to_string()))
        } else {
            serde_json::from_value(value)
                .map(Self::Event)
                .map_err(|error| CurrentClientError::Decode(error.to_string()))
        }
    }
}

/// 当前契约客户端。
pub struct CurrentClient {
    /// 行读取半。
    reader: BufReader<OwnedReadHalf>,
    /// 行写入半。
    writer: OwnedWriteHalf,
    /// 下一个请求 id 序号。
    next_id: u64,
    /// 握手结果。
    hello: HelloResult,
    /// 已读入但尚未取走的事件。
    events: VecDeque<Event>,
    /// 读 / 写与等待响应超时。
    request_timeout: Duration,
}

impl CurrentClient {
    /// 连接 `127.0.0.1:<port>` 并完成首帧 `hello` 握手。
    ///
    /// # 错误
    /// 连接失败 / 超时映射为 [`CurrentClientError::Connect`] /
    /// [`CurrentClientError::Timeout`]；握手被拒映射为
    /// [`CurrentClientError::Handshake`]（含 `code` / `message`）。
    pub async fn connect(config: CurrentClientConfig) -> Result<Self, CurrentClientError> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
        let stream = timeout(config.connect_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| CurrentClientError::Timeout)?
            .map_err(|error| CurrentClientError::Connect(format!("{addr}: {error}")))?;
        let _ = stream.set_nodelay(true);
        let (read_half, write_half) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            next_id: 0,
            hello: HelloResult::default(),
            events: VecDeque::new(),
            request_timeout: config.request_timeout,
        };

        let params = HelloParams {
            proto: PROTOCOL_VERSION.to_string(),
            token: config.token,
            client: config.client,
        };
        let hello = match client
            .call_with_timeout("hello", params, client.request_timeout)
            .await
        {
            Ok(hello) => hello,
            Err(CurrentClientError::Rpc {
                code, message, ..
            }) => return Err(CurrentClientError::Handshake { code, message }),
            Err(other) => return Err(other),
        };
        client.hello = hello;
        Ok(client)
    }

    /// 连接时获得的 `hello` 结果。
    pub fn hello(&self) -> &HelloResult {
        &self.hello
    }

    /// 发送请求并等待同一 `id` 的响应。
    ///
    /// 期间到达的事件会先入队，供 [`CurrentClient::next_event`] 取走。
    pub async fn call<P, R>(
        &mut self,
        method: &str,
        params: P,
    ) -> Result<R, CurrentClientError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let wait = self.request_timeout;
        self.call_with_timeout(method, params, wait).await
    }

    /// 取一个事件；队列为空时最多等待 `wait`。
    ///
    /// 返回 `None` 表示超时或连接已关闭。
    pub async fn next_event(&mut self, wait: Duration) -> Option<Event> {
        if let Some(event) = self.events.pop_front() {
            return Some(event);
        }
        let deadline = Instant::now() + wait;
        loop {
            let value = self.read_value_until(deadline).await.ok()?;
            match Frame::decode(value) {
                Ok(Frame::Event(event)) => return Some(event),
                // 无在途请求时收到响应：忽略并继续等待事件。
                Ok(Frame::Response(_)) => continue,
                Err(_) => return None,
            }
        }
    }

    /// 取一个事件，区分「等待超时」与真实错误。
    ///
    /// `Ok(None)` = 在 `wait` 内没有新事件；连接关闭 / 传输错误 / 解码失败
    /// 返回 `Err`。`next_event` 保留原「统一返回 `None`」语义，本方法供需要
    /// 在空闲期识别断线的调用方使用。
    pub async fn next_event_checked(
        &mut self,
        wait: Duration,
    ) -> Result<Option<Event>, CurrentClientError> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        let deadline = Instant::now() + wait;
        loop {
            let value = match self.read_value_until(deadline).await {
                Ok(value) => value,
                Err(CurrentClientError::Timeout) => return Ok(None),
                Err(error) => return Err(error),
            };
            match Frame::decode(value)? {
                Frame::Event(event) => return Ok(Some(event)),
                // 无在途请求时收到响应：忽略并继续等待事件。
                Frame::Response(_) => continue,
            }
        }
    }

    /// `session.create`。
    pub async fn create(
        &mut self,
        params: CreateParams,
    ) -> Result<CreateResult, CurrentClientError> {
        self.call("session.create", params).await
    }

    /// `session.tree`。
    pub async fn tree(&mut self, params: TreeParams) -> Result<TreeResult, CurrentClientError> {
        self.call("session.tree", params).await
    }

    /// `session.status`。
    pub async fn status(&mut self, params: StatusParams) -> Result<Session, CurrentClientError> {
        self.call("session.status", params).await
    }

    /// `session.resources`。
    pub async fn resources(
        &mut self,
        params: ResourcesParams,
    ) -> Result<ResourcesResult, CurrentClientError> {
        self.call("session.resources", params).await
    }

    /// `session.attach`。
    pub async fn attach(
        &mut self,
        params: AttachParams,
    ) -> Result<AttachResult, CurrentClientError> {
        self.call("session.attach", params).await
    }

    /// `session.detach`。
    pub async fn detach(
        &mut self,
        params: DetachParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.detach", params).await
    }

    /// `session.claim`。
    pub async fn claim(
        &mut self,
        params: ClaimParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.claim", params).await
    }

    /// `session.release`。
    pub async fn release(
        &mut self,
        params: ReleaseParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.release", params).await
    }

    /// `session.send`。
    pub async fn send(
        &mut self,
        params: SendParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.send", params).await
    }

    /// `session.read`。
    pub async fn read(&mut self, params: ReadParams) -> Result<ReadResult, CurrentClientError> {
        self.call("session.read", params).await
    }

    /// `session.resize`。
    pub async fn resize(
        &mut self,
        params: ResizeParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.resize", params).await
    }

    /// `session.signal`。
    pub async fn signal(
        &mut self,
        params: SignalParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.signal", params).await
    }

    /// `session.terminate`。
    pub async fn terminate(
        &mut self,
        params: TerminateParams,
    ) -> Result<SimpleResult, CurrentClientError> {
        self.call("session.terminate", params).await
    }

    /// `session.prune`。
    pub async fn prune(&mut self, params: PruneParams) -> Result<PruneResult, CurrentClientError> {
        self.call("session.prune", params).await
    }

    /// `session.run`；等待上限按参数 `timeout` + [`RUN_TIMEOUT_MARGIN`]。
    pub async fn run(&mut self, params: RunParams) -> Result<RunResult, CurrentClientError> {
        let wait = Duration::from_millis(params.effective_timeout()) + RUN_TIMEOUT_MARGIN;
        self.call_with_timeout("session.run", params, wait).await
    }

    /// `runtime.list`。
    pub async fn runtime_list(&mut self) -> Result<RuntimeListResult, CurrentClientError> {
        self.call("runtime.list", serde_json::json!({})).await
    }

    /// `session.exec`：仅 injected；native 由 service 返回
    /// `unsupported_in_native`，客户端原样透传为 RPC 错误。
    pub async fn exec(&mut self, params: ExecParams) -> Result<ExecResult, CurrentClientError> {
        let wait = Duration::from_millis(params.timeout.unwrap_or(5_000)) + RUN_TIMEOUT_MARGIN;
        self.call_with_timeout("session.exec", params, wait).await
    }

    /// `session.transcript`：仅 injected；native 由 service 返回
    /// `unsupported_in_native`。
    pub async fn transcript(
        &mut self,
        params: TranscriptParams,
    ) -> Result<TranscriptResult, CurrentClientError> {
        let wait = self.request_timeout;
        self.call_with_timeout("session.transcript", params, wait).await
    }

    /// 带显式等待上限的请求实现。
    async fn call_with_timeout<P, R>(
        &mut self,
        method: &str,
        params: P,
        wait: Duration,
    ) -> Result<R, CurrentClientError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let id = self.next_request_id();
        let params = serde_json::to_value(params)
            .map_err(|error| CurrentClientError::Decode(error.to_string()))?;
        let request = Request {
            id: id.clone(),
            method: method.to_string(),
            params,
        };
        self.write_request(&request).await?;

        let deadline = Instant::now() + wait;
        loop {
            let value = self.read_value_until(deadline).await?;
            match Frame::decode(value)? {
                Frame::Event(event) => self.events.push_back(event),
                Frame::Response(response) if response.id == id => {
                    return response_into_result(response);
                }
                Frame::Response(response) if response.id.is_empty() => {
                    // 连接级错误（`id == ""`）：按失败响应处理。
                    return Err(response_error(response));
                }
                Frame::Response(response) => {
                    return Err(CurrentClientError::Transport(format!(
                        "收到非预期响应 id={}",
                        response.id
                    )));
                }
            }
        }
    }

    /// 生成连接内唯一请求 id。
    fn next_request_id(&mut self) -> String {
        self.next_id += 1;
        format!("c-{}", self.next_id)
    }

    /// 写一行请求并 flush。
    async fn write_request(&mut self, request: &Request) -> Result<(), CurrentClientError> {
        let mut line = serde_json::to_string(request)
            .map_err(|error| CurrentClientError::Decode(error.to_string()))?;
        line.push('\n');
        let wait = self.request_timeout;
        let write = async {
            self.writer.write_all(line.as_bytes()).await?;
            self.writer.flush().await
        };
        timeout(wait, write)
            .await
            .map_err(|_| CurrentClientError::Timeout)?
            .map_err(|error| CurrentClientError::Transport(error.to_string()))
    }

    /// 在截止时间前读取一行 JSON。
    async fn read_value_until(
        &mut self,
        deadline: Instant,
    ) -> Result<serde_json::Value, CurrentClientError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CurrentClientError::Timeout);
        }
        let mut line = String::new();
        let read = timeout(remaining, self.reader.read_line(&mut line))
            .await
            .map_err(|_| CurrentClientError::Timeout)?
            .map_err(|error| CurrentClientError::Transport(error.to_string()))?;
        if read == 0 {
            return Err(CurrentClientError::Closed);
        }
        let text = line.trim_end_matches(['\r', '\n']);
        serde_json::from_str(text).map_err(|error| CurrentClientError::Decode(error.to_string()))
    }
}

/// 成功响应转目标类型；失败响应转 [`CurrentClientError::Rpc`]。
fn response_into_result<R: DeserializeOwned>(
    response: Response,
) -> Result<R, CurrentClientError> {
    if !response.ok {
        return Err(response_error(response));
    }
    let value = response.result.unwrap_or(serde_json::Value::Null);
    serde_json::from_value(value).map_err(|error| CurrentClientError::Decode(error.to_string()))
}

/// 失败响应转 [`CurrentClientError::Rpc`]。
fn response_error(response: Response) -> CurrentClientError {
    match response.error {
        Some(error) => CurrentClientError::Rpc {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
        },
        None => CurrentClientError::Transport("响应失败但缺少 error 字段".to_string()),
    }
}
