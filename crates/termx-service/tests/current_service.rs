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
    contract::{ErrorCode, Event, EventKind, LeaseAction, Response, SessionState},
    from_json, to_json,
};
use termx_runtime::{current_arch, current_platform};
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
    /// 用临时目录启动新 service（默认配置）。
    async fn start() -> Self {
        Self::start_with(|root| ServiceConfig::new(root.to_path_buf())).await
    }

    /// 用临时目录启动新 service，并由调用方补齐配置（如 runtime catalog）。
    async fn start_with<F>(configure: F) -> Self
    where
        F: FnOnce(&std::path::Path) -> ServiceConfig,
    {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let config = configure(dir.path());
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

/// 已有 root `default` 时，`session.run` 仍应使用唯一 path，不报 `session_exists`。
#[tokio::test]
async fn run_does_not_conflict_with_existing_default_session() {
    let mut service = TestService::start().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call("session.create", interactive_params("default"))
        .await;
    assert!(created.ok, "创建 default 应成功: {created:?}");

    let cmd = exit_command(7);
    let response = client.call("session.run", run_params(&cmd)).await;
    assert!(response.ok, "已有 default 时 run 应成功: {response:?}");
    assert_eq!(
        response.result.as_ref().expect("缺少 result")["exit_code"],
        json!(7)
    );

    let _ = client
        .call("session.terminate", json!({ "path": "default" }))
        .await;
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

/// 平台命令：长期运行且不产生输出（用于验证无输出时也能收到事件）。
fn quiet_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "ping -n 300 127.0.0.1 >nul".to_string(),
            ],
        )
    }
    #[cfg(unix)]
    {
        ("sh".to_string(), vec!["-c".to_string(), "sleep 300".to_string()])
    }
}

/// 由静默长驻命令构造 `session.create` 参数（stdio）。
fn quiet_params(name: &str) -> Value {
    let (program, args) = quiet_command();
    json!({ "tty": false, "cmd": program, "args": args, "name": name })
}

/// 读取下一帧并要求它是事件帧（测试中不应有响应到达）。
async fn next_event(client: &mut Client) -> Event {
    match client.frame().await {
        Frame::Event(event) => event,
        Frame::Response(response) => panic!("不应收到响应: {response:?}"),
    }
}

/// 读到满足条件的事件；先前到达的其它事件被丢弃。
async fn expect_event<F>(client: &mut Client, predicate: F) -> Event
where
    F: Fn(&Event) -> bool,
{
    loop {
        let event = next_event(client).await;
        if predicate(&event) {
            return event;
        }
    }
}

/// `attach` 响应里的当前最后事件 `seq`。
fn attach_seq(response: &Response) -> u64 {
    assert!(response.ok, "attach 应成功: {response:?}");
    response.result.as_ref().expect("缺少 result")["seq"]
        .as_u64()
        .expect("缺少 seq")
}

/// attach 后不产生新输出也能收到 lease 变更：claim → acquired，release → released。
#[tokio::test]
async fn attach_receives_lease_changed_without_new_output() {
    let mut service = TestService::start().await;

    let mut observer = Client::connect(service.addr).await;
    observer.handshake(&service.token).await;
    let created = observer
        .call("session.create", quiet_params("lease-events"))
        .await;
    let (_session_id, path) = session_fields(&created);

    let attach = observer.call("session.attach", json!({ "path": path })).await;
    assert!(attach.ok, "attach 应成功: {attach:?}");

    let mut owner = Client::connect(service.addr).await;
    owner.handshake(&service.token).await;
    let claim = owner.call("session.claim", json!({ "path": path })).await;
    assert!(claim.ok, "claim 应成功: {claim:?}");

    let acquired = expect_event(&mut observer, |event| {
        matches!(
            &event.kind,
            EventKind::LeaseChanged {
                action: LeaseAction::Acquired,
                ..
            }
        )
    })
    .await;

    let release = owner.call("session.release", json!({ "path": path })).await;
    assert!(release.ok, "release 应成功: {release:?}");

    let released = expect_event(&mut observer, |event| {
        matches!(
            &event.kind,
            EventKind::LeaseChanged {
                action: LeaseAction::Released,
                ..
            }
        )
    })
    .await;
    assert!(
        released.seq > acquired.seq,
        "release 事件 seq 应大于 claim: acquired={} released={}",
        acquired.seq,
        released.seq
    );

    service.stop().await;
}

