//! 项目选择器：新建任务页输入框下面的按钮，点开后选接下来这个任务用哪个项目，
//! 也可以打开一个新的文件夹，或者不使用项目。
//!
//! 这里选什么都只管还没建的这个任务，已有的任务和项目不会因此改变。移除项目在设置页里。
use std::path::Path;

use agent_protocol::{Project, ProjectId};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::actions::{SelectDown, SelectUp};
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    popover::Popover,
    tooltip::Tooltip,
    v_flex, ActiveTheme as _, Icon, IconName, Sizable as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

const CONTEXT: &str = "ProjectPicker";

const MENU_WIDTH: Pixels = px(300.);
const ROW_HEIGHT: Pixels = px(30.);
/// 列表一次最多露出这么多行，结尾的半行提示下面还有
const MAX_ROWS: f32 = 8.5;
/// 菜单里除了列表，搜索框和下面两项一共占这么高
const REST_HEIGHT: Pixels = px(130.);

/// 任务不属于任何项目时，本来写项目名字的地方写这个
pub const NO_PROJECT: &str = "无项目";

/// 新建的任务用哪个项目
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ProjectChoice {
    /// 还没有项目可选，用户也没说不用
    #[default]
    Undecided,
    /// 不使用项目：任务在它自己的文件夹里工作
    NoProject,
    Project(ProjectId),
}

impl ProjectChoice {
    pub fn project(&self) -> Option<&ProjectId> {
        match self {
            Self::Project(id) => Some(id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProjectPickerEvent {
    Pick(ProjectChoice),
    OpenFolder,
}

/// 菜单里的一项
#[derive(Debug, Clone, PartialEq)]
enum Item {
    Project(ProjectId),
    OpenFolder,
    NoProject,
}

pub struct ProjectPicker {
    projects: Vec<Project>,
    choice: ProjectChoice,
    open: bool,
    search: Entity<InputState>,
    /// 键盘当前停在第几项。搜了但没有匹配的项目时哪项都不停，免得回车选中不相干的
    highlighted: Option<usize>,
    scroll_handle: ScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<ProjectPickerEvent> for ProjectPicker {}

/// 注册选择器的按键，启动时调用一次。
/// 回车由搜索框上报，Esc 由弹层处理，这里只需要上下键。
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", SelectUp, Some(CONTEXT)),
        KeyBinding::new("down", SelectDown, Some(CONTEXT)),
    ]);
}

impl ProjectPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索项目"));
        let subscription = cx.subscribe(&search, |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Change if this.query(cx).is_empty() => this.highlight_chosen(cx),
            InputEvent::Change => {
                let first = (!this.visible(cx).is_empty()).then_some(0);
                this.highlight(first, cx);
            }
            InputEvent::PressEnter { .. } => {
                let item = this.highlighted.and_then(|ix| this.items(cx).get(ix).cloned());
                if let Some(item) = item {
                    this.choose(item, cx);
                }
            }
            _ => {}
        });
        Self {
            projects: Vec::new(),
            choice: ProjectChoice::default(),
            open: false,
            search,
            highlighted: None,
            scroll_handle: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    /// 换上可选的项目和当前选中的。正开着的菜单不会因此跳动
    pub fn set_projects(&mut self, projects: Vec<Project>, choice: ProjectChoice, cx: &mut Context<Self>) {
        self.projects = projects;
        self.choice = choice;
        let last = self.items(cx).len() - 1;
        self.highlighted = self.highlighted.map(|ix| ix.min(last));
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().trim().to_lowercase()
    }

    /// 列表里现在该显示的项目
    fn visible(&self, cx: &App) -> Vec<&Project> {
        let query = self.query(cx);
        self.projects.iter().filter(|project| project.name.to_lowercase().contains(&query)).collect()
    }

    /// 现在能选的，从上到下。最后两项不管搜什么都在
    fn items(&self, cx: &App) -> Vec<Item> {
        let projects = self.visible(cx).into_iter().map(|project| Item::Project(project.id.clone()));
        projects.chain([Item::OpenFolder, Item::NoProject]).collect()
    }

    fn is_chosen(&self, item: &Item) -> bool {
        match (item, &self.choice) {
            (Item::Project(id), ProjectChoice::Project(chosen)) => id == chosen,
            (Item::NoProject, ProjectChoice::NoProject) => true,
            _ => false,
        }
    }

    fn highlight(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.highlighted = ix;
        // 最后两项在列表外面，一直看得见
        if let Some(ix) = ix.filter(|ix| *ix < self.visible(cx).len()) {
            self.scroll_handle.scroll_to_item(ix);
        }
        cx.notify();
    }

    /// 停在当前选中的那一项上，还没选过就停在第一项
    fn highlight_chosen(&mut self, cx: &mut Context<Self>) {
        let chosen = self.items(cx).iter().position(|item| self.is_chosen(item));
        self.highlight(Some(chosen.unwrap_or(0)), cx);
    }

    /// 上下键移动，到头后绕回另一端
    fn move_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.items(cx).len() as isize;
        let next = match self.highlighted {
            Some(ix) => (ix as isize + step).rem_euclid(count),
            None if step > 0 => 0,
            None => count - 1,
        };
        self.highlight(Some(next as usize), cx);
    }

    fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open = open;
        if open {
            self.search.update(cx, |search, cx| {
                search.set_value("", window, cx);
                search.focus(window, cx);
            });
            self.highlight_chosen(cx);
        }
        cx.notify();
    }

    fn choose(&mut self, item: Item, cx: &mut Context<Self>) {
        self.open = false;
        cx.emit(match item {
            Item::Project(id) => ProjectPickerEvent::Pick(ProjectChoice::Project(id)),
            Item::NoProject => ProjectPickerEvent::Pick(ProjectChoice::NoProject),
            Item::OpenFolder => ProjectPickerEvent::OpenFolder,
        });
        cx.notify();
    }

    /// 有几个项目同名时，注明这一个在哪个文件夹里
    fn place(&self, project: &Project) -> Option<SharedString> {
        let same_name = self.projects.iter().filter(|other| other.name == project.name).count();
        let parent = Path::new(&project.root_path).parent()?.file_name()?;
        (same_name > 1).then(|| parent.to_string_lossy().into_owned().into())
    }

    fn render_trigger(&self, cx: &App) -> Button {
        let label: SharedString = match &self.choice {
            ProjectChoice::NoProject => "不使用项目".into(),
            ProjectChoice::Project(id) => match self.projects.iter().find(|project| &project.id == id) {
                Some(project) => project.name.clone().into(),
                None => "选择项目".into(),
            },
            ProjectChoice::Undecided => "选择项目".into(),
        };
        let muted_fg = cx.theme().muted_foreground;
        Button::new("project-picker")
            .ghost()
            .xsmall()
            .accessibility_label(format!("项目：{label}"))
            .child(
                h_flex()
                    .max_w(px(220.))
                    .gap_1p5()
                    .items_center()
                    .child(Icon::new(IconName::Folder).xsmall().text_color(muted_fg))
                    .child(div().min_w_0().truncate().child(label))
                    .child(Icon::new(IconName::ChevronDown).xsmall().text_color(muted_fg)),
            )
    }

    fn render_item(&self, ix: usize, item: Item, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let muted_fg = cx.theme().muted_foreground;
        let (id, icon, label, place, note): (ElementId, Option<Icon>, SharedString, _, SharedString) = match &item {
            Item::Project(id) => {
                let project = self.projects.iter().find(|project| &project.id == id);
                let (name, path) = project.map(|p| (p.name.clone(), p.root_path.clone())).unwrap_or_default();
                (("project-row", ix).into(), None, name.into(), project.and_then(|p| self.place(p)), path.into())
            }
            Item::OpenFolder => {
                let icon = Icon::new(Lucide::FolderPlus);
                ("open-project-folder".into(), Some(icon), "打开文件夹…".into(), None, "".into())
            }
            Item::NoProject => {
                let note = "这个新任务在它自己的文件夹里工作，已有的项目和任务都不受影响";
                ("no-project".into(), Some(Icon::new(IconName::Close)), "不使用项目".into(), None, note.into())
            }
        };
        let chosen = self.is_chosen(&item);
        h_flex()
            .id(id)
            .test_support()
            .role(Role::ListItem)
            .aria_label(label.clone())
            .aria_selected(chosen)
            .flex_shrink_0()
            .w_full()
            .h(ROW_HEIGHT)
            .px_2()
            .gap_2()
            .items_center()
            .rounded(cx.theme().radius)
            .text_sm()
            .map(|el| {
                if self.highlighted == Some(ix) {
                    el.bg(cx.theme().accent)
                } else {
                    el.hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                }
            })
            .when(!note.is_empty(), |el| {
                el.tooltip(move |window, cx| Tooltip::new(note.clone()).build(window, cx))
            })
            .on_click(cx.listener(move |this, _, _, cx| this.choose(item.clone(), cx)))
            .children(icon.map(|icon| icon.small().text_color(muted_fg)))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(div().min_w_0().truncate().child(label))
                    .when_some(place, |el, place| {
                        el.child(div().flex_shrink_0().text_xs().text_color(muted_fg).child(place))
                    }),
            )
            .when(chosen, |el| el.child(Icon::new(IconName::Check).small().text_color(muted_fg)))
    }

    fn render_menu(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted_fg = cx.theme().muted_foreground;
        let mut projects = self.items(cx);
        let actions = projects.split_off(projects.len() - 2);
        let first_action = projects.len();
        // 菜单往上开，而输入框在窗口正中，上面大约有半个窗口高；窗口矮时少露几行
        let room = (window.viewport_size().height / 2. - REST_HEIGHT).max(ROW_HEIGHT * 2.5);
        let list = if projects.is_empty() {
            let text = if self.projects.is_empty() { "还没有项目" } else { "没有匹配的项目" };
            div().px_4().py_3().text_xs().text_center().text_color(muted_fg).child(text).into_any_element()
        } else {
            v_flex()
                .id("project-list")
                .role(Role::List)
                .max_h((ROW_HEIGHT * MAX_ROWS).min(room))
                .px_2()
                .overflow_y_scroll()
                .track_scroll(&self.scroll_handle)
                .children(projects.into_iter().enumerate().map(|(ix, item)| self.render_item(ix, item, cx)))
                .into_any_element()
        };

        v_flex()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.move_highlight(1, cx)))
            .w(MENU_WIDTH)
            .child(
                div().p_2().child(
                    h_flex().px_2().rounded(cx.theme().radius).bg(cx.theme().muted).child(
                        Input::new(&self.search)
                            .id("project-search")
                            .aria_label("搜索项目")
                            .appearance(false)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small().text_color(muted_fg)),
                    ),
                ),
            )
            .child(list)
            .child(div().mx_2().my_1().h(px(1.)).bg(cx.theme().border))
            .child(
                v_flex()
                    .px_2()
                    .pb_2()
                    .children(actions.into_iter().enumerate().map(|(ix, item)| self.render_item(first_action + ix, item, cx))),
            )
    }
}

