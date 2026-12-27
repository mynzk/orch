use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! define_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }
    };
}

define_id!(ProjectId);
define_id!(SessionId);
define_id!(TurnId);
define_id!(ItemId);
define_id!(ApprovalId);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    ClaudeCode,
    Codex,
    OpenCode,
    Cursor,
    Mock,
    Custom(String),
}

/// 某个模型支持的一档推理强度，id 原样传回给 Agent CLI
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEffortInfo {
    pub id: String,
    #[serde(default)]
    pub description: String,
}

/// Agent CLI 实际报告的一个可选模型
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// 传给 CLI 的模型标识
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    /// 为空表示该模型不支持调节推理强度
    #[serde(default)]
    pub reasoning_efforts: Vec<ReasoningEffortInfo>,
    /// 不指定强度时 CLI 采用的档位；CLI 没有报告时为 None
    #[serde(default)]
    pub default_reasoning_effort: Option<String>,
    #[serde(default)]
    pub is_default: bool,
}

/// Provider 自己定义的一种访问（权限）模式，id 是该 CLI 的原生取值
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessModeInfo {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub id: ProviderId,
    pub display_name: String,
    pub available: bool,
    pub binary_path: Option<String>,
    pub models: Vec<ModelInfo>,
    pub access_modes: Vec<AccessModeInfo>,
    /// 新建任务时预选的访问模式
    pub default_access_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub root_path: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    #[default]
    Idle,
    Running,
    WaitingApproval,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub project_id: ProjectId,
    pub title: String,
    pub provider_id: ProviderId,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: String,
    /// 所属 Provider 的访问模式 id，取值见 `ProviderInfo::access_modes`
    pub access_mode: String,
    pub worktree_path: Option<String>,
    pub provider_session_id: Option<String>,
    pub status: SessionStatus,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Queued,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub session_id: SessionId,
    pub user_prompt: String,
    /// 随本轮指令一起发送的图片附件（daemon 所在机器上的绝对路径）
    #[serde(default)]
    pub attachments: Vec<String>,
    pub checkpoint_ref: Option<String>,
    #[serde(default)]
    pub provider_session_id: Option<String>,
    pub status: TurnStatus,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Pending,
    AllowOnce,
    AllowSession,
    Deny,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineItemPayload {
    UserMessage {
        text: String,
        attachments: Vec<String>,
    },
    Thinking {
        text: String,
        is_streaming: bool,
    },
    AssistantText {
        text: String,
        is_streaming: bool,
    },
    ToolCall {
        call_id: String,
        tool_name: String,
        input: serde_json::Value,
        status: ToolStatus,
        output: Option<String>,
    },
    ApprovalRequest {
        approval_id: ApprovalId,
        tool_name: String,
        description: String,
        decision: ApprovalDecision,
    },
    SystemNotice {
        level: String,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineItem {
    pub id: ItemId,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub payload: TimelineItemPayload,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Deleted,
    Header,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub content: String,
}

/// 查看改动时拿什么做对比
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    /// 相对最近一次提交：所有还没提交的改动
    #[default]
    Uncommitted,
    /// 相对主分支：这个分支上已提交和未提交的全部改动
    Branch,
    /// 相对最近一轮对话开始时的检查点
    LastTurn,
}

/// 取改动时，项目目录不是 Git 仓库的摘要
pub const DIFF_NOT_A_REPO: &str = "not a git repository";
/// 取「上一轮改动」时，任务还没有可对比的检查点的摘要
pub const DIFF_NO_CHECKPOINT: &str = "no checkpoint";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub status: String,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
    /// 二进制文件：只知道它变了，没有可显示的内容
    #[serde(default)]
    pub binary: bool,
    /// 内容太多，`lines` 只带了开头一部分（增删行数仍是完整统计）
    #[serde(default)]
    pub truncated: bool,
}