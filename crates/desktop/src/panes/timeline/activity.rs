//! Agent 的一步活动（思考、运行命令、读写文件……）怎么归类、怎么用一句话说清楚。
//! 这里只整理文字，怎么画在 `transcript.rs`。
use agent_protocol::PLAN_TOOL;
use serde_json::Value;
use similar::{ChangeTag, TextDiff};

use super::*;

/// 一行摘要最多取这么多字，再长也显示不下
const SUBJECT_CHARS: usize = 200;
/// 展开后最多显示多少行改动
const MAX_EDIT_LINES: usize = 400;
/// 展开后的长文本，开头和结尾各最多保留这么多行、这么多字
const CLIP_LINES: usize = 120;
const CLIP_CHARS: usize = 12_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivityKind {
    Thinking,
    Command,
    Read,
    Edit,
    SearchFiles,
    ListFiles,
    SearchWeb,
    OpenPage,
    Plan,
    Subtask,
    Question,
    Answer,
    Approval,
    /// 先做方案、再让用户批准：开始做、交上来、用户的决定。不是待办清单，那是 `Plan`
    Planning,
    Proposal,
    Review,
    Tool,
}

impl ActivityKind {
    /// Claude Code 和 Codex 对同一件事叫法不同，这里归到一起；认不出来的都算普通工具
    fn of_tool(name: &str) -> Self {
        match name {
            "Bash" | "PowerShell" | "command_execution" => Self::Command,
            "Read" | "NotebookRead" => Self::Read,
            "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "file_change" => Self::Edit,
            "Grep" | "Glob" => Self::SearchFiles,
            "LS" => Self::ListFiles,
            "WebSearch" | "web_search" => Self::SearchWeb,
            "WebFetch" => Self::OpenPage,
            "TodoWrite" => Self::Plan,
            "Task" | "Agent" => Self::Subtask,
            "AskUserQuestion" => Self::Question,
            "EnterPlanMode" => Self::Planning,
            PLAN_TOOL => Self::Proposal,
            _ => Self::Tool,
        }
    }

