use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_protocol::{
    ApprovalDecision, CommandInfo, DeltaField, ItemId, ModelInfo, ProviderId, ProviderInfo, Question,
    QuestionOption, ReasoningEffortInfo, ToolStatus, QUESTION_TOOL,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{watch, Mutex};

use super::process;
use super::session_log::SessionLog;
use super::{
    capture_stdout, describe_access_modes, explain_error, fallback_models, find_binary, help_option_values,
    one_line, unexpected_exit, AdapterContext, AgentAdapter, DiscoveryCache, RetryNotice, TurnEmitter,
};

#[derive(Default)]
pub struct ClaudeCodeAdapter {
    discovery: DiscoveryCache,
}

/// 已知权限模式的界面文案，同时决定菜单里的排列顺序（从最保守到最放开）。
/// 实际列出哪些模式以 `claude --help` 为准。
const KNOWN_MODES: &[(&str, &str, &str)] = &[
    ("manual", "监督", "执行命令或修改文件前先征求许可"),
    ("default", "监督", "执行命令或修改文件前先征求许可"),
    ("acceptEdits", "自动接受修改", "文件修改自动批准，其他操作先询问"),
    ("auto", "自动", "常规操作由 AI 审核后放行，高风险操作仍会询问"),
    ("plan", "计划", "只分析并给出方案，不修改文件"),
    ("dontAsk", "不询问", "未事先允许的操作直接拒绝，不弹出询问"),
    ("bypassPermissions", "完全访问", "执行命令和修改文件都不需要确认"),
];

/// --help 解析失败时的兜底：各版本 CLI 一直都有的三种模式
const FALLBACK_MODES: &[&str] = &["acceptEdits", "plan", "bypassPermissions"];

/// 这些模式下 CLI 不会来问我们要许可，不需要接管权限询问
const NON_INTERACTIVE_MODES: &[&str] = &["plan", "dontAsk", "bypassPermissions"];

/// 不放进指令菜单的：每一轮都是一个新的 CLI 进程，这些只改「当前会话」的设置，下一轮就失效，
/// 其中模型和强度由界面上的下拉框控制；最后一个是 CLI 内部使用的
const HIDDEN_COMMANDS: &[&str] = &[
    "model",
    "effort",
    "fast",
    "color",
    "focus",
    "reload-skills",
    "reload-plugins",
    "workflow-launch-exec",
];

/// 一个只用来查询的 `claude` 进程：用 stream-json 的控制请求问它有哪些模型、指令和设置。
/// 只能用不产生模型调用的控制请求；不留会话记录，也不触发用户的 hooks 和 MCP 服务；丢弃时进程随之结束
struct ControlSession {
    _child: Child,
    /// 要一直留着：提前关闭会让 CLI 认为输入结束而直接退出
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl ControlSession {
    fn start(bin: &Path, workdir: &Path) -> Result<Self> {
        let mut child = Command::new(bin)
            .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
            .args(["--no-session-persistence", "--strict-mcp-config"])
            .args(["--settings", r#"{"disableAllHooks":true}"#])
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Claude Code 启动不了")?;
        let stdin = child.stdin.take().context("missing claude stdin")?;
        let stdout = child.stdout.take().context("missing claude stdout")?;
        Ok(Self {
            _child: child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 0,
        })
    }

    async fn call(&mut self, request: Value) -> Result<Value> {
        let id = format!("agent-orch-{}", self.next_id);
        self.next_id += 1;
        let message = serde_json::json!({
            "type": "control_request",
            "request_id": id,
            "request": request,
        });
        self.stdin.write_all(format!("{message}\n").as_bytes()).await?;
        self.stdin.flush().await?;

        while let Some(line) = self.lines.next_line().await? {
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            let response = &v["response"];
            if v["type"] != "control_response" || response["request_id"] != id.as_str() {
                continue;
            }
            if response["subtype"] == "error" {
                bail!("claude rejected the request: {}", response["error"]);
            }
            return Ok(response["response"].clone());
        }
        bail!("claude exited before answering")
    }

    async fn initialize(&mut self) -> Result<Value> {
        self.call(serde_json::json!({ "subtype": "initialize" })).await
    }

    /// 现在发消息的话实际会用的模型和推理强度，已经算上用户的设置、环境变量和模型自己的默认值
    async fn applied_settings(&mut self) -> Result<Value> {
        let settings = self.call(serde_json::json!({ "subtype": "get_settings" })).await?;
        Ok(settings["applied"].clone())
    }
}

async fn with_timeout<T>(secs: u64, work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(secs), work)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for claude"))?
}

async fn probe_models(bin: &Path) -> Result<Vec<ModelInfo>> {
    with_timeout(20, async {
        let mut cli = ControlSession::start(bin, &std::env::temp_dir())?;
        let init = cli.initialize().await?;
        let mut models = parse_models(&init);
        if models.is_empty() {
            bail!("initialize response carried no models");
        }
        // 旧版 CLI 不支持这个查询。那样只是标不出默认值，模型列表照常可用
        if let Err(err) = with_timeout(5, fill_defaults(&mut cli, &init, &mut models)).await {
            tracing::warn!("claude default settings are unknown: {err:#}");
        }
        Ok(models)
    })
    .await
}

/// 查出每个模型在不指定强度时实际用哪一档，以及不指定模型时实际用哪个模型。
///
/// 切换模型用 `apply_flag_settings`（相当于启动时带 `--model`），只影响这个查询用的进程，
/// 不写进用户的设置。不能用 `set_model`：它会向接口发一个真实的请求来验证模型，又慢又占用额度
async fn fill_defaults(
    cli: &mut ControlSession,
    init: &Value,
    models: &mut [ModelInfo],
) -> Result<()> {
    // 还没切换过模型，这时查到的就是不指定模型的情况
    let unspecified = cli.applied_settings().await?;
    for model in models {
        if model.id == "default" {
            describe_default_model(model, init, &unspecified);
            set_default_effort(model, &unspecified);
        } else if !model.reasoning_efforts.is_empty() {
            cli.call(serde_json::json!({
                "subtype": "apply_flag_settings",
                "settings": { "model": model.id },
            }))
            .await?;
            set_default_effort(model, &cli.applied_settings().await?);
        }
    }
    Ok(())
}

fn set_default_effort(model: &mut ModelInfo, applied: &Value) {
    model.default_reasoning_effort = applied["effort"]
        .as_str()
        .filter(|effort| model.reasoning_efforts.iter().any(|e| e.id == *effort))
        .map(str::to_string);
}

/// CLI 把这一项叫 "Default (recommended)"，说明里写的是推荐的模型；
/// 但用户在设置里指定过模型时，实际用的是用户指定的那个
fn describe_default_model(model: &mut ModelInfo, init: &Value, applied: &Value) {
    let Some(id) = applied["model"].as_str() else {
        return;
    };
    let name = init["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["value"] != "default" && m["resolvedModel"] == id)
        .and_then(|m| m["displayName"].as_str())
        .unwrap_or(id);
    model.display_name = format!("默认（{name}）");
    model.description = format!("不指定模型，跟随 Claude Code 的设置，目前是 {name}");
}

/// 解析初始化应答里的 `commands` 数组，去掉在这里没有意义的
fn parse_commands(init: &Value) -> Vec<CommandInfo> {
    let Some(commands) = init.get("commands").and_then(Value::as_array) else {
        return Vec::new();
    };
    commands
        .iter()
        .filter_map(|c| {
            let text = |key: &str| c.get(key).and_then(Value::as_str).unwrap_or("");
            let name = text("name");
            let full = text("description");
            // 已经移除或改名、只为兼容而留着的，CLI 在说明里这样标注
            let obsolete = full.starts_with("(removed)") || full.starts_with("Renamed to ");
            let hidden = name.starts_with("__") || HIDDEN_COMMANDS.contains(&name);
            if name.is_empty() || obsolete || hidden {
                return None;
            }
            // 有专门给菜单用的短说明就用它；否则去掉说明末尾的来源，如 " (user)"
            let description = match text("menuDescription") {
                "" => full.strip_suffix(text("descriptionEnding")).unwrap_or(full),
                short => short,
            };
            let aliases = c
                .get("aliases")
                .and_then(Value::as_array)
                .map(|aliases| {
                    aliases
                        .iter()
                        .filter_map(Value::as_str)
                        // 「来源:名字」这种别名只是全称，不列出来
                        .filter(|alias| alias.rsplit(':').next() != Some(name))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Some(CommandInfo {
                name: name.into(),
                insert: format!("/{name}"),
                aliases,
                description: one_line(description),
                argument_hint: one_line(text("argumentHint")),
                builtin: c.get("builtin").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

/// `/context`、`/usage` 这类由 CLI 自己处理的指令，结果不是流式输出，
/// 而是一条完整的 `assistant` 消息。带 `error` 的是请求失败，另有 `result` 报告，不重复显示
fn local_command_output(v: &Value) -> Option<String> {
    let message = v.get("message")?;
    let failed = v.get("error").is_some_and(|e| !e.is_null());
    if message.get("model")?.as_str()? != "<synthetic>" || failed {
        return None;
    }
    let text = extract_tool_result_text(message.get("content"));
    Some(text.trim().to_string()).filter(|text| !text.is_empty())
}

/// 解析初始化应答里的 `models` 数组
fn parse_models(init: &Value) -> Vec<ModelInfo> {
    let Some(models) = init.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|m| {
            let id = m.get("value")?.as_str()?.to_string();
            let text = |key: &str| m.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            let display_name = match text("displayName") {
                name if name.is_empty() => id.clone(),
                name => name,
            };
            // 不支持调节强度的模型没有这个字段
            let reasoning_efforts = m
                .get("supportedEffortLevels")
                .and_then(Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|level| ReasoningEffortInfo {
                            id: level.into(),
                            description: String::new(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ModelInfo {
                is_default: id == "default",
                id,
                display_name,
                description: text("description"),
                reasoning_efforts,
                // 这里没有，由 `fill_defaults` 另外查
                default_reasoning_effort: None,
            })
        })
        .collect()
}

async fn discover_uncached() -> (ProviderInfo, bool) {
    let bin = find_binary("claude");
    let mut complete = bin.is_some();

    let (models, mode_ids) = match &bin {
        Some(bin) => {
            let (models, help) =
                tokio::join!(probe_models(bin), capture_stdout(bin, &["--help"]));
            let models = models.unwrap_or_else(|err| {
                tracing::warn!("claude model discovery failed: {err:#}");
                complete = false;
                fallback_models()
            });
            let mode_ids = help
                .map(|help| help_option_values(&help, "--permission-mode", "(choices:", ")"))
                .unwrap_or_default();
            (models, mode_ids)
        }
        None => (fallback_models(), Vec::new()),
    };
    let mode_ids = if mode_ids.is_empty() {
        complete = false;
        FALLBACK_MODES.iter().map(|m| m.to_string()).collect()
    } else {
        mode_ids
    };

    let access_modes = describe_access_modes(mode_ids, KNOWN_MODES);
    let default_access_mode = ["acceptEdits", "manual", "default"]
        .into_iter()
        .find(|id| access_modes.iter().any(|m| m.id == *id))
        .map(str::to_string)
        .or_else(|| access_modes.first().map(|m| m.id.clone()))
        .unwrap_or_default();

    let info = ProviderInfo {
        id: ProviderId::ClaudeCode,
        display_name: "Claude".into(),
        available: bin.is_some(),
        binary_path: bin.map(|p| p.to_string_lossy().to_string()),
        models,
        access_modes,
        default_access_mode,
    };
    (info, complete)
}

/// 找不到要接着聊的会话时 CLI 说的话。新版本另外给了原因代码
const SESSION_GONE_TEXT: &str = "No conversation found with session ID";
const SESSION_GONE_NOTICE: &str =
    "Claude 找不到这个任务之前的会话了（它会定期清理旧会话），已经换成新会话继续。\
     它不记得上面的对话，需要的背景请再说一遍。";

/// 一个 CLI 进程跑完之后
enum Finished {
    Done,
    /// 要接着聊的会话已经不在了，这条消息还没有送到 Agent 手里
    SessionGone,
}

/// 一轮里从 CLI 输出攒下来的状态
#[derive(Default)]
struct TurnState {
    active_blocks: HashMap<u64, ActiveBlock>,
    tool_calls_by_id: HashMap<String, ItemId>,
    last_call: ModelCall,
    retries: RetryNotice,
    /// 最近一次接口报错属于哪一类
    api_error: Option<String>,
    /// 这一轮为什么失败
    error: Option<String>,
    session_gone: bool,
}

enum ActiveBlock {
    Thinking(ItemId),
    Text(ItemId),
    ToolUse {
        item_id: ItemId,
        input_buf: String,
    },
}

#[async_trait]
impl AgentAdapter for ClaudeCodeAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::ClaudeCode
    }

    async fn discover(&self) -> ProviderInfo {
        self.discovery.get_or_probe(discover_uncached()).await
    }

    async fn list_commands(&self, workdir: &Path) -> Result<Vec<CommandInfo>> {
        let bin = find_binary("claude").context("没有检测到 Claude Code")?;
        with_timeout(20, async {
            let init = ControlSession::start(&bin, workdir)?.initialize().await?;
            Ok(parse_commands(&init))
        })
        .await
    }

    async fn run_turn(
        &self,
        ctx: AdapterContext,
        emitter: TurnEmitter,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        let bin = find_binary("claude").context("没有检测到 Claude Code。请先安装它，并确认终端里能运行 claude")?;
        run_turn_with(&bin, ctx, emitter, cancel_rx).await
    }

    fn session_log(&self, provider_session_id: &str) -> Option<SessionLog> {
        Some(SessionLog {
            path: find_transcript(&claude_home()?.join("projects"), provider_session_id)?,
            id_keys: &["sessionId"],
        })
    }
}

/// 跑完一轮。要接着聊的会话已经不在了，就换一个新会话把这条消息重新发一遍
async fn run_turn_with(
    bin: &Path,
    ctx: AdapterContext,
    emitter: TurnEmitter,
    cancel_rx: watch::Receiver<bool>,
) -> Result<()> {
    if let Finished::Done = run_once(bin, &ctx, &emitter, cancel_rx.clone()).await? {
        return Ok(());
    }
    // 只会报错的话，这个任务以后发什么都会失败
    emitter.emit_notice("warn", SESSION_GONE_NOTICE).await?;
    let fresh = AdapterContext { provider_session_id: None, ..ctx };
    run_once(bin, &fresh, &emitter, cancel_rx).await.map(|_| ())
}

/// 启动一次 CLI，把它的输出转成对话内容，直到它退出
async fn run_once(
    bin: &Path,
    ctx: &AdapterContext,
    emitter: &TurnEmitter,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<Finished> {

    // 会向用户征求许可的模式下，由我们接管权限询问并转成界面上的审批卡片
    let interactive_hitl = !NON_INTERACTIVE_MODES.contains(&ctx.access_mode.as_str());
    // 图片只能以 content block 形式经 stdin 送入，命令行参数只能带纯文本
    let stream_input = interactive_hitl || !ctx.attachments.is_empty();

    let mut cmd = Command::new(bin);
    cmd.current_dir(&ctx.workdir).arg("-p");

    if stream_input {
        cmd.arg("--input-format").arg("stream-json");
    } else {
        cmd.arg(&ctx.prompt);
    }

    if interactive_hitl {
        cmd.arg("--permission-prompt-tool").arg("stdio");
    }
    // 访问模式就是 CLI 自己的 --permission-mode 取值；为空时沿用 CLI 的默认
    if !ctx.access_mode.is_empty() {
        cmd.arg("--permission-mode").arg(&ctx.access_mode);
    }

    cmd.arg("--output-format")
        .arg("stream-json")
        .arg("--verbose")
        .arg("--include-partial-messages");

    if !ctx.model.is_empty() && ctx.model != "default" {
        cmd.arg("--model").arg(&ctx.model);
    }
    if !ctx.reasoning_effort.is_empty() && ctx.reasoning_effort != "default" {
        cmd.arg("--effort").arg(&ctx.reasoning_effort);
    }
    if let Some(ref sid) = ctx.provider_session_id {
        cmd.arg("--resume").arg(sid);
    }

    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stream_input {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);

    let mut child = cmd.spawn().context("Claude Code 启动不了")?;
    let stdout = child.stdout.take().context("missing claude stdout")?;
    let stderr = child.stderr.take().context("missing claude stderr")?;

    let stdin_arc: Arc<Mutex<Option<ChildStdin>>> =
        Arc::new(Mutex::new(child.stdin.take()));

    let mut state = TurnState::default();
    let mut unsent = None;
    if stream_input {
        let mut content = Vec::with_capacity(ctx.attachments.len() + 1);
        for path in &ctx.attachments {
            content.push(image_block(path).await?);
        }
        content.push(serde_json::json!({ "type": "text", "text": ctx.prompt }));
        let init_msg = serde_json::json!({
            "type": "user",
            "message": { "role": "user", "content": content }
        });
        // 送不进去说明它已经退出了。为什么退出，看它接下来说了什么
        if let Err(e) = write_stdin_line(&stdin_arc, &init_msg).await {
            unsent = Some(format!("消息没能送给 Claude：{e:#}"));
        }
    }

    let stderr_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(&line);
        }
        buf
    });

    let mut lines = BufReader::new(stdout).lines();

    let run: Result<_> = async {
        loop {
            tokio::select! {
                _ = process::cancelled(&mut cancel_rx) => bail!("cancelled by user"),
                line_res = lines.next_line() => {
                    match line_res? {
                        None => break,
                        Some(line) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                                continue;
                            };

                            if v.get("type").and_then(Value::as_str) == Some("control_request") {
                                spawn_control_handler(
                                    v,
                                    emitter.clone(),
                                    stdin_arc.clone(),
                                    cancel_rx.clone(),
                                );
                                continue;
                            }

                            let is_result = v.get("type").and_then(Value::as_str) == Some("result");
                            handle_claude_line(&v, emitter, &mut state).await?;
                            if is_result {
                                unsent = None;
                                *stdin_arc.lock().await = None;
                            }
                        }
                    }
                }
            }
        }
        // 不再说话了，但可能还没退出
        let exit = async {
            let status = child.wait().await?;
            Ok((status, stderr_handle.await.unwrap_or_default()))
        };
        tokio::select! {
            _ = process::cancelled(&mut cancel_rx) => bail!("cancelled by user"),
            exit = exit => exit,
        }
    }
    .await;
    state.retries.settle(emitter).await;
    let (status, stderr_text) = match run {
        Ok(exit) => exit,
        // 用户点了停止，或者中途出错不再听它说话：都不能让它和它的命令继续在后台改东西
        Err(e) => {
            process::stop(&mut child).await;
            return Err(e);
        }
    };

    let resumed = ctx.provider_session_id.is_some();
    if resumed && !status.success() && (state.session_gone || stderr_text.contains(SESSION_GONE_TEXT)) {
        return Ok(Finished::SessionGone);
    }
    if let Some(error) = state.error {
        bail!(error);
    }
    if !status.success() {
        let clue = Some(stderr_text).filter(|text| !text.trim().is_empty()).or(unsent);
        bail!(unexpected_exit("Claude", status, &clue.unwrap_or_default()));
    }
    if let Some(unsent) = unsent {
        bail!(unsent);
    }
    Ok(Finished::Done)
}

/// 接口报错的类别对应的说明。认不出来的返回 None，直接显示 CLI 的原话
fn api_error_advice(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "authentication_failed" | "oauth_org_not_allowed" => {
            "Claude 没有登录，或者登录已经失效。在终端运行 claude，输入 /login 重新登录后再试；\
             用 API Key 的话，检查它是否正确。"
        }
        "billing_error" => "Claude 账户的付款或余额有问题，处理好之后再试。",
        "rate_limit" => "用得太频繁，或者额度已经用完，过一会儿再试。",
        "overloaded" => "Claude 的服务现在太忙，过一会儿再试。",
        "server_error" => "Claude 的服务暂时出错了，过一会儿再试。",
        "model_not_found" => "这个模型用不了，在输入框下方换一个再试。",
        _ => return None,
    })
}

/// 正在重试的是什么错，后面接「，正在重试」
fn retry_reason(event: &Value) -> String {
    let status = event.get("error_status").and_then(Value::as_u64);
    let what = match event.get("error").and_then(Value::as_str).unwrap_or_default() {
        "authentication_failed" | "oauth_org_not_allowed" => "Claude 登录无效",
        "rate_limit" => "请求太频繁或额度用完",
        "overloaded" => "Claude 的服务太忙",
        _ if status.is_none() => "连不上 Claude 的服务",
        _ => "Claude 的服务出错",
    };
    match status {
        Some(status) => format!("{what}（{status}）"),
        None => what.to_string(),
    }
}

/// 一轮以失败告终时，说清是什么原因
fn failure_reason(result: &Value, api_error: Option<&str>) -> String {
    let text = |key: &str| result.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let mut original = text("result").to_string();
    if original.is_empty() {
        let errors = result.get("errors").and_then(Value::as_array);
        let errors: Vec<&str> = errors.into_iter().flatten().filter_map(Value::as_str).collect();
        original = errors.join("\n");
    }
    let status = result.get("api_error_status").and_then(Value::as_u64);
    let advice = match (text("terminal_reason"), text("subtype"), api_error) {
        ("prompt_too_long", ..) => Some(
            "对话太长，超出了模型一次能处理的长度。发送 /compact 压缩之前的对话，或者新建一个任务。",
        ),
        (_, "error_max_turns", _) => Some("连续操作的次数到了上限，Claude 停了下来。可以发消息让它接着做。"),
        (_, "error_max_budget_usd", _) => Some("花费到了设定的上限，Claude 停了下来。"),
        // 登录没问题，是请求本身不被允许，CLI 也归在登录失败里。重新登录没有用
        (_, _, Some("authentication_failed")) if text("api_error") == "request_forbidden" => Some(
            "Claude 的服务拒绝了这个请求。检查网络或代理的出口地区，以及账号或 API Key 有没有相应的权限。",
        ),
        // 根本没连上时没有状态码，CLI 却也归在 server_error 里；太忙的 529 也是
        (_, _, Some("server_error")) if status.is_none() => {
            Some("连不上 Claude 的服务，检查网络或代理后再试。")
        }
        (_, _, Some("server_error")) if status == Some(529) => api_error_advice("overloaded"),
        (_, _, Some(kind)) => api_error_advice(kind),
        _ => None,
    };
    match (advice, original.as_str()) {
        (None, "") => "Claude 报错了，但没有说明原因。".into(),
        _ => explain_error(advice, &original),
    }
}

/// 从 AskUserQuestion 的参数里取出问题。认不出来时返回空
fn parse_questions(input: &Value) -> Vec<Question> {
    let text = |value: &Value, key: &str| {
        value.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
    };
    let questions = input.get("questions").and_then(Value::as_array);
    questions
        .into_iter()
        .flatten()
        .map(|question| Question {
            question: text(question, "question"),
            header: text(question, "header"),
            options: question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|option| QuestionOption { label: text(option, "label"), description: text(option, "description") })
                .filter(|option| !option.label.is_empty())
                .collect(),
            multi_select: question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            answer: None,
        })
        .collect()
}

/// 把回答填进 AskUserQuestion 的参数，CLI 按问题的原文对应。一个都没答时，CLI 会告诉 Agent 用户没有回答
fn with_answers(mut input: Value, answered: &[Question]) -> Value {
    let originals = input.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
    let answers: serde_json::Map<String, Value> = originals
        .iter()
        .zip(answered)
        .filter_map(|(original, question)| {
            let key = original.get("question")?.as_str()?.to_string();
            Some((key, Value::from(question.answer.clone()?)))
        })
        .collect();
    if let Some(input) = input.as_object_mut() {
        input.insert("answers".into(), answers.into());
    }
    input
}

/// Claude Code 存放设置和会话记录的目录
fn claude_home() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => Some(dir.into()),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude")),
    }
}

/// 会话记录按 `projects/工作目录/会话id.jsonl` 存放
fn find_transcript(projects: &Path, session_id: &str) -> Option<PathBuf> {
    let name = format!("{session_id}.jsonl");
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|project| project.path().join(&name))
        .find(|path| path.is_file())
}

