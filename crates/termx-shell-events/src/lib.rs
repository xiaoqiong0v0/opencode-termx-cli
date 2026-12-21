//! shell 带外事件通道（Windows named pipe / Unix domain socket）。
//!
//! `termx-pwsh` 在启动时读取宿主注入的 `TERMX_EVENT_ENDPOINT` 与
//! `TERMX_EVENT_TOKEN`，连接后先发一行 token 握手，再按 JSON Lines 发送
//! `A/B/C/D/O/X` 事件与 `I` 输入窗口，以及 `S`/`K` 同步帧（`A` 后可先
//! `S`/`K` 确认 `A` 已应用再写 prompt；`C`/`D` 前同样屏障）。通道不占用 TCP 端口。
//!
//! 通道是双向的：host 在 `A` 后与 `C`/`D` 前发 `S`（`sync`），service 屏障并应用完
//! 对应 `Output` 后通过 [`ShellEventAck`] 回写 `K`（`sync_ack`，code 0 成功、
//! 1 失败）。`sync` 只走带外通道，绝不写 stdin/history。`command` 字段按事件
//! 类型解释：`A` 可选 prompt 文本、`B` 可选 `A..B` host-owned 写入文本、`C`
//! 为实际执行命令文本；`A`/`B`/`C`/`D` 可携带 `pty_writers` OS 探测结果。
//!
//! `O` 携带命令输出（`id` + base64 `data`），与 `C`/`D` 走同一条 FIFO 队列，
//! 因此输出先于命令结束事件到达；prompt 与命令行回显不属于命令输出。
//!
//! 安全与健壮性：
//! - token 使用常量时间比较，日志不输出 token 或 endpoint 中的随机名；
//! - 只 accept 一次，握手/连接有短超时；
//! - 单帧上限 [`MAX_FRAME_BYTES`]，超限即断开；
//! - 通道失败/断开时调用方显式降级（不静默结算、不伪造退出码）；
//! - Unix socket 位于 0700 私有目录内（socket 0600），任务结束或取消时清理。

use std::{fmt::Write as _, io, sync::Arc, time::Duration};

use serde::Deserialize;
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::mpsc,
    task::AbortHandle,
    time::timeout,
};

pub use termx_protocol::shell_events::{PtyWriters, ShellEvent, ShellEventKind};

/// 注入终端的 endpoint 环境变量名。
pub const EVENT_ENDPOINT_ENV: &str = "TERMX_EVENT_ENDPOINT";
/// 注入终端的 token 环境变量名。
pub const EVENT_TOKEN_ENV: &str = "TERMX_EVENT_TOKEN";
/// 单帧最大字节数（JSON Lines 的一行）。
pub const MAX_FRAME_BYTES: usize = 4096;
/// 等待宿主连接的超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 等待 token 握手行的超时。
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// 事件接收队列容量；满时丢弃新事件，绝不阻塞 prompt。
pub const EVENT_QUEUE_CAPACITY: usize = 256;
/// 等待 service 回写 sync ack 的上限；超时写 `K` code=1，绝不伪造成功。
pub const SYNC_ACK_TIMEOUT: Duration = Duration::from_millis(2000);
/// sync ack 队列容量；正常情况下 host 一次只有一个未完成同步。
pub const SYNC_ACK_QUEUE_CAPACITY: usize = 16;
/// sync ack 成功码（与线上 `K.code` 一致）。
pub const SYNC_ACK_OK: i32 = 0;
/// sync ack 失败码（屏障超时、通道断开、未知 id）。
pub const SYNC_ACK_FAILED: i32 = 1;

/// 打开的事件通道；`endpoint`/`token` 在 spawn 前注入终端环境。
pub struct ShellEventChannel {
    endpoint: String,
    token: String,
    receiver: mpsc::Receiver<ShellEvent>,
    cancel: ShellEventCancel,
    ack: ShellEventAck,
}

impl ShellEventChannel {
    /// 绑定随机 named pipe / Unix socket 并启动一次性监听任务。
    ///
    /// 返回时监听端点已存在，可在随后 spawn 的终端中连接。
    pub fn open() -> io::Result<Self> {
        let token = random_hex(32);
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (ack_sender, ack_receiver) = mpsc::channel(SYNC_ACK_QUEUE_CAPACITY);
        let (endpoint, handle) = spawn_listener(Arc::new(token.clone()), sender, ack_receiver)?;
        Ok(Self {
            endpoint,
            token,
            receiver,
            cancel: ShellEventCancel {
                abort: handle.abort_handle(),
            },
            ack: ShellEventAck { sender: ack_sender },
        })
    }

