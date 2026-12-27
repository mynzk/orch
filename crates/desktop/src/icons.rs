//! 组件库默认只内嵌了一部分 Lucide 图标，这里补上界面额外用到的几个。
use std::borrow::Cow;

use gpui_kit::assets::{icon_assets, Assets};
use gpui_kit::{AssetSource, Result, SharedString};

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

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        if let Some((_, bytes)) = FILE_ICONS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.extend(
            FILE_ICONS
                .iter()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| SharedString::from(*name)),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
