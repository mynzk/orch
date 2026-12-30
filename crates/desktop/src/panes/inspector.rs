//! 右侧面板，由可以关闭、再用「+」打开的标签页组成。
//! 「审阅」页左边是改动的内容（带行号、按语言着色），右边是可筛选的文件树；
//! 「详情」页是工作目录、终端恢复命令和各轮的检查点。
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use agent_protocol::{
    DiffFile, DiffLineKind, DiffScope, ProviderId, Session, SessionId, Turn, TurnId,
    DIFF_NOT_A_REPO, DIFF_NO_CHECKPOINT,
};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    highlighter::{HighlightTheme, SyntaxHighlighter},
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme as _, Icon, IconName, Rope, Sizable as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::file_types::{file_icon, language_for};
use crate::settings::DesktopSettings;

/// 文件树一行的高度（树用等高列表渲染）
const TREE_ROW_HEIGHT: Pixels = px(28.);
const TREE_WIDTH: Pixels = px(220.);
/// 一行代码的高度（折行的会更高）
const LINE_HEIGHT: Pixels = px(20.);
/// 行号栏宽度，够放下五位数
const GUTTER_WIDTH: Pixels = px(48.);

#[derive(Debug, Clone)]
pub enum InspectorEvent {
    RewindToTurn {
        session_id: SessionId,
        turn_id: TurnId,
    },
    RefreshDiff(SessionId),
    /// 最后一个标签页也关掉了：收起整个面板
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Review,
    Details,
}

impl Tab {
    const ALL: [Tab; 2] = [Tab::Review, Tab::Details];

    fn label(self) -> &'static str {
        match self {
            Tab::Review => "审阅",
            Tab::Details => "详情",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Tab::Review => Icon::new(Lucide::FileDiff),
            Tab::Details => Icon::new(IconName::Info),
        }
    }
}

const SCOPES: [DiffScope; 3] = [
    DiffScope::Uncommitted,
    DiffScope::Branch,
    DiffScope::LastTurn,
];

/// 一行代码里各段的着色：字节范围（相对这一行）和样式
type LineStyles = Vec<(Range<usize>, HighlightStyle)>;

/// 代码着色的缓存。按文件懒算：滚到哪个文件才算哪个。
#[derive(Default)]
struct HighlightCache {
    /// 每种语言一个解析器，反复用（新建一个要编译整套语法查询，不便宜）
    parsers: HashMap<&'static str, SyntaxHighlighter>,
    /// 文件下标 → 它显示出来的每一行代码的着色
    files: HashMap<usize, Rc<Vec<LineStyles>>>,
    /// 这些着色是按深色还是浅色主题算的
    dark: bool,
}

/// 给一个文件里显示出来的各行代码着色。
///
/// 改动只是文件的片段，而且新旧两个版本混在一起。这里把「未变 + 新增」拼成新版本的片段、
/// 「未变 + 删除」拼成旧版本的片段分别解析，这样每一边读起来都是连贯的代码。
fn highlight_lines(
    parser: &mut SyntaxHighlighter,
    lines: &[(DiffLineKind, SharedString)],
    theme: &HighlightTheme,
) -> Vec<LineStyles> {
    let mut out = vec![LineStyles::new(); lines.len()];
    for new_side in [true, false] {
        let mut text = String::new();
        // (行下标, 在拼出来的文本里的起止, 这一边的结果是否用在这一行上)
        let mut spans = Vec::new();
        for (ix, (kind, line)) in lines.iter().enumerate() {
            let (include, assign) = match kind {
                DiffLineKind::Context => (true, new_side),
                DiffLineKind::Added => (new_side, true),
                DiffLineKind::Deleted => (!new_side, true),
                DiffLineKind::Header => (false, false),
            };
            if include {
                let start = text.len();
                text.push_str(line);
                spans.push((ix, start, text.len(), assign));
                text.push('\n');
            }
        }
        if !spans.iter().any(|span| span.3) {
            continue;
        }

        parser.update(None, &Rope::from(text.as_str()), None);
        let styles = parser.styles(&(0..text.len()), theme);
        let mut first = 0;
        for (ix, start, end, assign) in spans {
            while first < styles.len() && styles[first].0.end <= start {
                first += 1;
            }
            if !assign {
                continue;
            }
            let line = &lines[ix].1;
            for (range, style) in &styles[first..] {
                if range.start >= end {
                    break;
                }
                let from = range.start.max(start) - start;
                let to = range.end.min(end) - start;
                if from < to
                    && *style != HighlightStyle::default()
                    && line.is_char_boundary(from)
                    && line.is_char_boundary(to)
                {
                    out[ix].push((from..to, *style));
                }
            }
        }
    }
    out
}

/// 改动内容列表里的一行
#[derive(Debug, Clone, PartialEq)]
enum Row {
    /// 文件标题，值是它在 `files` 里的下标
    File(usize),
    /// 同一文件里两段改动之间的分隔
    Hunk,
    Line {
        kind: DiffLineKind,
        /// 新增和未变的行显示新文件里的行号，删除的行显示旧文件里的行号
        number: u32,
        text: SharedString,
    },
    /// 没有内容可显示时的说明（二进制、被截断等）
    Note(SharedString),
}

/// 文件树里的一行
#[derive(Debug, Clone, PartialEq)]
enum TreeRow {
    Dir {
        path: String,
        name: String,
        depth: usize,
        collapsed: bool,
    },
    File {
        /// 在 `files` 里的下标
        ix: usize,
        name: String,
        depth: usize,
    },
}

/// 从 `@@ -12,7 +15,8 @@` 里取出旧、新文件的起始行号
fn hunk_start(header: &str) -> Option<(u32, u32)> {
    let mut parts = header.split_whitespace();
    let start = |token: &str, sign: char| -> Option<u32> {
        token.strip_prefix(sign)?.split(',').next()?.parse().ok()
    };
    let _at = parts.next()?;
    Some((start(parts.next()?, '-')?, start(parts.next()?, '+')?))
}