/// terminate 后 attach 客户端收到终态事件，且 seq 严格单调、不重复。
#[tokio::test]
async fn terminate_broadcasts_terminal_event_with_monotonic_seq() {
    let mut service = TestService::start().await;

    let mut terminator = Client::connect(service.addr).await;
    terminator.handshake(&service.token).await;
    let created = terminator
        .call("session.create", quiet_params("terminal-events"))
        .await;
    let (_session_id, path) = session_fields(&created);

    let mut observer = Client::connect(service.addr).await;
    observer.handshake(&service.token).await;
    let attach = observer.call("session.attach", json!({ "path": path })).await;
    assert!(attach.ok, "attach 应成功: {attach:?}");

    let terminate = terminator
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");

    let mut seqs = Vec::new();
    loop {
        let event = next_event(&mut observer).await;
        if let Some(previous) = seqs.last() {
            assert!(
                event.seq > *previous,
                "事件 seq 应严格单调: previous={previous} current={}",
                event.seq
            );
        }
        let terminal = matches!(
            event.kind,
            EventKind::Interrupted { .. } | EventKind::Exited { .. }
        );
        seqs.push(event.seq);
        if terminal {
            break;
        }
    }

    service.stop().await;
}

/// attach 的 `since_seq` 不回放已消费事件；新建 attach 不会重复收到 claim 前事件。
#[tokio::test]
async fn attach_since_seq_skips_consumed_events() {
    let mut service = TestService::start().await;

    let mut creator = Client::connect(service.addr).await;
    creator.handshake(&service.token).await;
    let created = creator
        .call("session.create", quiet_params("since-seq"))
        .await;
    let (_session_id, path) = session_fields(&created);

    let mut owner = Client::connect(service.addr).await;
    owner.handshake(&service.token).await;
    let claim = owner.call("session.claim", json!({ "path": path })).await;
    assert!(claim.ok, "claim 应成功: {claim:?}");

    // 探测连接拿到当前最后 seq（含 claim 事件），随后断开订阅。
    let mut probe = Client::connect(service.addr).await;
    probe.handshake(&service.token).await;
    let probed = probe.call("session.attach", json!({ "path": path })).await;
    let consumed = attach_seq(&probed);
    let detach = probe.call("session.detach", json!({ "path": path })).await;
    assert!(detach.ok, "detach 应成功: {detach:?}");

    // 从已消费 seq 起 attach：不回放旧事件，只收到之后的 release。
    let mut observer = Client::connect(service.addr).await;
    observer.handshake(&service.token).await;
    let attach = observer
        .call(
            "session.attach",
            json!({ "path": path, "since_seq": consumed }),
        )
        .await;
    assert!(attach.ok, "attach 应成功: {attach:?}");
    assert_eq!(attach_seq(&attach), consumed, "attach 不应推进 seq");

    let release = owner.call("session.release", json!({ "path": path })).await;
    assert!(release.ok, "release 应成功: {release:?}");
    let released = next_event(&mut observer).await;
    assert!(
        matches!(
            &released.kind,
            EventKind::LeaseChanged {
                action: LeaseAction::Released,
                ..
            }
        ),
        "since_seq 后第一条事件应为 release，不应回放旧事件: {:?}",
        released.kind
    );
    assert!(
        released.seq > consumed,
        "新事件 seq 应大于已消费 seq: consumed={consumed} released={}",
        released.seq
    );

    // 不带 since_seq 的新 attach 同样不回放 claim 前事件。
    let mut fresh = Client::connect(service.addr).await;
    fresh.handshake(&service.token).await;
    let attach = fresh.call("session.attach", json!({ "path": path })).await;
    assert!(attach.ok, "attach 应成功: {attach:?}");

    let reclaim = owner.call("session.claim", json!({ "path": path })).await;
    assert!(reclaim.ok, "再次 claim 应成功: {reclaim:?}");
    let acquired = next_event(&mut fresh).await;
    assert!(
        matches!(
            &acquired.kind,
            EventKind::LeaseChanged {
                action: LeaseAction::Acquired,
                ..
            }
        ),
        "新建 attach 第一条事件应为新的 claim，不应回放旧事件: {:?}",
        acquired.kind
    );
    assert!(
        acquired.seq > released.seq,
        "新 attach 收到的 seq 应大于历史事件: released={} acquired={}",
        released.seq,
        acquired.seq
    );

    let terminate = creator
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");

    service.stop().await;
}

