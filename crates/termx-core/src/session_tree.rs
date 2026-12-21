//! M1-S2a 纯内存会话树：路径树、生命周期、事件日志、输出环形缓冲、`read` 与输入 lease。
//!
//! 本模块只做内存层，不接进程 / PTY / service；
//! 对外类型取自 [`termx_protocol::contract`]，供 S3/S4 复用。契约依据
//! `docs/specs/PROTOCOL.md`（§5 对象、§6 生命周期、§8.4 `read`、§9 事件、§10
//! 会话树、§12 游标、§13 背压、§17 终态后操作）。
//!
//! 关键不变量：
//! - 每会话事件 `seq` 从 1 起单调递增；`output` 事件可因背压丢弃，状态 / 终态 /
//!   警告 / lease 事件永不丢弃。
//! - `cursor` 是**输出字节位置**（不是 `seq`）；环形丢弃后 `start_cursor` 前进，
//!   `read --diff` 跨过丢弃区间时返回 `dropped` 与区间，不伪装连续。
//! - 会话 `path` 全局唯一且不可变；同名创建未带 `force` 返回 `session_exists`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use regex::bytes::Regex as BytesRegex;
use termx_protocol::contract::{
    AttachView, CreateParams, DroppedRange, ErrorCode, Event, EventKind, ExecResult, LeaseAction,
    Limits, READ_BUFFER_BYTES, ReadParams, ReadResult, Resources, ResourcesResult, RuntimeSource,
    Session, SessionPhase, SessionRef, SessionRuntime, SessionState, Severity, SimpleResult,
    Snapshot, TranscriptResult, Warning,
};
use termx_protocol::shell_events::{ShellEvent, ShellEventKind};
use time::OffsetDateTime;

use crate::ManagedTranscript;

/// 根会话未给 `name` 时的默认路径段。
const DEFAULT_SEGMENT: &str = "default";

/// `attach(view="screen")` 占位快照的默认列数（M1 内容不可依赖）。
const DEFAULT_SNAPSHOT_COLS: u16 = 80;

/// `attach(view="screen")` 占位快照的默认行数（M1 内容不可依赖）。
const DEFAULT_SNAPSHOT_ROWS: u16 = 24;

/// 会话树操作错误；由 service 层映射为协议错误码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTreeError {
    /// 参数缺失或不合法。
    BadRequest(String),
    /// 会话不存在。
    NotFound,
    /// 同名且未带 `force`。
    SessionExists,
    /// 对终态会话做写操作。
    AlreadyTerminal,
    /// 非 lease owner 或权限不足。
    PermissionDenied,
    /// 超过会话数上限。
    LimitExceeded,
    /// 超过深度硬上限且未授权。
    DepthBlocked,
    /// 超过资源硬上限且未授权。
    ResourceBlocked,
}

impl fmt::Display for SessionTreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(reason) => {
                write!(formatter, "请求参数非法 / Invalid request: {reason}")
            }
            Self::NotFound => write!(formatter, "会话不存在 / Session not found"),
            Self::SessionExists => write!(formatter, "同名会话已存在 / Session already exists"),
            Self::AlreadyTerminal => write!(
                formatter,
                "会话已终止，拒绝写操作 / Session already terminal; write rejected"
            ),
            Self::PermissionDenied => write!(
                formatter,
                "非输入 lease owner 或权限不足 / Not the input lease owner or insufficient permission"
            ),
            Self::LimitExceeded => {
                write!(formatter, "超过会话数上限 / Session count limit exceeded")
            }
            Self::DepthBlocked => write!(formatter, "超过深度硬上限 / Depth hard limit exceeded"),
            Self::ResourceBlocked => {
                write!(formatter, "超过资源硬上限 / Resource hard limit exceeded")
            }
        }
    }
}

impl std::error::Error for SessionTreeError {}

/// 创建结果：新建会话与创建过程中产生的警告（同时已写入事件日志）。
#[derive(Debug, Clone, PartialEq)]
pub struct CreateOutcome {
    /// 新建会话。
    pub session: Session,
    /// 创建过程中的警告。
    pub warnings: Vec<Warning>,
}

/// `attach` 快照：会话、事件基线 `seq`、输出游标、按需回放的事件与屏幕占位快照。
#[derive(Debug, Clone, PartialEq)]
pub struct AttachSnapshot {
    /// 会话对象。
    pub session: Session,
    /// 当前最后事件 `seq`。
    pub seq: u64,
    /// 当前输出字节游标。
    pub cursor: u64,
    /// `since_seq` 之后的事件；缺省为空。
    pub events: Vec<Event>,
    /// `view="screen"` 时的占位快照。
    pub snapshot: Option<Snapshot>,
}

/// 一次 `append_output` 因超容量丢弃的输出区间（事件 `seq` 与字节数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DropInfo {
    /// 被丢输出事件的最小 `seq`。
    from_seq: u64,
    /// 被丢输出事件的最大 `seq`。
    to_seq: u64,
    /// 被丢字节数。
    bytes: u64,
}

/// 输出环形缓冲中的一个原始输出块，记录其对应 `output` 事件的 `seq`。
#[derive(Debug, Clone)]
struct OutputChunk {
    /// 对应 `output` 事件序号。
    seq: u64,
    /// 原始字节。
    data: Vec<u8>,
}
/// 每会话输出环形缓冲：按字节容量保留最近输出，`cursor` 为字节位置。
#[derive(Debug, Clone)]
struct OutputBuffer {
    /// 容量（字节）。
    capacity: u64,
    /// 首字节的输出字节位置（已丢弃字节数）。
    start_cursor: u64,
    /// 末字节之后的输出字节位置（累计追加字节数）。
    end_cursor: u64,
    /// 保留的输出块，按追加顺序。
    chunks: VecDeque<OutputChunk>,
}

impl OutputBuffer {
    /// 以给定字节容量创建空缓冲。
    fn new(capacity: u64) -> Self {
        Self {
            capacity,
            start_cursor: 0,
            end_cursor: 0,
            chunks: VecDeque::new(),
        }
    }

    /// 当前首字节的输出字节位置。
    fn start_cursor(&self) -> u64 {
        self.start_cursor
    }

    /// 当前末字节之后的输出字节位置。
    fn end_cursor(&self) -> u64 {
        self.end_cursor
    }

    /// 保留的字节总数。
    fn retained_len(&self) -> u64 {
        self.end_cursor - self.start_cursor
    }

    /// 追加一块输出并推进游标；超容量时丢最旧块并返回丢弃区间。
    ///
    /// 始终保留最新块（即使单块大于容量），避免超大输出被直接丢弃。
    fn push(&mut self, seq: u64, data: &[u8]) -> Option<DropInfo> {
        self.end_cursor = self.end_cursor.saturating_add(data.len() as u64);
        self.chunks.push_back(OutputChunk {
            seq,
            data: data.to_vec(),
        });

        let mut dropped: Option<DropInfo> = None;
        while self.retained_len() > self.capacity && self.chunks.len() > 1 {
            let removed = self.chunks.pop_front().expect("len > 1 时必然存在");
            self.start_cursor = self.start_cursor.saturating_add(removed.data.len() as u64);
            let bytes = removed.data.len() as u64;
            dropped = Some(match dropped {
                None => DropInfo {
                    from_seq: removed.seq,
                    to_seq: removed.seq,
                    bytes,
                },
                Some(mut info) => {
                    info.from_seq = info.from_seq.min(removed.seq);
                    info.to_seq = info.to_seq.max(removed.seq);
                    info.bytes = info.bytes.saturating_add(bytes);
                    info
                }
            });
        }
        dropped
    }

    /// 拼接全部保留字节。
    fn retained_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.retained_len() as usize);
        for chunk in &self.chunks {
            out.extend_from_slice(&chunk.data);
        }
        out
    }

    /// 从绝对字节位置 `abs_cursor` 取到末尾；低于 `start_cursor` 的部分自然缺失。
    fn slice_from(&self, abs_cursor: u64) -> Vec<u8> {
        let mut skip = abs_cursor.saturating_sub(self.start_cursor);
        let mut out = Vec::new();
        for chunk in &self.chunks {
            let len = chunk.data.len() as u64;
            if skip >= len {
                skip -= len;
                continue;
            }
            out.extend_from_slice(&chunk.data[skip as usize..]);
            skip = 0;
        }
        out
    }
}
/// 每会话事件日志：单调 `seq`，`output` 事件可被背压移除，其余事件永久保留。
#[derive(Debug, Clone)]
struct EventLog {
    /// 所属会话 id，写入事件信封。
    session_id: String,
    /// 下一条事件的序号（从 1 开始）。
    next_seq: u64,
    /// 已保留事件，按 `seq` 升序。
    records: VecDeque<Event>,
}

impl EventLog {
    /// 为给定会话创建空日志，`seq` 从 1 开始。
    fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            next_seq: 1,
            records: VecDeque::new(),
        }
    }

    /// 写入一条事件并返回其 `seq`。
    fn emit(&mut self, kind: EventKind, ts: &str) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.records.push_back(Event {
            session_id: self.session_id.clone(),
            seq,
            ts: ts.to_string(),
            kind,
        });
        seq
    }

    /// 最后一个事件的 `seq`；从未写入时为 0。
    fn last_seq(&self) -> u64 {
        self.next_seq - 1
    }

    /// 返回 `seq > since` 的事件快照。
    fn events_since(&self, since: u64) -> Vec<Event> {
        self.records
            .iter()
            .filter(|event| event.seq > since)
            .cloned()
            .collect()
    }

    /// 从日志移除 `[from_seq, to_seq]` 内的 `output` 事件（仅背压使用）。
    fn drop_output(&mut self, from_seq: u64, to_seq: u64) {
        self.records.retain(|event| {
            !(matches!(&event.kind, EventKind::Output { .. })
                && event.seq >= from_seq
                && event.seq <= to_seq)
        });
    }
}

/// 单会话条目：会话对象 + 输出环 + 事件日志 + lease 与会话配置。
#[derive(Debug, Clone)]
struct SessionEntry {
    /// 会话对象。
    session: Session,
    /// 输出环形缓冲。
    output: OutputBuffer,
    /// 事件日志。
    events: EventLog,
    /// 输入 lease owner。
    lease: Option<String>,
    /// 空闲超时（ms），0 表示永不；S2a 仅存储，S3 由 ticker 使用。
    #[allow(dead_code)]
    idle_timeout_ms: u64,
    /// 并发一次性子会话数；S2a 仅存储，S4 使用。
    #[allow(dead_code)]
    one_shot_children: u32,
    /// 已广播过的资源阈值警告：code -> severity。
    resource_warned: HashMap<String, String>,
    /// 事件驱动命令记录；仅受管（injected）会话启用。
    managed: Option<ManagedTranscript>,
}

