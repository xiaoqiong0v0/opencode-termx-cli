//! Web 面板：静态页、登录鉴权与创建/只读/输入/终止 JSON API。
//!
//! `web_allow_remote=false` 时只绑定 `127.0.0.1`，本机来源免登录；
//! `web_allow_remote=true` 时绑定 `0.0.0.0`，非环回来源必须先通过
//! `/login` 换取内存 session Cookie。浏览器不接触 manager token，所有 RPC
//! 都由本模块直接访问共享状态完成。无 WebSocket/SSE、无外部 CDN。

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Form, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;
use termx_protocol::contract::{
    CreateParams, CreateResult, ErrorCode, ReadParams, ReadResult, ResourcesResult, Session,
    SimpleResult, TranscriptResult, TreeResult,
};
use termx_runtime::RuntimeCatalog;

use crate::{
    config::{RemoteInjectionConfig, generate_token},
    server_current::{
        RpcError, SharedState, web_claim, web_create, web_read, web_resize, web_resources, web_send,
        web_status, web_terminate, web_transcript, web_tree,
    },
};

/// 页面使用的固定输入 lease owner。
pub(crate) const WEB_OWNER: &str = "web";

/// 登录 Cookie 名。
pub const AUTH_COOKIE_NAME: &str = "termx_web";
/// 登录会话有效期（12 小时）。
const AUTH_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// 登录失败提示；静态文案，不拼接用户输入。
const LOGIN_ERROR: &str = "密码错误 / invalid password";

const INDEX_HTML: &str = include_str!("../web_assets/index.html");
const LOGIN_HTML: &str = include_str!("../web_assets/login.html");
const APP_JS: &str = include_str!("../web_assets/app.js");
const STYLE_CSS: &str = include_str!("../web_assets/style.css");
const XTERM_JS: &str = include_str!("../web_assets/xterm.js");
const XTERM_CSS: &str = include_str!("../web_assets/xterm.css");

/// Web 登录状态：配置密码与内存 session token 表。
///
/// session 表只保存 token 与到期时刻，不保存密码或 manager token。
#[derive(Clone)]
pub struct AuthState {
    /// 远程访问所需密码；`None`/空串表示不启用登录（本机免登录）。
    password: Option<Arc<str>>,
    /// token -> 到期时刻。
    sessions: Arc<Mutex<HashMap<String, Instant>>>,
}

