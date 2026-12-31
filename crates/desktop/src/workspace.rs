use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use agent_client::{ClientError, ConnectionState, DaemonClient};
use agent_protocol::{
    AgentMemory, DiffFile, DiffScope, Project, ProjectId, ProviderId, Session, SessionId, SessionStatus, SubmitMode,
    TurnId, TurnStatus, RpcError, DIFF_NOT_A_REPO,
};
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    button::ButtonVariant,
    h_flex,
    notification::Notification,
    v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, TitleBar, WindowExt as _,
};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::bridge::{spawn_stream_pump, UiBatch};
use crate::panes::inspector::{InspectorEvent, InspectorPane};
use crate::panes::project_picker::ProjectChoice;
use crate::panes::sidebar::{display_title, SidebarEvent, SidebarPane, SIDEBAR_WIDTH};
use crate::panes::timeline::{CommandTarget, Message, TimelineEvent, TimelinePane, Unsent};
use crate::settings::{panel_bg, DesktopSettings, SettingsEvent, SettingsView};
use crate::task_alerts::{Alert, TaskAlerts};

actions!(agent_orch, [FocusComposer, CancelActiveTurn, NewTask, OpenSettings, ToggleContextPanel]);

/// 自绘标题栏（侧边栏顶部与主区域顶部）的统一高度
pub const HEADER_HEIGHT: Pixels = px(44.);

/// 连不上后台多久之后才说原因。刚断开时多半马上就好，比如它还在启动
const OFFLINE_GRACE: Duration = Duration::from_secs(1);

/// 多久看一次有没有新的提交。只看一个文件的时间，不运行 Git
const HEAD_CHECK: Duration = Duration::from_secs(2);

/// HEAD 最近一次变动的时间：提交、切换分支、拉取都会记进它的日志。不在 Git 仓库里时是 `None`
fn head_moved_at(checkout: &Path) -> Option<SystemTime> {
    let git = checkout.ancestors().map(|dir| dir.join(".git")).find(|git| git.exists())?;
    // 独立 Worktree 里的 .git 是个文件，写着真正的位置
    let dir = match std::fs::read_to_string(&git) {
        Ok(pointer) => git.parent()?.join(pointer.strip_prefix("gitdir:")?.trim()),
        Err(_) => git,
    };
    std::fs::metadata(dir.join("logs/HEAD")).ok()?.modified().ok()
}

/// 旧版本的后台服务遇到不认识的请求不会答复，等这么久就够了
const OUTDATED_PATIENCE: Duration = Duration::from_secs(5);
const TOO_OLD_FOR_NO_PROJECT: &str =
    "后台服务还是旧版本，不能新建不使用项目的任务。等任务、暂停的消息和留在后台的命令都结束后，重开应用就会更新";

/// 消息为什么没发出去，接在「消息」两个字后面读
fn unsent_reason(error: &ClientError) -> String {
    match error {
        ClientError::NotConnected => "没有发出去：还没连上后台服务，请稍后重发".into(),
        // 请求已经发出、只是没等到应答，直接重发可能变成两条
        ClientError::Disconnected | ClientError::Timeout => {
            "没有收到确认，但可能已经发出。重发前请先看看对话或任务列表里有没有它".into()
        }
        ClientError::Rpc(error) => format!("没有发出去：{}", error.message),
        other => format!("没有发出去：{other}"),
    }
}

/// 一个请求没有成功的原因，接在「没能…：」后面
fn failure_reason(error: ClientError) -> String {
    match error {
        ClientError::Rpc(error) => error.message,
        ClientError::NotConnected => "还没连上后台服务".into(),
        ClientError::Disconnected | ClientError::Timeout => "后台服务没有回应".into(),
        other => other.to_string(),
    }
}

/// 移除没有成功时说什么。`what` 是「项目」或「任务」
fn removal_failure(what: &str, error: ClientError) -> String {
    match error {
        // 请求已经发出去了，那边可能还在做
        ClientError::Disconnected | ClientError::Timeout => {
            format!("没有等到移除{what}的结果，可能还在进行。过一会儿看看它还在不在列表里")
        }
        other => format!("无法移除{what}：{}", failure_reason(other)),
    }
}

/// 回退一轮会牵涉到什么
#[derive(Debug, PartialEq, Eq)]
struct RewindWarning {
    /// 那一轮开始时存下过文件的样子
    restores_files: bool,
    /// 会一起停掉的后台命令
    background: Vec<String>,
    /// 正在同一个文件夹里工作的其他任务
    others: Vec<SharedString>,
}

impl RewindWarning {
    fn description(&self) -> String {
        let list = |names: &[SharedString]| names.iter().map(|name| format!("「{name}」")).collect::<String>();
        let mut parts = Vec::new();
        if !self.others.is_empty() {
            parts.push(format!(
                "{}正在运行。回退会把它们改的文件也一起还原，它们可能会因此出错。最好等它们做完，或者先停下它们。",
                list(&self.others)
            ));
        }
        parts.push(if self.restores_files {
            "这一轮和之后的对话会被删除，Agent 也不再记得，工作目录里的文件会恢复成这一轮开始前的样子。\
             在那之后的所有改动都会丢掉，包括不是这个任务做的改动。"
                .into()
        } else {
            "这一轮和之后的对话会被删除，Agent 也不再记得。\
             文件不会恢复：这一轮开始时没有存下文件的样子，不是 Git 仓库的文件夹都是这样。"
                .into()
        });
        if !self.background.is_empty() {
            let names: Vec<SharedString> = self.background.iter().map(|name| name.clone().into()).collect();
            parts.push(format!("后台还在运行的{}会一起停止。", list(&names)));
        }
        if self.restores_files {
            parts.push("回退前会先把现在的文件存成一份 Git 快照，回退错了可以找回。".into());
        }
        parts.join("\n\n")
    }
}

