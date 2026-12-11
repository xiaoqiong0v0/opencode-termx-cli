//! termx-service：本机 daemon。
//!
//! 当前生产路径是 [`CurrentService`]：环回 TCP、按行 JSON、`hello` 鉴权与
//! `session.*` RPC（`termx/1`）。旧 `terminal.*` / WebSocket / Web 路径已在
//! M1-S8 删除；SSH/relay/注入由后续里程碑重建。

pub mod cli;
mod config;
mod lock;
pub mod logging;
mod server_current;
mod web;

pub use cli::{CliError, Command, ServiceArgs, USAGE};
pub use config::{
    ClientIdlePolicy, DEFAULT_CLIENT_IDLE_TIMEOUT, DEFAULT_EVENT_BUFFER_CAPACITY,
    DEFAULT_IDLE_TICK_INTERVAL, DEFAULT_LOG_MAX_DAYS, DEFAULT_MAX_FRAME_BYTES,
    DEFAULT_REMOTE_INJECTION_ROOT, DEFAULT_SESSION_TTL, DEFAULT_SSH_HISTORY_LIMIT, PORT_FILE_NAME,
    RemoteInjectionConfig, RemoteInjectionPaths, SERVICE_LOCK_FILE_NAME, ServiceConfig,
    TOKEN_FILE_NAME,
};
pub use server_current::{CurrentService, CurrentServiceError};
pub use web::{AUTH_COOKIE_NAME, AuthState};
