//! 本机 Web 面板集成测试：静态页、tree/status/read、claim/send、terminate。
//!
//! 所有等待都有 5s 上限；端口先绑定 `:0` 取空闲值再释放，避免固定端口冲突。

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tempfile::TempDir;
use termx_protocol::{PROTOCOL_VERSION, contract::Response, from_json, to_json};
use termx_service::{
    AUTH_COOKIE_NAME, AuthState, CurrentService, CurrentServiceError, ServiceConfig, TOKEN_FILE_NAME,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

/// 单次等待上限。
const WAIT: Duration = Duration::from_secs(5);
/// 停机等待上限。
const STOP_WAIT: Duration = Duration::from_secs(10);

/// 测试守卫：持有临时目录、服务句柄与停机信号。
struct TestService {
    /// 配置目录；保持到服务停止。
    _dir: TempDir,
    /// RPC 监听地址。
    addr: SocketAddr,
    /// Web 面板监听地址。
    web_addr: SocketAddr,
    /// token。
    token: String,
    /// 停机信号。
    shutdown: Option<oneshot::Sender<()>>,
    /// `run_until` 任务。
    handle: Option<JoinHandle<Result<(), CurrentServiceError>>>,
}

impl TestService {
    /// 用随机空闲端口启动带 Web 面板的 service（仅环回、免登录）。
    async fn start_web() -> Self {
        Self::start_web_with(false, None).await
    }

    /// 用随机空闲端口启动带 Web 面板的 service，可指定远程绑定与密码。
    async fn start_web_with(allow_remote: bool, password: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let port = free_port();
        let config = ServiceConfig::new(dir.path().to_path_buf())
            .with_web_port(port)
            .with_web_allow_remote(allow_remote)
            .with_web_password(password.map(str::to_string));
        let service = CurrentService::bind(config).await.expect("服务绑定失败");
        let addr = service.local_addr();
        let mut web_addr = service.web_addr().expect("Web 面板应已绑定");
        if web_addr.ip().is_unspecified() {
            web_addr.set_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        let token = fs::read_to_string(dir.path().join(TOKEN_FILE_NAME))
            .expect("token 文件缺失")
            .trim()
            .to_string();
        let (shutdown, stop) = oneshot::channel::<()>();
        let handle = tokio::spawn(service.run_until(async move {
            let _ = stop.await;
        }));
        let service = Self {
            _dir: dir,
            addr,
            web_addr,
            token,
            shutdown: Some(shutdown),
            handle: Some(handle),
        };
        service.wait_web_ready().await;
        service
    }

    /// 等待 Web 端口可连接。
    async fn wait_web_ready(&self) {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if TcpStream::connect(self.web_addr).await.is_ok() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Web 面板在 {WAIT:?} 内未就绪"
            );
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// 优雅停机并等待管理循环退出。
    async fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = timeout(STOP_WAIT, handle).await;
        }
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// 先绑定 `:0` 取空闲端口，再释放。
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定临时端口失败");
    let port = listener.local_addr().expect("读取临时端口失败").port();
    drop(listener);
    port
}

/// 最小 HTTP 响应。
struct HttpResponse {
    /// 状态码。
    status: u16,
    /// 响应头（名字小写）。
    headers: Vec<(String, String)>,
    /// 响应体。
    body: String,
}

impl HttpResponse {
    /// 按名字（大小写不敏感）读取第一个响应头。
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// 发送一次 JSON HTTP 请求（`Connection: close`，读到 EOF）。
async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> HttpResponse {
    http_request_with(addr, method, path, body, "application/json", &[]).await
}

/// 发送一次可指定 Content-Type 与额外请求头的 HTTP 请求。
async fn http_request_with(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    content_type: &str,
    extra_headers: &[(&str, &str)],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("连接 Web 面板失败");
    let body = body.unwrap_or("");
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: {content_type}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .await
        .expect("写入 HTTP 请求失败");
    stream.flush().await.expect("flush 失败");
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("读取 HTTP 响应失败");
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("HTTP 响应缺少正文分隔");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("缺少 HTTP 状态码");
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    HttpResponse {
        status,
        headers,
        body: body.to_string(),
    }
}

/// 行 JSON RPC 测试客户端。
struct RpcClient {
    /// 读半。
    reader: BufReader<OwnedReadHalf>,
    /// 写半。
    writer: OwnedWriteHalf,
    /// 下一个请求 id 序号。
    next_id: u64,
}

impl RpcClient {
    /// 连接 service 并完成 `hello`。
    async fn connect(addr: SocketAddr, token: &str) -> Self {
        let stream = TcpStream::connect(addr).await.expect("连接 RPC 失败");
        let (reader, writer) = stream.into_split();
        let mut client = Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
        };
        let response = client
            .call(
                "hello",
                json!({ "proto": PROTOCOL_VERSION, "token": token, "client": "web-test" }),
            )
            .await;
        assert!(response.ok, "hello 应成功: {response:?}");
        client
    }

    /// 发送请求并读取对应响应（忽略期间到达的事件）。
    async fn call(&mut self, method: &str, params: Value) -> Response {
        self.next_id += 1;
        let id = format!("r{}", self.next_id);
        let request = to_json(&json!({ "id": id, "method": method, "params": params }))
            .expect("序列化请求失败");
        self.writer
            .write_all(request.as_bytes())
            .await
            .expect("写入请求失败");
        self.writer.write_all(b"\n").await.expect("写入换行失败");
        self.writer.flush().await.expect("flush 失败");
        loop {
            let mut line = String::new();
            let read = timeout(WAIT, self.reader.read_line(&mut line))
                .await
                .expect("等待响应超时")
                .expect("读取响应失败");
            assert!(read > 0, "连接在响应前关闭");
            let value: Value = from_json(line.trim_end_matches(['\r', '\n'])).expect("帧 JSON 非法");
            if value.get("id").is_some() {
                let response: Response = serde_json::from_value(value).expect("Response 解析失败");
                if response.id == id {
                    return response;
                }
            }
        }
    }
}

/// 平台相关的「输出 hi 后等待一行输入」的 stdio 创建参数。
fn interactive_params(name: &str) -> Value {
    #[cfg(windows)]
    {
        json!({
            "tty": false,
            "cmd": "cmd.exe",
            // 末尾再等一行输入，避免在 resize 前就退出进入终态。
            "args": ["/V:ON", "/C", "echo hi& set /p X=& echo got:!X!& set /p Y="],
            "name": name,
        })
    }
    #[cfg(unix)]
    {
        json!({
            "tty": false,
            "cmd": "/bin/sh",
            // 末尾再等一行输入，避免在 resize 前就退出进入终态。
            "args": ["-c", "echo hi; read line; echo got:$line; read line"],
            "name": name,
        })
    }
}

/// 轮询 `/api/read` 直到文本包含目标片段。
async fn wait_read_contains(addr: SocketAddr, session: &str, needle: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let path = format!("/api/read?session={session}&lines=100&text=1");
        let response = http_request(addr, "GET", &path, None).await;
        assert_eq!(response.status, 200, "read 失败: {}", response.body);
        let value: Value = serde_json::from_str(&response.body).expect("read JSON 非法");
        if value["data"].as_str().unwrap_or("").contains(needle) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "read 在 {WAIT:?} 内未包含 {needle:?}: {value}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

/// 静态页、tree、status/read、claim/send、terminate 全链路。
#[tokio::test]
async fn web_panel_serves_tree_read_send_and_terminate() {
    let mut service = TestService::start_web().await;
    let addr = service.web_addr;

    let index = http_request(addr, "GET", "/", None).await;
    assert_eq!(index.status, 200, "GET / 应成功: {}", index.body);
    assert!(index.body.contains("<title>"), "首页应包含标题");
    assert!(index.body.contains("/xterm.js"), "首页应引用 /xterm.js");
    assert!(index.body.contains("/xterm.css"), "首页应引用 /xterm.css");

    let xterm = http_request(addr, "GET", "/xterm.js", None).await;
    assert_eq!(xterm.status, 200, "GET /xterm.js 应成功: {}", xterm.body);
    assert!(xterm.body.contains("Terminal"), "xterm.js 应导出 Terminal");

    let tree = http_request(addr, "GET", "/api/tree", None).await;
    assert_eq!(tree.status, 200, "GET /api/tree 应成功: {}", tree.body);
    let tree_json: Value = serde_json::from_str(&tree.body).expect("tree JSON 非法");
    assert!(tree_json["sessions"].is_array(), "tree 应包含 sessions");

    let mut rpc = RpcClient::connect(service.addr, &service.token).await;
    let created = rpc
        .call("session.create", interactive_params("web"))
        .await;
    assert!(created.ok, "session.create 应成功: {created:?}");
    let session_id = created.result.as_ref().expect("缺少 result")["session"]["session_id"]
        .as_str()
        .expect("缺少 session_id")
        .to_string();

    let status = http_request(
        addr,
        "GET",
        &format!("/api/status?session={session_id}"),
        None,
    )
    .await;
    assert_eq!(status.status, 200, "status 应成功: {}", status.body);
    let status_json: Value = serde_json::from_str(&status.body).expect("status JSON 非法");
    assert_eq!(status_json["session_id"], session_id);

    let resources = http_request(
        addr,
        "GET",
        &format!("/api/resources?session={session_id}&subtree=1"),
        None,
    )
    .await;
    assert_eq!(resources.status, 200, "resources 应成功: {}", resources.body);
    let resources_json: Value = serde_json::from_str(&resources.body).expect("resources JSON 非法");
    assert!(
        resources_json["resources"].is_object(),
        "resources 应包含资源计数: {resources_json}"
    );
    assert!(
        resources_json["resources"]["pty"].is_boolean(),
        "resources.pty 应为布尔: {resources_json}"
    );
    assert!(
        resources_json["limits"].is_object(),
        "resources 应包含 limits: {resources_json}"
    );

    // native 会话不支持 transcript：明确 400，不返回空成功。
    let transcript = http_request(
        addr,
        "GET",
        &format!("/api/transcript?session={session_id}&limit=20"),
        None,
    )
    .await;
    assert_eq!(
        transcript.status, 400,
        "native transcript 应为 400: {}",
        transcript.body
    );
    let transcript_json: Value =
        serde_json::from_str(&transcript.body).expect("transcript JSON 非法");
    assert_eq!(
        transcript_json["error"]["code"], "unsupported_in_native",
        "native transcript 错误码应为 unsupported_in_native: {transcript_json}"
    );

    let read = http_request(
        addr,
        "GET",
        &format!("/api/read?session={session_id}&lines=100&text=1"),
        None,
    )
    .await;
    assert_eq!(read.status, 200, "read 应成功: {}", read.body);
    wait_read_contains(addr, &session_id, "hi").await;

    let diff = http_request(
        addr,
        "GET",
        &format!("/api/read?session={session_id}&diff=1&cursor=0"),
        None,
    )
    .await;
    assert_eq!(diff.status, 200, "diff read 应成功: {}", diff.body);
    let diff_json: Value = serde_json::from_str(&diff.body).expect("diff JSON 非法");
    assert_eq!(diff_json["encoding"], "base64");
    assert!(
        diff_json["cursor"].as_u64().unwrap_or(0) > 0,
        "diff read 应返回非零 cursor: {diff_json}"
    );
    let bytes = STANDARD
        .decode(diff_json["data"].as_str().unwrap_or(""))
        .expect("diff data 应为合法 base64");
    assert!(
        String::from_utf8_lossy(&bytes).contains("hi"),
        "diff data 应包含 hi: {diff_json}"
    );

    let claim = http_request(
        addr,
        "POST",
        "/api/claim",
        Some(&json!({ "session": session_id }).to_string()),
    )
    .await;
    assert_eq!(claim.status, 200, "claim 应成功: {}", claim.body);

    let send = http_request(
        addr,
        "POST",
        "/api/send",
        Some(&json!({ "session": session_id, "text": "world", "enter": true }).to_string()),
    )
    .await;
    assert_eq!(send.status, 200, "send 应成功: {}", send.body);
    wait_read_contains(addr, &session_id, "got:world").await;

    let resize = http_request(
        addr,
        "POST",
        "/api/resize",
        Some(&json!({ "session": session_id, "cols": 100, "rows": 40 }).to_string()),
    )
    .await;
    assert_eq!(resize.status, 200, "resize 应成功: {}", resize.body);
    assert_eq!(
        serde_json::from_str::<Value>(&resize.body).expect("resize JSON 非法")["ok"],
        true
    );

    let terminate = http_request(
        addr,
        "POST",
        "/api/terminate",
        Some(&json!({ "session": session_id }).to_string()),
    )
    .await;
    assert_eq!(terminate.status, 200, "terminate 应成功: {}", terminate.body);
    assert_eq!(
        serde_json::from_str::<Value>(&terminate.body).expect("terminate JSON 非法")["ok"],
        true
    );

    let status = http_request(
        addr,
        "GET",
        &format!("/api/status?session={session_id}"),
        None,
    )
    .await;
    assert_eq!(status.status, 200, "终止后 status 应可读: {}", status.body);
    let status_json: Value = serde_json::from_str(&status.body).expect("status JSON 非法");
    let state = status_json["state"].as_str().expect("缺少 state");
    assert!(
        matches!(state, "exited" | "interrupted" | "error"),
        "终止后应为终态，实际 {state}"
    );

    service.stop().await;
}

/// `POST /api/create` 建本地会话后出现在 tree，并可被 terminate 清理。
#[tokio::test]
async fn web_create_local_session_appears_in_tree() {
    let mut service = TestService::start_web().await;
    let addr = service.web_addr;

    let body = interactive_params("web-create").to_string();
    let created = http_request(addr, "POST", "/api/create", Some(&body)).await;
    assert_eq!(created.status, 200, "create 应成功: {}", created.body);
    let created_json: Value = serde_json::from_str(&created.body).expect("create JSON 非法");
    let session_id = created_json["session"]["session_id"]
        .as_str()
        .expect("create 应返回 session_id")
        .to_string();

    let tree = http_request(addr, "GET", "/api/tree", None).await;
    assert_eq!(tree.status, 200, "tree 应成功: {}", tree.body);
    let tree_json: Value = serde_json::from_str(&tree.body).expect("tree JSON 非法");
    let listed = tree_json["sessions"]
        .as_array()
        .expect("tree.sessions 应为数组")
        .iter()
        .any(|entry| entry["session_id"].as_str() == Some(session_id.as_str()));
    assert!(listed, "tree 应包含新建会话 {session_id}: {tree_json}");

    let terminate = http_request(
        addr,
        "POST",
        "/api/terminate",
        Some(&json!({ "session": session_id }).to_string()),
    )
    .await;
    assert_eq!(
        terminate.status, 200,
        "create 后 terminate 应成功: {}",
        terminate.body
    );

    service.stop().await;
}

/// `web.port=0` 不启动 Web，也不暴露地址。
#[tokio::test]
async fn web_disabled_when_port_is_zero() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let config = ServiceConfig::new(dir.path().to_path_buf());
    let service = CurrentService::bind(config).await.expect("服务绑定失败");
    assert!(service.web_addr().is_none(), "web_port=0 时不应绑定 Web");
}

/// `web_allow_remote=true` 但没配置密码：明确报错，不静默降级。
#[tokio::test]
async fn web_remote_without_password_is_explicit_error() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let config = ServiceConfig::new(dir.path().to_path_buf())
        .with_web_port(free_port())
        .with_web_allow_remote(true);
    let result = CurrentService::bind(config).await;
    assert!(
        matches!(
            result,
            Err(CurrentServiceError::WebRemotePasswordRequired)
        ),
        "远程 Web 缺少密码应明确报错"
    );
}

