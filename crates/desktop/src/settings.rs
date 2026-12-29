//! 设置页：桌面端自己的偏好（外观、主界面背景图片），以及一眼能看清的运行状态
//! （Agent、daemon、数据目录）。
//!
//! 偏好存放在数据目录下的 `desktop-settings.json`，背景图片复制到 `backgrounds/` 里，
//! 与 daemon 的数据放在一起。
use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use agent_protocol::{Project, ProjectId, ProviderInfo};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    slider::{Slider, SliderEvent, SliderState},
    v_flex, ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, Theme, ThemeMode,
    TitleBar,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::panes::model_picker::ModelKey;
use crate::panes::sidebar::SIDEBAR_WIDTH;
use crate::workspace::HEADER_HEIGHT;

actions!(agent_orch, [CloseSettings]);

const SETTINGS_FILE: &str = "desktop-settings.json";
const BACKGROUNDS_DIR: &str = "backgrounds";

/// 背景图片浓度（图片本身的不透明度）的取值范围和默认值
const MIN_STRENGTH: f32 = 0.05;
const MAX_STRENGTH: f32 = 1.0;
const DEFAULT_STRENGTH: f32 = 0.35;
/// 背景图片最长边超过这个像素数就先缩小再保存，免得每帧铺一张巨图
const MAX_BACKGROUND_EDGE: u32 = 3840;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    System,
    #[default]
    Light,
    Dark,
}

impl Appearance {
    const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    fn id(self) -> &'static str {
        match self {
            Appearance::System => "system",
            Appearance::Light => "light",
            Appearance::Dark => "dark",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    fn label(self) -> &'static str {
        match self {
            Appearance::System => "跟随系统",
            Appearance::Light => "浅色",
            Appearance::Dark => "深色",
        }
    }
}

/// 桌面端偏好，作为全局状态挂在应用上
#[derive(Debug, Clone)]
pub struct DesktopSettings {
    pub appearance: Appearance,
    /// 背景图片在 `backgrounds/` 目录里的文件名
    background: Option<String>,
    background_strength: f32,
    /// 模型选择器里加了星的模型，按收藏的先后排列
    favorite_models: Vec<ModelKey>,
    /// 数据目录；为 None 时（测试里）不落盘
    data_dir: Option<PathBuf>,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            background: None,
            background_strength: DEFAULT_STRENGTH,
            favorite_models: Vec::new(),
            data_dir: None,
        }
    }
}

impl Global for DesktopSettings {}

impl DesktopSettings {
    /// 读取已保存的偏好；文件不存在或内容损坏时用默认值，不影响启动
    pub fn load(data_dir: &Path) -> Self {
        let mut settings = std::fs::read_to_string(data_dir.join(SETTINGS_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .map(|value| Self::from_json(&value))
            .unwrap_or_default();
        settings.data_dir = Some(data_dir.to_path_buf());
        // 图片文件被手动删掉了就当作没设过
        if settings.background_path().is_some_and(|path| !path.is_file()) {
            settings.background = None;
        }
        settings
    }

    fn from_json(value: &serde_json::Value) -> Self {
        let text = |key: &str| value.get(key).and_then(|v| v.as_str());
        Self {
            appearance: text("appearance")
                .and_then(Appearance::from_id)
                .unwrap_or_default(),
            // 只认文件名，不让设置文件指到数据目录之外
            background: text("background")
                .filter(|name| {
                    !name.is_empty() && Path::new(name).file_name().is_some_and(|f| f == *name)
                })
                .map(str::to_string),
            background_strength: value
                .get("background_strength")
                .and_then(|v| v.as_f64())
                .map(|v| (v as f32).clamp(MIN_STRENGTH, MAX_STRENGTH))
                .unwrap_or(DEFAULT_STRENGTH),
            // 认不出来的条目跳过，不影响其余的
            favorite_models: value
                .get("favorite_models")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    Some(ModelKey {
                        provider: serde_json::from_value(item.get("provider")?.clone()).ok()?,
                        model: item.get("model")?.as_str()?.to_string(),
                    })
                })
                .collect(),
            data_dir: None,
        }
    }

