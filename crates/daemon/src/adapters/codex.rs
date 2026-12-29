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
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::watch;

use super::process;
use super::session_log::SessionLog;
use super::{
    capture_stdout, describe_access_modes, explain_error, fallback_models, find_binary, help_option_values,
    one_line, unexpected_exit, AdapterContext, AgentAdapter, DiscoveryCache, RetryCount, RetryNotice, TurnEmitter, TurnEnd,
};
use crate::user_env;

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
        let mut child = user_env::command(bin)
            .await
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
    let bin = find_binary("codex").await;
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
        let bin = find_binary("codex").await.context("没有检测到 Codex")?;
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
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnEnd> {
        let bin = find_binary("codex").await.context("没有检测到 Codex。请先安装它，并确认终端里能运行 codex")?;
        // 它的命令都随它一起结束，没有要留在后台的
        run_turn_with(&bin, ctx, emitter, cancel_rx).await.map(|()| TurnEnd::default())
    }

    fn session_log(&self, provider_session_id: &str) -> Option<SessionLog> {
        Some(SessionLog {
            path: find_rollout(&codex_home()?.join("sessions"), provider_session_id)?,
            id_keys: &["session_id", "id"],
        })
    }
}

/// 一个 CLI 进程跑完之后
enum Finished {
    Done,
    /// 要接着聊的会话已经不在了，这条消息还没有送到 Agent 手里
    SessionGone,
}

/// 要接着聊的会话找不到、或者记录坏了读不出来时，CLI 在 stderr 里说的话
const SESSION_GONE_TEXTS: [&str; 2] = ["no rollout found for thread", "failed to read session metadata"];
const SESSION_GONE_NOTICE: &str = "Codex 找不到这个任务之前的会话了，已经换成新会话继续。\
     它不记得上面的对话，需要的背景请再说一遍。";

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

    let mut cmd = user_env::command(bin).await;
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
        cmd.arg("resume").arg(thread_id);
    }
    // 消息从标准输入给它。写在参数里的话，以 `-` 开头的会被当成选项，只有一个 `review` 的会被当成子命令，
    // 太长的根本启动不了
    cmd.arg("-");
    // -i 是变长参数，必须放在 prompt 之后，否则会把 prompt 当成图片路径吞掉
    for image in &ctx.attachments {
        cmd.arg("-i").arg(image);
    }

    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().context("Codex 启动不了")?;
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = ctx.prompt.clone();
        // 不在这里等它读完，不然长消息会让「停止」没有反应。它提前退出时写不进去，原因看它自己怎么说
        tokio::spawn(async move {
            let _ = stdin.write_all(prompt.as_bytes()).await;
        });
    }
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
    let mut started = false;
    let mut retries = RetryNotice::default();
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
                                handle_codex_line(&v, emitter, &mut ext_items, &mut retries).await?
                            {
                                turn_error = Some(err);
                            }
                            match v.get("type").and_then(Value::as_str) {
                                Some("thread.started") => {
                                    started = true;
                                    rollout.open(&v)
                                }
                                Some("item.completed") => rollout.report(emitter).await,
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
    retries.settle(emitter).await;
    let (status, stderr_text) = match run {
        Ok(exit) => exit,
        // 用户点了停止，或者中途出错不再听它说话：都不能让它和它的命令继续在后台改东西
        Err(e) => {
            process::stop(&mut child).await;
            return Err(e);
        }
    };
    // 最后一次调用的用量可能在最后一条输出之后才写进文件
    rollout.report(emitter).await;

    if let Some(err) = turn_error {
        bail!(explain_error(error_advice(&err), &err));
    }
    if !status.success() {
        let resumed = ctx.provider_session_id.is_some() && !started;
        if resumed && SESSION_GONE_TEXTS.iter().any(|text| stderr_text.contains(text)) {
            return Ok(Finished::SessionGone);
        }
        let words = own_words(&stderr_text);
        if let Some(advice) = words.and_then(error_advice) {
            bail!(explain_error(Some(advice), words.unwrap_or_default()));
        }
        bail!(unexpected_exit("Codex", status, words.unwrap_or(&stderr_text)));
    }
    Ok(Finished::Done)
}

/// Codex 的报错只有一句话，没有分类。认得出来的说明该怎么办，认不出来的直接显示原话
fn error_advice(message: &str) -> Option<&'static str> {
    let has = |texts: &[&str]| texts.iter().any(|text| message.contains(text));
    if has(&["401 Unauthorized", "Not logged in", "refresh token"]) {
        Some("Codex 没有登录，或者登录已经失效。在终端运行 codex login 重新登录后再试；用 API Key 的话，检查它是否正确。")
    } else if has(&["usage limit"]) {
        Some("Codex 的额度用完了。")
    } else if has(&["context window"]) {
        Some("对话太长，超出了模型一次能处理的长度。请新建一个任务。")
    } else if has(&["429 Too Many Requests"]) {
        Some("请求太频繁，过一会儿再试。")
    } else if has(&["stream disconnected", "error sending request", "Connection refused"]) {
        Some("和 Codex 的服务断开了，检查网络或代理后再试。")
    } else {
        None
    }
}

