use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_protocol::{
    AgentMemory, ApprovalDecision, ApprovalId, CommandInfo, ItemId, ProviderId, ProviderInfo, Question, ServerEvent,
    Session, SessionId, SessionStatus, TimelineItem, TimelineItemPayload, Turn, TurnId, TurnStatus,
};
use anyhow::{bail, Context, Result};
use tokio::sync::{oneshot, watch, Mutex};
use tracing::warn;

use crate::adapters::claude::ClaudeCodeAdapter;
use crate::adapters::codex::CodexAdapter;
use crate::adapters::session_log::Kept;
use crate::adapters::{AdapterContext, AgentAdapter, TurnEmitter};
use crate::bus::EventBus;
use crate::db::{now_ms, Database, TurnStart};
use crate::git;

struct ActiveTurnHandle {
    turn_id: TurnId,
    emitter: TurnEmitter,
    cancel_tx: watch::Sender<bool>,
}

pub struct PendingApproval {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub item_id: ItemId,
    pub tool_name: String,
    pub description: String,
    /// 不为空时是 Agent 在提问，等的是回答而不是许可
    pub questions: Vec<Question>,
    pub tx: oneshot::Sender<Resolution>,
}

/// 用户的决定
#[derive(Debug, Clone)]
pub struct Resolution {
    pub decision: ApprovalDecision,
    /// Agent 提问时：同样的问题，填上了回答
    pub questions: Vec<Question>,
}

/// 审批挂起与会话级白名单管理中心
#[derive(Clone, Default)]
pub struct ApprovalBroker {
    pending: Arc<Mutex<HashMap<ApprovalId, PendingApproval>>>,
    session_allows: Arc<Mutex<HashSet<(SessionId, String)>>>,
}

impl ApprovalBroker {
    pub async fn is_session_allowed(&self, session_id: &SessionId, tool_name: &str) -> bool {
        self.session_allows
            .lock()
            .await
            .contains(&(session_id.clone(), tool_name.to_string()))
    }

    pub async fn register(&self, id: ApprovalId, entry: PendingApproval) {
        self.pending.lock().await.insert(id, entry);
    }

    pub async fn remove(&self, id: &ApprovalId) {
        self.pending.lock().await.remove(id);
    }

    /// 这个任务是不是还有别的操作在等用户确认
    async fn is_waiting(&self, session_id: &SessionId) -> bool {
        self.pending.lock().await.values().any(|entry| &entry.session_id == session_id)
    }

    pub async fn resolve(
        &self,
        id: &ApprovalId,
        decision: ApprovalDecision,
    ) -> Option<PendingApproval> {
        let entry = self.pending.lock().await.remove(id)?;
        // 每次问的都不一样，回答过一次不等于以后都不用问
        if decision == ApprovalDecision::AllowSession && entry.questions.is_empty() {
            self.session_allows
                .lock()
                .await
                .insert((entry.session_id.clone(), entry.tool_name.clone()));
        }
        Some(entry)
    }
}

#[derive(Clone)]
pub struct TurnRunner {
    db: Database,
    bus: EventBus,
    adapters: Arc<HashMap<ProviderId, Arc<dyn AgentAdapter>>>,
    active_turns: Arc<Mutex<HashMap<SessionId, ActiveTurnHandle>>>,
    running_sessions: Arc<Mutex<HashSet<SessionId>>>,
    pub approvals: ApprovalBroker,
}

