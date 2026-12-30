//! 输入框里的指令菜单：打 `/` 就在输入卡片上方列出当前 Agent 的指令和技能，
//! 接着打字筛选，↑↓ 移动，回车、Tab 或点击把选中的写进输入框，Esc 收起。
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use agent_protocol::CommandInfo;
use gpui_kit::component::{
    input::{Enter, Escape, IndentInline, MoveDown, MoveUp},
    scroll::ScrollableElement as _,
    ElementExt as _,
};

use super::*;

const ROW_HEIGHT: Pixels = px(32.);
/// 列表最多露出这么高，结尾的半行提示下面还有
const MAX_LIST_HEIGHT: Pixels = px(32. * 8.5);
/// 菜单与输入卡片、窗口上沿之间的空隙
const GAP: Pixels = px(8.);
const PADDING: Pixels = px(6.);

/// 要列出谁的指令：哪个 Agent，在哪个任务或项目里
#[derive(Debug, Clone, PartialEq)]
pub struct CommandTarget {
    pub provider_id: ProviderId,
    pub project_id: Option<ProjectId>,
    pub session_id: Option<SessionId>,
}

enum Load {
    Loading,
    Ready,
    Failed(SharedString),
}

pub(super) struct CommandMenu {
    /// `commands` 是谁的；还没有打开过时为 None
    target: Option<CommandTarget>,
    commands: Vec<CommandInfo>,
    load: Load,
    /// 正在输入的指令名在光标之前的部分，不含前缀；None 表示现在输入的不是指令
    query: Option<String>,
    /// 用 Esc 收起了；删掉 `/` 重新输入后再弹出
    dismissed: bool,
    highlighted: usize,
    scroll_handle: UniformListScrollHandle,
    /// 输入卡片上方有多少空间
    room_above: Rc<Cell<Pixels>>,
}

impl Default for CommandMenu {
    fn default() -> Self {
        Self {
            target: None,
            commands: Vec::new(),
            load: Load::Ready,
            query: None,
            dismissed: false,
            highlighted: 0,
            scroll_handle: UniformListScrollHandle::new(),
            room_above: Rc::default(),
        }
    }
}

/// 筛选出的一条
#[derive(Debug, PartialEq)]
struct Match<'a> {
    command: &'a CommandInfo,
    /// 名字里与输入相符的那一段
    range: Range<usize>,
    /// 名字不符、靠别名找到的，是哪个别名
    alias: Option<&'a str>,
}

/// 哪些字符能唤出菜单。Codex 的技能本来就写作 `$名字`，所以也认 `$`
fn triggers(provider: Option<&ProviderId>) -> &'static [char] {
    match provider {
        Some(ProviderId::Codex) => &['/', '$'],
        _ => &['/'],
    }
}

/// 开头的第一个词
fn first_word(text: &str) -> &str {
    &text[..text.find(char::is_whitespace).unwrap_or(text.len())]
}

/// 文本以指令开头、并且光标还在指令名里时，返回指令名在光标之前的部分。
/// 只看开头：写在中间的 `/xxx` 多半是路径，Agent 也不会当成指令
fn command_query<'a>(text: &'a str, cursor: usize, triggers: &[char]) -> Option<&'a str> {
    let word = first_word(text);
    let name = word.strip_prefix(triggers)?;
    let start = word.len() - name.len();
    (start..=word.len()).contains(&cursor).then(|| &text[start..cursor])
}

/// 越靠前的越符合：完全相同、名字开头、别名开头、名字里某个词的开头、其他位置；
/// 同样符合的保持 Agent 给的顺序
fn search<'a>(commands: &'a [CommandInfo], query: &str) -> Vec<Match<'a>> {
    // 只忽略 ASCII 大小写，这样字节位置不变，可以直接用来标出相符的那一段
    let query = query.to_ascii_lowercase();
    let mut found: Vec<(u8, Match)> = commands
        .iter()
        .filter_map(|command| {
            let name = command.name.to_ascii_lowercase();
            let in_name = name
                .match_indices(&query)
                .map(|(at, _)| {
                    let word_start = !name[..at].ends_with(|c: char| c.is_alphanumeric());
                    let rank = match at {
                        0 if name.len() == query.len() => 0,
                        0 => 1,
                        _ if word_start => 3,
                        _ => 4,
                    };
                    (rank, at)
                })
                .min();
            let alias = command
                .aliases
                .iter()
                .find(|alias| alias.to_ascii_lowercase().starts_with(&query));
            match (in_name, alias) {
                (Some((rank, at)), alias) if rank < 2 || alias.is_none() => {
                    Some((rank, Match { command, range: at..at + query.len(), alias: None }))
                }
                (_, Some(alias)) => Some((2, Match { command, range: 0..0, alias: Some(alias) })),
                _ => None,
            }
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, found)| found).collect()
}

