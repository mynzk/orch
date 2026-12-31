mod bridge;
mod file_types;
mod icons;
mod panes;
mod settings;
mod task_alerts;
mod workspace;

use std::cell::RefCell;
use std::io::IsTerminal as _;
use std::path::Path;
use std::rc::Rc;
use std::sync::Mutex;

use agent_client::{open_log, ClientConfig, DaemonClient, DESKTOP_LOG};
use agent_protocol::SessionId;
use gpui_kit::component::TitleBar;
use gpui_kit::*;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{fmt, EnvFilter};

use crate::panes::sidebar::CancelRename;
use crate::settings::{CloseSettings, DesktopSettings};
use crate::workspace::{
    CancelActiveTurn, FocusComposer, NewTask, OpenSettings, ToggleContextPanel, WorkspaceView,
    HEADER_HEIGHT,
};

actions!(agent_orch, [Quit, CloseWindow]);

/// 应用在菜单栏和「退出」菜单项里显示的名字，与打包脚本里的 APP_NAME 保持一致
const APP_NAME: &str = "Agent Orch";
/// 与打包脚本里的 BUNDLE_ID 保持一致
const APP_ID: &str = "dev.agent-orch.desktop";

/// 关闭窗口不结束程序：把应用藏起来，点 Dock 图标（或再次打开应用）时系统会原样显示回来，
/// 输入到一半的内容、正在看的任务都还在。真正结束程序只有「退出」（⌘Q）。
/// 其他平台没有 Dock 这类入口，关掉唯一的窗口就是退出。
fn close_window(cx: &mut App) {
    if cfg!(target_os = "macos") {
        cx.hide();
    } else {
        cx.quit();
    }
}

/// 全局快捷键。写法不对时框架会直接崩溃，所以单独放出来让测试先建一遍
fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("cmd-l", FocusComposer, Some("Workspace")),
        KeyBinding::new("ctrl-l", FocusComposer, Some("Workspace")),
        KeyBinding::new("escape", CancelActiveTurn, Some("Workspace")),
        KeyBinding::new("cmd-n", NewTask, Some("Workspace")),
        KeyBinding::new("ctrl-n", NewTask, Some("Workspace")),
        KeyBinding::new("cmd-,", OpenSettings, Some("Workspace")),
        KeyBinding::new("ctrl-,", OpenSettings, Some("Workspace")),
        KeyBinding::new("cmd-u", ToggleContextPanel, Some("Workspace")),
        KeyBinding::new("ctrl-u", ToggleContextPanel, Some("Workspace")),
        KeyBinding::new("escape", CloseSettings, Some("Settings")),
        KeyBinding::new("escape", CancelRename, Some("TaskRename")),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
    ]
}

/// 日志写进数据目录：从访达打开时没有终端，只有那里查得到。从终端启动时终端里也有一份
fn init_logging(data_dir: &Path) {
    let (file, error) = match open_log(data_dir, DESKTOP_LOG) {
        Ok(file) => (Some(fmt::layer().with_ansi(false).with_writer(Mutex::new(file))), None),
        Err(e) => (None, Some(e)),
    };
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(file)
        .with(fmt::layer().with_ansi(std::io::stdout().is_terminal()))
        .init();
    if let Some(e) = error {
        tracing::warn!("could not open the log file in {}: {e}", data_dir.display());
    }
}

fn main() -> anyhow::Result<()> {
    // 只有连接后台服务和合并更新在上面跑，两个线程就够：收一段很长的对话时，另一个还能接着走。
    // 界面上的请求直接在 GPUI 里 `await`，不用经过它。它要留到程序结束，放掉的话连接就断了
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let rt = tokio_rt.handle().clone();

    let config = ClientConfig {
        client_name: "gpui-desktop".into(),
        ..Default::default()
    };
    init_logging(&config.data_dir);
    // daemon 与桌面端同机运行，粘贴的图片落在共享数据目录里，按路径传给 daemon
    let attachments_dir = config.data_dir.join("attachments");
    let desktop_settings = DesktopSettings::load(&config.data_dir);
    let client = {
        let _guard = tokio_rt.enter();
        DaemonClient::start(config)
    };

    gpui_kit::application()
        .with_assets(icons::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // 系统通知要靠它知道是哪个应用发的
            cx.set_app_identity(APP_ID, APP_NAME);
            panes::model_picker::init(cx);
            panes::project_picker::init(cx);
            cx.set_global(desktop_settings.clone());

            cx.bind_keys(key_bindings());
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_action(|_: &CloseWindow, cx| close_window(cx));
            // 第一个菜单是应用菜单，系统用应用名作标题
            cx.set_menus(vec![
                Menu::new(APP_NAME).items([
                    MenuItem::action("设置…", OpenSettings),
                    MenuItem::separator(),
                    MenuItem::action(format!("退出 {APP_NAME}"), Quit),
                ]),
                Menu::new("窗口").items([MenuItem::action("关闭窗口", CloseWindow)]),
            ]);

            // 应用没开着时点了某个任务的通知，系统会先打开应用，启动一完成就把这次点击送过来，
            // 那时窗口还没建好。先记下是哪个任务，窗口建好后由它自己接手
            let clicked_alert = Rc::new(RefCell::new(None));
            cx.on_system_notification_response({
                let clicked_alert = clicked_alert.clone();
                move |response, _| {
                    clicked_alert.replace(Some(SessionId(response.tag.into())));
                }
            });

            let bounds = Bounds::centered(None, size(px(1360.), px(860.)), cx);
            // 自绘标题栏：侧边栏通顶，红绿灯悬浮在侧边栏左上角并与标题栏垂直居中
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    traffic_light_position: Some(point(px(16.), (HEADER_HEIGHT - px(14.)) / 2.)),
                    ..TitleBar::title_bar_options()
                }),
                ..TitleBar::window_options()
            };

            let client_c = client.clone();
            let attachments_dir = attachments_dir.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                // 点窗口左上角的关闭按钮同样只是藏起来，返回 false 表示不销毁窗口
                if cfg!(target_os = "macos") {
                    window.on_window_should_close(cx, |_, cx| {
                        close_window(cx);
                        false
                    });
                }
                // 按保存的外观偏好设置主题；选了「跟随系统」时，系统切换深浅色后跟着变
                settings::apply_appearance(window, cx);
                window
                    .observe_window_appearance(settings::apply_appearance)
                    .detach();
                let clicked_alert = clicked_alert.take();
                cx.new(|cx| {
                    WorkspaceView::new(client_c, &rt, attachments_dir, clicked_alert, window, cx)
                })
            })
            .detach();

            cx.activate(true);
        });

    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::key_bindings;

    #[test]
    fn every_shortcut_is_written_in_a_form_the_framework_accepts() {
        assert!(!key_bindings().is_empty());
    }
}
