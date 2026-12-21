//! M2-S1 事件驱动命令记录：只由 `A/B/C/D/O/X` 带外事件驱动，供受管 shell 的
//! `session.exec` / `session.transcript` 使用。
//!
//! 契约见 `docs/specs/PROTOCOL.md` §8.3/§9 与
//! `docs/design/HOST_OUTPUT_EVENTS.md`：
//! - 不依赖静默 / 文本标记 / prompt 字符，也不做降级推断；
//! - 命令结束只由 `D` 决定，退出码原样透传，不伪造；
//! - 记录状态只有 `running` / `done`，失败退出码仍是 `done` + `exit_code`；
//! - `O` 输出以 base64 承载 UTF-8 文本，读取时剥离 ANSI；单条超限截断并标记
//!   `incomplete`，`D{dropped:true}` 同样标记 `incomplete` 且不可被清除。
//!
//! 本模块只做内存记录，不接进程 / PTY / service。

use std::collections::VecDeque;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use termx_protocol::contract::{CommandRecord, ExecResult, TranscriptResult};
use termx_protocol::shell_events::{PtyWriters, ShellEvent, ShellEventKind};
use time::OffsetDateTime;
use ulid::Ulid;

/// 默认保留的命令记录条数。
pub const DEFAULT_MANAGED_CAPACITY: usize = 64;

/// 默认单条命令输出上限（64 KiB）。
pub const DEFAULT_PER_COMMAND_LIMIT: usize = 64 * 1024;

/// `session.transcript` 缺省返回的最近记录条数。
pub const DEFAULT_TRANSCRIPT_LIMIT: u32 = 20;

/// 事件来源标识：受管 shell 的带外事件。
const SOURCE_SHELL_INTEGRATION: &str = "shell_integration";
/// 无 `O` 时由 C/D 窗口内 PTY 字节补齐的来源。
const SOURCE_PTY_WINDOW: &str = "pty_window";

/// 记录状态；失败退出码仍是 `Done`，不引入 `error`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedStatus {
    /// 命令已开始、尚未收到 `D`。
    Running,
    /// 命令已由 `D` 结束。
    Done,
}

impl ManagedStatus {
    /// 线上状态字符串。
    const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
        }
    }
}

/// 单条已发出的命令（`send` / `exec` 写入前生成，`C` 到达前存在）。
#[derive(Debug, Clone)]
struct PendingCommand {
    /// 预分配的 command-id。
    id: String,
    /// 命令文本（已去末尾 CR/LF）。
    command: String,
    /// 发送时间（Unix 毫秒）。
    started_at_ms: i64,
}

/// 一条命令记录。
#[derive(Debug, Clone)]
struct ManagedCommand {
    /// command-id。
    id: String,
    /// 命令文本（已去末尾 CR/LF）。
    command: String,
    /// 开始时间（Unix 毫秒）。
    started_at_ms: i64,
    /// 结束时间（Unix 毫秒）；未结束为 `None`。
    ended_at_ms: Option<i64>,
    /// 记录状态。
    status: ManagedStatus,
    /// 累积的原始输出（UTF-8，读取时再剥离 ANSI）。
    output: String,
    /// 真实退出码；未知为 `None`。
    exit_code: Option<i32>,
    /// 结束证据来源。
    source: String,
    /// 输出文本是否已知可能缺失（截断 / 丢弃 / 非 UTF-8）。
    incomplete: bool,
    /// 是否收到过任何 `O` 输出（成功解码的非空/空文本帧）。
    seen_output: bool,
    /// 是否收到过该命令的 `O` 事件（含解码失败/非法帧，用于避免误改来源）。
    saw_output_event: bool,
    /// 是否收到过 host 标记为交互 Prompt 的 `O` 输出（`interactive=true`）。
    interactive: bool,
}

impl ManagedCommand {
    /// 转换为协议 `CommandRecord`，输出在读取时剥离 ANSI。
    fn to_record(&self) -> CommandRecord {
        CommandRecord {
            command_id: self.id.clone(),
            command: self.command.clone(),
            started_at: ms_to_rfc3339(self.started_at_ms),
            ended_at: self.ended_at_ms.map(ms_to_rfc3339),
            status: self.status.as_str().to_string(),
            output: strip_ansi(&self.output),
            exit_code: self.exit_code,
            source: self.source.clone(),
            incomplete: Some(self.incomplete),
            interactive: self.interactive.then_some(true),
        }
    }
}

/// 事件驱动的命令记录缓冲；可 `Clone`。
#[derive(Debug, Clone)]
pub struct ManagedTranscript {
    /// 保留的命令记录，按开始顺序。
    records: VecDeque<ManagedCommand>,
    /// 最大保留条数（至少 1）。
    capacity: usize,
    /// 已发送、`C` 尚未到达的 pending 命令。
    pending: Option<PendingCommand>,
    /// 当前运行中记录在 `records` 中的下标。
    current: Option<usize>,
    /// 每次状态 / 输出变化递增的修订号。
    revision: u64,
    /// 单条命令输出上限（字节）。
    per_command_limit: usize,
    /// 当前命令的 C/D 窗口内 PTY 文本（仅无 `O` 时使用）。
    pty_window: String,
    /// `pty_window` 的跨 chunk 未完整 UTF-8 尾字节。
    pty_pending: Vec<u8>,
    /// PTY 窗口是否因超限截断。
    pty_truncated: bool,
    /// PTY 窗口是否包含非法 UTF-8。
    pty_invalid: bool,
    /// prompt 已结束、等待下一条 `C`；用于捕获 D 后的后台写者。
    post_command: bool,
    /// 宿主处于 `A..B` prompt 窗口，期间 PTY 字节属于 prompt，不算后台输出。
    prompt_active: bool,
    /// `I..C` 输入行阶段；该窗口内 PTY 字节（回声/编辑/补全/渲染）一律清空、不算后台输出。
    input_active: bool,
    /// `I..C` 输入阶段的 PTY 字节缓冲：其中与即将执行的命令精确匹配的回显
    /// 在 `C` 时作为新命令 `pty_window` 的前导回显保留（ConPTY 回显/事件乱序时
    /// 不丢失；有 `O` 时仍由精确覆盖剥离）。
    input_pty: String,
    /// `input_pty` 的跨 chunk 未完整 UTF-8 尾字节。
    input_pty_pending: Vec<u8>,
    /// `input_pty` 是否因超限截断（与非法 UTF-8 分开，prompt 行之后的截断不影响前缀）。
    input_pty_truncated: bool,
    /// `input_pty` 是否包含非法 UTF-8。
    input_pty_invalid: bool,
    /// 本次 `I..C` 是否已见到已知 prompt 行（之后为输入回显/编辑）。
    input_prompt_seen: bool,
    /// 本次 `A..B`/`B..I` 是否已观察到 prompt 渲染（输入窗口据此跳过 echo 归因）。
    prompt_rendered_for_input: bool,
    /// 最近一次 `B` 的 `pty_writers=clean`，供 `I..C` 迟到字节归因使用。
    input_writer_clean: bool,
    /// 最近一次 `A`/`B` 得到的 prompt 文本（旧 host 从 `A..B` 窗口捕获）。
    prompt_text: String,
    /// 本次 prompt 窗口建立前的 prompt 文本（用于剥离上一条 prompt 回显）。
    window_old_prompt: String,
    /// `A..B` prompt 窗口内收到的 PTY 文本，仅用于旧 host 更新 prompt 文本。
    prompt_capture: String,
    /// `prompt_capture` 的跨 chunk 未完整 UTF-8 尾字节。
    prompt_capture_pending: Vec<u8>,
    /// prompt 捕获是否完整且合法（截断/非法 UTF-8 时不得作为 prompt 文本）。
    prompt_capture_valid: bool,
    /// 本次 `A` 是否上报了 prompt 文本（`A.command` 为 Some）。
    prompt_reported: bool,
    /// 当前 prompt 窗口是否来自上报 prompt 的新 host（跨 B 保留到下一个 C）。
    prompt_reported_host: bool,
    /// 该 host 是否曾在上报 prompt 文本（跨命令保留，用于 exec 迟到归因等待）。
    host_reports_prompt: bool,
    /// 刚结束命令是否仍在等待下一次 prompt 渲染字节（exec 取快照前等待迟到归因）。
    prompt_render_pending: bool,
    /// D 后、下一条 C 前、prompt 窗口外的 PTY 字节（后台写者证据）。
    late_pty: String,
    /// `late_pty` 的跨 chunk 未完整 UTF-8 尾字节。
    late_pty_pending: Vec<u8>,
    /// `late_pty` 是否因超限截断。
    late_pty_truncated: bool,
    /// `late_pty` 是否包含非法 UTF-8。
    late_pty_invalid: bool,
    /// 上一条命令是否检测到后台写者证据（供 service 发警告）。
    background_output: bool,
    /// 最近一次 `A`/`B`/`C`/`D` 的写者探测显式 unknown 或 `B`/`C`/`D` 缺失，输出精确性未验证（供 service 发警告）。
    writer_unverified: bool,
}

impl Default for ManagedTranscript {
    fn default() -> Self {
        Self::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT)
    }
}

impl ManagedTranscript {
    /// 以显式容量（记录条数）与单条输出上限（字节）创建空记录。
    pub fn new(capacity: usize, per_command_limit: usize) -> Self {
        Self {
            records: VecDeque::new(),
            capacity: capacity.max(1),
            pending: None,
            current: None,
            revision: 0,
            per_command_limit,
            pty_window: String::new(),
            pty_pending: Vec::new(),
            pty_truncated: false,
            pty_invalid: false,
            post_command: false,
            prompt_active: false,
            input_active: false,
            input_pty: String::new(),
            input_pty_pending: Vec::new(),
            input_pty_truncated: false,
            input_pty_invalid: false,
            input_prompt_seen: false,
            prompt_rendered_for_input: false,
            input_writer_clean: false,
            prompt_text: String::new(),
            window_old_prompt: String::new(),
            prompt_capture: String::new(),
            prompt_capture_pending: Vec::new(),
            prompt_capture_valid: true,
            prompt_reported: false,
            prompt_reported_host: false,
            host_reports_prompt: false,
            prompt_render_pending: false,
            late_pty: String::new(),
            late_pty_pending: Vec::new(),
            late_pty_truncated: false,
            late_pty_invalid: false,
            background_output: false,
            writer_unverified: false,
        }
    }

    /// 记录 `send` / `exec` 已发送但 `C` 未到的命令，返回预分配 command-id。
    ///
    /// 命令文本去掉末尾 CR/LF；已有 pending 时被替换（旧命令未被执行）。
    pub fn begin_pending(&mut self, command: &str, now_ms: i64) -> String {
        let id = Ulid::generate().to_string();
        self.pending = Some(PendingCommand {
            id: id.clone(),
            command: clean_command(command),
            started_at_ms: now_ms,
        });
        self.revision += 1;
        id
    }

    /// 收到 `X`：撤销 pending，不产生记录。返回是否确有 pending 被撤销。
    pub fn cancel_pending(&mut self) -> bool {
        if self.pending.take().is_some() {
            self.revision += 1;
            true
        } else {
            false
        }
    }

