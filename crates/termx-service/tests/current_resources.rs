//! M1-S5 集成测试：`session.resources` 真实进程资源采样接线。
//!
//! 覆盖 stdio（`pty=false`）与 PTY（`pty=true`）两种切换后的采样值：
//! `processes >= 1`、`rss_bytes > 0`。所有等待都有 5s 上限，避免 CI 挂死。

use std::{fs, net::SocketAddr, time::Duration};

use serde_json::{Value, json};
use tempfile::TempDir;
use termx_protocol::{
    PROTOCOL_VERSION,
    contract::{ErrorCode, Event, EventKind, Response},
    from_json, to_json,
};
use termx_service::{CurrentService, CurrentServiceError, ServiceConfig, TOKEN_FILE_NAME};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

/// 单次等待上限。
const WAIT: Duration = Duration::from_secs(5);
/// 停机等待上限。
const STOP_WAIT: Duration = Duration::from_secs(10);

/// 测试守卫：持有临时目录、服务句柄与停机信号。
struct TestService {
    /// 配置目录；保持到服务停止。
    _dir: TempDir,
    /// 实际监听地址。
    addr: SocketAddr,
    /// token。
    token: String,
    /// 停机信号。
    shutdown: Option<oneshot::Sender<()>>,
    /// `run_until` 任务。
    handle: Option<JoinHandle<Result<(), CurrentServiceError>>>,
}

impl TestService {
    /// 用临时目录启动新 service。
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        Self::start_with_config(ServiceConfig::new(dir.path().to_path_buf())).await
    }

    /// 用自定义配置启动新 service。
    async fn start_with_config(config: ServiceConfig) -> Self {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let config = ServiceConfig {
            config_dir: dir.path().to_path_buf(),
            ..config
        };
        let service = CurrentService::bind(config).await.expect("服务绑定失败");
        let addr = service.local_addr();
        let token = fs::read_to_string(dir.path().join(TOKEN_FILE_NAME))
            .expect("token 文件缺失")
            .trim()
            .to_string();
        let (shutdown, stop) = oneshot::channel::<()>();
        let handle = tokio::spawn(service.run_until(async move {
            let _ = stop.await;
        }));
        Self {
            _dir: dir,
            addr,
            token,
            shutdown: Some(shutdown),
            handle: Some(handle),
        }
    }

    /// 优雅停机并等待管理循环退出。
    async fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = timeout(STOP_WAIT, handle).await;
        }
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// 行 JSON 测试客户端。
struct Client {
    /// 读半。
    reader: BufReader<OwnedReadHalf>,
    /// 写半。
    writer: OwnedWriteHalf,
    /// 下一个请求 id 序号。
    next_id: u64,
}

impl Client {
    /// 连接服务并完成 `hello`。
    async fn connect(addr: SocketAddr, token: &str) -> Self {
        let stream = TcpStream::connect(addr).await.expect("连接服务失败");
        let (reader, writer) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
        };
        let response = client
            .call(
                "hello",
                json!({ "proto": PROTOCOL_VERSION, "token": token, "client": "resources-test" }),
            )
            .await;
        assert!(response.ok, "hello 应成功: {response:?}");
        client
    }

    /// 发送请求并读取对应响应（忽略期间到达的事件）。
    async fn call(&mut self, method: &str, params: Value) -> Response {
        self.next_id += 1;
        let id = format!("r{}", self.next_id);
        let request = to_json(&json!({ "id": id, "method": method, "params": params }))
            .expect("序列化请求失败");
        self.writer
            .write_all(request.as_bytes())
            .await
            .expect("写入请求失败");
        self.writer.write_all(b"\n").await.expect("写入换行失败");
        self.writer.flush().await.expect("flush 失败");

        loop {
            let mut line = String::new();
            let read = timeout(WAIT, self.reader.read_line(&mut line))
                .await
                .expect("等待帧超时")
                .expect("读取帧失败");
            assert!(read > 0, "连接在响应前关闭");
            let value: Value =
                from_json(line.trim_end_matches(['\r', '\n'])).expect("帧 JSON 非法");
            if value.get("id").is_none() {
                continue; // 事件帧：本用例不关心
            }
            let response: Response = serde_json::from_value(value).expect("Response 解析失败");
            if response.id != id {
                continue;
            }
            return response;
        }
    }

    /// 读取下一条事件帧（忽略非事件帧）。
    async fn read_event(&mut self) -> Event {
        loop {
            let mut line = String::new();
            let read = timeout(WAIT, self.reader.read_line(&mut line))
                .await
                .expect("等待事件超时")
                .expect("读取事件失败");
            assert!(read > 0, "连接在事件前关闭");
            let value: Value =
                from_json(line.trim_end_matches(['\r', '\n'])).expect("帧 JSON 非法");
            if value.get("id").is_some() {
                continue;
            }
            return serde_json::from_value(value).expect("Event 解析失败");
        }
    }
}

