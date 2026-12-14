//! 受管 runtime 后端适配层：启动 `ResolvedRuntime` 并接入带外 shell 事件通道。
//!
//! 与 [`crate::native_backend`] 的 raw 适配不同，本模块只处理 injected 会话：
//! 启动前打开 [`ShellEventChannel`]，把 `TERMX_EVENT_ENDPOINT` /
//! `TERMX_EVENT_TOKEN` 注入子进程环境；随后按 manifest 的 `bin_path` / `args`
//! 启动 PTY，并强制 `tty=true`。调用方提供的工作目录与环境（除事件变量外）
//! 原样保留。
//!
//! 依赖方向仍是 `core -> proc` / `core -> runtime` / `core -> shell-events`；
//! 本模块不接入 registry、会话状态机或 service。
//!
//! 注意：[`ShellEventChannel::open`] 内部使用 [`tokio::spawn`]，因此
//! [`spawn_managed`] 必须在 tokio 运行时上下文内调用（service 的 async 上下文）。

use std::sync::mpsc::Receiver;

use termx_proc::{BarrierHandle, ProcEvent, PtyConfig, PtySession};
use termx_protocol::shell_events::ShellEvent;
use termx_runtime::ResolvedRuntime;
use termx_shell_events::{
    EVENT_ENDPOINT_ENV, EVENT_TOKEN_ENV, ShellEventAck, ShellEventCancel, ShellEventChannel,
};

use crate::native_backend::{ProcHandle, relay_events};

/// 一次受管 spawn 的产物。
///
/// `cancel` 由调用方长期保存：drop 时关闭事件通道并清理平台端点；`handle`
/// drop 时终止进程树。`pid` / `pgid` 是创建后不变的快照。
pub struct ManagedSpawn {
    /// 统一进程句柄（受管后端恒为 PTY 变体）。
    pub handle: ProcHandle,
    /// 进程事件接收端；由后台转发线程桥接自异步事件通道。
    pub proc_events: Receiver<ProcEvent>,
    /// 带外 shell 事件接收端（`A/B/C/D/O/X/S`）。
    pub shell_events: tokio::sync::mpsc::Receiver<ShellEvent>,
    /// 事件通道取消/清理句柄。
    pub cancel: ShellEventCancel,
    /// `S` 事件的 ack 句柄：service 屏障后回写 `K`。
    pub ack: ShellEventAck,
    /// 根进程 ID。
    pub pid: u32,
    /// 进程组 ID。
    pub pgid: u32,
    /// 输出屏障句柄。
    pub barrier: BarrierHandle,
}

