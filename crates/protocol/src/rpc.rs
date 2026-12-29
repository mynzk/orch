use serde::{Deserialize, Serialize};

use crate::events::EventEnvelope;
use crate::models::{
    AgentMemory, ApprovalId, ApprovalReply, CommandInfo, DiffFile, DiffScope, Project, ProjectId, ProviderId,
    ProviderInfo, Session, SessionId, TimelineItem, Turn, TurnId,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        protocol_version: u32,
        token: String,
        client_name: String,
        last_seq: Option<u64>,
    },
    Request {
        id: String,
        #[serde(flatten)]
        method: RpcMethod,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    HelloAck {
        protocol_version: u32,
        daemon_id: String,
        current_seq: u64,
        /// daemon 可执行文件的指纹（见 `binary_fingerprint`）；旧版本不带这个字段
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build: Option<String>,
        /// daemon 的进程号，供客户端在需要替换旧版本时结束它
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    Response {
        id: String,
        result: RpcResult,
    },
    Event(EventEnvelope),
    Pong,
    FatalError {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubmitMode {
    #[default]
    NormalOrQueue,
    SteerInterrupt,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum RpcMethod {
    DiscoverProviders,
    /// 某个 Agent 在某个目录里可用的指令和技能。任务优先（独立 Worktree 里可能有自己的技能），
    /// 其次是项目；都没有时只列出与目录无关的
    ListCommands {
        provider_id: ProviderId,
        project_id: Option<ProjectId>,
        session_id: Option<SessionId>,
    },
    CreateProject {
        name: String,
        root_path: String,
    },
    ListProjects,
    DeleteProject {
        project_id: ProjectId,
    },
    CreateSession {
        /// 为空表示不使用项目，这时不能要独立 Worktree
        project_id: Option<ProjectId>,
        title: Option<String>,
        provider_id: ProviderId,
        model: String,
        #[serde(default)]
        reasoning_effort: Option<String>,
        access_mode: String,
        use_worktree: bool,
    },
    UpdateSessionConfig {
        session_id: SessionId,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access_mode: Option<String>,
    },
    /// 给任务改名；`title` 为空表示恢复成以第一个问题作为标题
    RenameSession {
        session_id: SessionId,
        title: String,
    },
    /// 移除任务及其对话记录（不动项目里的文件，也不动它自己文件夹里的）
    DeleteSession {
        session_id: SessionId,
    },
    ListSessions {
        project_id: Option<ProjectId>,
    },
    GetSessionTimeline {
        session_id: SessionId,
    },
    GetSessionDiff {
        session_id: SessionId,
        #[serde(default)]
        scope: DiffScope,
    },
    SubmitTurn {
        session_id: SessionId,
        prompt: String,
        attachments: Vec<String>,
        mode: SubmitMode,
    },
    /// 停下这一轮。排在它后面的消息也先停住，等 [`Self::ResumeQueue`] 或下一次提交
    CancelTurn {
        session_id: SessionId,
        turn_id: TurnId,
    },
    /// 接着执行停住的队列
    ResumeQueue {
        session_id: SessionId,
    },
    /// 把还在排队的一条消息拿掉，不留记录。已经开始执行的会报错
    RemoveQueuedTurn {
        session_id: SessionId,
        turn_id: TurnId,
    },
    ResolveApproval {
        approval_id: ApprovalId,
        #[serde(flatten)]
        reply: ApprovalReply,
    },
    /// 停掉 Agent 留在后台的命令。任务正在执行时不起作用，那时要停止的是这一轮
    StopBackground {
        session_id: SessionId,
    },
    RewindToTurn {
        session_id: SessionId,
        turn_id: TurnId,
        /// 用户知道同一个文件夹里还有别的任务在改文件，仍然要回退。否则遇到这种情况会报错
        #[serde(default)]
        despite_others: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "ok", rename_all = "snake_case")]
pub enum RpcResult {
    Ok { data: RpcResponseData },
    Err { error: RpcError },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RpcResponseData {
    Empty,
    Providers {
        providers: Vec<ProviderInfo>,
    },
    Commands {
        commands: Vec<CommandInfo>,
    },
    Project {
        project: Project,
    },
    Projects {
        projects: Vec<Project>,
    },
    Session {
        session: Session,
    },
    Sessions {
        sessions: Vec<Session>,
    },
    Timeline {
        turns: Vec<Turn>,
        items: Vec<TimelineItem>,
        /// 仅回退时有：回退前的工作区被存成了这个 Git 引用，回退错了可以从它找回
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_ref: Option<String>,
        /// 仅回退时有意义
        #[serde(default)]
        agent_memory: AgentMemory,
    },
    SessionDiff {
        files: Vec<DiffFile>,
        summary: String,
    },
    TurnAccepted {
        turn: Turn,
    },
    /// 任务或项目已移除
    Removed {
        /// 独立 Worktree 里没提交的改动在删除前被存成了这些 Git 引用
        backup_refs: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("[{code}] {message}")]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl RpcError {
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            code: "not_found".into(),
            message: msg.into(),
        }
    }

    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: "invalid_params".into(),
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: "internal_error".into(),
            message: msg.into(),
        }
    }
}
