//! M1-S3a 集成测试：新 `CurrentService`（TCP + 一行 JSON）的原生会话路径。
//!
//! 覆盖 `hello` 鉴权、`session.create/tree/status/claim/send/read/terminate`、
//! attach 事件回放，以及非 owner / 原生不支持能力的错误映射。所有等待都有
//! 5s 上限，避免 CI 挂死。

use std::{
    fs,
    net::SocketAddr,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use tempfile::TempDir;
use termx_protocol::{
    PROTOCOL_VERSION,
    contract::{ErrorCode, Event, EventKind, Response, SessionState},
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
    /// 服务端事件。
    Event(Event),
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
    /// 连接服务。
    async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("连接服务失败");
        let (reader, writer) = stream.into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
        }
    }

    /// 写入一行 JSON。
    async fn send_raw(&mut self, text: &str) {
        self.writer
            .write_all(text.as_bytes())
            .await
            .expect("写入请求失败");
        self.writer.write_all(b"\n").await.expect("写入换行失败");
        self.writer.flush().await.expect("flush 失败");
    }

    /// 发送请求，返回请求 id。
    async fn begin(&mut self, method: &str, params: Value) -> String {
        self.next_id += 1;
        let id = format!("r{}", self.next_id);
        let request = to_json(&json!({ "id": id, "method": method, "params": params }))
            .expect("序列化请求失败");
        self.send_raw(&request).await;
        id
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
            Frame::Event(serde_json::from_value(value).expect("Event 解析失败"))
        }
    }

    /// 发送请求并读取对应响应（忽略期间到达的事件）。
    async fn call(&mut self, method: &str, params: Value) -> Response {
        let id = self.begin(method, params).await;
        loop {
            match self.frame().await {
                Frame::Response(response) if response.id == id => return response,
                Frame::Response(other) => panic!("响应 id 不匹配: {other:?}"),
                Frame::Event(_) => {}
            }
        }
    }

    /// 发送 `hello`。
    async fn hello(&mut self, proto: &str, token: &str) -> Response {
        self.call(
            "hello",
            json!({ "proto": proto, "token": token, "client": "current-test" }),
        )
        .await
    }

    /// 上传 `hello` 成功（断言）。
    async fn handshake(&mut self, token: &str) {
        let response = self.hello(PROTOCOL_VERSION, token).await;
        assert!(response.ok, "hello 应成功: {response:?}");
    }
}