    /// 注入终端环境的 endpoint（`pipe:<name>` 或 `unix:<path>`）。
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// 注入终端环境的 token；调用方不得写入日志。
    pub fn token(&self) -> &str {
        &self.token
    }

    /// 拆出事件接收端、取消句柄与 sync ack 句柄。
    ///
    /// 取消句柄 drop 时关闭通道并清理 socket；ack 句柄用于在收到 `S` 后
    /// 把 `K` 写回 host，通道关闭后 `ack` 只返回 `false`，不伪造成功。
    pub fn split(self) -> (mpsc::Receiver<ShellEvent>, ShellEventCancel, ShellEventAck) {
        (self.receiver, self.cancel, self.ack)
    }
}

/// 服务端回写 sync ack 的句柄；可克隆，跨线程安全。
#[derive(Clone)]
pub struct ShellEventAck {
    sender: mpsc::Sender<SyncAck>,
}

impl ShellEventAck {
    /// 回写一条 `K`（`ok` 为 true 时 code=0，否则 code=1）。
    ///
    /// 同步 API：调用方（service 的阻塞泵线程或 helper 的异步任务）无需
    /// `await`。返回 `false` 表示 ack 队列已满/通道已关闭；此时 host 会按
    /// 超时处理为失败，绝不静默当成成功。
    pub fn ack(&self, id: &str, ok: bool) -> bool {
        let code = if ok { SYNC_ACK_OK } else { SYNC_ACK_FAILED };
        self.sender
            .try_send(SyncAck {
                id: id.to_string(),
                code,
            })
            .is_ok()
    }
}

/// 一条内部 sync ack 消息；由监听任务转成线上 `K`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncAck {
    /// 对应 `S` 的 id。
    pub id: String,
    /// `0` 成功，`1` 失败。
    pub code: i32,
}

/// 通道取消/清理句柄。
///
/// 由持有者长期保存：drop 时 abort 监听任务；Unix socket 与私有目录随
/// 监听任务中的清理守卫一并删除，Windows named pipe 随句柄关闭自动消失。
pub struct ShellEventCancel {
    abort: AbortHandle,
}