/// 受管测试 runtime 的持续运行参数（不依赖 termx-pwsh 产物）。
fn managed_runtime_args() -> Vec<String> {
    #[cfg(windows)]
    {
        vec![
            "/C".to_string(),
            "ping -n 30 127.0.0.1 >nul".to_string(),
        ]
    }
    #[cfg(unix)]
    {
        vec!["-c".to_string(), "sleep 30".to_string()]
    }
}

/// 当前平台的真实 shell 路径（用于构造无带外事件源的受管 runtime）。
fn managed_runtime_source() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        std::path::PathBuf::from(
            std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()),
        )
    }
    #[cfg(unix)]
    {
        std::path::PathBuf::from("/bin/sh")
    }
}

/// 把 `source` 复制到 `runtime_dir/bin`，并写一份 `termx-test` 的 index.json。
fn write_runtime_manifest(
    runtime_dir: &std::path::Path,
    source: &std::path::Path,
    args: Vec<String>,
) {
    let bin_dir = runtime_dir.join("bin");
    fs::create_dir_all(&bin_dir).expect("创建 runtime bin 目录失败");
    let file_name = source
        .file_name()
        .expect("runtime 源缺少文件名")
        .to_string_lossy()
        .into_owned();
    let dest = bin_dir.join(&file_name);
    fs::copy(source, &dest).expect("复制测试 runtime 可执行文件失败");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))
            .expect("设置测试 runtime 执行权限失败");
    }
    let manifest = json!({
        "runtimes": [{
            "id": "termx-test",
            "name": "termx-test",
            "version": "9.9.9",
            "platform": current_platform(),
            "arch": current_arch(),
            "bin": format!("bin/{file_name}"),
            "args": args,
        }]
    });
    fs::write(runtime_dir.join("index.json"), manifest.to_string())
        .expect("写入 runtime manifest 失败");
}

/// 在 `runtime_dir` 写入 index.json，并把当前平台的真实 shell 复制为 bin。
fn write_managed_runtime(runtime_dir: &std::path::Path, args: Vec<String>) {
    write_runtime_manifest(runtime_dir, &managed_runtime_source(), args);
}

/// 用真实 termx-pwsh 构造受管 runtime（仅 `TERMX_TEST_PWSH` 设置时使用）。
///
/// PowerShell 的 `pwsh.exe` 只是 apphost，必须连同同目录的
/// `Microsoft.PowerShell.ConsoleHost.dll` 等一起复制；只复制 exe 会得到
/// 一个无法加载 ConsoleHost 的进程，事件通道永远不会连上。
fn write_pwsh_runtime(runtime_dir: &std::path::Path, pwsh: &std::path::Path) {
    let source_dir = pwsh.parent().expect("pwsh 缺少父目录");
    let bin_dir = runtime_dir.join("bin");
    fs::create_dir_all(&bin_dir).expect("创建 runtime bin 目录失败");
    copy_dir(source_dir, &bin_dir);
    let manifest = json!({
        "runtimes": [{
            "id": "termx-test",
            "name": "termx-test",
            "version": "9.9.9",
            "platform": current_platform(),
            "arch": current_arch(),
            "bin": "bin/pwsh.exe",
            "args": [],
        }]
    });
    fs::write(runtime_dir.join("index.json"), manifest.to_string())
        .expect("写入 runtime manifest 失败");
}

/// 递归复制目录（测试 runtime 部署用）。
fn copy_dir(source: &std::path::Path, dest: &std::path::Path) {
    fs::create_dir_all(dest).expect("创建目标目录失败");
    for entry in fs::read_dir(source).expect("读取 runtime 目录失败") {
        let entry = entry.expect("读取 runtime 条目失败");
        let target = dest.join(entry.file_name());
        if entry.file_type().expect("读取文件类型失败").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("复制 runtime 文件失败");
        }
    }
}