impl TurnRunner {
    pub fn new(db: Database, bus: EventBus) -> Self {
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
            adapters: Arc::new(adapters),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            running_sessions: Arc::new(Mutex::new(HashSet::new())),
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
        let mut out =
            futures_util::future::join_all(self.adapters.values().map(|a| a.discover())).await;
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

    pub async fn is_session_busy(&self, session_id: &SessionId) -> bool {
        self.running_sessions.lock().await.contains(session_id)
    }

    /// 取消当前正在运行的 Turn（供 CancelTurn 与 SteerInterrupt 调用）
    pub async fn cancel_active_turn(
        &self,
        session_id: &SessionId,
        target_turn: Option<&TurnId>,
    ) -> bool {
        let guard = self.active_turns.lock().await;
        if let Some(handle) = guard.get(session_id) {
            if target_turn.is_none() || target_turn == Some(&handle.turn_id) {
                let _ = handle.cancel_tx.send(true);
                return true;
            }
        }
        false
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
        decision: ApprovalDecision,
        answers: Vec<String>,
    ) -> Result<()> {
        if decision == ApprovalDecision::Pending {
            bail!("cannot resolve approval with pending decision");
        }

        let Some(entry) = self.approvals.resolve(&approval_id, decision).await else {
            bail!("approval request not found or already resolved");
        };

        let mut questions = entry.questions;
        for (question, answer) in questions.iter_mut().zip(answers) {
            let answer = answer.trim();
            question.answer = (!answer.is_empty()).then(|| answer.to_string());
        }
        let updated_payload = TimelineItemPayload::ApprovalRequest {
            approval_id,
            tool_name: entry.tool_name,
            description: entry.description,
            decision,
            questions: questions.clone(),
        };
        self.db
            .update_timeline_payload(entry.item_id.clone(), updated_payload.clone())
            .await?;

        let updated_item = TimelineItem {
            id: entry.item_id,
            session_id: entry.session_id.clone(),
            turn_id: entry.turn_id.clone(),
            payload: updated_payload,
            created_at_ms: now_ms(),
        };
        let _ = self
            .bus
            .emit(ServerEvent::TimelineItemUpdated { item: updated_item })
            .await;

        // 子 Agent 可能同时在等好几个，都答完了才算接着运行
        if !self.approvals.is_waiting(&entry.session_id).await {
            if let Ok(Some(sess)) = self
                .db
                .update_session_status(entry.session_id, SessionStatus::Running)
                .await
            {
                let _ = self
                    .bus
                    .emit(ServerEvent::SessionUpdated { session: sess })
                    .await;
            }
            if let Ok(Some(turn)) = self
                .db
                .update_turn_status(entry.turn_id, TurnStatus::Running, None)
                .await
            {
                let _ = self.bus.emit(ServerEvent::TurnUpdated { turn }).await;
            }
        }

        // 唤醒挂起在 oneshot 上的 Adapter 任务
        let _ = entry.tx.send(Resolution { decision, questions });
        Ok(())
    }

    /// 若该 Session 当前无运行循环，则拉起后台调度循环消费所有 Queued Turns
    pub async fn ensure_scheduled(&self, session_id: SessionId) {
        {
            let mut running = self.running_sessions.lock().await;
            if !running.insert(session_id.clone()) {
                return;
            }
        }

        let runner = self.clone();
        tokio::spawn(async move {
            runner.run_session_loop(session_id).await;
        });
    }

    async fn run_session_loop(&self, session_id: SessionId) {
        loop {
            let next_turn = match self.db.next_queued_turn(session_id.clone()).await {
                Ok(Some(t)) => t,
                _ => break,
            };

            // 没能开始的那一轮还在队列里，接着循环只会不停地重试；等用户下次发消息时再说
            let turn_id = next_turn.id.clone();
            if let Err(e) = self.execute_single_turn(next_turn).await {
                warn!("could not start turn {}: {e:#}", turn_id.as_str());
                break;
            }
        }

        self.running_sessions.lock().await.remove(&session_id);
        if let Ok(Some(idle_session)) = self
            .db
            .update_session_status(session_id, SessionStatus::Idle)
            .await
        {
            let _ = self
                .bus
                .emit(ServerEvent::SessionUpdated {
                    session: idle_session,
                })
                .await;
        }
    }

    /// 执行一轮。Agent 出错算这一轮失败，已经记进库里；返回错误只表示没能开始
    async fn execute_single_turn(&self, turn: Turn) -> Result<()> {
        let session_id = turn.session_id.clone();
        let turn_id = turn.id.clone();

        let session = self.db.get_session(session_id.clone()).await?.context("session not found")?;
        let project =
            self.db.get_project(session.project_id.clone()).await?.context("project not found")?;

        let workdir = session
            .worktree_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&project.root_path));

        // 1. 先注册取消通道，再把这一轮从队列里领走：领走之后，用户随时都能停下它
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let emitter = TurnEmitter::new(
            self.db.clone(),
            self.bus.clone(),
            self.approvals.clone(),
            session_id.clone(),
            turn_id.clone(),
        );
        self.active_turns.lock().await.insert(
            session_id.clone(),
            ActiveTurnHandle {
                turn_id: turn_id.clone(),
                emitter: emitter.clone(),
                cancel_tx,
            },
        );
        let claimed = self.db.leave_queue(turn_id.clone(), TurnStatus::Running, None).await;
        let Ok(Some(running_turn)) = claimed else {
            self.active_turns.lock().await.remove(&session_id);
            // 没有出错的话，就是刚要开始时被取消了
            return claimed.map(|_| ());
        };

        // 2. 告诉客户端 Session & Turn 开始运行
        if let Ok(Some(running_sess)) = self
            .db
            .update_session_status(session_id.clone(), SessionStatus::Running)
            .await
        {
            let _ = self
                .bus
                .emit(ServerEvent::SessionUpdated {
                    session: running_sess,
                })
                .await;
        }
        let _ = self.bus.emit(ServerEvent::TurnUpdated { turn: running_turn }).await;

