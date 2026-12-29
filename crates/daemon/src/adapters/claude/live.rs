//! 一个正在运行的 Claude CLI。
//!
//! 通常一轮启动一个，说完就让它退出。但 Agent 可能把命令留在后台（比如开发服务器）：
//! 命令是 CLI 的子进程，结束时也由 CLI 告诉 Agent，所以这时要把 CLI 留着，下一条消息也交给它。
use std::collections::VecDeque;
use std::sync::Mutex as SyncMutex;

use agent_protocol::{BackgroundKind, BackgroundTask, Plan, Session, PLAN_TOOL};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::info;

use super::*;
use crate::adapters::{LiveAgent, LiveNews, TurnEnd};

type Stdin = Arc<Mutex<Option<ChildStdin>>>;

/// 说完一段之后它可能紧接着处理别的，比如刚刚结束的后台命令。这么久没有动静才算停下来了
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 5000 });
/// 换设置时等它答复的时间
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// 出错时最多留下多少行 stderr
const STDERR_LINES: usize = 200;

/// 要接着聊的会话找不到时，这条消息还没有送到 Agent 手里
pub(super) enum Finished {
    Done(TurnEnd),
    SessionGone,
}

/// 权限现在是什么状态，决定怎么答复它的询问
#[derive(Default)]
struct Access {
    /// CLI 现在的模式。Agent 自己也能进入「计划」再出来
    mode: String,
    /// 用户给这个任务选的模式
    chosen: String,
}

/// 正在问用户的一件事
struct Asking {
    /// 告诉它不用等答复了
    withdraw: watch::Sender<bool>,
    task: JoinHandle<()>,
}

pub(super) struct LiveCli {
    child: Child,
    /// 开着的时候 CLI 会一直等下一条消息，关掉它就在做完手上的事之后退出
    stdin: Stdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// 已经读出来、还没有处理的
    unread: VecDeque<Value>,
    stderr: JoinHandle<String>,
    workdir: PathBuf,
    session_id: Option<String>,
    /// 接着之前的会话聊
    resumed: bool,
    model: String,
    effort: String,
    /// 启动时说好了，要用户许可的操作都来问我们
    asks: bool,
    access: Arc<SyncMutex<Access>>,
    /// 还在等用户答复的询问
    waiting: Arc<SyncMutex<HashMap<String, Asking>>>,
    background: Vec<BackgroundTask>,
    /// 留在后台的哪些刚刚结束，还没有告诉用户
    ended: Vec<String>,
    /// 有几件事结束了、它还没有开始回应。手上的话说完后，每一件它都会马上接着说一段（可能是空的）
    unanswered: usize,
    /// 到这时还没有动静就让它退出
    quiet_at: Option<Instant>,
    last_call: ModelCall,
    requests: usize,
}

/// 启动 CLI 并把这条消息交给它，一直听到说完
pub(super) async fn run_once(
    bin: &Path,
    ctx: &AdapterContext,
    emitter: &TurnEmitter,
    cancel_rx: watch::Receiver<bool>,
) -> Result<Finished> {
    let message = user_message(ctx).await?;
    let cli = Box::new(LiveCli::start(bin, ctx).await?);
    // 送不进去说明它已经退出了。为什么退出，看它接下来说了什么
    let sent = cli.write(&message).await;
    let unsent = sent.err().map(|e| format!("消息没能送给 Claude：{e:#}"));
    cli.listen(emitter, cancel_rx, false, unsent).await
}

impl LiveCli {
    async fn start(bin: &Path, ctx: &AdapterContext) -> Result<Self> {
        // 会向用户征求许可的模式下，由我们接管权限询问并转成界面上的审批卡片
        let asks = asks_for_permission(&ctx.access_mode);
        let mut cmd = user_env::command(bin).await;
        cmd.current_dir(&ctx.workdir).arg("-p").args(["--input-format", "stream-json"]);
        if asks {
            cmd.arg("--permission-prompt-tool").arg("stdio");
        }
        // 访问模式就是 CLI 自己的 --permission-mode 取值；为空时沿用 CLI 的默认
        if !ctx.access_mode.is_empty() {
            cmd.arg("--permission-mode").arg(&ctx.access_mode);
        }
        cmd.args(["--output-format", "stream-json", "--verbose", "--include-partial-messages"]);
        if !ctx.model.is_empty() && ctx.model != "default" {
            cmd.arg("--model").arg(&ctx.model);
        }
        if !ctx.reasoning_effort.is_empty() && ctx.reasoning_effort != "default" {
            cmd.arg("--effort").arg(&ctx.reasoning_effort);
        }
        if let Some(sid) = &ctx.provider_session_id {
            cmd.arg("--resume").arg(sid);
        }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);

