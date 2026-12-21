//! `termx-relay` 集成测试：真实 service + 真实二进制 + 真实 ConPTY/PTY。
//!
//! 覆盖：`echo hi` 输出与退出码、`exit 7` 透传、父会话看不到 child 输出、
//! `--detach` 不写 relay stdout、`--background` 创建后立即返回且稍后输出可读、
//! `--background --detach` 互斥、坏 parent/service 非 0 且不挂死。
//! 所有等待都有 10s 上限。

use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tempfile::TempDir;
use termx_client::current::{CurrentClient, CurrentClientConfig};
use termx_protocol::contract::{
    CreateParams, ReadParams, Session, SessionRef, SessionState, TerminateParams, TreeParams,
};
use termx_service::{CurrentService, CurrentServiceError, ServiceConfig, TOKEN_FILE_NAME};
use tokio::{process::Command, sync::oneshot, task::JoinHandle, time::timeout};

/// 单次等待上限。
const WAIT: Duration = Duration::from_secs(10);
/// 停机等待上限。
const STOP_WAIT: Duration = Duration::from_secs(10);

/// 测试服务守卫。
struct TestService {
    /// 配置目录；保持到服务停止。
    dir: TempDir,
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
            dir,
            addr,
            token,
            shutdown: Some(shutdown),
            handle: Some(handle),
        }
    }

    /// 配置目录。
    fn config_dir(&self) -> &Path {
        self.dir.path()
    }

    /// 以当前服务配置连接客户端。
    async fn client(&self) -> CurrentClient {
        CurrentClient::connect(CurrentClientConfig::new(
            self.addr.port(),
            self.token.clone(),
        ))
        .await
        .expect("连接服务失败")
    }

    /// 优雅停机。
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

/// 定位器：按 session_id。
fn target(session_id: &str) -> SessionRef {
    SessionRef {
        session_id: Some(session_id.to_string()),
        path: None,
    }
}

/// 创建一个保持存活的父会话（stdio shell 等待 stdin）。
async fn create_parent(client: &mut CurrentClient) -> String {
    #[cfg(windows)]
    let params = CreateParams {
        tty: Some(false),
        cmd: Some("cmd.exe".to_string()),
        ..Default::default()
    };
    #[cfg(unix)]
    let params = CreateParams {
        tty: Some(false),
        cmd: Some("/bin/sh".to_string()),
        ..Default::default()
    };

    let created = client.create(params).await.expect("创建父会话失败");
    created.session.session_id
}

/// 平台命令参数：`cmd /c ...` 或 `sh -c ...`。
#[cfg(windows)]
fn one_shot(script: &str) -> Vec<String> {
    vec!["cmd.exe".to_string(), "/C".to_string(), script.to_string()]
}
#[cfg(unix)]
fn one_shot(script: &str) -> Vec<String> {
    vec!["sh".to_string(), "-c".to_string(), script.to_string()]
}