/// 把各文件的改动摊平成一个列表；折叠的文件只留标题
fn build_rows(files: &[DiffFile], collapsed: &HashSet<String>) -> Vec<Row> {
    let mut rows = Vec::new();
    for (ix, file) in files.iter().enumerate() {
        rows.push(Row::File(ix));
        if collapsed.contains(&file.path) {
            continue;
        }
        if file.binary {
            rows.push(Row::Note("二进制文件，无法显示内容".into()));
            continue;
        }

        // 未跟踪的新文件没有 @@ 头，从第 1 行数起
        let (mut old, mut new) = (1u32, 1u32);
        let mut shown = 0usize;
        for line in &file.lines {
            let text = |prefix: char| -> SharedString {
                line.content
                    .strip_prefix(prefix)
                    .unwrap_or(&line.content)
                    // 等宽排版里制表符按 4 个空格显示
                    .replace('\t', "    ")
                    .into()
            };
            match line.kind {
                DiffLineKind::Header => {
                    if shown > 0 {
                        rows.push(Row::Hunk);
                    }
                    if let Some((o, n)) = hunk_start(&line.content) {
                        (old, new) = (o, n);
                    }
                    continue;
                }
                DiffLineKind::Context => {
                    rows.push(Row::Line {
                        kind: line.kind,
                        number: new,
                        text: text(' '),
                    });
                    old += 1;
                    new += 1;
                }
                DiffLineKind::Added => {
                    rows.push(Row::Line {
                        kind: line.kind,
                        number: new,
                        text: text('+'),
                    });
                    new += 1;
                }
                DiffLineKind::Deleted => {
                    rows.push(Row::Line {
                        kind: line.kind,
                        number: old,
                        text: text('-'),
                    });
                    old += 1;
                }
            }
            shown += 1;
        }

        if file.truncated {
            rows.push(Row::Note(if shown == 0 {
                "文件较大，未显示内容".into()
            } else {
                format!("内容较长，只显示了前 {shown} 行").into()
            }));
        } else if shown == 0 {
            rows.push(Row::Note("没有文本改动".into()));
        }
    }
    rows
}

/// 按路径把文件排成一棵树（摊平成行）。`filter` 非空时只留路径里包含它的文件，并展开所有目录。
fn build_tree(files: &[DiffFile], filter: &str, collapsed_dirs: &HashSet<String>) -> Vec<TreeRow> {
    let filter = filter.trim().to_lowercase();
    let is_collapsed = |dir: &str| filter.is_empty() && collapsed_dirs.contains(dir);

    let mut order: Vec<usize> = (0..files.len())
        .filter(|ix| filter.is_empty() || files[*ix].path.to_lowercase().contains(&filter))
        .collect();
    order.sort_by(|a, b| files[*a].path.cmp(&files[*b].path));

    let mut rows = Vec::new();
    // 上一个文件所在的目录链，用来判断哪些目录已经列过
    let mut chain: Vec<&str> = Vec::new();
    for ix in order {
        let mut parts: Vec<&str> = files[ix].path.split('/').collect();
        let name = parts.pop().unwrap_or_default();
        let common = chain
            .iter()
            .zip(&parts)
            .take_while(|(a, b)| a == b)
            .count();
        chain.truncate(common);
        let mut hidden = (0..common).any(|depth| is_collapsed(&parts[..=depth].join("/")));
        for depth in common..parts.len() {
            let dir_path = parts[..=depth].join("/");
            let collapsed = is_collapsed(&dir_path);
            if !hidden {
                rows.push(TreeRow::Dir {
                    path: dir_path,
                    name: parts[depth].to_string(),
                    depth,
                    collapsed,
                });
            }
            hidden |= collapsed;
            chain.push(parts[depth]);
        }
        if !hidden {
            rows.push(TreeRow::File {
                ix,
                name: name.to_string(),
                depth: parts.len(),
            });
        }
    }
    rows
}

/// 文件状态在树里显示的字母和颜色
fn status_badge(file: &DiffFile, cx: &App) -> (&'static str, Hsla) {
    if file.binary {
        return ("B", cx.theme().warning);
    }
    match file.status.as_str() {
        "added" | "untracked" => ("A", cx.theme().success),
        "deleted" => ("D", cx.theme().danger),
        "renamed" => ("R", cx.theme().info),
        _ => ("M", cx.theme().info),
    }
}

