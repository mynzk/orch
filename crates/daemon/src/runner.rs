use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_protocol::{
    AgentMemory, ApprovalDecision, ApprovalId, ApprovalReply, CommandInfo, ItemId, Plan, ProviderId, ProviderInfo, Question, ServerEvent,
    Session, SessionId, SessionStatus, TimelineItem, TimelineItemPayload, Turn, TurnId, TurnStatus,
};
use anyhow::{bail, Context, Result};
use tokio::sync::{oneshot, watch, Mutex, Notify};
use tracing::warn;

use crate::adapters::claude::ClaudeCodeAdapter;
use crate::adapters::codex::CodexAdapter;
use crate::adapters::session_log::Kept;
use crate::adapters::{AdapterContext, AgentAdapter, LiveAgent, LiveNews, TurnEmitter, TurnEnd};
use crate::bus::EventBus;
use crate::db::{now_ms, Database, TurnStart};
use crate::{git, user_env};

/// 打断一轮之前，最多等它这么久来听到用户的话。平时一两秒就够；更久多半是启动时卡住了
const HEARING: Duration = Duration::from_secs(30);

struct ActiveTurnHandle {
    turn_id: TurnId,
    emitter: TurnEmitter,
    cancel_tx: watch::Sender<bool>,
}

pub struct PendingApproval {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub item_id: ItemId,
    pub request: Request,
    pub tx: oneshot::Sender<Resolution>,
}

/// 要用户决定的一件事
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub tool_name: String,
    pub description: String,
    /// 选了「始终允许」时记在什么名下。提问和方案每次都不一样，没有「始终」
    pub scope: Option<String>,
    /// 不为空时是 Agent 在提问，等的是回答而不是许可
    pub questions: Vec<Question>,
    /// 有的话是方案做好了，等用户批准
    pub plan: Option<Plan>,
}

impl Request {
    pub fn new(tool_name: &str, description: &str) -> Self {
        Self { tool_name: tool_name.into(), description: description.into(), ..Default::default() }
    }

    pub fn payload(&self, approval_id: ApprovalId, decision: ApprovalDecision) -> TimelineItemPayload {
        TimelineItemPayload::ApprovalRequest {
            approval_id,
            tool_name: self.tool_name.clone(),
            description: self.description.clone(),
            decision,
            questions: self.questions.clone(),
            plan: self.plan.clone(),
        }
    }
}

/// 用户的决定
#[derive(Debug, Clone)]
pub struct Resolution {
    pub decision: ApprovalDecision,
    /// Agent 提问时：同样的问题，填上了回答
    pub questions: Vec<Question>,
    /// 退回方案时写的意见
    pub feedback: Option<String>,
    /// 批准方案时选的访问模式
    pub access_mode: Option<String>,
}

/// 审批挂起与会话级白名单管理中心
#[derive(Clone, Default)]
pub struct ApprovalBroker {
    pending: Arc<Mutex<HashMap<ApprovalId, PendingApproval>>>,
    session_allows: Arc<Mutex<HashSet<(SessionId, String)>>>,
}

impl ApprovalBroker {
    pub async fn is_session_allowed(&self, session_id: &SessionId, scope: &str) -> bool {
        self.session_allows
            .lock()
            .await
            .contains(&(session_id.clone(), scope.to_string()))
    }

    /// 等用户答复。刚刚被「始终允许」了就不用等，返回 false
    pub async fn register(&self, id: ApprovalId, entry: PendingApproval) -> bool {
        // 和 resolve 一样先锁 pending：允许的同时，要么已经在等的里面有它，要么它在这里看得到已经允许了
        let mut pending = self.pending.lock().await;
        if let Some(scope) = &entry.request.scope {
            if self.is_session_allowed(&entry.session_id, scope).await {
                return false;
            }
        }
        pending.insert(id, entry);
        true
    }

    pub async fn remove(&self, id: &ApprovalId) -> bool {
        self.pending.lock().await.remove(id).is_some()
    }

    /// 取出这个任务里已经在等、但现在不用再问的
    async fn take_allowed(&self, session_id: &SessionId) -> Vec<(ApprovalId, PendingApproval)> {
        let mut pending = self.pending.lock().await;
        let allows = self.session_allows.lock().await;
        pending
            .extract_if(|_, entry| {
                let scope = entry.request.scope.clone();
                &entry.session_id == session_id
                    && scope.is_some_and(|scope| allows.contains(&(session_id.clone(), scope)))
            })
            .collect()
    }

    pub async fn resolve(
        &self,
        id: &ApprovalId,
        decision: ApprovalDecision,
    ) -> Option<PendingApproval> {
        let mut pending = self.pending.lock().await;
        let entry = pending.remove(id)?;
        if let (ApprovalDecision::AllowSession, Some(scope)) = (decision, &entry.request.scope) {
            self.session_allows.lock().await.insert((entry.session_id.clone(), scope.clone()));
        }
        Some(entry)
    }
}

impl ApprovalBroker {
    /// 子 Agent 可能同时在等好几个，都答完了才算接着运行
    pub async fn resume_if_answered(&self, db: &Database, bus: &EventBus, session_id: &SessionId, turn_id: &TurnId) {
        if self.pending.lock().await.values().any(|entry| &entry.session_id == session_id) {
            return;
        }
        if let Ok(Some(session)) = db.update_session_status(session_id.clone(), SessionStatus::Running).await {
            let _ = bus.emit(ServerEvent::SessionUpdated { session }).await;
        }
        if let Ok(Some(turn)) = db.update_turn_status(turn_id.clone(), TurnStatus::Running, None).await {
            let _ = bus.emit(ServerEvent::TurnUpdated { turn }).await;
        }
    }
}

#[cfg(test)]
impl ApprovalBroker {
    pub async fn first_pending(&self) -> Option<ApprovalId> {
        self.pending.lock().await.keys().next().cloned()
    }
}

#[cfg(test)]
impl PendingApproval {
    /// 不经过界面，直接答复。返回等着批准的方案
    pub fn answer(self, reply: ApprovalReply) -> Plan {
        let ApprovalReply { decision, feedback, access_mode, .. } = reply;
        let _ = self.tx.send(Resolution { decision, questions: Vec::new(), feedback, access_mode });
        self.request.plan.unwrap_or_default()
    }
}

#[derive(Clone)]
pub struct TurnRunner {
    db: Database,
    bus: EventBus,
    data_dir: PathBuf,
    adapters: Arc<HashMap<ProviderId, Arc<dyn AgentAdapter>>>,
    active_turns: Arc<Mutex<HashMap<SessionId, ActiveTurnHandle>>>,
    loops: Arc<Mutex<HashMap<SessionId, SessionLoop>>>,
    pub approvals: ApprovalBroker,
}

/// 一个任务正在运转的调度循环
#[derive(Default)]
struct SessionLoop {
    /// 有新消息排进来了，或者用户换了设置
    wake: Arc<Notify>,
    /// 没有轮次在执行，只是在等后台的命令。用它让命令停下，停好之后收到的那一头会关闭
    stop_background: Option<oneshot::Sender<oneshot::Sender<()>>>,
    /// 要打断前面的、还没轮到的纠偏。打断要等一会儿，这期间可能又来了几条，前面的每一条都要让开
    cutting_in: Vec<TurnId>,
}

/// 说完了、但后台还有命令在跑的一轮。命令结束后 Agent 接着说的话也算在它里面
struct Parked {
    turn: StartedTurn,
    live: Box<dyn LiveAgent>,
}

/// 执行中的一轮
struct StartedTurn {
    session_id: SessionId,
    turn_id: TurnId,
    /// 检查点和改动统计管的目录
    checkout: PathBuf,
    checkpoint: Option<String>,
    emitter: TurnEmitter,
}

impl TurnRunner {
    pub fn new(db: Database, bus: EventBus, data_dir: PathBuf) -> Self {
        let mut adapters: HashMap<ProviderId, Arc<dyn AgentAdapter>> = HashMap::new();
        let list: Vec<Arc<dyn AgentAdapter>> = vec![
            Arc::new(ClaudeCodeAdapter::default()),
            Arc::new(CodexAdapter::default()),
        ];
        for a in list {
            adapters.insert(a.id(), a);
        }

        Self {
            db,
            bus,
            data_dir,
            adapters: Arc::new(adapters),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            loops: Arc::new(Mutex::new(HashMap::new())),
            approvals: ApprovalBroker::default(),
        }
    }

    /// 给上一个 daemon 没做完的轮次收尾，返回处理了几轮。
    ///
    /// 只能在启动时、确认没有别的 daemon 在用这份数据之后调用，否则会把正在跑的任务也当成中断的。
    pub async fn close_unfinished(&self) -> Result<usize> {
        let events = self.db.close_unfinished().await?;
        let turns = events.iter().filter(|e| matches!(e, ServerEvent::TurnUpdated { .. })).count();
        for event in events {
            self.bus.emit(event).await?;
        }
        Ok(turns)
    }

    pub async fn discover_providers(&self) -> Vec<ProviderInfo> {
        // 各 Provider 的探测互不依赖，并发执行；结果按固定顺序返回
        let discover = || futures_util::future::join_all(self.adapters.values().map(|a| a.discover()));
        user_env::settled().await;
        let mut out = discover().await;
        // 上次问过 shell 之后，用户可能装了 CLI 或改了配置。一个都没找到时等它重新问完再找一遍；
        // 有能用的就先答复，不让用户等。还有没找到的话，应用会紧接着再来问一次，那时等它问完
        if out.iter().any(|provider| provider.available) {
            user_env::refresh_in_background();
        } else if user_env::refresh().await {
            out = discover().await;
        }
        out.sort_by_key(|p| match p.id {
            ProviderId::ClaudeCode => 0,
            ProviderId::Codex => 1,
            _ => 2,
        });
        out
    }

    pub async fn list_commands(
        &self,
        provider_id: &ProviderId,
        workdir: &Path,
    ) -> Result<Vec<CommandInfo>> {
        match self.adapters.get(provider_id) {
            Some(adapter) => adapter.list_commands(workdir).await,
            None => Ok(Vec::new()),
        }
    }

    /// 任务的文件夹：项目的，或者不属于任何项目时它自己的
    pub async fn folder_of(&self, session: &Session) -> Result<PathBuf> {
        let Some(project_id) = session.project_id.clone() else {
            return Ok(session.own_folder(&self.data_dir));
        };
        let project = self.db.get_project(project_id).await?.context("project not found")?;
        Ok(project.root_path.into())
    }

    /// 任务现在的全部对话，包括正输出到一半的文字
    pub async fn session_timeline(
        &self,
        session_id: SessionId,
    ) -> Result<(Vec<Turn>, Vec<TimelineItem>)> {
        // 先拿到正在进行的那一轮再读库：读库期间它就算结束了，内存里的内容也还是完整的
        let emitter = self.active_turns.lock().await.get(&session_id).map(|h| h.emitter.clone());
        let (turns, mut items) = self.db.get_session_timeline(session_id).await?;
        if let Some(emitter) = emitter {
            emitter.fill_open_text(&mut items).await;
        }
        Ok((turns, items))
    }

    /// 让 Agent 忘掉 `start` 之后的对话；`None` 表示要去掉的轮次都没轮到执行。
    /// 返回之后该从哪个会话继续，以及它记得的和剩下的对话是否一致
    pub async fn forget_from(
        &self,
        session: &Session,
        start: Option<&TurnStart>,
    ) -> Result<(Option<String>, AgentMemory)> {
        let current = session.provider_session_id.clone();
        let Some(start) = start.cloned() else {
            return Ok((current, AgentMemory::InSync));
        };
        // 旧版可能没记下当时的会话。之前回退过的话，现在的会话是从当时那个另存出来的，开头一样，
        // 当时那个被 CLI 清理掉了也能用它
        let recorded = start.provider_session_id;
        let candidates: Vec<String> = recorded.iter().chain(&current).cloned().collect();
        if candidates.is_empty() {
            return Ok((None, AgentMemory::InSync));
        }
        let adapter = self.adapters.get(&session.provider_id).cloned();
        let kept = tokio::task::spawn_blocking(move || {
            candidates.into_iter().find_map(|id| {
                let log = adapter.as_ref()?.session_log(&id)?;
                Some((log.keep_before(&id, start.at_ms), id))
            })
        })
        .await?;
        Ok(match kept {
            Some((Ok(Kept::Same), id)) => (Some(id), AgentMemory::InSync),
            // 当时在另一个会话里、现在找不到了：中途换了新会话，新的里面没有之前的对话
            Some((Ok(Kept::Nothing), id)) if recorded.as_ref().is_some_and(|recorded| *recorded != id) => {
                (None, AgentMemory::Forgotten)
            }
            Some((Ok(Kept::Nothing), _)) => (None, AgentMemory::InSync),
            Some((Ok(Kept::Copy(copy)), _)) => (Some(copy), AgentMemory::InSync),
            Some((Err(e), id)) => {
                warn!("agent session {id} could not be rewound: {e:#}");
                (current, AgentMemory::StillRemembers)
            }
            // 没有记录的会话，CLI 也接着用不了
            None => (None, AgentMemory::Forgotten),
        })
    }

    /// 有轮次在执行或排队。只剩后台的命令还在跑时不算
    pub async fn is_session_busy(&self, session_id: &SessionId) -> bool {
        self.loops.lock().await.get(session_id).is_some_and(|looping| looping.stop_background.is_none())
    }

