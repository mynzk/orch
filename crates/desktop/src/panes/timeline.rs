mod activity;
mod ask;
mod command_menu;
mod context_meter;
mod drafts;
mod offscreen;
mod plan;
mod question_rail;
mod transcript;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use agent_protocol::{
    ApprovalDecision, ApprovalId, ApprovalReply, DeltaField, DiffLineKind, ItemId, ModelInfo, Project, ProjectId, ProviderId,
    ProviderInfo, Session, SessionId, SessionStatus, SubmitMode, TimelineItem,
    TimelineItemPayload, ToolStatus, Turn, TurnChanges, TurnId, TurnStatus,
};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    searchable_list::{SearchableGroup, SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex, ActiveTheme as _, Icon, IconName, Sizable as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

pub use self::command_menu::CommandTarget;
use self::activity::EditDiff;
use self::ask::AnswerForm;
use self::command_menu::CommandMenu;
use self::drafts::{Draft, Saving};
use self::offscreen::{Drawn, Parsed, Pressed};
use self::plan::PlanForm;
use self::transcript::{format_duration, now_ms, Segment};
use crate::bridge::CoalescedDelta;
use crate::panes::model_picker::{ModelEntry, ModelKey, ModelPicker, ModelPickerEvent, NO_AGENT};
use crate::panes::project_picker::{ProjectChoice, ProjectPicker, ProjectPickerEvent, NO_PROJECT};

/// 对话内容与输入框所在居中栏的最大宽度
const COLUMN_WIDTH: Pixels = px(720.);
/// 居中栏左右的内边距
const COLUMN_PADDING: Pixels = px(24.);
/// 输入卡片下方的小选项有多高
const CHIP_HEIGHT: Pixels = px(26.);

/// 下拉菜单里的一行：主标题 + 可选的「默认」之类的标记 + 一行说明
#[derive(Debug, Clone)]
struct Choice<V> {
    value: V,
    title: SharedString,
    subtitle: SharedString,
    badge: Option<SharedString>,
}

impl<V: Clone + PartialEq + 'static> SearchableListItem for Choice<V> {
    type Value = V;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let muted_fg = cx.theme().muted_foreground;
        v_flex()
            .min_w_0()
            .py_0p5()
            // 菜单把每行包在一个按内容收缩的容器里，标题短时占不满整行，标记就靠不到右边。
            // 用一个没有高度的宽元素把它撑满；超出菜单的部分会自动收回
            .when(self.badge.is_some(), |el| el.child(div().h_0().w(px(2000.))))
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().flex_1().min_w_0().truncate().child(self.title.clone()))
                    // 标记靠右对齐，紧挨着选中项的勾
                    .when_some(self.badge.clone(), |el, badge| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(cx.theme().border)
                                // 不让边框把这一行撑得比别的行高
                                .line_height(relative(1.2))
                                .text_xs()
                                .text_color(muted_fg)
                                .child(badge),
                        )
                    }),
            )
            .when(!self.subtitle.is_empty(), |el| {
                el.child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(self.subtitle.clone()),
                )
            })
    }

    fn value(&self) -> &V {
        &self.value
    }
}

type EffortSelect = SelectState<SearchableVec<SearchableGroup<Choice<String>>>>;
type AccessSelect = SelectState<Vec<Choice<String>>>;

/// 推理强度 id 的显示名。各 CLI 只给 id，这里只做排版，不限定有哪些档位。
fn effort_label(id: &str) -> String {
    match id {
        "xhigh" => "Extra High".into(),
        "xlow" => "Extra Low".into(),
        _ => {
            let mut chars = id.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

/// 任务里存的模型 id 对应到 Agent 报告的哪个模型。
/// 没指定模型（空或 "default"）而 Agent 又没有同名项时，对应它标为默认的那个。
fn resolve_model<'a>(provider: &'a ProviderInfo, model: &str) -> Option<&'a ModelInfo> {
    if let Some(exact) = provider.models.iter().find(|m| m.id == model) {
        return Some(exact);
    }
    if model.is_empty() || model == "default" {
        return provider
            .models
            .iter()
            .find(|m| m.is_default)
            .or(provider.models.first());
    }
    None
}

fn effort_supported(model: Option<&ModelInfo>, effort: &str) -> bool {
    model.is_some_and(|m| m.reasoning_efforts.iter().any(|e| e.id == effort))
}

/// 下拉里应该显示为选中的强度：任务指定了且模型支持就用它，否则是模型自己的默认档；
/// 空串表示「不指定」。
fn effective_effort(model: Option<&ModelInfo>, stored: &str) -> String {
    if effort_supported(model, stored) {
        return stored.to_string();
    }
    model
        .and_then(|m| m.default_reasoning_effort.clone())
        .unwrap_or_default()
}

/// 某个模型的推理强度菜单。模型不支持调节时返回空，界面上整个控件隐藏。
fn effort_choices(model: Option<&ModelInfo>) -> Vec<Choice<String>> {
    let Some(model) = model.filter(|m| !m.reasoning_efforts.is_empty()) else {
        return Vec::new();
    };
    let mut choices = Vec::with_capacity(model.reasoning_efforts.len() + 1);
    // Agent 没说默认是哪一档时，提供一个「不指定」的选项，而不是替它猜
    if model.default_reasoning_effort.is_none() {
        choices.push(Choice {
            value: String::new(),
            title: "默认".into(),
            // 不带说明：列表各行等高，只有这一行有副标题会把其他档位都撑成两行高
            subtitle: SharedString::default(),
            badge: None,
        });
    }
    choices.extend(model.reasoning_efforts.iter().map(|effort| Choice {
        value: effort.id.clone(),
        title: effort_label(&effort.id).into(),
        subtitle: effort.description.clone().into(),
        badge: (model.default_reasoning_effort.as_deref() == Some(effort.id.as_str()))
            .then(|| "默认".into()),
    }));
    choices
}

fn model_entry(provider: &ProviderInfo, model: &ModelInfo) -> ModelEntry {
    ModelEntry {
        key: ModelKey {
            provider: provider.id.clone(),
            model: model.id.clone(),
        },
        name: model.display_name.clone().into(),
        provider_name: provider.display_name.clone().into(),
        description: model.description.clone().into(),
    }
}

/// 居中的内容栏：对话消息和输入框共用，保证左右对齐
fn column() -> Div {
    v_flex().w_full().max_w(COLUMN_WIDTH).mx_auto().px(COLUMN_PADDING)
}

/// 可以把图片拖进来的区域
const DROP_AREA: &str = "drop-area";

/// 单张图片的原始字节上限：base64 之后仍低于模型 API 的 5MB 单图限制
const MAX_IMAGE_BYTES: usize = 3_500_000;
/// 超限图片重新编码时的最长边
const MAX_IMAGE_EDGE: u32 = 2000;

/// 粘贴或拖进来的一张待保存图片
enum PastedImage {
    /// 剪贴板里的图片数据；`ext` 为 None 表示该格式需先转码
    Clipboard {
        bytes: Vec<u8>,
        ext: Option<&'static str>,
    },
    /// 在访达等处复制、或者从那里拖进来的图片文件
    File(PathBuf),
}

/// 模型可直接接收的图片格式返回其规范扩展名，其余格式需转码为 PNG
fn passthrough_ext(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpg"),
        "gif" => Some("gif"),
        "webp" => Some("webp"),
        _ => None,
    }
}

fn is_image_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        passthrough_ext(ext).is_some()
            || matches!(ext.to_ascii_lowercase().as_str(), "bmp" | "tif" | "tiff")
    })
}

/// 复制或拖进来的文件里的图片
fn image_files(files: &ExternalPaths) -> impl Iterator<Item = PastedImage> + '_ {
    files.paths().iter().filter(|path| is_image_path(path)).cloned().map(PastedImage::File)
}

/// 把一段增量接到 `text` 后面。整段内容可能是在输出途中取到的，已经包含了这段增量的一部分或全部，
/// 那一部分不再重复接上
fn append_delta(text: &mut String, delta: &CoalescedDelta) {
    let seen = delta.offset.map_or(0, |offset| text.len().saturating_sub(offset));
    text.push_str(delta.delta.get(seen..).unwrap_or_default());
}

/// 把粘贴的图片写入附件目录，返回落盘路径
fn store_image(dir: &Path, image: PastedImage) -> anyhow::Result<PathBuf> {
    let (bytes, ext) = match image {
        PastedImage::Clipboard { bytes, ext } => (bytes, ext),
        PastedImage::File(path) => {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(passthrough_ext);
            (std::fs::read(&path)?, ext)
        }
    };
    let (bytes, ext) = match ext {
        Some(ext) if bytes.len() <= MAX_IMAGE_BYTES => (bytes, ext),
        _ => reencode_image(&bytes)?,
    };
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4()));
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// 转码不受支持的格式，并把过大的图片压到 API 限制以内
fn reencode_image(bytes: &[u8]) -> anyhow::Result<(Vec<u8>, &'static str)> {
    let mut img = image::load_from_memory(bytes)?;
    if img.width().max(img.height()) > MAX_IMAGE_EDGE {
        img = img.resize(
            MAX_IMAGE_EDGE,
            MAX_IMAGE_EDGE,
            image::imageops::FilterType::Triangle,
        );
    }
    let mut png = Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)?;
    if png.get_ref().len() <= MAX_IMAGE_BYTES {
        return Ok((png.into_inner(), "png"));
    }
    let mut jpeg = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img.to_rgb8()).write_to(&mut jpeg, image::ImageFormat::Jpeg)?;
    Ok((jpeg.into_inner(), "jpg"))
}

fn thumbnail(path: &Path, edge: f32, border: Hsla) -> Img {
    img(path.to_path_buf())
        .size(px(edge))
        .rounded_md()
        .border_1()
        .border_color(border)
        .object_fit(ObjectFit::Cover)
}

/// 发出的一条消息
#[derive(Debug, Clone)]
pub struct Message {
    pub prompt: String,
    pub attachments: Vec<String>,
    pub sent_at: Instant,
}

/// 没能发出去的一条消息，留在输入框上方等用户处理
pub struct Unsent {
    /// 发给哪个任务的；None 表示来自「新建任务」页
    pub target: Option<SessionId>,
    pub message: Message,
    pub reason: SharedString,
}

#[derive(Debug, Clone)]
pub enum TimelineEvent {
    SubmitTurn {
        session_id: SessionId,
        prompt: String,
        attachments: Vec<String>,
        mode: SubmitMode,
    },
    /// 在「新建任务」页提交：需要先创建任务，再把指令作为第一轮发出
    StartTask {
        /// 为空表示不使用项目
        project_id: Option<ProjectId>,
        provider_id: ProviderId,
        model: String,
        /// 空串表示不指定
        reasoning_effort: String,
        access_mode: String,
        use_worktree: bool,
        prompt: String,
        attachments: Vec<String>,
    },
    OpenFolder,
    CancelTurn {
        session_id: SessionId,
        turn_id: TurnId,
    },
    RewindToTurn {
        session_id: SessionId,
        turn_id: TurnId,
    },
    UpdateSessionConfig {
        session_id: SessionId,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access_mode: Option<String>,
    },
    ResolveApproval {
        approval_id: ApprovalId,
        reply: ApprovalReply,
    },
    /// 停掉 Agent 留在后台的命令
    StopBackground(SessionId),
    /// 接着执行停住的队列
    ResumeQueue(SessionId),
    /// 把一条排队的消息拿掉。要修改的话，拿掉之后把 `edit` 放回输入框
    TakeFromQueue {
        session_id: SessionId,
        turn_id: TurnId,
        edit: Option<Message>,
    },
    /// 打开了指令菜单，需要当前 Agent 的指令列表
    ListCommands(CommandTarget),
    /// 在审阅面板里查看某一轮的改动
    ReviewTurn(TurnId),
}