        let mut child = cmd.spawn().context("Claude Code 启动不了")?;
        let stdout = child.stdout.take().context("missing claude stdout")?;
        let stderr = child.stderr.take().context("missing claude stderr")?;
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let stderr = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            let mut kept = VecDeque::new();
            while let Ok(Some(line)) = reader.next_line().await {
                kept.push_back(line);
                if kept.len() > STDERR_LINES {
                    kept.pop_front();
                }
            }
            Vec::from(kept).join("\n")
        });
        let access = Access { mode: ctx.access_mode.clone(), chosen: ctx.access_mode.clone() };
        Ok(Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            unread: VecDeque::new(),
            stderr,
            workdir: ctx.workdir.clone(),
            session_id: ctx.provider_session_id.clone(),
            resumed: ctx.provider_session_id.is_some(),
            model: ctx.model.clone(),
            effort: ctx.reasoning_effort.clone(),
            asks,
            access: Arc::new(SyncMutex::new(access)),
            waiting: Arc::default(),
            background: Vec::new(),
            ended: Vec::new(),
            unanswered: 0,
            quiet_at: None,
            last_call: ModelCall::default(),
            requests: 0,
        })
    }

    async fn write(&self, message: &Value) -> Result<()> {
        write_line(&self.stdin, message).await
    }

    /// 下一条输出；它退出了返回 None。可以随时放弃等待
    async fn read(&mut self) -> Result<Option<Value>> {
        match self.unread.pop_front() {
            Some(line) => Ok(Some(line)),
            None => self.read_new().await,
        }
    }

    async fn read_new(&mut self) -> Result<Option<Value>> {
        while let Some(line) = self.lines.next_line().await? {
            if let Ok(line) = serde_json::from_str::<Value>(line.trim()) {
                self.observe(&line);
                return Ok(Some(line));
            }
        }
        Ok(None)
    }

    /// 记下它现在的状态
    fn observe(&mut self, line: &Value) {
        if !matches!(line["type"].as_str(), Some("system" | "result")) || from_subagent(line) {
            return;
        }
        if let Some(id) = line["session_id"].as_str() {
            self.session_id = Some(id.to_string());
        }
        if let Some(mode) = line["permissionMode"].as_str() {
            self.access.lock().unwrap().mode = mode.to_string();
        }
        // 开口时就算回应了一件，不等它说完：说的时候又结束的，它会另外再说一段
        if line["subtype"] == "init" {
            self.unanswered = self.unanswered.saturating_sub(1);
        }
        // 又去问模型了：在这之前结束的都一起带上，不会再单独说
        if line["status"] == "requesting" {
            self.unanswered = 0;
        }
        match line["subtype"].as_str() {
            Some("background_tasks_changed") => self.background = background_tasks(line),
            Some("task_notification") => {
                let id = line["task_id"].as_str().unwrap_or_default();
                if let Some(task) = self.background.iter().find(|task| task.id == id) {
                    self.ended.push(how_it_ended(task, line["status"].as_str().unwrap_or_default()));
                    self.unanswered += 1;
                }
            }
            _ => {}
        }
    }

    /// 子 Agent 还在做，做完它会接着说
    fn has_agents(&self) -> bool {
        self.background.iter().any(|task| task.kind == BackgroundKind::Agent)
    }

    /// 有操作在等用户答复
    fn is_asking(&self) -> bool {
        !self.waiting.lock().unwrap().is_empty()
    }

    /// 一直听到这一轮说完。`answered`：不是在等一条消息的答复，只是它自己接着说
    async fn listen(
        mut self: Box<Self>,
        emitter: &TurnEmitter,
        cancel_rx: watch::Receiver<bool>,
        answered: bool,
        unsent: Option<String>,
    ) -> Result<Finished> {
        let mut state = TurnState { last_call: std::mem::take(&mut self.last_call), ..Default::default() };
        let heard = self.hear_out(emitter, cancel_rx, &mut state, answered).await;
        state.retries.settle(emitter).await;
        self.last_call = std::mem::take(&mut state.last_call);
        let exited = match heard {
            Ok(exited) => exited,
            // 用户点了停止，或者中途出错不再听它说话：都不能让它和它的命令继续在后台改东西
            Err(e) => {
                self.stop_with_the_turn(emitter).await;
                return Err(e);
            }
        };
        let Some((status, stderr)) = exited else {
            let error = state.error.map(anyhow::Error::msg);
            return Ok(Finished::Done(TurnEnd { error, live: Some(self) }));
        };

        if self.resumed && !status.success() && (state.session_gone || stderr.contains(SESSION_GONE_TEXT)) {
            return Ok(Finished::SessionGone);
        }
        if let Some(error) = state.error {
            bail!(error);
        }
        let unsent = unsent.filter(|_| !state.replied);
        if !status.success() {
            let clue = Some(stderr).filter(|text| !text.trim().is_empty()).or(unsent);
            bail!(unexpected_exit("Claude", status, &clue.unwrap_or_default()));
        }
        if let Some(unsent) = unsent {
            bail!(unsent);
        }
        Ok(Finished::Done(TurnEnd::default()))
    }

    /// 把它说的转成对话内容，直到说完。退出了就返回退出状态和 stderr，还留着就返回 None
    async fn hear_out(
        &mut self,
        emitter: &TurnEmitter,
        mut cancel_rx: watch::Receiver<bool>,
        state: &mut TurnState,
        mut answered: bool,
    ) -> Result<Option<(std::process::ExitStatus, String)>> {
        // 没有在处理什么，只是可能还有后台的事
        let mut idle = answered;
        let mut leaving = false;
        self.quiet_at = None;
        loop {
            // 只在等的时候可以被打断，听到了就处理完
            let quiet_at = self.quiet_at.unwrap_or_else(Instant::now);
            let line = tokio::select! {
                _ = process::cancelled(&mut cancel_rx) => bail!("cancelled by user"),
                _ = tokio::time::sleep_until(quiet_at), if self.quiet_at.is_some() => {
                    if self.is_asking() {
                        self.quiet_at = Some(Instant::now() + SETTLE);
                        continue;
                    }
                    // 没有要接着说的了；还没等到答复的话，是那条消息被它并进了别的答复里
                    self.quiet_at = None;
                    self.unanswered = 0;
                    if !self.background.is_empty() {
                        return Ok(None);
                    }
                    self.close_stdin().await;
                    leaving = true;
                    continue;
                }
                line = self.read() => line?,
            };
            let Some(line) = line else {
                break;
            };

            let kind = line["type"].as_str().unwrap_or_default();
            if kind == "control_request" {
                self.answer(line, emitter, &cancel_rx);
                continue;
            }
            // 它自己不问了，比如要用这个工具的子 Agent 被停掉了
            if kind == "control_cancel_request" {
                let asking = self.waiting.lock().unwrap().remove(line["request_id"].as_str().unwrap_or_default());
                if let Some(asking) = asking {
                    // 等卡片收起来、状态变回运行中，再听下一句：它可能马上就说完了，晚一步会把「完成」又改回去
                    let _ = asking.withdraw.send(true);
                    let _ = asking.task.await;
                }
                continue;
            }
            if line["subtype"] == "background_tasks_changed" {
                emitter.report_background(self.background.clone()).await;
            }
            if let Some(ended) = self.what_ended(&line) {
                emitter.emit_notice("background", ended).await?;
            } else if line["status"] == "requesting" && !self.ended.is_empty() {
                // 话说到一半时结束的，它接着手上的事一起处理，不算重新开口
                emitter.emit_notice("info", std::mem::take(&mut self.ended).join("；")).await?;
            }
            handle_claude_line(&line, emitter, state).await?;

            if kind == "result" {
                idle = true;
                answered |= answers_user(&line);
            } else if is_speaking(&line) {
                idle = false;
            }
            if leaving {
                continue;
            }
            self.quiet_at = (idle && !self.has_agents()).then(|| Instant::now() + SETTLE);
            // 还有操作在等用户答复，或者刚有事情结束、它马上会接着说：都还没说完。
            // 输入也要留着，不然它问不了许可，再留下的命令也会拖住这一轮
            if kind == "result" && answered && !self.has_agents() && !self.is_asking() && self.unanswered == 0 {
                self.quiet_at = None;
                if !self.background.is_empty() {
                    return Ok(None);
                }
                self.close_stdin().await;
                leaving = true;
            }
        }
        // 不再说话了，但可能还没退出
        let exit = async { Ok(Some((self.child.wait().await?, (&mut self.stderr).await.unwrap_or_default()))) };
        tokio::select! {
            _ = process::cancelled(&mut cancel_rx) => bail!("cancelled by user"),
            exit = exit => exit,
        }
    }

    /// 它开始接着说时，要告诉用户的：后台有什么结束了
    fn what_ended(&mut self, line: &Value) -> Option<String> {
        (line["subtype"] == "init" && !self.ended.is_empty()).then(|| std::mem::take(&mut self.ended).join("；"))
    }

    /// 这一轮停下了，留在后台的也一起停
    async fn stop_with_the_turn(self: Box<Self>, emitter: &TurnEmitter) {
        let commands = self.commands();
        self.stop().await;
        if !commands.is_empty() {
            let _ = emitter.emit_notice("info", format!("后台运行的{commands}也停止了")).await;
        }
    }

    async fn close_stdin(&self) {
        *self.stdin.lock().await = None;
    }

    /// 留在后台的命令，写成「a」「b」
    fn commands(&self) -> String {
        self.background.iter().map(|task| format!("「{}」", task.description)).collect()
    }

    /// 换成这一轮的设置，再把消息交给它
    async fn adopt(&mut self, ctx: &AdapterContext, message: &Value) -> Result<()> {
        if ctx.workdir != self.workdir || ctx.provider_session_id != self.session_id {
            bail!("the conversation has moved on without it");
        }
        if asks_for_permission(&ctx.access_mode) && !self.asks {
            bail!("it was not started to ask for permission");
        }
        let settled = {
            let access = self.access.lock().unwrap();
            // Agent 自己进了「计划」的话，也要换回来
            ctx.access_mode == access.chosen && same_mode(&ctx.access_mode, &access.mode)
        };
        let mode = (!settled).then_some(ctx.access_mode.as_str());
        let (mode, model) = self.switch(mode, &ctx.model, &ctx.reasoning_effort).await;
        mode.and(model)?;
        self.write(message).await
    }

    /// 换访问模式、模型和强度，分别返回模式和模型换成了没有
    async fn switch(&mut self, mode: Option<&str>, model: &str, effort: &str) -> (Result<()>, Result<()>) {
        // 换模型要等一次网络请求，收紧权限不能等它，所以先换模式
        let other_model = model != self.model;
        let mut mode_set = match mode {
            Some(mode) => self.set_mode(mode).await,
            None => Ok(()),
        };
        let model_set = self.set_model(model, effort).await;
        // 有的模式只有某些模型能用
        if let (Err(_), Some(mode), true) = (&mode_set, mode, other_model) {
            mode_set = self.set_mode(mode).await;
        }
        (mode_set, model_set)
    }

    async fn set_mode(&mut self, mode: &str) -> Result<()> {
        if mode.is_empty() {
            bail!("only a new process can go back to the default access mode");
        }
        self.control(serde_json::json!({ "subtype": "set_permission_mode", "mode": mode })).await?;
        *self.access.lock().unwrap() = Access { mode: mode.into(), chosen: mode.into() };
        Ok(())
    }

    async fn set_model(&mut self, model: &str, effort: &str) -> Result<()> {
        if model != self.model {
            let name = if model.is_empty() { "default" } else { model };
            self.control(serde_json::json!({ "subtype": "set_model", "model": name })).await?;
            self.model = model.into();
        }
        if effort != self.effort {
            let level = Some(effort).filter(|effort| !effort.is_empty() && *effort != "default");
            let settings = serde_json::json!({ "effortLevel": level });
            self.control(serde_json::json!({ "subtype": "apply_flag_settings", "settings": settings })).await?;
            self.effort = effort.into();
        }
        Ok(())
    }

    async fn control(&mut self, request: Value) -> Result<()> {
        self.requests += 1;
        let id = format!("agent-orch-{}", self.requests);
        let message = serde_json::json!({ "type": "control_request", "request_id": id, "request": request });
        self.write(&message).await?;
        let reply = async {
            loop {
                let Some(line) = self.read_new().await? else {
                    bail!("claude exited before answering");
                };
                if line["type"] != "control_response" || line["response"]["request_id"] != id.as_str() {
                    self.unread.push_back(line);
                    continue;
                }
                if line["response"]["subtype"] == "error" {
                    bail!("claude rejected the request: {}", line["response"]["error"]);
                }
                return Ok(());
            }
        };
        tokio::time::timeout(CONTROL_TIMEOUT, reply).await.context("claude did not answer in time")?
    }

    /// 它要用户决定一件事。等答复的时候，它可能还在做别的，所以不在这里等
    fn answer(&self, line: Value, emitter: &TurnEmitter, cancel_rx: &watch::Receiver<bool>) {
        if line.pointer("/request/subtype").and_then(Value::as_str) != Some("can_use_tool") {
            return;
        }
        let (withdraw, withdrawn) = watch::channel(false);
        let (emitter, cancel_rx) = (emitter.for_request(withdrawn.clone()), cancel_rx.clone());
        let (stdin, access, waiting) = (self.stdin.clone(), self.access.clone(), self.waiting.clone());
        let id = line["request_id"].as_str().unwrap_or_default().to_string();
        let mut asked = self.waiting.lock().unwrap();
        let request_id = id.clone();
        let task = tokio::spawn(async move {
            let reply = decide(&line["request"], &emitter, &access, cancel_rx.clone()).await;
            // 用户点了停止：一回答，CLI 就会接着做这条消息里剩下的操作，还会记成是用户拒绝的。
            // 这一轮已经不在了也一样，用户并没有拒绝。它自己不问了的，也不用再答
            if !*withdrawn.borrow() && !*cancel_rx.borrow() && cancel_rx.has_changed().is_ok() {
                let response =
                    serde_json::json!({ "subtype": "success", "request_id": line["request_id"], "response": reply });
                let _ = write_line(&stdin, &serde_json::json!({ "type": "control_response", "response": response })).await;
            }
            waiting.lock().unwrap().remove(&request_id);
        });
        asked.insert(id, Asking { withdraw, task });
    }
}

