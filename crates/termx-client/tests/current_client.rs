//! M1-S6a 集成测试：`CurrentClient`（TCP + 一行 JSON，`termx/1`）。
//!
//! 覆盖 `hello` 成功 / 错误 token、`session.create`（stdio）→ tree/status →
//! claim → send → read、以及 `session.run` 返回真实退出码。所有等待都有 5s
//! 上限，避免 CI 挂死。

use std::{fs, net::SocketAddr, time::Duration};

use tempfile::TempDir;
use termx_client::current::{CurrentClient, CurrentClientConfig, CurrentClientError};
use termx_protocol::contract::{
    ClaimParams, CreateParams, ErrorCode, ReadParams, RunParams, SendParams, SessionRef,
    SessionState, StatusParams, TerminateParams, TreeParams, PROTOCOL_VERSION,
};
use termx_service::{CurrentService, CurrentServiceError, ServiceConfig, TOKEN_FILE_NAME};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};

/// 单次操作等待上限。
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

/// 以 `path` 定位会话。
fn target(path: &str) -> SessionRef {
    SessionRef {
        session_id: None,
        path: Some(path.to_string()),
    }
}

/// 平台相关的「输出 hi 后等待一行输入」的 stdio 创建参数。
fn interactive_create(name: &str) -> CreateParams {
    #[cfg(windows)]
    {
        CreateParams {
            tty: Some(false),
            cmd: Some("cmd.exe".to_string()),
            args: Some(vec![
                "/V:ON".to_string(),
                "/C".to_string(),
                "echo hi& set /p X=& echo got:!X!".to_string(),
            ]),
            name: Some(name.to_string()),
            ..Default::default()
        }
    }
    #[cfg(unix)]
    {
        CreateParams {
            tty: Some(false),
            cmd: Some("/bin/sh".to_string()),
            args: Some(vec![
                "-c".to_string(),
                "echo hi; read line; echo got:$line".to_string(),
            ]),
            name: Some(name.to_string()),
            ..Default::default()
        }
    }
}

/// 平台命令：以给定退出码结束。
fn exit_run(code: i32) -> RunParams {
    #[cfg(windows)]
    {
        RunParams {
            cmd: "cmd.exe".to_string(),
            args: Some(vec!["/C".to_string(), format!("exit /b {code}")]),
            ..Default::default()
        }
    }
    #[cfg(unix)]
    {
        RunParams {
            cmd: "sh".to_string(),
            args: Some(vec!["-c".to_string(), format!("exit {code}")]),
            ..Default::default()
        }
    }
}

/// 成功握手并暴露协议标识；错误 token 映射为握手错误。
#[tokio::test]
async fn hello_reports_protocol_and_rejects_bad_token() {
    let mut service = TestService::start().await;
    let port = service.addr.port();
    let token = service.token.clone();

    timeout(WAIT, async {
        let client = CurrentClient::connect(CurrentClientConfig::new(port, token.clone()))
            .await
            .expect("hello 应成功");
        assert_eq!(client.hello().proto, PROTOCOL_VERSION);

        let error = match CurrentClient::connect(CurrentClientConfig::new(port, "wrong-token")).await
        {
            Ok(_) => panic!("错误 token 应失败"),
            Err(error) => error,
        };
        assert!(
            matches!(error, CurrentClientError::Handshake { .. }),
            "错误 token 应为握手错误: {error:?}"
        );
        assert_eq!(error.code(), Some(ErrorCode::AuthFailed));
    })
    .await
    .expect("测试应在 5s 内完成");

    service.stop().await;
}

/// 创建 stdio 会话 → tree/status → claim → send → read → terminate。
#[tokio::test]
async fn create_claim_send_read_and_tree() {
    let mut service = TestService::start().await;
    let port = service.addr.port();
    let token = service.token.clone();

    timeout(WAIT, async {
        let mut client = CurrentClient::connect(CurrentClientConfig::new(port, token))
            .await
            .expect("连接服务");

        let created = client
            .create(interactive_create("io"))
            .await
            .expect("session.create 应成功");
        let path = created.session.path.clone();

        let tree = client
            .tree(TreeParams::default())
            .await
            .expect("session.tree 应成功");
        assert!(
            tree.sessions.iter().any(|session| session.path == path),
            "tree 缺少新建会话"
        );

        let status = client
            .status(StatusParams {
                target: target(&path),
            })
            .await
            .expect("session.status 应成功");
        assert_eq!(status.state, SessionState::Running);

        client
            .claim(ClaimParams {
                target: target(&path),
                force: None,
            })
            .await
            .expect("session.claim 应成功");

        client
            .send(SendParams {
                target: target(&path),
                data: None,
                text: Some("ping".to_string()),
                enter: Some(true),
            })
            .await
            .expect("session.send 应成功");

        let deadline = tokio::time::Instant::now() + WAIT;
        let mut text = String::new();
        while tokio::time::Instant::now() < deadline {
            let read = client
                .read(ReadParams {
                    target: target(&path),
                    lines: Some(50),
                    text: Some(true),
                    ..Default::default()
                })
                .await
                .expect("session.read 应成功");
            text = read.data;
            if text.contains("hi") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(text.contains("hi"), "read 输出缺少 hi: {text:?}");

        client
            .terminate(TerminateParams {
                target: target(&path),
                subtree: None,
            })
            .await
            .expect("session.terminate 应成功");
    })
    .await
    .expect("测试应在 5s 内完成");

    service.stop().await;
}

/// `session.run` 返回真实退出码。
#[tokio::test]
async fn run_returns_real_exit_code() {
    let mut service = TestService::start().await;
    let port = service.addr.port();
    let token = service.token.clone();

    timeout(WAIT, async {
        let mut client = CurrentClient::connect(CurrentClientConfig::new(port, token))
            .await
            .expect("连接服务");
        let result = client.run(exit_run(7)).await.expect("session.run 应成功");
        assert_eq!(result.exit_code, Some(7));
        assert!(!result.timed_out, "不应超时: {result:?}");
    })
    .await
    .expect("测试应在 5s 内完成");

    service.stop().await;
}
