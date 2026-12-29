use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_protocol::{Project, ProjectId, Session, SessionId, SessionStatus};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, TitleBar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::panes::project_picker::NO_PROJECT;
use crate::task_alerts::Alert;
use crate::workspace::HEADER_HEIGHT;

actions!(agent_orch, [CancelRename]);

pub const SIDEBAR_WIDTH: Pixels = px(232.);

#[derive(Debug, Clone)]
pub enum SidebarEvent {
    NewTask,
    OpenFolder,
    OpenSettings,
    ToggleSidebar,
    SelectSession(SessionId),
    /// 用户给任务起了新名字；空串表示恢复成以第一个问题作为标题
    RenameSession(SessionId, String),
    /// 用户在右键菜单里选了「移除」（尚未确认）
    DeleteSession(SessionId),
}

/// 正在行内改名的任务
struct Renaming {
    session_id: SessionId,
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// 还没有提问的任务没有标题，界面上用这个占位
pub fn display_title(title: &str) -> SharedString {
    if title.trim().is_empty() {
        "新任务".into()
    } else {
        title.to_string().into()
    }
}

pub struct SidebarPane {
    project_names: HashMap<ProjectId, String>,
    /// 所有项目下的任务，按最近活动时间倒序
    sessions: Vec<Session>,
    active_session_id: Option<SessionId>,
    search: Entity<InputState>,
    connection: (Hsla, SharedString),
    /// 有消息还没看到的任务
    unseen: HashMap<SessionId, Alert>,
    renaming: Option<Renaming>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SidebarEvent> for SidebarPane {}

impl SidebarPane {
    pub fn search_focus(&self, cx: &App) -> FocusHandle {
        self.search.read(cx).focus_handle(cx)
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索").clean_on_escape());
        let sub = cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            project_names: HashMap::new(),
            sessions: Vec::new(),
            active_session_id: None,
            search,
            connection: (gpui_kit::transparent_black(), SharedString::default()),
            unseen: HashMap::new(),
            renaming: None,
            _subscriptions: vec![sub],
        }
    }

    pub fn set_projects(&mut self, projects: &[Project], cx: &mut Context<Self>) {
        self.project_names = projects
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        cx.notify();
    }

    pub fn set_sessions(&mut self, sessions: Vec<Session>, cx: &mut Context<Self>) {
        self.sessions = sessions;
        self.sort_sessions();
        cx.notify();
    }

    pub fn upsert_session(&mut self, session: Session, cx: &mut Context<Self>) {
        if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == session.id) {
            *existing = session;
        } else {
            self.sessions.push(session);
        }
        self.sort_sessions();
        cx.notify();
    }

    pub fn remove_session(&mut self, session_id: &SessionId, cx: &mut Context<Self>) {
        self.sessions.retain(|s| &s.id != session_id);
        if self.renaming.as_ref().is_some_and(|r| &r.session_id == session_id) {
            self.renaming = None;
        }
        cx.notify();
    }