#[async_trait]
impl LiveAgent for LiveCli {
    fn background(&self) -> Vec<BackgroundTask> {
        self.background.clone()
    }

    async fn news(&mut self) -> LiveNews {
        loop {
            let quiet_at = self.quiet_at.unwrap_or_else(Instant::now);
            let line = tokio::select! {
                line = self.read() => line,
                // 后台都结束了，它也没有要接着说的
                _ = tokio::time::sleep_until(quiet_at), if self.quiet_at.is_some() => {
                    self.close_stdin().await;
                    self.quiet_at = None;
                    continue;
                }
            };
            match line {
                Ok(Some(line)) if is_speaking(&line) || line["type"] == "control_request" => {
                    let ended = self.what_ended(&line);
                    self.unread.push_front(line);
                    return LiveNews::Speaking { ended };
                }
                Ok(Some(line)) if line["subtype"] == "background_tasks_changed" => {
                    self.quiet_at = self.background.is_empty().then(|| Instant::now() + SETTLE);
                    return LiveNews::Background;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = self.child.wait().await;
                    return LiveNews::Exited;
                }
            }
        }
    }

    async fn change_settings(&mut self, session: &Session) -> Result<()> {
        let mode = session.access_mode.as_str();
        let chosen = self.access.lock().unwrap().chosen.clone();
        let other_mode = Some(mode).filter(|mode| *mode != chosen);
        let (mode_set, model_set) = self.switch(other_mode, &session.model, &session.reasoning_effort).await;
        // 模型没换成不要紧，下一条消息交给它的时候会再换一次
        if let Err(e) = model_set {
            info!("the running claude keeps its model for now: {e:#}");
        }
        match mode_set {
            // 要放宽却没换成（「完全访问」要重新启动才行）：也等下一条消息，在那之前按原来的来，只会更严
            Err(e) if matches!(mode, "auto" | "bypassPermissions") && chosen != "bypassPermissions" => {
                info!("still running with access mode {chosen:?}: {e:#}");
                Ok(())
            }
            mode_set => mode_set,
        }
    }