/// 远程模式：登录页、常量时间密码校验、session Cookie 与退出。
#[tokio::test]
async fn web_remote_login_sets_cookie_and_logout_clears_it() {
    const PASSWORD: &str = "s3cret";
    let mut service = TestService::start_web_with(true, Some(PASSWORD)).await;
    let addr = service.web_addr;

    // 环回来源仍免登录。
    let tree = http_request(addr, "GET", "/api/tree", None).await;
    assert_eq!(tree.status, 200, "环回应免登录: {}", tree.body);

    let login = http_request(addr, "GET", "/login", None).await;
    assert_eq!(login.status, 200, "登录页应可访问: {}", login.body);
    assert!(
        login.body.contains("name=\"password\""),
        "登录页应包含密码表单"
    );

    let wrong = http_request_with(
        addr,
        "POST",
        "/login",
        Some("password=wrong"),
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert_eq!(wrong.status, 401, "错误密码应 401: {}", wrong.body);
    assert!(
        wrong.header("set-cookie").is_none(),
        "失败登录不应设置 Cookie"
    );

    let ok = http_request_with(
        addr,
        "POST",
        "/login",
        Some(&format!("password={PASSWORD}")),
        "application/x-www-form-urlencoded",
        &[],
    )
    .await;
    assert!(
        matches!(ok.status, 200 | 303),
        "正确密码应成功: {}",
        ok.status
    );
    let set_cookie = ok.header("set-cookie").expect("登录成功应设置 Cookie");
    assert!(set_cookie.starts_with(&format!("{AUTH_COOKIE_NAME}=")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    let token = set_cookie
        .split(';')
        .next()
        .expect("Cookie 缺少键值")
        .trim_start_matches(&format!("{AUTH_COOKIE_NAME}="))
        .to_string();
    assert!(!token.is_empty(), "Cookie token 不应为空");
    let cookie = format!("{AUTH_COOKIE_NAME}={token}");

    // 携带 Cookie 访问 API。
    let authed = http_request_with(
        addr,
        "GET",
        "/api/tree",
        None,
        "application/json",
        &[("Cookie", &cookie)],
    )
    .await;
    assert_eq!(authed.status, 200, "带 Cookie 应可访问 API: {}", authed.body);

    // 退出：清 Cookie 并删除 session。
    let out = http_request_with(
        addr,
        "POST",
        "/logout",
        Some(""),
        "application/x-www-form-urlencoded",
        &[("Cookie", &cookie)],
    )
    .await;
    assert!(matches!(out.status, 200 | 303), "logout 应重定向: {}", out.status);
    let cleared = out.header("set-cookie").expect("logout 应清 Cookie");
    assert!(cleared.contains("Max-Age=0"), "logout 清除 Cookie: {cleared}");

    service.stop().await;
}

/// `AuthState` 纯逻辑：环回免登录，非环回必须持有有效 token。
#[test]
fn auth_state_requires_token_for_non_loopback_peers() {
    let auth = AuthState::new(Some("s3cret".to_string()));
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let remote = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9));

    assert!(auth.authorize(loopback, None), "环回来源免登录");
    assert!(!auth.authorize(remote, None), "非环回无 Cookie 应拒绝");
    assert!(
        !auth.authorize(remote, Some("bogus")),
        "非环回伪造 token 应拒绝"
    );
    assert!(!auth.authorize(remote, Some("")), "空 token 应拒绝");

    let token = auth.login("s3cret").expect("正确密码应签发 token");
    assert!(auth.authorize(remote, Some(&token)), "有效 token 应通过");
    assert!(auth.login("wrong").is_none(), "错误密码不应签发 token");

    auth.logout(&token);
    assert!(
        !auth.authorize(remote, Some(&token)),
        "退出后 token 应失效"
    );

    let disabled = AuthState::new(None);
    assert!(
        !disabled.authorize(remote, None),
        "未配置密码时非环回应拒绝"
    );
    assert!(
        disabled.login("anything").is_none(),
        "未配置密码时登录不可用"
    );
}