impl Drop for ShellEventCancel {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// 与 `termx-pwsh` 握手帧对应。
#[derive(Debug, Deserialize)]
struct WireHello {
    #[serde(default)]
    v: u8,
    token: String,
}

/// JSON Lines 事件帧。
#[derive(Debug, Deserialize)]
struct WireEvent {
    #[serde(default)]
    v: u8,
    event: String,
    #[serde(default)]
    code: Option<i32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    started_at_ms: Option<i64>,
    #[serde(default)]
    ended_at_ms: Option<i64>,
    #[serde(default)]
    data: Option<String>,
    /// `D` 表示命令有 `O` 帧因队列满/关闭被丢弃。
    #[serde(default)]
    dropped: bool,
    /// `A`/`B`/`C`/`D` 的 console 写者探测结果（`clean`/`residual`/`unknown`）。
    #[serde(default)]
    pty_writers: Option<String>,
    /// `O` 表示该帧是 host 交互 Prompt 写入；缺省为 `false`。
    #[serde(default)]
    interactive: bool,
}

/// 监听端：读 host 事件、写回 `sync_ack`。
///
/// 通道双向：host 在 `C`/`D` 前发 `S`，service 完成屏障后通过 [`ShellEventAck`]
/// 回写 `K`。`S` 仍作为普通事件投递给 service，`K` 只由本函数写回 host，
/// 不进入事件队列。
async fn serve_stream<S>(
    stream: S,
    token: Arc<String>,
    sender: mpsc::Sender<ShellEvent>,
    mut ack_receiver: mpsc::Receiver<SyncAck>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let handshake = match timeout(HANDSHAKE_TIMEOUT, read_frame(&mut reader)).await {
        Ok(Ok(Some(line))) => line,
        _ => return Ok(()),
    };
    let hello: WireHello = serde_json::from_slice(&handshake).map_err(invalid_data)?;
    if hello.v != 1 || !token_matches(&token, &hello.token) {
        return Ok(());
    }
    while let Some(line) = read_frame(&mut reader).await? {
        if line.is_empty() {
            continue;
        }
        let Ok(wire) = serde_json::from_slice::<WireEvent>(&line) else {
            continue;
        };
        if wire.v != 1 {
            continue;
        }
        let Some(kind) = ShellEventKind::parse(&wire.event) else {
            continue;
        };
        // 非法 `pty_writers` 显式降级为 `unknown` 并继续投递，绝不丢帧或当成 clean。
        let pty_writers = parse_pty_writers(wire.pty_writers.as_deref());
        let event = ShellEvent {
            kind,
            pty_writers,
            code: wire.code,
            id: wire.id,
            command: wire.command,
            started_at_ms: wire.started_at_ms,
            ended_at_ms: wire.ended_at_ms,
            data: wire.data,
            dropped: wire.dropped,
            interactive: wire.interactive,
        };
        if kind == ShellEventKind::Sync {
            // 先让 service 看到 S（它据此做 barrier），再等它回 ack；
            // 无论成功/超时都必须写回 K，host 才能决定是否标 incomplete。
            let id = event.id.clone().unwrap_or_default();
            if sender.send(event).await.is_err() {
                break;
            }
            let ok = wait_sync_ack(&mut ack_receiver, &id).await;
            write_sync_ack(&mut write_half, &id, ok).await?;
            continue;
        }
        if sender.send(event).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// 解析可选 `pty_writers` 字段；字段缺失为 `None`，非法取值显式降级为
/// `Some(PtyWriters::Unknown)`（不能丢帧，也不能默认成 clean）。
fn parse_pty_writers(raw: Option<&str>) -> Option<PtyWriters> {
    raw.map(|value| PtyWriters::parse(value).unwrap_or(PtyWriters::Unknown))
}

/// 等待同 id 的 ack；过期/未知 id 的 ack 不伪造成功，继续等待本 id。
async fn wait_sync_ack(receiver: &mut mpsc::Receiver<SyncAck>, id: &str) -> bool {
    let deadline = tokio::time::Instant::now() + SYNC_ACK_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match timeout(remaining, receiver.recv()).await {
            Ok(Some(ack)) if ack.id == id => return ack.code == SYNC_ACK_OK,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return false,
        }
    }
}

/// 把 `K` 帧写回 host；写失败由调用方断开通道。
async fn write_sync_ack<W>(writer: &mut W, id: &str, ok: bool) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let code = if ok { SYNC_ACK_OK } else { SYNC_ACK_FAILED };
    let frame = serde_json::json!({
        "v": 1,
        "event": ShellEventKind::SyncAck.as_str(),
        "id": id,
        "code": code,
    });
    let mut bytes = serde_json::to_vec(&frame).map_err(invalid_data)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// 读取一行，最多 [`MAX_FRAME_BYTES`]；超限返回 `InvalidData`。
async fn read_frame<R>(reader: &mut R) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut frame = Vec::new();
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Ok(Some(frame))
            };
        }
        if let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            if frame.len() + position > MAX_FRAME_BYTES {
                return Err(frame_too_large());
            }
            frame.extend_from_slice(&buffer[..position]);
            reader.consume(position + 1);
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
        if frame.len() + buffer.len() > MAX_FRAME_BYTES {
            return Err(frame_too_large());
        }
        let consumed = buffer.len();
        frame.extend_from_slice(buffer);
        reader.consume(consumed);
    }
}

/// 常量时间比较 token；长度不同直接拒绝。
fn token_matches(expected: &str, actual: &str) -> bool {
    let expected = expected.as_bytes();
    let actual = actual.as_bytes();
    expected.len() == actual.len() && bool::from(expected.ct_eq(actual))
}

/// JSON 解析失败映射为 `InvalidData`。
fn invalid_data(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// 帧超限错误。
fn frame_too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "shell event frame too large")
}

/// 生成 `2 * bytes` 个十六进制字符的随机串。
fn random_hex(bytes: usize) -> String {
    use rand::Rng as _;

    let mut raw = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut raw);
    let mut out = String::with_capacity(bytes * 2);
    for byte in raw {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(windows)]
fn spawn_listener(
    token: Arc<String>,
    sender: mpsc::Sender<ShellEvent>,
    ack_receiver: mpsc::Receiver<SyncAck>,
) -> io::Result<(String, tokio::task::JoinHandle<()>)> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let name = format!("termx-events-{}-{}", std::process::id(), random_hex(8));
    let path = format!(r"\\.\pipe\{name}");
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(true)
        .reject_remote_clients(true);
    // 双向通道：读 host 事件，同时写回 `sync_ack`。tokio 的 ServerOptions
    // 默认不保证 outbound，必须显式打开，否则客户端读半边立刻 EOF。
    options.access_inbound(true).access_outbound(true);
    let server = options.create(&path)?;

    let handle = tokio::spawn(async move {
        if let Ok(Ok(())) = timeout(CONNECT_TIMEOUT, server.connect()).await {
            let _ = serve_stream(server, token, sender, ack_receiver).await;
        }
    });
    Ok((format!("pipe:{name}"), handle))
}

