//! 配置发现阶段的错误类型。
//!
//! 当前契约客户端 [`crate::current::CurrentClientError`] 负责连接与 RPC 错误；
//! 本类型只承载配置发现（端口/token 读取）失败，并由 `current` 映射为
//! `Connect`，保持现有错误映射不变。

/// 配置发现错误。
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// 连接配置发现失败（目录非法、端口/token 文件缺失或格式错误等）。
    #[error("连接失败: {0}")]
    Connect(String),
}