impl TimelinePane {
    fn command_target(&self) -> Option<CommandTarget> {
        Some(match &self.session {
            Some(session) => CommandTarget {
                provider_id: session.provider_id.clone(),
                project_id: session.project_id.clone(),
                session_id: Some(session.id.clone()),
            },
            None => CommandTarget {
                provider_id: self.draft_model.as_ref()?.provider.clone(),
                project_id: self.draft_project.project().cloned(),
                session_id: None,
            },
        })
    }

    /// 输入框有任何变化时调用，包括输入法还没上屏的字
    pub(super) fn sync_command_menu(&mut self, cx: &mut Context<Self>) {
        let target = self.command_target();
        // 刚换了任务时，输入框里还是上一个任务的内容
        let (text, cursor) = match &self.restoring {
            Some(text) => (text.clone(), text.len()),
            None => {
                let composer = self.composer.read(cx);
                (composer.value().to_string(), composer.cursor())
            }
        };
        let triggers = triggers(target.as_ref().map(|t| &t.provider_id));
        let query = command_query(&text, cursor, triggers).map(str::to_string);

        let menu = &mut self.command_menu;
        if query == menu.query && (query.is_none() || target == menu.target) {
            return;
        }
        let opened = menu.query.is_none();
        menu.query = query;
        self.highlight_command(0, cx);

        let menu = &mut self.command_menu;
        if menu.query.is_none() {
            menu.dismissed = false;
        } else if opened || target != menu.target {
            // 每次打开都重新读取，刚加的技能马上就有；读到之前先显示上次的
            if target != menu.target {
                menu.commands.clear();
            }
            menu.target = target.clone();
            menu.load = match target {
                Some(target) => {
                    cx.emit(TimelineEvent::ListCommands(target));
                    Load::Loading
                }
                None if self.providers.is_empty() => Load::Loading,
                None => Load::Failed(NO_AGENT.into()),
            };
        }
    }

    pub fn set_commands(
        &mut self,
        target: &CommandTarget,
        result: Result<Vec<CommandInfo>, String>,
        cx: &mut Context<Self>,
    ) {
        // 等结果的时候换了任务或 Agent，这份就过时了
        if self.command_menu.target.as_ref() != Some(target) {
            return;
        }
        match result {
            Ok(commands) => {
                // 已经移到了某一条上：列表更新后仍停在它上面
                let current = self.highlighted_command().map(|c| c.insert.clone());
                self.command_menu.commands = commands;
                self.command_menu.load = Load::Ready;
                let at = self
                    .matching_commands()
                    .iter()
                    .position(|m| Some(&m.command.insert) == current.as_ref());
                self.highlight_command(at.unwrap_or(0), cx);
            }
            Err(message) => {
                self.command_menu.load = Load::Failed(format!("读取指令失败：{message}").into());
                cx.notify();
            }
        }
    }

