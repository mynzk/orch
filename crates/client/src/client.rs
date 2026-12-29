use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_protocol::{
    AgentMemory, ApprovalId, ApprovalReply, CommandInfo, DiffFile, DiffScope, Project, ProjectId, ProviderId,
    ProviderInfo, RpcMethod, RpcResponseData, Session, SessionId, SubmitMode, TimelineItem, Turn,
    TurnId,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::actor::{run_actor, ActorCommand};
use crate::config::{ClientConfig, ClientError, ClientNotification, ConnectionState};

/// 回退之后任务剩下的对话，以及回退前工作区的备份
#[derive(Debug, Clone)]
pub struct Rewound {
    pub turns: Vec<Turn>,
    pub items: Vec<TimelineItem>,
    /// 回退前的文件被存成了这个 Git 引用；项目不是 Git 仓库或 daemon 是旧版本时没有
    pub backup_ref: Option<String>,
    pub agent_memory: AgentMemory,
}

#[derive(Clone)]
pub struct DaemonClient {
    cmd_tx: mpsc::Sender<ActorCommand>,
    state_rx: watch::Receiver<ConnectionState>,
    notify_tx: broadcast::Sender<ClientNotification>,
    last_seq: Arc<AtomicU64>,
}

impl DaemonClient {
    pub fn start(config: ClientConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(128);
        let (state_tx, state_rx) = watch::channel(ConnectionState::Connecting);
        let (notify_tx, _) = broadcast::channel(1024);
        let last_seq = Arc::new(AtomicU64::new(config.initial_last_seq.unwrap_or(0)));

        tokio::spawn(run_actor(
            config,
            cmd_rx,
            state_tx,
            notify_tx.clone(),
            last_seq.clone(),
        ));

        Self {
            cmd_tx,
            state_rx,
            notify_tx,
            last_seq,
        }
    }

    pub async fn connect_ready(
        config: ClientConfig,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let client = Self::start(config);
        let mut rx = client.connection_state();
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);

        loop {
            if matches!(&*rx.borrow(), ConnectionState::Connected { .. }) {
                return Ok(client);
            }
            tokio::select! {
                _ = &mut deadline => return Err(ClientError::Timeout),
                res = rx.changed() => {
                    if res.is_err() {
                        return Err(ClientError::Disconnected);
                    }
                    if let ConnectionState::Disconnected { reason } = &*rx.borrow() {
                        return Err(ClientError::Transport(reason.clone()));
                    }
                }
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ClientNotification> {
        self.notify_tx.subscribe()
    }

    pub fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.state_rx.clone()
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq.load(Ordering::Relaxed)
    }

    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.send(ActorCommand::Shutdown).await;
    }

    pub async fn request(&self, method: RpcMethod) -> Result<RpcResponseData, ClientError> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCommand::Rpc { method, resp_tx })
            .await
            .map_err(|_| ClientError::Shutdown)?;
        resp_rx.await.map_err(|_| ClientError::Disconnected)?
    }

    pub async fn discover_providers(&self) -> Result<Vec<ProviderInfo>, ClientError> {
        match self.request(RpcMethod::DiscoverProviders).await? {
            RpcResponseData::Providers { providers } => Ok(providers),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_commands(
        &self,
        provider_id: ProviderId,
        project_id: Option<ProjectId>,
        session_id: Option<SessionId>,
    ) -> Result<Vec<CommandInfo>, ClientError> {
        match self
            .request(RpcMethod::ListCommands {
                provider_id,
                project_id,
                session_id,
            })
            .await?
        {
            RpcResponseData::Commands { commands } => Ok(commands),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn create_project(
        &self,
        name: impl Into<String>,
        root_path: impl Into<String>,
    ) -> Result<Project, ClientError> {
        match self
            .request(RpcMethod::CreateProject {
                name: name.into(),
                root_path: root_path.into(),
            })
            .await?
        {
            RpcResponseData::Project { project } => Ok(project),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_projects(&self) -> Result<Vec<Project>, ClientError> {
        match self.request(RpcMethod::ListProjects).await? {
            RpcResponseData::Projects { projects } => Ok(projects),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn create_session(
        &self,
        project_id: Option<ProjectId>,
        title: Option<String>,
        provider_id: ProviderId,
        model: impl Into<String>,
        reasoning_effort: Option<String>,
        access_mode: impl Into<String>,
        use_worktree: bool,
    ) -> Result<Session, ClientError> {
        match self
            .request(RpcMethod::CreateSession {
                project_id,
                title,
                provider_id,
                model: model.into(),
                reasoning_effort,
                access_mode: access_mode.into(),
                use_worktree,
            })
            .await?
        {
            RpcResponseData::Session { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn update_session_config(
        &self,
        session_id: SessionId,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access_mode: Option<String>,
    ) -> Result<Session, ClientError> {
        match self
            .request(RpcMethod::UpdateSessionConfig {
                session_id,
                model,
                reasoning_effort,
                access_mode,
            })
            .await?
        {
            RpcResponseData::Session { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_sessions(
        &self,
        project_id: Option<ProjectId>,
    ) -> Result<Vec<Session>, ClientError> {
        match self.request(RpcMethod::ListSessions { project_id }).await? {
            RpcResponseData::Sessions { sessions } => Ok(sessions),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn get_session_timeline(
        &self,
        session_id: SessionId,
    ) -> Result<(Vec<Turn>, Vec<TimelineItem>), ClientError> {
        match self
            .request(RpcMethod::GetSessionTimeline { session_id })
            .await?
        {
            RpcResponseData::Timeline { turns, items, .. } => Ok((turns, items)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn get_session_diff(
        &self,
        session_id: SessionId,
        scope: DiffScope,
    ) -> Result<(Vec<DiffFile>, String), ClientError> {
        match self
            .request(RpcMethod::GetSessionDiff { session_id, scope })
            .await?
        {
            RpcResponseData::SessionDiff { files, summary } => Ok((files, summary)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn submit_turn(
        &self,
        session_id: SessionId,
        prompt: impl Into<String>,
        attachments: Vec<String>,
        mode: SubmitMode,
    ) -> Result<Turn, ClientError> {
        match self
            .request(RpcMethod::SubmitTurn {
                session_id,
                prompt: prompt.into(),
                attachments,
                mode,
            })
            .await?
        {
            RpcResponseData::TurnAccepted { turn } => Ok(turn),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 拿掉还在排队的一条消息；它已经开始执行时报错
    pub async fn remove_queued_turn(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
    ) -> Result<(), ClientError> {
        match self
            .request(RpcMethod::RemoveQueuedTurn {
                session_id,
                turn_id,
            })
            .await?
        {
            RpcResponseData::Empty => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 停下这一轮，排在它后面的消息也先停住
    pub async fn cancel_turn(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
    ) -> Result<(), ClientError> {
        match self
            .request(RpcMethod::CancelTurn {
                session_id,
                turn_id,
            })
            .await?
        {
            RpcResponseData::Empty => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 接着执行停住的队列
    pub async fn resume_queue(&self, session_id: SessionId) -> Result<(), ClientError> {
        match self.request(RpcMethod::ResumeQueue { session_id }).await? {
            RpcResponseData::Empty => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn rewind_to_turn(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        despite_others: bool,
    ) -> Result<Rewound, ClientError> {
        match self
            .request(RpcMethod::RewindToTurn {
                session_id,
                turn_id,
                despite_others,
            })
            .await?
        {
            RpcResponseData::Timeline {
                turns,
                items,
                backup_ref,
                agent_memory,
            } => Ok(Rewound {
                turns,
                items,
                backup_ref,
                agent_memory,
            }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn resolve_approval(
        &self,
        approval_id: ApprovalId,
        reply: ApprovalReply,
    ) -> Result<(), ClientError> {
        match self
            .request(RpcMethod::ResolveApproval { approval_id, reply })
            .await?
        {
            RpcResponseData::Empty => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 停掉 Agent 留在后台的命令，全部退出后才返回
    pub async fn stop_background(&self, session_id: SessionId) -> Result<(), ClientError> {
        match self.request(RpcMethod::StopBackground { session_id }).await? {
            RpcResponseData::Empty => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 给任务改名；空标题表示恢复成以第一个问题作为标题
    pub async fn rename_session(
        &self,
        session_id: SessionId,
        title: impl Into<String>,
    ) -> Result<Session, ClientError> {
        match self
            .request(RpcMethod::RenameSession {
                session_id,
                title: title.into(),
            })
            .await?
        {
            RpcResponseData::Session { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 移除任务及其对话记录；任务正在运行时会被拒绝
    /// 移除任务。独立 Worktree 里没提交的改动会先存成快照，返回这些快照的 Git 引用。
    pub async fn delete_session(&self, session_id: SessionId) -> Result<Vec<String>, ClientError> {
        match self
            .request(RpcMethod::DeleteSession { session_id })
            .await?
        {
            RpcResponseData::Removed { backup_refs } => Ok(backup_refs),
            // 旧版 daemon 不做备份，也就没有可报告的
            RpcResponseData::Empty => Ok(Vec::new()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 移除项目及其全部任务，返回值同 [`Self::delete_session`]
    pub async fn delete_project(&self, project_id: ProjectId) -> Result<Vec<String>, ClientError> {
        match self
            .request(RpcMethod::DeleteProject { project_id })
            .await?
        {
            RpcResponseData::Removed { backup_refs } => Ok(backup_refs),
            // 旧版 daemon 不做备份，也就没有可报告的
            RpcResponseData::Empty => Ok(Vec::new()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
}