async fn image_block(path: &Path) -> Result<Value> {
    let media_type = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => bail!("不支持这种图片：{}", path.display()),
    };
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("图片读不出来：{}", path.display()))?;
    Ok(serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": media_type,
            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }))
}

fn spawn_control_handler(
    v: Value,
    emitter: TurnEmitter,
    stdin_arc: Arc<Mutex<Option<ChildStdin>>>,
    cancel_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let req_id = v
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let req = v.get("request").cloned().unwrap_or(Value::Null);
        let subtype = req.get("subtype").and_then(Value::as_str).unwrap_or("");

        if subtype != "can_use_tool" {
            return;
        }

        let tool_name = req
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let orig_input = req
            .get("input")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let questions = if tool_name == QUESTION_TOOL { parse_questions(&orig_input) } else { Vec::new() };

        let (decision, updated_input) = if questions.is_empty() {
            let desc = format!("{tool_name}: {orig_input}");
            let decision = emitter.request_approval(&tool_name, &desc, cancel_rx.clone()).await;
            (decision.unwrap_or(ApprovalDecision::Deny), orig_input)
        } else {
            // 跳过也算「允许」：没有回答的问题 CLI 自己会说明
            match emitter.ask_questions(&tool_name, questions, cancel_rx.clone()).await {
                Ok(answered) => (ApprovalDecision::AllowOnce, with_answers(orig_input, &answered)),
                Err(_) => (ApprovalDecision::Deny, orig_input),
            }
        };
        // 用户点了停止：一回答，CLI 就会接着做这条消息里剩下的操作，还会记成是用户拒绝的
        if *cancel_rx.borrow() {
            return;
        }

        let reply = match decision {
            ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => serde_json::json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {
                        "behavior": "allow",
                        "updatedInput": updated_input
                    }
                }
            }),
            ApprovalDecision::Deny | ApprovalDecision::Pending => serde_json::json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {
                        "behavior": "deny",
                        "message": "Denied by user in agent-orch"
                    }
                }
            }),
        };

        let _ = write_stdin_line(&stdin_arc, &reply).await;
    });
}