/// 纯内存会话树。
#[derive(Debug)]
pub struct SessionTree {
    /// 限额配置。
    limits: Limits,
    /// 每会话输出环形缓冲字节容量。
    read_buffer_bytes: u64,
    /// `session_id` -> 条目。
    sessions: HashMap<String, SessionEntry>,
    /// `path` -> `session_id`。
    paths: HashMap<String, String>,
}

impl Default for SessionTree {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl SessionTree {
    /// 以默认输出缓冲容量（[`READ_BUFFER_BYTES`]）创建会话树。
    pub fn new(limits: Limits) -> Self {
        Self::with_read_buffer(limits, READ_BUFFER_BYTES)
    }

    /// 以显式输出缓冲字节容量创建会话树。
    pub fn with_read_buffer(limits: Limits, read_buffer_bytes: u64) -> Self {
        Self {
            limits,
            read_buffer_bytes,
            sessions: HashMap::new(),
            paths: HashMap::new(),
        }
    }

    /// 当前限额配置。
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    /// 创建会话；`id` 由调用方生成，便于测试与上层分配。
    ///
    /// `parent` 用 [`SessionRef`] 解析（id 优先、path 其次）；`path` 由父路径 +
    /// `name`（或下一个未占用序号）生成。深度 / 会话数超硬上限且未授权时阻断。
    /// 每新建一层（`depth >= 1`）生成 `depth_warning`，同时写入结果、会话与事件日志。
    pub fn create_with_id(
        &mut self,
        id: String,
        params: CreateParams,
        now: &str,
    ) -> Result<CreateOutcome, SessionTreeError> {
        params.validate().map_err(SessionTreeError::BadRequest)?;

        // `session_id` 是主键：与路径不同，重复 id 不允许 `force` 覆盖，避免静默丢会话。
        if self.sessions.contains_key(&id) {
            return Err(SessionTreeError::SessionExists);
        }

        let (parent_id, parent_path, depth) = match &params.parent {
            Some(reference) => {
                if reference.is_empty() {
                    return Err(SessionTreeError::BadRequest(
                        "parent 需要 session_id 或 path / parent requires session_id or path"
                            .to_string(),
                    ));
                }
                let resolved = self.resolve(reference)?;
                let entry = self
                    .sessions
                    .get(&resolved)
                    .ok_or(SessionTreeError::NotFound)?;
                let depth = entry.session.depth.saturating_add(1);
                (Some(resolved), Some(entry.session.path.clone()), depth)
            }
            None => (None, None, 0),
        };

        if depth >= self.limits.max_depth && params.allow_depth != Some(true) {
            return Err(SessionTreeError::DepthBlocked);
        }

        let segment = match params.name.as_deref() {
            Some(name) => {
                validate_segment(name)?;
                name.to_string()
            }
            None => match &parent_id {
                Some(pid) => self.next_child_segment(pid),
                None => DEFAULT_SEGMENT.to_string(),
            },
        };
        let path = match &parent_path {
            Some(parent) => format!("{parent}/{segment}"),
            None => segment,
        };

        let existing = self.paths.get(&path).cloned();
        if existing.is_some() && params.force != Some(true) {
            return Err(SessionTreeError::SessionExists);
        }

        let replacing = existing.is_some();
        let projected = self.sessions.len() + usize::from(!replacing);
        if projected > self.limits.max_sessions as usize && params.allow_resource != Some(true) {
            return Err(SessionTreeError::LimitExceeded);
        }

        if let Some(old_id) = existing {
            if let Some(entry) = self.sessions.get_mut(&old_id) {
                terminate_entry(entry, now);
            }
            self.sessions.remove(&old_id);
            self.paths.remove(&path);
        }

        let tty = params.tty.unwrap_or(true);
        let runtime_id = params
            .runtime_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        let mut warnings = Vec::new();
        if depth >= 1 {
            warnings.push(Warning {
                code: "depth_warning".to_string(),
                severity: Severity::Warn,
                session_id: id.clone(),
                depth,
                metrics: serde_json::json!({}),
                message: format!(
                    "会话深度为 {depth}，每增加一层都会占用独立 PTY 与资源 / Session depth is {depth}; each nested level consumes its own PTY and resources"
                ),
            });
        }

        let session = Session {
            session_id: id.clone(),
            parent: parent_id,
            depth,
            path: path.clone(),
            state: SessionState::Created,
            phase: Some(SessionPhase::Spawn),
            tty,
            runtime: SessionRuntime {
                id: runtime_id,
                version: None,
                sha256: None,
                source: RuntimeSource::Local,
            },
            resources: Resources {
                pty: tty,
                processes: 0,
                rss_bytes: 0,
                fds: 0,
                children: 0,
            },
            created_at: now.to_string(),
            last_activity_at: now.to_string(),
            warnings: warnings.clone(),
        };

        let mut events = EventLog::new(id.clone());
        events.emit(
            EventKind::SessionCreated {
                session: session.clone(),
            },
            now,
        );
        for warning in &warnings {
            events.emit(
                EventKind::DepthWarning {
                    code: warning.code.clone(),
                    severity: warning.severity,
                    depth: warning.depth,
                    message: warning.message.clone(),
                },
                now,
            );
        }

        let entry = SessionEntry {
            session: session.clone(),
            output: OutputBuffer::new(self.read_buffer_bytes),
            events,
            lease: None,
            idle_timeout_ms: params.idle_timeout.unwrap_or(0),
            one_shot_children: 0,
            resource_warned: HashMap::new(),
            managed: None,
        };
        self.sessions.insert(id.clone(), entry);
        self.paths.insert(path, id);

        Ok(CreateOutcome { session, warnings })
    }

    /// 计算父会话下最小的未占用正整数路径段（从 1 开始）。
    fn next_child_segment(&self, parent_id: &str) -> String {
        let mut used = HashSet::new();
        for entry in self.sessions.values() {
            if entry.session.parent.as_deref() != Some(parent_id) {
                continue;
            }
            if let Some((_, segment)) = entry.session.path.rsplit_once('/') {
                if let Ok(number) = segment.parse::<u64>() {
                    if number >= 1 {
                        used.insert(number);
                    }
                }
            }
        }
        let mut next = 1u64;
        while used.contains(&next) {
            next += 1;
        }
        next.to_string()
    }
    /// 解析会话定位：`session_id` 优先、`path` 其次；双缺 `BadRequest`、解析不到 `NotFound`。
    pub fn resolve(&self, reference: &SessionRef) -> Result<String, SessionTreeError> {
        if reference.is_empty() {
            return Err(SessionTreeError::BadRequest(
                "需要 session_id 或 path / session_id or path required".to_string(),
            ));
        }
        if let Some(id) = &reference.session_id {
            if self.sessions.contains_key(id) {
                return Ok(id.clone());
            }
            return Err(SessionTreeError::NotFound);
        }
        let path = reference
            .path
            .as_deref()
            .ok_or(SessionTreeError::NotFound)?;
        self.paths
            .get(path)
            .cloned()
            .ok_or(SessionTreeError::NotFound)
    }

    /// 返回 `seq > since` 的事件快照。
    pub fn events_since(&self, id: &str, since: u64) -> Result<Vec<Event>, SessionTreeError> {
        let entry = self.sessions.get(id).ok_or(SessionTreeError::NotFound)?;
        Ok(entry.events.events_since(since))
    }

    /// 组装 attach 快照：`seq` 为最后事件序号、`cursor` 为输出字节位置。
    ///
    /// `since_seq` 给定时回放其后事件，缺省不回放；`view=screen` 返回占位快照
    /// （M1 `content` 为空，不可依赖）。
    pub fn attach_snapshot(
        &self,
        id: &str,
        since_seq: Option<u64>,
        view: AttachView,
    ) -> Result<AttachSnapshot, SessionTreeError> {
        let entry = self.sessions.get(id).ok_or(SessionTreeError::NotFound)?;
        let seq = entry.events.last_seq();
        let cursor = entry.output.end_cursor();
        let events = since_seq
            .map(|since| entry.events.events_since(since))
            .unwrap_or_default();
        let snapshot = match view {
            AttachView::Screen => Some(Snapshot {
                cols: DEFAULT_SNAPSHOT_COLS,
                rows: DEFAULT_SNAPSHOT_ROWS,
                seq,
                content: None,
            }),
            AttachView::Events => None,
        };
        Ok(AttachSnapshot {
            session: entry.session.clone(),
            seq,
            cursor,
            events,
            snapshot,
        })
    }

    /// 追加输出：分配 `output` 事件 `seq`，超容量时丢最旧块并发 `output_dropped`。
    ///
    /// 终态后拒绝新输出（`AlreadyTerminal`），不产生事件。
    pub fn append_output(
        &mut self,
        id: &str,
        bytes: &[u8],
        ts: &str,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let seq = entry.events.emit(
            EventKind::Output {
                data: BASE64.encode(bytes),
            },
            ts,
        );
        if let Some(drop) = entry.output.push(seq, bytes) {
            entry.events.drop_output(drop.from_seq, drop.to_seq);
            entry.events.emit(
                EventKind::OutputDropped {
                    from_seq: drop.from_seq,
                    to_seq: drop.to_seq,
                    bytes: drop.bytes,
                },
                ts,
            );
        }
        entry.session.last_activity_at = ts.to_string();
        Ok(())
    }
    /// `read`：`lines` / `diff` / `grep` 三选一，缺省 `lines`（最后 100 行）。
    ///
    /// `cursor` 为输出字节位置；`diff` 返回新游标，跨过已丢区间时 `dropped=true`
    /// 并给出区间。`text=true` 时剥离 ANSI 并以 utf8 返回，否则 base64 原始字节。
    /// S2a 不执行 `delay` / `lag` 等待，但仍校验其值域。
    pub fn read(
        &self,
        id: &str,
        cursor: u64,
        params: &ReadParams,
    ) -> Result<ReadResult, SessionTreeError> {
        params.validate().map_err(SessionTreeError::BadRequest)?;
        let entry = self.sessions.get(id).ok_or(SessionTreeError::NotFound)?;
        let text = params.text.unwrap_or(false);
        if params.grep.is_some() {
            return read_grep(&entry.output, params, text);
        }
        if params.diff == Some(true) {
            return Ok(read_diff(&entry.output, cursor, text));
        }
        Ok(read_lines(
            &entry.output,
            params.effective_lines() as usize,
            text,
        ))
    }
    /// `created → running`：发 `session.started` 并清除 `phase`。
    pub fn mark_started(&mut self, id: &str, ts: &str) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        if entry.session.state == SessionState::Created {
            entry.session.state = SessionState::Running;
            entry.session.phase = None;
            entry.session.last_activity_at = ts.to_string();
            entry.events.emit(EventKind::SessionStarted {}, ts);
        }
        Ok(())
    }