    /// 把任务标题换成输入框，全选原名字，等用户改完按 Enter（或点到别处）
    fn start_rename(&mut self, session_id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        let title = sess.title.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        let subscription = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_rename(cx);
            }
        });
        self.renaming = Some(Renaming {
            session_id,
            input: input.clone(),
            _subscription: subscription,
        });
        cx.notify();
        // 右键菜单关闭时会把焦点还给原来的地方，等它收尾之后再聚焦输入框
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        });
    }

    /// 结束改名并采用输入的名字；没改动就什么都不做
    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.take() else {
            return;
        };
        cx.notify();
        let title = renaming.input.read(cx).value().trim().to_string();
        let Some(sess) = self
            .sessions
            .iter_mut()
            .find(|s| s.id == renaming.session_id)
        else {
            return;
        };
        if title == sess.title {
            return;
        }
        // 先在本地显示新名字；清空名字时要等 daemon 告诉我们第一个问题是什么
        if !title.is_empty() {
            sess.title = title.clone();
        }
        cx.emit(SidebarEvent::RenameSession(renaming.session_id, title));
    }

    fn on_cancel_rename(&mut self, _: &CancelRename, _: &mut Window, cx: &mut Context<Self>) {
        if self.renaming.take().is_some() {
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    pub fn set_active_session(&mut self, session_id: Option<SessionId>, cx: &mut Context<Self>) {
        self.active_session_id = session_id;
        cx.notify();
    }

    pub fn set_connection(&mut self, color: Hsla, text: SharedString, cx: &mut Context<Self>) {
        self.connection = (color, text);
        cx.notify();
    }

    pub fn set_unseen(&mut self, unseen: HashMap<SessionId, Alert>, cx: &mut Context<Self>) {
        self.unseen = unseen;
        cx.notify();
    }

    fn sort_sessions(&mut self) {
        self.sessions
            .sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    }

    /// 标题下面写的项目名字
    fn project_label(&self, sess: &Session) -> &str {
        match &sess.project_id {
            Some(id) => self.project_names.get(id).map(String::as_str).unwrap_or_default(),
            None => NO_PROJECT,
        }
    }

    /// 标题或项目名字里有要搜的字
    fn matches(&self, sess: &Session, query: &str) -> bool {
        [sess.title.as_str(), self.project_label(sess)].iter().any(|text| text.to_lowercase().contains(query))
    }

    fn render_session(&self, sess: &Session, now_ms: i64, cx: &mut Context<Self>) -> AnyElement {
        let active = self.active_session_id.as_ref() == Some(&sess.id);
        let sid = sess.id.clone();
        let accent = cx.theme().sidebar_accent;
        let muted_fg = cx.theme().muted_foreground;
        let status_dot = match sess.status {
            SessionStatus::Running => Some(cx.theme().warning),
            SessionStatus::WaitingApproval => Some(cx.theme().info),
            SessionStatus::Error => Some(cx.theme().danger),
            // 已经停下来了，但结果用户还没看过
            SessionStatus::Idle => self.unseen.get(&sess.id).map(|alert| match alert {
                Alert::Failed => cx.theme().danger,
                _ => cx.theme().success,
            }),
        };
        let project = self.project_label(sess).to_string();
        let rename_input = self
            .renaming
            .as_ref()
            .filter(|r| r.session_id == sess.id)
            .map(|r| r.input.clone());
        let renaming = rename_input.is_some();
        let pane = cx.entity().downgrade();
        let menu_sid = sess.id.clone();

        v_flex()
            .id(SharedString::from(format!("sess-{}", sess.id.as_str())))
            .px_2()
            .py_1p5()
            .gap_0p5()
            .rounded_md()
            .cursor_pointer()
            .when(active, |el| el.bg(accent))
            .hover(|style| style.bg(accent))
            .child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .items_center()
                    .when_some(status_dot, |el, color| {
                        el.child(div().flex_shrink_0().size(px(6.)).rounded_full().bg(color))
                    })
                    .child(match &rename_input {
                        // 改名中：标题原地换成输入框，Esc 取消
                        Some(input) => div()
                            .flex_1()
                            .min_w_0()
                            .key_context("TaskRename")
                            .on_action(cx.listener(Self::on_cancel_rename))
                            .child(Input::new(input).appearance(false).small()),
                        None => div()
                            .flex_1()
                            .min_w_0()
                            // 右侧留一点余量：中日韩文字截断时省略号会略微超出，否则被裁掉半个
                            .pr_2()
                            .text_sm()
                            .truncate()
                            .child(display_title(&sess.title)),
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(
                        h_flex()
                            .gap_1()
                            .min_w_0()
                            .items_center()
                            .child(Icon::new(IconName::Folder).xsmall())
                            .child(div().truncate().child(project)),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            // 任务停下来了，它启动的命令还在跑
                            .when(!sess.background.is_empty(), |el| el.child(Icon::new(Lucide::Terminal).xsmall()))
                            .child(relative_time(sess.updated_at_ms, now_ms)),
                    ),
            )
            .when(!renaming, |el| {
                el.on_click(cx.listener(move |this, _, _, cx| {
                    this.active_session_id = Some(sid.clone());
                    cx.emit(SidebarEvent::SelectSession(sid.clone()));
                    cx.notify();
                }))
            })
            // 右键菜单：重命名 / 移除
            .context_menu(move |menu, _, _| {
                let rename = PopupMenuItem::new("重命名").on_click({
                    let (pane, sid) = (pane.clone(), menu_sid.clone());
                    move |_, window, cx| {
                        let _ = pane.update(cx, |pane, cx| {
                            pane.start_rename(sid.clone(), window, cx);
                        });
                    }
                });
                let remove = PopupMenuItem::new("移除").on_click({
                    let (pane, sid) = (pane.clone(), menu_sid.clone());
                    move |_, _, cx| {
                        let _ = pane.update(cx, |_, cx| {
                            cx.emit(SidebarEvent::DeleteSession(sid.clone()));
                        });
                    }
                });
                menu.item(rename).separator().item(remove)
            })
            .into_any_element()
    }
}

/// 把任务按「今天 / 昨天 / 更早」分组，保持传入的先后顺序
fn group_by_day(sessions: Vec<&Session>) -> Vec<(&'static str, Vec<&Session>)> {
    let tz = jiff::tz::TimeZone::system();
    let today = tz.to_datetime(jiff::Timestamp::now()).date();
    let yesterday = today.yesterday().ok();
    let mut groups: Vec<(&'static str, Vec<&Session>)> = Vec::new();
    for sess in sessions {
        let date = jiff::Timestamp::from_millisecond(sess.updated_at_ms)
            .ok()
            .map(|ts| tz.to_datetime(ts).date());
        let label = match date {
            Some(d) if d >= today => "今天",
            Some(d) if Some(d) == yesterday => "昨天",
            _ => "更早",
        };
        match groups.last_mut() {
            Some((last, items)) if *last == label => items.push(sess),
            _ => groups.push((label, vec![sess])),
        }
    }
    groups
}

fn relative_time(at_ms: i64, now_ms: i64) -> String {
    let secs = (now_ms - at_ms).max(0) / 1000;
    match secs {
        0..60 => "刚刚".into(),
        60..3600 => format!("{} 分钟前", secs / 60),
        3600..86400 => format!("{} 小时前", secs / 3600),
        _ => format!("{} 天前", secs / 86400),
    }
}

impl Render for SidebarPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 有背景图片时侧边栏半透明，既能看出分栏又不挡住图片
        let sidebar_bg = crate::settings::panel_bg(cx.theme().sidebar, 0.55, cx);
        let accent = cx.theme().sidebar_accent;
        let muted_fg = cx.theme().muted_foreground;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let query = self.search.read(cx).value().trim().to_lowercase();
        let visible: Vec<&Session> = self.sessions.iter().filter(|s| self.matches(s, &query)).collect();
        let mut groups = group_by_day(visible);
        if groups.is_empty() {
            groups.push(("今天", Vec::new()));
        }

        let mut list = v_flex().px_2().pb_2().gap_0p5();
        for (ix, (label, sessions)) in groups.into_iter().enumerate() {
            list = list.child(
                h_flex()
                    .h(px(28.))
                    .mt_2()
                    .px_2()
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().text_color(muted_fg).child(label))
                    .when(ix == 0, |el| {
                        el.child(
                            Button::new("open-folder")
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(Lucide::FolderPlus))
                                .tooltip("打开文件夹，添加项目")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(SidebarEvent::OpenFolder);
                                })),
                        )
                    }),
            );
            if sessions.is_empty() {
                list = list.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(if query.is_empty() {
                            "还没有任务"
                        } else {
                            "没有匹配的任务"
                        }),
                );
            }
            for sess in sessions {
                list = list.child(self.render_session(sess, now_ms, cx));
            }
        }

        v_flex()
            .w(SIDEBAR_WIDTH)
            .h_full()
            .flex_shrink_0()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .child(
                // 标题栏区域：左侧留给红绿灯，可拖动窗口
                div().id("sidebar-titlebar").child(
                    TitleBar::new()
                        .h(HEADER_HEIGHT)
                        // 侧边栏本身已经铺了底色，这里再铺一层会叠深
                        .bg(gpui_kit::transparent_black())
                        .border_b_0()
                        .child(
                            Button::new("toggle-sidebar")
                                .ghost()
                                .small()
                                .icon(IconName::PanelLeft)
                                .tooltip("收起侧边栏")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(SidebarEvent::ToggleSidebar);
                                })),
                        ),
                ),
            )
            .child(
                v_flex()
                    .px_2()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .id("new-task")
                            .h(px(32.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .hover(|style| style.bg(accent))
                            .child(
                                Icon::new(Lucide::SquarePen)
                                    .small()
                                    .text_color(muted_fg),
                            )
                            .child("新建任务")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::NewTask))),
                    )
                    .child(
                        Input::new(&self.search)
                            .appearance(false)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small().text_color(muted_fg)),
                    ),
            )
            .child(
                div()
                    .id("tasks-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
            .child(
                // 底栏：左边设置入口，右边 daemon 连接状态
                h_flex()
                    .pl_2()
                    .pr_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("open-settings")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Settings).text_color(muted_fg))
                            .tooltip("设置")
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(SidebarEvent::OpenSettings);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex_shrink_0()
                            .size(px(7.))
                            .rounded_full()
                            .bg(self.connection.0),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted_fg)
                            .truncate()
                            .child(self.connection.1.clone()),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use agent_protocol::ProviderId;
    use gpui_kit::test::TestWindowExt as _;

    use super::*;
    // `super::*` 会带入 gpui 的同名 `test` 宏并遮蔽内建的 #[test]，这里显式取回内建版本
    use core::prelude::v1::test;

    fn session(title: &str, updated_at_ms: i64) -> Session {
        Session {
            id: SessionId::new(),
            project_id: Some(ProjectId::new()),
            title: title.into(),
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            worktree_path: None,
            worktree_subdir: None,
            provider_session_id: None,
            status: SessionStatus::Idle,
            created_at_ms: updated_at_ms,
            updated_at_ms,
            context_usage: None,
            background: Vec::new(),
            queue_held: false,
        }
    }

    #[gpui_kit::test]
    fn tasks_are_found_by_their_project_or_the_lack_of_one(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(SidebarPane::new);
        let project = Project { id: ProjectId::new(), name: "Orch".into(), root_path: "/orch".into(), created_at_ms: 0 };
        let named = Session { project_id: Some(project.id.clone()), ..session("修登录", 3) };
        let loose = Session { project_id: None, ..session("查汇率", 2) };
        // 项目名字还没加载出来
        let unknown = session("项目", 1);
        window
            .update(cx, |pane, _, cx| {
                pane.set_projects(&[project], cx);
                let labels = [&named, &loose, &unknown].map(|task| pane.project_label(task));
                assert_eq!(labels, ["Orch", NO_PROJECT, ""]);
                let found = |query: &str| {
                    let tasks = [&named, &loose, &unknown].into_iter();
                    tasks.filter(|task| pane.matches(task, query)).map(|task| task.title.as_str()).collect::<Vec<_>>()
                };
                assert_eq!(found(""), ["修登录", "查汇率", "项目"]);
                assert_eq!(found("orch"), ["修登录"]);
                assert_eq!(found("无项目"), ["查汇率"]);
                assert_eq!(found("汇率"), ["查汇率"]);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn renaming_a_task_inline_reports_the_new_name(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys([KeyBinding::new("escape", CancelRename, Some("TaskRename"))]);
        });
        let window = cx.add_window(SidebarPane::new);
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &SidebarEvent, _| {
                events.borrow_mut().push(ev.clone())
            })
            .detach();
        });
        let now = jiff::Timestamp::now().as_millisecond();
        let task = session("第一个问题", now);
        let other = session("另一个任务", now - 1000);
        pane.update(cx, |pane, cx| {
            pane.set_sessions(vec![task.clone(), other.clone()], cx)
        });
        let title_of = |cx: &mut TestAppContext, id: &SessionId| {
            pane.read_with(cx, |pane, _| {
                pane.sessions.iter().find(|s| &s.id == id).unwrap().title.clone()
            })
        };
        // 开始改名 → 按一串键 → 等界面安定下来
        let rename = |cx: &mut TestAppContext, text: Option<&str>, key: &str| {
            let id = task.id.clone();
            cx.update_window(window.into(), |_, window, cx| {
                pane.update(cx, |pane, cx| pane.start_rename(id, window, cx));
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                if let Some(text) = text {
                    // 原名字已全选，直接输入即整体替换
                    window.input(text, cx);
                }
                window.press(key, cx);
            })
            .unwrap();
            cx.run_until_parked();
        };

        // 输入新名字回车：上报，并立即显示
        rename(cx, Some("我起的名字"), "enter");
        assert!(matches!(
            events.borrow().as_slice(),
            [SidebarEvent::RenameSession(id, title)] if id == &task.id && title == "我起的名字"
        ));
        assert_eq!(title_of(cx, &task.id), "我起的名字");
        assert_eq!(title_of(cx, &other.id), "另一个任务");
        pane.read_with(cx, |pane, _| assert!(pane.renaming.is_none()));
        events.borrow_mut().clear();

        // Esc 取消：不上报，名字不变
        rename(cx, Some("不要这个"), "escape");
        assert!(events.borrow().is_empty());
        assert_eq!(title_of(cx, &task.id), "我起的名字");
        pane.read_with(cx, |pane, _| assert!(pane.renaming.is_none()));

        // 没改就回车：不上报
        rename(cx, None, "enter");
        assert!(events.borrow().is_empty());

        // 清空名字：上报空串（由 daemon 恢复成第一个问题），本地先保持原样
        rename(cx, Some(" "), "enter");
        assert!(matches!(
            events.borrow().as_slice(),
            [SidebarEvent::RenameSession(id, title)] if id == &task.id && title.is_empty()
        ));
        assert_eq!(title_of(cx, &task.id), "我起的名字");

        // 任务被移除后不再出现在列表里
        pane.update(cx, |pane, cx| pane.remove_session(&task.id, cx));
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.sessions.len(), 1);
            assert_eq!(pane.sessions[0].id, other.id);
        });
    }
}
