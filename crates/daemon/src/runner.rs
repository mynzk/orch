use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use agent_protocol::{
    ApprovalDecision, ApprovalId, ItemId, ProviderId, ProviderInfo, ServerEvent, SessionId,
    SessionStatus, TimelineItem, TimelineItemPayload, Turn, TurnId, TurnStatus,
};
use anyhow::{bail, Result};
use tokio::sync::{oneshot, watch, Mutex};
use tracing::warn;

use crate::adapters::claude::ClaudeCodeAdapter;
use crate::adapters::codex::CodexAdapter;
use crate::adapters::mock::MockAdapter;
use crate::adapters::{AdapterContext, AgentAdapter, TurnEmitter};
use crate::bus::EventBus;
use crate::db::{now_ms, Database};
use crate::git;

struct ActiveTurnHandle {
    turn_id: TurnId,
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
            Arc::new(MockAdapter),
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

    pub async fn discover_providers(&self) -> Vec<ProviderInfo> {
        // 各 Provider 的探测互不依赖，并发执行；结果按固定顺序返回，真实 Agent 在前
        let mut out =
            futures_util::future::join_all(self.adapters.values().map(|a| a.discover())).await;
        out.sort_by_key(|p| match p.id {
            ProviderId::ClaudeCode => 0,
            ProviderId::Codex => 1,
            ProviderId::Mock => 3,
            _ => 2,
        });
        out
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
        if let Ok(Some(cp_ref)) = git::create_checkpoint(&workdir, turn_id.as_str()).await {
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
        self.active_turns.lock().await.insert(
            session_id.clone(),
            ActiveTurnHandle {
                turn_id: turn_id.clone(),
                cancel_tx,
            },
        );

        let emitter = TurnEmitter::new(
            self.db.clone(),
            self.bus.clone(),
            self.approvals.clone(),
            session_id.clone(),
            turn_id.clone(),
        );

        let run_res = if let Some(adapter) = self.adapters.get(&session.provider_id) {
            let ctx = AdapterContext {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                workdir,
                prompt: turn.user_prompt.clone(),
                attachments: turn.attachments.iter().map(PathBuf::from).collect(),
                model: session.model.clone(),
                reasoning_effort: session.reasoning_effort.clone(),
                access_mode: session.access_mode.clone(),
                provider_session_id: session.provider_session_id.clone(),
            };
            adapter.run_turn(ctx, emitter.clone(), cancel_rx.clone()).await
        } else {
            Err(anyhow::anyhow!(
                "unsupported provider {:?}",
                session.provider_id
            ))
        };

        self.active_turns.lock().await.remove(&session_id);

        let final_status = match run_res {
            Ok(()) => TurnStatus::Completed,
            Err(e) => {
                if *cancel_rx.borrow() {
                    let _ = emitter.emit_notice("warn", "Turn cancelled by user").await;
                    TurnStatus::Cancelled
                } else {
                    warn!("turn {} failed: {e:#}", turn_id.as_str());
                    let _ = emitter.emit_notice("error", format!("{e:#}")).await;
                    TurnStatus::Failed
                }
            }
        };

        if let Ok(Some(done_turn)) = self
            .db
            .update_turn_status(turn_id, final_status, Some(now_ms()))
            .await
        {
            let _ = self
                .bus
                .emit(ServerEvent::TurnUpdated { turn: done_turn })
                .await;
        }
    }
}