/// 创建响应里取会话 id。
fn session_id(response: &Response) -> String {
    assert!(response.ok, "session.create 应成功: {response:?}");
    response.result.as_ref().expect("缺少 result")["session"]["session_id"]
        .as_str()
        .expect("缺少 session_id")
        .to_string()
}

/// 长驻 stdio 命令（约 30s 不退）。
fn long_stdio_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()],
        )
    }
    #[cfg(unix)]
    {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "sleep 30".to_string()],
        )
    }
}

/// 交互式 PTY shell（等待输入，不主动退出）。
fn shell_command() -> String {
    #[cfg(windows)]
    {
        "cmd.exe".to_string()
    }
    #[cfg(unix)]
    {
        "/bin/sh".to_string()
    }
}

/// 请求 `session.resources` 并返回 `(processes, rss_bytes, pty)`，失败重试到超时。
async fn resources_until_ready(client: &mut Client, id: &str) -> (u64, u64, bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let response = client
            .call("session.resources", json!({ "session_id": id }))
            .await;
        assert!(response.ok, "session.resources 应成功: {response:?}");
        let resources = &response.result.as_ref().expect("缺少 result")["resources"];
        let processes = resources["processes"].as_u64().unwrap_or(0);
        let rss_bytes = resources["rss_bytes"].as_u64().unwrap_or(0);
        let pty = resources["pty"].as_bool().unwrap_or(false);
        if processes >= 1 && rss_bytes > 0 {
            return (processes, rss_bytes, pty);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "资源采样未就绪: {resources:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// stdio 长驻会话：`processes>=1`、`rss_bytes>0`、`pty=false`。
#[tokio::test]
async fn resources_of_stdio_session() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr, &service.token).await;

    let (cmd, args) = long_stdio_command();
    let created = client
        .call(
            "session.create",
            json!({ "tty": false, "cmd": cmd, "args": args }),
        )
        .await;
    let id = session_id(&created);

    let (processes, rss_bytes, pty) = resources_until_ready(&mut client, &id).await;
    assert!(processes >= 1, "processes={processes}");
    assert!(rss_bytes > 0, "rss_bytes={rss_bytes}");
    assert!(!pty, "stdio 会话 pty 应为 false");

    let terminate = client
        .call("session.terminate", json!({ "session_id": id }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");
    service.stop().await;
}

/// PTY 会话：`pty=true` 且采样到真实进程。
#[tokio::test]
async fn resources_of_pty_session() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr, &service.token).await;

    let created = client
        .call(
            "session.create",
            json!({ "tty": true, "cmd": shell_command() }),
        )
        .await;
    let id = session_id(&created);

    let (processes, rss_bytes, pty) = resources_until_ready(&mut client, &id).await;
    assert!(processes >= 1, "processes={processes}");
    assert!(rss_bytes > 0, "rss_bytes={rss_bytes}");
    assert!(pty, "PTY 会话 pty 应为 true");

    let terminate = client
        .call("session.terminate", json!({ "session_id": id }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");
    service.stop().await;
}

/// 资源硬上限：采样发 `session.blocked`，下一次未授权创建返回 `resource_blocked`。
#[tokio::test]
async fn resource_limit_emits_block_and_rejects_create() {
    let mut config = ServiceConfig::new(std::path::PathBuf::new());
    config.limits.max_processes = 1;
    let mut service = TestService::start_with_config(config).await;
    let mut actor = Client::connect(service.addr, &service.token).await;
    let mut observer = Client::connect(service.addr, &service.token).await;

    let (cmd, args) = long_stdio_command();
    let created = actor
        .call("session.create", json!({ "tty": false, "cmd": cmd, "args": args }))
        .await;
    let id = session_id(&created);
    let attach = observer
        .call("session.attach", json!({ "session_id": id }))
        .await;
    assert!(attach.ok, "attach 应成功: {attach:?}");

    let _ = resources_until_ready(&mut actor, &id).await;
    let event = observer.read_event().await;
    assert!(
        matches!(event.kind, EventKind::SessionBlocked { .. }),
        "应收到 session.blocked: {event:?}"
    );

    let rejected = actor
        .call(
            "session.create",
            json!({ "tty": false, "cmd": "cmd.exe", "args": ["/C", "echo hi"] }),
        )
        .await;
    assert!(!rejected.ok, "达到硬上限应拒绝创建: {rejected:?}");
    assert!(matches!(
        rejected.error.expect("缺少 error").code,
        ErrorCode::ResourceBlocked
    ));

    let _ = actor
        .call("session.terminate", json!({ "session_id": id }))
        .await;
    service.stop().await;
}