impl AuthState {
    /// 用配置密码构造鉴权状态；空白密码视为未配置。
    pub fn new(password: Option<String>) -> Self {
        let password = password
            .map(|password| password.trim().to_string())
            .filter(|password| !password.is_empty())
            .map(Arc::from);
        Self {
            password,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 是否启用登录（配置了非空密码）。
    pub fn requires_login(&self) -> bool {
        self.password.is_some()
    }

    /// 鉴权纯逻辑：环回来源免登录；非环回来源校验 Cookie token 是否有效。
    pub fn authorize(&self, peer: IpAddr, cookie: Option<&str>) -> bool {
        if peer.is_loopback() {
            return true;
        }
        if self.password.is_none() {
            return false;
        }
        let Some(token) = cookie.filter(|value| !value.is_empty()) else {
            return false;
        };
        let now = Instant::now();
        let mut sessions = self.lock_sessions();
        // 惰性清理过期 token，避免表随时间无限增长。
        sessions.retain(|_, expiry| *expiry > now);
        sessions.contains_key(token)
    }

    /// 常量时间比较密码；成功时生成新 token 并写入 session 表。
    pub fn login(&self, password: &str) -> Option<String> {
        if !self.password_matches(password) {
            return None;
        }
        let now = Instant::now();
        let token = generate_token();
        let mut sessions = self.lock_sessions();
        // 惰性清理过期 token，避免表无限增长。
        sessions.retain(|_, expiry| *expiry > now);
        sessions.insert(token.clone(), now + AUTH_TTL);
        Some(token)
    }

    /// 删除指定 token（退出登录）。
    pub fn logout(&self, token: &str) {
        self.lock_sessions().remove(token);
    }

    /// 常量时间比较配置密码与用户输入；长度不同直接失败。
    fn password_matches(&self, provided: &str) -> bool {
        let Some(expected) = self.password.as_deref() else {
            return false;
        };
        let expected = expected.as_bytes();
        let provided = provided.as_bytes();
        expected.len() == provided.len() && bool::from(expected.ct_eq(provided))
    }

    /// 加锁并容忍 poisoning（内部不使用 panic 作为控制流）。
    fn lock_sessions(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Web 面板路由与共享状态。
pub(crate) fn router(
    shared: SharedState,
    runtimes: Arc<RuntimeCatalog>,
    known_hosts_path: PathBuf,
    remote_injection: RemoteInjectionConfig,
    auth: AuthState,
) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", get(logout).post(logout))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style_css))
        .route("/xterm.js", get(xterm_js))
        .route("/xterm.css", get(xterm_css))
        .route("/favicon.ico", get(favicon))
        .route("/api/tree", get(api_tree))
        .route("/api/status", get(api_status))
        .route("/api/read", get(api_read))
        .route("/api/resources", get(api_resources))
        .route("/api/transcript", get(api_transcript))
        .route("/api/claim", post(api_claim))
        .route("/api/create", post(api_create))
        .route("/api/send", post(api_send))
        .route("/api/resize", post(api_resize))
        .route("/api/terminate", post(api_terminate))
        .fallback(api_not_found)
        .with_state(WebState {
            shared,
            runtimes,
            known_hosts_path,
            remote_injection,
            auth: auth.clone(),
        })
        .layer(middleware::from_fn_with_state(auth, auth_middleware))
}

/// 路由状态。
#[derive(Clone)]
struct WebState {
    /// service 共享状态。
    shared: SharedState,
    /// 只读 runtime catalog。
    runtimes: Arc<RuntimeCatalog>,
    /// SSH known_hosts 文件路径。
    known_hosts_path: PathBuf,
    /// 远端注入授权与路径配置。
    remote_injection: RemoteInjectionConfig,
    /// 登录鉴权状态。
    auth: AuthState,
}

/// `GET /api/status` 与 `/api/read` 的定位参数。
#[derive(Debug, Deserialize)]
struct SessionQuery {
    /// `session_id` 或 `path`。
    session: String,
}

/// `GET /api/read` 参数。
#[derive(Debug, Deserialize)]
struct ReadQuery {
    /// `session_id` 或 `path`。
    session: String,
    /// 最后 N 行；缺省 100（`diff=0` 时生效）。
    lines: Option<u32>,
    /// `1` = 返回文本（默认），`0` = 原始 base64。
    text: Option<u8>,
    /// 输出字节游标；`diff=1` 时使用。
    cursor: Option<u64>,
    /// `1` = 按游标增量读取原始 base64，`0` = 按行读取。
    diff: Option<u8>,
}

/// `GET /api/resources` 参数。
#[derive(Debug, Deserialize)]
struct ResourcesQuery {
    /// `session_id` 或 `path`。
    session: String,
    /// `1` = 返回子树聚合。
    subtree: Option<u8>,
}

/// `GET /api/transcript` 参数。
#[derive(Debug, Deserialize)]
struct TranscriptQuery {
    /// `session_id` 或 `path`。
    session: String,
    /// 最多返回的命令记录数；缺省由记录层决定。
    limit: Option<u32>,
}

/// `POST /api/claim` 请求体。
#[derive(Debug, Deserialize)]
struct ClaimBody {
    /// `session_id` 或 `path`。
    session: String,
}

/// `POST /api/send` 请求体。
#[derive(Debug, Deserialize)]
struct SendBody {
    /// `session_id` 或 `path`。
    session: String,
    /// UTF-8 文本。
    text: String,
    /// 追加换行；缺省 `false`。
    #[serde(default)]
    enter: bool,
}

/// `POST /api/resize` 请求体。
#[derive(Debug, Deserialize)]
struct ResizeBody {
    /// `session_id` 或 `path`。
    session: String,
    /// 列数。
    cols: u16,
    /// 行数。
    rows: u16,
}

/// `POST /api/terminate` 请求体。
#[derive(Debug, Deserialize)]
struct TerminateBody {
    /// `session_id` 或 `path`。
    session: String,
    /// 同时终止子树；缺省 `false`。
    #[serde(default)]
    subtree: bool,
}

/// 统一 JSON 错误：`{error:{code,message}}`。
struct ApiError {
    /// HTTP 状态。
    status: StatusCode,
    /// snake_case 协议错误码。
    code: String,
    /// 可读说明（中英成对）。
    message: String,
}

impl From<RpcError> for ApiError {
    fn from(error: RpcError) -> Self {
        let status = match error.code {
            ErrorCode::BadRequest | ErrorCode::UnsupportedInNative => StatusCode::BAD_REQUEST,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::AlreadyTerminal | ErrorCode::SessionExists => StatusCode::CONFLICT,
            ErrorCode::PermissionDenied => StatusCode::FORBIDDEN,
            ErrorCode::LimitExceeded => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::DepthBlocked | ErrorCode::ResourceBlocked => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            code: code_name(error.code),
            message: error.message,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "error": { "code": self.code, "message": self.message }
        }));
        (self.status, body).into_response()
    }
}

/// 把查询串解析失败转换成统一 JSON 错误。
fn query_value<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    query.map(|Query(value)| value).map_err(|rejection| {
        let status = rejection.status();
        let message = rejection.body_text();
        ApiError {
            status,
            code: "bad_request".to_string(),
            message,
        }
    })
}

