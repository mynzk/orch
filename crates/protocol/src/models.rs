use std::path::{Path, PathBuf};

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

/// 在输入框里打 `/` 能选到的一条指令或技能
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    /// 不带前缀的名字，用于显示和搜索
    pub name: String,
    /// 选中后写进输入框的内容，如 `/compact`、`$imagegen`
    pub insert: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// 参数的写法，如 `[auto|<tokens>]`；不带参数的为空
    #[serde(default)]
    pub argument_hint: String,
    /// Agent 自带的指令；否则是用户、项目或插件提供的技能
    #[serde(default)]
    pub builtin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// 不属于任何项目时为空，这时在它自己的文件夹里工作，见 [`Session::own_folder`]
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub provider_id: ProviderId,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: String,
    /// 所属 Provider 的访问模式 id，取值见 `ProviderInfo::access_modes`
    pub access_mode: String,
    pub worktree_path: Option<String>,
    /// 项目是仓库里的一个子文件夹时，Agent 在 Worktree 里也从这个子文件夹开始。旧任务没有，从最上层开始
    #[serde(default)]
    pub worktree_subdir: Option<String>,
    pub provider_session_id: Option<String>,
    pub status: SessionStatus,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Agent 还没有调用过模型时为 None
    #[serde(default)]
    pub context_usage: Option<ContextUsage>,
    /// Agent 留在后台、还没结束的。回复说完之后它们可能还在跑，这时任务是空闲的
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<BackgroundTask>,
    /// 有排队的消息停住了：它们不会自己开始，要等用户继续，或者再发一条
    #[serde(default)]
    pub queue_held: bool,
}

impl Session {
    /// 不属于任何项目的任务自己的文件夹。各用各的，互不影响；第一次开始做的时候才建
    pub fn own_folder(&self, data_dir: &Path) -> PathBuf {
        data_dir.join("tasks").join(self.id.as_str())
    }

    /// Agent 在哪个目录里工作。没有用独立 Worktree 时就是任务的文件夹：
    /// 项目的，或者不属于任何项目时它自己的
    pub fn workdir(&self, folder: impl AsRef<Path>) -> PathBuf {
        match (&self.worktree_path, &self.worktree_subdir) {
            (Some(worktree), Some(subdir)) => Path::new(worktree).join(subdir),
            (Some(worktree), None) => worktree.into(),
            (None, _) => folder.as_ref().into(),
        }
    }

    /// 检查点、改动和回退管的是哪个目录：独立 Worktree 是整个都归这个任务的
    pub fn checkout(&self, folder: impl AsRef<Path>) -> PathBuf {
        match &self.worktree_path {
            Some(worktree) => worktree.into(),
            None => folder.as_ref().into(),
        }
    }

    /// `checkout` 所在的仓库算不算这个任务的。任务自己的文件夹要它本身就是一个仓库才算：
    /// 外面可能还套着别的仓库（有人把整个主目录放进了 Git），不能去存那里的快照
    pub fn may_use_git(&self, checkout: &Path) -> bool {
        self.project_id.is_some() || checkout.join(".git").exists()
    }
}

/// Agent 启动后没有等它结束的一件事
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    pub kind: BackgroundKind,
    /// Agent 对它的说明，比如「启动开发服务器」
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundKind {
    /// 命令，可能一直不结束。它在跑的时候，这一轮可以先算完成
    Command,
    /// 子 Agent，做完会把结果交回来。它还在做，这一轮就没有完成
    Agent,
}

/// 上下文窗口占用了多少，以最近一次模型调用为准
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// 那次调用的提示词（包括命中缓存的）加上输出
    pub tokens: u64,
    /// 模型的窗口有多大。Claude Code 要到一轮结束才报告，在那之前可能不知道
    #[serde(default)]
    pub window: Option<u64>,
}