pub struct WorkspaceView {
    client: DaemonClient,
    focus_handle: FocusHandle,
    connection_state: ConnectionState,
    /// 从什么时候起没连着后台
    offline_since: Option<Instant>,
    /// None 表示正处于「新建任务」草稿页
    active_session_id: Option<SessionId>,
    /// 正在加载任务的对话：第几次加载，以及这期间收到、要等加载完再应用的更新
    loading: Option<(usize, Vec<UiBatch>)>,
    /// 一共加载过几次。连续切换任务时，只认最后一次的结果
    loads: usize,
    /// 眼前任务的对话没加载出来，重新连上后再试
    load_failed: bool,
    projects: Vec<Project>,
    sessions_cache: HashMap<SessionId, Session>,
    /// 已移除的任务。移除前发出、移除后才送到的更新事件不能把它们再加回列表
    removed_sessions: HashSet<SessionId>,
    /// 首次加载完成后自动打开最近的任务，之后不再自动跳转
    initialized: bool,
    sidebar_open: bool,
    inspector_open: bool,
    /// 当前任务还没提交的增删行数，和审阅面板里选的比较范围无关
    diff_stat: Option<(usize, usize)>,
    /// 一共取过几次改动。前后脚取了几次时，只认最后一次的结果
    diff_loads: usize,
    /// 最近一次取的是哪个任务的改动，以及当时的 [`head_moved_at`]
    diff_head: Option<(SessionId, Option<SystemTime>)>,
    sidebar: Entity<SidebarPane>,
    timeline: Entity<TimelinePane>,
    inspector: Entity<InspectorPane>,
    /// 设置页，常驻以便连接状态、Agent 列表变化时实时反映
    settings: Entity<SettingsView>,
    /// 当前显示的是设置页而不是主界面
    settings_open: bool,
    window: AnyWindowHandle,
    /// 用户是不是正在用这个窗口
    window_active: bool,
    alerts: TaskAlerts,
    /// 点系统通知打开应用时任务列表还没加载，先记下要打开哪个
    open_when_loaded: Option<SessionId>,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    pub fn new(
        client: DaemonClient,
        rt: &tokio::runtime::Handle,
        attachments_dir: PathBuf,
        clicked_alert: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sidebar = cx.new(|cx| SidebarPane::new(window, cx));
        let timeline = cx.new(|cx| TimelinePane::new(attachments_dir, window, cx));
        let inspector = cx.new(|cx| InspectorPane::new(window, cx));
        let settings = cx.new(|cx| SettingsView::new(window, cx));
        let sub_settings = cx.subscribe_in(
            &settings,
            window,
            |this, _, ev: &SettingsEvent, window, cx| match ev {
                SettingsEvent::Back => this.close_settings(window, cx),
                SettingsEvent::RemoveProject(pid) => this.confirm_delete_project(pid.clone(), window, cx),
            },
        );

        let sub_sidebar = cx.subscribe_in(
            &sidebar,
            window,
            |this, _, ev: &SidebarEvent, window, cx| match ev {
                SidebarEvent::NewTask => this.start_new_task(window, cx),
                SidebarEvent::OpenFolder => this.open_folder_dialog(cx),
                SidebarEvent::OpenSettings => this.open_settings(window, cx),
                SidebarEvent::ToggleSidebar => {
                    this.sidebar_open = false;
                    cx.notify();
                }
                SidebarEvent::SelectSession(sid) => {
                    this.select_session(sid.clone(), cx);
                    // 点过去就能接着写
                    this.focus_composer(window, cx);
                }
                SidebarEvent::RenameSession(sid, title) => {
                    this.rename_session(sid.clone(), title.clone(), cx)
                }
                SidebarEvent::DeleteSession(sid) => {
                    this.confirm_delete_session(sid.clone(), window, cx)
                }
            },
        );

        let sub_timeline = cx.subscribe_in(&timeline, window, |this, _, ev: &TimelineEvent, window, cx| match ev {
            TimelineEvent::SubmitTurn {
                session_id,
                prompt,
                attachments,
                mode,
            } => {
                let client = this.client.clone();
                let sid = session_id.clone();
                let message = Message {
                    prompt: prompt.clone(),
                    attachments: attachments.clone(),
                    sent_at: Instant::now(),
                };
                let Message { prompt, attachments, .. } = message.clone();
                let mode = *mode;
                cx.spawn_in(window, async move |this, cx| {
                    let target = sid.clone();
                    if let Err(e) = client.submit_turn(sid, prompt, attachments, mode).await {
                        let _ = this.update_in(cx, |ws, window, cx| {
                            ws.return_unsent(Some(target), message, unsent_reason(&e), window, cx)
                        });
                    }
                })
                .detach();
            }
            TimelineEvent::StartTask {
                project_id,
                provider_id,
                model,
                reasoning_effort,
                access_mode,
                use_worktree,
                prompt,
                attachments,
            } => this.start_task(
                project_id.clone(),
                provider_id.clone(),
                model.clone(),
                reasoning_effort.clone(),
                access_mode.clone(),
                *use_worktree,
                Message {
                    prompt: prompt.clone(),
                    attachments: attachments.clone(),
                    sent_at: Instant::now(),
                },
                window,
                cx,
            ),
            TimelineEvent::ListCommands(target) => {
                let client = this.client.clone();
                let target = target.clone();
                cx.spawn(async move |this, cx| {
                    let CommandTarget { provider_id, project_id, session_id } = target.clone();
                    let result = client
                        .list_commands(provider_id, project_id, session_id)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = this.update(cx, |ws, cx| {
                        ws.timeline
                            .update(cx, |pane, cx| pane.set_commands(&target, result, cx))
                    });
                })
                .detach();
            }
            TimelineEvent::ReviewTurn(turn_id) => {
                this.inspector_open = true;
                this.inspector
                    .update(cx, |pane, cx| pane.review_turn(turn_id.clone(), cx));
                cx.notify();
            }
            TimelineEvent::OpenFolder => this.open_folder_dialog(cx),
            TimelineEvent::CancelTurn {
                session_id,
                turn_id,
            } => {
                this.stop_turn(session_id.clone(), turn_id.clone(), window, cx);
            }
            TimelineEvent::RewindToTurn {
                session_id,
                turn_id,
            } => {
                this.confirm_rewind(session_id.clone(), turn_id.clone(), window, cx);
            }
            TimelineEvent::UpdateSessionConfig {
                session_id,
                model,
                reasoning_effort,
                access_mode,
            } => {
                let client = this.client.clone();
                let sid = session_id.clone();
                let m = model.clone();
                let e = reasoning_effort.clone();
                let a = access_mode.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let Err(e) = client.update_session_config(sid, m, e, a).await else {
                        return;
                    };
                    // 菜单里不能还显示着没生效的：用户会以为 Agent 改文件前会来问
                    let _ = this.update_in(cx, |ws, window, cx| {
                        ws.timeline.update(cx, |tl, cx| tl.restore_config(cx));
                        let message = format!("没能改设置：{}", failure_reason(e));
                        window.push_notification(Notification::error(message), cx);
                    });
                })
                .detach();
            }
            TimelineEvent::StopBackground(session_id) => {
                let client = this.client.clone();
                let sid = session_id.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let stopped = client.stop_background(sid.clone()).await;
                    let _ = this.update_in(cx, |ws, window, cx| {
                        ws.timeline.update(cx, |tl, cx| tl.finish_stopping_background(&sid, cx));
                        if let Err(e) = stopped {
                            let message = format!("没能停止：{}", failure_reason(e));
                            window.push_notification(Notification::error(message), cx);
                        }
                    });
                })
                .detach();
            }
            TimelineEvent::ResumeQueue(session_id) => {
                let client = this.client.clone();
                let sid = session_id.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let Err(e) = client.resume_queue(sid).await else {
                        return;
                    };
                    let _ = this.update_in(cx, |_, window, cx| {
                        let message = format!("没能继续：{}", failure_reason(e));
                        window.push_notification(Notification::error(message), cx);
                    });
                })
                .detach();
            }
            TimelineEvent::ResolveApproval { approval_id, reply } => {
                let client = this.client.clone();
                let (aid, reply) = (approval_id.clone(), reply.clone());
                cx.spawn_in(window, async move |this, cx| {
                    let resolved = client.resolve_approval(aid, reply).await;
                    // 后台不认，说明已经处理过或者那一轮结束了，卡片自己会消失
                    if matches!(resolved, Ok(()) | Err(ClientError::Rpc(_))) {
                        return;
                    }
                    let _ = this.update_in(cx, |_, window, cx| {
                        let message = "没有收到后台服务的确认。卡片还在的话，请再点一次。";
                        window.push_notification(Notification::error(message), cx);
                    });
                })
                .detach();
            }
            TimelineEvent::TakeFromQueue { session_id, turn_id, edit } => {
                this.take_from_queue(session_id.clone(), turn_id.clone(), edit.clone(), window, cx)
            }
        });

        let sub_inspector = cx.subscribe_in(
            &inspector,
            window,
            |this, _, ev: &InspectorEvent, window, cx| match ev {
                InspectorEvent::RewindToTurn {
                    session_id,
                    turn_id,
                } => {
                    this.confirm_rewind(session_id.clone(), turn_id.clone(), window, cx);
                }
                InspectorEvent::RefreshDiff(sid) => {
                    this.refresh_diff(sid.clone(), cx);
                }
                InspectorEvent::Close => {
                    this.inspector_open = false;
                    cx.notify();
                }
            },
        );

        let mut batch_rx = spawn_stream_pump(rt, client.clone());
        cx.spawn(async move |this, cx| {
            while let Some(batch) = batch_rx.recv().await {
                if this
                    .update(cx, |ws, cx| ws.apply_batch(batch, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let sub_activation = cx.observe_window_activation(window, |ws, window, cx| {
            ws.window_active = window.is_window_active();
            ws.mark_seen(cx);
            // 离开的时候可能在编辑器、终端里改了文件
            if ws.window_active {
                ws.reread_checkout(cx);
            }
        });
        // 窗口摆在旁边看着、没有切过来的时候，在别处提交了也要跟上
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(HEAD_CHECK).await;
            let Ok(watched) = this.read_with(cx, |ws, cx| ws.watched_checkout(cx)) else {
                break;
            };
            let Some((session_id, dir)) = watched else {
                continue;
            };
            let head = cx.background_executor().spawn(async move { head_moved_at(&dir) }).await;
            let _ = this.update(cx, |ws, cx| {
                if ws.diff_head.as_ref().is_some_and(|(id, seen)| id == &session_id && seen != &head) {
                    ws.reread_checkout(cx);
                }
            });
        })
        .detach();
        // 有焦点的输入框消失了（比如提问卡片答完了）：不接回来的话，快捷键全都没有反应
        let sub_focus_lost = cx.on_focus_lost(window, |_, window, cx| {
            cx.spawn_in(window, async move |ws, cx| {
                // 确认框点了确认后，要等退场动画（0.25 秒）放完才把焦点还给原来的输入框，不能抢在它前面
                cx.background_executor().timer(Duration::from_millis(300)).await;
                let _ = ws.update_in(cx, |ws, window, cx| {
                    let found = ws.focus_handle.contains_focused(window, cx);
                    if !found && !ws.settings_open && !window.has_active_dialog(cx) {
                        ws.timeline.update(cx, |tl, cx| tl.focus_composer(window, cx));
                    }
                });
            })
            .detach();
        });
        let handle = window.window_handle();
        let view = cx.entity().downgrade();
        cx.on_system_notification_response(move |response, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                cx.activate(true);
                window.activate_window();
                let _ = view.update(cx, |ws, cx| ws.open_from_alert(SessionId(response.tag.into()), window, cx));
            });
        });

        let connection_state = client.connection_state().borrow().clone();
        let connected = matches!(connection_state, ConnectionState::Connected { .. });
        let ws = Self {
            client,
            focus_handle: cx.focus_handle(),
            connection_state,
            offline_since: (!connected).then(Instant::now),
            active_session_id: None,
            loading: None,
            loads: 0,
            load_failed: false,
            projects: Vec::new(),
            sessions_cache: HashMap::new(),
            removed_sessions: HashSet::new(),
            initialized: false,
            sidebar_open: true,
            inspector_open: false,
            diff_stat: None,
            diff_loads: 0,
            diff_head: None,
            sidebar,
            timeline,
            inspector,
            settings,
            settings_open: false,
            window: handle,
            window_active: window.is_window_active(),
            alerts: TaskAlerts::default(),
            open_when_loaded: clicked_alert,
            _subscriptions: vec![sub_settings, sub_sidebar, sub_timeline, sub_inspector, sub_activation, sub_focus_lost],
        };

        ws.sync_connection_indicator(cx);
        if connected {
            ws.load_initial_data(cx);
        }
        // 一打开就能写；没有焦点的话，快捷键也都没有反应
        ws.focus_composer(window, cx);
        ws
    }

    fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.timeline.update(cx, |tl, cx| tl.focus_composer(window, cx));
    }

    /// 连接状态平时不用看，只写在「设置 → 关于」里；连不上时另有 `render_connection_problem` 说明
    fn sync_connection_indicator(&self, cx: &mut Context<Self>) {
        let (color, text) = match &self.connection_state {
            // 旧版 daemon 手上有任务没法当场替换：照常能用，但新功能要等它重启后才生效
            ConnectionState::Connected {
                daemon_outdated: true,
                ..
            } => (
                cx.theme().warning,
                "Daemon 是旧版本，任务、暂停的消息和留在后台的命令都结束后，重开应用即可更新".to_string(),
            ),
            ConnectionState::Connected { .. } => (cx.theme().success, "Daemon 已连接".to_string()),
            ConnectionState::Connecting => (cx.theme().warning, "正在连接 Daemon…".to_string()),
            ConnectionState::Reconnecting { attempt, .. } => {
                (cx.theme().warning, format!("重连中（第 {attempt} 次）…"))
            }
            ConnectionState::Disconnected { reason } => {
                (cx.theme().danger, format!("已断开：{reason}"))
            }
        };
        let text = SharedString::from(text);
        let problem = self.connection_problem();
        self.settings
            .update(cx, |st, cx| st.set_connection(color, text, problem, cx));
    }

    /// 为什么连不上后台
    fn connection_problem(&self) -> Option<SharedString> {
        match &self.connection_state {
            ConnectionState::Reconnecting { reason, .. } => Some(reason.clone().into()),
            _ => None,
        }
    }

    /// 连不上后台时，在对话上方说明原因
    fn render_connection_problem(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        self.offline_since.filter(|since| since.elapsed() >= OFFLINE_GRACE)?;
        let problem = self.connection_problem()?;
        let warning = cx.theme().warning;
        let logs = DesktopSettings::data_dir(cx).map(|dir| agent_client::log_dir(&dir));
        Some(
            h_flex()
                .id("connection-problem")
                .test_support()
                .role(Role::Status)
                .aria_label(problem.clone())
                .flex_shrink_0()
                .mx_4()
                .mb_2()
                .px_3()
                .py_2()
                .gap_3()
                .items_center()
                .rounded_lg()
                .border_1()
                .border_color(warning.opacity(0.5))
                .bg(warning.opacity(0.1))
                .text_sm()
                .child(Icon::new(Lucide::TriangleAlert).small().flex_shrink_0().text_color(warning))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child("连不上后台服务，正在自动重试")
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(problem)),
                )
                .when_some(logs, |el, logs| {
                    el.child(
                        Button::new("open-logs")
                            .ghost()
                            .xsmall()
                            .label("查看日志")
                            .on_click(move |_, _, cx| cx.open_with_system(&logs)),
                    )
                }),
        )
    }

    fn apply_batch(&mut self, mut batch: UiBatch, cx: &mut Context<Self>) {
        if let Some(st) = batch.connection_state.take() {
            let just_connected = matches!(st, ConnectionState::Connected { .. })
                && !matches!(self.connection_state, ConnectionState::Connected { .. });
            self.offline_since = match st {
                ConnectionState::Connected { .. } => None,
                _ => self.offline_since.or_else(|| Some(Instant::now())),
            };
            self.connection_state = st;
            self.sync_connection_indicator(cx);
            cx.notify();
            if just_connected {
                self.load_initial_data(cx);
                match self.active_session_id.clone() {
                    Some(sid) if self.load_failed => self.select_session(sid, cx),
                    // 断开的时候可能没要到，或者漏掉了变化
                    Some(sid) if self.loading.is_none() => self.refresh_diff(sid, cx),
                    _ => {}
                }
            }
        }

        if batch.resync_required {
            self.load_initial_data(cx);
            if let Some(sid) = self.active_session_id.clone() {
                self.select_session(sid, cx);
            }
            return;
        }

        for sess in &batch.updated_sessions {
            self.apply_session_update(sess.clone(), cx);
        }
        self.apply_alerts(&batch, cx);
        match &mut self.loading {
            Some((_, pending)) => pending.push(batch),
            None => self.apply_conversation(batch, cx),
        }
    }

    /// 有任务做完、出错或在等确认，而用户没在看它：发系统通知，并在侧边栏标出来
    fn apply_alerts(&mut self, batch: &UiBatch, cx: &mut Context<Self>) {
        for turn in &batch.updated_turns {
            self.alerts.turn_updated(turn);
        }
        // 同一批里可能有一个任务的几次更新，只看它最后的样子
        let latest: HashMap<_, _> = batch.updated_sessions.iter().map(|s| (&s.id, s)).collect();
        for sess in latest.into_values() {
            if self.alerts.status_changed(sess, cx) {
                self.sync_unseen(cx);
            }
            if let Some(alert) = self.alerts.finished(sess) {
                self.raise_alert(&sess.id, alert, cx);
            }
        }
        for (session_id, alert) in &batch.approvals {
            let waiting = self
                .sessions_cache
                .get(session_id)
                .is_some_and(|s| s.status == SessionStatus::WaitingApproval);
            if waiting {
                self.raise_alert(session_id, alert.clone(), cx);
            }
        }
    }

    fn raise_alert(&mut self, session_id: &SessionId, alert: Alert, cx: &mut Context<Self>) {
        if self.is_watching(session_id) {
            return;
        }
        let Some(sess) = self.sessions_cache.get(session_id) else {
            return;
        };
        self.alerts.show(sess, alert, cx);
        self.sync_unseen(cx);
        // 用户可能没允许发通知，Dock 图标跳一下不需要许可。窗口正在用时什么都不会发生
        let _ = self.window.update(cx, |_, window, _| window.request_attention());
    }

    fn clear_alert(&mut self, session_id: &SessionId, cx: &mut Context<Self>) {
        if self.alerts.clear(session_id, cx) {
            self.sync_unseen(cx);
        }
    }

    /// 任务列表整个换过了：中间漏掉的变化没有逐条通知，照现在的状态核对一遍
    fn drop_outdated_alerts(&mut self, cx: &mut Context<Self>) {
        let unseen: Vec<SessionId> = self.alerts.unseen().keys().cloned().collect();
        for sid in unseen {
            match self.sessions_cache.get(&sid) {
                Some(sess) => self.alerts.status_changed(sess, cx),
                None => self.alerts.clear(&sid, cx),
            };
        }
        self.sync_unseen(cx);
    }

    fn sync_unseen(&self, cx: &mut Context<Self>) {
        let unseen = self.alerts.unseen().clone();
        self.sidebar.update(cx, |sb, cx| sb.set_unseen(unseen, cx));
    }

    /// 这个任务是不是就在用户眼前
    fn is_watching(&self, session_id: &SessionId) -> bool {
        self.window_active && !self.settings_open && self.active_session_id.as_ref() == Some(session_id)
    }

    /// 眼前的任务可能换了：它的消息算是看到了
    fn mark_seen(&mut self, cx: &mut Context<Self>) {
        if let Some(sid) = self.active_session_id.clone().filter(|sid| self.is_watching(sid)) {
            self.clear_alert(&sid, cx);
        }
    }

    /// 用户点了某个任务的系统通知
    fn open_from_alert(&mut self, session_id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        if !self.initialized {
            self.open_when_loaded = Some(session_id);
            return;
        }
        if !self.sessions_cache.contains_key(&session_id) {
            return;
        }
        self.close_settings(window, cx);
        if self.active_session_id.as_ref() != Some(&session_id) {
            self.select_session(session_id, cx);
        }
    }

    /// 把一批更新应用到当前打开的对话上
    fn apply_conversation(&mut self, batch: UiBatch, cx: &mut Context<Self>) {
        // 先更新内容，再更新轮次的状态：和实际发生的顺序一样，哪些该收起、哪些该留着才判断得对
        if !batch.added_items.is_empty()
            || !batch.updated_items.is_empty()
            || !batch.deltas.is_empty()
        {
            self.timeline.update(cx, |tl, cx| {
                tl.apply_stream_updates(batch.added_items, batch.updated_items, batch.deltas, cx)
            });
        }

        if !batch.updated_turns.is_empty() {
            let turns = batch.updated_turns.clone();
            let should_refresh_diff = self.active_session_id.as_ref().is_some_and(|active| {
                turns.iter().any(|t| {
                    &t.session_id == active
                        && matches!(
                            t.status,
                            TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Cancelled
                        )
                })
            });

            self.timeline
                .update(cx, |tl, cx| tl.apply_turn_updates(turns.clone(), cx));
            self.inspector
                .update(cx, |ins, cx| ins.apply_turns(turns, cx));

            if should_refresh_diff {
                if let Some(sid) = self.active_session_id.clone() {
                    self.refresh_diff(sid, cx);
                }
            }
        }

        for (session_id, turn_id) in batch.removed_turns {
            if self.active_session_id.as_ref() == Some(&session_id) {
                self.remove_turn(&turn_id, cx);
            }
        }
    }

    fn remove_turn(&mut self, turn_id: &TurnId, cx: &mut Context<Self>) {
        self.timeline.update(cx, |tl, cx| tl.remove_turn(turn_id, cx));
        self.inspector.update(cx, |ins, cx| ins.remove_turn(turn_id, cx));
    }

    /// 拿掉一条排队的消息；要修改的话，后台确认拿掉之后才放回输入框，不会改着改着它就开始执行了
    fn take_from_queue(
        &mut self,
        session_id: SessionId,
        turn_id: TurnId,
        edit: Option<Message>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            let removed = client.remove_queued_turn(session_id.clone(), turn_id.clone()).await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.taken_from_queue(session_id, turn_id, edit, removed, window, cx)
            });
        })
        .detach();
    }

    fn taken_from_queue(
        &mut self,
        session_id: SessionId,
        turn_id: TurnId,
        edit: Option<Message>,
        removed: Result<(), ClientError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (removed, edit) {
            (Ok(()), edit) => {
                self.remove_turn(&turn_id, cx);
                if let Some(message) = edit {
                    self.timeline.update(cx, |tl, cx| tl.take_back(Some(&session_id), message, window, cx));
                }
            }
            // 也许已经拿掉了，内容不能跟着丢
            (Err(ClientError::Disconnected | ClientError::Timeout), Some(message)) => {
                let reason = "没有收到确认，它可能还在排队。重发前请先看看对话里有没有它";
                self.return_unsent(Some(session_id), message, reason.into(), window, cx);
            }
            (Err(e), edit) => {
                let action = if edit.is_some() { "修改" } else { "删除" };
                let message = format!("没能{action}：{}", failure_reason(e));
                window.push_notification(Notification::error(message), cx);
            }
        }
    }

    /// 拉取各 Agent 实际可用的模型、推理强度和访问模式。
    /// daemon 要拉起 CLI 去问，首次可能要几秒，所以单独加载，不拖住项目和任务列表。
    fn load_providers(&self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let ask = async || {
                // 第一次还要等用户的 shell 启动完，慢的话会超时；daemon 那边没有停，再问就是接着等。
                // 断线不用管，重新连上之后会再来一遍
                let mut providers = client.discover_providers().await;
                for _ in 0..3 {
                    if !matches!(providers, Err(ClientError::Timeout)) {
                        break;
                    }
                    providers = client.discover_providers().await;
                }
                providers.inspect_err(|e| tracing::warn!("failed to load providers: {e}")).ok()
            };
            let mut shown = None;
            // 有没找到的就再问一次：可能是刚装上的，这一次 daemon 会等到用户的 shell 重新答复
            for _ in 0..2 {
                let Some(providers) = ask().await else {
                    return;
                };
                let complete = providers.iter().all(|provider| provider.available);
                // 找到的还是那几个也可能有变化，比如这次才问出它有哪些模型
                if shown.as_ref() != Some(&providers) {
                    shown = Some(providers.clone());
                    let _ = this.update(cx, |ws, cx| {
                        ws.settings
                            .update(cx, |st, cx| st.set_providers(providers.clone(), cx));
                        ws.timeline
                            .update(cx, |tl, cx| tl.set_providers(providers, cx));
                    });
                }
                if complete {
                    return;
                }
            }
        })
        .detach();
    }

    /// 拉取 Provider、项目和所有项目下的任务，刷新侧边栏
    fn load_initial_data(&self, cx: &mut Context<Self>) {
        self.load_providers(cx);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let projects = client.list_projects().await.unwrap_or_default();
            let sessions = client.list_sessions(None).await.unwrap_or_default();

            let _ = this.update(cx, |ws, cx| {
                ws.timeline
                    .update(cx, |tl, cx| tl.set_projects(projects.clone(), cx));
                ws.sidebar.update(cx, |sb, cx| {
                    sb.set_projects(&projects, cx);
                    sb.set_sessions(sessions.clone(), cx);
                });
                ws.settings.update(cx, |st, cx| st.set_projects(projects.clone(), cx));
                ws.projects = projects;
                ws.sessions_cache = sessions
                    .iter()
                    .map(|s| (s.id.clone(), s.clone()))
                    .collect();
                ws.drop_outdated_alerts(cx);

                let active_exists = ws
                    .active_session_id
                    .as_ref()
                    .is_some_and(|sid| ws.sessions_cache.contains_key(sid));
                if !ws.initialized {
                    ws.initialized = true;
                    // 启动时回到最近活动的任务，点通知进来的打开那一个；一个任务都没有则停在新建页
                    let wanted = ws.open_when_loaded.take().filter(|sid| ws.sessions_cache.contains_key(sid));
                    // 已经开始写新任务的，不要把人带走
                    let writing = ws.timeline.read(cx).is_writing(cx);
                    if wanted.is_some() || (!active_exists && !writing) {
                        let latest = || sessions.iter().max_by_key(|s| s.updated_at_ms).map(|s| s.id.clone());
                        if let Some(sid) = wanted.or_else(latest) {
                            ws.select_session(sid, cx);
                        }
                    }
                } else if ws.active_session_id.is_some() && !active_exists {
                    ws.enter_draft(None, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切到「新建任务」草稿页，预选 `project`；没有指定就用眼前这个任务的项目，本来就在草稿页的保持所选
    fn enter_draft(&mut self, project: Option<ProjectId>, cx: &mut Context<Self>) {
        self.active_session_id = None;
        self.diff_stat = None;
        self.sidebar
            .update(cx, |sb, cx| sb.set_active_session(None, cx));
        self.timeline.update(cx, |tl, cx| {
            // 换页之前先选好：换过去之后就不知道刚才看的是哪个任务了
            if let Some(choice) = project.map(ProjectChoice::Project).or_else(|| tl.shown_project()) {
                tl.set_draft_project(choice, cx);
            }
            tl.set_session_snapshot(None, vec![], vec![], cx);
        });
        self.inspector
            .update(cx, |ins, cx| ins.set_snapshot(None, vec![], cx));
        cx.notify();
    }

    fn start_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.enter_draft(None, cx);
        self.timeline.update(cx, |tl, cx| {
            tl.start_another_draft();
            tl.focus_composer(window, cx)
        });
    }

    /// 草稿页提交：先建任务，再把指令作为第一轮发出（daemon 以第一个问题作为任务标题）
    fn start_task(
        &self,
        project_id: Option<ProjectId>,
        provider_id: ProviderId,
        model: String,
        reasoning_effort: String,
        access_mode: String,
        use_worktree: bool,
        message: Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let Message { prompt, attachments, .. } = message.clone();
        // 建任务时还没有提问，返回的会话标题为空；这里按同一规则先填上，
        // 免得它晚于 daemon 推来的带标题会话写入缓存时把标题冲掉
        let title = agent_protocol::title_from_prompt(&prompt);
        // 旧版本的后台服务不认识不使用项目的任务，也不会答复。能做的话马上就建好了，不用等到超时
        let outdated = matches!(self.connection_state, ConnectionState::Connected { daemon_outdated: true, .. });
        let doubtful = outdated && project_id.is_none();
        // 不用独立 Worktree 的马上就能建好，不用说
        let draft = self.timeline.read(cx).draft_number();
        let creating = use_worktree
            .then(|| self.timeline.update(cx, |tl, cx| tl.start_creating(prompt.clone(), cx)));
        cx.spawn_in(window, async move |this, cx| {
            let created = async {
                let creating = client.create_session(
                    project_id,
                    None,
                    provider_id,
                    model,
                    Some(reasoning_effort),
                    access_mode,
                    use_worktree,
                );
                let mut sess = if doubtful {
                    let answer = creating.with_timeout(OUTDATED_PATIENCE, cx.background_executor()).await;
                    answer.map_err(|_| ClientError::Rpc(RpcError::invalid_params(TOO_OLD_FOR_NO_PROJECT)))??
                } else {
                    creating.await?
                };
                let sent = client
                    .submit_turn(sess.id.clone(), prompt, attachments, SubmitMode::NormalOrQueue)
                    .await;
                if sess.title.is_empty() && sent.is_ok() {
                    sess.title = title;
                }
                Ok((sess, sent))
            }
            .await;

            let _ = this.update_in(cx, |ws, window, cx| {
                if let Some(id) = creating {
                    ws.timeline.update(cx, |tl, cx| tl.finish_creating(id, cx));
                }
                match created {
                    Ok((sess, sent)) => {
                        let failed = sent.err().map(|e| (message, e));
                        ws.open_new_task(sess, draft, failed, window, cx)
                    }
                    Err(e) => {
                        let reason = match e {
                            // 没收到应答的是「新建任务」，消息本身还没有发
                            ClientError::Disconnected | ClientError::Timeout => {
                                "没有发出去：后台服务没有回应。任务可能已经建好，但还是空的".into()
                            }
                            e => unsent_reason(&e),
                        };
                        ws.return_unsent(None, message, reason, window, cx)
                    }
                }
            });
        })
        .detach();
    }

    /// 任务建好了，打开它。第一条消息没跟上时，留在这个任务里重发。
    /// 等的时候用户已经去看别的任务、或者在写另一个新任务了，就不打开：可能正写到一半，后半句会写到这个任务里去。
    /// `draft` 是它发出时的编号
    fn open_new_task(
        &mut self,
        sess: Session,
        draft: usize,
        failed: Option<(Message, ClientError)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sid = sess.id.clone();
        self.sessions_cache.insert(sid.clone(), sess.clone());
        self.sidebar.update(cx, |sb, cx| sb.upsert_session(sess.clone(), cx));
        if self.active_session_id.is_none() && self.timeline.read(cx).draft_number() == draft {
            self.timeline.update(cx, |tl, cx| tl.carry_draft_into(&sid, cx));
            self.select_session(sid.clone(), cx);
        }
        if let Some((message, e)) = failed {
            self.return_unsent(Some(sid), message, unsent_reason(&e), window, cx);
        }
    }

    /// 消息没发出去：连同原因留在输入框上方。用户这时在看别的地方，就再弹一条提示
    fn return_unsent(
        &mut self,
        target: Option<SessionId>,
        message: Message,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 等结果的时候任务可能已经被移除了
        let target = target.filter(|sid| self.sessions_cache.contains_key(sid));
        if self.settings_open || self.timeline.read(cx).shown_session() != target.as_ref() {
            let place = match target.as_ref().and_then(|sid| self.sessions_cache.get(sid)) {
                Some(sess) => format!("「{}」", crate::panes::sidebar::display_title(&sess.title)),
                None => "「新建任务」页".into(),
            };
            window.push_notification(
                Notification::error(format!("消息{reason}。内容留在{place}的输入框上方。")),
                cx,
            );
        }
        self.timeline
            .update(cx, |tl, cx| tl.return_unsent(Unsent { target, message, reason: reason.into() }, cx));
    }

    fn select_session(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        self.active_session_id = Some(session_id.clone());
        self.diff_stat = None;
        self.sidebar
            .update(cx, |sb, cx| sb.set_active_session(Some(session_id.clone()), cx));
        self.mark_seen(cx);
        cx.notify();

        let sess_meta = self.sessions_cache.get(&session_id).cloned();
        // 马上换过去，不等对话加载出来：等的时候写的、发的都该算这个任务的
        if self.timeline.read(cx).shown_session() != Some(&session_id) {
            self.timeline
                .update(cx, |tl, cx| tl.set_session_snapshot(sess_meta.clone(), vec![], vec![], cx));
            self.inspector
                .update(cx, |ins, cx| ins.set_snapshot(sess_meta.clone(), vec![], cx));
        }
        self.timeline.update(cx, |tl, cx| {
            tl.set_load_error(None, cx);
            tl.set_branch(None, cx)
        });
        if let Some(ref sess) = sess_meta {
            self.refresh_branch(sess, cx);
        }
        let client = self.client.clone();
        self.loads += 1;
        let load = self.loads;
        self.loading = Some((load, Vec::new()));
        self.load_failed = false;

        cx.spawn(async move |this, cx| {
            let loaded = client.get_session_timeline(session_id.clone()).await;

            let _ = this.update(cx, |ws, cx| {
                // 加载期间用户可能已切到别的任务
                let Some((_, pending)) = ws.loading.take_if(|(current, _)| *current == load) else {
                    return;
                };
                if ws.active_session_id.as_ref() != Some(&session_id) {
                    return;
                }
                match loaded {
                    Ok((turns, items)) => {
                        // 加载期间任务的状态、标题可能变了
                        let sess_meta = ws.sessions_cache.get(&session_id).cloned().or(sess_meta);
                        ws.timeline.update(cx, |tl, cx| {
                            tl.set_session_snapshot(sess_meta.clone(), turns.clone(), items, cx)
                        });
                        ws.inspector
                            .update(cx, |ins, cx| ins.set_snapshot(sess_meta, turns, cx));
                    }
                    Err(e) => {
                        ws.load_failed = true;
                        let reason = match e {
                            ClientError::NotConnected | ClientError::Disconnected => {
                                "还没连上后台服务，连上后会自动加载".to_string()
                            }
                            ClientError::Rpc(error) => error.message,
                            other => other.to_string(),
                        };
                        ws.timeline.update(cx, |tl, cx| tl.set_load_error(Some(reason.into()), cx));
                    }
                }
                // 对话没加载出来也要问：不然审阅面板会一直停在「正在读取改动…」
                ws.refresh_diff(session_id, cx);
                for batch in pending {
                    ws.apply_conversation(batch, cx);
                }
            });
        })
        .detach();
    }

    /// 任务的文件夹：项目的，或者不属于任何项目时它自己的
    fn folder_of(&self, session: &Session, cx: &App) -> Option<PathBuf> {
        match &session.project_id {
            Some(id) => self.projects.iter().find(|p| &p.id == id).map(|p| p.root_path.clone().into()),
            None => DesktopSettings::data_dir(cx).map(|dir| session.own_folder(&dir)),
        }
    }

    /// 任务的改动和分支在哪个目录里看；不归 Git 管时返回 `None`
    fn checkout_of(&self, session: &Session, cx: &App) -> Option<PathBuf> {
        let dir = session.worktree_path.clone().map(PathBuf::from).or_else(|| self.folder_of(session, cx));
        dir.filter(|dir| session.may_use_git(dir))
    }

    /// 眼前的任务，和它的 [`Self::checkout_of`]
    fn watched_checkout(&self, cx: &App) -> Option<(SessionId, PathBuf)> {
        let session = self.sessions_cache.get(self.active_session_id.as_ref()?)?;
        Some((session.id.clone(), self.checkout_of(session, cx)?))
    }

    /// 文件或提交可能在应用外面变了：重新读眼前任务的改动和分支
    fn reread_checkout(&mut self, cx: &mut Context<Self>) {
        // 没连上、对话还在加载的话，等连上、加载完自然会读
        if !matches!(self.connection_state, ConnectionState::Connected { .. }) || self.loading.is_some() {
            return;
        }
        let Some(session) = self.active_session_id.as_ref().and_then(|id| self.sessions_cache.get(id)).cloned() else {
            return;
        };
        self.refresh_branch(&session, cx);
        self.refresh_diff(session.id, cx);
    }

    /// 读取任务工作目录当前所在的 Git 分支，显示在输入框下方
    fn refresh_branch(&self, session: &Session, cx: &mut Context<Self>) {
        let Some(dir) = self.checkout_of(session, cx) else {
            return;
        };
        let sid = session.id.clone();
        let lookup = cx.background_executor().spawn(async move {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["branch", "--show-current"])
                .output()
                .ok()?;
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (out.status.success() && !name.is_empty()).then_some(name)
        });
        cx.spawn(async move |this, cx| {
            let branch = lookup.await;
            let _ = this.update(cx, |ws, cx| {
                if ws.active_session_id.as_ref() == Some(&sid) {
                    ws.timeline.update(cx, |tl, cx| tl.set_branch(branch, cx));
                }
            });
        })
        .detach();
    }

    /// 重新取改动：审阅面板里的那份，和右上角还没提交的增删行数
    fn refresh_diff(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.diff_loads += 1;
        let load = self.diff_loads;
        // 审阅面板里选的比较范围（未提交 / 分支改动 / 上一轮改动）
        let scope = self.inspector.read(cx).scope();
        let checkout = self.sessions_cache.get(&session_id).and_then(|session| self.checkout_of(session, cx));
        cx.spawn(async move |this, cx| {
            // 等结果的时候换了任务，或者又取了一次（比如换了范围），这份就过时了
            let current =
                |ws: &Self| ws.diff_loads == load && ws.active_session_id.as_ref() == Some(&session_id);
            let ask = |scope: DiffScope| client.get_session_diff(session_id.clone(), scope);

            // 要在取之前记：取的过程中又提交了，下次看的时候才会发现
            let head = cx.background_executor().spawn(async move { head_moved_at(&checkout?) }).await;
            let _ = this.update(cx, |ws, _| {
                if current(ws) {
                    ws.diff_head = Some((session_id.clone(), head));
                }
            });

            let diff = ask(scope.clone()).await;
            let shown = this.update(cx, |ws, cx| {
                if !current(ws) {
                    return false;
                }
                match diff {
                    Ok((files, summary)) => {
                        if scope == DiffScope::Uncommitted {
                            ws.set_diff_stat(&files, &summary, cx);
                        }
                        ws.inspector
                            .update(cx, |ins, cx| ins.set_diff(files, summary, scope.clone(), cx));
                    }
                    Err(e) => ws
                        .inspector
                        .update(cx, |ins, cx| ins.set_diff_failed(failure_reason(e), scope.clone(), cx)),
                }
                true
            });
            // 面板里看的是别的范围：右上角的要另外问
            if scope == DiffScope::Uncommitted || !shown.unwrap_or(false) {
                return;
            }
            if let Ok((files, summary)) = ask(DiffScope::Uncommitted).await {
                let _ = this.update(cx, |ws, cx| {
                    if current(ws) {
                        ws.set_diff_stat(&files, &summary, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn set_diff_stat(&mut self, files: &[DiffFile], summary: &str, cx: &mut Context<Self>) {
        // 不是 Git 仓库时，不知道改了什么，不能说「无改动」
        self.diff_stat = (summary != DIFF_NOT_A_REPO)
            .then(|| files.iter().fold((0, 0), |(add, del), f| (add + f.additions, del + f.deletions)));
        cx.notify();
    }

    fn open_folder_dialog(&mut self, cx: &mut Context<Self>) {
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择项目仓库文件夹".into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(dir) = paths.into_iter().next() else {
                return;
            };
            let root_path = dir.to_string_lossy().to_string();
            let name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("project")
                .to_string();
            let _ = this.update(cx, |ws, cx| ws.create_project(name, root_path, cx));
        })
        .detach();
    }

    fn create_project(&self, name: String, root_path: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let handle = self.window;
        cx.spawn(async move |this, cx| {
            match client.create_project(name, root_path).await {
                Ok(proj) => {
                    let _ = this.update(cx, |ws, cx| {
                        // 新项目加进来后直接停在新建任务页，并预选它
                        ws.enter_draft(Some(proj.id), cx);
                        ws.load_initial_data(cx);
                    });
                }
                Err(e) => {
                    let message = format!("没能打开这个文件夹：{}", failure_reason(e));
                    let _ = handle.update(cx, |_, window, cx| {
                        window.push_notification(Notification::error(message), cx);
                    });
                }
            }
        })
        .detach();
    }

    /// 任务的元信息（标题、状态、配置）变了：更新缓存、侧边栏和正在显示的页面
    fn apply_session_update(&mut self, sess: Session, cx: &mut Context<Self>) {
        if self.removed_sessions.contains(&sess.id) {
            return;
        }
        self.sessions_cache.insert(sess.id.clone(), sess.clone());
        self.sidebar
            .update(cx, |sb, cx| sb.upsert_session(sess.clone(), cx));
        if self.active_session_id.as_ref() == Some(&sess.id) {
            self.timeline
                .update(cx, |tl, cx| tl.update_session_meta(sess.clone(), cx));
            self.inspector
                .update(cx, |ins, cx| ins.update_session(sess, cx));
            // 标题栏显示的任务标题取自缓存
            cx.notify();
        }
    }

    fn rename_session(&self, session_id: SessionId, title: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let renamed = client.rename_session(session_id, title).await;
            let _ = this.update(cx, |ws, cx| match renamed {
                Ok(sess) => ws.apply_session_update(sess, cx),
                Err(e) => {
                    tracing::warn!("failed to rename session: {e}");
                    // 侧边栏已经先显示了新名字，失败了要改回去
                    ws.load_initial_data(cx);
                }
            });
        })
        .detach();
    }

    /// 移除任务前告诉用户会失去什么
    fn task_removal_note(&self, session_id: &SessionId, cx: &App) -> String {
        let session = self.sessions_cache.get(session_id);
        let title = session
            .map(|s| crate::panes::sidebar::display_title(&s.title))
            .unwrap_or_else(|| "新任务".into());
        if session.is_some_and(|s| s.worktree_path.is_some()) {
            return format!(
                "「{title}」的对话记录和它的独立 Worktree 目录会被删除，对话记录无法恢复。\n\n\
                 目录里没提交的改动会先存成一份 Git 快照，已提交的内容保留在分支上；\
                 被 .gitignore 忽略的文件不会保留。"
            );
        }
        let Some(session) = session.filter(|s| s.project_id.is_none()) else {
            return format!("「{title}」的对话记录会被删除且无法恢复，项目里的文件不受影响。");
        };
        let mut note = format!("「{title}」的对话记录会被删除且无法恢复。");
        let made = |folder: &PathBuf| std::fs::read_dir(folder).is_ok_and(|mut files| files.next().is_some());
        if let Some(folder) = self.folder_of(session, cx).filter(made) {
            note.push_str(&format!("\n\n它做出来的文件不会删除，留在 {}", folder.display()));
        }
        note
    }

    /// 移除不可撤销，先问一句
    fn confirm_delete_session(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let description = self.task_removal_note(&session_id, cx);
        let workspace = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let workspace = workspace.clone();
            let session_id = session_id.clone();
            alert
                .confirm()
                .title("移除任务")
                .description(description.clone())
                .ok_text("移除")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
                .on_ok(move |_, window, cx| {
                    let _ = workspace.update(cx, |ws, cx| {
                        ws.delete_session(session_id.clone(), window, cx);
                    });
                    true
                })
        });
    }

    fn delete_session(&mut self, session_id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            let deleted = client.delete_session(session_id.clone()).await;
            let _ = this.update_in(cx, |ws, window, cx| match deleted {
                Ok(backup_refs) => {
                    notify_worktree_backups(&backup_refs, window, cx);
                    ws.forget_session(&session_id, cx)
                }
                Err(e) => window.push_notification(Notification::error(removal_failure("任务", e)), cx),
            });
        })
        .detach();
    }

    /// 任务已在 daemon 那边删除：从界面上拿掉；正在看的就是它时换到最近的另一个任务
    fn forget_session(&mut self, session_id: &SessionId, cx: &mut Context<Self>) {
        self.removed_sessions.insert(session_id.clone());
        self.sessions_cache.remove(session_id);
        self.clear_alert(session_id, cx);
        self.sidebar
            .update(cx, |sb, cx| sb.remove_session(session_id, cx));
        self.timeline
            .update(cx, |tl, cx| tl.forget_session(session_id, cx));
        if self.active_session_id.as_ref() == Some(session_id) {
            let next = self
                .sessions_cache
                .values()
                .max_by_key(|s| s.updated_at_ms)
                .map(|s| s.id.clone());
            match next {
                Some(next) => self.select_session(next, cx),
                None => self.enter_draft(None, cx),
            }
        }
        cx.notify();
    }

    /// 移除项目会连它的全部任务一起删掉，不可撤销，先问一句
    fn confirm_delete_project(&mut self, project_id: ProjectId, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.projects.iter().find(|p| p.id == project_id).map(|p| p.name.as_str()).unwrap_or_default();
        let tasks = self.sessions_cache.values().filter(|s| s.project_id.as_ref() == Some(&project_id));
        let worktrees = tasks.clone().filter(|s| s.worktree_path.is_some()).count();
        let description = project_removal_note(name, tasks.count(), worktrees);
        let workspace = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let workspace = workspace.clone();
            let project_id = project_id.clone();
            alert
                .confirm()
                .title("移除项目")
                .description(description.clone())
                .ok_text("移除")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
                .on_ok(move |_, window, cx| {
                    let _ = workspace.update(cx, |ws, cx| {
                        ws.delete_project(project_id.clone(), window, cx);
                    });
                    true
                })
        });
    }

    fn delete_project(&self, project_id: ProjectId, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.settings.update(cx, |st, cx| st.set_removing(&project_id, true, cx));
        cx.spawn_in(window, async move |this, cx| {
            let deleted = client.delete_project(project_id.clone()).await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.settings.update(cx, |st, cx| st.set_removing(&project_id, false, cx));
                match deleted {
                    Ok(backup_refs) => {
                        let removed: Vec<SessionId> = ws
                            .sessions_cache
                            .values()
                            .filter(|s| s.project_id.as_ref() == Some(&project_id))
                            .map(|s| s.id.clone())
                            .collect();
                        for sid in &removed {
                            ws.timeline.update(cx, |tl, cx| tl.forget_session(sid, cx));
                            ws.clear_alert(sid, cx);
                        }
                        notify_worktree_backups(&backup_refs, window, cx);
                        ws.load_initial_data(cx)
                    }
                    Err(e) => window.push_notification(Notification::error(removal_failure("项目", e)), cx),
                }
            });
        })
        .detach();
    }

    /// 回退 `turn_id` 之前要让用户知道的
    fn rewind_warning(&self, session_id: &SessionId, turn_id: &TurnId, cx: &App) -> RewindWarning {
        let session = self.sessions_cache.get(session_id);
        let turns = self.timeline.read(cx).turns();
        // 文件以那一轮起第一个真正执行过的为准，中间没轮到就取消的不算
        let restores_files = turns
            .iter()
            .skip_while(|turn| &turn.id != turn_id)
            .find(|turn| {
                turn.checkpoint_ref.is_some() || !matches!(turn.status, TurnStatus::Queued | TurnStatus::Cancelled)
            })
            .is_some_and(|turn| turn.checkpoint_ref.is_some());
        let background = session.map(|s| s.background.iter().map(|task| task.description.clone()).collect());
        RewindWarning {
            restores_files,
            background: background.unwrap_or_default(),
            others: match session {
                Some(session) if restores_files => self.others_at_work(session, cx),
                _ => Vec::new(),
            },
        }
    }

    /// 和 `session` 在同一个文件夹里工作、现在正在运行的其他任务的标题。
    /// 一个任务的文件夹在另一个的里面时也算；独立 Worktree 里的任务谁也不影响
    fn others_at_work(&self, session: &Session, cx: &App) -> Vec<SharedString> {
        let folder = |session: &Session| {
            let path = self.folder_of(session, cx).filter(|_| session.worktree_path.is_none())?;
            Some(path.canonicalize().unwrap_or(path))
        };
        let Some(here) = folder(session) else {
            return Vec::new();
        };
        let mut others: Vec<&Session> = self
            .sessions_cache
            .values()
            .filter(|other| other.id != session.id)
            .filter(|other| matches!(other.status, SessionStatus::Running | SessionStatus::WaitingApproval))
            .filter(|other| folder(other).is_some_and(|there| here.starts_with(&there) || there.starts_with(&here)))
            .collect();
        others.sort_by_key(|other| std::cmp::Reverse(other.updated_at_ms));
        others.into_iter().map(|other| display_title(&other.title)).collect()
    }

    /// 回退会把工作目录重置到那一轮开始前，之后的改动全部丢掉，所以先问一句
    fn confirm_rewind(
        &mut self,
        session_id: SessionId,
        turn_id: TurnId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.timeline.read(cx).is_rewinding(&session_id) {
            window.push_notification(Notification::warning("这个任务正在回退，请等它完成"), cx);
            return;
        }
        let workspace = cx.entity().downgrade();
        let warning = self.rewind_warning(&session_id, &turn_id, cx);
        let description: SharedString = warning.description().into();
        let despite_others = !warning.others.is_empty();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let workspace = workspace.clone();
            let session_id = session_id.clone();
            let turn_id = turn_id.clone();
            alert
                .confirm()
                .title(if despite_others { "别的任务正在这个文件夹里工作" } else { "回退到这一轮之前" })
                .description(description.clone())
                .ok_text(if despite_others { "仍然回退" } else { "回退" })
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
                .on_ok(move |_, window, cx| {
                    let _ = workspace.update(cx, |ws, cx| {
                        ws.rewind_to_turn(session_id.clone(), turn_id.clone(), despite_others, window, cx);
                    });
                    true
                })
        });
    }

    fn rewind_to_turn(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        despite_others: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let sid = session_id.clone();
        self.timeline.update(cx, |tl, cx| tl.set_rewinding(&sid, true, cx));

        cx.spawn_in(window, async move |this, cx| {
            let rewound = client.rewind_to_turn(session_id, turn_id, despite_others).await;
            let _ = this.update(cx, |ws, cx| ws.timeline.update(cx, |tl, cx| tl.set_rewinding(&sid, false, cx)));
            let _ = this.update_in(cx, |ws, window, cx| match rewound {
                Ok(rewound) => {
                    if let Some(backup) = &rewound.backup_ref {
                        window.push_notification(
                            Notification::success(format!(
                                "已回退。回退前的文件保存在 Git 快照 {backup} 里。"
                            )),
                            cx,
                        );
                    }
                    let mismatch = match rewound.agent_memory {
                        AgentMemory::StillRemembers => Some(
                            "读不了 Agent 自己的会话记录，它仍然记得回退掉的对话。\
                             想让它从头考虑，请新建一个任务。",
                        ),
                        // 前面没有剩下对话，也就没有该记得而不记得的
                        AgentMemory::Forgotten if !rewound.turns.is_empty() => Some(
                            "找不到 Agent 自己的会话记录，它不记得剩下的这些对话了。\
                             接着聊时，请把需要的背景再说一遍。",
                        ),
                        _ => None,
                    };
                    if let Some(message) = mismatch {
                        window.push_notification(Notification::warning(message), cx);
                    }
                    // 回退期间切到了别的任务，就不用刷新眼前的界面了
                    if ws.active_session_id.as_ref() != Some(&sid) {
                        return;
                    }
                    // 现在再取：回退会让 Agent 换一个会话，这时缓存里可能已经是新的了
                    let sess_meta = ws.sessions_cache.get(&sid).cloned();
                    ws.timeline.update(cx, |tl, cx| {
                        tl.set_session_snapshot(
                            sess_meta.clone(),
                            rewound.turns.clone(),
                            rewound.items,
                            cx,
                        )
                    });
                    ws.inspector
                        .update(cx, |ins, cx| ins.set_snapshot(sess_meta, rewound.turns, cx));
                    ws.refresh_diff(sid, cx);
                }
                Err(e) => {
                    let reason = match e {
                        ClientError::Rpc(error) => error.message,
                        other => other.to_string(),
                    };
                    window.push_notification(
                        Notification::error(format!("回退失败：{reason}")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn on_focus_composer(&mut self, _: &FocusComposer, window: &mut Window, cx: &mut Context<Self>) {
        self.timeline
            .update(cx, |tl, cx| tl.focus_composer(window, cx));
    }

    fn on_toggle_context_panel(&mut self, _: &ToggleContextPanel, _: &mut Window, cx: &mut Context<Self>) {
        // 设置页盖住了主界面，这时打开也看不见
        if !self.settings_open {
            self.timeline.update(cx, |tl, cx| tl.toggle_context_panel(cx));
        }
    }

    fn on_new_task(&mut self, _: &NewTask, window: &mut Window, cx: &mut Context<Self>) {
        self.start_new_task(window, cx);
    }

    fn on_open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
    }

    /// 切到设置页（整页替换主界面），焦点交给它以便 Esc 返回
    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = true;
        let focus = self.settings.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// 从设置页回到主界面，原来在看的任务和输入到一半的内容都还在
    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        self.settings_open = false;
        self.settings
            .update(cx, |st, cx| st.clear_search(window, cx));
        self.timeline
            .update(cx, |tl, cx| tl.focus_composer(window, cx));
        self.mark_seen(cx);
        cx.notify();
    }

    fn on_cancel_active(
        &mut self,
        _: &CancelActiveTurn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 设置页里按 Esc 是返回，不该去打断后台正在跑的任务
        if self.settings_open {
            self.close_settings(window, cx);
            return;
        }
        // 在搜索框里按 Esc 是不搜了，不是要停下 Agent。有字时先由输入框清空，清空了才轮到这里
        let searching = [self.sidebar.read(cx).search_focus(cx), self.inspector.read(cx).filter_focus(cx)];
        if searching.iter().any(|focus| focus.is_focused(window)) {
            self.focus_composer(window, cx);
            return;
        }
        if let Some((sid, tid)) = self.timeline.read(cx).active_running_turn() {
            self.stop_turn(sid, tid, window, cx);
        }
    }

    fn stop_turn(&self, session_id: SessionId, turn_id: TurnId, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Err(e) = client.cancel_turn(session_id, turn_id).await {
                let _ = this.update_in(cx, |_, window, cx| {
                    let message = format!("没能停止：{}", failure_reason(e));
                    window.push_notification(Notification::error(message), cx);
                });
            }
        })
        .detach();
    }

    /// 主区域顶部的标题栏：任务标题 + 改动统计 + 右侧面板开关
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted_fg = cx.theme().muted_foreground;
        let title = self
            .active_session_id
            .as_ref()
            .and_then(|sid| self.sessions_cache.get(sid))
            .map(|s| crate::panes::sidebar::display_title(&s.title))
            .unwrap_or_else(|| "新建任务".into());
        let has_session = self.active_session_id.is_some();

        div().id("main-titlebar").child(
            TitleBar::new()
                .h(HEADER_HEIGHT)
                // 有背景图片时标题栏不遮挡它
                .bg(panel_bg(cx.theme().background, 0., cx))
                .border_b_0()
                // 侧边栏展开时红绿灯在侧边栏里，这里不需要再为它留白
                .when(self.sidebar_open, |bar| bar.pl_4())
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .when(!self.sidebar_open, |el| {
                            el.child(
                                Button::new("show-sidebar")
                                    .ghost()
                                    .small()
                                    .icon(IconName::PanelLeft)
                                    .tooltip("展开侧边栏")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sidebar_open = true;
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(div().text_sm().truncate().child(title)),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .pr_3()
                        .gap_2()
                        .items_center()
                        .when_some(self.diff_stat.filter(|_| has_session), |el, (add, del)| {
                            el.child(
                                h_flex()
                                    .gap_1p5()
                                    .text_sm()
                                    .when(add == 0 && del == 0, |el| {
                                        el.child(div().text_color(muted_fg).child("无改动"))
                                    })
                                    .when(add > 0, |el| {
                                        el.child(
                                            div()
                                                .text_color(cx.theme().success)
                                                .child(format!("+{add}")),
                                        )
                                    })
                                    .when(del > 0, |el| {
                                        el.child(
                                            div()
                                                .text_color(cx.theme().danger)
                                                .child(format!("-{del}")),
                                        )
                                    }),
                            )
                        })
                        .when(has_session, |el| {
                            el.child(
                                Button::new("toggle-inspector")
                                    .ghost()
                                    .small()
                                    .icon(IconName::PanelRight)
                                    .tooltip(if self.inspector_open {
                                        "收起审阅面板"
                                    } else {
                                        "展开审阅面板（改动与检查点）"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.inspector_open = !this.inspector_open;
                                        cx.notify();
                                    })),
                            )
                        }),
                ),
        )
    }
}

/// 移除项目前告诉用户会失去什么
fn project_removal_note(name: &str, tasks: usize, worktrees: usize) -> String {
    // 列表可能没加载出来，这时数出来是 0，不能说它没有任务
    let count = if tasks == 0 { "所有任务".into() } else { format!(" {tasks} 个任务") };
    let mut note = format!(
        "「{name}」的{count}会一起移除，对话记录无法恢复。项目文件夹里的文件不受影响。"
    );
    if worktrees > 0 {
        note.push_str(&format!(
            "\n\n其中 {worktrees} 个任务的独立 Worktree 目录会被删除。没提交的改动会先存成 Git 快照，\
             已提交的内容保留在分支上；被 .gitignore 忽略的文件不会保留。"
        ));
    }
    note
}

/// 移除任务或项目后，告诉用户 Worktree 里没提交的改动存到了哪里；没有要存的就不打扰
fn notify_worktree_backups(backup_refs: &[String], window: &mut Window, cx: &mut App) {
    if backup_refs.is_empty() {
        return;
    }
    let refs = backup_refs.join("、");
    window.push_notification(
        Notification::success(format!("已移除。没提交的改动保存在 Git 快照 {refs} 里。")),
        cx,
    );
}

/// 审阅面板的宽度：占主区域的六成，但要给对话留出能正常用输入框的宽度
fn review_panel_width(available: Pixels) -> Pixels {
    const CHAT_MIN: Pixels = px(460.);
    const PANEL_MIN: Pixels = px(360.);
    const PANEL_MAX: Pixels = px(980.);
    (available * 0.6)
        .min(PANEL_MAX)
        .min(available - CHAT_MIN)
        .max(PANEL_MIN)
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_inspector = self.inspector_open && self.active_session_id.is_some();
        let sidebar_width = if self.sidebar_open { SIDEBAR_WIDTH } else { px(0.) };
        let review_width = review_panel_width(window.viewport_size().width - sidebar_width);
        let background = cx.theme().background;

        let root = div()
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_focus_composer))
            .on_action(cx.listener(Self::on_cancel_active))
            .on_action(cx.listener(Self::on_new_task))
            .on_action(cx.listener(Self::on_open_settings))
            .on_action(cx.listener(Self::on_toggle_context_panel))
            .relative()
            .size_full()
            .bg(background)
            .text_color(cx.theme().foreground);

        if self.settings_open {
            return root.child(self.settings.clone());
        }

        root
            // 背景图片铺满整个窗口，上面盖一层主题底色把它冲淡到设定的浓度
            .when_some(DesktopSettings::background(cx), |el, (path, strength)| {
                el.child(
                    img(path)
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(background.opacity(1. - strength)),
                )
            })
            .child(
                h_flex()
                    .relative()
                    .size_full()
                    .items_start()
                    .when(self.sidebar_open, |el| el.child(self.sidebar.clone()))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.render_header(cx))
                            .children(self.render_connection_problem(cx))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .child(self.timeline.clone())
                                    .when(show_inspector, |el| {
                                        el.child(
                                            div()
                                                .w(review_width)
                                                .h_full()
                                                .flex_shrink_0()
                                                .child(self.inspector.clone()),
                                        )
                                    }),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use agent_client::ClientConfig;
    use agent_protocol::{ClientMessage, RpcMethod, RpcResponseData, RpcResult, ServerMessage, Turn};
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;

    use super::*;
    // `super::*` 会带入 gpui 的同名 `test` 宏并遮蔽内建的 #[test]，这里显式取回内建版本
    use core::prelude::v1::test;

    /// 一个连不上 daemon 的主界面。返回的 Runtime 要留着，客户端跑在它上面
    fn offline_workspace(
        cx: &mut TestAppContext,
    ) -> (tokio::runtime::Runtime, WindowHandle<Root>, Entity<WorkspaceView>) {
        // 占一个端口再放掉：没有 daemon 在那里
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        workspace_on(port, cx)
    }

    fn workspace_on(
        port: u16,
        cx: &mut TestAppContext,
    ) -> (tokio::runtime::Runtime, WindowHandle<Root>, Entity<WorkspaceView>) {
        cx.update(gpui_kit::init);
        cx.executor().allow_parking();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = {
            let _guard = rt.enter();
            DaemonClient::start(ClientConfig {
                ws_url: format!("ws://127.0.0.1:{port}"),
                token_override: Some("t".into()),
                auto_spawn_daemon: false,
                ..Default::default()
            })
        };
        let mut workspace = None;
        let window = cx.add_window(|window, cx| {
            let dir = std::env::temp_dir();
            let view = cx.new(|cx| WorkspaceView::new(client, rt.handle(), dir, None, window, cx));
            workspace = Some(view.clone());
            Root::new(view, window, cx)
        });
        (rt, window, workspace.unwrap())
    }

    fn task(title: &str, project_id: &ProjectId) -> Session {
        Session {
            id: SessionId::new(),
            project_id: Some(project_id.clone()),
            title: title.into(),
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            worktree_path: None,
            worktree_subdir: None,
            provider_session_id: None,
            status: SessionStatus::Idle,
            created_at_ms: 0,
            updated_at_ms: 0,
            context_usage: None,
            background: Vec::new(),
            queue_held: false,
        }
    }

    #[gpui_kit::test]
    fn a_rewind_says_what_else_it_touches(cx: &mut TestAppContext) {
        let (_rt, _window, workspace) = offline_workspace(cx);
        let base = std::env::temp_dir().join(format!("orch-rewind-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(base.join("repo/web")).unwrap();
        let project = |path: &str| Project {
            id: ProjectId::new(),
            name: path.into(),
            root_path: base.join(path).to_string_lossy().into(),
            created_at_ms: 0,
        };
        // 不使用项目的任务各有各的文件夹。后来又把其中一个的打开成了项目
        cx.update(|cx| cx.set_global(DesktopSettings::load(&base)));
        let loose = Session { project_id: None, status: SessionStatus::Running, ..task("不使用项目", &ProjectId::new()) };
        let opened = loose.own_folder(Path::new("")).to_string_lossy().into_owned();
        let projects = [project("repo"), project("repo/web"), project("repo-2"), project(&opened)];
        let running = |title: &str, project: &Project, at: i64| Session {
            status: SessionStatus::Running,
            updated_at_ms: at,
            ..task(title, &project.id)
        };
        let mine = Session {
            background: vec![agent_protocol::BackgroundTask {
                id: "b".into(),
                kind: agent_protocol::BackgroundKind::Command,
                description: "开发服务器".into(),
            }],
            ..task("我的", &projects[0].id)
        };
        let sessions = [
            mine.clone(),
            running("同一个文件夹", &projects[0], 1),
            Session { status: SessionStatus::WaitingApproval, ..running("", &projects[1], 2) },
            // 下面这些都不受影响：没在运行、有自己的 Worktree、在别的文件夹
            task("闲着", &projects[0].id),
            Session { worktree_path: Some("/tmp/wt".into()), ..running("有 Worktree", &projects[0], 3) },
            running("名字像", &projects[2], 4),
            loose.clone(),
        ];
        let at = |checkpoint: Option<&str>, status: TurnStatus| agent_protocol::Turn {
            id: TurnId::new(),
            session_id: mine.id.clone(),
            user_prompt: String::new(),
            attachments: vec![],
            checkpoint_ref: checkpoint.map(Into::into),
            provider_session_id: None,
            status,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        };
        // 第一轮时还不是 Git 仓库；第二条没轮到就取消了
        let turns = [
            at(None, TurnStatus::Completed),
            at(None, TurnStatus::Cancelled),
            at(Some("ref"), TurnStatus::Completed),
        ];
        let warn = |cx: &mut TestAppContext, mine: &Session, nth: usize| {
            workspace.update(cx, |ws, cx| {
                ws.projects = projects.to_vec();
                ws.sessions_cache = sessions.iter().map(|s| (s.id.clone(), s.clone())).collect();
                ws.sessions_cache.insert(mine.id.clone(), mine.clone());
                ws.timeline.update(cx, |tl, cx| tl.set_session_snapshot(Some(mine.clone()), turns.to_vec(), vec![], cx));
                ws.rewind_warning(&mine.id, &turns[nth].id, cx)
            })
        };

        let warning = warn(cx, &mine, 1);
        assert_eq!(warning.others, ["新任务", "同一个文件夹"]);
        let text = warning.description();
        assert!(text.starts_with("「新任务」「同一个文件夹」正在运行。"), "{text}");
        assert!(text.contains("恢复成") && text.contains("「开发服务器」会一起停止") && text.contains("快照"), "{text}");

        // 不会动文件，也就影响不到别人，要说清楚文件不会恢复
        let warning = warn(cx, &mine, 0);
        assert_eq!((warning.restores_files, warning.others.len()), (false, 0));
        let text = warning.description();
        assert!(text.contains("文件不会恢复") && !text.contains("快照"), "{text}");

        // 自己在独立的 Worktree 里
        let apart = Session { worktree_path: Some("/tmp/mine".into()), background: vec![], ..mine.clone() };
        let warning = warn(cx, &apart, 2);
        assert_eq!(warning, RewindWarning { restores_files: true, background: vec![], others: vec![] });

        let there = Session { project_id: Some(projects[3].id.clone()), ..mine.clone() };
        assert_eq!(warn(cx, &there, 2).others, ["不使用项目"]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[gpui_kit::test]
    fn a_task_that_needs_the_user_speaks_up_unless_it_is_in_view(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        cx.update(|cx| cx.set_app_identity("test", "test"));
        let project = ProjectId::new();
        let (watched, other) = (task("眼前的任务", &project), task("别的任务", &project));
        workspace.update(cx, |ws, cx| {
            for sess in [&watched, &other] {
                ws.apply_session_update(sess.clone(), cx);
            }
            ws.select_session(watched.id.clone(), cx);
        });

        let turn = |sess: &Session, status: TurnStatus| Turn {
            id: TurnId::new(),
            session_id: sess.id.clone(),
            user_prompt: String::new(),
            attachments: vec![],
            checkpoint_ref: None,
            provider_session_id: None,
            status,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        };
        let with = |sess: &Session, status: SessionStatus| Session { status, ..sess.clone() };
        let send = |cx: &mut TestAppContext, batch: UiBatch| {
            workspace.update(cx, |ws, cx| ws.apply_batch(batch, cx));
            cx.run_until_parked();
        };
        // daemon 先说一轮结束了，后面没有排队的才说任务空闲了
        let end = |cx: &mut TestAppContext, sess: &Session, status: TurnStatus| {
            send(cx, UiBatch { updated_turns: vec![turn(sess, status)], ..Default::default() });
            send(cx, UiBatch { updated_sessions: vec![with(sess, SessionStatus::Idle)], ..Default::default() });
        };
        let run = |cx: &mut TestAppContext, sess: &Session| {
            send(cx, UiBatch { updated_sessions: vec![with(sess, SessionStatus::Running)], ..Default::default() });
            send(cx, UiBatch { updated_turns: vec![turn(sess, TurnStatus::Running)], ..Default::default() });
        };
        // 通知中心里现在有哪些
        let notices = |cx: &mut TestAppContext| -> Vec<(String, String)> {
            let delivered = cx.delivered_system_notifications();
            delivered.into_iter().map(|n| (n.title.to_string(), n.body.to_string())).collect()
        };
        let notice = |title: &str, body: &str| vec![(title.to_string(), body.to_string())];
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, _| window.activate_window());
        cx.run_until_parked();

        // 就在眼前的，看得见，不用提醒
        end(cx, &watched, TurnStatus::Completed);
        assert_eq!(notices(cx), []);

        // 别的任务：还有排队的消息时不算做完；自己停下的不提醒；改名这类更新也不提醒
        send(cx, UiBatch { updated_turns: vec![turn(&other, TurnStatus::Completed)], ..Default::default() });
        run(cx, &other);
        assert_eq!(notices(cx), []);
        end(cx, &other, TurnStatus::Cancelled);
        send(cx, UiBatch { updated_sessions: vec![with(&other, SessionStatus::Idle)], ..Default::default() });
        assert_eq!(notices(cx), []);
        end(cx, &other, TurnStatus::Completed);
        assert_eq!(notices(cx), notice("别的任务", "已完成"));
        // 没打开看过，只是改了个名：消息还在
        let renamed = Session { title: "新名字".into(), ..other.clone() };
        send(cx, UiBatch { updated_sessions: vec![renamed], ..Default::default() });
        assert_eq!(notices(cx), notice("别的任务", "已完成"));

        // 又跑起来了：旧消息撤掉。等确认时说明要用什么，确认之后也撤掉
        run(cx, &other);
        assert_eq!(notices(cx), []);
        send(cx, UiBatch {
            updated_sessions: vec![with(&other, SessionStatus::WaitingApproval)],
            approvals: vec![(other.id.clone(), Alert::NeedsApproval("Bash".into()))],
            ..Default::default()
        });
        assert_eq!(notices(cx), notice("别的任务", "等你确认：要使用 Bash"));
        run(cx, &other);
        assert_eq!(notices(cx), []);
        // 提问也一样，直接说问的是什么
        send(cx, UiBatch {
            updated_sessions: vec![with(&other, SessionStatus::WaitingApproval)],
            approvals: vec![(other.id.clone(), Alert::NeedsAnswer("用哪个数据库？".into()))],
            ..Default::default()
        });
        assert_eq!(notices(cx), notice("别的任务", "想问你：用哪个数据库？"));
        run(cx, &other);
        assert_eq!(notices(cx), []);

        // 后台重启：做到一半的算出错，排在它后面的算取消，提醒的是前一个
        send(cx, UiBatch { updated_turns: vec![turn(&other, TurnStatus::Failed)], ..Default::default() });
        end(cx, &other, TurnStatus::Cancelled);
        assert_eq!(notices(cx), notice("别的任务", "出错了，没有做完"));
        // 又做了一轮，这回是用户自己停的
        run(cx, &other);
        end(cx, &other, TurnStatus::Cancelled);
        assert_eq!(notices(cx), []);

        // 等确认的时候断线了，重新加载时它已经不在等：通知不能一直挂着
        send(cx, UiBatch {
            updated_sessions: vec![with(&other, SessionStatus::WaitingApproval)],
            approvals: vec![(other.id.clone(), Alert::NeedsApproval("Bash".into()))],
            ..Default::default()
        });
        assert_eq!(notices(cx).len(), 1);
        workspace.update(cx, |ws, cx| {
            ws.sessions_cache.insert(other.id.clone(), other.clone());
            ws.drop_outdated_alerts(cx);
        });
        assert_eq!(notices(cx), []);

        // 窗口没在用时，眼前这个任务也要提醒；回到窗口就算看到了
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.deactivate_window();
        end(cx, &watched, TurnStatus::Failed);
        assert_eq!(notices(cx), notice("眼前的任务", "出错了，没有做完"));
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert_eq!(notices(cx), []);

        // 点通知：从设置页回来，打开那个任务，通知和侧边栏的标记都没了
        end(cx, &other, TurnStatus::Completed);
        assert_eq!(workspace.read_with(cx, |ws, _| ws.alerts.unseen().get(&other.id).cloned()), Some(Alert::Done));
        workspace.update(cx, |ws, _| ws.settings_open = true);
        workspace.update(cx, |ws, _| ws.initialized = true);
        cx.simulate_system_notification_response(SystemNotificationResponse {
            tag: other.id.0.clone().into(),
            action_id: None,
        });
        cx.run_until_parked();
        workspace.read_with(cx, |ws, _| {
            assert_eq!(ws.active_session_id, Some(other.id.clone()));
            assert!(!ws.settings_open && ws.alerts.unseen().is_empty());
        });
        assert_eq!(notices(cx), []);

        // 上次打开应用时留在通知中心的：打开那个任务也会撤掉
        cx.update(|cx| TaskAlerts::default().show(&watched, Alert::Done, cx));
        assert_eq!(notices(cx).len(), 1);
        workspace.update(cx, |ws, cx| ws.select_session(watched.id.clone(), cx));
        assert_eq!(notices(cx), []);
    }

    #[gpui_kit::test]
    fn removing_a_task_without_a_project_says_what_happens_to_its_files(cx: &mut TestAppContext) {
        let (_rt, _window, workspace) = offline_workspace(cx);
        let base = std::env::temp_dir().join(format!("orch-loose-{}", uuid::Uuid::new_v4()));
        cx.update(|cx| cx.set_global(DesktopSettings::load(&base)));
        let loose = Session { project_id: None, ..task("查汇率", &ProjectId::new()) };
        workspace.update(cx, |ws, _| ws.sessions_cache.insert(loose.id.clone(), loose.clone()));
        let note = |cx: &mut TestAppContext| workspace.read_with(cx, |ws, cx| ws.task_removal_note(&loose.id, cx));
        // 只聊了聊，什么文件都没有，就不用提
        assert_eq!(note(cx), "「查汇率」的对话记录会被删除且无法恢复。");
        let folder = loose.own_folder(&base);
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!note(cx).contains("文件"));
        std::fs::write(folder.join("rates.csv"), "1").unwrap();
        assert!(note(cx).ends_with(&format!("它做出来的文件不会删除，留在 {}", folder.display())), "{}", note(cx));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[gpui_kit::test]
    fn a_project_is_only_removed_after_confirming(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let project =
            Project { id: ProjectId::new(), name: "我的项目".into(), root_path: "/tmp".into(), created_at_ms: 0 };
        workspace.update(cx, |ws, cx| {
            ws.apply_session_update(task("任务", &project.id), cx);
            ws.projects = vec![project.clone()];
            ws.settings.update(cx, |st, cx| st.set_projects(vec![project.clone()], cx));
        });
        cx.update_window(window.into(), |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.open_settings(window, cx));
        })
        .unwrap();
        // 点一下，再画一帧；返回是否开着确认框、弹出了几条通知
        let click = |cx: &mut TestAppContext, id: ElementId| -> (bool, usize) {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click(id, cx);
            })
            .unwrap();
            let started = Instant::now();
            loop {
                cx.run_until_parked();
                let seen = cx
                    .update_window(window.into(), |_, window, cx| {
                        window.render_frame(cx);
                        (window.has_active_dialog(cx), window.notifications(cx).len())
                    })
                    .unwrap();
                // 真的去移除了的话，连不上 daemon 会弹一条通知，等它一会儿
                if seen.1 > 0 || started.elapsed() > Duration::from_millis(300) {
                    return seen;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        let remove: ElementId = ("remove-project", 0usize).into();
        assert_eq!(click(cx, "projects".into()), (false, 0));
        assert_eq!(click(cx, remove.clone()), (true, 0));
        assert_eq!(click(cx, "cancel".into()), (false, 0));
        assert_eq!(click(cx, remove.clone()), (true, 0));
        assert_eq!(click(cx, "ok".into()), (false, 1));
        // 没移除成，可以再来一次；正在移除时不能
        assert_eq!(click(cx, remove.clone()), (true, 1));
        assert_eq!(click(cx, "cancel".into()), (false, 1));
        workspace.update(cx, |ws, cx| ws.settings.update(cx, |st, cx| st.set_removing(&project.id, true, cx)));
        assert_eq!(click(cx, remove), (false, 1));
    }

    #[test]
    fn removing_a_project_says_what_will_be_lost() {
        let note = project_removal_note("orch", 3, 0);
        assert!(note.starts_with("「orch」的 3 个任务会一起移除"), "{note}");
        assert!(!note.contains("Worktree"));
        assert!(project_removal_note("orch", 3, 2).contains("其中 2 个任务的独立 Worktree"));
        // 数不出来时不说「0 个」
        assert!(project_removal_note("orch", 0, 0).starts_with("「orch」的所有任务会一起移除"));
    }

    /// 一个假的 daemon：把收到的请求记下来，`answer` 说怎么答复，返回 `None` 就不答复
    fn fake_daemon(
        answer: impl Fn(&RpcMethod) -> Option<RpcResponseData> + Send + 'static,
    ) -> (u16, std::sync::mpsc::Receiver<RpcMethod>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (asked, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            let send = |ws: &mut tungstenite::WebSocket<_>, message: ServerMessage| {
                ws.send(serde_json::to_string(&message).unwrap().into())
            };
            while let Ok(message) = ws.read() {
                let sent = match serde_json::from_slice(&message.into_data()) {
                    Ok(ClientMessage::Hello { protocol_version, .. }) => {
                        let (daemon_id, current_seq) = ("d".into(), 0);
                        let ack = ServerMessage::HelloAck { protocol_version, daemon_id, current_seq, build: None, pid: None };
                        send(&mut ws, ack)
                    }
                    Ok(ClientMessage::Request { id, method }) => {
                        let data = answer(&method);
                        let _ = asked.send(method);
                        match data {
                            Some(data) => send(&mut ws, ServerMessage::Response { id, result: RpcResult::Ok { data } }),
                            None => Ok(()),
                        }
                    }
                    _ => Ok(()),
                };
                if sent.is_err() {
                    break;
                }
            }
        });
        (port, requests)
    }

    #[gpui_kit::test]
    fn a_new_task_opens_once_the_daemon_answers(cx: &mut TestAppContext) {
        let project = ProjectId::new();
        let created = task("", &project);
        let (port, requests) = fake_daemon({
            let created = created.clone();
            move |method| match method {
                // 不使用项目的任务：旧版本的 daemon 不认识，不会答复
                RpcMethod::CreateSession { project_id: None, .. } => None,
                RpcMethod::CreateSession { .. } => Some(RpcResponseData::Session { session: created.clone() }),
                RpcMethod::SubmitTurn { session_id, prompt, .. } => Some(RpcResponseData::TurnAccepted {
                    turn: Turn {
                        id: TurnId::new(),
                        session_id: session_id.clone(),
                        user_prompt: prompt.clone(),
                        attachments: vec![],
                        checkpoint_ref: None,
                        provider_session_id: None,
                        status: TurnStatus::Running,
                        created_at_ms: 0,
                        started_at_ms: None,
                        finished_at_ms: None,
                        changes: None,
                    },
                }),
                _ => None,
            }
        });
        let (_rt, window, workspace) = workspace_on(port, cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        let connected = |ws: &WorkspaceView| matches!(ws.connection_state, ConnectionState::Connected { .. });
        wait_until(window, cx, &|_, cx| connected(workspace.read(cx)));
        let start = |project_id: Option<ProjectId>, prompt: &str, cx: &mut TestAppContext| {
            let event = TimelineEvent::StartTask {
                project_id,
                provider_id: ProviderId::ClaudeCode,
                model: "opus".into(),
                reasoning_effort: String::new(),
                access_mode: "manual".into(),
                use_worktree: false,
                prompt: prompt.into(),
                attachments: vec![],
            };
            timeline.update(cx, |_, cx| cx.emit(event));
        };

        // 旧版本一直不答复：等够了就说原因，消息放回来
        workspace.update(cx, |ws, _| {
            let ConnectionState::Connected { daemon_outdated, .. } = &mut ws.connection_state else { unreachable!() };
            *daemon_outdated = true;
        });
        start(None, "不用项目", cx);
        cx.run_until_parked();
        let asked = |wanted: fn(&RpcMethod) -> bool| {
            while !wanted(&requests.recv_timeout(Duration::from_secs(10)).expect("the daemon was not asked")) {}
        };
        asked(|method| matches!(method, RpcMethod::CreateSession { project_id: None, .. }));
        cx.executor().advance_clock(OUTDATED_PATIENCE - Duration::from_millis(1));
        cx.run_until_parked();
        assert!(timeline.read_with(cx, |tl, _| tl.unsent_state()).is_empty());
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        let unsent = timeline.read_with(cx, |tl, _| tl.unsent_state());
        assert_eq!(unsent.len(), 1);
        assert!(unsent[0].0 == "不用项目" && unsent[0].1.contains(TOO_OLD_FOR_NO_PROJECT), "{unsent:?}");

        // 答复了：先建任务，再把第一条消息发过去，然后打开它
        start(Some(project), "看看", cx);
        wait_until(window, cx, &|_, cx| workspace.read(cx).active_session_id.as_ref() == Some(&created.id));
        asked(|method| matches!(method, RpcMethod::SubmitTurn { prompt, .. } if prompt == "看看"));
        let title = workspace.read_with(cx, |ws, _| ws.sessions_cache[&created.id].title.clone());
        assert_eq!(title, "看看");
    }

    #[gpui_kit::test]
    fn a_message_that_cannot_be_sent_comes_back_with_the_reason(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        // 输入框上方没发出去的消息（文字和原因），以及弹出了几条通知
        type Seen = (Vec<(String, String)>, usize);
        // 画一帧，看看有什么
        let look = |cx: &mut TestAppContext| -> Seen {
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                timeline.update(cx, |_, cx| cx.notify());
                window.draw(cx).clear(cx);
                (timeline.read(cx).unsent_state(), window.notifications(cx).len())
            })
            .unwrap()
        };
        let wait = |cx: &mut TestAppContext, done: &dyn Fn(&Seen) -> bool| {
            let started = Instant::now();
            loop {
                let seen = look(cx);
                if done(&seen) {
                    return seen;
                }
                assert!(started.elapsed() < Duration::from_secs(10), "nothing happened: {seen:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // 新建任务页：就在眼前，说明原因，不用再弹通知
        let start = TimelineEvent::StartTask {
            project_id: Some(ProjectId::new()),
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            use_worktree: true,
            prompt: "写了很久的任务".into(),
            attachments: vec![],
        };
        timeline.update(cx, |_, cx| cx.emit(start));
        let (unsent, notices) = wait(cx, &|(unsent, _)| !unsent.is_empty());
        assert_eq!((unsent[0].0.as_str(), notices), ("写了很久的任务", 0));
        assert!(unsent[0].1.starts_with("没有发出去：还没连上后台服务"), "{unsent:?}");

        // 任务建好了，第一条消息却没跟上，而且连接断了、对话也加载不出来：
        // 照样打开这个任务，消息就在眼前
        let sess = task("新任务", &ProjectId::new());
        let message = Message { prompt: "第一条".into(), attachments: vec![], sent_at: Instant::now() };
        cx.update_window(window.into(), |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.open_new_task(sess.clone(), 0, Some((message, ClientError::Disconnected)), window, cx)
            })
        })
        .unwrap();
        let (unsent, notices) = look(cx);
        assert_eq!(timeline.read_with(cx, |tl, _| tl.shown_session().cloned()), Some(sess.id.clone()));
        assert_eq!((unsent[0].0.as_str(), unsent.len(), notices), ("第一条", 1, 0));

        // 发给别的任务的：不出现在眼前这个任务里，弹一条通知说明去哪里找
        let submit = TimelineEvent::SubmitTurn {
            session_id: SessionId::new(),
            prompt: "给已经移除的任务".into(),
            attachments: vec![],
            mode: SubmitMode::NormalOrQueue,
        };
        timeline.update(cx, |_, cx| cx.emit(submit));
        let (unsent, notices) = wait(cx, &|(_, notices)| *notices > 0);
        assert_eq!((unsent.len(), notices), (1, 1));
        // 那个任务已经不在了，消息留在「新建任务」页，按写的先后排
        workspace.update(cx, |ws, cx| ws.enter_draft(None, cx));
        let prompts: Vec<String> = look(cx).0.into_iter().map(|(text, _)| text).collect();
        assert_eq!(prompts, ["写了很久的任务", "给已经移除的任务"]);
    }

    /// 一直画到 `done` 说好了为止
    fn wait_until(window: WindowHandle<Root>, cx: &mut TestAppContext, done: &dyn Fn(&mut Window, &mut App) -> bool) {
        let started = Instant::now();
        loop {
            cx.run_until_parked();
            let ready = cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                done(window, cx)
            });
            if ready.unwrap() {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "nothing happened");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui_kit::test]
    fn a_task_opens_at_once_and_says_why_its_conversation_is_missing(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        let project = ProjectId::new();
        let (one, two) = (task("一", &project), task("二", &project));
        workspace.update(cx, |ws, cx| {
            for sess in [&one, &two] {
                ws.apply_session_update(sess.clone(), cx);
            }
            ws.select_session(one.id.clone(), cx);
            ws.select_session(two.id.clone(), cx);
        });
        // 对话还没加载出来，写的、发的就已经算这个任务的
        assert_eq!(timeline.read_with(cx, |tl, _| tl.shown_session().cloned()), Some(two.id.clone()));
        workspace.read_with(cx, |ws, _| assert!(ws.loading.is_some() && !ws.load_failed));
        wait_until(window, cx, &|_, cx| workspace.read(cx).load_failed);
        let reason = timeline.read_with(cx, |tl, _| tl.load_error()).unwrap();
        assert!(reason.contains("连上后会自动加载"), "{reason}");

        // 连上之后自己再试一次；没有失败过的不用重来
        let loads = workspace.read_with(cx, |ws, _| ws.loads);
        let connected = || UiBatch {
            connection_state: Some(ConnectionState::Connected {
                daemon_id: "d".into(),
                current_seq: 0,
                daemon_outdated: false,
            }),
            ..Default::default()
        };
        workspace.update(cx, |ws, cx| {
            ws.apply_batch(connected(), cx);
            assert_eq!((ws.loads, ws.load_failed), (loads + 1, false));
            ws.connection_state = ConnectionState::Connecting;
            ws.apply_batch(connected(), cx);
            assert_eq!(ws.loads, loads + 1);
        });
        assert_eq!(timeline.read_with(cx, |tl, _| tl.load_error()), None);
    }

    fn frame<R>(window: WindowHandle<Root>, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        let out = cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let out = act(window, cx);
            window.render_frame(cx);
            out
        });
        cx.run_until_parked();
        out.unwrap()
    }

    #[gpui_kit::test]
    fn typing_always_lands_in_the_composer(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        cx.update(|cx| cx.bind_keys(crate::key_bindings()));
        let (timeline, sidebar) = workspace.read_with(cx, |ws, _| (ws.timeline.clone(), ws.sidebar.clone()));
        let write = |cx: &mut TestAppContext, text: &'static str| {
            frame(window, cx, |window, cx| window.input(text, cx));
            timeline.read_with(cx, |tl, cx| tl.written(cx))
        };
        // 刚打开；快捷键也有反应
        assert_eq!(write(cx, "你好"), "你好");
        frame(window, cx, |window, cx| window.press("secondary-,", cx));
        assert!(workspace.read_with(cx, |ws, _| ws.settings_open));
        frame(window, cx, |window, cx| window.press("escape", cx));

        // 点了侧边栏里的任务
        let sess = task("一", &ProjectId::new());
        workspace.update(cx, |ws, cx| ws.apply_session_update(sess.clone(), cx));
        frame(window, cx, |window, cx| {
            let search = sidebar.read(cx).search_focus(cx);
            window.focus(&search, cx);
            sidebar.update(cx, |_, cx| cx.emit(SidebarEvent::SelectSession(sess.id.clone())));
        });
        assert_eq!(timeline.read_with(cx, |tl, _| tl.shown_session().cloned()), Some(sess.id.clone()));
        assert_eq!(write(cx, "接着做"), "接着做");
        // 新建任务页下面的选项
        frame(window, cx, |window, cx| workspace.update(cx, |ws, cx| ws.start_new_task(window, cx)));
        frame(window, cx, |window, cx| window.click("toggle-worktree", cx));
        assert_eq!(write(cx, "，世界"), "你好，世界");
    }

    #[gpui_kit::test]
    fn escape_in_a_search_box_does_not_stop_the_agent(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        cx.update(|cx| cx.bind_keys(crate::key_bindings()));
        let sess = Session { status: SessionStatus::Running, ..task("一", &ProjectId::new()) };
        let turn = Turn {
            id: TurnId::new(),
            session_id: sess.id.clone(),
            user_prompt: String::new(),
            attachments: vec![],
            checkpoint_ref: None,
            provider_session_id: None,
            status: TurnStatus::Running,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        };
        let (timeline, sidebar, inspector) = workspace.update(cx, |ws, cx| {
            ws.apply_session_update(sess.clone(), cx);
            ws.select_session(sess.id.clone(), cx);
            ws.inspector_open = true;
            (ws.timeline.clone(), ws.sidebar.clone(), ws.inspector.clone())
        });
        wait_until(window, cx, &|_, cx| workspace.read(cx).load_failed);
        timeline.update(cx, |tl, cx| tl.set_session_snapshot(Some(sess.clone()), vec![turn], vec![], cx));
        let file = agent_protocol::DiffFile {
            path: "a.rs".into(),
            status: "modified".into(),
            additions: 1,
            deletions: 0,
            lines: vec![],
            binary: false,
            truncated: false,
        };
        inspector.update(cx, |ins, cx| ins.set_diff(vec![file], String::new(), ins.scope(), cx));
        // 连不上后台，所以每次要停下它都会弹一条「没能停止」
        let press = |cx: &mut TestAppContext| {
            frame(window, cx, |window, cx| window.press("escape", cx));
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(5));
                frame(window, cx, |_, _| {});
            }
            frame(window, cx, |window, cx| window.notifications(cx).len())
        };
        let boxes = cx.read(|cx| [sidebar.read(cx).search_focus(cx), inspector.read(cx).filter_focus(cx)]);
        for (nth, focus) in boxes.iter().enumerate() {
            frame(window, cx, |window, cx| {
                window.focus(focus, cx);
                window.input("abc", cx);
            });
            // 先清空，再离开，都不会停下它；之后才是停止
            assert_eq!(press(cx), nth);
            assert!(frame(window, cx, |window, _| focus.is_focused(window)));
            assert_eq!(press(cx), nth);
            assert!(!frame(window, cx, |window, _| focus.is_focused(window)));
            assert_eq!(press(cx), nth + 1);
        }
    }

    #[gpui_kit::test]
    fn a_request_that_fails_says_so(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let sess = task("一", &ProjectId::new());
        let (timeline, inspector) = workspace.update(cx, |ws, cx| {
            ws.apply_session_update(sess.clone(), cx);
            ws.select_session(sess.id.clone(), cx);
            (ws.timeline.clone(), ws.inspector.clone())
        });
        wait_until(window, cx, &|_, cx| workspace.read(cx).load_failed);
        // 对话没加载出来，改动也不会一直停在「正在读取」
        wait_until(window, cx, &|_, cx| inspector.read(cx).diff_error().is_some());
        let notices = |window: &mut Window, cx: &mut App| window.notifications(cx).len();
        // 没改成的话，菜单里不能还显示着新选的
        let picked = |cx: &App| timeline.read(cx).picked_access(cx);
        let before = cx.read(picked);
        frame(window, cx, |window, cx| timeline.update(cx, |tl, cx| tl.pick_access("bypassPermissions", window, cx)));
        assert_ne!(before.as_deref(), Some("bypassPermissions"));
        wait_until(window, cx, &|window, cx| notices(window, cx) == 1);
        assert_eq!(frame(window, cx, |_, cx| picked(cx)), before);
        timeline.update(cx, |_, cx| {
            cx.emit(TimelineEvent::CancelTurn { session_id: sess.id.clone(), turn_id: TurnId::new() })
        });
        wait_until(window, cx, &|window, cx| notices(window, cx) == 2);
        workspace.update(cx, |ws, cx| ws.create_project("x".into(), "/tmp".into(), cx));
        wait_until(window, cx, &|window, cx| notices(window, cx) == 3);

        // 改动写在面板里，不能说成「没有改动」；连上之后自己再要一次
        workspace.update(cx, |ws, cx| ws.refresh_diff(sess.id.clone(), cx));
        wait_until(window, cx, &|_, cx| inspector.read(cx).diff_error().is_some());
        let reason = inspector.read_with(cx, |ins, _| ins.diff_error()).unwrap();
        assert_eq!(reason, "没能读取改动：还没连上后台服务");
        // 换了范围，之前那份的失败就不算了
        inspector.update(cx, |ins, cx| ins.set_diff_failed("别的".into(), agent_protocol::DiffScope::Branch, cx));
        assert_eq!(inspector.read_with(cx, |ins, _| ins.diff_error()).unwrap(), reason);
        inspector.update(cx, |ins, cx| ins.set_diff(vec![], String::new(), ins.scope(), cx));
        assert!(inspector.read_with(cx, |ins, _| ins.diff_error()).is_none());
        assert_eq!(frame(window, cx, |window, cx| notices(window, cx)), 3);
    }

    /// 一个有一次提交的临时仓库，用完即删
    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Self {
            let repo = Self(std::env::temp_dir().join(format!("orch-repo-{}", TurnId::new().as_str())));
            std::fs::create_dir_all(repo.0.join("sub")).unwrap();
            repo.git(&["init", "-q"]);
            repo.commit();
            repo
        }

        fn git(&self, args: &[&str]) {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"];
            let out = std::process::Command::new("git").arg("-C").arg(&self.0).args(identity).args(args).output();
            let out = out.unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }

        fn commit(&self) {
            self.git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_commit_is_noticed_wherever_the_task_works() {
        let repo = Repo::new();
        repo.git(&["worktree", "add", "-q", "wt"]);
        let (sub, worktree) = (repo.0.join("sub"), repo.0.join("wt"));
        let seen = || [&repo.0, &sub, &worktree].map(|dir| head_moved_at(dir).unwrap());
        let before = seen();
        assert_eq!(before, seen());

        std::thread::sleep(Duration::from_millis(20));
        repo.commit();
        let after = seen();
        assert!(after[0] > before[0]);
        // 仓库里的子文件夹跟着变；独立 Worktree 有自己的 HEAD，不受影响
        assert_eq!((after[1], after[2]), (after[0], before[2]));

        assert_eq!(head_moved_at(Path::new("/")), None);
    }

    #[gpui_kit::test]
    fn changes_are_read_again_after_a_commit_made_elsewhere(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let repo = Repo::new();
        let project = Project {
            id: ProjectId::new(),
            name: "x".into(),
            root_path: repo.0.to_string_lossy().into(),
            created_at_ms: 0,
        };
        let sess = task("一", &project.id);
        workspace.update(cx, |ws, cx| {
            ws.projects = vec![project];
            ws.apply_session_update(sess.clone(), cx);
            ws.select_session(sess.id.clone(), cx);
        });
        let inspector = workspace.read_with(cx, |ws, _| ws.inspector.clone());
        wait_until(window, cx, &|_, cx| inspector.read(cx).diff_error().is_some());
        let loads = |cx: &mut TestAppContext| workspace.read_with(cx, |ws, _| ws.diff_loads);
        let later = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(HEAD_CHECK);
            cx.run_until_parked();
        };
        let first = loads(cx);
        let commit = || {
            std::thread::sleep(Duration::from_millis(20));
            repo.commit();
        };

        // 没连上的时候不去读，连上之后自然会读
        commit();
        later(cx);
        assert_eq!(loads(cx), first);

        // 一次提交只多读一次
        workspace.update(cx, |ws, _| {
            ws.connection_state =
                ConnectionState::Connected { daemon_id: "d".into(), current_seq: 0, daemon_outdated: false };
        });
        later(cx);
        assert_eq!(loads(cx), first + 1);
        later(cx);
        assert_eq!(loads(cx), first + 1);

        // 改了文件没提交：切回窗口时再读，切走时不用
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, _| window.activate_window());
        visual.run_until_parked();
        assert_eq!(loads(visual), first + 2);
        visual.deactivate_window();
        visual.run_until_parked();
        assert_eq!(loads(visual), first + 2);

        // 不在看任务时不读
        workspace.update(visual, |ws, cx| ws.enter_draft(None, cx));
        commit();
        later(visual);
        assert_eq!(loads(visual), first + 2);
    }

    #[gpui_kit::test]
    fn a_task_that_takes_a_while_to_create_does_not_pull_the_user_away(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        // 在新建任务页等着时，说明正在做什么
        let creating = |cx: &mut TestAppContext| {
            frame(window, cx, |window, _| {
                (1..=2usize).map(|id| window.try_find(("creating", id)).and_then(|el| el.label().map(String::from))).collect::<Vec<_>>()
            })
        };
        let ids = timeline.update(cx, |tl, cx| [tl.start_creating("整理\n依赖".into(), cx), tl.start_creating("二".into(), cx)]);
        assert_eq!(creating(cx), [Some("正在创建任务：整理 依赖".to_string()), Some("正在创建任务：二".to_string())]);
        timeline.update(cx, |tl, cx| tl.finish_creating(ids[0], cx));
        assert_eq!(creating(cx), [None, Some("正在创建任务：二".to_string())]);

        let project = ProjectId::new();
        let (first, other, second) = (task("一", &project), task("别的", &project), task("二", &project));
        let open = |cx: &mut TestAppContext, sess: &Session| {
            frame(window, cx, |window, cx| workspace.update(cx, |ws, cx| ws.open_new_task(sess.clone(), 0, None, window, cx)));
        };
        let shown = |cx: &mut TestAppContext| timeline.read_with(cx, |tl, _| tl.shown_session().cloned());
        // 还在新建任务页：打开它，等的时候写的跟过去
        frame(window, cx, |window, cx| window.input("还有", cx));
        open(cx, &first);
        assert_eq!((shown(cx), timeline.read_with(cx, |tl, cx| tl.written(cx))), (Some(first.id.clone()), "还有".into()));
        assert_eq!(creating(cx), [None, None]);
        // 已经在别的任务里写着了：留在那里，新任务出现在列表里
        workspace.update(cx, |ws, cx| {
            ws.apply_session_update(other.clone(), cx);
            ws.select_session(other.id.clone(), cx);
        });
        frame(window, cx, |window, cx| window.input("写到一半", cx));
        open(cx, &second);
        assert_eq!((shown(cx), timeline.read_with(cx, |tl, cx| tl.written(cx))), (Some(other.id.clone()), "写到一半".into()));
        assert!(workspace.read_with(cx, |ws, _| ws.sessions_cache.contains_key(&second.id)));
    }

    #[gpui_kit::test]
    fn a_draft_for_another_task_stays_where_it_is(cx: &mut TestAppContext) {
        // 上一个任务还在创建时换了项目，或者点了「新建任务」：写的是另一件事，不能跑到那个任务里去
        let another: [&dyn Fn(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>); 2] = [
            &|ws, _, cx| ws.timeline.update(cx, |tl, cx| tl.set_draft_project(ProjectChoice::NoProject, cx)),
            &|ws, window, cx| ws.start_new_task(window, cx),
        ];
        for start in another {
            let (_rt, window, workspace) = offline_workspace(cx);
            let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
            frame(window, cx, |window, cx| workspace.update(cx, |ws, cx| start(ws, window, cx)));
            frame(window, cx, |window, cx| window.input("另一件事", cx));
            let ready = task("建好了", &ProjectId::new());
            frame(window, cx, |window, cx| {
                workspace.update(cx, |ws, cx| ws.open_new_task(ready.clone(), 0, None, window, cx))
            });
            let shown = timeline.read_with(cx, |tl, cx| (tl.shown_session().cloned(), tl.written(cx)));
            assert_eq!(shown, (None, "另一件事".into()));
            assert!(workspace.read_with(cx, |ws, _| ws.sessions_cache.contains_key(&ready.id)));
        }
    }

    #[gpui_kit::test]
    fn a_new_task_uses_the_project_the_user_is_in(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        let projects = ["一", "二"].map(|name| Project {
            id: ProjectId::new(),
            name: name.into(),
            root_path: format!("/tmp/{name}"),
            created_at_ms: 0,
        });
        timeline.update(cx, |tl, cx| tl.set_projects(projects.to_vec(), cx));
        let [first, second] = projects.map(|project| project.id);
        let (in_first, in_second) = (task("一", &first), task("二", &second));
        let loose = Session { project_id: None, ..task("随便问问", &first) };
        let orphan = task("项目已经移除", &ProjectId::new());
        let view = |cx: &mut TestAppContext, sess: &Session| {
            workspace.update(cx, |ws, cx| {
                ws.apply_session_update(sess.clone(), cx);
                ws.select_session(sess.id.clone(), cx);
            });
        };
        let start = |cx: &mut TestAppContext| {
            frame(window, cx, |window, cx| workspace.update(cx, |ws, cx| ws.start_new_task(window, cx)));
            timeline.read_with(cx, |tl, _| tl.draft_project().clone())
        };
        let pick = |cx: &mut TestAppContext, choice: ProjectChoice| {
            timeline.update(cx, |tl, cx| tl.set_draft_project(choice, cx));
        };
        let (first, second) = (ProjectChoice::Project(first), ProjectChoice::Project(second));

        // 上一次选了不使用项目，换到哪个项目的任务，新建的就用哪个项目
        pick(cx, ProjectChoice::NoProject);
        view(cx, &in_second);
        assert_eq!(start(cx), second);
        pick(cx, ProjectChoice::NoProject);
        view(cx, &in_first);
        assert_eq!(start(cx), first);
        // 眼前的任务没有项目，新建的也没有
        view(cx, &loose);
        assert_eq!(start(cx), ProjectChoice::NoProject);
        // 已经在新建任务页：刚选的就是当前的
        pick(cx, second.clone());
        assert_eq!(start(cx), second);
        // 项目已经不在了，不能选它
        view(cx, &orphan);
        assert_eq!(start(cx), second);

        // 移除了最后一个任务，回到新建任务页也一样
        pick(cx, ProjectChoice::NoProject);
        workspace.update(cx, |ws, _| ws.sessions_cache.clear());
        view(cx, &in_first);
        workspace.update(cx, |ws, cx| ws.forget_session(&in_first.id, cx));
        let shown = timeline.read_with(cx, |tl, _| (tl.shown_session().cloned(), tl.draft_project().clone()));
        assert_eq!(shown, (None, first));
    }

    #[gpui_kit::test]
    fn two_new_tasks_in_a_row_are_not_mixed_up(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        let agent = serde_json::json!([{
            "id": "claude_code", "display_name": "Claude", "available": true, "binary_path": null, "default_access_mode": "manual",
            "models": [{ "id": "opus", "display_name": "Opus" }],
            "access_modes": [{ "id": "manual", "label": "手动", "description": "" }],
        }]);
        timeline.update(cx, |tl, cx| {
            tl.set_providers(serde_json::from_value(agent).unwrap(), cx);
            tl.set_draft_project(ProjectChoice::NoProject, cx);
        });
        let mut send = |prompt: &str| {
            frame(window, cx, |window, cx| window.input(prompt, cx));
            frame(window, cx, |window, cx| window.press("enter", cx));
            timeline.read_with(cx, |tl, cx| (tl.written(cx), tl.draft_number()))
        };
        // 第一个还在创建，又发了一个，接着给第二个补一句
        let ((left, first), (_, second)) = (send("第一件事"), send("第二件事"));
        assert_eq!(left, "");
        frame(window, cx, |window, cx| window.input("给第二件的补充", cx));
        let mut open = |title: &str, draft: usize| {
            let ready = task(title, &ProjectId::new());
            frame(window, cx, |window, cx| {
                workspace.update(cx, |ws, cx| ws.open_new_task(ready.clone(), draft, None, window, cx))
            });
            timeline.read_with(cx, |tl, cx| (tl.shown_session() == Some(&ready.id), tl.written(cx)))
        };
        assert_eq!(open("一", first), (false, "给第二件的补充".into()));
        assert_eq!(open("二", second), (true, "给第二件的补充".into()));
    }

    #[gpui_kit::test]
    fn a_rewind_that_takes_a_while_says_so(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let (mine, other) = (task("在回退", &ProjectId::new()), task("别的", &ProjectId::new()));
        let shown = |window: &mut Window, cx: &mut App, sess: &Session| {
            workspace.update(cx, |ws, cx| {
                ws.apply_session_update(sess.clone(), cx);
                ws.select_session(sess.id.clone(), cx);
            });
            window.render_frame(cx);
            window.try_find("rewinding").and_then(|el| el.label().map(String::from))
        };
        let seen = frame(window, cx, |window, cx| {
            let before = shown(window, cx, &mine);
            workspace.update(cx, |ws, cx| ws.rewind_to_turn(mine.id.clone(), TurnId::new(), false, window, cx));
            // 又点了一次：后台不会答应，也就不问了
            workspace.update(cx, |ws, cx| ws.confirm_rewind(mine.id.clone(), TurnId::new(), window, cx));
            assert_eq!((window.has_active_dialog(cx), window.notifications(cx).len()), (false, 1));
            [before, shown(window, cx, &mine), shown(window, cx, &other), shown(window, cx, &mine)]
        });
        let text = Some("正在回退…".to_string());
        assert_eq!(seen, [None, text.clone(), None, text]);
        // 没做成也要收掉
        wait_until(window, cx, &|window, _| window.try_find("rewinding").is_none());
    }

    #[gpui_kit::test]
    fn the_reason_for_being_offline_is_shown_once_it_lasts(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let shown = |cx: &mut TestAppContext| {
            let label = cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.try_find("connection-problem").and_then(|el| el.label().map(String::from))
            });
            label.unwrap()
        };
        let retrying = |cx: &mut TestAppContext, reason: &str| {
            let state = ConnectionState::Reconnecting { attempt: 1, next_retry_ms: 1, reason: reason.into() };
            let batch = UiBatch { connection_state: Some(state), ..Default::default() };
            workspace.update(cx, |ws, cx| ws.apply_batch(batch, cx));
        };
        // 刚断开：多半马上就好，不说
        workspace.update(cx, |ws, _| ws.offline_since = None);
        retrying(cx, "正在启动后台服务");
        assert_eq!(shown(cx), None);

        // 过了一会儿还是不行
        workspace.update(cx, |ws, _| ws.offline_since = Instant::now().checked_sub(OFFLINE_GRACE));
        retrying(cx, "后台服务退出了（退出码 1）：打不开数据库");
        assert_eq!(shown(cx).unwrap(), "后台服务退出了（退出码 1）：打不开数据库");

        // 连上就收掉，下次断开重新算
        let state = ConnectionState::Connected { daemon_id: "d".into(), current_seq: 0, daemon_outdated: false };
        let batch = UiBatch { connection_state: Some(state), ..Default::default() };
        workspace.update(cx, |ws, cx| ws.apply_batch(batch, cx));
        assert_eq!(shown(cx), None);
        retrying(cx, "和后台服务的连接断开了：stream ended");
        assert_eq!(shown(cx), None);
    }

    #[gpui_kit::test]
    fn shortcuts_still_work_after_the_focused_input_is_gone(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        cx.update(|cx| cx.bind_keys(crate::key_bindings()));
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        let sess = Session { status: SessionStatus::WaitingApproval, ..task("任务", &ProjectId::new()) };
        let turn = Turn {
            id: TurnId::new(),
            session_id: sess.id.clone(),
            user_prompt: "问".into(),
            attachments: vec![],
            checkpoint_ref: None,
            provider_session_id: None,
            status: TurnStatus::WaitingApproval,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        };
        let approval_id = agent_protocol::ApprovalId::new();
        let item = |decision: agent_protocol::ApprovalDecision| agent_protocol::TimelineItem {
            id: agent_protocol::ItemId::new(),
            session_id: sess.id.clone(),
            turn_id: turn.id.clone(),
            payload: agent_protocol::TimelineItemPayload::ApprovalRequest {
                plan: None,
                approval_id: approval_id.clone(),
                tool_name: agent_protocol::QUESTION_TOOL.into(),
                description: "选哪个？".into(),
                decision,
                questions: vec![agent_protocol::Question { question: "选哪个？".into(), ..Default::default() }],
            },
            created_at_ms: 0,
        };
        let asked = item(agent_protocol::ApprovalDecision::Pending);
        workspace.update(cx, |ws, cx| {
            ws.initialized = true;
            ws.apply_session_update(sess.clone(), cx);
            ws.select_session(sess.id.clone(), cx);
        });
        wait_until(window, cx, &|_, cx| workspace.read(cx).load_failed);
        timeline.update(cx, |tl, cx| {
            tl.set_session_snapshot(Some(sess.clone()), vec![turn.clone()], vec![asked.clone()], cx)
        });
        let frame = |cx: &mut TestAppContext, act: &dyn Fn(&mut Window, &mut App)| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                act(window, cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        frame(cx, &|window, cx| timeline.update(cx, |tl, cx| tl.focus_answer(window, cx)));
        // 答完了，卡片连同有焦点的输入框一起消失
        let answered = agent_protocol::TimelineItem {
            payload: item(agent_protocol::ApprovalDecision::AllowOnce).payload,
            ..asked.clone()
        };
        timeline.update(cx, |tl, cx| tl.apply_stream_updates(vec![], vec![answered], vec![], cx));
        // 过一会儿，让焦点回来
        let settle = |cx: &mut TestAppContext| {
            frame(cx, &|_, _| {});
            cx.executor().advance_clock(Duration::from_millis(400));
            frame(cx, &|_, _| {});
        };
        settle(cx);
        frame(cx, &|window, cx| window.press("secondary-,", cx));
        workspace.read_with(cx, |ws, _| assert!(ws.settings_open));
        frame(cx, &|window, cx| workspace.update(cx, |ws, cx| ws.close_settings(window, cx)));

        // 点了确认框的确认，焦点回到原来在用的搜索框，不会被输入框抢走
        let search = workspace.read_with(cx, |ws, cx| ws.sidebar.read(cx).search_focus(cx));
        frame(cx, &|window, cx| {
            window.focus(&search, cx);
            workspace.update(cx, |ws, cx| ws.confirm_delete_session(sess.id.clone(), window, cx));
        });
        let open = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.has_active_dialog(cx)).unwrap()
        };
        assert!(open(cx));
        frame(cx, &|window, cx| window.click("ok", cx));
        settle(cx);
        assert!(!open(cx));
        assert!(cx.update_window(window.into(), |_, window, _| search.is_focused(window)).unwrap());
    }

    #[gpui_kit::test]
    fn taking_back_a_queued_message_never_loses_it(cx: &mut TestAppContext) {
        let (_rt, window, workspace) = offline_workspace(cx);
        let timeline = workspace.read_with(cx, |ws, _| ws.timeline.clone());
        let sess = task("任务", &ProjectId::new());
        workspace.update(cx, |ws, cx| {
            ws.apply_session_update(sess.clone(), cx);
            ws.select_session(sess.id.clone(), cx);
        });
        let message = || Message { prompt: "排队的".into(), attachments: vec![], sent_at: Instant::now() };
        // 输入框里的、输入框上方没发出去的、弹出的通知数
        let seen = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                let (text, unsent) = timeline.read_with(cx, |tl, cx| (tl.written(cx), tl.unsent_state()));
                (text, unsent.into_iter().map(|(text, _)| text).collect::<Vec<_>>(), window.notifications(cx).len())
            })
            .unwrap()
        };
        let none: Vec<String> = vec![];

        // 没连上：什么都没发生，它还在排队，说一声就行
        let turn_id = TurnId::new();
        timeline.update(cx, |_, cx| {
            cx.emit(TimelineEvent::TakeFromQueue {
                session_id: sess.id.clone(),
                turn_id: turn_id.clone(),
                edit: Some(message()),
            })
        });
        wait_until(window, cx, &|window, cx| window.notifications(cx).len() == 1);
        assert_eq!(seen(cx), (String::new(), none.clone(), 1));

        let answered = |cx: &mut TestAppContext, edit: Option<Message>, removed: Result<(), ClientError>| {
            cx.update_window(window.into(), |_, window, cx| {
                workspace.update(cx, |ws, cx| {
                    ws.taken_from_queue(sess.id.clone(), turn_id.clone(), edit, removed, window, cx)
                })
            })
            .unwrap();
        };
        // 刚好开始执行了：不放回输入框，免得又发一遍
        let refused = || Err(ClientError::Rpc(agent_protocol::RpcError::internal("这条消息已经不在排队了")));
        answered(cx, Some(message()), refused());
        assert_eq!(seen(cx), (String::new(), none.clone(), 2));
        // 说不准有没有拿掉：内容留在输入框上方
        answered(cx, Some(message()), Err(ClientError::Disconnected));
        assert_eq!(seen(cx), (String::new(), vec!["排队的".to_string()], 2));
        // 拿掉了：放回输入框；只是删除的话不放
        answered(cx, None, Ok(()));
        assert_eq!(seen(cx).0, "");
        answered(cx, Some(message()), Ok(()));
        assert_eq!(seen(cx).0, "排队的");
    }

    #[test]
    fn the_reason_tells_a_lost_message_from_one_that_may_have_arrived() {
        let refused = ClientError::Rpc(agent_protocol::RpcError::internal("不是 Git 仓库"));
        assert_eq!(unsent_reason(&refused), "没有发出去：不是 Git 仓库");
        assert!(unsent_reason(&ClientError::NotConnected).starts_with("没有发出去"));
        for unclear in [ClientError::Disconnected, ClientError::Timeout] {
            assert!(unsent_reason(&unclear).contains("可能已经发出"));
        }
    }
}
