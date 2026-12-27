//! 模型选择器：输入框左下角的按钮，点开后左边一列是「收藏」和各个 Agent，
//! 右边是可以搜索、可以加星收藏的模型列表。
use agent_protocol::ProviderId;
use gpui_kit::base::actions::{SelectDown, SelectUp};
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    popover::Popover,
    v_flex, ActiveTheme as _, Icon, IconName, Placement, Selectable as _, Sizable as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::icons::provider_icon;
use crate::settings::DesktopSettings;

const CONTEXT: &str = "ModelPicker";

/// 本机一个 Agent 都没有时的说明
pub const NO_AGENT: &str = "没有检测到可用的 Agent，请先安装并登录 Claude Code 或 Codex";

const MENU_WIDTH: Pixels = px(440.);
const MENU_HEIGHT: Pixels = px(390.);
/// 左边那一列图标的宽度
const RAIL_WIDTH: Pixels = px(50.);

/// 选择器里一项的身份。不同 Agent 的模型列在一起，
/// 所以光有模型 id 不够，还要带上它属于哪个 Agent。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelKey {
    pub provider: ProviderId,
    pub model: String,
}

/// 列表里的一个模型
#[derive(Debug, Clone, PartialEq)]
pub struct ModelEntry {
    pub key: ModelKey,
    pub name: SharedString,
    pub provider_name: SharedString,
    /// Agent 给的一句说明，鼠标停在这一行上时显示
    pub description: SharedString,
}

impl ModelEntry {
    /// 说明和 Agent 名字也参与搜索，这样输入 Agent 名字能筛出它的全部模型
    fn matches(&self, query: &str) -> bool {
        [&self.name, &self.provider_name, &self.description]
            .iter()
            .any(|text| text.to_lowercase().contains(query))
            || self.key.model.to_lowercase().contains(query)
    }
}

/// 左边那一列当前选中的是哪个
#[derive(Debug, Clone, PartialEq)]
enum Tab {
    Favorites,
    Provider(ProviderId),
}

#[derive(Debug, Clone)]
pub enum ModelPickerEvent {
    Pick(ModelKey),
}

pub struct ModelPicker {
    entries: Vec<ModelEntry>,
    selected: Option<ModelKey>,
    /// Agent 列表还没从 daemon 拿到
    loading: bool,
    open: bool,
    tab: Tab,
    search: Entity<InputState>,
    /// 键盘当前停在列表的第几行
    highlighted: usize,
    scroll_handle: ScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<ModelPickerEvent> for ModelPicker {}

/// 注册选择器的按键，启动时调用一次。
/// 回车由搜索框上报，Esc 由弹层处理，这里只需要上下键。
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", SelectUp, Some(CONTEXT)),
        KeyBinding::new("down", SelectDown, Some(CONTEXT)),
    ]);
}