    /// 应用一条 shell 事件，返回发生变化的 command-id。
    ///
    /// - `C`：绑定 pending（或新建记录），以 `C` 自带 id/command 为准；
    /// - `O`：base64 解码后追加到当前运行记录；
    /// - `D`：结束当前 / 按 id 匹配的运行记录，写入真实退出码；
    /// - `X`：只撤销 pending，不伪造完成，并清空输入/迟到窗口；
    /// - `A`：结算 `D..A` 的后台证据后进入 prompt 窗口；
    /// - `B`：按 host 上报的写者状态标上一条已结束记录并开启 `B..C` 窗口；
    /// - `S` / `K`：同步屏障，不改变记录与 revision。
    pub fn apply(&mut self, event: &ShellEvent) -> Option<String> {
        match event.kind {
            ShellEventKind::CommandStart => self.apply_command_start(event),
            ShellEventKind::CommandOutput => self.apply_output(event),
            ShellEventKind::CommandEnd => self.apply_command_end(event),
            ShellEventKind::CommandAbort => {
                let pending = self.pending.take();
                self.clear_pty_window();
                self.clear_late_pty();
                self.clear_input_pty();
                self.post_command = false;
                self.prompt_active = false;
                self.input_active = false;
                self.prompt_capture.clear();
                self.prompt_capture_pending.clear();
                self.prompt_capture_valid = true;
                self.prompt_reported = false;
                self.prompt_reported_host = false;
                self.prompt_render_pending = false;
                if let Some(pending) = pending {
                    self.revision += 1;
                    Some(pending.id)
                } else {
                    None
                }
            }
            ShellEventKind::PromptStart => {
                // D..A 缺口内的字节是后台/迟到证据；到达 A 立即结算，
                // 不等下一条 C，空闲 daemon 也能及时标上一条记录。
                // 但 I..A（空回车/Ctrl-C 等输入阶段）的字节只是输入回显，
                // 在输入窗口内不结算后台证据，只清空该窗口。
                // A 携带本次 prompt 文本（`command` 字段）：prompt 字节可能因
                // 事件与 PTY 双通道乱序先于 A 到达，按 host 上报的 prompt 文本
                // 识别并排除，不把 host 自己的 prompt 当后台写者。旧 host /
                // 超长 prompt 不上报时不在 A 处用旧 prompt 归因（清空迟到窗口，
                // 由 A..B 捕获在 B 更新 prompt 文本，B 的 OS 探测判定窗口写者）。
                let old_prompt = self.prompt_text.clone();
                self.window_old_prompt = old_prompt.clone();
                let reported = event.command.clone();
                if let Some(prompt) = reported.as_deref() {
                    self.prompt_text = prompt.to_string();
                }
                self.prompt_capture.clear();
                self.prompt_capture_pending.clear();
                self.prompt_capture_valid = true;
                self.prompt_reported = reported.is_some();
                self.prompt_reported_host = reported.is_some();
                self.prompt_rendered_for_input = false;
                if reported.is_some() {
                    self.host_reports_prompt = true;
                }
                if event.pty_writers == Some(PtyWriters::Unknown) {
                    self.writer_unverified = true;
                }
                let prompt_writer = writer_evidence(event);
                let prompt_writer_clean = prompt_writer == WriterEvidence::Clean;
                let mut changed = if self.input_active || reported.is_none() {
                    self.clear_late_pty();
                    self.clear_input_pty();
                    None
                } else {
                    let new_prompt = self.prompt_text.clone();
                    self.settle_late_pty(
                        Some(&new_prompt),
                        Some(&old_prompt),
                        None,
                        prompt_writer_clean,
                    )
                };
                if prompt_writer == WriterEvidence::Residual && changed.is_none() {
                    if let Some(id) = self.mark_previous_incomplete() {
                        changed = Some(id);
                    }
                }
                self.prompt_active = true;
                self.post_command = false;
                self.input_active = false;
                changed
            }
            ShellEventKind::PromptEnd => {
                // A..B prompt 窗口的字节不参与文本归因；活跃写者由 B 的 OS 探测判定。
                // 旧 host / 超长 prompt 未随 A 上报时，用本次 A..B 捕获（完整且合法）
                // 更新 prompt 文本，供后续窗口排除 prompt 字节；绝不与旧 prompt 比较标上一条。
                let old_prompt = std::mem::take(&mut self.window_old_prompt);
                self.flush_prompt_capture_pending();
                let captured = std::mem::take(&mut self.prompt_capture);
                self.prompt_capture_pending.clear();
                let capture_valid = std::mem::replace(&mut self.prompt_capture_valid, true);
                if !self.prompt_reported && capture_valid && !captured.is_empty() {
                    self.prompt_text = captured.clone();
                }
                let reported_host_text = event.command.clone();
                self.prompt_reported = false;
                self.prompt_active = false;
                self.post_command = true;
                self.input_active = false;
                let writer_clean = writer_evidence(event) == WriterEvidence::Clean;
                self.input_writer_clean = writer_clean;
                // B 前若没有 A（异常序列），先结算残留的迟到窗口。
                let mut changed = self.settle_late_pty(None, None, None, writer_clean);
                // 新 host 在 B 上报 A..B 的 host-owned 写入文本：按精确覆盖剥离
                // prompt/feedback/prompt 函数写入后，把该窗口内仍未覆盖的 PTY
                // 字节归因到上一条命令（迟到的 native 输出）；旧 host 无此字段
                // 时保持不归因（兼容残余）。B 的 OS 探测仍判定窗口内活跃写者。
                if let Some(host_text) = reported_host_text.as_deref() {
                    let new_prompt = self.prompt_text.clone();
                    if let Some(id) = self.settle_prompt_window_pty(
                        &captured,
                        capture_valid,
                        &old_prompt,
                        &new_prompt,
                        host_text,
                        writer_clean,
                    ) {
                        changed = Some(id);
                    }
                }
                if !captured.is_empty() || self.prompt_text.is_empty() {
                    self.prompt_render_pending = false;
                    self.prompt_rendered_for_input = true;
                }
                match writer_evidence(event) {
                    WriterEvidence::Residual => {
                        if let Some(id) = self.mark_previous_incomplete() {
                            changed = Some(id);
                        }
                    }
                    WriterEvidence::Unverified => self.writer_unverified = true,
                    WriterEvidence::Clean => {}
                }
                changed
            }
            ShellEventKind::InputStart => {
                // B..I 是 prompt/输入过渡窗口：输入回显可能先于 I 到达（事件与
                // PTY 双通道乱序），不能按文本归因上一条；A..B 活跃写者由 B 的
                // OS 探测判定，短暂过渡窗写者属已登记残余。I..C 输入阶段字节
                // 在 C 一律清空、不结算、不按文本比较。
                let pre_seen = self.prompt_rendered_for_input
                    || !self.prompt_reported_host
                    || self.prompt_text.is_empty()
                    || self.late_pty_contains_known_prompt();
                self.prompt_rendered_for_input = false;
                if pre_seen {
                    self.prompt_render_pending = false;
                }
                self.prompt_active = false;
                self.prompt_capture.clear();
                self.prompt_capture_pending.clear();
                self.prompt_capture_valid = true;
                self.clear_late_pty();
                self.clear_input_pty();
                self.input_prompt_seen = pre_seen;
                self.input_active = true;
                None
            }
            // 同步请求/确认只用于带外屏障，不属于命令记录，也不改变 revision。
            ShellEventKind::Sync | ShellEventKind::SyncAck => None,
        }
    }