    /// 自然退出：仅从非终态进入 `exited`，终态事件只发一次。
    pub fn mark_exited(
        &mut self,
        id: &str,
        exit_code: i32,
        ts: &str,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        finish_terminal(
            entry,
            SessionState::Exited,
            EventKind::Exited { exit_code },
            ts,
        )
    }

    /// 中断终态：仅从非终态进入 `interrupted`。
    pub fn mark_interrupted(
        &mut self,
        id: &str,
        signal: &str,
        source: &str,
        ts: &str,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        finish_terminal(
            entry,
            SessionState::Interrupted,
            EventKind::Interrupted {
                signal: signal.to_string(),
                source: source.to_string(),
            },
            ts,
        )
    }

    /// 失败终态：仅从非终态进入 `error`。
    pub fn mark_error(
        &mut self,
        id: &str,
        code: ErrorCode,
        message: &str,
        ts: &str,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        finish_terminal(
            entry,
            SessionState::Error,
            EventKind::Error {
                code,
                message: message.to_string(),
            },
            ts,
        )
    }
    /// 取得输入 lease；已有 owner 且非 `force` 返回 `PermissionDenied`。
    ///
    /// `force` 抢占时先广播 `revoked` 再广播 `acquired`；同一 owner 重复 claim 无事件。
    pub fn claim(
        &mut self,
        id: &str,
        owner: &str,
        force: bool,
    ) -> Result<SimpleResult, SessionTreeError> {
        let ts = crate::now_rfc3339();
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let previous = entry.lease.clone();
        match previous.as_deref() {
            Some(current) if current == owner => return Ok(SimpleResult { ok: true }),
            Some(_) if !force => return Err(SessionTreeError::PermissionDenied),
            Some(current) => {
                entry.events.emit(
                    EventKind::LeaseChanged {
                        action: LeaseAction::Revoked,
                        owner: owner.to_string(),
                        previous_owner: Some(current.to_string()),
                    },
                    &ts,
                );
            }
            None => {}
        }
        entry.lease = Some(owner.to_string());
        entry.events.emit(
            EventKind::LeaseChanged {
                action: LeaseAction::Acquired,
                owner: owner.to_string(),
                previous_owner: previous,
            },
            &ts,
        );
        entry.session.last_activity_at = ts;
        Ok(SimpleResult { ok: true })
    }

    /// 释放输入 lease；非 owner 返回 `PermissionDenied`。
    pub fn release(&mut self, id: &str, owner: &str) -> Result<SimpleResult, SessionTreeError> {
        let ts = crate::now_rfc3339();
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        if entry.lease.as_deref() != Some(owner) {
            return Err(SessionTreeError::PermissionDenied);
        }
        entry.lease = None;
        entry.events.emit(
            EventKind::LeaseChanged {
                action: LeaseAction::Released,
                owner: owner.to_string(),
                previous_owner: None,
            },
            &ts,
        );
        entry.session.last_activity_at = ts;
        Ok(SimpleResult { ok: true })
    }

    /// 发送输入：S2a 只校验 lease 与参数，不写进程。
    pub fn send(
        &mut self,
        id: &str,
        owner: &str,
        data: Option<&str>,
        text: Option<&str>,
        enter: bool,
    ) -> Result<SimpleResult, SessionTreeError> {
        let ts = crate::now_rfc3339();
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        if entry.lease.as_deref() != Some(owner) {
            return Err(SessionTreeError::PermissionDenied);
        }
        if data.is_none() && text.is_none() {
            return Err(SessionTreeError::BadRequest(
                "send 需要 data 或 text / send requires data or text".to_string(),
            ));
        }
        let _ = enter;
        entry.session.last_activity_at = ts;
        Ok(SimpleResult { ok: true })
    }

    /// 缩放：S2a 只做终态校验，`tty=false` 视为空操作。
    pub fn resize(
        &mut self,
        id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<SimpleResult, SessionTreeError> {
        let ts = crate::now_rfc3339();
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let _ = (cols, rows);
        entry.session.last_activity_at = ts;
        Ok(SimpleResult { ok: true })
    }

    /// 信号：S2a 只做终态校验，不真正发送。
    pub fn signal(&mut self, id: &str, signal: &str) -> Result<SimpleResult, SessionTreeError> {
        let ts = crate::now_rfc3339();
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let _ = signal;
        entry.session.last_activity_at = ts;
        Ok(SimpleResult { ok: true })
    }

    /// 终止会话：终态幂等返回 ok；`subtree=true` 同时终止整棵子树（interrupted/terminate）。
    pub fn terminate(&mut self, id: &str, subtree: bool) -> Result<SimpleResult, SessionTreeError> {
        let ts = crate::now_rfc3339();
        let target_path = {
            let entry = self.sessions.get(id).ok_or(SessionTreeError::NotFound)?;
            entry.session.path.clone()
        };
        let mut ids = vec![id.to_string()];
        if subtree {
            let prefix = format!("{target_path}/");
            for (session_id, entry) in &self.sessions {
                if entry.session.path.starts_with(&prefix) {
                    ids.push(session_id.clone());
                }
            }
        }
        for session_id in ids {
            if let Some(entry) = self.sessions.get_mut(&session_id) {
                terminate_entry(entry, &ts);
            }
        }
        Ok(SimpleResult { ok: true })
    }
}
impl SessionTree {
    /// 直接移除单个会话（同时清理其 `path` 别名），不触碰其他会话。
    ///
    /// 仅供 `session.run` 自动删除一次性会话使用；与 `terminate` / `prune` 不同，
    /// 这里不改变任何生命周期状态、不发事件，也不递归处理子树。移除成功返回
    /// `true`，会话不存在返回 `false`。
    pub fn remove(&mut self, id: &str) -> bool {
        match self.sessions.remove(id) {
            Some(entry) => {
                self.paths.remove(&entry.session.path);
                true
            }
            None => false,
        }
    }

    /// 按 `path` 排序返回会话；`states` 给定时只返回对应状态。
    pub fn tree(&self, states: Option<&[SessionState]>) -> Vec<Session> {
        let mut sessions: Vec<Session> = self
            .sessions
            .values()
            .filter(|entry| states.is_none_or(|filter| filter.contains(&entry.session.state)))
            .map(|entry| entry.session.clone())
            .collect();
        sessions.sort_by(|left, right| left.path.cmp(&right.path));
        sessions
    }

    /// 返回会话对象克隆。
    pub fn status(&self, id: &str) -> Result<Session, SessionTreeError> {
        self.sessions
            .get(id)
            .map(|entry| entry.session.clone())
            .ok_or(SessionTreeError::NotFound)
    }

    /// 覆盖会话资源计数（采样结果写回），不产生事件。
    ///
    /// `resources.children` 由调用方按 [`Self::resources`] 的直接子会话口径填入；
    /// 本方法只做存储覆盖，替代早期创建时的 0 值。会话不存在返回
    /// [`SessionTreeError::NotFound`]。
    pub fn update_resources(
        &mut self,
        id: &str,
        resources: Resources,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        entry.session.resources = resources;
        Ok(())
    }

    /// 追加资源阈值事件；同一 `code + severity` 只发一次。
    ///
    /// `warn` 写 `resource_warning`，`block` 写 `session.blocked`；事件入日志，
    /// 由 service 的 `broadcast_pending` 推给已 attach 客户端。
    pub fn push_resource_warning(
        &mut self,
        id: &str,
        warning: &Warning,
        ts: &str,
    ) -> Result<bool, SessionTreeError> {
        let limits = self.limits.clone();
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        let severity = format!("{:?}", warning.severity).to_ascii_lowercase();
        if entry.resource_warned.get(&warning.code) == Some(&severity) {
            return Ok(false);
        }
        entry
            .resource_warned
            .insert(warning.code.clone(), severity);
        let kind = if warning.severity == Severity::Block {
            EventKind::SessionBlocked {
                code: ErrorCode::ResourceBlocked,
                reason: warning.message.clone(),
                limits,
            }
        } else {
            EventKind::ResourceWarning {
                code: warning.code.clone(),
                severity: warning.severity,
                metrics: warning.metrics.clone(),
                message: warning.message.clone(),
            }
        };
        entry.events.emit(kind, ts);
        Ok(true)
    }

    /// 返回资源计数与限额；`subtree=true` 时递归聚合整棵子树。
    ///
    /// 口径（`SESSION_TREE.md` §5.2）：`processes` / `rss_bytes` / `fds` 为
    /// 自身 + 子树求和，`pty` 为任一持有，`children` 恒为**直接子会话数**。
    pub fn resources(&self, id: &str, subtree: bool) -> Result<ResourcesResult, SessionTreeError> {
        let entry = self.sessions.get(id).ok_or(SessionTreeError::NotFound)?;
        let mut resources = entry.session.resources.clone();
        resources.children = self.direct_children(id);
        if subtree {
            let prefix = format!("{}/", entry.session.path);
            for (session_id, child) in &self.sessions {
                if session_id == id || !child.session.path.starts_with(&prefix) {
                    continue;
                }
                resources.pty |= child.session.resources.pty;
                resources.processes = resources
                    .processes
                    .saturating_add(child.session.resources.processes);
                resources.rss_bytes = resources
                    .rss_bytes
                    .saturating_add(child.session.resources.rss_bytes);
                resources.fds = resources.fds.saturating_add(child.session.resources.fds);
            }
        }
        Ok(ResourcesResult {
            resources,
            limits: self.limits.clone(),
        })
    }

    /// `parent` 直接指向 `id` 的子会话数。
    fn direct_children(&self, id: &str) -> u32 {
        self.sessions
            .values()
            .filter(|entry| entry.session.parent.as_deref() == Some(id))
            .count() as u32
    }

