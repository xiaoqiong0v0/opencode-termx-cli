//! 共享事件通道的传输边界：只 accept 一次、单帧上限、双向 sync ack。

#![cfg(any(windows, unix))]

use std::time::Duration;

use termx_shell_events::{MAX_FRAME_BYTES, PtyWriters, ShellEventChannel, ShellEventKind};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

/// 连接 `channel` 暴露的端点；双向通道可读 `K`。
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;

/// 连接 `channel` 暴露的端点；双向通道可读 `K`。
#[cfg(unix)]
type Client = tokio::net::UnixStream;

/// 连接 channel 暴露的端点。
#[cfg(windows)]
async fn connect(endpoint: &str) -> Client {
    use tokio::net::windows::named_pipe::ClientOptions;

    let name = endpoint.strip_prefix("pipe:").expect("pipe 端点");
    ClientOptions::new()
        .open(format!(r"\\.\pipe\{name}"))
        .expect("连接 named pipe")
}

/// 连接 channel 暴露的端点。
#[cfg(unix)]
async fn connect(endpoint: &str) -> Client {
    let path = endpoint.strip_prefix("unix:").expect("unix 端点");
    tokio::net::UnixStream::connect(path)
        .await
        .expect("连接 Unix socket")
}

/// 写一行原始文本。
async fn send_line(stream: &mut (impl AsyncWrite + Unpin), line: &str) {
    stream.write_all(line.as_bytes()).await.expect("写帧");
    stream.write_all(b"\n").await.expect("写换行");
    stream.flush().await.expect("flush");
}

/// 逐字节读取一行（最多 2s），返回去掉 CR/LF 的文本。
async fn read_line(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = timeout(Duration::from_secs(2), stream.read(&mut byte))
            .await
            .expect("读取 ack 超时")
            .expect("读取 ack");
        if read == 0 || byte[0] == b'\n' {
            break;
        }
        if byte[0] != b'\r' {
            line.push(byte[0]);
        }
    }
    String::from_utf8_lossy(&line).into_owned()
}

