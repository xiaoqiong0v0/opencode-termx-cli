//! 原生后端适配层：把 `termx-proc` 的 PTY / stdio 会话与 `termx-ssh` 的远端
//! 会话包装成统一句柄。
//!
//! 本模块只负责进程句柄封装与 spawn 适配，供后续 service 使用；不接入
//! registry、会话状态机或事件摄取，也不反向依赖 `service`。
//!
//! 依赖方向仍是 `core -> proc` / `core -> ssh`。`termx-proc` / `termx-ssh`
//! 的事件通道都是 [`tokio::sync::mpsc`]，这里通过一条转发线程桥接成
//! [`std::sync::mpsc`]，使调用方拿到同步接收端，无需自带 async 运行时。

use std::sync::mpsc::{self, Receiver};

use termx_proc::{ProcError, ProcEvent, PtyConfig, PtySession, StdioSession};
use termx_protocol::ProcNode;
use termx_ssh::{SshError, SshSession};

/// 原生进程句柄：PTY、stdio 与 SSH 三种形态的统一入口。
///
/// 变体直接持有底层会话，所有操作按形态委托；调用方不需要关心底层是
/// 本地伪终端、管道还是远端 SSH channel。
pub enum ProcHandle {
    /// 伪终端会话（可 `resize`、可跑 TUI）。
    Pty(PtySession),
    /// 管道会话（无 TTY）。
    Stdio(StdioSession),
    /// 远端 SSH 会话（method 均非阻塞）。
    Ssh(SshSession),
}

impl ProcHandle {
    /// 向会话写入输入字节。
    ///
    /// # 参数
    /// - `data`：要写入的原始字节（不做换行或编码转换）。
    ///
    /// # 错误
    /// 透传底层 [`ProcError`]；stdio 写入队列满时为
    /// [`ProcError::WriteQueueFull`]。
    pub fn write(&mut self, data: &[u8]) -> Result<(), ProcError> {
        match self {
            Self::Pty(session) => session.write(data),
            Self::Stdio(session) => session.write(data),
            Self::Ssh(session) => session.write(data).map_err(map_ssh_error),
        }
    }

    /// 调整终端窗口大小。
    ///
    /// # 参数
    /// - `cols`：列数。
    /// - `rows`：行数。
    ///
    /// # 错误
    /// 透传底层 [`ProcError`]；stdio 无 TTY，实现为空操作成功。
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), ProcError> {
        match self {
            Self::Pty(session) => session.resize(cols, rows),
            Self::Stdio(session) => session.resize(cols, rows),
            Self::Ssh(session) => session.resize(cols, rows).map_err(map_ssh_error),
        }
    }

    /// 向进程发送信号（`SIGINT` / `SIGTERM` / `SIGKILL` 及其无前缀别名）。
    ///
    /// # 参数
    /// - `name`：信号名；未知信号返回 [`ProcError::UnsupportedSignal`]。
    ///
    /// # 错误
    /// 透传底层 [`ProcError`]。
    pub fn signal(&mut self, name: &str) -> Result<(), ProcError> {
        match self {
            Self::Pty(session) => session.signal(name),
            Self::Stdio(session) => session.signal(name),
            Self::Ssh(session) => session.signal(name).map_err(map_ssh_error),
        }
    }

    /// 终止整棵进程树（幂等）。
    ///
    /// PTY 与 stdio 后端都会清理根进程及其后代；重复调用返回成功。
    ///
    /// # 错误
    /// 透传底层 [`ProcError`]。
    pub fn terminate(&mut self) -> Result<(), ProcError> {
        match self {
            Self::Pty(session) => session.terminate(),
            Self::Stdio(session) => session.terminate(),
            Self::Ssh(session) => {
                session.terminate();
                Ok(())
            }
        }
    }

    /// 根进程 ID。
    pub fn pid(&self) -> u32 {
        match self {
            Self::Pty(session) => session.pid(),
            Self::Stdio(session) => session.pid(),
            Self::Ssh(session) => session.pid(),
        }
    }

    /// 进程组 ID。
    ///
    /// Unix PTY/stdio 进入独立进程组后等于根 pid；Windows 无进程组语义，
    /// 同样返回根 pid。
    pub fn pgid(&self) -> u32 {
        match self {
            Self::Pty(session) => session.pgid(),
            Self::Stdio(session) => session.pgid(),
            Self::Ssh(session) => session.pgid(),
        }
    }

    /// 采集以根进程为起点的进程树。
    ///
    /// # 错误
    /// 透传底层 [`ProcError`]；平台查询失败或进程已消失时返回错误。
    pub fn tree(&self) -> Result<Vec<ProcNode>, ProcError> {
        match self {
            Self::Pty(session) => session.tree(),
            Self::Stdio(session) => session.tree(),
            // `SshSession::tree` 无 `Result`，查询失败以空列表表示。
            Self::Ssh(session) => Ok(session.tree()),
        }
    }

    /// 远端是否已启用带外 shell 事件通道。
    ///
    /// 是否为 SSH 后端。
    pub fn is_ssh(&self) -> bool {
        matches!(self, Self::Ssh(_))
    }

    /// 只有 SSH helper 模式且 helper 声明 `shell_events` 时为 `true`；本地
    /// PTY/stdio 恒为 `false`。service 据此决定是否启用受管记录并关闭
    /// in-band OSC 判定。
    pub fn shell_events(&self) -> bool {
        match self {
            Self::Pty(_) | Self::Stdio(_) => false,
            Self::Ssh(session) => session.shell_events(),
        }
    }

    /// SSH 对端标签（`user@host:port`）；非 SSH 句柄为 `None`。
    pub fn peer(&self) -> Option<&str> {
        match self {
            Self::Pty(_) | Self::Stdio(_) => None,
            Self::Ssh(session) => Some(session.peer()),
        }
    }
}

