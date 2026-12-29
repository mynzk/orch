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
    AccessModeInfo, ApprovalDecision, ApprovalId, BackgroundTask, CommandInfo, DeltaField, ItemId, ModelInfo, Plan,
    ProviderId, ProviderInfo, Question, ServerEvent, Session, SessionId, SessionStatus, TimelineItem, TimelineItemPayload, ToolStatus,
    TurnId, TurnStatus,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::sync::{oneshot, watch, Mutex};

use self::session_log::SessionLog;
use crate::bus::EventBus;
use crate::db::{now_ms, Database};
use crate::runner::{ApprovalBroker, PendingApproval, Request, Resolution};
use crate::user_env;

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

/// 一轮说完之后
#[derive(Default)]
pub struct TurnEnd {
    /// 以失败告终的原因
    pub error: Option<anyhow::Error>,
    /// 它启动的命令还在后台运行，CLI 要留着。None 表示 CLI 已经退出
    pub live: Option<Box<dyn LiveAgent>>,
}

/// 回复说完之后还留着的 CLI。它是后台命令的父进程，命令结束时它会自己接着说
#[async_trait]
pub trait LiveAgent: Send {
    /// 还留在后台的
    fn background(&self) -> Vec<BackgroundTask>;
    /// 等到有动静。可以随时放弃等待，不会漏掉什么
    async fn news(&mut self) -> LiveNews;
    /// 用户换了设置：它随时可能自己接着说，不能等到下一条消息才换。
    /// 返回错误表示还是原来的权限，不能让它继续留着
    async fn change_settings(&mut self, session: &Session) -> Result<()>;
    /// 它自己接着说了，一直听到再次说完
    async fn follow_up(self: Box<Self>, emitter: &TurnEmitter, cancel_rx: watch::Receiver<bool>) -> Result<TurnEnd>;
    /// 把下一条消息交给它，后台的命令不受影响。
    /// 返回 None 表示交不过去，它已经停掉了，要另外启动一个
    async fn next_turn(
        self: Box<Self>,
        ctx: &AdapterContext,
        emitter: &TurnEmitter,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Option<TurnEnd>>;
    /// 连同后台的命令一起停掉，全部退出后才返回
    async fn stop(self: Box<Self>);
}

#[derive(Debug, PartialEq, Eq)]
pub enum LiveNews {
    /// 留在后台的变了
    Background,
    /// 它接着说了。`ended` 是要先告诉用户的：后台有什么结束了
    Speaking { ended: Option<String> },
    /// 它退出了，后台也没有东西了
    Exited,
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
    ) -> Result<TurnEnd>;
    /// 这个会话的记录存在哪里，回退时要靠它让 Agent 忘掉后面的对话。找不到时返回 None。
    /// 要读磁盘，在 `spawn_blocking` 里调用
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
    /// 正在问用户的这件事，Agent 是不是已经不问了
    withdrawn: Option<watch::Receiver<bool>>,
    /// Agent 有没有收到这一轮的消息
    heard: Arc<watch::Sender<bool>>,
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
            withdrawn: None,
            heard: Arc::default(),
        }
    }

    /// Agent 收到了这一轮的消息，会记进它的会话：从现在起打断它，它也还记得用户说过什么
    pub fn prompt_heard(&self) {
        self.heard.send_replace(true);
    }

    #[cfg(test)]
    pub fn was_heard(&self) -> bool {
        *self.heard.borrow()
    }

    /// 等到它收到。已经收到了就马上返回
    pub async fn wait_until_heard(&self) {
        let _ = self.heard.subscribe().wait_for(|heard| *heard).await;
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

    /// Agent 留在后台的事情变了
    pub async fn report_background(&self, tasks: Vec<BackgroundTask>) {
        let updated = self.db.update_session_background(self.session_id.clone(), tasks).await;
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

    pub async fn emit_notice(&self, level: &str, message: impl Into<String>) -> Result<ItemId> {
        self.insert_item(TimelineItemPayload::SystemNotice {
            level: level.into(),
            message: message.into(),
        })
        .await
    }

    /// 改写一条已经发出的提示，比如重试到第几次了
    pub async fn update_notice(&self, item_id: &ItemId, level: &str, message: String) -> Result<()> {
        let updated = {
            let mut items = self.items.lock().await;
            let Some(item) = items.get_mut(item_id) else {
                return Ok(());
            };
            item.payload = TimelineItemPayload::SystemNotice { level: level.into(), message };
            item.clone()
        };
        self.db.update_timeline_payload(item_id.clone(), updated.payload.clone()).await?;
        let _ = self.bus.emit(ServerEvent::TimelineItemUpdated { item: updated }).await;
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

    /// 挂起当前执行流并向 UI 发送审批卡片，直到用户点击允许/拒绝或任务被取消。
    /// `scope` 是「始终允许」记在什么名下：同一个工具，在不同的情形下要分别允许
    pub async fn request_approval(
        &self,
        tool_name: &str,
        scope: &str,
        description: &str,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<ApprovalDecision> {
        if self
            .approvals
            .is_session_allowed(&self.session_id, scope)
            .await
        {
            return Ok(ApprovalDecision::AllowSession);
        }
        let request = Request { scope: Some(scope.to_string()), ..Request::new(tool_name, description) };
        Ok(self.ask_user(request, cancel_rx).await?.decision)
    }

    /// 把做好的方案交给用户，等到批准、退回或任务被取消
    pub async fn ask_for_plan(
        &self,
        tool_name: &str,
        plan: Plan,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Resolution> {
        self.ask_user(Request { plan: Some(plan), ..Request::new(tool_name, "") }, cancel_rx).await
    }

    /// 把 Agent 的问题交给用户，等到回答、跳过或任务被取消。返回同样的问题，答了的填上了回答
    pub async fn ask_questions(
        &self,
        tool_name: &str,
        questions: Vec<Question>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Vec<Question>> {
        let asked: Vec<&str> = questions.iter().map(|q| q.question.as_str()).collect();
        let description = asked.join("\n");
        let request = Request { questions, ..Request::new(tool_name, &description) };
        Ok(self.ask_user(request, cancel_rx).await?.questions)
    }

    async fn ask_user(&self, request: Request, mut cancel_rx: watch::Receiver<bool>) -> Result<Resolution> {
        if *cancel_rx.borrow() {
            bail!("cancelled before approval");
        }
        let approval_id = ApprovalId::new();
        let item_id = self
            .insert_item(request.payload(approval_id.clone(), ApprovalDecision::Pending))
            .await?;

        let (tx, mut rx) = oneshot::channel();
        let entry = PendingApproval {
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            item_id: item_id.clone(),
            request: request.clone(),
            tx,
        };
        if !self.approvals.register(approval_id.clone(), entry).await {
            let decision = ApprovalDecision::AllowSession;
            self.replace_item(&item_id, request.payload(approval_id, decision)).await?;
            return Ok(Resolution { decision, questions: Vec::new(), feedback: None, access_mode: None });
        }

        let waiting = SessionStatus::WaitingApproval;
        if let Ok(Some(session)) = self.db.update_session_status(self.session_id.clone(), waiting).await {
            let _ = self.bus.emit(ServerEvent::SessionUpdated { session }).await;
        }
        let waiting = TurnStatus::WaitingApproval;
        if let Ok(Some(turn)) = self.db.update_turn_status(self.turn_id.clone(), waiting, None).await {
            let _ = self.bus.emit(ServerEvent::TurnUpdated { turn }).await;
        }
        let _ = self
            .bus
            .emit(ServerEvent::ApprovalRequested {
                session_id: self.session_id.clone(),
                turn_id: self.turn_id.clone(),
                approval_id: approval_id.clone(),
                tool_name: request.tool_name.clone(),
                description: request.description,
            })
            .await;

        let mut withdrawn = self.withdrawn.clone();
        let given_up = async {
            match &mut withdrawn {
                Some(withdrawn) => process::cancelled(withdrawn).await,
                None => std::future::pending().await,
            }
        };
        // 这一轮已经不在了也一样
        let stopped = async {
            let _ = cancel_rx.wait_for(|cancelled| *cancelled).await;
        };
        let answered = |answer: std::result::Result<Resolution, _>| {
            answer.map_err(|_| anyhow::anyhow!("approval channel dropped"))
        };
        tokio::select! {
            biased;
            answer = &mut rx => answered(answer),
            _ = stopped => {
                self.approvals.remove(&approval_id).await;
                bail!("cancelled while waiting for approval");
            }
            _ = given_up => {
                // 用户正好同时答复了的，以答复为准
                if !self.approvals.remove(&approval_id).await {
                    return answered(rx.await);
                }
                let message = format!("不再需要确认：{}", request.tool_name);
                self.replace_item(&item_id, TimelineItemPayload::SystemNotice { level: "info".into(), message }).await?;
                self.approvals.resume_if_answered(&self.db, &self.bus, &self.session_id, &self.turn_id).await;
                bail!("the agent no longer needs an answer");
            }
        }
    }

    async fn replace_item(&self, item_id: &ItemId, payload: TimelineItemPayload) -> Result<()> {
        let updated = {
            let mut items = self.items.lock().await;
            let Some(item) = items.get_mut(item_id) else {
                return Ok(());
            };
            item.payload = payload.clone();
            item.clone()
        };
        self.db.update_timeline_payload(item_id.clone(), payload).await?;
        let _ = self.bus.emit(ServerEvent::TimelineItemUpdated { item: updated }).await;
        Ok(())
    }

    /// 只用来问一件事：`withdrawn` 变成 true 时就不用等答复了
    pub fn for_request(&self, withdrawn: watch::Receiver<bool>) -> Self {
        Self { withdrawn: Some(withdrawn), ..self.clone() }
    }
}

/// 正在重试的提示。它只说明眼下在等什么，这一轮结束后和其他过程一起收起来；
/// 用户必须看到的用 "warn" 或 "error"
const RETRYING: &str = "retrying";
/// 正在重试的提示里，原因和次数之间的这几个字
const RETRY_MARK: &str = "，正在重试（第 ";

/// 第几次重试，最多几次
pub type RetryCount = (u64, Option<u64>);

/// 接口暂时出错，CLI 正在自己重试。可能要等几分钟，得让用户知道在等什么；
/// 每次重试都改写同一条提示，不刷屏
#[derive(Default)]
pub struct RetryNotice {
    current: Option<(ItemId, String, u64)>,
}

impl RetryNotice {
    /// 又要重试了：`reason` 是出了什么错；CLI 没说是第几次的话自己数
    pub async fn retrying(&mut self, emitter: &TurnEmitter, reason: &str, count: Option<RetryCount>) -> Result<()> {
        let (known, last) = match self.current.take() {
            Some((item_id, _, attempt)) => (Some(item_id), attempt),
            None => (None, 0),
        };
        let (attempt, limit) = count.unwrap_or((last + 1, None));
        let limit = limit.map(|limit| format!("，最多 {limit} 次")).unwrap_or_default();
        let message = format!("{reason}{RETRY_MARK}{attempt} 次{limit}）");
        let item_id = match known {
            Some(item_id) => {
                emitter.update_notice(&item_id, RETRYING, message.clone()).await?;
                item_id
            }
            None => emitter.emit_notice(RETRYING, message.clone()).await?,
        };
        self.current = Some((item_id, message, attempt));
        Ok(())
    }

    /// 不再重试了，不管是恢复了、放弃了还是被停止了
    pub async fn settle(&mut self, emitter: &TurnEmitter) {
        if let Some((item_id, message, _)) = self.current.take() {
            let _ = emitter.update_notice(&item_id, "info", retried(&message)).await;
        }
    }
}

/// 「…，正在重试（第 3 次，最多 10 次）」不再重试之后，改成「…，重试了 3 次」
fn retried(message: &str) -> String {
    let Some((reason, count)) = message.rsplit_once(RETRY_MARK) else {
        return message.to_string();
    };
    let attempt = count.split(' ').next().unwrap_or_default();
    format!("{reason}，重试了 {attempt} 次")
}

/// 后台服务退出时正在重试的提示，没有人再去改写它了。不是这种提示就什么也不做
pub fn settle_left_over_retry(payload: &mut TimelineItemPayload) -> bool {
    match payload {
        TimelineItemPayload::SystemNotice { level, message } if level == RETRYING => {
            *level = "info".into();
            *message = retried(message);
            true
        }
        _ => false,
    }
}

/// 出错时给用户看的话：先用中文说清是什么问题、该怎么办，再附上 CLI 的原话
pub fn explain_error(advice: Option<&str>, original: &str) -> String {
    match (advice, original.trim()) {
        (Some(advice), "") => advice.to_string(),
        (Some(advice), original) => format!("{advice}\n{original}"),
        (None, original) => original.to_string(),
    }
}

/// CLI 没有说明原因就退出了。`stderr` 里可能有线索，太长时只留结尾
pub fn unexpected_exit(name: &str, status: std::process::ExitStatus, stderr: &str) -> String {
    const MAX_CHARS: usize = 2000;
    let how = match status.code() {
        Some(code) => format!("{name} 意外退出（退出码 {code}）"),
        None => format!("{name} 被系统结束了（{status}）"),
    };
    let stderr = stderr.trim();
    let skipped = stderr.chars().count().saturating_sub(MAX_CHARS);
    let tail: String = stderr.chars().skip(skipped).collect();
    explain_error(Some(&how), &tail)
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
    let run = user_env::command(bin)
        .await
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))??;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub async fn find_binary(name: &str) -> Option<PathBuf> {
    let path_var = user_env::var("PATH").await?;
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

/// 用一个脚本冒充 CLI 跑一轮，看它的输出变成了什么
#[cfg(all(test, unix))]
pub mod testing {
    use std::os::unix::fs::PermissionsExt as _;

    use agent_protocol::{Project, ProjectId, Session, Turn as TurnRecord};

    use super::*;

    pub struct Turn {
        dir: PathBuf,
        db: Database,
        session_id: SessionId,
        turn_id: TurnId,
        pub cli: PathBuf,
        pub emitter: TurnEmitter,
    }

    impl Turn {
        /// `resumes` 是这个任务之前的会话
        pub async fn start(script: &str, resumes: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("orch-adapter-{}", TurnId::new().as_str()));
            std::fs::create_dir_all(&dir).unwrap();
            let cli = dir.join("cli");
            std::fs::write(&cli, script).unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();

            let db = Database::open(&dir.join("state.db")).unwrap();
            let (project_id, session_id, turn_id) = (ProjectId::new(), SessionId::new(), TurnId::new());
            let project = Project {
                id: project_id.clone(),
                name: "repo".into(),
                root_path: dir.to_string_lossy().into(),
                created_at_ms: 0,
            };
            db.insert_project(project).await.unwrap();
            let session = Session {
                id: session_id.clone(),
                project_id: Some(project_id),
                title: String::new(),
                provider_id: ProviderId::ClaudeCode,
                model: String::new(),
                reasoning_effort: String::new(),
                access_mode: String::new(),
                worktree_path: None,
                worktree_subdir: None,
                provider_session_id: Some(resumes.into()),
                status: SessionStatus::Running,
                created_at_ms: 0,
                updated_at_ms: 0,
                context_usage: None,
                background: Vec::new(),
                queue_held: false,
            };
            db.insert_session(session).await.unwrap();
            let turn = TurnRecord {
                id: turn_id.clone(),
                session_id: session_id.clone(),
                user_prompt: String::new(),
                attachments: Vec::new(),
                checkpoint_ref: None,
                provider_session_id: None,
                status: TurnStatus::Running,
                created_at_ms: 0,
                started_at_ms: None,
                finished_at_ms: None,
                changes: None,
            };
            db.insert_turn(turn).await.unwrap();
            let bus = EventBus::new(db.clone());
            let approvals = ApprovalBroker::default();
            let emitter = TurnEmitter::new(db.clone(), bus, approvals, session_id.clone(), turn_id.clone());
            Self { dir, db, session_id, turn_id, cli, emitter }
        }

        pub fn context(&self, prompt: &str) -> AdapterContext {
            AdapterContext {
                session_id: self.session_id.clone(),
                turn_id: self.turn_id.clone(),
                workdir: self.dir.clone(),
                prompt: prompt.into(),
                attachments: Vec::new(),
                model: String::new(),
                reasoning_effort: String::new(),
                access_mode: String::new(),
                provider_session_id: Some("old".into()),
            }
        }

        pub async fn session(&self) -> Session {
            self.db.get_session(self.session_id.clone()).await.unwrap().unwrap()
        }

        /// 记着还有哪些留在后台
        pub async fn background(&self) -> Vec<String> {
            self.session().await.background.into_iter().map(|task| task.description).collect()
        }

        /// 这一轮留下的全部内容
        pub async fn items(&self) -> Vec<TimelineItemPayload> {
            let (_, items) = self.db.get_session_timeline(self.session_id.clone()).await.unwrap();
            items.into_iter().map(|item| item.payload).collect()
        }

        /// 任务现在用的是哪个会话，以及这一轮留下的正文和提示
        pub async fn finish(self) -> (Option<String>, Vec<String>) {
            let session = self.db.get_session(self.session_id.clone()).await.unwrap().unwrap();
            let (_, items) = self.db.get_session_timeline(self.session_id).await.unwrap();
            let said = items
                .into_iter()
                .filter_map(|item| match item.payload {
                    TimelineItemPayload::AssistantText { text, .. } => Some(text),
                    TimelineItemPayload::SystemNotice { message, .. } => Some(message),
                    _ => None,
                })
                .collect();
            let _ = std::fs::remove_dir_all(&self.dir);
            (session.provider_session_id, said)
        }
    }
}