impl ContextUsage {
    /// 占用的百分比，0 到 100
    pub fn percent(&self) -> Option<f32> {
        let window = self.window.filter(|window| *window > 0)?;
        Some((self.tokens as f64 * 100. / window as f64).min(100.) as f32)
    }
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
    /// 轮到它执行的时间，在那之前可能排了很久。没轮到过、或者 daemon 是旧版本时为 None
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    /// 这一轮改动了哪些文件，结束时统计。不是 Git 仓库、或这一轮没改文件时为 None
    #[serde(default)]
    pub changes: Option<TurnChanges>,
}

/// 一轮对话从开始到结束改动的文件
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnChanges {
    /// 改动的文件，按路径排序。最多只列前 [`MAX_TURN_FILES`] 个
    pub files: Vec<FileChange>,
    /// 一共改动了多少个文件，不受上面的上限影响
    pub file_count: usize,
    pub additions: usize,
    pub deletions: usize,
}

/// 一轮里最多记下多少个改动的文件
pub const MAX_TURN_FILES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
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

/// Claude 用来提交方案、等用户批准的工具
pub const PLAN_TOOL: &str = "ExitPlanMode";

/// Agent 做好、等用户批准的方案
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Markdown；Agent 没有写下来时为空
    pub text: String,
    /// 整个任务都在「计划」模式，批准时还要选之后用哪种访问模式。
    /// 否则是 Agent 自己决定先做个方案，批准后回到原来的模式
    #[serde(default)]
    pub choose_mode: bool,
    /// 退回时用户写的意见
    #[serde(default)]
    pub feedback: Option<String>,
}

/// 用户对一次请求的答复
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReply {
    pub decision: ApprovalDecision,
    /// Agent 提问时，按顺序对每个问题的回答；空串表示这个没有答
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<String>,
    /// 退回方案时，哪里要改
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// 批准方案时，这个任务之后用哪种访问模式
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_mode: Option<String>,
}

impl From<ApprovalDecision> for ApprovalReply {
    fn from(decision: ApprovalDecision) -> Self {
        Self { decision, answers: Vec::new(), feedback: None, access_mode: None }
    }
}

/// Claude 用来向用户提问的工具
pub const QUESTION_TOOL: &str = "AskUserQuestion";

/// Agent 想让用户回答的一个问题
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    /// 几个字的小标题
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    /// 用户的回答；还没答、或者跳过了为 None
    #[serde(default)]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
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
        /// 想了多久。只有能看到开始和结束的 Agent 才有
        #[serde(default)]
        duration_ms: Option<i64>,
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
        /// 不是要用工具，而是 Agent 有问题想问。为空就是普通的审批
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<Question>,
        /// 不是要用工具，而是方案做好了，等用户批准
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<Plan>,
    },
    SystemNotice {
        /// "error"、"warn" 用户必须看到；"background" 是后台的事情结束了，Agent 从这里起接着说；
        /// 其余的（"info"、"retrying"）随过程一起收起来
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub content: String,
}

/// 查看改动时拿什么做对比
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    /// 相对最近一次提交：所有还没提交的改动
    #[default]
    Uncommitted,
    /// 相对主分支：这个分支上已提交和未提交的全部改动
    Branch,
    /// 相对最近一轮对话开始时的检查点
    LastTurn,
    /// 某一轮从开始到结束之间的改动，不含之后的
    Turn(TurnId),
}

/// 回退之后，Agent 记得的对话和界面上剩下的是否一致
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMemory {
    #[default]
    InSync,
    /// 没能让它忘掉，回退掉的对话它仍然记得
    StillRemembers,
    /// 它的会话已经不在了，之后从新会话开始，剩下的对话它也不记得
    Forgotten,
}

/// 取改动时，项目目录不是 Git 仓库的摘要
pub const DIFF_NOT_A_REPO: &str = "not a git repository";
/// 取「上一轮改动」时，任务还没有可对比的检查点的摘要
pub const DIFF_NO_CHECKPOINT: &str = "no checkpoint";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
