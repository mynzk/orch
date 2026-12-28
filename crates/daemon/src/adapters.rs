pub mod claude;
pub mod codex;
mod process;
pub mod session_log;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_protocol::{
    AccessModeInfo, ApprovalDecision, ApprovalId, CommandInfo, DeltaField, ItemId, ModelInfo, ProviderId,
    ProviderInfo, ServerEvent, SessionId, SessionStatus, TimelineItem, TimelineItemPayload, ToolStatus, TurnId,
    TurnStatus,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::sync::{oneshot, watch, Mutex};

use self::session_log::SessionLog;
use crate::bus::EventBus;
use crate::db::{now_ms, Database};
use crate::runner::{ApprovalBroker, PendingApproval};

#[derive(Clone)]
pub struct AdapterContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub workdir: PathBuf,
    pub prompt: String,
    /// 本轮附带的图片文件
    pub attachments: Vec<PathBuf>,
    pub model: String,
    pub reasoning_effort: String,
    /// 该 Provider 的原生访问模式 id
    pub access_mode: String,
    pub provider_session_id: Option<String>,
}

#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn id(&self) -> ProviderId;
    async fn discover(&self) -> ProviderInfo;
    /// 在 `workdir` 里可用的指令和技能。每次都重新读取，新加的技能立即可见；不产生模型调用
    async fn list_commands(&self, workdir: &Path) -> Result<Vec<CommandInfo>>;
    async fn run_turn(
        &self,
        ctx: AdapterContext,
        emitter: TurnEmitter,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<()>;
    /// 这个会话的记录存在哪里，回退时要靠它让 Agent 忘掉后面的对话。找不到时返回 None
    fn session_log(&self, provider_session_id: &str) -> Option<SessionLog>;
}

/// 供各 Adapter 统一写入 Timeline、请求 HITL 审批并向客户端流式广播的辅助器
#[derive(Clone)]
pub struct TurnEmitter {
    db: Database,
    bus: EventBus,
    approvals: ApprovalBroker,
    session_id: SessionId,
    turn_id: TurnId,
    items: Arc<Mutex<HashMap<ItemId, TimelineItem>>>,
}