        // 3. Pre-turn Git Checkpoint，然后调度对应 Adapter
        let checkpoint = git::create_checkpoint(&workdir, turn_id.as_str()).await.ok().flatten();
        let _ = self
            .db
            .update_turn_start(turn_id.clone(), checkpoint.clone(), session.provider_session_id.clone())
            .await;

        let run_res = if *cancel_rx.borrow() {
            Err(anyhow::anyhow!("cancelled before the agent started"))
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
            adapter.run_turn(ctx, emitter.clone(), cancel_rx.clone()).await
        } else {
            Err(anyhow::anyhow!("这个任务使用的 Agent 已不受支持，请新建一个任务"))
        };

        // 先存下来再移出，中间不会有既不在内存、也还没进库的时候
        emitter.finalize_open_text().await;
        self.active_turns.lock().await.remove(&session_id);

        let final_status = match run_res {
            Ok(()) => TurnStatus::Completed,
            Err(e) => {
                if *cancel_rx.borrow() {
                    TurnStatus::Cancelled
                } else {
                    warn!("turn {} failed: {e:#}", turn_id.as_str());
                    let _ = emitter.emit_notice("error", format!("{e:#}")).await;
                    TurnStatus::Failed
                }
            }
        };

        // 统计改动要花一点时间，不算进这一轮的用时
        let finished_at_ms = now_ms();
        if let Some(checkpoint) = &checkpoint {
            match git::finish_turn(&workdir, checkpoint, turn_id.as_str()).await {
                Ok(Some(changes)) => {
                    let _ = self.db.update_turn_changes(turn_id.clone(), changes).await;
                }
                Ok(None) => {}
                // 只是少了改动统计，不影响这一轮的结果
                Err(e) => warn!("could not record what turn {} changed: {e:#}", turn_id.as_str()),
            }
        }

        if let Ok(Some(done_turn)) = self
            .db
            .update_turn_status(turn_id, final_status, Some(finished_at_ms))
            .await
        {
            let _ = self
                .bus
                .emit(ServerEvent::TurnUpdated { turn: done_turn })
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use agent_protocol::{
        DiffScope, Project, ProjectId, RpcMethod, RpcResponseData, RpcResult, Session, SubmitMode,
        DIFF_NO_CHECKPOINT, QUESTION_TOOL,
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
        ) -> Result<()> {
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
                        let ask = |tool: &'static str| emitter.request_approval(tool, "", cancel.clone());
                        let (a, b) = tokio::join!(ask("Bash"), ask("Write"));
                        let text = format!("{:?} {:?}", a?, b?);
                        emitter.start_assistant_text(text, false).await?;
                    }
                    None if line == "提问" => {
                        let question = |text: &str| Question { question: text.into(), ..Default::default() };
                        let asked = vec![question("用哪个？"), question("还要什么？")];
                        let answered = emitter.ask_questions(QUESTION_TOOL, asked, cancel.clone()).await?;
                        let answers: Vec<_> = answered.iter().map(|q| q.answer.as_deref().unwrap_or("没答")).collect();
                        emitter.start_assistant_text(answers.join("、"), false).await?;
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
            Ok(())
        }

        fn session_log(&self, id: &str) -> Option<SessionLog> {
            let path = self.log(id);
            path.exists().then_some(SessionLog { path, id_keys: &["sessionId"] })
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
            ..TurnRunner::new(db.clone(), bus.clone())
        };
        Arc::new(AppState {
            daemon_id: "test".into(),
            build: None,
            auth_token: "test".into(),
            data_dir: base.to_path_buf(),
            runner,
            db,
            bus,
        })
    }

    async fn new_session(state: &Arc<AppState>, dir: &Path) -> Session {
        let project = Project {
            id: ProjectId::new(),
            name: "repo".into(),
            root_path: dir.to_string_lossy().into(),
            created_at_ms: 1,
        };
        state.db.insert_project(project.clone()).await.unwrap();
        let create = RpcMethod::CreateSession {
            project_id: project.id,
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
        let submit = RpcMethod::SubmitTurn {
            session_id: session.id.clone(),
            prompt: prompt.into(),
            attachments: vec![],
            mode: SubmitMode::NormalOrQueue,
        };
        // 轮次的先后按提交的毫秒数认，连着提交的几条不能落在同一毫秒里
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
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

        assert!(state.runner.cancel_active_turn(&session.id, Some(&turn.id)).await);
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
            call(&state, RpcMethod::ResolveApproval { approval_id: id.clone(), decision, answers: vec![] })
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
            call(&state, RpcMethod::ResolveApproval { approval_id, decision, answers }).await;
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
        assert!(base.join("wanted.txt").exists() && !base.join("unwanted.txt").exists());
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