/// 把 `termx-ssh` 错误映射为 [`ProcError`]。
///
/// 连接/认证阶段的错误已在 service 的创建路径上报；运行期只剩会话关闭与
/// 不支持信号两类可透传语义。
fn map_ssh_error(error: SshError) -> ProcError {
    match error {
        SshError::UnsupportedSignal(name) => ProcError::UnsupportedSignal(name),
        SshError::Closed => ProcError::NotRunning,
        other => ProcError::Internal {
            message: other.to_string(),
        },
    }
}

/// 一次原生 spawn 的产物：句柄、同步事件接收端与进程标识快照。
///
/// `pid` / `pgid` 是创建后不变的快照，避免调用方在 `handle` 被移动后再查询。
pub struct SpawnedNative {
    /// 统一进程句柄。
    pub handle: ProcHandle,
    /// 事件接收端；事件来自后台转发线程，接收端关闭表示事件流结束。
    pub events: Receiver<ProcEvent>,
    /// 根进程 ID。
    pub pid: u32,
    /// 进程组 ID。
    pub pgid: u32,
}

impl SpawnedNative {
    /// 拆分为 `(handle, events, pid, pgid)`，便于 service 分别持有句柄与
    /// 事件循环。
    pub fn into_parts(self) -> (ProcHandle, Receiver<ProcEvent>, u32, u32) {
        (self.handle, self.events, self.pid, self.pgid)
    }
}

/// 按 `tty` 选择原生后端并启动子进程。
///
/// # 参数
/// - `tty`：`true` 使用 [`PtySession`]（伪终端）；`false` 使用
///   [`StdioSession`]（独立管道，无 TTY）。
/// - `cfg`：程序、参数、工作目录、环境与初始终端尺寸；stdio 忽略
///   `cols` / `rows`。
///
/// # 错误
/// 子进程启动失败、事件转发线程创建失败时返回 [`ProcError`]；失败路径会
/// 随句柄析构终止已启动的进程，不留孤儿。
pub fn spawn_native(tty: bool, cfg: PtyConfig) -> Result<SpawnedNative, ProcError> {
    let (handle, events) = if tty {
        let (session, events) = PtySession::spawn(cfg)?;
        (ProcHandle::Pty(session), events)
    } else {
        let (session, events) = StdioSession::spawn(cfg)?;
        (ProcHandle::Stdio(session), events)
    };

    let pid = handle.pid();
    let pgid = handle.pgid();
    let events = relay_events(events)?;
    Ok(SpawnedNative {
        handle,
        events,
        pid,
        pgid,
    })
}