    /// 处理 `C`：pending 优先绑定，`C` 自带 id/command 覆盖 pending 值。
    fn apply_command_start(&mut self, event: &ShellEvent) -> Option<String> {
        let pending = self.pending.take();
        // exec/send 预分配的 id 必须稳定；宿主 C 自带的 id 只用于内部记录，
        // 不能覆盖调用方已拿到的 command_id。
        let id = pending
            .as_ref()
            .map(|value| value.id.clone())
            .or_else(|| {
                event
                    .id
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| Ulid::generate().to_string());
        let command = event
            .command
            .as_deref()
            .map(clean_command)
            .or_else(|| pending.as_ref().map(|value| value.command.clone()))
            .unwrap_or_default();
        let started_at_ms = event
            .started_at_ms
            .or_else(|| pending.as_ref().map(|value| value.started_at_ms))
            .unwrap_or_else(now_ms);
        // 新命令边界先结算上一条 B..C 的后台输出证据，再开启新窗口。
        // 只有新 host（A 上报 prompt）的迟到字节才允许按 clean 探测并入无 O 的
        // pty_window；旧 host 保持后台证据标记语义。
        let command_writer_clean = writer_evidence(event) == WriterEvidence::Clean
            && self.prompt_reported_host;
        self.finish_background_window(&command, command_writer_clean);
        self.prompt_reported_host = false;
        self.prompt_render_pending = false;
        self.prompt_rendered_for_input = false;
        self.prompt_capture.clear();
        self.prompt_capture_pending.clear();
        self.prompt_capture_valid = true;
        self.prompt_reported = false;
        self.flush_input_pty_pending();
        let input_prompt_seen = std::mem::replace(&mut self.input_prompt_seen, false);
        let input_pty = std::mem::take(&mut self.input_pty);
        self.input_pty_pending.clear();
        let input_truncated = std::mem::replace(&mut self.input_pty_truncated, false);
        let input_invalid = std::mem::replace(&mut self.input_pty_invalid, false);
        let input_unusable = input_invalid || input_truncated;
        if !input_prompt_seen {
            self.attribute_input_prefix(&input_pty, input_unusable, Some(&command));
        }
        let input_echo = if input_unusable {
            None
        } else {
            extract_input_echo(&input_pty, &command, &self.prompt_text)
        };
        let writer = writer_evidence(event);
        let writer_residual = writer == WriterEvidence::Residual;
        if writer == WriterEvidence::Unverified {
            self.writer_unverified = true;
        }
        let record = ManagedCommand {
            id: id.clone(),
            command,
            started_at_ms,
            ended_at_ms: None,
            status: ManagedStatus::Running,
            output: String::new(),
            exit_code: None,
            source: SOURCE_SHELL_INTEGRATION.to_string(),
            incomplete: writer_residual,
            seen_output: false,
            saw_output_event: false,
            interactive: false,
        };
        self.clear_pty_window();
        if let Some(echo) = input_echo {
            let mut piece = echo;
            piece.push('\n');
            if append_bounded(&mut self.pty_window, &piece, self.per_command_limit) {
                self.pty_truncated = true;
            }
        }
        self.current = Some(self.push_record(record));
        if writer_residual {
            self.background_output = true;
        }
        self.revision += 1;
        Some(id)
    }

    /// 追加当前命令 C/D 窗口内的 PTY 字节。
    ///
    /// 只在没有 `O` 时用于 transcript；有 `O` 时该缓冲保留作覆盖证据并在
    /// `D` 上做覆盖比对，仅有未覆盖内容才把混合输出标为 `incomplete`。
    pub fn append_pty(&mut self, data: &[u8]) {
        let running = self.current.filter(|index| {
            self.records
                .get(*index)
                .is_some_and(|record| record.status == ManagedStatus::Running)
        });
        if running.is_some() {
            let limit = self.per_command_limit;
            append_pty_bytes(
                &mut self.pty_window,
                &mut self.pty_pending,
                &mut self.pty_truncated,
                &mut self.pty_invalid,
                data,
                limit,
            );
            return;
        }

        // I..C 输入阶段字节不进入迟到缓冲（在 C 清空），但保留完整窗口缓冲，
        // 用于跨 chunk 识别 prompt 边界后归因迟到输出并提取新命令回显。
        if self.input_active {
            let limit = self.per_command_limit;
            append_pty_bytes(
                &mut self.input_pty,
                &mut self.input_pty_pending,
                &mut self.input_pty_truncated,
                &mut self.input_pty_invalid,
                data,
                limit,
            );
            self.try_settle_input_window();
            return;
        }

        // A..B prompt 窗口：捕获字节供新 host 精确覆盖/旧 host 在 B 更新 prompt 文本。
        if self.prompt_active {
            let limit = self.per_command_limit;
            let mut truncated = false;
            let mut invalid = !self.prompt_capture_valid;
            append_pty_bytes(
                &mut self.prompt_capture,
                &mut self.prompt_capture_pending,
                &mut truncated,
                &mut invalid,
                data,
                limit,
            );
            if truncated || invalid {
                self.prompt_capture_valid = false;
            }
            return;
        }
        if !self.post_command {
            return;
        }
        // D 之后、下一条 C 之前、prompt 窗口外的 PTY 字节：不并入任何命令
        // output，只作为迟到/后台证据；结算时按 host-owned 文本整体精确覆盖排除。
        let limit = self.per_command_limit;
        append_pty_bytes(
            &mut self.late_pty,
            &mut self.late_pty_pending,
            &mut self.late_pty_truncated,
            &mut self.late_pty_invalid,
            data,
            limit,
        );
    }
    /// 处理 `O`：严格 UTF-8 解码，超限截断并标记 `incomplete`。
    fn apply_output(&mut self, event: &ShellEvent) -> Option<String> {
        let index = self.current.filter(|index| {
            self.records
                .get(*index)
                .is_some_and(|record| record.status == ManagedStatus::Running)
        })?;
        let limit = self.per_command_limit;
        let record = &mut self.records[index];
        record.saw_output_event = true;
        if event.interactive {
            record.interactive = true;
        }
        let Some(data) = event.data.as_deref() else {
            // `O` 缺少 data：仍是畸形输出帧，显式标记可能缺失。
            record.incomplete = true;
            let id = record.id.clone();
            self.revision += 1;
            return Some(id);
        };
        let decoded = BASE64
            .decode(data)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        match decoded {
            Some(text) => {
                if append_bounded(&mut record.output, &text, limit) {
                    record.incomplete = true;
                }
                record.seen_output = true;
            }
            None => {
                // 非 UTF-8 / 非法 base64：跳过该帧并标记文本可能缺失，不 panic。
                record.incomplete = true;
            }
        }
        let id = record.id.clone();
        self.revision += 1;
        Some(id)
    }

    /// 处理 `D`：结束运行记录，写入真实退出码；`dropped` 透传为 `incomplete`。
    fn apply_command_end(&mut self, event: &ShellEvent) -> Option<String> {
        let wanted = event.id.as_deref().filter(|value| !value.is_empty());
        // 单会话同一时刻只有一个运行命令；优先结束 current，兼容宿主 C/D 的 id 与
        // service 预分配 command_id 不一致。
        let index = self
            .current
            .filter(|index| {
                self.records
                    .get(*index)
                    .is_some_and(|record| record.status == ManagedStatus::Running)
            })
            .or_else(|| self.find_running(wanted))?;
        let ended_at_ms = event.ended_at_ms.unwrap_or_else(now_ms);
        let writer = writer_evidence(event);
        let writer_residual = writer == WriterEvidence::Residual;
        if writer == WriterEvidence::Unverified {
            self.writer_unverified = true;
        }
        self.flush_pty_window_pending();
        let pty = std::mem::take(&mut self.pty_window);
        let pty_truncated = std::mem::take(&mut self.pty_truncated);
        let pty_invalid = std::mem::take(&mut self.pty_invalid);
        let limit = self.per_command_limit;
        let record_command = self.records[index].command.clone();
        let prompt_text = self.prompt_text.clone();
        let record = &mut self.records[index];
        record.status = ManagedStatus::Done;
        record.ended_at_ms = Some(ended_at_ms);
        record.exit_code = event.code;
        if !record.seen_output && !record.saw_output_event {
            if !pty.is_empty() || pty_truncated || pty_invalid {
                record.source = SOURCE_PTY_WINDOW.to_string();
                if append_bounded(&mut record.output, &pty, limit)
                    || pty_truncated
                    || pty_invalid
                {
                    record.incomplete = true;
                }
            } else {
                record.source = SOURCE_SHELL_INTEGRATION.to_string();
            }
        } else {
            record.source = SOURCE_SHELL_INTEGRATION.to_string();
            if record.seen_output {
                // 有 `O` 时宿主自己的输出也会镜像到 PTY（及滞后的 prompt/回显）。
                // 截断/非法 PTY 缓存一律标不完整；否则做规范化整体序列的精确覆盖：
                // 仅当剩余 PTY 可见文本不是 `O`/prompt 的精确顺序拼接（native 段）才标
                // 混合不完整，不做逐行子串匹配，不能仅凭 `pty` 非空判定。
                if pty_truncated || pty_invalid {
                    record.incomplete = true;
                } else {
                    let pty_lines = visible_lines(&pty);
                    let remaining =
                        strip_prompt_echo_lines(&pty_lines, &record_command, &prompt_text);
                    let residual = squash_lines(remaining);
                    if !pty_text_covered(&residual, &record.output, &prompt_text) {
                        record.incomplete = true;
                    }
                }
            }
        }
        if event.dropped {
            record.incomplete = true;
        }
        // D 仍持有父 console 的额外进程：OS 事实判据，本命令可能已被污染。
        if writer_residual {
            record.incomplete = true;
        }
        let id = record.id.clone();
        if self.current == Some(index) {
            self.current = None;
        }
        if writer_residual {
            self.background_output = true;
        }
        // D 之后到 A 之前的 PTY 字节属于后台/迟到证据，进入同一 late 缓冲。
        self.post_command = true;
        self.prompt_active = false;
        self.input_active = false;
        self.clear_late_pty();
        self.prompt_render_pending = self.host_reports_prompt;
        self.revision += 1;
        Some(id)
    }

    /// `session.exec` 结果；命令不存在返回 `None`。
    pub fn exec_result(&self, command_id: &str) -> Option<ExecResult> {
        let record = self.records.iter().find(|record| record.id == command_id)?;
        Some(ExecResult {
            command_id: record.id.clone(),
            status: record.status.as_str().to_string(),
            output: strip_ansi(&record.output),
            exit_code: record.exit_code,
            incomplete: Some(record.incomplete),
            interactive: record.interactive.then_some(true),
            timed_out: false,
        })
    }

    /// `session.transcript`：`command_id` 优先，否则最近 `limit` 条（默认 20）。
    ///
    /// pending 不在 `records` 中，因此天然被跳过；运行中记录会以 `running` 返回。
    pub fn read(&self, limit: Option<u32>, command_id: Option<&str>) -> TranscriptResult {
        let selected: Vec<&ManagedCommand> = match command_id {
            Some(id) => self
                .records
                .iter()
                .filter(|record| record.id == id)
                .collect(),
            None => {
                let limit = limit.unwrap_or(DEFAULT_TRANSCRIPT_LIMIT) as usize;
                let skip = self.records.len().saturating_sub(limit);
                self.records.iter().skip(skip).collect()
            }
        };
        TranscriptResult {
            commands: selected.into_iter().map(ManagedCommand::to_record).collect(),
        }
    }

    /// 当前修订号；每次状态 / 输出变化递增。
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// 指定命令是否仍在运行（未知 id 视为 `false`）。
    pub fn is_running(&self, command_id: &str) -> bool {
        self.records
            .iter()
            .any(|record| record.id == command_id && record.status == ManagedStatus::Running)
    }

    /// 最近一条已结束命令是否仍在等待下一次 prompt 渲染字节（exec 取快照前等待
    /// 迟到 PTY 输出归因结算）。
    pub const fn prompt_render_pending(&self) -> bool {
        self.prompt_render_pending
    }

    /// 查找运行中记录：优先按 id，其次回退到当前记录。
    fn find_running(&self, id: Option<&str>) -> Option<usize> {
        if let Some(id) = id {
            if let Some(index) = self
                .records
                .iter()
                .position(|record| record.id == id && record.status == ManagedStatus::Running)
            {
                return Some(index);
            }
        }
        self.current.filter(|index| {
            self.records
                .get(*index)
                .is_some_and(|record| record.status == ManagedStatus::Running)
        })
    }

    /// 清空当前命令的 PTY 窗口与截断/编码标记。
    fn clear_pty_window(&mut self) {
        self.pty_window.clear();
        self.pty_pending.clear();
        self.pty_truncated = false;
        self.pty_invalid = false;
    }

    /// 清空 D 后的后台输出证据缓冲。
    fn clear_late_pty(&mut self) {
        self.late_pty.clear();
        self.late_pty_pending.clear();
        self.late_pty_truncated = false;
        self.late_pty_invalid = false;
    }

    /// 清空 I..C 输入阶段缓冲。
    fn clear_input_pty(&mut self) {
        self.input_pty.clear();
        self.input_pty_pending.clear();
        self.input_pty_truncated = false;
        self.input_pty_invalid = false;
        self.input_prompt_seen = false;
    }

    /// flush `pty_window` 的未完整 UTF-8 尾字节（残尾按非法/不完整处理）。
    fn flush_pty_window_pending(&mut self) {
        let limit = self.per_command_limit;
        flush_pty_bytes(
            &mut self.pty_window,
            &mut self.pty_pending,
            &mut self.pty_truncated,
            &mut self.pty_invalid,
            limit,
        );
    }

    /// flush `late_pty` 的未完整 UTF-8 尾字节。
    fn flush_late_pty_pending(&mut self) {
        let limit = self.per_command_limit;
        flush_pty_bytes(
            &mut self.late_pty,
            &mut self.late_pty_pending,
            &mut self.late_pty_truncated,
            &mut self.late_pty_invalid,
            limit,
        );
    }

    /// flush `input_pty` 的未完整 UTF-8 尾字节。
    fn flush_input_pty_pending(&mut self) {
        let limit = self.per_command_limit;
        flush_pty_bytes(
            &mut self.input_pty,
            &mut self.input_pty_pending,
            &mut self.input_pty_truncated,
            &mut self.input_pty_invalid,
            limit,
        );
    }

    /// flush `prompt_capture` 的未完整 UTF-8 尾字节。
    fn flush_prompt_capture_pending(&mut self) {
        let limit = self.per_command_limit;
        let mut truncated = false;
        let mut invalid = !self.prompt_capture_valid;
        flush_pty_bytes(
            &mut self.prompt_capture,
            &mut self.prompt_capture_pending,
            &mut truncated,
            &mut invalid,
            limit,
        );
        if truncated || invalid {
            self.prompt_capture_valid = false;
        }
    }

    /// 结算 `B..C` 后台输出窗口。
    ///
    /// `I` 之后的 `I..C` 是输入阶段（回显/编辑/补全/终端渲染），字节一律清空、
    /// 不结算为后台证据；无 `I` 的旧/异常序列仍按窗口内字节证据结算。
    /// `command` 为即将开始的命令文本，用于识别先于 `I` 到达的输入回显。
    fn finish_background_window(&mut self, command: &str, writer_clean: bool) {
        if self.input_active {
            self.clear_late_pty();
        } else {
            self.settle_late_pty(None, None, Some(command), writer_clean);
        }
        self.post_command = false;
        self.prompt_active = false;
        self.input_active = false;
    }

    /// 结算 `late_pty` 证据缓冲并清空。
    ///
    /// 仅用于 `D..A` 与无 `I` 的 `B..C` 窗口；host 自己写出的 prompt、
    /// 输入回显与输出镜像可能因双通道乱序落入迟到窗口，按 host 上报的
    /// prompt 文本、上一条命令文本与其输出覆盖排除。剩余未覆盖内容：
    /// - 上一条有 `O`（mixed/host）：标 `incomplete` + 后台写者警告；
    /// - 上一条无 `O` 且当前事件 OS 探测为 `clean`：视为该命令自身的迟到
    ///   PTY 输出，并入 `pty_window` 输出（`incomplete` 不变）；
    /// - 其余（写者残差/未知或无 `O` 但非 clean）：标 `incomplete`。
    fn settle_late_pty(
        &mut self,
        new_prompt: Option<&str>,
        old_prompt: Option<&str>,
        extra_echo: Option<&str>,
        writer_clean: bool,
    ) -> Option<String> {
        self.flush_late_pty_pending();
        let raw = std::mem::take(&mut self.late_pty);
        let truncated = std::mem::take(&mut self.late_pty_truncated);
        let invalid = std::mem::take(&mut self.late_pty_invalid);
        if raw.is_empty() && !truncated && !invalid {
            return None;
        }
        let old = old_prompt.unwrap_or(&self.prompt_text).to_string();
        let new = new_prompt.unwrap_or(&self.prompt_text).to_string();
        let previous_command = self
            .records
            .back()
            .map(|record| record.command.clone())
            .unwrap_or_default();
        let previous_output = self
            .records
            .back()
            .map(|record| record.output.clone())
            .unwrap_or_default();
        let prompts = [old.as_str(), new.as_str(), self.prompt_text.as_str()];
        let attribution = attribute_late(
            LateBytes {
                raw: &raw,
                truncated,
                invalid,
            },
            &prompts,
            None,
            extra_echo,
            &previous_command,
            &previous_output,
            false,
        );
        self.apply_late_attribution(attribution, writer_clean)
    }

    /// 结算新 host 在 `B` 上报的 `A..B` 窗口 PTY 字节。
    ///
    /// `host_text` 是 host 在 `A..B` 写出的 host-owned 文本（prompt、换行、
    /// prompt 函数延后写入、feedback 等）；精确剥离后剩余未覆盖字节才是迟到的
    /// 上一条命令输出（native）或窗口内写者证据。旧 host 无此字段时不会调用，
    /// 保持不归因的兼容路径。
    fn settle_prompt_window_pty(
        &mut self,
        captured: &str,
        capture_valid: bool,
        old_prompt: &str,
        new_prompt: &str,
        host_text: &str,
        writer_clean: bool,
    ) -> Option<String> {
        if captured.is_empty() && capture_valid {
            return None;
        }
        let previous_command = self
            .records
            .back()
            .map(|record| record.command.clone())
            .unwrap_or_default();
        let previous_output = self
            .records
            .back()
            .map(|record| record.output.clone())
            .unwrap_or_default();
        let prompts = [old_prompt, new_prompt, self.prompt_text.as_str()];
        let attribution = attribute_late(
            LateBytes {
                raw: captured,
                truncated: !capture_valid,
                invalid: false,
            },
            &prompts,
            Some(host_text),
            None,
            &previous_command,
            &previous_output,
            writer_clean,
        );
        self.apply_late_attribution(attribution, writer_clean)
    }

    /// `late_pty`（B..I 过渡窗）是否已含已知 prompt 行。
    fn late_pty_contains_known_prompt(&self) -> bool {
        let prompt_lines = known_prompt_lines(&self.prompt_text);
        if prompt_lines.is_empty() || self.late_pty.is_empty() {
            return false;
        }
        visible_lines(&self.late_pty)
            .iter()
            .any(|line| prompt_lines.contains(&squash_text(line)))
    }

    /// `I..C` 输入阶段：用完整窗口缓冲识别已知 prompt 行（支持 prompt 行/native
    /// 行跨 chunk 拆分），把 prompt 行之前的可见行归因到上一条命令；prompt 行
    /// 之后（输入回显/编辑）忽略。仅新 host 启用。
    fn try_settle_input_window(&mut self) -> Option<String> {
        if !self.prompt_reported_host || self.records.back().is_none() || self.input_prompt_seen {
            return None;
        }
        let prompt_lines = known_prompt_lines(&self.prompt_text);
        if prompt_lines.is_empty() {
            return None;
        }
        let lines = visible_lines(&self.input_pty);
        let split = lines
            .iter()
            .position(|line| prompt_lines.contains(&squash_text(line)))?;
        let prefix = lines[..split].join("\n");
        self.input_prompt_seen = true;
        self.prompt_render_pending = false;
        // 已识别 prompt 行说明完整前缀已入缓冲；prompt 行之后的截断不污染前缀。
        self.attribute_input_prefix(&prefix, self.input_pty_invalid, None)
    }

    /// 对 `I..C` 收集到的迟到前缀按整体序列精确覆盖归因到上一条命令；
    /// `unrecoverable` 表示截断/非法 UTF-8（无法并入文本，标 incomplete）。
    fn attribute_input_prefix(
        &mut self,
        raw: &str,
        unrecoverable: bool,
        extra_echo: Option<&str>,
    ) -> Option<String> {
        if raw.is_empty() && !unrecoverable {
            return None;
        }
        let previous_command = self
            .records
            .back()
            .map(|record| record.command.clone())
            .unwrap_or_default();
        let previous_output = self
            .records
            .back()
            .map(|record| record.output.clone())
            .unwrap_or_default();
        let prompt = self.prompt_text.clone();
        let prompts = [prompt.as_str()];
        let attribution = attribute_late(
            LateBytes {
                raw,
                truncated: unrecoverable,
                invalid: false,
            },
            &prompts,
            None,
            extra_echo,
            &previous_command,
            &previous_output,
            false,
        );
        let clean = self.input_writer_clean;
        self.apply_late_attribution(attribution, clean)
    }

    /// 应用迟到 PTY 字节归因结果。
    fn apply_late_attribution(
        &mut self,
        attribution: LateAttribution,
        writer_clean: bool,
    ) -> Option<String> {
        if !attribution.polluted {
            return None;
        }
        let can_fold = writer_clean && !attribution.residual_lines.is_empty();
        let unrecoverable = attribution.unrecoverable;
        let limit = self.per_command_limit;
        {
            let record = self.records.back_mut()?;
            if record.status == ManagedStatus::Running {
                return None;
            }
            if writer_clean
                && !record.seen_output
                && !record.saw_output_event
                && (can_fold || unrecoverable)
            {
                if can_fold {
                    let mut addition = String::new();
                    if !record.output.is_empty() && !record.output.ends_with('\n') {
                        addition.push('\n');
                    }
                    addition.push_str(&attribution.residual_lines.join("\n"));
                    addition.push('\n');
                    if append_bounded(&mut record.output, &addition, limit) {
                        record.incomplete = true;
                    }
                }
                if unrecoverable {
                    record.incomplete = true;
                }
                record.source = SOURCE_PTY_WINDOW.to_string();
                let id = record.id.clone();
                self.revision += 1;
                return Some(id);
            }
        }
        self.mark_previous_incomplete()
    }

    /// 把上一条已结束记录标为 `incomplete` 并置后台输出警告标志。
    fn mark_previous_incomplete(&mut self) -> Option<String> {
        let record = self.records.back_mut()?;
        if record.status == ManagedStatus::Running {
            return None;
        }
        record.incomplete = true;
        let id = record.id.clone();
        self.background_output = true;
        self.revision += 1;
        Some(id)
    }

    /// 取出并清除“上一条命令后检测到后台写者”的标志，供 service 发显式警告。
    pub fn take_background_output(&mut self) -> bool {
        std::mem::take(&mut self.background_output)
    }

    /// 取出并清除“写者探测不可用（unknown/缺失）”的显式降级标志。
    pub fn take_writer_unverified(&mut self) -> bool {
        std::mem::take(&mut self.writer_unverified)
    }

    /// 追加记录并维持容量；返回新记录下标，必要时修正 `current`。
    fn push_record(&mut self, record: ManagedCommand) -> usize {
        self.records.push_back(record);
        while self.records.len() > self.capacity {
            self.records.pop_front();
            self.current = match self.current {
                Some(0) | None => None,
                Some(index) => Some(index - 1),
            };
        }
        self.records.len() - 1
    }
}

/// 迟到 PTY 字节的归因结果。
struct LateAttribution {
    /// 是否含未覆盖内容（native 段、后台写者或不可恢复字节）。
    polluted: bool,
    /// 是否因截断/非法 UTF-8 无法恢复文本。
    unrecoverable: bool,
    /// 精确剥离 host-owned 文本/回显后剩余的可见行。
    residual_lines: Vec<String>,
}

impl LateAttribution {
    /// 无迟到内容或全部被 host-owned 文本覆盖。
    fn clean() -> Self {
        Self {
            polluted: false,
            unrecoverable: false,
            residual_lines: Vec::new(),
        }
    }
}

/// 归因窗口的原始字节与完整性标记。
struct LateBytes<'a> {
    /// 原始 PTY 文本。
    raw: &'a str,
    /// 是否因超限截断。
    truncated: bool,
    /// 是否含非法 UTF-8。
    invalid: bool,
}