impl ModelPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索模型…"));
        let subscription = cx.subscribe(&search, |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Change => this.highlight(0, cx),
            InputEvent::PressEnter { .. } => {
                let key = this.visible(cx).get(this.highlighted).map(|e| e.key.clone());
                if let Some(key) = key {
                    this.pick(key, cx);
                }
            }
            _ => {}
        });
        Self {
            entries: Vec::new(),
            selected: None,
            loading: true,
            open: false,
            tab: Tab::Favorites,
            search,
            highlighted: 0,
            scroll_handle: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    /// 换上可选的模型和当前选中的那个。
    /// 正开着的菜单不会因此跳动：左边停在哪、搜了什么、键盘停在第几行都保持不变。
    pub fn set_models(
        &mut self,
        entries: Vec<ModelEntry>,
        selected: Option<ModelKey>,
        loading: bool,
        cx: &mut Context<Self>,
    ) {
        self.entries = entries;
        self.selected = selected;
        self.loading = loading;
        self.highlighted = self
            .highlighted
            .min(self.visible(cx).len().saturating_sub(1));
        cx.notify();
    }

    #[cfg(test)]
    pub fn selected(&self) -> Option<&ModelKey> {
        self.selected.as_ref()
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().trim().to_lowercase()
    }

    /// 列表里现在该显示的模型。搜索时在全部模型里找，不限于左边选中的那个 Agent。
    fn visible(&self, cx: &App) -> Vec<&ModelEntry> {
        let query = self.query(cx);
        self.entries
            .iter()
            .filter(|entry| {
                if !query.is_empty() {
                    return entry.matches(&query);
                }
                match &self.tab {
                    Tab::Favorites => DesktopSettings::is_favorite_model(&entry.key, cx),
                    Tab::Provider(id) => &entry.key.provider == id,
                }
            })
            .collect()
    }

    fn highlight(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.highlighted = ix;
        self.scroll_handle.scroll_to_item(ix);
        cx.notify();
    }

    /// 上下键移动，到头后绕回另一端
    fn move_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.visible(cx).len() as isize;
        if count > 0 {
            let next = (self.highlighted as isize + step).rem_euclid(count);
            self.highlight(next as usize, cx);
        }
    }

    fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open = open;
        if open {
            // 每次打开都从当前模型所在的 Agent 开始，并停在当前模型那一行
            let provider = self.selected.as_ref().map(|key| key.provider.clone());
            let tab = provider
                .or_else(|| self.entries.first().map(|e| e.key.provider.clone()))
                .map_or(Tab::Favorites, Tab::Provider);
            self.show_tab(tab, window, cx);
        }
        cx.notify();
    }

    fn show_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            // 点完左边的图标仍然可以直接打字搜索、用上下键选
            s.focus(window, cx);
        });
        let current = self
            .visible(cx)
            .iter()
            .position(|e| Some(&e.key) == self.selected.as_ref());
        self.highlight(current.unwrap_or(0), cx);
    }

    fn pick(&mut self, key: ModelKey, cx: &mut Context<Self>) {
        self.open = false;
        cx.emit(ModelPickerEvent::Pick(key));
        cx.notify();
    }

    fn render_trigger(&self, cx: &App) -> Button {
        let selected = self
            .selected
            .as_ref()
            .and_then(|key| self.entries.iter().find(|e| &e.key == key));
        let label: SharedString = match selected {
            Some(entry) => entry.name.clone(),
            None if self.loading => "正在加载模型…".into(),
            None => "选择模型".into(),
        };
        Button::new("model-picker")
            .ghost()
            .xsmall()
            .accessibility_label(format!("模型：{label}"))
            .child(
                h_flex()
                    .max_w(px(220.))
                    .gap_1p5()
                    .items_center()
                    .when_some(selected, |el, entry| {
                        el.child(provider_icon(&entry.key.provider, cx).xsmall())
                    })
                    .child(div().min_w_0().truncate().child(label))
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    ),
            )
    }

    /// 左边一列：收藏在最上面，下面每个 Agent 一个图标
    fn render_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // 搜索是在全部模型里找，这时左边哪个都不算选中
        let active = self.query(cx).is_empty().then_some(&self.tab);
        let item = |id: SharedString, icon: Icon, label: SharedString, tab: Tab| {
            Button::new(id)
                .ghost()
                .with_size(px(36.))
                .icon(icon.with_size(px(18.)))
                .tooltip(label)
                // 默认显示在上方，会盖住上面那个图标；放左边就在菜单外面，什么都不挡
                .tooltip_placement(Placement::Left)
                .selected(active == Some(&tab))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_tab(tab.clone(), window, cx)
                }))
        };

        let mut providers: Vec<&ModelEntry> = Vec::new();
        for entry in &self.entries {
            if !providers.iter().any(|p| p.key.provider == entry.key.provider) {
                providers.push(entry);
            }
        }
        v_flex()
            .flex_shrink_0()
            .w(RAIL_WIDTH)
            .h_full()
            .py_2()
            .gap_1()
            .items_center()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(item(
                "model-tab-favorites".into(),
                Icon::new(IconName::Star),
                "收藏".into(),
                Tab::Favorites,
            ))
            .child(div().my_1().w(px(28.)).h(px(1.)).bg(cx.theme().border))
            .children(providers.into_iter().enumerate().map(|(ix, entry)| {
                item(
                    format!("model-tab-{ix}").into(),
                    provider_icon(&entry.key.provider, cx),
                    entry.provider_name.clone(),
                    Tab::Provider(entry.key.provider.clone()),
                )
            }))
    }

    fn render_row(
        &self,
        ix: usize,
        entry: &ModelEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let muted_fg = cx.theme().muted_foreground;
        let favorite = DesktopSettings::is_favorite_model(&entry.key, cx);
        let highlighted = ix == self.highlighted;
        let (star, star_color, star_label) = if favorite {
            (IconName::StarFill, cx.theme().warning, "取消收藏")
        } else {
            (IconName::Star, muted_fg, "收藏")
        };
        let pick = entry.key.clone();
        let toggle = entry.key.clone();
        let description = entry.description.clone();

        h_flex()
            .id(("model-row", ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(entry.name.clone())
            .aria_selected(self.selected.as_ref() == Some(&entry.key))
            .flex_shrink_0()
            .w_full()
            .h(px(52.))
            .pl_3()
            .pr_2()
            .gap_2()
            .items_center()
            .rounded(cx.theme().radius)
            .map(|el| {
                if highlighted {
                    el.bg(cx.theme().accent)
                } else {
                    el.hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                }
            })
            .when(!description.is_empty(), |el| {
                el.tooltip(move |window, cx| {
                    component::tooltip::Tooltip::new(description.clone()).build(window, cx)
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| this.pick(pick.clone(), cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(entry.name.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(provider_icon(&entry.key.provider, cx).xsmall())
                            .child(entry.provider_name.clone()),
                    ),
            )
            .child(
                Button::new(("model-star", ix))
                    .ghost()
                    .small()
                    .icon(Icon::new(star).text_color(star_color))
                    .tooltip(star_label)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        // 只切换收藏，不要顺带选中这一行
                        cx.stop_propagation();
                        DesktopSettings::toggle_favorite_model(&toggle, cx);
                        cx.notify();
                    })),
            )
    }

    fn render_menu(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<ModelEntry> = self.visible(cx).into_iter().cloned().collect();
        let empty = if !rows.is_empty() {
            None
        } else if self.loading {
            Some("正在加载模型…")
        } else if self.entries.is_empty() {
            Some(NO_AGENT)
        } else if !self.query(cx).is_empty() {
            Some("没有匹配的模型")
        } else {
            Some("还没有收藏的模型，点模型右侧的星标添加")
        };
        // 新建任务页的输入框在窗口正中，按钮上方只有大约半个窗口高；
        // 窗口矮时菜单跟着缩小，否则会往下挤，盖住按钮
        let height = MENU_HEIGHT.min(window.viewport_size().height / 2.);

        h_flex()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.move_highlight(1, cx)))
            .w(MENU_WIDTH)
            .h(height)
            .child(self.render_rail(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div().flex_shrink_0().p_2().child(
                            h_flex()
                                .px_2()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().muted)
                                .child(
                                    Input::new(&self.search)
                                        .id("model-search")
                                        .aria_label("搜索模型")
                                        .appearance(false)
                                        .small()
                                        .cleanable(true)
                                        .prefix(
                                            Icon::new(IconName::Search)
                                                .small()
                                                .text_color(cx.theme().muted_foreground),
                                        ),
                                ),
                        ),
                    )
                    .child(match empty {
                        Some(text) => v_flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .px_6()
                            .text_center()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(text)
                            .into_any_element(),
                        None => v_flex()
                            .id("model-list")
                            .role(Role::List)
                            .flex_1()
                            .min_h_0()
                            .px_2()
                            .pb_2()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .children(
                                rows.iter()
                                    .enumerate()
                                    .map(|(ix, entry)| self.render_row(ix, entry, cx)),
                            )
                            .into_any_element(),
                    }),
            )
    }
}