/// 受管 spawn 错误；`Display` 与 `Error` 中英成对。
#[derive(Debug, thiserror::Error)]
pub enum ManagedSpawnError {
    /// 打开事件通道失败（端点绑定/清理目录等 I/O 错误）。
    #[error("打开 shell 事件通道失败 / failed to open shell event channel: {0}")]
    Io(#[from] std::io::Error),
    /// PTY 启动或事件转发线程创建失败。
    #[error("启动受管进程失败 / failed to spawn managed process: {0}")]
    Proc(#[from] termx_proc::ProcError),
}

/// 按 `runtime` 启动受管 PTY 会话，并把 shell 事件通道注入其环境。
///
/// # 参数
/// - `runtime`：已解析的 runtime（`bin_path` 与 manifest `args`）。
/// - `cfg`：调用方配置；`program` / `args` 会被 manifest 覆盖，`cwd` 保留，
///   `env` 在原有覆盖基础上追加事件变量（`None` 时以父环境为基线）。
///
/// 恒以 PTY（`tty=true`）启动。启动成功后返回句柄、同步进程事件、异步 shell
/// 事件、取消句柄、`pid` / `pgid` 与输出屏障。启动失败时事件通道随 `cancel`
/// 一并释放，不遗留端点。
///
/// # 错误
/// 事件通道打开失败返回 [`ManagedSpawnError::Io`]；PTY 启动或事件转发线程
/// 创建失败返回 [`ManagedSpawnError::Proc`]。
pub fn spawn_managed(
    runtime: &ResolvedRuntime,
    mut cfg: PtyConfig,
) -> Result<ManagedSpawn, ManagedSpawnError> {
    let channel = ShellEventChannel::open()?;

    // 保留调用方已有 env；None 时设置 Some 让底层以父环境为基线再覆盖。
    let mut env = cfg.env.take().unwrap_or_default();
    env.insert(EVENT_ENDPOINT_ENV.to_string(), channel.endpoint().to_string());
    env.insert(EVENT_TOKEN_ENV.to_string(), channel.token().to_string());
    cfg.env = Some(env);

    // manifest 的 program/args 覆盖调用方输入；cwd/env 仍按调用方保留。
    cfg.program = runtime.bin_path.to_string_lossy().into_owned();
    cfg.args = runtime.args.clone();

    // 受管后端恒为 PTY；spawn 失败时 channel（含 cancel）随作用域释放。
    let (session, async_events) = PtySession::spawn(cfg)?;
    let barrier = session.barrier_handle();
    let handle = ProcHandle::Pty(session);
    let pid = handle.pid();
    let pgid = handle.pgid();
    let proc_events = relay_events(async_events)?;
    let (shell_events, cancel, ack) = channel.split();

    Ok(ManagedSpawn {
        handle,
        proc_events,
        shell_events,
        cancel,
        ack,
        pid,
        pgid,
        barrier,
    })
}

#[cfg(any(windows, unix))]
#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc::{RecvTimeoutError, Receiver};
    use std::time::{Duration, Instant};

    use termx_proc::{ProcEvent, PtyConfig};
    use termx_runtime::ResolvedRuntime;
    use termx_shell_events::ShellEventChannel;

    use super::spawn_managed;

    /// 单次等待上限：避免任何路径挂死。
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// 终态事件。
    #[derive(Debug, PartialEq, Eq)]
    enum Terminal {
        /// 正常退出码。
        Exited(i32),
        /// 终止信号编号。
        Signaled(i32),
    }

    /// 构造测试用 tokio 运行时（事件通道监听任务需要运行时上下文）。
    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("构建测试 runtime 失败")
    }

    /// 输出 `hi` 后立即退出的 runtime。
    #[cfg(windows)]
    fn echo_runtime() -> ResolvedRuntime {
        let bin = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        ResolvedRuntime {
            id: "termx-test-echo".to_string(),
            bin_path: PathBuf::from(bin),
            args: vec!["/C".to_string(), "echo hi".to_string()],
        }
    }