impl TurnEmitter {
    pub fn new(
        db: Database,
        bus: EventBus,
        approvals: ApprovalBroker,
        session_id: SessionId,
        turn_id: TurnId,
    ) -> Self {
        Self {
            db,
            bus,
            approvals,
            session_id,
            turn_id,
            items: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn set_provider_session_id(&self, provider_session_id: String) -> Result<()> {
        if let Some(updated) = self
            .db
            .update_session_provider_session_id(self.session_id.clone(), provider_session_id)
            .await?
        {
            let _ = self
                .bus
                .emit(ServerEvent::SessionUpdated { session: updated })
                .await;
        }
        Ok(())
    }

    /// 上下文窗口的占用变了；不知道的那一项传 None
    pub async fn report_context(&self, tokens: Option<u64>, window: Option<u64>) {
        let updated = self.db.update_session_context(self.session_id.clone(), tokens, window).await;
        if let Ok(Some(session)) = updated {
            let _ = self.bus.emit(ServerEvent::SessionUpdated { session }).await;
        }
    }

    pub async fn start_thinking(&self, initial_text: String, is_streaming: bool) -> Result<ItemId> {
        self.insert_item(TimelineItemPayload::Thinking {
            text: initial_text,
            is_streaming,
            duration_ms: None,
        })
        .await
    }

    pub async fn start_assistant_text(
        &self,
        initial_text: String,
        is_streaming: bool,
    ) -> Result<ItemId> {
        self.insert_item(TimelineItemPayload::AssistantText {
            text: initial_text,
            is_streaming,
        })
        .await
    }

    pub async fn start_tool_call(
        &self,
        call_id: String,
        tool_name: String,
        input: serde_json::Value,
    ) -> Result<ItemId> {
        self.insert_item(TimelineItemPayload::ToolCall {
            call_id,
            tool_name,
            input,
            status: ToolStatus::Running,
            output: None,
        })
        .await
    }

    pub async fn emit_notice(&self, level: &str, message: impl Into<String>) -> Result<()> {
        self.insert_item(TimelineItemPayload::SystemNotice {
            level: level.into(),
            message: message.into(),
        })
        .await?;
        Ok(())
    }

    async fn insert_item(&self, payload: TimelineItemPayload) -> Result<ItemId> {
        let item = TimelineItem {
            id: ItemId::new(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            payload,
            created_at_ms: now_ms(),
        };
        self.db.insert_timeline_item(item.clone()).await?;
        self.items.lock().await.insert(item.id.clone(), item.clone());
        let _ = self
            .bus
            .emit(ServerEvent::TimelineItemAdded { item: item.clone() })
            .await;
        Ok(item.id)
    }

    pub async fn append_delta(
        &self,
        item_id: &ItemId,
        field: DeltaField,
        delta: String,
        is_final: bool,
    ) -> Result<()> {
        let mut guard = self.items.lock().await;
        let Some(item) = guard.get_mut(item_id) else {
            return Ok(());
        };
        let started_at_ms = item.created_at_ms;
        let mut offset = None;
        match (&mut item.payload, field) {
            (
                TimelineItemPayload::Thinking { text, is_streaming, duration_ms },
                DeltaField::ThinkingText,
            ) => {
                offset = Some(text.len());
                text.push_str(&delta);
                if is_final {
                    *is_streaming = false;
                    *duration_ms = Some(now_ms() - started_at_ms);
                }
            }
            (
                TimelineItemPayload::AssistantText { text, is_streaming },
                DeltaField::AssistantText,
            ) => {
                offset = Some(text.len());
                text.push_str(&delta);
                if is_final {
                    *is_streaming = false;
                }
            }
            (TimelineItemPayload::ToolCall { output, .. }, DeltaField::ToolOutput) => {
                let buf = output.get_or_insert_with(String::new);
                offset = Some(buf.len());
                buf.push_str(&delta);
            }
            _ => {}
        }

        if is_final {
            let _ = self
                .db
                .update_timeline_payload(item_id.clone(), item.payload.clone())
                .await;
        }
        drop(guard);

        let _ = self
            .bus
            .emit(ServerEvent::TimelineItemDelta {
                session_id: self.session_id.clone(),
                turn_id: self.turn_id.clone(),
                item_id: item_id.clone(),
                field,
                delta,
                offset,
                is_final,
            })
            .await;
        Ok(())
    }

    pub async fn finalize_text_item(&self, item_id: &ItemId, field: DeltaField) -> Result<()> {
        self.append_delta(item_id, field, String::new(), true).await
    }

    /// 正在输出的文字要等一段结束才落盘。给刚从库里读出来的条目换上此刻的完整内容
    pub async fn fill_open_text(&self, items: &mut [TimelineItem]) {
        let live = self.items.lock().await;
        for item in items.iter_mut().filter(|item| is_open_text(&item.payload)) {
            if let Some(current) = live.get(&item.id) {
                item.payload = current.payload.clone();
            }
        }
    }

    /// 一轮结束时调用。被停止或中途出错时，正输出到一半的文字还没有落盘，到此为止存下来
    pub async fn finalize_open_text(&self) {
        let open: Vec<_> = self
            .items
            .lock()
            .await
            .values()
            .filter(|item| is_open_text(&item.payload))
            .map(|item| match item.payload {
                TimelineItemPayload::Thinking { .. } => (item.id.clone(), DeltaField::ThinkingText),
                _ => (item.id.clone(), DeltaField::AssistantText),
            })
            .collect();
        for (id, field) in open {
            let _ = self.finalize_text_item(&id, field).await;
        }
    }

    pub async fn update_tool_call(
        &self,
        item_id: &ItemId,
        input: Option<serde_json::Value>,
        status: ToolStatus,
        output: Option<String>,
    ) -> Result<()> {
        let mut guard = self.items.lock().await;
        let Some(item) = guard.get_mut(item_id) else {
            return Ok(());
        };
        if let TimelineItemPayload::ToolCall {
            input: cur_input,
            status: cur_status,
            output: cur_output,
            ..
        } = &mut item.payload
        {
            if let Some(new_in) = input {
                *cur_input = new_in;
            }
            *cur_status = status;
            if output.is_some() {
                *cur_output = output;
            }
        }
        let updated = item.clone();
        drop(guard);

        self.db
            .update_timeline_payload(item_id.clone(), updated.payload.clone())
            .await?;
        let _ = self
            .bus
            .emit(ServerEvent::TimelineItemUpdated { item: updated })
            .await;
        Ok(())
    }

    /// 挂起当前执行流并向 UI 发送审批卡片，直到用户点击允许/拒绝或任务被取消
    pub async fn request_approval(
        &self,
        tool_name: &str,
        description: &str,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<ApprovalDecision> {
        if *cancel_rx.borrow() {
            bail!("cancelled before approval");
        }

        if self
            .approvals
            .is_session_allowed(&self.session_id, tool_name)
            .await
        {
            return Ok(ApprovalDecision::AllowSession);
        }

        let approval_id = ApprovalId::new();
        let item_id = self
            .insert_item(TimelineItemPayload::ApprovalRequest {
                approval_id: approval_id.clone(),
                tool_name: tool_name.to_string(),
                description: description.to_string(),
                decision: ApprovalDecision::Pending,
            })
            .await?;

        let (tx, rx) = oneshot::channel();
        self.approvals
            .register(
                approval_id.clone(),
                PendingApproval {
                    session_id: self.session_id.clone(),
                    turn_id: self.turn_id.clone(),
                    item_id,
                    tool_name: tool_name.to_string(),
                    description: description.to_string(),
                    tx,
                },
            )
            .await;

        if let Ok(Some(sess)) = self
            .db
            .update_session_status(self.session_id.clone(), SessionStatus::WaitingApproval)
            .await
        {
            let _ = self
                .bus
                .emit(ServerEvent::SessionUpdated { session: sess })
                .await;
        }
        if let Ok(Some(turn)) = self
            .db
            .update_turn_status(self.turn_id.clone(), TurnStatus::WaitingApproval, None)
            .await
        {
            let _ = self.bus.emit(ServerEvent::TurnUpdated { turn }).await;
        }

        let _ = self
            .bus
            .emit(ServerEvent::ApprovalRequested {
                session_id: self.session_id.clone(),
                turn_id: self.turn_id.clone(),
                approval_id: approval_id.clone(),
                tool_name: tool_name.to_string(),
                description: description.to_string(),
            })
            .await;

        tokio::pin!(rx);
        loop {
            tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        self.approvals.remove(&approval_id).await;
                        bail!("cancelled while waiting for approval");
                    }
                }
                res = &mut rx => {
                    return res.map_err(|_| anyhow::anyhow!("approval channel dropped"));
                }
            }
        }
    }
}

/// 还在输出的正文或思考
pub fn is_open_text(payload: &TimelineItemPayload) -> bool {
    matches!(
        payload,
        TimelineItemPayload::Thinking { is_streaming: true, .. }
            | TimelineItemPayload::AssistantText { is_streaming: true, .. }
    )
}

/// 探测结果的有效期：CLI 升级、登录状态或可用模型变化后最迟这么久生效
const DISCOVERY_TTL: Duration = Duration::from_secs(600);

/// 缓存一次 CLI 探测的结果。探测要拉起子进程，耗时以秒计，不能每次请求都做。
#[derive(Default)]
pub struct DiscoveryCache {
    inner: Mutex<Option<(Instant, ProviderInfo)>>,
}

impl DiscoveryCache {
    /// `probe` 返回 (结果, 是否完整)。不完整的结果（探测失败后的兜底值）不缓存，下次重试。
    /// 探测期间持有锁，并发的调用方会等同一次探测，而不是各自再拉起一个进程。
    pub async fn get_or_probe<F>(&self, probe: F) -> ProviderInfo
    where
        F: Future<Output = (ProviderInfo, bool)>,
    {
        let mut guard = self.inner.lock().await;
        if let Some((at, info)) = guard.as_ref() {
            if at.elapsed() < DISCOVERY_TTL {
                return info.clone();
            }
        }
        let (info, complete) = probe.await;
        *guard = complete.then(|| (Instant::now(), info.clone()));
        info
    }
}

/// 菜单里每条说明只占一行，把换行并成空格，过长的截掉
pub fn one_line(text: &str) -> String {
    const MAX_CHARS: usize = 300;
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(MAX_CHARS).collect()
}

/// 探测不到模型列表时的兜底：只提供「不指定模型」这一项，由 CLI 自己选
pub fn fallback_models() -> Vec<ModelInfo> {
    vec![ModelInfo {
        id: "default".into(),
        display_name: "Default".into(),
        description: String::new(),
        reasoning_efforts: Vec::new(),
        default_reasoning_effort: None,
        is_default: true,
    }]
}

/// 把 CLI 报告的模式 id 配上界面文案，并按 `known` 的顺序排列。
/// `known` 里没有的 id（CLI 新增的模式）照样列出，直接显示原始 id。
pub fn describe_access_modes(
    ids: Vec<String>,
    known: &[(&str, &str, &str)],
) -> Vec<AccessModeInfo> {
    let rank = |id: &str| {
        known
            .iter()
            .position(|(k, _, _)| *k == id)
            .unwrap_or(known.len())
    };
    let mut ids = ids;
    ids.sort_by_key(|id| rank(id));
    ids.dedup();
    ids.into_iter()
        .map(|id| match known.iter().find(|(k, _, _)| *k == id) {
            Some((_, label, description)) => AccessModeInfo {
                id,
                label: (*label).into(),
                description: (*description).into(),
            },
            None => AccessModeInfo {
                label: id.clone(),
                id,
                description: String::new(),
            },
        })
        .collect()
}

/// 旧版本把访问模式存成固定三档（read_only / ask_on_sensitive / full_auto），
/// 换算成各 Provider 现在使用的原生模式 id；已经是新取值的原样返回。
pub fn migrate_legacy_access_mode(provider: &ProviderId, raw: String) -> String {
    let mapped = match (provider, raw.as_str()) {
        (ProviderId::ClaudeCode, "read_only") => "plan",
        (ProviderId::ClaudeCode, "ask_on_sensitive") => "acceptEdits",
        (ProviderId::ClaudeCode, "full_auto") => "bypassPermissions",
        (ProviderId::Codex, "read_only") => "read-only",
        (ProviderId::Codex, "ask_on_sensitive") => "workspace-write",
        (ProviderId::Codex, "full_auto") => "danger-full-access",
        _ => return raw,
    };
    mapped.into()
}

/// 从 --help 文本里取出某个选项列出的可选值。
/// `open`/`close` 是值列表的定界符，例如 clap 的 `[possible values: a, b]`
/// 或 commander 的 `(choices: "a", "b")`。只在该选项自己的说明段落里找，
/// 遇到下一个选项就停，避免把别的选项的取值算进来。
pub fn help_option_values(help: &str, option: &str, open: &str, close: &str) -> Vec<String> {
    let mut section = String::new();
    let mut inside = false;
    for line in help.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('-') {
            if inside {
                break;
            }
            inside = trimmed
                .split(|c: char| c == ',' || c.is_whitespace())
                .any(|word| word == option);
        }
        if inside {
            section.push_str(trimmed);
            section.push(' ');
        }
    }
    let Some(start) = section.find(open) else {
        return Vec::new();
    };
    let rest = &section[start + open.len()..];
    let Some(end) = rest.find(close) else {
        return Vec::new();
    };
    rest[..end]
        .split(',')
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// 运行 `<bin> <args>` 并取回标准输出，用于解析 --help 里列出的可选值
pub async fn capture_stdout(bin: &Path, args: &[&str]) -> Result<String> {
    let run = tokio::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))??;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn find_binary(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        if cfg!(windows) {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
            let cmd = dir.join(format!("{name}.cmd"));
            if cmd.is_file() {
                return Some(cmd);
            }
        }
    }
    None
}