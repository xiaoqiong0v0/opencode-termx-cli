//! M1-S6b 集成测试：新 `termx` CLI + 当前 `termx-service`。
//!
//! 优先启动 `termx-service` 二进制（`CurrentService`）；缺失时在测试进程内
//! 启动同一 `CurrentService`，避免依赖跨包 `CARGO_BIN_EXE`。每个 CLI 调用与
//! 每个测试都有 5s 上限，平台命令按 `cfg!(windows)` 选择。

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command as StdCommand, Stdio},
    time::Duration,
};

use tempfile::TempDir;
use termx_service::{CurrentService, CurrentServiceError, ServiceConfig};
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

/// 单个 CLI 子进程 / 单个测试的等待上限。
const WAIT: Duration = Duration::from_secs(5);
/// 关闭 in-process service 的等待上限。
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
/// service 二进制文件名。
const SERVICE_BIN_NAME: &str = if cfg!(windows) {
    "termx-service.exe"
} else {
    "termx-service"
};

/// CLI 子进程输出。
struct CliOutput {
    /// 退出码；被信号终止时为 `None`。
    code: Option<i32>,
    /// 原始 stdout。
    stdout: Vec<u8>,
    /// 原始 stderr。
    stderr: Vec<u8>,
}

impl CliOutput {
    /// stdout 的 UTF-8 显示。
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// stderr 的 UTF-8 显示。
    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// 测试服务守卫。
struct TestService {
    /// 临时配置目录；Drop 时删除。
    _temp: TempDir,
    /// 传给 CLI 的配置目录。
    config_dir: PathBuf,
    backend: Backend,
}

/// 服务承载方式。
enum Backend {
    /// 外部 service 二进制。
    Process(Option<Child>),
    /// 进程内 `CurrentService`。
    InProcess {
        shutdown: Option<oneshot::Sender<()>>,
        handle: Option<JoinHandle<Result<(), CurrentServiceError>>>,
    },
}

impl TestService {
    /// 启动当前 service，并等待 port/token 就绪。
    async fn start() -> Self {
        let temp = tempfile::tempdir().expect("创建临时配置目录失败");
        let config_dir = temp.path().to_path_buf();

        if let Some(bin) = service_bin() {
            match StdCommand::new(&bin)
                .arg("--config-dir")
                .arg(&config_dir)
                .env_remove("TERMX_TOKEN")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => match wait_ready(&config_dir, Some(&mut child)).await {
                    Ok(()) => {
                        return Self {
                            _temp: temp,
                            config_dir,
                            backend: Backend::Process(Some(child)),
                        };
                    }
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("service 二进制未就绪: {error}");
                    }
                },
                Err(error) => {
                    eprintln!("启动 service 二进制失败，回退进程内 : {error}");
                }
            }
        }

        start_in_process(temp, config_dir).await
    }

    /// 优雅停机。
    async fn shutdown(&mut self) {
        match &mut self.backend {
            Backend::Process(slot) => {
                if let Some(mut child) = slot.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            Backend::InProcess { shutdown, handle } => {
                if let Some(sender) = shutdown.take() {
                    let _ = sender.send(());
                }
                if let Some(handle) = handle.take() {
                    let _ = timeout(SHUTDOWN_WAIT, handle).await;
                }
            }
        }
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        match &mut self.backend {
            Backend::Process(slot) => {
                if let Some(mut child) = slot.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            Backend::InProcess { shutdown, handle } => {
                if let Some(sender) = shutdown.take() {
                    let _ = sender.send(());
                }
                if let Some(handle) = handle.take() {
                    handle.abort();
                }
            }
        }
    }
}

/// 在测试进程内启动 `CurrentService`。
async fn start_in_process(temp: TempDir, config_dir: PathBuf) -> TestService {
    let config = ServiceConfig::new(config_dir.clone()).with_token_file(config_dir.join("token"));
    let service = CurrentService::bind(config)
        .await
        .expect("进程内 CurrentService 绑定失败");
    let (shutdown, receiver) = oneshot::channel();
    let handle = tokio::spawn(service.run_until(async move {
        let _ = receiver.await;
    }));
    TestService {
        _temp: temp,
        config_dir,
        backend: Backend::InProcess {
            shutdown: Some(shutdown),
            handle: Some(handle),
        },
    }
}

/// 找到 service 二进制：编译期 env，其次与测试可执行文件同目录。
fn service_bin() -> Option<PathBuf> {
    if let Some(path) = option_env!("CARGO_BIN_EXE_termx-service") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let current = std::env::current_exe().ok()?;
    let target_dir = current.parent()?.parent()?;
    let candidate = target_dir.join(SERVICE_BIN_NAME);
    candidate.is_file().then_some(candidate)
}

/// 等待 port/token 文件出现并有效。
async fn wait_ready(config_dir: &Path, mut child: Option<&mut Child>) -> Result<(), String> {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(child) = child.as_deref_mut() {
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                return Err(format!("service 提前退出: {status}"));
            }
        }
        if port_ready(config_dir) && token_ready(config_dir) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("等待 {} 超时", config_dir.join("port").display()));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// 端口文件存在且为有效非零端口。
fn port_ready(config_dir: &Path) -> bool {
    fs::read_to_string(config_dir.join("port"))
        .ok()
        .and_then(|text| text.trim().parse::<u16>().ok())
        .is_some_and(|port| port > 0)
}