    async fn follow_up(self: Box<Self>, emitter: &TurnEmitter, cancel_rx: watch::Receiver<bool>) -> Result<TurnEnd> {
        match self.listen(emitter, cancel_rx, true, None).await? {
            Finished::Done(end) => Ok(end),
            Finished::SessionGone => Ok(TurnEnd::default()),
        }
    }

    async fn next_turn(
        mut self: Box<Self>,
        ctx: &AdapterContext,
        emitter: &TurnEmitter,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<Option<TurnEnd>> {
        let adopted = tokio::select! {
            biased;
            _ = process::cancelled(&mut cancel_rx) => {
                self.stop_with_the_turn(emitter).await;
                bail!("cancelled by user");
            }
            adopted = async { self.adopt(ctx, &user_message(ctx).await?).await } => adopted,
        };
        if let Err(e) = adopted {
            let commands = self.commands();
            self.stop().await;
            info!("could not hand the next message to the running claude: {e:#}");
            emitter.report_background(Vec::new()).await;
            if !commands.is_empty() {
                let notice =
                    format!("要重新启动 Claude 才能继续，后台运行的{commands}已经停止。还需要的话让它再启动一次。");
                emitter.emit_notice("warn", notice).await?;
            }
            return Ok(None);
        }
        match self.listen(emitter, cancel_rx, false, None).await? {
            Finished::Done(end) => Ok(Some(end)),
            Finished::SessionGone => Ok(None),
        }
    }

    async fn stop(mut self: Box<Self>) {
        process::stop(&mut self.child).await;
    }
}

/// 这个模式下 CLI 会来问我们要许可
fn asks_for_permission(mode: &str) -> bool {
    !NON_INTERACTIVE_MODES.contains(&mode)
}

/// `manual` 是 `default` 的新叫法，CLI 两个都认，自己说的时候用旧的
fn same_mode(a: &str, b: &str) -> bool {
    let name = |mode: &str| if mode == "manual" { "default".to_string() } else { mode.to_string() };
    name(a) == name(b)
}

pub(super) fn from_subagent(line: &Value) -> bool {
    line.get("parent_tool_use_id").is_some_and(|id| !id.is_null())
}

/// 说完的这一段是在答复用户，而不是后台的事情结束后自己接着说
fn answers_user(result: &Value) -> bool {
    result.pointer("/origin/kind").and_then(Value::as_str) != Some("task-notification")
}

/// 主对话有进展，而不是在报告后台的情况
fn is_speaking(line: &Value) -> bool {
    !from_subagent(line)
        && match line["type"].as_str() {
            Some("assistant" | "stream_event" | "result") => true,
            Some("system") => {
                matches!(line["subtype"].as_str(), Some("init" | "api_retry" | "compact_boundary"))
                    || line["status"] == "requesting"
            }
            _ => false,
        }
}

fn background_tasks(line: &Value) -> Vec<BackgroundTask> {
    let text = |task: &Value, key: &str| task[key].as_str().unwrap_or_default().trim().to_string();
    let tasks = line["tasks"].as_array();
    tasks
        .into_iter()
        .flatten()
        .map(|task| {
            let kind = text(task, "task_type");
            // 认不出来的当作命令：可能一直不结束，不能让这一轮跟着等下去
            let has_end = kind.contains("agent") || kind.contains("workflow");
            let kind = if has_end { BackgroundKind::Agent } else { BackgroundKind::Command };
            let description = Some(one_line(&text(task, "description"))).filter(|text| !text.is_empty());
            let unnamed = if kind == BackgroundKind::Agent { "子任务" } else { "命令" };
            BackgroundTask { id: text(task, "task_id"), kind, description: description.unwrap_or(unnamed.into()) }
        })
        .collect()
}

fn how_it_ended(task: &BackgroundTask, status: &str) -> String {
    let what = match task.kind {
        BackgroundKind::Command => "后台命令",
        BackgroundKind::Agent => "子任务",
    };
    let how = match status {
        "failed" => "失败了",
        "stopped" | "killed" => "停止了",
        _ => "运行结束了",
    };
    format!("{what}「{}」{how}", task.description)
}

/// 带上图片的用户消息。图片只能以 content block 的形式经 stdin 送入
async fn user_message(ctx: &AdapterContext) -> Result<Value> {
    let mut content = Vec::with_capacity(ctx.attachments.len() + 1);
    for path in &ctx.attachments {
        content.push(image_block(path).await?);
    }
    content.push(serde_json::json!({ "type": "text", "text": ctx.prompt }));
    Ok(serde_json::json!({ "type": "user", "message": { "role": "user", "content": content } }))
}

async fn write_line(stdin: &Stdin, message: &Value) -> Result<()> {
    let mut guard = stdin.lock().await;
    let stdin = guard.as_mut().context("claude is not listening any more")?;
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

/// 它要用一个工具，或者要用户决定一件事：返回答复
async fn decide(
    request: &Value,
    emitter: &TurnEmitter,
    access: &SyncMutex<Access>,
    cancel_rx: watch::Receiver<bool>,
) -> Value {
    let tool_name = request["tool_name"].as_str().unwrap_or("tool");
    let input = request.get("input").cloned().unwrap_or_else(|| serde_json::json!({}));
    let allow = |input: Value| serde_json::json!({ "behavior": "allow", "updatedInput": input });
    let deny = |message: String| serde_json::json!({ "behavior": "deny", "message": message });
    let (planning, chosen) = {
        let access = access.lock().unwrap();
        (access.mode == "plan", access.chosen.clone())
    };

    if tool_name == PLAN_TOOL {
        let text = input["plan"].as_str().unwrap_or_default().trim().to_string();
        let plan = Plan { text, choose_mode: chosen == "plan", feedback: None };
        let Ok(resolution) = emitter.ask_for_plan(tool_name, plan, cancel_rx).await else {
            return deny("The user did not get to review this plan.".into());
        };
        if resolution.decision == ApprovalDecision::Deny {
            return deny(match resolution.feedback {
                Some(feedback) => format!(
                    "The user reviewed the plan and wants changes before approving it. Stay in plan mode, \
                     revise the plan and submit it again. Their feedback:\n{feedback}"
                ),
                None => "The user did not approve this plan and gave no reason. Stay in plan mode, \
                         ask them what they would like to change, and wait for their reply."
                    .into(),
            });
        }
        let mut reply = allow(input);
        if let Some(mode) = resolution.access_mode {
            reply["updatedPermissions"] =
                serde_json::json!([{ "type": "setMode", "mode": mode, "destination": "session" }]);
            access.lock().unwrap().chosen = mode;
        }
        return reply;
    }

    let questions = if tool_name == QUESTION_TOOL { parse_questions(&input) } else { Vec::new() };
    if !questions.is_empty() {
        // 跳过也算「允许」：没有回答的问题 CLI 自己会说明
        return match emitter.ask_questions(tool_name, questions, cancel_rx).await {
            Ok(answered) => allow(with_answers(input, &answered)),
            Err(_) => deny("Denied by user in agent-orch".into()),
        };
    }

    // 还在做方案，不能改文件。不用去问用户，说清楚就行
    if planning && request["decision_reason_type"] == "mode" {
        return deny(format!(
            "{tool_name} is not available while in plan mode. Finish the plan and submit it for approval first."
        ));
    }
    // 平时允许过的，在做方案的时候不算数
    let scope = if planning { format!("plan:{tool_name}") } else { tool_name.to_string() };
    let description = format!("{tool_name}: {input}");
    match emitter.request_approval(tool_name, &scope, &description, cancel_rx).await {
        Ok(ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession) => allow(input),
        _ => deny("Denied by user in agent-orch".into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use agent_protocol::ApprovalReply;

    use super::*;
    use crate::adapters::testing::Turn;

    /// 像真的 CLI 一样一条条地听消息，听到的都记在 heard 里；输入关掉、手上没有事了才退出。
    /// 消息里写的是要它做什么
    const CLI: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
start() { say '{"type":"system","subtype":"init","session_id":"s1","permissionMode":"default"}'; }
text() {
  say '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text"}}}'
  say '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"'"$1"'"}}}'
  say '{"type":"stream_event","event":{"type":"content_block_stop","index":0}}'
}
done_() { say '{"type":"result","subtype":"success","is_error":false,"session_id":"s1"'"$1"'}'; }
note=',"origin":{"kind":"task-notification"}'
tasks() { say '{"type":"system","subtype":"background_tasks_changed","tasks":['"$1"']}'; }
server='{"task_id":"b1","task_type":"local_bash","description":"启动服务"}'
helper='{"task_id":"a1","task_type":"local_agent","description":"查资料"}'
ends() { say '{"type":"system","subtype":"task_notification","task_id":"'"$1"'","status":"'"$2"'"}'; }
echo "args $*" >> heard
while read -r line; do
  printf '%s\n' "$line" >> heard
  id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *bypassPermissions*) say '{"type":"control_response","response":{"subtype":"error","request_id":"'"$id"'","error":"not launched with it"}}';;
    *'"type":"control_request"'*) say '{"type":"control_response","response":{"subtype":"success","request_id":"'"$id"'"}}';;
    *'"type":"control_response"'*)
      case "$line" in *'"behavior":"allow"'*) got=允许;; *) got=拒绝;; esac
      ends a1 completed; tasks ''; start; text "$got"; done_ "$note";;
    *留下服务*) start; tasks "$server"; text 好了; done_ '';;
    *很快就停*) start; tasks "$server"; text 好了; done_ ''; ends b1 failed; tasks ''; start; text 服务停了; done_ "$note";;
    *悄悄停*) start; tasks "$server"; text 好了; done_ ''; ends b1 stopped; tasks '';;
    *派人*) start; tasks "$helper,$server"; text 派出去了; done_ ''
      say '{"type":"stream_event","parent_tool_use_id":"t1","event":{"type":"message_start"}}'
      say '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}';;
    *撤回来*) start; tasks "$helper"; text 派出去了; done_ ''; tasks '';;
    *边说边停*) start; tasks "$server,$helper"; ends b1 completed; tasks "$helper"; ends a1 completed; tasks ''; text 先说完; done_ ''
      start; done_ "$note"; start; say '{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}'
      read -r line; case "$line" in *'"behavior":"allow"'*) got=允许;; *) got=拒绝;; esac
      tasks "$server"; text "又启动了，$got"; done_ "$note";;
    *做到一半时停*) start; tasks "$server"; ends b1 completed; tasks ''
      say '{"type":"system","subtype":"status","status":"requesting"}'; text 都好了; done_ ''
      { sleep 0.3; echo waited >> heard; } >/dev/null 2>&1 &;;
    *轮流停*) start; tasks "$server,$helper"; ends b1 completed; tasks "$helper"; text 先说完; done_ ''
      start; say '{"type":"system","subtype":"status","status":"requesting"}'; ends a1 completed; tasks ''; text 看到第一件; done_ "$note"
      start; say '{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}'
      read -r line; case "$line" in *'"behavior":"allow"'*) got=允许;; *) got=拒绝;; esac
      text "看到第二件，$got"; done_ "$note";;
    *不问了*) start; say '{"type":"control_request","request_id":"r3","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}'
      say '{"type":"control_cancel_request","request_id":"r3"}'; text 不写了; done_ '';;
    *工作流*) start; tasks '{"task_id":"w1","task_type":"local_workflow","description":"审查"}'
      say '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}'
      text 派出去了; done_ '';;
    *并进去*) start; text 一起答了; done_ "$note";;
    *) start; text 答复; done_ '';;
  esac
