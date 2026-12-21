//! shell 带外事件（prompt / command 生命周期）的共享类型。
//!
//! 这些类型同时供本地事件通道（named pipe / Unix domain socket）、远端
//! helper 转发与 service 的 transcript 判定使用；本模块不依赖 OS。

use serde::{Deserialize, Serialize};

/// shell 事件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellEventKind {
    /// prompt 开始（`A`）：`command` 可选携带本次 prompt 文本，`pty_writers` 可携带写 prompt 前的探测结果。
    PromptStart,
    /// prompt 结束（`B`）：`command` 可选携带 `A..B` 窗口内 host-owned 写入文本，`pty_writers` 为窗口探测结果。
    PromptEnd,
    /// 命令开始（`C`）：`command` 为实际执行的完整命令文本，`pty_writers` 为帧前探测结果。
    CommandStart,
    /// 命令结束（`D`）：`pty_writers` 为帧前探测结果。
    CommandEnd,
    /// 命令输出（`O`）：`data` 为 base64 编码的 UTF-8 文本。
    CommandOutput,
    /// 命令取消（`X`）：多行输入未执行，撤销 `terminal.send` 留下的 pending 记录。
    CommandAbort,
    /// 同步请求（`S`）：host 在 `A` 后与 `C`/`D` 前的带外屏障，`id` 为单会话内唯一的同步 id。
    Sync,
    /// 同步确认（`K`）：service 在屏障与应用完成后回写，`code` 0 成功、1 失败。
    SyncAck,
    /// 输入行开始读取（`I`）：之后的 PTY 回显不属于后台输出。
    InputStart,
}

impl ShellEventKind {
    /// 线上单字母事件名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PromptStart => "A",
            Self::PromptEnd => "B",
            Self::CommandStart => "C",
            Self::CommandEnd => "D",
            Self::CommandOutput => "O",
            Self::CommandAbort => "X",
            Self::Sync => "S",
            Self::SyncAck => "K",
            Self::InputStart => "I",
        }
    }

    /// 解析单字母事件名；未知事件返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "A" => Some(Self::PromptStart),
            "B" => Some(Self::PromptEnd),
            "C" => Some(Self::CommandStart),
            "D" => Some(Self::CommandEnd),
            "O" => Some(Self::CommandOutput),
            "X" => Some(Self::CommandAbort),
            "S" => Some(Self::Sync),
            "K" => Some(Self::SyncAck),
            "I" => Some(Self::InputStart),
            _ => None,
        }
    }
}

/// `A`/`B`/`C`/`D` 的 console 写者探测结果（OS 事实，不靠文本/prompt 猜测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PtyWriters {
    /// 当前 console 上除 host 自身外没有其它进程。
    Clean,
    /// 当前 console 上存在除 host 自身外的其它进程（后台写者）。
    Residual,
    /// 无法探测或平台不支持（显式降级，不得视为 clean）。
    Unknown,
}

impl PtyWriters {
    /// 线上小写取值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Residual => "residual",
            Self::Unknown => "unknown",
        }
    }

    /// 解析线上取值；未知值返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "clean" => Some(Self::Clean),
            "residual" => Some(Self::Residual),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// 一条 shell 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEvent {
    /// 事件类型。
    pub kind: ShellEventKind,
    /// `A`/`B`/`C`/`D` 由 host 上报的当前 console 写者探测结果；其他事件为 `None`。
    ///
    /// `None` 表示对端未提供该字段；`B`/`C`/`D` 缺失按 [`PtyWriters::Unknown`] 显式降级（`A` 的旧 host 缺失不告警）。
    pub pty_writers: Option<PtyWriters>,
    /// `D` 的退出码；`K` 的 0/1 同步结果；其他事件为 `None`。
    pub code: Option<i32>,
    /// `C`/`D` 的 command-id、`S`/`K` 的同步 id；其他事件为 `None`。
    pub id: Option<String>,
    /// `A` 可选的本次 prompt 文本；`B` 可选的 `A..B` host-owned 写入文本；
    /// `C` 实际执行的完整命令文本；其他事件为 `None`。
    /// 旧探针不填 `A` prompt/`B` host 文本；均通过 `Option` 区分缺省与空文本。
    pub command: Option<String>,
    /// `C` 命令开始的 Unix 毫秒时间戳（UTC）；旧探针不填。
    pub started_at_ms: Option<i64>,
    /// `D` 命令结束的 Unix 毫秒时间戳（UTC）；旧探针不填。
    pub ended_at_ms: Option<i64>,
    /// `O` 命令输出的 base64 编码 UTF-8 文本；其他事件为 `None`。
    ///
    /// 使用 base64 是为了避免 JSON 转义、换行与二进制/非 UTF-8 边界问题；
    /// 单帧输出由宿主按 UTF-8 字符边界分片，service 按到达顺序拼接。
    pub data: Option<String>,
    /// `D` 表示该命令有 `O` 帧因事件队列满/关闭被丢弃；其他事件为 `false`。
    ///
    /// 只用于把 transcript 标记为 `incomplete`，不伪造退出码、不改变结束状态。
    pub dropped: bool,
    /// `O` 表示该帧是 host 交互 Prompt 写入（如 `Read-Host` 提示）；其他事件为 `false`。
    ///
    /// host 是唯一知道“这是交互 Prompt 写入”的一方；提示文本仍属于命令可见输出。
    pub interactive: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 事件名与解析必须一一对应。
    #[test]
    fn kind_names_round_trip() {
        for kind in [
            ShellEventKind::PromptStart,
            ShellEventKind::PromptEnd,
            ShellEventKind::CommandStart,
            ShellEventKind::CommandEnd,
            ShellEventKind::CommandOutput,
            ShellEventKind::CommandAbort,
            ShellEventKind::Sync,
            ShellEventKind::SyncAck,
            ShellEventKind::InputStart,
        ] {
            assert_eq!(ShellEventKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ShellEventKind::parse("E"), None);
        assert_eq!(ShellEventKind::parse("a"), None);
    }

    /// 写者探测结果：线上值往返、serde 形状与非法值。
    #[test]
    fn pty_writers_round_trip_and_reject_unknown_values() {
        for (value, raw) in [
            (PtyWriters::Clean, "clean"),
            (PtyWriters::Residual, "residual"),
            (PtyWriters::Unknown, "unknown"),
        ] {
            assert_eq!(value.as_str(), raw);
            assert_eq!(PtyWriters::parse(raw), Some(value));
            let json = serde_json::to_string(&value).expect("序列化失败");
            assert_eq!(json, format!("\"{raw}\""));
            assert_eq!(
                serde_json::from_str::<PtyWriters>(&json).expect("反序列化失败"),
                value
            );
        }
        assert_eq!(PtyWriters::parse("Clean"), None);
        assert_eq!(PtyWriters::parse("dirty"), None);
        assert_eq!(PtyWriters::parse(""), None);
        assert!(serde_json::from_str::<PtyWriters>("\"dirty\"").is_err());
    }
}