/// 启动时 Codex 总会在 stderr 里说几句无关的话，真正的报错从 `Error:` 开始。没有标明的返回 None
fn own_words(stderr: &str) -> Option<&str> {
    let mut offset = 0;
    for line in stderr.split_inclusive('\n') {
        if line.to_ascii_lowercase().starts_with("error:") {
            return Some(&stderr[offset..]);
        }
        offset += line.len();
    }
    None
}

/// Codex 说它在重试：出了什么错，以及第几次、最多几次。不是在重试的返回 None。
/// 服务出错时是 `Reconnecting... 2/5 (unexpected status 500 …)`；
/// 连不上时是 `Reconnecting... waiting for network (…)`，没有次数，会一直试下去
fn parse_reconnect(message: &str) -> Option<(String, Option<RetryCount>)> {
    let rest = message.strip_prefix("Reconnecting")?.trim_start_matches('.').trim_start();
    let (first, others) = rest.split_once(' ').unwrap_or((rest, ""));
    let count = first
        .split_once('/')
        .and_then(|(attempt, limit)| Some((attempt.parse().ok()?, Some(limit.parse().ok()?))));
    let detail = if count.is_some() { others } else { rest }.trim();
    if ["waiting for network", "Connection failed", "error sending request", "Connection refused"]
        .iter()
        .any(|text| detail.contains(text))
    {
        return Some(("连不上 Codex 的服务".into(), count));
    }
    let detail = detail.strip_prefix('(').and_then(|detail| detail.strip_suffix(')')).unwrap_or(detail);
    // 网址对用户没有用，留着只会让提示长得看不清
    let detail = detail.strip_prefix("unexpected status ").unwrap_or(detail);
    let detail = detail.split_once(", url: ").map_or(detail, |(detail, _)| detail);
    let reason = match detail {
        "" => "和 Codex 的服务断开了".into(),
        detail => format!("Codex 的服务出错（{detail}）"),
    };
    Some((reason, count))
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

/// Codex 存放设置和会话记录的目录。在 `spawn_blocking` 里调用
fn codex_home() -> Option<PathBuf> {
    match user_env::var_blocking("CODEX_HOME").filter(|dir| !dir.is_empty()) {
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
    retries: &mut RetryNotice,
) -> Result<Option<String>> {
    let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
    match ev_type {
        "thread.started" => {
            if let Some(tid) = v.get("thread_id").and_then(Value::as_str) {
                emitter.set_provider_session_id(tid.to_string()).await?;
            }
        }
        "turn.started" => emitter.prompt_heard(),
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
            // 又有回应了。重试途中它也会说自己换了连接方式，那不算
            if kind != "error" {
                retries.settle(emitter).await;
            }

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
                        let failed = item.get("status").and_then(Value::as_str) == Some("failed");
                        let status = if failed { ToolStatus::Failed } else { ToolStatus::Succeeded };
                        let reason = item.pointer("/error/message").and_then(Value::as_str);
                        emitter
                            .update_tool_call(
                                &item_id,
                                Some(item.clone()),
                                status,
                                reason.filter(|_| failed).map(str::to_string),
                            )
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
                .unwrap_or("Codex 报错了，但没有说明原因。")
                .to_string();
            return Ok(Some(msg));
        }
        "error" => {
            let msg = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Codex 报错了，但没有说明原因。");
            match parse_reconnect(msg) {
                Some((reason, count)) => retries.retrying(emitter, &reason, count).await?,
                None => return Ok(Some(msg.to_string())),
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
    fn errors_say_what_to_do_and_leave_out_the_noise() {
        let login = "unexpected status 401 Unauthorized: Incorrect API key provided, url: http://x/v1/responses";
        assert!(error_advice(login).unwrap().contains("codex login"));
        assert!(error_advice("You’ve hit your usage limit. Try again at 3pm.").unwrap().contains("额度"));
        assert!(error_advice("Codex ran out of room in the model's context window.").unwrap().contains("新建"));
        assert_eq!(error_advice("something new"), None);

        let retry = |message: &str| parse_reconnect(message).map(|(reason, count)| (reason, count.unwrap_or_default()));
        let refused = "Codex 的服务出错（401 Unauthorized: Incorrect API key provided）".to_string();
        assert_eq!(retry(&format!("Reconnecting... 2/5 ({login})")), Some((refused, (2, Some(5)))));
        assert_eq!(retry("Reconnecting... 1/5"), Some(("和 Codex 的服务断开了".into(), (1, Some(5)))));
        let offline = "Reconnecting... waiting for network (Connection failed: error sending request)";
        assert_eq!(retry(offline), Some(("连不上 Codex 的服务".into(), (0, None))));
        assert_eq!(retry(login), None);

        let stderr = "Reading additional input from stdin...\nWARNING: 无关\nError: 真正的原因\n第二行";
        assert_eq!(own_words(stderr), Some("Error: 真正的原因\n第二行"));
        assert_eq!(own_words("没有标明的"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_task_goes_on_in_a_new_session_when_the_old_one_is_gone() {
        let cli = r#"#!/bin/sh
case "$*" in
  *resume*) echo 'Error: thread/resume: thread/resume failed: no rollout found for thread id old (code -32600)' >&2; exit 1;;
esac
echo '{"type":"thread.started","thread_id":"new"}'
echo '{"type":"error","message":"Reconnecting... 1/5"}'
echo '{"type":"error","message":"Reconnecting... 2/5"}'
echo '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"好的"}}'
echo '{"type":"turn.completed"}'
"#;
        let turn = crate::adapters::testing::Turn::start(cli, "old").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        run_turn_with(&turn.cli, turn.context("接着做"), turn.emitter.clone(), cancel_rx).await.unwrap();
        let (session, said) = turn.finish().await;
        assert_eq!(session.as_deref(), Some("new"));
        assert!(said[0].contains("找不到这个任务之前的会话"), "{said:?}");
        // 重试了两次，只占一条提示
        assert_eq!(said[1..], ["和 Codex 的服务断开了，重试了 2 次", "好的"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn any_message_reaches_codex_as_it_was_written() {
        let cli = r#"#!/bin/sh
dir=$(dirname "$0")
printf '%s\n' "$@" > "$dir/args"
cat > "$dir/message"
echo '{"type":"thread.started","thread_id":"t"}'
echo '{"type":"turn.started"}'
echo '{"type":"turn.completed"}'
"#;
        // 像选项的、像子命令的，还有长得放不进命令行的
        let long = "长".repeat(1 << 20);
        let cases = [("- 先看看\n- 再改", false), ("--help", true), ("review", false), ("review", true), (&long, true)];
        let runs = cases.map(|(message, resumed)| async move {
            let turn = crate::adapters::testing::Turn::start(cli, "old").await;
            let (_cancel, cancel_rx) = watch::channel(false);
            let ctx = AdapterContext {
                provider_session_id: resumed.then(|| "old".into()),
                attachments: vec![PathBuf::from("/tmp/a.png")],
                ..turn.context(message)
            };
            run_turn_with(&turn.cli, ctx, turn.emitter.clone(), cancel_rx).await.unwrap();
            assert!(turn.emitter.was_heard());
            let read = |name: &str| std::fs::read_to_string(turn.cli.with_file_name(name)).unwrap();
            assert!(read("message") == message, "{:.20}", read("message"));
            let args = read("args");
            let tail = if resumed { "\nresume\nold\n-\n-i\n/tmp/a.png\n" } else { "\n-\n-i\n/tmp/a.png\n" };
            assert!(args.ends_with(tail) && args.contains("resume") == resumed, "{args}");
            turn.finish().await;
        });
        futures_util::future::join_all(runs).await;
    }

    /// 用假的 CLI 跑一轮，返回报的错，以及留下的正文和提示
    #[cfg(unix)]
    async fn run_fake(cli: &str) -> (Option<String>, Vec<String>) {
        let turn = crate::adapters::testing::Turn::start(cli, "old").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        let ran = run_turn_with(&turn.cli, turn.context("你好"), turn.emitter.clone(), cancel_rx).await;
        (ran.err().map(|e| format!("{e:#}")), turn.finish().await.1)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn waiting_for_the_network_takes_up_one_notice() {
        // 断网时真的 Codex 就是这样说的：先数着次数重试，换一种连接方式，然后一直等网络
        let cli = r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"t"}'
echo '{"type":"error","message":"Reconnecting... 4/5 (stream disconnected before completion: error sending request for url (https://x/v1))"}'
echo '{"type":"error","message":"Reconnecting... 5/5 (stream disconnected before completion: error sending request for url (https://x/v1))"}'
echo '{"type":"item.completed","item":{"id":"i0","type":"error","message":"Falling back from WebSockets to HTTPS transport."}}'
echo '{"type":"error","message":"Reconnecting... waiting for network (Connection failed: error sending request)"}'
echo '{"type":"error","message":"Reconnecting... waiting for network (Connection failed: error sending request)"}'
echo '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"好的"}}'
echo '{"type":"turn.completed"}'
"#;
        assert_eq!(run_fake(cli).await, (None, vec!["连不上 Codex 的服务，重试了 7 次".into(), "好的".into()]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_login_is_explained_even_when_codex_never_got_going() {
        let cli = "#!/bin/sh\necho 'Reading additional input from stdin...' >&2\n\
            echo 'Error: Not logged in. Run `codex login` or set CODEX_API_KEY.' >&2\nexit 1\n";
        let error = run_fake(cli).await.0.unwrap();
        assert!(error.starts_with("Codex 没有登录") && error.ends_with("set CODEX_API_KEY."), "{error}");
        // 没有标明是报错的话只当线索，不能拿来下结论
        let cli = "#!/bin/sh\necho 'failed to refresh models: error sending request' >&2\nexit 3\n";
        let error = run_fake(cli).await.0.unwrap();
        assert_eq!(error, "Codex 意外退出（退出码 3）\nfailed to refresh models: error sending request");
    }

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
