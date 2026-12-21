//! `termx-relay` 命令行参数与解析。
//!
//! 只负责把 CLI / 环境变量收敛为 [`RelayArgs`]；不连接 service、不解析命令文本。

use std::{env, ffi::OsString, path::PathBuf};

use clap::Parser;

/// 配置目录环境变量（与客户端一致）。
pub(crate) const CONFIG_DIR_ENV: &str = "TERMX_CONFIG_DIR";
/// 父会话环境变量；由受管 host 注入。
pub(crate) const SESSION_ID_ENV: &str = "TERMX_SESSION_ID";
/// 父会话 runtime id；命中时 child 也走受管 runtime，而非 native。
pub(crate) const RUNTIME_ID_ENV: &str = "TERMX_RUNTIME_ID";

/// `termx-relay` 原始命令行。
#[derive(Debug, Parser)]
#[command(
    name = "termx-relay",
    version,
    about = "Relay one decided child program into an independent termx child session",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// service 配置目录；缺省读 `TERMX_CONFIG_DIR`。
    #[arg(long, value_name = "DIR")]
    config_dir: Option<PathBuf>,
    /// 父会话 id 或 path；缺省读 `TERMX_SESSION_ID`。
    #[arg(long, value_name = "ID")]
    parent: Option<String>,
    /// child 继承的受管 runtime；缺省读 `TERMX_RUNTIME_ID`。
    #[arg(long, value_name = "ID")]
    runtime: Option<String>,
    /// 强制 native child，忽略 `TERMX_RUNTIME_ID`（后台包装用）。
    #[arg(long)]
    native: bool,
    /// 当次解除资源硬上限（仅受管 host 的受控包装使用）。
    #[arg(long)]
    allow_resource: bool,
    /// 新会话 path 段（缺省由 service 决定）。
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// 子程序工作目录；缺省为 relay 当前目录。
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// 后台 detach 模式：不接管终端、不转发输出，只等终态退出码。
    #[arg(long, conflicts_with = "background")]
    detach: bool,
    /// 后台创建模式：创建 child 会话并输出创建警告后立即返回 0，不接管终端、不等待 child。
    #[arg(long)]
    background: bool,
    /// 要执行的程序及其参数（`--` 之后原样传递，不追加换行）。
    #[arg(
        value_name = "PROGRAM",
        required = true,
        num_args = 1..,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    program: Vec<OsString>,
}

/// 已解析、可直接用于连接的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayArgs {
    /// service 配置目录。
    pub config_dir: PathBuf,
    /// 父会话 id 或 path。
    pub parent: String,
    /// child 继承的受管 runtime id；`None` 为 native child。
    pub runtime: Option<String>,
    /// 新会话 path 段。
    pub name: Option<String>,
    /// 子程序工作目录。
    pub cwd: PathBuf,
    /// 后台 detach 模式：不启用 raw mode、不建输入连接、不转发 `Output`。
    /// 与 `background` 互斥。
    pub detach: bool,
    /// 后台创建模式：创建 child 后立即成功返回，不建事件/输入连接、不 supervise。
    pub background: bool,
    /// 当次解除资源硬上限。
    pub allow_resource: bool,
    /// 可执行程序。
    pub program: String,
    /// 程序参数。
    pub args: Vec<String>,
}

/// 参数解析错误。
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// 缺少配置目录。
    #[error(
        "缺少配置目录：请显式传 --config-dir，或设置非空 {0} / \
         missing config dir: pass --config-dir or set non-empty {0}"
    )]
    MissingConfigDir(&'static str),
    /// 缺少父会话。
    #[error(
        "缺少父会话：请显式传 --parent，或设置非空 {0} / \
         missing parent session: pass --parent or set non-empty {0}"
    )]
    MissingParent(&'static str),
    /// 程序或参数不是合法 UTF-8。
    #[error("程序/参数必须是合法 UTF-8 / program and args must be valid UTF-8")]
    NonUtf8Program,
    /// 取当前目录失败。
    #[error("读取当前目录失败 / failed to read current dir: {0}")]
    CurrentDir(String),
}

