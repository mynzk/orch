use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use agent_client::{ClientError, ConnectionState, DaemonClient};
use agent_protocol::{
    Project, ProjectId, ProviderId, Session, SessionId, SubmitMode, TurnId, TurnStatus,
};
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    button::ButtonVariant,
    h_flex,
    notification::Notification,
    v_flex, ActiveTheme as _, IconName, Sizable as _, TitleBar, WindowExt as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::bridge::{run_on_tokio, spawn_stream_pump, UiBatch};
use crate::panes::inspector::{InspectorEvent, InspectorPane};
use crate::panes::sidebar::{SidebarEvent, SidebarPane, SIDEBAR_WIDTH};
use crate::panes::timeline::{CommandTarget, TimelineEvent, TimelinePane};
use crate::settings::{panel_bg, DesktopSettings, SettingsEvent, SettingsView};

actions!(agent_orch, [FocusComposer, CancelActiveTurn, NewTask, OpenSettings, ToggleContextPanel]);

/// 自绘标题栏（侧边栏顶部与主区域顶部）的统一高度
pub const HEADER_HEIGHT: Pixels = px(44.);

pub struct WorkspaceView {
    client: DaemonClient,
    tokio_rt: Arc<tokio::runtime::Runtime>,
    focus_handle: FocusHandle,
    connection_state: ConnectionState,
    /// None 表示正处于「新建任务」草稿页
    active_session_id: Option<SessionId>,
    /// 正在加载任务的对话：第几次加载，以及这期间收到、要等加载完再应用的更新
    loading: Option<(usize, Vec<UiBatch>)>,
    /// 一共加载过几次。连续切换任务时，只认最后一次的结果
    loads: usize,
    projects: Vec<Project>,
    sessions_cache: HashMap<SessionId, Session>,
    /// 已移除的任务。移除前发出、移除后才送到的更新事件不能把它们再加回列表
    removed_sessions: HashSet<SessionId>,
    /// 首次加载完成后自动打开最近的任务，之后不再自动跳转
    initialized: bool,
    sidebar_open: bool,
    inspector_open: bool,
    /// 当前任务工作区相对检查点的增删行数
    diff_stat: Option<(usize, usize)>,
    sidebar: Entity<SidebarPane>,
    timeline: Entity<TimelinePane>,
    inspector: Entity<InspectorPane>,
    /// 设置页，常驻以便连接状态、Agent 列表变化时实时反映
    settings: Entity<SettingsView>,
    /// 当前显示的是设置页而不是主界面
    settings_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    pub fn new(
        client: DaemonClient,
        tokio_rt: Arc<tokio::runtime::Runtime>,
        attachments_dir: PathBuf,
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
                SidebarEvent::SelectSession(sid) => this.select_session(sid.clone(), cx),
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
                let rt = this.tokio_rt.clone();
                let sid = session_id.clone();
                let prompt = prompt.clone();
                let attachments = attachments.clone();
                let mode = *mode;
                cx.spawn(async move |_, _| {
                    let _ = run_on_tokio(&rt, async move {
                        client.submit_turn(sid, prompt, attachments, mode).await
                    })
                    .await;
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
                prompt.clone(),
                attachments.clone(),
                cx,
            ),
            TimelineEvent::ListCommands(target) => {
                let client = this.client.clone();
                let rt = this.tokio_rt.clone();
                let target = target.clone();
                cx.spawn(async move |this, cx| {
                    let CommandTarget { provider_id, project_id, session_id } = target.clone();
                    let result = run_on_tokio(&rt, async move {
                        client.list_commands(provider_id, project_id, session_id).await
                    })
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
            TimelineEvent::DeleteProject(pid) => this.delete_project(pid.clone(), window, cx),
            TimelineEvent::CancelTurn {
                session_id,
                turn_id,
            } => {
                let client = this.client.clone();
                let rt = this.tokio_rt.clone();
                let sid = session_id.clone();
                let tid = turn_id.clone();
                cx.spawn(async move |_, _| {
                    let _ =
                        run_on_tokio(&rt, async move { client.cancel_turn(sid, tid).await }).await;
                })
                .detach();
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
                let rt = this.tokio_rt.clone();
                let sid = session_id.clone();
                let m = model.clone();
                let e = reasoning_effort.clone();
                let a = access_mode.clone();
                cx.spawn(async move |_, _| {
                    let _ = run_on_tokio(&rt, async move {
                        client.update_session_config(sid, m, e, a).await
                    })
                    .await;
                })
                .detach();
            }
            TimelineEvent::ResolveApproval {
                approval_id,
                decision,
            } => {
                let client = this.client.clone();
                let rt = this.tokio_rt.clone();
                let aid = approval_id.clone();
                let dec = *decision;
                cx.spawn(async move |_, _| {
                    let _ = run_on_tokio(&rt, async move {
                        client.resolve_approval(aid, dec).await
                    })
                    .await;
                })
                .detach();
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

        let mut batch_rx = spawn_stream_pump(&tokio_rt, client.clone());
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

        let connection_state = client.connection_state().borrow().clone();
        let ws = Self {
            client,
            tokio_rt,
            focus_handle: cx.focus_handle(),
            connection_state,
            active_session_id: None,
            loading: None,
            loads: 0,
            projects: Vec::new(),
            sessions_cache: HashMap::new(),
            removed_sessions: HashSet::new(),
            initialized: false,
            sidebar_open: true,
            inspector_open: false,
            diff_stat: None,
            sidebar,
            timeline,
            inspector,
            settings,
            settings_open: false,
            _subscriptions: vec![sub_settings, sub_sidebar, sub_timeline, sub_inspector],
        };

        ws.sync_connection_indicator(cx);
        if matches!(ws.connection_state, ConnectionState::Connected { .. }) {
            ws.load_initial_data(cx);
        }
        ws
    }

    fn sync_connection_indicator(&self, cx: &mut Context<Self>) {
        let (color, text) = match &self.connection_state {
            // 旧版 daemon 手上有任务没法当场替换：照常能用，但新功能要等它重启后才生效
            ConnectionState::Connected {
                daemon_outdated: true,
                ..
            } => (
                cx.theme().warning,
                "Daemon 是旧版本，任务结束后重开应用即可更新".to_string(),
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
        self.settings
            .update(cx, |st, cx| st.set_connection(color, text.clone(), cx));
        self.sidebar
            .update(cx, |sb, cx| sb.set_connection(color, text, cx));
    }

    fn apply_batch(&mut self, mut batch: UiBatch, cx: &mut Context<Self>) {
        if let Some(st) = batch.connection_state.take() {
            let just_connected = matches!(st, ConnectionState::Connected { .. })
                && !matches!(self.connection_state, ConnectionState::Connected { .. });
            self.connection_state = st;
            self.sync_connection_indicator(cx);
            if just_connected {
                self.load_initial_data(cx);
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
        match &mut self.loading {
            Some((_, pending)) => pending.push(batch),
            None => self.apply_conversation(batch, cx),
        }
    }

    /// 把一批更新应用到当前打开的对话上
    fn apply_conversation(&mut self, batch: UiBatch, cx: &mut Context<Self>) {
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

        if !batch.added_items.is_empty()
            || !batch.updated_items.is_empty()
            || !batch.deltas.is_empty()
        {
            self.timeline.update(cx, |tl, cx| {
                tl.apply_stream_updates(batch.added_items, batch.updated_items, batch.deltas, cx)
            });
        }
    }

    /// 拉取各 Agent 实际可用的模型、推理强度和访问模式。
    /// daemon 要拉起 CLI 去问，首次可能要几秒，所以单独加载，不拖住项目和任务列表。
    fn load_providers(&self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        cx.spawn(async move |this, cx| {
            let providers =
                run_on_tokio(&rt, async move { client.discover_providers().await }).await;
            match providers {
                Ok(providers) => {
                    let _ = this.update(cx, |ws, cx| {
                        ws.settings
                            .update(cx, |st, cx| st.set_providers(providers.clone(), cx));
                        ws.timeline
                            .update(cx, |tl, cx| tl.set_providers(providers, cx));
                    });
                }
                Err(e) => tracing::warn!("failed to load providers: {e}"),
            }
        })
        .detach();
    }

    /// 拉取 Provider、项目和所有项目下的任务，刷新侧边栏
    fn load_initial_data(&self, cx: &mut Context<Self>) {
        self.load_providers(cx);
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        cx.spawn(async move |this, cx| {
            let (projects, sessions) = run_on_tokio(&rt, async move {
                let projects = client.list_projects().await.unwrap_or_default();
                let sessions = client.list_sessions(None).await.unwrap_or_default();
                (projects, sessions)
            })
            .await;

            let _ = this.update(cx, |ws, cx| {
                ws.timeline
                    .update(cx, |tl, cx| tl.set_projects(projects.clone(), cx));
                ws.sidebar.update(cx, |sb, cx| {
                    sb.set_projects(&projects, cx);
                    sb.set_sessions(sessions.clone(), cx);
                });
                ws.projects = projects;
                ws.sessions_cache = sessions
                    .iter()
                    .map(|s| (s.id.clone(), s.clone()))
                    .collect();

                let active_exists = ws
                    .active_session_id
                    .as_ref()
                    .is_some_and(|sid| ws.sessions_cache.contains_key(sid));
                if !ws.initialized {
                    ws.initialized = true;
                    // 启动时回到最近活动的任务；一个任务都没有则停在新建页
                    if !active_exists {
                        if let Some(latest) = sessions.iter().max_by_key(|s| s.updated_at_ms) {
                            ws.select_session(latest.id.clone(), cx);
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

    /// 切到「新建任务」草稿页；`project` 指定时预选该项目
    fn enter_draft(&mut self, project: Option<ProjectId>, cx: &mut Context<Self>) {
        self.active_session_id = None;
        self.diff_stat = None;
        self.sidebar
            .update(cx, |sb, cx| sb.set_active_session(None, cx));
        self.timeline.update(cx, |tl, cx| {
            tl.set_session_snapshot(None, vec![], vec![], cx);
            if project.is_some() {
                tl.set_draft_project(project, cx);
            }
        });
        self.inspector
            .update(cx, |ins, cx| ins.set_snapshot(None, vec![], cx));
        cx.notify();
    }

    fn start_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.enter_draft(None, cx);
        self.timeline
            .update(cx, |tl, cx| tl.focus_composer(window, cx));
    }

    /// 草稿页提交：先建任务，再把指令作为第一轮发出（daemon 以第一个问题作为任务标题）
    fn start_task(
        &self,
        project_id: ProjectId,
        provider_id: ProviderId,
        model: String,
        reasoning_effort: String,
        access_mode: String,
        use_worktree: bool,
        prompt: String,
        attachments: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        // 建任务时还没有提问，返回的会话标题为空；这里按同一规则先填上，
        // 免得它晚于 daemon 推来的带标题会话写入缓存时把标题冲掉
        let title = agent_protocol::title_from_prompt(&prompt);
        cx.spawn(async move |this, cx| {
            let created = run_on_tokio(&rt, async move {
                let mut sess = client
                    .create_session(
                        project_id,
                        None,
                        provider_id,
                        model,
                        Some(reasoning_effort),
                        access_mode,
                        use_worktree,
                    )
                    .await
                    .ok()?;
                client
                    .submit_turn(sess.id.clone(), prompt, attachments, SubmitMode::NormalOrQueue)
                    .await
                    .ok()?;
                if sess.title.is_empty() {
                    sess.title = title;
                }
                Some(sess)
            })
            .await;

            if let Some(sess) = created {
                let _ = this.update(cx, |ws, cx| {
                    ws.sessions_cache.insert(sess.id.clone(), sess.clone());
                    ws.sidebar
                        .update(cx, |sb, cx| sb.upsert_session(sess.clone(), cx));
                    ws.select_session(sess.id, cx);
                });
            }
        })
        .detach();
    }

    fn select_session(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        self.active_session_id = Some(session_id.clone());
        self.diff_stat = None;
        self.sidebar
            .update(cx, |sb, cx| sb.set_active_session(Some(session_id.clone()), cx));
        cx.notify();

        let sess_meta = self.sessions_cache.get(&session_id).cloned();
        self.timeline.update(cx, |tl, cx| tl.set_branch(None, cx));
        if let Some(ref sess) = sess_meta {
            self.refresh_branch(sess, cx);
        }
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        let sid_diff = session_id.clone();
        self.loads += 1;
        let load = self.loads;
        self.loading = Some((load, Vec::new()));

        cx.spawn(async move |this, cx| {
            let loaded = run_on_tokio(&rt, async move {
                client.get_session_timeline(session_id).await
            })
            .await;

            let _ = this.update(cx, |ws, cx| {
                // 加载期间用户可能已切到别的任务
                let Some((_, pending)) = ws.loading.take_if(|(current, _)| *current == load) else {
                    return;
                };
                if ws.active_session_id.as_ref() != Some(&sid_diff) {
                    return;
                }
                if let Ok((turns, items)) = loaded {
                    ws.timeline.update(cx, |tl, cx| {
                        tl.set_session_snapshot(sess_meta.clone(), turns.clone(), items, cx)
                    });
                    ws.inspector
                        .update(cx, |ins, cx| ins.set_snapshot(sess_meta, turns, cx));
                    ws.refresh_diff(sid_diff, cx);
                }
                for batch in pending {
                    ws.apply_conversation(batch, cx);
                }
            });
        })
        .detach();
    }

    /// 读取任务工作目录当前所在的 Git 分支，显示在输入框下方
    fn refresh_branch(&self, session: &Session, cx: &mut Context<Self>) {
        let dir = session.worktree_path.clone().or_else(|| {
            self.projects
                .iter()
                .find(|p| p.id == session.project_id)
                .map(|p| p.root_path.clone())
        });
        let Some(dir) = dir else {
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

    fn refresh_diff(&self, session_id: SessionId, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        // 审阅面板里选的比较范围（未提交 / 分支改动 / 上一轮改动）
        let scope = self.inspector.read(cx).scope();
        cx.spawn(async move |this, cx| {
            let (sid, requested) = (session_id.clone(), scope.clone());
            if let Ok((files, summary)) = run_on_tokio(&rt, async move {
                client.get_session_diff(sid, requested).await
            })
            .await
            {
                let _ = this.update(cx, |ws, cx| {
                    // 等结果的时候换了任务或换了范围，这份就过时了
                    if ws.active_session_id.as_ref() != Some(&session_id)
                        || ws.inspector.read(cx).scope() != scope
                    {
                        return;
                    }
                    ws.diff_stat = Some(files.iter().fold((0, 0), |(add, del), f| {
                        (add + f.additions, del + f.deletions)
                    }));
                    ws.inspector
                        .update(cx, |ins, cx| ins.set_diff(files, summary, scope, cx));
                    cx.notify();
                });
            }
        })
        .detach();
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
        let rt = self.tokio_rt.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(proj) = run_on_tokio(&rt, async move {
                client.create_project(name, root_path).await
            })
            .await
            {
                let _ = this.update(cx, |ws, cx| {
                    // 新项目加进来后直接停在新建任务页，并预选它
                    ws.enter_draft(Some(proj.id), cx);
                    ws.load_initial_data(cx);
                });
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
        let rt = self.tokio_rt.clone();
        cx.spawn(async move |this, cx| {
            let renamed =
                run_on_tokio(&rt, async move { client.rename_session(session_id, title).await })
                    .await;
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

    /// 移除不可撤销，先问一句
    fn confirm_delete_session(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.sessions_cache.get(&session_id);
        let title = session
            .map(|s| crate::panes::sidebar::display_title(&s.title))
            .unwrap_or_else(|| "新任务".into());
        let description = if session.is_some_and(|s| s.worktree_path.is_some()) {
            format!(
                "「{title}」的对话记录和它的独立 Worktree 目录会被删除，对话记录无法恢复。\n\n\
                 目录里没提交的改动会先存成一份 Git 快照，已提交的内容保留在分支上；\
                 被 .gitignore 忽略的文件不会保留。"
            )
        } else {
            format!("「{title}」的对话记录会被删除且无法恢复，项目里的文件不受影响。")
        };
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
        let rt = self.tokio_rt.clone();
        let sid = session_id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let deleted =
                run_on_tokio(&rt, async move { client.delete_session(sid).await }).await;
            let _ = this.update_in(cx, |ws, window, cx| match deleted {
                Ok(backup_refs) => {
                    notify_worktree_backups(&backup_refs, window, cx);
                    ws.forget_session(&session_id, cx)
                }
                Err(e) => {
                    let reason = match e {
                        ClientError::Rpc(error) => error.message,
                        other => other.to_string(),
                    };
                    window.push_notification(
                        Notification::error(format!("无法移除任务：{reason}")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// 任务已在 daemon 那边删除：从界面上拿掉；正在看的就是它时换到最近的另一个任务
    fn forget_session(&mut self, session_id: &SessionId, cx: &mut Context<Self>) {
        self.removed_sessions.insert(session_id.clone());
        self.sessions_cache.remove(session_id);
        self.sidebar
            .update(cx, |sb, cx| sb.remove_session(session_id, cx));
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

    fn delete_project(&self, project_id: ProjectId, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        cx.spawn_in(window, async move |this, cx| {
            let deleted =
                run_on_tokio(&rt, async move { client.delete_project(project_id).await }).await;
            let _ = this.update_in(cx, |ws, window, cx| match deleted {
                Ok(backup_refs) => {
                    notify_worktree_backups(&backup_refs, window, cx);
                    ws.load_initial_data(cx)
                }
                Err(e) => {
                    let reason = match e {
                        ClientError::Rpc(error) => error.message,
                        other => other.to_string(),
                    };
                    window.push_notification(
                        Notification::error(format!("无法移除项目：{reason}")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// 回退会把工作目录重置到那一轮开始前，之后的改动全部丢掉，所以先问一句
    fn confirm_rewind(
        &mut self,
        session_id: SessionId,
        turn_id: TurnId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let workspace = workspace.clone();
            let session_id = session_id.clone();
            let turn_id = turn_id.clone();
            alert
                .confirm()
                .title("回退到这一轮之前")
                .description(
                    "这一轮和之后的对话会被删除，工作目录里的文件会恢复成这一轮开始前的样子。\
                     在那之后的所有改动都会丢掉，包括不是这个任务做的改动。\n\n\
                     回退前会先把现在的文件存成一份 Git 快照，回退错了可以找回。",
                )
                .ok_text("回退")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
                .on_ok(move |_, window, cx| {
                    let _ = workspace.update(cx, |ws, cx| {
                        ws.rewind_to_turn(session_id.clone(), turn_id.clone(), window, cx);
                    });
                    true
                })
        });
    }

    fn rewind_to_turn(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = self.tokio_rt.clone();
        let sess_meta = self.sessions_cache.get(&session_id).cloned();
        let sid = session_id.clone();

        cx.spawn_in(window, async move |this, cx| {
            let rewound = run_on_tokio(&rt, async move {
                client.rewind_to_turn(session_id, turn_id).await
            })
            .await;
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
                    // 回退期间切到了别的任务，就不用刷新眼前的界面了
                    if ws.active_session_id.as_ref() != Some(&sid) {
                        return;
                    }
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
        if let Some((sid, tid)) = self.timeline.read(cx).active_running_turn() {
            let client = self.client.clone();
            let rt = self.tokio_rt.clone();
            cx.spawn(async move |_, _| {
                let _ = run_on_tokio(&rt, async move { client.cancel_turn(sid, tid).await }).await;
            })
            .detach();
        }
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