    /// 停掉回复说完之后还留在后台的命令，全部退出后才返回。有轮次在执行时什么也不做
    pub async fn stop_background(&self, session_id: &SessionId) {
        let stop = self.loops.lock().await.get_mut(session_id).and_then(|looping| looping.stop_background.take());
        let Some(stop) = stop else {
            return;
        };
        let (stopped_tx, stopped_rx) = oneshot::channel();
        // 那边恰好在忙别的、没有收下，或者停好了，都会关闭这个通道
        let _ = stop.send(stopped_tx);
        let _ = stopped_rx.await;
    }

    /// 打断正在执行的，好让已经排到普通消息前面的 `next` 尽快开始
    pub async fn make_way_for(&self, session_id: &SessionId, next: &TurnId) {
        // 先记下来，再去看正在执行的是谁。反过来的话，正好在这时开始的一轮会两头都错过
        if let Some(looping) = self.loops.lock().await.get_mut(session_id) {
            looping.cutting_in.push(next.clone());
        }
        self.give_way(session_id).await;
    }

    /// 有没有纠偏在等着。轮到了的、用户又不要了的都不算
    async fn is_cut_in(&self, session_id: &SessionId) -> bool {
        let waiting = self.loops.lock().await.get(session_id).map(|looping| looping.cutting_in.clone());
        for turn in waiting.unwrap_or_default() {
            if matches!(self.db.get_turn(turn).await, Ok(Some(turn)) if turn.status == TurnStatus::Queued) {
                return true;
            }
        }
        false
    }

    /// 等 Agent 听到了正在执行的这一轮，就打断它
    async fn give_way(&self, session_id: &SessionId) {
        let active_turns = self.active_turns.lock().await;
        let Some(handle) = active_turns.get(session_id) else {
            return;
        };
        let (emitter, cancel_tx) = (handle.emitter.clone(), handle.cancel_tx.clone());
        let (runner, session_id) = (self.clone(), session_id.clone());
        tokio::spawn(async move {
            // 刚开始的一轮，Agent 可能还没收到用户的话。这时就打断，那句话它再也听不到了，
            // 接下来这一条却是接着那句说的
            tokio::select! {
                _ = tokio::time::timeout(HEARING, emitter.wait_until_heard()) => {
                    // 等的时候用户可能把纠偏撤回了，那就让它接着做
                    if runner.is_cut_in(&session_id).await {
                        let _ = cancel_tx.send(true);
                    }
                }
                // 这一轮自己结束了
                _ = cancel_tx.closed() => {}
            }
        });
    }

    /// 用户要停下 `turn_id` 这一轮：排在后面的也先停住，不会紧接着就开始。返回它是不是正在执行
    pub async fn stop_turn(&self, session_id: &SessionId, turn_id: &TurnId) -> bool {
        // 全程拿着锁：下一轮要先在这里登记才能开始。所以要么它已经登记了，用户停的不是它；
        // 要么它开始之前会看到队列停住了。用户点下去时这一轮刚好做完也一样
        let active_turns = self.active_turns.lock().await;
        let running = active_turns.get(session_id);
        if running.is_some_and(|handle| handle.turn_id != *turn_id) {
            return false;
        }
        if let Err(e) = self.db.hold_queue(session_id.clone()).await {
            warn!("could not hold the queue of session {}: {e:#}", session_id.as_str());
        }
        // 停住的以后接着做时，按顺序一条一条来
        if let Some(looping) = self.loops.lock().await.get_mut(session_id) {
            looping.cutting_in.clear();
        }
        // 不在这里告诉客户端：等这一轮停好、任务空闲下来，会一起说
        match running {
            Some(handle) => {
                let _ = handle.cancel_tx.send(true);
                true
            }
            None => false,
        }
    }

    /// 停住的队列可以接着执行了。真正开始要靠随后的 [`Self::ensure_scheduled`]
    pub async fn release_queue(&self, session_id: &SessionId) -> Result<()> {
        if let Some(session) = self.db.release_queue(session_id.clone()).await? {
            self.bus.emit(ServerEvent::SessionUpdated { session }).await?;
        }
        Ok(())
    }

    /// 库里写着正在运行、其实早就没在跑的一轮（结束时没能写进库），把它收尾成已取消
    pub async fn close_stale_turn(&self, session_id: SessionId, turn_id: TurnId) -> Result<()> {
        let turn = self.db.get_turn(turn_id.clone()).await?;
        let unfinished = turn
            .is_some_and(|t| matches!(t.status, TurnStatus::Running | TurnStatus::WaitingApproval));
        if !unfinished || self.is_session_busy(&session_id).await {
            return Ok(());
        }
        let cancelled = TurnStatus::Cancelled;
        if let Some(turn) = self.db.update_turn_status(turn_id, cancelled, Some(now_ms())).await? {
            self.bus.emit(ServerEvent::TurnUpdated { turn }).await?;
        }
        if let Some(session) = self.db.update_session_status(session_id, SessionStatus::Idle).await? {
            self.bus.emit(ServerEvent::SessionUpdated { session }).await?;
        }
        Ok(())
    }

    /// 恢复被审批挂起的 Turn（由 handler::ResolveApproval 调用）
    pub async fn resolve_approval(
        &self,
        approval_id: ApprovalId,
        reply: ApprovalReply,
    ) -> Result<()> {
        let decision = reply.decision;
        if decision == ApprovalDecision::Pending {
            bail!("cannot resolve approval with pending decision");
        }

        let Some(entry) = self.approvals.resolve(&approval_id, decision).await else {
            bail!("approval request not found or already resolved");
        };

        let written = |text: String| Some(text.trim().to_string()).filter(|text| !text.is_empty());
        let mut request = entry.request;
        for (question, answer) in request.questions.iter_mut().zip(reply.answers) {
            question.answer = written(answer);
        }
        let approved = decision != ApprovalDecision::Deny;
        let feedback = reply.feedback.and_then(written).filter(|_| !approved);
        let mut access_mode = None;
        if let Some(plan) = &mut request.plan {
            plan.feedback = feedback.clone();
            access_mode = reply.access_mode.filter(|_| approved && plan.choose_mode);
        }
        // 批准了就不再是「计划」模式，之后的消息也按选的来
        if let Some(mode) = &access_mode {
            let (session_id, mode) = (entry.session_id.clone(), Some(mode.clone()));
            if let Some(session) = self.db.update_session_config(session_id, None, None, mode).await? {
                let _ = self.bus.emit(ServerEvent::SessionUpdated { session }).await;
            }
        }
        let (session_id, turn_id) = (entry.session_id, entry.turn_id);
        let show = async |item_id: ItemId, turn_id: TurnId, payload: TimelineItemPayload| {
            self.db.update_timeline_payload(item_id.clone(), payload.clone()).await?;
            let item =
                TimelineItem { id: item_id, session_id: session_id.clone(), turn_id, payload, created_at_ms: now_ms() };
            let _ = self.bus.emit(ServerEvent::TimelineItemUpdated { item }).await;
            anyhow::Ok(())
        };
        show(entry.item_id, turn_id.clone(), request.payload(approval_id, decision)).await?;

        // 「始终允许」也包括已经在等的：同一个工具可能一次问了好几个
        let mut allowed = Vec::new();
        if decision == ApprovalDecision::AllowSession {
            for (id, other) in self.approvals.take_allowed(&session_id).await {
                let _ = show(other.item_id, other.turn_id, other.request.payload(id, decision)).await;
                allowed.push(other.tx);
            }
        }

        self.approvals.resume_if_answered(&self.db, &self.bus, &session_id, &turn_id).await;

        // 唤醒挂起在 oneshot 上的 Adapter 任务
        let _ = entry.tx.send(Resolution { decision, questions: request.questions, feedback, access_mode });
        for tx in allowed {
            let _ = tx.send(Resolution { decision, questions: Vec::new(), feedback: None, access_mode: None });
        }
        Ok(())
    }

    /// 若该 Session 当前无运行循环，则拉起后台调度循环消费所有 Queued Turns
    pub async fn ensure_scheduled(&self, session_id: SessionId) {
        let wake = {
            let mut loops = self.loops.lock().await;
            if let Some(looping) = loops.get(&session_id) {
                looping.wake.notify_one();
                return;
            }
            let looping = SessionLoop::default();
            let wake = looping.wake.clone();
            loops.insert(session_id.clone(), looping);
            wake
        };

        let runner = self.clone();
        tokio::spawn(async move {
            runner.run_session_loop(session_id, wake).await;
        });
    }

    async fn run_session_loop(&self, session_id: SessionId, wake: Arc<Notify>) {
        let mut parked: Option<Parked> = None;
        // 有人在等后台的命令停好；丢掉它就是告诉对方好了
        let mut stopped: Option<oneshot::Sender<()>> = None;
        loop {
            let next_turn = self.db.next_queued_turn(session_id.clone()).await.ok().flatten();
            if let Some(next_turn) = next_turn {
                stopped = None;
                let turn_id = next_turn.id.clone();
                if let Err(e) = self.execute_single_turn(next_turn, &mut parked).await {
                    // 没能开始的那一轮还在队列里，接着循环只会不停地重试；停住，等用户来继续
                    warn!("could not start turn {}: {e:#}", turn_id.as_str());
                    let _ = self.db.hold_queue(session_id.clone()).await;
                    if let Some(parked) = parked {
                        self.halt(parked).await;
                    }
                    self.leave(&session_id, true).await;
                    return;
                }
            } else if let Some(waiting) = parked.take() {
                (parked, stopped) = self.wait_in_background(waiting, &wake).await;
            } else if self.leave(&session_id, false).await {
                drop(stopped);
                return;
            }
        }
    }

    /// 结束调度循环，任务空闲下来。正要结束时又有消息排进来的话返回 false；`give_up` 时不管有没有
    async fn leave(&self, session_id: &SessionId, give_up: bool) -> bool {
        // 全程拿着锁：新消息先入库、再来这里看有没有循环在跑，不会两头都落空
        let mut loops = self.loops.lock().await;
        if !give_up && matches!(self.db.next_queued_turn(session_id.clone()).await, Ok(Some(_))) {
            return false;
        }
        self.set_session_status(session_id, SessionStatus::Idle).await;
        loops.remove(session_id);
        true
    }

    /// 没有要执行的轮次，等后台的命令。返回还要不要接着等，以及等着听「停好了」的人
    async fn wait_in_background(
        &self,
        mut parked: Parked,
        wake: &Notify,
    ) -> (Option<Parked>, Option<oneshot::Sender<()>>) {
        let session_id = parked.turn.session_id.clone();
        let (stop_tx, mut stop_rx) = oneshot::channel();
        self.set_session_status(&session_id, SessionStatus::Idle).await;
        self.offer_stop(&session_id, Some(stop_tx)).await;
        let mut unsettled = true;
        let next = loop {
            // 用户可能换了设置，马上换给它。换的时候也能停下它
            if std::mem::take(&mut unsettled) {
                let session = self.db.get_session(session_id.clone()).await.ok().flatten();
                let settled = tokio::select! {
                    biased;
                    stopped = &mut stop_rx => break (self.halt(parked).await, stopped.ok()),
                    settled = async {
                        match &session {
                            Some(session) => parked.live.change_settings(session).await,
                            None => Ok(()),
                        }
                    } => settled,
                };
                if let Err(e) = settled {
                    warn!("could not change the settings of a running agent: {e:#}");
                    let commands: String =
                        parked.live.background().iter().map(|task| format!("「{}」", task.description)).collect();
                    let emitter = parked.turn.emitter.clone();
                    let next = self.halt(parked).await;
                    let notice = format!(
                        "访问模式没能换过去。为了不让 Agent 按原来的权限继续操作，已经停止了它和后台运行的{commands}。"
                    );
                    let _ = emitter.emit_notice("warn", notice).await;
                    break (next, None);
                }
            }
            // 只在等的时候可以被打断，等到了就处理完
            let news = tokio::select! {
                biased;
                stopped = &mut stop_rx => break (self.halt(parked).await, stopped.ok()),
                _ = wake.notified() => {
                    if !matches!(self.db.next_queued_turn(session_id.clone()).await, Ok(None)) {
                        break (Some(parked), None);
                    }
                    unsettled = true;
                    continue;
                }
                news = parked.live.news() => news,
            };
            match news {
                LiveNews::Background => parked.turn.emitter.report_background(parked.live.background()).await,
                LiveNews::Speaking { ended } => {
                    self.offer_stop(&session_id, None).await;
                    // 先说后台的什么结束了，再变回「运行中」：界面靠它分出前面已经说完的部分
                    if let Some(ended) = ended {
                        let _ = parked.turn.emitter.emit_notice("background", ended).await;
                    }
                    break (self.follow_up(parked).await, None);
                }
                LiveNews::Exited => {
                    parked.turn.emitter.report_background(Vec::new()).await;
                    break (None, None);
                }
            }
        };
        self.offer_stop(&session_id, None).await;
        next
    }

    /// 停掉留着的 CLI 和它的后台命令，没有要接着等的了
    async fn halt(&self, parked: Parked) -> Option<Parked> {
        parked.live.stop().await;
        parked.turn.emitter.report_background(Vec::new()).await;
        None
    }

    async fn offer_stop(&self, session_id: &SessionId, stop: Option<oneshot::Sender<oneshot::Sender<()>>>) {
        if let Some(looping) = self.loops.lock().await.get_mut(session_id) {
            looping.stop_background = stop;
        }
    }

    /// 用户换了任务的设置：后台还留着 CLI 的话，马上换给它
    pub async fn settings_changed(&self, session_id: &SessionId) {
        if let Some(looping) = self.loops.lock().await.get(session_id) {
            looping.wake.notify_one();
        }
    }

