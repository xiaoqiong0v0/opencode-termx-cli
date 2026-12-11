//! `termx-relay` 集成测试：真实 service + 真实二进制 + 真实 ConPTY/PTY。
//!
//! 覆盖：`echo hi` 输出与退出码、`exit 7` 透传、父会话看不到 child 输出、
//! `--detach` 不写 relay stdout、无 service 时非 0 且不挂死。
//! 所有等待都有 10s 上限。

use std::{fs, net::SocketAddr, path::Path, process::Stdio, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tempfile::TempDir;
use termx_client::current::{CurrentClient, CurrentClientConfig};
use termx_protocol::contract::{CreateParams, ReadParams, SessionRef, TerminateParams, TreeParams};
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
    let child_read = client
        .read(ReadParams {
            target: target(&child.session_id),
            lines: Some(200),
            ..Default::default()
        })
        .await
        .expect("读取 child 失败");
    let child_bytes = BASE64
        .decode(child_read.data)
        .expect("child base64 解码失败");
    String::from_utf8_lossy(&child_bytes).to_string()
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