impl Render for ProjectPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picker = cx.entity();
        Popover::new("project-picker-popover")
            .anchor(Anchor::BottomLeft)
            .p_0()
            .overflow_hidden()
            .track_focus(&self.search.read(cx).focus_handle(cx))
            .open(self.open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| this.set_open(*open, window, cx)))
            .trigger(self.render_trigger(cx))
            .content(move |_, window, cx| {
                picker.update(cx, |this, cx| this.render_menu(window, cx).into_any_element())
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

    actions!(project_picker_test, [OuterEscape]);

    /// 选择器放在一个和工作区一样用 Esc 停止任务的外层里
    struct Host {
        picker: Entity<ProjectPicker>,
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
        picker: Entity<ProjectPicker>,
        projects: Vec<Project>,
        events: Rc<RefCell<Vec<ProjectPickerEvent>>>,
        outer_escapes: Rc<Cell<usize>>,
    }

    impl Fixture {
        /// `paths` 里每个文件夹是一个项目，选中的是第 `chosen` 个
        fn new(cx: &mut TestAppContext, paths: &[&str], chosen: usize) -> Self {
            let outer_escapes = Rc::new(Cell::new(0));
            cx.update(|cx| {
                gpui_kit::init(cx);
                init(cx);
                cx.bind_keys([KeyBinding::new("escape", OuterEscape, Some("Workspace"))]);
            });
            let escapes = outer_escapes.clone();
            let window = cx.add_window(move |window, cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                Host { picker: cx.new(|cx| ProjectPicker::new(window, cx)), escapes, focus }
            });
            let picker = window.read_with(cx, |host, _| host.picker.clone()).unwrap();
            let projects: Vec<Project> = paths
                .iter()
                .map(|path| Project {
                    id: ProjectId::new(),
                    name: path.rsplit('/').next().unwrap().into(),
                    root_path: path.to_string(),
                    created_at_ms: 0,
                })
                .collect();
            let events = Rc::new(RefCell::new(Vec::new()));
            picker.update(cx, |picker, cx| {
                let choice = projects.get(chosen).map_or(ProjectChoice::Undecided, |p| ProjectChoice::Project(p.id.clone()));
                picker.set_projects(projects.clone(), choice, cx);
                let events = events.clone();
                cx.subscribe(&cx.entity(), move |_, _, ev: &ProjectPickerEvent, _| events.borrow_mut().push(ev.clone()))
                    .detach();
            });
            Self { window, picker, projects, events, outer_escapes }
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
            cx.update_window(self.window.into(), |_, window, cx| window.render_frame(cx)).unwrap();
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

        /// 键盘停在哪一项上
        fn at(&self, cx: &mut TestAppContext) -> Option<Item> {
            self.picker.read_with(cx, |p, cx| p.items(cx).get(p.highlighted?).cloned())
        }

        fn project(&self, ix: usize) -> Item {
            Item::Project(self.projects[ix].id.clone())
        }

        fn events(&self) -> Vec<ProjectPickerEvent> {
            self.events.take()
        }
    }

    #[gpui_kit::test]
    fn the_keyboard_reaches_every_choice(cx: &mut TestAppContext) {
        let f = Fixture::new(cx, &["/work/api", "/work/web"], 1);
        f.click(cx, "project-picker");
        assert!(f.is_open(cx));
        // 从当前的项目开始，往下是下面两项，到头绕回
        assert_eq!(f.at(cx), Some(f.project(1)));
        for expected in [Item::OpenFolder, Item::NoProject, f.project(0), f.project(1)] {
            f.press(cx, "down");
            assert_eq!(f.at(cx), Some(expected));
        }
        f.press(cx, "up");
        f.press(cx, "enter");
        assert!(!f.is_open(cx));
        let picked = |ix: usize| ProjectPickerEvent::Pick(ProjectChoice::Project(f.projects[ix].id.clone()));
        assert_eq!(f.events(), [picked(0)]);

        // 鼠标也一样
        f.click(cx, "project-picker");
        f.click(cx, ("project-row", 1usize));
        f.click(cx, "project-picker");
        f.click(cx, "open-project-folder");
        f.click(cx, "project-picker");
        f.click(cx, "no-project");
        assert!(!f.is_open(cx));
        let none = ProjectPickerEvent::Pick(ProjectChoice::NoProject);
        assert_eq!(f.events(), [picked(1), ProjectPickerEvent::OpenFolder, none]);

        // 说了不使用项目，再打开就停在那一项上
        f.picker.update(cx, |p, cx| p.set_projects(f.projects.clone(), ProjectChoice::NoProject, cx));
        f.click(cx, "project-picker");
        assert_eq!(f.at(cx), Some(Item::NoProject));

        // Esc 只关菜单；关掉之后再按，才轮到外层的「停止任务」
        f.press(cx, "escape");
        assert_eq!((f.is_open(cx), f.outer_escapes.get()), (false, 0));
        f.press(cx, "escape");
        assert_eq!((f.events().len(), f.outer_escapes.get()), (0, 1));
    }

    #[gpui_kit::test]
    fn searching_never_picks_something_that_does_not_match(cx: &mut TestAppContext) {
        let f = Fixture::new(cx, &["/work/api", "/work/Web", "/work/website"], 0);
        let search = |cx: &mut TestAppContext, text: &'static str| {
            f.click(cx, "project-picker");
            f.run(cx, |window, cx| window.input(text, cx));
        };
        search(cx, "web");
        assert_eq!(f.at(cx), Some(f.project(1)));
        f.press(cx, "down");
        f.press(cx, "enter");
        assert_eq!(f.events(), [ProjectPickerEvent::Pick(ProjectChoice::Project(f.projects[2].id.clone()))]);

        // 没有匹配的：回车什么都不做，不会顺手选成下面的「打开文件夹」。那两项还在，可以往下选
        search(cx, "nothing");
        assert_eq!(f.at(cx), None);
        f.press(cx, "enter");
        assert_eq!((f.is_open(cx), f.events().len()), (true, 0));
        f.press(cx, "up");
        f.press(cx, "enter");
        assert_eq!(f.events(), [ProjectPickerEvent::Pick(ProjectChoice::NoProject)]);

        // 再打开时搜索词已清空，回到当前的项目
        f.click(cx, "project-picker");
        assert_eq!(f.at(cx), Some(f.project(0)));
    }

    #[gpui_kit::test]
    fn projects_with_the_same_name_say_where_they_are(cx: &mut TestAppContext) {
        let f = Fixture::new(cx, &["/shop/web", "/blog/web", "/blog/api"], 0);
        let places: Vec<_> = f.picker.read_with(cx, |p, _| p.projects.iter().map(|project| p.place(project)).collect());
        assert_eq!(places, [Some("shop".into()), Some("blog".into()), None]);
    }
}