/// 迟到窗口归因：剥离 host-owned 可见行（prompt/feedback/B 上报文本）与
/// 精确输入回显后，剩余序列必须能被 prompt/host 文本/上一条输出镜像的精确
/// 拼接覆盖；否则视为未覆盖（native 段或后台写者证据）。
fn attribute_late(
    bytes: LateBytes<'_>,
    prompts: &[&str],
    host_text: Option<&str>,
    extra_echo: Option<&str>,
    previous_command: &str,
    previous_output: &str,
    allow_host_fragment: bool,
) -> LateAttribution {
    let LateBytes {
        raw,
        truncated,
        invalid,
    } = bytes;
    let echo_prompt = prompts.first().copied().unwrap_or("");
    if raw.is_empty() && !truncated && !invalid {
        return LateAttribution::clean();
    }
    let owned = host_owned_lines(prompts, host_text);
    let mut remaining: Vec<String> = visible_lines(raw)
        .into_iter()
        .filter(|line| {
            let squashed = squash_text(line);
            squashed.is_empty() || !owned.contains(&squashed)
        })
        .collect();
    if !previous_command.is_empty() {
        let count = echo_line_count(&remaining, previous_command, echo_prompt);
        if count > 0 {
            remaining.drain(..count);
        }
    }
    if let Some(extra) = extra_echo {
        let echo_prompt = prompts.get(1).copied().unwrap_or(echo_prompt);
        if let Some((start, count)) = find_echo_lines(&remaining, extra, echo_prompt) {
            remaining.drain(start..start + count);
        }
    }
    if truncated || invalid {
        return LateAttribution {
            polluted: true,
            unrecoverable: true,
            residual_lines: remaining,
        };
    }
    if remaining.is_empty() {
        return LateAttribution::clean();
    }
    let residual = squash_lines(&remaining);
    let mut references: Vec<String> = Vec::new();
    for raw_ref in prompts
        .iter()
        .copied()
        .chain(host_text)
        .chain(std::iter::once(previous_output))
    {
        let normalized = normalize_text(raw_ref);
        if !normalized.is_empty() && !references.contains(&normalized) {
            references.push(normalized);
        }
    }
    let polluted = !(covered_by_exact_refs(&residual, &references)
        || (allow_host_fragment && host_fragment_covered(&residual, raw, prompts, host_text)));
    LateAttribution {
        polluted,
        unrecoverable: false,
        residual_lines: remaining,
    }
}

/// `A..B` 在 clean 探测下的部分 host-owned 覆盖：仅接受与 prompt/缺省 host
/// 文本严格相同的前缀或后缀（保留空白，不接受任意中间子串）。
fn host_fragment_covered(
    residual: &str,
    raw: &str,
    prompts: &[&str],
    host_text: Option<&str>,
) -> bool {
    if residual.is_empty() {
        return true;
    }
    let candidate = preserve_visible_text(raw);
    if candidate.is_empty() {
        return false;
    }
    prompts
        .iter()
        .copied()
        .chain(host_text)
        .map(preserve_visible_text)
        .any(|reference| {
            !reference.is_empty()
                && (reference.starts_with(&candidate) || reference.ends_with(&candidate))
        })
}

/// 剥 ANSI 并保留空白的可见文本（仅去掉控制字符与首尾换行），用于 `A..B`
/// 部分 prompt/host 文本的严格前后缀比较。
fn preserve_visible_text(raw: &str) -> String {
    let cleaned = strip_ansi(raw);
    let filtered: String = cleaned
        .chars()
        .filter(|ch| *ch == ' ' || *ch == '\t' || *ch == '\n' || !ch.is_control())
        .collect();
    filtered.trim_matches('\n').to_string()
}

/// 在完整窗口行中寻找精确的命令回显（整行等于命令，或 prompt 后缀 + 完整命令；
/// 可位于前面已有 native 行之后）。返回 `(起始行, 行数)`。
fn find_echo_lines(lines: &[String], command: &str, prompt: &str) -> Option<(usize, usize)> {
    if command.is_empty() {
        return None;
    }
    for start in 0..lines.len() {
        let count = echo_line_count(&lines[start..], command, prompt);
        if count > 0 {
            return Some((start, count));
        }
    }
    None
}

/// 从 `I..C` 输入阶段缓冲中提取与即将执行的命令精确匹配的回显行。
fn extract_input_echo(input: &str, command: &str, prompt: &str) -> Option<String> {
    let lines = visible_lines(input);
    let (start, count) = find_echo_lines(&lines, command, prompt)?;
    Some(lines[start..start + count].join("\n"))
}

/// 收集 prompt 文本的规范化可见行（squash 后非空行），用于识别输入窗口中的
/// prompt 边界。
fn known_prompt_lines(prompt: &str) -> Vec<String> {
    visible_lines(prompt)
        .into_iter()
        .map(|line| squash_text(&line))
        .filter(|line| !line.is_empty())
        .collect()
}

/// 收集 host-owned 可见行（squash 后精确比较），来自 prompt 文本与 B 上报文本。
fn host_owned_lines(prompts: &[&str], host_text: Option<&str>) -> Vec<String> {
    let mut owned = Vec::new();
    for text in prompts.iter().copied().chain(host_text) {
        for line in visible_lines(text) {
            let squashed = squash_text(&line);
            if !squashed.is_empty() && !owned.contains(&squashed) {
                owned.push(squashed);
            }
        }
    }
    owned
}

/// 把文本规范化为可见行：剥 ANSI、去控制字符、按 LF 折行、逐行去首尾空白、丢空行。
fn visible_lines(raw: &str) -> Vec<String> {
    let cleaned = strip_ansi(raw);
    let mut lines = Vec::new();
    let mut current = String::new();
    for ch in cleaned.chars() {
        if ch == '\n' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
            }
            current.clear();
        } else if !ch.is_control() {
            current.push(ch);
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        lines.push(trimmed.to_string());
    }
    lines
}

/// 去掉所有空白与控制字符，得到稳定可见序列。
fn squash_text(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
        .collect()
}

/// 剥 ANSI 后再规范化可见序列。
fn normalize_text(raw: &str) -> String {
    squash_text(&strip_ansi(raw))
}

/// 把多行依次压缩为规范化可见序列。
fn squash_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&squash_text(line));
    }
    out
}

/// 跳过开头与任一 prompt 的可见行精确相等的行（滞后 prompt 字节）。
fn strip_leading_prompt_lines<'a>(lines: &'a [String], prompts: &[&str]) -> &'a [String] {
    let mut prompt_lines: Vec<String> = Vec::new();
    for prompt in prompts {
        for line in visible_lines(prompt) {
            let squashed = squash_text(&line);
            if !squashed.is_empty() && !prompt_lines.contains(&squashed) {
                prompt_lines.push(squashed);
            }
        }
    }
    let mut start = 0;
    while start < lines.len() {
        let squashed = squash_text(&lines[start]);
        if !squashed.is_empty() && prompt_lines.contains(&squashed) {
            start += 1;
        } else {
            break;
        }
    }
    &lines[start..]
}

/// 跳过开头 prompt 行并剥离精确输入回显，返回剩余行。
fn strip_prompt_echo_lines<'a>(
    lines: &'a [String],
    command: &str,
    prompt: &str,
) -> &'a [String] {
    let remaining = strip_leading_prompt_lines(lines, &[prompt]);
    let echo = echo_line_count(remaining, command, prompt);
    &remaining[echo..]
}

/// 去掉窗口开头属于输入行回显的行（精确 prompt 后缀 + 完整命令，或整行精确等于命令）。
///
/// 返回被移除的行数；无回显返回 0。命令与 prompt 均按规范化可见序列比较；
/// prompt 未知时只接受整行/整段精确等于命令，不使用任意前缀后缀。
fn echo_line_count(lines: &[String], command: &str, prompt: &str) -> usize {
    let command_squashed = normalize_text(command);
    if command_squashed.is_empty() {
        return 0;
    }
    let prompt_squashed = normalize_text(prompt);
    let max_len = command_squashed.len() + prompt_squashed.len();
    let mut joined = String::new();
    for (index, line) in lines.iter().enumerate() {
        joined.push_str(&squash_text(line));
        if joined == command_squashed {
            return index + 1;
        }
        if !prompt_squashed.is_empty()
            && joined.len() > command_squashed.len()
            && joined.ends_with(&command_squashed)
        {
            let prefix = &joined[..joined.len() - command_squashed.len()];
            if prompt_squashed.ends_with(prefix) {
                return index + 1;
            }
        }
        if joined.len() > max_len {
            break;
        }
    }
    0
}

/// 规范化剩余文本是否可由 host-owned 参考序列按某个顺序**精确**拼接而成。
///
/// 每个参考最多使用一次；不做子串包含，避免 `b` 被 `abc` 吞掉。
fn covered_by_exact_refs(text: &str, references: &[String]) -> bool {
    if text.is_empty() {
        return true;
    }
    let refs: Vec<&str> = references
        .iter()
        .map(String::as_str)
        .filter(|reference| !reference.is_empty())
        .collect();
    let mut used = vec![false; refs.len()];
    consume_exact_refs(text, &refs, &mut used)
}

/// 递归尝试把 `remaining` 精确拆成未使用参考序列的拼接。
fn consume_exact_refs(remaining: &str, references: &[&str], used: &mut [bool]) -> bool {
    if remaining.is_empty() {
        return true;
    }
    for index in 0..references.len() {
        if used[index] {
            continue;
        }
        let reference = references[index];
        if let Some(stripped) = remaining.strip_prefix(reference) {
            used[index] = true;
            if consume_exact_refs(stripped, references, used) {
                return true;
            }
            used[index] = false;
        }
    }
    false
}

/// `O` 已出现时，C..D 窗口里剩余的 PTY 可见序列是否被 `O`/prompt 精确覆盖。
/// 未被覆盖才说明存在 native 段（mixed）。
fn pty_text_covered(residual: &str, output: &str, prompt: &str) -> bool {
    if residual.is_empty() {
        return true;
    }
    let mut references: Vec<String> = Vec::new();
    for raw in [output, prompt] {
        let normalized = normalize_text(raw);
        if !normalized.is_empty() && !references.contains(&normalized) {
            references.push(normalized);
        }
    }
    covered_by_exact_refs(residual, &references)
}

/// `A`/`B`/`C`/`D` 的写者探测证据分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterEvidence {
    /// 探测确认无其它写者。
    Clean,
    /// 探测确认存在其它写者（已发生的污染证据）。
    Residual,
    /// 无法探测或字段缺失（显式降级，不等于已发生文本缺失）。
    Unverified,
}

/// 把事件上的 `pty_writers` 映射为证据；缺失字段显式降级为 `Unverified`。
fn writer_evidence(event: &ShellEvent) -> WriterEvidence {
    match event.pty_writers {
        Some(PtyWriters::Clean) => WriterEvidence::Clean,
        Some(PtyWriters::Residual) => WriterEvidence::Residual,
        Some(PtyWriters::Unknown) | None => WriterEvidence::Unverified,
    }
}

/// 去掉命令文本末尾的 CR/LF。
fn clean_command(command: &str) -> String {
    command.trim_end_matches(['\r', '\n']).to_string()
}