    /// 菜单收起时为空
    fn matching_commands(&self) -> Vec<Match<'_>> {
        match &self.command_menu.query {
            Some(query) if !self.command_menu.dismissed => {
                search(&self.command_menu.commands, query)
            }
            _ => Vec::new(),
        }
    }

    fn highlighted_command(&self) -> Option<&CommandInfo> {
        let matches = self.matching_commands();
        matches.get(self.command_menu.highlighted).map(|m| m.command)
    }

    fn highlight_command(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.command_menu.highlighted = ix;
        self.command_menu
            .scroll_handle
            .scroll_to_item(ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// 返回 false 表示菜单没打开，按键照常交给输入框
    fn move_command_highlight(&mut self, step: isize, cx: &mut Context<Self>) -> bool {
        let count = self.matching_commands().len() as isize;
        if count == 0 {
            return false;
        }
        let next = (self.command_menu.highlighted as isize + step).rem_euclid(count);
        self.highlight_command(next as usize, cx);
        true
    }

    /// 把指令写进输入框，替换掉正在输入的那个词，后面已有的内容保留
    fn insert_command(&mut self, insert: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| {
            let text = composer.value();
            let rest = text[first_word(&text).len()..].trim_start();
            let caret = insert.len() + 1;
            composer.replace_all(format!("{insert} {rest}"), window, cx);
            composer.set_selected_range(caret..caret, cx);
        });
        self.focus_composer(window, cx);
        self.sync_command_menu(cx);
    }

    fn insert_highlighted_command(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let insert = self.highlighted_command().map(|c| c.insert.clone());
        if let Some(insert) = &insert {
            self.insert_command(insert, window, cx);
        }
        insert.is_some()
    }

    /// 指令已经完整打出来了，这时回车就是发送，不必先选一次
    fn command_fully_typed(&self, cx: &App) -> bool {
        let text = self.composer.read(cx).value();
        self.highlighted_command()
            .is_some_and(|c| c.insert == first_word(&text))
    }

    /// 包在输入框外面，菜单打开时先于输入框收到这几个按键
    pub(super) fn command_menu_keys(el: Div, cx: &mut Context<Self>) -> Div {
        el.capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
            if this.move_command_highlight(-1, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
            if this.move_command_highlight(1, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
            if this.insert_highlighted_command(window, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
            // Shift+回车始终是换行
            if !enter.shift
                && !this.command_fully_typed(cx)
                && this.insert_highlighted_command(window, cx)
            {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Escape, _, cx| {
            // 只收起菜单，不要传到外层去停止任务
            if this.command_menu_content().is_some() {
                this.command_menu.dismissed = true;
                cx.stop_propagation();
                cx.notify();
            }
        }))
    }

    /// 菜单里显示什么：Ok 是筛出的几条，Err 是一句说明。不该显示菜单时为 None
    fn command_menu_content(&self) -> Option<Result<usize, SharedString>> {
        let menu = &self.command_menu;
        if menu.query.is_none() || menu.dismissed {
            return None;
        }
        if !menu.commands.is_empty() {
            // 一条都不符合时收起，比如开头写的是一个路径
            return Some(self.matching_commands().len())
                .filter(|count| *count > 0)
                .map(Ok);
        }
        Some(Err(match &menu.load {
            Load::Loading => "正在读取指令…".into(),
            Load::Ready => "没有可用的指令".into(),
            Load::Failed(message) => message.clone(),
        }))
    }

    /// 给输入卡片加上菜单
    pub(super) fn with_command_menu(
        &self,
        card: impl IntoElement,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let room_above = self.command_menu.room_above.clone();
        let focused = self.composer.read(cx).focus_handle(cx).is_focused(window);
        let content = self.command_menu_content().filter(|_| focused);
        div()
            .relative()
            .w_full()
            .on_prepaint(move |bounds, _, _| room_above.set(bounds.top()))
            .child(card)
            .when_some(content, |el, content| el.child(self.render_command_menu(content, cx)))
    }

    fn render_command_menu(
        &self,
        content: Result<usize, SharedString>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let menu = v_flex()
            .id("command-menu")
            .test_support()
            .role(Role::List)
            .aria_label("指令")
            .absolute()
            .left_0()
            .right_0()
            .bottom(relative(1.))
            .mb(GAP)
            .p(PADDING)
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .text_sm()
            .shadow_lg()
            .occlude()
            // 点菜单时焦点留在输入框里，否则还没点到菜单就收起了
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default());

        let menu = match content {
            Err(message) => menu.child(
                div()
                    .px_2()
                    .py_1()
                    .text_color(theme.muted_foreground)
                    .child(message),
            ),
            Ok(count) => {
                // 新建任务页的输入框在窗口正中，窗口矮时上方放不下完整的列表
                let room = self.command_menu.room_above.get() - (GAP + PADDING) * 2.;
                let height = (ROW_HEIGHT * count as f32)
                    .min(MAX_LIST_HEIGHT)
                    .min(room.max(ROW_HEIGHT * 2.));
                let handle = &self.command_menu.scroll_handle;
                menu.child(
                    div()
                        .relative()
                        .h(height)
                        .child(
                            uniform_list(
                                "command-list",
                                count,
                                cx.processor(|this, range: Range<usize>, _, cx| {
                                    let matches = this.matching_commands();
                                    range
                                        .filter_map(|ix| {
                                            Some(this.render_command_row(ix, matches.get(ix)?, cx))
                                        })
                                        .collect()
                                }),
                            )
                            .size_full()
                            .track_scroll(handle),
                        )
                        .vertical_scrollbar(handle),
                )
            }
        };
        // 菜单盖在对话内容上面
        deferred(menu)
    }

    fn render_command_row(
        &self,
        ix: usize,
        found: &Match,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let command = found.command;
        let highlighted = ix == self.command_menu.highlighted;
        // 前缀跟插入的内容一致：Claude 是 `/`，Codex 的技能是 `$`
        let prefix = if command.insert.starts_with('/') { "/" } else { "$" };
        let (icon, tag) = if command.builtin {
            (Lucide::Command, "内置")
        } else {
            (Lucide::Sparkles, "技能")
        };
        let matched = (!found.range.is_empty()).then(|| {
            let range = found.range.start + prefix.len()..found.range.end + prefix.len();
            let style = HighlightStyle {
                color: Some(rgb(0xD97757).into()),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            };
            (range, style)
        });
        let hint = match found.alias {
            Some(alias) => format!("（{prefix}{alias}）"),
            None => command.argument_hint.clone(),
        };
        let insert = command.insert.clone();

        h_flex()
            .id(("command-row", ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(format!("{prefix}{}", command.name))
            .aria_selected(highlighted)
            .w_full()
            .h(ROW_HEIGHT)
            .pl_2()
            // 给滚动条留出位置
            .pr_3()
            .gap_2()
            .items_center()
            .rounded(theme.radius)
            .cursor_pointer()
            .when(highlighted, |el| el.bg(theme.accent))
            // 用移动而不是悬停：键盘滚动列表时，静止的鼠标不该把选中的抢走
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.command_menu.highlighted != ix {
                    this.command_menu.highlighted = ix;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.insert_command(&insert, window, cx);
            }))
            .child(Icon::new(icon).xsmall().text_color(muted_fg))
            .child(
                div()
                    .flex_shrink_0()
                    .max_w(relative(0.6))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(
                        StyledText::new(format!("{prefix}{}", command.name))
                            .with_highlights(matched),
                    ),
            )
            .when(!hint.is_empty(), |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .max_w(relative(0.3))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.7))
                        .child(hint),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(command.description.clone()),
            )
            .child(div().flex_shrink_0().text_xs().text_color(muted_fg).child(tag))
    }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;
    use std::cell::RefCell;

    use gpui_kit::test::TestWindowExt as _;

    use super::*;

    actions!(command_menu_test, [OuterEscape]);

    fn command(name: &str, aliases: &[&str]) -> CommandInfo {
        CommandInfo {
            name: name.into(),
            insert: format!("/{name}"),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            description: format!("{name} description"),
            argument_hint: String::new(),
            builtin: true,
        }
    }

    fn commands() -> Vec<CommandInfo> {
        vec![
            command("find-skills", &[]),
            command("compact", &[]),
            command("clear", &["reset", "new"]),
            command("code-review", &["review"]),
            command("mcp", &[]),
        ]
    }

    #[test]
    fn a_command_is_only_recognised_at_the_very_start() {
        let claude = triggers(Some(&ProviderId::ClaudeCode));
        assert_eq!(command_query("/", 1, claude), Some(""));
        assert_eq!(command_query("/com", 4, claude), Some("com"));
        // 光标在名字中间：只按光标前面的筛选
        assert_eq!(command_query("/compact now", 3, claude), Some("co"));
        // 光标在斜杠前面，或已经在写参数了
        assert_eq!(command_query("/compact", 0, claude), None);
        assert_eq!(command_query("/compact now", 9, claude), None);
        assert_eq!(command_query("看 /compact", 5, claude), None);
        assert_eq!(command_query("", 0, claude), None);
        assert_eq!(command_query("/压缩", 7, claude), Some("压缩"));

        assert_eq!(command_query("$pdf", 4, claude), None);
        let codex = triggers(Some(&ProviderId::Codex));
        assert_eq!(command_query("$pdf", 4, codex), Some("pdf"));
        assert_eq!(command_query("/pdf", 4, codex), Some("pdf"));
    }

    #[test]
    fn better_matches_come_first() {
        let commands = commands();
        let names = |query: &str| -> Vec<String> {
            let found = search(&commands, query);
            found.iter().map(|m| m.command.name.clone()).collect()
        };
        assert_eq!(names("").len(), commands.len());
        // 名字开头 > 中间
        assert_eq!(names("m"), ["mcp", "compact"]);
        assert_eq!(names("C"), ["compact", "clear", "code-review", "mcp"]);
        // 别名开头 > 名字里某个词的开头
        assert_eq!(names("re"), ["clear", "code-review"]);
        assert_eq!(names("nothing"), Vec::<String>::new());

        let found = search(&commands, "PA");
        assert_eq!(found[0].range, 3..5);
        assert_eq!(found[0].alias, None);
        let found = search(&commands, "new");
        assert_eq!(found[0].command.name, "clear");
        assert_eq!(found[0].alias, Some("new"));
    }

    /// 和工作区一样在外层用 Esc 停止任务
    struct Host {
        pane: Entity<TimelinePane>,
        escapes: Rc<Cell<usize>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let escapes = self.escapes.clone();
            h_flex()
                .key_context("Workspace")
                .size_full()
                .on_action(move |_: &OuterEscape, _, _| escapes.set(escapes.get() + 1))
                .child(self.pane.clone())
        }
    }

    struct Fixture {
        window: WindowHandle<Host>,
        pane: Entity<TimelinePane>,
        events: Rc<RefCell<Vec<TimelineEvent>>>,
        outer_escapes: Rc<Cell<usize>>,
    }

    impl Fixture {
        /// 打开了一个任务，光标在输入框里
        fn new(provider_id: ProviderId, cx: &mut TestAppContext) -> Self {
            let outer_escapes = Rc::new(Cell::new(0));
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::panes::model_picker::init(cx);
                cx.set_global(crate::settings::DesktopSettings::default());
                cx.bind_keys([KeyBinding::new("escape", OuterEscape, Some("Workspace"))]);
            });
            let escapes = outer_escapes.clone();
            let window = cx.add_window(move |window, cx| {
                let pane = cx.new(|cx| TimelinePane::new(std::env::temp_dir(), window, cx));
                Host { pane, escapes }
            });
            let pane = window.read_with(cx, |host, _| host.pane.clone()).unwrap();
            let events = Rc::new(RefCell::new(Vec::new()));
            cx.update(|cx| {
                let events = events.clone();
                cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| events.borrow_mut().push(ev.clone()))
                    .detach();
            });
            let session = Session { provider_id, ..super::super::tests::session() };
            pane.update(cx, |pane, cx| {
                pane.set_session_snapshot(Some(session), vec![], vec![], cx)
            });
            let fixture = Self { window, pane, events, outer_escapes };
            fixture.act(cx, |window, cx| {
                window.render_frame(cx);
                fixture.pane.update(cx, |pane, cx| pane.focus_composer(window, cx));
            });
            fixture
        }

        fn act(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Window, &mut App)) {
            cx.update_window(self.window.into(), |_, window, cx| f(window, cx)).unwrap();
            cx.run_until_parked();
            cx.update_window(self.window.into(), |_, window, cx| window.render_frame(cx))
                .unwrap();
        }

        fn input(&self, text: &str, cx: &mut TestAppContext) {
            self.act(cx, |window, cx| window.input(text, cx));
        }

        fn press(&self, key: &str, cx: &mut TestAppContext) {
            self.act(cx, |window, cx| window.press(key, cx));
        }

        /// daemon 对最近一次请求的答复
        fn answer(&self, result: Result<Vec<CommandInfo>, String>, cx: &mut TestAppContext) {
            let target = self.requests().pop().expect("no command list was requested");
            self.pane.update(cx, |pane, cx| pane.set_commands(&target, result, cx));
            self.act(cx, |_, _| {});
        }

        fn requests(&self) -> Vec<CommandTarget> {
            let events = self.events.borrow();
            let targets = events.iter().filter_map(|ev| match ev {
                TimelineEvent::ListCommands(target) => Some(target.clone()),
                _ => None,
            });
            targets.collect()
        }

        fn sent(&self) -> Vec<String> {
            let events = self.events.borrow();
            let prompts = events.iter().filter_map(|ev| match ev {
                TimelineEvent::SubmitTurn { prompt, .. } => Some(prompt.clone()),
                _ => None,
            });
            prompts.collect()
        }

        fn text(&self, cx: &mut TestAppContext) -> String {
            self.pane.read_with(cx, |pane, cx| pane.composer.read(cx).value().to_string())
        }

        /// 菜单里的几条和当前选中的那条；菜单没有显示时为 None
        fn menu(&self, cx: &mut TestAppContext) -> Option<(Vec<String>, String)> {
            let shown = cx
                .update_window(self.window.into(), |_, window, _| {
                    window.try_find("command-menu").is_some()
                })
                .unwrap();
            self.pane.read_with(cx, |pane, _| {
                let names = pane.matching_commands().iter().map(|m| m.command.name.clone()).collect();
                let current = pane.highlighted_command().map(|c| c.name.clone()).unwrap_or_default();
                shown.then_some((names, current))
            })
        }
    }

    #[gpui_kit::test]
    fn typing_a_slash_lists_commands_and_enter_inserts_without_sending(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::ClaudeCode, cx);
        assert!(f.menu(cx).is_none());
        f.input("/", cx);
        assert!(f.menu(cx).is_some(), "shows that the list is loading");
        // 还在读取时回车不应该卡住，也没有东西可选
        f.answer(Ok(commands()), cx);
        assert_eq!(f.menu(cx).unwrap().0.len(), 5);

        f.input("c", cx);
        let (names, current) = f.menu(cx).unwrap();
        assert_eq!(names, ["compact", "clear", "code-review", "mcp"]);
        assert_eq!(current, "compact");

        // 上下移动首尾相接
        f.press("up", cx);
        assert_eq!(f.menu(cx).unwrap().1, "mcp");
        f.press("down", cx);
        f.press("down", cx);
        assert_eq!(f.menu(cx).unwrap().1, "clear");

        f.press("enter", cx);
        assert_eq!(f.text(cx), "/clear ");
        assert!(f.menu(cx).is_none());
        assert!(f.sent().is_empty());

        // 光标停在后面，接着写参数，回车照常发送
        f.input("now", cx);
        assert_eq!(f.text(cx), "/clear now");
        f.press("enter", cx);
        assert_eq!(f.sent(), ["/clear now"]);
        assert_eq!(f.text(cx), "");

        // 再次打开时重新读取一次
        assert_eq!(f.requests().len(), 1);
        f.input("/", cx);
        assert_eq!(f.requests().len(), 2);
        assert_eq!(f.menu(cx).unwrap().0.len(), 5, "keeps showing the previous list meanwhile");
    }

    #[gpui_kit::test]
    fn a_fully_typed_command_is_sent_by_a_single_enter(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::ClaudeCode, cx);
        f.input("/clear", cx);
        f.answer(Ok(commands()), cx);
        assert_eq!(f.menu(cx).unwrap().1, "clear");
        f.press("enter", cx);
        assert_eq!(f.sent(), ["/clear"]);
        assert!(f.menu(cx).is_none());
    }

    #[gpui_kit::test]
    fn tab_and_click_replace_only_the_command_being_typed(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::ClaudeCode, cx);
        f.input("/co 参数", cx);
        assert!(f.menu(cx).is_none(), "the cursor is in the arguments");
        f.press("home", cx);
        f.press("right", cx);
        f.press("right", cx);
        f.answer(Ok(commands()), cx);
        assert_eq!(f.menu(cx).unwrap().1, "compact");
        f.press("tab", cx);
        assert_eq!(f.text(cx), "/compact 参数");
        f.input("X", cx);
        assert_eq!(f.text(cx), "/compact X参数");

        f.act(cx, |window, cx| {
            f.pane.update(cx, |pane, cx| {
                pane.composer.update(cx, |s, cx| s.set_value("", window, cx))
            })
        });
        f.input("/", cx);
        f.act(cx, |window, cx| window.click(("command-row", 2usize), cx));
        assert_eq!(f.text(cx), "/clear ");
        // 焦点还在输入框里
        f.input("x", cx);
        assert_eq!(f.text(cx), "/clear x");
        assert!(f.sent().is_empty());
    }

    #[gpui_kit::test]
    fn escape_closes_only_the_menu(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::ClaudeCode, cx);
        f.input("/", cx);
        f.answer(Ok(commands()), cx);
        f.press("escape", cx);
        assert!(f.menu(cx).is_none());
        assert_eq!(f.outer_escapes.get(), 0);
        assert_eq!(f.text(cx), "/");
        // 收起后接着打字不再弹出，方向键和回车恢复原来的作用
        f.input("c", cx);
        assert!(f.menu(cx).is_none());
        f.press("escape", cx);
        assert_eq!(f.outer_escapes.get(), 1);
        f.press("enter", cx);
        assert_eq!(f.sent(), ["/c"]);

        f.input("/", cx);
        assert!(f.menu(cx).is_some(), "typing a new slash opens it again");
    }

    #[gpui_kit::test]
    fn paths_and_unknown_names_do_not_keep_the_menu_open(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::ClaudeCode, cx);
        f.input("/Users/me", cx);
        f.answer(Ok(commands()), cx);
        assert!(f.menu(cx).is_none());
        f.press("enter", cx);
        assert_eq!(f.sent(), ["/Users/me"]);
    }

    #[gpui_kit::test]
    fn text_still_being_composed_filters_too(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::ClaudeCode, cx);
        f.input("/", cx);
        f.answer(Ok(commands()), cx);
        f.act(cx, |window, cx| {
            f.pane.update(cx, |pane, cx| {
                pane.composer.update(cx, |s, cx| {
                    s.replace_and_mark_text_in_range(None, "mc", None, window, cx)
                })
            })
        });
        assert_eq!(f.menu(cx).unwrap().0, ["mcp"]);
        // 没上屏就点选：输入法里的字也一并替换掉
        f.act(cx, |window, cx| window.click(("command-row", 0usize), cx));
        assert_eq!(f.text(cx), "/mcp ");
    }

    #[gpui_kit::test]
    fn the_list_follows_the_session_and_failures_are_shown(cx: &mut TestAppContext) {
        let f = Fixture::new(ProviderId::Codex, cx);
        f.input("$", cx);
        let first = f.requests().pop().unwrap();
        assert_eq!(first.provider_id, ProviderId::Codex);
        assert!(first.session_id.is_some());
        f.answer(Err("boom".into()), cx);
        assert!(f.menu(cx).is_some());
        f.pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.command_menu_content(),
                Some(Err("读取指令失败：boom".into()))
            )
        });

        // 换了任务：重新读取，旧任务迟到的结果不用
        let session = super::super::tests::session();
        f.pane.update(cx, |pane, cx| {
            pane.composer.update(cx, |s, cx| s.set_selected_range(1..1, cx));
            pane.set_session_snapshot(Some(session.clone()), vec![], vec![], cx)
        });
        f.act(cx, |window, cx| {
            f.pane.update(cx, |pane, cx| {
                pane.composer.update(cx, |s, cx| s.set_value("", window, cx))
            })
        });
        f.input("/", cx);
        assert_eq!(f.requests().pop().unwrap().session_id, Some(session.id));
        f.pane.update(cx, |pane, cx| pane.set_commands(&first, Ok(commands()), cx));
        assert!(f.pane.read_with(cx, |pane, _| pane.matching_commands().is_empty()));
    }
}