    /// 清理终态会话：`older_than` 按 `last_activity_at` 与 `now` 的差值（解析失败按 0）。
    ///
    /// 只清理终态，运行中 / created 会话永不清理；返回清理数量。
    pub fn prune(
        &mut self,
        states: Option<&[SessionState]>,
        older_than_ms: Option<u64>,
        now_ms: u64,
    ) -> u64 {
        let mut removable = Vec::new();
        for (id, entry) in &self.sessions {
            if !is_terminal(entry.session.state) {
                continue;
            }
            if let Some(filter) = states {
                if !filter.contains(&entry.session.state) {
                    continue;
                }
            }
            if let Some(threshold) = older_than_ms {
                let age = match crate::parse_rfc3339(&entry.session.last_activity_at) {
                    Some(at) => now_ms.saturating_sub(offset_ms(at)),
                    None => 0,
                };
                if age < threshold {
                    continue;
                }
            }
            removable.push(id.clone());
        }
        let count = removable.len() as u64;
        for id in removable {
            if let Some(entry) = self.sessions.remove(&id) {
                self.paths.remove(&entry.session.path);
            }
        }
        count
    }
}

impl SessionTree {
    /// 为会话启用事件驱动命令记录（injected 会话创建时调用）。
    ///
    /// `capacity` 为保留记录条数，`per_command_limit` 为单条输出字节上限。
    /// 会话不存在返回 [`SessionTreeError::NotFound`]；重复启用会重置记录。
    pub fn enable_managed(
        &mut self,
        id: &str,
        capacity: usize,
        per_command_limit: usize,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        entry.managed = Some(ManagedTranscript::new(capacity, per_command_limit));
        Ok(())
    }

    /// 写入会话 runtime 元数据（`id` / `version` / `sha256` / `source`）。
    ///
    /// 由 service 在解析出实际 runtime 后调用；不改变会话状态与生命周期。
    /// 会话不存在返回 [`SessionTreeError::NotFound`]。
    pub fn set_runtime(
        &mut self,
        id: &str,
        runtime: SessionRuntime,
    ) -> Result<(), SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        entry.session.runtime = runtime;
        Ok(())
    }

    /// 记录已发送、`C` 未到的命令；返回预分配 command-id。
    pub fn managed_begin(
        &mut self,
        id: &str,
        command: &str,
        now_ms: i64,
    ) -> Result<String, SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let managed = entry
            .managed
            .as_mut()
            .ok_or_else(managed_unavailable)?;
        Ok(managed.begin_pending(command, now_ms))
    }

    /// 收到 `X`：撤销 pending，不产生记录。
    pub fn managed_cancel(&mut self, id: &str) -> Result<bool, SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let managed = entry
            .managed
            .as_mut()
            .ok_or_else(managed_unavailable)?;
        Ok(managed.cancel_pending())
    }

    /// 应用一条 shell 事件并同步会话状态：
    ///
    /// - `B`（PromptEnd）→ `waiting_input` 状态并写 `waiting_input` 事件；
    /// - `C`（CommandStart）→ 若处于 `waiting_input` 回到 `running`；
    /// - `D`（CommandEnd）→ 保持 `running`（命令结束但 shell 仍在运行）。
    ///
    /// M2 只发 `waiting_input`，不发 `interactive_changed`；记录 `revision` 由
    /// service 层轮询。
    pub fn managed_apply(
        &mut self,
        id: &str,
        event: &ShellEvent,
        now: &str,
    ) -> Result<Option<String>, SessionTreeError> {
        let entry = self
            .sessions
            .get_mut(id)
            .ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let managed = entry
            .managed
            .as_mut()
            .ok_or_else(managed_unavailable)?;
        let changed = managed.apply(event);
        match event.kind {
            ShellEventKind::PromptEnd => mark_waiting_input(entry, "shell_integration", now),
            ShellEventKind::CommandStart | ShellEventKind::CommandEnd
                if entry.session.state == SessionState::WaitingInput =>
            {
                entry.session.state = SessionState::Running;
                entry.session.last_activity_at = now.to_string();
            }
            _ => {}
        }
        Ok(changed)
    }

    /// 取出并清除上一条命令的后台写者检测标志。
    ///
    /// 会话不存在/未启用/无该标志返回 false。
    pub fn managed_take_background_output(&mut self, id: &str) -> bool {
        self.sessions
            .get_mut(id)
            .and_then(|entry| entry.managed.as_mut())
            .is_some_and(ManagedTranscript::take_background_output)
    }

    /// 取出并清除“写者探测不可用（unknown/缺失）”的显式降级标志。
    ///
    /// 会话不存在/未启用/无该标志返回 false。
    pub fn managed_take_writer_unverified(&mut self, id: &str) -> bool {
        self.sessions
            .get_mut(id)
            .and_then(|entry| entry.managed.as_mut())
            .is_some_and(ManagedTranscript::take_writer_unverified)
    }

    /// 为会话追加一次后台写者警告；同一会话同一警告码只发一次。
    pub fn push_background_output_warning(
        &mut self,
        id: &str,
        ts: &str,
    ) -> Result<bool, SessionTreeError> {
        self.push_managed_warning(
            id,
            ts,
            "background_output",
            "检测到可能污染主 PTY 的后台写者，命令输出可能不完整 / background writer that may pollute the main PTY detected; command output may be incomplete",
        )
    }

    /// 为会话追加一次“写者探测不可用”警告；同一会话同一警告码只发一次。
    pub fn push_writer_unverified_warning(
        &mut self,
        id: &str,
        ts: &str,
    ) -> Result<bool, SessionTreeError> {
        self.push_managed_warning(
            id,
            ts,
            "pty_writers_unknown",
            "无法探测主 PTY 的后台写者，输出精确性未验证（未标记 incomplete）/ unable to probe background writers on the main PTY; output precision unverified (not marked incomplete)",
        )
    }

    /// 追加受管命令警告：同时写入 `Session.warnings` 并发出 `resource_warning`
    /// 事件，保证 `status`/`tree` 与 attach 订阅者都能看到。
    fn push_managed_warning(
        &mut self,
        id: &str,
        ts: &str,
        code: &str,
        message: &str,
    ) -> Result<bool, SessionTreeError> {
        let depth = self
            .sessions
            .get(id)
            .ok_or(SessionTreeError::NotFound)?
            .session
            .depth;
        let warning = Warning {
            code: code.to_string(),
            severity: Severity::Warn,
            session_id: id.to_string(),
            depth,
            metrics: serde_json::json!({}),
            message: message.to_string(),
        };
        let emitted = self.push_resource_warning(id, &warning, ts)?;
        if emitted {
            if let Some(entry) = self.sessions.get_mut(id) {
                entry.session.warnings.push(warning);
            }
        }
        Ok(emitted)
    }

    /// 把 C/D 窗口内的 PTY 输出交给事件驱动记录，仅在无 `O` 时用于 transcript。
    ///
    /// 会话不存在或已终态返回错误；service 的 PTY 泵可安全忽略。
    pub fn managed_append_pty(&mut self, id: &str, data: &[u8]) -> Result<(), SessionTreeError> {
        let entry = self.sessions.get_mut(id).ok_or(SessionTreeError::NotFound)?;
        if is_terminal(entry.session.state) {
            return Err(SessionTreeError::AlreadyTerminal);
        }
        let managed = entry
            .managed
            .as_mut()
            .ok_or_else(managed_unavailable)?;
        managed.append_pty(data);
        Ok(())
    }

    /// `session.exec` 读取命令结果；会话或记录不存在返回 `None`。
    pub fn managed_exec(&self, id: &str, command_id: &str) -> Option<ExecResult> {
        self.sessions
            .get(id)?
            .managed
            .as_ref()?
            .exec_result(command_id)
    }

    /// 最近一条已结束命令是否仍在等待下一次 prompt 渲染字节（迟到归因未结算）。
    pub fn managed_prompt_pending(&self, id: &str) -> Option<bool> {
        Some(
            self.sessions
                .get(id)?
                .managed
                .as_ref()?
                .prompt_render_pending(),
        )
    }

    /// `session.transcript` 读取命令记录；未启用记录返回双语
    /// [`SessionTreeError::BadRequest`]。
    pub fn managed_read(
        &self,
        id: &str,
        limit: Option<u32>,
        command_id: Option<&str>,
    ) -> Result<TranscriptResult, SessionTreeError> {
        let entry = self.sessions.get(id).ok_or(SessionTreeError::NotFound)?;
        let managed = entry
            .managed
            .as_ref()
            .ok_or_else(managed_unavailable)?;
        Ok(managed.read(limit, command_id))
    }

    /// 当前记录修订号；未启用返回 `None`。
    pub fn managed_revision(&self, id: &str) -> Option<u64> {
        self.sessions
            .get(id)?
            .managed
            .as_ref()
            .map(ManagedTranscript::revision)
    }
}

/// 会话未启用事件驱动记录时的双语错误。
fn managed_unavailable() -> SessionTreeError {
    SessionTreeError::BadRequest(
        "会话未启用事件驱动命令记录 / session has no event-driven transcript".to_string(),
    )
}

/// 把会话切到 `waiting_input` 并写入 `waiting_input` 事件。
///
/// 由 `B`（PromptEnd）触发；来源为 `shell_integration`。终态会话不改状态。
fn mark_waiting_input(entry: &mut SessionEntry, reason: &str, ts: &str) {
    if is_terminal(entry.session.state) {
        return;
    }
    entry.session.state = SessionState::WaitingInput;
    entry.session.last_activity_at = ts.to_string();
    entry.events.emit(
        EventKind::WaitingInput {
            confidence: "high".to_string(),
            reason: reason.to_string(),
        },
        ts,
    );
}

/// 资源阈值判定：返回应发出的 `resource_warning{severity}` 列表。
///
/// 阈值口径（`PROTOCOL.md` §10.3）：`processes` / `rss_bytes` / `fds` 任一达到
/// 硬限额的 80% 发 `warn`（code `resource_warning`），达到或超过硬限额发 `block`
/// （code `resource_blocked`）；同一指标在 100% 时只发 `block`，不重复发 `warn`。
/// 限额为 0 视为该项不设限，跳过。
///
/// 纯函数：`session_id` / `depth` 留空（`""` / 0），由 S8 广播时按目标会话补齐；
/// 事件广播与创建阻断本身不在本函数内实现。
pub fn resource_warnings(resources: &Resources, limits: &Limits) -> Vec<Warning> {
    let mut warnings = Vec::new();
    let metrics = [
        (
            "processes",
            u128::from(resources.processes),
            u128::from(limits.max_processes),
        ),
        (
            "rss_bytes",
            u128::from(resources.rss_bytes),
            u128::from(limits.max_subtree_rss_bytes),
        ),
        ("fds", u128::from(resources.fds), u128::from(limits.max_fds)),
    ];
    for (name, value, limit) in metrics {
        if limit == 0 {
            continue;
        }
        let blocked = value >= limit;
        let warn = !blocked && value.saturating_mul(100) >= limit.saturating_mul(80);
        if !blocked && !warn {
            continue;
        }
        let (code, severity) = if blocked {
            ("resource_blocked", Severity::Block)
        } else {
            ("resource_warning", Severity::Warn)
        };
        warnings.push(Warning {
            code: code.to_string(),
            severity,
            session_id: String::new(),
            depth: 0,
            metrics: serde_json::json!({ "metric": name, "value": value as u64, "limit": limit as u64 }),
            message: format!(
                "资源指标 {name}={value} 达到限额 {limit} 的阈值 / resource metric {name}={value} crossed the limit {limit} threshold"
            ),
        });
    }
    warnings
}