    /// 后台的命令结束后，Agent 自己接着说。算在最近的一轮里，不一定是启动命令的那一轮
    async fn follow_up(&self, parked: Parked) -> Option<Parked> {
        let Parked { turn, live } = parked;
        let cancel_rx = self.activate(&turn).await;
        self.set_session_status(&turn.session_id, SessionStatus::Running).await;
        if let Ok(Some(running)) = self.db.update_turn_status(turn.turn_id.clone(), TurnStatus::Running, None).await {
            let _ = self.bus.emit(ServerEvent::TurnUpdated { turn: running }).await;
        }
        let end = live.follow_up(&turn.emitter, cancel_rx.clone()).await;
        self.finish(turn, end, &cancel_rx).await
    }

    async fn set_session_status(&self, session_id: &SessionId, status: SessionStatus) {
        if let Ok(Some(session)) = self.db.update_session_status(session_id.clone(), status).await {
            let _ = self.bus.emit(ServerEvent::SessionUpdated { session }).await;
        }
    }

    /// 登记成正在执行的一轮：从现在起用户可以停下它
    async fn activate(&self, turn: &StartedTurn) -> watch::Receiver<bool> {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let handle = ActiveTurnHandle { turn_id: turn.turn_id.clone(), emitter: turn.emitter.clone(), cancel_tx };
        self.active_turns.lock().await.insert(turn.session_id.clone(), handle);
        cancel_rx
    }

    /// 执行一轮。Agent 出错算这一轮失败，已经记进库里；返回错误只表示没能开始。
    ///
    /// `parked` 是上一轮留下来、后台还有命令在跑的 CLI，尽量接着用它；这一轮留下来的也放在这里
    async fn execute_single_turn(&self, turn: Turn, parked: &mut Option<Parked>) -> Result<()> {
        let session_id = turn.session_id.clone();
        let turn_id = turn.id.clone();

        let session = self.db.get_session(session_id.clone()).await?.context("session not found")?;
        let folder = self.folder_of(&session).await?;

        let workdir = session.workdir(&folder);
        let checkout = session.checkout(&folder);

        // 1. 先注册取消通道，再把这一轮从队列里领走：领走之后，用户随时都能停下它
        let emitter = TurnEmitter::new(
            self.db.clone(),
            self.bus.clone(),
            self.approvals.clone(),
            session_id.clone(),
            turn_id.clone(),
        );
        let mut started = StartedTurn {
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            checkout: checkout.clone(),
            checkpoint: None,
            emitter: emitter.clone(),
        };
        let cancel_rx = self.activate(&started).await;
        let claimed = self.db.leave_queue(turn_id.clone(), TurnStatus::Running, None).await;
        let Ok(Some(mut running_turn)) = claimed else {
            self.active_turns.lock().await.remove(&session_id);
            // 没有出错的话，就是刚要开始时被取消了，或者队列停住了
            return claimed.map(|_| ());
        };

        // 前面连着来了几条纠偏的话，刚开始的这一条也要让开
        if self.is_cut_in(&session_id).await {
            self.give_way(&session_id).await;
        }

        // 2. 告诉客户端 Session & Turn 开始运行。开始时间要等检查点存好才写进库，界面上先从现在算起
        running_turn.started_at_ms = Some(now_ms());
        self.set_session_status(&session_id, SessionStatus::Running).await;
        let _ = self.bus.emit(ServerEvent::TurnUpdated { turn: running_turn }).await;

        // 3. Pre-turn Git Checkpoint，然后调度对应 Adapter
        let saved = if session.may_use_git(&checkout) {
            git::create_checkpoint(&checkout, turn_id.as_str()).await
        } else {
            Ok(None)
        };
        started.checkpoint = match saved {
            Ok(checkpoint) => checkpoint,
            Err(e) => {
                warn!("could not save a checkpoint before turn {}: {e:#}", turn_id.as_str());
                // 不说的话，用户要到想回退时才发现不行。原因多半一直都在，说过一次就不用每轮都说
                if self.db.had_checkpoint_before(&turn).await.ok().flatten() != Some(false) {
                    let notice = format!("没能存下检查点，之后不能把文件回退到这一轮之前，也看不到这一轮改了什么。\n{e:#}");
                    let _ = emitter.emit_notice("warn", notice).await;
                }
                None
            }
        };
        let _ = self
            .db
            .update_turn_start(turn_id.clone(), started.checkpoint.clone(), session.provider_session_id.clone())
            .await;
        // 存检查点的这一会儿打开这个任务的，从库里还读不到开始时间，写进去之后再说一次
        if let Ok(Some(turn)) = self.db.get_turn(turn_id.clone()).await {
            let _ = self.bus.emit(ServerEvent::TurnUpdated { turn }).await;
        }

        let mut live = parked.take().map(|parked| parked.live);
        // 不属于任何项目的任务，自己的文件夹到这时才建
        let ready = match session.project_id {
            Some(_) => Ok(()),
            None => std::fs::create_dir_all(&workdir)
                .with_context(|| format!("建不了任务的文件夹 {}", workdir.display())),
        };
        let end = if *cancel_rx.borrow() {
            Err(anyhow::anyhow!("cancelled before the agent started"))
        } else if let Err(e) = ready {
            Err(e)
        } else if !workdir.is_dir() {
            Err(anyhow::anyhow!("找不到工作目录 {}。它可能被移动、改名或删除了", workdir.display()))
        } else if let Some(adapter) = self.adapters.get(&session.provider_id) {
            let ctx = AdapterContext {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                workdir: workdir.clone(),
                prompt: turn.user_prompt.clone(),
                attachments: turn.attachments.iter().map(PathBuf::from).collect(),
                model: session.model.clone(),
                reasoning_effort: session.reasoning_effort.clone(),
                access_mode: session.access_mode.clone(),
                provider_session_id: session.provider_session_id.clone(),
            };
            let handed_over = match live.take() {
                Some(live) => live.next_turn(&ctx, &emitter, cancel_rx.clone()).await,
                None => Ok(None),
            };
            match handed_over {
                Ok(Some(end)) => Ok(end),
                Ok(None) => adapter.run_turn(ctx, emitter.clone(), cancel_rx.clone()).await,
                Err(e) => Err(e),
            }
        } else {
            Err(anyhow::anyhow!("这个任务使用的 Agent 已不受支持，请新建一个任务"))
        };
        if let Some(live) = live {
            live.stop().await;
        }
        *parked = self.finish(started, end, &cancel_rx).await;
        Ok(())
    }

    /// 这一轮说完了：记下结果和改动。后台还有命令在跑的话，返回留着的 CLI
    async fn finish(
        &self,
        turn: StartedTurn,
        end: Result<TurnEnd>,
        cancel_rx: &watch::Receiver<bool>,
    ) -> Option<Parked> {
        let StartedTurn { session_id, turn_id, checkout, checkpoint, emitter } = &turn;
        let TurnEnd { error, live } =
            end.unwrap_or_else(|error| TurnEnd { error: Some(error), live: None });
        if live.is_none() {
            emitter.report_background(Vec::new()).await;
        }

        // 先存下来再移出，中间不会有既不在内存、也还没进库的时候
        emitter.finalize_open_text().await;
        self.active_turns.lock().await.remove(session_id);

        let final_status = match error {
            None => TurnStatus::Completed,
            Some(_) if *cancel_rx.borrow() => TurnStatus::Cancelled,
            Some(e) => {
                warn!("turn {} failed: {e:#}", turn_id.as_str());
                let _ = emitter.emit_notice("error", format!("{e:#}")).await;
                TurnStatus::Failed
            }
        };

        // 统计改动要花一点时间，不算进这一轮的用时
        let finished_at_ms = now_ms();
        if let Some(checkpoint) = checkpoint {
            match git::finish_turn(checkout, checkpoint, turn_id.as_str()).await {
                // 没有改动也要记下：接着说的时候可能把之前的改动撤掉了
                Ok(changes) => {
                    let _ = self.db.update_turn_changes(turn_id.clone(), changes).await;
                }
                // 只是少了改动统计，不影响这一轮的结果
                Err(e) => warn!("could not record what turn {} changed: {e:#}", turn_id.as_str()),
            }
        }

        if let Ok(Some(done_turn)) =
            self.db.update_turn_status(turn_id.clone(), final_status, Some(finished_at_ms)).await
        {
            let _ = self.bus.emit(ServerEvent::TurnUpdated { turn: done_turn }).await;
        }
        live.map(|live| Parked { turn, live })
    }
}

#[cfg(test)]
mod tests {
    use agent_protocol::{
        BackgroundKind, BackgroundTask, DiffScope, Project, ProjectId, RpcMethod, RpcResponseData, RpcResult, Session, SubmitMode,
        DIFF_NO_CHECKPOINT, PLAN_TOOL, QUESTION_TOOL,
    };
    use async_trait::async_trait;

    use super::*;
    use crate::adapters::session_log::SessionLog;
    use crate::handler::{dispatch, AppState};

    /// 不调用任何模型：按指令的字面意思改工作目录里的文件。
    /// 和真的 CLI 一样，把听到的话记在自己的会话记录里，续聊时从那里想起来
    struct FakeAgent {
        logs: PathBuf,
    }

    impl FakeAgent {
        fn log(&self, id: &str) -> PathBuf {
            self.logs.join(format!("{id}.jsonl"))
        }
    }

    #[async_trait]
    impl AgentAdapter for FakeAgent {
        fn id(&self) -> ProviderId {
            ProviderId::ClaudeCode
        }

        async fn discover(&self) -> ProviderInfo {
            unreachable!()
        }

        async fn list_commands(&self, _: &Path) -> Result<Vec<CommandInfo>> {
            Ok(Vec::new())
        }

        async fn run_turn(
            &self,
            ctx: AdapterContext,
            emitter: TurnEmitter,
            mut cancel: watch::Receiver<bool>,
        ) -> Result<TurnEnd> {
            // 真的 CLI 启动要一两秒，这期间停下它，它就什么也没听到
            if ctx.prompt.starts_with("启动慢") {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                    _ = cancel.changed() => bail!("cancelled by user"),
                }
            }
            let mut end = TurnEnd::default();
            let id = ctx.provider_session_id.clone().unwrap_or_else(|| ItemId::new().0);
            let mut log = std::fs::read_to_string(self.log(&id)).unwrap_or_default();
            let heard: Vec<String> = log
                .lines()
                .map(|line| {
                    let line: serde_json::Value = serde_json::from_str(line).unwrap();
                    assert_eq!(line["sessionId"], *id);
                    line["heard"].as_str().unwrap().to_string()
                })
                .collect();
            let timestamp = jiff::Timestamp::now().to_string();
            let line = serde_json::json!({ "timestamp": timestamp, "sessionId": id, "heard": ctx.prompt });
            log.push_str(&format!("{line}\n"));
            std::fs::create_dir_all(&self.logs)?;
            std::fs::write(self.log(&id), log)?;
            emitter.set_provider_session_id(id).await?;
            emitter.prompt_heard();

            let thinking = emitter.start_thinking(String::new(), true).await?;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            emitter
                .finalize_text_item(&thinking, agent_protocol::DeltaField::ThinkingText)
                .await?;
            for line in ctx.prompt.lines() {
                match line.split_once('=') {
                    Some((file, text)) => std::fs::write(ctx.workdir.join(file), format!("{text}\n"))?,
                    None if line == "失败" => bail!("boom"),
                    None if line == "同时确认两处" => {
                        let ask = |tool: &'static str| emitter.request_approval(tool, tool, "", cancel.clone());
                        let (a, b) = tokio::join!(ask("Bash"), ask("Write"));
                        let text = format!("{:?} {:?}", a?, b?);
                        emitter.start_assistant_text(text, false).await?;
                    }
                    None if line == "写两处再跑命令" => {
                        let ask = |tool: &'static str| emitter.request_approval(tool, tool, "", cancel.clone());
                        let (a, b, c) = tokio::join!(ask("Write"), ask("Write"), ask("Bash"));
                        let again = ask("Write").await?;
                        let text = format!("{:?} {:?} {:?} {again:?}", a?, b?, c?);
                        emitter.start_assistant_text(text, false).await?;
                    }
                    None if line == "提问" => {
                        let question = |text: &str| Question { question: text.into(), ..Default::default() };
                        let asked = vec![question("用哪个？"), question("还要什么？")];
                        let answered = emitter.ask_questions(QUESTION_TOOL, asked, cancel.clone()).await?;
                        let answers: Vec<_> = answered.iter().map(|q| q.answer.as_deref().unwrap_or("没答")).collect();
                        emitter.start_assistant_text(answers.join("、"), false).await?;
                    }
                    None if line == "做方案" => {
                        let plan = Plan { text: "先这样".into(), choose_mode: true, feedback: None };
                        let answer = emitter.ask_for_plan(PLAN_TOOL, plan, cancel.clone()).await?;
                        let text = format!("{:?} {:?} {:?}", answer.decision, answer.access_mode, answer.feedback);
                        emitter.start_assistant_text(text, false).await?;
                    }
                    None if line.starts_with("后台 ") => {
                        let live = FakeLive { dir: self.logs.clone(), name: line["后台 ".len()..].into(), ended: false };
                        emitter.report_background(live.background()).await;
                        end.live = Some(Box::new(live));
                    }
                    None if line == "记得什么" => {
                        emitter.start_assistant_text(heard.join("、"), false).await?;
                    }
                    None if line == "正在重试" => {
                        let mut retries = crate::adapters::RetryNotice::default();
                        retries.retrying(&emitter, "服务太忙", Some((3, Some(10)))).await?;
                    }
                    None if line == "说到一半" => {
                        let text = emitter.start_assistant_text(String::new(), true).await?;
                        let field = agent_protocol::DeltaField::AssistantText;
                        emitter.append_delta(&text, field, "说到".into(), false).await?;
                        emitter.append_delta(&text, field, "一半".into(), false).await?;
                        cancel.changed().await?;
                        bail!("cancelled by user");
                    }
                    None => {}
                }
            }
            Ok(end)
        }