pub struct TimelinePane {
    providers: Vec<ProviderInfo>,
    session: Option<Session>,
    turns: Vec<Turn>,
    items: Vec<TimelineItem>,
    item_index: HashMap<ItemId, usize>,
    /// 它的第 n 个子元素就是 `blocks()` 里的第 n 块
    scroll_handle: ScrollHandle,
    /// 有新内容时是否跟着滚到底。往上翻或跳到某个问题后停止，回到底部时恢复
    follow_bottom: bool,
    /// 在这之前即使看起来在底部，也不恢复跟随
    hold_until: Option<Instant>,
    /// 用户点过的活动组（以组里第一项为准）和其中的单步：展开还是收起。没点过的按默认
    toggled: HashMap<ItemId, bool>,
    row_toggled: HashMap<ItemId, bool>,
    /// 用户展开了过程的轮次；说完时用户正往上翻着看，所以没有收起来的那些段；列出了全部改动文件的轮次
    open_turns: HashSet<TurnId>,
    kept_open: HashSet<Segment>,
    open_changes: HashSet<TurnId>,
    /// 展开的详情各自滚到哪里
    detail_scrolls: RefCell<HashMap<ItemId, ScrollHandle>>,
    /// 算过的文件修改。参数里没有具体内容的记为 None
    edit_diffs: RefCell<HashMap<ItemId, Option<Rc<EditDiff>>>>,
    /// 画过的 Markdown，按所属的那一项内容
    parsed: RefCell<HashMap<String, Parsed>>,
    /// 上一次画了什么
    drawn: Drawn,
    /// 上一次在对话的哪里按下鼠标、拖到了哪里
    pressed: Option<Pressed>,
    /// 有任务在进行时每秒重画一次，让「工作中」的计时走起来
    clock: Option<Task<()>>,
    /// 鼠标停在左侧第几个问题的横条上
    hovered_question: Option<usize>,
    /// 上下文窗口的用量面板是否打开
    context_open: bool,
    composer: Entity<TextareaState>,
    command_menu: CommandMenu,
    /// 已粘贴、尚未随指令发出的图片
    attachments: Vec<PathBuf>,
    /// 输入框上方的一行错误提示（图片保存失败、未选项目等）
    composer_error: Option<SharedString>,
    unsent: Vec<Unsent>,
    /// 别的任务写到一半的内容；None 是「新建任务」页的
    drafts: HashMap<Option<SessionId>, Draft>,
    /// 刚换了任务，它的草稿等着写进输入框
    restoring: Option<String>,
    /// 正在存的图片
    saving: Vec<Saving>,
    /// 一共存过几批，用作编号
    saves: usize,
    /// 按了发送，但图片还没存好：存好就发
    submit_when_saved: Option<SubmitMode>,
    /// 正在创建、要等一会儿才能打开的任务：编号和第一条消息
    creating: Vec<(usize, String)>,
    /// 正在回退的任务
    rewinding: HashSet<SessionId>,
    /// 一共创建过几个，用作编号
    creations: usize,
    /// 正在填的对 Agent 提问的回答
    answer_forms: HashMap<ApprovalId, AnswerForm>,
    /// 正在写的对方案的意见
    plan_forms: HashMap<ApprovalId, PlanForm>,
    /// 正在停掉哪个任务留在后台的命令
    stopping_background: Option<SessionId>,
    /// 对话为什么没有加载出来
    load_error: Option<SharedString>,
    /// 随消息发出过、又放回输入框的图片。那条消息也许其实已经送到，所以不能删它们的文件
    sent_attachments: HashSet<PathBuf>,
    attachments_dir: PathBuf,
    projects: Vec<Project>,
    /// 当前任务工作目录所在的 Git 分支
    branch: Option<String>,
    // 以下几项只在「新建任务」页（session 为 None）生效
    draft_project: ProjectChoice,
    /// 正在写的是第几个新任务。发出之后再写的，还算接着它说；又发出一个、选了别的项目，
    /// 或者点了「新建任务」，才是另一件事
    draft_number: usize,
    /// Agent 列表加载出来之前为 None
    draft_model: Option<ModelKey>,
    /// 用户手动选过模型后，重新加载 Agent 列表时不再改回默认
    draft_model_touched: bool,
    draft_effort: String,
    draft_access: String,
    draft_worktree: bool,
    project_picker: Entity<ProjectPicker>,
    model_picker: Entity<ModelPicker>,
    effort_select: Entity<EffortSelect>,
    access_select: Entity<AccessSelect>,
    /// 当前模型支持调节推理强度时才显示强度下拉
    show_effort: bool,
    needs_select_sync: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TimelineEvent> for TimelinePane {}

impl TimelinePane {
    pub fn new(attachments_dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("描述你想让 Agent 做的事，输入 / 选择指令…")
                .submit_on_enter(true)
        });

