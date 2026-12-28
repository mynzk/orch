use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use agent_protocol::{
    CommandInfo, DeltaField, ItemId, ModelInfo, ProviderId, ProviderInfo, ReasoningEffortInfo,
    ToolStatus,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

use super::process;
use super::session_log::SessionLog;
use super::{
    capture_stdout, describe_access_modes, fallback_models, find_binary, help_option_values, one_line,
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

/// 一个 `codex app-server` 进程。只用来查询模型、技能这类信息，不产生模型调用；丢弃时进程随之结束
struct AppServer {
    _child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl AppServer {
    async fn start(bin: &Path, workdir: &Path) -> Result<Self> {
        let mut child = Command::new(bin)
            .arg("app-server")
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn codex app-server")?;
        let stdin = child.stdin.take().context("missing codex stdin")?;
        let stdout = child.stdout.take().context("missing codex stdout")?;
        let mut server = Self {
            _child: child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 0,
        };
        let client = serde_json::json!({ "clientInfo": {
            "name": env!("CARGO_PKG_NAME"),
            "title": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
        } });
        server.call("initialize", client).await?;
        send_line(&mut server.stdin, &serde_json::json!({ "method": "initialized" })).await?;
        Ok(server)
    }

    /// 发出一个请求并等到它的应答；期间穿插的通知一律跳过
    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let request = serde_json::json!({ "id": id, "method": method, "params": params });
        send_line(&mut self.stdin, &request).await?;
        while let Some(line) = self.lines.next_line().await? {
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
}

async fn with_timeout<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(20), work)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for codex app-server"))?
}

/// 取回当前配置下可用的模型
async fn probe_models(bin: &Path) -> Result<Vec<ModelInfo>> {
    with_timeout(async {
        let mut server = AppServer::start(bin, &std::env::temp_dir()).await?;
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_MODEL_PAGES {
            let params = match &cursor {
                Some(cursor) => serde_json::json!({ "cursor": cursor }),
                None => serde_json::json!({}),
            };
            let result = server.call("model/list", params).await?;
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
        // 旧版没有这个查询，那就以模型自己的默认档为准
        match server.call("config/read", serde_json::json!({})).await {
            Ok(result) => apply_configured_effort(&mut models, &result["config"]),
            Err(err) => tracing::warn!("codex config is unknown: {err:#}"),
        }
        Ok(models)
    })
    .await
}

/// 用户在 `config.toml` 里设了推理强度时，不指定强度的任务用的是它，而不是模型自己的默认档。
/// 模型不支持那一档时 Codex 会自行换算，换成哪一档它不报告，就不标默认
fn apply_configured_effort(models: &mut [ModelInfo], config: &Value) {
    let Some(effort) = config["model_reasoning_effort"].as_str() else {
        return;
    };
    for model in models {
        let supported = model.reasoning_efforts.iter().any(|e| e.id == effort);
        model.default_reasoning_effort = supported.then(|| effort.to_string());
    }
}

/// 解析 skills/list 的结果。`codex exec` 没有斜杠指令，技能用 `$名字` 提到就会加载
fn parse_skills(result: &Value) -> Vec<CommandInfo> {
    let skills: Vec<&Value> = result
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|dir| dir.get("skills")?.as_array())
        .flatten()
        .filter(|s| s.get("enabled").and_then(Value::as_bool) != Some(false))
        .collect();
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_string();

    skills
        .iter()
        .filter_map(|skill| {
            let name = text(skill, "name");
            if name.is_empty() {
                return None;
            }
            // 有重名时 Codex 不知道 `$名字` 指哪个，会当成普通文字；带上路径才能认出来
            let path = text(skill, "path");
            let ambiguous = skills.iter().filter(|s| text(s, "name") == name).count() > 1;
            let insert = if ambiguous && !path.is_empty() {
                format!("[${name}]({path})")
            } else {
                format!("${name}")
            };
            let description = [
                skill.get("interface").map(|i| text(i, "shortDescription")),
                Some(text(skill, "shortDescription")),
                Some(text(skill, "description")),
            ]
            .into_iter()
            .flatten()
            .find(|d| !d.is_empty())
            .unwrap_or_default();
            Some(CommandInfo {
                name,
                insert,
                aliases: Vec::new(),
                description: one_line(&description),
                argument_hint: String::new(),
                builtin: false,
            })
        })
        .collect()
}

async fn send_line(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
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

    async fn list_commands(&self, workdir: &Path) -> Result<Vec<CommandInfo>> {
        let bin = find_binary("codex").context("没有检测到 Codex")?;
        with_timeout(async {
            let mut server = AppServer::start(&bin, workdir).await?;
            let params = serde_json::json!({ "cwds": [workdir] });
            Ok(parse_skills(&server.call("skills/list", params).await?))
        })
        .await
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
        // 不是 Git 仓库时 Codex 默认拒绝运行，怕误伤没有版本记录的文件。项目是用户自己选的，访问范围也在界面上定
        cmd.arg("--skip-git-repo-check");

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
        let mut rollout = Rollout::default();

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
                                if let Some(err) =
                                    handle_codex_line(&v, &emitter, &mut ext_items).await?
                                {
                                    turn_error = Some(err);
                                }
                                match v.get("type").and_then(Value::as_str) {
                                    Some("thread.started") => rollout.open(&v),
                                    Some("item.completed") => rollout.report(&emitter).await,
                                    _ => {}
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
        let (status, stderr_text) = match run {
            Ok(exit) => exit,
            // 用户点了停止，或者中途出错不再听它说话：都不能让它和它的命令继续在后台改东西
            Err(e) => {
                process::stop(&mut child).await;
                return Err(e);
            }
        };
        // 最后一次调用的用量可能在最后一条输出之后才写进文件
        rollout.report(&emitter).await;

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

    fn session_log(&self, provider_session_id: &str) -> Option<SessionLog> {
        Some(SessionLog {
            path: find_rollout(&codex_home()?.join("sessions"), provider_session_id)?,
            id_keys: &["session_id", "id"],
        })
    }
}

/// Codex 自己的会话记录。`--json` 输出里只有整个会话累计的用量，看不出上下文占了多少；
/// 每次模型调用的用量和窗口大小只写在这个文件里
#[derive(Default)]
struct Rollout {
    thread_id: Option<String>,
    path: Option<PathBuf>,
}

/// 只读文件末尾这么多。用量每次调用都会写一条，不会离末尾太远
const ROLLOUT_TAIL: u64 = 512 * 1024;

impl Rollout {
    fn open(&mut self, thread_started: &Value) {
        self.thread_id = thread_started.get("thread_id").and_then(Value::as_str).map(str::to_string);
        self.path = None;
    }

    /// 读出最近一次的用量并上报。读不到就算了，不影响这一轮
    async fn report(&mut self, emitter: &TurnEmitter) {
        let Some(thread_id) = self.thread_id.clone() else {
            return;
        };
        let known = self.path.take();
        let read = tokio::task::spawn_blocking(move || {
            let path = known.or_else(|| find_rollout(&codex_home()?.join("sessions"), &thread_id))?;
            let usage = read_tail(&path).ok().and_then(|tail| last_context_usage(&tail));
            Some((path, usage))
        });
        if let Ok(Some((path, usage))) = read.await {
            self.path = Some(path);
            if let Some((tokens, window)) = usage {
                emitter.report_context(Some(tokens), window).await;
            }
        }
    }
}

fn codex_home() -> Option<PathBuf> {
    match std::env::var_os("CODEX_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => Some(dir.into()),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".codex")),
    }
}

/// 会话记录按 `年/月/日/rollout-时间-会话id.jsonl` 存放，从最近的日期找起
fn find_rollout(dir: &Path, thread_id: &str) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path()).collect();
    entries.sort_unstable_by(|a, b| b.cmp(a));
    let suffix = format!("-{thread_id}.jsonl");
    entries.into_iter().find_map(|path| {
        if path.is_dir() {
            return find_rollout(&path, thread_id);
        }
        path.file_name()?.to_str()?.ends_with(&suffix).then_some(path)
    })
}

fn read_tail(path: &Path) -> std::io::Result<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(ROLLOUT_TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    Ok(String::from_utf8_lossy(&tail).into_owned())
}

/// 最近一次模型调用占用的 token 数，以及窗口大小
fn last_context_usage(rollout: &str) -> Option<(u64, Option<u64>)> {
    rollout.lines().rev().filter(|line| line.contains("\"token_count\"")).find_map(|line| {
        let line: Value = serde_json::from_str(line).ok()?;
        let payload = line.get("payload")?;
        if payload.get("type")?.as_str()? != "token_count" {
            return None;
        }
        // 有的记录只更新了账号限额，没有用量
        let tokens = payload.pointer("/info/last_token_usage/total_tokens")?.as_u64()?;
        let window = payload.pointer("/info/model_context_window").and_then(Value::as_u64);
        (tokens > 0).then_some((tokens, window))
    })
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
    fn context_usage_is_read_from_the_end_of_the_session_file() {
        let dir = std::env::temp_dir().join(format!("orch-codex-{}", ItemId::new().as_str()));
        let day = |name: &str| dir.join("2026/12").join(name);
        for (path, id) in [(day("26"), "aaa"), (day("27"), "bbb")] {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(format!("rollout-2026-12-27T18-05-13-{id}.jsonl")), "").unwrap();
        }
        assert_eq!(find_rollout(&dir, "ccc"), None);
        let path = find_rollout(&dir, "aaa").unwrap();
        assert!(path.starts_with(day("26")));

        let count = |total: u64, last: u64| {
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"total_tokens":{total}}},"last_token_usage":{{"total_tokens":{last}}},"model_context_window":258400}}}}}}"#
            )
        };
        let limits_only = r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#;
        let quoted = r#"{"type":"response_item","payload":{"type":"message","text":"\"token_count\""}}"#;
        // 开头的旧记录长到会从中间截断
        let old = format!("{}{}", "好".repeat(ROLLOUT_TAIL as usize / 2), count(1, 1));
        let lines = [old, count(41_000, 16_000), count(58_290, 16_613), limits_only.into(), quoted.into()];
        std::fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(last_context_usage(&read_tail(&path).unwrap()), Some((16_613, Some(258_400))));
        assert_eq!(last_context_usage(limits_only), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_effort_in_the_user_config_is_the_real_default() {
        let result = serde_json::json!({
            "data": [
                {
                    "model": "a", "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }, { "reasoningEffort": "high" }]
                },
                {
                    "model": "b", "defaultReasoningEffort": "low",
                    "supportedReasoningEfforts": [{ "reasoningEffort": "low" }]
                }
            ]
        });
        let defaults = |config: Value| {
            let mut models = parse_models(&result);
            apply_configured_effort(&mut models, &config);
            models.into_iter().map(|m| m.default_reasoning_effort).collect::<Vec<_>>()
        };
        let some = |effort: &str| Some(effort.to_string());
        // 没有设置：模型自己的默认档
        assert_eq!(defaults(serde_json::json!({})), [some("medium"), some("low")]);
        assert_eq!(
            defaults(serde_json::json!({ "model_reasoning_effort": null })),
            [some("medium"), some("low")]
        );
        assert_eq!(
            defaults(serde_json::json!({ "model_reasoning_effort": "high" })),
            [some("high"), None]
        );
    }

    #[test]
    fn skills_are_inserted_the_way_codex_recognises_them() {
        let result = serde_json::json!({
            "data": [{
                "cwd": "/w",
                "skills": [
                    {
                        "name": "pdf:pdf", "description": "Long\ntext", "path": "/p/SKILL.md",
                        "interface": { "shortDescription": "Read PDFs" }, "enabled": true
                    },
                    { "name": "mine", "description": "My\n  skill", "path": "/m/SKILL.md" },
                    { "name": "creator", "description": "user", "path": "/u/SKILL.md" },
                    { "name": "creator", "description": "system", "path": "/s/SKILL.md" },
                    { "name": "off", "description": "x", "path": "/o/SKILL.md", "enabled": false }
                ]
            }]
        });
        let skills = parse_skills(&result);
        let inserts: Vec<_> = skills.iter().map(|s| s.insert.as_str()).collect();
        assert_eq!(
            inserts,
            ["$pdf:pdf", "$mine", "[$creator](/u/SKILL.md)", "[$creator](/s/SKILL.md)"]
        );
        assert_eq!(skills[0].description, "Read PDFs");
        assert_eq!(skills[1].description, "My skill");
        assert!(parse_skills(&Value::Null).is_empty());
    }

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
