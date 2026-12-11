//! SSH 受管会话集成测试（env 门控）。
//!
//! 设置 `TERMX_TEST_SSH` 后运行：
//! - `TERMX_TEST_SSH=1` 使用固定的 `127.0.0.1:2222`；
//! - 其它值按 `host:port` 解析。
//!
//! 端口不可连时整条测试跳过。目标容器需预装 `/usr/local/bin/termx-helper`
//! 与 `/usr/local/bin/termx-pwsh`，测试账号固定 `termx/termx`。

use std::{fs, net::SocketAddr, time::Duration};

use serde_json::{Value, json};
use tempfile::TempDir;
use termx_protocol::{
    PROTOCOL_VERSION,
    contract::Response,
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
/// SSH 建连/helper 握手的等待上限（含远端文件预检）。
const SSH_WAIT: Duration = Duration::from_secs(30);
/// 连通性探测超时。
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// 固定测试账号。
const SSH_USER: &str = "termx";
/// 固定测试密码。
const SSH_PASSWORD: &str = "termx";
/// 远端预装 helper 路径。
const HELPER_PATH: &str = "/usr/local/bin/termx-helper";
/// 远端受管 shell 路径。
const PWSH_PATH: &str = "/usr/local/bin/termx-pwsh";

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
        let config = ServiceConfig::new(dir.path().to_path_buf());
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

/// 客户端读到的一帧。
enum Frame {
    /// RPC 响应。
    Response(Response),
    /// 服务端事件（本测试忽略事件内容）。
    Event,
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
                json!({ "proto": PROTOCOL_VERSION, "token": token, "client": "ssh-test" }),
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
            match self.frame().await {
                Frame::Response(response) if response.id == id => return response,
                Frame::Response(other) => panic!("响应 id 不匹配: {other:?}"),
                Frame::Event => {}
            }
        }
    }

    /// 读取下一帧。
    async fn frame(&mut self) -> Frame {
        let mut line = String::new();
        let read = timeout(WAIT, self.reader.read_line(&mut line))
            .await
            .expect("等待帧超时")
            .expect("读取帧失败");
        assert!(read > 0, "连接在响应前关闭");
        let text = line.trim_end_matches(['\r', '\n']);
        let value: Value = from_json(text).expect("帧 JSON 非法");
        if value.get("id").is_some() {
            Frame::Response(serde_json::from_value(value).expect("Response 解析失败"))
        } else {
            Frame::Event
        }
    }
}

/// 解析目标地址；`1` 表示固定本地测试容器。
fn ssh_target() -> Option<SocketAddr> {
    use std::net::ToSocketAddrs as _;

    let raw = std::env::var("TERMX_TEST_SSH").ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "1" {
        return Some("127.0.0.1:2222".parse().expect("固定测试地址非法"));
    }
    match raw.parse::<SocketAddr>() {
        Ok(addr) => Some(addr),
        Err(_) => raw.to_socket_addrs().ok()?.next(),
    }
}

/// 端口不可连时跳过；返回 `true` 表示应继续。
fn reachable(addr: SocketAddr) -> bool {
    std::net::TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
}

/// 从创建响应里取会话 id 与 path。
fn session_fields(response: &Response) -> (String, String) {
    assert!(response.ok, "session.create 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    let session = &result["session"];
    (
        session["session_id"]
            .as_str()
            .expect("缺少 session_id")
            .to_string(),
        session["path"].as_str().expect("缺少 path").to_string(),
    )
}

#[tokio::test]
async fn ssh_managed_exec_reports_exit_code_and_transcript() {
    let Some(addr) = ssh_target() else {
        return;
    };
    if !reachable(addr) {
        eprintln!("跳过 SSH 测试：{addr} 不可连");
        return;
    }

    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr, &service.token).await;

    let created = timeout(
        SSH_WAIT,
        client.call(
            "session.create",
            json!({
                "tty": true,
                "name": "ssh-managed",
                "cmd": PWSH_PATH,
                "args": ["-NoLogo", "-NoProfile", "-NonInteractive"],
                "ssh": {
                    "host": addr.ip().to_string(),
                    "port": addr.port(),
                    "user": SSH_USER,
                    "auth": { "type": "password", "password": SSH_PASSWORD },
                    "helper_path": HELPER_PATH,
                    "accept_any_host_key": true,
                },
            }),
        ),
    )
    .await
    .expect("SSH 建连超时");
    let (_session_id, path) = session_fields(&created);

    let status = client.call("session.status", json!({ "path": path })).await;
    assert!(status.ok, "session.status 应成功: {status:?}");
    let runtime = &status.result.as_ref().unwrap()["runtime"];
    assert_eq!(
        runtime["id"],
        json!("termx-pwsh"),
        "runtime.id 应为 termx-pwsh: {runtime:?}"
    );

    let exec = client
        .call(
            "session.exec",
            json!({ "path": path, "command": "sh -c 'exit 7'", "timeout": 4000 }),
        )
        .await;
    assert!(exec.ok, "exec 应成功: {exec:?}");
    let result = exec.result.as_ref().expect("缺少 exec 结果");
    assert_eq!(result["status"], json!("done"), "结果: {result:?}");
    assert_eq!(result["exit_code"], json!(7), "结果: {result:?}");
    assert_eq!(result["timed_out"], json!(false));
    let command_id = result["command_id"]
        .as_str()
        .expect("缺少 command_id")
        .to_string();

    let transcript = client
        .call(
            "session.transcript",
            json!({ "path": path, "command_id": command_id }),
        )
        .await;
    assert!(transcript.ok, "transcript 应成功: {transcript:?}");
    let commands = transcript.result.as_ref().unwrap()["commands"]
        .as_array()
        .expect("缺少 commands");
    assert_eq!(commands.len(), 1, "应取到一条记录: {commands:?}");
    assert_eq!(commands[0]["exit_code"], json!(7));

    let terminate = client
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");
    service.stop().await;
}