/// 平台相关的「输出 hi 后等待一行输入」的 stdio 创建参数。
fn interactive_params(name: &str) -> Value {
    #[cfg(windows)]
    {
        json!({
            "tty": false,
            "cmd": "cmd.exe",
            "args": ["/V:ON", "/C", "echo hi& set /p X=& echo got:!X!"],
            "name": name,
        })
    }
    #[cfg(unix)]
    {
        json!({
            "tty": false,
            "cmd": "/bin/sh",
            "args": ["-c", "echo hi; read line; echo got:$line"],
            "name": name,
        })
    }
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

/// 解析状态。
fn parse_state(response: &Response) -> SessionState {
    assert!(response.ok, "session.status 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    serde_json::from_value(result["state"].clone()).expect("state 解析失败")
}

/// `hello` 三种结果：成功、错误 token、错误 proto。
#[tokio::test]
async fn hello_success_and_auth_or_version_errors() {
    let mut service = TestService::start().await;

    let mut wrong_token = Client::connect(service.addr).await;
    let response = wrong_token.hello(PROTOCOL_VERSION, "not-the-token").await;
    assert!(!response.ok, "错误 token 应失败");
    assert_eq!(
        response.error.as_ref().map(|error| error.code),
        Some(ErrorCode::AuthFailed)
    );

    let mut wrong_proto = Client::connect(service.addr).await;
    let response = wrong_proto.hello("termx/2", &service.token).await;
    assert!(!response.ok, "错误 proto 应失败");
    assert_eq!(
        response.error.as_ref().map(|error| error.code),
        Some(ErrorCode::VersionMismatch)
    );

    let mut client = Client::connect(service.addr).await;
    let response = client.hello(PROTOCOL_VERSION, &service.token).await;
    assert!(response.ok, "hello 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    assert_eq!(result["proto"], json!(PROTOCOL_VERSION));
    assert_eq!(result["capabilities"], json!([]));

    service.stop().await;
}

/// 创建 stdio 会话 -> tree/status -> claim -> send -> read -> terminate。
#[tokio::test]
async fn create_claim_send_read_and_terminate() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call("session.create", interactive_params("io"))
        .await;
    let (_session_id, path) = session_fields(&created);

    let tree = client.call("session.tree", json!({})).await;
    assert!(tree.ok, "session.tree 应成功: {tree:?}");
    let sessions = tree.result.as_ref().unwrap()["sessions"]
        .as_array()
        .unwrap();
    assert!(
        sessions
            .iter()
            .any(|session| session["path"] == json!(path)),
        "tree 缺少新建会话"
    );

    let status = client.call("session.status", json!({ "path": path })).await;
    assert_eq!(parse_state(&status), SessionState::Running);

    let claim = client.call("session.claim", json!({ "path": path })).await;
    assert!(claim.ok, "claim 应成功: {claim:?}");

    let send = client
        .call(
            "session.send",
            json!({ "path": path, "text": "ping", "enter": true }),
        )
        .await;
    assert!(send.ok, "send 应成功: {send:?}");

    // 输出可能稍后到达：轮询 read lines，不推进任何游标。
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut text = String::new();
    while tokio::time::Instant::now() < deadline {
        let read = client
            .call(
                "session.read",
                json!({ "path": path, "lines": 50, "text": true }),
            )
            .await;
        assert!(read.ok, "read 应成功: {read:?}");
        text = read.result.as_ref().unwrap()["data"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if text.contains("hi") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(text.contains("hi"), "read 输出缺少 hi: {text:?}");

    let terminate = client
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");

    let status = client.call("session.status", json!({ "path": path })).await;
    let state = parse_state(&status);
    assert!(
        matches!(
            state,
            SessionState::Exited | SessionState::Interrupted | SessionState::Error
        ),
        "terminate 后应为终态: {state:?}"
    );

    service.stop().await;
}

/// attach 回放事件：至少收到一条 output，且 `since_seq` 不重复。
#[tokio::test]
async fn attach_replays_output_events_without_duplicates() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call("session.create", interactive_params("attached"))
        .await;
    let (_session_id, path) = session_fields(&created);

    let id = client
        .begin("session.attach", json!({ "path": path, "since_seq": 0 }))
        .await;
    let mut response_seen = false;
    let mut output_seen = false;
    let mut seen_seqs = std::collections::HashSet::new();
    loop {
        match client.frame().await {
            Frame::Response(response) => {
                if response.id == id {
                    assert!(response.ok, "attach 应成功: {response:?}");
                    response_seen = true;
                }
            }
            Frame::Event(event) => {
                assert!(
                    seen_seqs.insert(event.seq),
                    "since_seq 回放不应重复 seq={}",
                    event.seq
                );
                if matches!(event.kind, EventKind::Output { .. }) {
                    output_seen = true;
                }
            }
        }
        if response_seen && output_seen {
            break;
        }
    }

    let detach = client.call("session.detach", json!({ "path": path })).await;
    assert!(detach.ok, "detach 应成功: {detach:?}");

    let terminate = client
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");

    service.stop().await;
}

/// 非 owner 发送被拒；原生不支持的命令级能力返回明确错误。
#[tokio::test]
async fn non_owner_send_is_denied_and_native_commands_unsupported() {
    let mut service = TestService::start().await;
    let mut owner = Client::connect(service.addr).await;
    owner.handshake(&service.token).await;

    let created = owner
        .call("session.create", interactive_params("owned"))
        .await;
    let (_session_id, path) = session_fields(&created);

    let claim = owner.call("session.claim", json!({ "path": path })).await;
    assert!(claim.ok, "owner claim 应成功: {claim:?}");

    let mut other = Client::connect(service.addr).await;
    other.handshake(&service.token).await;
    let send = other
        .call(
            "session.send",
            json!({ "path": path, "text": "x", "enter": true }),
        )
        .await;
    assert!(!send.ok, "非 owner 发送应失败");
    assert_eq!(
        send.error.as_ref().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );

    let exec = other
        .call(
            "session.exec",
            json!({ "path": path, "command": "echo hi" }),
        )
        .await;
    assert_eq!(
        exec.error.as_ref().map(|error| error.code),
        Some(ErrorCode::UnsupportedInNative)
    );
    let transcript = other
        .call("session.transcript", json!({ "path": path }))
        .await;
    assert_eq!(
        transcript.error.as_ref().map(|error| error.code),
        Some(ErrorCode::UnsupportedInNative)
    );

    // `session.run` 已接入：非法 timeout 仍映射为 `bad_request`。
    let run = other
        .call("session.run", json!({ "cmd": "echo", "timeout": 0 }))
        .await;
    assert_eq!(
        run.error.as_ref().map(|error| error.code),
        Some(ErrorCode::BadRequest)
    );

    let runtimes = other.call("runtime.list", json!({})).await;
    assert!(runtimes.ok, "runtime.list 应成功: {runtimes:?}");
    assert_eq!(runtimes.result.as_ref().unwrap()["runtimes"], json!([]));

    let terminate = owner
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");

    service.stop().await;
}

/// 平台命令：以给定退出码结束。
fn exit_command(code: i32) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), format!("exit /b {code}")],
        )
    }
    #[cfg(unix)]
    {
        (
            "sh".to_string(),
            vec!["-c".to_string(), format!("exit {code}")],
        )
    }
}

