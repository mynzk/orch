use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_protocol::{
    ApprovalDecision, DeltaField, ItemId, ModelInfo, ProviderId, ProviderInfo,
    ReasoningEffortInfo, ToolStatus,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{watch, Mutex};

use super::{
    capture_stdout, describe_access_modes, fallback_models, find_binary, help_option_values,
    AdapterContext, AgentAdapter, DiscoveryCache, TurnEmitter,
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

const INIT_REQUEST_ID: &str = "discover-models";

/// 通过 stream-json 的初始化握手取回 CLI 当前账号可用的模型。
/// 握手不产生模型调用，拿到应答后立即结束进程。
async fn probe_models(bin: &Path) -> Result<Vec<ModelInfo>> {
    let mut child = Command::new(bin)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn claude cli")?;
    // stdin 要一直留到拿到应答：提前关闭会让 CLI 认为输入结束而直接退出
    let mut stdin = child.stdin.take().context("missing claude stdin")?;
    let stdout = child.stdout.take().context("missing claude stdout")?;

    let request = serde_json::json!({
        "type": "control_request",
        "request_id": INIT_REQUEST_ID,
        "request": { "subtype": "initialize" }
    });
    stdin.write_all(format!("{request}\n").as_bytes()).await?;
    stdin.flush().await?;

    let read = async {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) != Some("control_response") {
                continue;
            }
            let response = &v["response"];
            if response["request_id"].as_str() != Some(INIT_REQUEST_ID) {
                continue;
            }
            let models = parse_models(&response["response"]);
            if models.is_empty() {
                bail!("initialize response carried no models");
            }
            return Ok(models);
        }
        bail!("claude exited before answering initialize")
    };
    let result = tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for claude initialize"))?;
    let _ = child.kill().await;
    result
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
                // CLI 不报告各模型的默认强度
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

    async fn run_turn(
        &self,
        ctx: AdapterContext,
        emitter: TurnEmitter,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        let bin = find_binary("claude")
            .context("claude binary not found in PATH; install Claude Code CLI first")?;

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

        let mut child = cmd.spawn().context("failed to spawn claude cli")?;
        let stdout = child.stdout.take().context("missing claude stdout")?;
        let stderr = child.stderr.take().context("missing claude stderr")?;

        let stdin_arc: Arc<Mutex<Option<ChildStdin>>> =
            Arc::new(Mutex::new(child.stdin.take()));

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
            write_stdin_line(&stdin_arc, &init_msg).await?;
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
        let mut active_blocks: HashMap<u64, ActiveBlock> = HashMap::new();
        let mut tool_calls_by_id: HashMap<String, ItemId> = HashMap::new();
        let mut result_error: Option<String> = None;

        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        let _ = child.kill().await;
                        bail!("cancelled by user");
                    }
                }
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
                            if let Some(err) = handle_claude_line(
                                &v,
                                &emitter,
                                &mut active_blocks,
                                &mut tool_calls_by_id,
                            ).await? {
                                result_error = Some(err);
                            }
                            if is_result {
                                *stdin_arc.lock().await = None;
                            }
                        }
                    }
                }
            }
        }

        let status = child.wait().await?;
        let stderr_text = stderr_handle.await.unwrap_or_default();

        if let Some(err) = result_error {
            bail!("claude returned error: {err}");
        }
        if !status.success() {
            if stderr_text.trim().is_empty() {
                bail!("claude exited with status {status}");
            } else {
                bail!("claude exited with status {status}: {}", stderr_text.trim());
            }
        }
        Ok(())
    }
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
        _ => bail!("unsupported image attachment: {}", path.display()),
    };
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("failed to read image attachment {}", path.display()))?;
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
        let desc = format!("{tool_name}: {orig_input}");

        let decision = emitter
            .request_approval(&tool_name, &desc, cancel_rx)
            .await
            .unwrap_or(ApprovalDecision::Deny);

        let reply = match decision {
            ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => serde_json::json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {
                        "behavior": "allow",
                        "updatedInput": orig_input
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

async fn handle_claude_line(
    v: &Value,
    emitter: &TurnEmitter,
    active_blocks: &mut HashMap<u64, ActiveBlock>,
    tool_calls_by_id: &mut HashMap<String, ItemId>,
) -> Result<Option<String>> {
    let msg_type = v.get("type").and_then(Value::as_str).unwrap_or("");
    match msg_type {
        "system" => {
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                emitter.set_provider_session_id(sid.to_string()).await?;
            }
        }
        "stream_event" => {
            let Some(ev) = v.get("event") else {
                return Ok(None);
            };
            let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
            let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);

            match ev_type {
                "content_block_start" => {
                    let Some(cb) = ev.get("content_block") else {
                        return Ok(None);
                    };
                    match cb.get("type").and_then(Value::as_str).unwrap_or("") {
                        "thinking" => {
                            let item_id = emitter.start_thinking(String::new(), true).await?;
                            active_blocks.insert(idx, ActiveBlock::Thinking(item_id));
                        }
                        "text" => {
                            let item_id = emitter.start_assistant_text(String::new(), true).await?;
                            active_blocks.insert(idx, ActiveBlock::Text(item_id));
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
                            tool_calls_by_id.insert(call_id, item_id.clone());
                            active_blocks.insert(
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
                        return Ok(None);
                    };
                    let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                    match (active_blocks.get_mut(&idx), delta_type) {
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
                    if let Some(block) = active_blocks.remove(&idx) {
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
                        if let Some(item_id) = tool_calls_by_id.get(call_id) {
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
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                emitter.set_provider_session_id(sid.to_string()).await?;
            }
            let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            if is_err {
                let msg = v
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown claude error")
                    .to_string();
                return Ok(Some(msg));
            }
        }
        _ => {}
    }
    Ok(None)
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