/// 启动带受管测试 runtime 的 service。
async fn start_with_managed_runtime() -> TestService {
    TestService::start_with(|root| {
        let runtime_dir = root.join("runtimes");
        write_managed_runtime(&runtime_dir, managed_runtime_args());
        ServiceConfig::new(root.to_path_buf()).with_runtime_dir(runtime_dir)
    })
    .await
}

/// 读取错误响应码。
fn error_code(response: &Response) -> Option<ErrorCode> {
    response.error.as_ref().map(|error| error.code)
}

/// `runtime.list` 返回当前平台可用的 catalog 条目。
#[tokio::test]
async fn runtime_list_reports_current_platform_entry() {
    let mut service = start_with_managed_runtime().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let response = client.call("runtime.list", json!({})).await;
    assert!(response.ok, "runtime.list 应成功: {response:?}");
    let result = response.result.as_ref().expect("缺少 result");
    let runtimes = result["runtimes"].as_array().expect("缺少 runtimes");
    assert_eq!(runtimes.len(), 1, "应只返回当前平台条目: {runtimes:?}");
    let entry = &runtimes[0];
    assert_eq!(entry["id"], json!("termx-test"));
    assert_eq!(entry["version"], json!("9.9.9"));
    assert_eq!(entry["platform"], json!(current_platform()));
    assert_eq!(entry["arch"], json!(current_arch()));
    assert_eq!(entry["available"], json!(true));
    assert!(entry.get("bin").is_none(), "runtime.list 不得暴露本机路径");

    service.stop().await;
}

/// 受管 create 返回 runtime 元数据并可在 terminate 后结束。
#[tokio::test]
async fn managed_create_reports_runtime_and_terminates() {
    let mut service = start_with_managed_runtime().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call(
            "session.create",
            json!({
                "runtime_id": "termx-test",
                "allow_injection": true,
                "tty": true,
                "name": "managed",
            }),
        )
        .await;
    let (_session_id, path) = session_fields(&created);
    let result = created.result.as_ref().expect("缺少 result");
    let session = &result["session"];
    assert_eq!(session["runtime"]["id"], json!("termx-test"));
    assert_eq!(session["runtime"]["version"], json!("9.9.9"));
    assert_eq!(session["tty"], json!(true));

    let terminate = client
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");
    let status = client.call("session.status", json!({ "path": path })).await;
    assert!(
        matches!(
            parse_state(&status),
            SessionState::Exited | SessionState::Interrupted | SessionState::Error
        ),
        "terminate 后应为终态: {status:?}"
    );

    service.stop().await;
}

/// injected 创建参数校验与 runtime 解析错误映射。
#[tokio::test]
async fn managed_create_rejects_missing_authorization_tty_and_unknown_runtime() {
    let mut service = start_with_managed_runtime().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let denied = client
        .call(
            "session.create",
            json!({ "runtime_id": "termx-test", "tty": true }),
        )
        .await;
    assert_eq!(
        error_code(&denied),
        Some(ErrorCode::InjectionDenied),
        "缺 allow_injection 应拒绝: {denied:?}"
    );

    let no_tty = client
        .call(
            "session.create",
            json!({ "runtime_id": "termx-test", "allow_injection": true, "tty": false }),
        )
        .await;
    assert_eq!(
        error_code(&no_tty),
        Some(ErrorCode::BadRequest),
        "tty=false 应拒绝: {no_tty:?}"
    );

    let unknown = client
        .call(
            "session.create",
            json!({ "runtime_id": "missing-runtime", "allow_injection": true, "tty": true }),
        )
        .await;
    assert_eq!(
        error_code(&unknown),
        Some(ErrorCode::NotFound),
        "未知 runtime 应为 not_found: {unknown:?}"
    );

    let bash = client
        .call(
            "session.create",
            json!({ "runtime_id": "termx-bash", "allow_injection": true, "tty": true }),
        )
        .await;
    assert_eq!(
        error_code(&bash),
        Some(ErrorCode::RuntimeUnavailable),
        "termx-bash 应不可用: {bash:?}"
    );

    service.stop().await;
}