    fn save(&self) {
        let Some(dir) = &self.data_dir else { return };
        let favorite_models: Vec<_> = self
            .favorite_models
            .iter()
            .map(|key| serde_json::json!({ "provider": key.provider, "model": key.model }))
            .collect();
        let body = serde_json::json!({
            "appearance": self.appearance.id(),
            "background": self.background,
            // 按百分比取整再存，避免 0.800000011920929 这样的浮点尾巴
            "background_strength": (f64::from(self.background_strength) * 100.).round() / 100.,
            "favorite_models": favorite_models,
        });
        let result = std::fs::create_dir_all(dir).and_then(|_| {
            std::fs::write(
                dir.join(SETTINGS_FILE),
                serde_json::to_string_pretty(&body).unwrap_or_default(),
            )
        });
        if let Err(e) = result {
            tracing::warn!("failed to save desktop settings: {e}");
        }
    }

    fn backgrounds_dir(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|dir| dir.join(BACKGROUNDS_DIR))
    }

    fn background_path(&self) -> Option<PathBuf> {
        Some(self.backgrounds_dir()?.join(self.background.as_ref()?))
    }

    pub fn appearance(cx: &App) -> Appearance {
        cx.try_global::<Self>()
            .map(|s| s.appearance)
            .unwrap_or_default()
    }

    pub fn data_dir(cx: &App) -> Option<PathBuf> {
        cx.try_global::<Self>().and_then(|s| s.data_dir.clone())
    }

    /// 主界面的背景图片及其浓度；没设置时为 None
    pub fn background(cx: &App) -> Option<(PathBuf, f32)> {
        let settings = cx.try_global::<Self>()?;
        Some((settings.background_path()?, settings.background_strength))
    }

    /// 切换外观：立即生效并记住
    pub fn set_appearance(appearance: Appearance, window: &mut Window, cx: &mut App) {
        let settings = cx.default_global::<Self>();
        settings.appearance = appearance;
        settings.save();
        apply_appearance(window, cx);
    }

    pub fn is_favorite_model(key: &ModelKey, cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|s| s.favorite_models.contains(key))
    }

    /// 收藏或取消收藏一个模型，立即记住
    pub fn toggle_favorite_model(key: &ModelKey, cx: &mut App) {
        let settings = cx.default_global::<Self>();
        match settings.favorite_models.iter().position(|k| k == key) {
            Some(ix) => {
                settings.favorite_models.remove(ix);
            }
            None => settings.favorite_models.push(key.clone()),
        }
        settings.save();
    }

    /// 换上（或移除）背景图片，上一张的文件随之删除
    fn set_background(name: Option<String>, cx: &mut App) {
        let settings = cx.default_global::<Self>();
        let previous = settings.background_path();
        settings.background = name;
        settings.save();
        let current = settings.background_path();
        if let Some(previous) = previous.filter(|p| Some(p) != current.as_ref()) {
            let _ = std::fs::remove_file(previous);
        }
        cx.refresh_windows();
    }

    /// 调整背景浓度。拖动过程中只更新界面，松手（`persist`）时才写盘
    fn set_background_strength(strength: f32, persist: bool, cx: &mut App) {
        let settings = cx.default_global::<Self>();
        settings.background_strength = strength.clamp(MIN_STRENGTH, MAX_STRENGTH);
        if persist {
            settings.save();
        }
        cx.refresh_windows();
    }
}

