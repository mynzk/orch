mod question_rail;

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use agent_protocol::{
    ApprovalDecision, ApprovalId, DeltaField, ItemId, ModelInfo, Project, ProjectId, ProviderId,
    ProviderInfo, Session, SessionId, SessionStatus, SubmitMode, TimelineItem,
    TimelineItemPayload, ToolStatus, Turn, TurnId, TurnStatus,
};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    searchable_list::{SearchableGroup, SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    text::TextView,
    v_flex, ActiveTheme as _, Icon, IconName, Sizable as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::bridge::CoalescedDelta;
use crate::panes::model_picker::{ModelEntry, ModelKey, ModelPicker, ModelPickerEvent, NO_AGENT};

/// 对话内容与输入框所在居中栏的最大宽度
const COLUMN_WIDTH: Pixels = px(720.);
/// 居中栏左右的内边距
const COLUMN_PADDING: Pixels = px(24.);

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
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().min_w_0().truncate().child(self.title.clone()))
                    .when_some(self.badge.clone(), |el, badge| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().muted)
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

fn format_duration(ms: i64) -> String {
    let secs = (ms.max(0) + 500) / 1000;
    match (secs / 3600, secs % 3600 / 60, secs % 60) {
        (0, 0, s) => format!("{s} 秒"),
        (0, m, s) => format!("{m} 分 {s} 秒"),
        (h, m, _) => format!("{h} 小时 {m} 分"),
    }
}

/// 工具调用的一行摘要：优先显示最能说明意图的参数（命令、路径等），否则退回原始 JSON
fn tool_input_summary(input: &serde_json::Value) -> String {
    const KEYS: [&str; 6] = ["command", "file_path", "path", "pattern", "query", "url"];
    KEYS.iter()
        .find_map(|key| input.get(key)?.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| match input {
            serde_json::Value::Object(map) if map.is_empty() => String::new(),
            other => other.to_string(),
        })
}

/// 单张图片的原始字节上限：base64 之后仍低于模型 API 的 5MB 单图限制
const MAX_IMAGE_BYTES: usize = 3_500_000;
/// 超限图片重新编码时的最长边
const MAX_IMAGE_EDGE: u32 = 2000;

/// 一次粘贴带来的一张待保存图片
enum PastedImage {
    /// 剪贴板里的图片数据；`ext` 为 None 表示该格式需先转码
    Clipboard {
        bytes: Vec<u8>,
        ext: Option<&'static str>,
    },
    /// 在访达等处复制的图片文件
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
        project_id: ProjectId,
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
    DeleteProject(ProjectId),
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
        decision: ApprovalDecision,
    },
}