        fn session_log(&self, id: &str) -> Option<SessionLog> {
            let path = self.log(id);
            path.exists().then_some(SessionLog { path, id_keys: &["sessionId"] })
        }
    }

    /// 留着一条后台命令的 Agent。测试在 `dir` 里放文件来告诉它命令怎么了
    struct FakeLive {
        dir: PathBuf,
        name: String,
        ended: bool,
    }

    impl FakeLive {
        fn file(&self, what: &str) -> PathBuf {
            self.dir.join(format!("{what}-{}", self.name))
        }
    }

    #[async_trait]
    impl LiveAgent for FakeLive {
        fn background(&self) -> Vec<BackgroundTask> {
            let task = BackgroundTask {
                id: self.name.clone(),
                kind: BackgroundKind::Command,
                description: self.name.clone(),
            };
            if self.ended { Vec::new() } else { vec![task] }
        }

        async fn news(&mut self) -> LiveNews {
            if self.ended {
                return LiveNews::Speaking { ended: Some(format!("{} 结束", self.name)) };
            }
            loop {
                if self.file("quit").exists() {
                    return LiveNews::Exited;
                }
                if std::fs::remove_file(self.file("done")).is_ok() {
                    self.ended = true;
                    return LiveNews::Background;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        async fn change_settings(&mut self, session: &Session) -> Result<()> {
            match session.access_mode.as_str() {
                "refused" => bail!("no"),
                "slow" => tokio::time::sleep(std::time::Duration::from_secs(60)).await,
                _ => {}
            }
            std::fs::write(self.file("mode"), &session.access_mode)?;
            Ok(())
        }

        async fn follow_up(self: Box<Self>, emitter: &TurnEmitter, _: watch::Receiver<bool>) -> Result<TurnEnd> {
            while self.file("hold").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            emitter.start_assistant_text(format!("{} 好了", self.name), false).await?;
            // 命令的名字里写着它要删掉哪个文件
            if let Some((_, file)) = self.name.split_once(" 删 ") {
                std::fs::remove_file(self.dir.parent().unwrap().join("repo").join(file))?;
            }
            Ok(TurnEnd::default())
        }

        async fn next_turn(
            self: Box<Self>,
            ctx: &AdapterContext,
            emitter: &TurnEmitter,
            _: watch::Receiver<bool>,
        ) -> Result<Option<TurnEnd>> {
            if ctx.prompt.contains('=') {
                self.stop().await;
                return Ok(None);
            }
            emitter.start_assistant_text(format!("接手：{}", ctx.prompt), false).await?;
            Ok(Some(TurnEnd { error: None, live: Some(self) }))
        }

        async fn stop(self: Box<Self>) {
            std::fs::write(self.file("stopped"), "").unwrap();
        }
    }

    async fn call(state: &Arc<AppState>, method: RpcMethod) -> RpcResponseData {
        match dispatch(state.clone(), method).await {
            RpcResult::Ok { data } => data,
            RpcResult::Err { error } => panic!("{error:?}"),
        }
    }

    /// 数据放在 `base` 下的一个 daemon，只是不监听端口。同一个目录再来一次就相当于重启
    fn start_daemon(base: &Path) -> Arc<AppState> {
        let db = Database::open(&base.join("state.db")).unwrap();
        let bus = EventBus::new(db.clone());
        let mut adapters: HashMap<ProviderId, Arc<dyn AgentAdapter>> = HashMap::new();
        adapters.insert(ProviderId::ClaudeCode, Arc::new(FakeAgent { logs: base.join("agent") }));
        let runner = TurnRunner {
            adapters: Arc::new(adapters),
            ..TurnRunner::new(db.clone(), bus.clone(), base.to_path_buf())
        };
        Arc::new(AppState {
            daemon_id: "test".into(),
            build: None,
            auth_token: "test".into(),
            data_dir: base.to_path_buf(),
            runner,
            db,
            bus,
            closed: Default::default(),
        })
    }

    async fn new_session(state: &Arc<AppState>, dir: &Path) -> Session {
        let project = Project {
            id: ProjectId::new(),
            name: "repo".into(),
            root_path: dir.to_string_lossy().into(),
            created_at_ms: 1,
        };
        // 登记过的文件夹用原来那个项目
        let project = state.db.insert_project(project).await.unwrap();
        new_session_in(state, Some(project.id)).await
    }

    /// 没有给项目，就是不使用项目的任务
    async fn new_session_in(state: &Arc<AppState>, project_id: Option<ProjectId>) -> Session {
        let create = RpcMethod::CreateSession {
            project_id,
            title: None,
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: None,
            access_mode: "manual".into(),
            use_worktree: false,
        };
        let RpcResponseData::Session { session } = call(state, create).await else { panic!() };
        session
    }

    async fn submit(state: &Arc<AppState>, session: &Session, prompt: &str) -> Turn {
        submit_as(state, session, prompt, SubmitMode::NormalOrQueue).await
    }

    async fn submit_as(state: &Arc<AppState>, session: &Session, prompt: &str, mode: SubmitMode) -> Turn {
        let submit =
            RpcMethod::SubmitTurn { session_id: session.id.clone(), prompt: prompt.into(), attachments: vec![], mode };
        let RpcResponseData::TurnAccepted { turn } = call(state, submit).await else { panic!() };
        turn
    }

    async fn wait_until_idle(state: &Arc<AppState>, session: &Session) {
        let mut waited = 0;
        while state.db.next_queued_turn(session.id.clone()).await.unwrap().is_some()
            || state.runner.is_session_busy(&session.id).await
        {
            waited += 1;
            assert!(waited < 400, "turns never finished");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// 等到事件日志里出现这段文字
    async fn wait_for_event(state: &Arc<AppState>, needle: &str) {
        for _ in 0..400 {
            let events = state.db.replay_events_since(0, 10_000).await.unwrap();
            if events.iter().any(|e| serde_json::to_string(&e.event).unwrap().contains(needle)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("{needle} never happened");
    }

    /// 这一轮里 Agent 说的话和提示，以及还有没有没结束的输出
    fn texts(items: &[TimelineItem], turn: &Turn) -> (Vec<String>, bool) {
        let mut streaming = false;
        let texts = items
            .iter()
            .filter(|item| item.turn_id == turn.id)
            .filter_map(|item| match &item.payload {
                TimelineItemPayload::Thinking { is_streaming, .. } => {
                    streaming |= is_streaming;
                    None
                }
                TimelineItemPayload::AssistantText { text, is_streaming } => {
                    streaming |= is_streaming;
                    Some(text.clone())
                }
                TimelineItemPayload::SystemNotice { message, .. } => {
                    Some(message.split('：').next().unwrap().to_string())
                }
                _ => None,
            })
            .collect();
        (texts, streaming)
    }

    #[tokio::test]
    async fn unfinished_turns_are_closed_when_the_daemon_starts_again() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let before = start_daemon(&base);
        let session = new_session(&before, &base).await;
        let done = submit(&before, &session, "看看就行").await;
        wait_until_idle(&before, &session).await;
        let running = submit(&before, &session, "正在重试\n说到一半").await;
        let queued = submit(&before, &session, "never.txt=1").await;
        wait_for_event(&before, "\"delta\":\"一半\"").await;
        let (_, old_items) = before.db.get_session_timeline(session.id.clone()).await.unwrap();
        let retrying = "服务太忙，正在重试（第 3 次，最多 10 次）".to_string();
        assert_eq!(texts(&old_items, &running), (vec![retrying, String::new()], true));
        let stuck = before.db.get_session(session.id.clone()).await.unwrap().unwrap();
        assert_eq!(stuck.status, SessionStatus::Running);
        let last_seq = before.db.current_seq().await.unwrap();
        let last_seen = before.db.replay_events_since(last_seq - 1, 1).await.unwrap()[0].timestamp_ms;

        // 原来的 daemon 到此为止，过一会儿才有新的接手
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let after = start_daemon(&base);
        assert_eq!(after.runner.close_unfinished().await.unwrap(), 2);

        let (turns, items) = after.db.get_session_timeline(session.id.clone()).await.unwrap();
        let ends: Vec<_> = turns.iter().map(|t| (t.id.clone(), t.status, t.finished_at_ms)).collect();
        let done_at = turns[0].finished_at_ms;
        assert!(done_at.is_some());
        assert_eq!(
            ends,
            [
                (done.id.clone(), TurnStatus::Completed, done_at),
                // 停机的那段时间不算进用时
                (running.id.clone(), TurnStatus::Failed, Some(last_seen)),
                (queued.id.clone(), TurnStatus::Cancelled, None),
            ]
        );
        // 已经输出的半句话还在；不能还说着「正在重试」
        let left = vec!["服务太忙，重试了 3 次".into(), "说到一半".into(), "已中断".into()];
        assert_eq!(texts(&items, &running), (left, false));
        assert_eq!(texts(&items, &queued), (vec!["没有执行".into()], false));
        assert_eq!(texts(&items, &done), (vec![], false));
        let closed = after.db.get_session(session.id.clone()).await.unwrap().unwrap();
        assert_eq!(closed.status, SessionStatus::Idle);
        assert_eq!(closed.updated_at_ms, stuck.updated_at_ms);

        // 一直开着的窗口重连后，靠补发的事件跟上
        let missed = after.db.replay_events_since(last_seq, 100).await.unwrap();
        let has = |f: &dyn Fn(&ServerEvent) -> bool| missed.iter().any(|e| f(&e.event));
        assert!(has(&|e| matches!(e, ServerEvent::TurnUpdated { turn } if turn.id == running.id)));
        assert!(has(&|e| matches!(e, ServerEvent::TurnUpdated { turn } if turn.id == queued.id)));
        assert!(has(&|e| matches!(e, ServerEvent::SessionUpdated { session } if session.status == SessionStatus::Idle)));
        assert!(has(&|e| matches!(e, ServerEvent::TimelineItemUpdated { item }
            if matches!(&item.payload, TimelineItemPayload::AssistantText { text, .. } if text == "说到一半"))));
        assert!(has(&|e| matches!(e, ServerEvent::TimelineItemUpdated { item }
            if matches!(&item.payload, TimelineItemPayload::SystemNotice { level, .. } if level == "info"))));

        // 没有可收尾的就什么都不做；排队的那条不会自己跑起来，新消息照常执行
        assert_eq!(after.runner.close_unfinished().await.unwrap(), 0);
        submit(&after, &session, "next.txt=1").await;
        wait_until_idle(&after, &session).await;
        assert!(base.join("next.txt").exists() && !base.join("never.txt").exists());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn half_said_text_is_visible_while_running_and_kept_after_stopping() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let turn = submit(&state, &session, "说到一半").await;
        wait_for_event(&state, "\"delta\":\"一半\"").await;

        // 输出到一半时打开这个任务，也看得到前面已经说了的
        let load = RpcMethod::GetSessionTimeline { session_id: session.id.clone() };
        let RpcResponseData::Timeline { items, .. } = call(&state, load).await else { panic!() };
        assert_eq!(texts(&items, &turn), (vec!["说到一半".into()], true));
        let deltas: Vec<_> = state
            .db
            .replay_events_since(0, 1000)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.event {
                ServerEvent::TimelineItemDelta { field, delta, offset, .. }
                    if field == agent_protocol::DeltaField::AssistantText => Some((delta, offset)),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, [("说到".to_string(), Some(0)), ("一半".to_string(), Some(6))]);

        assert!(state.runner.stop_turn(&session.id, &turn.id).await);
        wait_until_idle(&state, &session).await;

        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(turns[0].status, TurnStatus::Cancelled);
        assert_eq!(texts(&items, &turn), (vec!["说到一半".into()], false));

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn stopping_works_from_the_moment_a_message_is_sent() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let stop = |turn: &Turn| {
            call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turn.id.clone() })
        };

        // 这条消息不停就不会结束。从还在排队、正在存检查点，到 Agent 已经开口，每个时刻都停一次
        for delay in 0..30 {
            let turn = submit(&state, &session, "说到一半").await;
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            stop(&turn).await;
            wait_until_idle(&state, &session).await;
            let turn = state.db.get_turn(turn.id).await.unwrap().unwrap();
            assert_eq!(turn.status, TurnStatus::Cancelled, "stopped after {delay} ms");
        }

        // 停得晚了一步，已经做完的不会变成「已取消」
        let done = submit(&state, &session, "做完了").await;
        wait_until_idle(&state, &session).await;
        stop(&done).await;
        let done = state.db.get_turn(done.id).await.unwrap().unwrap();
        assert_eq!(done.status, TurnStatus::Completed);

        // 结束时没能写进库，一直显示在运行：停止能把它收尾
        state.db.update_turn_status(done.id.clone(), TurnStatus::Running, None).await.unwrap();
        state.db.update_session_status(session.id.clone(), SessionStatus::Running).await.unwrap();
        stop(&done).await;
        let done = state.db.get_turn(done.id).await.unwrap().unwrap();
        let idle = state.db.get_session(session.id.clone()).await.unwrap().unwrap();
        assert_eq!((done.status, idle.status), (TurnStatus::Cancelled, SessionStatus::Idle));

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_task_keeps_waiting_until_every_question_is_answered() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let turn = submit(&state, &session, "同时确认两处").await;
        wait_for_event(&state, "\"tool_name\":\"Bash\"").await;
        wait_for_event(&state, "\"tool_name\":\"Write\"").await;
        while state.runner.approvals.pending.lock().await.len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let ids: Vec<ApprovalId> = state.runner.approvals.pending.lock().await.keys().cloned().collect();
        let answer = |id: &ApprovalId| {
            let decision = ApprovalDecision::AllowOnce;
            call(&state, RpcMethod::ResolveApproval { approval_id: id.clone(), reply: decision.into() })
        };

        answer(&ids[0]).await;
        let waiting = state.db.get_session(session.id.clone()).await.unwrap().unwrap();
        assert_eq!(waiting.status, SessionStatus::WaitingApproval);
        answer(&ids[1]).await;
        wait_until_idle(&state, &session).await;

        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(turns[0].status, TurnStatus::Completed);
        assert_eq!(texts(&items, &turn), (vec!["AllowOnce AllowOnce".into()], false));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn always_allowing_a_tool_also_answers_what_is_already_waiting() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let turn = submit(&state, &session, "写两处再跑命令").await;
        let waiting = async |count: usize| {
            for _ in 0..400 {
                let pending = state.runner.approvals.pending.lock().await;
                if pending.len() == count {
                    return pending.iter().map(|(id, entry)| (entry.request.tool_name.clone(), id.clone())).collect::<HashMap<_, _>>();
                }
                drop(pending);
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            panic!("never had {count} requests waiting");
        };
        let answer = |id: &ApprovalId, decision: ApprovalDecision| {
            call(&state, RpcMethod::ResolveApproval { approval_id: id.clone(), reply: decision.into() })
        };

        // 允许了 Write，两处都不用再点；没说允许 Bash，它还等着
        answer(&waiting(3).await["Write"], ApprovalDecision::AllowSession).await;
        let left = waiting(1).await;
        assert!(left.contains_key("Bash"));
        let now = state.db.get_session(session.id.clone()).await.unwrap().unwrap();
        assert_eq!(now.status, SessionStatus::WaitingApproval);
        answer(&left["Bash"], ApprovalDecision::Deny).await;
        wait_until_idle(&state, &session).await;

        let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(texts(&items, &turn).0, ["AllowSession AllowSession Deny AllowSession"]);
        // 卡片上都有结果，没有哪张还停在等待
        let mut cards: Vec<_> = items
            .iter()
            .filter_map(|item| match &item.payload {
                TimelineItemPayload::ApprovalRequest { tool_name, decision, .. } => Some(format!("{tool_name} {decision:?}")),
                _ => None,
            })
            .collect();
        cards.sort();
        assert_eq!(cards, ["Bash Deny", "Write AllowSession", "Write AllowSession"]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_message_is_heard_before_it_is_interrupted() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &new_repo(&base)).await;
        // 上一条才刚开始，就接着纠偏，纠偏的刚开始，又纠偏了一次：都要传到 Agent 那里，后说的是接着先说的
        let begins = async |turn: Turn| {
            while state.db.get_turn(turn.id.clone()).await.unwrap().unwrap().status != TurnStatus::Running {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        // Agent 听到了这一轮，要打断的话也已经打断了
        let settles = async |turn: &Turn| {
            let is_heard = async || {
                let active = state.runner.active_turns.lock().await;
                active.get(&session.id).is_some_and(|handle| handle.turn_id == turn.id && handle.emitter.was_heard())
            };
            while !is_heard().await {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            state.db.get_turn(turn.id.clone()).await.unwrap().unwrap().status
        };
        begins(submit(&state, &session, "说到一半").await).await;
        begins(submit_as(&state, &session, "说到一半", SubmitMode::SteerInterrupt).await).await;
        submit_as(&state, &session, "记得什么", SubmitMode::SteerInterrupt).await;
        wait_until_idle(&state, &session).await;
        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(turns.iter().map(|turn| turn.status).collect::<Vec<_>>(), [TurnStatus::Cancelled, TurnStatus::Cancelled, TurnStatus::Completed]);
        assert_eq!(texts(&items, &turns[2]).0, ["说到一半、说到一半"]);

        // 第一条还没听到，就接连又说了几条，每一条都要打断前面的：最后说的不用等前面的做完
        let slow = "启动慢\n说到一半";
        let steer = async |prompt| submit_as(&state, &session, prompt, SubmitMode::SteerInterrupt).await;
        let first = submit(&state, &session, slow).await;
        submit(&state, &session, "说到一半").await;
        for prompt in [slow, slow, "记得什么"] {
            steer(prompt).await;
        }
        // 不要了的不算
        let regretted = steer("不要了").await;
        call(&state, RpcMethod::RemoveQueuedTurn { session_id: session.id.clone(), turn_id: regretted.id }).await;
        // 排队的最后才轮到，没有谁来打断它
        let ends = async || {
            let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            let new: Vec<Turn> = turns.into_iter().skip_while(|turn| turn.id != first.id).collect();
            (new.iter().map(|turn| turn.status).collect::<Vec<_>>(), new, items)
        };
        use TurnStatus::*;
        for _ in 0..400 {
            if ends().await.0.last() == Some(&Running) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (statuses, turns, items) = ends().await;
        assert_eq!(statuses, [Cancelled, Cancelled, Cancelled, Completed, Running]);
        assert_eq!(texts(&items, &turns[3]).0[0].matches(slow).count(), 3);
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turns[4].id.clone() }).await;
        wait_until_idle(&state, &session).await;

        // 还没听到时就把纠偏撤回了：不打断，接着做
        let turn = submit(&state, &session, slow).await;
        begins(turn.clone()).await;
        let regretted = steer("不要了").await;
        call(&state, RpcMethod::RemoveQueuedTurn { session_id: session.id.clone(), turn_id: regretted.id }).await;
        assert_eq!(settles(&turn).await, Running);
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turn.id }).await;
        wait_until_idle(&state, &session).await;

        // 点了停止，之后再接着做：按顺序来，不再打断
        let first = submit(&state, &session, slow).await;
        begins(first.clone()).await;
        let second = steer(slow).await;
        steer("记得什么").await;
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: first.id.clone() }).await;
        submit(&state, &session, "看看").await;
        assert_eq!(settles(&second).await, Running);
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: second.id }).await;
        call(&state, RpcMethod::ResumeQueue { session_id: session.id.clone() }).await;
        wait_until_idle(&state, &session).await;

        // 用户点的停止不用等
        let turn = submit(&state, &session, "说到一半").await;
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turn.id.clone() }).await;
        wait_until_idle(&state, &session).await;
        assert_eq!(state.db.get_turn(turn.id).await.unwrap().unwrap().status, TurnStatus::Cancelled);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_message_sent_during_a_rewind_is_not_lost() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let repo = new_repo(&base);
        let session = new_session(&state, &repo).await;
        submit(&state, &session, "a.txt=原来").await;
        let turn = submit(&state, &session, "a.txt=改了").await;
        wait_until_idle(&state, &session).await;
        // 仓库很大，还原文件要好一会儿
        let started = base.join("started");
        std::fs::write(repo.join(".git/info/attributes"), "*.txt filter=slow\n").unwrap();
        let restoring = format!("echo > '{}'; sleep 1; cat", started.display());
        let git = std::process::Command::new("git").arg("-C").arg(&repo).args(["config", "filter.slow.smudge", &restoring]).status();
        assert!(git.unwrap().success());
        let rewind = RpcMethod::RewindToTurn { session_id: session.id.clone(), turn_id: turn.id, despite_others: false };
        let rewinding = tokio::spawn({ let state = state.clone(); async move { call(&state, rewind).await } });
        while !started.exists() {
            assert!(!rewinding.is_finished(), "nothing had to be restored");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // 收下的话，回退完会连它一起删掉，Agent 却在干活
        let submit_now = RpcMethod::SubmitTurn {
            session_id: session.id.clone(), prompt: "b.txt=1".into(), attachments: vec![], mode: SubmitMode::NormalOrQueue,
        };
        let RpcResult::Err { error } = dispatch(state.clone(), submit_now).await else { panic!("it was accepted") };
        assert_eq!(error.message, "这个任务正在回退");
        let RpcResponseData::Timeline { turns, .. } = rewinding.await.unwrap() else { panic!() };
        assert_eq!((turns.len(), state.runner.is_session_busy(&session.id).await), (1, false));
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "原来\n");
        // 回退好了，就可以发了
        submit(&state, &session, "b.txt=1").await;
        wait_until_idle(&state, &session).await;
        assert_eq!(state.db.get_session_timeline(session.id.clone()).await.unwrap().0.len(), 2);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn interrupting_goes_ahead_of_what_is_queued() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let state = start_daemon(&{ std::fs::create_dir_all(&base).unwrap(); base.clone() });
        let repo = new_repo(&base);
        let session = new_session(&state, &repo).await;
        let shown = async || {
            let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            let asked = items.iter().filter_map(|item| match &item.payload {
                TimelineItemPayload::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            });
            let turns = turns.iter().map(|turn| (turn.user_prompt.clone(), turn.status)).collect::<Vec<_>>();
            (turns, asked.collect::<Vec<_>>())
        };
        use TurnStatus::*;

        // 先纠偏，再做排队的；排队的照原来的先后
        let running = submit(&state, &session, "说到一半").await;
        wait_for_event(&state, "一半\",\"offset").await;
        submit(&state, &session, "b.txt=1").await;
        let queued = submit(&state, &session, "c.txt=1").await;
        let last_seq = state.db.current_seq().await.unwrap();
        let steer = submit_as(&state, &session, "b.txt=先", SubmitMode::SteerInterrupt).await;
        assert!(steer.created_at_ms > running.created_at_ms);
        wait_until_idle(&state, &session).await;
        let (turns, asked) = shown().await;
        let order = ["说到一半", "b.txt=先", "b.txt=1", "c.txt=1"];
        assert_eq!(turns, [Cancelled, Completed, Completed, Completed].iter().enumerate().map(|(ix, status)| (order[ix].to_string(), *status)).collect::<Vec<_>>());
        assert_eq!(asked, order);
        assert_eq!(std::fs::read_to_string(repo.join("b.txt")).unwrap(), "1\n");
        // 已经打开的窗口也知道后面的往后挪了，不用重新加载
        let moved = state.db.replay_events_since(last_seq, 1000).await.unwrap().into_iter().any(|e| match e.event {
            ServerEvent::TurnUpdated { turn } => {
                turn.id == queued.id && turn.status == Queued && turn.created_at_ms > steer.created_at_ms
            }
            _ => false,
        });
        assert!(moved);

        // 回退到纠偏之前：它和它后面的都不算数
        let rewind = RpcMethod::RewindToTurn { session_id: session.id.clone(), turn_id: steer.id, despite_others: false };
        call(&state, rewind).await;
        assert_eq!(shown().await.0, [("说到一半".to_string(), Cancelled)]);
        assert!(!repo.join("b.txt").exists() && !repo.join("c.txt").exists());

        // 连着纠偏两次，原来的还没停好：按说的先后做，后说的算数
        submit(&state, &session, "说到一半").await;
        submit(&state, &session, "c.txt=1").await;
        submit_as(&state, &session, "b.txt=先", SubmitMode::SteerInterrupt).await;
        submit_as(&state, &session, "b.txt=后", SubmitMode::SteerInterrupt).await;
        wait_until_idle(&state, &session).await;
        assert_eq!(shown().await.1[1..], ["说到一半", "b.txt=先", "b.txt=后", "c.txt=1"]);
        assert_eq!(std::fs::read_to_string(repo.join("b.txt")).unwrap(), "后\n");

        // 已经点过停止的，按顺序接着做，不插队
        let running = submit(&state, &session, "说到一半").await;
        submit(&state, &session, "b.txt=1").await;
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: running.id }).await;
        wait_until_idle(&state, &session).await;
        submit_as(&state, &session, "c.txt=1", SubmitMode::SteerInterrupt).await;
        wait_until_idle(&state, &session).await;
        assert_eq!(shown().await.1[5..], ["说到一半", "b.txt=1", "c.txt=1"]);

        // 停止之后连着纠偏两次：第一次只是接着做，第二次才打断。还是按说的先后，都在普通的前面
        let running = submit(&state, &session, "说到一半").await;
        let next = submit(&state, &session, "说到一半").await;
        submit(&state, &session, "c.txt=2").await;
        call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: running.id }).await;
        wait_until_idle(&state, &session).await;
        submit_as(&state, &session, "b.txt=三", SubmitMode::SteerInterrupt).await;
        // 等它真的开始了再打断
        while !shown().await.0.iter().any(|(prompt, status)| *prompt == next.user_prompt && *status == Running) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        submit_as(&state, &session, "b.txt=四", SubmitMode::SteerInterrupt).await;
        wait_until_idle(&state, &session).await;
        assert_eq!(shown().await.1[8..], ["说到一半", "说到一半", "b.txt=三", "b.txt=四", "c.txt=2"]);
        assert_eq!(std::fs::read_to_string(repo.join("b.txt")).unwrap(), "四\n");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_checkpoint_that_cannot_be_saved_is_reported_once() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let repo = new_repo(&base);
        let session = new_session(&state, &repo).await;
        let warned = async |turn: &Turn| {
            let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            texts(&items, turn).0.iter().any(|text| text.contains("没能存下检查点"))
        };
        let run = async |prompt: &str| {
            let turn = submit(&state, &session, prompt).await;
            wait_until_idle(&state, &session).await;
            warned(&turn).await
        };

        assert!(!run("a.txt=1").await);
        // 有一个文件读不了，存不成快照
        use std::os::unix::fs::PermissionsExt as _;
        let secret = repo.join("secret");
        std::fs::write(&secret, "x").unwrap();
        let allow = |mode| std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(mode)).unwrap();
        allow(0o000);
        assert!(run("a.txt=2").await);
        assert!(!run("a.txt=3").await, "said it again");
        // 好了之后又坏了，要再说一次
        allow(0o644);
        assert!(!run("a.txt=4").await);
        allow(0o000);
        std::fs::write(repo.join("a.txt"), "touched").unwrap();
        assert!(run("a.txt=5").await);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn removed_tasks_leave_nothing_behind() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(base.join("attachments")).unwrap();
        let state = start_daemon(&base);
        let repo = new_repo(&base);
        let refs = || {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["for-each-ref", "--format=%(refname)", "refs/agent-orch/checkpoints", "refs/agent-orch/turns"])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().lines().count()
        };
        let image = |name: &str| {
            let path = base.join("attachments").join(name);
            std::fs::write(&path, "png").unwrap();
            path
        };
        // 用户自己的文件，只是随消息发过
        let theirs = base.join("theirs.png");
        std::fs::write(&theirs, "png").unwrap();
        let send = async |session: &Session, prompt: &str, images: &[&PathBuf]| {
            let submit = RpcMethod::SubmitTurn {
                session_id: session.id.clone(),
                prompt: prompt.into(),
                attachments: images.iter().map(|path| path.to_string_lossy().into_owned()).collect(),
                mode: SubmitMode::NormalOrQueue,
            };
            let RpcResponseData::TurnAccepted { turn } = call(&state, submit).await else { panic!() };
            wait_until_idle(&state, session).await;
            turn
        };
        let (doomed, kept) = (new_session(&state, &repo).await, new_session(&state, &repo).await);
        let (only_here, shared, unsent) = (image("only.png"), image("shared.png"), image("draft.png"));
        send(&kept, "a.txt=1", &[&shared]).await;
        send(&doomed, "独一无二的话", &[&only_here, &shared, &theirs]).await;
        let rewound = send(&doomed, "a.txt=2", &[]).await;
        assert_eq!(refs(), 6);

        // 回退掉的轮次，快照也不留
        let rewind =
            RpcMethod::RewindToTurn { session_id: doomed.id.clone(), turn_id: rewound.id, despite_others: false };
        call(&state, rewind).await;
        assert_eq!(refs(), 4);

        // 移除之后，别的任务用到的图片、还没发出去的、用户自己的都不能动
        call(&state, RpcMethod::DeleteSession { session_id: doomed.id.clone() }).await;
        let mentions = async || {
            let events = state.db.replay_events_since(0, 10_000).await.unwrap();
            events.iter().filter(|e| serde_json::to_string(&e.event).unwrap().contains(doomed.id.as_str())).count()
        };
        for _ in 0..400 {
            if mentions().await == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!((mentions().await, refs()), (0, 2));
        assert!(!only_here.exists() && shared.exists() && unsent.exists() && theirs.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn answers_reach_the_agent_and_stay_in_the_conversation() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;

        // 回答一部分；回答成「始终允许」也只管这一次；跳过
        let cases: [(ApprovalDecision, &[&str], &str); 3] = [
            (ApprovalDecision::AllowOnce, &["SQLite", " "], "SQLite、没答"),
            (ApprovalDecision::AllowSession, &["随便", "测试, 文档"], "随便、测试, 文档"),
            (ApprovalDecision::Deny, &[], "没答、没答"),
        ];
        for (decision, answers, heard) in cases {
            let turn = submit(&state, &session, "提问").await;
            let approval_id = loop {
                if let Some(id) = state.runner.approvals.pending.lock().await.keys().next() {
                    break id.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            let answers: Vec<String> = answers.iter().map(|a| a.to_string()).collect();
            let reply = ApprovalReply { answers, ..decision.into() };
            call(&state, RpcMethod::ResolveApproval { approval_id, reply }).await;
            wait_until_idle(&state, &session).await;

            let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            assert_eq!(texts(&items, &turn), (vec![heard.into()], false));
            let kept = items.iter().find_map(|item| match &item.payload {
                TimelineItemPayload::ApprovalRequest { questions, description, .. } if item.turn_id == turn.id => {
                    let answers: Vec<_> = questions.iter().map(|q| q.answer.as_deref().unwrap_or("没答")).collect();
                    Some((description.clone(), answers.join("、")))
                }
                _ => None,
            });
            assert_eq!(kept, Some(("用哪个？\n还要什么？".into(), heard.into())));
        }

        // 停止时还没回答：这一轮取消，不会当成跳过让 Agent 接着做
        let turn = submit(&state, &session, "提问").await;
        while state.runner.approvals.pending.lock().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let cancel = RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turn.id.clone() };
        call(&state, cancel).await;
        wait_until_idle(&state, &session).await;
        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(turns.last().unwrap().status, TurnStatus::Cancelled);
        assert_eq!(texts(&items, &turn), (vec![], false));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn approving_a_plan_takes_the_task_out_of_plan_mode() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let before = session.access_mode.clone();

        // 退回时意见交给 Agent，模式不变；批准时按选的来。批准时写的意见、退回时选的模式都不算数
        let reply = |decision: ApprovalDecision, feedback: &str| ApprovalReply {
            feedback: Some(feedback.into()),
            access_mode: Some("acceptEdits".into()),
            ..decision.into()
        };
        let cases = [
            (reply(ApprovalDecision::Deny, " 先写测试 "), "Deny None Some(\"先写测试\")", before.as_str()),
            (reply(ApprovalDecision::Deny, " "), "Deny None None", before.as_str()),
            (reply(ApprovalDecision::AllowSession, "x"), "AllowSession Some(\"acceptEdits\") None", "acceptEdits"),
        ];
        for (reply, heard, mode) in cases {
            let feedback = reply.feedback.clone().filter(|_| reply.decision == ApprovalDecision::Deny);
            let turn = submit(&state, &session, "做方案").await;
            let approval_id = loop {
                if let Some(id) = state.runner.approvals.pending.lock().await.keys().next() {
                    break id.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            call(&state, RpcMethod::ResolveApproval { approval_id, reply }).await;
            wait_until_idle(&state, &session).await;

            let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            assert_eq!(texts(&items, &turn), (vec![heard.into()], false));
            let now = state.db.get_session(session.id.clone()).await.unwrap().unwrap();
            assert_eq!(now.access_mode, mode);
            // 方案和意见都留在对话里
            let plan = items.iter().find_map(|item| match &item.payload {
                TimelineItemPayload::ApprovalRequest { plan, .. } if item.turn_id == turn.id => plan.clone(),
                _ => None,
            });
            let plan = plan.unwrap();
            let feedback = feedback.map(|text| text.trim().to_string()).filter(|text| !text.is_empty());
            assert_eq!((plan.text.as_str(), plan.feedback), ("先这样", feedback));
        }

        // 回退掉批准过方案的那一轮，就回到「计划」模式；没有批准过的不影响现在的模式
        let last = submit(&state, &session, "看看就行").await;
        wait_until_idle(&state, &session).await;
        let (turns, _) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        for (turn_id, mode) in [(last.id, "acceptEdits"), (turns[2].id.clone(), "plan")] {
            let rewind = RpcMethod::RewindToTurn { session_id: session.id.clone(), turn_id, despite_others: false };
            call(&state, rewind).await;
            assert_eq!(state.db.get_session(session.id.clone()).await.unwrap().unwrap().access_mode, mode);
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_command_left_running_does_not_hold_the_task_up() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let now = || async { state.db.get_session(session.id.clone()).await.unwrap().unwrap() };
        let running = || async {
            let tasks = now().await.background;
            tasks.into_iter().map(|task| task.description).collect::<Vec<_>>()
        };
        let stopped = |name: &str| base.join(format!("agent/stopped-{name}")).exists();

        // 命令还在跑，这一轮已经完成，任务空闲
        let first = submit(&state, &session, "后台 server").await;
        wait_until_idle(&state, &session).await;
        while now().await.status != SessionStatus::Idle {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let turn = state.db.get_turn(first.id.clone()).await.unwrap().unwrap();
        assert_eq!((turn.status, turn.finished_at_ms.is_some()), (TurnStatus::Completed, true));
        assert_eq!(running().await, ["server"]);

        // 之后的消息马上就有答复，由原来那个 CLI 接着处理，命令还在
        for prompt in ["一", "二"] {
            let turn = submit(&state, &session, prompt).await;
            wait_until_idle(&state, &session).await;
            let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            assert_eq!(texts(&items, &turn), (vec![format!("接手：{prompt}")], false));
            assert_eq!(running().await, ["server"]);
        }

        // 它接不了的，停掉它另起一个
        submit(&state, &session, "a.txt=1").await;
        wait_until_idle(&state, &session).await;
        assert!(stopped("server") && base.join("a.txt").exists());
        assert_eq!(running().await, [""; 0]);

        // 用户停掉命令：返回时已经停好了
        submit(&state, &session, "后台 watch").await;
        wait_until_idle(&state, &session).await;
        let stop = RpcMethod::StopBackground { session_id: session.id.clone() };
        call(&state, stop.clone()).await;
        assert!(stopped("watch"));
        assert_eq!(running().await, [""; 0]);
        assert!(state.runner.loops.lock().await.is_empty());
        // 没有可停的也没关系
        call(&state, stop).await;

        // 命令所在的 CLI 自己退出了
        submit(&state, &session, "后台 crash").await;
        wait_until_idle(&state, &session).await;
        std::fs::write(base.join("agent/quit-crash"), "").unwrap();
        while !state.runner.loops.lock().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(running().await, [""; 0]);

        // 移除任务时一起停掉
        submit(&state, &session, "后台 last").await;
        wait_until_idle(&state, &session).await;
        call(&state, RpcMethod::DeleteSession { session_id: session.id.clone() }).await;
        assert!(stopped("last"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn nothing_is_left_running_after_the_daemon_starts_again() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let before = start_daemon(&base);
        let session = new_session(&before, &base).await;
        submit(&before, &session, "后台 server").await;
        wait_until_idle(&before, &session).await;
        let last_seq = before.db.current_seq().await.unwrap();

        // 那一轮早就做完了，不用收尾；留在后台的跟着原来的 daemon 一起没了
        let after = start_daemon(&base);
        assert_eq!(after.runner.close_unfinished().await.unwrap(), 0);
        let now = after.db.get_session(session.id.clone()).await.unwrap().unwrap();
        assert_eq!((now.background.len(), now.status), (0, SessionStatus::Idle));
        let missed = after.db.replay_events_since(last_seq, 100).await.unwrap();
        assert!(missed.iter().any(|e| matches!(&e.event, ServerEvent::SessionUpdated { session } if session.background.is_empty())));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// `base` 下的一个空 Git 仓库
    fn new_repo(base: &Path) -> PathBuf {
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let init = std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).status();
        assert!(init.unwrap().success());
        repo
    }

    #[tokio::test]
    async fn what_the_agent_says_once_its_command_ends_belongs_to_the_same_turn() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let state = start_daemon(&{ new_repo(&base); base.clone() });
        let session = new_session(&state, &base.join("repo")).await;
        let turn = submit(&state, &session, "b.txt=1\n后台 build").await;
        wait_until_idle(&state, &session).await;
        let done = state.db.get_turn(turn.id.clone()).await.unwrap().unwrap();
        assert_eq!((done.status, done.changes.unwrap().file_count), (TurnStatus::Completed, 1));

        // 命令结束，Agent 接着说：那一轮重新运行起来，这时来的消息排队
        let agent = base.join("agent");
        let last_seq = state.db.current_seq().await.unwrap();
        std::fs::write(agent.join("hold-build"), "").unwrap();
        std::fs::write(agent.join("done-build"), "").unwrap();
        loop {
            let again = state.db.get_turn(turn.id.clone()).await.unwrap().unwrap();
            if again.status == TurnStatus::Running {
                assert_eq!(again.finished_at_ms, None);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(state.runner.is_session_busy(&session.id).await);
        // 正在说话，停后台的命令不起作用
        call(&state, RpcMethod::StopBackground { session_id: session.id.clone() }).await;
        let next = submit(&state, &session, "看看就行").await;
        assert_eq!(state.db.get_turn(next.id.clone()).await.unwrap().unwrap().status, TurnStatus::Queued);
        std::fs::write(base.join("repo/later.txt"), "1\n").unwrap();
        std::fs::remove_file(agent.join("hold-build")).unwrap();
        wait_until_idle(&state, &session).await;

        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert!(turns.iter().all(|turn| turn.status == TurnStatus::Completed));
        assert_eq!(texts(&items, &turn), (vec!["build 结束".into(), "build 好了".into()], false));
        // 先说什么结束了，再变回「运行中」
        let events = state.db.replay_events_since(last_seq, 100).await.unwrap();
        let at = |found: &dyn Fn(&ServerEvent) -> bool| events.iter().position(|e| found(&e.event)).unwrap();
        let notice = at(&|event| matches!(event, ServerEvent::TimelineItemAdded { item }
            if matches!(&item.payload, TimelineItemPayload::SystemNotice { level, .. } if level == "background")));
        let resumed = at(&|event| matches!(event, ServerEvent::TurnUpdated { turn } if turn.status == TurnStatus::Running));
        assert!(notice < resumed);
        // 接着做的改动也算进去
        assert_eq!(turns[0].changes.as_ref().unwrap().file_count, 2);
        assert_eq!(state.db.get_session(session.id.clone()).await.unwrap().unwrap().background, []);

        // 回退之前先停掉命令
        submit(&state, &session, "后台 server").await;
        wait_until_idle(&state, &session).await;
        let rewind =
            RpcMethod::RewindToTurn { session_id: session.id.clone(), turn_id: turn.id.clone(), despite_others: false };
        call(&state, rewind).await;
        assert!(agent.join("stopped-server").exists() && !base.join("repo/b.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_follow_up_can_take_back_what_the_turn_changed() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let state = start_daemon(&{ new_repo(&base); base.clone() });
        let session = new_session(&state, &base.join("repo")).await;
        let turn = submit(&state, &session, "b.txt=1\n后台 x 删 b.txt").await;
        wait_until_idle(&state, &session).await;
        let changes = || async { state.db.get_turn(turn.id.clone()).await.unwrap().unwrap().changes };
        assert_eq!(changes().await.unwrap().file_count, 1);
        std::fs::write(base.join("agent/done-x 删 b.txt"), "").unwrap();
        while !state.runner.loops.lock().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(changes().await, None);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn new_settings_apply_while_only_a_command_is_running() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let turn = submit(&state, &session, "后台 server").await;
        wait_until_idle(&state, &session).await;
        let switch = |mode: &str| RpcMethod::UpdateSessionConfig {
            session_id: session.id.clone(),
            model: None,
            reasoning_effort: None,
            access_mode: Some(mode.into()),
        };
        call(&state, switch("plan")).await;
        while std::fs::read_to_string(base.join("agent/mode-server")).unwrap_or_default() != "plan" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!base.join("agent/stopped-server").exists());

        // 换不过去：不能让它带着原来的权限留着，要告诉用户
        call(&state, switch("refused")).await;
        while !state.runner.loops.lock().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(base.join("agent/stopped-server").exists());
        let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        let said = texts(&items, &turn).0;
        assert!(said.len() == 1 && said[0].starts_with("访问模式没能换过去"), "{said:?}");
        let now = || async { state.db.get_session(session.id.clone()).await.unwrap().unwrap() };
        assert_eq!((now().await.background.len(), now().await.status), (0, SessionStatus::Idle));

        // 换的时候要等一会儿：这时也能停
        call(&state, switch("manual")).await;
        submit(&state, &session, "后台 watch").await;
        wait_until_idle(&state, &session).await;
        while now().await.background.is_empty() || state.runner.is_session_busy(&session.id).await {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        call(&state, switch("slow")).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!state.runner.is_session_busy(&session.id).await);
        call(&state, RpcMethod::StopBackground { session_id: session.id.clone() }).await;
        assert!(base.join("agent/stopped-watch").exists());
        assert_eq!(now().await.background.len(), 0);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_rewind_does_not_undo_what_another_task_is_doing() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let repo = new_repo(&base);
        std::fs::create_dir_all(repo.join("web")).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &repo).await;
        let turn = submit(&state, &session, "a.txt=1").await;
        wait_until_idle(&state, &session).await;
        let rewind = |turn: &Turn, despite_others: bool| {
            let session_id = turn.session_id.clone();
            dispatch(state.clone(), RpcMethod::RewindToTurn { session_id, turn_id: turn.id.clone(), despite_others })
        };

        // 另一个项目就在这个文件夹里面，它的任务正在跑；还有一个留着后台命令，但没有在做事
        let nested = new_session(&state, &repo.join("web")).await;
        let busy = submit(&state, &nested, "说到一半").await;
        wait_for_event(&state, "一半\",\"offset").await;
        let idle = new_session(&state, &repo).await;
        submit(&state, &idle, "后台 server").await;
        wait_until_idle(&state, &idle).await;

        let RpcResult::Err { error } = rewind(&turn, false).await else { panic!("rewound") };
        assert!(error.message.contains("「说到一半」") && !error.message.contains("server"), "{}", error.message);
        assert!(repo.join("a.txt").exists());

        // 旁边的文件夹互不相干；没有检查点的轮次不动文件，也不用拦
        let aside = base.join("aside");
        std::fs::create_dir_all(&aside).unwrap();
        let elsewhere = new_session(&state, &aside).await;
        let plain = submit(&state, &elsewhere, "看看就行").await;
        wait_until_idle(&state, &elsewhere).await;
        assert!(matches!(rewind(&plain, false).await, RpcResult::Ok { .. }));

        // 用户知道了仍然要回退
        assert!(matches!(rewind(&turn, true).await, RpcResult::Ok { .. }));
        assert!(!repo.join("a.txt").exists());
        // 那个任务停下之后就不再拦了
        let again = submit(&state, &session, "a.txt=1").await;
        wait_until_idle(&state, &session).await;
        assert!(state.runner.stop_turn(&nested.id, &busy.id).await);
        wait_until_idle(&state, &nested).await;
        assert!(matches!(rewind(&again, false).await, RpcResult::Ok { .. }));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_queued_message_can_be_taken_back_until_its_turn_comes() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let running = submit(&state, &session, "说到一半").await;
        wait_for_event(&state, "一半\",\"offset").await;
        let unwanted = submit(&state, &session, "unwanted.txt=1").await;
        let wanted = submit(&state, &session, "wanted.txt=1").await;

        let remove = |turn: &Turn, session_id: &SessionId| {
            let turn_id = turn.id.clone();
            dispatch(state.clone(), RpcMethod::RemoveQueuedTurn { session_id: session_id.clone(), turn_id })
        };
        let refused = |result: RpcResult| match result {
            RpcResult::Err { error } => assert_eq!(error.message, "这条消息已经不在排队了"),
            RpcResult::Ok { .. } => panic!("removed"),
        };
        // 正在执行的拿不掉，别的任务的也拿不掉
        refused(remove(&running, &session.id).await);
        refused(remove(&unwanted, &SessionId::new()).await);
        assert!(matches!(remove(&unwanted, &session.id).await, RpcResult::Ok { .. }));
        refused(remove(&unwanted, &session.id).await);
        wait_for_event(&state, &format!("\"turn_removed\",\"session_id\":\"{}\"", session.id.as_str())).await;

        let cancel = RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: running.id.clone() };
        call(&state, cancel).await;
        wait_until_idle(&state, &session).await;
        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        let ids: Vec<_> = turns.iter().map(|turn| turn.id.clone()).collect();
        assert_eq!(ids, [running.id, wanted.id]);
        assert!(items.iter().all(|item| item.turn_id != unwanted.id));
        call(&state, RpcMethod::ResumeQueue { session_id: session.id.clone() }).await;
        wait_until_idle(&state, &session).await;
        assert!(base.join("wanted.txt").exists() && !base.join("unwanted.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn stopping_holds_what_is_queued_until_the_user_goes_on() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let now = || async { state.db.get_session(session.id.clone()).await.unwrap().unwrap() };
        let statuses = || async {
            let (turns, _) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            turns.iter().map(|turn| turn.status).collect::<Vec<_>>()
        };
        let stop = |turn: &Turn| {
            call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turn.id.clone() })
        };
        use TurnStatus::*;

        // 停下之后排队的留在原处，任务空闲：可以改设置、回退，也不会自己开始
        let running = submit(&state, &session, "说到一半").await;
        wait_for_event(&state, "一半\",\"offset").await;
        submit(&state, &session, "one.txt=1").await;
        submit(&state, &session, "two.txt=1").await;
        let last_seq = state.db.current_seq().await.unwrap();
        stop(&running).await;
        wait_until_idle(&state, &session).await;
        state.runner.settings_changed(&session.id).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(statuses().await, [Cancelled, Queued, Queued]);
        assert_eq!((now().await.status, now().await.queue_held), (SessionStatus::Idle, true));
        // 客户端知道任务空闲的同时，就知道队列停住了
        let events = state.db.replay_events_since(last_seq, 100).await.unwrap();
        let idle: Vec<bool> = events
            .iter()
            .filter_map(|e| match &e.event {
                ServerEvent::SessionUpdated { session } if session.status == SessionStatus::Idle => Some(session.queue_held),
                _ => None,
            })
            .collect();
        assert_eq!(idle, [true]);

        // 继续：按顺序把停住的都做完。停住的那段时间不算进用时
        let resumed_at = now_ms();
        call(&state, RpcMethod::ResumeQueue { session_id: session.id.clone() }).await;
        wait_until_idle(&state, &session).await;
        let (turns, _) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert!(turns[1].started_at_ms.unwrap() >= resumed_at && turns[1].created_at_ms < resumed_at);
        let events = state.db.replay_events_since(last_seq, 1000).await.unwrap();
        assert!(events.iter().all(|e| match &e.event {
            ServerEvent::TurnUpdated { turn } if matches!(turn.status, TurnStatus::Running | TurnStatus::Completed) => {
                turn.started_at_ms >= Some(resumed_at)
            }
            _ => true,
        }));
        // 执行期间客户端就知道库里写的开始时间，不用等到做完：存检查点时打开任务的也能对上
        let started: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                ServerEvent::TurnUpdated { turn } if turn.id == turns[1].id && turn.status == Running => Some(turn.started_at_ms),
                _ => None,
            })
            .collect();
        assert_eq!((started.len(), started.last()), (2, Some(&turns[1].started_at_ms)));
        assert_eq!(statuses().await, [Cancelled, Completed, Completed]);
        assert!(!now().await.queue_held && base.join("two.txt").exists());

        // 再发一条也是继续，停住的排在它前面
        let running = submit(&state, &session, "说到一半").await;
        submit(&state, &session, "先排的").await;
        stop(&running).await;
        wait_until_idle(&state, &session).await;
        assert_eq!(statuses().await[3..], [Cancelled, Queued]);
        let last = submit(&state, &session, "记得什么").await;
        wait_until_idle(&state, &session).await;
        assert_eq!(statuses().await[3..], [Cancelled, Completed, Completed]);
        let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert!(texts(&items, &last).0[0].ends_with("先排的"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_stop_always_lands_on_the_turn_the_user_saw() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        let stop = |turn: &Turn| {
            call(&state, RpcMethod::CancelTurn { session_id: session.id.clone(), turn_id: turn.id.clone() })
        };
        let status = |turn: &Turn| {
            let id = turn.id.clone();
            async { state.db.get_turn(id).await.unwrap().unwrap().status }
        };

        // 点下去的时候那一轮刚好做完，下一条还没开始：也要停住
        let mut hit = false;
        for _ in 0..20 {
            let first = submit(&state, &session, "看看就行").await;
            let second = submit(&state, &session, "看看就行").await;
            let mut started = false;
            let between = loop {
                let active = state.runner.active_turns.lock().await;
                match active.get(&session.id).map(|handle| &handle.turn_id) {
                    Some(id) if *id == first.id => started = true,
                    Some(_) => break None,
                    None if started => break Some(active),
                    None => {}
                }
                drop(active);
                tokio::task::yield_now().await;
            };
            if let Some(active) = between {
                // 拿着锁先把「停止」排上，松手之后它在下一条前面
                let stopping = state.runner.stop_turn(&session.id, &first.id);
                tokio::pin!(stopping);
                assert!(futures_util::poll!(&mut stopping).is_pending());
                drop(active);
                assert!(!stopping.await);
                wait_until_idle(&state, &session).await;
                assert_eq!([status(&first).await, status(&second).await], [TurnStatus::Completed, TurnStatus::Queued]);
                assert!(state.db.get_session(session.id.clone()).await.unwrap().unwrap().queue_held);
                call(&state, RpcMethod::ResumeQueue { session_id: session.id.clone() }).await;
                hit = true;
            }
            wait_until_idle(&state, &session).await;
            assert_eq!(status(&second).await, TurnStatus::Completed);
            if hit {
                break;
            }
        }
        assert!(hit, "never stopped between two turns");

        // 从第一条还在做，到两条都做完，隔一会儿试一次：没做的一定是停住了，不会卡在队列里没人管
        for delay in (0..80).step_by(4) {
            let first = submit(&state, &session, "看看就行").await;
            let second = submit(&state, &session, "看看就行").await;
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            stop(&first).await;
            wait_until_idle(&state, &session).await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let held = state.db.get_session(session.id.clone()).await.unwrap().unwrap().queue_held;
            let expected = if held { TurnStatus::Queued } else { TurnStatus::Completed };
            assert_eq!(status(&second).await, expected, "stopped after {delay} ms");
            // 停完再发，一定能接着做
            let next = submit(&state, &session, "看看就行").await;
            wait_until_idle(&state, &session).await;
            assert_eq!([status(&second).await, status(&next).await], [TurnStatus::Completed; 2]);
        }

        // 晚到的「停止」不影响后面那一轮，也不会把它后面的停住
        let done = submit(&state, &session, "看看就行").await;
        wait_until_idle(&state, &session).await;
        let running = submit(&state, &session, "说到一半").await;
        wait_for_event(&state, "一半\",\"offset").await;
        stop(&done).await;
        assert_eq!(status(&running).await, TurnStatus::Running);
        assert!(!state.db.get_session(session.id.clone()).await.unwrap().unwrap().queue_held);
        stop(&running).await;
        wait_until_idle(&state, &session).await;
        // 后面没有排队的，就没有什么是停住的
        assert!(!state.db.get_session(session.id.clone()).await.unwrap().unwrap().queue_held);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_missing_project_folder_is_named_as_the_reason() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let folder = base.join("project");
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &folder).await;
        let turn = submit(&state, &session, "a.txt=1").await;
        wait_until_idle(&state, &session).await;
        let (turns, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(turns[0].status, TurnStatus::Failed);
        let (said, _) = texts(&items, &turn);
        assert!(said[0].starts_with(&format!("找不到工作目录 {}", folder.display())), "{said:?}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_task_without_a_project_works_in_a_folder_of_its_own() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        // 有人把整个主目录放进了 Git，数据目录就在那里面
        let home = new_repo(&base);
        std::fs::write(home.join("private.txt"), "1\n").unwrap();
        let state = start_daemon(&home);
        let (task, other) = (new_session_in(&state, None).await, new_session_in(&state, None).await);
        let folder = task.own_folder(&home);
        let read = |task: &Session| std::fs::read_to_string(task.own_folder(&home).join("a.txt")).unwrap();
        let diff = async |scope: DiffScope| {
            let diff = RpcMethod::GetSessionDiff { session_id: task.id.clone(), scope };
            let RpcResponseData::SessionDiff { files, summary } = call(&state, diff).await else { panic!() };
            (files.into_iter().map(|file| file.path).collect::<Vec<_>>(), summary)
        };

        // 各写各的，互不影响
        submit(&state, &task, "a.txt=1").await;
        submit(&state, &other, "a.txt=2").await;
        wait_until_idle(&state, &task).await;
        wait_until_idle(&state, &other).await;
        assert_eq!((read(&task), read(&other)), ("1\n".into(), "2\n".into()));
        // 外面那个仓库和任务没有关系：不去存它的快照，也不把它的改动算进来
        let (turns, _) = state.db.get_session_timeline(task.id.clone()).await.unwrap();
        assert_eq!((turns[0].status, &turns[0].checkpoint_ref), (TurnStatus::Completed, &None));
        for scope in [DiffScope::Uncommitted, DiffScope::Branch, DiffScope::LastTurn] {
            assert_eq!(diff(scope).await, (vec![], agent_protocol::DIFF_NOT_A_REPO.into()));
        }

        // 它自己的文件夹成了仓库，就和别的仓库一样看改动、回退
        let init = std::process::Command::new("git").arg("-C").arg(&folder).args(["init", "-q"]).status();
        assert!(init.unwrap().success());
        let edit = submit(&state, &task, "a.txt=3").await;
        wait_until_idle(&state, &task).await;
        assert_eq!(diff(DiffScope::LastTurn).await.0, ["a.txt"]);
        // 后来又把这个文件夹打开成了项目，那边有任务在跑，要先提醒
        let opened = new_session(&state, &folder).await;
        let busy = submit(&state, &opened, "说到一半").await;
        wait_for_event(&state, "一半\",\"offset").await;
        let rewind = || {
            let (session_id, turn_id) = (task.id.clone(), edit.id.clone());
            dispatch(state.clone(), RpcMethod::RewindToTurn { session_id, turn_id, despite_others: false })
        };
        let RpcResult::Err { error } = rewind().await else { panic!("rewound") };
        assert!(error.message.contains("「说到一半」"), "{}", error.message);
        assert!(state.runner.stop_turn(&opened.id, &busy.id).await);
        wait_until_idle(&state, &opened).await;
        assert!(matches!(rewind().await, RpcResult::Ok { .. }));
        assert_eq!((read(&task), read(&other)), ("1\n".into(), "2\n".into()));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_message_the_agent_never_saw_is_not_counted_as_run() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let before = start_daemon(&base);
        let session = new_session(&before, &base).await;
        // 轮到它了，检查点还没存好，后台就退出了
        let turn = Turn {
            id: TurnId::new(),
            session_id: session.id.clone(),
            user_prompt: "刚要开始".into(),
            attachments: vec![],
            checkpoint_ref: None,
            provider_session_id: None,
            status: TurnStatus::Queued,
            created_at_ms: now_ms(),
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        };
        before.db.insert_turn(turn.clone()).await.unwrap();
        before.db.leave_queue(turn.id.clone(), TurnStatus::Running, None).await.unwrap().unwrap();

        // 再重启一次，结论也不能变
        for closed in [1, 0] {
            let after = start_daemon(&base);
            assert_eq!(after.runner.close_unfinished().await.unwrap(), closed);
            let (turns, items) = after.db.get_session_timeline(session.id.clone()).await.unwrap();
            assert_eq!(turns[0].status, TurnStatus::Cancelled);
            assert_eq!(texts(&items, &turn), (vec!["没有执行".into()], false));
            // 回退到它时，文件和记忆都以后面真正执行过的为准
            assert!(after.db.first_start_from(&turn).await.unwrap().is_none());
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn after_a_rewind_the_agent_only_remembers_what_is_left() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        std::fs::create_dir_all(&base).unwrap();
        let state = start_daemon(&base);
        let session = new_session(&state, &base).await;
        // 前两条是连着发的：第二条提交时，第一条还没建好 Agent 的会话
        let first = submit(&state, &session, "一").await;
        let second = submit(&state, &session, "二").await;
        assert_eq!(second.provider_session_id, None);
        wait_until_idle(&state, &session).await;
        submit(&state, &session, "三").await;
        wait_until_idle(&state, &session).await;

        let agent_session = || async {
            state.db.get_session(session.id.clone()).await.unwrap().unwrap().provider_session_id
        };
        let rewind = |turn: &Turn| {
            let method = RpcMethod::RewindToTurn {
                session_id: session.id.clone(),
                turn_id: turn.id.clone(),
                despite_others: false,
            };
            async {
                let RpcResponseData::Timeline { turns, agent_memory, .. } = call(&state, method).await
                else {
                    panic!()
                };
                (turns.len(), agent_memory)
            }
        };
        let recall = || async {
            let turn = submit(&state, &session, "记得什么").await;
            wait_until_idle(&state, &session).await;
            let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
            (turn.clone(), texts(&items, &turn).0.concat())
        };

        // 回到第二条之前：只记得第一条。换了一个会话，原来那个还完整地留着
        let original = agent_session().await.unwrap();
        assert_eq!(rewind(&second).await, (1, AgentMemory::InSync));
        let copy = agent_session().await.unwrap();
        assert_ne!(copy, original);
        assert_eq!(recall().await.1, "一");
        let log = |id: &str| std::fs::read_to_string(base.join(format!("agent/{id}.jsonl"))).unwrap();
        assert_eq!(log(&original).lines().count(), 3);

        // 在新会话里接着聊，再回退一次也一样
        let (asked_again, heard) = recall().await;
        assert_eq!(heard, "一、记得什么");
        assert_eq!(rewind(&asked_again).await, (2, AgentMemory::InSync));
        let (third, heard) = recall().await;
        assert_eq!(heard, "一、记得什么");

        // 会话记录读不了：没法让它忘掉，如实说，会话保持原样
        let log_path = |id: &str| base.join(format!("agent/{id}.jsonl"));
        let current = agent_session().await.unwrap();
        let content = log(&current);
        std::fs::remove_file(log_path(&current)).unwrap();
        std::fs::create_dir(log_path(&current)).unwrap();
        assert_eq!(rewind(&third).await, (2, AgentMemory::StillRemembers));
        assert_eq!(agent_session().await.as_ref(), Some(&current));
        std::fs::remove_dir(log_path(&current)).unwrap();
        std::fs::write(log_path(&current), content).unwrap();

        // 第二条之后的一轮记的是 `copy`，它被 CLI 清理掉了，但现在的会话是从它另存的，开头一样
        let turns = state.db.get_session_timeline(session.id.clone()).await.unwrap().0;
        assert_eq!(state.db.first_start_from(&turns[1]).await.unwrap().unwrap().provider_session_id, Some(copy.clone()));
        std::fs::remove_file(log_path(&copy)).unwrap();
        assert_eq!(rewind(&turns[1]).await, (1, AgentMemory::InSync));
        assert_eq!(recall().await.1, "一");

        // 一份记录都不剩：CLI 接着用不了那个会话，从新的开始，剩下的它也不记得了
        let (last, _) = recall().await;
        std::fs::remove_dir_all(base.join("agent")).unwrap();
        assert_eq!(rewind(&last).await, (2, AgentMemory::Forgotten));
        assert_eq!(agent_session().await, None);
        assert_eq!(recall().await.1, "");

        // 回到最开头：没有要记得的，从新会话开始
        assert_eq!(rewind(&first).await, (0, AgentMemory::InSync));
        assert_eq!(agent_session().await, None);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn rewinding_to_a_message_that_never_ran_keeps_the_whole_turn_before_it() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let init = std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).status();
        assert!(init.unwrap().success());
        let state = start_daemon(&base);
        let session = new_session(&state, &repo).await;
        let agent_session = || async {
            state.db.get_session(session.id.clone()).await.unwrap().unwrap().provider_session_id
        };
        let rewind = |turn: &Turn| {
            let method = RpcMethod::RewindToTurn {
                session_id: session.id.clone(),
                turn_id: turn.id.clone(),
                despite_others: false,
            };
            async { call(&state, method).await }
        };
        // 第一条做到一半时排进第二条，没轮到它就取消了，然后第一条也停下。返回第二条
        let run_one_skip_one = || async {
            let running = submit(&state, &session, "说到一半").await;
            let skipped = submit(&state, &session, "没轮到").await;
            loop {
                let (_, items) = state.db.get_session_timeline(session.id.clone()).await.unwrap();
                if !texts(&items, &running).0.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            for turn in [&skipped, &running] {
                let method = RpcMethod::CancelTurn {
                    session_id: session.id.clone(),
                    turn_id: turn.id.clone(),
                };
                call(&state, method).await;
            }
            wait_until_idle(&state, &session).await;
            skipped
        };

        let skipped = run_one_skip_one().await;
        // CLI 比 daemon 晚一步才写完第一条的结尾
        let id = agent_session().await.unwrap();
        let log = base.join(format!("agent/{id}.jsonl"));
        let ending = serde_json::json!({
            "timestamp": jiff::Timestamp::now().to_string(), "sessionId": id, "heard": "第一条的结尾",
        });
        let whole = std::fs::read_to_string(&log).unwrap() + &format!("{ending}\n");
        std::fs::write(&log, &whole).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        // 后面又做了一条：从真正执行过的那条开始忘，第一条的结尾还在；它改的文件也一起恢复
        submit(&state, &session, "third.txt=3").await;
        wait_until_idle(&state, &session).await;
        assert!(repo.join("third.txt").exists());
        let RpcResponseData::Timeline { backup_ref, .. } = rewind(&skipped).await else { panic!() };
        assert!(backup_ref.is_some() && !repo.join("third.txt").exists());
        let copy = agent_session().await.unwrap();
        assert_ne!(copy, id);
        let kept = std::fs::read_to_string(base.join(format!("agent/{copy}.jsonl"))).unwrap();
        assert_eq!(kept.replace(&copy, &id), whole);

        // 去掉的都没执行过：没有要忘的，会话不变
        let skipped = run_one_skip_one().await;
        rewind(&skipped).await;
        assert_eq!(agent_session().await, Some(copy));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn every_turn_remembers_what_it_changed() {
        let base = std::env::temp_dir().join(format!("orch-runner-{}", TurnId::new().as_str()));
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output();
            assert!(out.unwrap().status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        std::fs::write(repo.join("说明.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "init"]);
        // 没提交、也不是 Agent 改的文件，不该算到任何一轮头上
        std::fs::write(repo.join("mine.txt"), "mine\n").unwrap();

        let state = start_daemon(&base);
        let db = state.db.clone();
        let session = new_session(&state, &repo).await;

        // 一次排上四轮，让它们接着跑
        for prompt in ["说明.txt=two\nnew.txt=1", "说明.txt=three", "看看就行", "half.txt=1\n失败"] {
            submit(&state, &session, prompt).await;
        }
        wait_until_idle(&state, &session).await;

        let (turns, items) = db.get_session_timeline(session.id.clone()).await.unwrap();
        let recorded: Vec<_> = turns
            .iter()
            .map(|turn| {
                let files = turn.changes.as_ref().map(|changes| {
                    assert_eq!(changes.file_count, changes.files.len());
                    changes
                        .files
                        .iter()
                        .map(|f| (f.path.as_str(), f.additions, f.deletions))
                        .collect::<Vec<_>>()
                });
                (turn.status, files)
            })
            .collect();
        assert_eq!(
            recorded,
            [
                (TurnStatus::Completed, Some(vec![("new.txt", 1, 0), ("说明.txt", 1, 1)])),
                (TurnStatus::Completed, Some(vec![("说明.txt", 1, 1)])),
                (TurnStatus::Completed, None),
                (TurnStatus::Failed, Some(vec![("half.txt", 1, 0)])),
            ]
        );
        assert!(items.iter().any(|item| matches!(
            item.payload,
            TimelineItemPayload::Thinking { is_streaming: false, duration_ms: Some(20..), .. }
        )));

        // 后面几轮又改过同一个文件，仍然看得到第一轮当时的改动
        let diff = |turn: &Turn| RpcMethod::GetSessionDiff {
            session_id: session.id.clone(),
            scope: DiffScope::Turn(turn.id.clone()),
        };
        let RpcResponseData::SessionDiff { files, .. } = call(&state, diff(&turns[0])).await else {
            panic!()
        };
        let lines: Vec<_> = files[1].lines.iter().map(|line| line.content.as_str()).collect();
        assert_eq!(&lines[1..], ["-one", "+two"]);

        // 快照被清掉后不报错，只说没有可比的
        let end_ref = format!("refs/agent-orch/turns/{}", turns[0].id.as_str());
        run(&["update-ref", "-d", &end_ref]);
        let RpcResponseData::SessionDiff { files, summary } = call(&state, diff(&turns[0])).await
        else {
            panic!()
        };
        assert!(files.is_empty() && summary == DIFF_NO_CHECKPOINT);

        std::fs::remove_dir_all(&base).unwrap();
    }
}
