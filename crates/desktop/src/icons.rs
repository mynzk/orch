//! 组件库默认只内嵌了一部分 Lucide 图标，这里补上界面额外用到的几个，
//! 以及文件类型和各个 Agent 的标志。
use std::borrow::Cow;

use agent_protocol::ProviderId;
use gpui_kit::assets::{icon_assets, Assets};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName};
use gpui_kit::{rgb, App, AssetSource, Result, SharedString, Styled as _};

icon_assets!(
    ExtraIcons,
    [
        SquarePen,
        GitBranch,
        FolderPlus,
        Laptop,
        ShieldCheck,
        Monitor,
        Sun,
        ImagePlus,
        Trash,
        FileDiff,
        FileImage,
        FileArchive,
        Command,
        Sparkles,
        Brain,
        Terminal,
        Pencil,
        ListTodo,
        MessageCircleQuestionMark,
        Wrench,
    ]
);

/// 文件类型图标（来源和许可见 `assets/file-icons/README.md`），按 `file-icons/<名字>.svg` 取用
macro_rules! file_icons {
    ($($name:literal),* $(,)?) => {
        const FILE_ICONS: &[(&str, &[u8])] = &[$((
            concat!("file-icons/", $name, ".svg"),
            include_bytes!(concat!("../assets/file-icons/", $name, ".svg")),
        )),*];
    };
}

file_icons!(
    "astro",
    "c",
    "cmake",
    "cplusplus",
    "css",
    "dart",
    "docker",
    "dotnet",
    "editorconfig",
    "elixir",
    "eslint",
    "git",
    "gnubash",
    "go",
    "gradle",
    "graphql",
    "haskell",
    "html5",
    "javascript",
    "json",
    "kotlin",
    "lua",
    "markdown",
    "nodedotjs",
    "npm",
    "openjdk",
    "perl",
    "php",
    "pnpm",
    "prettier",
    "python",
    "react",
    "ruby",
    "rust",
    "sass",
    "scala",
    "sqlite",
    "svelte",
    "swift",
    "tailwindcss",
    "toml",
    "typescript",
    "vite",
    "vuedotjs",
    "xml",
    "yaml",
    "yarn",
    "zig",
);

/// 各个 Agent 的标志（来源和许可见 `assets/provider-icons/README.md`）
const PROVIDER_ICONS: &[(&str, &[u8])] = &[
    (
        "provider-icons/claude.svg",
        include_bytes!("../assets/provider-icons/claude.svg"),
    ),
    (
        "provider-icons/openai.svg",
        include_bytes!("../assets/provider-icons/openai.svg"),
    ),
];

/// 某个 Agent 的标志，已经上好色；没有专门标志的用通用的机器人图标。大小由调用方决定
pub fn provider_icon(provider: &ProviderId, cx: &App) -> Icon {
    match provider {
        ProviderId::ClaudeCode => Icon::empty()
            .path("provider-icons/claude.svg")
            .text_color(rgb(0xD97757)),
        ProviderId::Codex => Icon::empty()
            .path("provider-icons/openai.svg")
            .text_color(cx.theme().foreground),
        _ => Icon::new(IconName::Bot).text_color(cx.theme().muted_foreground),
    }
}

/// 随程序内嵌的全部标志图标
fn brand_icons() -> impl Iterator<Item = &'static (&'static str, &'static [u8])> {
    FILE_ICONS.iter().chain(PROVIDER_ICONS)
}

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        if let Some((_, bytes)) = brand_icons().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.extend(
            brand_icons()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| SharedString::from(*name)),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