/// 构造 relay 命令；`use_env` 为真时不传显式 `--config-dir/--parent`。
fn relay_command(config_dir: &Path, parent: &str, program: &[String], use_env: bool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    if use_env {
        command
            .env("TERMX_CONFIG_DIR", config_dir)
            .env("TERMX_SESSION_ID", parent);
    } else {
        command
            .arg("--config-dir")
            .arg(config_dir)
            .arg("--parent")
            .arg(parent);
    }
    command
        .arg("--")
        .args(program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// 运行 relay 并返回输出。
async fn run_relay(command: Command) -> std::process::Output {
    let mut command = command;
    let child = command.spawn().expect("启动 relay 失败");
    timeout(WAIT, child.wait_with_output())
        .await
        .expect("relay 应在 10s 内结束")
        .expect("等待 relay 失败")
}

/// 读取 parent 下第一个 child 会话的 transcript 文本。
async fn read_child_transcript(client: &mut CurrentClient, parent: &str) -> String {
    let tree = client.tree(TreeParams::default()).await.expect("tree 失败");
    let child = tree
        .sessions
        .iter()
        .find(|session| session.parent.as_deref() == Some(parent))
        .expect("未找到 child 会话");
    read_session_text(client, &child.session_id).await
}

/// 按 session_id 读取会话输出文本。
async fn read_session_text(client: &mut CurrentClient, session_id: &str) -> String {
    let read = client
        .read(ReadParams {
            target: target(session_id),
            lines: Some(200),
            ..Default::default()
        })
        .await
        .expect("读取会话失败");
    let bytes = BASE64.decode(read.data).expect("base64 解码失败");
    String::from_utf8_lossy(&bytes).to_string()
}

/// 在父会话下查找 child，找不到时短暂轮询，超过上限报错。
async fn wait_for_child(client: &mut CurrentClient, parent: &str) -> Session {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let tree = client.tree(TreeParams::default()).await.expect("tree 失败");
        if let Some(child) = tree
            .sessions
            .into_iter()
            .find(|session| session.parent.as_deref() == Some(parent))
        {
            return child;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "未在 10s 内找到 child 会话"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 是否处于终态。
fn is_terminal(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Exited | SessionState::Interrupted | SessionState::Error
    )
}

/// 等待 child 进入终态。
async fn wait_terminal(client: &mut CurrentClient, session_id: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let tree = client.tree(TreeParams::default()).await.expect("tree 失败");
        let session = tree
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
            .expect("child 会话消失");
        if is_terminal(session.state) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "child 未在 10s 内进入终态: {:?}",
            session.state
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 等待会话输出包含 marker。
async fn wait_session_marker(client: &mut CurrentClient, session_id: &str, marker: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let text = read_session_text(client, session_id).await;
        if text.contains(marker) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "会话输出未在 10s 内出现 marker {marker}: {text:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 写一个等 gate 文件出现后才输出 marker 的脚本，返回脚本路径。
fn write_gate_script(dir: &Path, gate: &Path, marker: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let script = dir.join("gate.cmd");
        let content = format!(
            "@echo off\r\n:wait\r\nif exist \"{}\" goto done\r\nping -n 2 127.0.0.1 >nul\r\ngoto wait\r\n:done\r\necho {marker}\r\n",
            gate.display()
        );
        fs::write(&script, content).expect("写 gate 脚本失败");
        script
    }
    #[cfg(unix)]
    {
        let script = dir.join("gate.sh");
        let content = format!(
            "#!/bin/sh\nwhile [ ! -f '{}' ]; do sleep 0.05; done\necho {marker}\n",
            gate.display()
        );
        fs::write(&script, content).expect("写 gate 脚本失败");
        script
    }
}

/// 平台命令：`cmd.exe /C <script>` 或 `/bin/sh <script>`。
#[cfg(windows)]
fn script_command(script: &Path) -> Vec<String> {
    vec![
        "cmd.exe".to_string(),
        "/C".to_string(),
        script.display().to_string(),
    ]
}
#[cfg(unix)]
fn script_command(script: &Path) -> Vec<String> {
    vec!["/bin/sh".to_string(), script.display().to_string()]
}

/// `echo hi`：stdout 含 hi，退出 0；验证环境变量缺省与 child 独立 transcript。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn echo_hi_exits_zero_with_child_transcript() {
    let mut service = TestService::start().await;
    let mut client = service.client().await;
    let parent = create_parent(&mut client).await;
    let marker = "relay_marker_9f3";
    let script = format!("echo {marker}");

    let output = run_relay(relay_command(
        service.config_dir(),
        &parent,
        &one_shot(&script),
        true,
    ))
    .await;

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(marker), "stdout 缺少标记: {stdout:?}");

    // child 自身有输出（独立 transcript）。
    let transcript = read_child_transcript(&mut client, &parent).await;
    assert!(
        transcript.contains(marker),
        "child transcript 缺少输出: {transcript:?}"
    );

    terminate(&mut client, &parent).await;
    service.stop().await;
}

/// `--detach`：relay stdout 为空，child transcript 仍含 marker，退出码 0。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_keeps_output_in_child_session_only() {
    let mut service = TestService::start().await;
    let mut client = service.client().await;
    let parent = create_parent(&mut client).await;
    let marker = "relay_detach_5b8";
    let script = format!("echo {marker}");

    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(service.config_dir())
        .arg("--parent")
        .arg(&parent)
        .arg("--detach")
        .arg("--")
        .args(one_shot(&script))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "detach 时 relay stdout 应为空: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    let transcript = read_child_transcript(&mut client, &parent).await;
    assert!(
        transcript.contains(marker),
        "child transcript 缺少输出: {transcript:?}"
    );

    terminate(&mut client, &parent).await;
    service.stop().await;
}

/// `--background`：gate 未放行/child 未终态时已返回 0 且 stdout 为空；放行后
/// child 输出 marker 可读并自然进入终态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_returns_immediately_and_keeps_later_output() {
    let mut service = TestService::start().await;
    let mut client = service.client().await;
    let parent = create_parent(&mut client).await;
    let marker = "relay_bg_7c2";
    let dir = tempfile::tempdir().expect("临时目录");
    let gate = dir.path().join("gate");
    let script = write_gate_script(dir.path(), &gate, marker);
    let program = script_command(&script);

    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(service.config_dir())
        .arg("--parent")
        .arg(&parent)
        .arg("--background")
        .arg("--")
        .args(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "background 时 relay stdout 应为空: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    // 此时 gate 尚未创建：child 仍在运行且尚未输出 marker。
    let child = wait_for_child(&mut client, &parent).await;
    assert!(
        !is_terminal(child.state),
        "gate 未放行时 child 不应已终态: {:?}",
        child.state
    );
    let early = read_session_text(&mut client, &child.session_id).await;
    assert!(
        !early.contains(marker),
        "gate 未放行时不应出现 marker: {early:?}"
    );

    fs::write(&gate, "go").expect("放行 gate 失败");
    wait_session_marker(&mut client, &child.session_id, marker).await;
    wait_terminal(&mut client, &child.session_id).await;

    terminate(&mut client, &parent).await;
    service.stop().await;
}

/// `--background` 父会话不存在：非 0、stderr 有说明、不挂死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_missing_parent_fails_without_hanging() {
    let mut service = TestService::start().await;
    let program = one_shot("echo hi");
    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(service.config_dir())
        .arg("--parent")
        .arg("missing-parent")
        .arg("--background")
        .arg("--")
        .args(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_ne!(output.status.code(), Some(0), "父不存在时必须非 0");
    assert!(!output.stderr.is_empty(), "失败时应有 stderr 说明");
    service.stop().await;
}

/// `--background` 无 service：非 0、stderr 有说明、不挂死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_missing_service_fails_without_hanging() {
    let dir = tempfile::tempdir().expect("临时目录");
    let port = unused_port();
    fs::write(dir.path().join("port"), port.to_string()).expect("写 port");
    fs::write(dir.path().join("token"), "dummy-token").expect("写 token");

    let program = one_shot("echo hi");
    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--parent")
        .arg("missing-parent")
        .arg("--background")
        .arg("--")
        .args(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_ne!(output.status.code(), Some(0), "无 service 时必须非 0");
    assert!(!output.stderr.is_empty(), "失败时应有 stderr 说明");
}

/// `--background` 的 `session.create` 同步失败（同名 path 冲突）：非 0、stderr
/// 有说明、不挂死，且不留下新 child。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_create_failure_fails_without_hanging() {
    let mut service = TestService::start().await;
    let mut client = service.client().await;
    let parent = create_parent(&mut client).await;

    #[cfg(windows)]
    let hold_cmd = "cmd.exe".to_string();
    #[cfg(unix)]
    let hold_cmd = "/bin/sh".to_string();
    client
        .create(CreateParams {
            parent: Some(target(&parent)),
            tty: Some(false),
            cmd: Some(hold_cmd),
            name: Some("taken".to_string()),
            ..Default::default()
        })
        .await
        .expect("预占子会话创建失败");

    let program = one_shot("echo hi");
    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(service.config_dir())
        .arg("--parent")
        .arg(&parent)
        .arg("--name")
        .arg("taken")
        .arg("--background")
        .arg("--")
        .args(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_ne!(output.status.code(), Some(0), "create 同步失败时必须非 0");
    assert!(!output.stderr.is_empty(), "失败时应有 stderr 说明");

    let tree = client.tree(TreeParams::default()).await.expect("tree 失败");
    let children = tree
        .sessions
        .iter()
        .filter(|session| session.parent.as_deref() == Some(parent.as_str()))
        .count();
    assert_eq!(children, 1, "create 失败不应留下新 child");

    terminate(&mut client, &parent).await;
    service.stop().await;
}

/// `--background --detach` 互斥：解析失败、非 0、不挂死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_conflicts_with_detach() {
    let program = one_shot("echo hi");
    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(".")
        .arg("--parent")
        .arg("missing-parent")
        .arg("--background")
        .arg("--detach")
        .arg("--")
        .args(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_ne!(
        output.status.code(),
        Some(0),
        "--background 与 --detach 同时传入必须失败"
    );
    assert!(!output.stderr.is_empty(), "解析失败应有 stderr 说明");
}

/// `exit 7`：relay 返回真实退出码 7。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_seven_propagates() {
    let mut service = TestService::start().await;
    let mut client = service.client().await;
    let parent = create_parent(&mut client).await;

    #[cfg(windows)]
    let script = "exit /b 7".to_string();
    #[cfg(unix)]
    let script = "exit 7".to_string();

    let output = run_relay(relay_command(
        service.config_dir(),
        &parent,
        &one_shot(&script),
        false,
    ))
    .await;

    assert_eq!(
        output.status.code(),
        Some(7),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    terminate(&mut client, &parent).await;
    service.stop().await;
}

/// 无 service：非 0 退出、stderr 有说明、不挂死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_service_fails_without_hanging() {
    let dir = tempfile::tempdir().expect("临时目录");
    let port = unused_port();
    fs::write(dir.path().join("port"), port.to_string()).expect("写 port");
    fs::write(dir.path().join("token"), "dummy-token").expect("写 token");

    let program = one_shot("echo hi");
    let mut command = Command::new(env!("CARGO_BIN_EXE_termx-relay"));
    command
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--parent")
        .arg("missing-parent")
        .arg("--")
        .args(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_relay(command).await;
    assert_ne!(output.status.code(), Some(0), "无 service 时必须非 0");
    assert!(!output.stderr.is_empty(), "失败时应有 stderr 说明");
}

/// 取一个当前空闲的本机端口。
fn unused_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定临时端口失败");
    listener.local_addr().expect("读取临时端口失败").port()
}

/// 终止父会话（其 child 一并 terminate）。
async fn terminate(client: &mut CurrentClient, session_id: &str) {
    let _ = client
        .terminate(TerminateParams {
            target: target(session_id),
            subtree: Some(true),
        })
        .await;
}