    #[cfg(unix)]
    fn echo_runtime() -> ResolvedRuntime {
        ResolvedRuntime {
            id: "termx-test-echo".to_string(),
            bin_path: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), "echo hi".to_string()],
        }
    }

    /// 先输出 `hi`、随后阻塞等待输入的 runtime。
    #[cfg(windows)]
    fn waiting_runtime() -> ResolvedRuntime {
        let bin = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        ResolvedRuntime {
            id: "termx-test-wait".to_string(),
            bin_path: PathBuf::from(bin),
            args: vec!["/C".to_string(), "echo hi & pause".to_string()],
        }
    }

    #[cfg(unix)]
    fn waiting_runtime() -> ResolvedRuntime {
        ResolvedRuntime {
            id: "termx-test-wait".to_string(),
            bin_path: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), "echo hi; read x".to_string()],
        }
    }

    /// 回显 `TERMX_EVENT_ENDPOINT` 的 runtime，用于验证环境注入。
    #[cfg(windows)]
    fn endpoint_echo_runtime() -> ResolvedRuntime {
        let bin = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        ResolvedRuntime {
            id: "termx-test-env".to_string(),
            bin_path: PathBuf::from(bin),
            args: vec![
                "/C".to_string(),
                "echo %TERMX_EVENT_ENDPOINT%".to_string(),
            ],
        }
    }

    #[cfg(unix)]
    fn endpoint_echo_runtime() -> ResolvedRuntime {
        ResolvedRuntime {
            id: "termx-test-env".to_string(),
            bin_path: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), "echo \"$TERMX_EVENT_ENDPOINT\"".to_string()],
        }
    }

    /// 消费事件直到终态，返回累计输出与终态。
    fn collect_terminal(events: &Receiver<ProcEvent>, timeout: Duration) -> (Vec<u8>, Terminal) {
        let deadline = Instant::now() + timeout;
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(remaining) {
                Ok(ProcEvent::Output { data, .. }) => output.extend_from_slice(&data),
                Ok(ProcEvent::Exited(code)) => return (output, Terminal::Exited(code)),
                Ok(ProcEvent::Signaled(signal)) => return (output, Terminal::Signaled(signal)),
                Ok(ProcEvent::ShellEvent(_)) => {}
                Err(RecvTimeoutError::Timeout) => {
                    panic!("等待终态超时，已收到输出: {:?}", String::from_utf8_lossy(&output))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("事件通道在终态前关闭，已收到输出: {:?}", String::from_utf8_lossy(&output))
                }
            }
        }
    }

    /// 读取事件直到输出中出现 `marker`（或超时/关闭）。
    fn wait_for_output(events: &Receiver<ProcEvent>, marker: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut text = String::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(remaining) {
                Ok(ProcEvent::Output { data, .. }) => {
                    text.push_str(&String::from_utf8_lossy(&data));
                    if text.contains(marker) {
                        return text;
                    }
                }
                Ok(ProcEvent::Exited(_)) | Ok(ProcEvent::Signaled(_)) => {
                    assert!(text.contains(marker), "进程在输出 {marker:?} 前退出: {text:?}");
                    return text;
                }
                Ok(ProcEvent::ShellEvent(_)) => {}
                Err(RecvTimeoutError::Timeout) => {
                    panic!("等待输出 {marker:?} 超时: {text:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    assert!(text.contains(marker), "事件通道在输出 {marker:?} 前关闭: {text:?}");
                    return text;
                }
            }
        }
    }

    /// 排空事件直到通道关闭；超时即判定事件线程未结束。
    fn drain_until_disconnect(events: &Receiver<ProcEvent>, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(remaining) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => panic!("terminate 后事件线程未结束"),
            }
        }
    }

    #[test]
    fn spawn_managed_runs_manifest_program_and_streams_events() {
        let rt = test_runtime();
        let _guard = rt.enter();
        // 调用方 program/args 应被 manifest 覆盖（给了不存在的程序名）。
        let cfg = PtyConfig {
            program: "definitely-not-a-real-program".to_string(),
            args: vec!["--ignored".to_string()],
            ..PtyConfig::default()
        };
        let spawn = spawn_managed(&echo_runtime(), cfg).expect("spawn_managed 应成功");
        assert!(spawn.pid > 0, "pid 应为正数");
        assert!(spawn.pgid > 0, "pgid 应为正数");

        let (output, terminal) = collect_terminal(&spawn.proc_events, TEST_TIMEOUT);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("hi"), "受管输出缺少 hi: {text:?}");
        assert_eq!(terminal, Terminal::Exited(0), "退出码应为 0");
    }

    #[test]
    fn spawn_managed_injects_event_channel_env() {
        let rt = test_runtime();
        let _guard = rt.enter();
        let spawn = spawn_managed(&endpoint_echo_runtime(), PtyConfig::default())
            .expect("spawn_managed 应成功");
        let (output, terminal) = collect_terminal(&spawn.proc_events, TEST_TIMEOUT);
        let text = String::from_utf8_lossy(&output);
        let prefix = if cfg!(windows) { "pipe:" } else { "unix:" };
        assert!(
            text.contains(prefix),
            "子进程环境缺少 {prefix} endpoint: {text:?}"
        );
        assert!(matches!(terminal, Terminal::Exited(_)), "应以退出码结束");
    }

    #[test]
    fn spawn_managed_terminates_waiting_process() {
        let rt = test_runtime();
        let _guard = rt.enter();
        let mut spawn =
            spawn_managed(&waiting_runtime(), PtyConfig::default()).expect("spawn_managed 应成功");

        let text = wait_for_output(&spawn.proc_events, "hi", TEST_TIMEOUT);
        assert!(text.contains("hi"), "受管输出缺少 hi: {text:?}");

        spawn.handle.terminate().expect("terminate 应成功");
        // terminate 后转发线程应在限定时间内收到通道关闭，证明进程被回收。
        drain_until_disconnect(&spawn.proc_events, TEST_TIMEOUT);
        // 取消句柄 drop 不得 panic。
        drop(spawn.cancel);
    }

    #[test]
    fn shell_event_channel_opens_and_cancel_drop_is_safe() {
        let rt = test_runtime();
        let _guard = rt.enter();
        let channel = ShellEventChannel::open().expect("打开事件通道应成功");
        assert!(!channel.endpoint().is_empty(), "endpoint 不应为空");
        assert!(!channel.token().is_empty(), "token 不应为空");
        let (_rx, cancel, _ack) = channel.split();
        drop(cancel);
    }
}