/// 握手并返回已连接的客户端。
async fn handshake(endpoint: &str, token: &str) -> Client {
    let mut client = connect(endpoint).await;
    send_line(&mut client, &format!(r#"{{"v":1,"token":"{token}"}}"#)).await;
    client
}

/// 只服务第一条连接；第二条连接不会产生任何事件。
///
/// Windows named pipe 只注册单实例，第二条连接会直接被系统拒绝；因此该
/// 语义只在 Unix UDS 上验证。
#[cfg(unix)]
#[tokio::test]
async fn only_first_connection_is_served() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, _ack) = channel.split();

    let mut first = connect(&endpoint).await;
    send_line(&mut first, &format!(r#"{{"v":1,"token":"{token}"}}"#)).await;
    send_line(&mut first, r#"{"v":1,"event":"C","id":"cmd-1"}"#).await;
    let event = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待 C 超时")
        .expect("应收到 C");
    assert_eq!(event.kind, ShellEventKind::CommandStart);

    let mut second = connect(&endpoint).await;
    send_line(&mut second, &format!(r#"{{"v":1,"token":"{token}"}}"#)).await;
    send_line(&mut second, r#"{"v":1,"event":"A"}"#).await;

    drop(first);
    let result = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待通道结束超时");
    assert!(result.is_none(), "第二条连接不应投递事件");
}

/// 超过 [`MAX_FRAME_BYTES`] 的帧直接断开，不产生事件。
#[tokio::test]
async fn oversized_frame_is_rejected() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, _ack) = channel.split();

    let mut stream = connect(&endpoint).await;
    send_line(&mut stream, &format!(r#"{{"v":1,"token":"{token}"}}"#)).await;

    let padding = "x".repeat(MAX_FRAME_BYTES);
    let oversized = format!(r#"{{"v":1,"event":"A","padding":"{padding}"}}"#);
    assert!(oversized.len() > MAX_FRAME_BYTES);
    send_line(&mut stream, &oversized).await;

    let result = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待断开超时");
    assert!(result.is_none(), "超限帧不应投递事件");
}

/// 恰好 [`MAX_FRAME_BYTES`] 的 A 帧（含转义控制字符）仍被接受并保留 prompt 文本。
#[tokio::test]
async fn max_size_prompt_frame_with_escaped_controls_is_accepted() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, _ack) = channel.split();

    let mut stream = connect(&endpoint).await;
    send_line(&mut stream, &format!(r#"{{"v":1,"token":"{token}"}}"#)).await;

    let escaped = r"\u001b[31m".repeat(50);
    let base = format!(r#"{{"v":1,"event":"A","command":"{escaped}"}}"#);
    let padding_len = MAX_FRAME_BYTES - base.len();
    let frame = format!(
        r#"{{"v":1,"event":"A","command":"{escaped}{}"}}"#,
        "x".repeat(padding_len)
    );
    assert_eq!(frame.len(), MAX_FRAME_BYTES);
    send_line(&mut stream, &frame).await;

    let event = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待 A 超时")
        .expect("应收到 A");
    assert_eq!(event.kind, ShellEventKind::PromptStart);
    let command = event.command.expect("A 应保留 prompt 文本");
    assert!(command.starts_with("\u{1b}[31m"));
    assert_eq!(command.chars().count(), 50 * 5 + padding_len);
}

/// `pty_writers` 合法值投递，非法值降级为 `unknown` 并继续投递（不能丢帧）。
#[tokio::test]
async fn invalid_pty_writers_value_is_forwarded_as_unknown() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, _ack) = channel.split();

    let mut client = handshake(&endpoint, &token).await;
    send_line(
        &mut client,
        r#"{"v":1,"event":"D","id":"bad","pty_writers":"dirty"}"#,
    )
    .await;
    send_line(
        &mut client,
        r#"{"v":1,"event":"D","id":"ok","pty_writers":"residual"}"#,
    )
    .await;

    let bad = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待事件超时")
        .expect("应收到非法值降级事件");
    assert_eq!(bad.kind, ShellEventKind::CommandEnd);
    assert_eq!(bad.id.as_deref(), Some("bad"));
    assert_eq!(bad.pty_writers, Some(PtyWriters::Unknown));

    let ok = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待事件超时")
        .expect("应收到合法事件");
    assert_eq!(ok.kind, ShellEventKind::CommandEnd);
    assert_eq!(ok.id.as_deref(), Some("ok"));
    assert_eq!(ok.pty_writers, Some(PtyWriters::Residual));
}

/// `A` 帧携带非法 `pty_writers` 时同样降级为 `unknown` 并投递（端到端）。
#[tokio::test]
async fn prompt_start_invalid_pty_writers_is_forwarded_as_unknown() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, _ack) = channel.split();

    let mut client = handshake(&endpoint, &token).await;
    send_line(
        &mut client,
        r#"{"v":1,"event":"A","command":"PS> ","pty_writers":"dirty"}"#,
    )
    .await;

    let event = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待 A 超时")
        .expect("应收到 A");
    assert_eq!(event.kind, ShellEventKind::PromptStart);
    assert_eq!(event.command.as_deref(), Some("PS> "));
    assert_eq!(event.pty_writers, Some(PtyWriters::Unknown));
}

/// 握手 → `S` → service 回 ack → client 收到 `K` code=0。
#[tokio::test]
async fn sync_request_is_acknowledged() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, ack) = channel.split();

    let mut client = handshake(&endpoint, &token).await;
    send_line(&mut client, r#"{"v":1,"event":"S","id":"sync-1"}"#).await;

    let event = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待 S 超时")
        .expect("应收到 S");
    assert_eq!(event.kind, ShellEventKind::Sync);
    assert_eq!(event.id.as_deref(), Some("sync-1"));

    assert!(ack.ack("sync-1", true), "ack 应入队");
    let line = read_line(&mut client).await;
    let value: serde_json::Value = serde_json::from_str(&line).expect("K 应是合法 JSON");
    assert_eq!(value["event"], "K");
    assert_eq!(value["id"], "sync-1");
    assert_eq!(value["code"], 0);
}

/// ack 句柄断开（通道关闭/会话释放）后必须回 `K` code=1，绝不伪造成功。
#[tokio::test]
async fn sync_ack_disconnect_reports_failure() {
    let channel = ShellEventChannel::open().expect("打开通道");
    let endpoint = channel.endpoint().to_string();
    let token = channel.token().to_string();
    let (mut receiver, _cancel, ack) = channel.split();

    let mut client = handshake(&endpoint, &token).await;
    send_line(&mut client, r#"{"v":1,"event":"S","id":"sync-drop"}"#).await;

    let event = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("等待 S 超时")
        .expect("应收到 S");
    assert_eq!(event.kind, ShellEventKind::Sync);

    // 丢弃 ack 句柄，模拟 service 侧资源释放：等待 ack 失败并立即回 K。
    drop(ack);
    let line = read_line(&mut client).await;
    let value: serde_json::Value = serde_json::from_str(&line).expect("K 应是合法 JSON");
    assert_eq!(value["event"], "K");
    assert_eq!(value["id"], "sync-drop");
    assert_eq!(value["code"], 1);
}