/// 平台命令：运行约 1 秒后正常退出（用于超时 / 并发用例）。
fn sleep_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), "ping -n 3 127.0.0.1 >nul".to_string()],
        )
    }
    #[cfg(unix)]
    {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "sleep 1".to_string()],
        )
    }
}

/// 平台命令：向 stdout 产生远超 64 KiB 的输出。
fn big_output_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "for /L %i in (1,1,4000) do @echo 0123456789012345678901234567890123456789"
                    .to_string(),
            ],
        )
    }
    #[cfg(unix)]
    {
        (
            "sh".to_string(),
            vec![
                "-c".to_string(),
                "head -c 200000 /dev/zero | tr '\\0' 'x'".to_string(),
            ],
        )
    }
}

/// 由命令元组构造 `session.run` 参数。
fn run_params(cmd: &(String, Vec<String>)) -> Value {
    let (program, args) = cmd;
    json!({ "cmd": program, "args": args })
}

/// 成功：返回真实退出码，默认自动删除会话（无 `session_id`）。
#[tokio::test]
async fn run_returns_exit_code_and_auto_deletes() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let cmd = exit_command(7);
    let response = client.call("session.run", run_params(&cmd)).await;
    assert!(response.ok, "session.run 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    assert_eq!(result["exit_code"], json!(7));
    assert_eq!(result["timed_out"], json!(false));
    assert_eq!(result["truncated"], json!(false));
    assert!(
        result.get("session_id").is_none(),
        "默认应自动删除会话: {result}"
    );

    service.stop().await;
}

/// `keep=true`：保留会话并返回 `session_id`，会话处于终态。
#[tokio::test]
async fn run_keep_retains_terminal_session() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let cmd = exit_command(7);
    let mut params = run_params(&cmd);
    params["keep"] = json!(true);
    let response = client.call("session.run", params).await;
    assert!(response.ok, "session.run 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    assert_eq!(result["exit_code"], json!(7));
    let session_id = result["session_id"]
        .as_str()
        .expect("keep 应返回 session_id")
        .to_string();

    let status = client
        .call("session.status", json!({ "session_id": session_id }))
        .await;
    let state = parse_state(&status);
    assert!(
        matches!(
            state,
            SessionState::Exited | SessionState::Interrupted | SessionState::Error
        ),
        "keep 会话应为终态: {state:?}"
    );

    service.stop().await;
}

