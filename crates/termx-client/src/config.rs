//! 客户端配置发现规则（当前 TCP 契约）。
//!
//! 客户端**不推导平台默认配置目录**：配置目录必须由调用方显式给出，
//! 端口读 `<config_dir>/port`，token 优先级为
//! `TERMX_TOKEN` > `TERMX_TOKEN_FILE` > `<config_dir>/token`。

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use crate::ClientError;

/// 配置目录覆盖变量。
pub const TERMX_CONFIG_DIR_ENV: &str = "TERMX_CONFIG_DIR";
/// token 覆盖变量；非空时优先于 token 文件。
pub const TERMX_TOKEN_ENV: &str = "TERMX_TOKEN";
/// 自定义 token 文件路径；非空时优先于配置目录下的默认 token 文件。
pub const TERMX_TOKEN_FILE_ENV: &str = "TERMX_TOKEN_FILE";
/// 端口文件名。
pub const PORT_FILE_NAME: &str = "port";
/// token 文件名。
pub const TOKEN_FILE_NAME: &str = "token";

/// 读取端口文件并校验为有效非零端口。
pub(crate) fn read_port(config_dir: &Path) -> Result<u16, ClientError> {
    let path = config_dir.join(PORT_FILE_NAME);
    let text = read_trimmed(&path, "端口")?;
    let port: u16 = text
        .parse()
        .map_err(|_| ClientError::Connect(format!("端口文件内容非法: {}", path.display())))?;
    if port == 0 {
        return Err(ClientError::Connect(format!(
            "端口文件内容非法（0 不是可连接端口）: {}",
            path.display()
        )));
    }
    Ok(port)
}

/// 读取 token：非空 `TERMX_TOKEN` > 非空 `TERMX_TOKEN_FILE` > 默认 token 文件。
pub(crate) fn read_token<F>(config_dir: &Path, env: &F) -> Result<String, ClientError>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(token) = env(TERMX_TOKEN_ENV)
        .and_then(|value| value.into_string().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(token);
    }
    if let Some(path) = env(TERMX_TOKEN_FILE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return read_trimmed(&path, "token");
    }
    read_trimmed(&config_dir.join(TOKEN_FILE_NAME), "token")
}