        let project_picker = cx.new(|cx| ProjectPicker::new(window, cx));
        // 模型、强度和访问模式的内容都来自 daemon 报告的 Agent 能力，加载出来之前是空的
        let model_picker = cx.new(|cx| ModelPicker::new(window, cx));
        let effort_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx));
        let access_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));

        let sub_enter = cx.subscribe_in(&composer, window, |this, _, ev, window, cx| {
            if let InputEvent::PressEnter { secondary, shift } = ev {
                if *shift {
                    return;
                }
                let mode = if *secondary {
                    SubmitMode::SteerInterrupt
                } else {
                    SubmitMode::NormalOrQueue
                };
                this.submit_composer(mode, window, cx);
            }
        });

        // 输入法还没上屏的字不会发出 Change 事件，所以观察整个输入框
        let sub_composer = cx.observe(&composer, |this, _, cx| this.sync_command_menu(cx));

        let sub_project = cx.subscribe_in(
            &project_picker,
            window,
            |this, _, ev: &ProjectPickerEvent, window, cx| {
                // 选完接着写指令
                this.focus_composer(window, cx);
                match ev {
                    ProjectPickerEvent::Pick(choice) => this.set_draft_project(choice.clone(), cx),
                    ProjectPickerEvent::OpenFolder => cx.emit(TimelineEvent::OpenFolder),
                }
            },
        );

        let sub_model = cx.subscribe_in(
            &model_picker,
            window,
            |this, _, ModelPickerEvent::Pick(key), window, cx| {
                this.choose_model(key.clone(), cx);
                // 选完接着写指令
                this.focus_composer(window, cx);
            },
        );

        let sub_effort = cx.subscribe_in(
            &effort_select,
            window,
            |this, _, ev: &SelectEvent<SearchableVec<SearchableGroup<Choice<String>>>>, window, cx| {
                if let SelectEvent::Confirm(Some(effort)) = ev {
                    this.choose_effort(effort.clone(), cx);
                    this.focus_composer(window, cx);
                }
            },
        );

        let sub_access = cx.subscribe_in(
            &access_select,
            window,
            |this, _, ev: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                if let SelectEvent::Confirm(Some(mode)) = ev {
                    this.choose_access(mode.clone(), cx);
                    this.focus_composer(window, cx);
                }
            },
        );

        Self {
            providers: Vec::new(),
            session: None,
            turns: Vec::new(),
            items: Vec::new(),
            item_index: HashMap::new(),
            scroll_handle: ScrollHandle::new(),
            follow_bottom: true,
            hold_until: None,
            toggled: HashMap::new(),
            row_toggled: HashMap::new(),
            open_turns: HashSet::new(),
            kept_open: HashSet::new(),
            open_changes: HashSet::new(),
            detail_scrolls: RefCell::default(),
            edit_diffs: RefCell::default(),
            parsed: RefCell::default(),
            drawn: Drawn::default(),
            pressed: None,
            clock: None,
            hovered_question: None,
            context_open: false,
            composer,
            command_menu: CommandMenu::default(),
            attachments: Vec::new(),
            composer_error: None,
            unsent: Vec::new(),
            drafts: HashMap::new(),
            restoring: None,
            saving: Vec::new(),
            saves: 0,
            submit_when_saved: None,
            creating: Vec::new(),
            rewinding: HashSet::new(),
            creations: 0,
            answer_forms: HashMap::new(),
            plan_forms: HashMap::new(),
            stopping_background: None,
            load_error: None,
            sent_attachments: HashSet::new(),
            attachments_dir,
            projects: Vec::new(),
            branch: None,
            draft_project: ProjectChoice::default(),
            draft_number: 0,
            draft_model: None,
            draft_model_touched: false,
            draft_effort: String::new(),
            draft_access: String::new(),
            draft_worktree: false,
            project_picker,
            model_picker,
            effort_select,
            access_select,
            show_effort: false,
            needs_select_sync: false,
            _subscriptions: vec![sub_enter, sub_composer, sub_project, sub_model, sub_effort, sub_access],
        }
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        let handle = self.composer.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn set_providers(&mut self, providers: Vec<ProviderInfo>, cx: &mut Context<Self>) {
        self.providers = providers;

        // 新建任务页的预选：第一个可用的 Agent 的默认模型。
        // 用户手动选过，或者正在写，且原来的模型还在，就不动它：不能写完一发，才发现换了 Agent。
        let still_listed = self.draft_model.as_ref().is_some_and(|key| {
            self.provider(&key.provider)
                .is_some_and(|p| p.available && p.models.iter().any(|m| m.id == key.model))
        });
        let settled = self.draft_model_touched || self.is_writing(cx);
        if !settled || !still_listed {
            self.draft_model = self.providers.iter().find(|p| p.available).and_then(|p| {
                resolve_model(p, "").map(|m| ModelKey {
                    provider: p.id.clone(),
                    model: m.id.clone(),
                })
            });
        }
        self.normalize_draft();
        self.needs_select_sync = true;
        self.sync_command_menu(cx);
        cx.notify();
    }

    fn provider(&self, id: &ProviderId) -> Option<&ProviderInfo> {
        self.providers.iter().find(|p| &p.id == id)
    }

    /// 草稿里的强度和访问模式必须是当前所选模型 / Agent 支持的；换了模型后不支持的回到默认
    fn normalize_draft(&mut self) {
        let Some(key) = self.draft_model.clone() else {
            return;
        };
        let Some(provider) = self.provider(&key.provider) else {
            return;
        };
        let effort_ok = self.draft_effort.is_empty()
            || effort_supported(resolve_model(provider, &key.model), &self.draft_effort);
        let access = (!provider.access_modes.iter().any(|m| m.id == self.draft_access))
            .then(|| provider.default_access_mode.clone());
        if !effort_ok {
            self.draft_effort.clear();
        }
        if let Some(access) = access {
            self.draft_access = access;
        }
    }

    /// 当前生效的配置：已有任务取任务自身的，新建任务页取草稿的
    fn config(&self) -> Option<(ModelKey, String, String)> {
        match &self.session {
            Some(sess) => Some((
                ModelKey {
                    provider: sess.provider_id.clone(),
                    model: sess.model.clone(),
                },
                sess.reasoning_effort.clone(),
                sess.access_mode.clone(),
            )),
            None => self
                .draft_model
                .clone()
                .map(|key| (key, self.draft_effort.clone(), self.draft_access.clone())),
        }
    }

    fn choose_model(&mut self, key: ModelKey, cx: &mut Context<Self>) {
        let Some(sess) = self.session.as_ref() else {
            self.draft_model = Some(key);
            self.draft_model_touched = true;
            self.normalize_draft();
            self.needs_select_sync = true;
            cx.notify();
            return;
        };
        let provider = self.provider(&sess.provider_id);
        let current = provider.and_then(|p| resolve_model(p, &sess.model));
        if key.provider != sess.provider_id || current.is_some_and(|m| m.id == key.model) {
            return;
        }
        // 新模型不支持当前强度时一并清掉，否则下一轮会带着无效的强度去跑
        let chosen = provider.and_then(|p| resolve_model(p, &key.model));
        let reset_effort = !sess.reasoning_effort.is_empty()
            && !effort_supported(chosen, &sess.reasoning_effort);
        cx.emit(TimelineEvent::UpdateSessionConfig {
            session_id: sess.id.clone(),
            model: Some(key.model),
            reasoning_effort: reset_effort.then(String::new),
            access_mode: None,
        });
    }

    fn choose_effort(&mut self, effort: String, cx: &mut Context<Self>) {
        match self.session.as_ref() {
            Some(sess) if sess.reasoning_effort != effort => {
                cx.emit(TimelineEvent::UpdateSessionConfig {
                    session_id: sess.id.clone(),
                    model: None,
                    reasoning_effort: Some(effort),
                    access_mode: None,
                });
            }
            Some(_) => {}
            // 强度和访问模式是配着眼前这个 Agent 选的
            None => {
                self.draft_effort = effort;
                self.draft_model_touched = true;
            }
        }
    }

    fn choose_access(&mut self, mode: String, cx: &mut Context<Self>) {
        match self.session.as_ref() {
            Some(sess) if sess.access_mode != mode => {
                cx.emit(TimelineEvent::UpdateSessionConfig {
                    session_id: sess.id.clone(),
                    model: None,
                    reasoning_effort: None,
                    access_mode: Some(mode),
                });
            }
            Some(_) => {}
            None => {
                self.draft_access = mode;
                self.draft_model_touched = true;
            }
        }
    }

    /// 设置没有改成：菜单里先显示了新选的，换回任务实际用的
    pub fn restore_config(&mut self, cx: &mut Context<Self>) {
        self.needs_select_sync = true;
        cx.notify();
    }

    pub fn set_projects(&mut self, projects: Vec<Project>, cx: &mut Context<Self>) {
        let still_valid = match &self.draft_project {
            // 用户说了不使用项目，列表重新加载多少次都一样
            ProjectChoice::NoProject => true,
            ProjectChoice::Project(id) => projects.iter().any(|p| &p.id == id),
            ProjectChoice::Undecided => false,
        };
        if !still_valid {
            self.draft_project = projects.first().map_or(ProjectChoice::Undecided, |p| ProjectChoice::Project(p.id.clone()));
        }
        self.projects = projects;
        self.draft_project_changed(cx);
    }

    /// 用户要写另一个任务了
    pub fn start_another_draft(&mut self) {
        self.draft_number += 1;
    }

    pub fn draft_number(&self) -> usize {
        self.draft_number
    }

    #[cfg(test)]
    pub fn draft_project(&self) -> &ProjectChoice {
        &self.draft_project
    }

    /// 只管接下来新建的任务，已有的任务不受影响
    pub fn set_draft_project(&mut self, choice: ProjectChoice, cx: &mut Context<Self>) {
        if self.draft_project != choice {
            self.start_another_draft();
        }
        self.draft_project = choice;
        self.composer_error = None;
        self.draft_project_changed(cx);
    }

    fn draft_project_changed(&mut self, cx: &mut Context<Self>) {
        let (projects, choice) = (self.projects.clone(), self.draft_project.clone());
        self.project_picker.update(cx, |picker, cx| picker.set_projects(projects, choice, cx));
        // 项目里可能有自己的指令
        self.sync_command_menu(cx);
        cx.notify();
    }

    pub fn set_branch(&mut self, branch: Option<String>, cx: &mut Context<Self>) {
        self.branch = branch;
        cx.notify();
    }

    pub fn active_running_turn(&self) -> Option<(SessionId, TurnId)> {
        let sess = self.session.as_ref()?;
        self.turns
            .iter()
            .rev()
            .find(|t| t.status == TurnStatus::Running || t.status == TurnStatus::WaitingApproval)
            .map(|t| (sess.id.clone(), t.id.clone()))
    }

    pub fn set_session_snapshot(
        &mut self,
        session: Option<Session>,
        turns: Vec<Turn>,
        items: Vec<TimelineItem>,
        cx: &mut Context<Self>,
    ) {
        // 换了任务才忘掉展开过什么；同一个任务只是重新加载时保持原样
        if self.session.as_ref().map(|s| &s.id) != session.as_ref().map(|s| &s.id) {
            self.toggled.clear();
            self.row_toggled.clear();
            self.open_turns.clear();
            self.kept_open.clear();
            self.open_changes.clear();
            self.detail_scrolls.get_mut().clear();
            self.parsed.get_mut().clear();
            self.pressed = None;
            self.switch_draft(session.as_ref().map(|s| &s.id), cx);
        }
        self.load_error = None;
        self.edit_diffs.get_mut().clear();
        self.drawn = Drawn::default();
        self.hold_until = None;
        self.session = session;
        self.turns = turns;
        self.items = items;
        self.rebuild_index();
        self.needs_select_sync = true;
        self.hovered_question = None;
        self.follow_bottom = true;
        self.sync_command_menu(cx);
        cx.notify();
    }

    /// 对话没有加载出来：说明原因，不要看上去像个空任务。重新加载时收掉
    pub fn set_load_error(&mut self, reason: Option<SharedString>, cx: &mut Context<Self>) {
        self.load_error = reason;
        cx.notify();
    }

    /// 排队的一轮被拿掉了
    pub fn remove_turn(&mut self, turn_id: &TurnId, cx: &mut Context<Self>) {
        self.turns.retain(|turn| &turn.id != turn_id);
        self.items.retain(|item| &item.turn_id != turn_id);
        self.rebuild_index();
        self.drawn = Drawn::default();
        cx.notify();
    }

    pub fn update_session_meta(&mut self, session: Session, cx: &mut Context<Self>) {
        if session.background.is_empty() {
            self.stopping_background.take_if(|stopping| *stopping == session.id);
        }
        if self.session.as_ref().map(|s| &s.id) == Some(&session.id) {
            self.session = Some(session);
            self.needs_select_sync = true;
            cx.notify();
        }
    }

    pub fn apply_turn_updates(&mut self, turns: Vec<Turn>, cx: &mut Context<Self>) {
        let Some(active_id) = self.session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let auto_open = (!self.follow_bottom).then(|| self.auto_open());
        let mut changed = false;
        for t in turns {
            if t.session_id != active_id {
                continue;
            }
            self.drawn.turn_changed(&t.id);
            if let Some(existing) = self.turns.iter_mut().find(|cur| cur.id == t.id) {
                *existing = t;
            } else {
                self.turns.push(t);
            }
            changed = true;
        }
        if changed {
            self.sort_turns();
            if let Some(before) = auto_open {
                self.keep_open(before);
            }
            cx.notify();
        }
    }

    pub fn apply_stream_updates(
        &mut self,
        added: Vec<TimelineItem>,
        updated: Vec<TimelineItem>,
        deltas: Vec<CoalescedDelta>,
        cx: &mut Context<Self>,
    ) {
        let Some(active_id) = self.session.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let auto_open = (!self.follow_bottom).then(|| self.auto_open());
        let mut dirty = false;

        for item in added {
            if item.session_id != active_id || self.item_index.contains_key(&item.id) {
                continue;
            }
            // 刚发出一个问题：不管之前翻到了哪里，都回到底部看它
            if matches!(item.payload, TimelineItemPayload::UserMessage { .. }) {
                self.follow_bottom = true;
                self.hold_until = None;
            }
            let idx = self.items.len();
            self.item_index.insert(item.id.clone(), idx);
            self.items.push(item);
            dirty = true;
        }

        for item in updated {
            if item.session_id != active_id {
                continue;
            }
            if let Some(&idx) = self.item_index.get(&item.id) {
                self.edit_diffs.get_mut().remove(&item.id);
                self.drawn.item_changed(item.id.as_str());
                self.items[idx] = item;
                dirty = true;
            }
        }

        for d in deltas {
            if d.session_id != active_id {
                continue;
            }
            let Some(&idx) = self.item_index.get(&d.item_id) else {
                continue;
            };
            let item = &mut self.items[idx];
            self.drawn.item_changed(item.id.as_str());
            let started_at_ms = item.created_at_ms;
            match (&mut item.payload, d.field) {
                (
                    TimelineItemPayload::Thinking { text, is_streaming, duration_ms },
                    DeltaField::ThinkingText,
                ) => {
                    append_delta(text, &d);
                    if d.is_final {
                        *is_streaming = false;
                        *duration_ms = Some(now_ms() - started_at_ms);
                    }
                    dirty = true;
                }
                (
                    TimelineItemPayload::AssistantText { text, is_streaming },
                    DeltaField::AssistantText,
                ) => {
                    append_delta(text, &d);
                    if d.is_final {
                        *is_streaming = false;
                    }
                    dirty = true;
                }
                (TimelineItemPayload::ToolCall { output, .. }, DeltaField::ToolOutput) => {
                    append_delta(output.get_or_insert_with(String::new), &d);
                    dirty = true;
                }
                _ => {}
            }
        }

        if dirty {
            if let Some(before) = auto_open {
                self.keep_open(before);
            }
            cx.notify();
        }
    }

    /// 用当前配置和 Agent 报告的能力重建模型、强度、访问模式的可选项与选中项
    fn sync_select_states(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.needs_select_sync = false;
        let config = self.config();
        let provider = config.as_ref().and_then(|(key, ..)| self.provider(&key.provider));
        let model = match (&config, provider) {
            (Some((key, ..)), Some(provider)) => resolve_model(provider, &key.model),
            _ => None,
        };

        // 模型：已有任务不能换 Agent，只列它自己的；新建任务页列出所有可用 Agent 的
        let mut models: Vec<ModelEntry> = self
            .providers
            .iter()
            .filter(|p| match &self.session {
                Some(sess) => p.id == sess.provider_id,
                None => p.available,
            })
            .flat_map(|p| p.models.iter().map(move |m| model_entry(p, m)))
            .collect();
        let selected_model = config.as_ref().map(|(key, ..)| ModelKey {
            provider: key.provider.clone(),
            model: model.map_or_else(|| key.model.clone(), |m| m.id.clone()),
        });
        // 任务用的模型已不在 Agent 的列表里（或列表还没加载出来）：原样列出，不偷偷换掉
        if let Some(key) = &selected_model {
            if !models.iter().any(|e| &e.key == key) {
                let title = if key.model.is_empty() { "default" } else { key.model.as_str() };
                models.insert(
                    0,
                    ModelEntry {
                        key: key.clone(),
                        name: title.to_string().into(),
                        provider_name: provider
                            .map(|p| p.display_name.clone())
                            .unwrap_or_default()
                            .into(),
                        description: SharedString::default(),
                    },
                );
            }
        }

        let efforts = effort_choices(model);
        let selected_effort = config
            .as_ref()
            .map(|(_, effort, _)| effective_effort(model, effort));

        let mut accesses: Vec<Choice<String>> = provider
            .map(|p| {
                p.access_modes
                    .iter()
                    .map(|mode| Choice {
                        value: mode.id.clone(),
                        title: mode.label.clone().into(),
                        subtitle: mode.description.clone().into(),
                        badge: None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let selected_access = config.map(|(_, _, access)| access).filter(|a| !a.is_empty());
        if let Some(access) = &selected_access {
            if !accesses.iter().any(|c| &c.value == access) {
                accesses.insert(
                    0,
                    Choice {
                        value: access.clone(),
                        title: access.clone().into(),
                        subtitle: SharedString::default(),
                        badge: None,
                    },
                );
            }
        }

        self.show_effort = !efforts.is_empty();
        let loading = self.providers.is_empty();
        self.model_picker
            .update(cx, |p, cx| p.set_models(models, selected_model, loading, cx));
        self.effort_select.update(cx, |s, cx| {
            let group = SearchableGroup::new("推理强度").items(efforts);
            s.set_items(SearchableVec::new(vec![group]), window, cx);
            match &selected_effort {
                Some(effort) => s.set_selected_value(effort, window, cx),
                None => s.set_selected_index(None, window, cx),
            }
        });
        self.access_select.update(cx, |s, cx| {
            s.set_items(accesses, window, cx);
            match &selected_access {
                Some(access) => s.set_selected_value(access, window, cx),
                None => s.set_selected_index(None, window, cx),
            }
        });
    }

    /// 有的轮次插到了前面（打断纠偏），排队的往后挪了：和重新加载时一样，按提交时间排
    fn sort_turns(&mut self) {
        if self.turns.is_sorted_by_key(|turn| turn.created_at_ms) {
            return;
        }
        self.turns.sort_by_key(|turn| turn.created_at_ms);
        let place: HashMap<&TurnId, usize> = self.turns.iter().enumerate().map(|(ix, turn)| (&turn.id, ix)).collect();
        self.items.sort_by_key(|item| place.get(&item.turn_id).copied().unwrap_or(usize::MAX));
        self.rebuild_index();
        self.drawn = Drawn::default();
    }

    fn rebuild_index(&mut self) {
        self.item_index.clear();
        for (idx, it) in self.items.iter().enumerate() {
            self.item_index.insert(it.id.clone(), idx);
        }
    }

    fn submit_text(&mut self, raw: String, mode: SubmitMode, cx: &mut Context<Self>) -> bool {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return false;
        }
        let event = match self.session.as_ref() {
            Some(sess) => TimelineEvent::SubmitTurn {
                session_id: sess.id.clone(),
                prompt: trimmed,
                attachments: self.take_attachments(),
                mode,
            },
            None => {
                if self.draft_project == ProjectChoice::Undecided {
                    self.composer_error = Some("请先在下方打开一个项目，或者选「不使用项目」".into());
                    cx.notify();
                    return false;
                }
                let project_id = self.draft_project.project().cloned();
                let Some(model) = self.draft_model.clone() else {
                    self.composer_error = Some(if self.providers.is_empty() {
                        "模型列表还在加载，请稍候再试".into()
                    } else {
                        NO_AGENT.into()
                    });
                    cx.notify();
                    return false;
                };
                self.start_another_draft();
                TimelineEvent::StartTask {
                    // 没有项目就没有能建 Worktree 的仓库
                    use_worktree: self.draft_worktree && project_id.is_some(),
                    project_id,
                    provider_id: model.provider,
                    model: model.model,
                    reasoning_effort: self.draft_effort.clone(),
                    access_mode: self.draft_access.clone(),
                    prompt: trimmed,
                    attachments: self.take_attachments(),
                }
            }
        };
        self.composer_error = None;
        cx.emit(event);
        cx.notify();
        true
    }

    /// 正在显示哪个任务；None 表示「新建任务」页
    /// 眼前这个任务的各轮，从早到晚
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    pub fn shown_session(&self) -> Option<&SessionId> {
        self.session.as_ref().map(|s| &s.id)
    }

    /// 眼前这个任务用的是哪个项目。没有打开任务，或者那个项目已经不在了，就是 None
    pub fn shown_project(&self) -> Option<ProjectChoice> {
        match &self.session.as_ref()?.project_id {
            None => Some(ProjectChoice::NoProject),
            Some(id) => {
                let known = self.projects.iter().any(|project| &project.id == id);
                known.then(|| ProjectChoice::Project(id.clone()))
            }
        }
    }

    /// 消息没发出去，把内容还给用户。不直接写进输入框：那里可能正在写下一条，也可能已经换了任务
    pub fn return_unsent(&mut self, unsent: Unsent, cx: &mut Context<Self>) {
        self.unsent.push(unsent);
        // 一起失败的几条，得知的先后不一定是发出的先后
        self.unsent.sort_by_key(|unsent| unsent.message.sent_at);
        cx.notify();
    }

    /// 任务被移除了：发给它而没发出去的消息改放到「新建任务」页，否则再也看不到
    pub fn forget_session(&mut self, session_id: &SessionId, cx: &mut Context<Self>) {
        for unsent in &mut self.unsent {
            unsent.target.take_if(|target| target == session_id);
        }
        self.drop_draft(session_id);
        cx.notify();
    }

    /// 眼前这个任务（或「新建任务」页）没发出去的消息，连同各自的位置
    fn unsent_here(&self) -> impl Iterator<Item = (usize, &Unsent)> {
        let shown = self.shown_session();
        self.unsent.iter().enumerate().filter(move |(_, unsent)| unsent.target.as_ref() == shown)
    }

    /// 眼前没发出去的消息的文字和原因
    #[cfg(test)]
    pub fn unsent_state(&self) -> Vec<(String, String)> {
        self.unsent_here()
            .map(|(_, unsent)| (unsent.message.prompt.clone(), unsent.reason.to_string()))
            .collect()
    }

    /// 输入框里有没有还没发出去的内容
    pub fn is_writing(&self, cx: &App) -> bool {
        !self.composer.read(cx).value().trim().is_empty() || !self.attachments.is_empty()
    }

    /// 开始创建任务了，返回它的编号。独立 Worktree 要先把整个仓库检出一份，大的仓库要好几秒，
    /// 不说一声的话，看上去就像消息丢了
    pub fn start_creating(&mut self, prompt: String, cx: &mut Context<Self>) -> usize {
        self.creations += 1;
        self.creating.push((self.creations, prompt));
        cx.notify();
        self.creations
    }

    /// 不管建没建成
    pub fn finish_creating(&mut self, id: usize, cx: &mut Context<Self>) {
        self.creating.retain(|(creating, _)| *creating != id);
        cx.notify();
    }

    /// 大的仓库要还原好一会儿，也要说一声
    pub fn set_rewinding(&mut self, session_id: &SessionId, rewinding: bool, cx: &mut Context<Self>) {
        if rewinding {
            self.rewinding.insert(session_id.clone());
        } else {
            self.rewinding.remove(session_id);
        }
        cx.notify();
    }

    pub fn is_rewinding(&self, session_id: &SessionId) -> bool {
        self.rewinding.contains(session_id)
    }

    /// 眼前要等一会儿的事
    fn render_waiting(&self, cx: &App) -> Vec<impl IntoElement + use<>> {
        let waiting: Vec<(ElementId, String)> = match &self.session {
            Some(sess) if self.is_rewinding(&sess.id) => vec![("rewinding".into(), "正在回退…".into())],
            Some(_) => Vec::new(),
            None => {
                let text = |prompt: &str| format!("正在创建任务：{}", prompt.split_whitespace().collect::<Vec<_>>().join(" "));
                self.creating.iter().map(|(id, prompt)| (("creating", *id).into(), text(prompt))).collect()
            }
        };
        waiting
            .into_iter()
            .map(|(id, text)| {
                h_flex()
                    .id(id)
                    .test_support()
                    .role(Role::Status)
                    .aria_label(text.clone())
                    .px_2()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child(div().flex_1().min_w_0().truncate().child(text))
            })
            .collect()
    }

    /// 像在菜单里点了一下那样选访问模式
    #[cfg(test)]
    pub fn pick_access(&mut self, mode: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.access_select.update(cx, |select, cx| {
            let choice = Choice { value: mode.to_string(), title: mode.to_string().into(), subtitle: "".into(), badge: None };
            select.set_items(vec![choice], window, cx);
            select.set_selected_value(&mode.to_string(), window, cx);
        });
        self.choose_access(mode.into(), cx);
    }

    /// 菜单里显示的访问模式
    #[cfg(test)]
    pub fn picked_access(&self, cx: &App) -> Option<String> {
        self.access_select.read(cx).selected_value().cloned()
    }

    /// 输入框里的文字
    #[cfg(test)]
    pub fn written(&self, cx: &App) -> String {
        self.composer.read(cx).value().to_string()
    }

    #[cfg(test)]
    pub fn load_error(&self) -> Option<SharedString> {
        self.load_error.clone()
    }

    /// 把没发出去的一条写回输入框，已经在写的内容保留
    fn put_back(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.unsent.len() {
            return;
        }
        let Unsent { target, message, .. } = self.unsent.remove(ix);
        self.take_back(target.as_ref(), message, window, cx);
    }

    fn render_unsent(&self, cx: &mut Context<Self>) -> Vec<Div> {
        self.unsent_here()
            .map(|(ix, unsent)| {
                let Message { prompt, attachments, .. } = &unsent.message;
                let mut preview = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
                if !attachments.is_empty() {
                    // 放在前面，文字太长被截断时也看得到
                    preview = format!("[{} 张图片] {preview}", attachments.len());
                }
                h_flex()
                    .px_3()
                    .pt_2()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_color(cx.theme().danger).child(unsent.reason.clone()))
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(preview),
                            ),
                    )
                    .child(
                        Button::new(("put-back", ix))
                            .outline()
                            .xsmall()
                            .label("放回输入框")
                            .on_click(cx.listener(move |this, _, window, cx| this.put_back(ix, window, cx))),
                    )
                    .child(
                        Button::new(("drop-unsent", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("不要这条了")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if ix < this.unsent.len() {
                                    this.unsent.remove(ix);
                                    cx.notify();
                                }
                            })),
                    )
            })
            .collect()
    }

    fn take_attachments(&mut self) -> Vec<String> {
        std::mem::take(&mut self.attachments)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    /// 输入框的粘贴钩子：剪贴板里是图片（或图片文件）时收为附件并返回 true，
    /// 否则返回 false 交还给输入框按文本粘贴
    fn handle_paste(&mut self, item: &ClipboardItem, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut images = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => images.push(PastedImage::Clipboard {
                    bytes: image.bytes.clone(),
                    ext: match image.format {
                        ImageFormat::Png => Some("png"),
                        ImageFormat::Jpeg => Some("jpg"),
                        ImageFormat::Gif => Some("gif"),
                        ImageFormat::Webp => Some("webp"),
                        _ => None,
                    },
                }),
                ClipboardEntry::ExternalPaths(paths) => images.extend(image_files(paths)),
                ClipboardEntry::String(_) => {}
            }
        }
        if images.is_empty() {
            return false;
        }

        self.save_images(images, window, cx);
        true
    }

    /// 把文件拖到了对话区：图片收为附件，别的文件不管
    fn handle_drop(&mut self, files: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let images: Vec<_> = image_files(files).collect();
        if images.is_empty() {
            self.composer_error = Some("只能拖入图片：PNG、JPG、GIF、WebP、BMP 或 TIFF".into());
            cx.notify();
            return;
        }
        self.save_images(images, window, cx);
        // 接着就能写说明
        self.focus_composer(window, cx);
    }

    fn remove_attachment(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.attachments.len() {
            let path = self.attachments.remove(ix);
            self.discard_image(&path);
            cx.notify();
        }
    }

    /// 输入卡片下方的一个小选项
    fn chip(id: impl Into<ElementId>, active: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let muted = cx.theme().muted;
        h_flex()
            .id(id)
            .h(CHIP_HEIGHT)
            .px_2()
            .gap_1p5()
            .items_center()
            .rounded_md()
            .text_xs()
            .cursor_pointer()
            .when(active, |el| el.bg(muted))
            .when(!active, |el| el.text_color(cx.theme().muted_foreground))
            .hover(|style| style.bg(muted))
    }

    /// 输入卡片底部左侧：模型 / 推理强度 / 访问模式。
    /// 已有任务里改的是任务配置，新建任务页改的是即将创建的任务的配置。
    fn render_controls(&self, _: &mut Context<Self>) -> Div {
        h_flex()
            .min_w_0()
            .items_center()
            .child(self.model_picker.clone())
            .when(self.show_effort, |el| {
                el.child(
                    Select::new(&self.effort_select)
                        .appearance(false)
                        .xsmall()
                        .menu_width(px(240.))
                        .placeholder("推理强度"),
                )
            })
            .child(
                Select::new(&self.access_select)
                    .appearance(false)
                    .xsmall()
                    .menu_width(px(320.))
                    .placeholder("访问模式"),
            )
    }

    /// 输入卡片下方的一行：已有任务显示项目/运行位置/分支，新建任务页用来选项目
    fn render_footer(&self, is_running: bool, cx: &mut Context<Self>) -> Div {
        let muted_fg = cx.theme().muted_foreground;
        let meta = |icon: Icon, text: String| {
            h_flex()
                .gap_1p5()
                .items_center()
                .min_w_0()
                .child(icon.xsmall())
                .child(div().max_w(px(160.)).truncate().child(text))
        };

        let Some(sess) = self.session.as_ref() else {
            return h_flex()
                // 收起右边的选项时不要变矮，输入框会跟着跳一下
                .h(CHIP_HEIGHT)
                .px_1()
                .gap_1()
                .justify_between()
                .items_center()
                .child(self.project_picker.clone())
                // 没有项目就没有能建 Worktree 的仓库。打开过的话先记着，换回项目时还在
                .when(self.draft_project != ProjectChoice::NoProject, |el| {
                    el.child(
                        Self::chip("toggle-worktree", self.draft_worktree, cx)
                            .test_support()
                            .child(Icon::new(Lucide::GitBranch).xsmall())
                            .child(if self.draft_worktree {
                                "独立 Worktree ✓"
                            } else {
                                "独立 Worktree"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.draft_worktree = !this.draft_worktree;
                                this.focus_composer(window, cx);
                                cx.notify();
                            })),
                    )
                });
        };

        let project = match &sess.project_id {
            Some(id) => self.projects.iter().find(|p| &p.id == id).map(|p| p.name.clone()).unwrap_or_default(),
            None => NO_PROJECT.into(),
        };
        let hint: SharedString = match (self.attachments.len(), is_running) {
            (0, true) => "Enter 排队 · ⌘Enter 打断纠偏".into(),
            (0, false) => "Enter 发送 · Shift+Enter 换行".into(),
            (n, _) => format!("已附加 {n} 张图片 · 输入说明后 Enter 发送").into(),
        };

        h_flex()
            .px_2()
            .gap_4()
            .justify_between()
            .items_center()
            .text_xs()
            .text_color(muted_fg)
            .child(
                h_flex()
                    .gap_4()
                    // 地方不够时先收起右边的按键提示，项目和分支信息保持完整
                    .flex_shrink_0()
                    .items_center()
                    .child(meta(Icon::new(IconName::Folder), project))
                    .child(meta(
                        Icon::new(Lucide::Laptop),
                        if sess.worktree_path.is_some() {
                            "Worktree".into()
                        } else {
                            "本地".into()
                        },
                    ))
                    .when_some(self.branch.clone(), |el, branch| {
                        el.child(meta(Icon::new(Lucide::GitBranch), branch))
                    }),
            )
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(div().min_w_0().truncate().child(hint))
                    .when(is_running, |el| el.child(Spinner::new().xsmall()))
                    .child(self.render_context_meter(sess.context_usage, cx)),
            )
    }

    /// 输入区：圆角卡片（附件 + 文本框 + 控件行）加一行页脚
    fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let border = cx.theme().border;
        let is_running = self.session.as_ref().is_some_and(|s| {
            s.status == SessionStatus::Running || s.status == SessionStatus::WaitingApproval
        });
        let running_turn = self.active_running_turn();
        let saving = self.saving_here();
        let pane = cx.weak_entity();
        let submit = |mode: SubmitMode| {
            move |this: &mut Self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                this.submit_composer(mode, window, cx)
            }
        };

        let card = v_flex()
            .id("composer-card")
            .test_support()
            .w_full()
            .rounded_xl()
            .border_1()
            .border_color(border)
            // 有背景图片时输入框略微透出一点，但仍以可读为先
            .bg(crate::settings::panel_bg(cx.theme().background, 0.85, cx))
            // 图片拖到对话区的任何地方都能放，亮起来的是它们会去的地方
            .can_drop(|dragged, _, _| {
                dragged.downcast_ref::<ExternalPaths>().is_some_and(|files| image_files(files).next().is_some())
            })
            .group_drag_over::<ExternalPaths>(DROP_AREA, |style| style.border_color(cx.theme().info))
            // 光有上面这句，gpui 不会给卡片建命中区，样式也就不生效
            .drag_over::<ExternalPaths>(|style, _, _, _| style)
            .when(!self.attachments.is_empty() || saving > 0, |el| {
                el.child(h_flex().px_3().pt_3().gap_2().flex_wrap().children(
                    self.attachments.iter().enumerate().map(|(ix, path)| {
                        div()
                            .relative()
                            .child(thumbnail(path, 56., border))
                            .child(
                                div()
                                    .id(SharedString::from(format!("rm-att-{ix}")))
                                    .absolute()
                                    .top(px(2.))
                                    .right(px(2.))
                                    .size(px(16.))
                                    .rounded_full()
                                    .bg(cx.theme().foreground)
                                    .text_color(cx.theme().background)
                                    .text_xs()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_attachment(ix, cx);
                                    })),
                            )
                    }),
                ).children((0..saving).map(|_| {
                    // 先占好位置，存好了换成缩略图
                    div()
                        .size(px(56.))
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .bg(cx.theme().muted)
                })))
            })
            .children(self.render_unsent(cx))
            .when_some(self.composer_error.clone(), |el, err| {
                el.child(
                    div()
                        .px_3()
                        .pt_2()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(err),
                )
            })
            .child(
                Self::command_menu_keys(div().px_1().pt_1(), cx).child(
                    Textarea::new(&self.composer)
                        .appearance(false)
                        .on_paste(move |item, window, cx| {
                            pane.update(cx, |this, cx| this.handle_paste(item, window, cx))
                                .unwrap_or(false)
                        }),
                ),
            )
            .child(
                h_flex()
                    .px_2()
                    .pb_2()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .child(self.render_controls(cx))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .when(is_running, |el| {
                                el.child(
                                    Button::new("steer-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("打断纠偏 ⌘⏎")
                                        .on_click(cx.listener(submit(SubmitMode::SteerInterrupt))),
                                )
                            })
                            .when_some(running_turn, |el, (sid, tid)| {
                                el.child(
                                    Button::new("cancel-turn")
                                        .outline()
                                        .small()
                                        .rounded(px(999.))
                                        .icon(IconName::Square)
                                        .tooltip("停止 (Esc)")
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(TimelineEvent::CancelTurn {
                                                session_id: sid.clone(),
                                                turn_id: tid.clone(),
                                            });
                                        })),
                                )
                            })
                            .child(
                                Button::new("send-btn")
                                    .primary()
                                    .small()
                                    .rounded(px(999.))
                                    .icon(IconName::ArrowUp)
                                    .tooltip(if is_running { "加入队列" } else { "发送" })
                                    .on_click(cx.listener(submit(SubmitMode::NormalOrQueue))),
                            ),
                    ),
            );

        column()
            .pb_3()
            .gap_2()
            .children(self.render_waiting(cx))
            .children(self.render_background(is_running, cx))
            .children(self.render_held_queue(cx))
            .child(self.with_command_menu(card, window, cx))
            .child(self.render_footer(is_running, cx))
    }
}

