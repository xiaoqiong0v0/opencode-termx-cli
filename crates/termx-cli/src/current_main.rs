//! `termx` 新 CLI 可执行入口（M1-S6b）。
//!
//! 只做参数解析、tokio runtime 与退出码映射；具体命令实现见
//! [`current_cli`]。退出码约定：
//! - `run` 原样返回子进程退出码（0..=255；被信号终止 130）；
//! - 用法错误与不支持的能力返回 2；
//! - 连接 / 传输 / 协议错误返回 1。

mod current_cli;

use clap::Parser;

fn main() {
    let cli = current_cli::Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("termx: 创建 tokio runtime 失败 / failed to create tokio runtime: {error}");
            std::process::exit(1);
        }
    };

    let code = match runtime.block_on(current_cli::run(cli)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("termx: {error}");
            error.exit_code()
        }
    };
    std::process::exit(code);
}