    /// 用在「3 次文件读取」里
    fn noun(self) -> &'static str {
        match self {
            Self::Thinking => "思考",
            Self::Command => "命令",
            Self::Read => "文件读取",
            Self::Edit => "文件修改",
            Self::SearchFiles => "文件搜索",
            Self::ListFiles => "目录查看",
            Self::SearchWeb => "网页搜索",
            Self::OpenPage => "网页访问",
            Self::Plan => "计划更新",
            Self::Subtask => "子任务",
            Self::Question => "提问",
            Self::Answer => "回答",
            Self::Approval => "审批",
            Self::Planning => "准备方案",
            Self::Proposal => "方案",
            Self::Review => "方案答复",
            Self::Tool => "工具调用",
        }
    }

    /// 每一行开头的粗体字
    pub(super) fn verb(self) -> &'static str {
        match self {
            Self::Thinking => "思考",
            Self::Command => "运行",
            Self::Read => "读取",
            Self::Edit => "编辑",
            Self::SearchFiles | Self::SearchWeb => "搜索",
            Self::ListFiles => "列出",
            Self::OpenPage => "访问",
            Self::Plan => "计划",
            Self::Subtask => "子任务",
            Self::Question => "提问",
            Self::Answer => "回答",
            Self::Approval => "审批",
            Self::Planning | Self::Proposal | Self::Review => "方案",
            Self::Tool => "工具",
        }
    }

    pub(super) fn icon(self) -> Lucide {
        match self {
            Self::Thinking => Lucide::Brain,
            Self::Command => Lucide::Terminal,
            Self::Read => Lucide::FileText,
            Self::Edit => Lucide::Pencil,
            Self::SearchFiles => Lucide::Search,
            Self::ListFiles => Lucide::Folder,
            Self::SearchWeb | Self::OpenPage => Lucide::Globe,
            Self::Plan | Self::Planning | Self::Proposal | Self::Review => Lucide::ListTodo,
            Self::Subtask => Lucide::Bot,
            Self::Question | Self::Answer => Lucide::MessageCircleQuestionMark,
            Self::Approval => Lucide::ShieldCheck,
            Self::Tool => Lucide::Wrench,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivityState {
    Running,
    /// 派出去了，还在后台做。做完时另外有提示
    Launched,
    Done,
    Failed,
    /// 还没做完，这一轮就结束了
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Activity {
    pub kind: ActivityKind,
    pub state: ActivityState,
    /// 对什么做的：命令的说明、文件名、搜索词……说不出来时为空
    pub subject: String,
}

impl Activity {
    /// `turn_active`：所在的那一轮还在进行。不是一步活动（正文、提示……）时返回 None
    pub(super) fn of(payload: &TimelineItemPayload, turn_active: bool) -> Option<Self> {
        let unfinished = if turn_active { ActivityState::Running } else { ActivityState::Interrupted };
        Some(match payload {
            TimelineItemPayload::Thinking { text, is_streaming, duration_ms } => Self {
                kind: ActivityKind::Thinking,
                state: if *is_streaming { unfinished } else { ActivityState::Done },
                subject: match duration_ms {
                    Some(ms) => format!("用时 {}", format_duration(*ms, "分钟")),
                    // 内容就在下面实时显示着，不用在这一行再写一遍
                    None if *is_streaming && turn_active => String::new(),
                    None => one_line(text),
                },
            },
            TimelineItemPayload::ToolCall { tool_name, input, status, output, .. } => {
                let kind = ActivityKind::of_tool(tool_name);
                Self {
                    kind,
                    state: match status {
                        ToolStatus::Running => unfinished,
                        // 退回来的方案，在 CLI 看来是失败了
                        ToolStatus::Failed if kind == ActivityKind::Proposal => ActivityState::Done,
                        ToolStatus::Succeeded if kind == ActivityKind::Subtask && is_launched(output.as_deref()) => {
                            ActivityState::Launched
                        }
                        ToolStatus::Succeeded => ActivityState::Done,
                        ToolStatus::Failed => ActivityState::Failed,
                    },
                    subject: one_line(&tool_subject(kind, tool_name, input)),
                }
            }
            TimelineItemPayload::ApprovalRequest { decision, questions, .. } if !questions.is_empty() => {
                let answers: Vec<&str> = questions.iter().filter_map(|q| q.answer.as_deref()).collect();
                Self {
                    kind: ActivityKind::Answer,
                    state: if *decision == ApprovalDecision::Pending { unfinished } else { ActivityState::Done },
                    subject: match decision {
                        ApprovalDecision::Pending => "没有回答".into(),
                        _ if answers.is_empty() => "你跳过了提问".into(),
                        _ => one_line(&format!("你回答了：{}", answers.join("；"))),
                    },
                }
            }
            TimelineItemPayload::ApprovalRequest { decision, plan: Some(plan), .. } => Self {
                kind: ActivityKind::Review,
                state: if *decision == ApprovalDecision::Pending { unfinished } else { ActivityState::Done },
                subject: match (decision, &plan.feedback) {
                    (ApprovalDecision::Pending, _) => "没有处理".into(),
                    (ApprovalDecision::Deny, Some(feedback)) => one_line(&format!("你退回了方案：{feedback}")),
                    (ApprovalDecision::Deny, None) => "你退回了方案".into(),
                    _ => "你批准了方案".into(),
                },
            },
            TimelineItemPayload::ApprovalRequest { tool_name, decision, .. } => Self {
                kind: ActivityKind::Approval,
                state: match decision {
                    ApprovalDecision::Pending => unfinished,
                    ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => ActivityState::Done,
                    ApprovalDecision::Deny => ActivityState::Failed,
                },
                subject: match decision {
                    ApprovalDecision::Pending => format!("没有处理：{tool_name}"),
                    ApprovalDecision::AllowOnce => format!("已允许本次：{tool_name}"),
                    ApprovalDecision::AllowSession => format!("本会话始终允许：{tool_name}"),
                    ApprovalDecision::Deny => format!("已拒绝：{tool_name}"),
                },
            },
            _ => return None,
        })
    }

    /// 单独说这一步：「已运行命令：查看改动」「正在读取 main.rs」
    pub(super) fn title(&self) -> String {
        let subject = self.subject.as_str();
        // 说得出对象时用前三种说法（进行中、完成、失败），说不出时用后三种
        let phrases = match self.kind {
            ActivityKind::Thinking => {
                return match self.state {
                    ActivityState::Running => "正在思考".into(),
                    // 「用时 3 秒」接在后面；没有用时的不把思考内容当标题
                    _ if subject.starts_with("用时 ") => format!("思考{subject}"),
                    _ => "已思考".into(),
                };
            }
            ActivityKind::Approval
            | ActivityKind::Answer
            | ActivityKind::Planning
            | ActivityKind::Proposal
            | ActivityKind::Review => return subject.to_string(),
            ActivityKind::Subtask if self.state == ActivityState::Launched => {
                return if subject.is_empty() { "已派出子任务".into() } else { format!("已派出子任务：{subject}") };
            }
            ActivityKind::Question => return "向你提问".into(),
            ActivityKind::Command => [
                "正在运行命令：{}", "已运行命令：{}", "命令执行失败：{}",
                "正在运行命令", "已运行命令", "命令执行失败",
            ],
            ActivityKind::Read => [
                "正在读取 {}", "已读取 {}", "读取 {} 失败",
                "正在读取文件", "已读取文件", "读取文件失败",
            ],
            ActivityKind::Edit => [
                "正在编辑 {}", "已编辑 {}", "编辑 {} 失败",
                "正在编辑文件", "已编辑文件", "编辑文件失败",
            ],
            ActivityKind::SearchFiles => [
                "正在文件中搜索 {}", "已在文件中搜索 {}", "在文件中搜索 {} 失败",
                "正在搜索文件", "已搜索文件", "搜索文件失败",
            ],
            ActivityKind::ListFiles => [
                "正在查看目录 {}", "已查看目录 {}", "查看目录 {} 失败",
                "正在查看目录", "已查看目录", "查看目录失败",
            ],
            ActivityKind::SearchWeb => [
                "正在网上搜索 {}", "已在网上搜索 {}", "网上搜索 {} 失败",
                "正在搜索网页", "已搜索网页", "搜索网页失败",
            ],
            ActivityKind::OpenPage => [
                "正在访问 {}", "已访问 {}", "访问 {} 失败",
                "正在访问网页", "已访问网页", "访问网页失败",
            ],
            ActivityKind::Plan => [
                "正在更新计划：{}", "已更新计划：{}", "更新计划失败",
                "正在更新计划", "已更新计划", "更新计划失败",
            ],
            ActivityKind::Subtask => [
                "正在执行子任务：{}", "已完成子任务：{}", "子任务失败：{}",
                "正在执行子任务", "已完成子任务", "子任务失败",
            ],
            ActivityKind::Tool => [
                "正在调用 {}", "已调用 {}", "调用 {} 失败",
                "正在调用工具", "已调用工具", "调用工具失败",
            ],
        };
        let nth = match self.state {
            ActivityState::Running => 0,
            ActivityState::Done | ActivityState::Launched => 1,
            ActivityState::Failed => 2,
            ActivityState::Interrupted if subject.is_empty() => return "没有做完".into(),
            ActivityState::Interrupted => return format!("没有做完：{subject}"),
        };
        phrases[if subject.is_empty() { nth + 3 } else { nth }].replace("{}", subject)
    }
}

/// 一组活动合起来说：「已执行：2 次命令 · 1 次思考」，先做的排前面
pub(super) fn summarise(activities: &[Activity]) -> String {
    let mut counts: Vec<(ActivityKind, usize)> = Vec::new();
    for activity in activities {
        match counts.iter_mut().find(|(kind, _)| *kind == activity.kind) {
            Some((_, count)) => *count += 1,
            None => counts.push((activity.kind, 1)),
        }
    }
    let parts: Vec<_> =
        counts.iter().map(|(kind, count)| format!("{count} 次{}", kind.noun())).collect();
    let running = activities.iter().any(|a| a.state == ActivityState::Running);
    format!("{}：{}", if running { "正在执行" } else { "已执行" }, parts.join(" · "))
}

fn str_arg<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key)?.as_str().filter(|text| !text.trim().is_empty())
}

/// 工具参数里最能说明意图的那一个
fn telling_argument(input: &Value) -> Option<&str> {
    const KEYS: [&str; 11] = [
        "description", "command", "file_path", "path", "pattern", "query", "url", "skill", "name",
        "title", "prompt",
    ];
    KEYS.iter().find_map(|key| str_arg(input, key))
}

/// Claude 派出子 Agent 后不等它做完，马上就有结果，说的只是派出去了
fn is_launched(output: Option<&str>) -> bool {
    output.is_some_and(|text| text.trim_start().starts_with("Async agent launched"))
}

fn tool_subject(kind: ActivityKind, tool_name: &str, input: &Value) -> String {
    let subject = match kind {
        ActivityKind::Command => str_arg(input, "description")
            .or_else(|| str_arg(input, "command").map(unwrap_shell)),
        ActivityKind::Read => str_arg(input, "file_path")
            .or_else(|| str_arg(input, "notebook_path"))
            .map(base_name),
        ActivityKind::Edit => {
            let files = edited_files(input);
            match files.as_slice() {
                [(path, _)] => Some(base_name(path)),
                [] => None,
                many => return format!("{} 个文件", many.len()),
            }
        }
        ActivityKind::SearchFiles => str_arg(input, "pattern"),
        ActivityKind::ListFiles => str_arg(input, "path").map(base_name),
        ActivityKind::SearchWeb => str_arg(input, "query"),
        ActivityKind::OpenPage => str_arg(input, "url"),
        ActivityKind::Plan => {
            let todos = plan_items(input);
            if todos.is_empty() {
                return String::new();
            }
            let done = todos.iter().filter(|(status, _)| *status == "completed").count();
            return format!("完成 {done}/{}", todos.len());
        }
        ActivityKind::Subtask => str_arg(input, "description").or_else(|| str_arg(input, "prompt")),
        ActivityKind::Question => input
            .get("questions")
            .and_then(|questions| str_arg(questions.get(0)?, "question")),
        ActivityKind::Tool => {
            // MCP 工具：Claude 是 mcp__服务__工具，Codex 放在参数里
            if let Some((server, tool)) =
                tool_name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__"))
            {
                return format!("{server} · {tool}");
            }
            if let (Some(server), Some(tool)) = (str_arg(input, "server"), str_arg(input, "tool")) {
                return format!("{server} · {tool}");
            }
            return match telling_argument(input) {
                Some(argument) => format!("{tool_name} · {argument}"),
                None => tool_name.to_string(),
            };
        }
        ActivityKind::Planning => Some("先做个方案"),
        ActivityKind::Proposal => Some("把方案交给你看"),
        ActivityKind::Thinking | ActivityKind::Approval | ActivityKind::Answer | ActivityKind::Review => None,
    };
    subject.unwrap_or_default().to_string()
}

/// 并成一行，太长的截掉
fn one_line(text: &str) -> String {
    let head: String = text.chars().take(SUBJECT_CHARS).collect();
    head.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn base_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(path)
}

/// Codex 把命令包在 `/bin/zsh -lc '…'` 里，显示时只留里面的
fn unwrap_shell(command: &str) -> &str {
    let Some((shell, script)) = command.split_once(" -lc ") else {
        return command;
    };
    if !matches!(base_name(shell), "zsh" | "bash" | "sh") {
        return command;
    }
    let script = script.trim();
    for quote in ['\'', '"'] {
        if let Some(inner) = script.strip_prefix(quote).and_then(|s| s.strip_suffix(quote)) {
            return inner;
        }
    }
    script
}

/// 改了哪些文件，以及怎么改的（只有 Codex 会说：add / update / delete）
fn edited_files(input: &Value) -> Vec<(&str, &str)> {
    if let Some(path) = str_arg(input, "file_path").or_else(|| str_arg(input, "notebook_path")) {
        return vec![(path, "")];
    }
    let changes = input.get("changes").and_then(Value::as_array);
    changes
        .into_iter()
        .flatten()
        .filter_map(|change| Some((str_arg(change, "path")?, str_arg(change, "kind").unwrap_or(""))))
        .collect()
}

/// 提问的内容：每个问题和它的选项
fn asked(input: &Value) -> String {
    let questions = input.get("questions").and_then(Value::as_array);
    let mut lines = Vec::new();
    for question in questions.into_iter().flatten() {
        lines.extend(str_arg(question, "question").map(str::to_string));
        let options = question.get("options").and_then(Value::as_array);
        lines.extend(options.into_iter().flatten().filter_map(|option| {
            let label = str_arg(option, "label")?;
            Some(match str_arg(option, "description") {
                Some(description) => format!("- {label}：{description}"),
                None => format!("- {label}"),
            })
        }));
    }
    lines.join("\n")
}

/// 计划里的每一项：(状态, 内容)
fn plan_items(input: &Value) -> Vec<(&str, &str)> {
    let todos = input.get("todos").and_then(Value::as_array);
    todos
        .into_iter()
        .flatten()
        .filter_map(|todo| Some((str_arg(todo, "status").unwrap_or(""), str_arg(todo, "content")?)))
        .collect()
}

/// 一次文件修改具体改了哪些行
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct EditDiff {
    pub lines: Vec<(DiffLineKind, SharedString)>,
    pub additions: usize,
    pub deletions: usize,
    /// 太长没有列出来的行数
    pub omitted: usize,
}

impl EditDiff {
    /// 参数里没有具体内容（Codex 只给文件名）时返回 None
    pub(super) fn of(input: &Value) -> Option<Self> {
        let mut diff = Self::default();
        if let Some(content) = str_arg(input, "content").or_else(|| str_arg(input, "new_source")) {
            diff.push("", content);
        } else if let Some(edits) = input.get("edits").and_then(Value::as_array) {
            for edit in edits {
                diff.push_edit(edit);
            }
        } else {
            diff.push_edit(input);
        }
        (diff.additions + diff.deletions > 0).then_some(diff)
    }

    fn push_edit(&mut self, edit: &Value) {
        let text = |key| edit.get(key).and_then(Value::as_str).unwrap_or_default();
        self.push(text("old_string"), text("new_string"));
    }

    fn push(&mut self, old: &str, new: &str) {
        if !self.lines.is_empty() && old != new {
            self.lines.push((DiffLineKind::Header, "⋯".into()));
        }
        // 片段的最后一行往往不带换行，不补上的话同一行会被当成两行不同的
        let terminated = |text: &str| match text {
            "" => String::new(),
            _ if text.ends_with('\n') => text.to_string(),
            _ => format!("{text}\n"),
        };
        for change in TextDiff::from_lines(&terminated(old), &terminated(new)).iter_all_changes() {
            let kind = match change.tag() {
                ChangeTag::Insert => DiffLineKind::Added,
                ChangeTag::Delete => DiffLineKind::Deleted,
                ChangeTag::Equal => DiffLineKind::Context,
            };
            match kind {
                DiffLineKind::Added => self.additions += 1,
                DiffLineKind::Deleted => self.deletions += 1,
                _ => {}
            }
            if self.lines.len() >= MAX_EDIT_LINES {
                self.omitted += 1;
                continue;
            }
            // 制表符没有宽度，换成空格才看得出缩进
            let text = change.value().trim_end_matches(['\n', '\r']).replace('\t', "    ");
            self.lines.push((kind, text.into()));
        }
    }
}

/// 展开一步活动后看到的内容
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Detail {
    Markdown(String),
    /// 等宽文字，带标题，可以复制
    Text { label: &'static str, body: String },
}

/// 一步活动的详细内容；文件修改的具体行见 [`EditDiff`]。没什么可看的时返回空
pub(super) fn details(payload: &TimelineItemPayload) -> Vec<Detail> {
    let text = |label, body: &str| {
        let body = body.trim_end().trim_start_matches(['\n', '\r']);
        (!body.is_empty()).then(|| Detail::Text { label, body: body.to_string() })
    };
    match payload {
        TimelineItemPayload::Thinking { text, .. } if !text.trim().is_empty() => {
            vec![Detail::Markdown(text.clone())]
        }
        TimelineItemPayload::ApprovalRequest { questions, .. } if !questions.is_empty() => {
            let answered: Vec<String> = questions
                .iter()
                .map(|q| format!("{}\n→ {}", q.question, q.answer.as_deref().unwrap_or("没有回答")))
                .collect();
            text("问答", &answered.join("\n\n")).into_iter().collect()
        }
        TimelineItemPayload::ApprovalRequest { plan: Some(plan), .. } => {
            let written = (!plan.text.is_empty()).then(|| Detail::Markdown(plan.text.clone()));
            let feedback = text("意见", plan.feedback.as_deref().unwrap_or_default());
            written.into_iter().chain(feedback).collect()
        }
        TimelineItemPayload::ApprovalRequest { description, .. } => {
            text("内容", description).into_iter().collect()
        }
        TimelineItemPayload::ToolCall { tool_name, input, output, status, .. } => {
            let kind = ActivityKind::of_tool(tool_name);
            let output = output.as_deref().unwrap_or_default();
            let (request, response) = match kind {
                ActivityKind::Command => {
                    (text("命令", str_arg(input, "command").unwrap_or_default()), Some(output))
                }
                // 回答另有一行，工具的回复说的是同一件事
                ActivityKind::Question if input.get("questions").is_some_and(Value::is_array) => (
                    text("问题", &asked(input)),
                    (*status == ToolStatus::Failed).then_some(output),
                ),
                // 方案和用户的决定另有一行
                ActivityKind::Proposal => (None, None),
                // 改了什么已经一行行列出来了，工具的回复只在出错时有用
                ActivityKind::Edit => {
                    let files: Vec<String> = edited_files(input)
                        .into_iter()
                        .map(|(path, change)| match change {
                            "add" => format!("新增 {path}"),
                            "delete" => format!("删除 {path}"),
                            _ => path.to_string(),
                        })
                        .collect();
                    (
                        text("文件", &files.join("\n")),
                        (*status == ToolStatus::Failed).then_some(output),
                    )
                }
                ActivityKind::Plan => {
                    let plan: Vec<String> = plan_items(input)
                        .into_iter()
                        .map(|(status, content)| match status {
                            "completed" => format!("✓ {content}"),
                            "in_progress" => format!("→ {content}"),
                            _ => format!("○ {content}"),
                        })
                        .collect();
                    (text("计划", &plan.join("\n")), None)
                }
                _ => {
                    let empty = input.as_object().is_some_and(|map| map.is_empty()) || input.is_null();
                    let arguments = if empty {
                        String::new()
                    } else {
                        serde_json::to_string_pretty(input).unwrap_or_default()
                    };
                    (text("参数", &arguments), Some(output))
                }
            };
            request.into_iter().chain(response.and_then(|body| text("输出", body))).collect()
        }
        _ => Vec::new(),
    }
}

/// 很长的文本只留开头和结尾，中间说明省略了多少行。报错往往在最后，所以结尾也要留
pub(super) fn clip(text: &str) -> String {
    let take = |lines: &mut dyn Iterator<Item = &str>| {
        let mut left = CLIP_CHARS;
        let mut kept = Vec::new();
        for line in lines.take(CLIP_LINES) {
            if left == 0 {
                break;
            }
            let length = line.chars().count();
            let mut shown: String = line.chars().take(left).collect();
            if length > left {
                shown.push('…');
            }
            left -= length.min(left);
            kept.push(shown.replace('\t', "    "));
        }
        kept
    };
    let total = text.lines().count();
    let head = take(&mut text.lines());
    if head.len() == total {
        return head.join("\n");
    }
    let mut tail = take(&mut text.lines().skip(head.len()).collect::<Vec<_>>().into_iter().rev());
    tail.reverse();
    let omitted = total - head.len() - tail.len();
    let mut out = head;
    if omitted > 0 {
        out.push(format!("… 省略了中间 {omitted} 行 …"));
    }
    out.extend(tail);
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use core::prelude::v1::test;

    fn tool(name: &str, input: Value, status: ToolStatus) -> TimelineItemPayload {
        TimelineItemPayload::ToolCall {
            call_id: "c".into(),
            tool_name: name.into(),
            input,
            status,
            output: Some("out\n".into()),
        }
    }

    fn title(name: &str, input: Value, status: ToolStatus) -> String {
        Activity::of(&tool(name, input, status), true).unwrap().title()
    }

    #[test]
    fn a_step_is_described_by_what_it_was_done_to() {
        use ToolStatus::*;
        let bash = json!({"command": "git diff", "description": "查看改动"});
        assert_eq!(title("Bash", bash.clone(), Running), "正在运行命令：查看改动");
        assert_eq!(title("Bash", bash.clone(), Succeeded), "已运行命令：查看改动");
        assert_eq!(title("Bash", bash.clone(), Failed), "命令执行失败：查看改动");
        // 参数还没传完
        assert_eq!(title("Bash", json!({}), Running), "正在运行命令");
        assert_eq!(
            title("command_execution", json!({"command": "/bin/zsh -lc 'ls -la\nwc -l'"}), Succeeded),
            "已运行命令：ls -la wc -l"
        );
        assert_eq!(title("Read", json!({"file_path": "/a/b/main.rs"}), Succeeded), "已读取 main.rs");
        assert_eq!(title("Grep", json!({"pattern": "fn a"}), Succeeded), "已在文件中搜索 fn a");
        assert_eq!(title("Edit", json!({"file_path": "/a/b.rs"}), Failed), "编辑 b.rs 失败");
        let changes = json!({"changes": [{"path": "a", "kind": "add"}, {"path": "b", "kind": "update"}]});
        assert_eq!(title("file_change", changes, Succeeded), "已编辑 2 个文件");
        let todos = json!({"todos": [
            {"content": "一", "status": "completed"},
            {"content": "二", "status": "in_progress"},
        ]});
        assert_eq!(title("TodoWrite", todos, Succeeded), "已更新计划：完成 1/2");
        assert_eq!(title("mcp__github__create_issue", json!({}), Succeeded), "已调用 github · create_issue");
        assert_eq!(title("Skill", json!({"skill": "docx"}), Succeeded), "已调用 Skill · docx");

        // 那一轮已经结束了，没跑完的不会一直显示「正在」
        let stopped = Activity::of(&tool("Bash", bash, Running), false).unwrap();
        assert_eq!(stopped.title(), "没有做完：查看改动");
    }

    #[test]
    fn thinking_shows_how_long_it_took_when_known() {
        let thinking = |text: &str, is_streaming, duration_ms| {
            let payload = TimelineItemPayload::Thinking { text: text.into(), is_streaming, duration_ms };
            let activity = Activity::of(&payload, true).unwrap();
            (activity.title(), activity.subject)
        };
        assert_eq!(thinking("想到一半", true, None), ("正在思考".into(), String::new()));
        assert_eq!(thinking("", false, Some(62_000)), ("思考用时 1 分钟 2 秒".into(), "用时 1 分钟 2 秒".into()));
        // Codex 只给内容，不给用时
        assert_eq!(thinking("先看\n配置", false, None), ("已思考".into(), "先看 配置".into()));
    }

    #[test]
    fn a_group_counts_each_kind_in_the_order_it_first_appeared() {
        let of = |payload: TimelineItemPayload| Activity::of(&payload, true).unwrap();
        let thinking = || {
            of(TimelineItemPayload::Thinking { text: String::new(), is_streaming: false, duration_ms: None })
        };
        let bash = |status| of(tool("Bash", json!({}), status));
        let read = of(tool("Read", json!({}), ToolStatus::Succeeded));
        let done = [bash(ToolStatus::Succeeded), thinking(), read, bash(ToolStatus::Failed), thinking()];
        assert_eq!(summarise(&done), "已执行：2 次命令 · 2 次思考 · 1 次文件读取");
        assert_eq!(summarise(&[bash(ToolStatus::Running)]), "正在执行：1 次命令");

        // 一个方案只算一次，用户的决定另外算
        let plan = agent_protocol::Plan { text: "# 方案".into(), choose_mode: false, feedback: None };
        let decision = TimelineItemPayload::ApprovalRequest {
            approval_id: ApprovalId::new(),
            tool_name: PLAN_TOOL.into(),
            description: String::new(),
            decision: ApprovalDecision::AllowOnce,
            questions: vec![],
            plan: Some(plan),
        };
        let call = |name: &str| of(tool(name, json!({}), ToolStatus::Succeeded));
        let planned = [call("EnterPlanMode"), call(PLAN_TOOL), of(decision)];
        assert_eq!(summarise(&planned), "已执行：1 次准备方案 · 1 次方案 · 1 次方案答复");
    }

    #[test]
    fn a_subtask_that_was_only_sent_out_is_not_called_done() {
        let title = |output: &str| {
            let mut call = tool("Agent", json!({ "description": "查资料" }), ToolStatus::Succeeded);
            let TimelineItemPayload::ToolCall { output: out, .. } = &mut call else { unreachable!() };
            *out = Some(output.into());
            Activity::of(&call, true).unwrap().title()
        };
        assert_eq!(title("Async agent launched successfully.\nagentId: a1"), "已派出子任务：查资料");
        assert_eq!(title("查到了三条"), "已完成子任务：查资料");
    }

    #[test]
    fn edits_are_shown_line_by_line() {
        let edit = json!({"file_path": "a", "old_string": "a\nb\nc", "new_string": "a\n\tB\nc\nd"});
        let diff = EditDiff::of(&edit).unwrap();
        assert_eq!((diff.additions, diff.deletions, diff.omitted), (2, 1, 0));
        assert!(diff.lines.contains(&(DiffLineKind::Added, "    B".into())));
        assert_eq!(diff.lines[0], (DiffLineKind::Context, "a".into()));

        let written = EditDiff::of(&json!({"content": "x\n".repeat(MAX_EDIT_LINES + 5)})).unwrap();
        assert_eq!(written.additions, MAX_EDIT_LINES + 5);
        assert_eq!((written.lines.len(), written.omitted), (MAX_EDIT_LINES, 5));

        // Codex 只说改了哪些文件
        let codex = json!({"changes": [{"path": "/a", "kind": "add"}, {"path": "/b", "kind": "update"}]});
        assert_eq!(EditDiff::of(&codex), None);
        assert_eq!(
            details(&tool("file_change", codex, ToolStatus::Succeeded)),
            [Detail::Text { label: "文件", body: "新增 /a\n/b".into() }]
        );
    }

    #[test]
    fn long_output_keeps_both_ends() {
        assert_eq!(clip("一\n二"), "一\n二");
        let long: Vec<String> = (1..=CLIP_LINES * 2 + 7).map(|i| i.to_string()).collect();
        let clipped = clip(&long.join("\n"));
        assert!(clipped.starts_with("1\n2\n") && clipped.ends_with(&format!("\n{}", long.len())));
        assert!(clipped.contains("\n… 省略了中间 7 行 …\n"));
        assert_eq!(clipped.lines().count(), CLIP_LINES * 2 + 1);
        // 只有一行但特别长，也不会整段塞进界面
        assert!(clip(&"x".repeat(CLIP_CHARS * 3)).chars().count() <= CLIP_CHARS + 1);
    }
}
