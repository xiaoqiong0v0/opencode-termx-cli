//! `termx-relay` 入口：解析参数、跑异步 relay、用真实退出码结束进程。

mod cli;
mod relay;

use clap::Parser;

use crate::cli::Cli;

fn main() {
    let args = match Cli::parse().resolve() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("termx-relay: {error}");
            std::process::exit(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("termx-relay: 运行时创建失败 / runtime build failed: {error}");
            std::process::exit(1);
        }
    };

    let code = match runtime.block_on(relay::run(args)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("termx-relay: {error}");
            1
        }
    };
    // `run` 返回前已恢复终端并完成 release/detach；此处只需保留完整退出码。
    std::process::exit(code);
}