/// 受管会话无事件源时：exec 超时返回 running，transcript 可读且不崩。
#[tokio::test]
async fn managed_exec_times_out_running_and_transcript_reads_empty() {
    let mut service = start_with_managed_runtime().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call(
            "session.create",
            json!({
                "runtime_id": "termx-test",
                "allow_injection": true,
                "tty": true,
                "name": "managed-exec",
            }),
        )
        .await;
    let (_session_id, path) = session_fields(&created);

    let exec = client
        .call(
            "session.exec",
            json!({ "path": path, "command": "echo hi", "timeout": 50 }),
        )
        .await;
    assert!(exec.ok, "exec 应成功: {exec:?}");
    let result = exec.result.as_ref().expect("缺少 exec 结果");
    assert_eq!(result["status"], json!("running"));
    assert_eq!(result["timed_out"], json!(true));
    assert!(
        result["exit_code"].is_null(),
        "超时不得伪造退出码: {result:?}"
    );
    let command_id = result["command_id"]
        .as_str()
        .expect("缺少 command_id")
        .to_string();

    // pending 尚未由 C 转正：按 command_id 过滤应为空，整体读取也不报错。
    let by_id = client
        .call(
            "session.transcript",
            json!({ "path": path, "command_id": command_id }),
        )
        .await;
    assert!(by_id.ok, "transcript 应成功: {by_id:?}");
    assert_eq!(by_id.result.as_ref().unwrap()["commands"], json!([]));

    let records = client
        .call("session.transcript", json!({ "path": path }))
        .await;
    assert!(records.ok, "transcript 应成功: {records:?}");
    assert_eq!(records.result.as_ref().unwrap()["commands"], json!([]));

    let terminate = client
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");
    service.stop().await;
}

/// `timeout=0` 写入后立即返回；超过 900000 为 `bad_request`。
#[tokio::test]
async fn managed_exec_zero_timeout_returns_immediately_and_rejects_overflow() {
    let mut service = start_with_managed_runtime().await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call(
            "session.create",
            json!({
                "runtime_id": "termx-test",
                "allow_injection": true,
                "tty": true,
                "name": "managed-exec-timeout",
            }),
        )
        .await;
    let (_session_id, path) = session_fields(&created);

    let started = Instant::now();
    let exec = client
        .call(
            "session.exec",
            json!({ "path": path, "command": "echo hi", "timeout": 0 }),
        )
        .await;
    assert!(exec.ok, "timeout=0 应成功: {exec:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout=0 应立即返回: {:?}",
        started.elapsed()
    );
    let result = exec.result.as_ref().expect("缺少 exec 结果");
    assert_eq!(result["status"], json!("running"));
    assert_eq!(result["timed_out"], json!(true));

    let overflow = client
        .call(
            "session.exec",
            json!({ "path": path, "command": "echo hi", "timeout": 900001 }),
        )
        .await;
    assert_eq!(
        error_code(&overflow),
        Some(ErrorCode::BadRequest),
        "超上限应为 bad_request: {overflow:?}"
    );

    let terminate = client
        .call("session.terminate", json!({ "path": path }))
        .await;
    assert!(terminate.ok, "terminate 应成功: {terminate:?}");
    service.stop().await;
}

/// 真实 termx-pwsh 端到端：`exit 7` 的精确退出码与记录（`TERMX_TEST_PWSH` 门控）。
#[tokio::test]
async fn real_pwsh_exec_reports_exit_code_and_transcript() {
    let Ok(pwsh) = std::env::var("TERMX_TEST_PWSH") else {
        return;
    };
    let pwsh = std::path::PathBuf::from(pwsh);
    if !pwsh.is_file() {
        return;
    }

    let mut service = TestService::start_with(|root| {
        let runtime_dir = root.join("runtimes");
        write_pwsh_runtime(&runtime_dir, &pwsh);
        ServiceConfig::new(root.to_path_buf()).with_runtime_dir(runtime_dir)
    })
    .await;
    let mut client = Client::connect(service.addr).await;
    client.handshake(&service.token).await;

    let created = client
        .call(
            "session.create",
            json!({
                "runtime_id": "termx-test",
                "allow_injection": true,
                "tty": true,
                "name": "managed-pwsh",
            }),
        )
        .await;
    let (_session_id, path) = session_fields(&created);

    let exec = client
        .call(
            "session.exec",
            json!({ "path": path, "command": "exit 7", "timeout": 4000 }),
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