/// token 文件存在且非空。
fn token_ready(config_dir: &Path) -> bool {
    fs::read_to_string(config_dir.join("token")).is_ok_and(|text| !text.trim().is_empty())
}

/// 运行 `termx` 子进程；显式传入 `--config-dir`，并清理 token 环境变量。
async fn run_termx(config_dir: &Path, args: &[&str]) -> CliOutput {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_termx"));
    command
        .arg("--config-dir")
        .arg(config_dir)
        .args(args)
        .env_remove("TERMX_CONFIG_DIR")
        .env_remove("TERMX_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = command.spawn().expect("启动 termx 失败");
    let output = timeout(WAIT, child.wait_with_output())
        .await
        .expect("termx 执行超时")
        .expect("等待 termx 失败");
    CliOutput {
        code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

/// 平台相关的「输出 hi 后等待一行输入」命令（保持会话 running）。
fn interactive_command() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            "--",
            "cmd.exe",
            "/V:ON",
            "/C",
            "echo hi& set /p X=& echo got:!X!",
        ]
    }
    #[cfg(unix)]
    {
        &["--", "/bin/sh", "-c", "echo hi; read line; echo got:$line"]
    }
}

/// 创建名为 `echo` 的交互会话参数。
fn local_args() -> Vec<&'static str> {
    let mut args = vec!["local", "--name", "echo", "--no-tty"];
    args.extend_from_slice(interactive_command());
    args
}

/// 轮询 `read` 直到出现目标文本或短暂超时。
async fn wait_for_read(config_dir: &Path, args: &[&str], needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut last;
    loop {
        let output = run_termx(config_dir, args).await;
        last = output.stdout_text();
        if output.code == Some(0) && last.contains(needle) {
            return last;
        }
        if Instant::now() >= deadline {
            return last;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// `local` 输出包含 session_id/path；`list --tree` 与 `read` 可见该会话。
#[tokio::test]
async fn local_list_read_round_trip() {
    timeout(WAIT, async {
        let mut service = TestService::start().await;

        let created = run_termx(&service.config_dir, &local_args()).await;
        assert_eq!(created.code, Some(0), "stderr={}", created.stderr_text());
        let text = created.stdout_text();
        assert!(
            text.contains("session_id:"),
            "输出缺少 session_id: {text:?}"
        );
        assert!(text.contains("path: echo"), "输出缺少 path: {text:?}");

        let list = run_termx(&service.config_dir, &["list", "--tree"]).await;
        assert_eq!(list.code, Some(0), "stderr={}", list.stderr_text());
        assert!(
            list.stdout_text().contains("echo"),
            "list={}",
            list.stdout_text()
        );

        let read = wait_for_read(
            &service.config_dir,
            &["read", "-s", "echo", "-n", "10"],
            "hi",
        )
        .await;
        assert!(read.contains("hi"), "read={read:?}");

        service.shutdown().await;
    })
    .await
    .expect("测试应在 5s 内完成");
}

/// `claim` + `send` + `status --json` 基本链路。
#[tokio::test]
async fn claim_send_status_round_trip() {
    timeout(WAIT, async {
        let mut service = TestService::start().await;

        let created = run_termx(&service.config_dir, &local_args()).await;
        assert_eq!(created.code, Some(0), "stderr={}", created.stderr_text());
        // 等待进程进入 running 并让连接清理释放可能持有的 lease。
        sleep(Duration::from_millis(100)).await;

        let claim = run_termx(&service.config_dir, &["claim", "-s", "echo"]).await;
        assert_eq!(claim.code, Some(0), "stderr={}", claim.stderr_text());
        sleep(Duration::from_millis(100)).await;

        let mut send = run_termx(
            &service.config_dir,
            &["send", "-s", "echo", "abc", "--enter"],
        )
        .await;
        for _ in 0..20 {
            if send.code == Some(0) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
            send = run_termx(
                &service.config_dir,
                &["send", "-s", "echo", "abc", "--enter"],
            )
            .await;
        }
        assert_eq!(send.code, Some(0), "stderr={}", send.stderr_text());

        let status = run_termx(&service.config_dir, &["status", "-s", "echo", "--json"]).await;
        assert_eq!(status.code, Some(0), "stderr={}", status.stderr_text());
        let value: serde_json::Value =
            serde_json::from_slice(&status.stdout).expect("status stdout 不是 JSON");
        assert_eq!(value["path"], "echo");
        assert!(value["session_id"].as_str().is_some());

        service.shutdown().await;
    })
    .await
    .expect("测试应在 5s 内完成");
}

/// `run` 透传真实退出码；`--timeout 0` 为用法错误（退出 2）。
#[tokio::test]
async fn run_exit_code_and_timeout() {
    timeout(WAIT, async {
        let mut service = TestService::start().await;

        let (command, expected) = if cfg!(windows) {
            ("cmd.exe /C exit /b 7", 7)
        } else {
            ("false", 1)
        };
        let run = run_termx(&service.config_dir, &["run", command]).await;
        assert_eq!(
            run.code,
            Some(expected),
            "stdout={} stderr={}",
            run.stdout_text(),
            run.stderr_text()
        );

        let invalid = run_termx(&service.config_dir, &["run", command, "--timeout", "0"]).await;
        assert_eq!(invalid.code, Some(2), "stderr={}", invalid.stderr_text());
        assert!(
            invalid.stderr_text().to_lowercase().contains("timeout"),
            "stderr={}",
            invalid.stderr_text()
        );

        service.shutdown().await;
    })
    .await
    .expect("测试应在 5s 内完成");
}