pub struct TimelinePane {
    providers: Vec<ProviderInfo>,
    session: Option<Session>,
    turns: Vec<Turn>,
    items: Vec<TimelineItem>,
    item_index: HashMap<ItemId, usize>,
    /// 它的第 n 个子元素就是 `items` 里的第 n 项
    scroll_handle: ScrollHandle,
    /// 有新内容时是否跟着滚到底。往上翻或跳到某个问题后停止，回到底部时恢复
    follow_bottom: bool,
    /// 鼠标停在左侧第几个问题的横条上
    hovered_question: Option<usize>,
    composer: Entity<TextareaState>,
    /// 已粘贴、尚未随指令发出的图片
    attachments: Vec<PathBuf>,
    /// 输入框上方的一行错误提示（图片保存失败、未选项目等）
    composer_error: Option<SharedString>,
    attachments_dir: PathBuf,
    projects: Vec<Project>,
    /// 当前任务工作目录所在的 Git 分支
    branch: Option<String>,
    // 以下几项只在「新建任务」页（session 为 None）生效
    draft_project: Option<ProjectId>,
    /// Agent 列表加载出来之前为 None
    draft_model: Option<ModelKey>,
    /// 用户手动选过模型后，重新加载 Agent 列表时不再改回默认
    draft_model_touched: bool,
    draft_effort: String,
    draft_access: String,
    draft_worktree: bool,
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
                .placeholder("描述你想让 Agent 做的事…")
                .submit_on_enter(true)
        });

        // 模型、强度和访问模式的内容都来自 daemon 报告的 Agent 能力，加载出来之前是空的
        let model_picker = cx.new(|cx| ModelPicker::new(window, cx));
        let effort_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx));
        let access_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));

        let sub_enter = cx.subscribe_in(&composer, window, |this, state, ev, window, cx| {
            if let InputEvent::PressEnter { secondary, shift } = ev {
                if *shift {
                    return;
                }
                let text = state.read(cx).value().to_string();
                let mode = if *secondary {
                    SubmitMode::SteerInterrupt
                } else {
                    SubmitMode::NormalOrQueue
                };
                if this.submit_text(text, mode, cx) {
                    state.update(cx, |s, cx| s.set_value("", window, cx));
                }
            }
        });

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
            |this, _, ev: &SelectEvent<SearchableVec<SearchableGroup<Choice<String>>>>, _, cx| {
                if let SelectEvent::Confirm(Some(effort)) = ev {
                    this.choose_effort(effort.clone(), cx);
                }
            },
        );

        let sub_access = cx.subscribe_in(
            &access_select,
            window,
            |this, _, ev: &SelectEvent<Vec<Choice<String>>>, _, cx| {
                if let SelectEvent::Confirm(Some(mode)) = ev {
                    this.choose_access(mode.clone(), cx);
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
            hovered_question: None,
            composer,
            attachments: Vec::new(),
            composer_error: None,
            attachments_dir,
            projects: Vec::new(),
            branch: None,
            draft_project: None,
            draft_model: None,
            draft_model_touched: false,
            draft_effort: String::new(),
            draft_access: String::new(),
            draft_worktree: false,
            model_picker,
            effort_select,
            access_select,
            show_effort: false,
            needs_select_sync: false,
            _subscriptions: vec![sub_enter, sub_model, sub_effort, sub_access],
        }
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        let handle = self.composer.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn set_providers(&mut self, providers: Vec<ProviderInfo>, cx: &mut Context<Self>) {
        self.providers = providers;

        // 新建任务页的预选：第一个可用的 Agent 的默认模型。
        // 用户手动选过、且选的模型还在，就不动它。
        let still_listed = self.draft_model.as_ref().is_some_and(|key| {
            self.provider(&key.provider)
                .is_some_and(|p| p.available && p.models.iter().any(|m| m.id == key.model))
        });
        if !self.draft_model_touched || !still_listed {
            self.draft_model = self.providers.iter().find(|p| p.available).and_then(|p| {
                resolve_model(p, "").map(|m| ModelKey {
                    provider: p.id.clone(),
                    model: m.id.clone(),
                })
            });
        }
        self.normalize_draft();
        self.needs_select_sync = true;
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
            None => self.draft_effort = effort,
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
            None => self.draft_access = mode,
        }
    }

    pub fn set_projects(&mut self, projects: Vec<Project>, cx: &mut Context<Self>) {
        let still_exists = self
            .draft_project
            .as_ref()
            .is_some_and(|pid| projects.iter().any(|p| &p.id == pid));
        if !still_exists {
            self.draft_project = projects.first().map(|p| p.id.clone());
        }
        self.projects = projects;
        cx.notify();
    }

    pub fn set_draft_project(&mut self, project_id: Option<ProjectId>, cx: &mut Context<Self>) {
        self.draft_project = project_id;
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
        self.session = session;
        self.turns = turns;
        self.items = items;
        self.rebuild_index();
        self.needs_select_sync = true;
        self.hovered_question = None;
        self.follow_bottom = true;
        cx.notify();
    }

    pub fn update_session_meta(&mut self, session: Session, cx: &mut Context<Self>) {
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
        let mut changed = false;
        for t in turns {
            if t.session_id != active_id {
                continue;
            }
            if let Some(existing) = self.turns.iter_mut().find(|cur| cur.id == t.id) {
                *existing = t;
            } else {
                self.turns.push(t);
            }
            changed = true;
        }
        if changed {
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
        let mut dirty = false;

        for item in added {
            if item.session_id != active_id || self.item_index.contains_key(&item.id) {
                continue;
            }
            // 刚发出一个问题：不管之前翻到了哪里，都回到底部看它
            if matches!(item.payload, TimelineItemPayload::UserMessage { .. }) {
                self.follow_bottom = true;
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
            match (&mut item.payload, d.field) {
                (
                    TimelineItemPayload::Thinking { text, is_streaming },
                    DeltaField::ThinkingText,
                ) => {
                    text.push_str(&d.delta);
                    if d.is_final {
                        *is_streaming = false;
                    }
                    dirty = true;
                }
                (
                    TimelineItemPayload::AssistantText { text, is_streaming },
                    DeltaField::AssistantText,
                ) => {
                    text.push_str(&d.delta);
                    if d.is_final {
                        *is_streaming = false;
                    }
                    dirty = true;
                }
                (TimelineItemPayload::ToolCall { output, .. }, DeltaField::ToolOutput) => {
                    output.get_or_insert_with(String::new).push_str(&d.delta);
                    dirty = true;
                }
                _ => {}
            }
        }

        if dirty {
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
                let Some(project_id) = self.draft_project.clone() else {
                    self.composer_error = Some("请先在下方选择或打开一个项目".into());
                    cx.notify();
                    return false;
                };
                let Some(model) = self.draft_model.clone() else {
                    self.composer_error = Some(if self.providers.is_empty() {
                        "模型列表还在加载，请稍候再试".into()
                    } else {
                        NO_AGENT.into()
                    });
                    cx.notify();
                    return false;
                };
                TimelineEvent::StartTask {
                    project_id,
                    provider_id: model.provider,
                    model: model.model,
                    reasoning_effort: self.draft_effort.clone(),
                    access_mode: self.draft_access.clone(),
                    use_worktree: self.draft_worktree,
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

    fn take_attachments(&mut self) -> Vec<String> {
        std::mem::take(&mut self.attachments)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    /// 输入框的粘贴钩子：剪贴板里是图片（或图片文件）时收为附件并返回 true，
    /// 否则返回 false 交还给输入框按文本粘贴
    fn handle_paste(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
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
                ClipboardEntry::ExternalPaths(paths) => images.extend(
                    paths
                        .paths()
                        .iter()
                        .filter(|p| is_image_path(p))
                        .cloned()
                        .map(PastedImage::File),
                ),
                ClipboardEntry::String(_) => {}
            }
        }
        if images.is_empty() {
            return false;
        }

        self.composer_error = None;
        cx.notify();
        let dir = self.attachments_dir.clone();
        let save = cx.background_executor().spawn(async move {
            images
                .into_iter()
                .map(|image| store_image(&dir, image))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let results = save.await;
            let _ = this.update(cx, |this, cx| {
                for res in results {
                    match res {
                        Ok(path) => this.attachments.push(path),
                        Err(e) => {
                            tracing::warn!("failed to attach pasted image: {e:#}");
                            this.composer_error = Some(format!("图片添加失败：{e}").into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn remove_attachment(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.attachments.len() {
            let path = self.attachments.remove(ix);
            let _ = std::fs::remove_file(path);
            cx.notify();
        }
    }

    /// 一轮的状态或耗时
    fn turn_label(&self, turn_id: &TurnId) -> Option<String> {
        let turn = self.turns.iter().find(|t| &t.id == turn_id)?;
        let elapsed = turn
            .finished_at_ms
            .map(|end| format_duration(end - turn.created_at_ms));
        Some(match (turn.status, elapsed) {
            (TurnStatus::Queued, _) => "排队中".to_string(),
            (TurnStatus::Running, _) => "运行中…".to_string(),
            (TurnStatus::WaitingApproval, _) => "等待审批…".to_string(),
            (TurnStatus::Completed, Some(t)) => format!("用时 {t}"),
            (TurnStatus::Completed, None) => "已完成".to_string(),
            (TurnStatus::Failed, Some(t)) => format!("失败 · 用时 {t}"),
            (TurnStatus::Failed, None) => "失败".to_string(),
            (TurnStatus::Cancelled, _) => "已取消".to_string(),
        })
    }

    /// 用户消息之后的分隔线：显示这一轮的状态或耗时
    fn render_turn_status(&self, turn_id: &TurnId, cx: &mut Context<Self>) -> Option<AnyElement> {
        let label = self.turn_label(turn_id)?;
        let line = || div().flex_1().h(px(1.)).bg(cx.theme().border);
        Some(
            h_flex()
                .gap_3()
                .items_center()
                .child(line())
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                )
                .child(line())
                .into_any_element(),
        )
    }

    fn render_item(&self, item: &TimelineItem, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;

        match &item.payload {
            TimelineItemPayload::UserMessage { text, attachments } => {
                let sess_id = item.session_id.clone();
                let turn_id = item.turn_id.clone();
                v_flex()
                    .items_end()
                    .gap_1p5()
                    .when(!attachments.is_empty(), |el| {
                        el.child(h_flex().gap_2().flex_wrap().justify_end().children(
                            attachments.iter().enumerate().map(|(ix, raw)| {
                                let path = PathBuf::from(raw);
                                div()
                                    .id(SharedString::from(format!(
                                        "att-{}-{ix}",
                                        item.id.as_str()
                                    )))
                                    .cursor_pointer()
                                    .child(thumbnail(&path, 96., border))
                                    .on_click(move |_, _, cx| cx.open_with_system(&path))
                            }),
                        ))
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .items_center()
                            .justify_end()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "rewind-{}",
                                    item.id.as_str()
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Undo2)
                                .tooltip("回退到此轮之前")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(TimelineEvent::RewindToTurn {
                                        session_id: sess_id.clone(),
                                        turn_id: turn_id.clone(),
                                    });
                                })),
                            )
                            .child(
                                div()
                                    .max_w(relative(0.85))
                                    .px_3()
                                    .py_2()
                                    .rounded_xl()
                                    .bg(muted)
                                    .text_sm()
                                    .child(text.clone()),
                            ),
                    )
                    .into_any_element()
            }
            TimelineItemPayload::Thinking { text, is_streaming } => v_flex()
                .pl_3()
                .gap_0p5()
                .border_l_2()
                .border_color(border)
                .text_xs()
                .text_color(muted_fg)
                .when(*is_streaming, |el| el.child("思考中…"))
                .child(text.clone())
                .into_any_element(),
            TimelineItemPayload::AssistantText { text, .. } => div()
                .text_sm()
                .child(
                    TextView::markdown(
                        SharedString::from(format!("md-{}", item.id.as_str())),
                        text.clone(),
                    )
                    .selectable(true),
                )
                .into_any_element(),
            TimelineItemPayload::ToolCall {
                tool_name,
                input,
                status,
                output,
                ..
            } => {
                let status_color = match status {
                    ToolStatus::Running => cx.theme().warning,
                    ToolStatus::Succeeded => cx.theme().success,
                    ToolStatus::Failed => cx.theme().danger,
                };
                let summary: String = tool_input_summary(input).chars().take(200).collect();
                let preview = output
                    .as_deref()
                    .map(|s| s.trim().chars().take(300).collect::<String>())
                    .unwrap_or_default();

                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(status_color),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(tool_name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(muted_fg)
                                    .child(summary),
                            ),
                    )
                    .when(!preview.is_empty(), |el| {
                        el.child(
                            div()
                                .ml_3p5()
                                .px_2()
                                .py_1p5()
                                .rounded_md()
                                .bg(muted)
                                .text_xs()
                                .text_color(muted_fg)
                                .child(preview),
                        )
                    })
                    .into_any_element()
            }
            TimelineItemPayload::ApprovalRequest {
                approval_id,
                tool_name,
                description,
                decision,
            } => {
                let aid1 = approval_id.clone();
                let aid2 = approval_id.clone();
                let aid3 = approval_id.clone();
                let status_label = match decision {
                    ApprovalDecision::Pending => None,
                    ApprovalDecision::AllowOnce => Some(("已允许本次", cx.theme().success)),
                    ApprovalDecision::AllowSession => {
                        Some(("本会话始终允许", cx.theme().success))
                    }
                    ApprovalDecision::Deny => Some(("已拒绝", cx.theme().danger)),
                };

                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded_xl()
                    .border_1()
                    .border_color(if *decision == ApprovalDecision::Pending {
                        cx.theme().info
                    } else {
                        border
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(Icon::new(Lucide::ShieldCheck).small())
                                    .child(format!("请求使用工具：{tool_name}")),
                            )
                            .when_some(status_label, |el, (lbl, color)| {
                                el.child(div().text_xs().text_color(color).child(lbl))
                            }),
                    )
                    .child(div().text_xs().text_color(muted_fg).child(description.clone()))
                    .when(*decision == ApprovalDecision::Pending, |el| {
                        el.child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "allow-once-{}",
                                        approval_id.as_str()
                                    )))
                                    .primary()
                                    .xsmall()
                                    .label("允许本次")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(TimelineEvent::ResolveApproval {
                                            approval_id: aid1.clone(),
                                            decision: ApprovalDecision::AllowOnce,
                                        });
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "allow-sess-{}",
                                        approval_id.as_str()
                                    )))
                                    .secondary()
                                    .xsmall()
                                    .label("始终允许")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(TimelineEvent::ResolveApproval {
                                            approval_id: aid2.clone(),
                                            decision: ApprovalDecision::AllowSession,
                                        });
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "deny-{}",
                                        approval_id.as_str()
                                    )))
                                    .danger()
                                    .xsmall()
                                    .label("拒绝")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(TimelineEvent::ResolveApproval {
                                            approval_id: aid3.clone(),
                                            decision: ApprovalDecision::Deny,
                                        });
                                    })),
                                ),
                        )
                    })
                    .into_any_element()
            }
            TimelineItemPayload::SystemNotice { level, message } => div()
                .text_xs()
                .text_color(match level.as_str() {
                    "error" => cx.theme().danger,
                    "warn" => cx.theme().warning,
                    _ => muted_fg,
                })
                .child(message.clone())
                .into_any_element(),
        }
    }

    /// 输入卡片下方的一个小选项：新建任务页用来选项目、Agent 等
    fn chip(id: impl Into<ElementId>, active: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let muted = cx.theme().muted;
        h_flex()
            .id(id)
            .h(px(26.))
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
                .px_1()
                .gap_1()
                .flex_wrap()
                .items_center()
                .children(self.projects.iter().map(|proj| {
                    let active = self.draft_project.as_ref() == Some(&proj.id);
                    let pid_sel = proj.id.clone();
                    let pid_del = proj.id.clone();
                    Self::chip(
                        SharedString::from(format!("proj-{}", proj.id.as_str())),
                        active,
                        cx,
                    )
                    .child(Icon::new(IconName::Folder).xsmall())
                    .child(proj.name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.draft_project = Some(pid_sel.clone());
                        this.composer_error = None;
                        cx.notify();
                    }))
                    // 删除入口只挂在已选中的项目上，避免误触
                    .when(active, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("del-proj-{}", proj.id.as_str())))
                                .px_0p5()
                                .rounded_sm()
                                .text_color(muted_fg)
                                .hover(|style| style.text_color(cx.theme().danger))
                                .child(Icon::new(IconName::Close).xsmall())
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(TimelineEvent::DeleteProject(pid_del.clone()));
                                })),
                        )
                    })
                }))
                .child(
                    Self::chip("open-folder-chip", false, cx)
                        .child(Icon::new(Lucide::FolderPlus).xsmall())
                        .child("打开文件夹…")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(TimelineEvent::OpenFolder))),
                )
                .child(div().flex_1())
                .child(
                    Self::chip("toggle-worktree", self.draft_worktree, cx)
                        .child(Icon::new(Lucide::GitBranch).xsmall())
                        .child(if self.draft_worktree {
                            "独立 Worktree ✓"
                        } else {
                            "独立 Worktree"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.draft_worktree = !this.draft_worktree;
                            cx.notify();
                        })),
                );
        };

        let project = self
            .projects
            .iter()
            .find(|p| p.id == sess.project_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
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
                    .when(is_running, |el| el.child(Spinner::new().xsmall())),
            )
    }

    /// 输入区：圆角卡片（附件 + 文本框 + 控件行）加一行页脚
    fn render_composer(&self, cx: &mut Context<Self>) -> Div {
        let border = cx.theme().border;
        let is_running = self.session.as_ref().is_some_and(|s| {
            s.status == SessionStatus::Running || s.status == SessionStatus::WaitingApproval
        });
        let running_turn = self.active_running_turn();
        let pane = cx.weak_entity();
        let submit = |mode: SubmitMode| {
            move |this: &mut Self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                let val = this.composer.read(cx).value().to_string();
                if this.submit_text(val, mode, cx) {
                    this.composer
                        .update(cx, |s, cx| s.set_value("", window, cx));
                }
            }
        };

        let card = v_flex()
            .w_full()
            .rounded_xl()
            .border_1()
            .border_color(border)
            // 有背景图片时输入框略微透出一点，但仍以可读为先
            .bg(crate::settings::panel_bg(cx.theme().background, 0.85, cx))
            .when(!self.attachments.is_empty(), |el| {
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
                ))
            })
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
                div().px_1().pt_1().child(
                    Textarea::new(&self.composer)
                        .appearance(false)
                        .on_paste(move |item, _, cx| {
                            pane.update(cx, |this, cx| this.handle_paste(item, cx))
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
            .child(card)
            .child(self.render_footer(is_running, cx))
    }
}

impl Render for TimelinePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.needs_select_sync {
            self.sync_select_states(window, cx);
        }
        let composer = self.render_composer(cx);
        let root = v_flex().flex_1().min_w_0().h_full();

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

        let at_bottom = -self.scroll_handle.offset().y >= self.scroll_handle.max_offset().y - px(1.);
        if at_bottom {
            self.follow_bottom = true;
        }
        // 每次渲染都贴住底部，而不是只在收到新内容时滚一次：
        // Markdown 是异步解析的，内容要晚一帧才会撑高
        if self.follow_bottom {
            self.scroll_handle.scroll_to_bottom();
        }

        let messages: Vec<_> = self
            .items
            .iter()
            .map(|item| {
                let status = matches!(item.payload, TimelineItemPayload::UserMessage { .. })
                    .then(|| self.render_turn_status(&item.turn_id, cx))
                    .flatten();
                column()
                    .flex_shrink_0()
                    .gap_4()
                    .child(self.render_item(item, cx))
                    .children(status)
            })
            .collect();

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
                        }))
                        .children(messages),
                )
                .children(self.render_question_rail(cx)),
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

    fn scratch_dir() -> PathBuf {
        std::env::temp_dir().join(format!("agent-orch-test-{}", uuid::Uuid::new_v4()))
    }

    fn session() -> Session {
        Session {
            id: SessionId::new(),
            project_id: ProjectId::new(),
            title: "t".into(),
            provider_id: ProviderId::ClaudeCode,
            model: "smart".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            worktree_path: None,
            provider_session_id: None,
            status: SessionStatus::Idle,
            created_at_ms: 0,
            updated_at_ms: 0,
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
        pane.update(cx, |pane, cx| pane.set_providers(providers(), cx));
        submit(cx, "");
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
                assert_eq!(project_id, &project.id);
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

    fn message(turn: &Turn, payload: TimelineItemPayload) -> TimelineItem {
        TimelineItem {
            id: ItemId::new(),
            session_id: turn.session_id.clone(),
            turn_id: turn.id.clone(),
            payload,
            created_at_ms: 0,
        }
    }

    fn question(turn: &Turn) -> TimelineItem {
        let text = turn.user_prompt.clone();
        message(turn, TimelineItemPayload::UserMessage { text, attachments: vec![] })
    }

    fn answer(turn: &Turn, text: impl Into<String>) -> TimelineItem {
        message(turn, TimelineItemPayload::AssistantText { text: text.into(), is_streaming: false })
    }

    fn turn(task: &Session, prompt: &str, status: TurnStatus) -> Turn {
        Turn {
            id: TurnId::new(),
            session_id: task.id.clone(),
            user_prompt: prompt.into(),
            attachments: vec![],
            checkpoint_ref: None,
            provider_session_id: None,
            status,
            created_at_ms: 0,
            finished_at_ms: None,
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
        // 第 ix 项的顶部离可视区顶部多远
        let top_of = |cx: &mut TestAppContext, ix: usize| {
            pane.read_with(cx, |pane, _| {
                let scroll = &pane.scroll_handle;
                let item = scroll.bounds_for_item(ix).unwrap().top();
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
            pane.read_with(cx, |pane, _| pane.current_question(&pane.questions()))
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
        for (nth, item) in [(1usize, 2), (0, 0)] {
            run(cx, &mut |window, cx| window.click(("question-tick", nth), cx));
            assert_eq!(top_of(cx, item), 16.);
            assert_eq!(current(cx), nth);
        }

        // 任务继续输出时留在原处，不被拉回底部
        run(cx, &mut |window, cx| window.click(("question-tick", 1usize), cx));
        stream(cx);
        assert_eq!(top_of(cx, 2), 16.);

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
    fn tool_calls_are_summarised_by_their_most_telling_argument() {
        let summary = |v: serde_json::Value| tool_input_summary(&v);
        assert_eq!(summary(serde_json::json!({"command": "ls", "timeout": 5})), "ls");
        assert_eq!(summary(serde_json::json!({"file_path": "/a/b.rs"})), "/a/b.rs");
        assert_eq!(summary(serde_json::json!({})), "");
        assert_eq!(summary(serde_json::json!({"n": 1})), r#"{"n":1}"#);
        assert_eq!(format_duration(538_000), "8 分 58 秒");
        assert_eq!(format_duration(900), "1 秒");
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
