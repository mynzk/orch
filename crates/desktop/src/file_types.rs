//! 按文件名认出文件类型：用哪个图标、什么颜色，以及按哪种语言着色。
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName};
use gpui_kit::{rgb, App, Styled as _};

/// 一种文件类型的图标
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileGlyph {
    /// 语言或工具自己的标志，值是 `assets/file-icons/` 下的文件名（不含扩展名）和着色
    Brand(&'static str, u32),
    Image,
    Text,
    Archive,
    /// 认不出来的文件
    Plain,
}

/// 文件名最后一个点后面的部分（小写）；`.gitignore` 这种没有扩展名
fn extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext,
        _ => "",
    }
}

fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_lowercase()
}

pub fn glyph_for(path: &str) -> FileGlyph {
    use FileGlyph::*;
    const RUST: FileGlyph = Brand("rust", 0xD9763A);
    const GIT: FileGlyph = Brand("git", 0xF05133);
    const NPM: FileGlyph = Brand("npm", 0xCB3837);
    const DOCKER: FileGlyph = Brand("docker", 0x2496ED);
    const TYPESCRIPT: FileGlyph = Brand("typescript", 0x3178C6);
    const GRADLE: FileGlyph = Brand("gradle", 0x209BC4);
    const RUBY: FileGlyph = Brand("ruby", 0xCC342D);
    const GO: FileGlyph = Brand("go", 0x00ADD8);

    let name = file_name(path);
    let name = name.as_str();

    // 先看整个文件名：很多配置文件的扩展名说明不了它属于谁
    match name {
        "cargo.toml" | "cargo.lock" | "rust-toolchain" | "rust-toolchain.toml" | "rustfmt.toml"
        | ".rustfmt.toml" | "clippy.toml" => return RUST,
        "package.json" | "package-lock.json" | ".npmrc" | ".npmignore" => return NPM,
        "yarn.lock" | ".yarnrc" | ".yarnrc.yml" => return Brand("yarn", 0x2C8EBB),
        "pnpm-lock.yaml" | "pnpm-workspace.yaml" => return Brand("pnpm", 0xF69220),
        ".nvmrc" | ".node-version" => return Brand("nodedotjs", 0x5FA04E),
        "dockerfile" | ".dockerignore" | "compose.yaml" | "compose.yml" => return DOCKER,
        "cmakelists.txt" => return Brand("cmake", 0x3F7FBF),
        "gradlew" | "gradlew.bat" | "gradle.properties" => return GRADLE,
        "gemfile" | "gemfile.lock" | "rakefile" => return RUBY,
        "go.mod" | "go.sum" | "go.work" => return GO,
        ".editorconfig" => return Brand("editorconfig", 0x8A8F98),
        "license" | "licence" | "notice" | "authors" | "changelog" => return Text,
        _ => {}
    }
    if name.starts_with(".git") {
        return GIT;
    }
    if name.starts_with("dockerfile.") || name.starts_with("docker-compose.") {
        return DOCKER;
    }
    if name.starts_with("tsconfig") && name.ends_with(".json") {
        return TYPESCRIPT;
    }
    if name.starts_with(".eslintrc") || name.starts_with("eslint.config.") {
        return Brand("eslint", 0x6C5CE7);
    }
    if name.starts_with(".prettierrc") || name.starts_with("prettier.config.") {
        return Brand("prettier", 0xD98FB0);
    }
    if name.starts_with("vite.config.") {
        return Brand("vite", 0x8B73FE);
    }
    if name.starts_with("tailwind.config.") {
        return Brand("tailwindcss", 0x06B6D4);
    }

    match extension(name) {
        "rs" => RUST,
        "toml" => Brand("toml", 0x9C6B4E),
        "json" | "jsonc" | "json5" => Brand("json", 0xC8A415),
        "md" | "mdx" | "markdown" => Brand("markdown", 0x4F8FD6),
        "js" | "mjs" | "cjs" => Brand("javascript", 0xD8B200),
        "ts" | "mts" | "cts" => TYPESCRIPT,
        "jsx" | "tsx" => Brand("react", 0x2AA7C9),
        "py" | "pyi" | "pyw" => Brand("python", 0x3F7FBF),
        "go" => GO,
        "html" | "htm" => Brand("html5", 0xE34F26),
        "css" => Brand("css", 0x7B4FC9),
        "scss" | "sass" => Brand("sass", 0xCC6699),
        "yaml" | "yml" => Brand("yaml", 0xCB4B4B),
        "sh" | "bash" | "zsh" | "fish" => Brand("gnubash", 0x4EAA25),
        "swift" => Brand("swift", 0xF05138),
        "kt" | "kts" => Brand("kotlin", 0x7F52FF),
        "c" | "h" => Brand("c", 0x5C8DBC),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Brand("cplusplus", 0x4A86C5),
        "rb" | "gemspec" => RUBY,
        "php" => Brand("php", 0x777BB4),
        "lua" => Brand("lua", 0x5B6FD6),
        "zig" => Brand("zig", 0xF7A41D),
        "svelte" => Brand("svelte", 0xFF3E00),
        "vue" => Brand("vuedotjs", 0x41B883),
        "sql" | "sqlite" | "sqlite3" | "db" => Brand("sqlite", 0x3E8FC4),
        "graphql" | "gql" => Brand("graphql", 0xE10098),
        "scala" | "sc" => Brand("scala", 0xDC322F),
        "ex" | "exs" => Brand("elixir", 0x7E5A9B),
        "astro" => Brand("astro", 0xBC52EE),
        "dart" => Brand("dart", 0x2B9BD8),
        "java" | "jar" => Brand("openjdk", 0xE76F00),
        "cs" | "csproj" | "sln" => Brand("dotnet", 0x7B5CE6),
        "cmake" => Brand("cmake", 0x3F7FBF),
        "gradle" => GRADLE,
        "pl" | "pm" => Brand("perl", 0x5C7CBA),
        "hs" => Brand("haskell", 0x7D5BA6),
        "xml" | "xsd" | "xsl" | "plist" => Brand("xml", 0x5B9A5B),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "icns" | "tiff" | "svg"
        | "heic" | "avif" => Image,
        "txt" | "log" | "rst" | "adoc" => Text,
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "dmg" => Archive,
        _ => Plain,
    }
}