impl Render for ModelPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picker = cx.entity();
        Popover::new("model-picker-popover")
            // 输入框在窗口下方，菜单往上开
            .anchor(Anchor::BottomLeft)
            .p_0()
            .overflow_hidden()
            .track_focus(&self.search.read(cx).focus_handle(cx))
            .open(self.open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                this.set_open(*open, window, cx)
            }))
            .trigger(self.render_trigger(cx))
            .content(move |_, window, cx| {
                picker.update(cx, |this, cx| {
                    this.render_menu(window, cx).into_any_element()
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{TestAppContext, WindowHandle};

    use super::*;

    actions!(model_picker_test, [OuterEscape]);

    fn entry(provider: ProviderId, provider_name: &str, model: &str, description: &str) -> ModelEntry {
        ModelEntry {
            key: key(provider, model),
            name: model.to_uppercase().into(),
            provider_name: provider_name.to_string().into(),
            description: description.to_string().into(),
        }
    }

    fn key(provider: ProviderId, model: &str) -> ModelKey {
        ModelKey { provider, model: model.into() }
    }

    /// 和工作区一样在外层用 Esc 停止任务，选择器放在它里面
    struct Host {
        picker: Entity<ModelPicker>,
        escapes: Rc<Cell<usize>>,
        /// 相当于指令输入框：打开菜单之前焦点在这里
        focus: FocusHandle,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let escapes = self.escapes.clone();
            v_flex()
                .key_context("Workspace")
                .track_focus(&self.focus)
                .size_full()
                .justify_end()
                .on_action(move |_: &OuterEscape, _, _| escapes.set(escapes.get() + 1))
                .child(self.picker.clone())
        }
    }

    struct Fixture {
        window: WindowHandle<Host>,
        picker: Entity<ModelPicker>,
        picked: Rc<RefCell<Vec<String>>>,
        /// 外层（相当于工作区里「停止任务」）收到了几次 Esc
        outer_escapes: Rc<Cell<usize>>,
    }

    impl Fixture {
        /// Claude 三个模型、Codex 两个，当前选中 Claude 的 fable
        fn new(cx: &mut TestAppContext) -> Self {
            let outer_escapes = Rc::new(Cell::new(0));
            cx.update(|cx| {
                gpui_kit::init(cx);
                init(cx);
                cx.set_global(DesktopSettings::default());
                cx.bind_keys([KeyBinding::new("escape", OuterEscape, Some("Workspace"))]);
            });
            let escapes = outer_escapes.clone();
            let window = cx.add_window(move |window, cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                Host { picker: cx.new(|cx| ModelPicker::new(window, cx)), escapes, focus }
            });
            let picker = window.read_with(cx, |host, _| host.picker.clone()).unwrap();
            let picked = Rc::new(RefCell::new(Vec::new()));
            picker.update(cx, |picker, cx| {
                let entries = vec![
                    entry(ProviderId::ClaudeCode, "Claude", "opus", "Most capable"),
                    entry(ProviderId::ClaudeCode, "Claude", "fable", ""),
                    entry(ProviderId::ClaudeCode, "Claude", "haiku", "Fastest"),
                    entry(ProviderId::Codex, "Codex", "gpt", ""),
                    entry(ProviderId::Codex, "Codex", "gpt-fast", ""),
                ];
                let selected = Some(key(ProviderId::ClaudeCode, "fable"));
                picker.set_models(entries, selected, false, cx);
                let picked = picked.clone();
                cx.subscribe(&cx.entity(), move |_, _, ModelPickerEvent::Pick(key), _| {
                    picked.borrow_mut().push(key.model.clone())
                })
                .detach();
            });
            Self { window, picker, picked, outer_escapes }
        }

        fn run(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Window, &mut App)) {
            cx.update_window(self.window.into(), |_, window, cx| {
                window.render_frame(cx);
                f(window, cx);
                window.render_frame(cx);
            })
            .unwrap();
            // 弹层打开后焦点在下一轮才移进去
            cx.run_until_parked();
            cx.update_window(self.window.into(), |_, window, cx| window.render_frame(cx))
                .unwrap();
        }

        fn click(&self, cx: &mut TestAppContext, id: impl Into<ElementId>) {
            let id = id.into();
            self.run(cx, |window, cx| window.click(id, cx));
        }

        fn press(&self, cx: &mut TestAppContext, key: &str) {
            self.run(cx, |window, cx| window.press(key, cx));
        }

        fn is_open(&self, cx: &mut TestAppContext) -> bool {
            self.picker.read_with(cx, |p, _| p.open)
        }

        /// 列表里显示的模型，和键盘停在哪一个上
        fn list(&self, cx: &mut TestAppContext) -> (Vec<String>, Option<String>) {
            self.picker.read_with(cx, |p, cx| {
                let rows: Vec<_> = p.visible(cx).iter().map(|e| e.key.model.clone()).collect();
                let at = rows.get(p.highlighted).cloned();
                (rows, at)
            })
        }
    }

    #[gpui_kit::test]
    fn opens_at_the_current_model_and_is_driven_by_the_keyboard(cx: &mut TestAppContext) {
        let f = Fixture::new(cx);
        f.click(cx, "model-picker");
        assert!(f.is_open(cx));
        let (rows, at) = f.list(cx);
        assert_eq!(rows, ["opus", "fable", "haiku"]);
        assert_eq!(at.as_deref(), Some("fable"));

        // 上下移动，到头绕回
        f.press(cx, "down");
        assert_eq!(f.list(cx).1.as_deref(), Some("haiku"));
        f.press(cx, "down");
        assert_eq!(f.list(cx).1.as_deref(), Some("opus"));
        f.press(cx, "up");
        assert_eq!(f.list(cx).1.as_deref(), Some("haiku"));
        f.press(cx, "enter");
        assert_eq!(*f.picked.borrow(), ["haiku"]);
        assert!(!f.is_open(cx));
    }

    #[gpui_kit::test]
    fn escape_only_closes_the_menu(cx: &mut TestAppContext) {
        let f = Fixture::new(cx);
        f.click(cx, "model-picker");
        f.press(cx, "escape");
        assert!(!f.is_open(cx));
        assert!(f.picked.borrow().is_empty());
        // 任务运行时外层的 Esc 是「停止任务」，关菜单不能顺带触发它
        assert_eq!(f.outer_escapes.get(), 0);

        // 关掉后焦点回到原处，这时再按 Esc 才轮到外层
        f.press(cx, "escape");
        assert_eq!(f.outer_escapes.get(), 1);
    }

    #[gpui_kit::test]
    fn search_looks_through_every_agent(cx: &mut TestAppContext) {
        let f = Fixture::new(cx);
        f.click(cx, "model-picker");
        // 停在 Claude 上也能搜到 Codex 的模型
        f.run(cx, |window, cx| window.input("GPT", cx));
        let (rows, at) = f.list(cx);
        assert_eq!(rows, ["gpt", "gpt-fast"]);
        assert_eq!(at.as_deref(), Some("gpt"));
        f.press(cx, "down");
        f.press(cx, "enter");
        assert_eq!(*f.picked.borrow(), ["gpt-fast"]);

        // 再打开时搜索词已清空；Agent 名字和说明也能搜
        f.click(cx, "model-picker");
        assert_eq!(f.list(cx).0.len(), 3);
        f.run(cx, |window, cx| window.input("fast", cx));
        assert_eq!(f.list(cx).0, ["haiku", "gpt-fast"]);
        // 点左边的图标回到按 Agent 浏览
        f.click(cx, "model-tab-1");
        assert_eq!(f.list(cx).0, ["gpt", "gpt-fast"]);

        // 什么都没搜到时按回车不会选中任何东西
        f.run(cx, |window, cx| window.input("nothing", cx));
        f.press(cx, "enter");
        assert!(f.is_open(cx));
        assert_eq!(f.picked.borrow().len(), 1);
    }

    #[gpui_kit::test]
    fn starring_a_model_puts_it_under_favorites_without_picking_it(cx: &mut TestAppContext) {
        let f = Fixture::new(cx);
        f.click(cx, "model-picker");
        f.click(cx, ("model-star", 2usize));
        f.click(cx, "model-tab-1");
        f.click(cx, ("model-star", 0usize));
        assert!(f.is_open(cx));
        assert!(f.picked.borrow().is_empty());

        // 收藏里是所有 Agent 的，点一下就选中
        f.click(cx, "model-tab-favorites");
        assert_eq!(f.list(cx).0, ["haiku", "gpt"]);
        f.click(cx, ("model-star", 0usize));
        assert_eq!(f.list(cx).0, ["gpt"]);
        f.click(cx, ("model-row", 0usize));
        assert_eq!(*f.picked.borrow(), ["gpt"]);
        assert!(!f.is_open(cx));
    }

    #[test]
    fn every_agent_logo_is_bundled() {
        for path in ["provider-icons/claude.svg", "provider-icons/openai.svg"] {
            assert!(crate::icons::AppAssets.load(path).unwrap().is_some(), "{path}");
        }
    }
}