done
echo closed >> heard
"#;

    fn done(finished: Result<Finished>) -> TurnEnd {
        match finished.unwrap() {
            Finished::Done(end) => end,
            Finished::SessionGone => panic!("session gone"),
        }
    }

    /// 替用户允许第一个来问的操作
    async fn allow_first(turn: &Turn) {
        loop {
            if let Some(id) = turn.emitter.approvals.first_pending().await {
                turn.emitter.approvals.resolve(&id, ApprovalDecision::AllowOnce).await.unwrap().answer(ApprovalDecision::AllowOnce.into());
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn heard(turn: &Turn) -> Vec<String> {
        let heard = std::fs::read_to_string(turn.cli.with_file_name("heard")).unwrap_or_default();
        heard.lines().map(str::to_string).collect()
    }

    #[tokio::test]
    async fn a_command_left_running_keeps_the_cli_for_the_next_message() {
        let turn = Turn::start(CLI, "s1").await;
        let (cancel, cancel_rx) = watch::channel(false);
        let ctx = |prompt: &str, mode: &str, model: &str, effort: &str| AdapterContext {
            access_mode: mode.into(),
            model: model.into(),
            reasoning_effort: effort.into(),
            provider_session_id: Some("s1".into()),
            ..turn.context(prompt)
        };

        let first = ctx("留下服务", "manual", "opus", "low");
        let end = done(run_once(&turn.cli, &first, &turn.emitter, cancel_rx.clone()).await);
        let live = end.live.expect("the server is still running");
        assert!(end.error.is_none());
        assert_eq!(turn.background().await, ["启动服务"]);

        // 设置没变：直接把消息给它，不多说什么
        let end = live.next_turn(&ctx("一", "manual", "opus", "low"), &turn.emitter, cancel_rx.clone()).await;
        let live = end.unwrap().unwrap().live.unwrap();
        // 换了设置：先换好再说；另起了会话的不能再给它
        let changed = ctx("二", "acceptEdits", "default", "default");
        let end = live.next_turn(&changed, &turn.emitter, cancel_rx.clone()).await;
        let live = end.unwrap().unwrap().live.unwrap();
        let lines = heard(&turn);
        assert_eq!(lines.len(), 7, "{lines:#?}");
        assert!(lines[0].contains("--permission-prompt-tool stdio --permission-mode manual"));
        assert!(lines[2].contains("一") && lines[6].contains("二"));
        let asked: Vec<Value> = lines[3..6].iter().map(|line| serde_json::from_str(line).unwrap()).collect();
        let asked: Vec<&Value> = asked.iter().map(|line| &line["request"]).collect();
        assert_eq!(*asked[0], serde_json::json!({ "subtype": "set_permission_mode", "mode": "acceptEdits" }));
        assert_eq!(*asked[1], serde_json::json!({ "subtype": "set_model", "model": "default" }));
        let settings = serde_json::json!({ "effortLevel": null });
        assert_eq!(*asked[2], serde_json::json!({ "subtype": "apply_flag_settings", "settings": settings }));

        // 换不过去：停掉它，让上面另起一个，并告诉用户命令停了
        let refused = ctx("三", "bypassPermissions", "default", "default");
        assert!(live.next_turn(&refused, &turn.emitter, cancel_rx.clone()).await.unwrap().is_none());
        assert_eq!(turn.background().await, [""; 0]);

        // 别的会话
        let end = done(run_once(&turn.cli, &first, &turn.emitter, cancel_rx.clone()).await);
        let moved = AdapterContext { provider_session_id: Some("s2".into()), ..first.clone() };
        assert!(end.live.unwrap().next_turn(&moved, &turn.emitter, cancel_rx.clone()).await.unwrap().is_none());

        // 停止这一轮，命令一起停
        let end = done(run_once(&turn.cli, &first, &turn.emitter, cancel_rx.clone()).await);
        cancel.send(true).unwrap();
        assert!(end.live.unwrap().next_turn(&first, &turn.emitter, cancel_rx).await.is_err());

        let said = turn.finish().await.1;
        let restarted = "要重新启动 Claude 才能继续，后台运行的「启动服务」已经停止。还需要的话让它再启动一次。";
        let stopped = "后台运行的「启动服务」也停止了";
        assert_eq!(said, ["好了", "答复", "答复", restarted, "好了", restarted, "好了", stopped]);
    }

    #[tokio::test]
    async fn it_goes_on_by_itself_when_the_command_ends() {
        let turn = Turn::start(CLI, "s1").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        let start = |prompt: &str| {
            let ctx = turn.context(prompt);
            let (cli, emitter, cancel_rx) = (turn.cli.clone(), turn.emitter.clone(), cancel_rx.clone());
            async move { done(run_once(&cli, &ctx, &emitter, cancel_rx).await).live.unwrap() }
        };
        let mut live = start("很快就停").await;
        assert_eq!(live.news().await, LiveNews::Background);
        assert_eq!(live.background(), []);
        let ended = Some("后台命令「启动服务」失败了".to_string());
        assert_eq!(live.news().await, LiveNews::Speaking { ended });
        // 说完就没有要等的了，CLI 退出
        assert!(live.follow_up(&turn.emitter, cancel_rx.clone()).await.unwrap().live.is_none());
        assert_eq!(heard(&turn).last().unwrap(), "closed");

        // 命令结束了但它没有要说的：等一下就让它退出
        let mut live = start("悄悄停").await;
        assert_eq!(live.news().await, LiveNews::Background);
        // 等到一半被打断，再来等也一样
        assert!(tokio::time::timeout(SETTLE / 4, live.news()).await.is_err());
        assert_eq!(live.news().await, LiveNews::Exited);
        assert_eq!(heard(&turn).iter().filter(|line| *line == "closed").count(), 2);

        let said = turn.finish().await.1;
        assert_eq!(said, ["好了", "服务停了", "好了"]);
    }

    #[tokio::test]
    async fn a_command_that_ends_mid_reply_leaves_the_cli_listening() {
        let turn = Turn::start(CLI, "s1").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        // 回应第一件的时候第二件又结束了：它还会再说一段，也要能问用户
        let ctx = turn.context("轮流停");
        let run = run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx.clone());
        let run = tokio::time::timeout(Duration::from_secs(20), run);
        let (end, ()) = tokio::join!(run, allow_first(&turn));
        assert!(done(end.expect("still waiting")).live.is_none());

        // 说完时后台已经空了，但它马上会接着说：还能问用户，再留下的命令也不拖住这一轮
        let ctx = turn.context("边说边停");
        let run = run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx);
        let run = tokio::time::timeout(Duration::from_secs(20), run);
        let (end, ()) = tokio::join!(run, allow_first(&turn));
        let live = done(end.expect("still waiting for the server")).live.expect("the server is still running");
        assert_eq!(turn.background().await, ["启动服务"]);
        live.stop().await;
        let said = turn.finish().await.1;
        let ended = "后台命令「启动服务」运行结束了；子任务「查资料」运行结束了";
        let one_by_one = ["后台命令「启动服务」运行结束了", "看到第一件", "子任务「查资料」运行结束了", "看到第二件，允许"];
        assert_eq!(said, [&["先说完"], &one_by_one[..], &["先说完", ended, "又启动了，允许"]].concat());
    }

    #[tokio::test]
    async fn a_command_that_ends_between_two_steps_does_not_delay_the_end() {
        let turn = Turn::start(CLI, "s1").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        // 它在下一步就知道了，说完不会再接着说，不用等
        let ctx = turn.context("做到一半时停");
        assert!(done(run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx).await).live.is_none());
        assert_eq!(heard(&turn).last().unwrap(), "closed", "waited for nothing");
        assert_eq!(turn.finish().await.1, ["后台命令「启动服务」运行结束了", "都好了"]);
    }

    #[tokio::test]
    async fn new_settings_reach_a_cli_that_is_only_waiting() {
        let turn = Turn::start(CLI, "s1").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        let session = turn.session().await;
        let settings = |mode: &str, model: &str| Session {
            access_mode: mode.into(),
            model: model.into(),
            ..session.clone()
        };
        let start = |mode: &str| {
            let ctx = AdapterContext {
                access_mode: mode.into(),
                provider_session_id: Some("s1".into()),
                ..turn.context("留下服务")
            };
            let (cli, emitter, cancel_rx) = (&turn.cli, &turn.emitter, cancel_rx.clone());
            async move { (done(run_once(cli, &ctx, emitter, cancel_rx).await).live.unwrap(), ctx) }
        };
        let asked = || {
            let lines = heard(&turn).into_iter().filter_map(|line| serde_json::from_str::<Value>(&line).ok());
            let asked = lines.filter(|line| line["type"] == "control_request").map(|line| line["request"].clone());
            asked.map(|request| request["mode"].as_str().or(request["model"].as_str()).unwrap().to_string()).collect::<Vec<_>>()
        };

        let (mut live, _) = start("acceptEdits").await;
        live.change_settings(&settings("acceptEdits", "")).await.unwrap();
        assert_eq!(asked(), [""; 0]);
        live.change_settings(&settings("plan", "opus")).await.unwrap();
        assert_eq!(asked(), ["plan", "opus"]);
        // 放宽要重新启动才行：先按原来的来，等下一条消息
        live.change_settings(&settings("bypassPermissions", "opus")).await.unwrap();
        assert_eq!(asked(), ["plan", "opus", "bypassPermissions"]);
        // 收紧却没能换过去，不能留着它
        assert!(live.change_settings(&settings("", "opus")).await.is_err());
        live.stop().await;

        // 启动时没说要来问许可的，马上收紧；要问许可就得另起一个
        let (mut live, ctx) = start("bypassPermissions").await;
        live.change_settings(&settings("manual", "")).await.unwrap();
        assert_eq!(asked().last().unwrap(), "manual");
        let next = AdapterContext { access_mode: "manual".into(), prompt: "接着".into(), ..ctx };
        assert!(live.next_turn(&next, &turn.emitter, cancel_rx.clone()).await.unwrap().is_none());
        turn.finish().await;
    }

    #[tokio::test]
    async fn the_turn_goes_on_until_its_agents_are_back() {
        let turn = Turn::start(CLI, "s1").await;
        let (_cancel, cancel_rx) = watch::channel(false);

        // 主对话说完了，派出去的还在做，还要用户许可：许可能送到，结果也算在这一轮里
        let ctx = turn.context("派人");
        let run = run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx.clone());
        let (end, ()) = tokio::join!(run, allow_first(&turn));
        assert!(done(end).live.is_none());

        // 工作流也一样：主对话先说完，不能把它的询问当成用户拒绝了
        let ctx = turn.context("工作流");
        let run = run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx.clone());
        let answer = async {
            tokio::time::sleep(SETTLE * 2).await;
            allow_first(&turn).await
        };
        let (end, ()) = tokio::join!(run, answer);
        assert!(done(end).live.is_none());

        // 派出去的没有结果就没了，那条消息也可能被并进别的答复里：都不能一直等下去
        for prompt in ["撤回来", "并进去"] {
            let ctx = turn.context(prompt);
            let run = run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx.clone());
            let end = tokio::time::timeout(Duration::from_secs(20), run).await.expect("still waiting");
            assert!(done(end).live.is_none());
        }
        // 它自己收回了的，不用再等用户，卡片换成一句说明
        let ctx = turn.context("不问了");
        let run = run_once(&turn.cli, &ctx, &turn.emitter, cancel_rx.clone());
        let end = tokio::time::timeout(Duration::from_secs(20), run).await.expect("still waiting");
        assert!(done(end).live.is_none());
        assert_eq!(turn.session().await.status, agent_protocol::SessionStatus::Running);
        assert!(turn.emitter.approvals.first_pending().await.is_none());
        assert!(!heard(&turn).iter().any(|line| line.contains("\"request_id\":\"r3\"")), "answered a withdrawn request");
        let said = turn.finish().await.1;
        assert_eq!(said, ["派出去了", "子任务「查资料」运行结束了", "允许", "派出去了", "允许", "派出去了", "一起答了", "不再需要确认：Write", "不写了"]);
    }

    #[tokio::test]
    async fn while_planning_nothing_is_changed_and_the_plan_goes_to_the_user() {
        let turn = Turn::start("", "s1").await;
        let (_cancel, cancel_rx) = watch::channel(false);
        let access = SyncMutex::new(Access { mode: "plan".into(), chosen: "plan".into() });
        let ask = |request: Value| {
            let (emitter, access, cancel_rx) = (&turn.emitter, &access, cancel_rx.clone());
            async move { decide(&request, emitter, access, cancel_rx).await }
        };
        let answer = |reply: ApprovalReply| {
            let approvals = &turn.emitter.approvals;
            async move {
                loop {
                    if let Some(id) = approvals.first_pending().await {
                        let asked = approvals.resolve(&id, reply.decision).await.unwrap();
                        return asked.answer(reply);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };

        // 改文件的直接拒绝，不去打扰用户
        let write = serde_json::json!({ "tool_name": "Write", "input": {}, "decision_reason_type": "mode" });
        assert_eq!(ask(write.clone()).await["behavior"], "deny");

        // 在计划里允许过的命令，下次不用再问；平时允许过的在这里不算数，反过来也一样
        let bash = serde_json::json!({ "tool_name": "Bash", "input": { "command": "ls" } });
        let (reply, _) = tokio::join!(ask(bash.clone()), answer(ApprovalDecision::AllowSession.into()));
        assert_eq!(reply["updatedInput"]["command"], "ls");
        assert_eq!(ask(bash.clone()).await["behavior"], "allow");
        access.lock().unwrap().mode = "default".into();
        let (reply, _) = tokio::join!(ask(bash), answer(ApprovalDecision::Deny.into()));
        assert_eq!(reply["behavior"], "deny");
        access.lock().unwrap().mode = "plan".into();

        // 退回：意见原样带到，仍然在做方案
        let submit = serde_json::json!({ "tool_name": PLAN_TOOL, "input": { "plan": "# 方案" } });
        let feedback = ApprovalReply { feedback: Some("先写测试".into()), ..ApprovalDecision::Deny.into() };
        let (reply, asked) = tokio::join!(ask(submit.clone()), answer(feedback));
        assert!(reply["message"].as_str().unwrap().ends_with("先写测试"), "{reply}");
        assert_eq!(asked, Plan { text: "# 方案".into(), choose_mode: true, feedback: None });

        // 批准：换成选的模式
        let approve = ApprovalReply { access_mode: Some("acceptEdits".into()), ..ApprovalDecision::AllowOnce.into() };
        let (reply, _) = tokio::join!(ask(submit.clone()), answer(approve));
        let updates = serde_json::json!([{ "type": "setMode", "mode": "acceptEdits", "destination": "session" }]);
        assert_eq!((&reply["behavior"], &reply["updatedPermissions"]), (&"allow".into(), &updates));
        assert_eq!(access.lock().unwrap().chosen, "acceptEdits");

        // 之后 Agent 自己又做了方案：批准后回到原来的模式，不用选
        let (reply, asked) = tokio::join!(ask(submit), answer(ApprovalDecision::AllowOnce.into()));
        assert_eq!((&reply["behavior"], &reply["updatedPermissions"]), (&"allow".into(), &Value::Null));
        assert!(!asked.choose_mode);
        turn.finish().await;
    }
}