/// 按 UTF-8 流式解码追加 PTY 字节：跨 chunk 被切开的合法多字节序列暂存到
/// `pending`，下次继续；只有真正非法字节才置 `invalid`（保留替换符）并继续。
fn append_pty_bytes(
    text: &mut String,
    pending: &mut Vec<u8>,
    truncated: &mut bool,
    invalid: &mut bool,
    data: &[u8],
    limit: usize,
) {
    if data.is_empty() {
        return;
    }
    let mut combined = std::mem::take(pending);
    combined.extend_from_slice(data);
    let mut offset = 0;
    while offset < combined.len() {
        match std::str::from_utf8(&combined[offset..]) {
            Ok(valid) => {
                if append_bounded(text, valid, limit) {
                    *truncated = true;
                }
                offset = combined.len();
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to > 0 {
                    let valid =
                        std::str::from_utf8(&combined[offset..offset + valid_up_to]).unwrap_or("");
                    if append_bounded(text, valid, limit) {
                        *truncated = true;
                    }
                    offset += valid_up_to;
                }
                match error.error_len() {
                    Some(length) => {
                        *invalid = true;
                        let lossy =
                            String::from_utf8_lossy(&combined[offset..offset + length]).into_owned();
                        if append_bounded(text, &lossy, limit) {
                            *truncated = true;
                        }
                        offset += length;
                    }
                    None => {
                        *pending = combined[offset..].to_vec();
                        return;
                    }
                }
            }
        }
    }
}

/// 窗口关闭时 flush 未完整 UTF-8 尾字节：残尾按非法处理（追加替换符）。
fn flush_pty_bytes(
    text: &mut String,
    pending: &mut Vec<u8>,
    truncated: &mut bool,
    invalid: &mut bool,
    limit: usize,
) {
    if pending.is_empty() {
        return;
    }
    *invalid = true;
    let lossy = String::from_utf8_lossy(pending).into_owned();
    pending.clear();
    if append_bounded(text, &lossy, limit) {
        *truncated = true;
    }
}

/// 按字节上限追加文本（按 UTF-8 字符边界截断）；返回是否发生截断。
fn append_bounded(output: &mut String, text: &str, limit: usize) -> bool {
    if text.is_empty() {
        return false;
    }
    if output.len() >= limit {
        return true;
    }
    let remaining = limit - output.len();
    if text.len() <= remaining {
        output.push_str(text);
        return false;
    }
    let mut end = remaining;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&text[..end]);
    true
}

/// Unix 毫秒转 RFC3339 UTC；越界回退到纪元。
fn ms_to_rfc3339(ms: i64) -> String {
    match OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000) {
        Ok(at) => crate::format_rfc3339(at),
        Err(_) => "1970-01-01T00:00:00Z".to_string(),
    }
}

