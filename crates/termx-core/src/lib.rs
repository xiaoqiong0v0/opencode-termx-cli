//! 会话树、受管命令记录、受管后端适配与输出文本工具。
//!
//! 依赖方向：本 crate 位于 `protocol` / `proc` 之上，`service` / `cli` 之下。
//! `session_tree` 承载会话树、事件日志、输出环形缓冲、`read` 与输入 lease；
//! `managed_transcript` 由带外 `A/B/C/D/O/X` 事件驱动命令记录；
//! `native_backend` / `managed_backend` 封装本地、SSH 与 runtime 进程句柄。

mod event;
mod managed_backend;
mod managed_transcript;
pub mod native_backend;
mod output;
pub mod session_tree;

pub use event::{format_rfc3339, now_rfc3339, parse_rfc3339};
pub use managed_backend::{ManagedSpawn, ManagedSpawnError, spawn_managed};
pub use managed_transcript::{
    DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT, DEFAULT_TRANSCRIPT_LIMIT,
    ManagedTranscript,
};
pub use output::tail_lines;