#[cfg(unix)]
fn spawn_listener(
    token: Arc<String>,
    sender: mpsc::Sender<ShellEvent>,
    ack_receiver: mpsc::Receiver<SyncAck>,
) -> io::Result<(String, tokio::task::JoinHandle<()>)> {
    use std::os::unix::fs::PermissionsExt;

    let directory = std::env::temp_dir().join(format!(
        "termx-events-{}-{}",
        std::process::id(),
        random_hex(8)
    ));
    std::fs::create_dir(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    let socket_path = directory.join("events.sock");
    let listener = match tokio::net::UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&directory);
            return Err(error);
        }
    };
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    let cleanup = UnixSocketCleanup {
        directory: directory.clone(),
        socket_path: socket_path.clone(),
    };
    let endpoint = format!("unix:{}", socket_path.display());

    let handle = tokio::spawn(async move {
        let _cleanup = cleanup;
        if let Ok(Ok((stream, _))) = timeout(CONNECT_TIMEOUT, listener.accept()).await {
            let _ = serve_stream(stream, token, sender, ack_receiver).await;
        }
    });
    Ok((endpoint, handle))
}

/// Unix socket 清理：任务结束或被 abort 时删除 socket 与私有目录。
#[cfg(unix)]
struct UnixSocketCleanup {
    directory: std::path::PathBuf,
    socket_path: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for UnixSocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `O` 的 base64 data 必须能解析；旧事件没有 data 时按 None 兼容。
    #[test]
    fn wire_event_parses_output_data_and_legacy_events() {
        let output: WireEvent =
            serde_json::from_str(r#"{"v":1,"event":"O","id":"cmd-1","data":"aGVsbG8="}"#)
                .expect("O 事件应可解析");
        assert_eq!(output.event, "O");
        assert_eq!(output.id.as_deref(), Some("cmd-1"));
        assert_eq!(output.data.as_deref(), Some("aGVsbG8="));
        assert!(!output.interactive, "缺省 interactive 应为 false");

        let interactive: WireEvent = serde_json::from_str(
            r#"{"v":1,"event":"O","id":"cmd-1","data":"aGVsbG8=","interactive":true}"#,
        )
        .expect("带 interactive 的 O 应可解析");
        assert!(interactive.interactive);

        let legacy: WireEvent =
            serde_json::from_str(r#"{"v":1,"event":"D","code":0,"id":"cmd-1"}"#)
                .expect("旧 D 事件应兼容");
        assert_eq!(legacy.event, "D");
        assert_eq!(legacy.data, None);
        assert!(!legacy.dropped);

        let dropped: WireEvent =
            serde_json::from_str(r#"{"v":1,"event":"D","code":0,"id":"cmd-1","dropped":true}"#)
                .expect("带 dropped 的 D 事件应可解析");
        assert!(dropped.dropped);
    }

    /// `pty_writers` 字段：缺省为 None，合法值可解析，非法值降级为 unknown。
    #[test]
    fn wire_event_parses_pty_writers_and_degrades_invalid_values() {
        let absent: WireEvent =
            serde_json::from_str(r#"{"v":1,"event":"B"}"#).expect("缺省事件应可解析");
        assert!(absent.pty_writers.is_none());
        assert_eq!(parse_pty_writers(absent.pty_writers.as_deref()), None);

        for (raw, expected) in [
            ("clean", PtyWriters::Clean),
            ("residual", PtyWriters::Residual),
            ("unknown", PtyWriters::Unknown),
        ] {
            let frame = format!(r#"{{"v":1,"event":"D","pty_writers":"{raw}"}}"#);
            let wire: WireEvent = serde_json::from_str(&frame).expect("合法 pty_writers 应可解析");
            assert_eq!(
                parse_pty_writers(wire.pty_writers.as_deref()),
                Some(expected)
            );
        }

        let invalid: WireEvent =
            serde_json::from_str(r#"{"v":1,"event":"D","pty_writers":"dirty"}"#)
                .expect("字符串字段可解析但值非法");
        assert_eq!(
            parse_pty_writers(invalid.pty_writers.as_deref()),
            Some(PtyWriters::Unknown)
        );

        // 非字符串值让整帧反序列化失败。
        assert!(
            serde_json::from_str::<WireEvent>(r#"{"v":1,"event":"D","pty_writers":1}"#).is_err()
        );
    }
}
