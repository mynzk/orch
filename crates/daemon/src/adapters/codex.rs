use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use agent_protocol::{
    DeltaField, ItemId, ModelInfo, ProviderId, ProviderInfo, ReasoningEffortInfo, ToolStatus,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

use super::{
    capture_stdout, describe_access_modes, fallback_models, find_binary, help_option_values,
    AdapterContext, AgentAdapter, DiscoveryCache, TurnEmitter,
};

#[derive(Default)]
pub struct CodexAdapter {
    discovery: DiscoveryCache,
}

/// 已知沙箱模式的界面文案和排列顺序；实际列出哪些以 `codex exec --help` 为准
const KNOWN_MODES: &[(&str, &str, &str)] = &[
    ("read-only", "只读", "只能读取文件，不做任何修改"),
    ("workspace-write", "工作区可写", "可以修改项目目录内的文件，其他位置只读"),
    ("danger-full-access", "完全访问", "不启用沙箱，可以执行任意命令、修改任意文件"),
];

/// 单次 model/list 最多翻这么多页，防止服务端游标出错时无限循环
const MAX_MODEL_PAGES: usize = 20;

/// 通过 `codex app-server` 的 JSON-RPC 接口取回当前配置下可用的模型
async fn probe_models(bin: &Path) -> Result<Vec<ModelInfo>> {
    let mut child = Command::new(bin)
        .arg("app-server")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn codex app-server")?;
    let mut stdin = child.stdin.take().context("missing codex stdin")?;
    let stdout = child.stdout.take().context("missing codex stdout")?;

    let exchange = async {
        let mut lines = BufReader::new(stdout).lines();
        let init = serde_json::json!({
            "id": 0,
            "method": "initialize",
            "params": { "clientInfo": {
                "name": env!("CARGO_PKG_NAME"),
                "title": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
            } }
        });
        rpc_call(&mut stdin, &mut lines, 0, &init).await?;
        send_line(&mut stdin, &serde_json::json!({ "method": "initialized" })).await?;

        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 1..=MAX_MODEL_PAGES {
            let params = match &cursor {
                Some(cursor) => serde_json::json!({ "cursor": cursor }),
                None => serde_json::json!({}),
            };
            let request = serde_json::json!({ "id": page, "method": "model/list", "params": params });
            let result = rpc_call(&mut stdin, &mut lines, page as u64, &request).await?;
            models.extend(parse_models(&result));
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        if models.is_empty() {
            bail!("model/list returned no models");
        }
        Ok(models)
    };
    let result = tokio::time::timeout(Duration::from_secs(20), exchange)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for codex app-server"))?;
    let _ = child.kill().await;
    result
}

async fn send_line(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

/// 发出一个请求并等到同 id 的应答；期间穿插的通知一律跳过
async fn rpc_call(
    stdin: &mut ChildStdin,
    lines: &mut Lines<BufReader<ChildStdout>>,
    id: u64,
    request: &Value,
) -> Result<Value> {
    send_line(stdin, request).await?;
    while let Some(line) = lines.next_line().await? {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if v.get("id").and_then(Value::as_u64) != Some(id) || v.get("method").is_some() {
            continue;
        }
        if let Some(err) = v.get("error") {
            bail!("codex app-server error: {err}");
        }
        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
    }
    bail!("codex app-server exited before answering")
}

/// 解析一页 model/list 结果
fn parse_models(result: &Value) -> Vec<ModelInfo> {
    let Some(data) = result.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    data.iter()
        .filter(|m| m.get("hidden").and_then(Value::as_bool) != Some(true))
        .filter_map(|m| {
            let text = |key: &str| m.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            // `model` 是传给 -m 的标识；老版本只有 `id`
            let id = match text("model") {
                model if model.is_empty() => text("id"),
                model => model,
            };
            if id.is_empty() {
                return None;
            }
            let reasoning_efforts: Vec<ReasoningEffortInfo> = m
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
                .map(|efforts| {
                    efforts
                        .iter()
                        .filter_map(|e| {
                            Some(ReasoningEffortInfo {
                                id: e.get("reasoningEffort")?.as_str()?.to_string(),
                                description: e
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            // 不支持推理的模型会报一个不在可选列表里的默认值（如 "none"），当作没有默认
            let default_reasoning_effort = Some(text("defaultReasoningEffort"))
                .filter(|d| reasoning_efforts.iter().any(|e| e.id == *d));
            let display_name = match text("displayName") {
                name if name.is_empty() => id.clone(),
                name => name,
            };
            Some(ModelInfo {
                id,
                display_name,
                description: text("description"),
                reasoning_efforts,
                default_reasoning_effort,
                is_default: m.get("isDefault").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

async fn discover_uncached() -> (ProviderInfo, bool) {
    let bin = find_binary("codex");
    let mut complete = bin.is_some();

    let (models, mode_ids) = match &bin {
        Some(bin) => {
            let (models, help) =
                tokio::join!(probe_models(bin), capture_stdout(bin, &["exec", "--help"]));
            let models = models.unwrap_or_else(|err| {
                tracing::warn!("codex model discovery failed: {err:#}");
                complete = false;
                fallback_models()
            });
            let mode_ids = help
                .map(|help| help_option_values(&help, "--sandbox", "[possible values:", "]"))
                .unwrap_or_default();
            (models, mode_ids)
        }
        None => (fallback_models(), Vec::new()),
    };
    let mode_ids = if mode_ids.is_empty() {
        complete = false;
        KNOWN_MODES.iter().map(|(id, _, _)| id.to_string()).collect()
    } else {
        mode_ids
    };

    let access_modes = describe_access_modes(mode_ids, KNOWN_MODES);
    let default_access_mode = access_modes
        .iter()
        .find(|m| m.id == "workspace-write")
        .or(access_modes.first())
        .map(|m| m.id.clone())
        .unwrap_or_default();

    let info = ProviderInfo {
        id: ProviderId::Codex,
        display_name: "Codex".into(),
        available: bin.is_some(),
        binary_path: bin.map(|p| p.to_string_lossy().to_string()),
        models,
        access_modes,
        default_access_mode,
    };
    (info, complete)
}

#[async_trait]
impl AgentAdapter for CodexAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::Codex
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
        let bin = find_binary("codex")
            .context("codex binary not found in PATH; install Codex CLI first")?;

        let mut cmd = Command::new(bin);
        cmd.arg("exec").arg("-C").arg(&ctx.workdir).arg("--json");

        if !ctx.model.is_empty() && ctx.model != "default" {
            cmd.arg("-m").arg(&ctx.model);
        }
        if !ctx.reasoning_effort.is_empty() && ctx.reasoning_effort != "default" {
            cmd.arg("-c")
                .arg(format!("model_reasoning_effort={}", ctx.reasoning_effort));
        }

        // 访问模式就是 CLI 自己的 --sandbox 取值；为空时沿用 CLI 配置里的默认
        if !ctx.access_mode.is_empty() {
            cmd.arg("--sandbox").arg(&ctx.access_mode);
        }

        if let Some(ref thread_id) = ctx.provider_session_id {
            cmd.arg("resume").arg(thread_id).arg(&ctx.prompt);
        } else {
            cmd.arg(&ctx.prompt);
        }
        // -i 是变长参数，必须放在 prompt 之后，否则会把 prompt 当成图片路径吞掉
        for image in &ctx.attachments {
            cmd.arg("-i").arg(image);
        }

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().context("failed to spawn codex cli")?;
        let stdout = child.stdout.take().context("missing codex stdout")?;
        let stderr = child.stderr.take().context("missing codex stderr")?;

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
        let mut ext_items: HashMap<String, ItemId> = HashMap::new();
        let mut turn_error: Option<String> = None;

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
                            if let Some(err) =
                                handle_codex_line(&v, &emitter, &mut ext_items).await?
                            {
                                turn_error = Some(err);
                            }
                        }
                    }
                }
            }
        }

        let status = child.wait().await?;
        let stderr_text = stderr_handle.await.unwrap_or_default();

        if let Some(err) = turn_error {
            bail!("codex turn failed: {err}");
        }
        if !status.success() {
            if stderr_text.trim().is_empty() {
                bail!("codex exited with status {status}");
            } else {
                bail!("codex exited with status {status}: {}", stderr_text.trim());
            }
        }
        Ok(())
    }
}

async fn handle_codex_line(
    v: &Value,
    emitter: &TurnEmitter,
    ext_items: &mut HashMap<String, ItemId>,
) -> Result<Option<String>> {
    let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
    match ev_type {
        "thread.started" => {
            if let Some(tid) = v.get("thread_id").and_then(Value::as_str) {
                emitter.set_provider_session_id(tid.to_string()).await?;
            }
        }
        "item.started" | "item.updated" | "item.completed" => {
            let Some(item) = v.get("item") else {
                return Ok(None);
            };
            let ext_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("item")
                .to_string();
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            let is_completed = ev_type == "item.completed";

            match kind {
                "reasoning" => {
                    let text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if let Some(item_id) = ext_items.get(&ext_id) {
                        if is_completed {
                            emitter
                                .finalize_text_item(item_id, DeltaField::ThinkingText)
                                .await?;
                        }
                    } else {
                        let item_id = emitter.start_thinking(text, !is_completed).await?;
                        ext_items.insert(ext_id, item_id);
                    }
                }
                "agent_message" => {
                    let text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if let Some(item_id) = ext_items.get(&ext_id) {
                        if is_completed {
                            emitter
                                .finalize_text_item(item_id, DeltaField::AssistantText)
                                .await?;
                        }
                    } else {
                        let item_id = emitter.start_assistant_text(text, !is_completed).await?;
                        ext_items.insert(ext_id, item_id);
                    }
                }
                "command_execution" => {
                    let command = item.get("command").and_then(Value::as_str).unwrap_or("");
                    let input = serde_json::json!({ "command": command });
                    let item_id = if let Some(id) = ext_items.get(&ext_id) {
                        id.clone()
                    } else {
                        let id = emitter
                            .start_tool_call(
                                ext_id.clone(),
                                "command_execution".into(),
                                input.clone(),
                            )
                            .await?;
                        ext_items.insert(ext_id, id.clone());
                        id
                    };
                    if is_completed {
                        let failed = item.get("status").and_then(Value::as_str) == Some("failed")
                            || item.get("exit_code").and_then(Value::as_i64).unwrap_or(0) != 0;
                        let out = item
                            .get("aggregated_output")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        emitter
                            .update_tool_call(
                                &item_id,
                                Some(input),
                                if failed {
                                    ToolStatus::Failed
                                } else {
                                    ToolStatus::Succeeded
                                },
                                Some(out),
                            )
                            .await?;
                    }
                }
                "file_change" | "mcp_tool_call" | "web_search" => {
                    let item_id = if let Some(id) = ext_items.get(&ext_id) {
                        id.clone()
                    } else {
                        let id = emitter
                            .start_tool_call(ext_id.clone(), kind.to_string(), item.clone())
                            .await?;
                        ext_items.insert(ext_id, id.clone());
                        id
                    };
                    if is_completed {
                        emitter
                            .update_tool_call(&item_id, Some(item.clone()), ToolStatus::Succeeded, None)
                            .await?;
                    }
                }
                _ => {}
            }
        }
        "turn.failed" => {
            let msg = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown codex error")
                .to_string();
            return Ok(Some(msg));
        }
        "error" => {
            let msg = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("codex stream error");
            if msg.starts_with("Reconnecting") {
                emitter.emit_notice("info", msg).await?;
            } else {
                return Ok(Some(msg.to_string()));
            }
        }
        _ => {}
    }
    Ok(None)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_come_from_model_list_and_hidden_ones_are_dropped() {
        let result = serde_json::json!({
            "data": [
                {
                    "id": "gpt-x", "model": "gpt-x", "displayName": "GPT-X",
                    "description": "Fast", "hidden": false, "isDefault": true,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "low", "description": "Quick" },
                        { "reasoningEffort": "medium", "description": "Balanced" }
                    ]
                },
                {
                    "id": "plain", "model": "plain", "displayName": "Plain",
                    "hidden": false, "isDefault": false,
                    "defaultReasoningEffort": "none", "supportedReasoningEfforts": []
                },
                { "id": "secret", "model": "secret", "displayName": "Secret", "hidden": true }
            ],
            "nextCursor": null
        });
        let models = parse_models(&result);
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-x", "plain"]);

        assert!(models[0].is_default);
        assert_eq!(models[0].default_reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(models[0].reasoning_efforts[0].description, "Quick");

        // 默认值不在可选列表里：视为该模型没有可调的推理强度
        assert!(models[1].reasoning_efforts.is_empty());
        assert_eq!(models[1].default_reasoning_effort, None);
    }

    #[test]
    fn sandbox_modes_are_read_from_exec_help() {
        let help = r#"
  -s, --sandbox <SANDBOX_MODE>
          Select the sandbox policy to use when executing model-generated shell commands

          [possible values: read-only, workspace-write, danger-full-access]

      --color <COLOR>
          [possible values: always, never, auto]
"#;
        let ids = help_option_values(help, "--sandbox", "[possible values:", "]");
        assert_eq!(ids, ["read-only", "workspace-write", "danger-full-access"]);
    }
}