/// 当前 Unix 毫秒时间戳。
fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// 剥 ANSI 转义序列（复用会话树同款清洗）。
fn strip_ansi(input: &str) -> String {
    crate::output::strip_ansi(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造基础事件：`B`/`C`/`D` 显式给 Clean，`A` 默认 None（模拟旧 host 缺失），其余不带写者字段。
    fn event(kind: ShellEventKind) -> ShellEvent {
        let pty_writers = match kind {
            ShellEventKind::PromptEnd
            | ShellEventKind::CommandStart
            | ShellEventKind::CommandEnd => Some(PtyWriters::Clean),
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

    /// 构造带指定写者状态的 `A`/`B`/`C`/`D` 事件。
    fn event_with_writers(kind: ShellEventKind, writers: Option<PtyWriters>) -> ShellEvent {
        let mut value = event(kind);
        value.pty_writers = writers;
        value
    }

    /// 构造带 base64 数据的 `O` 事件。
    fn output_event(text: &str) -> ShellEvent {
        let mut event = event(ShellEventKind::CommandOutput);
        event.data = Some(BASE64.encode(text.as_bytes()));
        event
    }

    /// 构造带退出码的 `D` 事件。
    fn end_event(code: i32) -> ShellEvent {
        let mut event = event(ShellEventKind::CommandEnd);
        event.code = Some(code);
        event
    }

    #[test]
    fn command_start_output_end_records_exit_and_source() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let pending_id = transcript.begin_pending("echo hi\n", 1_000);
        let revision_before = transcript.revision();

        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("echo hi".to_string());
        start.started_at_ms = Some(1_000);
        assert_eq!(transcript.apply(&start), Some(pending_id.clone()));

        let out_id = transcript.apply(&output_event("hi\n")).expect("输出应命中当前记录");
        assert_eq!(out_id, pending_id);

        let revision_after_output = transcript.revision();
        assert!(revision_after_output > revision_before);

        let mut end = end_event(0);
        end.ended_at_ms = Some(1_250);
        assert_eq!(transcript.apply(&end), Some(pending_id.clone()));

        let executed = transcript.exec_result(&pending_id).expect("应存在 exec 结果");
        assert_eq!(executed.status, "done");
        assert_eq!(executed.output, "hi\n");
        assert_eq!(executed.exit_code, Some(0));
        assert_eq!(executed.incomplete, Some(false));
        assert!(!executed.timed_out);
        assert!(!transcript.is_running(&pending_id));

        let records = transcript.read(None, None);
        assert_eq!(records.commands.len(), 1);
        let record = &records.commands[0];
        assert_eq!(record.command_id, pending_id);
        assert_eq!(record.command, "echo hi");
        assert_eq!(record.source, SOURCE_SHELL_INTEGRATION);
        assert_eq!(record.status, "done");
        assert!(record.ended_at.is_some());
    }

    #[test]
    fn pty_window_fills_output_when_no_o_arrives() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("echo hi", 1_500);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("echo hi".to_string());
        transcript.apply(&start);

        transcript.append_pty(b"hi\r\n");
        transcript.apply(&end_event(0));

        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "hi\r\n");
        assert_eq!(executed.incomplete, Some(false));
        let record = transcript.read(None, Some(&id));
        assert_eq!(record.commands[0].source, SOURCE_PTY_WINDOW);
    }

    #[test]
    fn mixed_o_and_pty_window_is_not_duplicated_but_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("mixed", 1_600);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("mixed".to_string());
        transcript.apply(&start);

        transcript.apply(&output_event("host\n"));
        transcript.append_pty(b"native\r\n");
        transcript.apply(&end_event(0));

        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "host\n");
        assert_eq!(executed.incomplete, Some(true));
        let record = transcript.read(None, Some(&id));
        assert_eq!(record.commands[0].source, SOURCE_SHELL_INTEGRATION);
    }

    #[test]
    fn background_output_after_prompt_marks_previous_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("bg", 7_000);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("bg".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"ok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));

        // D 后、prompt 窗口外的字节是后台写者证据，不能进入新命令。
        transcript.append_pty(b"daemon\r\n");
        let _ = transcript.begin_pending("next", 7_100);
        let mut next = event(ShellEventKind::CommandStart);
        next.command = Some("next".to_string());
        transcript.apply(&next);

        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn prompt_output_between_a_b_is_not_background() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("ok", 7_200);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("ok".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"ok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));

        let _ = start_next_command(&mut transcript, "next", 7_300);
        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn input_echo_after_input_start_is_not_background() {
        // I..C 窗口内的任意 PTY 字节（回显/编辑/补全/ANSI 重绘/换行）都不算后台，
        // 与最终 C 的 command 文本是否相等无关。
        let payloads: [&[u8]; 5] = [
            b"cmd /c echo next\r\n",
            b"cmd\r\x1b[2Kcmd /c echo next\x1b[1G\x1b[K\r\n",
            b"cmd /c ec\t",
            b"\x1b[?25l\x1b[1;1H\x1b[2K\r\n",
            b"cmd /c echo a-very-long-command-that-wraps-across-lines-and-differs\r\ncontinued\x1b[A\x1b[B",
        ];
        let writers = [Some(PtyWriters::Clean), Some(PtyWriters::Unknown), None];
        for input in payloads {
            for writer in writers {
                let mut transcript =
                    ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
                let id = transcript.begin_pending("ok", 7_250);
                let mut start = event(ShellEventKind::CommandStart);
                start.command = Some("ok".to_string());
                transcript.apply(&start);
                transcript.append_pty(b"ok\r\n");
                transcript.apply(&end_event(0));
                transcript.apply(&event(ShellEventKind::PromptStart));
                transcript.append_pty(b"PS> ");
                transcript.apply(&event(ShellEventKind::PromptEnd));
                transcript.apply(&event(ShellEventKind::InputStart));
                for chunk in input.chunks(3) {
                    transcript.append_pty(chunk);
                }

                let _ = start_next_command_with_writers(
                    &mut transcript,
                    "cmd /c echo next",
                    writer,
                    7_350,
                );
                let executed = transcript.exec_result(&id).expect("上一条命令应可读");
                assert_eq!(executed.incomplete, Some(false), "input={input:?} writer={writer:?}");
                assert!(!transcript.take_background_output(), "input={input:?} writer={writer:?}");
                let expected_unverified = writer != Some(PtyWriters::Clean);
                assert_eq!(
                    transcript.take_writer_unverified(),
                    expected_unverified,
                    "input={input:?} writer={writer:?}"
                );
                assert!(!transcript.take_writer_unverified(), "input={input:?} writer={writer:?}");
            }
        }
    }

    #[test]
    fn input_start_clears_transition_late_bytes_without_attribution() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("ok", 7_270);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("ok".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"ok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));

        // B..I 是 prompt/输入过渡窗，字节可能来自 send 回显或滞后 prompt，
        // 不能按文本归因上一条命令（由 B 的 OS 探测判定 A..B 活跃写者）。
        transcript.append_pty(b"daemon\r\n");
        let changed = transcript.apply(&event(ShellEventKind::InputStart));
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());

        // I..C 输入字节同样清空，不结算上一条。
        transcript.append_pty(b"cmd /c echo next\r\n");
        let _ = start_next_command(&mut transcript, "cmd /c echo next", 7_300);
        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
        assert!(!transcript.take_writer_unverified());
    }

    #[test]
    fn command_start_residual_writer_with_input_echo_marks_new_record_only() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("ok", 7_280);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("ok".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"ok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"cmd\r\x1b[2Kcmd /c echo next\r\n");

        let new_id = start_next_command_with_writers(
            &mut transcript,
            "cmd /c echo next",
            Some(PtyWriters::Residual),
            7_300,
        )
        .expect("C 应产生新记录");
        let previous = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(previous.incomplete, Some(false));
        let created = transcript.exec_result(&new_id).expect("新记录应可读");
        assert_eq!(created.incomplete, Some(true));
        assert!(transcript.take_background_output());
        assert!(!transcript.take_writer_unverified());
    }

    #[test]
    fn d_after_a_gap_bytes_mark_previous_at_a_without_next_command() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("bg2", 7_400);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("bg2".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"ok\r\n");
        transcript.apply(&end_event(0));

        // D..A 缺口内的字节是后台/迟到证据；新 host 的 A 上报 prompt，
        // A 到达即结算，不等下一条 C。
        transcript.append_pty(b"leak\r\n");
        let changed = transcript.apply(&prompt_start_with_prompt("PS> "));
        assert_eq!(changed.as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
        assert!(!transcript.take_background_output());

        // 后续 prompt 与 B..C 窗口不串到下一条命令。
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));
        let _ = start_next_command(&mut transcript, "next", 7_500);
        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(true));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn prompt_start_while_input_active_clears_input_window_without_settling() {
        // B(Clean) -> I -> 空回车或 Ctrl-C -> A：输入阶段字节不能归因上一条命令。
        for input in [&b"\r\n"[..], &b"^C\r\n"[..]] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("ok", 7_550);
            let mut start = event(ShellEventKind::CommandStart);
            start.command = Some("ok".to_string());
            transcript.apply(&start);
            transcript.append_pty(b"ok\r\n");
            transcript.apply(&end_event(0));
            transcript.apply(&event(ShellEventKind::PromptStart));
            transcript.append_pty(b"PS> ");
            transcript.apply(&event(ShellEventKind::PromptEnd));
            transcript.apply(&event(ShellEventKind::InputStart));
            transcript.append_pty(input);

            let changed = transcript.apply(&event(ShellEventKind::PromptStart));
            assert_eq!(changed, None, "input={input:?}");
            let executed = transcript.exec_result(&id).expect("上一条命令应可读");
            assert_eq!(executed.incomplete, Some(false), "input={input:?}");
            assert!(!transcript.take_background_output(), "input={input:?}");
            assert!(!transcript.take_writer_unverified(), "input={input:?}");
        }
    }

    #[test]
    fn prompt_window_residual_writer_marks_previous_at_b() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("ok", 7_600);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("ok".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"ok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&event(ShellEventKind::PromptStart));
        // A..B 的 prompt 字节本身不计后台证据，判据来自 B 的 OS 探测。
        transcript.append_pty(b"PS> ");
        let changed = transcript.apply(&event_with_writers(
            ShellEventKind::PromptEnd,
            Some(PtyWriters::Residual),
        ));
        assert_eq!(changed.as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("上一条命令应可读");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
        assert!(!transcript.take_writer_unverified());
    }

    #[test]
    fn prompt_window_unknown_or_missing_writer_sets_unverified_only() {
        for writers in [Some(PtyWriters::Unknown), None] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("ok", 7_650);
            let mut start = event(ShellEventKind::CommandStart);
            start.command = Some("ok".to_string());
            transcript.apply(&start);
            transcript.append_pty(b"ok\r\n");
            transcript.apply(&end_event(0));
            transcript.apply(&event(ShellEventKind::PromptStart));
            transcript.append_pty(b"PS> ");
            let changed = transcript.apply(&event_with_writers(ShellEventKind::PromptEnd, writers));
            assert_eq!(changed, None, "writers={writers:?}");
            let executed = transcript.exec_result(&id).expect("上一条命令应可读");
            assert_eq!(executed.incomplete, Some(false), "writers={writers:?}");
            assert!(!transcript.take_background_output(), "writers={writers:?}");
            assert!(transcript.take_writer_unverified(), "writers={writers:?}");
            assert!(!transcript.take_writer_unverified(), "writers={writers:?}");
        }
    }

    #[test]
    fn command_end_residual_writer_marks_current_command() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("daemon", 7_700);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("daemon".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\n"));
        let mut end = event_with_writers(ShellEventKind::CommandEnd, Some(PtyWriters::Residual));
        end.code = Some(0);
        assert_eq!(transcript.apply(&end).as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
        assert!(!transcript.take_writer_unverified());
    }

    #[test]
    fn command_end_unknown_or_missing_writer_sets_unverified_only() {
        for writers in [Some(PtyWriters::Unknown), None] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("daemon", 7_750);
            let mut start = event(ShellEventKind::CommandStart);
            start.command = Some("daemon".to_string());
            transcript.apply(&start);
            transcript.apply(&output_event("ok\n"));
            let mut end = event_with_writers(ShellEventKind::CommandEnd, writers);
            end.code = Some(0);
            assert_eq!(transcript.apply(&end).as_deref(), Some(id.as_str()));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.incomplete, Some(false), "writers={writers:?}");
            assert!(!transcript.take_background_output(), "writers={writers:?}");
            assert!(transcript.take_writer_unverified(), "writers={writers:?}");
            assert!(!transcript.take_writer_unverified(), "writers={writers:?}");
        }
    }

    #[test]
    fn command_start_residual_writer_marks_new_record() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("echo hi", 7_800);
        let mut start =
            event_with_writers(ShellEventKind::CommandStart, Some(PtyWriters::Residual));
        start.command = Some("echo hi".to_string());
        assert_eq!(transcript.apply(&start).as_deref(), Some(id.as_str()));
        // O 覆盖输出时 incomplete 仍保留。
        transcript.apply(&output_event("hi\n"));
        let mut end = end_event(0);
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "hi\n");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
        assert!(!transcript.take_writer_unverified());
    }

    #[test]
    fn command_start_unknown_or_missing_writer_sets_unverified_only() {
        for writers in [Some(PtyWriters::Unknown), None] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("echo hi", 7_825);
            let mut start = event_with_writers(ShellEventKind::CommandStart, writers);
            start.command = Some("echo hi".to_string());
            assert_eq!(transcript.apply(&start).as_deref(), Some(id.as_str()));
            transcript.apply(&output_event("hi\n"));
            let mut end = end_event(0);
            end.pty_writers = Some(PtyWriters::Clean);
            transcript.apply(&end);
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.incomplete, Some(false), "writers={writers:?}");
            assert!(!transcript.take_background_output(), "writers={writers:?}");
            assert!(transcript.take_writer_unverified(), "writers={writers:?}");
            assert!(!transcript.take_writer_unverified(), "writers={writers:?}");
        }
    }

    #[test]
    fn clean_writers_do_not_mark_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("echo hi", 7_850);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("echo hi".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("hi\n"));
        transcript.apply(&event(ShellEventKind::CommandEnd));
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
        assert!(!transcript.take_writer_unverified());
    }

    #[test]
    fn d_after_a_invalid_or_truncated_late_bytes_mark_previous_at_a() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, 4);
        let id = transcript.begin_pending("bin", 7_900);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("bin".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok"));
        transcript.apply(&event(ShellEventKind::CommandEnd));

        // 非法 UTF-8 与超限都算 D..A 窗口里的后台证据。
        transcript.append_pty(&[0xff, 0xfe, b'x', b'y', b'z']);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
    }

    fn start_next_command(
        transcript: &mut ManagedTranscript,
        command: &str,
        now_ms: i64,
    ) -> Option<String> {
        start_next_command_with_writers(transcript, command, Some(PtyWriters::Clean), now_ms)
    }

    /// 以指定写者状态发送下一条 `C`（`None` 表示字段缺失）。
    fn start_next_command_with_writers(
        transcript: &mut ManagedTranscript,
        command: &str,
        writers: Option<PtyWriters>,
        now_ms: i64,
    ) -> Option<String> {
        let _ = transcript.begin_pending(command, now_ms);
        let mut start = event_with_writers(ShellEventKind::CommandStart, writers);
        start.command = Some(command.to_string());
        transcript.apply(&start)
    }

    #[test]
    fn end_without_output_is_empty_done() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("true", 2_000);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("true".to_string());
        transcript.apply(&start);
        transcript.apply(&end_event(0));

        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "");
        assert_eq!(executed.status, "done");
        assert_eq!(executed.exit_code, Some(0));
    }

    #[test]
    fn output_truncation_and_dropped_set_sticky_incomplete() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, 4);
        let _ = transcript.begin_pending("cat", 3_000);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("cat".to_string());
        let id = transcript.apply(&start).expect("C 应产生记录");

        transcript.apply(&output_event("abcdef"));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "abcd");
        assert_eq!(executed.incomplete, Some(true));

        // 后续输出不会清掉 incomplete。
        transcript.apply(&output_event("x"));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));

        // D 的 dropped 同样置 incomplete。新命令验证透传。
        let _ = transcript.begin_pending("cat2", 3_100);
        let mut start2 = event(ShellEventKind::CommandStart);
        start2.command = Some("cat2".to_string());
        let id2 = transcript.apply(&start2).expect("C 应产生记录");
        let mut end = end_event(0);
        end.dropped = true;
        transcript.apply(&end);
        let executed2 = transcript.exec_result(&id2).expect("应存在 exec 结果");
        assert_eq!(executed2.incomplete, Some(true));
    }

    #[test]
    fn abort_cancels_pending_without_record() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let pending_id = transcript.begin_pending("multi\nline", 4_000);
        let changed = transcript.apply(&event(ShellEventKind::CommandAbort));
        assert_eq!(changed, Some(pending_id));
        assert!(transcript.read(None, None).commands.is_empty());
        // 再次 X 无 pending，不产生变化。
        assert_eq!(transcript.apply(&event(ShellEventKind::CommandAbort)), None);
    }

    #[test]
    fn manual_commands_record_and_filter_by_limit_or_id() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let mut ids = Vec::new();
        for index in 0..3 {
            let mut start = event(ShellEventKind::CommandStart);
            start.command = Some(format!("cmd{index}"));
            start.started_at_ms = Some(5_000 + index);
            let id = transcript.apply(&start).expect("C 应产生记录");
            transcript.apply(&end_event(index as i32));
            ids.push(id);
        }

        let last_two = transcript.read(Some(2), None);
        assert_eq!(last_two.commands.len(), 2);
        assert_eq!(last_two.commands[0].command_id, ids[1]);
        assert_eq!(last_two.commands[1].command_id, ids[2]);

        let single = transcript.read(None, Some(&ids[0]));
        assert_eq!(single.commands.len(), 1);
        assert_eq!(single.commands[0].command, "cmd0");
        assert_eq!(single.commands[0].exit_code, Some(0));
    }

    #[test]
    fn non_utf8_output_does_not_panic_and_marks_incomplete() {
        let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("binary", 6_000);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("binary".to_string());
        transcript.apply(&start);

        let mut bad = event(ShellEventKind::CommandOutput);
        bad.data = Some(BASE64.encode([0xff_u8, 0xfe]));
        transcript.apply(&bad);

        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "");
        assert_eq!(executed.incomplete, Some(true));
    }

    #[test]
    fn interactive_output_marks_record_and_exec_result() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("Read-Host 'Name'", 9_000);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Read-Host 'Name'".to_string());
        transcript.apply(&start);

        let mut prompt = output_event("Name:");
        prompt.interactive = true;
        transcript.apply(&prompt);
        // 普通 O 不自行置 interactive，也不清除已置标记。
        transcript.apply(&output_event("GOT=Alice\n"));
        transcript.apply(&end_event(0));

        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.status, "done");
        assert_eq!(executed.exit_code, Some(0));
        assert_eq!(executed.output, "Name:GOT=Alice\n");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.interactive, Some(true));

        let record = &transcript.read(None, Some(&id)).commands[0];
        assert_eq!(record.interactive, Some(true));
        assert_eq!(record.source, SOURCE_SHELL_INTEGRATION);
        assert_eq!(record.incomplete, Some(false));
    }

    /// 构造带 prompt 文本的 `A` 事件（host 在 `command` 字段上报 prompt）。
    fn prompt_start_with_prompt(prompt: &str) -> ShellEvent {
        let mut event = event(ShellEventKind::PromptStart);
        event.command = Some(prompt.to_string());
        event
    }

    /// 新 host 的 `A`：携带 prompt 文本与写者探测。
    fn prompt_start_with_writers(prompt: &str, writers: PtyWriters) -> ShellEvent {
        let mut event = prompt_start_with_prompt(prompt);
        event.pty_writers = Some(writers);
        event
    }

    /// 新 host 的 `B`：携带 A..B host 文本与写者探测。
    fn prompt_end_with_host(host_text: &str, writers: PtyWriters) -> ShellEvent {
        let mut event = event(ShellEventKind::PromptEnd);
        event.command = Some(host_text.to_string());
        event.pty_writers = Some(writers);
        event
    }

    /// 新 host 的 `C`。
    fn command_start(command: &str) -> ShellEvent {
        let mut event = event(ShellEventKind::CommandStart);
        event.command = Some(command.to_string());
        event
    }

    #[test]
    fn pure_host_output_mirror_and_echo_are_not_mixed_incomplete() {
        for pty in [
            // 只有 host 自己的输出镜像（同一行带 ANSI 样式）。
            "\u{1b}[mok\r\n".as_bytes(),
            // 输出镜像 + 滞后到 C..D 窗口的 PSReadLine 回显重绘。
            b"\x1b[1;4H> Write-Output 'ok'\r\n\x1b[?25h\x1b[mok\r\n",
            // 滞后 prompt 字节 + 回显 + 输出镜像。
            b"PS> \r\n> Write-Output 'ok'\r\nok\r\n",
        ] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            transcript.apply(&prompt_start_with_prompt("PS> "));
            transcript.apply(&event(ShellEventKind::PromptEnd));
            transcript.apply(&event(ShellEventKind::InputStart));
            let id = transcript.begin_pending("Write-Output 'ok'", 1_000);
            let mut start = event(ShellEventKind::CommandStart);
            start.command = Some("Write-Output 'ok'".to_string());
            transcript.apply(&start);
            transcript.apply(&output_event("ok\r\n"));
            transcript.append_pty(pty);
            transcript.apply(&end_event(0));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.incomplete, Some(false), "pty={:?}", String::from_utf8_lossy(pty));
            assert_eq!(executed.output, "ok\r\n");
            assert!(!transcript.take_background_output());
        }
    }

    #[test]
    fn mixed_native_output_uncovered_marks_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "Write-Output host; cmd /c echo native";
        let id = transcript.begin_pending(command, 1_100);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(
            b"\x1b[93mWrite-Output \x1b[37mhost; \x1b[93mcmd \x1b[37m/c echo native\x1b[m\r\nhost\r\n\x1b[?25hnative\r\n",
        );
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "host\r\n");
        assert_eq!(executed.incomplete, Some(true));
    }

    #[test]
    fn prompt_bytes_before_prompt_start_and_before_input_start_are_not_background() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("Write-Output 'x'", 7_100);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'x'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("x\r\n"));
        transcript.append_pty(b"\x1b[mx\r\n");
        transcript.apply(&end_event(0));

        // D..A 窗口里的 prompt 字节（事件/PTY 双通道乱序）不能归因上一条命令。
        transcript.append_pty(b"\r\nPS> \x1b[1C");
        let changed = transcript.apply(&prompt_start_with_prompt("PS> "));
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());

        // B..I 窗口里的 prompt 字节同样不算后台证据。
        transcript.append_pty(b"PS> ");
        let changed = transcript.apply(&event(ShellEventKind::InputStart));
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn previous_output_and_echo_late_bytes_are_not_background() {
        // 上一条命令的 O 输出镜像/回显滞后到 D..A，不应标 incomplete。
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("Write-Output 'ok'", 7_150);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\r\n"));
        transcript.apply(&end_event(0));
        transcript.append_pty(b"> Write-Output 'ok'\r\nok\r\n");
        let changed = transcript.apply(&prompt_start_with_prompt("PS> "));
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn mixed_short_native_text_is_not_swallowed_by_host_output() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "Write-Output 'abc'; cmd /c echo b";
        let id = transcript.begin_pending(command, 8_400);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("abc\r\n"));
        transcript.append_pty(
            b"> Write-Output 'abc'; cmd /c echo b\r\n\x1b[mabc\r\nb\r\n",
        );
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "abc\r\n");
        assert_eq!(executed.incomplete, Some(true));
    }

    #[test]
    fn unknown_prompt_does_not_strip_arbitrary_command_suffix() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt(""));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "echo hi";
        let id = transcript.begin_pending(command, 8_450);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("x\r\n"));
        transcript.append_pty(b"garbage echo hi\r\nx\r\n");
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
    }

    #[test]
    fn multiline_ansi_mirror_exact_sequence_is_not_mixed_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "Write-Output a; Write-Output b";
        let id = transcript.begin_pending(command, 8_500);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("a\r\nb\r\n"));
        transcript.append_pty(
            b"> Write-Output a; Write-Output b\r\n\x1b[ma\r\n\x1b[32mb\r\n",
        );
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
    }

    #[test]
    fn seen_output_truncated_or_invalid_pty_marks_incomplete() {
        for (limit, chunk) in [
            (4_usize, &b"\x1b[mok\r\n"[..]),
            (1024_usize, &b"\x1b[mok\r\n\xff"[..]),
        ] {
            let mut transcript = ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, limit);
            transcript.apply(&prompt_start_with_prompt("PS> "));
            transcript.apply(&event(ShellEventKind::PromptEnd));
            transcript.apply(&event(ShellEventKind::InputStart));
            let id = transcript.begin_pending("Write-Output 'ok'", 8_550);
            let mut start = event(ShellEventKind::CommandStart);
            start.command = Some("Write-Output 'ok'".to_string());
            transcript.apply(&start);
            transcript.apply(&output_event("ok\r\n"));
            transcript.append_pty(chunk);
            transcript.apply(&end_event(0));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.incomplete, Some(true), "limit={limit}");
        }
    }

    #[test]
    fn old_host_prompt_change_updates_prompt_without_marking_previous() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        // 旧 host 不上报 A.command：首次从 A..B 窗口学习 prompt。
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));

        let id1 = transcript.begin_pending("Write-Output 'ok'", 8_600);
        let mut start1 = event(ShellEventKind::CommandStart);
        start1.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start1);
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));

        // prompt 变化（如 Set-Location）：本次 A..B 捕获用于更新 prompt_text，
        // 不与旧 prompt 比较、不标上一条 incomplete。
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS C:\\new> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));
        let executed = transcript.exec_result(&id1).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());

        // 更新后的 prompt 后缀 + 新命令回显能精确剥离，纯 host 不误标。
        let id2 = transcript.begin_pending("Write-Output 'ok2'", 8_650);
        let mut start2 = event(ShellEventKind::CommandStart);
        start2.command = Some("Write-Output 'ok2'".to_string());
        transcript.apply(&start2);
        transcript.apply(&output_event("ok2\r\n"));
        transcript.append_pty(b"> Write-Output 'ok2'\r\nok2\r\n");
        transcript.apply(&end_event(0));
        let executed2 = transcript.exec_result(&id2).expect("应存在 exec 结果");
        assert_eq!(executed2.incomplete, Some(false));
    }

    #[test]
    fn old_host_without_prompt_does_not_attribute_d_to_a_bytes() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));
        let id = transcript.begin_pending("Write-Output 'ok'", 8_700);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));

        // 旧 host 无 A.command 时不在 A 处用旧 prompt 文本归因 D..A。
        transcript.append_pty(b"native\r\n");
        let changed = transcript.apply(&event(ShellEventKind::PromptStart));
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn old_host_post_prompt_late_marks_previous_at_next_command() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.append_pty(b"PS> ");
        transcript.apply(&event(ShellEventKind::PromptEnd));

        let command = "Write-Output host; cmd /c echo native";
        let id = transcript.begin_pending(command, 8_750);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(
            b"> Write-Output host; cmd /c echo native\r\nhost\r\n",
        );
        transcript.apply(&end_event(0));
        assert_eq!(
            transcript.exec_result(&id).expect("应存在 exec 结果").incomplete,
            Some(false)
        );

        transcript.apply(&event(ShellEventKind::PromptStart));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.append_pty(b"PS> \r\nnative\r\n");
        let new_id = start_next_command(&mut transcript, "next", 8_800)
            .expect("C 应产生新记录");
        assert_ne!(new_id, id);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert!(transcript.take_background_output());
    }

    #[test]
    fn prompt_window_bytes_are_not_attributed_to_previous() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("Write-Output 'ok'", 8_850);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.append_pty(b"native\r\n");
        let changed = transcript.apply(&event(ShellEventKind::PromptEnd));
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn pure_native_late_output_in_d_to_a_with_clean_probe_is_merged() {
        // ConPTY 异步：native 输出在 D 之后才进 PTY（落入 D..A）；A 的 OS 探测为
        // clean（命令自己的子进程已退出，无其它写者）时，按该命令的迟到 PTY 输出
        // 并入 pty_window，不误标 incomplete。
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let command = "cmd /c echo native";
        let id = transcript.begin_pending(command, 9_200);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.append_pty(b"cmd /c echo native\r\n");
        transcript.apply(&end_event(0));

        transcript.append_pty(b"native\r\n");
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        let changed = transcript.apply(&prompt);
        assert_eq!(changed.as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(executed.output.contains("native"), "output={:?}", executed.output);
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn pure_native_late_output_in_a_to_b_with_clean_b_is_merged() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let command = "cmd /c echo native";
        let id = transcript.begin_pending(command, 9_250);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.append_pty(b"cmd /c echo native\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        transcript.append_pty(b"native\r\nPS> ");
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        let changed = transcript.apply(&end);
        assert_eq!(changed.as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(executed.output.contains("native"), "output={:?}", executed.output);
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn mixed_late_output_in_a_to_b_is_attributed_with_host_text() {
        // ConPTY 异步：mixed 命令的 native 段在 A..B 才进 PTY。B 上报 A..B 的
        // host-owned 文本（prompt）后，精确剥离 prompt 仍剩 native → incomplete。
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let command = "Write-Output host; cmd /c echo native";
        let id = transcript.begin_pending(command, 9_300);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(b"echo\r\n\x1b[mhost\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        transcript.append_pty(b"native\r\nPS> ");
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        let changed = transcript.apply(&end);
        assert_eq!(changed.as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(executed.output, "host\r\n");
        assert!(transcript.take_background_output());
    }

    #[test]
    fn mixed_late_output_in_d_to_a_with_clean_probe_still_marks_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("mixed", 9_350);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("mixed".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(b"\x1b[mhost\r\n");
        transcript.apply(&end_event(0));

        transcript.append_pty(b"native\r\n");
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        let changed = transcript.apply(&prompt);
        assert_eq!(changed.as_deref(), Some(id.as_str()));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(executed.output, "host\r\n");
    }

    #[test]
    fn pure_host_prompt_and_feedback_in_a_to_b_with_host_text_not_incomplete() {
        // 纯 host 命令的 A..B 只有 prompt/feedback/prompt 函数写入；B 上报这些
        // host-owned 文本后精确覆盖，不把上一条命令误标 incomplete。
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("Write-Output 'ok'", 9_400);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        transcript.append_pty(b"\x1b[2Jfeedback-line\r\nprompt-side\r\nPS> ");
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("feedback-line\r\nprompt-side\r\nPS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        let changed = transcript.apply(&end);
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.output, "ok\r\n");
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn prompt_change_in_a_to_b_with_host_text_not_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("Write-Output 'ok'", 9_450);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("C:\\new> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        transcript.append_pty(b"C:\\new> ");
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("C:\\new> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        let changed = transcript.apply(&end);
        assert_eq!(changed, None);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn pure_native_late_output_before_prompt_in_input_window_is_merged() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "cmd /c echo native";
        let id = transcript.begin_pending(command, 9_600);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.append_pty(b"\x1b[93mcmd /c echo native\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        // ConPTY 把尾部 native 输出与滞后 prompt 合并刷到 I..C。
        transcript.append_pty(b"native\r\nPS> ");
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(executed.output.contains("native"), "output={:?}", executed.output);
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn mixed_late_output_before_prompt_in_input_window_marks_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "Write-Output host; cmd /c echo native";
        let id = transcript.begin_pending(command, 9_650);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(b"\x1b[mhost\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"native\r\nPS> ");
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(executed.output, "host\r\n");
    }

    #[test]
    fn input_window_hidden_mirror_before_prompt_not_incomplete() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("Write-Output 'ok'", 9_700);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'ok'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"\x1b[mok\r\nPS> ");
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn input_echo_after_prompt_line_in_input_window_is_ignored() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("cmd /c echo x", 9_750);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("cmd /c echo x".to_string());
        transcript.apply(&start);
        transcript.append_pty(b"cmd /c echo x\r\n");
        transcript.apply(&end_event(0));
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"PS> next-command\r\n");
        let new_id = transcript.begin_pending("next-command", 9_760);
        let mut next = event(ShellEventKind::CommandStart);
        next.command = Some("next-command".to_string());
        transcript.apply(&next);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(!transcript.take_background_output());
        transcript.apply(&end_event(0));
        let current = transcript.exec_result(&new_id).expect("新命令应可读");
        assert_eq!(current.output.matches("next-command").count(), 1);
    }

    #[test]
    fn late_fold_respects_limit_and_marks_incomplete() {
        let mut transcript = ManagedTranscript::new(1, 4);
        let id = transcript.begin_pending("cmd /c echo x", 9_800);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("cmd /c echo x".to_string());
        transcript.apply(&start);
        transcript.apply(&end_event(0));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_SHELL_INTEGRATION
        );

        transcript.append_pty(b"1234");
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "1234");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn late_fold_sets_pty_window_source_when_d_initially_empty() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("cmd /c echo native", 9_820);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("cmd /c echo native".to_string());
        transcript.apply(&start);
        transcript.apply(&end_event(0));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_SHELL_INTEGRATION
        );

        transcript.append_pty(b"native\r\n");
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.output, "native\n");
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn input_window_late_output_split_across_chunks_marks_mixed() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let command = "Write-Output host; cmd /c echo native";
        let id = transcript.begin_pending(command, 9_840);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(b"\x1b[mhost\r\n");
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"native\r\n");
        transcript.append_pty(b"PS> ");
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(executed.output, "host\r\n");
    }

    #[test]
    fn input_window_late_output_split_across_chunks_merges_pure_native() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("cmd /c echo x", 9_860);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("cmd /c echo x".to_string());
        transcript.apply(&start);
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"native\r\n");
        transcript.append_pty(b"PS> ");
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.output, "native\n");
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn input_window_pending_without_prompt_is_settled_at_command_start() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("cmd /c echo x", 9_880);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("cmd /c echo x".to_string());
        transcript.apply(&start);
        transcript.apply(&end_event(0));

        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&prompt);
        let mut end = event(ShellEventKind::PromptEnd);
        end.command = Some("PS> ".to_string());
        end.pty_writers = Some(PtyWriters::Clean);
        transcript.apply(&end);
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"native-tail\r\n");
        let _ = transcript.begin_pending("cmd /c echo next", 9_900);
        let mut next = event(ShellEventKind::CommandStart);
        next.command = Some("cmd /c echo next".to_string());
        transcript.apply(&next);
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.output, "native-tail\n");
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn prompt_start_unknown_writer_sets_unverified_but_missing_old_host_does_not() {
        let mut unknown =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = Some(PtyWriters::Unknown);
        unknown.apply(&prompt);
        assert!(unknown.take_writer_unverified());
        assert!(!unknown.take_writer_unverified());

        let mut old_host =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let mut prompt = event(ShellEventKind::PromptStart);
        prompt.command = Some("PS> ".to_string());
        prompt.pty_writers = None;
        old_host.apply(&prompt);
        assert!(!old_host.take_writer_unverified());
    }

    #[test]
    fn malformed_output_event_blocks_pty_window_and_marks_incomplete() {
        for data in [
            Some("!!!".to_string()),
            Some(BASE64.encode([0xFF_u8])),
            None,
        ] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("cmd /c echo x", 10_000);
            transcript.apply(&command_start("cmd /c echo x"));
            let mut out = event(ShellEventKind::CommandOutput);
            out.data = data.clone();
            transcript.apply(&out);
            transcript.append_pty(b"pty-text\r\n");
            transcript.apply(&end_event(0));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.incomplete, Some(true), "data={data:?}");
            assert_eq!(executed.output, "", "data={data:?}");
            assert_eq!(
                transcript.read(None, Some(&id)).commands[0].source,
                SOURCE_SHELL_INTEGRATION,
                "data={data:?}"
            );
        }
    }

    #[test]
    fn limit_zero_and_multibyte_first_char_do_not_bypass_incomplete() {
        for (limit, chunk) in [(0_usize, &b"abc"[..]), (1_usize, &b"\xc3\xa9"[..])] {
            let mut transcript = ManagedTranscript::new(1, limit);
            let id = transcript.begin_pending("cmd /c echo x", 10_100);
            transcript.apply(&command_start("cmd /c echo x"));
            transcript.append_pty(chunk);
            transcript.apply(&end_event(0));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.output, "", "limit={limit}");
            assert_eq!(executed.incomplete, Some(true), "limit={limit}");
            assert_eq!(
                transcript.read(None, Some(&id)).commands[0].source,
                SOURCE_PTY_WINDOW,
                "limit={limit}"
            );
        }
    }

    #[test]
    fn limit_four_splits_multibyte_on_char_boundary_and_flags_incomplete() {
        let mut transcript = ManagedTranscript::new(1, 4);
        let id = transcript.begin_pending("cmd /c echo x", 10_150);
        transcript.apply(&command_start("cmd /c echo x"));
        transcript.append_pty("ééé".as_bytes());
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "éé");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn input_echo_seed_and_newline_respect_limit() {
        let mut transcript = ManagedTranscript::new(1, 4);
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"abcd");
        let id = transcript.begin_pending("abcd", 10_200);
        transcript.apply(&command_start("abcd"));
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "abcd");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn prompt_window_partial_host_text_is_not_incomplete_but_native_is() {
        for captured in [&b"PS"[..], &b"> "[..]] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("Write-Output 'ok'", 10_250);
            transcript.apply(&command_start("Write-Output 'ok'"));
            transcript.apply(&output_event("ok\r\n"));
            transcript.append_pty(b"\x1b[mok\r\n");
            transcript.apply(&end_event(0));
            transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
            transcript.append_pty(captured);
            transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(
                executed.incomplete,
                Some(false),
                "captured={:?}",
                String::from_utf8_lossy(captured)
            );
        }

        // 中间片段（非严格前缀/后缀）不再视为 host-owned。
        let mut middle =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = middle.begin_pending("Write-Output 'ok'", 10_255);
        middle.apply(&command_start("Write-Output 'ok'"));
        middle.apply(&output_event("ok\r\n"));
        middle.append_pty(b"\x1b[mok\r\n");
        middle.apply(&end_event(0));
        middle.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        middle.append_pty(b"S>");
        middle.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        assert_eq!(
            middle.exec_result(&id).unwrap().incomplete,
            Some(true),
            "middle fragment S> must not be host-owned"
        );

        let mut mixed =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = mixed.begin_pending("Write-Output 'ok'", 10_260);
        mixed.apply(&command_start("Write-Output 'ok'"));
        mixed.apply(&output_event("ok\r\n"));
        mixed.append_pty(b"\x1b[mok\r\n");
        mixed.apply(&end_event(0));
        mixed.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        mixed.append_pty(b"PS\r\nnative\r\n");
        mixed.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        assert_eq!(
            mixed.exec_result(&id).unwrap().incomplete,
            Some(true),
            "partial prompt must not swallow real native segment"
        );
    }

    #[test]
    fn prompt_window_multibyte_split_and_fragment_are_not_invalid() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("Write-Output 'ok'", 10_300);
        transcript.apply(&command_start("Write-Output 'ok'"));
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&prompt_start_with_writers("é> ", PtyWriters::Clean));
        transcript.append_pty(&[0xC3]);
        transcript.append_pty(&[0xA9, b'>', b' ']);
        transcript.apply(&prompt_end_with_host("é> ", PtyWriters::Clean));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));

        let mut fragment =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = fragment.begin_pending("Write-Output 'ok'", 10_320);
        fragment.apply(&command_start("Write-Output 'ok'"));
        fragment.apply(&output_event("ok\r\n"));
        fragment.append_pty(b"\x1b[mok\r\n");
        fragment.apply(&end_event(0));
        fragment.apply(&prompt_start_with_writers("é> ", PtyWriters::Clean));
        fragment.append_pty("é".as_bytes());
        fragment.apply(&prompt_end_with_host("é> ", PtyWriters::Clean));
        let executed = fragment.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
    }

    #[test]
    fn input_window_prompt_and_native_lines_split_across_chunks() {
        let mut mixed =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        mixed.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        mixed.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        mixed.apply(&event(ShellEventKind::InputStart));
        let id = mixed.begin_pending("Write-Output host; cmd /c echo native", 10_350);
        mixed.apply(&command_start("Write-Output host; cmd /c echo native"));
        mixed.apply(&output_event("host\r\n"));
        mixed.append_pty(b"\x1b[mhost\r\n");
        mixed.apply(&end_event(0));
        mixed.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        mixed.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        mixed.apply(&event(ShellEventKind::InputStart));
        mixed.append_pty(b"native\r\nPS");
        mixed.append_pty(b"> ");
        assert_eq!(mixed.exec_result(&id).unwrap().incomplete, Some(true));
        assert_eq!(mixed.exec_result(&id).unwrap().output, "host\r\n");

        let mut pure =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        pure.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        pure.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        pure.apply(&event(ShellEventKind::InputStart));
        let id = pure.begin_pending("cmd /c echo native", 10_380);
        pure.apply(&command_start("cmd /c echo native"));
        pure.apply(&end_event(0));
        pure.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        pure.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        pure.apply(&event(ShellEventKind::InputStart));
        pure.append_pty(b"nat");
        pure.append_pty(b"ive\r\nPS> ");
        let executed = pure.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.output, "native\n");
        assert_eq!(
            pure.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn input_window_cross_chunk_limit_and_source() {
        let mut transcript = ManagedTranscript::new(8, 4);
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("cmd /c echo x", 10_420);
        transcript.apply(&command_start("cmd /c echo x"));
        transcript.apply(&end_event(0));
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"12");
        transcript.append_pty(b"34");
        let _ = transcript.begin_pending("cmd /c echo next", 10_440);
        transcript.apply(&command_start("cmd /c echo next"));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.output, "1234");
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn prompt_start_residual_writer_marks_previous_with_and_without_late_bytes() {
        for with_late in [false, true] {
            let mut transcript =
                ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("Write-Output 'ok'", 10_460);
            transcript.apply(&command_start("Write-Output 'ok'"));
            transcript.apply(&output_event("ok\r\n"));
            transcript.append_pty(b"\x1b[mok\r\n");
            transcript.apply(&end_event(0));
            if with_late {
                transcript.append_pty(b"bg\r\n");
            }
            let changed = transcript.apply(&prompt_start_with_writers(
                "PS> ",
                PtyWriters::Residual,
            ));
            assert_eq!(changed.as_deref(), Some(id.as_str()), "with_late={with_late}");
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.incomplete, Some(true), "with_late={with_late}");
            assert!(transcript.take_background_output(), "with_late={with_late}");
        }
    }

    #[test]
    fn prompt_render_pending_tracks_prompt_settlement_and_old_host() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        let _ = transcript.begin_pending("cmd /c echo x", 10_500);
        transcript.apply(&command_start("cmd /c echo x"));
        transcript.apply(&end_event(0));
        assert!(transcript.prompt_render_pending());
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        assert!(transcript.prompt_render_pending());
        transcript.append_pty(b"PS> ");
        assert!(!transcript.prompt_render_pending());

        let mut old_host =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        old_host.apply(&event(ShellEventKind::PromptStart));
        old_host.apply(&event(ShellEventKind::PromptEnd));
        old_host.apply(&event(ShellEventKind::InputStart));
        let _ = old_host.begin_pending("cmd /c echo x", 10_550);
        old_host.apply(&command_start("cmd /c echo x"));
        old_host.apply(&end_event(0));
        assert!(!old_host.prompt_render_pending());
    }

    #[test]
    fn prompt_render_pending_clears_on_empty_long_prompt_and_command_boundary() {
        let mut base =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        base.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        base.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        base.apply(&event(ShellEventKind::InputStart));
        let _ = base.begin_pending("cmd /c echo x", 10_600);
        base.apply(&command_start("cmd /c echo x"));
        base.apply(&end_event(0));
        assert!(base.prompt_render_pending());

        // 空 prompt：B 空捕获且 prompt_text 为空 → 清除等待。
        let mut empty = base.clone();
        empty.apply(&prompt_start_with_writers("", PtyWriters::Clean));
        empty.apply(&prompt_end_with_host("", PtyWriters::Clean));
        assert!(!empty.prompt_render_pending());

        // 超长/旧 host 无 A.command：InputStart 直接清除等待。
        let mut long = base.clone();
        long.apply(&event(ShellEventKind::PromptStart));
        long.apply(&event(ShellEventKind::PromptEnd));
        long.apply(&event(ShellEventKind::InputStart));
        assert!(!long.prompt_render_pending());

        // 下一条 C / X 边界清除等待。
        let mut next = base.clone();
        let _ = next.begin_pending("cmd /c echo next", 10_650);
        next.apply(&command_start("cmd /c echo next"));
        assert!(!next.prompt_render_pending());
        let mut abort = base;
        abort.apply(&event(ShellEventKind::CommandAbort));
        assert!(!abort.prompt_render_pending());
    }

    #[test]
    fn prompt_window_empty_truncated_or_multibyte_marks_incomplete_and_source() {
        for (limit, chunk) in [(0_usize, &b"PS> "[..]), (1_usize, &b"\xc3\xa9"[..])] {
            let mut transcript = ManagedTranscript::new(1, limit);
            transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
            transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
            transcript.apply(&event(ShellEventKind::InputStart));
            let id = transcript.begin_pending("cmd /c echo x", 10_280);
            transcript.apply(&command_start("cmd /c echo x"));
            transcript.apply(&end_event(0));
            transcript.apply(&prompt_start_with_writers(
                if limit == 1 { "é> " } else { "PS> " },
                PtyWriters::Clean,
            ));
            transcript.append_pty(chunk);
            transcript.apply(&prompt_end_with_host(
                if limit == 1 { "é> " } else { "PS> " },
                PtyWriters::Clean,
            ));
            let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
            assert_eq!(executed.output, "", "limit={limit}");
            assert_eq!(executed.incomplete, Some(true), "limit={limit}");
            assert_eq!(
                transcript.read(None, Some(&id)).commands[0].source,
                SOURCE_PTY_WINDOW,
                "limit={limit}"
            );
        }
    }

    #[test]
    fn input_window_c_no_prompt_strips_prompt_echo_after_native() {
        for previous_has_output in [false, true] {
            let mut transcript =
                ManagedTranscript::new(8, DEFAULT_PER_COMMAND_LIMIT);
            let id = transcript.begin_pending("cmd /c echo old", 10_600);
            transcript.apply(&command_start("cmd /c echo old"));
            if previous_has_output {
                transcript.apply(&output_event("host\r\n"));
            }
            transcript.append_pty(b"\x1b[mold\r\n");
            transcript.apply(&end_event(0));
            transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
            transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
            transcript.apply(&event(ShellEventKind::InputStart));
            transcript.append_pty(b"native\r\nPS> next\r\n");
            let new_id = transcript.begin_pending("next", 10_650);
            transcript.apply(&command_start("next"));
            let previous = transcript.exec_result(&id).expect("上一条应可读");
            if previous_has_output {
                assert_eq!(previous.incomplete, Some(true));
                assert_eq!(previous.output, "host\r\n");
            } else {
                assert_eq!(previous.incomplete, Some(false));
                assert_eq!(previous.output, "old\r\nnative\n");
                assert_eq!(
                    transcript.read(None, Some(&id)).commands[0].source,
                    SOURCE_PTY_WINDOW
                );
            }
            assert!(!previous.output.contains("PS> next"), "echo leaked to previous");
            transcript.apply(&end_event(0));
            let current = transcript.exec_result(&new_id).expect("新命令应可读");
            assert_eq!(current.output.matches("next").count(), 1, "echo duplicated: {}", current.output);
        }
    }

    #[test]
    fn input_window_c_limit_keeps_bounded_incomplete() {
        let mut transcript = ManagedTranscript::new(8, 10);
        let id = transcript.begin_pending("cmd /c echo old", 10_700);
        transcript.apply(&command_start("cmd /c echo old"));
        transcript.append_pty(b"old\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"native\r\nPS> next\r\n");
        let _ = transcript.begin_pending("next", 10_750);
        transcript.apply(&command_start("next"));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert!(executed.output.len() <= 10);
        assert_eq!(executed.incomplete, Some(true));
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn try_settle_input_window_ignores_truncation_after_prompt_line() {
        let mut transcript = ManagedTranscript::new(8, 8);
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        let id = transcript.begin_pending("Write-Output 'ok'", 10_800);
        transcript.apply(&command_start("Write-Output 'ok'"));
        transcript.apply(&output_event("ok\r\n"));
        transcript.append_pty(b"\x1b[mok\r\n");
        transcript.apply(&end_event(0));
        transcript.apply(&prompt_start_with_writers("PS> ", PtyWriters::Clean));
        transcript.apply(&prompt_end_with_host("PS> ", PtyWriters::Clean));
        transcript.apply(&event(ShellEventKind::InputStart));
        // prompt 行后紧跟超限回显：截断发生在 prompt 行之后，不应把空前缀判 unrecoverable。
        transcript.append_pty(b"PS> \r\n1234567890");
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
    }

    #[test]
    fn input_echo_before_command_start_is_kept_in_pty_window() {
        // ConPTY 回显/事件双通道乱序：输入回显可能在 C 事件应用前就到达
        // （service 仍处于 I..C 窗口）。C 时精确提取匹配回显作为新命令
        // pty_window 的前导回显，纯 native 输出不从 transcript 消失。
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"\x1b[?25lcmd /c echo x\r\n");
        let command = "cmd /c echo x";
        let id = transcript.begin_pending(command, 9_500);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert!(executed.output.contains("cmd /c echo x"), "output={:?}", executed.output);
        assert_eq!(
            transcript.read(None, Some(&id)).commands[0].source,
            SOURCE_PTY_WINDOW
        );
    }

    #[test]
    fn seeded_input_echo_is_stripped_from_mixed_coverage() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        transcript.apply(&prompt_start_with_prompt("PS> "));
        transcript.apply(&event(ShellEventKind::PromptEnd));
        transcript.apply(&event(ShellEventKind::InputStart));
        transcript.append_pty(b"PS> Write-Output host\r\n");
        let command = "Write-Output host";
        let id = transcript.begin_pending(command, 9_550);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some(command.to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("host\r\n"));
        transcript.append_pty(b"\x1b[mhost\r\n");
        transcript.apply(&end_event(0));
        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.output, "host\r\n");
        assert!(!transcript.take_background_output());
    }

    #[test]
    fn ordinary_output_and_non_output_events_do_not_set_interactive() {
        let mut transcript =
            ManagedTranscript::new(DEFAULT_MANAGED_CAPACITY, DEFAULT_PER_COMMAND_LIMIT);
        let id = transcript.begin_pending("Write-Output 'warm'", 9_100);
        let mut start = event(ShellEventKind::CommandStart);
        start.command = Some("Write-Output 'warm'".to_string());
        transcript.apply(&start);
        transcript.apply(&output_event("warm\n"));

        // 非 O 事件的 interactive 字段不得影响记录。
        let mut end = end_event(0);
        end.interactive = true;
        transcript.apply(&end);

        let executed = transcript.exec_result(&id).expect("应存在 exec 结果");
        assert_eq!(executed.status, "done");
        assert_eq!(executed.exit_code, Some(0));
        assert_eq!(executed.output, "warm\n");
        assert_eq!(executed.incomplete, Some(false));
        assert_eq!(executed.interactive, None);

        let record = &transcript.read(None, Some(&id)).commands[0];
        assert_eq!(record.interactive, None);
    }
}