/// 把 JSON 请求体解析失败转换成统一 JSON 错误。
fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value).map_err(|rejection| {
        let status = rejection.status();
        let message = rejection.body_text();
        ApiError {
            status,
            code: "bad_request".to_string(),
            message,
        }
    })
}

/// 协议错误码的 snake_case 名称。
fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "internal".to_string())
}

/// `GET /`：内嵌单页。
async fn index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
}

/// `GET /app.js`。
async fn app_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        APP_JS,
    )
}

/// `GET /style.css`。
async fn style_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

/// `GET /xterm.js`。
async fn xterm_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        XTERM_JS,
    )
}

/// `GET /xterm.css`。
async fn xterm_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], XTERM_CSS)
}

/// `GET /favicon.ico`：避免浏览器 404。
async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// 鉴权中间件：环回来源直通；非环回来源校验登录 Cookie。
///
/// 登录页、退出与 favicon 不受阻；`/api/*` 未登录返回统一 JSON 401，
/// 其余页面请求重定向到 `/login`。不读取 `X-Forwarded-For` 等可伪造头。
async fn auth_middleware(
    State(auth): State<AuthState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if matches!(path.as_str(), "/login" | "/logout" | "/favicon.ico") {
        return next.run(request).await;
    }
    let cookie = cookie_token(request.headers());
    if auth.authorize(peer.ip(), cookie.as_deref()) {
        return next.run(request).await;
    }
    if path.starts_with("/api/") {
        return ApiError {
            status: StatusCode::UNAUTHORIZED,
            code: "auth_failed".to_string(),
            message: "请先登录 / login required".to_string(),
        }
        .into_response();
    }
    Redirect::to("/login").into_response()
}

/// `GET /login`：未配置密码时直接回到首页（本机免登录）。
async fn login_page(State(state): State<WebState>) -> Response {
    if state.auth.requires_login() {
        Html(render_login(None)).into_response()
    } else {
        Redirect::to("/").into_response()
    }
}

/// `POST /login` 表单。
#[derive(Debug, Deserialize)]
struct LoginForm {
    /// 用户输入的登录密码。
    password: String,
}