/// 读取文本文件并去除首尾空白；空内容视为非法。
fn read_trimmed(path: &Path, label: &str) -> Result<String, ClientError> {
    let text = fs::read_to_string(path).map_err(|error| {
        ClientError::Connect(format!("读取{label}文件失败 {}: {error}", path.display()))
    })?;
    let text = text.trim();
    if text.is_empty() {
        return Err(ClientError::Connect(format!(
            "{label}文件为空: {}",
            path.display()
        )));
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, ffi::OsString};

    use super::*;

    /// 把 map 适配成环境闭包；缺省值返回 `None`。
    fn env_from<'a>(map: &'a HashMap<&'a str, OsString>) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| map.get(key).cloned()
    }

    #[test]
    fn read_port_reads_trimmed_port_and_rejects_missing_or_invalid() {
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(PORT_FILE_NAME), "45678\n").expect("写端口文件");
        assert_eq!(read_port(dir.path()).expect("读取端口"), 45678);

        let missing_dir = tempfile::tempdir().expect("临时目录");
        let error = read_port(missing_dir.path()).expect_err("缺少端口应失败");
        assert!(matches!(error, ClientError::Connect(_)));

        for invalid in ["0", "abc", "  ", "70000"] {
            fs::write(dir.path().join(PORT_FILE_NAME), invalid).expect("写端口文件");
            let error = read_port(dir.path()).expect_err("非法端口应失败");
            assert!(
                matches!(error, ClientError::Connect(_)),
                "非法值 {invalid:?}"
            );
        }
    }

    #[test]
    fn read_token_prefers_env_then_token_file_then_default() {
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(TOKEN_FILE_NAME), " file-token \n").expect("写 token 文件");
        let custom = dir.path().join("custom-token");
        fs::write(&custom, " custom-token \n").expect("写自定义 token");

        let token = read_token(dir.path(), &|_| None).expect("默认 token 文件");
        assert_eq!(token, "file-token");

        let mut env = HashMap::new();
        env.insert(TERMX_TOKEN_FILE_ENV, custom.as_os_str().to_owned());
        let token = read_token(dir.path(), &env_from(&env)).expect("自定义 token 文件");
        assert_eq!(token, "custom-token");

        env.insert(TERMX_TOKEN_ENV, OsString::from(" env-token "));
        let token = read_token(dir.path(), &env_from(&env)).expect("环境变量 token");
        assert_eq!(token, "env-token");
    }

    #[test]
    fn read_token_rejects_missing_or_empty_token() {
        let dir = tempfile::tempdir().expect("临时目录");
        let error = read_token(dir.path(), &|_| None).expect_err("缺少 token 应失败");
        assert!(matches!(error, ClientError::Connect(_)));

        fs::write(dir.path().join(TOKEN_FILE_NAME), "  \n").expect("写空 token 文件");
        let error = read_token(dir.path(), &|_| None).expect_err("空 token 应失败");
        assert!(matches!(error, ClientError::Connect(_)));
    }

    #[test]
    fn read_token_ignores_platform_env() {
        // 平台默认目录变量不参与 token 发现；只读显式目录与 token 相关变量。
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(TOKEN_FILE_NAME), "file-token").expect("写 token 文件");

        let mut env = HashMap::new();
        env.insert(
            "APPDATA",
            OsString::from("C:\\Users\\test\\AppData\\Roaming"),
        );
        env.insert("HOME", OsString::from("/home/test"));
        env.insert("XDG_CONFIG_HOME", OsString::from("/home/test/.config"));
        let token = read_token(dir.path(), &env_from(&env)).expect("应读取默认 token 文件");
        assert_eq!(token, "file-token");
    }

    #[test]
    fn current_discover_uses_explicit_dir_and_rejects_missing_dir_with_platform_env() {
        // 显式目录不依赖 TERMX_CONFIG_DIR。
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(PORT_FILE_NAME), "2468").expect("写端口文件");
        fs::write(dir.path().join(TOKEN_FILE_NAME), "file-token").expect("写 token 文件");
        let env = HashMap::new();
        let config =
            crate::current::CurrentClientConfig::discover_from_dir(dir.path(), env_from(&env))
                .expect("显式目录发现配置");
        assert_eq!(config.port, 2468);
        assert_eq!(config.token, "file-token");

        // 平台默认目录变量即使存在也不被采用。
        let mut platform_env = HashMap::new();
        platform_env.insert(
            "APPDATA",
            OsString::from("C:\\Users\\test\\AppData\\Roaming"),
        );
        platform_env.insert("HOME", OsString::from("/home/test"));
        platform_env.insert("XDG_CONFIG_HOME", OsString::from("/home/test/.config"));
        let error = crate::current::CurrentClientConfig::discover_with(env_from(&platform_env))
            .expect_err("缺少显式目录应失败");
        let message = error.to_string();
        assert!(
            message.contains(TERMX_CONFIG_DIR_ENV),
            "错误信息应提示显式目录: {message}"
        );
    }

    #[test]
    fn current_discover_with_reads_valid_config_dir_env() {
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(PORT_FILE_NAME), "3456\n").expect("写端口文件");
        fs::write(dir.path().join(TOKEN_FILE_NAME), " file-token \n").expect("写 token 文件");

        let mut env = HashMap::new();
        env.insert(TERMX_CONFIG_DIR_ENV, dir.path().as_os_str().to_owned());
        let config = crate::current::CurrentClientConfig::discover_with(env_from(&env))
            .expect("应通过 TERMX_CONFIG_DIR 发现配置");
        assert_eq!(config.port, 3456);
        assert_eq!(config.token, "file-token");
    }

    #[test]
    fn current_discover_empty_token_env_falls_back_to_token_file() {
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(PORT_FILE_NAME), "3456").expect("写端口文件");
        fs::write(dir.path().join(TOKEN_FILE_NAME), "file-token").expect("写 token 文件");

        let mut env = HashMap::new();
        env.insert(TERMX_CONFIG_DIR_ENV, dir.path().as_os_str().to_owned());
        env.insert(TERMX_TOKEN_ENV, OsString::from("   "));
        let config = crate::current::CurrentClientConfig::discover_with(env_from(&env))
            .expect("空 TERMX_TOKEN 应回退 token 文件");
        assert_eq!(config.token, "file-token");
    }

    #[test]
    fn current_discover_rejects_missing_or_empty_token_file_env() {
        let dir = tempfile::tempdir().expect("临时目录");
        fs::write(dir.path().join(PORT_FILE_NAME), "3456").expect("写端口文件");

        // TERMX_TOKEN_FILE 指向不存在的文件。
        let mut env = HashMap::new();
        env.insert(TERMX_CONFIG_DIR_ENV, dir.path().as_os_str().to_owned());
        env.insert(
            TERMX_TOKEN_FILE_ENV,
            dir.path().join("missing-token").into_os_string(),
        );
        let error = crate::current::CurrentClientConfig::discover_with(env_from(&env))
            .expect_err("缺失的 token 文件应失败");
        assert!(matches!(error, crate::current::CurrentClientError::Connect(_)));

        // TERMX_TOKEN_FILE 指向空文件。
        let empty_file = dir.path().join("empty-token");
        fs::write(&empty_file, "  \n").expect("写空 token 文件");
        let mut env = HashMap::new();
        env.insert(TERMX_CONFIG_DIR_ENV, dir.path().as_os_str().to_owned());
        env.insert(TERMX_TOKEN_FILE_ENV, empty_file.into_os_string());
        let error = crate::current::CurrentClientConfig::discover_with(env_from(&env))
            .expect_err("空 token 文件应失败");
        assert!(matches!(error, crate::current::CurrentClientError::Connect(_)));

        // TERMX_TOKEN_FILE 为空串且无默认 token 文件。
        let mut env = HashMap::new();
        env.insert(TERMX_CONFIG_DIR_ENV, dir.path().as_os_str().to_owned());
        env.insert(TERMX_TOKEN_FILE_ENV, OsString::from(""));
        let error = crate::current::CurrentClientConfig::discover_with(env_from(&env))
            .expect_err("空 TERMX_TOKEN_FILE 且缺默认 token 应失败");
        assert!(matches!(error, crate::current::CurrentClientError::Connect(_)));
    }
}