/// 文件类型对应的图标，已经上好色；大小由调用方决定
pub fn file_icon(path: &str, cx: &App) -> Icon {
    let muted = cx.theme().muted_foreground;
    match glyph_for(path) {
        FileGlyph::Brand(name, color) => Icon::empty()
            .path(format!("file-icons/{name}.svg"))
            .text_color(rgb(color)),
        FileGlyph::Image => Icon::new(Lucide::FileImage).text_color(muted),
        FileGlyph::Text => Icon::new(IconName::FileText).text_color(muted),
        FileGlyph::Archive => Icon::new(Lucide::FileArchive).text_color(muted),
        FileGlyph::Plain => Icon::new(IconName::File).text_color(muted),
    }
}

/// 这个文件按哪种语言着色；返回语法库认识的语言名，认不出来就不着色
pub fn language_for(path: &str) -> Option<&'static str> {
    let name = file_name(path);
    let name = name.as_str();
    match name {
        "cargo.lock" | "pipfile" | "poetry.lock" | "uv.lock" => return Some("toml"),
        "makefile" | "gnumakefile" => return Some("make"),
        "cmakelists.txt" => return Some("cmake"),
        "gemfile" | "rakefile" | "podfile" => return Some("ruby"),
        ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".envrc" => return Some("bash"),
        "package-lock.json" | ".prettierrc" | ".eslintrc" | ".babelrc" => return Some("json"),
        _ => {}
    }
    Some(match extension(name) {
        "rs" => "rust",
        "toml" => "toml",
        "json" | "jsonc" | "json5" | "webmanifest" => "json",
        "md" | "mdx" | "markdown" => "markdown",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "py" | "pyi" | "pyw" => "python",
        "go" => "go",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        "yaml" | "yml" => "yaml",
        "sh" | "bash" | "zsh" => "bash",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "rb" | "gemspec" => "ruby",
        "php" => "php",
        "lua" => "lua",
        "zig" => "zig",
        "svelte" => "svelte",
        "sql" => "sql",
        "graphql" | "gql" => "graphql",
        "scala" | "sc" => "scala",
        "ex" | "exs" => "elixir",
        "astro" => "astro",
        "java" => "java",
        "cs" => "csharp",
        "cmake" => "cmake",
        "mk" => "make",
        "proto" => "proto",
        "diff" | "patch" => "diff",
        "erb" => "erb",
        "ejs" => "ejs",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;

    use super::*;

    #[test]
    fn well_known_names_win_over_extensions() {
        use FileGlyph::*;
        let brand = |path: &str| match glyph_for(path) {
            Brand(name, _) => name,
            other => panic!("{path} → {other:?}"),
        };
        // Cargo 的清单和锁文件算 Rust 的，而不是普通 TOML
        assert_eq!(brand("crates/client/Cargo.toml"), "rust");
        assert_eq!(brand("Cargo.lock"), "rust");
        assert_eq!(brand("config/app.toml"), "toml");
        assert_eq!(brand("src/main.rs"), "rust");
        assert_eq!(brand(".gitignore"), "git");
        assert_eq!(brand("web/.gitattributes"), "git");
        assert_eq!(brand("web/package.json"), "npm");
        assert_eq!(brand("web/data.JSON"), "json");
        assert_eq!(brand("web/tsconfig.build.json"), "typescript");
        assert_eq!(brand("web/src/App.tsx"), "react");
        assert_eq!(brand("deploy/Dockerfile.prod"), "docker");
        assert_eq!(brand("go.mod"), "go");

        assert_eq!(glyph_for("assets/logo.PNG"), Image);
        assert_eq!(glyph_for("notes.txt"), Text);
        assert_eq!(glyph_for("LICENSE"), Text);
        assert_eq!(glyph_for("dist/app.tar.gz"), Archive);
        // 没有扩展名、或者认不出来的，都是普通文件
        assert_eq!(glyph_for(".DS_Store"), Plain);
        assert_eq!(glyph_for("bin/run"), Plain);
        assert_eq!(glyph_for("weird.xyz"), Plain);
    }

    #[test]
    fn every_brand_icon_is_bundled() {
        // 把所有分支都走一遍太啰嗦，这里挑每个图标至少一个代表文件
        let samples = [
            "a.rs", ".gitignore", "a.toml", "a.json", "a.md", "a.js", "a.ts", "a.tsx", "a.py",
            "a.go", "a.html", "a.css", "a.scss", "a.yaml", "a.sh", "a.swift", "a.kt", "a.c",
            "a.cpp", "a.rb", "a.php", "a.lua", "a.zig", "a.svelte", "a.vue", "a.sql", "a.graphql",
            "a.scala", "a.ex", "a.astro", "a.dart", "a.java", "a.cs", "a.cmake", "a.gradle",
            "a.pl", "a.hs", "a.xml", "package.json", "yarn.lock", "pnpm-lock.yaml", ".nvmrc",
            "Dockerfile", ".editorconfig", ".eslintrc.json", ".prettierrc", "vite.config.ts",
            "tailwind.config.js",
        ];
        for path in samples {
            let FileGlyph::Brand(name, _) = glyph_for(path) else {
                panic!("{path} should have its own icon");
            };
            let asset = format!("file-icons/{name}.svg");
            assert!(
                crate::icons::AppAssets.load(&asset).unwrap().is_some(),
                "{asset} (for {path}) is not bundled"
            );
        }
    }

    #[test]
    fn languages_are_picked_by_name_then_extension() {
        assert_eq!(language_for("crates/daemon/src/git.rs"), Some("rust"));
        assert_eq!(language_for("Cargo.lock"), Some("toml"));
        assert_eq!(language_for("Cargo.toml"), Some("toml"));
        assert_eq!(language_for("web/App.TSX"), Some("tsx"));
        assert_eq!(language_for("Makefile"), Some("make"));
        assert_eq!(language_for("scripts/build-app.sh"), Some("bash"));
        assert_eq!(language_for(".gitignore"), None);
        assert_eq!(language_for("notes.txt"), None);
        assert_eq!(language_for("LICENSE"), None);
    }
}