/// 会话是否处于终态。
fn is_terminal(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Exited | SessionState::Interrupted | SessionState::Error
    )
}

/// 校验单个路径段：非空、不含 `/`、无首尾空白。
fn validate_segment(name: &str) -> Result<(), SessionTreeError> {
    if name.is_empty() {
        return Err(SessionTreeError::BadRequest(
            "name 不能为空 / name must not be empty".to_string(),
        ));
    }
    if name.contains('/') {
        return Err(SessionTreeError::BadRequest(
            "name 不能包含 '/' / name must not contain '/'".to_string(),
        ));
    }
    if name.trim() != name {
        return Err(SessionTreeError::BadRequest(
            "name 不能有首尾空白 / name must not have leading or trailing whitespace".to_string(),
        ));
    }
    Ok(())
}

/// 非终态 → 终态的唯一切换；已终态返回 `AlreadyTerminal`，终态事件只发一次。
fn finish_terminal(
    entry: &mut SessionEntry,
    next: SessionState,
    kind: EventKind,
    ts: &str,
) -> Result<(), SessionTreeError> {
    if is_terminal(entry.session.state) {
        return Err(SessionTreeError::AlreadyTerminal);
    }
    entry.session.state = next;
    entry.session.phase = None;
    entry.session.last_activity_at = ts.to_string();
    entry.events.emit(kind, ts);
    Ok(())
}

/// 终止语义：已终态不重复发事件；否则落 `interrupted{source:"terminate"}`。
fn terminate_entry(entry: &mut SessionEntry, ts: &str) -> bool {
    if is_terminal(entry.session.state) {
        return false;
    }
    entry.session.state = SessionState::Interrupted;
    entry.session.phase = None;
    entry.session.last_activity_at = ts.to_string();
    entry.events.emit(
        EventKind::Interrupted {
            signal: "SIGTERM".to_string(),
            source: "terminate".to_string(),
        },
        ts,
    );
    true
}
/// `lines` 模式：最后 N 行，不依赖游标，返回当前末尾游标。
fn read_lines(output: &OutputBuffer, limit: usize, text: bool) -> ReadResult {
    let cursor = output.end_cursor();
    let bytes = output.retained_bytes();
    if text {
        let lossy = String::from_utf8_lossy(&bytes);
        let stripped = crate::output::strip_ansi(&lossy);
        ReadResult {
            data: crate::tail_lines(&stripped, limit),
            encoding: "utf8".to_string(),
            cursor,
            changed: None,
            dropped: None,
            dropped_range: None,
        }
    } else {
        ReadResult {
            data: BASE64.encode(tail_lines_bytes(&bytes, limit)),
            encoding: "base64".to_string(),
            cursor,
            changed: None,
            dropped: None,
            dropped_range: None,
        }
    }
}

/// `diff` 模式：从 `max(cursor, start_cursor)` 到末尾；跨丢弃区间给出区间。
fn read_diff(output: &OutputBuffer, cursor: u64, text: bool) -> ReadResult {
    let start = output.start_cursor();
    let end = output.end_cursor();
    let from = cursor.max(start).min(end);
    let dropped = cursor < start;
    let dropped_range = dropped.then_some(DroppedRange {
        from_cursor: cursor,
        // 闭区间：`start` 是首个保留字节，最后一个被丢弃字节是 `start - 1`。
        to_cursor: start.saturating_sub(1),
    });
    let bytes = output.slice_from(from);
    let data = if text {
        let lossy = String::from_utf8_lossy(&bytes);
        crate::output::strip_ansi(&lossy)
    } else {
        BASE64.encode(&bytes)
    };
    ReadResult {
        data,
        encoding: if text { "utf8" } else { "base64" }.to_string(),
        cursor: end,
        changed: None,
        dropped: dropped.then_some(true),
        dropped_range,
    }
}

/// `grep` 模式：正则检索保留输出，不推进游标；无匹配返回空。
///
/// 语义（`MODES.md` §1.2）：
/// - 缺省返回命中所在的**整行**（去重、按出现顺序、`\n` 连接、不含行尾 `\r`）；
/// - `only_matches=true` 只返回**匹配片段**（按出现顺序、`\n` 连接）；
/// - `nth=N` 只选第 N 处匹配（正数从头 1-based、负数从尾），缺省全部。
///
/// 默认 raw 模式直接在原始字节上检索并回传，不做 `from_utf8_lossy` 改写；
/// `text=true` 才剥离 ANSI 后按文本检索与输出。
fn read_grep(
    output: &OutputBuffer,
    params: &ReadParams,
    text: bool,
) -> Result<ReadResult, SessionTreeError> {
    let cursor = output.end_cursor();
    let pattern = params.grep.as_deref().unwrap_or("");
    let nth = params.nth;
    let only_matches = params.only_matches.unwrap_or(false);
    let bytes = output.retained_bytes();
    let (data, encoding) = if text {
        let lossy = String::from_utf8_lossy(&bytes);
        let stripped = crate::output::strip_ansi(&lossy);
        let regex = Regex::new(pattern).map_err(grep_pattern_error)?;
        (grep_text(&stripped, &regex, nth, only_matches), "utf8")
    } else {
        let regex = BytesRegex::new(pattern).map_err(grep_pattern_error)?;
        (
            BASE64.encode(grep_bytes(&bytes, &regex, nth, only_matches)),
            "base64",
        )
    };
    Ok(ReadResult {
        data,
        encoding: encoding.to_string(),
        cursor,
        changed: None,
        dropped: None,
        dropped_range: None,
    })
}

/// 正则编译失败统一转双语 `BadRequest`。
fn grep_pattern_error(error: regex::Error) -> SessionTreeError {
    SessionTreeError::BadRequest(format!("grep 正则非法 / invalid grep pattern: {error}"))
}

/// 按 `nth` 选匹配区间：正数从头 1-based、负数从尾，缺省全部；越界返回空。
fn select_ranges(ranges: Vec<(usize, usize)>, nth: Option<i64>) -> Vec<(usize, usize)> {
    match nth {
        Some(n) if n > 0 => ranges
            .get(n as usize - 1)
            .copied()
            .map(|range| vec![range])
            .unwrap_or_default(),
        Some(n) if n < 0 => {
            let index = n.unsigned_abs() as usize;
            if index > ranges.len() {
                return Vec::new();
            }
            vec![ranges[ranges.len() - index]]
        }
        _ => ranges,
    }
}

/// 文本模式检索：整行或片段，按 `\n` 连接。
fn grep_text(text: &str, regex: &Regex, nth: Option<i64>, only_matches: bool) -> String {
    let ranges: Vec<(usize, usize)> = regex
        .find_iter(text)
        .map(|found| (found.start(), found.end()))
        .collect();
    let selected = select_ranges(ranges, nth);
    if only_matches {
        return selected
            .iter()
            .map(|(start, end)| &text[*start..*end])
            .collect::<Vec<_>>()
            .join("\n");
    }
    let mut seen: Vec<usize> = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    for (start, _) in &selected {
        let (line_start, line_end) = line_bounds(text, *start);
        if seen.contains(&line_start) {
            continue;
        }
        seen.push(line_start);
        let line = &text[line_start..line_end];
        lines.push(line.strip_suffix('\r').unwrap_or(line));
    }
    lines.join("\n")
}

/// 原始字节模式检索：整行或片段，按 `\n` 连接，不修改非 UTF-8 字节。
fn grep_bytes(bytes: &[u8], regex: &BytesRegex, nth: Option<i64>, only_matches: bool) -> Vec<u8> {
    let ranges: Vec<(usize, usize)> = regex
        .find_iter(bytes)
        .map(|found| (found.start(), found.end()))
        .collect();
    let selected = select_ranges(ranges, nth);
    if only_matches {
        return join_bytes(selected.iter().map(|(start, end)| &bytes[*start..*end]));
    }
    let mut seen: Vec<usize> = Vec::new();
    let mut lines: Vec<&[u8]> = Vec::new();
    for (start, _) in &selected {
        let (line_start, line_end) = line_bounds_bytes(bytes, *start);
        if seen.contains(&line_start) {
            continue;
        }
        seen.push(line_start);
        let mut line = &bytes[line_start..line_end];
        if let Some(stripped) = line.strip_suffix(b"\r") {
            line = stripped;
        }
        lines.push(line);
    }
    join_bytes(lines.into_iter())
}

/// 用 `\n` 连接多段字节。
fn join_bytes<'a>(parts: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, part) in parts.enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(part);
    }
    out
}

/// 返回 `pos` 所在行的 `[start, end)`（按字节，不含行结束符）。
fn line_bounds_bytes(bytes: &[u8], pos: usize) -> (usize, usize) {
    let start = bytes[..pos]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let end = bytes[pos..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |index| pos + index);
    (start, end)
}

/// 返回 `pos` 所在行的 `[start, end)`（不含行结束符）。
fn line_bounds(text: &str, pos: usize) -> (usize, usize) {
    let start = text[..pos].rfind('\n').map_or(0, |index| index + 1);
    let end = text[pos..]
        .find('\n')
        .map_or(text.len(), |index| pos + index);
    (start, end)
}

/// 取最后 `limit` 行（按 `\n`；末尾换行不额外算一行），返回原始字节切片。
fn tail_lines_bytes(bytes: &[u8], limit: usize) -> &[u8] {
    if limit == 0 || bytes.is_empty() {
        return &[];
    }
    let mut seen = 0usize;
    let mut start = 0usize;
    let mut index = bytes.len();
    while index > 0 {
        index -= 1;
        if bytes[index] != b'\n' {
            continue;
        }
        if index + 1 == bytes.len() {
            continue;
        }
        seen += 1;
        if seen == limit {
            start = index + 1;
            break;
        }
    }
    &bytes[start..]
}

