//! termx 客户端库。
//!
//! 当前契约客户端是 [`current::CurrentClient`]：TCP 环回、一行 JSON、
//! `hello` 握手与 `session.*` RPC。旧 WebSocket / `terminal.*` 客户端已在
//! M1-S8 删除；SSH/relay/注入由后续里程碑重建。

mod config;
pub mod current;
mod error;

pub use config::{
    ClientConfig, DEFAULT_CLIENT_NAME, DEFAULT_REQUEST_TIMEOUT, PORT_FILE_NAME,
    TERMX_CONFIG_DIR_ENV, TERMX_TOKEN_ENV, TERMX_TOKEN_FILE_ENV, TOKEN_FILE_NAME,
};
pub use error::ClientError;