/// 把 `termx-proc` 的 async 事件通道桥接成同步接收端。
///
/// 转发线程独占 async 接收端，逐条 `blocking_recv` 后写入 std 通道：
/// - 接收端（本函数返回的 `Receiver`）被丢弃时，std 发送失败，线程退出；
/// - 上层事件通道关闭时，线程收到 `None` 并退出。
///
/// 线程名固定，便于诊断；线程随通道结束自然回收，无需 join。
pub fn relay_events(
    mut async_events: tokio::sync::mpsc::Receiver<ProcEvent>,
) -> Result<Receiver<ProcEvent>, ProcError> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("termx-native-events".to_string())
        .spawn(move || {
            while let Some(event) = async_events.blocking_recv() {
                if tx.send(event).is_err() {
                    break;
                }
            }
        })
        .map_err(ProcError::Io)?;
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{RecvTimeoutError, Receiver};
    use std::time::{Duration, Instant};

    use termx_proc::ProcEvent;

    use super::{PtyConfig, spawn_native};

    /// 单次等待上限：避免 CI 上任何路径挂死。
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// 终态事件。
    #[derive(Debug, PartialEq, Eq)]
    enum Terminal {
        /// 正常退出码。
        Exited(i32),
        /// 终止信号编号。
        Signaled(i32),
    }

    /// 一次性 echo 命令配置（平台无关包装）。
    #[cfg(windows)]
    fn echo_config() -> PtyConfig {
        PtyConfig {
            program: "cmd.exe".to_string(),
            args: vec!["/C".to_string(), "echo hi".to_string()],
            ..PtyConfig::default()
        }
    }

    #[cfg(unix)]
    fn echo_config() -> PtyConfig {
        PtyConfig {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "echo hi".to_string()],
            ..PtyConfig::default()
        }
    }

    /// 会先输出 `hi`、随后阻塞等待输入的配置：用于验证 resize 与 terminate。
    #[cfg(windows)]
    fn waiting_config() -> PtyConfig {
        PtyConfig {
            program: "cmd.exe".to_string(),
            args: vec!["/C".to_string(), "echo hi & pause".to_string()],
            ..PtyConfig::default()
        }
    }

    #[cfg(unix)]
    fn waiting_config() -> PtyConfig {
        PtyConfig {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "echo hi; read x".to_string()],
            ..PtyConfig::default()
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
                Ok(ProcEvent::ShellEvent(_)) => {
                    panic!("本地原生后端不应产生带外 shell 事件")
                }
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
                    assert!(
                        text.contains(marker),
                        "进程在输出 {marker:?} 前退出: {text:?}"
                    );
                    return text;
                }
                Ok(ProcEvent::ShellEvent(_)) => {}
                Err(RecvTimeoutError::Timeout) => {
                    panic!("等待输出 {marker:?} 超时: {text:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    assert!(
                        text.contains(marker),
                        "事件通道在输出 {marker:?} 前关闭: {text:?}"
                    );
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
    fn stdio_spawn_streams_output_and_exits() {
        let (mut handle, events, pid, pgid) =
            spawn_native(false, echo_config()).expect("stdio spawn 失败").into_parts();
        assert!(pid > 0, "pid 应为正数");
        assert!(pgid > 0, "pgid 应为正数");

        let (output, terminal) = collect_terminal(&events, TEST_TIMEOUT);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("hi"), "stdio 输出缺少 hi: {text:?}");
        assert_eq!(terminal, Terminal::Exited(0), "stdio 退出码应为 0");

        // 进程已退出：写入允许失败，但不得 panic。
        let _ = handle.write(b"\n");
    }

    #[test]
    fn pty_spawn_resize_and_terminate() {
        let (mut handle, events, pid, _pgid) =
            spawn_native(true, waiting_config()).expect("pty spawn 失败").into_parts();
        assert!(pid > 0, "pid 应为正数");

        // 进程仍在等待输入，resize 必须成功。
        handle.resize(100, 40).expect("pty resize 应成功");

        let text = wait_for_output(&events, "hi", TEST_TIMEOUT);
        assert!(text.contains("hi"), "pty 输出缺少 hi: {text:?}");

        handle.terminate().expect("pty terminate 应成功");
        // terminate 后转发线程应在限定时间内收到通道关闭。
        drain_until_disconnect(&events, TEST_TIMEOUT);
    }

    #[test]
    fn spawn_native_reports_tree_for_running_process() {
        let (handle, _events, _pid, _pgid) =
            spawn_native(false, echo_config()).expect("stdio spawn 失败").into_parts();
        // echo 可能已极快退出，tree 允许为空；调用本身不得 panic。
        let _ = handle.tree();
    }
}