impl Render for TimelinePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.needs_select_sync {
            self.sync_select_states(window, cx);
        }
        self.restore_draft(window, cx);
        self.sync_answer_forms(window, cx);
        self.sync_plan_forms(window, cx);
        let composer = self.render_composer(window, cx);
        let root = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .group(DROP_AREA)
            .on_drop(cx.listener(|this, files: &ExternalPaths, window, cx| this.handle_drop(files, window, cx)));

        // 新建任务页：没有对话内容，输入区连同标题整体垂直居中
        if self.session.is_none() {
            return root.justify_center().pb_16().child(
                v_flex()
                    .items_center()
                    .gap_1()
                    .pb_6()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("想让 Agent 做点什么？"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("选好项目和模型，描述任务后按 Enter 开始"),
                    ),
            )
            .child(composer);
        }

        // 有任务在进行：计时要一直走，即使暂时没有新内容
        if self.active_running_turn().is_none() {
            self.clock = None;
        } else if self.clock.is_none() {
            self.clock = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }

        let at_bottom = -self.scroll_handle.offset().y >= self.scroll_handle.max_offset().y - px(1.);
        let holding = self.hold_until.is_some_and(|until| Instant::now() < until);
        if at_bottom && !holding {
            self.follow_bottom = true;
        }
        // 每次渲染都贴住底部，而不是只在收到新内容时滚一次：
        // Markdown 是异步解析的，内容要晚一帧才会撑高
        if self.follow_bottom {
            self.scroll_handle.scroll_to_bottom();
        }

        let blocks = self.blocks();
        let selecting = gpui_kit::base::TextSelection::has_selection(window, cx);
        let far = self.far_blocks(&blocks, selecting);
        let content: Vec<_> = blocks
            .iter()
            .zip(far)
            .map(|(block, height)| match height {
                Some(height) => column().flex_shrink_0().h(height),
                None => column().flex_shrink_0().child(self.render_block(block, window, cx)),
            })
            .collect();
        let jump = (!at_bottom && !self.follow_bottom).then(|| self.render_jump_to_bottom(cx));

        root.child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    v_flex()
                        .id("timeline-scroll")
                        .test_support()
                        .size_full()
                        .py_4()
                        .gap_4()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll_handle)
                        .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, _| {
                            if ev.delta.pixel_delta(window.line_height()).y > px(0.) {
                                this.follow_bottom = false;
                            }
                            this.hold_until = None;
                        }))
                        .children(content),
                )
                .child(self.check_drawn(cx))
                // 同一个任务重新加载失败时，原来的内容还在，不用挡住它
                .children(self.load_error.clone().filter(|_| self.items.is_empty()).map(|reason| {
                    v_flex()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("对话没有加载出来")
                        .child(div().text_xs().child(reason))
                }))
                .children(self.render_question_rail(&blocks, cx))
                .children(jump),
        )
        .child(composer)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::test::TestWindowExt as _;

    use super::*;
    // `super::*` 会带入 gpui 的同名 `test` 宏并遮蔽内建的 #[test]，这里显式取回内建版本
    use core::prelude::v1::test;

    fn encode(format: image::ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    pub(super) fn scratch_dir() -> PathBuf {
        std::env::temp_dir().join(format!("agent-orch-test-{}", uuid::Uuid::new_v4()))
    }

    pub(super) fn session() -> Session {
        Session {
            id: SessionId::new(),
            project_id: Some(ProjectId::new()),
            title: "t".into(),
            provider_id: ProviderId::ClaudeCode,
            model: "smart".into(),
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
    fn pasted_image_becomes_attachment_and_is_sent_with_the_prompt(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = scratch_dir();
        let window = cx.add_window({
            let dir = dir.clone();
            move |window, cx| TimelinePane::new(dir, window, cx)
        });
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| {
                events.borrow_mut().push(ev.clone())
            })
            .detach();
        });
        pane.update(cx, |pane, cx| {
            pane.set_session_snapshot(Some(session()), vec![], vec![], cx)
        });

        // 图片：被粘贴钩子收为附件，不进入文本框
        let png = encode(image::ImageFormat::Png, 4, 4);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let focus = pane.read(cx).composer.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            cx.write_to_clipboard(ClipboardItem {
                entries: vec![ClipboardEntry::Image(Image {
                    format: ImageFormat::Png,
                    bytes: png.clone(),
                    id: 1,
                })],
            });
            window.press("secondary-v", cx);
        })
        .unwrap();
        cx.run_until_parked();

        let attached = pane.read_with(cx, |pane, _| pane.attachments.clone());
        assert_eq!(attached.len(), 1);
        assert!(attached[0].starts_with(&dir));
        assert_eq!(std::fs::read(&attached[0]).unwrap(), png);
        pane.read_with(cx, |pane, cx| {
            assert_eq!(pane.composer.read(cx).value(), "");
        });

        // 文本：仍按普通粘贴进入文本框，回车后图片随指令一起发出
        cx.update_window(window.into(), |_, window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("看图".into()));
            window.press("secondary-v", cx);
            assert_eq!(pane.read(cx).composer.read(cx).value(), "看图");
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        match events.borrow().as_slice() {
            [TimelineEvent::SubmitTurn {
                prompt,
                attachments,
                ..
            }] => {
                assert_eq!(prompt, "看图");
                assert_eq!(attachments, &[attached[0].to_string_lossy().into_owned()]);
            }
            other => panic!("unexpected events: {other:?}"),
        }
        pane.read_with(cx, |pane, cx| {
            assert!(pane.attachments.is_empty());
            assert_eq!(pane.composer.read(cx).value(), "");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui_kit::test]
    fn images_dropped_anywhere_on_the_conversation_are_attached(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = scratch_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, encode(image::ImageFormat::Png, 4, 4)).unwrap();
            path
        };
        let (first, second, notes) = (file("一.png"), file("二.PNG"), file("notes.md"));
        let stored = dir.join("stored");
        let window = cx.add_window(move |window, cx| TimelinePane::new(stored, window, cx));
        let pane = window.root(cx).unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let drop_at = |cx: &mut VisualTestContext, position: Point<Pixels>, files: &[&PathBuf]| {
            let paths = ExternalPaths(files.iter().map(|path| path.to_path_buf()).collect());
            cx.update(|window, cx| window.render_frame(cx));
            cx.simulate_event(FileDropEvent::Entered { position, paths });
            cx.simulate_event(FileDropEvent::Pending { position });
            cx.simulate_event(FileDropEvent::Submit { position });
            cx.simulate_event(FileDropEvent::Exited);
            pane.read_with(cx, |pane, cx| {
                assert_eq!(pane.composer.read(cx).value(), "");
                (pane.attachments.len(), pane.composer_error.is_some())
            })
        };
        let composer = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.find("composer-card").bounds().center()
            })
        };

        // 新建任务页：放在输入框上，放完就能接着写
        let at = composer(visual);
        assert_eq!(drop_at(visual, at, &[&first, &second]), (2, false));
        visual.update(|window, cx| assert!(pane.read(cx).composer.read(cx).focus_handle(cx).is_focused(window)));

        // 任务里：放在对话上也行；一起拖来的别的文件不管
        pane.update(visual, |pane, cx| pane.set_session_snapshot(Some(session()), vec![], vec![], cx));
        assert_eq!(drop_at(visual, point(px(40.), px(40.)), &[&first, &notes]), (1, false));
        let at = composer(visual);
        assert_eq!(drop_at(visual, at, &[&second]), (2, false));

        // 没有图片：说明能放什么。再放图片就收掉
        assert_eq!(drop_at(visual, at, &[&notes]), (2, true));
        assert_eq!(drop_at(visual, at, &[&first]), (3, false));

        // 原来的文件不动
        assert!(first.exists() && second.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn model(id: &str, efforts: &[&str], default_effort: Option<&str>, is_default: bool) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            display_name: id.to_uppercase(),
            description: String::new(),
            reasoning_efforts: efforts
                .iter()
                .map(|e| agent_protocol::ReasoningEffortInfo {
                    id: (*e).into(),
                    description: String::new(),
                })
                .collect(),
            default_reasoning_effort: default_effort.map(str::to_string),
            is_default,
        }
    }

    fn provider(id: ProviderId, name: &str, models: Vec<ModelInfo>, modes: &[&str], default_mode: &str) -> ProviderInfo {
        ProviderInfo {
            id,
            display_name: name.into(),
            available: true,
            binary_path: None,
            models,
            access_modes: modes
                .iter()
                .map(|m| agent_protocol::AccessModeInfo {
                    id: (*m).into(),
                    label: format!("label-{m}"),
                    description: String::new(),
                })
                .collect(),
            default_access_mode: default_mode.into(),
        }
    }

    /// 两个 Agent：Claude 有两个模型，其中一个不支持调节强度；Codex 只有一个
    fn providers() -> Vec<ProviderInfo> {
        vec![
            provider(
                ProviderId::ClaudeCode,
                "Claude",
                vec![
                    model("plain", &[], None, false),
                    model("smart", &["low", "high", "xhigh"], None, true),
                ],
                &["manual", "acceptEdits", "bypassPermissions"],
                "acceptEdits",
            ),
            provider(
                ProviderId::Codex,
                "Codex",
                vec![model("gpt", &["low", "medium"], Some("medium"), true)],
                &["read-only", "workspace-write"],
                "workspace-write",
            ),
        ]
    }

    #[gpui_kit::test]
    fn new_task_page_starts_a_task_with_the_loaded_defaults(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| {
                events.borrow_mut().push(ev.clone())
            })
            .detach();
        });
        let submit = |cx: &mut TestAppContext, text: &'static str| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                let focus = pane.read(cx).composer.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                window.input(text, cx);
                window.press("enter", cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        let error = |cx: &mut TestAppContext| {
            pane.read_with(cx, |pane, _| pane.composer_error.clone().map(|e| e.to_string()))
        };

        // 还没有任何项目：不发出事件，保留输入并提示先选项目
        submit(cx, "整理依赖");
        assert!(events.borrow().is_empty());
        assert!(error(cx).unwrap().contains("项目"));
        pane.read_with(cx, |pane, cx| {
            assert_eq!(pane.composer.read(cx).value(), "整理依赖");
        });

        // 有了项目但 Agent 列表还没加载出来：同样不能提交
        let project = Project {
            id: ProjectId::new(),
            name: "demo".into(),
            root_path: "/tmp/demo".into(),
            created_at_ms: 0,
        };
        pane.update(cx, |pane, cx| pane.set_projects(vec![project.clone()], cx));
        submit(cx, "");
        assert!(events.borrow().is_empty());
        assert!(error(cx).unwrap().contains("模型"));

        // 加载完了但一个 Agent 都没装：说清楚缺什么，而不是让人继续等
        let missing = providers().into_iter().map(|p| ProviderInfo { available: false, ..p }).collect();
        pane.update(cx, |pane, cx| pane.set_providers(missing, cx));
        submit(cx, "");
        assert!(events.borrow().is_empty());
        assert_eq!(error(cx).as_deref(), Some(NO_AGENT));

        // 加载完成：预选第一个 Agent 标为默认的模型和它的默认访问模式
        pane.update(cx, |pane, cx| {
            pane.set_providers(providers(), cx);
        });
        submit(cx, "");
        // 发出之后再写的，算接着这个任务说；换了项目才是另一件事
        let another = pane.update(cx, |pane, cx| {
            let mut pick = |choice| {
                let before = pane.draft_number();
                pane.set_draft_project(choice, cx);
                pane.draft_number() != before
            };
            [pick(ProjectChoice::Project(project.id.clone())), pick(ProjectChoice::NoProject)]
        });
        assert_eq!(another, [false, true]);
        match events.borrow().as_slice() {
            [TimelineEvent::StartTask {
                project_id,
                provider_id,
                model,
                reasoning_effort,
                access_mode,
                prompt,
                ..
            }] => {
                assert_eq!(project_id.as_ref(), Some(&project.id));
                assert_eq!(provider_id, &ProviderId::ClaudeCode);
                assert_eq!(model, "smart");
                assert_eq!(reasoning_effort, "");
                assert_eq!(access_mode, "acceptEdits");
                assert_eq!(prompt, "整理依赖");
            }
            other => panic!("unexpected events: {other:?}"),
        }
        pane.read_with(cx, |pane, cx| {
            assert!(pane.composer_error.is_none());
            assert_eq!(pane.composer.read(cx).value(), "");
        });
    }

    #[gpui_kit::test]
    fn not_using_a_project_only_concerns_the_task_being_written(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| events.borrow_mut().push(ev.clone())).detach();
        });
        let act = |cx: &mut TestAppContext, act: &dyn Fn(&mut Window, &mut App)| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                act(window, cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        let pick = |cx: &mut TestAppContext, id: ElementId| {
            act(cx, &|window, cx| window.click("project-picker", cx));
            act(cx, &|window, cx| window.click(id.clone(), cx));
        };
        // 新任务用哪个项目、用不用独立 Worktree、写了什么
        let started = || {
            let events: Vec<TimelineEvent> = events.take();
            match events.as_slice() {
                [TimelineEvent::StartTask { project_id, use_worktree, prompt, .. }] => {
                    (project_id.clone(), *use_worktree, prompt.clone())
                }
                other => panic!("unexpected events: {other:?}"),
            }
        };
        let projects = ["demo", "other"].map(|name| Project {
            id: ProjectId::new(),
            name: name.into(),
            root_path: format!("/tmp/{name}"),
            created_at_ms: 0,
        });
        pane.update(cx, |pane, cx| {
            pane.set_providers(providers(), cx);
            pane.set_projects(projects.to_vec(), cx);
        });
        act(cx, &|window, cx| pane.update(cx, |pane, cx| pane.focus_composer(window, cx)));
        act(cx, &|window, cx| window.click("toggle-worktree", cx));

        // 写到一半改成不使用项目：写了的还在，接着写。除了新任务，什么都没有发生
        act(cx, &|window, cx| window.input("查一下", cx));
        pick(cx, "no-project".into());
        act(cx, &|window, cx| {
            assert!(window.try_find("toggle-worktree").is_none());
            window.input("汇率", cx);
        });
        // 项目列表重新加载，不会把它换回原来的项目
        pane.update(cx, |pane, cx| pane.set_projects(projects.to_vec(), cx));
        act(cx, &|window, cx| window.press("enter", cx));
        assert_eq!(started(), (None, false, "查一下汇率".into()));

        // 选回项目，之前打开的独立 Worktree 也还在
        pick(cx, ("project-row", 1usize).into());
        act(cx, &|window, cx| window.input("修一下", cx));
        act(cx, &|window, cx| window.press("enter", cx));
        assert_eq!(started(), (Some(projects[1].id.clone()), true, "修一下".into()));

        // 选中的项目被移除了，换成剩下的
        pane.update(cx, |pane, cx| pane.set_projects(projects[..1].to_vec(), cx));
        pane.read_with(cx, |pane, _| assert_eq!(pane.draft_project.project(), Some(&projects[0].id)));

        // 一个项目都没有，也可以直接开始
        pane.update(cx, |pane, cx| pane.set_projects(vec![], cx));
        act(cx, &|window, cx| window.input("随便问问", cx));
        act(cx, &|window, cx| window.press("enter", cx));
        assert!(events.borrow().is_empty());
        pane.read_with(cx, |pane, _| assert!(pane.composer_error.as_ref().unwrap().contains("「不使用项目」")));
        pick(cx, "no-project".into());
        pane.read_with(cx, |pane, _| assert_eq!(pane.composer_error, None));
        act(cx, &|window, cx| window.press("enter", cx));
        assert_eq!(started(), (None, false, "随便问问".into()));
    }

    #[gpui_kit::test]
    fn an_unsent_message_waits_above_the_composer_of_its_own_task(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let (here, elsewhere) = (session(), session());
        let show = |cx: &mut TestAppContext, session: Option<&Session>| {
            pane.update(cx, |pane, cx| {
                pane.set_session_snapshot(session.cloned(), vec![], vec![], cx)
            });
        };
        let image = scratch_dir().join("shot.png");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        std::fs::write(&image, "png").unwrap();
        let written = Instant::now();
        // `order` 是第几条发出的
        let fail = |cx: &mut TestAppContext, order: u64, prompt: &str| {
            let unsent = Unsent {
                target: Some(here.id.clone()),
                message: Message {
                    prompt: prompt.into(),
                    attachments: vec![image.to_string_lossy().into_owned()],
                    sent_at: written + Duration::from_secs(order),
                },
                reason: "没有发出去".into(),
            };
            pane.update(cx, |pane, cx| pane.return_unsent(unsent, cx));
        };
        // 画一帧之后：等着处理的消息、输入框里的文字、图片张数
        let look = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.render_frame(cx)).unwrap();
            pane.read_with(cx, |pane, cx| {
                let waiting: Vec<String> = pane.unsent_state().into_iter().map(|(text, _)| text).collect();
                (waiting, pane.composer.read(cx).value().to_string(), pane.attachments.len())
            })
        };
        let put_back = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let ix = pane.unsent_here().next().unwrap().0;
                    pane.put_back(ix, window, cx)
                })
            })
            .unwrap();
        };

        // 不管输入框空不空都不去动它；按发出的顺序排
        show(cx, Some(&here));
        fail(cx, 2, "第二条");
        fail(cx, 1, "第一条");
        assert_eq!(look(cx), (vec!["第一条".into(), "第二条".into()], String::new(), 0));

        // 别的任务那里看不到，也就不会误发给它
        show(cx, Some(&elsewhere));
        assert_eq!(look(cx), (vec![], String::new(), 0));
        show(cx, Some(&here));

        // 放回输入框：文字和图片都回来，正在写的内容还在
        put_back(cx);
        assert_eq!(look(cx), (vec!["第二条".into()], "第一条".into(), 1));
        put_back(cx);
        assert_eq!(look(cx), (vec![], "第一条\n第二条".into(), 2));

        // 那条消息也许已经送到了：从输入框里去掉图片，不能删掉它的文件
        pane.update(cx, |pane, cx| pane.remove_attachment(0, cx));
        assert!(image.exists());

        // 任务被移除了：到「新建任务」页去找
        fail(cx, 3, "第三条");
        pane.update(cx, |pane, cx| pane.forget_session(&here.id, cx));
        assert_eq!(look(cx).0, [""; 0]);
        show(cx, None);
        assert_eq!(look(cx).0, ["第三条"]);
        std::fs::remove_dir_all(image.parent().unwrap()).unwrap();
    }

    #[gpui_kit::test]
    fn draft_choices_follow_the_selected_model(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let key = |provider: ProviderId, model: &str| ModelKey {
            provider,
            model: model.into(),
        };
        let draft = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
                .unwrap();
            pane.read_with(cx, |pane, cx| {
                (
                    pane.draft_model.clone().unwrap().model,
                    pane.draft_effort.clone(),
                    pane.draft_access.clone(),
                    pane.show_effort,
                    pane.model_picker.read(cx).selected().cloned(),
                    pane.access_select.read(cx).selected_value().cloned(),
                )
            })
        };

        pane.update(cx, |pane, cx| {
            pane.set_providers(providers(), cx);
            pane.choose_effort("xhigh".into(), cx);
            pane.choose_access("bypassPermissions".into(), cx);
        });
        let (model, effort, access, show_effort, selected_model, selected_access) = draft(cx);
        assert_eq!((model.as_str(), effort.as_str(), access.as_str()), ("smart", "xhigh", "bypassPermissions"));
        assert!(show_effort);
        assert_eq!(selected_model, Some(key(ProviderId::ClaudeCode, "smart")));
        assert_eq!(selected_access.as_deref(), Some("bypassPermissions"));

        // 同一个 Agent 下换到不支持调节强度的模型：强度清空并隐藏，访问模式保留
        pane.update(cx, |pane, cx| pane.choose_model(key(ProviderId::ClaudeCode, "plain"), cx));
        let (model, effort, access, show_effort, ..) = draft(cx);
        assert_eq!((model.as_str(), effort.as_str(), access.as_str()), ("plain", "", "bypassPermissions"));
        assert!(!show_effort);

        // 换到另一个 Agent：原来的访问模式对它没有意义，回到它自己的默认
        pane.update(cx, |pane, cx| pane.choose_model(key(ProviderId::Codex, "gpt"), cx));
        let (model, effort, access, show_effort, _, selected_access) = draft(cx);
        assert_eq!((model.as_str(), effort.as_str(), access.as_str()), ("gpt", "", "workspace-write"));
        assert!(show_effort);
        assert_eq!(selected_access.as_deref(), Some("workspace-write"));

        // 重新加载 Agent 列表不会覆盖用户手动选的模型
        pane.update(cx, |pane, cx| pane.set_providers(providers(), cx));
        assert_eq!(draft(cx).0, "gpt");
    }

    #[gpui_kit::test]
    fn an_agent_found_later_does_not_replace_the_one_in_use(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        // 先只找到 Codex，过一会儿又找到了排在前面的 Claude
        let agent_after = |cx: &mut TestAppContext, act: &dyn Fn(&mut TimelinePane, &mut Window, &mut Context<TimelinePane>)| {
            let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
            let pane = window.root(cx).unwrap();
            let only_codex = providers().into_iter().map(|p| ProviderInfo { available: p.id == ProviderId::Codex, ..p }).collect();
            pane.update(cx, |pane, cx| pane.set_providers(only_codex, cx));
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                pane.update(cx, |pane, cx| act(pane, window, cx));
            })
            .unwrap();
            pane.update(cx, |pane, cx| {
                pane.set_providers(providers(), cx);
                (pane.draft_model.clone().unwrap().provider, pane.draft_effort.clone(), pane.draft_access.clone())
            })
        };
        // 还没有动过：换成排在前面的
        assert_eq!(agent_after(cx, &|_, _, _| {}).0, ProviderId::ClaudeCode);
        // 正在写，或者已经配好了强度、访问模式：不能写完一发，才发现换了 Agent
        let write = |pane: &mut TimelinePane, window: &mut Window, cx: &mut Context<TimelinePane>| {
            pane.composer.update(cx, |composer, cx| composer.set_value("整理一下", window, cx))
        };
        assert_eq!(agent_after(cx, &write).0, ProviderId::Codex);
        let kept = agent_after(cx, &|pane, _, cx| pane.choose_access("read-only".into(), cx));
        assert_eq!((kept.0, kept.2.as_str()), (ProviderId::Codex, "read-only"));
        let kept = agent_after(cx, &|pane, _, cx| pane.choose_effort("low".into(), cx));
        assert_eq!((kept.0, kept.1.as_str()), (ProviderId::Codex, "low"));
    }

    #[gpui_kit::test]
    fn switching_a_task_to_a_model_without_the_current_effort_clears_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| {
                events.borrow_mut().push(ev.clone())
            })
            .detach();
        });
        let task = Session {
            provider_id: ProviderId::ClaudeCode,
            // 旧任务没指定模型：对应 Agent 标为默认的那个
            model: "default".into(),
            reasoning_effort: "xhigh".into(),
            access_mode: "manual".into(),
            ..session()
        };
        pane.update(cx, |pane, cx| {
            pane.set_providers(providers(), cx);
            pane.set_session_snapshot(Some(task), vec![], vec![], cx);
        });
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        pane.read_with(cx, |pane, cx| {
            // 只列这个任务所属 Agent 的模型，选中项是它实际会用的那个
            let selected = pane.model_picker.read(cx).selected().cloned().unwrap();
            assert_eq!(selected.model, "smart");
            assert_eq!(pane.effort_select.read(cx).selected_value().map(String::as_str), Some("xhigh"));
            assert_eq!(pane.access_select.read(cx).selected_value().map(String::as_str), Some("manual"));
        });

        pane.update(cx, |pane, cx| {
            // 选中已经在用的模型不产生改动
            pane.choose_model(ModelKey { provider: ProviderId::ClaudeCode, model: "smart".into() }, cx);
            pane.choose_model(ModelKey { provider: ProviderId::ClaudeCode, model: "plain".into() }, cx);
            pane.choose_access("acceptEdits".into(), cx);
        });
        match events.borrow().as_slice() {
            [TimelineEvent::UpdateSessionConfig {
                model,
                reasoning_effort,
                access_mode: None,
                ..
            }, TimelineEvent::UpdateSessionConfig {
                model: None,
                reasoning_effort: None,
                access_mode,
                ..
            }] => {
                assert_eq!(model.as_deref(), Some("plain"));
                assert_eq!(reasoning_effort.as_deref(), Some(""));
                assert_eq!(access_mode.as_deref(), Some("acceptEdits"));
            }
            other => panic!("unexpected events: {other:?}"),
        }
    }

    pub(super) fn message(turn: &Turn, payload: TimelineItemPayload) -> TimelineItem {
        TimelineItem {
            id: ItemId::new(),
            session_id: turn.session_id.clone(),
            turn_id: turn.id.clone(),
            payload,
            created_at_ms: 0,
        }
    }

    pub(super) fn question(turn: &Turn) -> TimelineItem {
        let text = turn.user_prompt.clone();
        message(turn, TimelineItemPayload::UserMessage { text, attachments: vec![] })
    }

    pub(super) fn answer(turn: &Turn, text: impl Into<String>) -> TimelineItem {
        message(turn, TimelineItemPayload::AssistantText { text: text.into(), is_streaming: false })
    }

    pub(super) fn turn(task: &Session, prompt: &str, status: TurnStatus) -> Turn {
        Turn {
            id: TurnId::new(),
            session_id: task.id.clone(),
            user_prompt: prompt.into(),
            attachments: vec![],
            checkpoint_ref: None,
            provider_session_id: None,
            status,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        }
    }

    #[gpui_kit::test]
    fn question_ticks_show_and_jump_to_what_was_asked(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let run = |cx: &mut TestAppContext, f: &mut dyn FnMut(&mut Window, &mut App)| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                f(window, cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| window.render_frame(cx)).unwrap();
        };
        // 第 nth 个问题的顶部离可视区顶部多远
        let top_of = |cx: &mut TestAppContext, nth: usize| {
            pane.read_with(cx, |pane, _| {
                let scroll = &pane.scroll_handle;
                let block = pane.questions(&pane.blocks())[nth].0;
                let item = scroll.bounds_for_item(block).unwrap().top();
                f32::from(item + scroll.offset().y - scroll.bounds().top()).round()
            })
        };
        let below = |cx: &mut TestAppContext| {
            pane.read_with(cx, |pane, _| {
                let scroll = &pane.scroll_handle;
                f32::from(scroll.max_offset().y + scroll.offset().y).round()
            })
        };
        let current = |cx: &mut TestAppContext| {
            pane.read_with(cx, |pane, _| pane.current_question(&pane.questions(&pane.blocks())))
        };

        let task = session();
        let long = |name: &str| {
            (1..=60).map(|i| format!("{name}第 {i} 段")).collect::<Vec<_>>().join("\n\n")
        };
        let turns: Vec<Turn> = ["第一个\n问题", "第二个问题", "第三个问题"]
            .iter()
            .map(|prompt| turn(&task, prompt, TurnStatus::Completed))
            .collect();
        let items: Vec<_> = turns
            .iter()
            .flat_map(|t| [question(t), answer(t, long(&t.user_prompt))])
            .collect();
        let last_answer = items[5].clone();
        let stream = |cx: &mut TestAppContext| {
            let delta = CoalescedDelta {
                session_id: last_answer.session_id.clone(),
                turn_id: last_answer.turn_id.clone(),
                item_id: last_answer.id.clone(),
                field: DeltaField::AssistantText,
                delta: format!("\n\n{}", long("新输出")),
                offset: None,
                is_final: false,
            };
            pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![], vec![], vec![delta], cx));
            run(cx, &mut |_, _| {});
        };
        pane.update(cx, |pane, cx| {
            pane.set_session_snapshot(Some(task.clone()), turns.clone(), items, cx)
        });
        run(cx, &mut |_, _| {});
        assert_eq!(current(cx), 2);

        // 鼠标停上去显示那个问题，移开就收起
        run(cx, &mut |window, cx| {
            assert!(window.try_find("question-card").is_none());
            window.hover(("question-tick", 0usize), cx);
            window.render_frame(cx);
            assert_eq!(window.find("question-card").label(), Some("第一个 问题"));
            window.hover(("question-tick", 1usize), cx);
            window.render_frame(cx);
            assert_eq!(window.find("question-card").label(), Some("第二个问题"));
            window.hover("timeline-scroll", cx);
            window.render_frame(cx);
            assert!(window.try_find("question-card").is_none());
        });

        // 点一下，那个问题就到可视区顶部
        for nth in [1usize, 0] {
            run(cx, &mut |window, cx| window.click(("question-tick", nth), cx));
            assert_eq!(top_of(cx, nth), 16.);
            assert_eq!(current(cx), nth);
        }

        // 任务继续输出时留在原处，不被拉回底部
        run(cx, &mut |window, cx| window.click(("question-tick", 1usize), cx));
        stream(cx);
        assert_eq!(top_of(cx, 1), 16.);

        // 自己滚回底部后恢复跟随
        let wheel = |cx: &mut TestAppContext, y: f32| {
            run(cx, &mut |window, cx| {
                window.scroll("timeline-scroll", ScrollDelta::Pixels(point(px(0.), px(y))), cx)
            });
        };
        wheel(cx, -100_000.);
        assert_eq!((below(cx), current(cx)), (0., 2));
        stream(cx);
        assert_eq!(below(cx), 0.);

        // 往上翻着看的时候也不打扰；自己发出新问题则回到底部
        wheel(cx, 300.);
        assert_eq!(below(cx), 300.);
        stream(cx);
        assert!(below(cx) > 300.);
        let next = turn(&task, "第四个问题", TurnStatus::Queued);
        pane.update(cx, |pane, cx| {
            pane.apply_turn_updates(vec![next.clone()], cx);
            pane.apply_stream_updates(vec![question(&next)], vec![], vec![], cx)
        });
        run(cx, &mut |_, _| {});
        assert_eq!((below(cx), current(cx)), (0., 3));
    }

    #[gpui_kit::test]
    fn a_question_card_quotes_the_answer_of_its_own_turn(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let task = session();
        let first = turn(&task, "一", TurnStatus::Running);
        let queued = turn(&task, "二", TurnStatus::Queued);
        // 第二个问题排队时，第一轮还在输出，所以它夹在第一轮的内容中间
        let items = vec![
            question(&first),
            answer(&first, "先看看代码"),
            question(&queued),
            answer(&first, "## 结果\n\n- **改好了** `a.rs`\n- 没有提交"),
            answer(&first, ""),
        ];
        pane.update(cx, |pane, cx| {
            pane.set_session_snapshot(
                Some(task.clone()),
                vec![first.clone(), queued.clone()],
                items,
                cx,
            )
        });
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.answer_excerpt(&first.id), "结果 改好了 a.rs 没有提交");
            assert_eq!(pane.answer_excerpt(&queued.id), "排队中");
        });
    }

    #[test]
    fn effort_menu_reflects_what_the_model_reports() {
        let titles = |m: &ModelInfo| {
            effort_choices(Some(m))
                .into_iter()
                .map(|c| (c.title.to_string(), c.value, c.badge.is_some()))
                .collect::<Vec<_>>()
        };

        // Agent 报告了默认档：标出来，不另加「不指定」
        let with_default = model("a", &["low", "medium", "xhigh"], Some("medium"), false);
        assert_eq!(
            titles(&with_default),
            [
                ("Low".to_string(), "low".to_string(), false),
                ("Medium".to_string(), "medium".to_string(), true),
                ("Extra High".to_string(), "xhigh".to_string(), false),
            ]
        );
        assert_eq!(effective_effort(Some(&with_default), ""), "medium");
        assert_eq!(effective_effort(Some(&with_default), "low"), "low");
        // 存的强度这个模型不支持：按模型默认显示
        assert_eq!(effective_effort(Some(&with_default), "max"), "medium");

        // 没报告默认档：第一项是「不指定」
        let without_default = model("b", &["low", "max"], None, false);
        let rows = titles(&without_default);
        assert_eq!(rows[0], ("默认".to_string(), String::new(), false));
        assert_eq!(rows.len(), 3);
        assert_eq!(effective_effort(Some(&without_default), ""), "");

        // 不支持调节：没有菜单
        assert!(effort_choices(Some(&model("c", &[], None, false))).is_empty());
        assert!(effort_choices(None).is_empty());
    }

    #[test]
    fn unsupported_formats_are_transcoded_to_png() {
        let dir = scratch_dir();
        let tiff = encode(image::ImageFormat::Tiff, 8, 6);
        let path = store_image(
            &dir,
            PastedImage::Clipboard {
                bytes: tiff,
                ext: None,
            },
        )
        .unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        let stored = image::open(&path).unwrap();
        assert_eq!((stored.width(), stored.height()), (8, 6));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reencoding_caps_the_longest_edge() {
        let (bytes, ext) = reencode_image(&encode(image::ImageFormat::Png, 4000, 1000)).unwrap();
        assert_eq!(ext, "png");
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (MAX_IMAGE_EDGE, 500));
    }

    #[test]
    fn copied_files_are_attached_only_when_they_are_images() {
        assert!(is_image_path(Path::new("/tmp/Shot.PNG")));
        assert!(is_image_path(Path::new("/tmp/scan.tiff")));
        assert!(!is_image_path(Path::new("/tmp/notes.md")));
        assert!(!is_image_path(Path::new("/tmp/png")));
    }
}