impl Cli {
    /// 解析并校验为 [`RelayArgs`]。
    ///
    /// 配置目录与父会话均为「显式参数优先、非空环境变量兜底」，缺失即报错。
    pub fn resolve(self) -> Result<RelayArgs, CliError> {
        let config_dir = self
            .config_dir
            .or_else(|| non_empty_env(CONFIG_DIR_ENV).map(PathBuf::from))
            .ok_or(CliError::MissingConfigDir(CONFIG_DIR_ENV))?;
        let parent = self
            .parent
            .or_else(|| non_empty_env(SESSION_ID_ENV))
            .ok_or(CliError::MissingParent(SESSION_ID_ENV))?;
        let runtime = if self.native {
            None
        } else {
            self.runtime
                .or_else(|| non_empty_env(RUNTIME_ID_ENV))
                .filter(|value| !value.trim().is_empty())
        };
        let cwd = match self.cwd {
            Some(cwd) => cwd,
            None => env::current_dir().map_err(|error| CliError::CurrentDir(error.to_string()))?,
        };
        let (program, args) = split_program(self.program)?;
        Ok(RelayArgs {
            config_dir,
            parent,
            runtime,
            name: self.name,
            cwd,
            detach: self.detach,
            background: self.background,
            allow_resource: self.allow_resource,
            program,
            args,
        })
    }
}

/// 读取非空环境变量；空值视为未设置。
fn non_empty_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 拆分程序与参数，统一转成协议要求的 UTF-8 字符串。
fn split_program(mut program: Vec<OsString>) -> Result<(String, Vec<String>), CliError> {
    if program.is_empty() {
        return Err(CliError::NonUtf8Program);
    }
    let head = program.remove(0);
    let rest = program;
    let program = head.into_string().map_err(|_| CliError::NonUtf8Program)?;
    let args = rest
        .into_iter()
        .map(|arg| arg.into_string().map_err(|_| CliError::NonUtf8Program))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((program, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 显式参数优先于环境变量。
    #[test]
    fn explicit_values_resolve() {
        let cli = Cli {
            config_dir: Some(PathBuf::from("cfg")),
            parent: Some("parent-id".to_string()),
            runtime: None,
            native: false,
            name: Some("child".to_string()),
            cwd: Some(PathBuf::from("work")),
            detach: false,
            background: false,
            allow_resource: false,
            program: vec![OsString::from("sh"), OsString::from("-c")],
        };
        let args = cli.resolve().expect("应解析成功");
        assert_eq!(args.config_dir, PathBuf::from("cfg"));
        assert_eq!(args.parent, "parent-id");
        assert_eq!(args.name.as_deref(), Some("child"));
        assert_eq!(args.cwd, PathBuf::from("work"));
        assert_eq!(args.program, "sh");
        assert_eq!(args.args, vec!["-c".to_string()]);
    }

    /// 空程序列表直接报错。
    #[test]
    fn empty_program_reports() {
        assert!(matches!(
            split_program(Vec::new()),
            Err(CliError::NonUtf8Program)
        ));
    }

    /// `--` 之后的 `-c` 等参数原样归 program，不被当作 relay 选项。
    #[test]
    fn double_dash_keeps_program_flags() {
        let cli = Cli::try_parse_from([
            "termx-relay",
            "--config-dir",
            "cfg",
            "--parent",
            "p",
            "--",
            "sh",
            "-c",
            "exit 7",
        ])
        .expect("应解析成功");
        let args = cli.resolve().expect("应解析成功");
        assert_eq!(args.program, "sh");
        assert_eq!(args.args, vec!["-c".to_string(), "exit 7".to_string()]);
    }

    /// `--background` 解析为后台创建模式。
    #[test]
    fn background_flag_resolves() {
        let cli = Cli::try_parse_from([
            "termx-relay",
            "--config-dir",
            "cfg",
            "--parent",
            "p",
            "--background",
            "--",
            "sh",
        ])
        .expect("应解析成功");
        let args = cli.resolve().expect("应解析成功");
        assert!(args.background);
        assert!(!args.detach);
    }

    /// `--background` 与 `--detach` 互斥：同时传入直接拒绝解析。
    #[test]
    fn background_conflicts_with_detach() {
        let parsed = Cli::try_parse_from([
            "termx-relay",
            "--config-dir",
            "cfg",
            "--parent",
            "p",
            "--background",
            "--detach",
            "--",
            "sh",
        ]);
        assert!(parsed.is_err(), "--background 与 --detach 必须互斥");
    }
}
