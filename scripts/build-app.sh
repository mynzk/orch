#!/usr/bin/env bash
# 把桌面端和 daemon 打包成一个可以双击运行的 macOS 应用：dist/Agent Orch.app
#
#   scripts/build-app.sh            # release 构建并打包
#   scripts/build-app.sh --debug    # 用 debug 构建，编译快，用来检查打包流程
#   scripts/build-app.sh --open     # 打包完成后直接打开应用
#
# 应用图标取自 crates/desktop/assets/app-icon.png（1024×1024），换图标就替换这张图。
set -euo pipefail

# 与 crates/desktop/src/main.rs 里的 APP_NAME、APP_ID 保持一致
APP_NAME="Agent Orch"
BUNDLE_ID="dev.agent-orch.desktop"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ICON_SRC="$ROOT/crates/desktop/assets/app-icon.png"
APP="$ROOT/dist/$APP_NAME.app"

usage() {
    sed -n '2,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

profile=release
open_after=0
for arg in "$@"; do
    case "$arg" in
        --debug) profile=debug ;;
        --open) open_after=1 ;;
        -h | --help) usage; exit 0 ;;
        *) echo "未知参数：$arg" >&2; usage >&2; exit 2 ;;
    esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "这个脚本生成的是 macOS 的 .app，只能在 macOS 上运行。" >&2
    exit 1
fi
if [[ ! -f "$ICON_SRC" ]]; then
    echo "找不到图标源文件：$ICON_SRC" >&2
    exit 1
fi

cd "$ROOT"

echo "==> 编译（${profile}）"
cargo_args=(build -p agent-desktop -p agent-daemon)
[[ "$profile" == release ]] && cargo_args+=(--release)
cargo "${cargo_args[@]}"

bin_dir="${CARGO_TARGET_DIR:-$ROOT/target}/$profile"
# `cargo pkgid` 的结尾是 …#agent-desktop@0.1.0（旧版 cargo 是 …#0.1.0）
version="$(cargo pkgid -p agent-desktop | sed -E 's/.*[#@]//')"

echo "==> 组装 $APP"
# 先在临时目录里拼好再整体换上去，中途失败不会留下半个应用
stage="$(mktemp -d "${TMPDIR:-/tmp}/agent-orch-app.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
bundle="$stage/$APP_NAME.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"

# daemon 必须和桌面端放在同一个目录：桌面端连不上 daemon 时会在自己旁边找它并拉起来
cp "$bin_dir/agent-desktop" "$bin_dir/agent-daemon" "$bundle/Contents/MacOS/"

echo "==> 生成图标"
iconset="$stage/AppIcon.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$ICON_SRC" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z "$((size * 2))" "$((size * 2))" "$ICON_SRC" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$bundle/Contents/Resources/AppIcon.icns"

cat >"$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key>
    <string>agent-desktop</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.developer-tools</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSDesktopFolderUsageDescription</key>
    <string>Agent 需要读写你在「桌面」文件夹里打开的项目。</string>
    <key>NSDocumentsFolderUsageDescription</key>
    <string>Agent 需要读写你在「文稿」文件夹里打开的项目。</string>
    <key>NSDownloadsFolderUsageDescription</key>
    <string>Agent 需要读写你在「下载」文件夹里打开的项目。</string>
</dict>
</plist>
PLIST
plutil -lint "$bundle/Contents/Info.plist" >/dev/null

# 本机签名（ad-hoc）：没有签名的应用在 Apple Silicon 上无法启动。先签内层的 daemon，再签整个应用。
echo "==> 签名"
codesign --force --sign - "$bundle/Contents/MacOS/agent-daemon"
codesign --force --sign - "$bundle"

mkdir -p "$(dirname "$APP")"
rm -rf "$APP"
mv "$bundle" "$APP"
# 让访达和 Dock 立刻换上新图标，而不是继续显示缓存的旧图标
touch "$APP"

echo
echo "完成：$APP"
echo "双击即可运行；想放进「应用程序」或固定到 Dock，直接把它拖过去。"

# daemon 独立于窗口常驻。应用启动时会发现后台跑的不是包里这一版并自动换掉它，
# 但已经开着的应用不会重新检查，所以要退出后重新打开。
if pids="$(pgrep -x agent-daemon)"; then
    echo
    echo "注意：旧的 agent-daemon 还在运行（PID $(echo ${pids})）。退出应用（⌘Q）后重新打开，"
    echo "它会被自动替换成新版本；如果它还有任务在跑，会等到任务结束后的下一次启动再替换。"
fi

if [[ "$open_after" == 1 ]]; then
    open "$APP"
fi