async fn write_stdin_line(stdin_arc: &Arc<Mutex<Option<ChildStdin>>>, val: &Value) -> Result<()> {
    let mut guard = stdin_arc.lock().await;
    let Some(stdin) = guard.as_mut() else {
        return Ok(());
    };
    let line = format!("{}\n", serde_json::to_string(val)?);
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

/// 主对话最近一次模型调用，用来算上下文窗口占用了多少
#[derive(Default)]
struct ModelCall {
    model: String,
    usage: serde_json::Map<String, Value>,
}

impl ModelCall {
    /// 看一条流式事件，用量有更新时返回现在占用的 token 数。
    /// 开头（`message_start`）带着提示词的用量，结尾（`message_delta`）补上输出的
    fn observe(&mut self, event: &Value) -> Option<u64> {
        let usage = match event.get("type")?.as_str()? {
            "message_start" => {
                let message = event.get("message")?;
                self.model = message.get("model")?.as_str()?.to_string();
                self.usage.clear();
                message.get("usage")?
            }
            "message_delta" => event.get("usage")?,
            _ => return None,
        };
        let known = usage.as_object()?.iter().filter(|(_, value)| !value.is_null());
        self.usage.extend(known.map(|(key, value)| (key.clone(), value.clone())));

        // 一条消息背后可能调用了好几次模型，外层是它们的总和，最后一次才是现在的占用
        let last = self.usage.get("iterations").and_then(Value::as_array).and_then(|all| all.last());
        let count = |key: &str| {
            last.map_or_else(|| self.usage.get(key), |call| call.get(key)).and_then(Value::as_u64).unwrap_or(0)
        };
        let tokens = count("input_tokens")
            + count("cache_read_input_tokens")
            + count("cache_creation_input_tokens")
            + count("output_tokens");
        (tokens > 0).then_some(tokens)
    }

    /// 从一轮的 `result` 里找这个模型的窗口大小。子任务可能用了别的模型，也列在里面
    fn window(&self, result: &Value) -> Option<u64> {
        let models = result.get("modelUsage")?.as_object()?;
        let (_, usage) = models.iter().find(|(name, usage)| {
            **name == self.model
                || usage.get("canonicalModel").and_then(Value::as_str) == Some(&self.model)
        })?;
        usage.get("contextWindow")?.as_u64()
    }
}

async fn handle_claude_line(v: &Value, emitter: &TurnEmitter, state: &mut TurnState) -> Result<()> {
    let msg_type = v.get("type").and_then(Value::as_str).unwrap_or("");
    // 子任务的消息也混在里面，带着是哪个工具调用发起的
    let from_subagent = v.get("parent_tool_use_id").is_some_and(|id| !id.is_null());
    match msg_type {
        "system" if v.get("subtype").and_then(Value::as_str) == Some("api_retry") => {
            let number = |key: &str| v.get(key).and_then(Value::as_u64);
            let count = number("attempt").map(|attempt| (attempt, number("max_retries")));
            state.retries.retrying(emitter, &retry_reason(v), count).await?;
        }
        "system" => {
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                emitter.set_provider_session_id(sid.to_string()).await?;
            }
            if v.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                // 只算了摘要，没算每次都要带上的系统提示词，下次调用模型时会更正
                let left = v.pointer("/compact_metadata/post_tokens").and_then(Value::as_u64);
                emitter.report_context(left, None).await;
                emitter
                    .emit_notice("info", "已压缩之前的对话，Agent 之后只看得到摘要")
                    .await?;
            }
        }
        // `/clear`：CLI 换了一个新会话，之后的轮次从新会话继续
        "conversation_reset" => {
            emitter.report_context(Some(0), None).await;
            emitter
                .emit_notice("info", "已清空上下文，Agent 不再记得上面的对话")
                .await?;
        }
        "assistant" => {
            state.retries.settle(emitter).await;
            if !from_subagent {
                state.api_error = v.get("error").and_then(Value::as_str).map(str::to_string);
            }
            if let Some(text) = local_command_output(v) {
                emitter.start_assistant_text(text, false).await?;
            }
        }
        "stream_event" => {
            let Some(ev) = v.get("event") else {
                return Ok(());
            };
            // 又有回应了
            state.retries.settle(emitter).await;
            // 子任务有自己的上下文，不算在内
            if !from_subagent {
                if let Some(tokens) = state.last_call.observe(ev) {
                    emitter.report_context(Some(tokens), None).await;
                }
            }
            let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
            let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);

            match ev_type {
                "content_block_start" => {
                    let Some(cb) = ev.get("content_block") else {
                        return Ok(());
                    };
                    match cb.get("type").and_then(Value::as_str).unwrap_or("") {
                        "thinking" => {
                            let item_id = emitter.start_thinking(String::new(), true).await?;
                            state.active_blocks.insert(idx, ActiveBlock::Thinking(item_id));
                        }
                        "text" => {
                            let item_id = emitter.start_assistant_text(String::new(), true).await?;
                            state.active_blocks.insert(idx, ActiveBlock::Text(item_id));
                        }
                        "tool_use" => {
                            let call_id = cb
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_string();
                            let name = cb
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            let item_id = emitter
                                .start_tool_call(call_id.clone(), name, serde_json::json!({}))
                                .await?;
                            state.tool_calls_by_id.insert(call_id, item_id.clone());
                            state.active_blocks.insert(
                                idx,
                                ActiveBlock::ToolUse {
                                    item_id,
                                    input_buf: String::new(),
                                },
                            );
                        }
                        _ => {}
                    }
                }
                "content_block_delta" => {
                    let Some(delta) = ev.get("delta") else {
                        return Ok(());
                    };
                    let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                    match (state.active_blocks.get_mut(&idx), delta_type) {
                        (Some(ActiveBlock::Thinking(item_id)), "thinking_delta") => {
                            if let Some(txt) = delta.get("thinking").and_then(Value::as_str) {
                                emitter
                                    .append_delta(item_id, DeltaField::ThinkingText, txt.into(), false)
                                    .await?;
                            }
                        }
                        (Some(ActiveBlock::Text(item_id)), "text_delta") => {
                            if let Some(txt) = delta.get("text").and_then(Value::as_str) {
                                emitter
                                    .append_delta(item_id, DeltaField::AssistantText, txt.into(), false)
                                    .await?;
                            }
                        }
                        (Some(ActiveBlock::ToolUse { input_buf, .. }), "input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                input_buf.push_str(part);
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    if let Some(block) = state.active_blocks.remove(&idx) {
                        match block {
                            ActiveBlock::Thinking(item_id) => {
                                emitter
                                    .finalize_text_item(&item_id, DeltaField::ThinkingText)
                                    .await?;
                            }
                            ActiveBlock::Text(item_id) => {
                                emitter
                                    .finalize_text_item(&item_id, DeltaField::AssistantText)
                                    .await?;
                            }
                            ActiveBlock::ToolUse { item_id, input_buf } => {
                                let parsed = serde_json::from_str::<Value>(&input_buf).ok();
                                emitter
                                    .update_tool_call(&item_id, parsed, ToolStatus::Running, None)
                                    .await?;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        "user" => {
            if let Some(contents) = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for block in contents {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let call_id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if let Some(item_id) = state.tool_calls_by_id.get(call_id) {
                            let is_error =
                                block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            let out_text = extract_tool_result_text(block.get("content"));
                            emitter
                                .update_tool_call(
                                    item_id,
                                    None,
                                    if is_error {
                                        ToolStatus::Failed
                                    } else {
                                        ToolStatus::Succeeded
                                    },
                                    Some(out_text),
                                )
                                .await?;
                        }
                    }
                }
            }
        }
        "result" => {
            let startup_failure = v.get("startup_failure_reason").and_then(Value::as_str);
            if startup_failure == Some("resume_target_not_found") {
                state.session_gone = true;
            }
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                emitter.set_provider_session_id(sid.to_string()).await?;
            }
            if let Some(window) = state.last_call.window(v) {
                emitter.report_context(None, Some(window)).await;
            }
            let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            state.error = is_err.then(|| failure_reason(v, state.api_error.as_deref()));
        }
        _ => {}
    }
    Ok(())
}

fn extract_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_turn_says_what_went_wrong_and_what_to_do() {
        let reason = |result: Value, kind: Option<&str>| failure_reason(&result, kind);
        let api = |status: Value, text: &str| {
            serde_json::json!({ "subtype": "success", "result": text, "terminal_reason": "api_error", "api_error_status": status })
        };
        let login = reason(api(Value::Null, "Not logged in · Please run /login"), Some("authentication_failed"));
        assert!(login.starts_with("Claude 没有登录") && login.ends_with("\nNot logged in · Please run /login"), "{login}");
        // 登录没问题、是请求不被允许的，不能让人白白重新登录；登录被撤销的也是 403
        let refused = |api_error: &str| {
            let mut result = api(403.into(), "x");
            result["api_error"] = api_error.into();
            reason(result, Some("authentication_failed"))
        };
        assert!(refused("request_forbidden").starts_with("Claude 的服务拒绝了这个请求"));
        assert!(refused("token_revoked").starts_with("Claude 没有登录，或者登录已经失效"));
        let limit = reason(api(429.into(), "resets 3pm"), Some("rate_limit"));
        assert!(limit.contains("额度") && limit.ends_with("\nresets 3pm"));
        // 同样归在 server_error 里的三种情况
        assert!(reason(api(500.into(), "x"), Some("server_error")).starts_with("Claude 的服务暂时出错了"));
        assert!(reason(api(529.into(), "x"), Some("server_error")).starts_with("Claude 的服务现在太忙"));
        assert!(reason(api(Value::Null, "x"), Some("server_error")).starts_with("连不上"));
        let long = serde_json::json!({ "result": "Prompt is too long", "terminal_reason": "prompt_too_long" });
        assert!(reason(long, Some("invalid_request")).contains("/compact"));

        // 没有归类的原样显示；原因可能在 errors 里；什么都没说也不能是空的
        assert_eq!(reason(api(400.into(), "bad request"), Some("invalid_request")), "bad request");
        let errors = serde_json::json!({ "subtype": "error_during_execution", "errors": ["一", "二"] });
        assert_eq!(reason(errors, None), "一\n二");
        assert!(!reason(serde_json::json!({ "subtype": "error_during_execution" }), None).is_empty());
    }

    #[test]
    fn retries_say_what_is_failing() {
        let reason = |status: Value, error: &str| {
            retry_reason(&serde_json::json!({ "error_status": status, "error": error }))
        };
        assert_eq!(reason(529.into(), "overloaded"), "Claude 的服务太忙（529）");
        assert_eq!(reason(500.into(), "server_error"), "Claude 的服务出错（500）");
        assert_eq!(reason(Value::Null, "unknown"), "连不上 Claude 的服务");
    }

    #[test]
    fn answers_go_back_next_to_the_questions_they_belong_to() {
        let input = serde_json::json!({ "questions": [
            { "question": "用哪个数据库？", "header": "数据库", "multiSelect": false,
              "options": [{ "label": "SQLite", "description": "一个文件" }, { "label": "Postgres" }] },
            { "question": "还要什么？", "multiSelect": true, "options": [{ "label": "测试" }] },
        ], "metadata": { "source": "x" } });
        let mut questions = parse_questions(&input);
        assert_eq!((questions.len(), questions[0].options.len(), questions[1].multi_select), (2, 2, true));
        assert_eq!(questions[0].options[0].description, "一个文件");

        // 只答了一个：没答的不出现，其余参数原样带回去
        questions[1].answer = Some("测试, 文档".into());
        let replied = with_answers(input.clone(), &questions);
        assert_eq!(replied["answers"], serde_json::json!({ "还要什么？": "测试, 文档" }));
        assert_eq!((&replied["questions"], &replied["metadata"]), (&input["questions"], &input["metadata"]));

        // 认不出来的参数按普通审批处理
        assert!(parse_questions(&serde_json::json!({ "question": "?" })).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_reason_for_not_starting_survives_a_message_that_could_not_be_sent() {
        // 图片比管道的缓冲大，没等送完它就退出了
        let run = async |cli: &str| {
            let turn = crate::adapters::testing::Turn::start(cli, "old").await;
            let image = turn.cli.with_extension("png");
            std::fs::write(&image, vec![0; 3 << 20]).unwrap();
            let ctx = AdapterContext { attachments: vec![image], ..turn.context("看图") };
            let (_cancel, cancel_rx) = watch::channel(false);
            let ran = run_turn_with(&turn.cli, ctx, turn.emitter.clone(), cancel_rx).await;
            turn.finish().await;
            ran.err().map(|e| format!("{e:#}"))
        };
        let error = run("#!/bin/sh\necho \"error: argument 'bogus' is invalid\" >&2\nexit 1\n").await.unwrap();
        assert_eq!(error, "Claude 意外退出（退出码 1）\nerror: argument 'bogus' is invalid");
        // 什么都没说，至少说明消息没送到
        for exit in [0, 1] {
            let error = run(&format!("#!/bin/sh\nexit {exit}\n")).await.unwrap();
            assert!(error.contains("消息没能送给 Claude"), "{error}");
        }
        // 说了结果的以结果为准
        let done = run(r#"#!/bin/sh
echo '{"type":"result","subtype":"success","is_error":false,"result":""}'
"#);
        assert_eq!(done.await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_task_goes_on_in_a_new_session_when_the_old_one_is_gone() {
        // 带着会话来的一律说找不到，和真的 CLI 一样；不带的正常回答
        let cli = r#"#!/bin/sh
case "$*" in
  *--resume*) echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"old","errors":["No conversation found with session ID: old"],"startup_failure_reason":"resume_target_not_found"}'; exit 1;;
esac
echo '{"type":"system","subtype":"init","session_id":"new"}'
echo '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"好的"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_stop","index":0}}'
echo '{"type":"result","subtype":"success","is_error":false,"session_id":"new","result":"好的"}'
"#;
        let turn = crate::adapters::testing::Turn::start(cli, "old").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        run_turn_with(&turn.cli, turn.context("接着做"), turn.emitter.clone(), cancel_rx).await.unwrap();
        let (session, said) = turn.finish().await;
        assert_eq!(session.as_deref(), Some("new"));
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("找不到这个任务之前的会话") && said[1] == "好的", "{said:?}");
    }

    #[test]
    fn context_usage_follows_the_last_call_of_the_main_conversation() {
        let mut call = ModelCall::default();
        let start = |model: &str, prompt: u64| {
            serde_json::json!({ "type": "message_start", "message": { "model": model, "usage": {
                "input_tokens": 3, "cache_creation_input_tokens": 1000,
                "cache_read_input_tokens": prompt, "output_tokens": 1
            }}})
        };
        let delta = |usage: Value| serde_json::json!({ "type": "message_delta", "usage": usage });

        // 刚开始就知道提示词占了多少，结束时加上输出
        assert_eq!(call.observe(&start("claude-opus-5-6", 49_000)), Some(50_004));
        assert_eq!(call.observe(&serde_json::json!({ "type": "content_block_stop", "index": 0 })), None);
        assert_eq!(call.observe(&delta(serde_json::json!({ "output_tokens": 97 }))), Some(50_100));
        let full = serde_json::json!({
            "input_tokens": null, "cache_read_input_tokens": 90_000, "output_tokens": 600,
            "iterations": [
                { "input_tokens": 1, "cache_read_input_tokens": 40_000, "output_tokens": 500 },
                { "input_tokens": 2, "cache_read_input_tokens": 50_000, "output_tokens": 100 }
            ]
        });
        assert_eq!(call.observe(&delta(full)), Some(50_102));
        // 下一次调用从头算起
        assert_eq!(call.observe(&start("claude-opus-5-6", 60_000)), Some(61_004));

        let result = |main: Value| {
            serde_json::json!({ "type": "result", "modelUsage": {
                "claude-haiku-5-5": { "contextWindow": 200_000, "canonicalModel": "claude-haiku-5-5" },
                "claude-opus-5-6[1m]": main
            }})
        };
        let main = serde_json::json!({ "contextWindow": 1_000_000, "canonicalModel": "claude-opus-5-6" });
        assert_eq!(call.window(&result(main)), Some(1_000_000));
        // 对不上号时宁可不知道，也不拿子任务的窗口来算
        assert_eq!(call.window(&result(serde_json::json!({ "contextWindow": 1_000_000 }))), None);
        assert_eq!(ModelCall::default().window(&Value::Null), None);
    }

    #[test]
    fn models_come_from_the_initialize_response() {
        let init = serde_json::json!({
            "models": [
                {
                    "value": "default",
                    "displayName": "Default (recommended)",
                    "description": "Opus 5.6 · For complex work",
                    "supportsEffort": true,
                    "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                },
                { "value": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5" },
                { "displayName": "no id, skipped" }
            ]
        });
        let models = parse_models(&init);
        assert_eq!(models.len(), 2);

        assert_eq!(models[0].id, "default");
        assert_eq!(models[0].display_name, "Default (recommended)");
        assert!(models[0].is_default);
        let efforts: Vec<_> = models[0].reasoning_efforts.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(efforts, ["low", "medium", "high", "xhigh", "max"]);

        assert_eq!(models[1].display_name, "Haiku 4.5");
        assert!(!models[1].is_default);
        assert!(models[1].reasoning_efforts.is_empty());
    }

    #[test]
    fn the_default_entry_shows_what_the_user_settings_really_select() {
        let init = serde_json::json!({
            "models": [
                {
                    "value": "default", "resolvedModel": "claude-opus-5-6",
                    "displayName": "Default (recommended)", "description": "Opus 5.6 · For complex work",
                    "supportedEffortLevels": ["low", "medium", "high"]
                },
                { "value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6" },
                { "value": "fable", "resolvedModel": "claude-fable-5-2", "displayName": "Fable 5.2" }
            ]
        });
        let mut model = parse_models(&init).remove(0);

        // 用户在设置里选了 fable：不是说明里写的 Opus
        let applied = serde_json::json!({ "model": "claude-fable-5-2", "effort": "high" });
        describe_default_model(&mut model, &init, &applied);
        set_default_effort(&mut model, &applied);
        assert_eq!(model.id, "default");
        assert_eq!(model.display_name, "默认（Fable 5.2）");
        assert!(!model.description.contains("Opus"));
        assert_eq!(model.default_reasoning_effort.as_deref(), Some("high"));

        // 不在列表里的模型显示它的 id；报告了模型不支持的强度就当作不知道
        let applied = serde_json::json!({ "model": "my-model", "effort": "ultra" });
        describe_default_model(&mut model, &init, &applied);
        set_default_effort(&mut model, &applied);
        assert_eq!(model.display_name, "默认（my-model）");
        assert_eq!(model.default_reasoning_effort, None);

        // 什么都没查到：保留 CLI 自己的叫法
        let mut model = parse_models(&init).remove(0);
        describe_default_model(&mut model, &init, &Value::Null);
        assert_eq!(model.display_name, "Default (recommended)");
    }

    #[test]
    fn commands_come_from_the_initialize_response() {
        let init = serde_json::json!({
            "commands": [
                {
                    "name": "compact",
                    "description": "Clear conversation history but keep a summary in context",
                    "menuDescription": "Free up context",
                    "argumentHint": "<instructions>",
                    "builtin": true
                },
                {
                    "name": "find-skills",
                    "description": "Helps users\n  discover skills. (user)",
                    "descriptionEnding": " (user)",
                    "aliases": ["mine:find-skills"],
                    "source": "user"
                },
                { "name": "clear", "description": "Start over", "aliases": ["reset", "new"], "builtin": true },
                { "name": "agents", "description": "(removed) Ask Claude instead", "builtin": true },
                { "name": "extra-usage", "description": "Renamed to /usage-credits", "builtin": true },
                { "name": "__remote-workflow", "description": "internal", "builtin": true },
                { "name": "model", "description": "Set the AI model", "builtin": true },
                { "description": "no name, skipped" }
            ]
        });
        let commands = parse_commands(&init);
        let names: Vec<_> = commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["compact", "find-skills", "clear"]);

        assert_eq!(commands[0].insert, "/compact");
        assert_eq!(commands[0].description, "Free up context");
        assert_eq!(commands[0].argument_hint, "<instructions>");
        assert!(commands[0].builtin);

        assert_eq!(commands[1].description, "Helps users discover skills.");
        assert!(!commands[1].builtin);
        assert!(commands[1].aliases.is_empty());
        assert_eq!(commands[2].aliases, ["reset", "new"]);
    }

    #[test]
    fn only_the_output_of_local_commands_is_taken_from_whole_messages() {
        let message = |model: &str, text: &str| {
            serde_json::json!({
                "type": "assistant",
                "message": { "model": model, "content": [{ "type": "text", "text": text }] }
            })
        };
        assert_eq!(
            local_command_output(&message("<synthetic>", "## Context Usage\n")).as_deref(),
            Some("## Context Usage")
        );
        assert_eq!(local_command_output(&message("<synthetic>", "")), None);
        // 模型的回答已经通过流式事件收到过
        assert_eq!(local_command_output(&message("claude-opus-5-6", "hi")), None);
        // 请求失败也是这种消息，由随后的 result 报告
        let mut failed = message("<synthetic>", "API Error: 401");
        failed["error"] = "authentication_failed".into();
        assert_eq!(local_command_output(&failed), None);
    }

    #[test]
    fn permission_modes_are_read_from_help_and_ordered_by_strictness() {
        let help = r#"
  --model <model>                       Model for the current session.
  --permission-mode <mode>              Permission mode to use for the session
                                        (choices: "acceptEdits", "auto",
                                        "bypassPermissions", "manual",
                                        "dontAsk", "plan", "brandNew")
  --plugin-dir <path>                   Load a plugin (choices: "x")
"#;
        let ids = help_option_values(help, "--permission-mode", "(choices:", ")");
        assert_eq!(
            ids,
            ["acceptEdits", "auto", "bypassPermissions", "manual", "dontAsk", "plan", "brandNew"]
        );

        let modes = describe_access_modes(ids, KNOWN_MODES);
        let ordered: Vec<_> = modes.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ordered,
            ["manual", "acceptEdits", "auto", "plan", "dontAsk", "bypassPermissions", "brandNew"]
        );
        assert_eq!(modes[0].label, "监督");
        // CLI 新增、我们还不认识的模式照样可选，直接显示原始 id
        assert_eq!(modes[6].label, "brandNew");
    }
}