pub struct InspectorPane {
    session: Option<Session>,
    turns: Vec<Turn>,
    /// 打开着的标签页，按显示顺序
    tabs: Vec<Tab>,
    tab: Tab,
    /// 改动是相对什么来看的
    scope: DiffScope,
    files: Vec<DiffFile>,
    /// 正在向 daemon 要改动
    loading: bool,
    /// 上一次没能要到的原因
    failed: Option<SharedString>,
    /// 项目目录不是 Git 仓库，没有改动可看
    not_git: bool,
    /// 任务还没有检查点，「上一轮改动」无从比起
    no_checkpoint: bool,
    rows: Vec<Row>,
    /// 和 `rows` 一一对应：代码行属于哪个文件、是那个文件显示出来的第几行代码
    row_origin: Vec<Option<(usize, usize)>>,
    highlights: RefCell<HighlightCache>,
    list: ListState,
    /// 上次给列表补高度估算时列表的宽度，见 `restore_height_hints`
    hinted_width: Pixels,
    filter: Entity<InputState>,
    tree_open: bool,
    collapsed_files: HashSet<String>,
    collapsed_dirs: HashSet<String>,
    /// 在文件树里点中的文件
    selected_file: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<InspectorEvent> for InspectorPane {}

impl InspectorPane {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("筛选文件…").clean_on_escape());
        let sub = cx.subscribe(&filter, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            session: None,
            turns: Vec::new(),
            tabs: vec![Tab::Review],
            tab: Tab::Review,
            scope: DiffScope::Uncommitted,
            files: Vec::new(),
            loading: false,
            failed: None,
            not_git: false,
            no_checkpoint: false,
            rows: Vec::new(),
            row_origin: Vec::new(),
            highlights: RefCell::default(),
            // 只渲染看得见的行：一次改动可能有上万行
            list: ListState::new(0, ListAlignment::Top, px(600.)),
            hinted_width: px(0.),
            filter,
            tree_open: true,
            collapsed_files: HashSet::new(),
            collapsed_dirs: HashSet::new(),
            selected_file: None,
            _subscriptions: vec![sub],
        }
    }

    pub fn filter_focus(&self, cx: &App) -> FocusHandle {
        self.filter.read(cx).focus_handle(cx)
    }

    pub fn set_snapshot(
        &mut self,
        session: Option<Session>,
        turns: Vec<Turn>,
        cx: &mut Context<Self>,
    ) {
        self.loading = session.is_some();
        self.failed = None;
        self.session = session;
        self.turns = turns;
        // 换了任务，或者那一轮已经被回退掉了
        if matches!(&self.scope, DiffScope::Turn(id) if !self.turns.iter().any(|t| &t.id == id)) {
            self.scope = DiffScope::default();
        }
        self.files.clear();
        self.highlights.borrow_mut().files.clear();
        self.not_git = false;
        self.no_checkpoint = false;
        self.collapsed_files.clear();
        self.collapsed_dirs.clear();
        self.selected_file = None;
        self.rebuild_rows(false);
        cx.notify();
    }

    pub fn update_session(&mut self, session: Session, cx: &mut Context<Self>) {
        if self.session.as_ref().map(|s| &s.id) == Some(&session.id) {
            self.session = Some(session);
            cx.notify();
        }
    }

    pub fn apply_turns(&mut self, turns: Vec<Turn>, cx: &mut Context<Self>) {
        let Some(active_id) = self.session.as_ref().map(|s| &s.id) else {
            return;
        };
        let mut changed = false;
        for t in turns {
            if &t.session_id != active_id {
                continue;
            }
            if let Some(ex) = self.turns.iter_mut().find(|cur| cur.id == t.id) {
                *ex = t;
            } else {
                self.turns.push(t);
            }
            changed = true;
        }
        if changed {
            // 打断纠偏会插到排队的前面
            self.turns.sort_by_key(|turn| turn.created_at_ms);
            cx.notify();
        }
    }

    pub fn remove_turn(&mut self, turn_id: &TurnId, cx: &mut Context<Self>) {
        self.turns.retain(|turn| &turn.id != turn_id);
        cx.notify();
    }

    /// 现在选的比较范围；取改动时要带上它
    pub fn scope(&self) -> DiffScope {
        self.scope.clone()
    }

    fn scope_label(&self, scope: &DiffScope) -> String {
        match scope {
            DiffScope::Uncommitted => "未提交".into(),
            DiffScope::Branch => "分支改动".into(),
            DiffScope::LastTurn => "上一轮改动".into(),
            DiffScope::Turn(id) => match self.turns.iter().position(|t| &t.id == id) {
                Some(ix) => format!("第 {} 轮改动", ix + 1),
                None => "某一轮改动".into(),
            },
        }
    }

    /// 查看某一轮的改动
    pub fn review_turn(&mut self, turn_id: TurnId, cx: &mut Context<Self>) {
        self.open_tab(Tab::Review, cx);
        self.select_scope(DiffScope::Turn(turn_id), cx);
    }

    /// `scope` 是这份改动对应的比较范围；如果中途又换了范围，过时的结果直接丢掉
    pub fn set_diff(
        &mut self,
        files: Vec<DiffFile>,
        summary: String,
        scope: DiffScope,
        cx: &mut Context<Self>,
    ) {
        if scope != self.scope {
            return;
        }
        self.not_git = summary == DIFF_NOT_A_REPO;
        self.no_checkpoint = summary == DIFF_NO_CHECKPOINT;
        self.loading = false;
        self.failed = None;
        // 每次回到窗口都会重新取，多半没有变化：不用重新排一遍、重新着色
        if files == self.files {
            cx.notify();
            return;
        }
        self.files = files;
        self.highlights.borrow_mut().files.clear();
        if self
            .selected_file
            .as_ref()
            .is_some_and(|path| !self.files.iter().any(|f| &f.path == path))
        {
            self.selected_file = None;
        }
        // 任务每跑完一轮都会刷新一次，尽量停在原来看的位置
        self.rebuild_rows(true);
        cx.notify();
    }

    /// 没能要到改动。原来那份还在的话接着显示
    pub fn set_diff_failed(&mut self, reason: String, scope: DiffScope, cx: &mut Context<Self>) {
        if scope != self.scope {
            return;
        }
        self.loading = false;
        self.failed = Some(format!("没能读取改动：{reason}").into());
        cx.notify();
    }

    #[cfg(test)]
    pub fn diff_error(&self) -> Option<SharedString> {
        self.failed.clone()
    }

    fn rebuild_rows(&mut self, keep_scroll: bool) {
        let top = self.list.logical_scroll_top();
        self.rows = build_rows(&self.files, &self.collapsed_files);
        let mut current = (0, 0);
        self.row_origin = self
            .rows
            .iter()
            .map(|row| match row {
                Row::File(ix) => {
                    current = (*ix, 0);
                    None
                }
                Row::Line { .. } => {
                    current.1 += 1;
                    Some((current.0, current.1 - 1))
                }
                _ => None,
            })
            .collect();
        // 没画到的行先按一行代码的高度估算，滚动条从一开始就和总长度相称
        self.list
            .reset_with_uniform_height(self.rows.len(), LINE_HEIGHT);
        self.hinted_width = self.list.viewport_bounds().size.width;
        if keep_scroll && top.item_ix < self.rows.len() {
            self.list.scroll_to(top);
        }
    }

    /// 列表的宽度一变（包括第一次布局），gpui 会把还没画到的行的高度估算清掉，
    /// 滚动条就只按画过的那几屏来算。发现宽度变了就把估算补回去。
    fn restore_height_hints(&mut self) {
        let width = self.list.viewport_bounds().size.width;
        if width != self.hinted_width {
            self.hinted_width = width;
            let _ = self.list.clone().with_uniform_item_height(LINE_HEIGHT);
        }
    }

    /// 某个文件各行代码的着色；第一次用到时才算。认不出语言的文件没有着色。
    fn file_highlights(&self, file_ix: usize, cx: &App) -> Option<Rc<Vec<LineStyles>>> {
        let language = language_for(&self.files.get(file_ix)?.path)?;
        let cache = &mut *self.highlights.borrow_mut();
        if let Some(done) = cache.files.get(&file_ix) {
            return Some(done.clone());
        }
        // 这个文件显示出来的代码行：从它的标题往后，到下一个文件为止
        let start = self.rows.iter().position(|row| *row == Row::File(file_ix))? + 1;
        let lines: Vec<(DiffLineKind, SharedString)> = self.rows[start..]
            .iter()
            .take_while(|row| !matches!(row, Row::File(_)))
            .filter_map(|row| match row {
                Row::Line { kind, text, .. } => Some((*kind, text.clone())),
                _ => None,
            })
            .collect();
        let parser = cache
            .parsers
            .entry(language)
            .or_insert_with(|| SyntaxHighlighter::new(language));
        let styles = Rc::new(highlight_lines(
            parser,
            &lines,
            &cx.theme().highlight_theme,
        ));
        cache.files.insert(file_ix, styles.clone());
        Some(styles)
    }

    /// 着色用的颜色跟着主题走：深浅一换，之前算好的就作废
    fn sync_highlight_theme(&mut self, cx: &App) {
        let dark = cx.theme().mode.is_dark();
        let cache = self.highlights.get_mut();
        if cache.dark != dark {
            cache.dark = dark;
            cache.files.clear();
        }
    }

    fn select_scope(&mut self, scope: DiffScope, cx: &mut Context<Self>) {
        if scope == self.scope {
            return;
        }
        self.scope = scope;
        let Some(session_id) = self.session.as_ref().map(|s| s.id.clone()) else {
            cx.notify();
            return;
        };
        // 换了比较范围，原来那份改动不再作数：清空并重新取
        self.files.clear();
        self.highlights.get_mut().files.clear();
        self.not_git = false;
        self.no_checkpoint = false;
        self.selected_file = None;
        self.loading = true;
        self.failed = None;
        self.rebuild_rows(false);
        cx.emit(InspectorEvent::RefreshDiff(session_id));
        cx.notify();
    }

    fn open_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if !self.tabs.contains(&tab) {
            self.tabs.push(tab);
        }
        self.tab = tab;
        cx.notify();
    }

    fn close_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|open| *open == tab) else {
            return;
        };
        self.tabs.remove(ix);
        if self.tabs.is_empty() {
            // 没有标签页了就收起面板；下次打开时从「审阅」开始
            self.tabs.push(Tab::Review);
            self.tab = Tab::Review;
            cx.emit(InspectorEvent::Close);
        } else if self.tab == tab {
            self.tab = self.tabs[ix.min(self.tabs.len() - 1)];
        }
        cx.notify();
    }

    fn toggle_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.collapsed_files.remove(path) {
            self.collapsed_files.insert(path.to_string());
        }
        self.rebuild_rows(true);
        cx.notify();
    }

    fn toggle_dir(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.collapsed_dirs.remove(path) {
            self.collapsed_dirs.insert(path.to_string());
        }
        cx.notify();
    }

    /// 在文件树里点了一个文件：展开它并把改动内容滚到它那里
    fn reveal_file(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(file) = self.files.get(ix) else {
            return;
        };
        let path = file.path.clone();
        if self.collapsed_files.remove(&path) {
            self.rebuild_rows(false);
        }
        if let Some(row) = self.rows.iter().position(|row| *row == Row::File(ix)) {
            self.list.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        }
        self.selected_file = Some(path);
        cx.notify();
    }

    /// 一共加了、删了多少行。看不到改动时并不知道，不能说是 0
    fn totals(&self) -> Option<(usize, usize)> {
        let total = self.files.iter().fold((0, 0), |(add, del), f| (add + f.additions, del + f.deletions));
        (!self.not_git && !self.no_checkpoint).then_some(total)
    }

    fn render_stat(additions: usize, deletions: usize, cx: &App) -> impl IntoElement {
        h_flex()
            .flex_shrink_0()
            .gap_1p5()
            .text_xs()
            .child(
                div()
                    .text_color(cx.theme().success)
                    .child(format!("+{additions}")),
            )
            .child(
                div()
                    .text_color(cx.theme().danger)
                    .child(format!("-{deletions}")),
            )
    }

    /// 改动内容列表里的一行。列表按需调用，所以这里只读状态。
    fn render_row(&self, ix: usize, pane: WeakEntity<Self>, cx: &App) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        match self.rows.get(ix) {
            Some(Row::File(file_ix)) => {
                let file = &self.files[*file_ix];
                let path = file.path.clone();
                let collapsed = self.collapsed_files.contains(&file.path);
                h_flex()
                    .id(("review-file", *file_ix))
                    .w_full()
                    .h(px(34.))
                    .px_3()
                    .gap_2()
                    .items_center()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().muted.opacity(0.5))
                    .cursor_pointer()
                    .child(file_icon(&file.path, cx).small())
                    .child(
                        div()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .child(file.path.clone()),
                    )
                    .when(collapsed, |el| {
                        el.child(
                            Icon::new(IconName::ChevronRight)
                                .xsmall()
                                .text_color(muted_fg),
                        )
                    })
                    .child(div().flex_1())
                    .child(Self::render_stat(file.additions, file.deletions, cx))
                    .on_click(move |_, _, cx| {
                        let _ = pane.update(cx, |pane, cx| pane.toggle_file(&path, cx));
                    })
                    .into_any_element()
            }
            Some(Row::Line { kind, number, text }) => {
                let (bg, number_color) = match kind {
                    DiffLineKind::Added => (
                        cx.theme().success.opacity(0.14),
                        cx.theme().success.opacity(0.9),
                    ),
                    DiffLineKind::Deleted => (
                        cx.theme().danger.opacity(0.14),
                        cx.theme().danger.opacity(0.9),
                    ),
                    _ => (gpui_kit::transparent_black(), muted_fg),
                };
                let styles = self.row_origin[ix].and_then(|(file_ix, line_ix)| {
                    let file = self.file_highlights(file_ix, cx)?;
                    file.get(line_ix).filter(|line| !line.is_empty()).cloned()
                });
                let code = match styles {
                    Some(styles) => StyledText::new(text.clone())
                        .with_highlights(styles)
                        .into_any_element(),
                    None => text.clone().into_any_element(),
                };
                h_flex()
                    .w_full()
                    .items_start()
                    .bg(bg)
                    .font_family(mono)
                    .text_xs()
                    .line_height(LINE_HEIGHT)
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(GUTTER_WIDTH)
                            .pr_3()
                            .text_right()
                            .text_color(number_color)
                            .child(number.to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h(LINE_HEIGHT)
                            .pr_3()
                            .child(code),
                    )
                    .into_any_element()
            }
            Some(Row::Hunk) => h_flex()
                .w_full()
                .h(LINE_HEIGHT)
                .font_family(mono)
                .text_xs()
                .text_color(muted_fg)
                .child(
                    div()
                        .w(GUTTER_WIDTH)
                        .pr_3()
                        .text_right()
                        .child("⋯"),
                )
                .into_any_element(),
            Some(Row::Note(text)) => div()
                .w_full()
                .pl(GUTTER_WIDTH)
                .pr_3()
                .py_1p5()
                .text_xs()
                .text_color(muted_fg)
                .child(text.clone())
                .into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn render_tree_row(&self, row: &TreeRow, pane: WeakEntity<Self>, cx: &App) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let accent = cx.theme().accent;
        let indent = |depth: usize| px(8. + 14. * depth as f32);
        match row {
            TreeRow::Dir {
                path,
                name,
                depth,
                collapsed,
            } => {
                let path = path.clone();
                h_flex()
                    .id(SharedString::from(format!("tree-dir-{path}")))
                    .w_full()
                    .h(TREE_ROW_HEIGHT)
                    .pl(indent(*depth))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .rounded_md()
                    .text_sm()
                    .text_color(muted_fg)
                    .cursor_pointer()
                    .hover(|style| style.bg(accent))
                    .child(
                        Icon::new(if *collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .xsmall(),
                    )
                    .child(Icon::new(IconName::Folder).small())
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .on_click(move |_, _, cx| {
                        let _ = pane.update(cx, |pane, cx| pane.toggle_dir(&path, cx));
                    })
                    .into_any_element()
            }
            TreeRow::File { ix, name, depth } => {
                let ix = *ix;
                let file = &self.files[ix];
                let selected = self.selected_file.as_deref() == Some(file.path.as_str());
                let (letter, color) = status_badge(file, cx);
                h_flex()
                    .id(("tree-file", ix))
                    .w_full()
                    .h(TREE_ROW_HEIGHT)
                    // 多缩进一个箭头的宽度，文件名和同级目录名对齐
                    .pl(indent(*depth) + px(18.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(selected, |el| el.bg(accent))
                    .hover(|style| style.bg(accent))
                    .child(file_icon(&file.path, cx).small())
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .size(px(18.))
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .border_1()
                            .border_color(color.opacity(0.45))
                            .text_color(color)
                            .text_xs()
                            .child(letter),
                    )
                    .on_click(move |_, _, cx| {
                        let _ = pane.update(cx, |pane, cx| pane.reveal_file(ix, cx));
                    })
                    .into_any_element()
            }
        }
    }

    fn render_review(&self, session: &Session, cx: &mut Context<Self>) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let pane = cx.entity().downgrade();

        let summary = h_flex()
            .flex_shrink_0()
            .h(px(40.))
            .px_3()
            .gap_3()
            .items_center()
            .child(
                Button::new("diff-scope")
                    .ghost()
                    .small()
                    .compact()
                    .label(self.scope_label(&self.scope))
                    .dropdown_caret(true)
                    .text_color(muted_fg)
                    .dropdown_menu({
                        let pane = pane.clone();
                        // 从对话里点「审阅」来看某一轮时，菜单里多出这一项
                        let choices: Vec<_> = SCOPES
                            .into_iter()
                            .chain(matches!(self.scope, DiffScope::Turn(_)).then(|| self.scope()))
                            .map(|scope| (self.scope_label(&scope), scope == self.scope, scope))
                            .collect();
                        move |menu, _, _| {
                            choices.iter().fold(menu, |menu, (label, current, scope)| {
                                let (pane, scope) = (pane.clone(), scope.clone());
                                menu.item(
                                    PopupMenuItem::new(label.clone())
                                        .checked(*current)
                                        .on_click(move |_, _, cx| {
                                            let _ = pane.update(cx, |pane, cx| {
                                                pane.select_scope(scope.clone(), cx)
                                            });
                                        }),
                                )
                            })
                        }
                    }),
            )
            .children(self.totals().map(|(additions, deletions)| Self::render_stat(additions, deletions, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .map(|el| match &self.failed {
                        _ if self.loading => el.text_color(muted_fg).child("读取中…"),
                        // 没有原来那份可看时，原因写在下面的正中间
                        Some(reason) if !self.files.is_empty() => {
                            el.text_color(cx.theme().danger).child(reason.clone())
                        }
                        _ => el,
                    }),
            )
            .child(
                Button::new("refresh-diff")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(Lucide::RefreshCw).text_color(muted_fg))
                    .tooltip("刷新改动")
                    .on_click(cx.listener({
                        let sid = session.id.clone();
                        move |this, _, _, cx| {
                            this.loading = true;
                            cx.emit(InspectorEvent::RefreshDiff(sid.clone()));
                            cx.notify();
                        }
                    })),
            );

        let empty: Option<SharedString> = if self.not_git {
            Some("工作目录不是 Git 仓库，无法显示改动".into())
        } else if self.no_checkpoint {
            Some(SharedString::from(match &self.scope {
                DiffScope::Turn(_) => "这一轮的快照已经不在了，看不到当时的改动",
                _ => "这个任务还没有检查点，跑完一轮之后再来看",
            }))
        } else if self.files.is_empty() && self.loading {
            Some("正在读取改动…".into())
        } else if let Some(reason) = self.failed.clone().filter(|_| self.files.is_empty()) {
            Some(reason)
        } else if self.files.is_empty() {
            Some(SharedString::from(match &self.scope {
                DiffScope::Uncommitted => "没有未提交的改动",
                DiffScope::Branch => "这个分支相对主分支没有改动",
                DiffScope::LastTurn => "上一轮开始之后没有改动文件",
                DiffScope::Turn(_) => "这一轮没有改动文件",
            }))
        } else {
            None
        };
        if let Some(text) = empty {
            return v_flex()
                .flex_1()
                .min_h_0()
                .child(summary)
                .child(
                    div()
                        .px_3()
                        .pt_6()
                        .text_sm()
                        .text_center()
                        .text_color(muted_fg)
                        .child(text),
                )
                .into_any_element();
        }

        let diff = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                list(self.list.clone(), {
                    let pane = pane.clone();
                    move |ix, _, cx| match pane.upgrade() {
                        Some(view) => view.read(cx).render_row(ix, pane.clone(), cx),
                        None => div().into_any_element(),
                    }
                })
                .size_full(),
            )
            .vertical_scrollbar(&self.list);

        let tree_rows = Rc::new(build_tree(
            &self.files,
            &self.filter.read(cx).value(),
            &self.collapsed_dirs,
        ));
        let tree = v_flex()
            .w(TREE_WIDTH)
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(border)
            .child(
                div().p_2().child(
                    Input::new(&self.filter)
                        .small()
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).small().text_color(muted_fg)),
                ),
            )
            .child(if tree_rows.is_empty() {
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("没有匹配的文件")
                    .into_any_element()
            } else {
                uniform_list("review-tree", tree_rows.len(), {
                    let rows = tree_rows.clone();
                    move |range, _, cx| {
                        let Some(view) = pane.upgrade() else {
                            return Vec::new();
                        };
                        let view = view.read(cx);
                        range
                            .map(|ix| view.render_tree_row(&rows[ix], pane.clone(), cx))
                            .collect()
                    }
                })
                .flex_1()
                .min_h_0()
                .px_1p5()
                .into_any_element()
            });

        v_flex()
            .flex_1()
            .min_h_0()
            .child(summary)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_start()
                    .border_t_1()
                    .border_color(border)
                    .child(diff)
                    .when(self.tree_open, |el| el.child(tree)),
            )
            .into_any_element()
    }

    fn render_details(&self, session: &Session, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let resume = session
            .provider_session_id
            .as_ref()
            .map(|id| match session.provider_id {
                ProviderId::ClaudeCode => format!("claude -r {id}"),
                ProviderId::Codex => format!("codex exec resume {id}"),
                _ => id.clone(),
            });
        // 项目的文件夹是用户自己选的，不用再说一遍；这两种是应用建的，要告诉用户在哪里
        let folder = match (&session.worktree_path, &session.project_id) {
            (Some(_), _) => Some(session.workdir("")),
            (None, None) => DesktopSettings::data_dir(cx).map(|dir| session.own_folder(&dir)),
            (None, Some(_)) => None,
        };
        let heading = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted_fg)
                .child(text)
        };
        let value = |text: String| {
            div()
                .p_2()
                .rounded_md()
                .bg(muted)
                .font_family(mono.clone())
                .text_xs()
                .child(text)
        };

        div()
            .id("details-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(heading("工作目录"))
                            .when_some(folder.clone(), |el, folder| {
                                el.child(
                                    Button::new("open-workdir")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::FolderOpen)
                                        .tooltip("打开这个文件夹")
                                        .on_click(move |_, _, cx| cx.open_with_system(&folder)),
                                )
                            }),
                    )
                    .child(value(match &folder {
                        Some(folder) => folder.to_string_lossy().into_owned(),
                        None => "直接在项目目录里工作（没有使用独立 Worktree）".into(),
                    }))
                    .when_some(resume, |el, command| {
                        el.child(div().pt_2().child(heading("在终端里接着这个任务")))
                            .child(value(command))
                    })
                    .child(div().pt_2().child(heading("检查点")))
                    .when(self.turns.is_empty(), |el| {
                        el.child(div().text_xs().text_color(muted_fg).child("还没有检查点"))
                    })
                    .children(self.turns.iter().enumerate().map(|(idx, t)| {
                        let sid = t.session_id.clone();
                        let tid = t.id.clone();
                        h_flex()
                            .px_2()
                            .py_1p5()
                            .gap_2()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .truncate()
                                    .child(format!("#{} {}", idx + 1, t.user_prompt)),
                            )
                            .child(
                                Button::new(SharedString::from(format!("cp-{}", t.id.as_str())))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Undo2)
                                    .tooltip("回退到这一轮之前")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(InspectorEvent::RewindToTurn {
                                            session_id: sid.clone(),
                                            turn_id: tid.clone(),
                                        });
                                    })),
                            )
                    })),
            )
            .into_any_element()
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let pane = cx.entity().downgrade();
        let tab = |tab: Tab, cx: &mut Context<Self>| {
            let active = self.tab == tab;
            h_flex()
                .id(tab.label())
                .group("panel-tab")
                .h(px(30.))
                .pl_2p5()
                .pr_1()
                .gap_1p5()
                .items_center()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .text_color(if active { foreground } else { muted_fg })
                .when(active, |el| el.bg(muted))
                .hover(|style| style.bg(muted))
                .child(tab.icon().small())
                .child(tab.label())
                .child(
                    div()
                        .id(SharedString::from(format!("close-{}", tab.label())))
                        .ml_1()
                        .size(px(18.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .text_color(muted_fg)
                        .hover(|style| style.bg(cx.theme().border).text_color(foreground))
                        .child(Icon::new(IconName::Close).xsmall())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // 关闭按钮在标签里面：不要让这次点击再去激活标签
                            cx.stop_propagation();
                            this.close_tab(tab, cx);
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.tabs.contains(&tab) {
                        this.tab = tab;
                        cx.notify();
                    }
                }))
        };
        let tabs: Vec<_> = self.tabs.iter().map(|open| tab(*open, cx)).collect();
        h_flex()
            .flex_shrink_0()
            .h(px(44.))
            .px_2()
            .gap_1()
            .items_center()
            .children(tabs)
            .child(div().flex_1())
            .child(
                Button::new("add-tab")
                    .ghost()
                    .small()
                    .icon(Icon::new(IconName::Plus).text_color(muted_fg))
                    .tooltip("打开标签页")
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        Tab::ALL.into_iter().fold(menu, |menu, tab| {
                            let pane = pane.clone();
                            menu.item(PopupMenuItem::new(tab.label()).icon(tab.icon()).on_click(
                                move |_, _, cx| {
                                    let _ = pane.update(cx, |pane, cx| pane.open_tab(tab, cx));
                                },
                            ))
                        })
                    }),
            )
            .when(self.tab == Tab::Review, |el| {
                el.child(
                    Button::new("toggle-file-tree")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::PanelRight).text_color(muted_fg))
                        .tooltip(if self.tree_open {
                            "隐藏文件列表"
                        } else {
                            "显示文件列表"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tree_open = !this.tree_open;
                            cx.notify();
                        })),
                )
            })
    }
}