/// 超时：杀进程树，`timed_out=true`，且快速返回。
#[tokio::test]
async fn run_timeout_terminates_and_returns_quickly() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let cmd = sleep_command();
    let mut params = run_params(&cmd);
    params["timeout"] = json!(100);
    let started = Instant::now();
    let response = client.call("session.run", params).await;
    let elapsed = started.elapsed();
    assert!(response.ok, "session.run 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    assert_eq!(result["timed_out"], json!(true));
    assert!(
        result.get("session_id").is_none(),
        "超时默认应自动删除会话: {result}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "超时应快速返回: {elapsed:?}"
    );

    service.stop().await;
}

/// 输出超过 64 KiB：`truncated=true`，仅保留前 64 KiB。
#[tokio::test]
async fn run_truncates_stdout_at_64kib() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let cmd = big_output_command();
    let mut params = run_params(&cmd);
    params["timeout"] = json!(30_000);
    let response = client.call("session.run", params).await;
    assert!(response.ok, "session.run 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    assert_eq!(result["truncated"], json!(true), "应标记截断: {result}");
    let stdout = BASE64
        .decode(result["stdout"].as_str().unwrap_or_default())
        .expect("stdout 应为合法 base64");
    assert_eq!(stdout.len(), 65_536, "应只保留前 64 KiB");

    service.stop().await;
}

/// 并发上限：同一父会话同时 3 个成功，第 4 个 `limit_exceeded`。
#[tokio::test]
async fn run_respects_per_parent_concurrency_limit() {
    let mut service = TestService::start().await;
    let mut owner = Client::connect(service.addr).await;
    owner.handshake(&service.token).await;

    let created = owner
        .call("session.create", interactive_params("run-parent"))
        .await;
    let (_parent_id, parent_path) = session_fields(&created);

    let cmd = sleep_command();
    let mut clients = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..4 {
        let mut client = Client::connect(service.addr).await;
        client.handshake(&service.token).await;
        let mut params = run_params(&cmd);
        params["parent"] = json!({ "path": parent_path });
        params["timeout"] = json!(30_000);
        ids.push(client.begin("session.run", params).await);
        clients.push(client);
    }

    let mut limits = 0;
    let mut succeeded = 0;
    for (client, id) in clients.iter_mut().zip(ids.iter()) {
        loop {
            match client.frame().await {
                Frame::Response(response) if &response.id == id => {
                    if response.ok {
                        succeeded += 1;
                        let result = response.result.as_ref().expect("缺少 result");
                        assert_eq!(result["exit_code"], json!(0));
                    } else {
                        assert_eq!(
                            response.error.as_ref().map(|error| error.code),
                            Some(ErrorCode::LimitExceeded)
                        );
                        limits += 1;
                    }
                    break;
                }
                Frame::Response(other) => panic!("响应 id 不匹配: {other:?}"),
                Frame::Event(_) => {}
            }
        }
    }
    assert_eq!(
        (limits, succeeded),
        (1, 3),
        "应恰好 3 个成功、1 个限流: limits={limits} succeeded={succeeded}"
    );

    let terminate = owner
        .call("session.terminate", json!({ "path": parent_path }))
        .await;
    assert!(terminate.ok, "terminate 父会话应成功: {terminate:?}");

    service.stop().await;
}

/// `timeout` 越界（0 与超上限）→ `bad_request`。
#[tokio::test]
async fn run_rejects_out_of_range_timeout() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let cmd = exit_command(0);
    for timeout in [0u64, 900_001u64] {
        let mut params = run_params(&cmd);
        params["timeout"] = json!(timeout);
        let response = client.call("session.run", params).await;
        assert!(!response.ok, "timeout={timeout} 应被拒绝: {response:?}");
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some(ErrorCode::BadRequest),
            "timeout={timeout} 应映射为 bad_request"
        );
    }

    service.stop().await;
}
