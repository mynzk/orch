use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_protocol::{
    ApprovalDecision, ApprovalId, CommandInfo, ItemId, ProviderId, ProviderInfo, ServerEvent, SessionId,
    SessionStatus, TimelineItem, TimelineItemPayload, Turn, TurnId, TurnStatus,
};
use anyhow::{bail, Result};
use tokio::sync::{oneshot, watch, Mutex};
use tracing::warn;

use crate::adapters::claude::ClaudeCodeAdapter;
use crate::adapters::codex::CodexAdapter;
use crate::adapters::{AdapterContext, AgentAdapter, TurnEmitter};
use crate::bus::EventBus;
use crate::db::{now_ms, Database};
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
    pub tx: oneshot::Sender<ApprovalDecision>,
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

    pub async fn resolve(
        &self,
        id: &ApprovalId,
        decision: ApprovalDecision,
    ) -> Option<PendingApproval> {
        let entry = self.pending.lock().await.remove(id)?;
        if decision == ApprovalDecision::AllowSession {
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

    /// 恢复被审批挂起的 Turn（由 handler::ResolveApproval 调用）
    pub async fn resolve_approval(
        &self,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<()> {
        if decision == ApprovalDecision::Pending {
            bail!("cannot resolve approval with pending decision");
        }

        let Some(entry) = self.approvals.resolve(&approval_id, decision).await else {
            bail!("approval request not found or already resolved");
        };

        let updated_payload = TimelineItemPayload::ApprovalRequest {
            approval_id,
            tool_name: entry.tool_name,
            description: entry.description,
            decision,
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

        // 唤醒挂起在 oneshot 上的 Adapter 任务
        let _ = entry.tx.send(decision);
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

            self.execute_single_turn(next_turn).await;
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

    async fn execute_single_turn(&self, turn: Turn) {
        let session_id = turn.session_id.clone();
        let turn_id = turn.id.clone();

        let Ok(Some(session)) = self.db.get_session(session_id.clone()).await else {
            return;
        };
        let Ok(Some(project)) = self.db.get_project(session.project_id.clone()).await else {
            return;
        };

        let workdir = session
            .worktree_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&project.root_path));

        // 1. Pre-turn Git Checkpoint
        let checkpoint = git::create_checkpoint(&workdir, turn_id.as_str()).await.ok().flatten();
        if let Some(cp_ref) = checkpoint.clone() {
            let _ = self
                .db
                .update_turn_checkpoint(turn_id.clone(), cp_ref)
                .await;
        }

        // 2. 标记 Session & Turn 为 Running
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
        if let Ok(Some(running_turn)) = self
            .db
            .update_turn_status(turn_id.clone(), TurnStatus::Running, None)
            .await
        {
            let _ = self
                .bus
                .emit(ServerEvent::TurnUpdated { turn: running_turn })
                .await;
        }

        // 3. 注册取消通道并调度对应 Adapter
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

        let run_res = if let Some(adapter) = self.adapters.get(&session.provider_id) {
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
    }
}

#[cfg(test)]
mod tests {
    use agent_protocol::{
        DiffScope, Project, ProjectId, RpcMethod, RpcResponseData, RpcResult, Session, SubmitMode,
        DIFF_NO_CHECKPOINT,
    };
    use async_trait::async_trait;

    use super::*;
    use crate::handler::{dispatch, AppState};

    /// 不调用任何模型：按指令的字面意思改工作目录里的文件
    struct FakeAgent;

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
            let thinking = emitter.start_thinking(String::new(), true).await?;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            emitter
                .finalize_text_item(&thinking, agent_protocol::DeltaField::ThinkingText)
                .await?;
            for line in ctx.prompt.lines() {
                match line.split_once('=') {
                    Some((file, text)) => std::fs::write(ctx.workdir.join(file), format!("{text}\n"))?,
                    None if line == "失败" => bail!("boom"),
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
        adapters.insert(ProviderId::ClaudeCode, Arc::new(FakeAgent));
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
        let running = submit(&before, &session, "说到一半").await;
        let queued = submit(&before, &session, "never.txt=1").await;
        wait_for_event(&before, "\"delta\":\"一半\"").await;
        let (_, old_items) = before.db.get_session_timeline(session.id.clone()).await.unwrap();
        assert_eq!(texts(&old_items, &running), (vec![String::new()], true));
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
        // 已经输出的半句话还在
        assert_eq!(texts(&items, &running), (vec!["说到一半".into(), "已中断".into()], false));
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