impl Render for InspectorPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.restore_height_hints();
        self.sync_highlight_theme(cx);
        let body = match (&self.session, self.tab) {
            (Some(session), Tab::Review) => self.render_review(session, cx),
            (Some(session), Tab::Details) => self.render_details(session, cx),
            (None, _) => div()
                .p_3()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("选择任务后可在这里查看改动")
                .into_any_element(),
        };

        v_flex()
            // 宽度由工作区按窗口大小决定
            .size_full()
            .border_l_1()
            .border_color(cx.theme().border)
            .bg(crate::settings::panel_bg(cx.theme().background, 0.88, cx))
            .child(self.render_tabs(cx))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use agent_protocol::DiffLine;
    use gpui_kit::test::TestWindowExt as _;

    use super::*;
    // `super::*` 会带入 gpui 的同名 `test` 宏并遮蔽内建的 #[test]，这里显式取回内建版本
    use core::prelude::v1::test;

    fn file(path: &str, lines: &[(DiffLineKind, &str)]) -> DiffFile {
        DiffFile {
            path: path.into(),
            status: "modified".into(),
            additions: 0,
            deletions: 0,
            lines: lines
                .iter()
                .map(|(kind, content)| DiffLine {
                    kind: *kind,
                    content: (*content).into(),
                })
                .collect(),
            binary: false,
            truncated: false,
        }
    }

    fn numbered(rows: &[Row]) -> Vec<(DiffLineKind, u32, String)> {
        rows.iter()
            .filter_map(|row| match row {
                Row::Line { kind, number, text } => Some((*kind, *number, text.to_string())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn lines_are_numbered_from_their_hunk_headers() {
        use DiffLineKind::*;
        let files = [file(
            "src/a.rs",
            &[
                (Header, "@@ -10,4 +10,5 @@ fn a()"),
                (Context, " keep"),
                (Deleted, "-old"),
                (Added, "+new"),
                (Added, "+\tmore"),
                (Context, " tail"),
                (Header, "@@ -40 +41,2 @@"),
                (Context, " far"),
                (Added, "+end"),
            ],
        )];
        let rows = build_rows(&files, &HashSet::new());
        assert_eq!(rows[0], Row::File(0));
        assert_eq!(
            numbered(&rows),
            [
                (Context, 10, "keep".to_string()),
                // 删除的行用旧文件的行号，新增的用新文件的
                (Deleted, 11, "old".to_string()),
                (Added, 11, "new".to_string()),
                (Added, 12, "    more".to_string()),
                (Context, 13, "tail".to_string()),
                (Context, 41, "far".to_string()),
                (Added, 42, "end".to_string()),
            ]
        );
        // 两段改动之间有分隔，第一段前面没有
        assert_eq!(rows.iter().filter(|r| **r == Row::Hunk).count(), 1);
        assert_eq!(hunk_start("@@ -1 +1 @@"), Some((1, 1)));
        assert_eq!(hunk_start("not a header"), None);
    }

    #[test]
    fn files_without_text_get_an_explanation_and_collapsed_ones_only_a_header() {
        use DiffLineKind::*;
        let mut binary = file("logo.png", &[]);
        binary.binary = true;
        let mut huge = file("dump.sql", &[]);
        huge.truncated = true;
        let mut long = file("long.txt", &[(Added, "+a"), (Added, "+b")]);
        long.truncated = true;
        let files = [
            binary,
            huge,
            long,
            file("empty.txt", &[]),
            file("hidden.rs", &[(Added, "+x")]),
        ];
        let collapsed = HashSet::from(["hidden.rs".to_string()]);
        let rows = build_rows(&files, &collapsed);
        assert_eq!(
            rows,
            [
                Row::File(0),
                Row::Note("二进制文件，无法显示内容".into()),
                Row::File(1),
                Row::Note("文件较大，未显示内容".into()),
                Row::File(2),
                // 未跟踪的新文件没有 @@ 头，从第 1 行数起
                Row::Line { kind: Added, number: 1, text: "a".into() },
                Row::Line { kind: Added, number: 2, text: "b".into() },
                Row::Note("内容较长，只显示了前 2 行".into()),
                Row::File(3),
                Row::Note("没有文本改动".into()),
                Row::File(4),
            ]
        );
    }

    #[gpui_kit::test]
    fn picking_a_file_in_the_tree_reveals_it_and_refreshes_keep_what_is_folded(
        cx: &mut TestAppContext,
    ) {
        use DiffLineKind::*;
        cx.update(gpui_kit::init);
        let window = cx.add_window(InspectorPane::new);
        let pane = window.root(cx).unwrap();
        let files = vec![
            file("a.rs", &[(Added, "+one"), (Added, "+two")]),
            file("b.rs", &[(Added, "+three")]),
        ];
        let headers = |pane: &InspectorPane| -> Vec<usize> {
            (0..pane.rows.len())
                .filter(|ix| matches!(pane.rows[*ix], Row::File(_)))
                .collect()
        };

        pane.update(cx, |pane, cx| {
            pane.set_diff(files.clone(), "2 files".into(), DiffScope::Uncommitted, cx);
            assert_eq!(headers(pane), [0, 3]);

            // 折叠第一个文件：只剩它的标题，后面的文件顶上来
            pane.toggle_file("a.rs", cx);
            assert_eq!(headers(pane), [0, 1]);

            // 任务跑完后会重新取一次改动，折叠状态要保留
            pane.set_diff(files.clone(), "2 files".into(), DiffScope::Uncommitted, cx);
            assert_eq!(headers(pane), [0, 1]);

            // 在文件树里点它：展开、选中，并滚到它的标题
            pane.reveal_file(0, cx);
            assert_eq!(headers(pane), [0, 3]);
            assert_eq!(pane.selected_file.as_deref(), Some("a.rs"));
            assert_eq!(pane.list.logical_scroll_top().item_ix, 0);
            pane.reveal_file(1, cx);
            assert_eq!(pane.list.logical_scroll_top().item_ix, 3);

            // 选中的文件不再有改动时，选中状态一并清掉
            pane.set_diff(files[..1].to_vec(), "1 files".into(), DiffScope::Uncommitted, cx);
            assert_eq!(pane.selected_file, None);

            pane.set_diff(Vec::new(), "0 files".into(), DiffScope::Uncommitted, cx);
            assert_eq!(pane.totals(), Some((0, 0)));
            pane.set_diff(Vec::new(), DIFF_NOT_A_REPO.into(), DiffScope::Uncommitted, cx);
            assert!(pane.not_git && pane.rows.is_empty());
            assert_eq!(pane.totals(), None);
        });
    }

    #[test]
    fn code_is_coloured_per_side_so_removed_and_added_lines_both_parse() {
        use DiffLineKind::*;
        let lines: Vec<(DiffLineKind, SharedString)> = [
            (Context, "fn greet() {"),
            (Deleted, "    let name = \"old\";"),
            (Added, "    let count = 42; // new"),
            (Context, "}"),
        ]
        .into_iter()
        .map(|(kind, text)| (kind, text.into()))
        .collect();
        let theme = HighlightTheme::default_light();
        let mut parser = SyntaxHighlighter::new("rust");
        let styles = highlight_lines(&mut parser, &lines, &theme);
        assert_eq!(styles.len(), lines.len());

        // 某一行里盖住这段文字的样式
        let style_of = |line: usize, needle: &str| {
            let at = lines[line].1.find(needle).unwrap();
            styles[line]
                .iter()
                .find(|(range, _)| range.start <= at && at + needle.len() <= range.end)
                .map(|(_, style)| *style)
                .unwrap_or_else(|| panic!("{needle:?} is not coloured: {:?}", styles[line]))
        };
        let keyword = style_of(0, "fn");
        // 删除的行（只在旧版本里）和新增的行（只在新版本里）都有着色
        let string = style_of(1, "\"old\"");
        let number = style_of(2, "42");
        let comment = style_of(2, "// new");
        assert_eq!(style_of(1, "let"), keyword);
        assert_eq!(style_of(2, "let"), keyword);
        assert!(string != keyword && comment != keyword && number != string && comment != string);

        // 每一行的范围都落在这一行以内，按顺序且互不重叠
        for (line, ranges) in styles.iter().enumerate() {
            let mut end = 0;
            for (range, _) in ranges {
                assert!(range.start >= end && range.end <= lines[line].1.len(), "{ranges:?}");
                end = range.end;
            }
        }

        // 换一段文字再用同一个解析器，结果不受上一次影响
        let other: Vec<(DiffLineKind, SharedString)> = vec![(Added, "// just a comment".into())];
        let styles = highlight_lines(&mut parser, &other, &theme);
        assert_eq!(styles[0], vec![(0..17, comment)]);
    }

    fn session() -> Session {
        Session {
            id: SessionId::new(),
            project_id: Some(agent_protocol::ProjectId::new()),
            title: "任务".into(),
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            worktree_path: None,
            worktree_subdir: None,
            provider_session_id: None,
            status: agent_protocol::SessionStatus::Idle,
            created_at_ms: 0,
            updated_at_ms: 0,
            context_usage: None,
            background: Vec::new(),
            queue_held: false,
        }
    }

    #[gpui_kit::test]
    fn details_lead_to_a_folder_the_user_did_not_choose(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(DesktopSettings::load(std::path::Path::new("/data")));
        });
        let window = cx.add_window(InspectorPane::new);
        let pane = window.root(cx).unwrap();
        let leads = |cx: &mut TestAppContext, session: Session| {
            pane.update(cx, |pane, cx| {
                pane.set_snapshot(Some(session), Vec::new(), cx);
                pane.open_tab(Tab::Details, cx);
            });
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.try_find("open-workdir").is_some()
            })
            .unwrap()
        };
        assert!(!leads(cx, session()));
        assert!(leads(cx, Session { worktree_path: Some("/data/worktrees/1".into()), ..session() }));
        assert!(leads(cx, Session { project_id: None, ..session() }));
    }

    #[gpui_kit::test]
    fn tabs_close_and_reopen_and_the_scope_picker_refetches(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(InspectorPane::new);
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &InspectorEvent, _| {
                events.borrow_mut().push(format!("{ev:?}"))
            })
            .detach();
        });
        let session = session();
        let refresh = format!("RefreshDiff({:?})", session.id);
        let files = vec![file("a.rs", &[(DiffLineKind::Added, "+one")])];

        pane.update(cx, |pane, cx| {
            // 一开始只有「审阅」；用 + 打开「详情」，再点一次只是切过去
            assert_eq!((pane.tabs.clone(), pane.tab), (vec![Tab::Review], Tab::Review));
            pane.open_tab(Tab::Details, cx);
            pane.open_tab(Tab::Review, cx);
            pane.open_tab(Tab::Details, cx);
            assert_eq!(pane.tabs, [Tab::Review, Tab::Details]);
            assert_eq!(pane.tab, Tab::Details);

            // 关掉正在看的标签页，切到剩下的那个；关掉不在看的，不影响当前页
            pane.close_tab(Tab::Details, cx);
            assert_eq!((pane.tabs.clone(), pane.tab), (vec![Tab::Review], Tab::Review));
            pane.open_tab(Tab::Details, cx);
            pane.close_tab(Tab::Review, cx);
            assert_eq!((pane.tabs.clone(), pane.tab), (vec![Tab::Details], Tab::Details));

            pane.set_snapshot(Some(session.clone()), Vec::new(), cx);
            pane.set_diff(files.clone(), "1 files".into(), DiffScope::Uncommitted, cx);
            assert_eq!(pane.rows.len(), 2);

            // 换比较范围：旧的改动清掉，等新的
            pane.select_scope(DiffScope::LastTurn, cx);
            assert!(pane.rows.is_empty() && pane.loading);
            assert_eq!(pane.scope(), DiffScope::LastTurn);
            // 这时才回来的「未提交」结果已经过时，不能显示出来
            pane.set_diff(files.clone(), "1 files".into(), DiffScope::Uncommitted, cx);
            assert!(pane.rows.is_empty() && pane.loading);
            pane.set_diff(Vec::new(), DIFF_NO_CHECKPOINT.into(), DiffScope::LastTurn, cx);
            assert!(pane.no_checkpoint && !pane.loading);
            // 选回原来那项不会重复取
            pane.select_scope(DiffScope::LastTurn, cx);
        });
        assert_eq!(*events.borrow(), [refresh.clone()]);

        // 最后一个标签页也关掉：通知收起面板，下次打开从「审阅」开始
        pane.update(cx, |pane, cx| pane.close_tab(Tab::Details, cx));
        assert_eq!(*events.borrow(), [refresh, "Close".to_string()]);
        pane.read_with(cx, |pane, _| {
            assert_eq!((pane.tabs.clone(), pane.tab), (vec![Tab::Review], Tab::Review));
        });
    }

    #[test]
    fn tree_groups_files_by_directory_and_honours_collapse_and_filter() {
        let files: Vec<DiffFile> = [
            "crates/daemon/src/adapters/claude.rs",
            "Cargo.toml",
            "crates/daemon/src/adapters.rs",
            "crates/client/Cargo.toml",
            ".gitignore",
        ]
        .iter()
        .map(|path| file(path, &[]))
        .collect();
        let describe = |rows: &[TreeRow]| -> Vec<String> {
            rows.iter()
                .map(|row| match row {
                    TreeRow::Dir { name, depth, collapsed, .. } => {
                        format!("{}{name}/{}", "  ".repeat(*depth), if *collapsed { " …" } else { "" })
                    }
                    TreeRow::File { name, depth, .. } => format!("{}{name}", "  ".repeat(*depth)),
                })
                .collect()
        };

        let none = HashSet::new();
        assert_eq!(
            describe(&build_tree(&files, "", &none)),
            [
                ".gitignore",
                "Cargo.toml",
                "crates/",
                "  client/",
                "    Cargo.toml",
                "  daemon/",
                "    src/",
                "      adapters.rs",
                "      adapters/",
                "        claude.rs",
            ]
        );

        // 折叠一个目录：它自己还在，里面的全部收起
        let collapsed = HashSet::from(["crates/daemon".to_string()]);
        assert_eq!(
            describe(&build_tree(&files, "", &collapsed)),
            [
                ".gitignore",
                "Cargo.toml",
                "crates/",
                "  client/",
                "    Cargo.toml",
                "  daemon/ …",
            ]
        );

        // 筛选：只留匹配的文件及其所在目录，并无视折叠
        assert_eq!(
            describe(&build_tree(&files, " CLAUDE ", &collapsed)),
            ["crates/", "  daemon/", "    src/", "      adapters/", "        claude.rs"]
        );
        assert!(build_tree(&files, "nothing-like-this", &none).is_empty());
        // 行里记的下标指回原来的文件
        let rows = build_tree(&files, "gitignore", &none);
        assert_eq!(rows, [TreeRow::File { ix: 4, name: ".gitignore".into(), depth: 0 }]);
    }
}
