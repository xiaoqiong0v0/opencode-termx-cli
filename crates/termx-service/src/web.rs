//! 本机最小 Web 面板：静态页 + 创建/只读/输入/终止 JSON API。
//!
//! 只在 `127.0.0.1` 上由 [`crate::CurrentService`] 绑定；浏览器不接触 token，
//! 所有 RPC 都由本模块直接访问共享状态完成。无 WebSocket/SSE、无外部 CDN。

use std::{path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use termx_protocol::contract::{
    CreateParams, CreateResult, ErrorCode, ReadParams, ReadResult, ResourcesResult, Session,
    SimpleResult, TranscriptResult, TreeResult,
};
use termx_runtime::RuntimeCatalog;

use crate::{
    config::RemoteInjectionConfig,
    server_current::{
        RpcError, SharedState, web_claim, web_create, web_read, web_resize, web_resources, web_send,
        web_status, web_terminate, web_transcript, web_tree,
    },
};

/// 页面使用的固定输入 lease owner。
const WEB_OWNER: &str = "web";

const INDEX_HTML: &str = include_str!("../web_assets/index.html");
const APP_JS: &str = include_str!("../web_assets/app.js");
const STYLE_CSS: &str = include_str!("../web_assets/style.css");
const XTERM_JS: &str = include_str!("../web_assets/xterm.js");
const XTERM_CSS: &str = include_str!("../web_assets/xterm.css");

/// Web 面板路由与共享状态。
pub(crate) fn router(
    shared: SharedState,
    runtimes: Arc<RuntimeCatalog>,
    known_hosts_path: PathBuf,
    remote_injection: RemoteInjectionConfig,
) -> Router {
    Router::new()
        .route("/", get(index))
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
        })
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