/// 按当前偏好设置主题。「跟随系统」时取窗口此刻的系统外观，
/// 系统外观变化时由窗口上的监听再调一次。
pub fn apply_appearance(window: &mut Window, cx: &mut App) {
    match DesktopSettings::appearance(cx) {
        Appearance::System => Theme::sync_system_appearance(Some(window), cx),
        Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
}

/// 设了背景图片时，面板的底色要透出后面的图片：`opacity` 是有图片时保留的不透明度
pub fn panel_bg(color: Hsla, opacity: f32, cx: &App) -> Hsla {
    if DesktopSettings::background(cx).is_some() {
        color.opacity(opacity)
    } else {
        color
    }
}

/// 把用户选的图片存进 `dir`，返回文件名。
/// 常见格式且尺寸合适的原样复制；其余的（BMP/TIFF、动图、超大图）转成静态图再存。
fn import_background(source: &Path, dir: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(source)?;
    let decoded = image::load_from_memory(&bytes)?;
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let passthrough = match ext.as_deref() {
        Some("png") => Some("png"),
        Some("jpg" | "jpeg") => Some("jpg"),
        Some("webp") => Some("webp"),
        _ => None,
    };
    let oversized = decoded.width().max(decoded.height()) > MAX_BACKGROUND_EDGE;

    let (bytes, ext) = match passthrough {
        Some(ext) if !oversized => (bytes, ext),
        _ => {
            let decoded = if oversized {
                decoded.resize(
                    MAX_BACKGROUND_EDGE,
                    MAX_BACKGROUND_EDGE,
                    image::imageops::FilterType::Triangle,
                )
            } else {
                decoded
            };
            let mut out = Cursor::new(Vec::new());
            if decoded.color().has_alpha() {
                decoded.write_to(&mut out, image::ImageFormat::Png)?;
                (out.into_inner(), "png")
            } else {
                image::DynamicImage::ImageRgb8(decoded.to_rgb8())
                    .write_to(&mut out, image::ImageFormat::Jpeg)?;
                (out.into_inner(), "jpg")
            }
        }
    };

    std::fs::create_dir_all(dir)?;
    // 每次用新文件名：界面按路径缓存图片，同名覆盖会一直显示旧图
    let name = format!("{}.{ext}", uuid::Uuid::new_v4());
    std::fs::write(dir.join(&name), bytes)?;
    Ok(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Appearance,
    Agents,
    Projects,
    About,
}

impl Category {
    const ALL: [Category; 4] = [Category::Appearance, Category::Agents, Category::Projects, Category::About];

    fn id(self) -> &'static str {
        match self {
            Category::Appearance => "appearance",
            Category::Agents => "agents",
            Category::Projects => "projects",
            Category::About => "about",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Category::Appearance => "外观",
            Category::Agents => "Agent",
            Category::Projects => "项目",
            Category::About => "关于",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Category::Appearance => IconName::Palette,
            Category::Agents => IconName::Bot,
            Category::Projects => IconName::Folder,
            Category::About => IconName::Info,
        }
    }
}

/// 一行设置：左边标题 + 说明，右边控件
struct Row {
    title: SharedString,
    description: SharedString,
    /// 说明文字是否是出错提示
    is_error: bool,
    control: AnyElement,
}

impl Row {
    fn new(
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        control: impl IntoElement,
    ) -> Self {
        Self {
            title: title.into(),
            description: description.into(),
            is_error: false,
            control: control.into_any_element(),
        }
    }
}

/// 搜索时一行是否命中：分类名、标题或说明里包含关键字（不分大小写）
fn row_matches(query: &str, category: &str, title: &str, description: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || [category, title, description]
            .iter()
            .any(|text| text.to_lowercase().contains(&query))
}

#[derive(Debug, Clone)]
pub enum SettingsEvent {
    /// 回到主界面
    Back,
    /// 用户要移除一个项目（尚未确认）
    RemoveProject(ProjectId),
}

/// 设置页。由工作区长期持有，连接状态和 Agent 列表变化时实时刷新。
pub struct SettingsView {
    focus_handle: FocusHandle,
    category: Category,
    search: Entity<InputState>,
    strength: Entity<SliderState>,
    providers: Vec<ProviderInfo>,
    /// Agent 列表是否已经从 daemon 拿到过
    providers_loaded: bool,
    projects: Vec<Project>,
    /// 正在移除的。要先备份再删掉各个 Worktree，任务多时可能要好几分钟
    removing: HashSet<ProjectId>,
    connection: (Hsla, SharedString),
    /// 为什么没连上 daemon
    connection_problem: Option<SharedString>,
    /// 正在把选中的图片复制进数据目录
    importing_background: bool,
    background_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索设置"));
        let current = DesktopSettings::background(cx)
            .map(|(_, strength)| strength)
            .unwrap_or(DEFAULT_STRENGTH);
        let strength = cx.new(|_| {
            SliderState::new()
                .min(MIN_STRENGTH * 100.)
                .max(MAX_STRENGTH * 100.)
                .step(5.)
                .default_value(current * 100.)
        });
        let subscriptions = vec![
            cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&strength, |_, _, ev: &SliderEvent, cx| {
                let (value, persist) = match ev {
                    SliderEvent::Change(value) => (value.start(), false),
                    SliderEvent::Release(value) => (value.start(), true),
                };
                DesktopSettings::set_background_strength(value / 100., persist, cx);
                cx.notify();
            }),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            category: Category::Appearance,
            search,
            strength,
            providers: Vec::new(),
            providers_loaded: false,
            projects: Vec::new(),
            removing: HashSet::new(),
            connection: (gpui_kit::transparent_black(), SharedString::default()),
            connection_problem: None,
            importing_background: false,
            background_error: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_providers(&mut self, providers: Vec<ProviderInfo>, cx: &mut Context<Self>) {
        self.providers = providers;
        self.providers_loaded = true;
        cx.notify();
    }

    pub fn set_removing(&mut self, project: &ProjectId, removing: bool, cx: &mut Context<Self>) {
        if removing {
            self.removing.insert(project.clone());
        } else {
            self.removing.remove(project);
        }
        cx.notify();
    }

    pub fn set_projects(&mut self, projects: Vec<Project>, cx: &mut Context<Self>) {
        self.projects = projects;
        cx.notify();
    }

    pub fn set_connection(
        &mut self,
        color: Hsla,
        text: SharedString,
        problem: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.connection = (color, text);
        self.connection_problem = problem;
        cx.notify();
    }

    /// 离开设置页时清掉搜索词，下次进来看到的是完整的分类
    pub fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
    }

    fn on_close(&mut self, _: &CloseSettings, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SettingsEvent::Back);
    }

    /// 弹出系统的文件选择框，把选中的图片设为主界面背景
    fn choose_background(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择背景图片".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(source) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |view, cx| view.use_background(source, cx));
        })
        .detach();
    }

    /// 把 `source` 复制进数据目录并设为背景；文件不是可用的图片时在这一行下面提示
    fn use_background(&mut self, source: PathBuf, cx: &mut Context<Self>) {
        let Some(dir) = DesktopSettings::data_dir(cx).map(|dir| dir.join(BACKGROUNDS_DIR)) else {
            return;
        };
        self.importing_background = true;
        self.background_error = None;
        cx.notify();
        let import = cx
            .background_executor()
            .spawn(async move { import_background(&source, &dir) });
        cx.spawn(async move |this, cx| {
            let imported = import.await;
            let _ = this.update(cx, |view, cx| {
                view.importing_background = false;
                match imported {
                    Ok(name) => DesktopSettings::set_background(Some(name), cx),
                    Err(e) => {
                        tracing::warn!("failed to import background image: {e}");
                        view.background_error = Some(
                            "无法使用这个文件，请选择 PNG、JPEG、WebP、GIF、BMP 或 TIFF 图片".into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn appearance_rows(&self, cx: &mut Context<Self>) -> Vec<Row> {
        let muted_fg = cx.theme().muted_foreground;
        let current = DesktopSettings::appearance(cx);
        let icon = |appearance| match appearance {
            Appearance::System => Lucide::Monitor,
            Appearance::Light => Lucide::Sun,
            Appearance::Dark => Lucide::Moon,
        };
        let theme = Row::new(
            "主题",
            "浅色、深色，或跟随系统的外观设置",
            ButtonGroup::new("appearance")
                .outline()
                .small()
                .children(Appearance::ALL.map(|appearance| {
                    Button::new(appearance.id())
                        .icon(icon(appearance))
                        .label(appearance.label())
                        .selected(appearance == current)
                }))
                .on_click(cx.listener(|_, clicked: &Vec<usize>, window, cx| {
                    if let Some(appearance) = clicked.first().and_then(|ix| Appearance::ALL.get(*ix))
                    {
                        DesktopSettings::set_appearance(*appearance, window, cx);
                        cx.notify();
                    }
                })),
        );

        let background = DesktopSettings::background(cx);
        let mut image = Row::new(
            "背景图片",
            "选一张图片铺在主界面后面，图片会复制一份保存在数据目录里",
            h_flex()
                .gap_2()
                .items_center()
                .when_some(background.clone(), |el, (path, _)| {
                    el.child(
                        img(path)
                            .w(px(64.))
                            .h(px(40.))
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .object_fit(ObjectFit::Cover),
                    )
                })
                .child(
                    Button::new("choose-background")
                        .outline()
                        .small()
                        .icon(Lucide::ImagePlus)
                        .label(if background.is_some() { "更换" } else { "选择图片…" })
                        .loading(self.importing_background)
                        .on_click(cx.listener(|view, _, _, cx| view.choose_background(cx))),
                )
                .when(background.is_some(), |el| {
                    el.child(
                        Button::new("remove-background")
                            .ghost()
                            .small()
                            .icon(Lucide::Trash)
                            .tooltip("移除背景图片")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.background_error = None;
                                DesktopSettings::set_background(None, cx);
                                cx.notify();
                            })),
                    )
                }),
        );
        if let Some(error) = &self.background_error {
            image.description = error.clone();
            image.is_error = true;
        }

        let mut rows = vec![theme, image];
        if let Some((_, strength)) = background {
            rows.push(Row::new(
                "图片浓度",
                "越高图片越明显，文字也越不容易看清",
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(Slider::new(&self.strength).w(px(180.)))
                    .child(
                        div()
                            .w(px(40.))
                            .text_sm()
                            .text_right()
                            .text_color(muted_fg)
                            .child(format!("{}%", (strength * 100.).round() as u32)),
                    ),
            ));
        }
        rows
    }

    fn agent_rows(&self, cx: &mut Context<Self>) -> Vec<Row> {
        let muted_fg = cx.theme().muted_foreground;
        self.providers
            .iter()
            .map(|provider| {
                let (color, status) = if provider.available {
                    (
                        cx.theme().success,
                        format!("可用 · {} 个模型", provider.models.len()),
                    )
                } else {
                    (cx.theme().danger, "未检测到".to_string())
                };
                let detail = match (&provider.binary_path, provider.available) {
                    (Some(path), _) => path.clone(),
                    (None, true) => "内置".to_string(),
                    (None, false) => "没有在 PATH 中找到对应的命令行工具".to_string(),
                };
                Row::new(
                    provider.display_name.clone(),
                    detail,
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(div().size(px(7.)).rounded_full().bg(color))
                        .child(div().text_sm().text_color(muted_fg).child(status)),
                )
            })
            .collect()
    }

    fn project_rows(&self, cx: &mut Context<Self>) -> Vec<Row> {
        self.projects
            .iter()
            .enumerate()
            .map(|(ix, project)| {
                let id = project.id.clone();
                let removing = self.removing.contains(&id);
                let remove = Button::new(("remove-project", ix))
                    .outline()
                    .small()
                    .loading(removing)
                    .label(if removing { "正在移除…" } else { "移除…" })
                    .accessibility_label(format!("移除项目：{}", project.name))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(SettingsEvent::RemoveProject(id.clone()))));
                Row::new(project.name.clone(), project.root_path.clone(), remove)
            })
            .collect()
    }

    fn about_rows(&self, cx: &mut Context<Self>) -> Vec<Row> {
        let muted_fg = cx.theme().muted_foreground;
        let mut rows = vec![
            Row::new(
                "版本",
                "",
                div()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(env!("CARGO_PKG_VERSION")),
            ),
            Row {
                is_error: self.connection_problem.is_some(),
                ..Row::new(
                    "Daemon",
                    self.connection_problem
                        .clone()
                        .unwrap_or_else(|| "在后台运行 Agent 的本地服务，关闭窗口后任务仍会继续".into()),
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(div().size(px(7.)).rounded_full().bg(self.connection.0))
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted_fg)
                                .child(self.connection.1.clone()),
                        ),
                )
            },
        ];
        if let Some(dir) = DesktopSettings::data_dir(cx) {
            let logs = agent_client::log_dir(&dir);
            rows.push(Row::new(
                "日志",
                "应用和 Daemon 的运行记录，出问题时可以在里面找原因",
                Button::new("reveal-logs")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .label("打开")
                    .on_click(move |_, _, cx| cx.open_with_system(&logs)),
            ));
            rows.push(Row::new(
                "数据目录",
                dir.to_string_lossy().to_string(),
                Button::new("reveal-data-dir")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .label("打开")
                    .on_click(move |_, _, cx| cx.open_with_system(&dir)),
            ));
        }
        rows
    }

    fn rows(&self, category: Category, cx: &mut Context<Self>) -> Vec<Row> {
        match category {
            Category::Appearance => self.appearance_rows(cx),
            Category::Agents => self.agent_rows(cx),
            Category::Projects => self.project_rows(cx),
            Category::About => self.about_rows(cx),
        }
    }

    /// 一个分类的内容：标题 + 圆角框里的若干行
    fn render_group(
        &self,
        category: Category,
        rows: Vec<Row>,
        large_heading: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let muted_fg = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let danger = cx.theme().danger;
        let empty = match category {
            Category::Agents if !self.providers_loaded => Some("正在检测本机的 Agent…"),
            Category::Projects if rows.is_empty() => Some("还没有项目。新建任务时可以打开一个文件夹作为项目"),
            _ if rows.is_empty() => Some("暂无内容"),
            _ => None,
        };
        let count = rows.len();

        v_flex()
            .gap_3()
            .child(if large_heading {
                div()
                    .text_xl()
                    .font_weight(FontWeight::MEDIUM)
                    .child(category.label())
            } else {
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted_fg)
                    .child(category.label())
            })
            .child(
                v_flex()
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .when_some(empty, |el, text| {
                        el.child(
                            div()
                                .px_4()
                                .py_3()
                                .text_sm()
                                .text_color(muted_fg)
                                .child(text),
                        )
                    })
                    .children(rows.into_iter().enumerate().map(|(ix, row)| {
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_4()
                            .items_center()
                            .justify_between()
                            .when(ix + 1 < count, |el| el.border_b_1().border_color(border))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(div().text_sm().child(row.title))
                                    .when(!row.description.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(if row.is_error {
                                                    danger
                                                } else {
                                                    muted_fg
                                                })
                                                .truncate()
                                                .child(row.description),
                                        )
                                    }),
                            )
                            .child(div().flex_shrink_0().child(row.control))
                    })),
            )
    }

    fn render_sidebar(&self, searching: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar_bg = cx.theme().sidebar;
        let accent = cx.theme().sidebar_accent;
        let muted_fg = cx.theme().muted_foreground;

        v_flex()
            .w(SIDEBAR_WIDTH)
            .h_full()
            .flex_shrink_0()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .child(
                // 标题栏区域：左侧留给红绿灯，可拖动窗口
                div()
                    .id("settings-sidebar-titlebar")
                    .child(TitleBar::new().h(HEADER_HEIGHT).bg(sidebar_bg).border_b_0()),
            )
            .child(
                v_flex()
                    .px_2()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .id("settings-back")
                            .h(px(32.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .rounded_md()
                            .text_sm()
                            .text_color(muted_fg)
                            .cursor_pointer()
                            .hover(|style| style.bg(accent))
                            .child(Icon::new(IconName::ArrowLeft).small())
                            .child("返回")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Back))),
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
                v_flex()
                    .px_2()
                    .pt_3()
                    .gap_0p5()
                    .children(Category::ALL.map(|category| {
                        let active = !searching && category == self.category;
                        h_flex()
                            .id(category.id())
                            .test_support()
                            .h(px(32.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .when(active, |el| el.bg(accent))
                            .hover(|style| style.bg(accent))
                            .child(Icon::new(category.icon()).small().text_color(muted_fg))
                            .child(category.label())
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.category = category;
                                // 点分类即退出搜索，回到这一类的完整内容
                                view.search
                                    .update(cx, |search, cx| search.set_value("", window, cx));
                                cx.notify();
                            }))
                    })),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().trim().to_string();
        let searching = !query.is_empty();

        let groups: Vec<AnyElement> = if searching {
            Category::ALL
                .into_iter()
                .filter_map(|category| {
                    let rows: Vec<Row> = self
                        .rows(category, cx)
                        .into_iter()
                        .filter(|row| {
                            row_matches(&query, category.label(), &row.title, &row.description)
                        })
                        .collect();
                    (!rows.is_empty())
                        .then(|| self.render_group(category, rows, false, cx).into_any_element())
                })
                .collect()
        } else {
            let rows = self.rows(self.category, cx);
            vec![self
                .render_group(self.category, rows, true, cx)
                .into_any_element()]
        };
        let nothing_found = groups.is_empty();

        h_flex()
            .key_context("Settings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_close))
            .size_full()
            .items_start()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar(searching, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div().id("settings-titlebar").child(
                            TitleBar::new()
                                .h(HEADER_HEIGHT)
                                .bg(cx.theme().background)
                                .border_b_0(),
                        ),
                    )
                    .child(
                        div()
                            .id("settings-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(720.))
                                    .mx_auto()
                                    .px_6()
                                    .pb_10()
                                    .gap_6()
                                    .children(groups)
                                    .when(nothing_found, |el| {
                                        el.child(
                                            div()
                                                .pt_10()
                                                .text_sm()
                                                .text_center()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(format!("没有与「{query}」匹配的设置")),
                                        )
                                    }),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    // `use super::*` 会带进界面库的 `test` 宏，这里要的是标准库的
    use core::prelude::v1::test;

    use agent_protocol::ProviderId;

    use super::*;

    fn scratch_dir() -> PathBuf {
        std::env::temp_dir().join(format!("orch-settings-{}", uuid::Uuid::new_v4()))
    }

    fn encode(format: image::ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn settings_survive_a_round_trip_and_bad_files_fall_back() {
        let dir = scratch_dir();
        // 还没有文件：默认浅色、没有背景
        let fresh = DesktopSettings::load(&dir);
        assert_eq!(fresh.appearance, Appearance::Light);
        assert_eq!(fresh.background_path(), None);

        std::fs::create_dir_all(dir.join(BACKGROUNDS_DIR)).unwrap();
        std::fs::write(dir.join(BACKGROUNDS_DIR).join("a.png"), b"x").unwrap();
        let mut settings = DesktopSettings::load(&dir);
        settings.appearance = Appearance::System;
        settings.background = Some("a.png".into());
        settings.background_strength = 0.6;
        settings.favorite_models = vec![
            ModelKey { provider: ProviderId::ClaudeCode, model: "opus".into() },
            ModelKey { provider: ProviderId::Custom("mine".into()), model: "x/y".into() },
        ];
        settings.save();
        let loaded = DesktopSettings::load(&dir);
        assert_eq!(loaded.appearance, Appearance::System);
        assert_eq!(
            loaded.background_path(),
            Some(dir.join(BACKGROUNDS_DIR).join("a.png"))
        );
        assert_eq!(loaded.background_strength, 0.6);
        assert_eq!(loaded.favorite_models, settings.favorite_models);

        // 图片文件不在了：当作没设过背景，其余设置照旧
        std::fs::remove_file(dir.join(BACKGROUNDS_DIR).join("a.png")).unwrap();
        let loaded = DesktopSettings::load(&dir);
        assert_eq!(loaded.background_path(), None);
        assert_eq!(loaded.appearance, Appearance::System);

        // 损坏或越界的内容回落到默认值；背景只认文件名，不认路径
        std::fs::write(dir.join(SETTINGS_FILE), "{ not json").unwrap();
        assert_eq!(DesktopSettings::load(&dir).appearance, Appearance::Light);
        std::fs::write(
            dir.join(SETTINGS_FILE),
            r#"{"appearance":"sepia","background":"../../etc/passwd","background_strength":7,
                "favorite_models":[7,{"provider":"codex"},{"provider":"codex","model":"ok"}]}"#,
        )
        .unwrap();
        let loaded = DesktopSettings::load(&dir);
        assert_eq!(loaded.appearance, Appearance::Light);
        assert_eq!(loaded.background, None);
        assert_eq!(loaded.background_strength, MAX_STRENGTH);
        assert_eq!(
            loaded.favorite_models,
            [ModelKey { provider: ProviderId::Codex, model: "ok".into() }]
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn background_images_are_copied_or_converted_and_junk_is_rejected() {
        let dir = scratch_dir();
        let source = dir.join("source");
        let store = dir.join(BACKGROUNDS_DIR);
        std::fs::create_dir_all(&source).unwrap();

        // 常见格式原样复制
        let png = encode(image::ImageFormat::Png, 8, 4);
        std::fs::write(source.join("a.PNG"), &png).unwrap();
        let name = import_background(&source.join("a.PNG"), &store).unwrap();
        assert!(name.ends_with(".png"));
        assert_eq!(std::fs::read(store.join(&name)).unwrap(), png);

        // 界面不直接支持的格式转成静态图
        std::fs::write(source.join("b.bmp"), encode(image::ImageFormat::Bmp, 8, 4)).unwrap();
        let name = import_background(&source.join("b.bmp"), &store).unwrap();
        assert!(name.ends_with(".jpg"));
        let converted = image::open(store.join(&name)).unwrap();
        assert_eq!((converted.width(), converted.height()), (8, 4));

        // 超大图按比例缩到上限以内
        std::fs::write(
            source.join("huge.png"),
            encode(image::ImageFormat::Png, MAX_BACKGROUND_EDGE * 2, 10),
        )
        .unwrap();
        let name = import_background(&source.join("huge.png"), &store).unwrap();
        let shrunk = image::open(store.join(&name)).unwrap();
        assert_eq!(shrunk.width(), MAX_BACKGROUND_EDGE);

        // 不是图片的文件：报错，且不留下任何东西
        let before = std::fs::read_dir(&store).unwrap().count();
        std::fs::write(source.join("notes.png"), b"not an image").unwrap();
        assert!(import_background(&source.join("notes.png"), &store).is_err());
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), before);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[gpui_kit::test]
    fn picked_image_becomes_the_background_until_replaced_or_removed(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = scratch_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("pic.png");
        std::fs::write(&source, encode(image::ImageFormat::Png, 8, 4)).unwrap();
        cx.update(|cx| cx.set_global(DesktopSettings::load(&dir)));
        let window = cx.add_window(SettingsView::new);
        let view = window.root(cx).unwrap();
        let current = |cx: &mut TestAppContext| cx.update(|cx| DesktopSettings::background(cx));
        assert_eq!(current(cx), None);

        // 选图：复制进数据目录、立即生效并记住；原文件不动
        view.update(cx, |view, cx| view.use_background(source.clone(), cx));
        cx.run_until_parked();
        let (first, strength) = current(cx).unwrap();
        assert!(first.starts_with(dir.join(BACKGROUNDS_DIR)) && first.is_file());
        assert_eq!(strength, DEFAULT_STRENGTH);
        assert!(source.is_file());
        assert_eq!(DesktopSettings::load(&dir).background_path(), Some(first.clone()));

        // 更换：上一张的副本被清掉
        view.update(cx, |view, cx| view.use_background(source.clone(), cx));
        cx.run_until_parked();
        let (second, _) = current(cx).unwrap();
        assert_ne!(second, first);
        assert!(second.is_file() && !first.exists());

        // 选了个不是图片的文件：保留现有背景，并给出提示
        let junk = dir.join("junk.png");
        std::fs::write(&junk, b"not an image").unwrap();
        view.update(cx, |view, cx| view.use_background(junk, cx));
        cx.run_until_parked();
        assert_eq!(current(cx).map(|(path, _)| path), Some(second.clone()));
        view.read_with(cx, |view, _| {
            assert!(view.background_error.is_some());
            assert!(!view.importing_background);
        });

        // 浓度：拖动时只改界面，松手才写盘
        cx.update(|cx| DesktopSettings::set_background_strength(0.8, false, cx));
        assert_eq!(current(cx).unwrap().1, 0.8);
        assert_eq!(DesktopSettings::load(&dir).background_strength, DEFAULT_STRENGTH);
        cx.update(|cx| DesktopSettings::set_background_strength(0.8, true, cx));
        assert_eq!(DesktopSettings::load(&dir).background_strength, 0.8);

        // 移除：恢复无背景，副本删除
        cx.update(|cx| DesktopSettings::set_background(None, cx));
        assert_eq!(current(cx), None);
        assert!(!second.exists());
        assert_eq!(DesktopSettings::load(&dir).background_path(), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_matches_category_title_or_description() {
        assert!(row_matches("", "外观", "主题", ""));
        assert!(row_matches(" 背景 ", "外观", "背景图片", ""));
        assert!(row_matches("agent", "Agent", "Claude", "/usr/local/bin/claude"));
        assert!(row_matches("CLAUDE", "Agent", "Claude", ""));
        assert!(row_matches("跟随系统", "外观", "主题", "浅色、深色，或跟随系统的外观设置"));
        assert!(!row_matches("背景", "关于", "版本", ""));
    }
}