/// `POST /login`：常量时间校验密码，成功写入内存 session 并设 Cookie。
async fn login_submit(State(state): State<WebState>, Form(form): Form<LoginForm>) -> Response {
    if !state.auth.requires_login() {
        return Redirect::to("/").into_response();
    }
    let Some(token) = state.auth.login(&form.password) else {
        return (
            StatusCode::UNAUTHORIZED,
            Html(render_login(Some(LOGIN_ERROR))),
        )
            .into_response();
    };
    let mut response = Redirect::to("/").into_response();
    if let Ok(value) = HeaderValue::from_str(&session_cookie(&token)) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// `GET|POST /logout`：删除 session 并清 Cookie，随后回到登录页。
async fn logout(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_token(&headers) {
        state.auth.logout(&token);
    }
    let mut response = Redirect::to("/login").into_response();
    if let Ok(value) = HeaderValue::from_str(&clear_cookie()) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// 渲染登录页；`error` 为固定文案，不拼接用户输入。
fn render_login(error: Option<&str>) -> String {
    let block = error.map_or_else(String::new, |message| {
        format!("<p class=\"error\" role=\"alert\">{message}</p>")
    });
    LOGIN_HTML.replace("{{ERROR}}", &block)
}

/// 登录成功后的 Cookie；HTTP 下不设置 `Secure`。
fn session_cookie(token: &str) -> String {
    format!("{AUTH_COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/")
}

/// 清除登录 Cookie。
fn clear_cookie() -> String {
    format!("{AUTH_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

/// 手写 `Cookie` 头解析：取指定名字的值，忽略其它 Cookie。
fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == AUTH_COOKIE_NAME)
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// `GET /api/tree`。
async fn api_tree(State(state): State<WebState>) -> Json<TreeResult> {
    Json(web_tree(&state.shared))
}

/// `GET /api/status?session=<id|path>`。
async fn api_status(
    State(state): State<WebState>,
    query: Result<Query<SessionQuery>, QueryRejection>,
) -> Result<Json<Session>, ApiError> {
    let query = query_value(query)?;
    web_status(&state.shared, &query.session)
        .map(Json)
        .map_err(ApiError::from)
}

/// `GET /api/read?session=<id|path>&diff=1&cursor=0`（或 `lines=100&text=1`）。
///
/// `diff=1` 时只按游标增量返回原始 base64，供 xterm 直接写字节；
/// 否则保持按行读取的文本/原始模式。
async fn api_read(
    State(state): State<WebState>,
    query: Result<Query<ReadQuery>, QueryRejection>,
) -> Result<Json<ReadResult>, ApiError> {
    let query = query_value(query)?;
    let cursor = query.cursor.unwrap_or(0);
    let diff = query.diff == Some(1);
    let params = if diff {
        ReadParams {
            diff: Some(true),
            text: Some(false),
            ..ReadParams::default()
        }
    } else {
        ReadParams {
            lines: Some(query.lines.unwrap_or(100)),
            text: Some(query.text.is_none_or(|text| text != 0)),
            ..ReadParams::default()
        }
    };
    web_read(&state.shared, &query.session, cursor, &params)
        .map(Json)
        .map_err(ApiError::from)
}

/// `GET /api/resources?session=<id|path>&subtree=1`。
async fn api_resources(
    State(state): State<WebState>,
    query: Result<Query<ResourcesQuery>, QueryRejection>,
) -> Result<Json<ResourcesResult>, ApiError> {
    let query = query_value(query)?;
    web_resources(&state.shared, &query.session, query.subtree == Some(1))
        .map(Json)
        .map_err(ApiError::from)
}

/// `GET /api/transcript?session=<id|path>&limit=N`；native 明确返回 400。
async fn api_transcript(
    State(state): State<WebState>,
    query: Result<Query<TranscriptQuery>, QueryRejection>,
) -> Result<Json<TranscriptResult>, ApiError> {
    let query = query_value(query)?;
    web_transcript(&state.shared, &query.session, query.limit)
        .map(Json)
        .map_err(ApiError::from)
}

/// `POST /api/create`：body 直接为 `CreateParams`，复用 `session.create` 路径。
///
/// 同时支持 local / runtime / SSH；容器直连仍由 `session.create` 明确拒绝。
async fn api_create(
    State(state): State<WebState>,
    body: Result<Json<CreateParams>, JsonRejection>,
) -> Result<Json<CreateResult>, ApiError> {
    let params = json_body(body)?;
    web_create(
        &state.shared,
        Arc::clone(&state.runtimes),
        state.known_hosts_path.clone(),
        state.remote_injection.clone(),
        params,
    )
    .map(Json)
    .map_err(ApiError::from)
}

/// `POST /api/claim`：固定 owner `web`，不 force 抢占。
async fn api_claim(
    State(state): State<WebState>,
    body: Result<Json<ClaimBody>, JsonRejection>,
) -> Result<Json<SimpleResult>, ApiError> {
    let body = json_body(body)?;
    web_claim(&state.shared, &body.session, WEB_OWNER)
        .map(Json)
        .map_err(ApiError::from)
}

/// `POST /api/send`。
async fn api_send(
    State(state): State<WebState>,
    body: Result<Json<SendBody>, JsonRejection>,
) -> Result<Json<SimpleResult>, ApiError> {
    let body = json_body(body)?;
    web_send(
        &state.shared,
        &body.session,
        WEB_OWNER,
        &body.text,
        body.enter,
    )
    .map(Json)
    .map_err(ApiError::from)
}

/// `POST /api/resize`：不要求 lease，与 `session.resize` 一致。
async fn api_resize(
    State(state): State<WebState>,
    body: Result<Json<ResizeBody>, JsonRejection>,
) -> Result<Json<SimpleResult>, ApiError> {
    let body = json_body(body)?;
    web_resize(&state.shared, &body.session, body.cols, body.rows)
        .map(Json)
        .map_err(ApiError::from)
}

/// `POST /api/terminate`。
async fn api_terminate(
    State(state): State<WebState>,
    body: Result<Json<TerminateBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let body = json_body(body)?;
    let result = web_terminate(&state.shared, &body.session, body.subtree).map_err(ApiError::from)?;
    Ok(Json(json!({ "ok": result.ok })))
}

/// 未知路径：统一 JSON 错误。
async fn api_not_found() -> ApiError {
    ApiError {
        status: StatusCode::NOT_FOUND,
        code: "not_found".to_string(),
        message: "路径不存在 / route not found".to_string(),
    }
}