/// 把 `OffsetDateTime` 转为 Unix 毫秒（早于纪元按 0）。
fn offset_ms(at: OffsetDateTime) -> u64 {
    let nanos = at.unix_timestamp_nanos();
    if nanos <= 0 {
        0
    } else {
        (nanos / 1_000_000) as u64
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 固定创建时间，便于断言。
    const NOW: &str = "2026-01-01T00:00:00Z";

    /// 根会话创建参数（可选 name）。
    fn root_params(name: Option<&str>) -> CreateParams {
        CreateParams {
            name: name.map(str::to_string),
            ..CreateParams::default()
        }
    }

    /// 父会话为 `parent_id` 的子会话创建参数。
    fn child_params(parent_id: &str, name: Option<&str>) -> CreateParams {
        CreateParams {
            parent: Some(SessionRef {
                session_id: Some(parent_id.to_string()),
                path: None,
            }),
            name: name.map(str::to_string),
            ..CreateParams::default()
        }
    }

    /// 建一棵只有一个根会话的树，返回树与根 id。
    fn tree_with_root() -> (SessionTree, String) {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("root".to_string(), root_params(None), NOW)
            .expect("根会话应创建成功");
        (tree, "root".to_string())
    }

    #[test]
    fn root_default_path_and_initial_state() {
        let mut tree = SessionTree::new(Limits::default());
        let outcome = tree
            .create_with_id("s1".to_string(), root_params(None), NOW)
            .expect("创建应成功");
        assert_eq!(outcome.session.path, "default");
        assert_eq!(outcome.session.depth, 0);
        assert_eq!(outcome.session.parent, None);
        assert_eq!(outcome.session.state, SessionState::Created);
        assert_eq!(outcome.session.phase, Some(SessionPhase::Spawn));
        assert!(outcome.session.tty);
        assert_eq!(outcome.session.runtime.id, None);
        assert!(outcome.warnings.is_empty());
        assert_eq!(tree.status("s1").expect("应存在").path, "default");
    }

    #[test]
    fn child_sequence_path_parent_depth() {
        let (mut tree, root) = tree_with_root();
        let first = tree
            .create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("子会话应创建");
        assert_eq!(first.session.path, "default/1");
        assert_eq!(first.session.depth, 1);
        assert_eq!(first.session.parent.as_deref(), Some(root.as_str()));
        let second = tree
            .create_with_id("c2".to_string(), child_params(&root, None), NOW)
            .expect("第二个子会话应创建");
        assert_eq!(second.session.path, "default/2");
        assert_eq!(
            tree.resolve(&SessionRef {
                session_id: None,
                path: Some("default/1".to_string()),
            })
            .expect("按 path 解析"),
            "c1"
        );
    }

    #[test]
    fn explicit_name_sets_single_path_segment() {
        let (mut tree, root) = tree_with_root();
        let child = tree
            .create_with_id("build".to_string(), child_params(&root, Some("build")), NOW)
            .expect("命名子会话应创建");
        assert_eq!(child.session.path, "default/build");
        assert_eq!(tree.status("build").expect("应存在").path, "default/build");
    }

    #[test]
    fn name_validation_rejects_bad_segments() {
        let mut tree = SessionTree::new(Limits::default());
        for bad in ["", "a/b", " a", "a "] {
            let error = tree
                .create_with_id("bad".to_string(), root_params(Some(bad)), NOW)
                .expect_err("非法 name 应被拒绝");
            assert!(matches!(error, SessionTreeError::BadRequest(_)), "{bad:?}");
        }
        let ok = tree
            .create_with_id("ok".to_string(), root_params(Some("a b")), NOW)
            .expect("内部空格合法");
        assert_eq!(ok.session.path, "a b");
    }

    #[test]
    fn same_name_requires_force_and_force_replaces() {
        let (mut tree, _root) = tree_with_root();
        let error = tree
            .create_with_id("dup".to_string(), root_params(Some("default")), NOW)
            .expect_err("同名未带 force 应失败");
        assert_eq!(error, SessionTreeError::SessionExists);

        let replaced = tree
            .create_with_id(
                "root2".to_string(),
                CreateParams {
                    force: Some(true),
                    ..root_params(Some("default"))
                },
                NOW,
            )
            .expect("force 应替换旧会话");
        assert_eq!(replaced.session.path, "default");
        assert_eq!(tree.status("root").unwrap_err(), SessionTreeError::NotFound);
        assert_eq!(tree.status("root2").expect("新会话应存在").path, "default");
    }

    #[test]
    fn duplicate_session_id_rejected_even_with_force() {
        let (mut tree, _root) = tree_with_root();
        let error = tree
            .create_with_id("root".to_string(), root_params(Some("other")), NOW)
            .expect_err("重复 id 应失败");
        assert_eq!(error, SessionTreeError::SessionExists);
        let forced = tree
            .create_with_id(
                "root".to_string(),
                CreateParams {
                    force: Some(true),
                    ..root_params(Some("other"))
                },
                NOW,
            )
            .expect_err("force 也不能静默覆盖 id");
        assert_eq!(forced, SessionTreeError::SessionExists);
        // 原会话未被改写。
        assert_eq!(tree.status("root").expect("仍存在").path, "default");
        assert_eq!(
            tree.status("other").unwrap_err(),
            SessionTreeError::NotFound
        );
    }

    #[test]
    fn depth_limit_blocks_unless_allowed() {
        let limits = Limits {
            max_depth: 2,
            ..Limits::default()
        };
        let mut tree = SessionTree::new(limits);
        tree.create_with_id("root".to_string(), root_params(None), NOW)
            .expect("根应创建");
        tree.create_with_id("c1".to_string(), child_params("root", None), NOW)
            .expect("depth 1 应允许");
        let blocked = tree
            .create_with_id("c2".to_string(), child_params("c1", None), NOW)
            .expect_err("depth 2 应被阻断");
        assert_eq!(blocked, SessionTreeError::DepthBlocked);
        let allowed = tree
            .create_with_id(
                "c2".to_string(),
                CreateParams {
                    allow_depth: Some(true),
                    ..child_params("c1", None)
                },
                NOW,
            )
            .expect("allow_depth 应放行");
        assert_eq!(allowed.session.depth, 2);
    }

    #[test]
    fn depth_warning_emitted_for_each_layer() {
        let (mut tree, root) = tree_with_root();
        assert!(
            tree.events_since(&root, 0)
                .unwrap()
                .iter()
                .all(|event| !matches!(&event.kind, EventKind::DepthWarning { .. }))
        );
        tree.create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("子会话应创建");
        let events = tree.events_since("c1", 0).expect("事件应存在");
        let warnings: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::DepthWarning {
                    depth, severity, ..
                } => Some((*depth, *severity)),
                _ => None,
            })
            .collect();
        assert_eq!(warnings, vec![(1, Severity::Warn)]);
        let status = tree.status("c1").expect("应存在");
        assert_eq!(status.warnings.len(), 1);
        assert_eq!(status.warnings[0].code, "depth_warning");
    }

    #[test]
    fn session_limit_enforced_and_allow_resource() {
        let limits = Limits {
            max_sessions: 1,
            ..Limits::default()
        };
        let mut tree = SessionTree::new(limits);
        tree.create_with_id("a".to_string(), root_params(Some("a")), NOW)
            .expect("第一个应成功");
        let error = tree
            .create_with_id("b".to_string(), root_params(Some("b")), NOW)
            .expect_err("超过会话数应失败");
        assert_eq!(error, SessionTreeError::LimitExceeded);
        tree.create_with_id(
            "b".to_string(),
            CreateParams {
                allow_resource: Some(true),
                ..root_params(Some("b"))
            },
            NOW,
        )
        .expect("allow_resource 应放行");
    }

    #[test]
    fn terminal_events_once_and_write_ops_rejected() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.mark_started("s", NOW).expect("启动");
        tree.mark_exited("s", 7, NOW).expect("退出");
        assert_eq!(
            tree.mark_exited("s", 7, NOW).unwrap_err(),
            SessionTreeError::AlreadyTerminal
        );
        assert_eq!(
            tree.append_output("s", b"x", NOW).unwrap_err(),
            SessionTreeError::AlreadyTerminal
        );
        assert_eq!(
            tree.claim("s", "owner", false).unwrap_err(),
            SessionTreeError::AlreadyTerminal
        );
        assert_eq!(
            tree.resize("s", 10, 10).unwrap_err(),
            SessionTreeError::AlreadyTerminal
        );
        assert_eq!(
            tree.signal("s", "SIGINT").unwrap_err(),
            SessionTreeError::AlreadyTerminal
        );
        assert_eq!(
            tree.release("s", "owner").unwrap_err(),
            SessionTreeError::AlreadyTerminal
        );
        tree.terminate("s", false).expect("终态 terminate 幂等");
        let exits = tree
            .events_since("s", 0)
            .unwrap()
            .iter()
            .filter(|event| matches!(&event.kind, EventKind::Exited { .. }))
            .count();
        assert_eq!(exits, 1);
    }

    #[test]
    fn event_seq_monotonic_and_attach_since() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.mark_started("s", NOW).expect("启动");
        tree.append_output("s", b"hello", NOW).expect("输出");
        let all = tree.events_since("s", 0).expect("事件");
        let seqs: Vec<u64> = all.iter().map(|event| event.seq).collect();
        assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(seqs, vec![1, 2, 3]);

        let since_one = tree.events_since("s", 1).expect("事件");
        assert_eq!(since_one.first().map(|event| event.seq), Some(2));

        let snapshot = tree
            .attach_snapshot("s", None, AttachView::Events)
            .expect("attach");
        assert_eq!(snapshot.seq, 3);
        assert_eq!(snapshot.cursor, 5);
        assert!(snapshot.events.is_empty());
        assert!(snapshot.snapshot.is_none());

        let screen = tree
            .attach_snapshot("s", Some(1), AttachView::Screen)
            .expect("attach screen");
        assert_eq!(screen.events.len(), 2);
        assert!(screen.snapshot.is_some());
    }
    #[test]
    fn read_diff_incremental_and_text_strips_ansi() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"hello", NOW).expect("输出");
        let first = tree
            .read(
                "s",
                0,
                &ReadParams {
                    diff: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("diff");
        assert_eq!(first.encoding, "base64");
        assert_eq!(BASE64.decode(&first.data).unwrap(), b"hello");
        assert_eq!(first.cursor, 5);
        assert!(first.dropped.is_none());

        tree.append_output("s", b" world", NOW).expect("输出");
        let second = tree
            .read(
                "s",
                first.cursor,
                &ReadParams {
                    diff: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("diff");
        assert_eq!(BASE64.decode(&second.data).unwrap(), b" world");
        assert_eq!(second.cursor, 11);

        tree.append_output("s", b"\x1b[31mred\x1b[0m", NOW)
            .expect("输出");
        let text = tree
            .read(
                "s",
                11,
                &ReadParams {
                    diff: Some(true),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("diff text");
        assert_eq!(text.encoding, "utf8");
        assert_eq!(text.data, "red");
    }

    #[test]
    fn read_lines_defaults_to_last_hundred() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        let mut payload = String::new();
        for index in 1..=150 {
            payload.push_str(&format!("line{index}\n"));
        }
        tree.append_output("s", payload.as_bytes(), NOW)
            .expect("输出");
        let result = tree
            .read(
                "s",
                0,
                &ReadParams {
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("lines");
        assert_eq!(result.data.lines().count(), 100);
        assert!(result.data.starts_with("line51\n"));
        assert!(result.data.ends_with("line150\n"));
        assert_eq!(result.cursor, payload.len() as u64);
    }

    #[test]
    fn read_grep_default_returns_whole_lines() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"foo\nbar\nfoo baz\nqux\n", NOW)
            .expect("输出");
        let result = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("foo".to_string()),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep");
        // 整行返回、去重、按出现顺序、`\n` 连接、无行尾 `\r`。
        assert_eq!(result.data, "foo\nfoo baz");
        assert_eq!(result.encoding, "utf8");
        assert_eq!(result.cursor, 20);

        let deduped = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("o".to_string()),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep dedupe");
        assert_eq!(deduped.data, "foo\nfoo baz");
    }

    #[test]
    fn read_grep_only_matches_returns_fragments() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"foo\nbar\nfoo baz\nqux\n", NOW)
            .expect("输出");
        let result = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("foo".to_string()),
                    only_matches: Some(true),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep only_matches");
        // 只回匹配片段，不是整行。
        assert_eq!(result.data, "foo\nfoo");
    }

    #[test]
    fn read_grep_nth_selects_single_match() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"foo\nbar\nfoo baz\nqux\n", NOW)
            .expect("输出");
        let first = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("ba[rz]".to_string()),
                    nth: Some(1),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep nth 1");
        assert_eq!(first.data, "bar");

        let last = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("ba[rz]".to_string()),
                    nth: Some(-1),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep nth -1");
        assert_eq!(last.data, "foo baz");

        let last_fragment = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("ba[rz]".to_string()),
                    nth: Some(-1),
                    only_matches: Some(true),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep nth -1 fragment");
        assert_eq!(last_fragment.data, "baz");

        let out_of_range = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("ba[rz]".to_string()),
                    nth: Some(9),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep nth out of range");
        assert_eq!(out_of_range.data, "");
    }

    #[test]
    fn read_grep_no_match_returns_empty() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"foo\nbar\n", NOW).expect("输出");
        let none = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("zzz".to_string()),
                    text: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("grep no match");
        assert_eq!(none.data, "");
        assert_eq!(none.cursor, 8);
    }

    #[test]
    fn read_grep_raw_preserves_non_utf8_bytes() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"\xffERROR\xfe\nok\n", NOW)
            .expect("输出");
        let result = tree
            .read(
                "s",
                0,
                &ReadParams {
                    grep: Some("ERROR".to_string()),
                    ..ReadParams::default()
                },
            )
            .expect("grep raw");
        assert_eq!(result.encoding, "base64");
        // 原始字节原样回传；若走 from_utf8_lossy 会被替换为 EF BF BD。
        assert_eq!(BASE64.decode(&result.data).unwrap(), b"\xffERROR\xfe");
    }

    #[test]
    fn ring_overflow_reports_dropped_range_and_event() {
        let mut tree = SessionTree::with_read_buffer(Limits::default(), 4);
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"aaaa", NOW).expect("输出");
        tree.append_output("s", b"bbbb", NOW).expect("输出");

        let result = tree
            .read(
                "s",
                0,
                &ReadParams {
                    diff: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("diff");
        assert_eq!(result.cursor, 8);
        assert_eq!(result.dropped, Some(true));
        let range = result.dropped_range.expect("应有区间");
        assert_eq!(range.from_cursor, 0);
        // 闭区间：实际丢弃的是字节 0..=3。
        assert_eq!(range.to_cursor, 3);
        assert_eq!(BASE64.decode(&result.data).unwrap(), b"bbbb");

        let events = tree.events_since("s", 0).expect("事件");
        assert!(!events.iter().any(|event| {
            matches!(&event.kind, EventKind::Output { data } if data == "YWFhYQ==")
        }));
        let dropped = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::OutputDropped {
                    from_seq,
                    to_seq,
                    bytes,
                } => Some((*from_seq, *to_seq, *bytes)),
                _ => None,
            })
            .expect("应有 output_dropped");
        assert_eq!(dropped, (2, 2, 4));
    }
    #[test]
    fn dropped_range_is_closed_interval_across_multiple_chunks() {
        let mut tree = SessionTree::with_read_buffer(Limits::default(), 4);
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.append_output("s", b"aaaa", NOW).expect("输出");
        tree.append_output("s", b"bbbb", NOW).expect("输出");
        tree.append_output("s", b"cccc", NOW).expect("输出");
        let result = tree
            .read(
                "s",
                0,
                &ReadParams {
                    diff: Some(true),
                    ..ReadParams::default()
                },
            )
            .expect("diff");
        assert_eq!(result.cursor, 12);
        let range = result.dropped_range.expect("应有区间");
        assert_eq!(range.from_cursor, 0);
        // 连续丢弃 "aaaa" + "bbbb"，闭区间为字节 0..=7。
        assert_eq!(range.to_cursor, 7);
        assert_eq!(BASE64.decode(&result.data).unwrap(), b"cccc");
    }

    #[test]
    fn terminate_subtree_interrupts_descendants_only() {
        let (mut tree, root) = tree_with_root();
        tree.create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("c1");
        tree.create_with_id("c2".to_string(), child_params(&root, None), NOW)
            .expect("c2");
        tree.create_with_id("g1".to_string(), child_params("c1", None), NOW)
            .expect("g1");
        tree.create_with_id("other".to_string(), root_params(Some("other")), NOW)
            .expect("other");

        tree.terminate(&root, true).expect("terminate subtree");

        for id in [&root, "c1", "c2", "g1"] {
            assert_eq!(
                tree.status(id).expect("仍存在").state,
                SessionState::Interrupted,
                "{id}"
            );
            let interrupted = tree
                .events_since(id, 0)
                .unwrap()
                .iter()
                .filter(|event| {
                    matches!(
                        &event.kind,
                        EventKind::Interrupted { source, .. } if source == "terminate"
                    )
                })
                .count();
            assert_eq!(interrupted, 1, "{id}");
        }
        // 非子树会话不受影响。
        assert_eq!(
            tree.status("other").expect("other 存在").state,
            SessionState::Created
        );
    }

    #[test]
    fn backpressure_drop_keeps_non_output_events() {
        let mut tree = SessionTree::with_read_buffer(Limits::default(), 4);
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.mark_started("s", NOW).expect("启动");
        tree.append_output("s", b"aaaa", NOW).expect("输出");
        tree.append_output("s", b"bbbb", NOW).expect("输出");

        let events = tree.events_since("s", 0).expect("事件");
        assert!(!events.iter().any(|event| {
            matches!(&event.kind, EventKind::Output { data } if data == "YWFhYQ==")
        }));
        assert!(events.iter().any(|event| {
            matches!(&event.kind, EventKind::Output { data } if data == "YmJiYg==")
        }));
        assert!(
            events
                .iter()
                .any(|event| matches!(&event.kind, EventKind::SessionCreated { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(&event.kind, EventKind::SessionStarted { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(&event.kind, EventKind::OutputDropped { .. }))
        );
    }

    #[test]
    fn resources_aggregate_subtree_and_count_direct_children() {
        let (mut tree, root) = tree_with_root();
        tree.create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("c1");
        tree.create_with_id("c2".to_string(), child_params(&root, None), NOW)
            .expect("c2");
        tree.create_with_id("g1".to_string(), child_params("c1", None), NOW)
            .expect("g1");

        let set =
            |tree: &mut SessionTree, id: &str, pty: bool, processes: u32, rss: u64, fds: u32| {
                tree.sessions.get_mut(id).unwrap().session.resources = Resources {
                    pty,
                    processes,
                    rss_bytes: rss,
                    fds,
                    children: 0,
                };
            };
        set(&mut tree, &root, true, 1, 100, 10);
        set(&mut tree, "c1", false, 2, 200, 20);
        set(&mut tree, "c2", true, 3, 300, 30);
        set(&mut tree, "g1", true, 4, 400, 40);

        let own = tree.resources(&root, false).expect("own");
        assert_eq!(
            (
                own.resources.processes,
                own.resources.rss_bytes,
                own.resources.fds
            ),
            (1, 100, 10)
        );
        assert_eq!(own.resources.children, 2);

        let subtree = tree.resources(&root, true).expect("subtree");
        assert!(subtree.resources.pty);
        assert_eq!(
            (
                subtree.resources.processes,
                subtree.resources.rss_bytes,
                subtree.resources.fds
            ),
            (10, 1000, 100)
        );
        // `children` 是直接子会话数，不是全部后代数。
        assert_eq!(subtree.resources.children, 2);

        let c1 = tree.resources("c1", true).expect("c1 subtree");
        assert!(c1.resources.pty, "子树内任一持有 PTY 即 true");
        assert_eq!(
            (
                c1.resources.processes,
                c1.resources.rss_bytes,
                c1.resources.fds,
                c1.resources.children
            ),
            (6, 600, 60, 1)
        );
    }

    #[test]
    fn update_resources_overwrites_and_aggregates_subtree() {
        let (mut tree, root) = tree_with_root();
        tree.create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("c1");
        tree.create_with_id("c2".to_string(), child_params(&root, None), NOW)
            .expect("c2");

        // 通过公开接口写入采样值（覆盖创建时的 0），children 由调用方给直接子会话数。
        tree.update_resources(
            &root,
            Resources {
                pty: true,
                processes: 5,
                rss_bytes: 500,
                fds: 50,
                // 故意给错，验证 resources() 以会话树直接子会话数覆盖。
                children: 99,
            },
        )
        .expect("更新根");
        tree.update_resources(
            "c1",
            Resources {
                pty: false,
                processes: 2,
                rss_bytes: 200,
                fds: 20,
                children: 0,
            },
        )
        .expect("更新 c1");

        let own = tree.resources(&root, false).expect("own");
        assert_eq!(
            (
                own.resources.pty,
                own.resources.processes,
                own.resources.rss_bytes,
                own.resources.fds,
            ),
            (true, 5, 500, 50)
        );
        // children 以会话树直接子会话为准，不取自传入值。
        assert_eq!(own.resources.children, 2);

        let subtree = tree.resources(&root, true).expect("subtree");
        assert_eq!(
            (
                subtree.resources.processes,
                subtree.resources.rss_bytes,
                subtree.resources.fds,
            ),
            (7, 700, 70)
        );

        assert_eq!(
            tree.update_resources(
                "missing",
                Resources {
                    pty: false,
                    processes: 0,
                    rss_bytes: 0,
                    fds: 0,
                    children: 0,
                }
            )
            .unwrap_err(),
            SessionTreeError::NotFound
        );
    }

    #[test]
    fn resource_warnings_threshold_boundaries() {
        let limits = Limits {
            max_processes: 100,
            max_subtree_rss_bytes: 1000,
            max_fds: 100,
            ..Limits::default()
        };

        let at = |processes: u32, rss: u64, fds: u32| Resources {
            pty: false,
            processes,
            rss_bytes: rss,
            fds,
            children: 0,
        };

        // 79%：未达软阈值，无警告。
        assert!(resource_warnings(&at(79, 790, 79), &limits).is_empty());

        // 80%：三个指标都达软阈值，发 warn。
        let warnings = resource_warnings(&at(80, 800, 80), &limits);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().all(|w| w.severity == Severity::Warn));
        assert!(warnings.iter().all(|w| w.code == "resource_warning"));

        // 100%：达到硬限额，发 block 且不再叠加 warn。
        let warnings = resource_warnings(&at(100, 1000, 100), &limits);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().all(|w| w.severity == Severity::Block));
        assert!(warnings.iter().all(|w| w.code == "resource_blocked"));

        // 只有单个指标越线时只发该指标。
        let warnings = resource_warnings(&at(100, 0, 0), &limits);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].severity, Severity::Block);
        assert_eq!(
            warnings[0].metrics["metric"],
            serde_json::json!("processes")
        );
    }

    #[test]
    fn resource_warning_events_dedup_by_code_and_escalate() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        let warn = Warning {
            code: "resource_warning".to_string(),
            severity: Severity::Warn,
            session_id: String::new(),
            depth: 0,
            metrics: serde_json::json!({ "metric": "processes" }),
            message: "warn".to_string(),
        };
        assert!(tree.push_resource_warning("s", &warn, NOW).expect("warn"));
        assert!(
            !tree
                .push_resource_warning("s", &warn, NOW)
                .expect("重复不追加")
        );
        let block = Warning {
            code: "resource_blocked".to_string(),
            severity: Severity::Block,
            message: "block".to_string(),
            ..warn
        };
        assert!(
            tree.push_resource_warning("s", &block, NOW)
                .expect("block")
        );
        let events = tree.events_since("s", 0).expect("events");
        let kinds: Vec<_> = events
            .iter()
            .map(|event| &event.kind)
            .filter(|kind| {
                matches!(
                    kind,
                    EventKind::ResourceWarning { .. } | EventKind::SessionBlocked { .. }
                )
            })
            .collect();
        assert_eq!(kinds.len(), 2, "{kinds:?}");
        assert!(matches!(kinds[0], EventKind::ResourceWarning { .. }));
        assert!(matches!(kinds[1], EventKind::SessionBlocked { .. }));
    }

    #[test]
    fn lease_claim_release_force_and_non_owner_send() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.mark_started("s", NOW).expect("启动");

        tree.claim("s", "a", false).expect("claim a");
        tree.send("s", "a", None, Some("hi"), false)
            .expect("owner 可发送");
        assert_eq!(
            tree.send("s", "b", None, Some("hi"), false).unwrap_err(),
            SessionTreeError::PermissionDenied
        );
        assert_eq!(
            tree.claim("s", "b", false).unwrap_err(),
            SessionTreeError::PermissionDenied
        );
        tree.claim("s", "b", true).expect("force 抢占");

        let actions: Vec<LeaseAction> = tree
            .events_since("s", 0)
            .unwrap()
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::LeaseChanged { action, .. } => Some(*action),
                _ => None,
            })
            .collect();
        assert_eq!(
            actions,
            vec![
                LeaseAction::Acquired,
                LeaseAction::Revoked,
                LeaseAction::Acquired
            ]
        );

        tree.release("s", "b").expect("release b");
        assert_eq!(
            tree.release("s", "a").unwrap_err(),
            SessionTreeError::PermissionDenied
        );
    }

    #[test]
    fn tree_status_resources_and_prune() {
        let (mut tree, root) = tree_with_root();
        tree.create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("子会话");

        let all = tree.tree(None);
        let paths: Vec<&str> = all.iter().map(|session| session.path.as_str()).collect();
        assert_eq!(paths, vec!["default", "default/1"]);

        let created = tree.tree(Some(&[SessionState::Created]));
        assert_eq!(created.len(), 2);

        let status = tree.status(&root).expect("status");
        assert_eq!(status.session_id, root);

        let own = tree.resources(&root, false).expect("resources");
        assert!(own.resources.pty);
        assert_eq!(own.resources.children, 1);
        let subtree = tree.resources(&root, true).expect("resources subtree");
        assert_eq!(subtree.resources.children, 1);

        tree.mark_exited("c1", 0, NOW).expect("退出子会话");
        let pruned = tree.prune(Some(&[SessionState::Exited]), None, 0);
        assert_eq!(pruned, 1);
        assert_eq!(tree.status("c1").unwrap_err(), SessionTreeError::NotFound);
        assert_eq!(tree.tree(None).len(), 1);
    }

    #[test]
    fn remove_drops_only_target_and_frees_path() {
        let (mut tree, root) = tree_with_root();
        tree.create_with_id("c1".to_string(), child_params(&root, None), NOW)
            .expect("子会话");

        assert!(tree.remove("c1"));
        assert_eq!(tree.status("c1").unwrap_err(), SessionTreeError::NotFound);
        // 移除后路径被释放：同段名可再次创建。
        let recreated = tree
            .create_with_id("c2".to_string(), child_params(&root, None), NOW)
            .expect("路径应已释放");
        assert_eq!(recreated.session.path, "default/1");

        // 其他会话不受影响。
        assert_eq!(tree.status(&root).expect("根会话应保留").path, "default");
        // 不存在时返回 false，不 panic、不改动树。
        assert!(!tree.remove("missing"));
        assert_eq!(tree.tree(None).len(), 2);
    }

    #[test]
    fn prune_respects_older_than() {
        let mut tree = SessionTree::new(Limits::default());
        tree.create_with_id("s".to_string(), root_params(None), NOW)
            .expect("创建");
        tree.mark_exited("s", 0, NOW).expect("退出");
        let now_ms = offset_ms(crate::parse_rfc3339("2026-01-01T00:10:00Z").unwrap());
        assert_eq!(tree.prune(None, Some(600_001), now_ms), 0);
        assert_eq!(tree.prune(None, Some(600_000), now_ms), 1);
    }

    /// 构造基础 shell 事件：B/C/D 显式 Clean，其余不带写者字段。
    fn shell_event(kind: ShellEventKind) -> ShellEvent {
        let pty_writers = match kind {
            ShellEventKind::PromptEnd
            | ShellEventKind::CommandStart
            | ShellEventKind::CommandEnd => Some(termx_protocol::shell_events::PtyWriters::Clean),
            _ => None,
        };
        ShellEvent {
            kind,
            pty_writers,
            code: None,
            id: None,
            command: None,
            started_at_ms: None,
            ended_at_ms: None,
            data: None,
            dropped: false,
            interactive: false,
        }
    }

    #[test]
    fn managed_events_drive_state_and_records() {
        let (mut tree, root) = tree_with_root();
        tree.mark_started(&root, NOW).expect("started");
        tree.enable_managed(&root, 8, 1024).expect("enable");
        let pending = tree
            .managed_begin(&root, "echo hi\n", 1_000)
            .expect("begin");

        // B -> waiting_input 状态与事件。
        tree.managed_apply(&root, &shell_event(ShellEventKind::PromptEnd), NOW)
            .expect("B");
        assert_eq!(tree.status(&root).unwrap().state, SessionState::WaitingInput);
        let events = tree.events_since(&root, 0).expect("events");
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            EventKind::WaitingInput { reason, .. } if reason.as_str() == "shell_integration"
        )));

        // C -> 回 running，并绑定 pending 的 command-id。
        let mut start = shell_event(ShellEventKind::CommandStart);
        start.command = Some("echo hi".to_string());
        let changed = tree.managed_apply(&root, &start, NOW).expect("C");
        assert_eq!(changed.as_deref(), Some(pending.as_str()));
        assert_eq!(tree.status(&root).unwrap().state, SessionState::Running);

        // O -> 追加输出。
        let mut output = shell_event(ShellEventKind::CommandOutput);
        output.data = Some(BASE64.encode(b"hi\n"));
        tree.managed_apply(&root, &output, NOW).expect("O");

        // D -> 记录结束，状态保持 running。
        let mut end = shell_event(ShellEventKind::CommandEnd);
        end.code = Some(0);
        tree.managed_apply(&root, &end, NOW).expect("D");
        assert_eq!(tree.status(&root).unwrap().state, SessionState::Running);

        let executed = tree.managed_exec(&root, &pending).expect("exec");
        assert_eq!(executed.status, "done");
        assert_eq!(executed.output, "hi\n");
        assert_eq!(executed.exit_code, Some(0));

        let transcript = tree
            .managed_read(&root, None, Some(&pending))
            .expect("read");
        assert_eq!(transcript.commands.len(), 1);
        assert!(tree.managed_revision(&root).is_some());
    }

    #[test]
    fn managed_apis_reject_non_managed_session() {
        let (mut tree, root) = tree_with_root();
        assert!(matches!(
            tree.managed_read(&root, None, None),
            Err(SessionTreeError::BadRequest(_))
        ));
        assert!(
            matches!(
                tree.managed_begin(&root, "ls", 1),
                Err(SessionTreeError::BadRequest(_))
            ),
            "未启用记录时 begin 应返回 BadRequest"
        );
        assert_eq!(tree.managed_revision(&root), None);
        assert!(tree.managed_exec(&root, "missing").is_none());
    }

    #[test]
    fn set_runtime_updates_metadata_and_rejects_missing() {
        let (mut tree, root) = tree_with_root();
        let runtime = SessionRuntime {
            id: Some("termx-pwsh".to_string()),
            version: Some("0.1.0".to_string()),
            sha256: Some("abc123".to_string()),
            source: RuntimeSource::Cache,
        };
        tree.set_runtime(&root, runtime.clone())
            .expect("写入 runtime 应成功");
        assert_eq!(tree.status(&root).unwrap().runtime, runtime);
        assert_eq!(
            tree.set_runtime("missing", runtime).unwrap_err(),
            SessionTreeError::NotFound
        );
    }
}
